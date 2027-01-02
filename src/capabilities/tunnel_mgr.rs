use super::tunnel::TunnelBridge;
use super::tunnel_host::Lookup;
use super::tunnel_host::canonical_ip;
use super::tunnel_host::host_names_this_computer;
use super::tunnel_host::is_allowed_tunnel_target_ip;
use super::tunnel_host::system_lookup;
use super::tunnel_host::validate_tunnel_target_host_with;
use super::tunnel_state::Frame;
use super::tunnel_state::MAX_FRAME_PAYLOAD;
use super::tunnel_state::StateInner;
use super::tunnel_state::TunnelState;
use crate::util::go_quote;
use base64::Engine;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio_util::sync::CancellationToken;

pub const MAX_CONCURRENT_TUNNELS: usize = 32;

const MAX_FRAME_B64_LEN: usize = (MAX_FRAME_PAYLOAD / 3 + 2) * 4;

pub struct TunnelMgr {
    bridge: Arc<dyn TunnelBridge>,
    lookup: Lookup,
    tunnels: Mutex<HashMap<String, Arc<TunnelState>>>,
}

impl TunnelMgr {
    pub fn new(bridge: Arc<dyn TunnelBridge>) -> Arc<TunnelMgr> {
        TunnelMgr::with_lookup(bridge, system_lookup)
    }

    pub fn with_lookup(bridge: Arc<dyn TunnelBridge>, lookup: Lookup) -> Arc<TunnelMgr> {
        Arc::new(TunnelMgr {
            bridge,
            lookup,
            tunnels: Mutex::new(HashMap::new()),
        })
    }

    #[must_use]
    pub fn resolver(&self) -> Lookup {
        self.lookup
    }

    fn tunnels(&self) -> MutexGuard<'_, HashMap<String, Arc<TunnelState>>> {
        self.tunnels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn shutdown(&self) {
        let states: Vec<Arc<TunnelState>> =
            self.tunnels().drain().map(|(_, state)| state).collect();
        for state in states {
            state.close_all("host shutdown");
        }
    }

    pub async fn open(
        &self,
        tunnel_id: &str,
        port: i64,
        host: &str,
    ) -> Result<Arc<TunnelState>, String> {
        self.open_with(tunnel_id, port, host, self.lookup).await
    }

    pub async fn open_with(
        &self,
        tunnel_id: &str,
        port: i64,
        host: &str,
        lookup: Lookup,
    ) -> Result<Arc<TunnelState>, String> {
        let (display, dial_ip) = validate_tunnel_target_host_with(host, lookup).await?;
        self.open_resolved(tunnel_id, port, &display, &dial_ip)
    }

    pub fn open_resolved(
        &self,
        tunnel_id: &str,
        port: i64,
        display: &str,
        dial_ip: &str,
    ) -> Result<Arc<TunnelState>, String> {
        if tunnel_id.is_empty() {
            return Err("tunnel.open: tunnel_id is required".to_string());
        }
        if port <= 0 || port > 65535 {
            return Err(format!(
                "tunnel.open: local_port must be 1..65535 (got {port})"
            ));
        }
        let dial_ip = dial_ip.trim();
        let Some(parsed) = dial_ip.parse::<IpAddr>().ok() else {
            return Err(format!(
                "tunnel.open: resolved address {} is not an IP address",
                go_quote(dial_ip)
            ));
        };
        if !is_allowed_tunnel_target_ip(parsed) {
            return Err(format!(
                "tunnel.open: host {} resolves outside the local network ({})",
                go_quote(display),
                canonical_ip(parsed)
            ));
        }
        if !host_names_this_computer(display) && canonical_ip(parsed).is_loopback() {
            return Err(format!(
                "tunnel.open: host {} resolves to this computer ({})",
                go_quote(display),
                canonical_ip(parsed)
            ));
        }
        let dial_host = canonical_ip(parsed).to_string();
        let display = if display.trim().is_empty() {
            dial_host.clone()
        } else {
            display.trim().to_string()
        };

        let mut tunnels = self.tunnels();
        if let Some(existing) = tunnels.get(tunnel_id) {
            if existing.local_port != port || existing.local_host != display {
                return Err(format!(
                    "tunnel.open: tunnel_id {tunnel_id} already open on a different port"
                ));
            }
            return Ok(Arc::clone(existing));
        }
        if tunnels.len() >= MAX_CONCURRENT_TUNNELS {
            return Err(format!(
                "tunnel.open: at most {MAX_CONCURRENT_TUNNELS} concurrent tunnels are allowed"
            ));
        }
        let tunnel = Arc::new(TunnelState {
            id: tunnel_id.to_string(),
            local_port: port,
            local_host: display,
            dial_host,
            bridge: Arc::clone(&self.bridge),
            done: CancellationToken::new(),
            inner: Mutex::new(StateInner::default()),
        });
        tunnels.insert(tunnel_id.to_string(), Arc::clone(&tunnel));
        drop(tunnels);
        Ok(tunnel)
    }

    pub fn get(&self, tunnel_id: &str) -> Option<Arc<TunnelState>> {
        self.tunnels().get(tunnel_id).cloned()
    }

    pub fn close_tunnel(&self, tunnel_id: &str, reason: &str) -> bool {
        let removed = self.tunnels().remove(tunnel_id);
        match removed {
            Some(tunnel) => {
                tunnel.close_all(reason);
                true
            }
            None => false,
        }
    }

    pub fn enqueue_frame(
        &self,
        kind: &str,
        tunnel_id: &str,
        stream_id: &str,
        data_b64: &str,
        reason: &str,
    ) {
        let Some(tunnel) = self.get(tunnel_id) else {
            return;
        };
        if stream_id.is_empty() {
            return;
        }
        match kind {
            "tunnel.stream_open" => tunnel.enqueue(stream_id, Frame::StreamOpen),
            "tunnel.data" => {
                if !tunnel.has_queue(stream_id) {
                    return;
                }
                if data_b64.len() > MAX_FRAME_B64_LEN {
                    tracing::info!(
                        "tunnel data oversize encoded tunnel={tunnel_id} stream={stream_id} bytes={}",
                        data_b64.len()
                    );
                    let bridge = Arc::clone(&self.bridge);
                    let (tid, sid) = (tunnel_id.to_string(), stream_id.to_string());
                    tokio::spawn(async move {
                        let _ = bridge
                            .send_tunnel_stream_close(&tid, &sid, "frame too large")
                            .await;
                    });
                    tunnel.enqueue(stream_id, Frame::StreamClose("frame too large".to_string()));
                    return;
                }
                let payload = match base64::engine::general_purpose::STANDARD.decode(data_b64) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        tracing::info!(
                            "tunnel data bad base64 tunnel={tunnel_id} stream={stream_id}: {err}"
                        );
                        return;
                    }
                };
                if payload.len() > MAX_FRAME_PAYLOAD {
                    tracing::info!(
                        "tunnel data oversize tunnel={tunnel_id} stream={stream_id} bytes={}",
                        payload.len()
                    );
                    let bridge = Arc::clone(&self.bridge);
                    let (tid, sid) = (tunnel_id.to_string(), stream_id.to_string());
                    tokio::spawn(async move {
                        let _ = bridge
                            .send_tunnel_stream_close(&tid, &sid, "frame too large")
                            .await;
                    });
                    tunnel.enqueue(stream_id, Frame::StreamClose("frame too large".to_string()));
                    return;
                }
                tunnel.enqueue(stream_id, Frame::Data(payload));
            }
            "tunnel.stream_close" => {
                let reason = if reason.is_empty() {
                    "operator close"
                } else {
                    reason
                };
                tunnel.enqueue(stream_id, Frame::StreamClose(reason.to_string()));
            }
            _ => {}
        }
    }
}

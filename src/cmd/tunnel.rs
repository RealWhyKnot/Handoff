use std::time::Duration;

use tokio_util::sync::CancellationToken;

pub use super::tunnel_args::TunnelOptions;
pub use super::tunnel_args::bind_local_listener;
pub use super::tunnel_args::clean_http_host;
pub use super::tunnel_args::is_tunnel_url;
pub use super::tunnel_args::parse_tunnel_args;
pub use super::tunnel_args::parse_tunnel_args_with;
pub use super::tunnel_args::tunnel_ws_url;
pub use super::tunnel_client::new_stream_id;
pub use super::tunnel_http::HTTP_HEADER_REWRITE_LIMIT;
pub use super::tunnel_http::default_tunnel_http_host;
pub use super::tunnel_http::rewrite_http_host_header;
pub use super::tunnel_session::READ_LIMIT;
pub use super::tunnel_session::READY_TIMEOUT;
pub use super::tunnel_session::SESSION_DIAL_TIMEOUT;
pub use super::tunnel_session::run_sessions;
pub use super::tunnel_wire::TunnelReady;

pub const DEFAULT_LOCAL_PORT: u16 = 47800;
pub const PORT_SCAN_RANGE: u32 = 20;

pub const USAGE: &str =
    "usage: handoff tunnel <connect-token> [--local-port PORT] [--relay URL] [--http-host HOST]";

fn tunnel_log_node(token: &str) -> &str {
    let bytes = token.as_bytes();
    for (index, window) in bytes.windows(6).enumerate() {
        if window[0] == b'n'
            && (b'1'..=b'9').contains(&window[1])
            && window[2] == b'_'
            && window[3] == b't'
            && window[4] == b'k'
            && window[5] == b'_'
            && let Some(node) = token.get(index..index + 2)
        {
            return node;
        }
    }
    "unknown"
}

pub fn tunnel(args: &[String]) -> i32 {
    let opts = match parse_tunnel_args(args) {
        Ok(parsed) => parsed,
        Err(err) => {
            crate::errln!("handoff tunnel: {err}");
            crate::errln!("{USAGE}");
            return 2;
        }
    };

    tracing::info!(
        "tunnel-client start node={} local={} relay={}",
        tunnel_log_node(&opts.token),
        opts.local_port,
        opts.relay
    );

    let ws_url = match tunnel_ws_url(&opts.relay, &opts.token) {
        Ok(url) => url,
        Err(err) => {
            crate::errln!("handoff tunnel: {err}");
            return 1;
        }
    };

    let listener = match bind_local_listener(opts.local_port, opts.port_explicit) {
        Ok(bound) => bound,
        Err(err) => {
            crate::errln!("could not bind local port: {err}");
            if !opts.port_explicit {
                crate::errln!(
                    "tried ports {}-{}; pass --local-port to choose another",
                    opts.local_port,
                    u32::from(opts.local_port) + PORT_SCAN_RANGE - 1
                );
            }
            return 1;
        }
    };
    let bound_port = listener.local_addr().map_or(0, |address| address.port());
    if bound_port != opts.local_port {
        crate::outln!(
            "port {} was busy, using {} instead",
            opts.local_port,
            bound_port
        );
    }

    crate::outln!("connecting to relay: {}", opts.relay);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            crate::errln!("{err}");
            return 1;
        }
    };
    let cancel = CancellationToken::new();
    let result = runtime.block_on(async {
        let on_signal = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                crate::outln!(
                    "
closing tunnel..."
                );
                tracing::info!("tunnel-client shutdown requested");
                on_signal.cancel();
            }
        });
        run_sessions(opts, ws_url, listener, bound_port, cancel).await
    });
    runtime.shutdown_timeout(Duration::from_secs(2));
    match result {
        Ok(()) => 0,
        Err(err) => {
            tracing::info!("tunnel session ended: {err}");
            crate::errln!("handoff tunnel: {err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::cmd::tunnel_wire::WireFrame;
    use crate::zwire;
    use crate::zwire::Packer;
    use crate::zwire::Unpacker;
    use base64::Engine;
    use futures_util::SinkExt;
    use futures_util::StreamExt;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpStream;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::handshake::server::{
        Callback, ErrorResponse, Request, Response,
    };
    use tokio_tungstenite::tungstenite::http::HeaderValue;

    #[test]
    fn connect_token_log_id_is_the_node_only() {
        let token = "n1_tk_aaaaaaaaaaaaaaaaaaaa";
        assert_eq!(tunnel_log_node(token), "n1");
        assert!(!tunnel_log_node(token).contains("aaaa"));
        assert!(!tunnel_log_node(token).contains('_'));
        assert_eq!(
            tunnel_log_node("https://relay.example/api/tunnel/n7_tk_aaaaaaaaaaaaaaaaaaaa"),
            "n7"
        );
        assert_eq!(tunnel_log_node("n1_aaaaaaaaaaaaaaaa"), "unknown");
        assert_eq!(tunnel_log_node("not-a-token"), "unknown");
    }

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(std::string::ToString::to_string).collect()
    }

    fn parse(items: &[&str]) -> Result<TunnelOptions, String> {
        parse_tunnel_args_with(&strs(items), "https://handoff.whyknot.dev")
    }

    #[test]
    fn requires_token() {
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn accepts_token_and_port() {
        let opts = parse(&["tk_abc", "--local-port", "1234"]).unwrap();
        assert_eq!(opts.token, "tk_abc");
        assert_eq!(opts.local_port, 1234);
    }

    #[test]
    fn accepts_equals_form() {
        let opts = parse(&[
            "tk_abc",
            "--local-port=5555",
            "--relay=https://example.invalid",
            "--http-host=fritz.repeater",
        ])
        .unwrap();
        assert_eq!(opts.local_port, 5555);
        assert_eq!(opts.relay, "https://example.invalid");
        assert_eq!(opts.http_host, "fritz.repeater");
    }

    #[test]
    fn rejects_bad_port() {
        for bad in ["0", "70000", "notanumber"] {
            assert!(
                parse(&["tk", "--local-port", bad]).is_err(),
                "--local-port {bad} should fail"
            );
        }
    }

    #[test]
    fn rejects_unknown_flag() {
        assert!(parse(&["tk", "--nope"]).is_err());
    }

    #[test]
    fn rejects_bad_http_host() {
        assert!(parse(&["tk", "--http-host", "bad\r\nHost: evil"]).is_err());
    }

    #[test]
    fn rejects_a_second_positional() {
        assert_eq!(
            parse(&["tk", "other"]).unwrap_err(),
            "unexpected argument \"other\""
        );
    }

    #[test]
    fn defaults_local_port() {
        let opts = parse(&["tk_only"]).unwrap();
        assert_eq!(opts.local_port, 47800);
        assert!(!opts.port_explicit);
    }

    #[test]
    fn marks_explicit_port() {
        assert!(
            parse(&["tk", "--local-port", "1234"])
                .unwrap()
                .port_explicit
        );
    }

    #[test]
    fn missing_flag_values_name_the_flag() {
        assert_eq!(
            parse(&["tk", "--relay"]).unwrap_err(),
            "--relay requires a value"
        );
        assert_eq!(
            parse(&["tk", "--local-port"]).unwrap_err(),
            "--local-port requires a value"
        );
    }

    #[test]
    fn bind_rolls_forward_when_port_busy() {
        let busy = TcpListener::bind("127.0.0.1:0").unwrap();
        let busy_port = busy.local_addr().unwrap().port();
        let listener = bind_local_listener(busy_port, false).unwrap();
        assert_ne!(listener.local_addr().unwrap().port(), busy_port);
    }

    #[test]
    fn bind_respects_explicit_port() {
        let busy = TcpListener::bind("127.0.0.1:0").unwrap();
        let busy_port = busy.local_addr().unwrap().port();
        assert!(bind_local_listener(busy_port, true).is_err());
    }

    #[test]
    fn bind_binds_requested_port_when_free() {
        let (port, listener) = (0..16)
            .find_map(|_| {
                let probe = TcpListener::bind("127.0.0.1:0").ok()?;
                let port = probe.local_addr().ok()?.port();
                drop(probe);
                Some((port, bind_local_listener(port, true).ok()?))
            })
            .expect("an ephemeral port can be rebound when free");
        assert_eq!(listener.local_addr().unwrap().port(), port);
    }

    #[test]
    fn ws_url_builds_relay_path() {
        assert_eq!(
            tunnel_ws_url("https://handoff.example/", "tk_abc").unwrap(),
            "wss://handoff.example/api/tunnel/tk_abc"
        );
    }

    #[test]
    fn ws_url_accepts_http_relay() {
        assert_eq!(
            tunnel_ws_url("http://localhost:5099", "tk_abc").unwrap(),
            "ws://localhost:5099/api/tunnel/tk_abc"
        );
    }

    #[test]
    fn ws_url_accepts_full_url() {
        let got = tunnel_ws_url(
            "https://ignored",
            "https://handoff.example/api/tunnel/tk_xyz",
        )
        .unwrap();
        assert!(got.starts_with("wss://handoff.example/"), "{got}");
    }

    #[test]
    fn ws_url_accepts_full_websocket_url() {
        assert_eq!(
            tunnel_ws_url(
                "https://ignored",
                "wss://handoff.example/api/tunnel/n2_tk_xyz"
            )
            .unwrap(),
            "wss://handoff.example/api/tunnel/n2_tk_xyz"
        );
    }

    #[test]
    fn wire_frame_accepts_relay_nulls() {
        let frame: WireFrame = serde_json::from_str(concat!(
            r#"{"kind":"data","tunnel_id":"tn1","stream_id":"s_1","#,
            r#""data_base64":"b2s=","reason":null,"message":null}"#
        ))
        .unwrap();
        assert_eq!(frame.kind, "data");
        assert_eq!(frame.stream_id, "s_1");
        assert_eq!(frame.data_base64, "b2s=");
        assert_eq!(frame.reason, "");
        let ready: WireFrame = serde_json::from_str(concat!(
            r#"{"kind":"tunnel_ready","tunnel_id":"tn1","#,
            r#""host_addr":"127.0.0.1","host_port":null}"#
        ))
        .unwrap();
        assert_eq!(ready.host_port, 0);
    }

    #[test]
    fn new_stream_id_format() {
        let id = new_stream_id();
        assert!(id.starts_with("s_"), "{id}");
        assert_eq!(id.len(), 18, "{id}");
        assert!(
            id[2..]
                .chars()
                .all(|character| character.is_ascii_hexdigit()),
            "{id}"
        );
        assert_ne!(new_stream_id(), new_stream_id());
    }

    #[test]
    fn default_tunnel_http_host_keeps_hostname() {
        assert_eq!(
            default_tunnel_http_host("fritz.repeater", 80),
            "fritz.repeater"
        );
        assert_eq!(default_tunnel_http_host("127.0.0.1", 80), "");
        assert_eq!(default_tunnel_http_host("localhost", 8080), "");
        assert_eq!(
            default_tunnel_http_host("192.168.2.103", 8080),
            "192.168.2.103:8080"
        );
        assert_eq!(default_tunnel_http_host("fd00::1", 8080), "[fd00::1]:8080");
        assert_eq!(default_tunnel_http_host("", 8080), "");
    }

    #[test]
    fn rewrite_http_host_header_replaces_host() {
        let req = b"GET / HTTP/1.1\r\nHost: 127.0.0.1:18180\r\nUser-Agent: test\r\n\r\n";
        let got = rewrite_http_host_header(req, "fritz.repeater").expect("ready");
        assert_eq!(
            String::from_utf8(got).unwrap(),
            "GET / HTTP/1.1\r\nHost: fritz.repeater\r\nUser-Agent: test\r\n\r\n"
        );
    }

    #[test]
    fn rewrite_http_host_header_inserts_host() {
        let req = b"GET / HTTP/1.1\r\nUser-Agent: test\r\n\r\n";
        let got = rewrite_http_host_header(req, "fritz.repeater").expect("ready");
        assert_eq!(
            String::from_utf8(got).unwrap(),
            "GET / HTTP/1.1\r\nHost: fritz.repeater\r\nUser-Agent: test\r\n\r\n"
        );
    }

    #[test]
    fn rewrite_http_host_header_drops_duplicate_hosts_and_keeps_body() {
        let req = b"POST /x HTTP/1.1\r\nHOST: a\r\nhost: b\r\nContent-Length: 4\r\n\r\nbody";
        let got = rewrite_http_host_header(req, "h").expect("ready");
        assert_eq!(
            String::from_utf8(got).unwrap(),
            "POST /x HTTP/1.1\r\nHost: h\r\nContent-Length: 4\r\n\r\nbody"
        );
    }

    #[test]
    fn rewrite_http_host_header_waits_for_complete_header() {
        assert!(
            rewrite_http_host_header(b"GET / HTTP/1.1\r\nHost: 127", "fritz.repeater").is_none()
        );
        assert!(rewrite_http_host_header(b"GE", "fritz.repeater").is_none());
    }

    #[test]
    fn rewrite_http_host_header_passes_through_non_http() {
        let input = [0x16u8, 0x03, 0x01, 0x00];
        assert_eq!(
            rewrite_http_host_header(&input, "fritz.repeater").unwrap(),
            input
        );
    }

    #[test]
    fn rewrite_http_host_header_gives_up_past_the_limit() {
        let mut big = b"GET / HTTP/1.1\r\nX: ".to_vec();
        big.resize(HTTP_HEADER_REWRITE_LIMIT, b'a');
        assert_eq!(rewrite_http_host_header(&big, "h").unwrap(), big);
    }

    type ServerWs = WebSocketStream<TcpStream>;

    async fn ws_server<Handler, Fut>(
        handler: Handler,
    ) -> (String, Arc<AtomicU64>, tokio::task::JoinHandle<()>)
    where
        Handler: Fn(u64, ServerWs) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/api/tunnel/tk", listener.local_addr().unwrap());
        let dials = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&dials);
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let Ok(ws) = tokio_tungstenite::accept_async(tcp).await else {
                    continue;
                };
                let count = counter.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::spawn(handler(count, ws));
            }
        });
        (url, dials, handle)
    }

    fn ready_frame() -> Message {
        Message::text(
            serde_json::json!({
                "kind": "tunnel_ready",
                "tunnel_id": "tn1",
                "host_addr": "127.0.0.1",
                "host_port": 80
            })
            .to_string(),
        )
    }

    fn opts(http_host: &str) -> TunnelOptions {
        TunnelOptions {
            token: "tk".into(),
            local_port: 0,
            relay: String::new(),
            http_host: http_host.into(),
            port_explicit: false,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sessions_reconnect_after_relay_drop() {
        let (url, dials, server) = ws_server(|dial_number, mut ws| async move {
            use tokio_tungstenite::tungstenite::protocol::CloseFrame;
            use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
            let _ = ws.send(ready_frame()).await;
            if dial_number < 3 {
                let _ = ws
                    .close(Some(CloseFrame {
                        code: CloseCode::Error,
                        reason: "drop".into(),
                    }))
                    .await;
                return;
            }
            while let Some(Ok(_)) = ws.next().await {}
        })
        .await;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = CancellationToken::new();
        let run = tokio::spawn(run_sessions(
            opts(""),
            url,
            listener,
            addr.port(),
            cancel.clone(),
        ));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while dials.load(Ordering::SeqCst) < 3 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "relay saw {} dials, want 3",
                dials.load(Ordering::SeqCst)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        TcpStream::connect(addr)
            .await
            .expect("listener stopped serving after reconnect");

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .expect("run_sessions did not stop on cancel")
            .unwrap()
            .unwrap();
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sessions_stop_on_relay_tunnel_closed() {
        let (url, dials, server) = ws_server(|_, mut ws| async move {
            let _ = ws.send(ready_frame()).await;
            let _ = ws
                .send(Message::text(
                    serde_json::json!({"kind": "tunnel_closed", "reason": "host ended session"})
                        .to_string(),
                ))
                .await;
            while let Some(Ok(_)) = ws.next().await {}
        })
        .await;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let run = tokio::spawn(run_sessions(
            opts(""),
            url,
            listener,
            port,
            CancellationToken::new(),
        ));
        tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .expect("tunnel_closed did not end the session loop")
            .unwrap()
            .unwrap();
        assert_eq!(dials.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streams_forward_bytes_and_rewrite_the_host_header() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let record = Arc::clone(&seen);
        let (url, _, server) = ws_server(move |_, mut ws| {
            let record = Arc::clone(&record);
            async move {
                let _ = ws.send(ready_frame()).await;
                while let Some(Ok(msg)) = ws.next().await {
                    let Message::Text(text) = msg else { continue };
                    record.lock().unwrap().push(text.to_string());
                    let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if frame["kind"] == "data" {
                        let sid = frame["stream_id"].as_str().unwrap().to_string();
                        let body = base64::engine::general_purpose::STANDARD
                            .encode(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                        let reply = serde_json::json!({
                            "kind": "data",
                            "tunnel_id": "tn1",
                            "stream_id": sid,
                            "data_base64": body
                        });
                        let _ = ws.send(Message::text(reply.to_string())).await;
                        let close = serde_json::json!({
                            "kind": "stream_close",
                            "tunnel_id": "tn1",
                            "stream_id": sid,
                            "reason": "eof"
                        });
                        let _ = ws.send(Message::text(close.to_string())).await;
                    }
                }
            }
        })
        .await;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = CancellationToken::new();
        let run = tokio::spawn(run_sessions(
            opts("fritz.repeater"),
            url,
            listener,
            addr.port(),
            cancel.clone(),
        ));

        let mut conn = TcpStream::connect(addr)
            .await
            .expect("connect to tunnel listener");
        conn.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let mut got = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), conn.read_to_end(&mut got))
            .await
            .expect("response did not arrive")
            .unwrap();
        assert_eq!(got, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");

        let frames = seen.lock().unwrap().clone();
        let open: serde_json::Value = serde_json::from_str(&frames[0]).unwrap();
        assert_eq!(open["kind"], "stream_open");
        assert_eq!(open.as_object().unwrap().len(), 2, "{open}");
        let data: serde_json::Value = serde_json::from_str(&frames[1]).unwrap();
        let sent = base64::engine::general_purpose::STANDARD
            .decode(data["data_base64"].as_str().unwrap())
            .unwrap();
        assert_eq!(sent, b"GET / HTTP/1.1\r\nHost: fritz.repeater\r\n\r\n");

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), run).await;
        server.abort();
    }

    struct ZstdEcho;

    impl Callback for ZstdEcho {
        fn on_request(self, req: &Request, mut resp: Response) -> Result<Response, ErrorResponse> {
            let asked = zwire::offers_zstd(
                req.headers()
                    .get(zwire::HEADER)
                    .and_then(|value| value.to_str().ok()),
            );
            if asked {
                resp.headers_mut()
                    .insert(zwire::HEADER, HeaderValue::from_static(zwire::ZSTD));
            }
            Ok(resp)
        }
    }

    #[tokio::test]
    async fn a_relay_that_echoes_zstd_gets_compressed_frames_both_ways() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/api/tunnel/tk", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let record = Arc::clone(&seen);
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(tcp, ZstdEcho)
                .await
                .unwrap();
            let mut zip = Packer::new(3).unwrap();
            let mut unzip = Unpacker::new(READ_LIMIT).unwrap();
            let mut send = |value: serde_json::Value| {
                Message::binary(zip.pack(value.to_string().as_bytes()).unwrap())
            };
            let _ = ws
                .send(send(serde_json::json!({
                    "kind": "tunnel_ready",
                    "tunnel_id": "tn1",
                    "host_addr": "127.0.0.1",
                    "host_port": 80
                })))
                .await;
            while let Some(Ok(msg)) = ws.next().await {
                let Message::Binary(bytes) = msg else {
                    continue;
                };
                let frame: serde_json::Value =
                    serde_json::from_slice(&unzip.unpack(&bytes).unwrap()).unwrap();
                record.lock().unwrap().push(frame.clone());
                if frame["kind"] == "data" {
                    let sid = frame["stream_id"].as_str().unwrap().to_string();
                    let body = base64::engine::general_purpose::STANDARD.encode(
                        b"HTTP/1.1 204 No Content

",
                    );
                    let _ = ws
                        .send(send(serde_json::json!({
                            "kind": "data",
                            "tunnel_id": "tn1",
                            "stream_id": sid,
                            "data_base64": body
                        })))
                        .await;
                    let _ = ws
                        .send(send(serde_json::json!({
                            "kind": "stream_close",
                            "tunnel_id": "tn1",
                            "stream_id": sid,
                            "reason": "eof"
                        })))
                        .await;
                }
            }
        });

        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = tcp.local_addr().unwrap();
        let cancel = CancellationToken::new();
        let run = tokio::spawn(run_sessions(
            opts(""),
            url,
            tcp,
            addr.port(),
            cancel.clone(),
        ));
        let mut conn = TcpStream::connect(addr).await.unwrap();
        conn.write_all(
            b"GET / HTTP/1.1
Host: 127.0.0.1

",
        )
        .await
        .unwrap();
        let mut got = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), conn.read_to_end(&mut got))
            .await
            .expect("response did not arrive")
            .unwrap();
        assert_eq!(
            got,
            b"HTTP/1.1 204 No Content

"
        );
        let kinds: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|frame| frame["kind"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(&kinds[..2], ["stream_open", "data"]);

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), run).await;
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn half_close_does_not_discard_server_response() {
        let (url, _, server) = ws_server(move |_, mut ws| async move {
            let _ = ws.send(ready_frame()).await;
            while let Some(Ok(msg)) = ws.next().await {
                let Message::Text(text) = msg else { continue };
                let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                if frame["kind"] == "data" {
                    let sid = frame["stream_id"].as_str().unwrap().to_string();
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    let body = base64::engine::general_purpose::STANDARD
                        .encode(b"HTTP/1.0 200 OK\r\n\r\nhello-after-half-close");
                    let reply = serde_json::json!({
                        "kind": "data",
                        "tunnel_id": "tn1",
                        "stream_id": sid,
                        "data_base64": body
                    });
                    let _ = ws.send(Message::text(reply.to_string())).await;
                    let close = serde_json::json!({
                        "kind": "stream_close",
                        "tunnel_id": "tn1",
                        "stream_id": sid,
                        "reason": "eof"
                    });
                    let _ = ws.send(Message::text(close.to_string())).await;
                }
            }
        })
        .await;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = CancellationToken::new();
        let run = tokio::spawn(run_sessions(
            opts(""),
            url,
            listener,
            addr.port(),
            cancel.clone(),
        ));

        let mut conn = TcpStream::connect(addr).await.unwrap();
        conn.write_all(b"GET / HTTP/1.0\r\n\r\n").await.unwrap();
        conn.shutdown().await.unwrap();

        let mut got = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), conn.read_to_end(&mut got))
            .await
            .expect("response did not arrive")
            .unwrap();
        assert_eq!(got, b"HTTP/1.0 200 OK\r\n\r\nhello-after-half-close");

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), run).await;
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sessions_stop_immediately_on_pre_ready_refusal() {
        for refusal in [
            serde_json::json!({"kind": "error", "message": "not found"}),
            serde_json::json!({"kind": "tunnel_closed", "reason": "revoked"}),
        ] {
            let (url, dials, server) = ws_server(move |_, mut ws| {
                let refusal = refusal.clone();
                async move {
                    let _ = ws.send(Message::text(refusal.to_string())).await;
                    while let Some(Ok(_)) = ws.next().await {}
                }
            })
            .await;

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let cancel = CancellationToken::new();
            let run = tokio::spawn(run_sessions(opts(""), url, listener, port, cancel.clone()));
            let outcome = tokio::time::timeout(Duration::from_secs(2), run).await;
            cancel.cancel();
            server.abort();
            let result = outcome
                .expect("pre-ready refusal should not loop forever")
                .unwrap();
            assert!(result.is_err(), "expected terminal error, got {result:?}");
            assert_eq!(dials.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn keep_alive_requests_rewrite_host_on_every_request() {
        let seen = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let record = Arc::clone(&seen);
        let (url, _, server) = ws_server(move |_, mut ws| {
            let record = Arc::clone(&record);
            async move {
                let _ = ws.send(ready_frame()).await;
                let mut count = 0usize;
                while let Some(Ok(msg)) = ws.next().await {
                    let Message::Text(text) = msg else { continue };
                    let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if frame["kind"] == "data" {
                        let sid = frame["stream_id"].as_str().unwrap().to_string();
                        let decoded = base64::engine::general_purpose::STANDARD
                            .decode(frame["data_base64"].as_str().unwrap())
                            .unwrap();
                        record.lock().unwrap().push(decoded);
                        count += 1;
                        let payload =
                            format!("HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nr{count:02}");
                        let body = base64::engine::general_purpose::STANDARD.encode(payload);
                        let reply = serde_json::json!({
                            "kind": "data",
                            "tunnel_id": "tn1",
                            "stream_id": sid,
                            "data_base64": body
                        });
                        let _ = ws.send(Message::text(reply.to_string())).await;
                        if count >= 2 {
                            let close = serde_json::json!({
                                "kind": "stream_close",
                                "tunnel_id": "tn1",
                                "stream_id": sid,
                                "reason": "eof"
                            });
                            let _ = ws.send(Message::text(close.to_string())).await;
                        }
                    }
                }
            }
        })
        .await;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = CancellationToken::new();
        let run = tokio::spawn(run_sessions(
            opts("fritz.repeater"),
            url,
            listener,
            addr.port(),
            cancel.clone(),
        ));

        let mut conn = TcpStream::connect(addr).await.unwrap();
        conn.write_all(b"GET /one HTTP/1.1\r\nHost: 127.0.0.1:47800\r\n\r\n")
            .await
            .unwrap();
        let mut first = [0u8; 41];
        tokio::time::timeout(Duration::from_secs(5), conn.read_exact(&mut first))
            .await
            .expect("first response timed out")
            .unwrap();
        assert!(first.ends_with(b"r01"));

        conn.write_all(b"GET /two HTTP/1.1\r\nHost: 127.0.0.1:47800\r\n\r\n")
            .await
            .unwrap();
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), conn.read_to_end(&mut rest))
            .await
            .expect("second response timed out")
            .unwrap();
        assert!(rest.ends_with(b"r02"));

        let sent: Vec<u8> = seen.lock().unwrap().concat();
        let sent_text = String::from_utf8_lossy(&sent);
        assert!(
            !sent_text.contains("Host: 127.0.0.1"),
            "second request kept local Host header: {sent_text}"
        );
        assert_eq!(
            sent_text.matches("Host: fritz.repeater").count(),
            2,
            "{sent_text}"
        );

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), run).await;
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_local_client_does_not_freeze_other_streams() {
        let (url, _, server) = ws_server(move |_, mut ws| async move {
            let _ = ws.send(ready_frame()).await;
            let mut slow_sid: Option<String> = None;
            while let Some(Ok(msg)) = ws.next().await {
                let Message::Text(text) = msg else { continue };
                let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                if frame["kind"] != "data" {
                    continue;
                }
                let sid = frame["stream_id"].as_str().unwrap().to_string();
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(frame["data_base64"].as_str().unwrap())
                    .unwrap();
                if decoded.starts_with(b"SLOW") {
                    slow_sid = Some(sid.clone());
                    let big = base64::engine::general_purpose::STANDARD.encode(vec![b'z'; 65_536]);
                    for _ in 0..200 {
                        let reply = serde_json::json!({
                            "kind": "data",
                            "tunnel_id": "tn1",
                            "stream_id": sid,
                            "data_base64": big
                        });
                        if ws.send(Message::text(reply.to_string())).await.is_err() {
                            return;
                        }
                    }
                } else if decoded.starts_with(b"FAST") {
                    assert_ne!(slow_sid.as_deref(), Some(sid.as_str()));
                    let body = base64::engine::general_purpose::STANDARD.encode(b"fast-ok");
                    let reply = serde_json::json!({
                        "kind": "data",
                        "tunnel_id": "tn1",
                        "stream_id": sid,
                        "data_base64": body
                    });
                    let _ = ws.send(Message::text(reply.to_string())).await;
                    let close = serde_json::json!({
                        "kind": "stream_close",
                        "tunnel_id": "tn1",
                        "stream_id": sid,
                        "reason": "eof"
                    });
                    let _ = ws.send(Message::text(close.to_string())).await;
                }
            }
        })
        .await;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = CancellationToken::new();
        let run = tokio::spawn(run_sessions(
            opts(""),
            url,
            listener,
            addr.port(),
            cancel.clone(),
        ));

        let mut slow_conn = TcpStream::connect(addr).await.unwrap();
        slow_conn.write_all(b"SLOW").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let mut fast_conn = TcpStream::connect(addr).await.unwrap();
        fast_conn.write_all(b"FAST").await.unwrap();
        let mut got = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), fast_conn.read_to_end(&mut got))
            .await
            .expect("fast stream stalled behind slow client")
            .unwrap();
        assert_eq!(got, b"fast-ok");

        drop(slow_conn);
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), run).await;
        server.abort();
    }

    #[test]
    fn accept_backoff_doubles_and_caps() {
        use crate::cmd::tunnel_client::next_accept_backoff;
        assert_eq!(
            next_accept_backoff(Duration::from_millis(50)),
            Duration::from_millis(100)
        );
        assert_eq!(
            next_accept_backoff(Duration::from_millis(600)),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn http_host_rewriter_handles_bodies_pipelining_chunked_and_upgrade() {
        use crate::cmd::tunnel_http::HttpHostRewriter;

        let mut rewriter = HttpHostRewriter::new("router.lan".to_string());
        let pipelined = concat!(
            "POST /a HTTP/1.1\r\nHost: 127.0.0.1:80\r\nContent-Length: 5\r\n\r\nhello",
            "GET /b HTTP/1.1\r\nHost: 127.0.0.1:80\r\n\r\n",
        );
        let out = rewriter.push(pipelined.as_bytes());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                "POST /a HTTP/1.1\r\nHost: router.lan\r\nContent-Length: 5\r\n\r\nhello",
                "GET /b HTTP/1.1\r\nHost: router.lan\r\n\r\n",
            )
        );

        let mut ws_rewriter = HttpHostRewriter::new("router.lan".to_string());
        let ws_req = concat!(
            "GET /ws HTTP/1.1\r\nHost: 127.0.0.1:80\r\n",
            "Connection: Upgrade\r\nUpgrade: websocket\r\n\r\nFRAME"
        );
        let ws_out = ws_rewriter.push(ws_req.as_bytes());
        assert_eq!(
            String::from_utf8(ws_out).unwrap(),
            concat!(
                "GET /ws HTTP/1.1\r\nHost: router.lan\r\n",
                "Connection: Upgrade\r\nUpgrade: websocket\r\n\r\nFRAME"
            )
        );

        let mut chunked = HttpHostRewriter::new("router.lan".to_string());
        let chunked_req = concat!(
            "POST /up HTTP/1.1\r\nHost: 127.0.0.1:80\r\n",
            "Transfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n0\r\n\r\n"
        );
        let chunked_out = String::from_utf8(chunked.push(chunked_req.as_bytes())).unwrap();
        assert!(chunked_out.contains("Host: router.lan\r\n"));
        assert!(chunked_out.contains("Connection: close\r\n"));
    }
}

use super::tunnel_http::HttpHostRewriter;
use super::tunnel_session::LoopEnd;
use super::tunnel_session::WsSink;
use super::tunnel_session::WsSource;
use super::tunnel_session::close_text;
use super::tunnel_session::inflate;
use super::tunnel_session::panic_text;
use super::tunnel_wire::WireFrame;
use crate::zwire::{Packer, Unpacker};
use base64::Engine;
use futures_util::{FutureExt, SinkExt, StreamExt};
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

const MAX_CLIENT_STREAMS: usize = 256;
const CLIENT_STREAM_QUEUE_DEPTH: usize = 256;
const MAX_CLIENT_QUEUED_BYTES: usize = 8 * 1024 * 1024;
const CLIENT_WRITE_DEADLINE: Duration = Duration::from_secs(30);
const HALF_CLOSE_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const ACCEPT_RETRY_MIN: Duration = Duration::from_millis(50);
const ACCEPT_RETRY_MAX: Duration = Duration::from_secs(1);

enum WriterCommand {
    Data(Vec<u8>),
    Close,
}

#[derive(Clone)]
struct StreamEntry {
    writer_tx: mpsc::Sender<WriterCommand>,
    queued_bytes: Arc<AtomicUsize>,
    local_eof: CancellationToken,
    read_cancel: CancellationToken,
    write_cancel: CancellationToken,
}

pub(super) struct TunnelClient {
    sink: tokio::sync::Mutex<Option<(WsSink, Option<Packer>)>>,
    http_host: String,
    streams: Mutex<HashMap<String, StreamEntry>>,
}

pub(super) fn next_accept_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(ACCEPT_RETRY_MAX)
}

impl TunnelClient {
    pub(super) fn new(sink: WsSink, zip: Option<Packer>, http_host: String) -> TunnelClient {
        TunnelClient {
            sink: tokio::sync::Mutex::new(Some((sink, zip))),
            http_host,
            streams: Mutex::new(HashMap::new()),
        }
    }

    fn streams(&self) -> std::sync::MutexGuard<'_, HashMap<String, StreamEntry>> {
        self.streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) async fn accept_loop(
        self: Arc<Self>,
        session: CancellationToken,
        listener: Arc<tokio::net::TcpListener>,
    ) {
        let mut backoff = ACCEPT_RETRY_MIN;
        loop {
            let accepted = tokio::select! {
                () = session.cancelled() => return,
                result = listener.accept() => result,
            };
            let conn = match accepted {
                Ok((stream, _)) => {
                    backoff = ACCEPT_RETRY_MIN;
                    stream
                }
                Err(err) => {
                    if session.is_cancelled() {
                        return;
                    }
                    tracing::warn!("tunnel-client accept error (retrying): {err}");
                    tokio::select! {
                        () = session.cancelled() => return,
                        () = tokio::time::sleep(backoff) => {}
                    }
                    backoff = next_accept_backoff(backoff);
                    continue;
                }
            };
            if self.streams().len() >= MAX_CLIENT_STREAMS {
                tracing::warn!(
                    "tunnel-client max streams ({MAX_CLIENT_STREAMS}) reached; dropping connection"
                );
                drop(conn);
                continue;
            }
            let stream_id = new_stream_id();
            let (rd, wr) = conn.into_split();
            let read_cancel = session.child_token();
            let write_cancel = session.child_token();
            let (writer_tx, writer_rx) = mpsc::channel(CLIENT_STREAM_QUEUE_DEPTH);
            let queued_bytes = Arc::new(AtomicUsize::new(0));
            let local_eof = CancellationToken::new();
            let entry = StreamEntry {
                writer_tx,
                queued_bytes: Arc::clone(&queued_bytes),
                local_eof: local_eof.clone(),
                read_cancel: read_cancel.clone(),
                write_cancel: write_cancel.clone(),
            };
            self.streams().insert(stream_id.clone(), entry);
            let mut open = WireFrame::kind("stream_open");
            open.stream_id = stream_id.clone();
            if self.send_frame(&open).await.is_err() {
                self.abort_stream(&stream_id, "stream open send failed", false);
                continue;
            }
            tokio::spawn(Arc::clone(&self).write_pump(
                stream_id.clone(),
                wr,
                writer_rx,
                queued_bytes,
                local_eof,
                write_cancel,
            ));
            tokio::spawn(Arc::clone(&self).copy_to_relay(stream_id, rd, read_cancel));
        }
    }

    pub(super) async fn read_loop(
        self: &Arc<Self>,
        session: &CancellationToken,
        source: &mut WsSource,
        unzip: &mut Option<Unpacker>,
    ) -> LoopEnd {
        loop {
            let next = tokio::select! {
                () = session.cancelled() => return LoopEnd::Cancelled,
                item = source.next() => item,
            };
            let msg = match next.map(|result| result.map(|raw_message| inflate(raw_message, unzip)))
            {
                Some(Ok(Ok(inflated))) => inflated,
                Some(Ok(Err(err))) => return LoopEnd::Failed(err),
                Some(Err(err)) => return LoopEnd::Failed(err.to_string()),
                None => return LoopEnd::Failed("EOF".to_string()),
            };
            let text = match msg {
                Message::Text(text) => text,
                Message::Close(frame) => {
                    return LoopEnd::Failed(close_text(
                        frame.map(|closed| (u16::from(closed.code), closed.reason.to_string())),
                    ));
                }
                _ => continue,
            };
            let Ok(frame) = serde_json::from_str::<WireFrame>(&text) else {
                continue;
            };
            match frame.kind.as_str() {
                "data" => {
                    let payload = match base64::engine::general_purpose::STANDARD
                        .decode(&frame.data_base64)
                    {
                        Ok(bytes) => bytes,
                        Err(err) => {
                            tracing::info!("tunnel-client decode data error: {err}");
                            continue;
                        }
                    };
                    self.enqueue_write(&frame.stream_id, payload);
                }
                "stream_close" => self.finish_stream_from_relay(&frame.stream_id, &frame.reason),
                "tunnel_closed" => {
                    crate::outln!("relay closed tunnel: {}", frame.reason);
                    return LoopEnd::ClosedByRelay;
                }
                "error" => crate::errln!("relay error: {}", frame.message),
                _ => {}
            }
        }
    }

    async fn write_pump(
        self: Arc<Self>,
        stream_id: String,
        mut wr: OwnedWriteHalf,
        mut rx: mpsc::Receiver<WriterCommand>,
        queued_bytes: Arc<AtomicUsize>,
        local_eof: CancellationToken,
        cancel: CancellationToken,
    ) {
        loop {
            let command = if local_eof.is_cancelled() {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    timed = tokio::time::timeout(HALF_CLOSE_IDLE_TIMEOUT, rx.recv()) => {
                        if let Ok(cmd) = timed {
                            cmd
                        } else {
                            self.abort_stream(&stream_id, "half-close idle timeout", true);
                            return;
                        }
                    }
                }
            } else {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    () = local_eof.cancelled() => continue,
                    cmd = rx.recv() => cmd,
                }
            };
            let Some(command) = command else {
                let _ = wr.shutdown().await;
                return;
            };
            match command {
                WriterCommand::Data(payload) => {
                    queued_bytes.fetch_sub(payload.len(), Ordering::AcqRel);
                    let written = tokio::select! {
                        () = cancel.cancelled() => return,
                        result = tokio::time::timeout(CLIENT_WRITE_DEADLINE, wr.write_all(&payload)) => result,
                    };
                    match written {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            self.abort_stream(&stream_id, &format!("write error: {err}"), true);
                            return;
                        }
                        Err(_) => {
                            self.abort_stream(&stream_id, "local write timeout", true);
                            return;
                        }
                    }
                }
                WriterCommand::Close => {
                    let _ = wr.shutdown().await;
                    return;
                }
            }
        }
    }

    async fn copy_to_relay(
        self: Arc<Self>,
        stream_id: String,
        rd: OwnedReadHalf,
        cancel: CancellationToken,
    ) {
        let task = AssertUnwindSafe(self.copy_inner(&stream_id, rd, &cancel)).catch_unwind();
        match task.await {
            Ok(CopyOutcome::LocalEof) => {
                if let Some(entry) = self.streams().get(&stream_id) {
                    entry.local_eof.cancel();
                }
            }
            Ok(CopyOutcome::Cancelled) => {}
            Ok(CopyOutcome::Failed(reason)) => {
                self.abort_stream(&stream_id, &reason, true);
            }
            Err(payload) => {
                tracing::info!(
                    "tunnel-client copy panic stream={stream_id}: {}",
                    panic_text(payload.as_ref())
                );
                self.abort_stream(&stream_id, "internal error", true);
            }
        }
    }

    async fn copy_inner(
        &self,
        stream_id: &str,
        mut rd: OwnedReadHalf,
        cancel: &CancellationToken,
    ) -> CopyOutcome {
        let mut buf = vec![0u8; 16 * 1024];
        let mut rewriter = HttpHostRewriter::new(self.http_host.clone());
        loop {
            let res = tokio::select! {
                () = cancel.cancelled() => return CopyOutcome::Cancelled,
                read_result = rd.read(&mut buf) => read_result,
            };
            match res {
                Ok(0) => {
                    let trailing = rewriter.finish();
                    if !trailing.is_empty() {
                        let mut frame = WireFrame::kind("data");
                        frame.stream_id = stream_id.to_string();
                        frame.data_base64 =
                            base64::engine::general_purpose::STANDARD.encode(&trailing);
                        if self.send_frame(&frame).await.is_err() {
                            return CopyOutcome::Failed("relay send failed".to_string());
                        }
                    }
                    return CopyOutcome::LocalEof;
                }
                Ok(read_length) => {
                    let chunk = rewriter.push(&buf[..read_length]);
                    if chunk.is_empty() {
                        continue;
                    }
                    let mut frame = WireFrame::kind("data");
                    frame.stream_id = stream_id.to_string();
                    frame.data_base64 = base64::engine::general_purpose::STANDARD.encode(&chunk);
                    if self.send_frame(&frame).await.is_err() {
                        return CopyOutcome::Failed("relay send failed".to_string());
                    }
                }
                Err(err) => {
                    tracing::info!("tunnel-client local read error stream={stream_id}: {err}");
                    let trailing = rewriter.finish();
                    if !trailing.is_empty() {
                        let mut frame = WireFrame::kind("data");
                        frame.stream_id = stream_id.to_string();
                        frame.data_base64 =
                            base64::engine::general_purpose::STANDARD.encode(&trailing);
                        let _ = self.send_frame(&frame).await;
                    }
                    return CopyOutcome::Failed(format!("local read error: {err}"));
                }
            }
        }
    }

    async fn send_frame(&self, frame: &WireFrame) -> Result<(), String> {
        let data =
            serde_json::to_string(frame).map_err(|err| format!("encode a tunnel frame: {err}"))?;
        let mut sink = self.sink.lock().await;
        match sink.as_mut() {
            Some((socket_sink, Some(packer))) => {
                let compressed = packer
                    .pack(data.as_bytes())
                    .map_err(|err| format!("compress a tunnel frame: {err}"))?;
                socket_sink
                    .send(Message::binary(compressed))
                    .await
                    .map_err(|err| format!("send a tunnel frame: {err}"))
            }
            Some((socket_sink, None)) => socket_sink
                .send(Message::text(data))
                .await
                .map_err(|err| format!("send a tunnel frame: {err}")),
            None => Err("tunnel client closed".to_string()),
        }
    }

    fn enqueue_write(self: &Arc<Self>, stream_id: &str, payload: Vec<u8>) {
        let Some(entry) = self.streams().get(stream_id).cloned() else {
            return;
        };
        let payload_len = payload.len();
        let previous = entry.queued_bytes.fetch_add(payload_len, Ordering::AcqRel);
        if previous.saturating_add(payload_len) > MAX_CLIENT_QUEUED_BYTES {
            entry.queued_bytes.fetch_sub(payload_len, Ordering::AcqRel);
            self.abort_stream(stream_id, "local write queue full", true);
            return;
        }
        match entry.writer_tx.try_send(WriterCommand::Data(payload)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => {
                entry.queued_bytes.fetch_sub(payload_len, Ordering::AcqRel);
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                entry.queued_bytes.fetch_sub(payload_len, Ordering::AcqRel);
                self.abort_stream(stream_id, "local write queue full", true);
            }
        }
    }

    fn finish_stream_from_relay(&self, stream_id: &str, reason: &str) {
        let removed = self.streams().remove(stream_id);
        if let Some(entry) = removed {
            entry.read_cancel.cancel();
            if entry.writer_tx.try_send(WriterCommand::Close).is_err() {
                entry.write_cancel.cancel();
            }
            tracing::info!("tunnel-client stream end stream={stream_id} reason={reason}");
        }
    }

    fn abort_stream(self: &Arc<Self>, stream_id: &str, reason: &str, notify_relay: bool) {
        let removed = self.streams().remove(stream_id);
        if let Some(entry) = removed {
            entry.read_cancel.cancel();
            entry.write_cancel.cancel();
            tracing::info!("tunnel-client stream end stream={stream_id} reason={reason}");
            if notify_relay {
                let mut close = WireFrame::kind("stream_close");
                close.stream_id = stream_id.to_string();
                close.reason = reason.to_string();
                let client = Arc::clone(self);
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let _ = client.send_frame(&close).await;
                    });
                }
            }
        }
    }

    pub(super) async fn shutdown(&self, reason: &str) {
        self.sink.lock().await.take();
        let entries: Vec<StreamEntry> = self.streams().drain().map(|(_, entry)| entry).collect();
        for entry in entries {
            entry.read_cancel.cancel();
            entry.write_cancel.cancel();
        }
        let _ = reason;
    }
}

enum CopyOutcome {
    LocalEof,
    Cancelled,
    Failed(String),
}

#[must_use]
pub fn new_stream_id() -> String {
    crate::util::unique_id("s")
}

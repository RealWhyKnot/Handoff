use super::tunnel::TunnelBridge;
use super::tunnel_host::join_host_port;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub const READ_CHUNK: usize = 16 * 1024;

pub const MAX_FRAME_PAYLOAD: usize = 1024 * 1024;

const _: () = assert!(MAX_FRAME_PAYLOAD >= 64 * 1024);

pub const DIAL_TIMEOUT: Duration = Duration::from_secs(5);

pub const STREAM_QUEUE_DEPTH: usize = 1024;

pub const MAX_STREAMS_PER_TUNNEL: usize = 256;

pub const MAX_STREAM_QUEUED_BYTES: usize = 8 * 1024 * 1024;

pub const WRITE_DEADLINE: Duration = Duration::from_secs(60);

pub struct TunnelState {
    pub id: String,
    pub local_port: i64,
    pub local_host: String,
    pub dial_host: String,
    pub(super) bridge: Arc<dyn TunnelBridge>,
    pub(super) done: CancellationToken,
    pub(super) inner: Mutex<StateInner>,
}

#[derive(Default)]
pub(super) struct StateInner {
    streams: HashMap<String, Arc<TunnelStream>>,
    queues: HashMap<String, StreamQueue>,
    closed: bool,
}

#[derive(Clone)]
struct StreamQueue {
    tx: mpsc::Sender<Frame>,
    cancel: CancellationToken,
    queued_bytes: Arc<AtomicUsize>,
}

struct TunnelStream {
    id: String,
    tunnel_id: String,
    cancel: CancellationToken,
    writer: Arc<tokio::sync::Mutex<Option<OwnedWriteHalf>>>,
}

pub(super) enum Frame {
    StreamOpen,
    Data(Vec<u8>),
    StreamClose(String),
}

struct QueueGuard {
    state: Arc<TunnelState>,
    stream_id: String,
    tx: mpsc::Sender<Frame>,
}

impl Drop for QueueGuard {
    fn drop(&mut self) {
        let mut inner = self.state.lock();
        if inner
            .queues
            .get(&self.stream_id)
            .is_some_and(|existing| existing.tx.same_channel(&self.tx))
        {
            inner.queues.remove(&self.stream_id);
        }
    }
}

impl TunnelState {
    fn lock(&self) -> MutexGuard<'_, StateInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn stream_count(&self) -> usize {
        self.lock().streams.len()
    }

    #[must_use]
    pub fn queue_count(&self) -> usize {
        self.lock().queues.len()
    }

    pub(super) fn has_queue(&self, stream_id: &str) -> bool {
        let inner = self.lock();
        !inner.closed && inner.queues.contains_key(stream_id)
    }

    pub fn dial_target(&self) -> String {
        join_host_port(&self.dial_host, self.local_port)
    }

    pub(super) fn enqueue(self: &Arc<Self>, stream_id: &str, frame: Frame) {
        match frame {
            Frame::StreamOpen => self.enqueue_open(stream_id),
            Frame::Data(payload) => self.enqueue_data(stream_id, payload),
            Frame::StreamClose(reason) => self.enqueue_close(stream_id, reason),
        }
    }

    fn enqueue_open(self: &Arc<Self>, stream_id: &str) {
        let tx = {
            let mut inner = self.lock();
            if inner.closed || inner.queues.contains_key(stream_id) {
                return;
            }
            if inner.queues.len() >= MAX_STREAMS_PER_TUNNEL {
                drop(inner);
                tracing::info!(
                    "tunnel stream limit reached tunnel={} stream={stream_id} limit={}",
                    self.id,
                    MAX_STREAMS_PER_TUNNEL
                );
                self.notify_stream_close(stream_id, "too many open streams");
                return;
            }
            let (tx, rx) = mpsc::channel(STREAM_QUEUE_DEPTH);
            let cancel = self.done.child_token();
            let queued_bytes = Arc::new(AtomicUsize::new(0));
            inner.queues.insert(
                stream_id.to_string(),
                StreamQueue {
                    tx: tx.clone(),
                    cancel: cancel.clone(),
                    queued_bytes: Arc::clone(&queued_bytes),
                },
            );
            drop(inner);
            tokio::spawn(Arc::clone(self).consume(
                stream_id.to_string(),
                rx,
                tx.clone(),
                cancel,
                queued_bytes,
            ));
            tx
        };
        let _ = tx.try_send(Frame::StreamOpen);
    }

    fn enqueue_data(&self, stream_id: &str, payload: Vec<u8>) {
        let queue = {
            let inner = self.lock();
            if inner.closed {
                return;
            }
            let Some(queue) = inner.queues.get(stream_id).cloned() else {
                return;
            };
            drop(inner);
            queue
        };
        let payload_len = payload.len();
        let previous = queue.queued_bytes.fetch_add(payload_len, Ordering::AcqRel);
        if previous.saturating_add(payload_len) > MAX_STREAM_QUEUED_BYTES {
            queue.queued_bytes.fetch_sub(payload_len, Ordering::AcqRel);
            self.evict_slow_stream(stream_id, &queue, "stream queue full");
            return;
        }
        match queue.tx.try_send(Frame::Data(payload)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => {
                queue.queued_bytes.fetch_sub(payload_len, Ordering::AcqRel);
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                queue.queued_bytes.fetch_sub(payload_len, Ordering::AcqRel);
                self.evict_slow_stream(stream_id, &queue, "stream queue full");
            }
        }
    }

    fn enqueue_close(&self, stream_id: &str, reason: String) {
        let queue = {
            let inner = self.lock();
            if inner.closed {
                return;
            }
            let Some(queue) = inner.queues.get(stream_id).cloned() else {
                return;
            };
            drop(inner);
            queue
        };
        match queue.tx.try_send(Frame::StreamClose(reason)) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.evict_slow_stream(stream_id, &queue, "stream queue full");
            }
        }
    }

    fn evict_slow_stream(&self, stream_id: &str, queue: &StreamQueue, reason: &'static str) {
        let removed_stream = {
            let mut inner = self.lock();
            let removed_queue = inner
                .queues
                .get(stream_id)
                .is_some_and(|existing| existing.tx.same_channel(&queue.tx));
            if !removed_queue {
                return;
            }
            inner.queues.remove(stream_id);
            inner.streams.remove(stream_id)
        };
        queue.cancel.cancel();
        if let Some(stream) = removed_stream {
            stream.close(reason);
        }
        tracing::info!(
            "tunnel slow stream closed tunnel={} stream={stream_id} reason={reason}",
            self.id
        );
        self.notify_stream_close(stream_id, reason);
    }

    fn notify_stream_close(&self, stream_id: &str, reason: &'static str) {
        let bridge = Arc::clone(&self.bridge);
        let tunnel_id = self.id.clone();
        let stream_id = stream_id.to_string();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = bridge
                    .send_tunnel_stream_close(&tunnel_id, &stream_id, reason)
                    .await;
            });
        }
    }

    async fn consume(
        self: Arc<Self>,
        stream_id: String,
        mut rx: mpsc::Receiver<Frame>,
        tx: mpsc::Sender<Frame>,
        cancel: CancellationToken,
        queued_bytes: Arc<AtomicUsize>,
    ) {
        let _guard = QueueGuard {
            state: Arc::clone(&self),
            stream_id: stream_id.clone(),
            tx,
        };
        let mut stream: Option<Arc<TunnelStream>> = None;
        loop {
            let frame = tokio::select! {
                () = cancel.cancelled() => {
                    if let Some(active) = &stream {
                        active.close("stream cancelled");
                    }
                    return;
                }
                frame = rx.recv() => frame,
            };
            let Some(frame) = frame else {
                if let Some(active) = &stream {
                    active.close("queue closed");
                }
                return;
            };
            match frame {
                Frame::StreamOpen => {
                    if stream.is_some() {
                        continue;
                    }
                    match self.dial_stream(&stream_id, &cancel).await {
                        Ok(st) => stream = Some(st),
                        Err(err) => {
                            tracing::info!(
                                "tunnel dial failed tunnel={} stream={stream_id}: {err}",
                                self.id
                            );
                            let _ = self
                                .bridge
                                .send_tunnel_stream_close(
                                    &self.id,
                                    &stream_id,
                                    &format!("dial error: {err}"),
                                )
                                .await;
                            return;
                        }
                    }
                }
                Frame::Data(payload) => {
                    queued_bytes.fetch_sub(payload.len(), Ordering::AcqRel);
                    let Some(st) = &stream else {
                        continue;
                    };
                    if let Err(err) = st.write(&payload).await {
                        tracing::info!(
                            "tunnel write failed tunnel={} stream={stream_id}: {err}",
                            self.id
                        );
                        let _ = self
                            .bridge
                            .send_tunnel_stream_close(
                                &self.id,
                                &stream_id,
                                &format!("write error: {err}"),
                            )
                            .await;
                        st.close("write error");
                        return;
                    }
                }
                Frame::StreamClose(reason) => {
                    if let Some(st) = &stream {
                        st.close(&reason);
                    }
                    return;
                }
            }
        }
    }

    async fn dial_stream(
        self: &Arc<Self>,
        stream_id: &str,
        stream_cancel: &CancellationToken,
    ) -> Result<Arc<TunnelStream>, String> {
        let target = {
            let inner = self.lock();
            if inner.closed || stream_cancel.is_cancelled() {
                return Err(format!("tunnel {} is closed", self.id));
            }
            if inner.streams.contains_key(stream_id) {
                return Err(format!("stream_id {stream_id} already open"));
            }
            drop(inner);
            self.dial_target()
        };

        let conn = tokio::select! {
            () = stream_cancel.cancelled() => {
                return Err(format!("tunnel {} closed during dial", self.id));
            }
            dialed = tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(target.as_str())) => {
                match dialed {
                    Ok(Ok(tcp)) => tcp,
                    Ok(Err(err)) => {
                        return Err(format!("dial {target}: {}", go_dial_error(&target, &err)));
                    }
                    Err(_) => {
                        return Err(format!("dial {target}: dial tcp {target}: i/o timeout"));
                    }
                }
            }
        };
        let (rd, wr) = conn.into_split();
        let stream = Arc::new(TunnelStream {
            id: stream_id.to_string(),
            tunnel_id: self.id.clone(),
            cancel: stream_cancel.clone(),
            writer: Arc::new(tokio::sync::Mutex::new(Some(wr))),
        });

        {
            let mut inner = self.lock();
            if inner.closed || stream_cancel.is_cancelled() {
                drop(inner);
                stream.cancel.cancel();
                return Err(format!("tunnel {} closed during dial", self.id));
            }
            inner
                .streams
                .insert(stream_id.to_string(), Arc::clone(&stream));
        }

        tokio::spawn(Arc::clone(self).read_pump(rd, Arc::clone(&stream)));
        tracing::info!(
            "tunnel stream open tunnel={} stream={stream_id} local={target}",
            self.id
        );
        Ok(stream)
    }

    async fn read_pump(self: Arc<Self>, mut rd: OwnedReadHalf, stream: Arc<TunnelStream>) {
        let mut buf = vec![0u8; READ_CHUNK];
        loop {
            let result = tokio::select! {
                () = stream.cancel.cancelled() => break,
                read_result = rd.read(&mut buf) => read_result,
            };
            let reason = match result {
                Ok(0) => "eof".to_string(),
                Ok(bytes_read) => {
                    if stream.cancel.is_cancelled() {
                        break;
                    }
                    if let Err(err) = self
                        .bridge
                        .send_tunnel_data(&self.id, &stream.id, &buf[..bytes_read])
                        .await
                    {
                        tracing::info!(
                            "tunnel send data failed tunnel={} stream={}: {err}",
                            self.id,
                            stream.id
                        );
                        break;
                    }
                    continue;
                }
                Err(err) => format!("read error: {}", go_io_error(&err)),
            };
            if !stream.cancel.is_cancelled() {
                let _ = self
                    .bridge
                    .send_tunnel_stream_close(&self.id, &stream.id, &reason)
                    .await;
            }
            tracing::info!(
                "tunnel stream end tunnel={} stream={} reason={reason}",
                self.id,
                stream.id
            );
            break;
        }
        {
            let mut inner = self.lock();
            if inner
                .streams
                .get(&stream.id)
                .is_some_and(|existing| Arc::ptr_eq(existing, &stream))
            {
                inner.streams.remove(&stream.id);
            }
        }
        stream.cancel.cancel();
        drop(rd);
        stream.writer.lock().await.take();
    }

    pub fn close_all(&self, reason: &str) {
        let (streams, queues): (Vec<Arc<TunnelStream>>, Vec<StreamQueue>) = {
            let mut inner = self.lock();
            inner.closed = true;
            (
                inner.streams.drain().map(|(_, stream)| stream).collect(),
                inner.queues.drain().map(|(_, queue)| queue).collect(),
            )
        };
        self.done.cancel();
        for queue in queues {
            queue.cancel.cancel();
        }
        for stream in streams {
            stream.close(reason);
        }
        tracing::info!("tunnel close tunnel={} reason={reason}", self.id);
    }
}

impl TunnelStream {
    async fn write(&self, payload: &[u8]) -> Result<(), String> {
        let write = async {
            let mut guard = self.writer.lock().await;
            match guard.as_mut() {
                Some(writer) => writer
                    .write_all(payload)
                    .await
                    .map_err(|err| go_io_error(&err)),
                None => Err("use of closed network connection".to_string()),
            }
        };
        tokio::select! {
            () = self.cancel.cancelled() => Err("use of closed network connection".to_string()),
            result = tokio::time::timeout(WRITE_DEADLINE, write) => match result {
                Ok(written) => written,
                Err(_) => Err("i/o timeout".to_string()),
            },
        }
    }

    fn close(&self, reason: &str) {
        self.cancel.cancel();
        if let Ok(mut guard) = self.writer.try_lock() {
            guard.take();
        } else {
            let writer = Arc::clone(&self.writer);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    writer.lock().await.take();
                });
            }
        }
        tracing::info!(
            "tunnel stream close tunnel={} stream={} reason={reason}",
            self.tunnel_id,
            self.id
        );
    }
}

fn strip_os_error(text: &str) -> String {
    match text.rfind(" (os error ") {
        Some(index) if text.ends_with(')') => text[..index].to_string(),
        _ => text.to_string(),
    }
}

pub(super) fn go_io_error(err: &std::io::Error) -> String {
    strip_os_error(&err.to_string())
}

fn go_dial_error(target: &str, err: &std::io::Error) -> String {
    format!("dial tcp {target}: connectex: {}", go_io_error(err))
}

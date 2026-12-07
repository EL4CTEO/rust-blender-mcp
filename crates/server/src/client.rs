//! Async, multiplexed connection to one Blender instance, over the local
//! socket or, for a remote bridge, over TCP. Both carry the same frames.

use anyhow::{Context, bail};
use bmcp_proto::{
    BridgeMsg, ClientMsg, ExecPolicy, Failure, Hello, HelloAck, InstanceFile, MAX_FRAME, Op,
    PROTO_VERSION, Reply, decode, encode, socket_name,
};
use interprocess::local_socket::tokio::{Stream, prelude::*};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

pub type Progress = mpsc::UnboundedSender<(f32, String)>;

type Reader = Box<dyn AsyncRead + Send + Unpin>;
type Writer = Box<dyn AsyncWrite + Send + Unpin>;

struct Pending {
    done: oneshot::Sender<Result<Reply, Failure>>,
    progress: Option<Progress>,
}

pub enum CallError {
    /// The connection to Blender broke.
    Transport(String),
    /// Blender answered with a failure.
    Failed(Failure),
}

pub struct Client {
    write: Arc<tokio::sync::Mutex<Writer>>,
    reader: JoinHandle<()>,
    pending: Arc<Mutex<HashMap<u64, Pending>>>,
    next: AtomicU64,
    closed: Arc<AtomicBool>,
    pub ack: HelloAck,
    pub info: InstanceFile,
    /// Address of the bridge when connected over TCP rather than locally.
    pub remote: Option<String>,
}

/// One half of a local socket shared with the other half: `&Stream` reads
/// and writes on its own.
struct LocalHalf(Arc<Stream>);

impl AsyncRead for LocalHalf {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut &*self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for LocalHalf {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut &*self.0).poll_write(cx, buf)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut &*self.0).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut &*self.0).poll_shutdown(cx)
    }
}

async fn send<T: Serialize>(w: &mut Writer, msg: &T) -> anyhow::Result<()> {
    let buf = encode(msg)?;
    write_frame(w, &buf).await?;
    Ok(())
}

async fn write_frame(w: &mut Writer, frame: &[u8]) -> std::io::Result<()> {
    w.write_all(frame).await?;
    w.flush().await
}

async fn recv<T: DeserializeOwned>(r: &mut Reader) -> anyhow::Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        bail!("frame of {len} bytes exceeds the limit");
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    Ok(decode(&body)?)
}

/// Sends Hello and waits for the bridge to accept it.
async fn handshake(
    reader: &mut Reader,
    writer: &mut Writer,
    token: &str,
    policy: ExecPolicy,
    read_only: bool,
) -> anyhow::Result<HelloAck> {
    let hello = Hello {
        proto: PROTO_VERSION,
        token: token.to_string(),
        client: format!("rust-blender-mcp {}", env!("CARGO_PKG_VERSION")),
        policy,
        read_only,
    };
    send(writer, &hello).await?;
    let ack: HelloAck = tokio::time::timeout(Duration::from_secs(5), recv(reader))
        .await
        .context("handshake timed out")??;
    if !ack.ok {
        bail!(
            "Blender refused the connection: {}",
            ack.error.unwrap_or_default()
        );
    }
    Ok(ack)
}

impl Client {
    /// Connects to a Blender on this machine through its local socket.
    pub async fn connect(
        info: InstanceFile,
        policy: ExecPolicy,
        read_only: bool,
    ) -> anyhow::Result<Arc<Self>> {
        let stream = Arc::new(Stream::connect(socket_name(&info.pipe)?).await?);
        let mut reader: Reader = Box::new(LocalHalf(stream.clone()));
        let mut writer: Writer = Box::new(LocalHalf(stream));
        let ack = handshake(&mut reader, &mut writer, &info.token, policy, read_only).await?;
        Ok(Self::spawn(reader, writer, ack, info, None))
    }

    /// Connects to a bridge listening on TCP (BMCP_TCP_LISTEN), on this
    /// machine, across the network or through an SSH tunnel.
    pub async fn connect_tcp(
        addr: &str,
        token: &str,
        policy: ExecPolicy,
        read_only: bool,
    ) -> anyhow::Result<Arc<Self>> {
        let stream = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::net::TcpStream::connect(addr),
        )
        .await
        .with_context(|| format!("connecting to {addr} timed out"))?
        .with_context(|| format!("connecting to {addr}"))?;
        stream.set_nodelay(true)?;
        let (read, write) = stream.into_split();
        let mut reader: Reader = Box::new(read);
        let mut writer: Writer = Box::new(write);
        let ack = handshake(&mut reader, &mut writer, token, policy, read_only)
            .await
            .with_context(|| format!("Blender bridge at {addr}"))?;
        let info = InstanceFile {
            pid: ack.pid,
            pipe: format!("tcp:{addr}"),
            token: token.to_string(),
            blender_version: ack.blender_version.clone(),
            bridge_version: ack.bridge_version.clone(),
            headless: ack.headless,
            started_unix: 0,
            tcp: Some(addr.to_string()),
        };
        Ok(Self::spawn(
            reader,
            writer,
            ack,
            info,
            Some(addr.to_string()),
        ))
    }

    /// Starts the reader task that routes replies to their callers.
    fn spawn(
        mut reader: Reader,
        writer: Writer,
        ack: HelloAck,
        info: InstanceFile,
        remote: Option<String>,
    ) -> Arc<Self> {
        let pending: Arc<Mutex<HashMap<u64, Pending>>> = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        let task = {
            let (pending, closed) = (pending.clone(), closed.clone());
            tokio::spawn(async move {
                loop {
                    match recv::<BridgeMsg>(&mut reader).await {
                        Ok(BridgeMsg::Progress {
                            id,
                            fraction,
                            message,
                        }) => {
                            if let Some(p) = pending
                                .lock()
                                .unwrap()
                                .get(&id)
                                .and_then(|p| p.progress.clone())
                            {
                                let _ = p.send((fraction, message));
                            }
                        }
                        Ok(BridgeMsg::Done { id, result }) => {
                            if let Some(p) = pending.lock().unwrap().remove(&id) {
                                let _ = p.done.send(result);
                            }
                        }
                        Err(_) => break,
                    }
                }
                closed.store(true, Ordering::SeqCst);
                // Dropping the senders wakes every waiter with a transport error.
                pending.lock().unwrap().clear();
            })
        };
        Arc::new(Self {
            write: Arc::new(tokio::sync::Mutex::new(writer)),
            reader: task,
            pending,
            next: AtomicU64::new(1),
            closed,
            ack,
            info,
            remote,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    async fn write_frame(&self, w: &mut Writer, frame: &[u8]) {
        if !self.is_closed()
            && !matches!(
                tokio::time::timeout(Duration::from_secs(30), write_frame(w, frame)).await,
                Ok(Ok(()))
            )
        {
            self.closed.store(true, Ordering::SeqCst);
            self.reader.abort();
            self.pending.lock().unwrap().clear();
        }
    }

    /// Sends one operation and waits for its result. Dropping the returned
    /// future cancels the operation inside Blender.
    pub async fn call(
        self: &Arc<Self>,
        op: Op,
        progress: Option<Progress>,
    ) -> Result<Reply, CallError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let frame = encode(&ClientMsg::Request { id, op }).map_err(|e| {
            CallError::Failed(Failure::new(bmcp_proto::FailKind::Invalid, e.to_string()))
        })?;
        let write = self.write.clone().lock_owned().await;
        let (done, wait) = oneshot::channel();
        {
            let mut pending = self.pending.lock().unwrap();
            if self.is_closed() {
                return Err(CallError::Transport(
                    "connection to Blender is closed".into(),
                ));
            }
            pending.insert(id, Pending { done, progress });
        }
        // Once the first byte has been written, finish the frame even if
        // the MCP caller cancels. Its Cancel frame follows under the same lock.
        let client = self.clone();
        tokio::spawn(async move {
            let mut write = write;
            client.write_frame(&mut write, &frame).await;
        });
        let mut guard = CancelOnDrop {
            client: self.clone(),
            id,
            armed: true,
        };
        let result = wait.await;
        guard.armed = false;
        match result {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(failure)) => Err(CallError::Failed(failure)),
            Err(_) => Err(CallError::Transport(
                "Blender closed the connection (it may have quit or crashed)".into(),
            )),
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

struct CancelOnDrop {
    client: Arc<Client>,
    id: u64,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if !self.armed
            || self
                .client
                .pending
                .lock()
                .unwrap()
                .remove(&self.id)
                .is_none()
        {
            return;
        }
        let (client, id) = (self.client.clone(), self.id);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let mut write = client.write.lock().await;
                if let Ok(frame) = encode(&ClientMsg::Cancel { id }) {
                    client.write_frame(&mut write, &frame).await;
                }
            });
        }
    }
}

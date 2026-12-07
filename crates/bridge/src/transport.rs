//! Local-socket listener, plus an optional TCP listener (BMCP_TCP_LISTEN)
//! speaking the same framing and token handshake. Reader threads never touch
//! Python: they only push jobs on a queue that the main thread drains.

use bmcp_proto::{
    BridgeMsg, ClientMsg, ExecPolicy, Hello, HelloAck, Op, PROTO_VERSION, TCP_LISTEN_ENV,
    read_frame, socket_name, write_frame,
};
use crossbeam_channel::{Receiver, Sender};
use interprocess::local_socket::{ListenerOptions, Stream, prelude::*};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A client connection over either transport.
pub enum Wire {
    Local(Stream),
    Tcp(TcpStream),
}

impl Read for &Wire {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match *self {
            Wire::Local(s) => (&*s).read(buf),
            Wire::Tcp(s) => (&*s).read(buf),
        }
    }
}

impl Write for &Wire {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match *self {
            Wire::Local(s) => (&*s).write(buf),
            Wire::Tcp(s) => (&*s).write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match *self {
            Wire::Local(s) => (&*s).flush(),
            Wire::Tcp(s) => (&*s).flush(),
        }
    }
}

/// A TCP peer has this long to authenticate before it is dropped.
const TCP_HELLO_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Conn {
    pub id: u64,
    stream: Arc<Wire>,
    write: Mutex<()>,
    pub policy: ExecPolicy,
    pub read_only: bool,
    alive: AtomicBool,
}

impl Conn {
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub fn send(&self, msg: &BridgeMsg) {
        if !self.alive.load(Ordering::Relaxed) {
            return;
        }
        let _guard = self.write.lock().unwrap_or_else(|p| p.into_inner());
        if write_frame(&mut &*self.stream, msg).is_err() {
            self.alive.store(false, Ordering::Relaxed);
        }
    }

    pub fn progress(&self, id: u64, fraction: f32, message: impl Into<String>) {
        self.send(&BridgeMsg::Progress {
            id,
            fraction,
            message: message.into(),
        });
    }
}

pub struct Job {
    /// When the request came off the socket.
    pub queued: Instant,
    pub id: u64,
    pub op: Op,
    pub conn: Arc<Conn>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct JobKey {
    pub conn: u64,
    pub id: u64,
}

#[derive(Default)]
struct Jobs {
    /// Keys the main thread has yet to pick up, with their cancellation flags.
    queued: HashMap<JobKey, bool>,
    running: Option<JobKey>,
}

pub struct Shared {
    pub token: String,
    pub pipe: String,
    /// Bound address of the TCP listener, when enabled.
    pub tcp: Option<SocketAddr>,
    pub blender_version: String,
    pub headless: bool,
    queue: Sender<Job>,
    pub shutdown: AtomicBool,
    pub connections: AtomicUsize,
    pub ever_connected: AtomicBool,
    pub last_disconnect: Mutex<Option<Instant>>,
    jobs: Mutex<Jobs>,
    /// True once the running job was asked to stop; native loops poll it.
    pub cancel: AtomicBool,
    next_conn: AtomicU64,
}

impl Shared {
    fn enqueue(&self, job: Job) -> bool {
        let key = JobKey {
            conn: job.conn.id,
            id: job.id,
        };
        let mut jobs = crate::runtime::lock(&self.jobs);
        jobs.queued.insert(key, false);
        if self.queue.send(job).is_err() {
            jobs.queued.remove(&key);
            return false;
        }
        true
    }

    // The main thread calls these with the GIL released. An interrupt holds
    // the same lock while acquiring the GIL, so it cannot reach the next job.
    pub fn begin(&self, key: JobKey, conn: &Conn) -> bool {
        let mut jobs = crate::runtime::lock(&self.jobs);
        if jobs.queued.remove(&key).unwrap_or(true) || !conn.is_alive() {
            return false;
        }
        self.cancel.store(false, Ordering::SeqCst);
        jobs.running = Some(key);
        true
    }

    pub fn finish(&self) {
        crate::runtime::lock(&self.jobs).running = None;
    }

    pub fn interrupt(&self, key: JobKey, cancelled: bool) {
        let mut jobs = crate::runtime::lock(&self.jobs);
        if jobs.running == Some(key) {
            if cancelled {
                self.cancel.store(true, Ordering::SeqCst);
            }
            crate::runtime::raise_interrupt();
        } else if cancelled && let Some(flag) = jobs.queued.get_mut(&key) {
            *flag = true;
        }
    }
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("os rng");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub struct Started {
    pub shared: Arc<Shared>,
    pub rx: Receiver<Job>,
}

/// Binds the TCP listener asked for by BMCP_TCP_LISTEN, if any.
fn tcp_listener() -> io::Result<Option<TcpListener>> {
    let Some(addr) = std::env::var(TCP_LISTEN_ENV)
        .ok()
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
    else {
        return Ok(None);
    };
    let listener = TcpListener::bind(&addr).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("{TCP_LISTEN_ENV}: cannot listen on {addr}: {e}"),
        )
    })?;
    let bound = listener.local_addr()?;
    if !bound.ip().is_loopback() {
        eprintln!(
            "rust-blender-mcp bridge: listening on {bound} beyond this machine; the token is the only protection and travels unencrypted, prefer an SSH tunnel to a loopback address"
        );
    }
    Ok(Some(listener))
}

/// Accepts connections forever, one thread each, until shutdown.
fn accept_loop<S>(
    sh: Arc<Shared>,
    incoming: impl Iterator<Item = io::Result<S>>,
    wrap: fn(S) -> io::Result<Wire>,
) {
    for incoming in incoming {
        if sh.shutdown.load(Ordering::Relaxed) {
            break;
        }
        let Ok(wire) = incoming.and_then(wrap) else {
            continue;
        };
        let sh = sh.clone();
        let _ = std::thread::Builder::new()
            .name("bmcp-conn".into())
            .spawn(move || {
                if let Err(e) = serve(wire, sh) {
                    eprintln!("rust-blender-mcp bridge: connection error: {e}");
                }
            });
    }
}

fn wrap_tcp(stream: TcpStream) -> io::Result<Wire> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(TCP_HELLO_TIMEOUT))?;
    Ok(Wire::Tcp(stream))
}

pub fn start(blender_version: String, headless: bool) -> io::Result<Started> {
    let pipe = format!("bmcp-{}-{}", std::process::id(), random_hex(6));
    let tcp = tcp_listener()?;
    let listener = ListenerOptions::new()
        .name(socket_name(&pipe)?)
        .create_sync()?;
    let (queue, rx) = crossbeam_channel::unbounded();
    let shared = Arc::new(Shared {
        token: random_hex(32),
        pipe,
        tcp: match &tcp {
            Some(l) => Some(l.local_addr()?),
            None => None,
        },
        blender_version,
        headless,
        queue,
        shutdown: AtomicBool::new(false),
        connections: AtomicUsize::new(0),
        ever_connected: AtomicBool::new(false),
        last_disconnect: Mutex::new(None),
        jobs: Mutex::new(Jobs::default()),
        cancel: AtomicBool::new(false),
        next_conn: AtomicU64::new(1),
    });
    let sh = shared.clone();
    std::thread::Builder::new()
        .name("bmcp-accept".into())
        .spawn(move || accept_loop(sh, listener.incoming(), |s| Ok(Wire::Local(s))))?;
    if let Some(tcp) = tcp {
        let sh = shared.clone();
        std::thread::Builder::new()
            .name("bmcp-accept-tcp".into())
            .spawn(move || accept_loop(sh, tcp.incoming(), wrap_tcp))?;
    }
    Ok(Started { shared, rx })
}

/// Unblocks the accept loops after the shutdown flag is set.
pub fn poke(shared: &Shared) {
    if let Ok(name) = socket_name(&shared.pipe) {
        let _ = Stream::connect(name);
    }
    if let Some(mut addr) = shared.tcp {
        if addr.ip().is_unspecified() {
            addr.set_ip(match addr {
                SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
                SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
            });
        }
        let _ = TcpStream::connect_timeout(&addr, Duration::from_secs(1));
    }
}

fn serve(stream: Wire, sh: Arc<Shared>) -> Result<(), bmcp_proto::ProtoError> {
    let hello: Hello = read_frame(&mut &stream)?;
    let error = if hello.proto != PROTO_VERSION {
        Some(format!(
            "protocol mismatch: bridge speaks v{PROTO_VERSION}, client v{}; reinstall the extension",
            hello.proto
        ))
    } else if !constant_time_eq(hello.token.as_bytes(), sh.token.as_bytes()) {
        Some("bad token".to_string())
    } else {
        None
    };
    let ok = error.is_none();
    write_frame(
        &mut &stream,
        &HelloAck {
            ok,
            error,
            blender_version: sh.blender_version.clone(),
            bridge_version: env!("CARGO_PKG_VERSION").into(),
            headless: sh.headless,
            pid: std::process::id(),
        },
    )?;
    if !ok {
        return Ok(());
    }
    if let Wire::Tcp(tcp) = &stream {
        // Authenticated: requests may now be far apart.
        tcp.set_read_timeout(None)?;
    }
    let stream = Arc::new(stream);
    let mut rx = &*stream;
    let conn = Arc::new(Conn {
        id: sh.next_conn.fetch_add(1, Ordering::Relaxed),
        stream: stream.clone(),
        write: Mutex::new(()),
        policy: hello.policy,
        read_only: hello.read_only,
        alive: AtomicBool::new(true),
    });
    sh.connections.fetch_add(1, Ordering::SeqCst);
    sh.ever_connected.store(true, Ordering::SeqCst);

    loop {
        match read_frame::<_, ClientMsg>(&mut rx) {
            Ok(ClientMsg::Request { id, op }) => {
                if !sh.enqueue(Job {
                    queued: Instant::now(),
                    id,
                    op,
                    conn: conn.clone(),
                }) {
                    break;
                }
            }
            Ok(ClientMsg::Cancel { id }) => {
                let key = JobKey { conn: conn.id, id };
                sh.interrupt(key, true);
            }
            Err(_) => break,
        }
    }
    conn.alive.store(false, Ordering::Relaxed);
    sh.connections.fetch_sub(1, Ordering::SeqCst);
    *sh.last_disconnect.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
    Ok(())
}

//! Localhost MCP Streamable HTTP transport powered by rmcp's
//! `StreamableHttpService` over hyper HTTP/1.1.

use crate::sessions::{Sessions, discover};
use crate::tools::BlenderServer;
use anyhow::{Context, anyhow, bail};
use bytes::Bytes;
use http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_EXPOSE_HEADERS, AUTHORIZATION, CONTENT_TYPE, ORIGIN, VARY, WWW_AUTHENTICATE,
};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024 * 1024;
const SSE_KEEP_ALIVE: Duration = Duration::from_secs(15);
const ALLOWED_METHODS: &str = "GET, POST, DELETE, OPTIONS";
const ALLOWED_HEADERS: &str = "Content-Type, Accept, Authorization, X-Auth-Token, Mcp-Session-Id, MCP-Protocol-Version, Last-Event-ID";
const EXPOSED_HEADERS: &str = "Mcp-Session-Id, MCP-Protocol-Version";
const LOOPBACK_ORIGINS: &[&str] = &[
    "http://localhost:*",
    "http://127.0.0.1:*",
    "http://[::1]:*",
    "https://localhost:*",
    "https://127.0.0.1:*",
    "https://[::1]:*",
];

/// Where the listener binds unless told otherwise.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8765";

#[derive(Clone, Debug)]
pub struct HttpConfig {
    pub listen: String,
    pub auth_token: Option<String>,
    pub allow_non_loopback: bool,
    /// Bind a free port instead when `listen` is already taken.
    pub fallback_ephemeral: bool,
    /// Shut down when stdin closes, so a parent that dies takes the listener with it.
    pub exit_on_stdin_eof: bool,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            listen: DEFAULT_LISTEN.into(),
            auth_token: None,
            allow_non_loopback: false,
            fallback_ephemeral: false,
            exit_on_stdin_eof: false,
        }
    }
}

struct HttpCtx {
    service: StreamableHttpService<BlenderServer, LocalSessionManager>,
    auth_token: Option<String>,
    allow_non_loopback: bool,
}

struct EndpointRecord(PathBuf);

impl Drop for EndpointRecord {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Normalizes an unspecified bind address (`0.0.0.0` / `::`) to a connectable
/// loopback address and returns `(connect_addr, mcp_url)`.
pub fn local_url(addr: SocketAddr) -> (SocketAddr, String) {
    let connect_ip = match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    let connect_addr = SocketAddr::new(connect_ip, addr.port());
    (connect_addr, format!("http://{connect_addr}/mcp"))
}

pub struct BoundServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    target_pid: Option<u32>,
    endpoint_record: Option<EndpointRecord>,
    ctx: Arc<HttpCtx>,
    ct: CancellationToken,
}

impl BoundServer {
    #[cfg(test)]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.ct.clone()
    }

    /// Writes a discovery record under `http_endpoints_dir()` so Blender's
    /// sidebar panel can show and copy this server's URL. Removed on drop.
    pub fn publish(self) -> Self {
        let dir = bmcp_proto::http_endpoints_dir();
        self.publish_to(&dir)
    }

    fn publish_to(mut self, dir: &Path) -> Self {
        let (connect_addr, url) = local_url(self.local_addr);
        let pid = std::process::id();
        let record = bmcp_proto::HttpEndpointFile {
            pid,
            addr: connect_addr.to_string(),
            url,
            started_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            target_pid: self.target_pid,
        };
        let path = dir.join(format!("{pid}-{}.json", self.local_addr.port()));
        let part = path.with_extension("json.part");
        let written = std::fs::create_dir_all(dir)
            .and_then(|_| {
                let bytes = serde_json::to_vec_pretty(&record)
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                std::fs::write(&part, bytes)
            })
            .and_then(|_| std::fs::rename(&part, &path));
        match written {
            Ok(()) => self.endpoint_record = Some(EndpointRecord(path)),
            Err(err) => {
                let _ = std::fs::remove_file(&part);
                eprintln!(
                    "rust-blender-mcp warning: failed to publish HTTP endpoint record {}: {err}",
                    path.display()
                );
            }
        }
        self
    }

    /// The start-up line printed by `http` and by `--http`.
    pub fn banner(&self) -> String {
        let (connect_addr, url) = local_url(self.local_addr);
        format!(
            "rust-blender-mcp Streamable HTTP listening on {url} (health: http://{connect_addr}/health{})",
            if self.ctx.auth_token.is_some() {
                ", auth: bearer token"
            } else {
                ""
            }
        )
    }

    pub async fn run(self) -> anyhow::Result<()> {
        let mut conns = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = self.ct.cancelled() => break,
                accepted = self.listener.accept() => {
                    let stream = match accepted {
                        Ok((stream, _)) => stream,
                        Err(err) => {
                            // A client that hung up before it was accepted (common on
                            // Windows) or a briefly exhausted resource must not end the server.
                            eprintln!("rust-blender-mcp warning: accepting an HTTP connection failed: {err}");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            continue;
                        }
                    };
                    let _ = stream.set_nodelay(true);
                    let io = TokioIo::new(stream);
                    let ctx = self.ctx.clone();
                    let ct = self.ct.clone();
                    conns.spawn(async move {
                        let svc = service_fn(move |req| handle_request(req, ctx.clone()));
                        let conn = http1::Builder::new().serve_connection(io, svc);
                        tokio::pin!(conn);
                        tokio::select! {
                            _ = ct.cancelled() => {
                                conn.as_mut().graceful_shutdown();
                                let _ = conn.await;
                            }
                            _ = &mut conn => {}
                        }
                    });
                    while conns.try_join_next().is_some() {}
                }
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while conns.join_next().await.is_some() {}
        })
        .await;
        Ok(())
    }
}

pub async fn bind(sessions: Arc<Sessions>, config: HttpConfig) -> anyhow::Result<BoundServer> {
    let addr = resolve_bind_addr(&config.listen).await?;
    if !config.allow_non_loopback && !addr.ip().is_loopback() {
        bail!(
            "refusing to bind HTTP server to non-loopback address {addr}; use 127.0.0.1:<port> or pass --allow-non-loopback"
        );
    }
    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err)
            if err.kind() == std::io::ErrorKind::AddrInUse
                && config.fallback_ephemeral
                && addr.port() != 0 =>
        {
            let fallback = SocketAddr::new(addr.ip(), 0);
            TcpListener::bind(fallback)
                .await
                .with_context(|| format!("binding HTTP server on fallback {fallback}"))?
        }
        Err(err) => {
            return Err(err).with_context(|| format!("binding HTTP server on {addr}"));
        }
    };
    let local_addr = listener.local_addr().context("reading bound address")?;

    let ct = CancellationToken::new();
    let mut server_cfg = StreamableHttpServerConfig::default()
        .with_sse_keep_alive(Some(SSE_KEEP_ALIVE))
        .with_legacy_session_mode(true)
        .with_cancellation_token(ct.clone())
        .with_max_request_body_bytes(MAX_REQUEST_BODY_BYTES);
    server_cfg = if config.allow_non_loopback {
        server_cfg.disable_allowed_hosts().disable_allowed_origins()
    } else {
        server_cfg.with_allowed_origins(LOOPBACK_ORIGINS.iter().copied())
    };

    let target_pid = sessions.cfg.pid;
    let service = StreamableHttpService::new(
        move || Ok(BlenderServer::new(sessions.clone())),
        Arc::new(LocalSessionManager::default()),
        server_cfg,
    );
    let ctx = Arc::new(HttpCtx {
        service,
        auth_token: config.auth_token,
        allow_non_loopback: config.allow_non_loopback,
    });
    Ok(BoundServer {
        listener,
        local_addr,
        target_pid,
        endpoint_record: None,
        ctx,
        ct,
    })
}

pub async fn serve(sessions: Arc<Sessions>, config: HttpConfig) -> anyhow::Result<()> {
    let exit_on_stdin_eof = config.exit_on_stdin_eof;
    let bound = bind(sessions, config).await?.publish();
    let ct = bound.cancellation_token();
    eprintln!("{}", bound.banner());
    let signal_ct = ct.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal_ct.cancel();
        }
    });
    if exit_on_stdin_eof {
        let eof_ct = ct.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut stdin = tokio::io::stdin();
            let mut buf = [0u8; 64];
            loop {
                match stdin.read(&mut buf).await {
                    Ok(0) | Err(_) => {
                        eof_ct.cancel();
                        break;
                    }
                    Ok(_) => {}
                }
            }
        });
    }
    bound.run().await
}

async fn resolve_bind_addr(listen: &str) -> anyhow::Result<SocketAddr> {
    if let Ok(addr) = listen.parse::<SocketAddr>() {
        return Ok(addr);
    }
    tokio::net::lookup_host(listen)
        .await
        .with_context(|| format!("resolving listen address '{listen}'"))?
        .next()
        .ok_or_else(|| anyhow!("listen address '{listen}' did not resolve to any socket address"))
}

fn json_response(status: StatusCode, body: Value) -> Response<BoxBody<Bytes, Infallible>> {
    let bytes = serde_json::to_vec(&body).unwrap_or_default();
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(bytes)).boxed())
        .expect("valid response")
}

fn apply_cors(
    resp: &mut Response<BoxBody<Bytes, Infallible>>,
    origin: Option<&HeaderValue>,
    include_exposed: bool,
) {
    let headers = resp.headers_mut();
    if let Some(origin) = origin {
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
        headers.insert(VARY, HeaderValue::from_static("Origin"));
    }
    if include_exposed {
        headers.insert(
            ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static(EXPOSED_HEADERS),
        );
    }
}

async fn handle_request(
    req: Request<Incoming>,
    ctx: Arc<HttpCtx>,
) -> Result<Response<BoxBody<Bytes, Infallible>>, Infallible> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let origin = req.headers().get(ORIGIN).cloned();

    let origin_allowed = origin_allowed(origin.as_ref(), ctx.allow_non_loopback);

    if method == Method::OPTIONS && matches!(path.as_str(), "/" | "/mcp" | "/health") {
        if !origin_allowed {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({"error": "Origin not allowed."}),
            ));
        }
        let mut resp = Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header(ACCESS_CONTROL_ALLOW_METHODS, ALLOWED_METHODS)
            .header(ACCESS_CONTROL_ALLOW_HEADERS, ALLOWED_HEADERS)
            .body(Full::new(Bytes::new()).boxed())
            .expect("valid response");
        apply_cors(&mut resp, origin.as_ref(), true);
        return Ok(resp);
    }

    if method == Method::GET && matches!(path.as_str(), "/" | "/health") {
        let mut resp = json_response(
            StatusCode::OK,
            json!({
                "status": "ok",
                "server": "rust-blender-mcp",
                "version": env!("CARGO_PKG_VERSION"),
                "endpoint": "/mcp",
                "instances": discover().len(),
            }),
        );
        if origin_allowed {
            apply_cors(&mut resp, origin.as_ref(), false);
        }
        return Ok(resp);
    }

    let is_mcp_route =
        path == "/mcp" || (path == "/" && matches!(method, Method::POST | Method::DELETE));
    if !is_mcp_route {
        return Ok(json_response(
            StatusCode::NOT_FOUND,
            json!({"error": "Not found."}),
        ));
    }

    if let Some(expected) = ctx.auth_token.as_deref()
        && !check_auth(req.headers(), expected)
    {
        let mut resp = json_response(
            StatusCode::UNAUTHORIZED,
            json!({"error": "Missing or invalid authentication token."}),
        );
        resp.headers_mut()
            .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        if origin_allowed {
            apply_cors(&mut resp, origin.as_ref(), false);
        }
        return Ok(resp);
    }

    let mut resp = ctx.service.handle(req).await;
    if origin.is_some() && origin_allowed && resp.status() != StatusCode::FORBIDDEN {
        apply_cors(&mut resp, origin.as_ref(), true);
    }
    Ok(resp)
}

/// Whether a request's `Origin` may be served. A header that is present but
/// not readable text is refused, like any other foreign origin.
fn origin_allowed(origin: Option<&HeaderValue>, allow_non_loopback: bool) -> bool {
    origin.is_none_or(|value| allow_non_loopback || value.to_str().is_ok_and(is_loopback_origin))
}

fn check_auth(headers: &HeaderMap, expected: &str) -> bool {
    if let Some(auth) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        let mut parts = auth.splitn(2, char::is_whitespace);
        if let (Some(scheme), Some(token)) = (parts.next(), parts.next())
            && scheme.eq_ignore_ascii_case("bearer")
            && ct_eq(token.trim(), expected)
        {
            return true;
        }
    }
    if let Some(token) = headers.get("x-auth-token").and_then(|v| v.to_str().ok())
        && ct_eq(token.trim(), expected)
    {
        return true;
    }
    false
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (&x, &y)| acc | (x ^ y)) == 0
}

fn is_loopback_origin(origin: &str) -> bool {
    let Some((scheme, authority)) = origin.split_once("://") else {
        return false;
    };
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return false;
    }
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "::1"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::AssetKeys;
    use crate::sessions::Config;
    use bmcp_proto::ExecPolicy;
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    fn test_sessions() -> Arc<Sessions> {
        Arc::new(Sessions::new(Config {
            policy: ExecPolicy::Guarded,
            read_only: false,
            blender: None,
            pid: None,
            factory_startup: false,
            remote: None,
            tcp_listen: None,
            asset_keys: AssetKeys::default(),
        }))
    }

    fn decode_chunked(mut raw: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(pos) = raw.windows(2).position(|w| w == b"\r\n") {
            let line = std::str::from_utf8(&raw[..pos]).unwrap_or("");
            let size =
                usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
            raw = &raw[pos + 2..];
            if size == 0 || raw.len() < size {
                break;
            }
            out.extend_from_slice(&raw[..size]);
            raw = &raw[size..];
            if raw.starts_with(b"\r\n") {
                raw = &raw[2..];
            }
        }
        out
    }

    async fn raw_http(addr: SocketAddr, request: &str) -> (u16, HashMap<String, String>, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf);
        let (head, body_raw) = text.split_once("\r\n\r\n").unwrap();
        let mut lines = head.lines();
        let status: u16 = lines
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let body_bytes = if headers
            .get("transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
        {
            let head_len = text.find("\r\n\r\n").unwrap() + 4;
            decode_chunked(&buf[head_len..])
        } else {
            body_raw.as_bytes().to_vec()
        };
        (status, headers, String::from_utf8_lossy(&body_bytes).into())
    }

    fn parse_mcp_json(headers: &HashMap<String, String>, body: &str) -> Value {
        if headers
            .get("content-type")
            .is_some_and(|ct| ct.contains("text/event-stream"))
        {
            let data = body
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(str::trim)
                .find(|line| !line.is_empty())
                .expect("SSE response contains data line");
            serde_json::from_str(data).unwrap()
        } else {
            serde_json::from_str(body).unwrap()
        }
    }

    #[test]
    fn loopback_origin_validation() {
        let origin = |scheme: &str, authority: &str| format!("{scheme}://{authority}");
        assert!(is_loopback_origin(&origin("http", "localhost:3000")));
        assert!(is_loopback_origin(&origin("http", "127.0.0.1:5173")));
        assert!(is_loopback_origin(&origin("https", "[::1]:8443")));
        assert!(!is_loopback_origin(&origin("http", "192.168.1.10:3000")));
        assert!(!is_loopback_origin(&origin("ftp", "localhost:21")));
        assert!(!is_loopback_origin("null"));
    }

    #[test]
    fn unreadable_or_foreign_origin_is_refused() {
        let value = |bytes: &[u8]| HeaderValue::from_bytes(bytes).unwrap();
        assert!(origin_allowed(None, false));
        assert!(origin_allowed(
            Some(&value(b"http://localhost:3000")),
            false
        ));
        assert!(!origin_allowed(
            Some(&value(b"https://evil.example")),
            false
        ));
        assert!(!origin_allowed(
            Some(&value(b"http://localhost\xff")),
            false
        ));
        assert!(origin_allowed(Some(&value(b"https://evil.example")), true));
    }

    #[tokio::test]
    async fn refuses_non_loopback_by_default() {
        let res = bind(
            test_sessions(),
            HttpConfig {
                listen: "0.0.0.0:0".into(),
                ..Default::default()
            },
        )
        .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn health_and_streamable_http_session_flow() {
        let bound = bind(
            test_sessions(),
            HttpConfig {
                listen: "127.0.0.1:0".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let addr = bound.local_addr();
        let ct = bound.cancellation_token();
        let handle = tokio::spawn(bound.run());

        // 1. Health check
        let (status, _, body) = raw_http(
            addr,
            &format!("GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert_eq!(status, 200);
        let health: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(health["status"], "ok");
        assert_eq!(health["server"], "rust-blender-mcp");
        assert_eq!(health["endpoint"], "/mcp");

        // 2. Initialize stateful session
        let init_body = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}
            }
        }))
        .unwrap();
        let (status, headers, body) = raw_http(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{init_body}",
                init_body.len()
            ),
        )
        .await;
        assert_eq!(status, 200, "init body: {body}");
        let sid = headers.get("mcp-session-id").expect("session id").clone();
        let init_reply = parse_mcp_json(&headers, &body);
        assert_eq!(init_reply["id"], 1);
        assert_eq!(
            init_reply["result"]["serverInfo"]["name"],
            "rust-blender-mcp"
        );

        // 3. Send notifications/initialized -> 202 Accepted
        let notif_body = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let (status, _, _) = raw_http(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json, text/event-stream\r\nMcp-Session-Id: {sid}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{notif_body}",
                notif_body.len()
            ),
        )
        .await;
        assert_eq!(status, 202);

        // 4. tools/list on the stateful session
        let list_body = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
        let (status, headers, body) = raw_http(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json, text/event-stream\r\nMcp-Session-Id: {sid}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{list_body}",
                list_body.len()
            ),
        )
        .await;
        assert_eq!(status, 200, "tools/list body: {body}");
        let list_reply = parse_mcp_json(&headers, &body);
        assert_eq!(list_reply["id"], 2);
        let tools = list_reply["result"]["tools"]
            .as_array()
            .expect("tools array");
        assert!(tools.iter().any(|t| t["name"] == "scene"));

        // 5. Close stateful session (rmcp answers 202 Accepted)
        let (status, _, _) = raw_http(
            addr,
            &format!("DELETE /mcp HTTP/1.1\r\nHost: {addr}\r\nMcp-Session-Id: {sid}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert_eq!(status, 202);

        ct.cancel();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn enforces_bearer_token_and_origin_and_host_validation() {
        let bound = bind(
            test_sessions(),
            HttpConfig {
                listen: "127.0.0.1:0".into(),
                auth_token: Some("secret-token".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let addr = bound.local_addr();
        let ct = bound.cancellation_token();
        let handle = tokio::spawn(bound.run());

        let init_body = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}
            }
        }))
        .unwrap();

        // Missing token -> 401
        let (status, _, _) = raw_http(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{init_body}",
                init_body.len()
            ),
        )
        .await;
        assert_eq!(status, 401);

        // Bearer token -> 200
        let (status, headers, _) = raw_http(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer secret-token\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{init_body}",
                init_body.len()
            ),
        )
        .await;
        assert_eq!(status, 200);
        if let Some(sid) = headers.get("mcp-session-id") {
            let _ = raw_http(
                addr,
                &format!("DELETE /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer secret-token\r\nMcp-Session-Id: {sid}\r\nConnection: close\r\n\r\n"),
            )
            .await;
        }

        // X-Auth-Token -> 200
        let (status, _, _) = raw_http(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nX-Auth-Token: secret-token\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{init_body}",
                init_body.len()
            ),
        )
        .await;
        assert_eq!(status, 200);

        // External Origin -> 403
        let (status, _, _) = raw_http(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer secret-token\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{init_body}",
                init_body.len()
            ),
        )
        .await;
        assert_eq!(status, 403);

        // External Host -> 403
        let (status, _, _) = raw_http(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: evil.example\r\nAuthorization: Bearer secret-token\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{init_body}",
                init_body.len()
            ),
        )
        .await;
        assert_eq!(status, 403);

        ct.cancel();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn cors_preflight_allows_loopback_and_rejects_external() {
        let bound = bind(
            test_sessions(),
            HttpConfig {
                listen: "127.0.0.1:0".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let addr = bound.local_addr();
        let ct = bound.cancellation_token();
        let handle = tokio::spawn(bound.run());

        let (status, headers, _) = raw_http(
            addr,
            &format!(
                "OPTIONS /mcp HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://localhost:3000\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status, 204);
        assert_eq!(
            headers
                .get("access-control-allow-origin")
                .map(String::as_str),
            Some("http://localhost:3000")
        );

        let (status, _, _) = raw_http(
            addr,
            &format!(
                "OPTIONS /mcp HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(status, 403);

        ct.cancel();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn publish_writes_normalized_url_and_removes_on_drop() {
        let dir = std::env::temp_dir().join(format!("bmcp_http_publish_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let (connect_v4, url_v4) = local_url("0.0.0.0:8765".parse().unwrap());
        assert_eq!(connect_v4.to_string(), "127.0.0.1:8765");
        assert_eq!(url_v4, "http://127.0.0.1:8765/mcp");

        let (connect_v6, url_v6) = local_url("[::]:8765".parse().unwrap());
        assert_eq!(connect_v6.to_string(), "[::1]:8765");
        assert_eq!(url_v6, "http://[::1]:8765/mcp");

        let bound = bind(
            test_sessions(),
            HttpConfig {
                listen: "127.0.0.1:0".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .publish_to(&dir);
        let addr = bound.local_addr();
        let file_path = dir.join(format!("{}-{}.json", std::process::id(), addr.port()));
        let saved: bmcp_proto::HttpEndpointFile =
            serde_json::from_slice(&std::fs::read(&file_path).unwrap()).unwrap();
        assert_eq!(saved.addr, addr.to_string());
        assert_eq!(saved.url, format!("http://{addr}/mcp"));
        assert_eq!(saved.pid, std::process::id());
        assert_eq!(saved.target_pid, None);

        drop(bound);
        assert!(!file_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fallback_ephemeral_binds_free_port_when_busy() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let busy_addr = occupied.local_addr().unwrap();

        let bound = bind(
            test_sessions(),
            HttpConfig {
                listen: busy_addr.to_string(),
                fallback_ephemeral: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_ne!(bound.local_addr().port(), busy_addr.port());
        assert!(bound.local_addr().ip().is_loopback());
    }
}

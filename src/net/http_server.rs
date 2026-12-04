use std::{fmt::Write as _, future::Future, pin::Pin, sync::Arc, time::Duration};

use anyhow::Result;
use async_net::{TcpListener, TcpStream};
use async_tungstenite::{
    WebSocketStream,
    tungstenite::{
        handshake::derive_accept_key,
        protocol::{Role, WebSocketConfig},
    },
};
use bytes::Bytes;
use futures_rustls::TlsAcceptor;
use futures_util::{
    AsyncReadExt, AsyncWriteExt, Stream,
    future::{Either, select},
    stream::{FuturesUnordered, StreamExt},
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use rustls::ServerConfig;

use crate::{
    net::{
        AsyncStream,
        http_client::{find_crlf, find_header_end},
    },
    rt::{self, CancelToken},
};

const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_HEADERS: usize = 100;

pub type WsSocket = WebSocketStream<AsyncStream>;
pub type WsUpgradeFn = Box<dyn FnOnce(WsSocket) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

pub struct HttpReq {
    pub method: Method,
    pub uri: Uri,
    pub headers: HeaderMap,
    pub body: Bytes,
}

pub struct HttpResp {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub upgrade: Option<(WebSocketConfig, WsUpgradeFn)>,
}

impl HttpResp {
    pub fn empty(status: StatusCode) -> Self {
        Self {
            status,
            headers: HeaderMap::new(),
            body: Bytes::new(),
            upgrade: None,
        }
    }

    pub fn text(status: StatusCode, body: impl Into<String>) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        Self {
            status,
            headers,
            body: Bytes::from(body.into()),
            upgrade: None,
        }
    }

    pub fn html(body: &'static str) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        Self {
            status: StatusCode::OK,
            headers,
            body: Bytes::from_static(body.as_bytes()),
            upgrade: None,
        }
    }

    pub fn json<T: serde::Serialize>(status: StatusCode, value: &T) -> Self {
        let Ok(body) = serde_json::to_vec(value) else {
            return Self::empty(StatusCode::INTERNAL_SERVER_ERROR);
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        Self {
            status,
            headers,
            body: Bytes::from(body),
            upgrade: None,
        }
    }

    pub fn bytes(status: StatusCode, content_type: &'static str, body: impl Into<Bytes>) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
        Self {
            status,
            headers,
            body: body.into(),
            upgrade: None,
        }
    }

    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.insert(name, value);
        self
    }

    pub fn websocket<F, Fut>(req: &HttpReq, config: WebSocketConfig, handler: F) -> Self
    where
        F: FnOnce(WsSocket) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let key = req
            .headers
            .get("sec-websocket-key")
            .and_then(|v| v.to_str().ok());
        let upgrade_hdr = req
            .headers
            .get(header::UPGRADE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
        let Some(key) = key.filter(|_| upgrade_hdr) else {
            return Self::text(
                StatusCode::BAD_REQUEST,
                "Invalid WebSocket upgrade request.",
            );
        };
        let accept = derive_accept_key(key.as_bytes());
        let Ok(accept_header) = HeaderValue::from_str(&accept) else {
            return Self::text(
                StatusCode::BAD_REQUEST,
                "Invalid WebSocket upgrade request.",
            );
        };
        let mut headers = HeaderMap::new();
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
        headers.insert(
            HeaderName::from_static("sec-websocket-accept"),
            accept_header,
        );
        Self {
            status: StatusCode::SWITCHING_PROTOCOLS,
            headers,
            body: Bytes::new(),
            upgrade: Some((config, Box::new(move |ws| Box::pin(handler(ws))))),
        }
    }
}

pub type BodyLimitFn = Arc<dyn Fn(&Method, &str) -> usize + Send + Sync>;

pub struct ServerOptions {
    pub tls: Option<Arc<ServerConfig>>,
    pub max_body_for: BodyLimitFn,
    pub request_timeout: Option<Duration>,
}

impl ServerOptions {
    pub fn plain(default_limit: usize) -> Self {
        Self {
            tls: None,
            max_body_for: Arc::new(move |_, _| default_limit),
            request_timeout: None,
        }
    }
}

pub async fn serve<H, Fut>(
    scheduler: arty::task::Scheduler,
    listener: TcpListener,
    options: ServerOptions,
    shutdown: CancelToken,
    handler: H,
) -> Result<()>
where
    H: Fn(HttpReq) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = HttpResp> + Send + 'static,
{
    let handler = Arc::new(handler);
    let tls_acceptor = options.tls.map(TlsAcceptor::from);
    let max_body_for = options.max_body_for;
    let request_timeout = options.request_timeout;
    let mut conns = FuturesUnordered::new();

    loop {
        let accepted = {
            let accept = listener.accept();
            let cancelled = shutdown.cancelled();
            futures_util::pin_mut!(accept, cancelled);
            match select(accept, cancelled).await {
                Either::Left((res, _)) => Some(res),
                Either::Right(((), _)) => None,
            }
        };

        // Reap finished connection tasks opportunistically.
        while let Some(Some(_)) =
            futures_util::future::poll_fn(|cx| match std::pin::Pin::new(&mut conns).poll_next(cx) {
                std::task::Poll::Ready(item) => std::task::Poll::Ready(Some(item)),
                std::task::Poll::Pending => std::task::Poll::Ready(None),
            })
            .await
        {}

        let Some(accepted) = accepted else {
            break;
        };
        let Ok((tcp, _peer)) = accepted else {
            continue;
        };
        let _ = tcp.set_nodelay(true);
        let handler = handler.clone();
        let tls_acceptor = tls_acceptor.clone();
        let max_body_for = max_body_for.clone();
        let conn_stop = shutdown.clone();
        let handle = scheduler.spawn(move |_| async move {
            handle_connection(
                tcp,
                tls_acceptor,
                max_body_for,
                request_timeout,
                conn_stop,
                handler,
            )
            .await;
        });
        conns.push(handle);
    }

    // Drain active connection tasks cleanly on shutdown.
    let drain = async { while conns.next().await.is_some() {} };
    let _ = rt::timeout(Duration::from_secs(5), drain).await;
    Ok(())
}

async fn handle_connection<H, Fut>(
    tcp: TcpStream,
    tls_acceptor: Option<TlsAcceptor>,
    max_body_for: BodyLimitFn,
    request_timeout: Option<Duration>,
    shutdown: CancelToken,
    handler: Arc<H>,
) where
    H: Fn(HttpReq) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = HttpResp> + Send + 'static,
{
    let mut stream = match tls_acceptor {
        Some(acceptor) => match rt::timeout(Duration::from_secs(5), acceptor.accept(tcp)).await {
            Ok(Ok(tls)) => AsyncStream::ServerTls(Box::new(tls)),
            _ => return,
        },
        None => AsyncStream::Plain(tcp),
    };

    let mut read_buf = Vec::with_capacity(4096);
    loop {
        let req = match read_request(&mut stream, &mut read_buf, &max_body_for, &shutdown).await {
            ReadReq::Ok { req, keep_alive } => (*req, keep_alive),
            ReadReq::Closed => return,
            ReadReq::Error(status, msg) => {
                let _ = write_response(&mut stream, &HttpResp::text(status, msg), false).await;
                // Half-close and drain unread request bytes briefly so the kernel sends FIN
                // instead of RST while the client reads the 413/4xx response (RFC 9112 §9.6).
                let _ = stream.close().await;
                let _ = rt::timeout(Duration::from_millis(200), async {
                    let mut sink = [0u8; 4096];
                    let mut drained = 0usize;
                    while drained < 256 * 1024 {
                        match stream.read(&mut sink).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => drained += n,
                        }
                    }
                })
                .await;
                return;
            }
        };
        let (req, client_keep_alive) = req;

        let mut resp = match request_timeout {
            Some(limit) => match rt::timeout(limit, handler(req)).await {
                Ok(resp) => resp,
                Err(_) => HttpResp::text(StatusCode::GATEWAY_TIMEOUT, "request timed out"),
            },
            None => handler(req).await,
        };

        if resp.status == StatusCode::SWITCHING_PROTOCOLS
            && let Some((ws_cfg, on_upgrade)) = resp.upgrade.take()
        {
            if write_upgrade_response(&mut stream, &resp).await.is_err() {
                return;
            }
            let ws = WebSocketStream::from_raw_socket(stream, Role::Server, Some(ws_cfg)).await;
            on_upgrade(ws).await;
            return;
        }

        let keep_alive = client_keep_alive && !shutdown.is_cancelled();
        if write_response(&mut stream, &resp, keep_alive)
            .await
            .is_err()
        {
            return;
        }
        if !keep_alive {
            return;
        }
    }
}

enum ReadReq {
    Ok { req: Box<HttpReq>, keep_alive: bool },
    Closed,
    Error(StatusCode, &'static str),
}

async fn read_request(
    stream: &mut AsyncStream,
    buf: &mut Vec<u8>,
    max_body_for: &BodyLimitFn,
    shutdown: &CancelToken,
) -> ReadReq {
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_header_end(buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return ReadReq::Error(
                StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
                "headers too large",
            );
        }
        let read_fut = stream.read(&mut tmp);
        let cancelled = shutdown.cancelled();
        futures_util::pin_mut!(read_fut, cancelled);
        match select(read_fut, cancelled).await {
            Either::Left((Ok(0), _)) => return ReadReq::Closed,
            Either::Left((Ok(n), _)) => buf.extend_from_slice(&tmp[..n]),
            Either::Left((Err(_), _)) | Either::Right(((), _)) => return ReadReq::Closed,
        }
    };

    let (method, uri, headers, keep_alive, content_length, chunked, expect_continue, body_start) = {
        let mut storage = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut parsed = httparse::Request::new(&mut storage);
        let body_start = match parsed.parse(&buf[..header_end]) {
            Ok(httparse::Status::Complete(n)) => n,
            _ => return ReadReq::Error(StatusCode::BAD_REQUEST, "malformed HTTP request"),
        };
        let Ok(method) = parsed.method.unwrap_or("").parse::<Method>() else {
            return ReadReq::Error(StatusCode::BAD_REQUEST, "invalid HTTP method");
        };
        let Ok(uri) = parsed.path.unwrap_or("").parse::<Uri>() else {
            return ReadReq::Error(StatusCode::BAD_REQUEST, "invalid request URI");
        };
        let mut headers = HeaderMap::new();
        for h in parsed.headers {
            let Ok(name) = HeaderName::from_bytes(h.name.as_bytes()) else {
                return ReadReq::Error(StatusCode::BAD_REQUEST, "invalid header name");
            };
            let Ok(val) = HeaderValue::from_bytes(h.value) else {
                return ReadReq::Error(StatusCode::BAD_REQUEST, "invalid header value");
            };
            headers.append(name, val);
        }
        let http11 = parsed.version == Some(1);
        let conn = headers
            .get(header::CONNECTION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let keep_alive = if http11 {
            !conn.eq_ignore_ascii_case("close")
        } else {
            conn.eq_ignore_ascii_case("keep-alive")
        };
        let chunked = headers
            .get(header::TRANSFER_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(',')
                    .any(|p| p.trim().eq_ignore_ascii_case("chunked"))
            });
        let content_length = match headers.get(header::CONTENT_LENGTH) {
            Some(v) => match v.to_str().ok().and_then(|s| s.trim().parse::<usize>().ok()) {
                Some(n) => Some(n),
                None => return ReadReq::Error(StatusCode::BAD_REQUEST, "invalid content-length"),
            },
            None => None,
        };
        let expect_continue = headers
            .get(header::EXPECT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"));
        (
            method,
            uri,
            headers,
            keep_alive,
            content_length,
            chunked,
            expect_continue,
            body_start,
        )
    };

    buf.drain(..body_start);
    let max_body = max_body_for(&method, uri.path());

    if let Some(len) = content_length
        && len > max_body
    {
        return ReadReq::Error(StatusCode::PAYLOAD_TOO_LARGE, "request body too large");
    }

    if expect_continue
        && stream
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .await
            .is_err()
    {
        return ReadReq::Closed;
    }

    let body = if chunked {
        match read_chunked_request_body(stream, buf, max_body).await {
            Ok(b) => b,
            Err(status) => return ReadReq::Error(status, "invalid or oversized chunked body"),
        }
    } else if let Some(len) = content_length {
        while buf.len() < len {
            let need = (len - buf.len()).min(tmp.len());
            match stream.read(&mut tmp[..need]).await {
                Ok(0) | Err(_) => return ReadReq::Closed,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
            }
        }
        let body_bytes: Vec<u8> = buf.drain(..len).collect();
        Bytes::from(body_bytes)
    } else {
        Bytes::new()
    };

    ReadReq::Ok {
        req: Box::new(HttpReq {
            method,
            uri,
            headers,
            body,
        }),
        keep_alive,
    }
}

async fn read_chunked_request_body(
    stream: &mut AsyncStream,
    buf: &mut Vec<u8>,
    max_body: usize,
) -> std::result::Result<Bytes, StatusCode> {
    let mut out = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let line_end = loop {
            if let Some(pos) = find_crlf(buf) {
                break pos;
            }
            if buf.len() > 4096 {
                return Err(StatusCode::BAD_REQUEST);
            }
            match stream.read(&mut tmp).await {
                Ok(0) | Err(_) => return Err(StatusCode::BAD_REQUEST),
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
            }
        };
        let line = std::str::from_utf8(&buf[..line_end]).map_err(|_| StatusCode::BAD_REQUEST)?;
        let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        buf.drain(..line_end + 2);
        if size == 0 {
            // Drain trailer lines until empty line
            loop {
                if let Some(pos) = find_crlf(buf) {
                    buf.drain(..pos + 2);
                    if pos == 0 {
                        return Ok(Bytes::from(out));
                    }
                    continue;
                }
                match stream.read(&mut tmp).await {
                    Ok(0) | Err(_) => return Ok(Bytes::from(out)),
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                }
            }
        }
        if out.len().saturating_add(size) > max_body {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        while buf.len() < size + 2 {
            match stream.read(&mut tmp).await {
                Ok(0) | Err(_) => return Err(StatusCode::BAD_REQUEST),
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
            }
        }
        out.extend_from_slice(&buf[..size]);
        if &buf[size..size + 2] != b"\r\n" {
            return Err(StatusCode::BAD_REQUEST);
        }
        buf.drain(..size + 2);
    }
}

async fn write_response(
    stream: &mut AsyncStream,
    resp: &HttpResp,
    keep_alive: bool,
) -> std::io::Result<()> {
    let reason = resp.status.canonical_reason().unwrap_or("");
    let mut head = String::with_capacity(256);
    let _ = write!(head, "HTTP/1.1 {} {reason}\r\n", resp.status.as_u16());
    for (name, value) in &resp.headers {
        if *name == header::CONTENT_LENGTH || *name == header::CONNECTION {
            continue;
        }
        if let Ok(v) = value.to_str() {
            let _ = write!(head, "{name}: {v}\r\n");
        }
    }
    let _ = write!(head, "content-length: {}\r\n", resp.body.len());
    let _ = write!(
        head,
        "connection: {}\r\n\r\n",
        if keep_alive { "keep-alive" } else { "close" }
    );
    stream.write_all(head.as_bytes()).await?;
    if !resp.body.is_empty() {
        stream.write_all(&resp.body).await?;
    }
    stream.flush().await
}

async fn write_upgrade_response(stream: &mut AsyncStream, resp: &HttpResp) -> std::io::Result<()> {
    let reason = resp
        .status
        .canonical_reason()
        .unwrap_or("Switching Protocols");
    let mut head = String::with_capacity(256);
    let _ = write!(head, "HTTP/1.1 {} {reason}\r\n", resp.status.as_u16());
    for (name, value) in &resp.headers {
        if let Ok(v) = value.to_str() {
            let _ = write!(head, "{name}: {v}\r\n");
        }
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await
}

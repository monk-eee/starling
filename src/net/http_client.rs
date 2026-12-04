use std::{fmt::Write as _, io, sync::Arc, time::Duration};

use async_lock::Mutex as AsyncMutex;
use async_net::TcpStream;
use bytesbuf::{BytesView, mem::GlobalPool};
use fetch::{
    HttpBodyBuilder, HttpClient, HttpError, HttpRequest, HttpResponse, HttpResponseBuilder,
    custom::{CustomContext, CustomDeps, Isolation, create_builder},
};
use futures_rustls::TlsConnector;
use futures_util::{AsyncReadExt, AsyncWriteExt, stream};
use http::{HeaderName, HeaderValue, StatusCode, header};
use layered::Service;
use rustls::ClientConfig;
use thread_aware::{Unaware, unaware};
use tick::runtime::InactiveClock;

use crate::{
    net::{AsyncStream, server_name_for_host},
    rt,
};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_HEADERS: usize = 128;

#[derive(Clone)]
pub struct ClientOptions {
    pub tls: Option<Arc<ClientConfig>>,
    pub connect_timeout: Duration,
    pub max_body_bytes: usize,
    pub max_error_body_bytes: usize,
}

impl ClientOptions {
    pub fn plaintext(connect_timeout: Duration, max_body_bytes: usize) -> Self {
        Self {
            tls: None,
            connect_timeout,
            max_body_bytes,
            max_error_body_bytes: 0,
        }
    }

    pub fn with_tls(
        tls: Arc<ClientConfig>,
        connect_timeout: Duration,
        max_body_bytes: usize,
    ) -> Self {
        Self {
            tls: Some(tls),
            connect_timeout,
            max_body_bytes,
            max_error_body_bytes: 0,
        }
    }
}

/// Build an Oxidizer `fetch::HttpClient` using a minimal dispatch-only pipeline and Starling's
/// native Tokio-free HTTP/1.1 + rustls transport (no retries, redirects, proxies, cache, or
/// automatic telemetry).
pub fn build_fetch_client(options: ClientOptions) -> HttpClient {
    let (clock, _driver) = InactiveClock::new_isolated().activate(std::task::Waker::noop().clone());
    let deps = CustomDeps {
        clock,
        memory: GlobalPool::new().into(),
        extras: unaware(Arc::new(options)),
    };
    create_builder(
        "arty",
        "starling-http1",
        |ctx: CustomContext<Unaware<Arc<ClientOptions>>>| NativeHttpHandler {
            body_builder: ctx.body_builder,
            options: ctx.extras.into_inner(),
            pool: Arc::new(AsyncMutex::new(None)),
        },
        Isolation::Shared,
        deps,
    )
    .insecure_allow_http()
    .minimal_pipeline()
    .build()
}

struct PooledConn {
    key: (String, String, u16),
    stream: AsyncStream,
}

struct NativeHttpHandler {
    body_builder: HttpBodyBuilder,
    options: Arc<ClientOptions>,
    pool: Arc<AsyncMutex<Option<PooledConn>>>,
}

impl Service<HttpRequest> for NativeHttpHandler {
    type Out = fetch::Result<HttpResponse>;

    async fn execute(&self, request: HttpRequest) -> Self::Out {
        let (parts, body) = request.into_parts();
        let req_bytes = body.into_bytes().await?;
        let req_payload = req_bytes.to_bytes();

        let scheme = parts
            .uri
            .scheme_str()
            .ok_or_else(|| io_err("missing URI scheme"))?
            .to_owned();
        if scheme != "http" && scheme != "https" {
            return Err(io_err("unsupported URI scheme"));
        }
        let authority = parts
            .uri
            .authority()
            .ok_or_else(|| io_err("missing URI authority"))?;
        let host = authority.host().to_owned();
        let default_port = if scheme == "https" { 443 } else { 80 };
        let port = authority.port_u16().unwrap_or(default_port);
        let path_and_query = parts
            .uri
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or("/");

        let host_header = if port == default_port {
            host.clone()
        } else {
            format!("{host}:{port}")
        };

        let mut head = String::with_capacity(256);
        let _ = write!(head, "{} {path_and_query} HTTP/1.1\r\n", parts.method);
        if !parts.headers.contains_key(header::HOST) {
            let _ = write!(head, "host: {host_header}\r\n");
        }
        if !parts.headers.contains_key(header::CONTENT_LENGTH) {
            let _ = write!(head, "content-length: {}\r\n", req_payload.len());
        }
        if !parts.headers.contains_key(header::CONNECTION) {
            head.push_str("connection: keep-alive\r\n");
        }
        for (name, value) in &parts.headers {
            let value_str = value
                .to_str()
                .map_err(|_| io_err("non-ASCII request header"))?;
            let _ = write!(head, "{name}: {value_str}\r\n");
        }
        head.push_str("\r\n");

        let conn_key = (scheme.clone(), host.clone(), port);
        let pooled = {
            let mut guard = self.pool.lock().await;
            match guard.take() {
                Some(conn) if conn.key == conn_key => Some(conn.stream),
                _ => None,
            }
        };

        // Never retry an already-transmitted request; only open a fresh connection if a cached
        // keep-alive socket was closed by the peer before the new request could be written.
        let mut stream = if let Some(mut existing) = pooled {
            if write_request(&mut existing, head.as_bytes(), &req_payload)
                .await
                .is_ok()
            {
                existing
            } else {
                let mut fresh = connect(&scheme, &host, port, &self.options).await?;
                write_request(&mut fresh, head.as_bytes(), &req_payload).await?;
                fresh
            }
        } else {
            let mut fresh = connect(&scheme, &host, port, &self.options).await?;
            write_request(&mut fresh, head.as_bytes(), &req_payload).await?;
            fresh
        };

        let (status, resp_headers, leftover) = read_response_head(&mut stream).await?;
        let keep_alive = !resp_headers
            .get(header::CONNECTION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("close"));
        let is_chunked = resp_headers
            .get(header::TRANSFER_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case("chunked"))
            });
        let content_length = resp_headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<usize>().ok());
        let is_sse = resp_headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .is_some_and(|ct| ct.trim().eq_ignore_ascii_case("text/event-stream"))
            });

        let no_body = parts.method == http::Method::HEAD
            || status.is_informational()
            || status == StatusCode::NO_CONTENT
            || status == StatusCode::NOT_MODIFIED;

        let mut builder = HttpResponseBuilder::new(&self.body_builder).status(status);
        for (name, value) in &resp_headers {
            builder = builder.header(name.clone(), value.clone());
        }

        if no_body {
            if keep_alive && leftover.is_empty() {
                *self.pool.lock().await = Some(PooledConn {
                    key: conn_key,
                    stream,
                });
            }
            return builder.body(self.body_builder.empty()).build();
        }

        if !status.is_success() && self.options.max_error_body_bytes == 0 {
            // Discard error response body without buffering unbounded untrusted data.
            return builder.body(self.body_builder.empty()).build();
        }

        if is_sse && status.is_success() {
            let body_builder = self.body_builder.clone();
            let state = SseStreamState {
                stream,
                buf: leftover,
                chunked: is_chunked,
                remaining: content_length,
                chunk_left: 0,
                done: false,
                body_builder,
            };
            let s = stream::unfold(state, next_stream_chunk);
            return builder.body(self.body_builder.stream(s)).build();
        }

        let max_bytes = if status.is_success() {
            self.options.max_body_bytes
        } else {
            self.options.max_error_body_bytes
        };

        let (body_bytes, reusable) =
            read_full_body(&mut stream, leftover, is_chunked, content_length, max_bytes).await?;

        if keep_alive && reusable {
            *self.pool.lock().await = Some(PooledConn {
                key: conn_key,
                stream,
            });
        }

        let body = self.body_builder.slice(&body_bytes);
        builder.body(body).build()
    }
}

fn io_err(msg: &str) -> HttpError {
    HttpError::from(io::Error::other(msg))
}

async fn connect(
    scheme: &str,
    host: &str,
    port: u16,
    options: &ClientOptions,
) -> fetch::Result<AsyncStream> {
    let bare_host = host.trim_start_matches('[').trim_end_matches(']');
    let tcp = rt::timeout(
        options.connect_timeout,
        TcpStream::connect((bare_host, port)),
    )
    .await
    .map_err(|_| HttpError::from(io::Error::new(io::ErrorKind::TimedOut, "connect timeout")))?
    .map_err(HttpError::from)?;
    let _ = tcp.set_nodelay(true);

    if scheme == "https" {
        let tls_cfg = options
            .tls
            .as_ref()
            .ok_or_else(|| io_err("HTTPS requested on a plaintext-only client"))?;
        let connector = TlsConnector::from(tls_cfg.clone());
        let server_name = server_name_for_host(host).map_err(|e| io_err(&e.to_string()))?;
        let tls = rt::timeout(options.connect_timeout, connector.connect(server_name, tcp))
            .await
            .map_err(|_| {
                HttpError::from(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "TLS handshake timeout",
                ))
            })?
            .map_err(HttpError::from)?;
        Ok(AsyncStream::ClientTls(Box::new(tls)))
    } else {
        Ok(AsyncStream::Plain(tcp))
    }
}

async fn write_request(stream: &mut AsyncStream, head: &[u8], body: &[u8]) -> fetch::Result<()> {
    stream.write_all(head).await.map_err(HttpError::from)?;
    if !body.is_empty() {
        stream.write_all(body).await.map_err(HttpError::from)?;
    }
    stream.flush().await.map_err(HttpError::from)?;
    Ok(())
}

async fn read_response_head(
    stream: &mut AsyncStream,
) -> fetch::Result<(StatusCode, http::HeaderMap, Vec<u8>)> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(pos) = find_header_end(&buf) {
            let mut headers_storage = [httparse::EMPTY_HEADER; MAX_HEADERS];
            let mut parsed = httparse::Response::new(&mut headers_storage);
            let status = parsed
                .parse(&buf[..pos])
                .map_err(|_| io_err("malformed HTTP response headers"))?;
            let body_offset = match status {
                httparse::Status::Complete(n) => n,
                httparse::Status::Partial => {
                    return Err(io_err("incomplete HTTP response headers"));
                }
            };
            let code = StatusCode::from_u16(
                parsed
                    .code
                    .ok_or_else(|| io_err("missing HTTP response status code"))?,
            )
            .map_err(|_| io_err("invalid HTTP status code"))?;
            let mut map = http::HeaderMap::new();
            for h in parsed.headers {
                let name = HeaderName::from_bytes(h.name.as_bytes())
                    .map_err(|_| io_err("invalid response header name"))?;
                let value = HeaderValue::from_bytes(h.value)
                    .map_err(|_| io_err("invalid response header value"))?;
                map.append(name, value);
            }
            let leftover = buf[body_offset..].to_vec();
            return Ok((code, map, leftover));
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(io_err("HTTP response headers exceed limit"));
        }
        let n = stream.read(&mut tmp).await.map_err(HttpError::from)?;
        if n == 0 {
            return Err(HttpError::from(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before response headers",
            )));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

pub(crate) fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

async fn read_full_body(
    stream: &mut AsyncStream,
    mut buf: Vec<u8>,
    chunked: bool,
    content_length: Option<usize>,
    max_bytes: usize,
) -> fetch::Result<(Vec<u8>, bool)> {
    if chunked {
        let mut out = Vec::new();
        let mut cursor = 0usize;
        let mut tmp = [0u8; 8192];
        loop {
            // Read chunk size line
            let line_end = loop {
                if let Some(rel) = find_crlf(&buf[cursor..]) {
                    break cursor + rel;
                }
                if buf.len() - cursor > 4096 {
                    return Err(io_err("chunk header line too long"));
                }
                let n = stream.read(&mut tmp).await.map_err(HttpError::from)?;
                if n == 0 {
                    return Err(io_err("unexpected EOF in chunked body"));
                }
                buf.extend_from_slice(&tmp[..n]);
            };
            let line = std::str::from_utf8(&buf[cursor..line_end])
                .map_err(|_| io_err("invalid chunk header"))?;
            let size_hex = line.split(';').next().unwrap_or("").trim();
            let chunk_size =
                usize::from_str_radix(size_hex, 16).map_err(|_| io_err("invalid chunk size"))?;
            cursor = line_end + 2;

            if chunk_size == 0 {
                // Consume trailing headers until empty line (\r\n)
                loop {
                    if let Some(rel) = find_crlf(&buf[cursor..]) {
                        cursor += rel + 2;
                        if rel == 0 {
                            return Ok((out, cursor == buf.len()));
                        }
                        continue;
                    }
                    let n = stream.read(&mut tmp).await.map_err(HttpError::from)?;
                    if n == 0 {
                        return Ok((out, false));
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
            }

            if out.len().saturating_add(chunk_size) > max_bytes {
                return Err(io_err("HTTP response body exceeds size limit"));
            }

            while buf.len() - cursor < chunk_size + 2 {
                let n = stream.read(&mut tmp).await.map_err(HttpError::from)?;
                if n == 0 {
                    return Err(io_err("unexpected EOF inside chunk"));
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            out.extend_from_slice(&buf[cursor..cursor + chunk_size]);
            if &buf[cursor + chunk_size..cursor + chunk_size + 2] != b"\r\n" {
                return Err(io_err("missing CRLF after chunk"));
            }
            cursor += chunk_size + 2;
            if cursor > 16 * 1024 {
                buf.drain(..cursor);
                cursor = 0;
            }
        }
    } else if let Some(len) = content_length {
        if len > max_bytes {
            return Err(io_err("HTTP response body exceeds size limit"));
        }
        let mut out = Vec::with_capacity(len);
        let take = buf.len().min(len);
        out.extend_from_slice(&buf[..take]);
        let leftover_extra = buf.len() > len;
        let mut tmp = [0u8; 8192];
        while out.len() < len {
            let need = (len - out.len()).min(tmp.len());
            let n = stream
                .read(&mut tmp[..need])
                .await
                .map_err(HttpError::from)?;
            if n == 0 {
                return Err(io_err("unexpected EOF before content-length"));
            }
            out.extend_from_slice(&tmp[..n]);
        }
        Ok((out, !leftover_extra))
    } else {
        // EOF-delimited HTTP/1.1 body
        if buf.len() > max_bytes {
            return Err(io_err("HTTP response body exceeds size limit"));
        }
        let mut out = buf;
        let mut tmp = [0u8; 8192];
        loop {
            let n = stream.read(&mut tmp).await.map_err(HttpError::from)?;
            if n == 0 {
                return Ok((out, false));
            }
            if out.len().saturating_add(n) > max_bytes {
                return Err(io_err("HTTP response body exceeds size limit"));
            }
            out.extend_from_slice(&tmp[..n]);
        }
    }
}

pub(crate) fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\r\n")
}

struct SseStreamState {
    stream: AsyncStream,
    buf: Vec<u8>,
    chunked: bool,
    remaining: Option<usize>,
    chunk_left: usize,
    done: bool,
    body_builder: HttpBodyBuilder,
}

async fn next_stream_chunk(
    mut state: SseStreamState,
) -> Option<(fetch::Result<BytesView>, SseStreamState)> {
    if state.done {
        return None;
    }

    if state.chunked {
        loop {
            if state.chunk_left > 0 {
                if state.buf.is_empty() {
                    let mut tmp = [0u8; 4096];
                    match state.stream.read(&mut tmp).await {
                        Ok(0) => {
                            state.done = true;
                            return Some((Err(io_err("unexpected EOF in SSE chunk")), state));
                        }
                        Ok(n) => state.buf.extend_from_slice(&tmp[..n]),
                        Err(e) => {
                            state.done = true;
                            return Some((Err(HttpError::from(e)), state));
                        }
                    }
                }
                let take = state.buf.len().min(state.chunk_left);
                let data: Vec<u8> = state.buf.drain(..take).collect();
                state.chunk_left -= take;
                if state.chunk_left == 0 {
                    // Consume trailing \r\n after chunk data
                    while state.buf.len() < 2 {
                        let mut tmp = [0u8; 64];
                        match state.stream.read(&mut tmp).await {
                            Ok(0) => break,
                            Ok(n) => state.buf.extend_from_slice(&tmp[..n]),
                            Err(e) => {
                                state.done = true;
                                return Some((Err(HttpError::from(e)), state));
                            }
                        }
                    }
                    if state.buf.len() >= 2 && &state.buf[..2] == b"\r\n" {
                        state.buf.drain(..2);
                    }
                }
                let view = BytesView::copied_from_slice(&data, &state.body_builder);
                return Some((Ok(view), state));
            }

            // Read next chunk size header
            let line_end = loop {
                if let Some(pos) = find_crlf(&state.buf) {
                    break pos;
                }
                let mut tmp = [0u8; 4096];
                match state.stream.read(&mut tmp).await {
                    Ok(0) => {
                        state.done = true;
                        return None;
                    }
                    Ok(n) => state.buf.extend_from_slice(&tmp[..n]),
                    Err(e) => {
                        state.done = true;
                        return Some((Err(HttpError::from(e)), state));
                    }
                }
            };
            let line = match std::str::from_utf8(&state.buf[..line_end]) {
                Ok(s) => s,
                Err(_) => {
                    state.done = true;
                    return Some((Err(io_err("invalid SSE chunk size")), state));
                }
            };
            let size = match usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
            {
                Ok(n) => n,
                Err(_) => {
                    state.done = true;
                    return Some((Err(io_err("invalid SSE chunk size")), state));
                }
            };
            state.buf.drain(..line_end + 2);
            if size == 0 {
                state.done = true;
                return None;
            }
            state.chunk_left = size;
        }
    } else if let Some(rem) = state.remaining {
        if rem == 0 {
            state.done = true;
            return None;
        }
        if state.buf.is_empty() {
            let mut tmp = [0u8; 4096];
            let need = rem.min(tmp.len());
            match state.stream.read(&mut tmp[..need]).await {
                Ok(0) => {
                    state.done = true;
                    return None;
                }
                Ok(n) => state.buf.extend_from_slice(&tmp[..n]),
                Err(e) => {
                    state.done = true;
                    return Some((Err(HttpError::from(e)), state));
                }
            }
        }
        let take = state.buf.len().min(rem);
        let data: Vec<u8> = state.buf.drain(..take).collect();
        state.remaining = Some(rem - take);
        let view = BytesView::copied_from_slice(&data, &state.body_builder);
        Some((Ok(view), state))
    } else {
        if state.buf.is_empty() {
            let mut tmp = [0u8; 4096];
            match state.stream.read(&mut tmp).await {
                Ok(0) => {
                    state.done = true;
                    return None;
                }
                Ok(n) => state.buf.extend_from_slice(&tmp[..n]),
                Err(e) => {
                    state.done = true;
                    return Some((Err(HttpError::from(e)), state));
                }
            }
        }
        let data = std::mem::take(&mut state.buf);
        let view = BytesView::copied_from_slice(&data, &state.body_builder);
        Some((Ok(view), state))
    }
}

use std::{
    collections::BTreeMap,
    env, fmt, fs,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use arty::task::Scheduler;
use async_net::TcpListener;
use async_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};
use futures_util::{
    FutureExt, StreamExt,
    future::{Either, select},
};
use http::{Method, StatusCode, header};
use prost::Message as _;
use rustls::ServerConfig;
use serde::Serialize;

use crate::{
    net::{
        http_server::{self, HttpReq, HttpResp, ServerOptions, WsSocket},
        mtls_server_config,
    },
    rt::{self, CancelToken, Interval},
};

pub mod rpc {
    include!(concat!(env!("OUT_DIR"), "/starling.flock.v1.rs"));
}
use rpc::{CheckSubmission, Heartbeat, Receipt};

pub const CHECK_IN_PATH: &str = "/starling.flock.v1.Telemetry/CheckIn";
pub const SUBMIT_PATH: &str = "/starling.flock.v1.CheckCollector/Submit";
pub const PROTOBUF_CONTENT_TYPE: &str = "application/x-protobuf";
pub const RPC_CODE_HEADER: &str = "x-starling-rpc-code";

pub const STALE: Duration = Duration::from_secs(5);
const RETAIN: Duration = Duration::from_secs(300);
const MAX_BIRDS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpcCode {
    InvalidArgument,
    DeadlineExceeded,
    AlreadyExists,
    PermissionDenied,
    ResourceExhausted,
    FailedPrecondition,
    Unavailable,
    Cancelled,
    Internal,
}

impl RpcCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => "invalid_argument",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::AlreadyExists => "already_exists",
            Self::PermissionDenied => "permission_denied",
            Self::ResourceExhausted => "resource_exhausted",
            Self::FailedPrecondition => "failed_precondition",
            Self::Unavailable => "unavailable",
            Self::Cancelled => "cancelled",
            Self::Internal => "internal",
        }
    }

    pub fn from_str_or_status(header_code: Option<&str>, status: StatusCode) -> Self {
        if let Some(code) = header_code {
            match code {
                "invalid_argument" => return Self::InvalidArgument,
                "deadline_exceeded" => return Self::DeadlineExceeded,
                "already_exists" => return Self::AlreadyExists,
                "permission_denied" => return Self::PermissionDenied,
                "resource_exhausted" => return Self::ResourceExhausted,
                "failed_precondition" => return Self::FailedPrecondition,
                "unavailable" => return Self::Unavailable,
                "cancelled" => return Self::Cancelled,
                "internal" => return Self::Internal,
                _ => {}
            }
        }
        match status {
            StatusCode::BAD_REQUEST | StatusCode::PAYLOAD_TOO_LARGE => Self::InvalidArgument,
            StatusCode::FORBIDDEN => Self::PermissionDenied,
            StatusCode::CONFLICT => Self::AlreadyExists,
            StatusCode::PRECONDITION_FAILED => Self::FailedPrecondition,
            StatusCode::TOO_MANY_REQUESTS => Self::ResourceExhausted,
            StatusCode::GATEWAY_TIMEOUT | StatusCode::REQUEST_TIMEOUT => Self::DeadlineExceeded,
            StatusCode::SERVICE_UNAVAILABLE => Self::Unavailable,
            _ => Self::Internal,
        }
    }

    pub fn http_status(self) -> StatusCode {
        match self {
            Self::InvalidArgument => StatusCode::BAD_REQUEST,
            Self::DeadlineExceeded => StatusCode::GATEWAY_TIMEOUT,
            Self::AlreadyExists => StatusCode::CONFLICT,
            Self::PermissionDenied => StatusCode::FORBIDDEN,
            Self::ResourceExhausted => StatusCode::TOO_MANY_REQUESTS,
            Self::FailedPrecondition => StatusCode::PRECONDITION_FAILED,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::Cancelled => StatusCode::REQUEST_TIMEOUT,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RpcStatus {
    code: RpcCode,
    message: String,
}

impl RpcStatus {
    pub fn new(code: RpcCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid_argument(msg: impl Into<String>) -> Self {
        Self::new(RpcCode::InvalidArgument, msg)
    }

    pub fn already_exists(msg: impl Into<String>) -> Self {
        Self::new(RpcCode::AlreadyExists, msg)
    }

    pub fn permission_denied(msg: impl Into<String>) -> Self {
        Self::new(RpcCode::PermissionDenied, msg)
    }

    pub fn resource_exhausted(msg: impl Into<String>) -> Self {
        Self::new(RpcCode::ResourceExhausted, msg)
    }

    pub fn failed_precondition(msg: impl Into<String>) -> Self {
        Self::new(RpcCode::FailedPrecondition, msg)
    }

    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self::new(RpcCode::Unavailable, msg)
    }

    pub fn deadline_exceeded(msg: impl Into<String>) -> Self {
        Self::new(RpcCode::DeadlineExceeded, msg)
    }

    pub fn code(&self) -> RpcCode {
        self.code
    }

    pub fn into_response(self) -> HttpResp {
        HttpResp::text(self.code.http_status(), self.message).with_header(
            http::HeaderName::from_static(RPC_CODE_HEADER),
            http::HeaderValue::from_static(self.code.as_str()),
        )
    }
}

impl fmt::Display for RpcStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for RpcStatus {}

pub fn bird_id(value: &str) -> Result<String, String> {
    if (1..=32).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        Ok(value.into())
    } else {
        Err("bird ID must use 1-32 letters, digits, hyphens or underscores".into())
    }
}

pub struct Credentials {
    pub ca_pem: Vec<u8>,
    pub cert_pem: Vec<u8>,
    pub key_pem: Vec<u8>,
}

impl Credentials {
    pub fn from_env() -> Result<Option<Self>> {
        match (
            env::var_os("STARLING_FLOCK_CA"),
            env::var_os("STARLING_FLOCK_CERT"),
            env::var_os("STARLING_FLOCK_KEY"),
        ) {
            (None, None, None) => Ok(None),
            (Some(ca), Some(cert), Some(key)) => Ok(Some(Self {
                ca_pem: fs::read(ca).context("reading flock CA")?,
                cert_pem: fs::read(cert).context("reading flock certificate")?,
                key_pem: fs::read(key).context("reading flock private key")?,
            })),
            _ => anyhow::bail!(
                "set STARLING_FLOCK_CA, STARLING_FLOCK_CERT and STARLING_FLOCK_KEY together"
            ),
        }
    }
}

struct Seen {
    pulse: Heartbeat,
    at: Instant,
}

#[derive(Clone, Default)]
pub struct Flock(Arc<Mutex<BTreeMap<String, Seen>>>);

#[derive(Serialize)]
struct BirdView {
    id: String,
    pid: u32,
    sequence: String,
    state: String,
    age_ms: u64,
    stale: bool,
    requests: u64,
    failed: u64,
    sessions: u32,
    in_flight: u32,
    p95_ms: Option<f64>,
}

impl Flock {
    fn record(&self, pulse: Heartbeat, now: Instant) -> Result<(), RpcStatus> {
        bird_id(&pulse.bird_id).map_err(RpcStatus::invalid_argument)?;
        if pulse.incarnation == 0
            || pulse.sequence == 0
            || pulse.pid == 0
            || !matches!(
                pulse.state.as_str(),
                "idle" | "ready" | "running" | "stopping" | "completed" | "stopped" | "failed"
            )
            || pulse.failed > pulse.requests
            || pulse.requests > (1 << 53) - 1
            || pulse.p95_ms.is_some_and(|p| !p.is_finite() || p < 0.0)
        {
            return Err(RpcStatus::invalid_argument("invalid heartbeat"));
        }
        let mut birds = self.0.lock().unwrap_or_else(|e| e.into_inner());
        birds.retain(|_, seen| now.duration_since(seen.at) < RETAIN);
        if let Some(seen) = birds.get(&pulse.bird_id) {
            if seen.pulse.incarnation == pulse.incarnation {
                // Retransmission must not add requests or make an old observation look fresh.
                if pulse.sequence <= seen.pulse.sequence {
                    return Ok(());
                }
                if pulse.requests < seen.pulse.requests || pulse.failed < seen.pulse.failed {
                    return Err(RpcStatus::invalid_argument("counters went backwards"));
                }
            } else if now.duration_since(seen.at) < STALE {
                return Err(RpcStatus::already_exists("another live bird has this ID"));
            }
        } else if birds.len() >= MAX_BIRDS {
            return Err(RpcStatus::resource_exhausted("flock is full"));
        }
        birds.insert(pulse.bird_id.clone(), Seen { pulse, at: now });
        Ok(())
    }

    fn view(&self, now: Instant) -> Vec<BirdView> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter_map(|s| {
                let age = now.duration_since(s.at);
                let p = &s.pulse;
                (age < RETAIN).then(|| BirdView {
                    id: p.bird_id.clone(),
                    pid: p.pid,
                    // Preserve the full protobuf uint64 in the browser.
                    sequence: p.sequence.to_string(),
                    state: p.state.clone(),
                    age_ms: age.as_millis() as u64,
                    stale: age >= STALE,
                    requests: p.requests,
                    failed: p.failed,
                    sessions: p.sessions,
                    in_flight: p.in_flight,
                    p95_ms: p.p95_ms,
                })
            })
            .collect()
    }
}

pub struct Hub {
    listener: TcpListener,
    tls: Option<Arc<ServerConfig>>,
    pub flock: Flock,
    pub endpoint: String,
}

impl Hub {
    pub async fn bind(addr: SocketAddr) -> Result<Self> {
        let tls = Credentials::from_env()?
            .map(|c| mtls_server_config(&c.ca_pem, &c.cert_pem, &c.key_pem))
            .transpose()?;
        ensure!(
            addr.ip().is_loopback() || tls.is_some(),
            "a non-loopback bird listener requires mutual TLS"
        );
        let listener = TcpListener::bind(addr)
            .await
            .context("binding bird telemetry listener")?;
        let scheme = if tls.is_some() { "https" } else { "http" };
        let endpoint = format!("{scheme}://{}", listener.local_addr()?);
        Ok(Self {
            listener,
            tls,
            flock: Flock::default(),
            endpoint,
        })
    }

    pub async fn serve(self, scheduler: Scheduler, stop: CancelToken) -> Result<()> {
        self.serve_with_checks(scheduler, stop, None).await
    }

    pub async fn serve_with_checks(
        self,
        scheduler: Scheduler,
        stop: CancelToken,
        inbox: Option<crate::check_fleet::Inbox>,
    ) -> Result<()> {
        let max_body = if inbox.is_some() { 32 * 1024 } else { 2048 };
        let options = ServerOptions {
            tls: self.tls,
            max_body_for: Arc::new(move |_, _| max_body),
            request_timeout: Some(Duration::from_secs(3)),
        };
        let flock = self.flock;
        http_server::serve(scheduler, self.listener, options, stop, move |req| {
            let flock = flock.clone();
            let inbox = inbox.clone();
            async move { handle_rpc(req, flock, inbox) }
        })
        .await
    }
}

fn handle_rpc(req: HttpReq, flock: Flock, inbox: Option<crate::check_fleet::Inbox>) -> HttpResp {
    if req.method != Method::POST {
        return HttpResp::empty(StatusCode::METHOD_NOT_ALLOWED);
    }
    let content_type_ok = req
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';')
                .next()
                .is_some_and(|ct| ct.trim().eq_ignore_ascii_case(PROTOBUF_CONTENT_TYPE))
        });
    if !content_type_ok {
        return RpcStatus::invalid_argument("expected application/x-protobuf").into_response();
    }
    match (req.uri.path(), inbox) {
        (CHECK_IN_PATH, None) => {
            let pulse = match Heartbeat::decode(req.body.as_ref()) {
                Ok(p) => p,
                Err(_) => return RpcStatus::invalid_argument("invalid protobuf").into_response(),
            };
            match flock.record(pulse, Instant::now()) {
                Ok(()) => HttpResp::bytes(
                    StatusCode::OK,
                    PROTOBUF_CONTENT_TYPE,
                    Receipt {}.encode_to_vec(),
                ),
                Err(status) => status.into_response(),
            }
        }
        (SUBMIT_PATH, Some(inbox)) => {
            let submission = match CheckSubmission::decode(req.body.as_ref()) {
                Ok(s) => s,
                Err(_) => return RpcStatus::invalid_argument("invalid protobuf").into_response(),
            };
            match inbox.accept(submission) {
                Ok(()) => HttpResp::bytes(
                    StatusCode::OK,
                    PROTOBUF_CONTENT_TYPE,
                    Receipt {}.encode_to_vec(),
                ),
                Err(status) => status.into_response(),
            }
        }
        _ => HttpResp::empty(StatusCode::NOT_FOUND),
    }
}

#[derive(Clone)]
pub struct Feed {
    flock: Flock,
    stop: CancelToken,
    home: String,
    demo_birds_launched: u8,
}

#[derive(Serialize)]
struct Roster {
    home: String,
    demo_birds_launched: u8,
    stale_after_ms: u64,
    birds: Vec<BirdView>,
}

impl Feed {
    pub fn new(flock: Flock, stop: CancelToken, home: String, demo_birds_launched: u8) -> Self {
        Self {
            flock,
            stop,
            home,
            demo_birds_launched,
        }
    }

    fn snapshot(&self) -> Roster {
        Roster {
            home: self.home.clone(),
            demo_birds_launched: self.demo_birds_launched,
            stale_after_ms: STALE.as_millis() as u64,
            birds: self.flock.view(Instant::now()),
        }
    }

    pub fn handle_snapshot(&self) -> HttpResp {
        HttpResp::json(StatusCode::OK, &self.snapshot())
    }

    pub fn handle_upgrade(&self, req: &HttpReq) -> HttpResp {
        let feed = self.clone();
        let mut config = WebSocketConfig::default();
        config.max_frame_size = Some(1024);
        config.max_message_size = Some(1024);
        HttpResp::websocket(req, config, move |socket| live(socket, feed))
    }
}

async fn live(mut socket: WsSocket, feed: Feed) {
    let mut tick = Interval::new(Duration::from_secs(1));
    loop {
        enum Event {
            Stop,
            Incoming(Option<Result<Message, async_tungstenite::tungstenite::Error>>),
            Tick,
        }
        let next = {
            let stop = feed.stop.cancelled().fuse();
            let incoming = socket.next().fuse();
            let ticked = tick.tick().fuse();
            futures_util::pin_mut!(stop, incoming, ticked);
            match select(stop, select(incoming, ticked)).await {
                Either::Left(((), _)) => Event::Stop,
                Either::Right((Either::Left((msg, _)), _)) => Event::Incoming(msg),
                Either::Right((Either::Right((_, _)), _)) => Event::Tick,
            }
        };
        match next {
            Event::Stop => return,
            Event::Incoming(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => (),
            Event::Incoming(_) => return,
            Event::Tick => {
                let Ok(text) = serde_json::to_string(&feed.snapshot()) else {
                    return;
                };
                if !matches!(
                    rt::timeout(
                        Duration::from_secs(2),
                        socket.send(Message::Text(text.into()))
                    )
                    .await,
                    Ok(Ok(()))
                ) {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;

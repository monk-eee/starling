use std::{
    collections::BTreeSet,
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use bytesbuf::{BytesView, mem::GlobalPool};
use fetch::{HttpClient, HttpResponse};
use http::{HeaderValue, StatusCode, header};
use http_body::Body as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use url::Url;

use crate::{
    auth::ResolvedAuth,
    config::{Method, Protocol, ProtocolVersion, Target, Task},
    metrics::Outcome,
    net::{
        http_client::{ClientOptions, build_fetch_client},
        https_client_config,
    },
    rt,
};

const MAX_JSON_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_SSE_EVENT_BYTES: usize = 1024 * 1024;
const PROTOCOL_META_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const METHOD_NOT_FOUND: i64 = -32601;
const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32000;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerCapabilities {
    #[serde(default)]
    pub tools: Option<Value>,
    #[serde(default)]
    pub prompts: Option<Value>,
    #[serde(default)]
    pub resources: Option<Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitializeResult {
    protocol_version: String,
    #[serde(default)]
    capabilities: ServerCapabilities,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscoverResult {
    supported_versions: Vec<String>,
    #[serde(default)]
    capabilities: ServerCapabilities,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tool {
    pub name: String,
    #[serde(default)]
    pub input_schema: Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListToolsResult {
    pub tools: Vec<Tool>,
    #[serde(default)]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub result_type: Option<String>,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
    #[serde(default)]
    pub cache_scope: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Prompt {
    #[serde(rename = "name")]
    _name: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListPromptsResult {
    #[serde(rename = "prompts")]
    _prompts: Vec<Prompt>,
    #[serde(default)]
    pub result_type: Option<String>,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
    #[serde(default)]
    pub cache_scope: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Resource {
    pub uri: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListResourcesResult {
    pub resources: Vec<Resource>,
    #[serde(default)]
    pub result_type: Option<String>,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
    #[serde(default)]
    pub cache_scope: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CallToolResult {
    #[serde(default)]
    content: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    is_error: Option<bool>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetPromptResult {
    #[serde(default)]
    messages: Vec<Value>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Debug)]
pub enum McpError {
    Auth,
    Transport,
    Timeout,
    Protocol,
    ProtocolVersion,
    MethodNotFound,
    RpcError,
    InputRequired,
}

impl McpError {
    fn into_outcome(self) -> Outcome {
        match self {
            Self::Auth => Outcome::Auth,
            Self::Transport => Outcome::Transport,
            Self::Timeout => Outcome::Timeout,
            Self::Protocol => Outcome::Protocol,
            Self::ProtocolVersion => Outcome::ProtocolVersion,
            Self::MethodNotFound | Self::RpcError => Outcome::RpcError,
            Self::InputRequired => Outcome::Protocol,
        }
    }

    fn into_init_outcome(self) -> Outcome {
        match self {
            Self::MethodNotFound | Self::ProtocolVersion => Outcome::ProtocolVersion,
            other => other.into_outcome(),
        }
    }
}

pub struct Session {
    client: HttpClient,
    endpoint_url: Url,
    endpoint: String,
    auth: Option<ResolvedAuth>,
    auth_required: bool,
    version: ProtocolVersion,
    capabilities: ServerCapabilities,
    session_id: Option<String>,
    next_id: AtomicU64,
}

impl Session {
    pub fn capabilities(&self) -> &ServerCapabilities {
        &self.capabilities
    }

    pub fn version(&self) -> String {
        self.version.to_string()
    }

    fn auth_header(&self) -> Result<Option<HeaderValue>, McpError> {
        resolve_request_auth(&self.endpoint_url, self.auth.as_ref(), self.auth_required)
    }

    pub async fn open(target: &Target, tasks: &[Task], timeout: Duration) -> Result<Self, Outcome> {
        let endpoint = target.endpoint();
        let (auth, auth_required) = match (&target.auth, &target.resolved_auth) {
            (None, None) => (None, false),
            (Some(declared), Some(resolved)) => {
                if endpoint.scheme() != "https"
                    || endpoint.origin().ascii_serialization() != declared.origin
                    || resolved.header_for(endpoint).is_none()
                {
                    return Err(Outcome::Auth);
                }
                (Some(resolved.clone()), true)
            }
            // Fail closed if auth was declared without resolution or vice versa; never fall back to anonymous.
            _ => return Err(Outcome::Auth),
        };
        let options = if endpoint.scheme() == "https" {
            let tls = https_client_config().map_err(|_| Outcome::Transport)?;
            ClientOptions::with_tls(tls, timeout, MAX_JSON_RESPONSE_BYTES)
        } else {
            // A plaintext-only session needs no platform CA store and trusts no TLS peers.
            ClientOptions::plaintext(timeout, MAX_JSON_RESPONSE_BYTES)
        };
        let client = build_fetch_client(options);
        let endpoint_url = endpoint.clone();
        let endpoint_str = endpoint.as_str().to_owned();
        let next_id = AtomicU64::new(1);
        let peer = HandshakePeer {
            client: &client,
            endpoint_url: &endpoint_url,
            endpoint: &endpoint_str,
            auth: auth.as_ref(),
            auth_required,
            next_id: &next_id,
        };

        let (version, capabilities, session_id) = match target.protocol {
            Protocol::Exact(v) if v.revision.has_initialize() => {
                initialize_handshake(&peer, v.revision, target.protocol, timeout)
                    .await
                    .map_err(McpError::into_init_outcome)?
            }
            Protocol::Exact(v) => discover_handshake(&peer, v.revision, target.protocol)
                .await
                .map_err(McpError::into_init_outcome)?,
            Protocol::Auto => {
                match discover_handshake(&peer, ProtocolVersion::V_2026_07_28, Protocol::Auto).await
                {
                    Ok(ok) => ok,
                    Err(McpError::MethodNotFound | McpError::ProtocolVersion) => {
                        initialize_handshake(
                            &peer,
                            ProtocolVersion::V_2025_11_25,
                            Protocol::Auto,
                            timeout,
                        )
                        .await
                        .map_err(McpError::into_init_outcome)?
                    }
                    Err(e) => return Err(e.into_init_outcome()),
                }
            }
        };

        let capable = tasks.iter().all(|task| match task.method {
            Method::CallTool | Method::ListTools => capabilities.tools.is_some(),
            Method::GetPrompt | Method::ListPrompts => capabilities.prompts.is_some(),
        });
        if !capable {
            return Err(Outcome::Capability);
        }

        Ok(Self {
            client,
            endpoint_url,
            endpoint: endpoint_str,
            auth,
            auth_required,
            version,
            capabilities,
            session_id,
            next_id,
        })
    }

    pub async fn discover(&self, tasks: &[Task]) -> Result<(), Outcome> {
        let mut missing: BTreeSet<_> = tasks.iter().filter_map(|t| t.tool.as_deref()).collect();
        let mut cursor: Option<String> = None;
        for _ in 0..16 {
            let mut params = Map::new();
            if let Some(c) = cursor.take() {
                params.insert("cursor".into(), Value::String(c));
            }
            let page = self
                .list_tools_with_params(params)
                .await
                .map_err(McpError::into_outcome)?;
            for tool in &page.tools {
                missing.remove(tool.name.as_str());
            }
            if missing.is_empty() {
                return Ok(());
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                return Err(Outcome::Capability);
            }
        }
        Err(Outcome::Protocol)
    }

    pub async fn list_tools(&self) -> Result<ListToolsResult, McpError> {
        self.list_tools_with_params(Map::new()).await
    }

    async fn list_tools_with_params(
        &self,
        params: Map<String, Value>,
    ) -> Result<ListToolsResult, McpError> {
        let result = self.send_rpc("tools/list", params).await?;
        check_input_required(&result)?;
        serde_json::from_value(result).map_err(|_| McpError::Protocol)
    }

    pub async fn list_prompts(&self) -> Result<ListPromptsResult, McpError> {
        let result = self.send_rpc("prompts/list", Map::new()).await?;
        check_input_required(&result)?;
        serde_json::from_value(result).map_err(|_| McpError::Protocol)
    }

    pub async fn list_resources(&self) -> Result<ListResourcesResult, McpError> {
        let result = self.send_rpc("resources/list", Map::new()).await?;
        check_input_required(&result)?;
        serde_json::from_value(result).map_err(|_| McpError::Protocol)
    }

    pub async fn call(&self, task: &Task) -> Result<Option<usize>, Outcome> {
        match task.method {
            Method::CallTool => {
                let mut params = Map::new();
                let tool = task.tool.clone().ok_or(Outcome::Protocol)?;
                params.insert("name".into(), Value::String(tool));
                if !task.arguments.is_empty() {
                    params.insert("arguments".into(), Value::Object(task.arguments.clone()));
                }
                let raw = self
                    .send_rpc("tools/call", params)
                    .await
                    .map_err(McpError::into_outcome)?;
                let result: CallToolResult =
                    serde_json::from_value(raw).map_err(|_| Outcome::Protocol)?;
                if result.is_error == Some(true) {
                    return Err(Outcome::ToolError);
                }
                check_result(result, task)
            }
            Method::GetPrompt => {
                let mut params = Map::new();
                let prompt = task.prompt.clone().ok_or(Outcome::Protocol)?;
                params.insert("name".into(), Value::String(prompt));
                if !task.arguments.is_empty() {
                    params.insert("arguments".into(), Value::Object(task.arguments.clone()));
                }
                let raw = self
                    .send_rpc("prompts/get", params)
                    .await
                    .map_err(McpError::into_outcome)?;
                let result: GetPromptResult =
                    serde_json::from_value(raw).map_err(|_| Outcome::Protocol)?;
                check_result(result, task)
            }
            Method::ListTools => {
                let result = self
                    .send_rpc("tools/list", Map::new())
                    .await
                    .map_err(McpError::into_outcome)?;
                let _: ListToolsResult =
                    serde_json::from_value(result.clone()).map_err(|_| Outcome::Protocol)?;
                check_result(result, task)
            }
            Method::ListPrompts => {
                let result = self
                    .send_rpc("prompts/list", Map::new())
                    .await
                    .map_err(McpError::into_outcome)?;
                let _: ListPromptsResult =
                    serde_json::from_value(result.clone()).map_err(|_| Outcome::Protocol)?;
                check_result(result, task)
            }
        }
    }

    pub async fn close(self, timeout: Duration) -> Result<(), Outcome> {
        let Some(sid) = self.session_id.as_deref() else {
            return Ok(());
        };
        let auth_header = self.auth_header().map_err(McpError::into_outcome)?;
        let mut req = self
            .client
            .delete(self.endpoint.as_str())
            .header("mcp-session-id", sid)
            .header("mcp-protocol-version", self.version.as_str());
        if let Some(hdr) = auth_header {
            req = req.header(header::AUTHORIZATION, hdr);
        }
        match rt::timeout(timeout, req.fetch()).await {
            Ok(Ok(resp))
                if resp.status().is_success()
                    || resp.status() == StatusCode::METHOD_NOT_ALLOWED
                    || resp.status() == StatusCode::NOT_FOUND =>
            {
                Ok(())
            }
            Ok(Ok(resp)) if is_auth_denial(resp.status()) => Err(Outcome::Auth),
            Ok(_) => Err(Outcome::Transport),
            Err(_) => Err(Outcome::Timeout),
        }
    }

    async fn send_rpc(
        &self,
        method: &str,
        mut params: Map<String, Value>,
    ) -> Result<Value, McpError> {
        if !self.version.has_initialize() {
            attach_protocol_meta(&mut params, self.version.as_str());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = if params.is_empty() {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
            })
        } else {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": Value::Object(params),
            })
        };
        let auth_header = self.auth_header()?;
        let (result, _) = post_json_rpc(
            &self.client,
            &self.endpoint,
            auth_header,
            &payload,
            id,
            Some(self.version.as_str()),
            self.session_id.as_deref(),
        )
        .await?;
        Ok(result)
    }
}

fn is_auth_denial(status: StatusCode) -> bool {
    matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
}

fn resolve_request_auth(
    endpoint_url: &Url,
    auth: Option<&ResolvedAuth>,
    auth_required: bool,
) -> Result<Option<HeaderValue>, McpError> {
    if !auth_required {
        return Ok(None);
    }
    auth.and_then(|resolved| resolved.header_for(endpoint_url))
        .map(Some)
        .ok_or(McpError::Auth)
}

fn attach_protocol_meta(params: &mut Map<String, Value>, version: &str) {
    let meta = params
        .entry("_meta".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(obj) = meta {
        obj.insert(
            PROTOCOL_META_KEY.to_owned(),
            Value::String(version.to_owned()),
        );
    }
}

fn check_input_required(value: &Value) -> Result<(), McpError> {
    if value
        .get("resultType")
        .and_then(Value::as_str)
        .is_some_and(|s| s == "inputRequired" || s == "input_required")
    {
        return Err(McpError::InputRequired);
    }
    Ok(())
}

struct HandshakePeer<'a> {
    client: &'a HttpClient,
    endpoint_url: &'a Url,
    endpoint: &'a str,
    auth: Option<&'a ResolvedAuth>,
    auth_required: bool,
    next_id: &'a AtomicU64,
}

async fn discover_handshake(
    peer: &HandshakePeer<'_>,
    requested: ProtocolVersion,
    policy: Protocol,
) -> Result<(ProtocolVersion, ServerCapabilities, Option<String>), McpError> {
    let id = peer.next_id.fetch_add(1, Ordering::Relaxed);
    let mut params = Map::new();
    attach_protocol_meta(&mut params, requested.as_str());
    params.insert("capabilities".into(), json!({}));
    params.insert(
        "clientInfo".into(),
        json!({"name": "starling", "version": env!("CARGO_PKG_VERSION")}),
    );
    let payload = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "server/discover",
        "params": Value::Object(params),
    });
    let auth_header = resolve_request_auth(peer.endpoint_url, peer.auth, peer.auth_required)?;
    let (result, session_id) = post_json_rpc(
        peer.client,
        peer.endpoint,
        auth_header,
        &payload,
        id,
        Some(requested.as_str()),
        None,
    )
    .await?;
    let discover: DiscoverResult =
        serde_json::from_value(result).map_err(|_| McpError::Protocol)?;
    let matched = discover
        .supported_versions
        .iter()
        .find(|v| v.as_str() == requested.as_str() && policy.accepts(v.as_str()))
        .and_then(|v| resolve_registered_version(v))
        .ok_or(McpError::ProtocolVersion)?;
    Ok((matched, discover.capabilities, session_id))
}

async fn initialize_handshake(
    peer: &HandshakePeer<'_>,
    requested: ProtocolVersion,
    policy: Protocol,
    timeout: Duration,
) -> Result<(ProtocolVersion, ServerCapabilities, Option<String>), McpError> {
    let id = peer.next_id.fetch_add(1, Ordering::Relaxed);
    let payload = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": requested.as_str(),
            "capabilities": {},
            "clientInfo": {
                "name": "starling",
                "version": env!("CARGO_PKG_VERSION"),
            }
        }
    });
    let auth_header = resolve_request_auth(peer.endpoint_url, peer.auth, peer.auth_required)?;
    let (result, session_id) = post_json_rpc(
        peer.client,
        peer.endpoint,
        auth_header,
        &payload,
        id,
        None,
        None,
    )
    .await?;
    let init: InitializeResult = serde_json::from_value(result).map_err(|_| McpError::Protocol)?;
    if !policy.accepts(&init.protocol_version) {
        return Err(McpError::ProtocolVersion);
    }
    let negotiated =
        resolve_registered_version(&init.protocol_version).ok_or(McpError::ProtocolVersion)?;

    // Send notifications/initialized
    let notif = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }))
    .map_err(|_| McpError::Protocol)?;
    let mut req = peer
        .client
        .post(peer.endpoint)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", negotiated.as_str())
        .bytes(BytesView::copied_from_slice(&notif, &GlobalPool::new()));
    if let Some(hdr) = resolve_request_auth(peer.endpoint_url, peer.auth, peer.auth_required)? {
        req = req.header(header::AUTHORIZATION, hdr);
    }
    if let Some(sid) = session_id.as_deref() {
        req = req.header("mcp-session-id", sid);
    }
    let resp = rt::timeout(timeout, req.fetch())
        .await
        .map_err(|_| McpError::Timeout)?
        .map_err(classify_fetch_error)?;
    if is_auth_denial(resp.status()) {
        return Err(McpError::Auth);
    }
    if !resp.status().is_success() {
        return Err(McpError::Transport);
    }
    Ok((negotiated, init.capabilities, session_id))
}

fn resolve_registered_version(version: &str) -> Option<ProtocolVersion> {
    Protocol::REVISIONS
        .iter()
        .find(|s| s.revision.as_str() == version)
        .map(|s| s.revision)
}

async fn post_json_rpc(
    client: &HttpClient,
    endpoint: &str,
    auth_header: Option<HeaderValue>,
    payload: &Value,
    expected_id: u64,
    protocol_header: Option<&str>,
    session_id: Option<&str>,
) -> Result<(Value, Option<String>), McpError> {
    let encoded = serde_json::to_vec(payload).map_err(|_| McpError::Protocol)?;
    let mut req = client
        .post(endpoint)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .bytes(BytesView::copied_from_slice(&encoded, &GlobalPool::new()));
    if let Some(hdr) = auth_header {
        req = req.header(header::AUTHORIZATION, hdr);
    }
    if let Some(ver) = protocol_header {
        req = req.header("mcp-protocol-version", ver);
    }
    if let Some(sid) = session_id {
        req = req.header("mcp-session-id", sid);
    }
    let resp = req.fetch().await.map_err(classify_fetch_error)?;
    if is_auth_denial(resp.status()) {
        return Err(McpError::Auth);
    }
    if !resp.status().is_success() {
        return Err(McpError::Transport);
    }
    let returned_session = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    let message = if content_type == "text/event-stream" {
        read_sse_rpc_response(resp, expected_id).await?
    } else {
        let bytes = resp
            .into_body()
            .into_bytes()
            .await
            .map_err(|_| McpError::Transport)?;
        if bytes.len() > MAX_JSON_RESPONSE_BYTES {
            return Err(McpError::Protocol);
        }
        serde_json::from_slice::<Value>(&bytes.to_bytes()).map_err(|_| McpError::Protocol)?
    };
    let result = extract_json_rpc_result(message, expected_id)?;
    Ok((result, returned_session))
}

async fn read_sse_rpc_response(resp: HttpResponse, expected_id: u64) -> Result<Value, McpError> {
    let mut body = resp.into_body();
    let mut line_buf = Vec::new();
    let mut event_data = Vec::new();

    while let Some(frame) = next_body_frame(&mut body).await {
        let frame = frame.map_err(|_| McpError::Transport)?;
        let Some(data) = frame.into_data().ok() else {
            continue;
        };
        let chunk = data.to_bytes();
        for &b in chunk.as_ref() {
            if b == b'\n' {
                if line_buf.last() == Some(&b'\r') {
                    line_buf.pop();
                }
                if line_buf.is_empty() {
                    if !event_data.is_empty() {
                        let parsed = serde_json::from_slice::<Value>(&event_data)
                            .map_err(|_| McpError::Protocol)?;
                        event_data.clear();
                        if matches_response_id(&parsed, expected_id) {
                            return Ok(parsed);
                        }
                    }
                } else if let Some(rest) = line_buf.strip_prefix(b"data:") {
                    let rest = rest.strip_prefix(b" ").unwrap_or(rest);
                    if !event_data.is_empty() {
                        event_data.push(b'\n');
                    }
                    if event_data.len().saturating_add(rest.len()) > MAX_SSE_EVENT_BYTES {
                        return Err(McpError::Protocol);
                    }
                    event_data.extend_from_slice(rest);
                }
                line_buf.clear();
            } else {
                if line_buf.len() >= MAX_SSE_EVENT_BYTES {
                    return Err(McpError::Protocol);
                }
                line_buf.push(b);
            }
        }
    }

    // Flush trailing event if stream ended without final blank line
    if !line_buf.is_empty() {
        if line_buf.last() == Some(&b'\r') {
            line_buf.pop();
        }
        if let Some(rest) = line_buf.strip_prefix(b"data:") {
            let rest = rest.strip_prefix(b" ").unwrap_or(rest);
            if !event_data.is_empty() {
                event_data.push(b'\n');
            }
            if event_data.len().saturating_add(rest.len()) <= MAX_SSE_EVENT_BYTES {
                event_data.extend_from_slice(rest);
            }
        }
    }
    if !event_data.is_empty() {
        let parsed =
            serde_json::from_slice::<Value>(&event_data).map_err(|_| McpError::Protocol)?;
        if matches_response_id(&parsed, expected_id) {
            return Ok(parsed);
        }
    }
    Err(McpError::Protocol)
}

async fn next_body_frame(
    body: &mut fetch::HttpBody,
) -> Option<fetch::Result<http_body::Frame<BytesView>>> {
    futures_util::future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await
}

fn matches_response_id(msg: &Value, expected_id: u64) -> bool {
    msg.get("id").and_then(Value::as_u64) == Some(expected_id)
        && (msg.get("result").is_some() || msg.get("error").is_some())
}

fn extract_json_rpc_result(msg: Value, expected_id: u64) -> Result<Value, McpError> {
    let Value::Object(mut obj) = msg else {
        return Err(McpError::Protocol);
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(McpError::Protocol);
    }
    if obj.get("id").and_then(Value::as_u64) != Some(expected_id) {
        return Err(McpError::Protocol);
    }
    if let Some(err) = obj.remove("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
        return Err(match code {
            METHOD_NOT_FOUND => McpError::MethodNotFound,
            UNSUPPORTED_PROTOCOL_VERSION => McpError::ProtocolVersion,
            _ => McpError::RpcError,
        });
    }
    obj.remove("result").ok_or(McpError::Protocol)
}

fn classify_fetch_error(error: fetch::HttpError) -> McpError {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(err) = source {
        if let Some(io_err) = err.downcast_ref::<std::io::Error>()
            && io_err.kind() == std::io::ErrorKind::TimedOut
        {
            return McpError::Timeout;
        }
        source = err.source();
    }
    if error.to_string().contains("timeout") {
        McpError::Timeout
    } else {
        McpError::Transport
    }
}

fn check_result<T: Serialize>(result: T, task: &Task) -> Result<Option<usize>, Outcome> {
    if task.assert_exists.is_none() && task.assert_match.is_none() {
        return Ok(None);
    }
    let json = serde_json::to_value(result).map_err(|_| Outcome::Protocol)?;
    if task
        .assert_exists
        .as_ref()
        .is_some_and(|p| json.pointer(p).is_none())
    {
        return Err(Outcome::Assertion);
    }
    task.assert_match
        .as_ref()
        .map(|a| a.rank(&json).ok_or(Outcome::Assertion))
        .transpose()
}

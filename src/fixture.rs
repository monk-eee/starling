use std::{
    collections::BTreeSet,
    future::Future,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use arty::task::Scheduler;
use async_net::TcpListener;
use futures_util::future::{Either, select};
use http::{HeaderName, HeaderValue, Method, StatusCode, header};
use serde_json::{Value, json};

use crate::{
    config::{Protocol, ProtocolVersion},
    net::http_server::{self, HttpReq, HttpResp, ServerOptions},
    rt::{self, CancelToken},
};

const MAX_REQUEST_BODY_BYTES: usize = 128 * 1024;
const PROTOCOL_META_KEY: &str = "io.modelcontextprotocol/protocolVersion";

pub async fn alongside<T>(
    scheduler: Scheduler,
    listener: TcpListener,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let done = CancelToken::new();
    let server = serve(scheduler, listener, done.clone());
    futures_util::pin_mut!(server, work);
    match select(server, work).await {
        Either::Left((result, _)) => {
            result?;
            anyhow::bail!("demo fixture stopped unexpectedly");
        }
        Either::Right((result, server)) => {
            done.cancel();
            server.await?;
            result
        }
    }
}

pub async fn serve(
    scheduler: Scheduler,
    listener: TcpListener,
    shutdown: CancelToken,
) -> anyhow::Result<()> {
    let local_ip = listener.local_addr()?.ip();
    let sessions = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let options = ServerOptions::plain(MAX_REQUEST_BODY_BYTES);
    http_server::serve(scheduler, listener, options, shutdown, move |req| {
        let sessions = sessions.clone();
        async move { handle_request(req, local_ip, sessions).await }
    })
    .await
}

fn host_allowed(host: &str, bound_ip: IpAddr) -> bool {
    let bare = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host.split(':').next().unwrap_or("")
    };
    bare.eq_ignore_ascii_case("localhost") || bare == bound_ip.to_string()
}

fn origin_allowed(origin: &str, bound_ip: IpAddr) -> bool {
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|h| host_allowed(h, bound_ip))
}

async fn handle_request(
    req: HttpReq,
    bound_ip: IpAddr,
    sessions: Arc<Mutex<BTreeSet<String>>>,
) -> HttpResp {
    if req.uri.path() != "/mcp" {
        return HttpResp::empty(StatusCode::NOT_FOUND);
    }
    let host = req
        .headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !host_allowed(host, bound_ip) {
        return HttpResp::text(StatusCode::FORBIDDEN, "Host not allowed");
    }
    if let Some(origin) = req
        .headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        && !origin_allowed(origin, bound_ip)
    {
        return HttpResp::text(StatusCode::FORBIDDEN, "Origin not allowed");
    }

    match req.method {
        Method::DELETE => {
            if let Some(sid) = req
                .headers
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
            {
                sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(sid);
            }
            HttpResp::empty(StatusCode::NO_CONTENT)
        }
        Method::POST => handle_post(req, sessions).await,
        _ => HttpResp::empty(StatusCode::METHOD_NOT_ALLOWED),
    }
}

async fn handle_post(req: HttpReq, sessions: Arc<Mutex<BTreeSet<String>>>) -> HttpResp {
    let Ok(msg) = serde_json::from_slice::<Value>(&req.body) else {
        return rpc_error(Value::Null, -32700, "parse error");
    };
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return rpc_error(Value::Null, -32600, "invalid request");
    };
    let params = msg.get("params");

    let Some(id) = msg.get("id").cloned() else {
        return HttpResp::empty(StatusCode::ACCEPTED);
    };
    if method == "notifications/initialized" {
        return HttpResp::empty(StatusCode::ACCEPTED);
    }

    let header_ver = req
        .headers
        .get("mcp-protocol-version")
        .and_then(|v| v.to_str().ok());
    let meta_ver = params
        .and_then(|p| p.get("_meta"))
        .and_then(|m| m.get(PROTOCOL_META_KEY))
        .and_then(Value::as_str);
    let is_modern = header_ver == Some(ProtocolVersion::V_2026_07_28.as_str())
        || meta_ver == Some(ProtocolVersion::V_2026_07_28.as_str());

    match method {
        "server/discover" => {
            let result = json!({
                "resultType": "complete",
                "supportedVersions": [ProtocolVersion::V_2026_07_28.as_str()],
                "capabilities": {
                    "tools": {},
                    "prompts": {}
                },
                "serverInfo": {
                    "name": "starling-fixture",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "ttlMs": 0,
                "cacheScope": "private"
            });
            rpc_ok(id, result)
        }
        "initialize" => {
            let requested = params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str)
                .unwrap_or(ProtocolVersion::V_2025_11_25.as_str());
            let negotiated = Protocol::REVISIONS
                .iter()
                .find(|s| s.revision.has_initialize() && s.revision.as_str() == requested)
                .map(|s| s.revision.as_str())
                .unwrap_or(ProtocolVersion::V_2025_11_25.as_str());
            let sid = format!("{:032x}", fastrand::u128(..));
            sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(sid.clone());
            let result = json!({
                "protocolVersion": negotiated,
                "capabilities": {
                    "tools": {},
                    "prompts": {}
                },
                "serverInfo": {
                    "name": "starling-fixture",
                    "version": env!("CARGO_PKG_VERSION")
                }
            });
            let mut resp = rpc_ok(id, result);
            if let Ok(value) = HeaderValue::from_str(&sid) {
                resp = resp.with_header(HeaderName::from_static("mcp-session-id"), value);
            }
            resp
        }
        "tools/list" => {
            let mut result = json!({
                "tools": [
                    {
                        "name": "echo",
                        "description": "Return the input text.",
                        "inputSchema": {
                            "type": "object",
                            "properties": { "text": { "type": "string" } },
                            "required": ["text"]
                        }
                    },
                    {
                        "name": "status",
                        "description": "Return a readiness message.",
                        "inputSchema": { "type": "object" }
                    },
                    {
                        "name": "reject",
                        "description": "Return a semantic tool error.",
                        "inputSchema": { "type": "object" }
                    }
                ]
            });
            if is_modern && let Some(obj) = result.as_object_mut() {
                obj.insert("resultType".into(), json!("complete"));
                obj.insert("ttlMs".into(), json!(0));
                obj.insert("cacheScope".into(), json!("private"));
            }
            rpc_ok(id, result)
        }
        "prompts/list" => {
            let mut result = json!({
                "prompts": [
                    {
                        "name": "ask",
                        "description": "Format a question.",
                        "arguments": [
                            { "name": "question", "required": true }
                        ]
                    }
                ]
            });
            if is_modern && let Some(obj) = result.as_object_mut() {
                obj.insert("resultType".into(), json!("complete"));
                obj.insert("ttlMs".into(), json!(0));
                obj.insert("cacheScope".into(), json!("private"));
            }
            rpc_ok(id, result)
        }
        "tools/call" => {
            rt::sleep(Duration::from_millis(12)).await;
            let name = params
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = params.and_then(|p| p.get("arguments"));
            match name {
                "echo" => {
                    let Some(text) = args.and_then(|a| a.get("text")).and_then(Value::as_str)
                    else {
                        return rpc_error(id, -32602, "expected text");
                    };
                    rpc_ok(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": text }],
                            "isError": false
                        }),
                    )
                }
                "status" => rpc_ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": "ready" }],
                        "isError": false
                    }),
                ),
                "reject" => rpc_ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": "rejected" }],
                        "isError": true
                    }),
                ),
                _ => rpc_error(id, -32602, "unknown tool"),
            }
        }
        "prompts/get" => {
            let name = params
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if name != "ask" {
                return rpc_error(id, -32602, "unknown prompt");
            }
            let Some(question) = params
                .and_then(|p| p.get("arguments"))
                .and_then(|a| a.get("question"))
                .and_then(Value::as_str)
            else {
                return rpc_error(id, -32602, "expected question");
            };
            rpc_ok(
                id,
                json!({
                    "messages": [
                        {
                            "role": "user",
                            "content": { "type": "text", "text": question }
                        }
                    ]
                }),
            )
        }
        _ => rpc_error(id, -32601, "method not found"),
    }
}

fn rpc_ok(id: Value, result: Value) -> HttpResp {
    HttpResp::json(
        StatusCode::OK,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }),
    )
}

fn rpc_error(id: Value, code: i64, message: &str) -> HttpResp {
    HttpResp::json(
        StatusCode::OK,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message,
            }
        }),
    )
}

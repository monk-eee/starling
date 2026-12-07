use std::{future::Future, net::SocketAddr, path::PathBuf, sync::Once, time::Duration};

use anyhow::{Context, Result};
use arty::task::Scheduler;
use async_net::{TcpListener, TcpStream};
use async_tungstenite::{WebSocketStream, client_async, tungstenite::Message};
use bytesbuf::{BytesView, mem::GlobalPool};
use fetch::{HttpClient, HttpResponse, StatusExt};
use futures_util::{StreamExt, future::try_join};
use http::StatusCode;
use serde_json::{Value, json};

use crate::{
    config::Config,
    dashboard, fixture,
    net::http_client::{ClientOptions, build_fetch_client},
    report,
    rt::{self, CancelToken},
    runner::Run,
    telemetry::Logging,
};

pub(super) fn install_test_tls() {
    static TLS: Once = Once::new();
    TLS.call_once(|| {
        rustls::crypto::ring::default_provider()
            .install_default()
            .expect("test process TLS provider")
    });
}

struct Controller {
    http: HttpClient,
    addr: SocketAddr,
    url: String,
    report: PathBuf,
}

impl Controller {
    async fn get(&self, path: &str) -> Result<HttpResponse> {
        let url = format!("{}/api/v1/{path}", self.url);
        Ok(self.http.get(url.as_str()).fetch().await?)
    }

    async fn post(&self, action: &str, body: &str) -> Result<HttpResponse> {
        let url = format!("{}/api/v1/runs/local/{action}", self.url);
        let mut req = self
            .http
            .post(url.as_str())
            .header("x-starling-control", "1");
        if !body.is_empty() {
            req = req.bytes(BytesView::copied_from_slice(
                body.as_bytes(),
                &GlobalPool::new(),
            ));
        }
        Ok(req.fetch().await?)
    }

    async fn snapshot(&self) -> Result<Value> {
        json_body(self.get("runs/local").await?).await
    }

    async fn connect_ws(&self, path: &str) -> Result<WebSocketStream<TcpStream>> {
        let tcp = TcpStream::connect(self.addr).await?;
        let uri = format!("ws://{}/api/v1/{path}", self.addr);
        let (ws, _) = client_async(uri, tcp).await?;
        Ok(ws)
    }
}

async fn json_body(response: HttpResponse) -> Result<Value> {
    let response = response.ensure_success()?;
    let bytes = response.into_body().into_bytes().await?;
    Ok(serde_json::from_slice(&bytes.to_bytes())?)
}

async fn with_controller<F: Future<Output = Result<()>>>(
    scheduler: Scheduler,
    exercise: impl FnOnce(Controller) -> F,
) -> Result<()> {
    install_test_tls();
    let target = TcpListener::bind("127.0.0.1:0").await?;
    let target_addr = target.local_addr()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let tmp = tempfile::tempdir()?;
    let dir = report::reserve(Some(tmp.path().join("first")))?;
    let controller = Controller {
        http: build_fetch_client(ClientOptions::plaintext(
            Duration::from_secs(15),
            8 * 1024 * 1024,
        )),
        addr,
        url: format!("http://{addr}"),
        report: dir.clone(),
    };
    let logging = Logging::open(&scheduler, "controller", None, false).await?;
    let run = Run::new(
        Config::demo(target_addr, Default::default())?,
        logging.events.clone(),
    );
    let stop = CancelToken::new();
    let server_sched = scheduler.clone();
    rt::timeout(
        Duration::from_secs(30),
        fixture::alongside(scheduler.clone(), target, async {
            let server = dashboard::serve(
                server_sched,
                listener,
                run,
                dashboard::ServeConfig {
                    dir,
                    demo_fixture: Some(target_addr),
                    bird_listen: ([127, 0, 0, 1], 0).into(),
                    birds: 0,
                },
                async {
                    stop.cancelled().await;
                    Ok(())
                },
            );
            let client = async {
                let result = exercise(controller).await;
                stop.cancel();
                result
            };
            try_join(server, client).await?;
            Ok(())
        }),
    )
    .await
    .context("controller lifecycle timed out")??;
    logging.shutdown(&scheduler).await
}

#[arty::test]
async fn dashboard_checks_do_not_dispatch_work_or_replace_the_active_report(
    cx: arty::task::Context,
) -> Result<()> {
    with_controller(cx.scheduler().clone(), |c| async move {
        let template = c
            .get("workload/example")
            .await?
            .ensure_success()?
            .into_body()
            .into_text()
            .await?;
        let mut cfg: Value = serde_yaml_ng::from_str(&template)?;
        let held = TcpListener::bind("127.0.0.1:0").await?;
        cfg["target"]["endpoints"] =
            json!({"waiting":format!("http://{}/mcp", held.local_addr()?)});
        cfg["run"]["name"] = json!("Replacement");
        cfg["run"]["mode"] = json!("once");
        cfg["load"]["timeout"] = json!("15s");
        cfg["tasks"] = json!([{"method":"prompts/get","prompt":"ask","arguments":{"question":"PRIVATE_CASE"},
                              "weight":1,"assert_exists":"/messages/0/content/text"}]);
        cfg["report"] = json!({"formats":["json"]});

        assert_eq!(c.get("runs/local/export").await?.status(), StatusCode::CONFLICT);
        assert_eq!(
            c.post("workload", "run: [").await?.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let auth_upload = template
            .replace("http://127.0.0.1:", "https://127.0.0.1:")
            .replace(
                "protocol: \"2025-11-25\"",
                "protocol: \"2025-11-25\"\n  auth:\n    bearer_env: MY_SECRET_TOKEN\n    origin: https://127.0.0.1:8443",
            );
        assert_eq!(
            c.post("workload", &auth_upload).await?.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            c.post(
                "start",
                r#"{"bearer_env":"MY_SECRET_TOKEN","auth_origin":"https://127.0.0.1:8443"}"#,
            )
            .await?
            .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(c.snapshot().await?["run"]["name"], "Starling demo");
        let yaml = serde_yaml_ng::to_string(&cfg)?;
        let receipt = json_body(c.post("workload", &yaml).await?).await?;
        assert_eq!(receipt["generation"], 2);

        for (body, status) in [
            ("not-json", StatusCode::BAD_REQUEST),
            (r#"{"endpoint":"absent"}"#, StatusCode::UNPROCESSABLE_ENTITY),
            (
                r#"{"all_protocols":true,"protocol":"auto"}"#,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            assert_eq!(c.post("check", body).await?.status(), status);
        }
        let check = async {
            json_body(
                c.post("check", r#"{"endpoint":"waiting","protocol":"2025-06-18"}"#)
                    .await?,
            )
            .await
        };
        let blocked = async {
            let (peer, _) = held.accept().await?;
            for action in ["start", "check"] {
                assert_eq!(c.post(action, "{}").await?.status(), StatusCode::CONFLICT);
            }
            drop(peer);
            Ok::<_, anyhow::Error>(())
        };
        let (inconclusive, ()) = try_join(check, blocked).await?;
        assert_eq!(inconclusive["verdict"], "inconclusive");
        let valid = json_body(c.post("check", r#"{"protocol":"2025-06-18"}"#).await?).await?;
        assert_eq!(valid["profiles"][0]["negotiated"], "2025-06-18");
        assert_eq!(valid["verdict"], "pass");
        let preview = c.snapshot().await?;
        assert_eq!(preview["run"]["name"], "Replacement");
        assert_eq!(preview["status"], "ready");
        assert_eq!(preview["calls"]["count"], 0);

        assert_eq!(
            c.post("start", r#"{"users":0}"#).await?.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            c.post("start", r#"{"users":1}"#).await?.status(),
            StatusCode::ACCEPTED
        );
        let saved = loop {
            let frame = c.snapshot().await?;
            match frame["status"].as_str() {
                Some("completed") => break frame,
                Some("running" | "stopping") => rt::sleep(Duration::from_millis(25)).await,
                _ => anyhow::bail!("unexpected run state: {}", frame["status"]),
            }
        };
        assert_eq!(saved["calls"]["count"], 1);
        assert_eq!(saved["assertions"][0]["status"], "passed");
        assert_eq!(c.post("check", "{}").await?.status(), StatusCode::CONFLICT);
        let original = std::fs::read(c.report.join("summary.json"))?;
        let download = c
            .get("runs/local/export?file=summary.json")
            .await?
            .ensure_success()?;
        assert_eq!(download.headers()["content-type"], "application/json");
        assert_eq!(
            download.into_body().into_bytes().await?.to_bytes().as_ref(),
            original.as_slice()
        );
        let html = c.get("runs/local/export").await?.ensure_success()?;
        assert_eq!(
            html.headers()["content-disposition"],
            "attachment; filename=\"starling-report.html\""
        );
        assert!(!c.report.join("index.html").exists());
        let html = html.into_body().into_text().await?;
        assert!(html.contains("\"name\":\"Replacement\"") && !html.contains("PRIVATE_CASE"));
        assert_eq!(
            c.get("runs/local/export?file=workload.yaml").await?.status(),
            StatusCode::BAD_REQUEST
        );
        let next = json_body(c.post("next", "").await?).await?;
        assert_eq!(next["generation"], 3);
        assert_eq!(c.snapshot().await?["calls"]["count"], 0);
        assert_eq!(std::fs::read(c.report.join("summary.json"))?, original);
        Ok(())
    })
    .await
}

async fn message(ws: &mut WebSocketStream<TcpStream>) -> Result<Value> {
    let data = ws.next().await.context("socket closed before snapshot")??;
    Ok(serde_json::from_str(data.to_text()?)?)
}

#[arty::test]
async fn dashboard_resync_returns_full_history_then_resets_for_the_next_run(
    cx: arty::task::Context,
) -> Result<()> {
    with_controller(cx.scheduler().clone(), |c| async move {
        let mut flock = c.connect_ws("flock/live").await?;
        let roster = message(&mut flock).await?;
        assert_eq!(roster["birds"], json!([]));
        assert_eq!(
            roster["home"],
            json_body(c.get("flock").await?).await?["home"]
        );
        flock.close(None).await?;

        let mut ws = c.connect_ws("runs/local/live").await?;
        let initial = message(&mut ws).await?;
        assert_eq!(initial["type"], "snapshot");
        assert_eq!(initial["status"], "ready");
        assert_eq!(
            c.post("start", r#"{"wait_ms":100}"#).await?.status(),
            StatusCode::ACCEPTED
        );
        let tick = loop {
            let m = message(&mut ws).await?;
            if m["type"] == "tick" && m["series"][0]["second"].as_u64().is_some_and(|s| s > 0) {
                break m;
            }
        };
        ws.send(Message::Text("snapshot".into())).await?;
        let full = loop {
            let m = message(&mut ws).await?;
            if m["type"] == "snapshot" {
                break m;
            }
        };
        assert_eq!(full["generation"], initial["generation"]);
        assert!(full["sequence"].as_u64().unwrap() >= tick["sequence"].as_u64().unwrap());
        assert_eq!(full["series"][0]["second"], 0);
        assert!(
            full["series"].as_array().unwrap().len() > tick["series"].as_array().unwrap().len()
        );
        assert_eq!(c.post("stop", "").await?.status(), StatusCode::ACCEPTED);
        while message(&mut ws).await?["status"] != "stopped" {}
        ws.send(Message::Text("snapshot".into())).await?;
        let drained = message(&mut ws).await?;
        assert_eq!(drained["type"], "snapshot");
        let total: u64 = drained["series"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["calls"].as_u64().unwrap())
            .sum();
        assert!(total > 0);
        assert_eq!(drained["calls"]["count"], total);
        let receipt = json_body(c.post("next", "").await?).await?;
        let fresh = message(&mut ws).await?;
        assert_eq!(fresh["type"], "snapshot");
        assert_eq!(fresh["generation"], receipt["generation"]);
        assert_ne!(fresh["generation"], initial["generation"]);
        assert_eq!(fresh["calls"]["count"], 0);
        assert_eq!(fresh["series"], json!([]));
        ws.close(None).await?;
        Ok(())
    })
    .await
}

#[arty::test]
async fn fixture_enforces_host_origin_method_and_jsonrpc_errors(
    cx: arty::task::Context,
) -> Result<()> {
    install_test_tls();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let client = build_fetch_client(ClientOptions::plaintext(Duration::from_secs(5), 65536));
    fixture::alongside(cx.scheduler().clone(), listener, async {
        // Unknown path -> 404
        let not_found = client
            .get(format!("http://{addr}/other").as_str())
            .fetch()
            .await?;
        assert_eq!(not_found.status(), StatusCode::NOT_FOUND);

        // Forbidden Host header -> 403
        let bad_host = client
            .post(format!("http://{addr}/mcp").as_str())
            .header("host", "evil.example")
            .fetch()
            .await?;
        assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);

        // Forbidden Origin header -> 403
        let bad_origin = client
            .post(format!("http://{addr}/mcp").as_str())
            .header("origin", "https://evil.example")
            .fetch()
            .await?;
        assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

        // Allowed localhost origin with unsupported method -> 405
        let bad_method = client
            .get(format!("http://{addr}/mcp").as_str())
            .header("origin", format!("http://localhost:{}", addr.port()))
            .fetch()
            .await?;
        assert_eq!(bad_method.status(), StatusCode::METHOD_NOT_ALLOWED);

        let post = |body: &str| {
            let client = client.clone();
            let url = format!("http://{addr}/mcp");
            let bytes = body.as_bytes().to_vec();
            async move {
                let resp = client
                    .post(url.as_str())
                    .header("content-type", "application/json")
                    .bytes(BytesView::copied_from_slice(&bytes, &GlobalPool::new()))
                    .fetch()
                    .await?;
                let status = resp.status();
                let raw = resp.into_body().into_bytes().await?.to_bytes();
                Ok::<_, anyhow::Error>((status, raw))
            }
        };

        // Malformed JSON -> -32700, missing method -> -32600, unknown tool/prompt -> -32602, unknown method -> -32601
        for (payload, expected_code) in [
            ("{not-json", -32700_i64),
            (r#"{"jsonrpc":"2.0","id":1}"#, -32600),
            (
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"unknown"}}"#,
                -32602,
            ),
            (
                r#"{"jsonrpc":"2.0","id":3,"method":"prompts/get","params":{"name":"unknown"}}"#,
                -32602,
            ),
            (
                r#"{"jsonrpc":"2.0","id":4,"method":"prompts/get","params":{"name":"ask","arguments":{}}}"#,
                -32602,
            ),
            (r#"{"jsonrpc":"2.0","id":5,"method":"unknown/method"}"#, -32601),
        ] {
            let (status, raw) = post(payload).await?;
            assert_eq!(status, StatusCode::OK);
            let parsed: Value = serde_json::from_slice(&raw)?;
            assert_eq!(parsed["error"]["code"].as_i64(), Some(expected_code));
        }

        // Notification without id -> 202 Accepted
        let (status, _) = post(r#"{"jsonrpc":"2.0","method":"notifications/progress"}"#).await?;
        assert_eq!(status, StatusCode::ACCEPTED);

        Ok(())
    })
    .await
}

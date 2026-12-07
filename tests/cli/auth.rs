use super::{
    https::{HttpsResp, generate_https_pki, spawn_test_https},
    *,
};
use std::{
    net::TcpListener as StdTcpListener,
    sync::{Mutex, mpsc},
};

use rustls::ServerConfig;
use serde_json::json;

const SENTINEL_TOKEN: &str = "STARLING_SENTINEL_SECRET_9f8e7d6c5b4a";

struct RecordedRequest {
    method: String,
    rpc_method: Option<String>,
    authorization: Option<String>,
}

#[derive(Clone)]
enum AuthPeerMode {
    RequireBearer {
        expected: String,
        deny_status: StatusCode,
        fail_tool_call_status: Option<StatusCode>,
    },
    RedirectTo(String),
}

async fn spawn_auth_mcp_origin(
    scheduler: &arty::task::Scheduler,
    tls: Arc<ServerConfig>,
    mode: AuthPeerMode,
) -> (String, String, Arc<Mutex<Vec<RecordedRequest>>>, TestServer) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("https://{addr}");
    let url = format!("{origin}/mcp");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_ref = seen.clone();
    let server = spawn_test_https(scheduler, listener, tls, move |method, headers, body| {
        let seen = seen_ref.clone();
        let mode = mode.clone();
        async move {
            let auth = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let parsed_body = serde_json::from_slice::<Value>(&body).ok();
            let rpc_method = parsed_body
                .as_ref()
                .and_then(|v| v.get("method"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            seen.lock().unwrap().push(RecordedRequest {
                method: method.clone(),
                rpc_method: rpc_method.clone(),
                authorization: auth.clone(),
            });
            match mode {
                AuthPeerMode::RedirectTo(location) => HttpsResp {
                    status: StatusCode::FOUND,
                    headers: vec![("location", location)],
                    body: Vec::new(),
                },
                AuthPeerMode::RequireBearer {
                    expected,
                    deny_status,
                    fail_tool_call_status,
                } => {
                    if auth.as_deref() != Some(format!("Bearer {expected}").as_str()) {
                        return HttpsResp {
                            status: deny_status,
                            headers: vec![("content-type", "text/plain".into())],
                            body: b"unauthorized".to_vec(),
                        };
                    }
                    if method == "DELETE" {
                        return HttpsResp {
                            status: StatusCode::NO_CONTENT,
                            headers: Vec::new(),
                            body: Vec::new(),
                        };
                    }
                    let Some(msg) = parsed_body else {
                        return HttpsResp::json(
                            StatusCode::BAD_REQUEST,
                            &json!({"error": "bad json"}),
                        );
                    };
                    let rpc = msg["method"].as_str().unwrap_or("");
                    if rpc == "notifications/initialized" {
                        return HttpsResp {
                            status: StatusCode::ACCEPTED,
                            headers: Vec::new(),
                            body: Vec::new(),
                        };
                    }
                    if rpc == "tools/call"
                        && let Some(status) = fail_tool_call_status
                    {
                        return HttpsResp {
                            status,
                            headers: vec![("content-type", "text/plain".into())],
                            body: b"token expired".to_vec(),
                        };
                    }
                    let id = &msg["id"];
                    let header_ver = headers
                        .get("mcp-protocol-version")
                        .and_then(|v| v.to_str().ok());
                    let is_modern = header_ver == Some("2026-07-28");
                    match rpc {
                        "server/discover" => HttpsResp::json(
                            StatusCode::OK,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "resultType": "complete",
                                    "supportedVersions": ["2026-07-28"],
                                    "capabilities": { "tools": {} },
                                    "ttlMs": 0,
                                    "cacheScope": "private"
                                }
                            }),
                        ),
                        "initialize" => {
                            let ver = msg["params"]["protocolVersion"]
                                .as_str()
                                .unwrap_or("2025-11-25");
                            let mut resp = HttpsResp::json(
                                StatusCode::OK,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "protocolVersion": ver,
                                        "capabilities": { "tools": {} },
                                        "serverInfo": { "name": "auth-fixture", "version": "1" }
                                    }
                                }),
                            );
                            resp.headers
                                .push(("mcp-session-id", "sess-auth-01".to_owned()));
                            resp
                        }
                        "tools/list" => {
                            let mut result = json!({
                                "tools": [{
                                    "name": "status",
                                    "inputSchema": { "type": "object" }
                                }]
                            });
                            if is_modern {
                                result["resultType"] = json!("complete");
                                result["ttlMs"] = json!(0);
                                result["cacheScope"] = json!("private");
                            }
                            HttpsResp::json(
                                StatusCode::OK,
                                &json!({"jsonrpc": "2.0", "id": id, "result": result}),
                            )
                        }
                        "tools/call" => HttpsResp::json(
                            StatusCode::OK,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [{ "type": "text", "text": "ready" }],
                                    "isError": false
                                }
                            }),
                        ),
                        _ => HttpsResp::json(
                            StatusCode::OK,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32601, "message": "method not found" }
                            }),
                        ),
                    }
                }
            }
        }
    });
    (origin, url, seen, server)
}

fn auth_workload_yaml(
    url_a: &str,
    origin_a: &str,
    url_b: &str,
    protocol: &str,
    bearer_env: &str,
) -> String {
    serde_yaml_ng::to_string(&json!({
        "run": { "name": "Origin scoped auth", "mode": "once", "duration": "2s", "seed": 1 },
        "target": {
            "url": url_a,
            "protocol": protocol,
            "endpoints": {
                "origin_b": url_b,
                "same_origin_alt": format!("{origin_a}/alt/mcp")
            },
            "auth": {
                "bearer_env": bearer_env,
                "origin": origin_a
            }
        },
        "load": { "users": 1, "threads": 1, "wait": 0, "timeout": "3s" },
        "report": { "formats": ["html", "json", "yaml", "csv", "junit"] },
        "tasks": [{
            "name": "status_ok",
            "tool": "status",
            "weight": 1,
            "assert_exists": "/content/0/text"
        }]
    }))
    .unwrap()
}

async fn run_auth_cli(work: &Path, ca_file: &Path, args: &[&str]) -> std::process::Output {
    timeout(
        Duration::from_secs(15),
        starling()
            .current_dir(work)
            .env("SSL_CERT_FILE", ca_file)
            .env("STARLING_TEST_BEARER", SENTINEL_TOKEN)
            .args(args)
            .output(),
    )
    .await
    .unwrap()
    .unwrap()
}

fn assert_no_secret_in_dir(dir: &Path, secret: &str) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let bytes = fs::read(&path).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains(secret),
                "secret leaked into {}",
                path.display()
            );
        }
    }
}

#[arty::test]
async fn two_https_origins_scope_bearer_token_and_prevent_cross_origin_or_redirect_leakage(
    cx: arty::task::Context,
) {
    let pki = generate_https_pki();
    let work = tempdir().unwrap();
    let ca_file = work.path().join("ca.pem");
    fs::write(&ca_file, &pki.ca_pem).unwrap();

    let (origin_a, url_a, seen_a, server_a) = spawn_auth_mcp_origin(
        cx.scheduler(),
        pki.server_config.clone(),
        AuthPeerMode::RequireBearer {
            expected: SENTINEL_TOKEN.into(),
            deny_status: StatusCode::UNAUTHORIZED,
            fail_tool_call_status: None,
        },
    )
    .await;
    let (origin_b, url_b, seen_b, server_b) = spawn_auth_mcp_origin(
        cx.scheduler(),
        pki.server_config.clone(),
        AuthPeerMode::RequireBearer {
            expected: "OTHER_TOKEN".into(),
            deny_status: StatusCode::UNAUTHORIZED,
            fail_tool_call_status: None,
        },
    )
    .await;

    // 1. Both 2025-11-25 (with notifications/initialized + DELETE close) and 2026-07-28 succeed against Origin A.
    for (proto, report_name) in [("2025-11-25", "rep-2025"), ("2026-07-28", "rep-2026")] {
        seen_a.lock().unwrap().clear();
        let cfg_name = format!("work-{proto}.yaml");
        fs::write(
            work.path().join(&cfg_name),
            auth_workload_yaml(&url_a, &origin_a, &url_b, proto, "STARLING_TEST_BEARER"),
        )
        .unwrap();

        let out = run_auth_cli(
            work.path(),
            &ca_file,
            &[
                "run",
                "--headless",
                "--config",
                &cfg_name,
                "--report",
                report_name,
            ],
        )
        .await;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "stdout={stdout} stderr={stderr}");
        assert!(!stdout.contains(SENTINEL_TOKEN));
        assert!(!stderr.contains(SENTINEL_TOKEN));

        let report_dir = work.path().join(report_name);
        let summary = read(&report_dir, "summary.json");
        assert_eq!(summary["status"], "completed");
        assert_eq!(summary["calls"]["count"], 1);
        assert_eq!(summary["calls"]["failed"], 0);
        assert_no_secret_in_dir(&report_dir, SENTINEL_TOKEN);

        // Every request to Origin A carried the exact Bearer header; Origin B received zero requests.
        let reqs_a = seen_a.lock().unwrap();
        assert!(!reqs_a.is_empty());
        assert!(
            reqs_a
                .iter()
                .all(|r| r.authorization.as_deref() == Some(&format!("Bearer {SENTINEL_TOKEN}")))
        );
        if proto == "2025-11-25" {
            assert!(
                reqs_a
                    .iter()
                    .any(|r| r.rpc_method.as_deref() == Some("initialize"))
            );
            assert!(
                reqs_a
                    .iter()
                    .any(|r| r.rpc_method.as_deref() == Some("notifications/initialized"))
            );
            assert!(reqs_a.iter().any(|r| r.method == "DELETE"));
        } else {
            assert!(
                reqs_a
                    .iter()
                    .any(|r| r.rpc_method.as_deref() == Some("server/discover"))
            );
        }
        assert!(
            reqs_a
                .iter()
                .any(|r| r.rpc_method.as_deref() == Some("tools/list"))
        );
        assert!(
            reqs_a
                .iter()
                .any(|r| r.rpc_method.as_deref() == Some("tools/call"))
        );
        assert!(seen_b.lock().unwrap().is_empty());
    }

    // 2. Selecting Origin B or a different named endpoint on Origin A fails closed with 0 requests sent.
    seen_a.lock().unwrap().clear();
    seen_b.lock().unwrap().clear();
    for (ep, rep) in [("origin_b", "rep-b"), ("same_origin_alt", "rep-alt")] {
        let out = run_auth_cli(
            work.path(),
            &ca_file,
            &[
                "run",
                "--headless",
                "--config",
                "work-2025-11-25.yaml",
                "--endpoint",
                ep,
                "--report",
                rep,
            ],
        )
        .await;
        assert!(!out.status.success());
        assert!(!work.path().join(rep).exists());
        assert!(!String::from_utf8_lossy(&out.stderr).contains(SENTINEL_TOKEN));
    }
    assert!(seen_a.lock().unwrap().is_empty());
    assert!(seen_b.lock().unwrap().is_empty());

    // 3. starling check --url with --bearer-env + --auth-origin succeeds on Origin A and fails closed on Origin B.
    let check_ok = run_auth_cli(
        work.path(),
        &ca_file,
        &[
            "check",
            "--url",
            &url_a,
            "--protocol",
            "2025-11-25",
            "--bearer-env",
            "STARLING_TEST_BEARER",
            "--auth-origin",
            &origin_a,
            "--report",
            "check-a",
        ],
    )
    .await;
    assert!(
        check_ok.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&check_ok.stderr)
    );
    assert_no_secret_in_dir(&work.path().join("check-a"), SENTINEL_TOKEN);
    assert_eq!(
        read(&work.path().join("check-a"), "conformance.json")["verdict"],
        "pass"
    );

    seen_b.lock().unwrap().clear();
    let check_wrong_origin = run_auth_cli(
        work.path(),
        &ca_file,
        &[
            "check",
            "--url",
            &url_b,
            "--protocol",
            "2025-11-25",
            "--bearer-env",
            "STARLING_TEST_BEARER",
            "--auth-origin",
            &origin_a,
            "--report",
            "check-b",
        ],
    )
    .await;
    assert!(!check_wrong_origin.status.success());
    assert!(seen_b.lock().unwrap().is_empty());
    assert!(!String::from_utf8_lossy(&check_wrong_origin.stderr).contains(SENTINEL_TOKEN));

    // 4. 302 redirect from Origin R -> Origin B must NOT follow redirect or forward credential.
    let (origin_r, url_r, seen_r, server_r) = spawn_auth_mcp_origin(
        cx.scheduler(),
        pki.server_config.clone(),
        AuthPeerMode::RedirectTo(url_b.clone()),
    )
    .await;
    seen_b.lock().unwrap().clear();
    fs::write(
        work.path().join("redirect.yaml"),
        auth_workload_yaml(
            &url_r,
            &origin_r,
            &url_b,
            "2025-11-25",
            "STARLING_TEST_BEARER",
        ),
    )
    .unwrap();
    let redir_out = run_auth_cli(
        work.path(),
        &ca_file,
        &[
            "run",
            "--headless",
            "--config",
            "redirect.yaml",
            "--report",
            "rep-redir",
        ],
    )
    .await;
    assert!(!redir_out.status.success());
    assert!(!seen_r.lock().unwrap().is_empty());
    assert!(
        seen_b.lock().unwrap().is_empty(),
        "Origin B must receive zero requests after redirect"
    );
    assert_no_secret_in_dir(&work.path().join("rep-redir"), SENTINEL_TOKEN);

    // Silence unused origin_b warning while keeping it for clarity.
    assert_ne!(origin_a, origin_b);
    server_r.stop();
    server_b.stop();
    server_a.stop();
}

#[arty::test]
async fn denied_credentials_401_403_and_mid_run_expiry_fail_without_anonymous_fallback(
    cx: arty::task::Context,
) {
    let pki = generate_https_pki();
    let work = tempdir().unwrap();
    let ca_file = work.path().join("ca.pem");
    fs::write(&ca_file, &pki.ca_pem).unwrap();

    for (status, tag) in [
        (StatusCode::UNAUTHORIZED, "401"),
        (StatusCode::FORBIDDEN, "403"),
    ] {
        let (origin, url, seen, server) = spawn_auth_mcp_origin(
            cx.scheduler(),
            pki.server_config.clone(),
            AuthPeerMode::RequireBearer {
                expected: "DIFFERENT_EXPECTED_TOKEN".into(),
                deny_status: status,
                fail_tool_call_status: None,
            },
        )
        .await;
        let cfg_name = format!("denied-{tag}.yaml");
        fs::write(
            work.path().join(&cfg_name),
            auth_workload_yaml(&url, &origin, &url, "2025-11-25", "STARLING_TEST_BEARER"),
        )
        .unwrap();
        let rep = format!("rep-{tag}");
        let out = run_auth_cli(
            work.path(),
            &ca_file,
            &["run", "--headless", "--config", &cfg_name, "--report", &rep],
        )
        .await;
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains(SENTINEL_TOKEN));
        let summary = read(&work.path().join(&rep), "summary.json");
        assert_eq!(summary["status"], "failed");
        assert_eq!(summary["operations"]["initialize"]["outcomes"]["auth"], 1);
        assert_no_secret_in_dir(&work.path().join(&rep), SENTINEL_TOKEN);
        // Must never retry anonymously after denial.
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .all(|r| r.authorization.is_some())
        );

        let check_rep = format!("check-{tag}");
        let check_out = run_auth_cli(
            work.path(),
            &ca_file,
            &[
                "check",
                "--url",
                &url,
                "--protocol",
                "2025-11-25",
                "--bearer-env",
                "STARLING_TEST_BEARER",
                "--auth-origin",
                &origin,
                "--report",
                &check_rep,
            ],
        )
        .await;
        assert!(!check_out.status.success());
        assert!(!String::from_utf8_lossy(&check_out.stderr).contains(SENTINEL_TOKEN));
        assert_no_secret_in_dir(&work.path().join(&check_rep), SENTINEL_TOKEN);
        server.stop();
    }

    // Mid-run 401 expiry during tools/call fails the run with auth outcome.
    let (origin_exp, url_exp, _, server_exp) = spawn_auth_mcp_origin(
        cx.scheduler(),
        pki.server_config.clone(),
        AuthPeerMode::RequireBearer {
            expected: SENTINEL_TOKEN.into(),
            deny_status: StatusCode::UNAUTHORIZED,
            fail_tool_call_status: Some(StatusCode::UNAUTHORIZED),
        },
    )
    .await;
    fs::write(
        work.path().join("expire.yaml"),
        auth_workload_yaml(
            &url_exp,
            &origin_exp,
            &url_exp,
            "2026-07-28",
            "STARLING_TEST_BEARER",
        ),
    )
    .unwrap();
    let exp_out = run_auth_cli(
        work.path(),
        &ca_file,
        &[
            "run",
            "--headless",
            "--config",
            "expire.yaml",
            "--report",
            "rep-exp",
        ],
    )
    .await;
    assert!(!exp_out.status.success());
    let summary = read(&work.path().join("rep-exp"), "summary.json");
    assert_eq!(summary["status"], "failed");
    assert_eq!(summary["calls"]["outcomes"]["auth"], 1);
    assert_no_secret_in_dir(&work.path().join("rep-exp"), SENTINEL_TOKEN);
    server_exp.stop();
}

#[arty::test]
async fn plaintext_missing_or_invalid_env_and_validate_perform_zero_network_traffic() {
    let work = tempdir().unwrap();
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let http_url = format!("http://{addr}/mcp");
    let https_origin = format!("https://{addr}");
    let https_url = format!("{https_origin}/mcp");

    // Plaintext HTTP target with CLI auth is rejected before connecting.
    let plain_out = starling()
        .current_dir(work.path())
        .env("STARLING_TEST_BEARER", SENTINEL_TOKEN)
        .args([
            "check",
            "--url",
            &http_url,
            "--bearer-env",
            "STARLING_TEST_BEARER",
            "--auth-origin",
            &format!("http://{addr}"),
            "--report",
            "unused-plain",
        ])
        .output()
        .await
        .unwrap();
    assert!(!plain_out.status.success());
    assert!(!String::from_utf8_lossy(&plain_out.stderr).contains(SENTINEL_TOKEN));

    // Write valid HTTPS auth workload pointing to our nonblocking listener.
    fs::write(
        work.path().join("auth.yaml"),
        auth_workload_yaml(
            &https_url,
            &https_origin,
            "https://other.example:8443/mcp",
            "2025-11-25",
            "STARLING_TEST_BEARER",
        ),
    )
    .unwrap();

    // validate succeeds offline even when STARLING_TEST_BEARER is unset, and does not leak when it IS set.
    for val in [None, Some(SENTINEL_TOKEN)] {
        let mut cmd = starling();
        cmd.current_dir(work.path())
            .env_remove("STARLING_TEST_BEARER")
            .args(["validate", "--config", "auth.yaml"]);
        if let Some(v) = val {
            cmd.env("STARLING_TEST_BEARER", v);
        }
        let out = cmd.output().await.unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "stdout={stdout} stderr={stderr}");
        assert!(stdout.contains("STARLING_TEST_BEARER"), "{stdout}");
        assert!(!stdout.contains(SENTINEL_TOKEN));
        assert!(!stderr.contains(SENTINEL_TOKEN));
    }

    // Missing, empty, whitespace-only, and CR-LF env values fail closed naming variable name, never the value.
    for bad in [
        None,
        Some(""),
        Some("   "),
        Some("STARLING_SENTINEL_SECRET_9f8e7d6c5b4a\r\nX-Evil: 1"),
    ] {
        let mut cmd = starling();
        cmd.current_dir(work.path())
            .env_remove("STARLING_TEST_BEARER")
            .args([
                "run",
                "--headless",
                "--config",
                "auth.yaml",
                "--report",
                "unused-bad",
            ]);
        if let Some(v) = bad {
            cmd.env("STARLING_TEST_BEARER", v);
        }
        let out = cmd.output().await.unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success());
        assert!(stderr.contains("STARLING_TEST_BEARER"), "{stderr}");
        assert!(!stderr.contains(SENTINEL_TOKEN), "{stderr}");
    }

    // Reject conflicting YAML target.auth + CLI flags, check --demo with auth, and bird without --config.
    for args in [
        vec![
            "validate",
            "--config",
            "auth.yaml",
            "--bearer-env",
            "OTHER_TOKEN",
            "--auth-origin",
            &https_origin,
        ],
        vec![
            "check",
            "--demo",
            "--bearer-env",
            "STARLING_TEST_BEARER",
            "--auth-origin",
            &https_origin,
        ],
        vec![
            "bird",
            "--id",
            "wing-auth",
            "--home",
            &format!("http://{addr}"),
            "--bearer-env",
            "STARLING_TEST_BEARER",
            "--auth-origin",
            &https_origin,
        ],
    ] {
        let out = starling()
            .current_dir(work.path())
            .env("STARLING_TEST_BEARER", SENTINEL_TOKEN)
            .args(&args)
            .output()
            .await
            .unwrap();
        assert!(!out.status.success(), "expected failure for {args:?}");
        assert!(!String::from_utf8_lossy(&out.stderr).contains(SENTINEL_TOKEN));
    }

    // Confirm zero TCP connections reached the listener across all checks above.
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[arty::test]
async fn live_dashboard_frames_do_not_leak_target_auth_secrets(cx: arty::task::Context) {
    let pki = generate_https_pki();
    let work = tempdir().unwrap();
    let ca_file = work.path().join("ca.pem");
    fs::write(&ca_file, &pki.ca_pem).unwrap();

    let (origin_a, url_a, _, server_a) = spawn_auth_mcp_origin(
        cx.scheduler(),
        pki.server_config.clone(),
        AuthPeerMode::RequireBearer {
            expected: SENTINEL_TOKEN.into(),
            deny_status: StatusCode::UNAUTHORIZED,
            fail_tool_call_status: None,
        },
    )
    .await;
    fs::write(
        work.path().join("dash.yaml"),
        auth_workload_yaml(
            &url_a,
            &origin_a,
            "https://other.example:8443/mcp",
            "2025-11-25",
            "STARLING_TEST_BEARER",
        ),
    )
    .unwrap();

    let mut child = starling()
        .current_dir(work.path())
        .env("SSL_CERT_FILE", &ca_file)
        .env("STARLING_TEST_BEARER", SENTINEL_TOKEN)
        .args([
            "run",
            "--web",
            "--listen",
            "127.0.0.1:0",
            "--config",
            "dash.yaml",
            "--report",
            "dash-report",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let dashboard_url = timeout(
        Duration::from_secs(10),
        announced(&mut lines, "Dashboard: "),
    )
    .await
    .unwrap();
    let http = dashboard_client();

    // Inspect initial /api/v1/runs/local JSON and WebSocket /api/v1/runs/local/live snapshot.
    let (status, raw_ready) = http
        .request(
            "GET",
            &format!("{dashboard_url}/api/v1/runs/local"),
            &[],
            &[],
        )
        .await;
    assert_eq!(status, 200);
    let ready_text = String::from_utf8_lossy(&raw_ready);
    assert!(!ready_text.contains(SENTINEL_TOKEN));
    assert!(!ready_text.contains("STARLING_TEST_BEARER"));

    let parsed_dash = url::Url::parse(&dashboard_url).unwrap();
    let dash_host = parsed_dash.host_str().unwrap();
    let dash_port = parsed_dash.port().unwrap();
    let ws_tcp = TcpStream::connect((dash_host, dash_port)).await.unwrap();
    let (mut ws, _) = async_tungstenite::client_async(
        format!("ws://{dash_host}:{dash_port}/api/v1/runs/local/live"),
        ws_tcp,
    )
    .await
    .unwrap();
    let ws_initial = ws.next().await.unwrap().unwrap().into_text().unwrap();
    assert!(!ws_initial.contains(SENTINEL_TOKEN));
    assert!(!ws_initial.contains("STARLING_TEST_BEARER"));

    // Start run via dashboard and wait for completion.
    let (start_status, _) = http
        .request(
            "POST",
            &format!("{dashboard_url}/api/v1/runs/local/start"),
            &[("x-starling-control", "1")],
            b"{}",
        )
        .await;
    assert_eq!(start_status, 202);
    let final_snap = loop {
        let frame_text = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(!frame_text.contains(SENTINEL_TOKEN));
        assert!(!frame_text.contains("STARLING_TEST_BEARER"));
        let parsed: Value = serde_json::from_str(&frame_text).unwrap();
        if parsed["status"] == "completed" {
            break parsed;
        }
    };
    let _ = ws.close(None).await;
    let final_text = serde_json::to_string(&final_snap).unwrap();
    assert!(!final_text.contains(SENTINEL_TOKEN));
    assert!(!final_text.contains("STARLING_TEST_BEARER"));
    assert_eq!(final_snap["calls"]["count"], 1);
    assert_eq!(final_snap["calls"]["failed"], 0);
    assert_no_secret_in_dir(&work.path().join("dash-report"), SENTINEL_TOKEN);

    let _ = child.kill();
    let _ = child.status().await;
    server_a.stop();
}

#[cfg(feature = "otlp")]
#[arty::test]
async fn otlp_export_never_contains_target_bearer_secret(cx: arty::task::Context) {
    let pki = generate_https_pki();
    let work = tempdir().unwrap();
    let ca_file = work.path().join("ca.pem");
    fs::write(&ca_file, &pki.ca_pem).unwrap();

    let (origin_a, url_a, _, server_a) = spawn_auth_mcp_origin(
        cx.scheduler(),
        pki.server_config.clone(),
        AuthPeerMode::RequireBearer {
            expected: SENTINEL_TOKEN.into(),
            deny_status: StatusCode::UNAUTHORIZED,
            fail_tool_call_status: Some(StatusCode::UNAUTHORIZED),
        },
    )
    .await;
    let otlp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let otlp_endpoint = format!("http://{}", otlp_listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let otlp_peer = spawn_test_http(cx.scheduler(), otlp_listener, move |req| {
        let tx = tx.clone();
        async move {
            tx.send(req.body).unwrap();
            TestHttpResp {
                status: StatusCode::OK,
                content_type: "application/x-protobuf",
                body: Vec::new(),
            }
        }
    });

    fs::write(
        work.path().join("otlp-auth.yaml"),
        auth_workload_yaml(
            &url_a,
            &origin_a,
            "https://other.example:8443/mcp",
            "2026-07-28",
            "STARLING_TEST_BEARER",
        ),
    )
    .unwrap();
    let out = timeout(
        Duration::from_secs(15),
        starling()
            .current_dir(work.path())
            .env("SSL_CERT_FILE", &ca_file)
            .env("STARLING_TEST_BEARER", SENTINEL_TOKEN)
            .env("STARLING_TELEMETRY", "stderr,otlp")
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp_endpoint)
            .args([
                "run",
                "--headless",
                "--config",
                "otlp-auth.yaml",
                "--report",
                "otlp-report",
            ])
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains(SENTINEL_TOKEN));
    let mut exported = 0usize;
    while let Ok(bytes) = rx.try_recv() {
        exported += 1;
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains(SENTINEL_TOKEN), "secret leaked in OTLP");
        assert!(
            !text.contains("STARLING_TEST_BEARER"),
            "env var leaked in OTLP"
        );
    }
    assert!(exported >= 3, "expected logs, traces, and metrics exports");
    assert_no_secret_in_dir(&work.path().join("otlp-report"), SENTINEL_TOKEN);

    otlp_peer.stop();
    server_a.stop();
}

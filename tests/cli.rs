use std::{
    fmt::Write as _,
    fs,
    future::Future,
    path::Path,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_io::Timer;
use async_net::{TcpListener, TcpStream};
use async_process::{Child, ChildStdout, Command};
use futures_util::{
    AsyncBufReadExt, AsyncReadExt, AsyncWriteExt,
    future::{Either, select},
    io::BufReader,
    stream::StreamExt,
};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use serde_json::Value;
use tempfile::{TempDir, tempdir};

const BIN: &str = env!("CARGO_BIN_EXE_starling");
const SAMPLE: &str = include_str!("../examples/local.toml");

#[path = "cli/auth.rs"]
mod auth;
#[path = "cli/compare.rs"]
mod compare;
#[path = "cli/conformance.rs"]
mod conformance;
#[path = "cli/examples.rs"]
mod examples;
#[path = "cli/https.rs"]
mod https;
#[path = "cli/protocol.rs"]
mod protocol;
#[path = "cli/telemetry.rs"]
mod telemetry;
#[path = "cli/upstream_conformance.rs"]
mod upstream_conformance;

fn run_arty_test<F, Fut>(f: F)
where
    F: FnOnce(arty::task::Context) -> Fut + Send,
    Fut: Future<Output = ()>,
{
    let runtime = arty::runtime::Runtime::builder()
        .workers(arty::runtime::policy::WorkersPolicy::at_most(1))
        .monitor(arty::runtime::policy::MonitorPolicy::disabled())
        .build()
        .expect("build test arty runtime");
    runtime.scheduler().block_on(f).expect("test task failed");
    runtime.stop().expect("stop test arty runtime");
}

async fn sleep(duration: Duration) {
    Timer::after(duration).await;
}

async fn timeout<F: Future>(duration: Duration, fut: F) -> Result<F::Output, ()> {
    let timer = Timer::after(duration);
    futures_util::pin_mut!(fut, timer);
    match select(fut, timer).await {
        Either::Left((out, _)) => Ok(out),
        Either::Right((_, _)) => Err(()),
    }
}

fn starling() -> Command {
    let mut command = Command::new(BIN);
    command
        .env_remove("STARLING_TELEMETRY")
        .env_remove("STARLING_LOG_LEVEL");
    command
}

async fn announced(
    lines: &mut futures_util::io::Lines<BufReader<ChildStdout>>,
    prefix: &str,
) -> String {
    while let Some(line) = lines.next().await {
        let line = line.unwrap();
        if let Some(value) = line.strip_prefix(prefix) {
            return value.to_owned();
        }
    }
    panic!("process exited before printing {prefix}");
}

async fn fixture() -> (Child, String) {
    let mut child = starling()
        .args(["fixture", "--listen", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap()).lines();
    let url = timeout(Duration::from_secs(8), announced(&mut reader, "Fixture: "))
        .await
        .unwrap();
    (child, url)
}

async fn run(config: String, expect_success: bool) -> (TempDir, Value) {
    run_file(config, "test.toml", &[], expect_success).await
}

async fn run_file(
    config: String,
    name: &str,
    overrides: &[&str],
    expect_success: bool,
) -> (TempDir, Value) {
    let work = tempdir().unwrap();
    fs::write(work.path().join(name), config).unwrap();
    let output = timeout(
        Duration::from_secs(12),
        starling()
            .current_dir(work.path())
            .args(["run", "--headless", "--config", name, "--report", "report"])
            .args(overrides)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    let report = work.path().join("report");
    let summary = read(&report, "summary.json");
    assert_eq!(
        output.status.success(),
        expect_success,
        "stderr={} summary={summary}",
        String::from_utf8_lossy(&output.stderr)
    );
    (work, summary)
}

fn read(dir: &Path, file: &str) -> Value {
    serde_json::from_slice(&fs::read(dir.join(file)).unwrap()).unwrap()
}

struct TestClient;

impl TestClient {
    async fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> (u16, Vec<u8>) {
        let parsed = url::Url::parse(url).unwrap();
        let host = parsed.host_str().unwrap();
        let port = parsed.port_or_known_default().unwrap();
        let path = match parsed.query() {
            Some(q) => format!("{}?{q}", parsed.path()),
            None => parsed.path().to_owned(),
        };
        let mut stream = TcpStream::connect((host, port)).await.unwrap();
        let mut head = String::new();
        let _ = write!(head, "{method} {path} HTTP/1.1\r\n");
        let _ = write!(head, "Host: {host}:{port}\r\n");
        let _ = write!(head, "Content-Length: {}\r\n", body.len());
        head.push_str("Connection: close\r\n");
        for (k, v) in headers {
            let _ = write!(head, "{k}: {v}\r\n");
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).await.unwrap();
        if !body.is_empty() {
            stream.write_all(body).await.unwrap();
        }
        stream.flush().await.unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP response terminator");
        let mut storage = [httparse::EMPTY_HEADER; 64];
        let mut parsed_resp = httparse::Response::new(&mut storage);
        parsed_resp.parse(&raw[..split + 4]).unwrap();
        (parsed_resp.code.unwrap(), raw[split + 4..].to_vec())
    }
}

async fn snapshot(http: &TestClient, url: &str) -> Value {
    let (status, bytes) = http.request("GET", url, &[], &[]).await;
    assert!((200..300).contains(&status), "status={status}");
    serde_json::from_slice(&bytes).unwrap()
}

fn dashboard_client() -> TestClient {
    TestClient
}

struct TestServer {
    stop: Arc<AtomicBool>,
    addr: std::net::SocketAddr,
}

impl TestServer {
    fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(self.addr);
    }
}

struct TestHttpReq {
    #[cfg_attr(not(feature = "otlp"), allow(dead_code))]
    path: String,
    headers: HeaderMap,
    body: Vec<u8>,
}

struct TestHttpResp {
    status: StatusCode,
    content_type: &'static str,
    body: Vec<u8>,
}

fn spawn_test_http<F, Fut>(
    scheduler: &arty::task::Scheduler,
    listener: TcpListener,
    handler: F,
) -> TestServer
where
    F: Fn(TestHttpReq) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = TestHttpResp> + Send + 'static,
{
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let handler = Arc::new(handler);
    let conn_sched = scheduler.clone();
    scheduler.spawn(move |_| async move {
        while !stop_flag.load(Ordering::SeqCst) {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
            let handler = handler.clone();
            conn_sched.spawn(move |_| async move {
                let mut buf = Vec::with_capacity(4096);
                let mut tmp = [0u8; 4096];
                loop {
                    let header_end = loop {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                        match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    };
                    let (path, headers, content_length, keep_alive) = {
                        let mut storage = [httparse::EMPTY_HEADER; 64];
                        let mut parsed = httparse::Request::new(&mut storage);
                        if !matches!(parsed.parse(&buf[..header_end]), Ok(httparse::Status::Complete(_))) {
                            return;
                        }
                        let mut headers = HeaderMap::new();
                        for h in parsed.headers {
                            if let (Ok(k), Ok(v)) = (
                                HeaderName::from_bytes(h.name.as_bytes()),
                                HeaderValue::from_bytes(h.value),
                            ) {
                                headers.append(k, v);
                            }
                        }
                        let len = headers
                            .get("content-length")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        let keep_alive = !headers
                            .get("connection")
                            .and_then(|v| v.to_str().ok())
                            .is_some_and(|v| v.eq_ignore_ascii_case("close"));
                        (parsed.path.unwrap_or("/").to_owned(), headers, len, keep_alive)
                    };
                    buf.drain(..header_end);
                    while buf.len() < content_length {
                        match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let body: Vec<u8> = buf.drain(..content_length).collect();
                    let resp = handler(TestHttpReq {
                        path,
                        headers,
                        body,
                    })
                    .await;
                    let reason = resp.status.canonical_reason().unwrap_or("");
                    let head = format!(
                        "HTTP/1.1 {} {reason}\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: {}\r\n\r\n",
                        resp.status.as_u16(),
                        resp.content_type,
                        resp.body.len(),
                        if keep_alive { "keep-alive" } else { "close" }
                    );
                    if stream.write_all(head.as_bytes()).await.is_err()
                        || (!resp.body.is_empty() && stream.write_all(&resp.body).await.is_err())
                        || stream.flush().await.is_err()
                    {
                        return;
                    }
                    if !keep_alive {
                        return;
                    }
                }
            });
        }
    });
    TestServer { stop, addr }
}

fn config(url: &str) -> String {
    SAMPLE
        .replace("http://127.0.0.1:8081/mcp", url)
        .replace("30s", "2s")
}

#[test]
fn init_produces_usable_workloads_outside_the_checkout_and_preserves_user_files() {
    let work = tempdir().unwrap();
    let cli = |args: &[&str]| {
        std::process::Command::new(BIN)
            .current_dir(work.path())
            .args(args)
            .output()
            .unwrap()
    };
    assert!(cli(&["init"]).status.success());
    assert!(cli(&["validate"]).status.success());
    let default = work.path().join("starling.yaml");
    fs::write(&default, "my existing workload").unwrap();
    assert!(!cli(&["init"]).status.success());
    assert_eq!(fs::read_to_string(default).unwrap(), "my existing workload");
    assert!(cli(&["init", "custom.toml"]).status.success());
    assert!(
        cli(&["validate", "--config", "custom.toml"])
            .status
            .success()
    );
    assert!(!cli(&["init", "custom.txt"]).status.success());
    assert!(!work.path().join("custom.txt").exists());
}

#[test]
fn standalone_demo_runs_without_a_file_or_external_fixture() {
    run_arty_test(|_| async {
        let work = tempdir().unwrap();
        let output = timeout(
            Duration::from_secs(12),
            starling()
                .current_dir(work.path())
                .args(["demo", "--duration", "1s", "--report", "demo-report"])
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let dir = work.path().join("demo-report");
        let s = read(&dir, "summary.json");
        assert_eq!(s["status"], "completed");
        assert_eq!(s["run"]["wait_ms"], 0);
        assert!(s["calls"]["count"].as_u64().unwrap() > 0);
        assert_eq!(s["calls"]["failed"], 0);
        assert!(dir.join("index.html").is_file());
        assert!(!work.path().join("starling.yaml").exists());
    });
}

#[test]
fn malformed_workload_reports_location_without_echoing_arguments() {
    let work = tempdir().unwrap();
    let path = work.path().join("bad.toml");
    fs::write(
        &path,
        SAMPLE.replace(
            "arguments = { text = \"hello\" }",
            "arguments = 'PRIVATE_INVALID_VALUE'",
        ),
    )
    .unwrap();
    let output = std::process::Command::new(BIN)
        .args(["validate", "--config"])
        .arg(path)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid workload TOML at line"));
    assert!(!stderr.contains("PRIVATE_INVALID_VALUE"));
}

#[test]
fn failed_bird_reports_its_final_counts_without_starting_the_controller() {
    run_arty_test(|_| async {
        let work = tempdir().unwrap();
        timeout(Duration::from_secs(15), async {
            let mut controller = starling()
                .current_dir(work.path())
                .args(["demo", "--web", "--report", "controller"])
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut lines = BufReader::new(controller.stdout.take().unwrap()).lines();
            let target = announced(&mut lines, "Demo fixture: ").await;
            let url = announced(&mut lines, "Dashboard: ").await;
            let home = announced(&mut lines, "Bird telemetry: ").await;
            let yaml = format!(
                "run: {{ name: Bird failure, duration: 1s, seed: 42 }}\n\
                target: {{ url: '{target}', protocol: auto }}\n\
                load: {{ users: 1, wait: 250ms, timeout: 2s }}\n\
                tasks: [{{ tool: status, weight: 1, assert_exists: /missing }}]\n"
            );
            fs::write(work.path().join("bird.yaml"), yaml).unwrap();
            let out = starling()
                .current_dir(work.path())
                .args([
                    "bird",
                    "--id",
                    "wing",
                    "--home",
                    &home,
                    "--config",
                    "bird.yaml",
                    "--protocol",
                    "2025-03-26",
                    "--report",
                    "wing",
                ])
                .kill_on_drop(true)
                .output()
                .await
                .unwrap();
            assert_eq!(
                out.status.code(),
                Some(1),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let report = read(&work.path().join("wing"), "summary.json");
            assert_eq!(report["run"]["protocol"], "2025-03-26");
            assert_eq!(report["protocols"], serde_json::json!(["2025-03-26"]));
            let failed = report["calls"]["failed"].as_u64().unwrap();
            assert!(failed > 0);
            let end = String::from_utf8_lossy(&out.stderr)
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|row| row["event"] == "run_finished")
                .expect("missing bird completion log");
            assert_eq!(end["role"], "bird");
            assert_eq!(end["birdId"], "wing");
            assert_eq!(end["status"], "failed");
            assert_eq!(end["failed"], failed);
            assert_eq!(
                report["operations"]["tools/call/status"]["outcomes"]["assertion"],
                failed
            );
            let http = dashboard_client();
            let roster = snapshot(&http, &format!("{url}/api/v1/flock")).await;
            let birds = roster["birds"].as_array().unwrap();
            assert_eq!(birds.len(), 1);
            assert_eq!(birds[0]["id"], "wing");
            assert_eq!(birds[0]["state"], "failed");
            assert_eq!(birds[0]["requests"], report["calls"]["count"]);
            assert_eq!(birds[0]["failed"], failed);
            let local = snapshot(&http, &format!("{url}/api/v1/runs/local")).await;
            assert_eq!(local["status"], "ready");
            assert_eq!(local["calls"]["count"], 0);
            controller.kill().unwrap();
        })
        .await
        .expect("bird did not finish and report its failure");
    });
}

#[arty::test]
async fn dashboard_fails_without_overwriting_an_existing_report_file() {
    let work = tempdir().unwrap();
    timeout(Duration::from_secs(12), async {
        let mut child = starling()
            .current_dir(work.path())
            .args([
                "demo",
                "--web",
                "--duration",
                "1s",
                "--wait",
                "200ms",
                "--report",
                "report",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let url = announced(&mut lines, "Dashboard: ").await;
        let html = work.path().join("report/index.html");
        fs::write(&html, b"existing contents").unwrap();
        let (status, _) = dashboard_client()
            .request(
                "POST",
                &format!("{url}/api/v1/runs/local/start"),
                &[("X-Starling-Control", "1")],
                &[],
            )
            .await;
        assert_eq!(status, 202);
        let output = child.output().await.unwrap();
        assert_eq!(output.status.code(), Some(1));
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("writing report bundle"), "{error}");
        assert_eq!(fs::read(html).unwrap(), b"existing contents");
    })
    .await
    .expect("dashboard did not exit after export failed");
}

#[test]
fn yaml_validation_accepts_long_durations_and_keeps_parse_errors_private() {
    let tmp = tempdir().unwrap();
    let file = tmp.path().join("load.yaml");
    let yaml = include_str!("../examples/local.yaml");
    let validate = |duration| {
        std::process::Command::new(BIN)
            .args(["validate", "--config"])
            .arg(&file)
            .args(["--duration", duration])
            .output()
            .unwrap()
    };
    fs::write(&file, yaml).unwrap();
    assert!(validate("7d").status.success());
    assert!(!validate("7d 1ms").status.success());
    fs::write(
        &file,
        yaml.replace("users: 2", "users: PRIVATE_INVALID_VALUE"),
    )
    .unwrap();
    let result = validate("6h");
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success());
    assert!(
        error.contains("invalid workload YAML at line") && !error.contains("PRIVATE_INVALID_VALUE")
    );
}

#[arty::test]
async fn yaml_cli_overrides_drive_the_run_and_persist_without_editing_the_file() {
    let (mut child, target) = fixture().await;
    let yaml = format!(
        r#"
run: {{ name: CLI example, duration: 6h, seed: 42 }}
target: {{ url: "{target}", protocol: "2025-11-25" }}
load: {{ users: 1, wait: 1s, timeout: 12s }}
tasks:
  - tool: echo
    weight: 1
    arguments: {{ text: sample }}
    assert_exists: /content/0/text
"#
    );
    let (dir, s) = run_file(
        yaml.clone(),
        "work.yml",
        &[
            "--duration",
            "1.5s",
            "--users",
            "3",
            "--threads",
            "1",
            "--wait",
            "0",
            "--timeout",
            "2s",
        ],
        true,
    )
    .await;
    let meta = read(&dir.path().join("report"), "run.json");
    for (field, n) in [
        ("duration_ms", 1500),
        ("users", 3),
        ("threads", 1),
        ("wait_ms", 0),
        ("timeout_ms", 2000),
    ] {
        assert_eq!(meta[field], n);
    }
    assert_eq!(s["operations"]["initialize"]["count"], 3);
    // At a one-second think time, three users could complete at most six calls in 1.5s.
    assert!(s["calls"]["count"].as_u64().unwrap() > 6);
    assert_eq!(s["calls"]["failed"], 0);
    assert_eq!(
        fs::read_to_string(dir.path().join("work.yml")).unwrap(),
        yaml
    );
    child.kill().unwrap();
}

#[arty::test]
async fn named_yaml_cases_use_the_selected_endpoint_and_real_methods() {
    let (mut child, target) = fixture().await;
    let yaml = include_str!("../examples/local.yaml")
        .replace(
            "url: http://127.0.0.1:8081/mcp",
            &format!("url: http://127.0.0.1:1/mcp\n  endpoints: {{ candidate: '{target}' }}"),
        )
        .replace("How do I get started?", "PRIVATE_SCENARIO_QUESTION");
    let yaml = format!(
        "{yaml}\n  - method: prompts/list\n    weight: 1\n    assert_exists: /prompts/0/name\n"
    );
    let (work, s) = run_file(
        yaml,
        "scenario.yaml",
        &[
            "--duration",
            "3s",
            "--wait",
            "200ms",
            "--endpoint",
            "candidate",
        ],
        true,
    )
    .await;
    assert_eq!(s["run"]["endpoint"], "candidate");
    assert!(target.starts_with(s["run"]["target_origin"].as_str().unwrap()));
    assert_eq!(s["operations"]["tools/list"]["count"], 2);
    let cases = [
        "tools/call/echo/getting-started",
        "tools/call/echo/check-status",
        "task/tools/list/catalog",
        "task/prompts/get/ask/ask-question",
        "task/prompts/list",
    ];
    let count: u64 = cases
        .iter()
        .map(|k| {
            let n = s["operations"][k]["count"].as_u64().unwrap();
            assert!(n > 0, "missing measured request {k}");
            n
        })
        .sum();
    assert_eq!(s["calls"]["count"], count);
    assert_eq!(s["calls"]["failed"], 0);
    assert!(
        !fs::read_to_string(work.path().join("report/index.html"))
            .unwrap()
            .contains("PRIVATE_SCENARIO_QUESTION")
    );
    child.kill().unwrap();
}

#[arty::test]
async fn real_sessions_produce_consistent_redacted_offline_reports() {
    let (mut child, url) = fixture().await;
    let (work, s) = run(
        config(&url)
            .replace("wait = 0", "wait = \"250ms\"")
            .replace("threads = 2", "threads = 1")
            .replace("hello", "PRIVATE_TEST_PAYLOAD")
            .replace("Local smoke test", "</script><fixture>"),
        true,
    )
    .await;
    let ops = &s["operations"];
    assert_eq!(s["protocols"][0], "2025-11-25");
    assert_eq!(s["status"], "completed");
    assert!(s.get("acceptance").is_none() && s["run"].get("assert").is_none());
    assert_eq!(ops["initialize"]["count"], 2);
    assert_eq!(ops["tools/list"]["count"], 2);
    assert_eq!(s["in_flight"], 0);
    assert_eq!(s["sessions"], 0);
    for name in ["tools/call/echo", "tools/call/status"] {
        assert!(ops[name]["outcomes"]["success"].as_u64().unwrap() > 0);
    }
    let dir = work.path().join("report");
    assert_eq!(read(&dir, "run.json")["threads"], 1);
    assert_eq!(s["run"]["wait_ms"], 250);
    assert_eq!(s["run"]["timeout_ms"], 3000);
    let series = read(&dir, "timeseries.json");
    let count: u64 = series
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["calls"].as_u64().unwrap())
        .sum();
    assert_eq!(s["calls"]["count"], count);
    assert_eq!(s["calls"]["failed"], 0);
    assert_eq!(series[0]["span_ms"], 1000.0);
    for name in [
        "index.html",
        "summary.json",
        "run.json",
        "timeseries.json",
        "operations.csv",
        "errors.csv",
        "junit.xml",
    ] {
        let text = fs::read_to_string(dir.join(name)).unwrap();
        assert!(
            !text.contains("PRIVATE_TEST_PAYLOAD"),
            "{name} contains a tool argument/result"
        );
        if name == "index.html" {
            assert!(!text.contains("</script><fixture>"));
        }
    }
    child.kill().unwrap();
}

#[arty::test]
async fn once_cases_run_exactly_once_and_yaml_stdout_reports_the_content_failure() {
    let (mut child, url) = fixture().await;
    let work = tempdir().unwrap();
    let tasks: Vec<_> = (1..=25)
        .map(|i| {
            serde_json::json!({
                "name":format!("q{i:02}"), "title":format!("Public case {i}"),
                "tool":"echo","weight":1,"arguments":{"text":"PRIVATE_WORKLOAD ready"},
                "assert_match":{"label":"A ready message","path":"/content","first":5,
                    "all":[{"path":"/type","matches":["^text$"]},
                           {"path":"/text","matches":[if i==17 {"PRIVATE_ABSENT"} else {"ready"}]}]}
            })
        })
        .collect();
    let mut cfg = serde_json::json!({
        "run":{"name":"Case suite","mode":"once","duration":"40s","seed":1},
        "target":{"url":url,"protocol":"2025-06-18"},"tasks":tasks,
        "assert":{"min_requests":25},"report":{"formats":["yaml","json","html","junit"]},
        "load":{"users":3,"wait":0,"timeout":"3s"}
    });
    fs::write(
        work.path().join("cases.yaml"),
        serde_yaml_ng::to_string(&cfg).unwrap(),
    )
    .unwrap();
    let output = timeout(
        Duration::from_secs(12),
        starling()
            .current_dir(work.path())
            .args([
                "run",
                "--config",
                "cases.yaml",
                "--report",
                "one",
                "--stdout",
                "yaml",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let dir = work.path().join("one");
    assert_eq!(output.stdout, fs::read(dir.join("summary.yaml")).unwrap());
    let summary: Value = serde_yaml_ng::from_slice(&output.stdout).unwrap();
    assert_eq!(summary, read(&dir, "summary.json"));
    assert_eq!(summary["calls"]["count"], 25);
    assert_eq!(summary["calls"]["failed"], 1);
    let rows = summary["assertions"].as_array().unwrap();
    assert_eq!(rows.len(), 25);
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row["title"], format!("Public case {}", i + 1));
        assert_eq!(row["status"], if i == 16 { "failed" } else { "passed" });
        assert_eq!(
            row["passed"].as_u64().unwrap() + row["failed"].as_u64().unwrap(),
            1
        );
        assert_eq!(row["last_match_rank"].as_u64(), (i != 16).then_some(1));
    }
    for name in [
        "index.html",
        "summary.yaml",
        "summary.json",
        "run.json",
        "junit.xml",
    ] {
        assert!(
            !fs::read_to_string(dir.join(name))
                .unwrap()
                .contains("PRIVATE_"),
            "{name}"
        );
    }

    cfg["load"]["users"] = 1.into();
    cfg["load"]["wait"] = "2s".into();
    cfg["run"]["duration"] = "1s".into();
    cfg["assert"]["min_requests"] = 1.into();
    fs::write(
        work.path().join("cases.yaml"),
        serde_yaml_ng::to_string(&cfg).unwrap(),
    )
    .unwrap();
    let output = timeout(
        Duration::from_secs(8),
        starling()
            .current_dir(work.path())
            .args([
                "run",
                "--config",
                "cases.yaml",
                "--report",
                "short",
                "--stdout",
                "json",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let summary: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(summary["calls"]["count"], 1);
    assert_eq!(summary["acceptance"]["status"], "incomplete");
    assert_eq!(summary["assertions"][1]["status"], "not_run");
    assert!(
        fs::read_to_string(work.path().join("short/junit.xml"))
            .unwrap()
            .contains("skipped=\"24\"")
    );
    child.kill().unwrap();
}

#[arty::test]
async fn report_format_selection_preserves_gate_failures_and_prints_a_real_file() {
    let (mut child, url) = fixture().await;
    let work = tempdir().unwrap();
    fs::write(
        work.path().join("case.toml"),
        format!(
            "{}\n[report]\nformats = ['junit']\n[assert]\nmin_requests = 1000\n",
            config(&url)
                .replace("2s", "1s")
                .replace("wait = 0", "wait = '200ms'")
        ),
    )
    .unwrap();
    for (dir, overrides, files, primary) in [
        ("xml", vec![], vec!["junit.xml"], "junit.xml"),
        (
            "data",
            vec!["--format", "json,csv", "--format", "json"],
            vec![
                "errors.csv",
                "operations.csv",
                "run.json",
                "summary.json",
                "timeseries.json",
            ],
            "summary.json",
        ),
    ] {
        let out = timeout(
            Duration::from_secs(12),
            starling()
                .current_dir(work.path())
                .args(["run", "--config", "case.toml", "--report", dir])
                .args(overrides)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            out.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(stdout.contains(&format!(
            "Report: {}",
            Path::new(dir).join(primary).display()
        )));
        assert!(stdout.contains("Performance gate: failed"));
        let report = work.path().join(dir);
        let mut actual: Vec<_> = fs::read_dir(&report)
            .unwrap()
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect();
        actual.sort();
        assert_eq!(actual, files);
        if primary == "junit.xml" {
            let xml = fs::read_to_string(report.join(primary)).unwrap();
            assert!(xml.contains("performance.acceptance") && xml.contains("<failure "));
        } else {
            let summary = read(&report, primary);
            assert_eq!(summary["acceptance"]["status"], "failed");
            assert_eq!(
                summary["run"]["report_formats"],
                serde_json::json!(["json", "csv"])
            );
        }
    }
    child.kill().unwrap();
}

#[arty::test]
async fn performance_thresholds_gate_the_exit_and_persist_scheduled_measurements() {
    let (mut child, target) = fixture().await;
    let yaml = format!(
        "run: {{ name: Deployment smoke, duration: 1s, seed: 1 }}\n\
         target: {{ url: '{target}', protocol: '2025-11-25' }}\n\
         load: {{ users: 1, wait: 100ms, timeout: 3s }}\n\
         tasks: [{{ tool: status, weight: 1, assert_exists: /content/0/text }}]\n"
    );
    for (minimum, p95, pass) in [(1, "15s", true), (100, "1ms", false)] {
        let workload = format!(
            "{yaml}\nassert:\n  error_rate: '< 0.1%'\n  p95: '< {p95}'\n  p99: '< 15s'\n  min_requests: {minimum}\n"
        );
        let (work, s) = run_file(
            workload,
            "deployment.yaml",
            if pass { &[] } else { &["--assert"][..] },
            pass,
        )
        .await;
        let dir = work.path().join("report");
        assert_eq!(s["calls"]["failed"], 0);
        assert_eq!(s["status"], if pass { "completed" } else { "failed" });
        assert_eq!(
            s["acceptance"]["status"],
            if pass { "passed" } else { "failed" }
        );
        let rows = s["acceptance"]["checks"].as_array().unwrap();
        let check = |name| rows.iter().find(|r| r["metric"] == name).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(check("min_requests")["observed"], s["calls"]["count"]);
        assert_eq!(check("p95")["observed"], s["calls"]["p95_ms"]);
        assert_eq!(check("p99")["observed"], s["calls"]["p99_ms"]);
        assert_eq!(check("error_rate")["observed"].as_f64(), Some(0.0));
        assert_eq!(check("min_requests")["passed"], pass);
        assert_eq!(check("p95")["passed"], pass);
        let thresholds = &read(&dir, "run.json")["assert"];
        assert_eq!(thresholds["min_requests"], minimum);
        assert_eq!(thresholds["error_rate"], "< 0.1%");
        let xml = fs::read_to_string(dir.join("junit.xml")).unwrap();
        assert!(xml.contains("<testcase name=\"performance.acceptance\">"));
        assert_eq!(xml.contains("<failure "), !pass);
        if !pass {
            assert!(s["reason"].as_str().unwrap().contains("min_requests"));
            assert!(xml.contains("expected &lt; 1ms"));
        }
        assert!(dir.join("index.html").is_file());
    }
    child.kill().unwrap();
}

#[arty::test]
async fn discovery_assertion_semantic_and_rpc_failures_are_distinct() {
    let (mut child, url) = fixture().await;
    let cfg = config(&url)
        .replace("2s", "1s")
        .replace("users = 2", "users = 1")
        .replace("2025-11-25", "auto");
    let (header, _) = cfg.split_once("[[tasks]]").unwrap();
    for (task, op, category) in [
        ("tool = 'missing'", "tools/list", "capability"),
        ("tool = 'echo'", "tools/call/echo", "json_rpc"),
        (
            "tool = 'status'\nassert_exists = '/absent'",
            "tools/call/status",
            "assertion",
        ),
        ("tool = 'reject'", "tools/call/reject", "tool_error"),
    ] {
        let (work, summary) = run(
            format!("{header}[assert]\nerror_rate = '<= 100%'\n[[tasks]]\nweight = 1\n{task}\n"),
            false,
        )
        .await;
        assert_eq!(summary["protocols"][0], "2026-07-28", "{summary}");
        assert_eq!(summary["status"], "failed");
        assert_eq!(
            summary["acceptance"]["status"],
            if category == "capability" {
                "incomplete"
            } else {
                "passed"
            }
        );
        assert!(
            summary["operations"][op]["outcomes"][category]
                .as_u64()
                .is_some_and(|n| n > 0),
            "{summary}"
        );
        assert!(
            fs::read_to_string(work.path().join("report/errors.csv"))
                .unwrap()
                .contains(&format!("{op},{category},"))
        );
    }
    child.kill().unwrap();
}

#[arty::test]
async fn hung_handshake_times_out_without_dispatching_tools() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_, summary) = run(
        format!(
            "{}\n[assert]\nerror_rate = '< 1%'\np95 = '< 1s'\nmin_requests = 1\n",
            config(&format!("http://{}/mcp", listener.local_addr().unwrap()))
                .replace("3s", "100ms")
        ),
        false,
    )
    .await;
    assert_eq!(summary["calls"]["count"], 0);
    assert_eq!(summary["acceptance"]["status"], "incomplete");
    assert!(summary["reason"].as_str().unwrap().contains("initialize"));
    let rows = summary["acceptance"]["checks"].as_array().unwrap();
    assert!(rows.iter().all(|c| c["passed"].is_null()));
    assert!(
        rows.iter()
            .filter(|c| c["metric"] != "min_requests")
            .all(|c| c["observed"].is_null())
    );
    assert!(
        summary["operations"]["initialize"]["outcomes"]["timeout"]
            .as_u64()
            .unwrap()
            >= 1
    );
}

#[cfg(unix)]
mod signals {
    use super::*;

    fn terminate(child: &Child) {
        let sent = std::process::Command::new("sh")
            .args(["-c", "kill -TERM \"$1\"", "signal-test"])
            .arg(child.id().to_string())
            .status()
            .unwrap();
        assert!(sent.success());
    }

    #[arty::test]
    async fn interrupted_gated_bird_reports_incomplete_before_exiting_nonzero() {
        let work = tempdir().unwrap();
        timeout(Duration::from_secs(16), async {
            let mut controller = starling()
                .current_dir(work.path())
                .args(["demo", "--web", "--report", "controller"])
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut lines = BufReader::new(controller.stdout.take().unwrap()).lines();
            let target = announced(&mut lines, "Demo fixture: ").await;
            let url = announced(&mut lines, "Dashboard: ").await;
            let home = announced(&mut lines, "Bird telemetry: ").await;
            let workload = SAMPLE
                .replace("http://127.0.0.1:8081/mcp", &target)
                .replace("30s", "1m")
                .replace("wait = 0", "wait = '150ms'");
            fs::write(
                work.path().join("bird.toml"),
                format!("{workload}\n[assert]\nmin_requests = 1\n"),
            )
            .unwrap();
            let mut bird = starling()
                .current_dir(work.path())
                .args([
                    "bird",
                    "--id",
                    "wing",
                    "--home",
                    &home,
                    "--config",
                    "bird.toml",
                    "--report",
                    "wing",
                ])
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let api = format!("{url}/api/v1/flock");
            let http = dashboard_client();
            loop {
                let roster = snapshot(&http, &api).await;
                if roster["birds"][0]["requests"]
                    .as_u64()
                    .is_some_and(|n| n > 0)
                {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
            terminate(&bird);
            assert_eq!(bird.status().await.unwrap().code(), Some(1));
            let s = read(&work.path().join("wing"), "summary.json");
            assert_eq!(s["acceptance"]["status"], "incomplete");
            assert!(s["acceptance"]["checks"][0]["observed"].as_u64().unwrap() >= 1);
            assert!(s["acceptance"]["checks"][0]["passed"].is_null());
            let roster = snapshot(&http, &api).await;
            assert_eq!(roster["birds"][0]["state"], "failed");
            assert_eq!(roster["birds"][0]["failed"], 0);
            assert_eq!(roster["birds"][0]["requests"], s["calls"]["count"]);
            controller.kill().unwrap();
        })
        .await
        .expect("gated bird did not drain and report");
    }

    #[arty::test]
    async fn sigterm_drains_the_dashboard_and_its_reporting_bird() {
        let work = tempdir().unwrap();
        let reported = timeout(Duration::from_secs(15), async {
            let mut child = starling()
                .current_dir(work.path())
                .args([
                    "demo",
                    "--web",
                    "--birds",
                    "1",
                    "--duration",
                    "1m",
                    "--wait",
                    "200ms",
                    "--report",
                    "report",
                ])
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
            let url = announced(&mut lines, "Dashboard: ").await;
            let api = format!("{url}/api/v1/runs/local");
            let http = dashboard_client();
            let (status, _) = http
                .request(
                    "POST",
                    &format!("{api}/start"),
                    &[("X-Starling-Control", "1")],
                    &[],
                )
                .await;
            assert_eq!(status, 202);
            let reported = loop {
                let roster = snapshot(&http, &format!("{url}/api/v1/flock")).await;
                let bird = &roster["birds"][0];
                if bird["id"] == "bird-01"
                    && bird["state"] == "running"
                    && let Some(n) = bird["requests"].as_u64().filter(|n| *n > 0)
                    && snapshot(&http, &api).await["calls"]["count"]
                        .as_u64()
                        .unwrap()
                        > 0
                {
                    break n;
                }
                sleep(Duration::from_millis(50)).await;
            };
            terminate(&child);
            assert!(child.status().await.unwrap().success());
            reported
        })
        .await
        .expect("dashboard did not stop");
        let dir = work.path().join("report");
        let s = read(&dir, "summary.json");
        assert_eq!(s["status"], "stopped");
        assert!(s["calls"]["count"].as_u64().unwrap() > 0);
        assert_eq!(s["calls"]["failed"], 0);
        assert_eq!(s["sessions"], 0);
        assert_eq!(s["in_flight"], 0);
        assert!(dir.join("index.html").is_file());
        let bird_dir = dir.join("birds/bird-01");
        let bird = read(&bird_dir, "summary.json");
        assert_eq!(bird["status"], "stopped");
        assert!(bird["calls"]["count"].as_u64().unwrap() >= reported);
        assert_eq!(bird["calls"]["failed"], 0);
        assert_eq!(bird["in_flight"], 0);
        assert_eq!(bird["sessions"], 0);
        assert!(bird_dir.join("index.html").is_file());
    }

    #[arty::test]
    async fn sigterm_drains_a_headless_operation_and_preserves_its_failure() {
        let work = tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = SAMPLE
            .replace(
                "127.0.0.1:8081",
                &listener.local_addr().unwrap().to_string(),
            )
            .replace("users = 2", "users = 1");
        fs::write(work.path().join("work.toml"), cfg).unwrap();
        let mut child = starling()
            .current_dir(work.path())
            .args(["run", "--config", "work.toml", "--report", "report"])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (peer, _) = timeout(Duration::from_secs(8), listener.accept())
            .await
            .unwrap()
            .unwrap();
        terminate(&child);
        assert!(
            timeout(Duration::from_millis(100), child.status())
                .await
                .is_err(),
            "process exited with a handshake still in flight"
        );
        drop(peer);
        let exit = timeout(Duration::from_secs(8), child.status())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(exit.code(), Some(1));
        let s = read(&work.path().join("report"), "summary.json");
        assert_eq!(s["status"], "failed");
        assert_eq!(s["operations"]["initialize"]["failed"], 1);
        assert_eq!(s["calls"]["count"], 0);
        assert_eq!(s["in_flight"], 0);
    }
}

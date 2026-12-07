use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use serde_json::Value;
use tempfile::tempdir;

const STARLING_BIN: &str = env!("CARGO_BIN_EXE_starling");
const PUBLIC_WORKLOADS: [&str; 4] = [
    "local.yaml",
    "local.toml",
    "case-assertions.yaml",
    "performance-gate.yaml",
];

fn cli() -> Command {
    let mut command = Command::new(STARLING_BIN);
    command
        .env_remove("STARLING_TELEMETRY")
        .env_remove("STARLING_LOG_LEVEL");
    command
}

fn example_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join(name)
}

fn read_json(dir: &Path, file: &str) -> Value {
    serde_json::from_slice(&fs::read(dir.join(file)).unwrap()).unwrap()
}

struct LoopbackFixture {
    child: Child,
    url: String,
}

impl LoopbackFixture {
    fn start() -> Self {
        let mut child = cli()
            .args(["fixture", "--listen", "127.0.0.1:0"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn built-in loopback fixture");
        let stdout = child.stdout.take().expect("fixture stdout");
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if let Some(url) = line.trim().strip_prefix("Fixture: ") {
                    let _ = tx.send(url.to_owned());
                    break;
                }
                line.clear();
            }
        });
        let url = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("loopback fixture did not announce its URL in time");
        Self { child, url }
    }
}

impl Drop for LoopbackFixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write_retargeted_example(dir: &Path, name: &str, url: &str) -> PathBuf {
    let source = fs::read_to_string(example_path(name)).unwrap();
    assert!(
        source.contains("http://127.0.0.1:8081/mcp"),
        "public example {name} must target the default loopback fixture URL"
    );
    let target = dir.join(name);
    fs::write(&target, source.replace("http://127.0.0.1:8081/mcp", url)).unwrap();
    target
}

#[test]
fn tracked_public_examples_validate_without_network() {
    for name in PUBLIC_WORKLOADS {
        let path = example_path(name);
        let output = cli()
            .args(["validate", "--config"])
            .arg(&path)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "validate failed for {name}: stdout={stdout} stderr={stderr}"
        );
        assert!(
            stdout.contains("Valid:"),
            "unexpected validate output for {name}: {stdout}"
        );
        if name == "case-assertions.yaml" {
            assert!(
                stdout.contains("once-per-case"),
                "expected once-per-case summary for {name}: {stdout}"
            );
        }
        if name == "performance-gate.yaml" {
            assert!(
                stdout.contains("Performance assertions:"),
                "expected performance assertions summary for {name}: {stdout}"
            );
            assert!(
                stdout.contains("Baseline regression rules (apply with --baseline):"),
                "expected baseline rules summary for {name}: {stdout}"
            );
        }
    }
}

#[test]
fn case_assertions_example_passes_all_match_assertions_on_loopback_fixture() {
    let fixture = LoopbackFixture::start();
    let work = tempdir().unwrap();
    let config = write_retargeted_example(work.path(), "case-assertions.yaml", &fixture.url);

    let output = cli()
        .current_dir(work.path())
        .args(["run", "--headless", "--config"])
        .arg(&config)
        .args(["--report", "report"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "case-assertions run failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let report_dir = work.path().join("report");
    assert!(report_dir.join("index.html").is_file());
    let summary = read_json(&report_dir, "summary.json");
    assert_eq!(summary["status"], "completed");
    assert_eq!(summary["calls"]["count"], 5);
    assert_eq!(summary["calls"]["failed"], 0);

    let rows = summary["assertions"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    for row in rows {
        assert_eq!(row["status"], "passed", "assertion failed: {row}");
        assert_eq!(row["passed"], 1);
        assert_eq!(row["failed"], 0);
        assert_eq!(row["last_match_rank"], 1);
    }
}

#[test]
fn performance_gate_example_passes_conformance_and_acceptance_thresholds() {
    let fixture = LoopbackFixture::start();
    let work = tempdir().unwrap();
    let config = write_retargeted_example(work.path(), "performance-gate.yaml", &fixture.url);

    let check = cli()
        .current_dir(work.path())
        .args(["check", "--config"])
        .arg(&config)
        .args(["--report", "conformance"])
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "conformance check failed: stderr={}",
        String::from_utf8_lossy(&check.stderr)
    );
    let conformance = read_json(&work.path().join("conformance"), "conformance.json");
    assert_eq!(conformance["verdict"], "pass");
    let profiles = conformance["profiles"].as_array().unwrap();
    assert_eq!(profiles.len(), 2);
    for profile in profiles {
        assert_eq!(profile["verdict"], "pass");
    }

    let run = cli()
        .current_dir(work.path())
        .args(["run", "--assert", "--headless"])
        .arg(&config)
        .args(["--duration", "2s", "--report", "workload"])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "performance-gate run failed: stderr={}",
        String::from_utf8_lossy(&run.stderr)
    );

    let report_dir = work.path().join("workload");
    assert!(report_dir.join("index.html").is_file());
    assert!(report_dir.join("junit.xml").is_file());
    let summary = read_json(&report_dir, "summary.json");
    assert_eq!(summary["status"], "completed");
    let count = summary["calls"]["count"].as_u64().unwrap();
    assert!(
        count >= 20,
        "expected at least 20 completed requests, got {count}"
    );
    assert_eq!(summary["calls"]["failed"], 0);
    assert_eq!(summary["acceptance"]["status"], "passed");
    let checks = summary["acceptance"]["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 8);
    let xml = fs::read_to_string(report_dir.join("junit.xml")).unwrap();
    let stdout = String::from_utf8(run.stdout).unwrap();
    for gate_check in checks {
        let metric = gate_check["metric"].as_str().unwrap();
        let prefix = format!(
            "{metric}: expected {}, observed ",
            gate_check["expected"].as_str().unwrap()
        );
        let suffix = format!(" {} (pass)", gate_check["unit"].as_str().unwrap());
        let detail = stdout
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with(&prefix))
            .unwrap();
        let value = detail
            .strip_prefix(&prefix)
            .unwrap()
            .strip_suffix(&suffix)
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(value).unwrap(),
            gate_check["observed"]
        );
        assert!(xml.contains(&detail.replace('<', "&lt;")), "{detail}");
        assert_eq!(
            gate_check["passed"], true,
            "gate check failed: {gate_check}"
        );
    }
}

#[test]
fn required_contract_is_checked_before_creating_a_report() {
    let work = tempdir().unwrap();
    let output = cli()
        .current_dir(work.path())
        .args(["run", "--assert", "--config"])
        .arg(example_path("local.yaml"))
        .args(["--report", "unused"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("--assert requires an assert section in the workload config")
    );
    assert!(!work.path().join("unused").exists());
}

#[test]
fn introductory_local_examples_execute_against_loopback_fixture() {
    let fixture = LoopbackFixture::start();
    let work = tempdir().unwrap();

    for (name, report_name) in [("local.yaml", "yaml-run"), ("local.toml", "toml-run")] {
        let config = write_retargeted_example(work.path(), name, &fixture.url);
        let output = cli()
            .current_dir(work.path())
            .args(["run", "--headless", "--config"])
            .arg(&config)
            .args(["--duration", "3s", "--report", report_name])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{name} failed: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report_dir = work.path().join(report_name);
        let summary = read_json(&report_dir, "summary.json");
        assert_eq!(summary["status"], "completed");
        assert!(summary["calls"]["count"].as_u64().unwrap() > 0);
        assert_eq!(summary["calls"]["failed"], 0);
        assert!(report_dir.join("index.html").is_file());
    }
}

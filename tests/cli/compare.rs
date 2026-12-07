use super::*;

fn workload(target: &str, rules: &str) -> String {
    format!(
        "run: {{ name: Baseline gate, duration: 1s, seed: 3 }}\n\
         target: {{ url: '{target}', protocol: '2025-11-25' }}\n\
         load: {{ users: 1, wait: 0, timeout: 3s }}\n\
         tasks: [{{ tool: echo, weight: 1, arguments: {{ text: PRIVATE_BASELINE_PAYLOAD }} }}]\n{rules}"
    )
}

fn synthetic(dir: &Path, name: &str, ms: f64, count: u64) -> String {
    let path = dir.join(name);
    let doc = serde_json::json!({
        "schema_version": 1, "status": "completed", "elapsed_ms": 1000,
        "run": { "name": name, "target_origin": "http://127.0.0.1:1" },
        "calls": { "count": count, "failed": 0, "p50_ms": ms, "p95_ms": ms, "p99_ms": ms,
                   "outcomes": { "success": count } },
        "operations": {}
    });
    fs::write(&path, doc.to_string()).unwrap();
    path.to_string_lossy().into_owned()
}

async fn cli(dir: &Path, args: &[&str]) -> std::process::Output {
    timeout(
        Duration::from_secs(12),
        starling()
            .current_dir(dir)
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap()
}

#[arty::test]
async fn run_baseline_compares_persists_and_gates_regressions() {
    let (mut child, target) = fixture().await;
    let generous = "baseline:\n  p50_regression: '<= 100000%'\n  p95_regression: '<= 100000%'\n  \
                    p99_regression: '< 100000%'\n  throughput_drop: '<= 100%'\n  \
                    error_rate_increase: '<= 100%'\n  protocol_violations_increase: '== 0'\n  \
                    tool_error_rate_increase: '<= 100%'\n";
    // Rules without --baseline stay inert, so existing runs remain compatible.
    let (saved, first) = run_file(workload(&target, generous), "w.yaml", &[], true).await;
    assert!(first.get("comparison").is_none());
    assert!(!saved.path().join("report/comparison.json").exists());
    assert_eq!(first["run"]["baseline"]["throughput_drop"], "<= 100%");
    let baseline = saved.path().join("report");
    let baseline = baseline.to_str().unwrap();

    let (work, s) = run_file(
        workload(&target, generous),
        "w.yaml",
        &["--assert", "--baseline", baseline],
        true,
    )
    .await;
    let dir = work.path().join("report");
    let comparison = read(&dir, "comparison.json");
    assert_eq!(s["comparison"], comparison);
    assert_eq!(comparison["regression"]["status"], "passed");
    assert_eq!(
        comparison["regression"]["checks"].as_array().unwrap().len(),
        7
    );
    assert_eq!(comparison["baseline"]["requests"], first["calls"]["count"]);
    assert_eq!(comparison["protocol_violations"]["delta"], 0);
    assert!(comparison["operations"]["tools/call/echo"]["p95_ms"]["baseline"].is_number());
    let xml = fs::read_to_string(dir.join("junit.xml")).unwrap();
    assert!(xml.contains("<testcase name=\"performance.regression\"><system-out>p50 = "));
    assert!(!xml.contains("<failure "));
    for file in ["comparison.json", "summary.json", "index.html"] {
        let text = fs::read_to_string(dir.join(file)).unwrap();
        assert!(!text.contains("PRIVATE_BASELINE_PAYLOAD"), "{file}");
        assert!(!text.contains(baseline), "{file}");
    }

    let fast = synthetic(work.path(), "fast.json", 0.001, 1_000_000);
    let (work, s) = run_file(
        workload(&target, "baseline: { p95_regression: '<= 15%' }\n"),
        "w.yaml",
        &["--baseline", &fast],
        false,
    )
    .await;
    assert_eq!(s["status"], "failed");
    let reason = s["reason"].as_str().unwrap();
    assert!(reason.starts_with("baseline regression gate failed: p95 = "));
    assert!(reason.ends_with("| expected <= 15% [FAILED]"), "{reason}");
    assert_eq!(s["comparison"]["regression"]["checks"][0]["passed"], false);
    let dir = work.path().join("report");
    assert!(dir.join("comparison.json").is_file() && dir.join("index.html").is_file());
    let xml = fs::read_to_string(dir.join("junit.xml")).unwrap();
    assert!(xml.contains("failures=\"1\"") && xml.contains("baseline regression gate failed"));
    child.kill().unwrap();
}

#[arty::test]
async fn invalid_baselines_and_missing_contracts_fail_before_creating_a_report() {
    let work = tempdir().unwrap();
    let dir = work.path();
    let rules = "baseline: { p95_regression: '<= 15%' }\n";
    fs::write(
        dir.join("rules.yaml"),
        workload("http://127.0.0.1:9/mcp", rules),
    )
    .unwrap();
    fs::write(
        dir.join("plain.yaml"),
        workload("http://127.0.0.1:9/mcp", ""),
    )
    .unwrap();
    fs::write(dir.join("broken.json"), "{\"schema_version\": \"SECRET\"}").unwrap();
    let ok = synthetic(dir, "ok.json", 1.0, 10);
    for (args, message) in [
        (
            vec!["--config", "rules.yaml", "--baseline", "absent"],
            "reading baseline summary",
        ),
        (
            vec!["--config", "rules.yaml", "--baseline", "broken.json"],
            "is not a Starling summary.json",
        ),
        (
            vec!["--assert", "--config", "rules.yaml"],
            "or --baseline with a baseline section",
        ),
        (
            vec!["--assert", "--config", "plain.yaml", "--baseline", &ok],
            "--assert requires an assert section",
        ),
    ] {
        let mut all = vec!["run", "--headless", "--report", "unused"];
        all.extend(args);
        let output = cli(dir, &all).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(stderr.contains(message), "{stderr}");
        assert!(!stderr.contains("SECRET"), "{stderr}");
        assert!(!dir.join("unused").exists());
    }
}

#[arty::test]
async fn compare_diffs_saved_reports_and_gates_with_workload_rules() {
    let work = tempdir().unwrap();
    let dir = work.path();
    let report = dir.join("report");
    fs::create_dir(&report).unwrap();
    let base = synthetic(&report, "summary.json", 100.0, 1000);
    let slow = synthetic(dir, "slow.json", 150.0, 1000);
    let target = "http://127.0.0.1:9/mcp";
    fs::write(
        dir.join("rules.yaml"),
        workload(target, "baseline:\n  p95_regression: '<= 15%'\n"),
    )
    .unwrap();
    fs::write(dir.join("plain.yaml"), workload(target, "")).unwrap();

    let human = cli(
        dir,
        &["compare", "--baseline", "report", "--current", &slow],
    )
    .await;
    assert!(human.status.success());
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout
            .starts_with("Baseline comparison: \"summary.json\" (1000 requests) -> \"slow.json\"")
    );
    assert!(stdout.contains("+50.00 ms (+50.0%)"), "{stdout}");
    assert!(!stdout.contains("Regression gate"));

    let gated = cli(
        dir,
        &[
            "compare",
            "--baseline",
            &base,
            "--current",
            &slow,
            "--config",
            "rules.yaml",
            "--json",
            "--output",
            "comparison.json",
        ],
    )
    .await;
    assert!(!gated.status.success());
    let printed: Value = serde_json::from_slice(&gated.stdout).unwrap();
    assert_eq!(printed, read(dir, "comparison.json"));
    assert_eq!(printed["regression"]["status"], "failed");
    assert_eq!(printed["p95_ms"]["change_pct"], 50.0);
    assert!(String::from_utf8_lossy(&gated.stderr).contains(
        "p95 = 150.0 ms | baseline = 100.0 ms | regression = +50.0% | expected <= 15% [FAILED]"
    ));

    // ADR-0010: a run compared with itself reports no regression.
    let same = cli(
        dir,
        &[
            "compare",
            "--baseline",
            "report",
            "--current",
            "report",
            "--config",
            "rules.yaml",
        ],
    )
    .await;
    assert!(
        same.status.success(),
        "{}",
        String::from_utf8_lossy(&same.stderr)
    );
    assert!(String::from_utf8_lossy(&same.stdout).contains("Regression gate: passed"));

    for (args, message) in [
        (
            vec!["--current", "report", "--config", "plain.yaml"],
            "has no baseline section",
        ),
        (
            vec!["--current", "report", "--output", "comparison.json"],
            "a new file is required",
        ),
        (vec!["--current", "absent"], "reading current summary"),
    ] {
        let mut all = vec!["compare", "--baseline", "report"];
        all.extend(args);
        let output = cli(dir, &all).await;
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(message), "{stderr}");
    }
}

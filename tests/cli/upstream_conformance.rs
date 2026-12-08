use super::*;

const SECRET: &str = "PRIVATE_UPSTREAM_PAYLOAD";

fn workload(target: &str) -> String {
    format!(
        "run: {{ name: Upstream companion, duration: 1s, seed: 5 }}\n\
         target: {{ url: '{target}', protocol: '2025-11-25' }}\n\
         load: {{ users: 1, wait: 0, timeout: 3s }}\n\
         tasks: [{{ tool: echo, weight: 1, arguments: {{ text: hello }} }}]\n"
    )
}

fn checks(dir: &Path, scenario: &str, statuses: &[(&str, &str)]) {
    let checks: Vec<Value> = statuses
        .iter()
        .map(|(id, status)| {
            serde_json::json!({
                "id": id, "name": id, "status": status, "timestamp": "2026-01-01T00:00:00.000Z",
                "description": SECRET, "errorMessage": SECRET, "logs": [SECRET],
                "details": { "response": SECRET }, "metadata": { "url": SECRET },
                "specReferences": [{ "id": "spec", "url": SECRET }]
            })
        })
        .collect();
    let path = dir.join(format!("server-{scenario}-2026-01-02T03-04-05-678Z"));
    fs::create_dir_all(&path).unwrap();
    fs::write(
        path.join("checks.json"),
        serde_json::to_vec(&checks).unwrap(),
    )
    .unwrap();
}

async fn starling_run(work: &Path, args: &[&str]) -> std::process::Output {
    timeout(
        Duration::from_secs(12),
        starling()
            .current_dir(work)
            .args(["run", "--headless", "--report", "report"])
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap()
}

fn assert_private(report: &Path) {
    for file in [
        "upstream-conformance.json",
        "summary.json",
        "junit.xml",
        "index.html",
    ] {
        let text = fs::read_to_string(report.join(file)).unwrap();
        assert!(!text.contains(SECRET), "{file}");
    }
}

#[arty::test]
async fn upstream_results_gate_assert_runs_and_stay_payload_free() {
    let (mut child, target) = fixture().await;
    let results = tempdir().unwrap();
    let passing = results.path().join("passing");
    checks(
        &passing,
        "server-initialize",
        &[
            ("server-initialize", "SUCCESS"),
            ("wire-schema-valid", "SUCCESS"),
        ],
    );
    checks(
        &passing,
        "tools-list",
        &[("tools-list", "SUCCESS"), ("tools-hint", "WARNING")],
    );
    let failing = results.path().join("failing");
    checks(
        &failing,
        "tools-call",
        &[
            ("tools-call-echo", "FAILURE"),
            ("wire-schema-valid", "FAILURE"),
            ("tools-call-skip", "SKIPPED"),
        ],
    );
    let single = results.path().join("checks.json");
    fs::copy(
        failing
            .join("server-tools-call-2026-01-02T03-04-05-678Z")
            .join("checks.json"),
        &single,
    )
    .unwrap();

    let work = tempdir().unwrap();
    fs::write(work.path().join("w.yaml"), workload(&target)).unwrap();
    let passed = starling_run(
        work.path(),
        &[
            "--config",
            "w.yaml",
            "--assert",
            "--upstream-conformance",
            passing.to_str().unwrap(),
        ],
    )
    .await;
    let stdout = String::from_utf8_lossy(&passed.stdout);
    assert!(
        passed.status.success(),
        "{}",
        String::from_utf8_lossy(&passed.stderr)
    );
    assert!(stdout.contains(
        "Upstream conformance (modelcontextprotocol/conformance): PASS \u{2014} 2/2 scenarios, 4 checks (3 passed, 0 failed, 1 warning, 0 wire-schema failures)"
    ), "{stdout}");
    let report = work.path().join("report");
    let upstream = read(&report, "upstream-conformance.json");
    assert_eq!(
        read(&report, "summary.json")["upstream_conformance"],
        upstream
    );
    assert_eq!(upstream["source"], "modelcontextprotocol/conformance");
    assert_eq!(upstream["verdict"], "pass");
    assert_eq!(upstream["scenarios"][0]["name"], "server-initialize");
    assert_eq!(upstream["scenarios"][1]["name"], "tools-list");
    let xml = fs::read_to_string(report.join("junit.xml")).unwrap();
    assert!(xml.contains("<testcase name=\"upstream_conformance\"><system-out>server-initialize (pass)\ntools-list (pass)\n"));
    assert!(!xml.contains("<failure "));
    assert_private(&report);

    let work = tempdir().unwrap();
    fs::write(work.path().join("w.yaml"), workload(&target)).unwrap();
    let failed = starling_run(
        work.path(),
        &[
            "--config",
            "w.yaml",
            "--assert",
            "--upstream-conformance",
            failing.to_str().unwrap(),
        ],
    )
    .await;
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("upstream conformance failed: 1/1 scenarios failed, 2 checks failed: tools-call [tools-call-echo, wire-schema-valid]"),
        "{stderr}"
    );
    let report = work.path().join("report");
    let summary = read(&report, "summary.json");
    assert_eq!(summary["status"], "failed");
    assert_eq!(summary["upstream_conformance"]["wire_schema_failures"], 1);
    assert_eq!(
        read(&report, "upstream-conformance.json")["scenarios"][0]["failed_check_ids"],
        serde_json::json!(["tools-call-echo", "wire-schema-valid"])
    );
    let xml = fs::read_to_string(report.join("junit.xml")).unwrap();
    assert!(xml.contains("failures=\"1\""), "{xml}");
    assert!(xml.contains("tools-call (fail): tools-call-echo, wire-schema-valid"));
    assert_private(&report);

    // Without --assert the results are reported but do not change the exit status.
    let work = tempdir().unwrap();
    fs::write(work.path().join("w.yaml"), workload(&target)).unwrap();
    let informational = starling_run(
        work.path(),
        &[
            "--config",
            "w.yaml",
            "--upstream-conformance",
            single.to_str().unwrap(),
        ],
    )
    .await;
    assert!(informational.status.success());
    let stdout = String::from_utf8_lossy(&informational.stdout);
    assert!(stdout.contains("FAIL \u{2014} 0/1 scenarios"), "{stdout}");
    assert!(stdout.contains("  checks failed: tools-call-echo, wire-schema-valid"));
    let report = work.path().join("report");
    assert_eq!(read(&report, "summary.json")["status"], "completed");
    assert_eq!(
        read(&report, "upstream-conformance.json")["scenarios"][0]["name"],
        "checks"
    );
    assert_private(&report);
    child.kill().unwrap();
}

#[arty::test]
async fn invalid_upstream_results_fail_before_creating_a_report() {
    let work = tempdir().unwrap();
    let dir = work.path();
    fs::write(dir.join("w.yaml"), workload("http://127.0.0.1:9/mcp")).unwrap();
    fs::write(dir.join("object.json"), format!("{{\"id\": \"{SECRET}\"}}")).unwrap();
    fs::write(
        dir.join("status.json"),
        format!("[{{\"id\": \"a\", \"status\": \"{SECRET}\"}}]"),
    )
    .unwrap();
    fs::write(dir.join("empty.json"), "[]").unwrap();
    fs::create_dir(dir.join("nothing")).unwrap();
    for (path, message) in [
        ("absent", "reading upstream conformance results"),
        ("object.json", "checks.json array"),
        ("status.json", "unsupported status"),
        ("empty.json", "contain no checks"),
        ("nothing", "has no checks.json"),
    ] {
        let output = starling_run(
            dir,
            &[
                "--config",
                "w.yaml",
                "--assert",
                "--upstream-conformance",
                path,
            ],
        )
        .await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(stderr.contains(message), "{stderr}");
        assert!(!stderr.contains(SECRET), "{stderr}");
        assert!(!dir.join("report").exists());
    }
    let output = starling_run(dir, &["--config", "w.yaml", "--assert"]).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("or --upstream-conformance results"),
        "{stderr}"
    );
}

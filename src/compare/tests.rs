use super::*;

fn stats(count: u64, failed: u64, p: [f64; 3], outcomes: &[(&str, u64)]) -> Stats {
    Stats {
        count,
        failed,
        p50_ms: Some(p[0]),
        p95_ms: Some(p[1]),
        p99_ms: Some(p[2]),
        outcomes: outcomes
            .iter()
            .map(|(k, v)| ((*k).to_owned(), *v))
            .collect(),
    }
}

fn label(name: &str) -> RunLabel {
    RunLabel {
        name: name.into(),
        target_origin: "http://127.0.0.1:8081".into(),
        protocol: Some("2025-11-25".into()),
        endpoint: Some("default".into()),
    }
}

fn measurements(
    p: [f64; 3],
    count: u64,
    failed: u64,
    violations: u64,
    tool_errors: u64,
) -> Measurements {
    Measurements {
        elapsed_ms: 10_000,
        calls: stats(count, failed, p, &[("success", count - failed)]),
        operations: [
            (
                "initialize".to_owned(),
                stats(2, 0, [1.0, 1.0, 1.0], &[("success", 2)]),
            ),
            (
                "tools/list".to_owned(),
                stats(2, violations, [1.0, 1.0, 1.0], &[("protocol", violations)]),
            ),
            (
                "tools/call/echo".to_owned(),
                stats(count, tool_errors, p, &[("tool_error", tool_errors)]),
            ),
        ]
        .into(),
    }
}

fn baseline(m: Measurements) -> BaselineSummary {
    BaselineSummary {
        schema_version: 1,
        status: "completed".into(),
        run: label("baseline"),
        measurements: m,
    }
}

fn rules(yaml: &str) -> Criteria {
    let c: Criteria = serde_yaml_ng::from_str(yaml).unwrap();
    c.validate().unwrap();
    c
}

#[test]
fn deltas_report_regressions_drops_and_percentage_points() {
    let base = baseline(measurements([100.0, 481.0, 900.0], 1000, 0, 0, 0));
    let current = measurements([120.0, 643.0, 900.0], 880, 4, 3, 4);
    let c = Comparison::new(&base, label("current"), &current, None, true);
    assert!(c.regression.is_none() && c.failure().is_none());
    assert_eq!(c.p50_ms.change_pct, Some(20.0));
    let p95 = c.p95_ms.change_pct.unwrap();
    assert!((p95 - 33.679).abs() < 0.01, "{p95}");
    assert_eq!(c.p95_ms.delta, Some(162.0));
    assert_eq!(c.p99_ms.change_pct, Some(0.0));
    assert_eq!(c.throughput_rps.baseline, Some(100.0));
    assert_eq!(c.throughput_rps.change_pct, Some(-12.0));
    assert_eq!(c.error_rate_pct.delta, Some(100.0 * 4.0 / 880.0));
    assert!(c.error_rate_pct.change_pct.is_none());
    assert_eq!(c.protocol_violations.delta, 3);
    assert_eq!(c.tool_error_rate_pct.baseline, Some(0.0));
    assert_eq!(c.initialize_success_rate_pct.delta, Some(0.0));
    assert_eq!(c.operations["tools/call/echo"].count.delta, -120);
    let json = serde_json::to_value(&c).unwrap();
    assert_eq!(json["baseline"]["name"], "baseline");
    assert_eq!(json["baseline"]["requests"], 1000);
    assert!(json.get("regression").is_none());
    let text = c.to_string();
    assert!(text.contains("p95") && text.contains("(+33.7%)"), "{text}");
    assert!(text.contains("protocol violations") && text.contains("+3"));
}

#[test]
fn regression_rules_fail_with_readable_checks() {
    let base = baseline(measurements([100.0, 481.0, 900.0], 1000, 0, 0, 0));
    let current = measurements([120.0, 643.0, 900.0], 880, 4, 3, 4);
    let criteria = rules(
        "p50_regression: '< 25%'\np95_regression: '<= 15%'\np99_regression: '<= 20%'\n\
         throughput_drop: '<= 10%'\nerror_rate_increase: '<= 0.1%'\n\
         protocol_violations_increase: 0\ntool_error_rate_increase: '<= 0.5%'\n",
    );
    let c = Comparison::new(&base, label("current"), &current, Some(&criteria), true);
    let r = c.regression.as_ref().unwrap();
    assert!(r.status == GateStatus::Failed);
    let line = |metric: &str| {
        r.checks
            .iter()
            .find(|c| c.metric == metric)
            .unwrap()
            .to_string()
    };
    assert_eq!(
        line("p95_regression"),
        "p95 = 643.0 ms | baseline = 481.0 ms | regression = +33.7% | expected <= 15% [FAILED]"
    );
    assert_eq!(
        line("p50_regression"),
        "p50 = 120.0 ms | baseline = 100.0 ms | regression = +20.0% | expected < 25% [PASSED]"
    );
    assert!(line("throughput_drop").contains("drop = +12.0% | expected <= 10% [FAILED]"));
    assert!(line("error_rate_increase").contains("increase = +0.45 pp"));
    assert_eq!(
        line("protocol_violations_increase"),
        "protocol_violations = 3 | baseline = 0 | increase = +3 | expected <= 0 [FAILED]"
    );
    let failure = c.failure().unwrap();
    assert!(failure.starts_with("baseline regression gate failed: p95 = 643.0 ms"));
    assert!(!failure.contains("p50 ="));
}

#[test]
fn identical_runs_pass_and_improvements_never_regress() {
    let m = measurements([10.0, 20.0, 30.0], 100, 1, 1, 1);
    let base = baseline(m.clone());
    let criteria = rules(
        "p95_regression: '<= 0%'\nthroughput_drop: '< 1%'\nerror_rate_increase: '<= 0%'\n\
         protocol_violations_increase: '== 0'\ntool_error_rate_increase: '< 0.1%'\n",
    );
    let c = Comparison::new(&base, label("same"), &m, Some(&criteria), true);
    assert!(c.failure().is_none(), "{:?}", c.failure());
    let faster = measurements([5.0, 10.0, 15.0], 100, 0, 0, 0);
    let c = Comparison::new(&base, label("faster"), &faster, Some(&criteria), true);
    let r = c.regression.unwrap();
    assert!(r.status == GateStatus::Passed);
    assert!(r.checks.iter().all(|c| c.passed == Some(true)));
    assert!(
        r.checks
            .iter()
            .any(|c| c.to_string().contains("increase = +0 |"))
    );
}

#[test]
fn unfinished_or_unmeasured_runs_are_incomplete() {
    let base = baseline(measurements([10.0, 20.0, 30.0], 100, 0, 0, 0));
    let criteria = rules("p95_regression: '<= 15%'\nprotocol_violations_increase: '< 1'\n");
    let stopped = measurements([10.0, 20.0, 30.0], 100, 0, 0, 0);
    let c = Comparison::new(&base, label("stopped"), &stopped, Some(&criteria), false);
    let r = c.regression.as_ref().unwrap();
    assert!(r.status == GateStatus::Incomplete);
    assert!(r.checks[0].to_string().ends_with("[INCOMPLETE]"));
    assert!(
        c.failure()
            .unwrap()
            .starts_with("baseline regression gate incomplete: p95")
    );

    let empty = Measurements {
        elapsed_ms: 1000,
        ..Default::default()
    };
    let c = Comparison::new(&base, label("empty"), &empty, Some(&criteria), true);
    assert!(c.regression.as_ref().unwrap().status == GateStatus::Incomplete);
    assert!(c.p95_ms.current.is_none() && c.p95_ms.delta.is_none());
    assert_eq!(c.throughput_rps.current, Some(0.0));
    assert!(c.tool_error_rate_pct.current.is_none());
    assert!(c.to_string().contains("n/a"));
    assert!(c.operations.is_empty());

    let tools = rules("tool_error_rate_increase: '<= 1%'\n");
    let mut no_tools = baseline(measurements([10.0, 20.0, 30.0], 100, 0, 0, 0));
    no_tools.measurements.operations.clear();
    let current = measurements([10.0, 20.0, 30.0], 100, 0, 0, 0);
    let c = Comparison::new(&no_tools, label("c"), &current, Some(&tools), true);
    let r = c.regression.unwrap();
    assert!(r.status == GateStatus::Incomplete);
    assert!(r.checks[0].to_string().contains("baseline = n/a"));
}

#[test]
fn counts_saturate_instead_of_overflowing() {
    assert_eq!(CountDelta::new(0, u64::MAX).delta, i64::MAX);
    assert_eq!(CountDelta::new(u64::MAX, 0).delta, i64::MIN);
    assert_eq!(CountDelta::new(5, 2).delta, -3);
}

#[test]
fn malformed_rules_cannot_silently_disable_the_gate() {
    for bad in [
        "{}",
        "{p90_regression: '< 1%'}",
        "{p95_regression: null}",
        "{p95_regression: '15%'}",
        "{p95_regression: '>= 15%'}",
        "{p95_regression: '<= 15'}",
        "{p95_regression: '<= -1%'}",
        "{p95_regression: '<= NaN%'}",
        "{p95_regression: '<= inf%'}",
        "{p95_regression: '<= x%'}",
        "{throughput_drop: 10}",
        "{protocol_violations_increase: -1}",
        "{protocol_violations_increase: 0.5}",
        "{protocol_violations_increase: '>= 1'}",
        "{protocol_violations_increase: '<= one'}",
        "{protocol_violations_increase: null}",
    ] {
        let parsed = serde_yaml_ng::from_str::<Criteria>(bad).map(|c| c.validate());
        assert!(!matches!(parsed, Ok(Ok(()))), "{bad}");
    }
    let c = rules("p95_regression: ' <=15 % '\nprotocol_violations_increase: '< 2'\n");
    assert_eq!(
        serde_json::to_string(&c).unwrap(),
        r#"{"p95_regression":"<= 15%","protocol_violations_increase":"< 2"}"#
    );
    let limit = c.protocol_violations_increase.unwrap();
    assert!(limit.allows(1) && !limit.allows(2));
}

#[test]
fn summaries_load_from_files_or_report_directories_without_echoing_values() {
    let dir = tempfile::tempdir().unwrap();
    let good = serde_json::json!({
        "schema_version": 1, "status": "completed", "elapsed_ms": 2000,
        "run": {"name": "saved", "target_origin": "http://127.0.0.1:1", "protocol": "auto", "endpoint": "default"},
        "calls": {"count": 4, "failed": 0, "p50_ms": 1.0, "p95_ms": 2.0, "p99_ms": 3.0, "outcomes": {"success": 4}},
        "operations": {"tools/call/echo": {"count": 4, "failed": 0, "p50_ms": 1.0, "p95_ms": 2.0, "p99_ms": 3.0, "outcomes": {"success": 4}}},
        "assertions": [{"title": "ignored"}]
    });
    std::fs::write(dir.path().join(SUMMARY), good.to_string()).unwrap();
    let from_dir = load_baseline(dir.path()).unwrap();
    let from_file = load_baseline(&dir.path().join(SUMMARY)).unwrap();
    assert_eq!(from_dir.measurements.calls.count, 4);
    assert_eq!(from_file.measurements.throughput_rps(), Some(2.0));

    let write = |name: &str, value: String| {
        let path = dir.path().join(name);
        std::fs::write(&path, value).unwrap();
        path
    };
    let mut cases = vec![
        (
            write("missing.json", String::new()),
            "not a Starling summary.json",
        ),
        (
            write(
                "secret.json",
                r#"{"schema_version": "SECRET_TOKEN"}"#.into(),
            ),
            "not a Starling summary.json",
        ),
        (dir.path().join("absent.json"), "reading baseline summary"),
    ];
    for (key, value, message) in [
        (
            "schema_version",
            serde_json::json!(2),
            "unsupported schema_version",
        ),
        ("status", serde_json::json!("failed"), "not a completed run"),
        (
            "elapsed_ms",
            serde_json::json!(0),
            "no completed workload requests",
        ),
    ] {
        let mut doc = good.clone();
        doc[key] = value;
        cases.push((write(&format!("{key}.json"), doc.to_string()), message));
    }
    for (path, message) in cases {
        let error = format!("{:#}", load_baseline(&path).err().unwrap());
        assert!(error.contains(message), "{error}");
        assert!(!error.contains("SECRET_TOKEN"), "{error}");
    }
    let mut stopped = good.clone();
    stopped["status"] = serde_json::json!("stopped");
    let path = write("stopped.json", stopped.to_string());
    assert_eq!(read_summary(&path, "current").unwrap().status, "stopped");
}

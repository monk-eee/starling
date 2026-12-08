use super::*;

use serde_json::json;
use tempfile::tempdir;

const SECRET: &str = "PRIVATE_UPSTREAM_PAYLOAD";

fn check(id: &str, status: &str) -> serde_json::Value {
    json!({
        "id": id, "name": "Check", "description": SECRET, "status": status,
        "timestamp": "2026-01-01T00:00:00.000Z",
        "specReferences": [{ "id": "spec", "url": format!("https://private.example/{SECRET}") }],
        "details": { "body": SECRET }, "metadata": { "token": SECRET },
        "errorMessage": SECRET, "logs": [SECRET]
    })
}

fn write(path: &Path, checks: &[serde_json::Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(checks).unwrap()).unwrap();
}

#[test]
fn directory_scenarios_aggregate_in_name_order_and_drop_payloads() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    write(
        &root.join("server-tools-list-2026-01-02T03-04-05-678Z/checks.json"),
        &[
            check("tools-list", "SUCCESS"),
            check("wire-schema-valid", "FAILURE"),
            check("tools-shape", "FAILURE"),
            check("tools-shape", "FAILURE"),
            check("hint", "INFO"),
        ],
    );
    write(
        &root.join("server-server-initialize-2026-01-02T03-04-05-678Z/checks.json"),
        &[
            check("init", "SUCCESS"),
            check("version", "WARNING"),
            check("optional", "SKIPPED"),
            check("wire-schema-valid", "SUCCESS"),
        ],
    );
    write(
        &root.join("server-ping-1767225600000/checks.json"),
        &[check("ping", "SUCCESS")],
    );
    fs::write(root.join("notes.txt"), "ignored").unwrap();
    fs::create_dir(root.join("empty")).unwrap();

    let result = load(root).unwrap();
    let names: Vec<_> = result.scenarios.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["ping", "server-initialize", "tools-list"]);
    assert_eq!(result.verdict, Verdict::Fail);
    assert_eq!(
        (
            result.scenarios_total,
            result.scenarios_passed,
            result.scenarios_failed
        ),
        (3, 2, 1)
    );
    assert_eq!(result.checks_total, 10);
    assert_eq!(
        result.tally,
        Tally {
            passed: 4,
            failed: 3,
            warnings: 1,
            skipped: 1,
            info: 1
        }
    );
    assert_eq!(result.wire_schema_failures, 1);
    let tools = &result.scenarios[2];
    assert_eq!(tools.verdict, Verdict::Fail);
    assert_eq!(tools.failed_check_ids, ["tools-shape", "wire-schema-valid"]);
    assert_eq!(result.scenarios[1].verdict, Verdict::Pass);

    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(value["source"], SOURCE);
    assert_eq!(value["verdict"], "fail");
    assert_eq!(value["warnings"], 1);
    assert_eq!(value["scenarios"][0]["verdict"], "pass");
    assert_eq!(value["scenarios"][0]["failed_check_ids"], json!([]));
    let text = value.to_string();
    assert!(!text.contains(SECRET) && !text.contains("private.example"));

    let human = result.to_string();
    assert!(
        human.starts_with(
            "Upstream conformance (modelcontextprotocol/conformance): FAIL \u{2014} 2/3 scenarios, 10 checks (4 passed, 3 failed, 1 warning, 1 wire-schema failure)\n"
        ),
        "{human}"
    );
    assert!(human.contains("  tools-list failed: tools-shape, wire-schema-valid\n"));
    assert_eq!(
        result.failure().unwrap(),
        "upstream conformance failed: 1/3 scenarios failed, 3 checks failed: tools-list [tools-shape, wire-schema-valid]"
    );
}

#[test]
fn a_single_file_or_a_scenario_directory_loads_and_passes() {
    let dir = tempdir().unwrap();
    let file = dir
        .path()
        .join("server-ping-2026-01-02T03-04-05Z/checks.json");
    write(&file, &[check("ping", "SUCCESS"), check("note", "WARNING")]);
    let single = load(&file).unwrap();
    assert_eq!(single.scenarios[0].name, "checks");
    assert_eq!(single.verdict, Verdict::Pass);
    assert!(single.failure().is_none());
    assert_eq!(
        single.to_string(),
        "Upstream conformance (modelcontextprotocol/conformance): PASS \u{2014} 1/1 scenarios, 2 checks (1 passed, 0 failed, 1 warning, 0 wire-schema failures)\n"
    );
    let scenario = load(file.parent().unwrap()).unwrap();
    assert_eq!(scenario.scenarios[0].name, "ping");
}

#[test]
fn names_and_ids_are_bounded_and_sanitized() {
    assert_eq!(scenario_name("server-tools-call-20260101"), "tools-call");
    assert_eq!(scenario_name("server-tools-call-2026"), "tools-call-2026");
    assert_eq!(scenario_name("custom"), "custom");
    assert_eq!(scenario_name("server-"), "unnamed");
    assert_eq!(
        strip_timestamp("-2026-01-02T03-04-05Z"),
        "-2026-01-02T03-04-05Z"
    );
    assert_eq!(identifier("a<script>\u{e9} b/c:d"), "ascriptb/c:d");
    assert_eq!(identifier(&"x".repeat(500)).len(), MAX_IDENTIFIER);

    let dir = tempdir().unwrap();
    let file = dir.path().join("checks.json");
    let many: Vec<_> = (0..100)
        .map(|i| check(&format!("fail-{i:03}"), "FAILURE"))
        .collect();
    write(&file, &many);
    let result = load(&file).unwrap();
    assert_eq!(result.tally.failed, 100);
    assert_eq!(result.scenarios[0].failed_check_ids.len(), MAX_FAILED_IDS);
    assert_eq!(result.scenarios[0].failed_check_ids[0], "fail-000");
}

#[test]
fn failure_lists_at_most_a_bounded_number_of_scenarios() {
    let dir = tempdir().unwrap();
    for i in 0..10 {
        write(
            &dir.path()
                .join(format!("server-s{i}-1767225600000/checks.json")),
            &[check("bad", "FAILURE")],
        );
    }
    let reason = load(dir.path()).unwrap().failure().unwrap();
    assert!(reason.starts_with(
        "upstream conformance failed: 10/10 scenarios failed, 10 checks failed: s0 [bad]; "
    ));
    assert!(reason.ends_with("; and 2 more"), "{reason}");
}

#[test]
fn invalid_results_are_rejected_without_echoing_values() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let cases = [
        (
            "object.json",
            "{\"id\": \"PRIVATE_UPSTREAM_PAYLOAD\"}",
            "is not a modelcontextprotocol/conformance checks.json array",
        ),
        (
            "missing-id.json",
            "[{\"status\": \"SUCCESS\"}]",
            "string id and status (line 1",
        ),
        (
            "bad-status.json",
            "[{\"id\": \"a\", \"status\": \"PRIVATE_UPSTREAM_PAYLOAD\"}]",
            "check 0 in ",
        ),
        (
            "lower.json",
            "[{\"id\": \"a\", \"status\": \"success\"}]",
            "unsupported status",
        ),
        ("empty.json", "[]", "contain no checks"),
    ];
    for (name, body, message) in cases {
        let path = root.join(name);
        fs::write(&path, body).unwrap();
        let error = format!("{:#}", load(&path).unwrap_err());
        assert!(error.contains(message), "{name}: {error}");
        assert!(!error.contains(SECRET), "{name}: {error}");
    }
    let error = format!("{:#}", load(&root.join("absent")).unwrap_err());
    assert!(
        error.contains("reading upstream conformance results"),
        "{error}"
    );

    let empty = root.join("nothing");
    fs::create_dir(&empty).unwrap();
    let error = format!("{:#}", load(&empty).unwrap_err());
    assert!(error.contains("has no checks.json"), "{error}");

    let big = root.join("big.json");
    fs::write(&big, vec![b' '; MAX_FILE_BYTES as usize + 1]).unwrap();
    assert!(format!("{:#}", load(&big).unwrap_err()).contains("exceed 16 MiB"));

    let error = format!(
        "{:#}",
        read_checks(&root.join("lower.json"), 0).err().unwrap()
    );
    assert!(error.contains("exceed 100000 checks"), "{error}");
}

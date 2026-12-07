use super::*;

fn sample() -> Config {
    toml::from_str(include_str!("../../examples/local.toml")).unwrap()
}

#[test]
fn empty_or_unknown_report_formats_are_rejected() {
    for invalid in ["[]", "[pdf]", "null", "json,csv"] {
        let yaml = format!("{STARTER_YAML}\nreport: {{formats: {invalid}}}\n");
        assert!(
            Config::from_yaml(&yaml, Default::default()).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn malformed_acceptance_criteria_cannot_silently_disable_the_gate() {
    for bad in [
        "{}",
        "null",
        "['< 0.1%']",
        "{p90: '< 2s'}",
        "{p95: null, min_requests: 1}",
        "{p99: '500ms'}",
        "{p95: '< 500'}",
        "{p95: '> 1s'}",
        "{p99: '< -2ms'}",
        "{error_rate: '< 0.1'}",
        "{error_rate: '< 101%'}",
        "{error_rate: '< -1%'}",
        "{error_rate: '< NaN%'}",
        "{error_rate: '< 0.1234567%'}",
        "{min_requests: 0}",
        "{min_requests: -1}",
        "{min_requests: 1.5}",
        "{throughput: null, min_requests: 1}",
        "{initialize_success_rate: null, min_requests: 1}",
        "{protocol_violations: null, min_requests: 1}",
        "{tool_error_rate: null, min_requests: 1}",
        "{throughput: '80 req/s'}",
        "{throughput: '== 80 req/s'}",
        "{throughput: '>= 80'}",
        "{throughput: '> NaN/s'}",
        "{throughput: '>= inf req/s'}",
        "{throughput: '>= 0/s'}",
        "{throughput: '> -1/s'}",
        "{initialize_success_rate: '< 99%'}",
        "{initialize_success_rate: '>= 100.000001%'}",
        "{initialize_success_rate: '== 0.0000001%'}",
        "{initialize_success_rate: '>= 100'}",
        "{protocol_violations: -1}",
        "{protocol_violations: 0.5}",
        "{protocol_violations: '>= 5'}",
        "{protocol_violations: '<= -1'}",
        "{tool_error_rate: '>= 0%'}",
    ] {
        let yaml = format!("{STARTER_YAML}\nassert: {bad}\n");
        assert!(
            Config::from_yaml(&yaml, Default::default()).is_err(),
            "{bad}"
        );
    }
    for bad in ["null", "{}", "['<= 15%']", "{p95: '<= 15%'}"] {
        let yaml = format!("{STARTER_YAML}\nbaseline: {bad}\n");
        assert!(
            Config::from_yaml(&yaml, Default::default()).is_err(),
            "baseline: {bad}"
        );
    }
}

#[test]
fn optional_wait_accepts_zero_and_preserves_explicit_durations_in_both_formats() {
    for (value, ms) in [
        (None, 0),
        (Some("0"), 0),
        (Some("\"0ms\""), 0),
        (Some("\"125ms\""), 125),
    ] {
        let yaml = format!(
            "users: 1\ntimeout: 3s\n{}",
            value.map(|s| format!("wait: {s}")).unwrap_or_default()
        );
        let toml = format!(
            "users = 1\ntimeout = \"3s\"\n{}",
            value.map(|s| format!("wait = {s}")).unwrap_or_default()
        );
        for load in [
            serde_yaml_ng::from_str::<Load>(&yaml).unwrap(),
            toml::from_str::<Load>(&toml).unwrap(),
        ] {
            let mut cfg = sample();
            cfg.load = load;
            cfg.validate().unwrap();
            assert_eq!(cfg.load.wait, Duration::from_millis(ms));
        }
    }
    for invalid in ["-1", "250", "\"-1s\""] {
        assert!(
            toml::from_str::<Load>(&format!("users = 1\ntimeout = \"3s\"\nwait = {invalid}"))
                .is_err()
        );
    }
}

#[test]
fn targets_accept_http_and_https_without_exposing_credentials_or_rewriting_tls_names() {
    for url in [
        "http://192.0.2.1:8080/mcp",
        "http://service.example/mcp",
        "https://service.example:8443/mcp",
        "https://localhost/mcp",
        "https://[2001:db8::1]/mcp",
    ] {
        let cfg = Config::check_target(url.parse().unwrap()).unwrap();
        assert_eq!(cfg.target.endpoint().as_str(), url);
    }
    for url in [
        "ftp://service.example/mcp",
        "http://u:p@localhost/mcp",
        "https://user@service.example/mcp",
        "https://service.example/mcp?token=abc",
        "https://service.example/mcp#fragment",
    ] {
        assert!(Config::check_target(url.parse().unwrap()).is_err(), "{url}");
    }
}

#[test]
fn local_limits_and_weights_are_checked_before_dispatch() {
    let mut cfg = sample();
    cfg.target.url = "http://localhost:9000/mcp".parse().unwrap();
    cfg.validate().unwrap();
    assert_eq!(cfg.target.url.host_str(), Some("127.0.0.1"));
    cfg.tasks[0].weight = 0;
    assert!(cfg.validate().is_err());
    assert!(loopback_addr("0.0.0.0:9000").is_err());
}

#[test]
fn request_validation_rejects_ambiguous_cases_and_checks_even_unused_targets() {
    let mut cfg = sample();
    cfg.tasks.push(cfg.tasks[0].clone());
    assert!(cfg.validate().is_err());
    cfg.tasks.last_mut().unwrap().name = Some("repeat".into());
    cfg.validate().unwrap();
    cfg.tasks[0].method = Method::ListTools;
    assert!(cfg.validate().is_err()); // A list must not silently discard tool arguments.
    let mut cfg = sample();
    cfg.target.endpoints.insert(
        "other".into(),
        "https://example.invalid/mcp?private".parse().unwrap(),
    );
    assert!(cfg.validate().is_err());
    cfg.target.endpoints.insert(
        "other".into(),
        "https://service.example:9000/private-path".parse().unwrap(),
    );
    cfg.target.selected = Some("other".into());
    cfg.validate().unwrap();
    assert_eq!(
        cfg.target.endpoint().as_str(),
        "https://service.example:9000/private-path"
    );
    cfg.target.selected = Some("absent".into());
    assert!(cfg.validate().is_err());
}

#[test]
fn selection_is_seeded_and_respects_weights() {
    let cfg = sample();
    let sequence = || {
        let mut rng = fastrand::Rng::with_seed(42);
        (0..1000)
            .map(|_| cfg.pick(&mut rng).tool.as_deref().unwrap())
            .collect::<Vec<_>>()
    };
    let draws = sequence();
    assert_eq!(draws, sequence());
    assert!((680..820).contains(&draws.iter().filter(|&&s| s == "echo").count()));
}

#[test]
fn target_auth_rejects_literal_secrets_plaintext_origin_mismatch_and_endpoint_reuse() {
    let base_https =
        STARTER_YAML.replace("http://127.0.0.1:8081/mcp", "https://a.example:8443/mcp");
    let valid_yaml = format!(
        "{base_https}\n"
    )
    .replace(
        "protocol: \"2025-11-25\"",
        "protocol: \"2025-11-25\"\n  endpoints:\n    same_origin: https://a.example:8443/v2/mcp\n    other_origin: https://b.example:8443/mcp\n  auth:\n    bearer_env: MY_MCP_TOKEN\n    origin: https://a.example:8443",
    );

    let cfg = Config::from_yaml(&valid_yaml, StartOptions::default()).unwrap();
    let auth = cfg.target.auth.as_ref().unwrap();
    assert_eq!(auth.bearer_env, "MY_MCP_TOKEN");
    assert_eq!(auth.origin, "https://a.example:8443");
    assert_eq!(auth.endpoint.as_deref(), Some("default"));

    // Switching to another origin or another named endpoint on the same origin fails closed.
    for ep in ["other_origin", "same_origin"] {
        assert!(
            Config::from_yaml(
                &valid_yaml,
                StartOptions {
                    endpoint: Some(ep.into()),
                    ..Default::default()
                },
            )
            .is_err(),
            "endpoint switch to {ep} should fail closed"
        );
    }

    // Browser uploads must reject target.auth even when syntactically valid.
    let browser_err = Config::from_browser_yaml(&valid_yaml)
        .err()
        .expect("browser upload with target.auth must fail")
        .to_string();
    assert!(browser_err.contains("browser-uploaded"), "{browser_err}");
    assert!(Config::from_browser_yaml(STARTER_YAML).is_ok());

    // Literal token or arbitrary headers fields are rejected without leaking the secret value.
    for bad_snippet in [
        "token: LITERAL_SECRET_VALUE",
        "headers:\n    Authorization: Bearer LITERAL_SECRET_VALUE",
        "auth:\n    token: LITERAL_SECRET_VALUE",
        "auth:\n    bearer_env: MY_MCP_TOKEN\n    origin: http://127.0.0.1:8081",
        "auth:\n    bearer_env: MY_MCP_TOKEN\n    origin: https://wrong.example:8443",
        "auth:\n    bearer_env: STARLING_FLOCK_KEY\n    origin: https://a.example:8443",
        "auth:\n    bearer_env: OTEL_EXPORTER_OTLP_HEADERS\n    origin: https://a.example:8443",
        "auth:\n    bearer_env: MY_MCP_TOKEN\n    origin: https://a.example:8443\n    endpoint: nonexistent",
    ] {
        let yaml = base_https.replace(
            "protocol: \"2025-11-25\"",
            &format!("protocol: \"2025-11-25\"\n  {bad_snippet}"),
        );
        let err = Config::from_yaml(&yaml, StartOptions::default())
            .err()
            .unwrap_or_else(|| panic!("expected rejection for {bad_snippet}"))
            .to_string();
        assert!(!err.contains("LITERAL_SECRET_VALUE"), "{err}");
    }

    // Plaintext target URL with HTTPS auth origin fails closed.
    let plain_with_auth = STARTER_YAML.replace(
        "protocol: \"2025-11-25\"",
        "protocol: \"2025-11-25\"\n  auth:\n    bearer_env: MY_MCP_TOKEN\n    origin: https://a.example:8443",
    );
    assert!(Config::from_yaml(&plain_with_auth, StartOptions::default()).is_err());

    // CLI auth on anonymous YAML works when origin matches, and conflicts when YAML already has target.auth.
    let mut anon = Config::from_yaml(&base_https, StartOptions::default()).unwrap();
    let cli_auth = crate::auth::AuthOptions {
        bearer_env: Some("CLI_TOKEN".into()),
        auth_origin: Some("https://a.example:8443".into()),
    };
    anon.apply_cli_auth(&cli_auth).unwrap();
    assert_eq!(anon.target.auth.as_ref().unwrap().bearer_env, "CLI_TOKEN");

    let mut with_yaml_auth = cfg;
    assert!(with_yaml_auth.apply_cli_auth(&cli_auth).is_err());
}

#[arty::test]
async fn session_open_fails_closed_when_auth_is_unresolved_or_origin_mismatched() {
    let base_https = STARTER_YAML
        .replace("http://127.0.0.1:8081/mcp", "https://127.0.0.1:1/mcp")
        .replace(
            "protocol: \"2025-11-25\"",
            "protocol: \"2025-11-25\"\n  auth:\n    bearer_env: UNSET_TEST_VAR\n    origin: https://127.0.0.1:1",
        );
    let cfg = Config::from_yaml(&base_https, StartOptions::default()).unwrap();
    // auth is declared, resolved_auth is None -> Session::open must fail closed with Outcome::Auth.
    let err = crate::mcp::Session::open(&cfg.target, &cfg.tasks, Duration::from_secs(1))
        .await
        .err()
        .expect("unresolved auth must fail closed");
    assert_eq!(err, crate::metrics::Outcome::Auth);
}

use super::*;

#[test]
fn env_name_validation_accepts_identifiers_and_rejects_tokens_or_reserved_prefixes() {
    for good in ["MY_MCP_TOKEN", "_TOKEN_1", "A", "STARLING_MCP_BEARER"] {
        validate_env_name(good).unwrap_or_else(|e| panic!("{good}: {e}"));
    }
    let secret = "Bearer super_secret_token_value";
    let err = validate_env_name(secret).unwrap_err().to_string();
    assert!(!err.contains("super_secret_token_value"));

    for bad in [
        "",
        "1TOKEN",
        "my_token",
        "TOKEN-1",
        "TOKEN WITH SPACE",
        "eyJhbGciOiJIUzI1NiJ9.payload.sig",
        &"A".repeat(MAX_ENV_NAME_BYTES + 1),
    ] {
        assert!(validate_env_name(bad).is_err(), "should reject {bad:?}");
    }
    for reserved in [
        "STARLING_FLOCK_KEY",
        "STARLING_FLOCK_CERT",
        "STARLING_FLOCK_CA",
        "OTEL_EXPORTER_OTLP_HEADERS",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
    ] {
        let err = validate_env_name(reserved).unwrap_err().to_string();
        assert!(err.contains("STARLING_FLOCK_*"), "{err}");
    }
}

#[test]
fn https_origin_validation_normalizes_exact_origins_and_rejects_plaintext_or_paths() {
    assert_eq!(
        validate_https_origin("https://MCP.Example.Test:443").unwrap(),
        "https://mcp.example.test"
    );
    assert_eq!(
        validate_https_origin("https://127.0.0.1:8443").unwrap(),
        "https://127.0.0.1:8443"
    );
    assert_eq!(
        validate_https_origin("https://[::1]:8443").unwrap(),
        "https://[::1]:8443"
    );

    let plain_err = validate_https_origin("http://127.0.0.1:8081")
        .unwrap_err()
        .to_string();
    assert!(plain_err.contains("HTTPS"), "{plain_err}");

    for bad in [
        "",
        "https://mcp.example.test/mcp",
        "https://mcp.example.test/",
        "https://user:SECRET_PW@mcp.example.test",
        "https://mcp.example.test?token=SECRET_QS",
        "https://mcp.example.test#SECRET_FRAG",
        "https://mcp.example.test ",
        "https://mcp.example.test\\evil",
        "ftp://mcp.example.test",
    ] {
        let err = validate_https_origin(bad).unwrap_err().to_string();
        assert!(!err.contains("SECRET_"), "leaked secret in error: {err}");
    }
}

#[test]
fn bearer_token_redacts_debug_and_rejects_invalid_or_control_values() {
    let sentinel = "tok_sentinel_9876543210_xyz";
    let token = BearerToken::from_raw("MY_TOKEN", sentinel).unwrap();
    assert_eq!(format!("{token:?}"), "[REDACTED]");
    assert!(!format!("{token:?}").contains(sentinel));
    let hdr = token.header_value();
    assert!(hdr.is_sensitive());
    assert_eq!(hdr.to_str().unwrap(), format!("Bearer {sentinel}"));

    let resolved = ResolvedAuth {
        origin: "https://mcp.example.test".into(),
        token: token.clone(),
    };
    let dbg = format!("{resolved:?}");
    assert!(dbg.contains("[REDACTED]"));
    assert!(!dbg.contains(sentinel));
    assert!(
        resolved
            .header_for(&Url::parse("https://mcp.example.test/mcp").unwrap())
            .is_some()
    );
    assert!(
        resolved
            .header_for(&Url::parse("https://other.example.test/mcp").unwrap())
            .is_none()
    );
    assert!(
        resolved
            .header_for(&Url::parse("http://mcp.example.test/mcp").unwrap())
            .is_none()
    );

    for bad in [
        "",
        "   ",
        "Bearer LEAK_ME",
        "LEAK_ME\r\nX-Injected: 1",
        "LEAK_ME\nnext",
        "LEAK_ME\tvalue",
        "LEAK_ME\0nul",
        "LEAK_ME_unicode_\u{00e9}",
        &"x".repeat(MAX_TOKEN_BYTES + 1),
    ] {
        let err = BearerToken::from_raw("MY_TOKEN", bad)
            .unwrap_err()
            .to_string();
        assert!(err.contains("MY_TOKEN"), "{err}");
        assert!(!err.contains("LEAK_ME"), "leaked token in error: {err}");
    }
}

#[test]
fn auth_options_require_both_flags_together() {
    assert!(!AuthOptions::default().is_set());
    assert!(
        AuthOptions::default()
            .to_target_auth("default".into())
            .unwrap()
            .is_none()
    );
    let partial = AuthOptions {
        bearer_env: Some("MY_TOKEN".into()),
        auth_origin: None,
    };
    assert!(partial.is_set());
    assert!(partial.to_target_auth("default".into()).is_err());

    let full = AuthOptions {
        bearer_env: Some("MY_TOKEN".into()),
        auth_origin: Some("https://mcp.example.test".into()),
    };
    let parsed = full.to_target_auth("default".into()).unwrap().unwrap();
    assert_eq!(parsed.bearer_env, "MY_TOKEN");
    assert_eq!(parsed.origin, "https://mcp.example.test");
    assert_eq!(parsed.endpoint.as_deref(), Some("default"));
}

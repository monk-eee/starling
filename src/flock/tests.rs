use super::*;

fn pulse(incarnation: u64, sequence: u64, requests: u64) -> Heartbeat {
    Heartbeat {
        bird_id: "wing-1".into(),
        incarnation,
        sequence,
        pid: 7,
        state: "running".into(),
        requests,
        p95_ms: Some(12.0),
        ..Default::default()
    }
}

#[test]
fn reconnects_do_not_duplicate_birds_or_freshen_replayed_counts() {
    let flock = Flock::default();
    let at = Instant::now();
    flock.record(pulse(1, 2, 8), at).unwrap();
    flock.record(pulse(1, 1, 3), at + STALE).unwrap();
    let birds = flock.view(at + STALE);
    assert_eq!(birds.len(), 1);
    assert!(birds[0].stale);
    assert_eq!(birds[0].requests, 8);
    flock.record(pulse(1, 3, 10), at + STALE).unwrap();
    assert!(!flock.view(at + STALE)[0].stale);
    assert_eq!(
        flock.record(pulse(2, 1, 0), at + STALE).unwrap_err().code(),
        RpcCode::AlreadyExists
    );
    flock.record(pulse(2, 1, 0), at + 2 * STALE).unwrap();
    assert_eq!(flock.view(at + 2 * STALE)[0].requests, 0);
    assert!(flock.view(at + 2 * STALE + RETAIN).is_empty());
}

#[test]
fn rpc_code_and_http_validation_cover_all_status_mappings() {
    for (code, expected_status) in [
        (RpcCode::InvalidArgument, StatusCode::BAD_REQUEST),
        (RpcCode::DeadlineExceeded, StatusCode::GATEWAY_TIMEOUT),
        (RpcCode::AlreadyExists, StatusCode::CONFLICT),
        (RpcCode::PermissionDenied, StatusCode::FORBIDDEN),
        (RpcCode::ResourceExhausted, StatusCode::TOO_MANY_REQUESTS),
        (RpcCode::FailedPrecondition, StatusCode::PRECONDITION_FAILED),
        (RpcCode::Unavailable, StatusCode::SERVICE_UNAVAILABLE),
        (RpcCode::Cancelled, StatusCode::REQUEST_TIMEOUT),
        (RpcCode::Internal, StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        assert_eq!(code.http_status(), expected_status);
        assert_eq!(
            RpcCode::from_str_or_status(Some(code.as_str()), StatusCode::INTERNAL_SERVER_ERROR),
            code
        );
        if code != RpcCode::Cancelled {
            assert_eq!(RpcCode::from_str_or_status(None, expected_status), code);
        }
        let status = RpcStatus::new(code, "detail");
        assert!(status.to_string().contains(code.as_str()));
        let resp = status.into_response();
        assert_eq!(resp.status, expected_status);
        assert_eq!(resp.headers[RPC_CODE_HEADER], code.as_str());
    }

    let flock = Flock::default();
    let get_req = HttpReq {
        method: Method::GET,
        uri: CHECK_IN_PATH.parse().unwrap(),
        headers: http::HeaderMap::new(),
        body: bytes::Bytes::new(),
    };
    assert_eq!(
        handle_rpc(get_req, flock.clone(), None).status,
        StatusCode::METHOD_NOT_ALLOWED
    );

    let bad_ct = HttpReq {
        method: Method::POST,
        uri: CHECK_IN_PATH.parse().unwrap(),
        headers: http::HeaderMap::new(),
        body: bytes::Bytes::new(),
    };
    assert_eq!(
        handle_rpc(bad_ct, flock.clone(), None).status,
        StatusCode::BAD_REQUEST
    );

    let mut proto_headers = http::HeaderMap::new();
    proto_headers.insert(
        header::CONTENT_TYPE,
        http::HeaderValue::from_static(PROTOBUF_CONTENT_TYPE),
    );
    let bad_proto = HttpReq {
        method: Method::POST,
        uri: CHECK_IN_PATH.parse().unwrap(),
        headers: proto_headers.clone(),
        body: bytes::Bytes::from_static(b"\xff\xff\xff"),
    };
    assert_eq!(
        handle_rpc(bad_proto, flock.clone(), None).status,
        StatusCode::BAD_REQUEST
    );

    let not_found = HttpReq {
        method: Method::POST,
        uri: "/unknown".parse().unwrap(),
        headers: proto_headers,
        body: bytes::Bytes::new(),
    };
    assert_eq!(
        handle_rpc(not_found, flock, None).status,
        StatusCode::NOT_FOUND
    );
}

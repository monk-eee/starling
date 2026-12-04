use std::{sync::Arc, time::Duration};

use async_net::{TcpListener, TcpStream};
use bytesbuf::{BytesView, mem::GlobalPool};
use futures_util::{AsyncReadExt, AsyncWriteExt};
use http::{Method, StatusCode};
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};

use super::{
    http_client::{ClientOptions, build_fetch_client},
    http_server::{self, HttpResp, ServerOptions},
    *,
};
use crate::rt::CancelToken;

struct TestPki {
    ca_pem: Vec<u8>,
    server_cert_pem: Vec<u8>,
    server_key_pem: Vec<u8>,
    client_cert_pem: Vec<u8>,
    client_key_pem: Vec<u8>,
    untrusted_cert_pem: Vec<u8>,
    untrusted_key_pem: Vec<u8>,
}

fn generate_test_pki() -> TestPki {
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().unwrap();
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);

    let mut srv_params =
        CertificateParams::new(vec!["localhost".into(), "127.0.0.1".into()]).unwrap();
    srv_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let srv_key = KeyPair::generate().unwrap();
    let srv_cert = srv_params.signed_by(&srv_key, &issuer).unwrap();

    let mut cli_params = CertificateParams::new(vec!["bird-01".into()]).unwrap();
    cli_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    let cli_key = KeyPair::generate().unwrap();
    let cli_cert = cli_params.signed_by(&cli_key, &issuer).unwrap();

    let mut rogue_ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    rogue_ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let rogue_ca_key = KeyPair::generate().unwrap();
    let rogue_issuer = Issuer::new(rogue_ca_params, rogue_ca_key);
    let mut bad_cli_params = CertificateParams::new(vec!["rogue".into()]).unwrap();
    bad_cli_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    let bad_cli_key = KeyPair::generate().unwrap();
    let bad_cli_cert = bad_cli_params
        .signed_by(&bad_cli_key, &rogue_issuer)
        .unwrap();

    TestPki {
        ca_pem: ca_cert.pem().into_bytes(),
        server_cert_pem: srv_cert.pem().into_bytes(),
        server_key_pem: srv_key.serialize_pem().into_bytes(),
        client_cert_pem: cli_cert.pem().into_bytes(),
        client_key_pem: cli_key.serialize_pem().into_bytes(),
        untrusted_cert_pem: bad_cli_cert.pem().into_bytes(),
        untrusted_key_pem: bad_cli_key.serialize_pem().into_bytes(),
    }
}

#[arty::test]
async fn mtls_http1_exchange_and_untrusted_client_rejection(cx: arty::task::Context) {
    crate::tests::install_test_tls();
    let pki = generate_test_pki();
    assert!(https_client_config().is_ok());
    assert!(parse_pem_certs(b"not a pem").is_err());
    assert!(parse_pem_key(b"not a key").is_err());
    assert!(server_name_for_host("[::1]").is_ok());
    assert!(server_name_for_host("").is_err());

    let server_tls = mtls_server_config(&pki.ca_pem, &pki.server_cert_pem, &pki.server_key_pem)
        .expect("mtls server config");
    let client_tls = mtls_client_config(&pki.ca_pem, &pki.client_cert_pem, &pki.client_key_pem)
        .expect("mtls client config");
    let bad_client_tls =
        mtls_client_config(&pki.ca_pem, &pki.untrusted_cert_pem, &pki.untrusted_key_pem)
            .expect("untrusted client config");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = CancelToken::new();
    let opts = ServerOptions {
        tls: Some(server_tls),
        max_body_for: Arc::new(|_, _| 4096),
        request_timeout: Some(Duration::from_secs(2)),
    };
    let server_sched = cx.scheduler().clone();
    let server_stop = stop.clone();
    let server =
        cx.scheduler().spawn(move |_| {
            http_server::serve(
                server_sched,
                listener,
                opts,
                server_stop,
                |req| async move {
                    HttpResp::bytes(StatusCode::OK, "application/octet-stream", req.body)
                },
            )
        });

    let url = format!("https://127.0.0.1:{}/echo", addr.port());
    let good = build_fetch_client(ClientOptions::with_tls(
        client_tls,
        Duration::from_secs(2),
        4096,
    ));
    let payload = b"hello-over-mtls";
    let resp = good
        .post(url.as_str())
        .bytes(BytesView::copied_from_slice(payload, &GlobalPool::new()))
        .fetch()
        .await
        .expect("mTLS request succeeded");
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().into_bytes().await.unwrap().to_bytes();
    assert_eq!(body.as_ref(), payload);

    // Reuse keep-alive mTLS connection for a second request.
    let resp2 = good.get(url.as_str()).fetch().await.unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    assert!(resp2.into_body().into_bytes().await.unwrap().is_empty());

    // Untrusted client certificate must fail TLS handshake / response.
    let bad = build_fetch_client(ClientOptions::with_tls(
        bad_client_tls,
        Duration::from_secs(2),
        4096,
    ));
    assert!(bad.get(url.as_str()).fetch().await.is_err());

    // Plaintext-only client must refuse https:// URLs.
    let plain = build_fetch_client(ClientOptions::plaintext(Duration::from_secs(2), 4096));
    assert!(plain.get(url.as_str()).fetch().await.is_err());

    stop.cancel();
    server.await.unwrap().unwrap();
}

#[arty::test]
async fn http_client_handles_chunked_eof_sse_no_body_and_limits(cx: arty::task::Context) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = CancelToken::new();
    let stop_flag = stop.clone();

    let raw_server = cx.scheduler().spawn(move |_| async move {
        loop {
            let accepted = {
                let accept = listener.accept();
                let cancel = stop_flag.cancelled();
                futures_util::pin_mut!(accept, cancel);
                match futures_util::future::select(accept, cancel).await {
                    futures_util::future::Either::Left((res, _)) => res.ok(),
                    futures_util::future::Either::Right(_) => None,
                }
            };
            let Some((mut stream, _)) = accepted else {
                break;
            };
            let mut buf = vec![0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req_line = std::str::from_utf8(&buf[..n])
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("");
            let response: &[u8] = if req_line.contains("/chunked-big") {
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n10\r\n0123456789abcdef\r\n0\r\n\r\n"
            } else if req_line.contains("/chunked") {
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\nX-Trailer: ok\r\n\r\n"
            } else if req_line.contains("/eof") {
                b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\neof-body"
            } else if req_line.contains("/nocontent") {
                b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n"
            } else if req_line.contains("/err") {
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail"
            } else if req_line.contains("/sse-chunked") {
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nd\r\ndata: first\n\n\r\ne\r\ndata: second\n\n\r\n0\r\n\r\n"
            } else if req_line.contains("/sse-eof") {
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: eof-sse\n\n"
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
            };
            let _ = stream.write_all(response).await;
            let _ = stream.flush().await;
            let _ = stream.close().await;
        }
    });

    let mut opts = ClientOptions::plaintext(Duration::from_secs(2), 12);
    opts.max_error_body_bytes = 0;
    let client = build_fetch_client(opts);

    // Chunked body
    let text = client
        .get(format!("http://{addr}/chunked").as_str())
        .fetch()
        .await
        .unwrap()
        .into_body()
        .into_text()
        .await
        .unwrap();
    assert_eq!(text, "hello world");

    // Chunked body exceeding max_body_bytes (12) is rejected
    assert!(
        client
            .get(format!("http://{addr}/chunked-big").as_str())
            .fetch()
            .await
            .is_err()
    );

    // EOF-delimited body
    let eof = client
        .get(format!("http://{addr}/eof").as_str())
        .fetch()
        .await
        .unwrap()
        .into_body()
        .into_text()
        .await
        .unwrap();
    assert_eq!(eof, "eof-body");

    // 204 No Content
    let nc = client
        .get(format!("http://{addr}/nocontent").as_str())
        .fetch()
        .await
        .unwrap();
    assert_eq!(nc.status(), StatusCode::NO_CONTENT);
    assert!(nc.into_body().into_bytes().await.unwrap().is_empty());

    // Error body dropped when max_error_body_bytes == 0
    let err_resp = client
        .get(format!("http://{addr}/err").as_str())
        .fetch()
        .await
        .unwrap();
    assert_eq!(err_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(err_resp.into_body().into_bytes().await.unwrap().is_empty());

    // Chunked SSE stream
    let sse_chunked = client
        .get(format!("http://{addr}/sse-chunked").as_str())
        .fetch()
        .await
        .unwrap()
        .into_body()
        .into_text()
        .await
        .unwrap();
    assert!(sse_chunked.contains("data: first") && sse_chunked.contains("data: second"));

    // EOF SSE stream
    let sse_eof = client
        .get(format!("http://{addr}/sse-eof").as_str())
        .fetch()
        .await
        .unwrap()
        .into_body()
        .into_text()
        .await
        .unwrap();
    assert!(sse_eof.contains("data: eof-sse"));

    stop.cancel();
    raw_server.await.unwrap();
}

#[arty::test]
async fn http_server_handles_chunked_100_continue_timeout_413_and_bad_requests(
    cx: arty::task::Context,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = CancelToken::new();
    let opts = ServerOptions {
        tls: None,
        max_body_for: Arc::new(|_, _| 32),
        request_timeout: Some(Duration::from_millis(80)),
    };
    let server_sched = cx.scheduler().clone();
    let server_stop = stop.clone();
    let server = cx.scheduler().spawn(move |_| {
        http_server::serve(
            server_sched,
            listener,
            opts,
            server_stop,
            |req| async move {
                match (req.method.clone(), req.uri.path()) {
                    (Method::POST, "/echo") => {
                        HttpResp::bytes(StatusCode::OK, "text/plain", req.body)
                    }
                    (Method::GET, "/slow") => {
                        crate::rt::sleep(Duration::from_millis(250)).await;
                        HttpResp::empty(StatusCode::OK)
                    }
                    (Method::GET, "/ws") => {
                        HttpResp::websocket(&req, Default::default(), |_| async {})
                    }
                    _ => HttpResp::empty(StatusCode::NOT_FOUND),
                }
            },
        )
    });

    async fn raw_exchange(addr: std::net::SocketAddr, raw: &[u8]) -> String {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(raw).await.unwrap();
        s.flush().await.unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    // Chunked request + Expect: 100-continue
    let chunked_resp = raw_exchange(
        addr,
        b"POST /echo HTTP/1.1\r\nHost: 127.0.0.1\r\nExpect: 100-continue\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
    )
    .await;
    assert!(chunked_resp.contains("100 Continue"));
    assert!(chunked_resp.contains("200 OK") && chunked_resp.ends_with("hello"));

    // Oversized chunked body -> 413 Payload Too Large
    let big_chunk = raw_exchange(
        addr,
        b"POST /echo HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n40\r\n",
    )
    .await;
    assert!(big_chunk.contains("413 Payload Too Large"));

    // Oversized content-length -> 413 Payload Too Large
    let big_len = raw_exchange(
        addr,
        b"POST /echo HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 99\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(big_len.contains("413 Payload Too Large"));

    // Request timeout -> 504 Gateway Timeout
    let slow = raw_exchange(
        addr,
        b"GET /slow HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(slow.contains("504 Gateway Timeout"));

    // Invalid WebSocket upgrade -> 400 Bad Request
    let bad_ws = raw_exchange(
        addr,
        b"GET /ws HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(bad_ws.contains("400 Bad Request"));

    // Malformed HTTP request -> 400 Bad Request
    let bad_req = raw_exchange(addr, b"BADREQUEST\r\n\r\n").await;
    assert!(bad_req.contains("400 Bad Request"));

    stop.cancel();
    server.await.unwrap().unwrap();
}

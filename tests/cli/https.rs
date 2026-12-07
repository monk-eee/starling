use super::*;

use futures_rustls::TlsAcceptor;
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};
use rustls::{
    ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer},
};

fn install_tls_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

pub(super) struct TestHttpsPki {
    pub(super) ca_pem: Vec<u8>,
    pub(super) server_config: Arc<ServerConfig>,
}

pub(super) fn generate_https_pki() -> TestHttpsPki {
    install_tls_provider();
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

    let cert_pem = srv_cert.pem().into_bytes();
    let key_pem = srv_key.serialize_pem().into_bytes();
    let certs: Vec<CertificateDer<'static>> =
        rustls_pemfile::certs(&mut std::io::BufReader::new(cert_pem.as_slice()))
            .collect::<std::io::Result<_>>()
            .unwrap();
    let key: PrivateKeyDer<'static> =
        rustls_pemfile::private_key(&mut std::io::BufReader::new(key_pem.as_slice()))
            .unwrap()
            .unwrap();
    let server_config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    TestHttpsPki {
        ca_pem: ca_cert.pem().into_bytes(),
        server_config: Arc::new(server_config),
    }
}

pub(super) struct HttpsResp {
    pub(super) status: StatusCode,
    pub(super) headers: Vec<(&'static str, String)>,
    pub(super) body: Vec<u8>,
}

impl HttpsResp {
    pub(super) fn json(status: StatusCode, value: &Value) -> Self {
        Self {
            status,
            headers: vec![("content-type", "application/json".into())],
            body: serde_json::to_vec(value).unwrap(),
        }
    }
}

pub(super) fn spawn_test_https<F, Fut>(
    scheduler: &arty::task::Scheduler,
    listener: TcpListener,
    tls_config: Arc<ServerConfig>,
    handler: F,
) -> TestServer
where
    F: Fn(String, HeaderMap, Vec<u8>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = HttpsResp> + Send + 'static,
{
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let handler = Arc::new(handler);
    let acceptor = TlsAcceptor::from(tls_config);
    let conn_sched = scheduler.clone();
    scheduler.spawn(move |_| async move {
        while !stop_flag.load(Ordering::SeqCst) {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
            let handler = handler.clone();
            let acceptor = acceptor.clone();
            conn_sched.spawn(move |_| async move {
                let Ok(mut stream) = acceptor.accept(tcp).await else {
                    return;
                };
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
                    let (method, headers, content_length, keep_alive) = {
                        let mut storage = [httparse::EMPTY_HEADER; 64];
                        let mut parsed = httparse::Request::new(&mut storage);
                        if !matches!(
                            parsed.parse(&buf[..header_end]),
                            Ok(httparse::Status::Complete(_))
                        ) {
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
                        (
                            parsed.method.unwrap_or("GET").to_owned(),
                            headers,
                            len,
                            keep_alive,
                        )
                    };
                    buf.drain(..header_end);
                    while buf.len() < content_length {
                        match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let body: Vec<u8> = buf.drain(..content_length).collect();
                    let resp = handler(method, headers, body).await;
                    let reason = resp.status.canonical_reason().unwrap_or("");
                    let mut head = format!(
                        "HTTP/1.1 {} {reason}\r\ncontent-length: {}\r\nconnection: {}\r\n",
                        resp.status.as_u16(),
                        resp.body.len(),
                        if keep_alive { "keep-alive" } else { "close" }
                    );
                    for (k, v) in &resp.headers {
                        let _ = write!(head, "{k}: {v}\r\n");
                    }
                    head.push_str("\r\n");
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

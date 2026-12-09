//! Ring is the only rustls CryptoProvider compiled into fcvm. tokio-tungstenite's
//! `ClientConfig::builder()` picks it without a process default (and panics when ring and
//! aws-lc-rs are both compiled in); reqwest, built with `rustls-no-provider`, needs ring
//! installed first, which `fcvm::tls_provider::client_builder` does. These tests drive the
//! same entry points as `src/fleet/agent/dial.rs` (`client_async_tls`) and the reqwest
//! clients against a local TLS server with a test certificate.

use std::sync::Arc;

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

struct TestServer {
    port: u16,
    cert: CertificateDer<'static>,
}

async fn tls_server(serve_http: bool) -> TestServer {
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert = ck.cert.der().clone();
    let key = PrivateKeyDer::try_from(ck.signing_key.serialize_der()).unwrap();
    let config =
        rustls::ServerConfig::builder_with_provider(Arc::new(fcvm::tls_provider::provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                if serve_http {
                    let mut buf = [0u8; 1024];
                    let _ = tls.read(&mut buf).await;
                    let _ = tls
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                        )
                        .await;
                    let _ = tls.shutdown().await;
                }
            });
        }
    });
    TestServer { port, cert }
}

/// The agent's dial path: `client_async_tls` over a connected TCP stream. The test
/// certificate is not in the bundled web roots, so the handshake must reach the server and
/// be refused for the certificate, not panic while building the client config.
#[tokio::test]
async fn the_agents_wss_dial_builds_its_tls_config_without_a_default_provider() {
    assert!(
        rustls::crypto::CryptoProvider::get_default().is_none(),
        "this test needs a process with no default provider (nextest runs one per test)"
    );
    let server = tls_server(false).await;
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", server.port))
        .await
        .unwrap();
    let request = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
        format!("wss://localhost:{}/", server.port),
    )
    .unwrap();
    let err = tokio_tungstenite::client_async_tls(request, tcp)
        .await
        .expect_err("a certificate outside the web roots must be refused");
    let text = err.to_string().to_lowercase();
    assert!(
        text.contains("certificate") || text.contains("unknownissuer"),
        "expected a certificate refusal from the handshake, got: {err}"
    );
}

/// A reqwest client from `client_builder` that trusts the test certificate completes a
/// real https exchange.
#[tokio::test]
async fn a_reqwest_client_completes_an_https_exchange_with_the_compiled_in_provider() {
    let server = tls_server(true).await;
    let client = fcvm::tls_provider::client_builder()
        .tls_backend_rustls()
        .tls_certs_only([reqwest::Certificate::from_der(server.cert.as_ref()).unwrap()])
        .resolve("localhost", ([127, 0, 0, 1], server.port).into())
        .build()
        .unwrap();
    let body = client
        .get(format!("https://localhost:{}/", server.port))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body, "ok");
}

/// A client from `client_builder` builds on a host with no CA bundle: the Lambda tile's image
/// (ubuntu with no ca-certificates) and the nested test image have none, and the bridged
/// health check builds a client per check. Which roots it trusts is `client_config`'s
/// (webpki-roots); this asserts only that the host's store is not needed.
///
/// RED BEFORE THE FIX (stand-in review of #2284): reqwest 0.13's `rustls-no-provider`
/// verifies through the platform store, and `build()` failed with "No CA certificates were
/// loaded from the system" when the store was empty. rustls-native-certs reads only
/// SSL_CERT_FILE and SSL_CERT_DIR when either is set, so both point at nothing here.
#[test]
fn a_client_builds_on_a_host_with_no_ca_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty.pem");
    std::fs::write(&empty, "").unwrap();
    // nextest runs each test in a process of its own, and this one has started no other
    // thread that reads the environment.
    std::env::set_var("SSL_CERT_FILE", &empty);
    std::env::set_var("SSL_CERT_DIR", dir.path());
    fcvm::tls_provider::client_builder()
        .build()
        .expect("a client builds with no CA bundle on the host");
}

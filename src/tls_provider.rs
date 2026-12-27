//! The one rustls CryptoProvider every TLS client in this crate runs on.
//!
//! reqwest 0.13 is built with `rustls-no-provider`, and reqwest requires a process default
//! provider before it builds a `Client`, so every client in this crate is built through
//! [`client_builder`], which installs ring first.
//!
//! [`client_builder`] also hands reqwest its rustls config, trusting the public roots compiled
//! into fcvm (webpki-roots), as reqwest 0.12's `rustls-tls` did. Left to itself, reqwest 0.13
//! verifies through the platform store, which needs a CA bundle on the host: the Lambda tile's
//! image and the nested test image have none, and every client there failed to build.
//!
//! Every WebSocket dial goes through [`ws_connect`] or [`ws_client_tls`], which hand
//! tokio-tungstenite the same config. Given no connector, tokio-tungstenite builds its own:
//! native-tls when that feature is compiled in, and otherwise a rustls config from the process
//! default provider, or from the only one compiled in, with whatever roots its features chose.
//! fcvm's own Cargo features compile in ring alone with webpki roots, but a build that unifies
//! rustls' default features (aws-lc-rs beside ring) panics there with no process default, and
//! one with native roots fails every wss handshake on a host with no CA bundle.
//! clippy.toml refuses tokio-tungstenite's own dial functions everywhere else.

use std::sync::{Arc, Once, OnceLock};

use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Response;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

static INSTALL: Once = Once::new();

/// ring's provider, the one every rustls config in this crate is built with. rustls
/// 0.23.48 deprecates it because ring has no post-quantum key exchange; this is the one
/// place that names it, so a move to another provider is a change here.
#[allow(deprecated)]
pub fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Install ring as the process-wide default provider. Idempotent; a default another
/// component already installed is kept.
pub fn install() {
    INSTALL.call_once(|| {
        let _ = provider().install_default();
    });
}

/// The rustls config of every reqwest client and WebSocket dial: ring, rustls' default
/// protocol versions, and the public roots compiled into fcvm. Built once; each client takes a
/// copy.
pub(crate) fn client_config() -> rustls::ClientConfig {
    static CONFIG: OnceLock<rustls::ClientConfig> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            rustls::ClientConfig::builder_with_provider(Arc::new(provider()))
                .with_safe_default_protocol_versions()
                .expect("ring supports rustls' default protocol versions")
                .with_root_certificates(roots)
                .with_no_client_auth()
        })
        .clone()
}

/// `reqwest::Client::builder()` with the provider installed and the public roots trusted. A
/// caller that trusts other certificates resets the backend first
/// (`.tls_backend_rustls().tls_certs_only(..)`). clippy.toml refuses reqwest's own
/// constructors everywhere else.
#[allow(clippy::disallowed_methods)]
pub fn client_builder() -> reqwest::ClientBuilder {
    install();
    reqwest::Client::builder().tls_backend_preconfigured(client_config())
}

/// `reqwest::get` with the provider installed.
pub async fn get(url: impl reqwest::IntoUrl) -> reqwest::Result<reqwest::Response> {
    client_builder().build()?.get(url).send().await
}

/// The connector every WebSocket dial passes: [`client_config`] as a rustls connector. A
/// `ws://` request stays plain; tokio-tungstenite applies the connector to `wss://` only.
pub fn ws_connector() -> tokio_tungstenite::Connector {
    tokio_tungstenite::Connector::Rustls(Arc::new(client_config()))
}

/// `tokio_tungstenite::connect_async` with [`ws_connector`].
#[allow(clippy::disallowed_methods)]
pub async fn ws_connect<R>(
    request: R,
) -> Result<
    (
        WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
        Response,
    ),
    tokio_tungstenite::tungstenite::Error,
>
where
    R: IntoClientRequest + Unpin,
{
    tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(ws_connector()))
        .await
}

/// `tokio_tungstenite::client_async_tls` over a stream the caller connected, with
/// [`ws_connector`].
#[allow(clippy::disallowed_methods)]
pub async fn ws_client_tls<R, S>(
    request: R,
    stream: S,
) -> Result<(WebSocketStream<MaybeTlsStream<S>>, Response), tokio_tungstenite::tungstenite::Error>
where
    R: IntoClientRequest + Unpin,
    S: 'static + AsyncRead + AsyncWrite + Send + Unpin,
    MaybeTlsStream<S>: Unpin,
{
    tokio_tungstenite::client_async_tls_with_config(request, stream, None, Some(ws_connector()))
        .await
}

//! The one rustls CryptoProvider every TLS client in this crate runs on.
//!
//! reqwest 0.13 is built with `rustls-no-provider`, so that ring (already selected for
//! rustls, tokio-rustls, instant-acme and rcgen) is the only provider compiled in and
//! tokio-tungstenite's `ClientConfig::builder()` can pick it without a process default.
//! reqwest itself requires a process default before it builds a `Client`, so every client
//! in this crate is built through [`client_builder`], which installs ring first.
//!
//! [`client_builder`] also hands reqwest its rustls config, trusting the public roots compiled
//! into fcvm (webpki-roots), as reqwest 0.12's `rustls-tls` did. Left to itself, reqwest 0.13
//! verifies through the platform store, which needs a CA bundle on the host: the Lambda tile's
//! image and the nested test image have none, and every client there failed to build.

use std::sync::{Once, OnceLock};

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

/// The rustls config of every reqwest client: ring, rustls' default protocol versions, and
/// the public roots compiled into fcvm. Built once; each client takes a copy.
fn client_config() -> rustls::ClientConfig {
    static CONFIG: OnceLock<rustls::ClientConfig> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(provider()))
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

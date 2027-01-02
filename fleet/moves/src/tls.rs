//! The certificate that a program of the demo shows, read again when it changes.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use rustls::ServerConfig;

/// The newest valid pair in the directory. A pair that is half replaced does not parse or does
/// not match, and the one before it stays.
pub struct Certs {
    dir: PathBuf,
    read: Mutex<Read>,
}

/// The files as last read, and the config of the last pair that was valid.
#[derive(Default)]
struct Read {
    cert: Vec<u8>,
    key: Vec<u8>,
    config: Option<Arc<ServerConfig>>,
}

impl Certs {
    pub fn new(dir: PathBuf) -> Self {
        Certs {
            dir,
            read: Mutex::default(),
        }
    }

    pub fn current(&self) -> Option<Arc<ServerConfig>> {
        let mut read = self.read.lock().unwrap();
        let cert = std::fs::read(self.dir.join("cert.pem"));
        let key = std::fs::read(self.dir.join("key.pem"));
        if let (Ok(cert), Ok(key)) = (cert, key) {
            if cert != read.cert || key != read.key {
                match config(&cert, &key) {
                    Ok(new) => read.config = Some(new),
                    Err(e) => eprintln!("{}: {e:#}", self.dir.display()),
                }
                (read.cert, read.key) = (cert, key);
            }
        }
        read.config.clone()
    }
}

fn config(cert: &[u8], key: &[u8]) -> anyhow::Result<Arc<ServerConfig>> {
    let chain = CertificateDer::pem_slice_iter(cert).collect::<Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_slice(key)?;
    // Deprecated for lack of post-quantum key exchange, like src/tls_provider.rs.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, key)?;
    Ok(Arc::new(config))
}

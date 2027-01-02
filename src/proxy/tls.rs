//! The proxy's TLS: both ends show a certificate from one private authority.
//!
//! A directory holds what one end needs: `ca.pem`, `cert.pem` and `key.pem`. A host's
//! certificate is good for a client only and the proxy's for a server only, so a host cannot
//! stand in for the proxy. The authority is the proxy's own, so the name in the proxy's
//! certificate is a fixed one ([`SERVER_NAME`]) and not its address.

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName};

/// The name in every proxy certificate, which hosts check.
pub const SERVER_NAME: &str = "fcvm-proxy";

const CA: &str = "ca.pem";
const CA_KEY: &str = "ca.key";
const CERT: &str = "cert.pem";
const KEY: &str = "key.pem";

struct Identity {
    roots: Arc<rustls::RootCertStore>,
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
}

fn load(dir: &Path) -> Result<Identity> {
    let certificates = |name: &str| -> Result<Vec<CertificateDer<'static>>> {
        let path = dir.join(name);
        let read = CertificateDer::pem_file_iter(&path)
            .and_then(Iterator::collect::<std::result::Result<Vec<_>, _>>)
            .with_context(|| format!("reading the certificates in {}", path.display()))?;
        anyhow::ensure!(!read.is_empty(), "{} has no certificate", path.display());
        Ok(read)
    };
    let mut roots = rustls::RootCertStore::empty();
    for authority in certificates(CA)? {
        roots
            .add(authority)
            .with_context(|| format!("trusting {}", dir.join(CA).display()))?;
    }
    let key = dir.join(KEY);
    Ok(Identity {
        roots: Arc::new(roots),
        chain: certificates(CERT)?,
        key: PrivateKeyDer::from_pem_file(&key)
            .with_context(|| format!("reading the key in {}", key.display()))?,
    })
}

/// What a host connects to the proxy with.
pub fn client(dir: &Path) -> Result<(tokio_rustls::TlsConnector, ServerName<'static>)> {
    let identity = load(dir)?;
    let config =
        rustls::ClientConfig::builder_with_provider(Arc::new(crate::tls_provider::provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(identity.roots)
            .with_client_auth_cert(identity.chain, identity.key)
            .context("using the host's certificate")?;
    let name = ServerName::try_from(SERVER_NAME).expect("a valid name");
    Ok((Arc::new(config).into(), name))
}

/// What the proxy accepts hosts with.
pub fn server(dir: &Path) -> Result<tokio_rustls::TlsAcceptor> {
    let identity = load(dir)?;
    let provider = Arc::new(crate::tls_provider::provider());
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        identity.roots,
        provider.clone(),
    )
    .build()
    .context("checking hosts against the authority")?;
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(identity.chain, identity.key)
        .context("using the proxy's certificate")?;
    Ok(Arc::new(config).into())
}

/// Create `path` with `text`, readable by its owner alone. An existing file is an error.
fn create_private(path: &Path, text: &str) -> Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .with_context(|| format!("writing {}", path.display()))
}

/// Make the certificates of a proxy and its hosts under `dir`: the authority (`ca.pem`,
/// `ca.key`) and a directory for the proxy and for each host. An authority that is there
/// already signs the new hosts' certificates.
pub fn make(dir: &Path, hosts: &[String]) -> Result<Vec<std::path::PathBuf>> {
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer,
        KeyPair, KeyUsagePurpose,
    };
    for host in hosts {
        anyhow::ensure!(
            !host.is_empty()
                && host != "proxy"
                && !host.starts_with('.')
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
            "{host:?} cannot name a host's directory"
        );
    }
    crate::paths::ensure_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
    let named = |name: &str| -> Result<CertificateParams> {
        let mut params = CertificateParams::new(vec![name.to_string()])?;
        params.distinguished_name.push(DnType::CommonName, name);
        Ok(params)
    };
    let fresh = !dir.join(CA_KEY).exists();
    // Looked at before anything is written, so that a refusal leaves the directory as it was.
    if fresh && dir.join(CA).exists() {
        anyhow::bail!(
            "{} is there and {} is not, so no new certificate can be signed; nothing was changed. \
             Put the authority's key back, or give another directory",
            dir.join(CA).display(),
            dir.join(CA_KEY).display()
        );
    }
    let proxy = fresh.then_some("proxy");
    for end in proxy.into_iter().chain(hosts.iter().map(String::as_str)) {
        let end = dir.join(end);
        anyhow::ensure!(
            !end.exists(),
            "{} is there already; nothing was changed. Run it again with only the new names in \
             --host",
            end.display()
        );
    }
    if fresh {
        let key = KeyPair::generate()?;
        let mut params = named("fcvm-proxy-authority")?;
        params.subject_alt_names.clear();
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let authority = params.self_signed(&key)?;
        create_private(&dir.join(CA), &authority.pem())?;
        create_private(&dir.join(CA_KEY), &key.serialize_pem())?;
    }
    let read = |name: &str| {
        let path = dir.join(name);
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
    };
    let authority = read(CA)?;
    let issuer = Issuer::from_ca_cert_pem(&authority, KeyPair::from_pem(&read(CA_KEY)?)?)?;
    let proxy = fresh.then_some(("proxy", SERVER_NAME, ExtendedKeyUsagePurpose::ServerAuth));
    let ends = proxy.into_iter().chain(hosts.iter().map(|host| {
        (
            host.as_str(),
            host.as_str(),
            ExtendedKeyUsagePurpose::ClientAuth,
        )
    }));
    let mut made = Vec::new();
    for (directory, name, purpose) in ends {
        let key = KeyPair::generate()?;
        let mut params = named(name)?;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![purpose];
        let certificate = params.signed_by(&key, &issuer)?;
        let end = dir.join(directory);
        std::fs::create_dir(&end).with_context(|| format!("creating {}", end.display()))?;
        create_private(&end.join(CA), &authority)?;
        create_private(&end.join(CERT), &certificate.pem())?;
        create_private(&end.join(KEY), &key.serialize_pem())?;
        made.push(end);
    }
    Ok(made)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second run names what is in the way, and leaves the directory as it was.
    #[test]
    fn certificates_are_not_made_over_ones_that_are_there() {
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path();
        let hosts = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let listed = || {
            let entries = std::fs::read_dir(dir).unwrap();
            let mut names: Vec<_> = entries.map(|e| e.unwrap().file_name()).collect();
            names.sort();
            names
        };
        make(dir, &hosts(&["a"])).unwrap();
        let before = listed();
        // A new host before the one that is there.
        let error = format!("{:#}", make(dir, &hosts(&["c", "a"])).unwrap_err());
        let there = format!("{} is there already", dir.join("a").display());
        assert!(error.contains(&there), "{error}");
        assert!(error.contains("nothing was changed"), "{error}");
        assert!(error.contains("only the new names"), "{error}");
        assert_eq!(listed(), before);

        // The authority's key has been put away.
        std::fs::remove_file(dir.join(CA_KEY)).unwrap();
        let before = listed();
        let error = format!("{:#}", make(dir, &hosts(&["d"])).unwrap_err());
        let missing = format!("{} is not", dir.join(CA_KEY).display());
        assert!(error.contains(&missing), "{error}");
        assert!(error.contains("nothing was changed"), "{error}");
        assert_eq!(listed(), before);
    }

    async fn handshake(server_dir: &Path, client_dir: &Path) -> (bool, bool) {
        let (near, far) = tokio::io::duplex(1 << 16);
        let acceptor = server(server_dir).unwrap();
        let (connector, name) = client(client_dir).unwrap();
        let accepting = async {
            // A refused client learns of it when it reads, so the accept is the verdict.
            acceptor.accept(far).await.is_ok()
        };
        let (accepted, connected) = tokio::join!(accepting, connector.connect(name, near));
        (accepted, connected.is_ok())
    }

    #[tokio::test]
    async fn only_ends_of_one_authority_in_their_own_roles_connect() {
        let dir = tempfile::tempdir().unwrap();
        let (ours, theirs) = (dir.path().join("ours"), dir.path().join("theirs"));
        let hosts = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
        make(&ours, &hosts(&["a"])).unwrap();
        make(&theirs, &hosts(&["a"])).unwrap();
        assert_eq!(
            handshake(&ours.join("proxy"), &ours.join("a")).await,
            (true, true)
        );
        // Another authority's host, and another authority's proxy.
        assert!(!handshake(&ours.join("proxy"), &theirs.join("a")).await.0);
        assert!(!handshake(&theirs.join("proxy"), &ours.join("a")).await.1);
        // A host in the proxy's place, and the proxy in a host's.
        assert!(!handshake(&ours.join("a"), &ours.join("a")).await.1);
        assert!(!handshake(&ours.join("proxy"), &ours.join("proxy")).await.0);
        // A host added later.
        assert_eq!(make(&ours, &hosts(&["b"])).unwrap(), [ours.join("b")]);
        assert_eq!(
            handshake(&ours.join("proxy"), &ours.join("b")).await,
            (true, true)
        );
    }

    #[test]
    fn keys_are_their_owners_alone_and_a_host_cannot_be_named_out_of_the_directory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        make(dir.path(), &["a".to_string()]).unwrap();
        for key in ["ca.key", "proxy/key.pem", "a/key.pem"] {
            let mode = std::fs::metadata(dir.path().join(key))
                .unwrap()
                .permissions();
            assert_eq!(mode.mode() & 0o777, 0o600, "{key}");
        }
        for name in ["", "proxy", "..", ".x", "a/b"] {
            make(dir.path(), &[name.to_string()]).unwrap_err();
        }
    }
}

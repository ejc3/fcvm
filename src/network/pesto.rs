//! pasta's configuration protocol ("pesto", passt's `pesto.h` and `conf.c`), as far as
//! fcvm speaks it: a reset of what pasta holds about one guest, over the control socket of
//! a pasta that stays with its namespace (`pasta -c`).
//!
//! On a connection pasta sends a hello and its current forwarding tables. The client then
//! sends a request code (`enum pesto_request`): new tables, or a reset. pasta answers with a
//! status byte (`enum pesto_status`) and closes. The request code and the reset are protocol
//! version 4, from the patches fcvm carries (`scripts/passt-control-*.patch`):
//!
//! - on [`REQ_RESET`] pasta closes every flow it has (TCP, spliced TCP, UDP, ping), sending
//!   nothing to the guest's side, and takes back the guest MAC and addresses it learned
//!   from traffic;
//! - it sends the status once the flows are closed: 0 done. 1 (a forwarding rule could not
//!   be bound, the old rules are back) and 2 (nor could they be restored) answer only a
//!   request for new tables.
//!
//! A reset leaves pasta's forwarding rules alone. A pasta in a namespace pool has none: a
//! clone with a published port does not take a pooled namespace.

use anyhow::{bail, ensure, Context, Result};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// `PESTO_SERVER_MAGIC`.
const MAGIC: &[u8; 8] = b"basil:s\0";
/// `PESTO_PROTOCOL_VERSION` of the pinned passt with fcvm's patches. Another version has
/// other messages, and one before 4 has no reset.
const VERSION: u32 = 4;
/// `PIF_NAME_SIZE` and `IFNAMSIZ`, which size the messages below.
const PIF_NAME_SIZE: u32 = 128;
const IFNAMSIZ: u32 = 16;
/// `sizeof(struct fwd_rule)`: two 16-byte addresses, the interface name, three ports, the
/// protocol and the flags.
const RULE_SIZE: usize = 16 + 16 + IFNAMSIZ as usize + 2 + 2 + 2 + 1 + 1;
/// `PESTO_REQ_RESET`: forget the guest. No payload follows.
const REQ_RESET: u8 = 2;
/// The end of pasta's tables (`PIF_NONE`).
const END: u8 = 0;
/// `PESTO_STATUS_ROLLBACK`: the new rules failed and the old ones are back.
const STATUS_ROLLBACK: u8 = 1;
/// `PESTO_STATUS_FAILED`: the new rules failed and the old ones could not be restored.
const STATUS_FAILED: u8 = 2;
/// A reset is one loop of pasta's event handler; this is for a pasta that has stopped.
const BUDGET: Duration = Duration::from_secs(5);

/// Have the pasta listening on `control` forget its guest: every flow closed, the guest's
/// MAC and addresses as pasta started with them. Returns once pasta says it is done.
pub async fn reset(control: &Path) -> Result<()> {
    tokio::time::timeout(BUDGET, exchange(control, &[REQ_RESET]))
        .await
        .with_context(|| {
            format!(
                "pasta did not answer on {} in {BUDGET:?}",
                control.display()
            )
        })?
        .with_context(|| format!("resetting pasta over {}", control.display()))
}

/// One connection: read pasta's hello and tables, send `request`, read the status byte.
async fn exchange(control: &Path, request: &[u8]) -> Result<()> {
    let mut stream = UnixStream::connect(control)
        .await
        .context("connecting to the control socket")?;
    let mut hello = [0u8; 20];
    stream
        .read_exact(&mut hello)
        .await
        .context("reading pasta's hello")?;
    let word = |at: usize| u32::from_be_bytes(hello[at..at + 4].try_into().expect("four bytes"));
    ensure!(
        &hello[..8] == MAGIC,
        "not a pasta control socket: {:?}",
        &hello[..8]
    );
    ensure!(
        (word(8), word(12), word(16)) == (VERSION, PIF_NAME_SIZE, IFNAMSIZ),
        "pasta speaks configuration protocol {} (names of {} and {} bytes); this client \
         speaks {VERSION} ({PIF_NAME_SIZE} and {IFNAMSIZ})",
        word(8),
        word(12),
        word(16)
    );
    // pasta's own tables: an interface id, its name, capabilities and rule count, then the
    // rules; a zero id ends them. Nothing here uses them, and pasta reads no request
    // before it has written them.
    loop {
        let id = stream.read_u8().await.context("reading pasta's tables")?;
        if id == END {
            break;
        }
        let mut info = [0u8; PIF_NAME_SIZE as usize + 8];
        stream
            .read_exact(&mut info)
            .await
            .context("reading an interface's entry")?;
        let count = u32::from_be_bytes(info[info.len() - 4..].try_into().expect("four bytes"));
        ensure!(count <= 255, "pasta lists {count} rules for one interface");
        let mut rules = vec![0u8; count as usize * RULE_SIZE];
        stream
            .read_exact(&mut rules)
            .await
            .context("reading an interface's rules")?;
    }
    stream
        .write_all(request)
        .await
        .context("sending the request")?;
    // A pasta that does not know the request closes here with no status byte: an error,
    // since nothing then says the reset happened.
    let status = stream
        .read_u8()
        .await
        .context("reading pasta's status (a pasta without fcvm's patches sends none)")?;
    match status {
        STATUS_ROLLBACK => bail!("pasta could not bind a forwarding rule, old rules restored"),
        STATUS_FAILED => bail!("pasta could not bind a forwarding rule or restore the old ones"),
        _ => {}
    }
    ensure!(status == 0, "pasta answered with status {status:#x}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    /// A stand-in pasta: sends `greeting`, reads the request code, answers `status`, and
    /// returns everything the client sent before it closed.
    async fn serve(listener: UnixListener, greeting: Vec<u8>, status: Option<u8>) -> Vec<u8> {
        let (mut stream, _) = listener.accept().await.unwrap();
        stream.write_all(&greeting).await.unwrap();
        let mut request = vec![0u8; 1];
        if stream.read_exact(&mut request).await.is_err() {
            return Vec::new();
        }
        if let Some(status) = status {
            let _ = stream.write_all(&[status]).await;
        } else {
            drop(stream.shutdown().await);
        }
        let _ = stream.read_to_end(&mut request).await;
        request
    }

    fn hello(version: u32) -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        for word in [version, PIF_NAME_SIZE, IFNAMSIZ] {
            bytes.extend_from_slice(&word.to_be_bytes());
        }
        bytes
    }

    /// An interface with `rules` forwarding rules, as pasta lists it.
    fn table(id: u8, rules: u32) -> Vec<u8> {
        let mut bytes = vec![id];
        bytes.extend_from_slice(&[b'H'; PIF_NAME_SIZE as usize]);
        bytes.extend_from_slice(&0x3fu32.to_be_bytes());
        bytes.extend_from_slice(&rules.to_be_bytes());
        bytes.extend(std::iter::repeat_n(0xaa, rules as usize * RULE_SIZE));
        bytes
    }

    async fn run(greeting: Vec<u8>, status: Option<u8>) -> (Result<()>, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let pasta = tokio::spawn(serve(listener, greeting, status));
        let outcome = reset(&path).await;
        (outcome, pasta.await.unwrap())
    }

    /// The reset reads past pasta's tables, whatever they hold, sends the reset request code
    /// and nothing else, and takes a zero status as done.
    #[tokio::test]
    async fn a_reset_is_the_request_code_after_pastas_tables_and_a_zero_status() {
        let mut greeting = hello(VERSION);
        greeting.extend(table(1, 0));
        greeting.extend(table(3, 2));
        greeting.push(END);
        let (outcome, request) = run(greeting, Some(0)).await;
        outcome.unwrap();
        assert_eq!(request, [REQ_RESET]);
    }

    /// A pasta that closes without a status, reports a rule it could not bind, or speaks
    /// another protocol version (3 has no reset) is an error: nothing then says its flows
    /// are gone.
    #[tokio::test]
    async fn a_reset_pasta_did_not_confirm_is_an_error() {
        let mut plain = hello(VERSION);
        plain.push(END);
        let (outcome, _) = run(plain.clone(), None).await;
        assert!(format!("{:#}", outcome.unwrap_err()).contains("status"));
        let (outcome, _) = run(plain.clone(), Some(STATUS_ROLLBACK)).await;
        assert!(format!("{:#}", outcome.unwrap_err()).contains("old rules restored"));
        let (outcome, _) = run(plain.clone(), Some(STATUS_FAILED)).await;
        assert!(format!("{:#}", outcome.unwrap_err()).contains("restore the old ones"));
        let (outcome, _) = run(plain, Some(0x80)).await;
        assert!(format!("{:#}", outcome.unwrap_err()).contains("0x80"));

        let mut other = hello(3);
        other.push(END);
        let (outcome, request) = run(other, Some(0)).await;
        assert!(format!("{:#}", outcome.unwrap_err()).contains("protocol 3"));
        assert_eq!(
            request, b"",
            "no request goes to a pasta of another version"
        );
    }

    /// The constants above are passt's, from the carried patch that defines them: a pasta
    /// built with fcvm's patches and this client must agree on the version and the code.
    /// The patch is read at run time, not embedded: it is passt's code
    /// (`no_source_embeds_a_passt_patch` in tests/test_pasta_pin.rs).
    #[test]
    fn the_version_and_request_code_are_the_carried_patchs() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scripts/passt-control-3-reset-request.patch"
        );
        let patch = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let added = |line: String| patch.lines().any(|l| l == format!("+{line}"));
        assert!(added(format!("#define PESTO_PROTOCOL_VERSION\t{VERSION}")));
        assert!(added(format!("\tPESTO_REQ_RESET = {REQ_RESET},")));
    }
}

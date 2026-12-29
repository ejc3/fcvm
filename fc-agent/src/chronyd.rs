//! Commands to the running chronyd over its Unix socket, in the protocol `chronyc` speaks.
//!
//! A restore keeps the chronyd it finds in the snapshot and tells it that the clock moved
//! (`agent::ChronydLifecycle`). A new daemon costs every clone about 3 MiB of memory
//! written: the old one's exit, a fork, an exec, the relocations of its TLS libraries, and a
//! `chronyc` to ask it for its sources. A command is one datagram each way.
//!
//! The layout is chrony 4.5's candm.h, protocol version 6: a 20 byte header and the
//! command's data, padded to at least the reply's length, all big-endian. The daemon answers
//! any other version with an error status, which fails the command here.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use anyhow::{bail, Context, Result};

/// chronyd's command socket. `agent::CHRONY_CONF` sets no `bindcmdaddress`, so this is the
/// compiled-in default.
pub(crate) const COMMAND_SOCKET: &str = "/run/chrony/chronyd.sock";

/// chronyd answers a command as it reads it. One that has not in this long is not usable.
const REPLY_TIMEOUT: Duration = Duration::from_millis(500);

const PROTOCOL_VERSION: u8 = 6;
const PACKET_REQUEST: u8 = 1;
const PACKET_REPLY: u8 = 2;
const REQUEST_HEADER: usize = 20;
const REPLY_HEADER: usize = 28;
/// Longer than each command below with the padding chronyd wants of it.
const REQUEST_LENGTH: usize = 128;

const ONLINE: u16 = 1;
const BURST: u16 = 3;
const SOURCE_COUNT: u16 = 14;
const SOURCE_DATA: u16 = 15;
const DELTA_FREQUENCY: u16 = 31;
const REFRESH: u16 = 53;
const RESET_SOURCES: u16 = 66;

/// The address family chronyd gives a source whose name it has not resolved.
const FAMILY_UNRESOLVED: u16 = 3;

/// A socket chronyd can answer. Its file is removed on drop.
pub(crate) struct Commands {
    socket: tokio::net::UnixDatagram,
    path: PathBuf,
}

impl Commands {
    /// Connect to the daemon listening at `daemon`.
    pub(crate) fn connect(daemon: &Path) -> Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        // chronyd answers to a path, so the socket needs one, in the directory only root and
        // chronyd's user can enter.
        let path = daemon.with_file_name(format!(
            "fc-agent.{}.{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let socket = tokio::net::UnixDatagram::bind(&path)
            .with_context(|| format!("binding {}", path.display()))?;
        let commands = Self { socket, path };
        commands
            .socket
            .connect(daemon)
            .with_context(|| format!("connecting to {}", daemon.display()))?;
        Ok(commands)
    }

    /// Send `command` and return its reply's data once chronyd says it succeeded.
    async fn command(&self, command: u16, data: &[u8]) -> Result<Vec<u8>> {
        static SEQUENCE: AtomicU32 = AtomicU32::new(1);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let mut request = [0u8; REQUEST_LENGTH];
        request[0] = PROTOCOL_VERSION;
        request[1] = PACKET_REQUEST;
        request[4..6].copy_from_slice(&command.to_be_bytes());
        request[8..12].copy_from_slice(&sequence.to_be_bytes());
        request[REQUEST_HEADER..REQUEST_HEADER + data.len()].copy_from_slice(data);
        let exchange = async {
            self.socket.send(&request).await.context("sending")?;
            let mut reply = [0u8; 1024];
            loop {
                let length = self.socket.recv(&mut reply).await.context("receiving")?;
                // The reply to an earlier command that was given up on.
                if length < REPLY_HEADER || reply[16..20] != sequence.to_be_bytes() {
                    continue;
                }
                let status = u16::from_be_bytes([reply[8], reply[9]]);
                if reply[1] != PACKET_REPLY || status != 0 {
                    bail!("chronyd answered with status {status}");
                }
                return Ok(reply[REPLY_HEADER..length].to_vec());
            }
        };
        tokio::time::timeout(REPLY_TIMEOUT, exchange)
            .await
            .unwrap_or_else(|_| bail!("no answer within {REPLY_TIMEOUT:?}"))
            .with_context(|| format!("chronyd command {command}"))
    }

    /// Drop every measurement, cancel what is left of the correction chronyd was making,
    /// and go back to the shortest poll interval: what chrony's manual gives for a clock
    /// that moved behind the daemon's back (`chronyc reset sources`).
    pub(crate) async fn reset_sources(&self) -> Result<()> {
        self.command(RESET_SOURCES, &[]).await.map(drop)
    }

    /// Add `ppm` to the frequency correction chronyd applies.
    pub(crate) async fn add_frequency(&self, ppm: f64) -> Result<()> {
        self.command(DELTA_FREQUENCY, &network_float(ppm))
            .await
            .map(drop)
    }

    /// Measure every source now, four times, as `iburst` does when the daemon starts.
    /// Brings them online first: a snapshot can hold a daemon that a snapshot's resume had
    /// taken offline (`snapshot_network::resume_source_network`).
    pub(crate) async fn measure(&self) -> Result<()> {
        self.command(ONLINE, &[0; 40]).await?;
        // An address mask and an address, both unspecified, for every source.
        let mut data = [0u8; 48];
        data[40..44].copy_from_slice(&4u32.to_be_bytes());
        data[44..48].copy_from_slice(&8u32.to_be_bytes());
        self.command(BURST, &data).await.map(drop)
    }

    /// Resolve the names of the sources again.
    pub(crate) async fn refresh(&self) -> Result<()> {
        self.command(REFRESH, &[]).await.map(drop)
    }

    /// How many sources chronyd has an address for.
    pub(crate) async fn sources(&self) -> Result<usize> {
        let count = self.command(SOURCE_COUNT, &[]).await?;
        let count = u32::from_be_bytes(
            count
                .get(..4)
                .and_then(|bytes| bytes.try_into().ok())
                .context("chronyd's source count is short")?,
        );
        let mut resolved = 0;
        for index in 0..count {
            let source = self.command(SOURCE_DATA, &index.to_be_bytes()).await?;
            let family = source
                .get(16..18)
                .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]))
                .context("chronyd's source data is short")?;
            if family != FAMILY_UNRESOLVED {
                resolved += 1;
            }
        }
        Ok(resolved)
    }
}

impl Drop for Commands {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// `value` as candm.h's Float: a 7 bit exponent and a 25 bit coefficient, both signed, for
/// coefficient * 2^(exponent - 25).
fn network_float(value: f64) -> [u8; 4] {
    if value == 0.0 || !value.is_finite() {
        return [0; 4];
    }
    // The coefficient takes the range [2^23, 2^24] in magnitude.
    let exponent = (value.abs().log2().floor() as i32 + 2).clamp(-64, 63);
    let coefficient = (value * 2f64.powi(25 - exponent)).round() as i32;
    (((exponent as u32) << 25) | (coefficient as u32 & 0x01ff_ffff)).to_be_bytes()
}

/// The frequency correction the kernel applies, in ppm, as `adjtimex` reports it.
fn kernel_frequency() -> Result<f64> {
    // SAFETY: sysconf has no preconditions.
    let user_hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if user_hz <= 0 {
        bail!("sysconf(_SC_CLK_TCK) failed");
    }
    // SAFETY: timex is plain data; all-zero is valid, and zero modes only read.
    let mut timex: libc::timex = unsafe { std::mem::zeroed() };
    // SAFETY: `timex` is initialized and outlives the call.
    if unsafe { libc::adjtimex(&mut timex) } < 0 {
        return Err(std::io::Error::last_os_error()).context("reading the kernel's frequency");
    }
    let nominal_tick = 1_000_000 / user_hz;
    Ok((timex.tick - nominal_tick) as f64 * user_hz as f64 + timex.freq as f64 / 65536.0)
}

/// Make the running chronyd forget what it measured and was correcting, and take the
/// frequency a daemon started now would: the drift file's, or none. The frequency it had
/// comes from the measurements being dropped.
///
/// Fails when chronyd does not answer, or the kernel's frequency is not the one asked for
/// afterwards; the daemon is then not one to keep.
pub(crate) async fn forget_measurements(daemon: &Path, drift_file: &Path) -> Result<()> {
    let commands = Commands::connect(daemon)?;
    commands.reset_sources().await?;
    let wanted = std::fs::read_to_string(drift_file)
        .ok()
        .and_then(|text| text.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(0.0);
    // chronyd counts how fast the clock runs, the kernel how much to add to it.
    let current = -kernel_frequency()?;
    if !close(current, wanted) {
        // A delta is taken of what is left of a million, `LCL_AccumulateDeltaFrequency`.
        commands
            .add_frequency((wanted - current) / (1e6 - current) * 1e6)
            .await?;
        let now = -kernel_frequency()?;
        if !close(now, wanted) {
            bail!("the kernel's frequency is {now:.3} ppm after asking chronyd for {wanted:.3}");
        }
    }
    Ok(())
}

/// Whether two frequencies in ppm are the same for a clock: 0.1 ppm is 9 ms a day.
fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// candm.h's Float back to a number, as `UTI_FloatNetworkToHost` reads it.
    fn read_float(bytes: [u8; 4]) -> f64 {
        let x = u32::from_be_bytes(bytes);
        let exponent = (x as i32) >> 25;
        let coefficient = ((x << 7) as i32) >> 7;
        coefficient as f64 * 2f64.powi(exponent - 25)
    }

    #[test]
    fn a_frequency_survives_the_wire_format() {
        for value in [
            0.0, 1.0, -1.0, 0.5, 2.0, 83_333.0, -83_333.0, 0.013, -17.25, 1e-3, 499.99,
        ] {
            let read = read_float(network_float(value));
            assert!(
                (read - value).abs() <= value.abs() * 1e-6,
                "{value} was read as {read}"
            );
        }
        // What chrony 4.5's UTI_FloatHostToNetwork makes of 1.0: exponent 1, 2^24 halved.
        assert_eq!(network_float(1.0), 0x0480_0000u32.to_be_bytes());
    }

    /// A daemon that answers each request with what `answer` makes of the command and its
    /// data: a status and the reply's data. None leaves the request unanswered.
    fn daemon(
        answer: impl Fn(u16, &[u8]) -> Option<(u16, Vec<u8>)> + Send + 'static,
    ) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chronyd.sock");
        let socket = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        std::thread::spawn(move || {
            let mut request = [0u8; 1024];
            while let Ok((length, from)) = socket.recv_from(&mut request) {
                let request = &request[..length];
                assert_eq!(request[..4], [6, 1, 0, 0]);
                let command = u16::from_be_bytes([request[4], request[5]]);
                let Some((status, data)) = answer(command, &request[20..]) else {
                    continue;
                };
                assert!(length >= 28 + data.len(), "chronyd wants more padding");
                let mut reply = vec![0u8; 28];
                reply[..2].copy_from_slice(&[6, 2]);
                reply[4..6].copy_from_slice(&command.to_be_bytes());
                reply[8..10].copy_from_slice(&status.to_be_bytes());
                reply[16..20].copy_from_slice(&request[8..12]);
                reply.extend(data);
                socket
                    .send_to(&reply, from.as_pathname().expect("no path to answer to"))
                    .unwrap();
            }
        });
        (dir, path)
    }

    /// Sources whose names are not resolved are not counted: a daemon caught before its
    /// pool resolved has nothing to measure.
    #[tokio::test]
    async fn only_sources_with_an_address_count() {
        let (dir, path) = daemon(|command, data| match command {
            SOURCE_COUNT => Some((0, 3u32.to_be_bytes().to_vec())),
            SOURCE_DATA => {
                let mut source = vec![0u8; 48];
                source[17] = [1, 3, 2][data[3] as usize];
                Some((0, source))
            }
            _ => Some((2, Vec::new())),
        });
        let commands = Commands::connect(&path).unwrap();
        assert_eq!(commands.sources().await.unwrap(), 2);
        drop(commands);
        let left = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(left, 1, "the agent's end of the socket was left behind");
    }

    /// A refused command fails, and so does one nobody answers.
    #[tokio::test]
    async fn a_refused_or_unanswered_command_fails() {
        let (_dir, path) = daemon(|command, _| (command == RESET_SOURCES).then(|| (1, Vec::new())));
        let commands = Commands::connect(&path).unwrap();
        let refused = format!("{:#}", commands.reset_sources().await.unwrap_err());
        assert!(refused.contains("status 1"), "{refused}");
        let unanswered = format!("{:#}", commands.refresh().await.unwrap_err());
        assert!(unanswered.contains("no answer"), "{unanswered}");
        assert!(Commands::connect(&path.with_file_name("none")).is_err());
    }
}

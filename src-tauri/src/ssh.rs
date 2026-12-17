//! SSH remote metrics collection.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use russh::client::{self, AuthResult};
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::AgentClient;
use russh::keys::key::PrivateKeyWithHashAlg;
use russh::keys::{HashAlg, PublicKey, load_public_key, load_secret_key};
use russh::{AgentAuthError, Channel, ChannelMsg, Disconnect, MethodKind};

use crate::clock::Moment;
use crate::config::{SshTarget, expand_tilde};
use crate::metrics::{HostMetrics, NetSample, Usage};

mod error;
mod host_key;
mod parse;

pub(crate) use error::SshError;

use error::MetricsParseError;
use host_key::SshHandler;
use parse::{CpuSample, parse_cpu_stat, parse_disk, parse_meminfo, parse_network};

const SEPARATOR: &str = "---SEPARATOR---";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(25);

/// Upper bound on local `ssh-agent` connect / identity list / sign calls so a
/// dead agent socket or unanswered hardware touch never blocks the whole poll.
const AGENT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a new session waits before its first sample, so that the work of
/// logging in does not read as the host's load.
const LOGIN_SETTLE: Duration = Duration::from_secs(3);

/// A new session whose first sample took longer than this, the login included,
/// does without the second until the next poll: the host must not run out of
/// the poll's time on every attempt.
const SLOW_START: Duration = Duration::from_secs(10);

/// Time between the two samples a new session starts with.
const BASELINE_GAP: Duration = Duration::from_secs(2);

/// How long a channel close may take before it is abandoned.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Hard ceiling on bytes buffered from a single SSH command. The metrics
/// command emits a few KB; this cap bounds memory if a compromised or
/// misbehaving server streams unbounded output within the command
/// timeout.
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// Bracket an unbracketed IPv6 literal for OpenSSH/`russh` address forms.
#[must_use]
pub(crate) fn ssh_cli_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// Format `host:port` for russh. IPv6 literals must be bracketed.
fn ssh_connect_addr(host: &str, port: u16) -> String {
    format!("{}:{port}", ssh_cli_host(host))
}

/// Run on the remote host; the sections are split on [`SEPARATOR`].
/// Reads `/proc/stat` and `/proc/meminfo` directly so CPU and memory figures
/// are locale-independent, accurate across intervals, and portable across GNU
/// and BusyBox/Alpine hosts.
const METRICS_COMMAND: &str = "\
    head -n 1 /proc/stat; \
    echo '---SEPARATOR---'; \
    cat /proc/meminfo; \
    echo '---SEPARATOR---'; \
    df -P /; \
    echo '---SEPARATOR---'; \
    cat /proc/net/dev";

/// SSH backend that collects metrics from a single remote server, keeping
/// the session open between polls.
pub(crate) struct SshBackend {
    target: SshTarget,
    session: Option<client::Handle<SshHandler>>,
    /// The last sample on this session and when it arrived.
    prev: Option<(MetricsSample, Moment)>,
}

impl SshBackend {
    pub(crate) fn new(target: SshTarget) -> Self {
        Self {
            target,
            session: None,
            prev: None,
        }
    }

    pub(crate) fn target(&self) -> &SshTarget {
        &self.target
    }

    /// Collect metrics, connecting first if needed. Any failure drops the
    /// session so the next poll reconnects from scratch.
    ///
    /// # Errors
    ///
    /// [`SshError`] if connecting, running the command, or parsing its
    /// output fails.
    pub(crate) async fn collect(&mut self) -> Result<HostMetrics, SshError> {
        let result = self.try_collect().await;
        if result.is_err() {
            self.disconnect().await;
        }
        result
    }

    async fn try_collect(&mut self) -> Result<HostMetrics, SshError> {
        let started = Moment::now();
        if self.session.is_none() {
            self.session = Some(self.connect().await?);
        }
        // CPU and network are counters, so a figure needs two samples. On a
        // new session take the first now: the average since boot says nothing
        // about the host's load today.
        let (prev, prev_at) = if let Some(prev) = self.prev {
            prev
        } else {
            tokio::time::sleep(LOGIN_SETTLE).await;
            let first = self.sample().await?;
            if started.elapsed() > SLOW_START {
                self.prev = Some(first);
                return Ok(first_metrics(&first.0));
            }
            tokio::time::sleep(BASELINE_GAP).await;
            first
        };
        let (now, now_at) = self.sample().await?;
        self.prev = Some((now, now_at));
        Ok(host_metrics(&prev, &now, now_at.since(&prev_at)))
    }

    async fn sample(&self) -> Result<(MetricsSample, Moment), SshError> {
        let output = self.exec_command(METRICS_COMMAND).await?;
        Ok((parse_metrics_output(&output)?, Moment::now()))
    }

    /// Establish an SSH connection and authenticate with either an unencrypted
    /// private key file or `ssh-agent` (`$SSH_AUTH_SOCK`). Local key loading
    /// and agent identity checks run before the remote handshake so a missing
    /// or empty agent never spams the remote `sshd`.
    async fn connect(&self) -> Result<client::Handle<SshHandler>, SshError> {
        let target = &self.target;
        let auth_mode = load_auth_mode(target.key_path.as_deref()).await?;

        let prepared = match auth_mode {
            AuthMode::Key(key) => PreparedAuth::Key(key),
            AuthMode::Agent { preferred } => {
                let (agent, identities) = connect_agent_and_list(preferred.as_ref()).await?;
                PreparedAuth::Agent { agent, identities }
            }
        };

        let config = Arc::new(client::Config::default());
        let addr = ssh_connect_addr(&target.host, target.port);
        let handler = SshHandler::new(&target.host, target.port);
        let mut handle = client::connect(config, &addr, handler)
            .await
            .map_err(|source| SshError::Connect { addr, source })?;

        match prepared {
            PreparedAuth::Key(key) => {
                let rsa_hash = if key.algorithm().is_rsa() {
                    handle
                        .best_supported_rsa_hash()
                        .await
                        .map_err(SshError::Auth)?
                        .flatten()
                } else {
                    None
                };
                let key_with_alg = PrivateKeyWithHashAlg::new(key, rsa_hash);
                let auth_result = handle
                    .authenticate_publickey(&target.user, key_with_alg)
                    .await
                    .map_err(SshError::Auth)?;
                if !auth_result.success() {
                    return Err(SshError::AuthRejected {
                        user: target.user.clone(),
                    });
                }
            }
            PreparedAuth::Agent {
                mut agent,
                identities,
            } => {
                authenticate_with_agent(&mut handle, &target.user, &mut agent, identities).await?;
            }
        }

        Ok(handle)
    }

    /// Execute a command over SSH and return stdout. The channel is
    /// always closed afterwards so it cannot leak.
    async fn exec_command(&self, cmd: &str) -> Result<String, SshError> {
        let session = self.session.as_ref().ok_or(SshError::NotConnected)?;
        let mut channel: Channel<client::Msg> = session
            .channel_open_session()
            .await
            .map_err(SshError::OpenChannel)?;
        channel.exec(true, cmd).await.map_err(SshError::Exec)?;

        let result = read_channel_output(&mut channel).await;
        match tokio::time::timeout(CLOSE_TIMEOUT, channel.close()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::debug!("closing SSH channel failed: {e}"),
            Err(_) => tracing::debug!("closing SSH channel timed out"),
        }
        result
    }

    async fn disconnect(&mut self) {
        // A later session must not average over the time in between.
        self.prev = None;
        let Some(session) = self.session.take() else {
            return;
        };
        // Bounded like the channel close: a dead peer must not eat the time
        // the poller allows for the whole collection.
        let disconnect = session.disconnect(Disconnect::ByApplication, "closing", "");
        match tokio::time::timeout(CLOSE_TIMEOUT, disconnect).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::debug!("SSH disconnect from {} failed: {e}", self.target.host),
            Err(_) => tracing::debug!("SSH disconnect from {} timed out", self.target.host),
        }
    }
}

enum AuthMode {
    Key(Arc<russh::keys::PrivateKey>),
    Agent { preferred: Option<PublicKey> },
}

enum PreparedAuth {
    Key(Arc<russh::keys::PrivateKey>),
    Agent {
        agent: AgentClient<tokio::net::UnixStream>,
        identities: Vec<AgentIdentity>,
    },
}

/// Whether `path` looks like a passphrase-protected private key file that
/// `russh::keys::load_secret_key(..., None)` cannot decrypt directly (OpenSSH,
/// PKCS#8 `ENCRYPTED PRIVATE KEY`, legacy PEM `DEK-Info`, or encrypted `.ppk`).
fn looks_encrypted_key(path: &Path, err: &russh::keys::Error) -> bool {
    if matches!(err, russh::keys::Error::KeyIsEncrypted) {
        return true;
    }
    let Ok(contents) = std::fs::read_to_string(path) else {
        return false;
    };
    contents.contains("BEGIN ENCRYPTED PRIVATE KEY")
        || contents.contains("Proc-Type: 4,ENCRYPTED")
        || contents.contains("DEK-Info:")
        || (contents.starts_with("PuTTY-User-Key-File")
            && contents
                .lines()
                .any(|line| line.starts_with("Encryption:") && !line.ends_with("none")))
}

async fn load_auth_mode(key_path: Option<&Path>) -> Result<AuthMode, SshError> {
    let Some(path) = key_path else {
        return Ok(AuthMode::Agent { preferred: None });
    };
    let load_path = expand_tilde(path);
    tokio::task::spawn_blocking(move || match load_secret_key(&load_path, None) {
        Ok(key) => Ok(AuthMode::Key(Arc::new(key))),
        Err(source) if looks_encrypted_key(&load_path, &source) => {
            // Passphrase-protected key: fall back to ssh-agent, preferring
            // the matching `.pub` key if it sits beside the private key.
            let mut pub_os = load_path.into_os_string();
            pub_os.push(".pub");
            let preferred = load_public_key(Path::new(&pub_os)).ok();
            Ok(AuthMode::Agent { preferred })
        }
        Err(source) => Err(SshError::LoadKey {
            path: load_path,
            source,
        }),
    })
    .await
    .map_err(SshError::KeyLoadTask)?
}

/// Reorder `identities` so an identity matching `preferred`'s key material
/// (ignoring comment differences between `.pub` files and `ssh-agent`) is
/// tried first.
fn prioritize_identity(identities: &mut [AgentIdentity], preferred: Option<&PublicKey>) {
    let Some(wanted) = preferred else {
        return;
    };
    if let Some(pos) = identities
        .iter()
        .position(|id| id.public_key().key_data() == wanted.key_data())
    {
        identities.swap(0, pos);
    }
}

async fn connect_agent_and_list(
    preferred: Option<&PublicKey>,
) -> Result<(AgentClient<tokio::net::UnixStream>, Vec<AgentIdentity>), SshError> {
    let mut agent = tokio::time::timeout(AGENT_TIMEOUT, AgentClient::connect_env())
        .await
        .map_err(|_| SshError::AgentTimeout)?
        .map_err(SshError::AgentConnect)?;
    let mut identities = tokio::time::timeout(AGENT_TIMEOUT, agent.request_identities())
        .await
        .map_err(|_| SshError::AgentTimeout)?
        .map_err(SshError::AgentIdentities)?;
    if identities.is_empty() {
        return Err(SshError::NoAgentIdentities);
    }
    prioritize_identity(&mut identities, preferred);
    Ok((agent, identities))
}

async fn authenticate_with_agent(
    handle: &mut client::Handle<SshHandler>,
    user: &str,
    agent: &mut AgentClient<tokio::net::UnixStream>,
    identities: Vec<AgentIdentity>,
) -> Result<(), SshError> {
    let mut cached_rsa_hash: Option<Option<HashAlg>> = None;
    let mut last_key_err: Option<AgentAuthError> = None;

    for identity in identities {
        let is_rsa = identity.public_key().algorithm().is_rsa();
        let hash = if is_rsa {
            if let Some(h) = cached_rsa_hash {
                h
            } else {
                let h = handle
                    .best_supported_rsa_hash()
                    .await
                    .map_err(SshError::Auth)?
                    .flatten();
                cached_rsa_hash = Some(h);
                h
            }
        } else {
            None
        };

        let attempt = match identity {
            AgentIdentity::PublicKey { key, .. } => {
                tokio::time::timeout(
                    AGENT_TIMEOUT,
                    handle.authenticate_publickey_with(user, key, hash, agent),
                )
                .await
            }
            AgentIdentity::Certificate { certificate, .. } => {
                tokio::time::timeout(
                    AGENT_TIMEOUT,
                    handle.authenticate_certificate_with(user, certificate, hash, agent),
                )
                .await
            }
        };

        match attempt {
            Ok(Ok(AuthResult::Success)) => return Ok(()),
            Ok(Ok(AuthResult::Failure {
                remaining_methods, ..
            })) => {
                // Stop immediately once sshd closes publickey auth (e.g.
                // MaxAuthTries reached) instead of sending on a dead session.
                if !remaining_methods.contains(&MethodKind::PublicKey) {
                    break;
                }
            }
            Ok(Err(AgentAuthError::Key(err))) => {
                tracing::debug!("ssh-agent declined signing with an identity: {err}");
                last_key_err = Some(AgentAuthError::Key(err));
            }
            Ok(Err(err @ AgentAuthError::Send(_))) => return Err(SshError::AgentAuth(err)),
            Err(_) => return Err(SshError::AgentTimeout),
        }
    }

    if let Some(err) = last_key_err {
        return Err(SshError::AgentAuth(err));
    }
    Err(SshError::AuthRejected {
        user: user.to_string(),
    })
}

/// Parsed output of [`METRICS_COMMAND`]: CPU jiffies, memory and disk
/// percentages, plus cumulative network counters a rate is computed from.
#[derive(Debug, Clone, Copy, PartialEq)]
struct MetricsSample {
    cpu: CpuSample,
    memory_percent: f64,
    disk_percent: f64,
    rx_bytes: u64,
    tx_bytes: u64,
}

impl MetricsSample {
    fn net_at(&self, at: Duration) -> NetSample {
        NetSample {
            rx_bytes: self.rx_bytes,
            tx_bytes: self.tx_bytes,
            at,
        }
    }
}

/// What a single sample tells: the average CPU since boot, and no network rate.
fn first_metrics(sample: &MetricsSample) -> HostMetrics {
    host_metrics(sample, sample, Duration::ZERO)
}

/// The host's figures at `now`, with CPU and network measured over the
/// `elapsed` time since `prev`.
fn host_metrics(prev: &MetricsSample, now: &MetricsSample, elapsed: Duration) -> HostMetrics {
    HostMetrics {
        usage: Usage {
            cpu_percent: now
                .cpu
                .percent_since(prev.cpu)
                .unwrap_or_else(|| now.cpu.boot_percent()),
            memory_percent: now.memory_percent,
            disk_percent: now.disk_percent,
        },
        net: now.net_at(elapsed).rate_since(&prev.net_at(Duration::ZERO)),
    }
}

fn parse_metrics_output(output: &str) -> Result<MetricsSample, MetricsParseError> {
    let mut sections = output.split(SEPARATOR);
    let (Some(stat), Some(meminfo), Some(df), Some(net)) = (
        sections.next(),
        sections.next(),
        sections.next(),
        sections.next(),
    ) else {
        return Err(MetricsParseError::SectionCount {
            expected: 4,
            got: output.split(SEPARATOR).count(),
        });
    };

    let (rx_bytes, tx_bytes) = parse_network(net)?;
    Ok(MetricsSample {
        cpu: parse_cpu_stat(stat)?,
        memory_percent: parse_meminfo(meminfo)?,
        disk_percent: parse_disk(df)?,
        rx_bytes,
        tx_bytes,
    })
}

/// Read all stdout data from an SSH channel with a timeout.
///
/// Returns [`SshError::Timeout`] if the channel does not send EOF/Close
/// within [`COMMAND_TIMEOUT`], or [`SshError::OutputTooLarge`] if the
/// server streams more than [`MAX_OUTPUT_BYTES`]. The size check runs
/// before each append so the buffer never grows past the cap.
async fn read_channel_output(channel: &mut Channel<client::Msg>) -> Result<String, SshError> {
    let deadline = tokio::time::Instant::now() + COMMAND_TIMEOUT;
    let mut stdout = Vec::with_capacity(2048);

    loop {
        match tokio::time::timeout_at(deadline, channel.wait()).await {
            Ok(Some(ChannelMsg::Data { data })) => {
                if stdout.len().saturating_add(data.len()) > MAX_OUTPUT_BYTES {
                    return Err(SshError::OutputTooLarge {
                        limit: MAX_OUTPUT_BYTES,
                    });
                }
                stdout.extend_from_slice(&data);
            }
            Ok(Some(ChannelMsg::Eof | ChannelMsg::Close) | None) => break,
            Ok(Some(_)) => {}
            Err(_) => return Err(SshError::Timeout),
        }
    }

    String::from_utf8(stdout).map_err(SshError::NonUtf8)
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "panicking on failure is standard in tests"
)]
mod tests {
    use russh::keys::{Algorithm, EcdsaCurve};
    use russh::{cipher, kex};

    use super::*;

    /// russh compiles an algorithm in only when its Cargo feature is on, so
    /// a dependency bump can drop one without a build error.
    #[test]
    fn offers_post_quantum_kex_first() {
        let offered = client::Config::default().preferred;

        assert_eq!(offered.kex.first(), Some(&kex::MLKEM768X25519_SHA256));
        for classical in [kex::CURVE25519, kex::DH_G16_SHA512] {
            assert!(offered.kex.contains(&classical), "{classical:?}");
        }
        for cipher in [
            cipher::CHACHA20_POLY1305,
            cipher::AES_256_GCM,
            cipher::AES_256_CTR,
        ] {
            assert!(offered.cipher.contains(&cipher), "{cipher:?}");
        }
        for key in [
            Algorithm::Ed25519,
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP256,
            },
            Algorithm::Rsa {
                hash: Some(HashAlg::Sha512),
            },
            Algorithm::MlDsa44Ed25519,
        ] {
            assert!(offered.key.contains(&key), "{key:?}");
        }
    }

    #[test]
    fn ssh_connect_addr_ipv4_and_hostname() {
        assert_eq!(ssh_connect_addr("10.0.0.5", 22), "10.0.0.5:22");
        assert_eq!(ssh_connect_addr("box.local", 2222), "box.local:2222");
    }

    #[test]
    fn ssh_connect_addr_brackets_ipv6() {
        assert_eq!(ssh_connect_addr("2001:db8::1", 22), "[2001:db8::1]:22");
        assert_eq!(ssh_connect_addr("[::1]", 22), "[::1]:22");
    }

    #[test]
    fn parses_full_metrics_output() {
        let output = format!(
            "cpu  30 0 10 960 0 0 0 0\n{SEPARATOR}\n\
             MemTotal: 1000 kB\nMemAvailable: 750 kB\n{SEPARATOR}\n\
             Filesystem 1-blocks Used Available Capacity Mounted\n\
             /dev/sda1 100 42 58 42% /\n{SEPARATOR}\n\
             Inter-|   Receive\n face |bytes packets\n\
             eth0: 100 1 0 0 0 0 0 0 200 2 0 0 0 0 0 0\n"
        );

        let sample = parse_metrics_output(&output).expect("parse");

        assert!((sample.cpu.boot_percent() - 4.0).abs() < 1e-9);
        assert!((sample.memory_percent - 25.0).abs() < 1e-9);
        assert!((sample.disk_percent - 42.0).abs() < 1e-9);
        assert_eq!((sample.rx_bytes, sample.tx_bytes), (100, 200));
    }

    #[test]
    fn cpu_and_network_are_measured_between_two_samples() {
        let sample = |total, idle, rx_bytes| MetricsSample {
            cpu: CpuSample { total, idle },
            memory_percent: 25.0,
            disk_percent: 42.0,
            rx_bytes,
            tx_bytes: 0,
        };

        // Idle since boot, half busy over the last two seconds.
        let busy = host_metrics(
            &sample(1_000_000, 999_000, 5_000),
            &sample(1_000_200, 999_100, 9_000),
            Duration::from_secs(2),
        );
        assert!((busy.usage.cpu_percent - 50.0).abs() < 1e-9);
        assert!((busy.usage.memory_percent - 25.0).abs() < 1e-9);
        assert_eq!(busy.net.map(|n| n.rx_bytes_per_sec), Some(2_000));

        let alone = first_metrics(&sample(100, 75, 10));
        assert!((alone.usage.cpu_percent - 25.0).abs() < 1e-9, "since boot");
        assert_eq!(alone.net, None);

        // A reboot resets the counters: only the time since boot is known.
        let rebooted = host_metrics(
            &sample(1_000_000, 999_000, 5_000),
            &sample(100, 75, 10),
            Duration::from_secs(60),
        );
        assert!((rebooted.usage.cpu_percent - 25.0).abs() < 1e-9);
        assert_eq!(rebooted.net.map(|n| n.rx_bytes_per_sec), Some(0));
    }

    #[test]
    fn missing_sections_are_reported() {
        let err = parse_metrics_output("only one section").expect_err("too few sections");

        assert!(matches!(
            err,
            MetricsParseError::SectionCount {
                expected: 4,
                got: 1
            }
        ));
    }

    #[tokio::test]
    async fn empty_key_path_selects_agent_auth() {
        let mode = load_auth_mode(None).await.expect("agent mode");
        assert!(matches!(mode, AuthMode::Agent { preferred: None }));
    }

    #[test]
    fn prioritize_identity_ignores_public_key_comment() {
        const ED_A: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIDycHHcyGYpjMSjryJMZnj8VW3vMaGXrJhpx2LI77tJk";
        const ED_B: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIMPTQHEjtDcwWq5BXYA2mbO+OS77TWQ1FWTZOWrR+12u";

        let agent_a = russh::keys::parse_public_key_base64(ED_A).expect("a");
        let agent_b = russh::keys::parse_public_key_base64(ED_B).expect("b");
        let pub_file_b =
            PublicKey::from_openssh(&format!("ssh-ed25519 {ED_B} user@workstation")).expect("pub");
        assert_ne!(
            agent_b, pub_file_b,
            "PublicKey PartialEq includes comment, so naive == would fail"
        );

        let mut identities = vec![AgentIdentity::from(agent_a), AgentIdentity::from(agent_b)];
        prioritize_identity(&mut identities, Some(&pub_file_b));
        assert_eq!(identities[0].public_key().key_data(), pub_file_b.key_data());
    }

    #[tokio::test]
    async fn pkcs8_encrypted_key_falls_back_to_agent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let key = dir.path().join("id_pkcs8");
        std::fs::write(
            &key,
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n",
        )
        .expect("write");

        let mode = load_auth_mode(Some(&key)).await.expect("fallback");
        assert!(matches!(mode, AuthMode::Agent { preferred: None }));
    }
}

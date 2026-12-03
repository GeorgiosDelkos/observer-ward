//! SSH backend error types.

use std::path::PathBuf;

/// Failure categories for the SSH backend. Each variant preserves its
/// underlying cause in the source chain; the poller flattens the chain
/// only when reporting.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SshError {
    #[error("failed to load SSH key {}", path.display())]
    LoadKey {
        path: PathBuf,
        #[source]
        source: russh::keys::Error,
    },
    #[error("SSH key loading task failed")]
    KeyLoadTask(#[source] tokio::task::JoinError),
    #[error("failed to connect to ssh-agent ($SSH_AUTH_SOCK)")]
    AgentConnect(#[source] russh::keys::Error),
    #[error("ssh-agent timed out")]
    AgentTimeout,
    #[error("failed to list identities from ssh-agent")]
    AgentIdentities(#[source] russh::keys::Error),
    #[error("ssh-agent has no identities loaded (add your key with ssh-add)")]
    NoAgentIdentities,
    #[error("SSH connection to {addr} failed")]
    Connect {
        addr: String,
        #[source]
        source: russh::Error,
    },
    #[error("SSH authentication failed")]
    Auth(#[source] russh::Error),
    #[error("SSH agent authentication failed")]
    AgentAuth(#[source] russh::AgentAuthError),
    #[error("SSH authentication rejected for user {user}")]
    AuthRejected { user: String },
    #[error("SSH session is not connected")]
    NotConnected,
    #[error("failed to open SSH channel")]
    OpenChannel(#[source] russh::Error),
    #[error("failed to execute SSH command")]
    Exec(#[source] russh::Error),
    #[error("SSH command timed out")]
    Timeout,
    #[error("SSH command output exceeded {limit} bytes")]
    OutputTooLarge { limit: usize },
    #[error("SSH command output was not valid UTF-8")]
    NonUtf8(#[source] std::string::FromUtf8Error),
    #[error(transparent)]
    Parse(#[from] MetricsParseError),
}

/// Failure categories for parsing the remote metrics command output.
/// Carries the offending field and underlying numeric-parse cause as
/// typed fields rather than a formatted string.
#[derive(Debug, thiserror::Error)]
pub(crate) enum MetricsParseError {
    #[error("expected {expected} sections in metrics output, got {got}")]
    SectionCount { expected: usize, got: usize },
    #[error("no aggregate cpu line found in /proc/stat output")]
    NoCpuLine,
    #[error("/proc/stat cpu line has too few columns")]
    CpuColumns,
    #[error("failed to parse /proc/stat cpu {what} counter")]
    CpuValue {
        what: &'static str,
        #[source]
        source: std::num::ParseIntError,
    },
    #[error("/proc/stat cpu total is zero")]
    CpuTotalZero,
    #[error("no MemTotal line found in /proc/meminfo output")]
    NoMemTotal,
    #[error("no MemAvailable or MemFree line found in /proc/meminfo output")]
    NoMemAvailable,
    #[error("failed to parse /proc/meminfo {field} value")]
    MemValue {
        field: &'static str,
        #[source]
        source: std::num::ParseIntError,
    },
    #[error("memory total is zero")]
    MemTotalZero,
    #[error("df output has fewer than 2 lines")]
    DiskLines,
    #[error("no percentage column found in df output")]
    DiskNoPercent,
    #[error("failed to parse disk percentage")]
    DiskPercent(#[source] std::num::ParseFloatError),
    #[error("{what} is not a finite number")]
    NotFinite { what: &'static str },
    #[error("no non-loopback interfaces found in /proc/net/dev")]
    NoInterfaces,
    #[error("failed to parse {what} bytes for interface {iface}")]
    NetValue {
        what: &'static str,
        iface: String,
        #[source]
        source: std::num::ParseIntError,
    },
}

//! Launch kubectl/ssh in the configured macOS terminal app.
//!
//! Commands are built only from saved server config plus a pod name, and
//! every interpolated value is checked by [`validate_shell_safe`] before
//! it is single-quoted into the command line.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::config::{K8sTarget, SshTarget, TerminalApp, expand_tilde};

/// How long a temp script handed to a script-launched terminal (Warp, Ghostty,
/// `WezTerm`) is kept before deletion. Cold-starting a terminal can take a moment.
const TEMP_SCRIPT_TTL: Duration = Duration::from_mins(1);

#[derive(Debug, thiserror::Error)]
pub(crate) enum TerminalError {
    #[error("{field} is empty")]
    Empty { field: &'static str },
    #[error("{field} must not start with '-'")]
    LeadingDash { field: &'static str },
    #[error("{field} contains characters that are unsafe in a shell command")]
    UnsafeCharacters { field: &'static str },
    #[error("{field} is not valid UTF-8")]
    NonUtf8 { field: &'static str },
    #[error("'{0}' is not a valid pod name")]
    InvalidPodName(String),
    #[error("failed to {action}")]
    Io {
        action: &'static str,
        #[source]
        source: std::io::Error,
    },
}

/// Allow only characters that are inert inside single quotes in a shell
/// command and inside an `AppleScript` string, and refuse a leading `-`
/// so a value can never be read as a command-line option.
fn validate_shell_safe(value: &str, field: &'static str) -> Result<(), TerminalError> {
    if value.is_empty() {
        return Err(TerminalError::Empty { field });
    }
    if value.starts_with('-') {
        return Err(TerminalError::LeadingDash { field });
    }
    let safe = |c: char| {
        c.is_alphanumeric()
            || matches!(
                c,
                '-' | '_' | '.' | '/' | '@' | ':' | '~' | '+' | ' ' | '[' | ']'
            )
    };
    if !value.chars().all(safe) {
        return Err(TerminalError::UnsafeCharacters { field });
    }
    Ok(())
}

fn safe_path<'a>(path: &'a Path, field: &'static str) -> Result<&'a str, TerminalError> {
    let path = path.to_str().ok_or(TerminalError::NonUtf8 { field })?;
    validate_shell_safe(path, field)?;
    Ok(path)
}

/// Pod names are DNS-1123 subdomains: lowercase alphanumerics, `-` and
/// `.`, starting and ending alphanumeric, at most 253 characters.
fn validate_pod_name(pod: &str) -> Result<(), TerminalError> {
    let edge_ok = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let valid = pod.len() <= 253
        && edge_ok(pod.chars().next())
        && edge_ok(pod.chars().last())
        && pod
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.');
    if valid {
        Ok(())
    } else {
        Err(TerminalError::InvalidPodName(pod.to_string()))
    }
}

/// `ssh` invocation for a saved SSH server.
pub(crate) fn ssh_command(target: &SshTarget) -> Result<String, TerminalError> {
    let host = crate::ssh::ssh_cli_host(&target.host);
    validate_shell_safe(&host, "host")?;
    validate_shell_safe(&target.user, "user")?;

    let mut cmd = format!("ssh -p {}", target.port);
    if let Some(key_path) = &target.key_path {
        let key_path = expand_tilde(key_path);
        let key_path = safe_path(&key_path, "key_path")?;
        cmd.push_str(" -i '");
        cmd.push_str(key_path);
        cmd.push('\'');
    }
    cmd.push_str(" '");
    cmd.push_str(&target.user);
    cmd.push_str("'@'");
    cmd.push_str(&host);
    cmd.push('\'');
    Ok(cmd)
}

/// `kubectl logs` invocation for `pod` in `namespace` of a saved cluster.
/// Uses `--all-containers=true --prefix=true` so multi-container pods (with
/// sidecars) work without failing on a missing `-c`. When `previous` is true,
/// fetches the terminated container's logs with `--previous` instead of `-f`
/// (kubectl rejects `-f --previous`).
pub(crate) fn pod_logs_command(
    target: &K8sTarget,
    namespace: &str,
    pod: &str,
    previous: bool,
) -> Result<String, TerminalError> {
    validate_pod_name(pod)?;
    validate_shell_safe(namespace, "namespace")?;
    validate_shell_safe(&target.context, "context")?;

    let mode = if previous { "--previous" } else { "-f" };
    let mut cmd = format!(
        "kubectl logs {mode} --all-containers=true --prefix=true --ignore-errors=true '{pod}' -n '{namespace}' --context '{}'",
        target.context
    );
    if let Some(kubeconfig) = &target.kubeconfig {
        let kubeconfig = expand_tilde(kubeconfig);
        let kubeconfig = safe_path(&kubeconfig, "kubeconfig")?;
        cmd.push_str(" --kubeconfig '");
        cmd.push_str(kubeconfig);
        cmd.push('\'');
    }
    Ok(cmd)
}

pub(crate) fn run_in_terminal(app: TerminalApp, cmd: &str) -> Result<(), TerminalError> {
    match app {
        TerminalApp::Terminal => run_in_terminal_app(cmd),
        TerminalApp::ITerm2 => run_in_iterm2(cmd),
        TerminalApp::Warp => run_script_in_app("Warp", false, &[], cmd),
        TerminalApp::Ghostty => run_script_in_app("Ghostty", true, &["--args", "-e"], cmd),
        TerminalApp::WezTerm => run_in_wezterm(cmd),
    }
}

/// Monotonic per-process counter making each temp-script filename unique.
/// Combined with pid + millis it prevents `create_new` from spuriously
/// failing when two terminal launches land in the same millisecond.
static SCRIPT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Create a mode-0700 executable temp script that runs `cmd` in a login shell
/// (so Homebrew `kubectl` is on `PATH` even when launched from Finder/launchd)
/// and drops into an interactive login shell afterwards so non-streaming
/// commands like `kubectl logs --previous` stay readable instead of slamming
/// the terminal window shut.
fn write_temp_script(cmd: &str) -> Result<std::path::PathBuf, TerminalError> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let tmp = std::env::temp_dir().join(format!(
        "ow-cmd-{}-{}-{}.sh",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis()),
        SCRIPT_SEQ.fetch_add(1, Ordering::Relaxed)
    ));

    // Create the script exclusively (O_EXCL via create_new) so a symlink
    // pre-planted at this predictable path cannot redirect the write, and
    // with mode 0o700 so only the owner can read/execute it.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&tmp)
        .map_err(|source| TerminalError::Io {
            action: "create temp script",
            source,
        })?;
    let script = format!("#!/bin/zsh -l\n{cmd}\nexec \"${{SHELL:-/bin/zsh}}\" -l\n");
    file.write_all(script.as_bytes())
        .map_err(|source| TerminalError::Io {
            action: "write temp script",
            source,
        })?;
    drop(file);
    Ok(tmp)
}

fn schedule_script_cleanup(tmp: std::path::PathBuf) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(TEMP_SCRIPT_TTL).await;
        if let Err(e) = tokio::task::spawn_blocking(move || {
            if let Err(err) = std::fs::remove_file(&tmp) {
                tracing::debug!("failed to remove temp script {}: {err}", tmp.display());
            }
        })
        .await
        {
            tracing::debug!("temp script cleanup task failed: {e}");
        }
    });
}

fn run_script_in_app(
    app_name: &'static str,
    new_instance: bool,
    extra_args: &[&str],
    cmd: &str,
) -> Result<(), TerminalError> {
    let tmp = write_temp_script(cmd)?;
    let mut open = std::process::Command::new("open");
    if new_instance {
        // macOS `open` drops `--args` when activating an already-running app
        // unless `-n` is passed.
        open.arg("-n");
    }
    open.args(["-a", app_name]);
    if !extra_args.is_empty() {
        open.args(extra_args);
    }
    open.arg(&tmp);
    open.spawn().map_err(|source| TerminalError::Io {
        action: "open terminal app",
        source,
    })?;
    schedule_script_cleanup(tmp);
    Ok(())
}

fn run_in_wezterm(cmd: &str) -> Result<(), TerminalError> {
    let cli = Path::new("/Applications/WezTerm.app/Contents/MacOS/wezterm");
    if cli.exists() {
        let tmp = write_temp_script(cmd)?;
        std::process::Command::new(cli)
            .args(["start", "--"])
            .arg(&tmp)
            .spawn()
            .map_err(|source| TerminalError::Io {
                action: "open WezTerm",
                source,
            })?;
        schedule_script_cleanup(tmp);
        return Ok(());
    }
    run_script_in_app("WezTerm", true, &["--args", "start", "--"], cmd)
}

fn escape_applescript(cmd: &str) -> Result<String, TerminalError> {
    if cmd.contains(['\r', '\n']) {
        return Err(TerminalError::UnsafeCharacters { field: "command" });
    }
    Ok(cmd.replace('\\', "\\\\").replace('"', "\\\""))
}

fn run_in_iterm2(cmd: &str) -> Result<(), TerminalError> {
    let escaped = escape_applescript(cmd)?;
    // Use `write text` in a new default-profile session so the user's login
    // shell PATH is loaded and output stays visible after `--previous` logs.
    let script = format!(
        "tell application \"iTerm\"\n\
         activate\n\
         set newWin to (create window with default profile)\n\
         tell current session of newWin to write text \"{escaped}\"\n\
         end tell"
    );
    std::process::Command::new("osascript")
        .arg("-e")
        .arg(&script)
        .spawn()
        .map_err(|source| TerminalError::Io {
            action: "open iTerm2",
            source,
        })?;
    Ok(())
}

fn run_in_terminal_app(cmd: &str) -> Result<(), TerminalError> {
    let escaped = escape_applescript(cmd)?;
    let script = format!(
        "tell application \"Terminal\"\n\
         activate\n\
         do script \"{escaped}\"\n\
         end tell"
    );
    std::process::Command::new("osascript")
        .arg("-e")
        .arg(&script)
        .spawn()
        .map_err(|source| TerminalError::Io {
            action: "open Terminal",
            source,
        })?;
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "panicking on failure is standard in tests"
)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn ssh_target(host: &str, user: &str) -> SshTarget {
        SshTarget {
            name: "box".into(),
            display_name: None,
            host: host.to_string(),
            port: 2222,
            user: user.to_string(),
            key_path: Some(PathBuf::from("/home/me/.ssh/id_ed25519")),
        }
    }

    fn k8s_target(kubeconfig: Option<&str>) -> K8sTarget {
        K8sTarget {
            prometheus: None,
            auto_discover: None,
            name: "prod".into(),
            display_name: None,
            kubeconfig: kubeconfig.map(PathBuf::from),
            context: "prod-ctx".to_string(),
            namespaces: Vec::new(),
        }
    }

    #[test]
    fn validate_shell_safe_accepts_typical_values() {
        for value in [
            "prod-ctx",
            "user_name",
            "/home/user/.ssh/id",
            "10.0.0.5",
            "[::1]",
        ] {
            validate_shell_safe(value, "field").expect(value);
        }
    }

    #[test]
    fn validate_shell_safe_rejects_injection() {
        for value in ["foo;rm", "foo'bar", "$(id)", "a`b`", "-oProxyCommand=x", ""] {
            assert!(validate_shell_safe(value, "field").is_err(), "{value:?}");
        }
    }

    #[test]
    fn pod_names_follow_dns_1123() {
        validate_pod_name("web-7d4f9c-x2x9z").expect("typical pod");
        validate_pod_name("a.b-1").expect("dots allowed");
        for bad in ["", "-web", "web-", "Web", "web_1", "--context=evil", "a b"] {
            assert!(validate_pod_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_pod_name(&"a".repeat(254)).is_err());
    }

    #[test]
    fn ssh_command_quotes_every_value() {
        let cmd = ssh_command(&ssh_target("2001:db8::1", "deploy")).expect("command");

        assert_eq!(
            cmd,
            "ssh -p 2222 -i '/home/me/.ssh/id_ed25519' 'deploy'@'[2001:db8::1]'"
        );

        let mut agent_only = ssh_target("10.0.0.5", "deploy");
        agent_only.key_path = None;
        assert_eq!(
            ssh_command(&agent_only).expect("agent command"),
            "ssh -p 2222 'deploy'@'10.0.0.5'"
        );
    }

    #[test]
    fn ssh_command_rejects_option_injection() {
        assert!(ssh_command(&ssh_target("-oProxyCommand=x", "u")).is_err());
        assert!(ssh_command(&ssh_target("box", "-v")).is_err());
    }

    #[test]
    fn pod_logs_command_with_and_without_kubeconfig() {
        let cmd = pod_logs_command(&k8s_target(None), "s3", "web-1", false).expect("command");
        assert_eq!(
            cmd,
            "kubectl logs -f --all-containers=true --prefix=true --ignore-errors=true 'web-1' -n 's3' --context 'prod-ctx'"
        );

        let prev = pod_logs_command(&k8s_target(None), "s3", "web-1", true).expect("previous");
        assert_eq!(
            prev,
            "kubectl logs --previous --all-containers=true --prefix=true --ignore-errors=true 'web-1' -n 's3' --context 'prod-ctx'"
        );

        let target = k8s_target(Some("/etc/kube/prod"));
        let cmd = pod_logs_command(&target, "s3", "web-1", false).expect("command");
        assert!(cmd.ends_with(" --kubeconfig '/etc/kube/prod'"), "{cmd}");
    }

    #[test]
    fn pod_logs_command_rejects_flag_shaped_pod_and_namespace_names() {
        let target = k8s_target(None);
        assert!(pod_logs_command(&target, "s3", "--kubeconfig=/evil", false).is_err());
        assert!(pod_logs_command(&target, "-n;rm", "web-1", false).is_err());
    }
}

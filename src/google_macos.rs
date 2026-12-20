use super::*;
use std::io::{self, Read};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use tokio::net::UnixListener;
use tokio::process::Child;

type MacBuild = ([u8; 32], &'static str);

// Official arm64 binaries tested with both invocations and the same sandbox.
const VERIFIED_MAC_CLI: &[MacBuild] = &[(
    [
        0x1e, 0xb7, 0xaa, 0x7b, 0x5e, 0x21, 0x29, 0xb4, 0xa4, 0x99, 0x6f, 0xef, 0x0f, 0x45, 0x46,
        0x6c, 0x6e, 0x37, 0x1a, 0x37, 0x45, 0x83, 0x3c, 0x6e, 0x1a, 0x22, 0x2c, 0x81, 0x16, 0xb4,
        0xc2, 0xc5,
    ],
    "1.5.32",
)];

fn verified_version(path: &Path, allowed: &[MacBuild]) -> Result<&'static str, AgyError> {
    let mut file = fs::File::open(path).map_err(|_| AgyError::Io)?;
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|_| AgyError::Io)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    let digest = digest.finish();
    allowed
        .iter()
        .find(|(hash, _)| hash == digest.as_ref())
        .map(|(_, version)| *version)
        .ok_or(AgyError::UnverifiedCli)
}

pub fn mac_cli_version(bin: &Path) -> Result<&'static str, AgyError> {
    verified_version(bin, VERIFIED_MAC_CLI)
}

fn guarded_command(bin: &Path, cwd: &Path) -> Result<Command, AgyError> {
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    apply_isolated_env(&mut cmd);
    let parent = bin.parent().and_then(Path::to_str).ok_or(AgyError::Io)?;
    cmd.arg("-D")
        .arg(format!("CLI={}", bin.to_str().ok_or(AgyError::Io)?))
        .arg("-D")
        .arg(format!("BIN_DIR={parent}"))
        .args(["-p", include_str!("google_quota_macos.sb")])
        .arg(bin)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    Ok(cmd)
}

struct QuotaChild(Child);

impl Drop for QuotaChild {
    fn drop(&mut self) {
        if let Some(pid) = self.0.id() {
            // Each query owns its process group. This also stops an in-flight
            // callback or credential helper on cancellation, timeout or success.
            unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
        }
    }
}

async fn read_cli_output(
    mut stream: impl tokio::io::AsyncRead + Unpin,
) -> Result<Vec<u8>, AgyError> {
    const AUTH: &[u8] = b"accounts.google.com/o/oauth2/";
    let mut output = Vec::new();
    let mut chunk = [0; INITIAL_BUF_CAPACITY];
    loop {
        let n = stream.read(&mut chunk).await.map_err(|_| AgyError::Io)?;
        if n == 0 {
            return Ok(output);
        }
        if output.len() + n > MAX_OUTPUT_BYTES {
            return Err(AgyError::OutputTooLarge);
        }
        let start = output.len().saturating_sub(AUTH.len() - 1);
        output.extend_from_slice(&chunk[..n]);
        // Some builds print a consent link and wait even with stdin closed.
        if output[start..].windows(AUTH.len()).any(|w| w == AUTH) {
            return Err(AgyError::AuthRequired);
        }
    }
}

// Only the CLI sees this terminal. No window, keystrokes or transcript are created.
fn status_terminal(cmd: &mut Command) -> io::Result<OwnedFd> {
    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: 30,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        if libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        ) < 0
        {
            return Err(io::Error::last_os_error());
        }
        let master = OwnedFd::from_raw_fd(master);
        let slave = OwnedFd::from_raw_fd(slave);
        use std::os::fd::AsRawFd;
        for fd in [&master, &slave] {
            if libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        cmd.stdin(Stdio::from(slave));
        // setsid and ioctl operate only on the child and its private stdin.
        cmd.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
        Ok(master)
    }
}

async fn identified_status(bin: &Path, cwd: &Path, version: &str) -> Result<ParsedUsage, AgyError> {
    // A short, owner-only directory fits Darwin's sockaddr_un.
    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/private/tmp")
        .map_err(|_| AgyError::Io)?;
    let socket = dir.path().join("state");
    let listener = UnixListener::bind(&socket).map_err(|_| AgyError::Io)?;
    let settings = serde_json::json!({"statusLine": {
        "enabled": true, "type": "command",
        "command": format!("/usr/bin/nc -U {}", shell_quote(socket.to_str().ok_or(AgyError::Io)?))
    }});
    let mut cmd = guarded_command(bin, cwd)?;
    cmd.env("TERM", "xterm-256color")
        .arg("--settings")
        .arg(settings.to_string());
    let _terminal = status_terminal(&mut cmd).map_err(|_| AgyError::Io)?;
    let mut child = QuotaChild(cmd.spawn().map_err(|_| AgyError::Io)?);
    loop {
        let (event, _) = tokio::select! {
            _ = child.0.wait() => return Err(AgyError::IdentityMissing),
            incoming = listener.accept() => incoming.map_err(|_| AgyError::Io)?,
        };
        if let Some(report) = parse_probe_event(&read_bounded(event).await?, version) {
            if report.cached {
                return Err(AgyError::CachedReport);
            }
            return Ok(report);
        }
    }
}

async fn usage_report(bin: &Path, cwd: &Path) -> Result<String, AgyError> {
    let mut cmd = guarded_command(bin, cwd)?;
    // The dedicated quota command exits with a sign-in error on an empty
    // session. The conversational --print route can start an OAuth flow.
    cmd.args(["usage", "--json"])
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = QuotaChild(cmd.spawn().map_err(|_| AgyError::Io)?);
    let stdout = child.0.stdout.take().ok_or(AgyError::Io)?;
    let stderr = child.0.stderr.take().ok_or(AgyError::Io)?;
    let (out, err) = tokio::try_join!(read_cli_output(stdout), read_cli_output(stderr))?;
    let raw = String::from_utf8(out).map_err(|_| AgyError::ParseFailed)?;
    if !child.0.wait().await.map_err(|_| AgyError::Io)?.success() {
        return Err(
            classify_failure_text(&format!("{raw}\n{}", String::from_utf8_lossy(&err)))
                .unwrap_or(AgyError::ParseFailed),
        );
    }
    Ok(raw)
}

pub(super) async fn read_mac_usage(
    bin: &Path,
    app_dir: &Path,
    allowed: &[MacBuild],
    limit: Duration,
) -> Result<ParsedUsage, AgyError> {
    let bin = is_executable_file(bin).ok_or(AgyError::NotInstalled)?;
    // Seatbelt matches the kernel's canonical path (/private/var, not /var).
    let cwd = ensure_workdir(app_dir)?
        .canonicalize()
        .map_err(|_| AgyError::Io)?;
    let staging = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&cwd)
        .map_err(|_| AgyError::Io)?;
    let allowed = allowed.to_vec();
    // Pin the verified bytes across both invocations even if agy updates mid-read.
    let (staging, version) = tokio::task::spawn_blocking(move || {
        let copy = staging.path().join("agy");
        fs::copy(bin, &copy).map_err(|_| AgyError::Io)?;
        let version = verified_version(&copy, &allowed)?;
        Ok::<_, AgyError>((staging, version))
    })
    .await
    .map_err(|_| AgyError::Io)??;
    let executable = staging.path().join("agy");
    let raw = timeout(limit, usage_report(&executable, &cwd))
        .await
        .map_err(|_| AgyError::Timeout)??;
    match parse_usage_json(raw.trim(), version) {
        Ok(report) if report.version != version => Err(AgyError::ParseFailed),
        Ok(report) if report.cached => Err(AgyError::CachedReport),
        Err(AgyError::IdentityMissing) => {
            let mut report = timeout(limit, identified_status(&executable, &cwd, version))
                .await
                .map_err(|_| AgyError::Timeout)??;
            report.confirmed_windows = confirmed_gemini_windows(&raw, &report);
            Ok(report)
        }
        result => result,
    }
}

pub async fn read_usage(bin: &Path, app_dir: &Path) -> Result<ParsedUsage, AgyError> {
    read_mac_usage(bin, app_dir, VERIFIED_MAC_CLI, USAGE_TIMEOUT).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mac_quota_sandbox_denies_system_url_opener() {
        // Help alone never opens a URL, even if the sandbox regresses.
        let mut command = guarded_command(Path::new("/bin/sh"), Path::new("/")).unwrap();
        let output = command
            .args(["-c", "exec /usr/bin/open -h"])
            .env("LC_ALL", "C")
            .stderr(Stdio::piped())
            .output()
            .await
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("Operation not permitted"));
    }
}

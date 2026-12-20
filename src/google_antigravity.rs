use crate::provider;
use rust_decimal::{prelude::ToPrimitive, Decimal};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

#[cfg(target_os = "macos")]
#[path = "google_macos.rs"]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::{mac_cli_version, read_usage};

#[cfg(windows)]
#[path = "google_windows.rs"]
mod windows;

#[cfg(windows)]
pub const OFFICIAL_INSTALL_URL: &str = "https://antigravity.google/cli/install.ps1";
#[cfg(not(windows))]
pub const OFFICIAL_INSTALL_URL: &str = "https://antigravity.google/cli/install.sh";
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const INITIAL_BUF_CAPACITY: usize = 4096;
#[cfg(all(not(windows), any(not(target_os = "macos"), test)))]
const INSTALL_TAIL_BYTES: usize = 16 * 1024;
#[cfg(all(not(windows), any(not(target_os = "macos"), test)))]
const MIN_INSTALL_SCRIPT_BYTES: u64 = 128;
#[cfg(all(not(windows), any(not(target_os = "macos"), test)))]
const MAX_INSTALL_SCRIPT_BYTES: u64 = 512 * 1024;
#[cfg(any(not(target_os = "macos"), test))]
const VERSION_TIMEOUT: Duration = Duration::from_secs(4);
const USAGE_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(all(not(windows), any(not(target_os = "macos"), test)))]
const CURL_TIMEOUT: Duration = Duration::from_secs(65);
#[cfg(any(not(target_os = "macos"), test))]
const INSTALL_TIMEOUT: Duration = Duration::from_secs(120);

#[cfg(windows)]
pub(crate) use windows::{forward_probe_event, powershell_command, PROBE_EVENT_ARG};
#[cfg(windows)]
pub use windows::{launch_terminal_login, launch_terminal_switch, open_desktop};
#[cfg(not(any(windows, target_os = "macos")))]
pub struct TerminalSession;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgyError {
    NotInstalled,
    #[cfg(any(not(target_os = "macos"), test))]
    InstallNetworkFailed,
    #[cfg(all(not(windows), any(not(target_os = "macos"), test)))]
    NeedsTerminalEscalation,
    AuthRequired,
    IdentityMissing,
    #[cfg(target_os = "macos")]
    UnverifiedCli,
    #[cfg(target_os = "macos")]
    Offline,
    CachedReport,
    ParseFailed,
    Timeout,
    OutputTooLarge,
    RateLimited,
    #[cfg(not(target_os = "macos"))]
    LaunchFailed,
    Io,
}

impl AgyError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotInstalled => "not_installed",
            #[cfg(any(not(target_os = "macos"), test))]
            Self::InstallNetworkFailed => "install_network_failed",
            #[cfg(all(not(windows), any(not(target_os = "macos"), test)))]
            Self::NeedsTerminalEscalation => "needs_terminal_escalation",
            Self::AuthRequired => "auth_required",
            Self::IdentityMissing => "identity_missing",
            #[cfg(target_os = "macos")]
            Self::UnverifiedCli => "unverified_cli",
            #[cfg(target_os = "macos")]
            Self::Offline => "offline",
            Self::CachedReport => "cached_report",
            Self::ParseFailed => "parse_failed",
            Self::Timeout => "timeout",
            Self::OutputTooLarge => "output_too_large",
            Self::RateLimited => "rate_limited",
            #[cfg(not(target_os = "macos"))]
            Self::LaunchFailed => "launch_failed",
            Self::Io => "io_error",
        }
    }

    pub fn message(&self) -> &'static str {
        match self {
            Self::NotInstalled => "공식 Antigravity CLI가 설치되어 있지 않습니다.",
            #[cfg(any(not(target_os = "macos"), test))]
            Self::InstallNetworkFailed => {
                "공식 Antigravity CLI 설치 파일을 받지 못했습니다. 인터넷 연결을 확인한 뒤 다시 시도해 주세요."
            }
            #[cfg(all(not(windows), any(not(target_os = "macos"), test)))]
            Self::NeedsTerminalEscalation => {
                "추가 권한 확인이 필요해 터미널에서 공식 설치와 로그인을 이어서 진행합니다."
            }
            Self::AuthRequired => "Google 계정으로 로그인해 주세요.",
            #[cfg(target_os = "macos")]
            Self::UnverifiedCli => "이 CLI에서는 자동 조회 보류 · 브라우저 없이 조회할 수 있는지 확인되지 않았습니다.",
            #[cfg(target_os = "macos")]
            Self::Offline => "조회 지연 · 네트워크 연결을 확인해 주세요.",
            Self::CachedReport => "공식 CLI가 캐시된 사용량만 반환해 최신 잔량을 확인할 수 없습니다.",
            Self::IdentityMissing => {
                "잔량은 수신했지만 어느 Google 계정의 값인지 확인하지 못했습니다. 계정 확인을 다시 시도해 주세요."
            }
            Self::ParseFailed => {
                "Antigravity 사용량 응답 형식을 확인할 수 없습니다. 공식 화면에서 확인해 주세요."
            }
            Self::Timeout => "Antigravity CLI 응답 시간 초과",
            Self::OutputTooLarge => "Antigravity CLI 응답 크기 초과",
            Self::RateLimited => "요청 한도 제한 · 잠시 후 자동으로 다시 확인합니다.",
            #[cfg(not(target_os = "macos"))]
            Self::LaunchFailed => {
                "터미널 자동 실행에 실패했습니다. 아래 공식 명령을 터미널에서 실행해 주세요."
            }
            Self::Io => "Antigravity CLI 실행 중 오류가 발생했습니다.",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedUsage {
    pub from_statusline: bool,
    pub confirmed_windows: BTreeSet<String>,
    pub version: String,
    pub email: String,
    pub buckets: BTreeMap<String, (Option<f64>, Option<i64>)>,
    pub cached: bool,
}

#[cfg(all(not(windows), any(not(target_os = "macos"), test)))]
struct TempFileGuard(PathBuf);
#[cfg(all(not(windows), any(not(target_os = "macos"), test)))]
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn candidate_paths() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let mut out = Vec::new();
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            out.push(PathBuf::from(local).join("agy").join("bin").join("agy.exe"));
        }
        out
    }
    #[cfg(not(windows))]
    {
        let mut out = vec![
            PathBuf::from("/opt/homebrew/bin/agy"),
            PathBuf::from("/usr/local/bin/agy"),
        ];
        if let Some(home) = std::env::var_os("HOME") {
            out.insert(0, PathBuf::from(home).join(".local/bin/agy"));
        }
        out
    }
}

fn normalized_path() -> OsString {
    #[cfg(windows)]
    {
        std::env::var_os("PATH").unwrap_or_default()
    }
    #[cfg(not(windows))]
    {
        let mut parts = Vec::new();
        if let Some(home) = std::env::var_os("HOME") {
            parts.push(PathBuf::from(home).join(".local/bin"));
        }
        for fixed in [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
            "/usr/sbin",
            "/sbin",
        ] {
            parts.push(PathBuf::from(fixed));
        }
        if let Some(existing) = std::env::var_os("PATH") {
            for p in std::env::split_paths(&existing) {
                if !parts.contains(&p) {
                    parts.push(p);
                }
            }
        }
        std::env::join_paths(parts).unwrap_or_else(|_| OsString::from("/usr/bin:/bin"))
    }
}

fn apply_isolated_env(cmd: &mut Command) {
    cmd.env_clear();
    cmd.env("PATH", normalized_path());
    for key in [
        "HOME",
        "TMPDIR",
        "TMP",
        "TEMP",
        "USER",
        "LANG",
        "HTTPS_PROXY",
        "NO_PROXY",
        "SSL_CERT_FILE",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "SystemRoot",
        "COMSPEC",
        "PATHEXT",
    ] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
}

fn is_executable_file(path: &Path) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok()?;
    let meta = fs::metadata(&canonical).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    Some(canonical)
}

pub fn executable() -> Result<PathBuf, AgyError> {
    candidate_paths()
        .into_iter()
        .find_map(|p| is_executable_file(&p))
        .ok_or(AgyError::NotInstalled)
}

pub fn ensure_workdir(app_dir: &Path) -> Result<PathBuf, AgyError> {
    let path = app_dir.join("antigravity-workdir");
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&path).map_err(|_| AgyError::Io)?;
    Ok(path)
}

pub fn shell_quote(s: &str) -> String {
    #[cfg(windows)]
    return format!("'{}'", s.replace('\'', "''"));
    #[cfg(not(windows))]
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn manual_login_command(bin: &Path) -> Option<String> {
    Some(format!(
        "{}{} acp --login",
        if cfg!(windows) { "& " } else { "" },
        shell_quote(bin.to_str()?)
    ))
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn manual_bootstrap_command() -> String {
    format!(
        "/usr/bin/curl -fsSL --proto '=https' --tlsv1.2 {OFFICIAL_INSTALL_URL} | /bin/bash && \"$HOME/.local/bin/agy\" acp --login"
    )
}

pub fn cleanup_temp_artifacts(app_dir: &Path) {
    let workdir = app_dir.join("antigravity-workdir");
    for name in [
        "login.command",
        "switch.command",
        "bootstrap.command",
        "install.sh",
    ] {
        let _ = fs::remove_file(workdir.join(name));
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
async fn write_and_open_terminal_script(
    app_dir: &Path,
    filename: &str,
    script: &str,
) -> Result<(), AgyError> {
    let workdir = ensure_workdir(app_dir)?;
    let launcher = workdir.join(filename);
    {
        let mut tmp = tempfile::NamedTempFile::new_in(&workdir).map_err(|_| AgyError::Io)?;
        use std::io::Write;
        tmp.write_all(script.as_bytes())
            .and_then(|_| tmp.as_file().sync_all())
            .map_err(|_| AgyError::Io)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))
                .map_err(|_| AgyError::Io)?;
        }
        tmp.persist(&launcher).map_err(|_| AgyError::Io)?;
    }
    Err(AgyError::LaunchFailed)
}

#[cfg(not(any(windows, target_os = "macos")))]
pub async fn launch_terminal_login(
    bin: &Path,
    app_dir: &Path,
) -> Result<TerminalSession, AgyError> {
    let canonical = is_executable_file(bin).ok_or(AgyError::NotInstalled)?;
    let quoted = shell_quote(canonical.to_str().ok_or(AgyError::Io)?);
    let manual = format!("{quoted} acp --login");
    let script = format!(
        "#!/bin/sh\nexport PATH=\"$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin\"\nprintf '%s\\n' \"Codex Reset: 공식 Antigravity Google 로그인을 시작합니다...\"\n{manual}\nstatus=$?\nprintf '\\n%s\\n' \"처리가 끝났습니다. Codex Reset 창으로 돌아가거나 이 터미널 창을 닫아도 됩니다.\"\nexit $status\n"
    );
    write_and_open_terminal_script(app_dir, "login.command", &script).await?;
    Ok(TerminalSession)
}

#[cfg(not(any(windows, target_os = "macos")))]
pub async fn launch_terminal_switch(
    bin: &Path,
    app_dir: &Path,
) -> Result<TerminalSession, AgyError> {
    let canonical = is_executable_file(bin).ok_or(AgyError::NotInstalled)?;
    let quoted = shell_quote(canonical.to_str().ok_or(AgyError::Io)?);
    let script = format!(
        "#!/bin/sh\nexport PATH=\"$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin\"\nprintf '%s\\n' \"Codex Reset: Google 계정 전환을 시작합니다.\"\nprintf '%s\\n\\n' \"안내: 기존 계정이 그대로 유지되면 열린 화면에서 /logout 입력 후 Enter를 누르고 새 계정으로 로그인하세요.\"\n{quoted}\nstatus=$?\nprintf '\\n%s\\n' \"계정 전환 작업이 끝났습니다. Codex Reset 창으로 돌아가거나 이 터미널 창을 닫아도 됩니다.\"\nexit $status\n"
    );
    write_and_open_terminal_script(app_dir, "switch.command", &script).await?;
    Ok(TerminalSession)
}

#[cfg(not(any(windows, target_os = "macos")))]
pub async fn launch_terminal_bootstrap(app_dir: &Path) -> Result<TerminalSession, AgyError> {
    let script = format!(
        "#!/bin/sh\nset -e\nexport PATH=\"$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin\"\nTMP_SCRIPT=\"$(/usr/bin/mktemp \"${{TMPDIR:-/tmp}}/agy-install.XXXXXX\")\"\ntrap 'rm -f \"$TMP_SCRIPT\"' EXIT INT TERM\nprintf '%s\\n' \"Codex Reset: 공식 Antigravity CLI 설치를 진행합니다 (권한 확인이 필요할 수 있습니다)...\"\n/usr/bin/curl -fsSL --proto '=https' --tlsv1.2 --max-time 60 -o \"$TMP_SCRIPT\" {OFFICIAL_INSTALL_URL}\n/usr/bin/head -c 2 \"$TMP_SCRIPT\" | /usr/bin/grep -q '^#!'\n/bin/bash \"$TMP_SCRIPT\"\nrm -f \"$TMP_SCRIPT\"\nAGY_BIN=\"$HOME/.local/bin/agy\"\nif [ ! -x \"$AGY_BIN\" ] && [ -x \"/opt/homebrew/bin/agy\" ]; then AGY_BIN=\"/opt/homebrew/bin/agy\"; fi\nif [ ! -x \"$AGY_BIN\" ] && [ -x \"/usr/local/bin/agy\" ]; then AGY_BIN=\"/usr/local/bin/agy\"; fi\nprintf '\\n%s\\n' \"설치가 완료되었습니다. 이어서 Google 로그인을 확인합니다...\"\n\"$AGY_BIN\" acp --login\nprintf '\\n%s\\n' \"설치와 로그인이 완료되었습니다. 이 터미널 창을 닫아도 됩니다.\"\n"
    );
    write_and_open_terminal_script(app_dir, "bootstrap.command", &script).await?;
    Ok(TerminalSession)
}

#[cfg(all(not(windows), any(not(target_os = "macos"), test)))]
async fn drain_tail<R: tokio::io::AsyncRead + Unpin>(mut reader: R) -> Result<Vec<u8>, AgyError> {
    let mut tail = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    loop {
        let n = reader.read(&mut chunk).await.map_err(|_| AgyError::Io)?;
        if n == 0 {
            break;
        }
        if n >= INSTALL_TAIL_BYTES {
            tail.clear();
            tail.extend_from_slice(&chunk[n - INSTALL_TAIL_BYTES..n]);
        } else {
            let overflow = (tail.len() + n).saturating_sub(INSTALL_TAIL_BYTES);
            if overflow > 0 {
                tail.drain(..overflow);
            }
            tail.extend_from_slice(&chunk[..n]);
        }
    }
    Ok(tail)
}

#[cfg(all(not(windows), any(not(target_os = "macos"), test)))]
async fn install_with_tools(
    app_dir: &Path,
    curl_bin: &Path,
    bash_bin: &Path,
    source_url: &str,
) -> Result<PathBuf, AgyError> {
    let workdir = ensure_workdir(app_dir)?;
    let script_path = workdir.join("install.sh");
    let _guard = TempFileGuard(script_path.clone());

    let mut dl = Command::new(curl_bin);
    apply_isolated_env(&mut dl);
    dl.arg("-fsSL")
        .arg("--proto")
        .arg("=https")
        .arg("--tlsv1.2")
        .arg("--max-time")
        .arg("60")
        .arg("-o")
        .arg(&script_path)
        .arg(source_url)
        .current_dir(&workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut dl_child = dl.spawn().map_err(|_| AgyError::InstallNetworkFailed)?;
    let dl_out = dl_child
        .stdout
        .take()
        .ok_or(AgyError::InstallNetworkFailed)?;
    let dl_err = dl_child
        .stderr
        .take()
        .ok_or(AgyError::InstallNetworkFailed)?;
    let dl_status = timeout(CURL_TIMEOUT, async move {
        let _ = tokio::try_join!(drain_tail(dl_out), drain_tail(dl_err))?;
        dl_child
            .wait()
            .await
            .map_err(|_| AgyError::InstallNetworkFailed)
    })
    .await
    .map_err(|_| AgyError::InstallNetworkFailed)??;
    if !dl_status.success() {
        return Err(AgyError::InstallNetworkFailed);
    }

    let meta = fs::metadata(&script_path).map_err(|_| AgyError::InstallNetworkFailed)?;
    if !(MIN_INSTALL_SCRIPT_BYTES..=MAX_INSTALL_SCRIPT_BYTES).contains(&meta.len()) {
        return Err(AgyError::InstallNetworkFailed);
    }
    let mut header = [0u8; 2];
    {
        use std::io::Read;
        let mut f = fs::File::open(&script_path).map_err(|_| AgyError::InstallNetworkFailed)?;
        f.read_exact(&mut header)
            .map_err(|_| AgyError::InstallNetworkFailed)?;
    }
    if &header != b"#!" {
        return Err(AgyError::InstallNetworkFailed);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o700))
            .map_err(|_| AgyError::Io)?;
    }

    let mut sh = Command::new(bash_bin);
    apply_isolated_env(&mut sh);
    sh.env("CI", "1")
        .env("NONINTERACTIVE", "1")
        .arg(&script_path)
        .current_dir(&workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut sh_child = sh.spawn().map_err(|_| AgyError::NeedsTerminalEscalation)?;
    let sh_out = sh_child
        .stdout
        .take()
        .ok_or(AgyError::NeedsTerminalEscalation)?;
    let sh_err = sh_child
        .stderr
        .take()
        .ok_or(AgyError::NeedsTerminalEscalation)?;
    let sh_status = timeout(INSTALL_TIMEOUT, async move {
        let _ = tokio::try_join!(drain_tail(sh_out), drain_tail(sh_err))?;
        sh_child
            .wait()
            .await
            .map_err(|_| AgyError::NeedsTerminalEscalation)
    })
    .await
    .map_err(|_| AgyError::NeedsTerminalEscalation)??;

    drop(_guard);
    if !sh_status.success() {
        return Err(AgyError::NeedsTerminalEscalation);
    }
    let bin = executable().map_err(|_| AgyError::NeedsTerminalEscalation)?;
    cli_version(&bin, app_dir)
        .await
        .map_err(|_| AgyError::NeedsTerminalEscalation)?;
    Ok(bin)
}

#[cfg(not(target_os = "macos"))]
pub async fn install_official_cli(app_dir: &Path) -> Result<PathBuf, AgyError> {
    #[cfg(windows)]
    return windows::install(app_dir).await;
    #[cfg(not(windows))]
    install_with_tools(
        app_dir,
        Path::new("/usr/bin/curl"),
        Path::new("/bin/bash"),
        OFFICIAL_INSTALL_URL,
    )
    .await
}

async fn read_bounded<R: tokio::io::AsyncRead + Unpin>(reader: R) -> Result<Vec<u8>, AgyError> {
    let mut buf = Vec::with_capacity(INITIAL_BUF_CAPACITY);
    let limit = (MAX_OUTPUT_BYTES + 1) as u64;
    reader
        .take(limit)
        .read_to_end(&mut buf)
        .await
        .map_err(|_| AgyError::Io)?;
    if buf.len() > MAX_OUTPUT_BYTES {
        return Err(AgyError::OutputTooLarge);
    }
    Ok(buf)
}

#[cfg(any(not(target_os = "macos"), test))]
async fn run_isolated(
    bin: &Path,
    args: &[&str],
    workdir: &Path,
    limit: Duration,
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>), AgyError> {
    let mut cmd = Command::new(bin);
    apply_isolated_env(&mut cmd);
    cmd.args(args)
        .current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    let (_job, mut child) = windows::spawn(&mut cmd, false).map_err(|_| AgyError::Io)?;
    #[cfg(not(windows))]
    let mut child = cmd.spawn().map_err(|_| AgyError::Io)?;
    let stdout = child.stdout.take().ok_or(AgyError::Io)?;
    let stderr = child.stderr.take().ok_or(AgyError::Io)?;
    timeout(limit, async move {
        let (out, err) = tokio::try_join!(read_bounded(stdout), read_bounded(stderr))?;
        let status = child.wait().await.map_err(|_| AgyError::Io)?;
        Ok((status, out, err))
    })
    .await
    .map_err(|_| AgyError::Timeout)?
}

#[cfg(any(not(target_os = "macos"), test))]
pub fn extract_version(raw: &str) -> Option<String> {
    let clean = strip_ansi(raw);
    for token in clean.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ',' | ';')) {
        let trimmed = token.trim_start_matches('v').trim_start_matches('V');
        if trimmed.contains('.') && provider::valid_version(trimmed) {
            return Some(trimmed.to_owned());
        }
    }
    None
}

#[cfg(any(not(target_os = "macos"), test))]
pub async fn cli_version(bin: &Path, app_dir: &Path) -> Result<String, AgyError> {
    let workdir = ensure_workdir(app_dir)?;
    let (status, out, err) = run_isolated(bin, &["--version"], &workdir, VERSION_TIMEOUT).await?;
    if !status.success() {
        return Err(AgyError::Io);
    }
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
    extract_version(&combined).ok_or(AgyError::ParseFailed)
}

pub fn mask_email(email: &str) -> String {
    let trimmed = email.trim();
    let Some((local, domain)) = trimmed.split_once('@') else {
        return "***".into();
    };
    let l = local.chars().next().unwrap_or('*');
    let d_out = match domain.rsplit_once('.') {
        Some((host, tld)) if !host.is_empty() && !tld.is_empty() => {
            let h = host.chars().next().unwrap_or('*');
            format!("{h}***.{tld}")
        }
        _ => {
            let h = domain.chars().next().unwrap_or('*');
            format!("{h}***")
        }
    };
    format!("{l}***@{d_out}")
}

fn valid_email_token(s: &str) -> Option<String> {
    let candidate = s
        .trim()
        .trim_matches(['<', '>', '(', ')', '[', ']', '"', '\'', ',', ';']);
    let (local, domain) = candidate.split_once('@')?;
    if local.is_empty()
        || domain.len() < 3
        || !domain.contains('.')
        || candidate.len() > 320
        || candidate
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Some(candidate.to_lowercase())
}

pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.peek() == Some(&'[') {
                let _ = chars.next();
                while let Some(&c) = chars.peek() {
                    let _ = chars.next();
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn classify_failure_text(text: &str) -> Option<AgyError> {
    let lower = strip_ansi(text).to_ascii_lowercase();
    for marker in [
        "not authenticated",
        "authentication required",
        "login required",
        "not logged in",
        "please sign in",
        "please log in",
        "unauthenticated",
        "acp --login",
        "expired token",
        "re-authenticate",
        "sign in with google",
    ] {
        if lower.contains(marker) {
            return Some(AgyError::AuthRequired);
        }
    }
    for marker in [
        "429",
        "rate limit",
        "resource_exhausted",
        "too many requests",
        "quota check rate",
    ] {
        if lower.contains(marker) {
            return Some(AgyError::RateLimited);
        }
    }
    #[cfg(target_os = "macos")]
    if ["network is unreachable", "could not resolve host", "enotfound", "econnrefused"]
        .iter()
        .any(|marker| lower.contains(marker))
    {
        return Some(AgyError::Offline);
    }
    None
}

#[cfg(any(not(target_os = "macos"), test))]
fn is_unsupported_format_flag(stderr: &str, stdout: &str) -> bool {
    let lower = format!("{stderr}\n{stdout}").to_ascii_lowercase();
    (lower.contains("output-format")
        || lower.contains("unknown flag")
        || lower.contains("unknown option")
        || lower.contains("unexpected argument"))
        && classify_failure_text(&lower).is_none()
}

fn has_cache_marker(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["last-known", "last known", "offline cache", "cached quota"]
        .iter()
        .any(|m| lower.contains(m))
}

fn parse_decimal_in(value: &Value, max: Decimal) -> Option<Decimal> {
    let raw = match value {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.trim().trim_end_matches('%').to_owned(),
        _ => return None,
    };
    let n = raw.parse::<Decimal>().ok()?;
    (Decimal::ZERO..=max).contains(&n).then_some(n)
}

pub(crate) fn parse_reset_value(v: &Value) -> Option<i64> {
    if let Some(s) = v.as_str() {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s.trim()) {
            return (dt.timestamp() > 0).then_some(dt.timestamp());
        }
    }
    if let Some(secs) = v.as_i64().filter(|&t| t > 1_000_000_000) {
        return Some(secs);
    }
    None
}

fn slugify_segment(s: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in s.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_owned()
}

fn canonical_group_prefix(group: &str) -> String {
    let lower = group.to_ascii_lowercase();
    if lower.contains("claude")
        || lower.contains("gpt")
        || lower.contains("third")
        || lower.contains("3p")
        || lower.contains("partner")
    {
        "3p".into()
    } else if lower.contains("gemini") {
        "gemini".into()
    } else {
        let slug = slugify_segment(group);
        if slug.is_empty() {
            "quota".into()
        } else {
            slug
        }
    }
}

fn canonical_window_suffix(label: &str) -> String {
    let lower = label.to_ascii_lowercase();
    if lower.contains("5-hour")
        || lower.contains("5 hour")
        || lower.contains("5h")
        || lower.contains("five_hour")
        || lower.contains("five-hour")
    {
        "5h".into()
    } else if lower.contains("week")
        || lower.contains("7-day")
        || lower.contains("7 day")
        || lower.contains("7d")
    {
        "weekly".into()
    } else if lower.contains("day") || lower.contains("daily") || lower.contains("24h") {
        "daily".into()
    } else {
        slugify_segment(label)
    }
}

fn parse_bucket_object(obj: &Value) -> (Option<f64>, Option<i64>) {
    let disabled = obj.get("disabled") == Some(&Value::Bool(true));
    let percent = if disabled {
        None
    } else if let Some(frac) = obj
        .get("remaining_fraction")
        .or_else(|| obj.get("remainingFraction"))
        .and_then(|v| parse_decimal_in(v, Decimal::ONE))
    {
        (frac * Decimal::ONE_HUNDRED).to_f64()
    } else if let Some(pct) = obj
        .get("remaining_percent")
        .or_else(|| obj.get("remaining_percentage"))
        .or_else(|| obj.get("remainingPercent"))
        .and_then(|v| parse_decimal_in(v, Decimal::ONE_HUNDRED))
    {
        pct.to_f64()
    } else {
        None
    };
    let reset = obj
        .get("reset_time")
        .or_else(|| obj.get("resetTime"))
        .or_else(|| obj.get("resets_at"))
        .or_else(|| obj.get("resetsAt"))
        .and_then(parse_reset_value);
    (percent, reset)
}

fn find_json_email(v: &Value) -> Option<String> {
    for ptr in [
        "/email",
        "/account/email",
        "/user/email",
        "/data/email",
        "/data/account/email",
        "/command/data/email",
        "/command/data/account/email",
    ] {
        if let Some(email) = v
            .pointer(ptr)
            .and_then(Value::as_str)
            .and_then(valid_email_token)
        {
            return Some(email);
        }
    }
    None
}

pub fn parse_usage_json(raw: &str, fallback_version: &str) -> Result<ParsedUsage, AgyError> {
    let v: Value = serde_json::from_str(raw.trim()).map_err(|_| AgyError::ParseFailed)?;
    if v.get("status").and_then(Value::as_str) == Some("error")
        || v.get("error").is_some_and(|e| !e.is_null())
    {
        let err_text = v
            .get("error")
            .map(Value::to_string)
            .unwrap_or_else(|| raw.to_owned());
        return Err(classify_failure_text(&err_text).unwrap_or(AgyError::ParseFailed));
    }

    let version = v
        .get("version")
        .or_else(|| v.pointer("/data/version"))
        .or_else(|| v.pointer("/command/data/version"))
        .and_then(Value::as_str)
        .filter(|s| provider::valid_version(s))
        .unwrap_or(fallback_version)
        .to_owned();

    let json_cached = cache_flag(&v) || has_cache_marker(raw);

    let mut buckets = BTreeMap::new();
    for quota_ptr in ["/quota", "/data/quota", "/command/data/quota"] {
        if let Some(map) = v.pointer(quota_ptr).and_then(Value::as_object) {
            for (name, item) in map
                .iter()
                .filter(|(k, _)| provider::valid_bucket_id(k))
                .take(128)
            {
                buckets.insert(name.clone(), parse_bucket_object(item));
            }
        }
    }

    if buckets.is_empty() {
        for groups_ptr in ["/groups", "/data/groups", "/command/data/groups"] {
            if let Some(groups) = v.pointer(groups_ptr).and_then(Value::as_array) {
                for group in groups.iter().take(32) {
                    let group_label = group
                        .get("id")
                        .or_else(|| group.get("name"))
                        .or_else(|| group.get("group"))
                        .and_then(Value::as_str)
                        .unwrap_or("quota");
                    let prefix = canonical_group_prefix(group_label);
                    if let Some(items) = group.get("buckets").and_then(Value::as_array) {
                        for item in items.iter().take(32) {
                            let id = item
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|s| provider::valid_bucket_id(s))
                                .map(str::to_owned)
                                .unwrap_or_else(|| {
                                    let win = item
                                        .get("window")
                                        .or_else(|| item.get("name"))
                                        .and_then(Value::as_str)
                                        .map(canonical_window_suffix)
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or_else(|| "limit".into());
                                    if win.starts_with(&format!("{prefix}-")) || win == prefix {
                                        win
                                    } else {
                                        format!("{prefix}-{win}")
                                    }
                                });
                            if provider::valid_bucket_id(&id) && buckets.len() < 128 {
                                buckets.insert(id, parse_bucket_object(item));
                            }
                        }
                    }
                }
            }
        }
    }

    if buckets.is_empty() {
        if let Some(text) = v.get("response").and_then(Value::as_str) {
            return parse_usage_text_inner(text, &version, find_json_email(&v), json_cached);
        }
        return Err(classify_failure_text(raw).unwrap_or(AgyError::ParseFailed));
    }

    let email = require_identity(find_json_email(&v), json_cached)?;
    Ok(ParsedUsage {
        from_statusline: false,
        confirmed_windows: BTreeSet::new(),
        version,
        email,
        buckets,
        cached: json_cached,
    })
}

fn cache_flag(v: &Value) -> bool {
    [Some(v), v.get("data"), v.pointer("/command/data")]
        .into_iter()
        .flatten()
        .any(|obj| obj["cached"] == true || obj["stale"] == true)
}

// Only a successful, non-cached quota read may start a new identity probe.
fn require_identity(email: Option<String>, cached: bool) -> Result<String, AgyError> {
    email.ok_or(if cached {
        AgyError::CachedReport
    } else {
        AgyError::IdentityMissing
    })
}

fn parse_text_iso_timestamp(line: &str) -> Option<i64> {
    for token in line.split_whitespace() {
        let clean = token.trim_matches(['(', ')', '[', ']', ',', ';']);
        if clean.len() >= 19 && clean.contains('T') && clean.contains(':') {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(clean) {
                return (dt.timestamp() > 0).then_some(dt.timestamp());
            }
        }
    }
    let tokens: Vec<&str> = line.split_whitespace().collect();
    for window in tokens.windows(3) {
        if matches!(
            window[2].trim_end_matches([',', '.', ')']),
            "UTC" | "GMT" | "Z"
        ) {
            let candidate = if window[1].matches(':').count() == 1 {
                format!("{}T{}:00Z", window[0], window[1])
            } else {
                format!("{}T{}Z", window[0], window[1])
            };
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&candidate) {
                return (dt.timestamp() > 0).then_some(dt.timestamp());
            }
        }
    }
    None
}

fn extract_remaining_percent(line: &str) -> Option<f64> {
    let lower = line.to_ascii_lowercase();
    let marker_pos = ["remaining", "left", "남음"]
        .iter()
        .filter_map(|m| lower.find(m))
        .min()?;
    let prefix = lower[..marker_pos].trim_end();
    let pct_str = prefix.strip_suffix('%')?.trim_end();
    let start = pct_str
        .rfind(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map_or(0, |idx| idx + 1);
    let num_str = &pct_str[start..];
    if num_str.is_empty() {
        return None;
    }
    if start > 0 && pct_str.as_bytes()[start - 1] == b'-' {
        return None;
    }
    let n = num_str.parse::<Decimal>().ok()?;
    (Decimal::ZERO..=Decimal::ONE_HUNDRED)
        .contains(&n)
        .then(|| n.to_f64())
        .flatten()
}

#[cfg(any(not(target_os = "macos"), test))]
pub fn parse_usage_text(raw: &str, version: &str) -> Result<ParsedUsage, AgyError> {
    parse_usage_text_inner(raw, version, None, false)
}

fn parse_usage_text_inner(
    raw: &str,
    version: &str,
    envelope_email: Option<String>,
    envelope_cached: bool,
) -> Result<ParsedUsage, AgyError> {
    let clean = strip_ansi(raw);
    if let Some(err) = classify_failure_text(&clean) {
        if !clean
            .lines()
            .any(|l| extract_remaining_percent(l).is_some())
        {
            return Err(err);
        }
    }
    let cached = envelope_cached || has_cache_marker(&clean);
    let mut email = envelope_email;
    let mut current_group = String::from("gemini");
    let mut buckets: BTreeMap<String, (Option<f64>, Option<i64>)> = BTreeMap::new();
    let mut last_bucket: Option<String> = None;

    for raw_line in clean.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if email.is_none() {
            for label in ["account:", "email:", "user:", "signed in as:", "계정:"] {
                if let Some(rest) = lower.strip_prefix(label) {
                    let offset = line.len() - rest.len();
                    for part in line[offset..].split_whitespace() {
                        if let Some(found) = valid_email_token(part) {
                            email = Some(found);
                            break;
                        }
                    }
                }
            }
        }
        if line.starts_with('[') && line.ends_with(']') && !line.contains('%') {
            current_group = canonical_group_prefix(&line[1..line.len() - 1]);
            last_bucket = None;
            continue;
        }
        if (lower.ends_with("models group")
            || lower.ends_with("models:")
            || lower.ends_with("group:"))
            && !line.contains('%')
        {
            current_group = canonical_group_prefix(line.trim_end_matches(':'));
            last_bucket = None;
            continue;
        }

        if let Some(pct) = extract_remaining_percent(line) {
            let label_part = line
                .split(':')
                .next()
                .unwrap_or(line)
                .trim_start_matches(['•', '*', '-', '·', ' ']);
            let explicit_group = if label_part.to_ascii_lowercase().contains("gemini") {
                "gemini".to_owned()
            } else if label_part.to_ascii_lowercase().contains("claude")
                || label_part.to_ascii_lowercase().contains("gpt")
                || label_part.to_ascii_lowercase().contains("3p")
            {
                "3p".to_owned()
            } else {
                current_group.clone()
            };
            let suffix = canonical_window_suffix(label_part);
            let id = if suffix.is_empty() {
                explicit_group
            } else if suffix.starts_with(&format!("{explicit_group}-")) || suffix == explicit_group
            {
                suffix
            } else {
                format!("{explicit_group}-{suffix}")
            };
            if provider::valid_bucket_id(&id) && buckets.len() < 128 {
                let reset = parse_text_iso_timestamp(line);
                buckets.insert(id.clone(), (Some(pct), reset));
                last_bucket = Some(id);
            }
            continue;
        }

        if let Some(ref prev_id) = last_bucket {
            if lower.contains("reset") || lower.contains("리셋") {
                if let Some(ts) = parse_text_iso_timestamp(line) {
                    if let Some(entry) = buckets.get_mut(prev_id) {
                        if entry.1.is_none() {
                            entry.1 = Some(ts);
                        }
                    }
                }
            }
        }
    }

    if buckets.is_empty() {
        return Err(classify_failure_text(&clean).unwrap_or(AgyError::ParseFailed));
    }
    let email = require_identity(email, cached)?;
    Ok(ParsedUsage {
        from_statusline: false,
        confirmed_windows: BTreeSet::new(),
        version: version.to_owned(),
        email,
        buckets,
        cached,
    })
}

#[cfg(any(not(target_os = "macos"), test))]
async fn read_legacy_usage(bin: &Path, app_dir: &Path) -> Result<ParsedUsage, AgyError> {
    let canonical = is_executable_file(bin).ok_or(AgyError::NotInstalled)?;
    let version = cli_version(&canonical, app_dir).await?;
    let workdir = ensure_workdir(app_dir)?;
    let raw = read_usage_report(&canonical, &workdir).await?;
    let report = if raw.trim_start().starts_with('{') {
        parse_usage_json(&raw, &version)
    } else {
        parse_usage_text(&raw, &version)
    };
    if report
        .as_ref()
        .is_ok_and(|report| report.version != version)
    {
        return Err(AgyError::ParseFailed);
    }
    #[cfg(windows)]
    if report == Err(AgyError::IdentityMissing) {
        #[cfg(windows)]
        use windows::read_identified_statusline;
        let mut identified = read_identified_statusline(&canonical, &workdir, &version).await?;
        if identified.cached {
            return Err(AgyError::CachedReport);
        }
        identified.confirmed_windows = confirmed_gemini_windows(&raw, &identified);
        return Ok(identified);
    }
    if report.as_ref().is_ok_and(|report| report.cached) {
        return Err(AgyError::CachedReport);
    }
    report
}

#[cfg(not(target_os = "macos"))]
pub async fn read_usage(bin: &Path, app_dir: &Path) -> Result<ParsedUsage, AgyError> {
    read_legacy_usage(bin, app_dir).await
}

// The anonymous /usage report corroborates the window mapping only. Identity
// and both displayed values always come from the same bound status-line event.
#[cfg(any(target_os = "macos", windows, test))]
fn confirmed_gemini_windows(raw: &str, identified: &ParsedUsage) -> BTreeSet<String> {
    let mut confirmed = BTreeSet::new();
    let Ok(report) = serde_json::from_str::<Value>(raw) else {
        return confirmed;
    };
    if report
        .get("version")
        .and_then(Value::as_str)
        .is_some_and(|v| v != identified.version)
    {
        return confirmed;
    }
    let Some(groups) = report
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
    else {
        return confirmed;
    };
    for item in groups
        .iter()
        .filter(|g| g["name"] == "Gemini Models")
        .filter_map(|g| g["buckets"].as_array())
        .flatten()
    {
        let Some(id) = item["id"].as_str() else {
            continue;
        };
        if !matches!(
            (id, item["window"].as_str()),
            ("gemini-5h", Some("5h")) | ("gemini-weekly", Some("weekly"))
        ) {
            continue;
        }
        let (Some(reference), reset) = parse_bucket_object(item) else {
            continue;
        };
        if let Some(&(Some(value), at)) = identified.buckets.get(id) {
            // statusLine reports six decimal places of the *fraction*, i.e.
            // four of the percentage. Never round a nonempty quota down to zero.
            let same_value = if matches!(reference, 0.0 | 100.0) || matches!(value, 0.0 | 100.0) {
                reference == value
            } else {
                (reference * 1e4).round() == (value * 1e4).round()
            };
            let full_five_hour = id == "gemini-5h" && reference == 100.0 && value == 100.0;
            if same_value && (full_five_hour || (reset.is_some() && at == reset)) {
                confirmed.insert(id.to_owned());
            }
        }
    }
    confirmed
}

#[cfg(any(target_os = "macos", windows, test))]
fn parse_probe_event(bytes: &[u8], version: &str) -> Option<ParsedUsage> {
    let raw = std::str::from_utf8(bytes).ok()?;
    let value: Value = serde_json::from_str(raw).ok()?;
    if value["product"] != "antigravity" || value["version"] != version {
        return None;
    }
    let email = value["email"].as_str().and_then(valid_email_token)?;
    let buckets = provider::quota(&value, crate::registry::Product::Antigravity);
    (!buckets.is_empty()).then(|| ParsedUsage {
        from_statusline: true,
        confirmed_windows: BTreeSet::new(),
        email,
        version: version.into(),
        buckets,
        cached: cache_flag(&value) || has_cache_marker(raw),
    })
}

#[cfg(any(not(target_os = "macos"), test))]
async fn read_usage_report(canonical: &Path, workdir: &Path) -> Result<String, AgyError> {
    let (status, out, err) = run_isolated(
        canonical,
        &["--print", "/usage", "--output-format", "json"],
        workdir,
        USAGE_TIMEOUT,
    )
    .await?;
    let stdout = String::from_utf8_lossy(&out);
    let stderr = String::from_utf8_lossy(&err);

    if status.success() {
        let trimmed = stdout.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    } else if !is_unsupported_format_flag(&stderr, &stdout) {
        let combined = format!("{stdout}\n{stderr}");
        return Err(classify_failure_text(&combined).unwrap_or(AgyError::ParseFailed));
    }
    drop(out);
    drop(err);

    let (status2, out2, err2) =
        run_isolated(canonical, &["--print", "/usage"], workdir, USAGE_TIMEOUT).await?;
    let stdout2 = String::from_utf8_lossy(&out2);
    let stderr2 = String::from_utf8_lossy(&err2);
    if !status2.success() {
        let combined = format!("{stdout2}\n{stderr2}");
        return Err(classify_failure_text(&combined).unwrap_or(AgyError::ParseFailed));
    }
    Ok(stdout2.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn anonymous_usage_only_corroborates_matching_event_windows() {
        let event =
            br#"{"product":"antigravity","version":"1.5.25","email":"qa@example.test","quota":{
            "gemini-5h":{"remaining_fraction":0,"reset_time":"2099-01-01T00:00:00Z"},
            "gemini-weekly":{"remaining_fraction":0.746,"reset_time":"2099-01-02T00:00:00Z"},
            "3p-weekly":{"remaining_fraction":1,"reset_time":"2099-01-02T00:00:00Z"}
        }}"#;
        let report = parse_probe_event(event, "1.5.25").unwrap();
        let raw = r#"{"version":"1.5.25","command":{"data":{"groups":[{"name":"Gemini Models","buckets":[
            {"id":"gemini-5h","window":"5h","remaining_fraction":0,"reset_time":"2099-01-01T00:00:00Z"},
            {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.746,"reset_time":"2099-01-03T00:00:00Z"},
            {"id":"3p-weekly","window":"weekly","remaining_fraction":1,"reset_time":"2099-01-02T00:00:00Z"}
        ]}]}}}"#;
        assert_eq!(
            confirmed_gemini_windows(raw, &report),
            BTreeSet::from(["gemini-5h".into()])
        );
        assert!(confirmed_gemini_windows(&raw.replace("1.5.25", "1.5.26"), &report).is_empty());
        let same_reset = raw.replace("2099-01-03", "2099-01-02");
        assert!(confirmed_gemini_windows(&same_reset.replace("0.746", "0.746000021"), &report)
            .contains("gemini-weekly"));
        assert!(!confirmed_gemini_windows(&same_reset.replace("0.746", "0.7460012"), &report)
            .contains("gemini-weekly"));
        // Rounding a tiny positive fraction to six places must never confirm zero.
        let near_zero = raw.replace("\"remaining_fraction\":0,", "\"remaining_fraction\":0.0000001,");
        assert!(!confirmed_gemini_windows(&near_zero, &report).contains("gemini-5h"));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn mac_quota_checks_identity_and_never_promotes_login_to_a_probe() {
        use super::macos::read_mac_usage;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("agy");
        let script = r#"#!/bin/sh
if [ "$1" = --settings ]; then
    echo statusLine >> invocations
    IFS= read -r mode < mode
    [ "$mode" = event ] || exit 1
    socket=${2#*\'}
    socket=${socket%%\'*}
    for event in '{"email":"wrong@example.test"}' '{"quota":{"gemini-weekly":{"remaining_fraction":0.80}}}' '{"email":"qa@example.test","quota":{"gemini-weekly":{"remaining_fraction":0.31}}}'; do
        printf '{"product":"antigravity","version":"1.5.25",%s' "${event#\{}" | /usr/bin/nc -U "$socket"
    done
    kill -STOP $$
fi
printf '%s\n' "$*" >> invocations
[ ! -t 0 ] && ! read -r input || exit 1
IFS= read -r mode < mode
case "$mode" in
auth) echo 'Please sign in to check your account usage' >&2; exit 1 ;;
consent) printf '%s' 'https://accounts.google.com/o/oauth2/auth' >&2; kill -STOP $$ ;;
offline) echo 'Network is unreachable' >&2; exit 1 ;;
timeout) kill -STOP $$ ;;
cache) echo '{"email":"qa@example.test","cached":true,"quota":{"gemini-weekly":{"remaining_fraction":0.7}}}' ;;
identified) echo '{"email":"qa@example.test","quota":{"gemini-weekly":{"remaining_fraction":0.7}}}' ;;
*) echo '{"quota":{"gemini-weekly":{"remaining_fraction":0.7}}}' ;;
esac
"#;
        fs::write(&bin, script).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let workdir = ensure_workdir(dir.path()).unwrap();
        assert_eq!(read_usage(&bin, dir.path()).await, Err(AgyError::UnverifiedCli));
        assert!(!workdir.join("invocations").exists());
        let digest = ring::digest::digest(&ring::digest::SHA256, script.as_bytes());
        let allowed = [(digest.as_ref().try_into().unwrap(), "1.5.25")];
        for (mode, expected, limit) in [
            ("anonymous", AgyError::IdentityMissing, USAGE_TIMEOUT),
            ("auth", AgyError::AuthRequired, USAGE_TIMEOUT),
            ("consent", AgyError::AuthRequired, USAGE_TIMEOUT),
            ("offline", AgyError::Offline, USAGE_TIMEOUT),
            ("cache", AgyError::CachedReport, USAGE_TIMEOUT),
            ("timeout", AgyError::Timeout, Duration::from_secs(2)),
        ] {
            fs::write(workdir.join("mode"), mode).unwrap();
            assert_eq!(
                read_mac_usage(&bin, dir.path(), &allowed, limit).await,
                Err(expected)
            );
        }
        fs::write(workdir.join("mode"), "identified").unwrap();
        let report = read_mac_usage(&bin, dir.path(), &allowed, USAGE_TIMEOUT).await.unwrap();
        assert_eq!(report.email, "qa@example.test");
        assert_eq!(report.buckets["gemini-weekly"].0, Some(70.0));
        fs::write(workdir.join("mode"), "event").unwrap();
        let report = read_mac_usage(&bin, dir.path(), &allowed, USAGE_TIMEOUT).await.unwrap();
        assert!(report.from_statusline);
        assert_eq!(report.email, "qa@example.test");
        assert_eq!(report.buckets["gemini-weekly"].0, Some(31.0));
        fs::write(&bin, format!("{script}\n# replaced")).unwrap();
        assert_eq!(
            read_mac_usage(&bin, dir.path(), &allowed, USAGE_TIMEOUT).await,
            Err(AgyError::UnverifiedCli)
        );
        let calls = fs::read_to_string(workdir.join("invocations")).unwrap();
        assert_eq!(calls.lines().filter(|line| *line == "statusLine").count(), 2);
        assert_eq!(calls.lines().filter(|line| *line == "usage --json").count(), 8);
        assert_eq!(calls.lines().count(), 10);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[ignore = "requires a qualified agy build and a signed-in account with both Gemini windows"]
    async fn installed_agy_returns_identified_quota() {
        let dir = tempfile::tempdir().unwrap();
        let report = read_usage(&executable().unwrap(), dir.path())
            .await
            .unwrap();
        assert!(valid_email_token(&report.email).is_some());
        assert!(!report.cached);
        for window in ["gemini-5h", "gemini-weekly"] {
            assert!(report.buckets.get(window).is_some_and(|(pct, _)| pct.is_some()), "{window}");
            assert!(!report.from_statusline || report.confirmed_windows.contains(window), "{window}");
        }
    }

    #[test]
    fn masks_emails_without_exposing_full_identifiers() {
        assert_eq!(mask_email("developer@example.com"), "d***@e***.com");
        assert_eq!(mask_email("a@mail.example.test"), "a***@m***.test");
    }

    #[test]
    fn parses_structured_json_quota_and_enforces_email_and_bounds() {
        let raw = r#"{
            "version": "1.5.0-rc.1",
            "email": "User@Example.com",
            "quota": {
                "gemini-5h": {"remaining_fraction": 0.005, "reset_time": "2027-01-01T05:00:00Z", "disabled": false},
                "gemini-weekly": {"remaining_fraction": 0.85, "reset_time": "2027-01-04T00:00:00Z"},
                "gemini-disabled": {"remaining_fraction": 1.0, "disabled": true},
                "gemini-count": {"remaining_amount": 50},
                "gemini-bad": {"remaining_fraction": 1.2},
                "3p-weekly": {"remaining_fraction": 1.0, "reset_time": "2027-01-04T00:00:00Z"}
            }
        }"#;
        let parsed = parse_usage_json(raw, "1.5.0").unwrap();
        assert_eq!(parsed.version, "1.5.0-rc.1");
        assert_eq!(parsed.email, "user@example.com");
        assert!(!parsed.cached);
        assert_eq!(parsed.buckets["gemini-5h"].0, Some(0.5));
        assert_eq!(parsed.buckets["gemini-weekly"].0, Some(85.0));
        assert_eq!(parsed.buckets["gemini-disabled"].0, None);
        assert_eq!(parsed.buckets["gemini-count"].0, None);
        assert_eq!(parsed.buckets["gemini-bad"].0, None);
        assert_eq!(parsed.buckets["3p-weekly"].0, Some(100.0));

        let no_email = r#"{"quota":{"gemini-weekly":{"remaining_fraction":0.5}}}"#;
        assert_eq!(
            parse_usage_json(no_email, "1.5.0"),
            Err(AgyError::IdentityMissing)
        );
    }

    #[test]
    fn parses_groups_json_and_text_reports_rejecting_relative_only_reset_fabrication() {
        let groups_json = r#"{
            "command": {
                "data": {
                    "email": "dev@example.test",
                    "groups": [
                        {
                            "name": "Gemini Models Group",
                            "buckets": [
                                {"window": "5-Hour Limit", "remaining_fraction": 0.52, "reset_time": "2027-02-01T12:00:00Z"},
                                {"window": "Weekly Bucket", "remaining_fraction": 0.0, "reset_time": "2027-02-03T00:00:00Z"}
                            ]
                        },
                        {
                            "name": "Claude & GPT Models Group",
                            "buckets": [
                                {"window": "Weekly Limit", "remaining_fraction": 1.0, "reset_time": "2027-02-03T00:00:00Z"}
                            ]
                        }
                    ]
                }
            }
        }"#;
        let p = parse_usage_json(groups_json, "1.4.2").unwrap();
        assert_eq!(p.buckets["gemini-5h"].0, Some(52.0));
        assert_eq!(p.buckets["gemini-weekly"].0, Some(0.0));
        assert_eq!(p.buckets["3p-weekly"].0, Some(100.0));

        let text = "\x1b[32mAntigravity CLI (agy) - User Quota & Usage Report\x1b[0m\n\
            Account: Alice@Example.org\n\
            [Gemini Models Group]\n\
              • 5-Hour Limit: [████░░░░] 52.5% remaining\n\
                - Used: 47.5%\n\
                - Resets in: 2 hours 14 minutes\n\
              • Weekly Bucket: [████████] 85% remaining\n\
                - Resets on: 2027-02-08 00:00 UTC\n\
            [Claude & GPT Models Group]\n\
              • Weekly Limit: [████████] 100% remaining\n\
                - Resets on: Monday, 00:00 UTC\n";
        let t = parse_usage_text(text, "1.4.2").unwrap();
        assert_eq!(t.email, "alice@example.org");
        assert_eq!(t.buckets["gemini-5h"], (Some(52.5), None));
        assert_eq!(
            t.buckets["gemini-weekly"],
            (
                Some(85.0),
                Some(
                    chrono::DateTime::parse_from_rfc3339("2027-02-08T00:00:00Z")
                        .unwrap()
                        .timestamp()
                )
            )
        );
        assert_eq!(t.buckets["3p-weekly"], (Some(100.0), None));
    }

    #[test]
    fn unwraps_headless_json_response_envelope_and_detects_auth_errors() {
        for raw in [
            r#"{"command":{"data":{"cached":true,"quota":{"gemini-5h":{"remaining_fraction":0}}}}}"#,
            r#"{"stale":true,"response":"Five Hour Limit: 0% remaining"}"#,
        ] {
            assert_eq!(parse_usage_json(raw, "1.5.25"), Err(AgyError::CachedReport));
        }
        let wrapped = r#"{
            "status": "ok",
            "response": "Account: bob@example.org\n[Gemini Models Group]\n• Weekly Limit: 73% remaining\n  Resets: 2027-03-01T00:00:00Z\n"
        }"#;
        let parsed = parse_usage_json(wrapped, "1.6.0").unwrap();
        assert_eq!(parsed.email, "bob@example.org");
        assert_eq!(parsed.buckets["gemini-weekly"].0, Some(73.0));
        assert!(parsed.buckets["gemini-weekly"].1.is_some());

        assert_eq!(
            parse_usage_text(
                "Error: Not authenticated. Run `agy acp --login` first.",
                "1.6.0"
            ),
            Err(AgyError::AuthRequired)
        );
        assert_eq!(
            parse_usage_json(
                r#"{"status":"error","error":"429 RESOURCE_EXHAUSTED"}"#,
                "1.6.0"
            ),
            Err(AgyError::RateLimited)
        );
    }

    #[cfg(unix)]
    #[test]
    fn isolated_stub_handles_64k_cap_auto_install_escalation_and_cancel_cleanup() {
        use std::os::unix::fs::PermissionsExt;
        const ENV_KEY: &str = "QUOTA_TEST_ISOLATED_AGY_V2";
        if let Some(root) = std::env::var_os(ENV_KEY) {
            let root = PathBuf::from(root);
            let app_dir = root.join("appdata");
            fs::create_dir_all(&app_dir).unwrap();
            let fake_curl = root.join("tools/fake-curl");
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                // 1) Corrupt HTML response (missing #! shebang) must be rejected without running bash:
                fs::write(root.join("install-mode"), "html").unwrap();
                assert_eq!(
                    install_with_tools(
                        &app_dir,
                        &fake_curl,
                        Path::new("/bin/bash"),
                        OFFICIAL_INSTALL_URL
                    )
                    .await,
                    Err(AgyError::InstallNetworkFailed)
                );
                assert!(!app_dir.join("antigravity-workdir/install.sh").exists());

                // 2) Permission/sudo failure escalates cleanly to NeedsTerminalEscalation and deletes install.sh:
                fs::write(root.join("install-mode"), "need_sudo").unwrap();
                assert_eq!(
                    install_with_tools(
                        &app_dir,
                        &fake_curl,
                        Path::new("/bin/bash"),
                        OFFICIAL_INSTALL_URL
                    )
                    .await,
                    Err(AgyError::NeedsTerminalEscalation)
                );
                assert!(!app_dir.join("antigravity-workdir/install.sh").exists());

                // 3) Cancellation mid-install immediately drops child and removes install.sh:
                fs::write(root.join("install-mode"), "slow").unwrap();
                let res = tokio::time::timeout(
                    Duration::from_millis(120),
                    install_with_tools(
                        &app_dir,
                        &fake_curl,
                        Path::new("/bin/bash"),
                        OFFICIAL_INSTALL_URL,
                    ),
                )
                .await;
                assert!(res.is_err());
                assert!(!app_dir.join("antigravity-workdir/install.sh").exists());

                // 4) Silent user-space installation succeeds into $HOME/.local/bin/agy:
                fs::write(root.join("install-mode"), "ok").unwrap();
                let installed = install_with_tools(
                    &app_dir,
                    &fake_curl,
                    Path::new("/bin/bash"),
                    OFFICIAL_INSTALL_URL,
                )
                .await
                .unwrap();
                assert!(!app_dir.join("antigravity-workdir/install.sh").exists());

                // 5) Usage fallback works and 64 KiB cap rejects >64 KiB output:
                fs::write(root.join("mode"), "fallback").unwrap();
                let ok = read_legacy_usage(&installed, &app_dir).await.unwrap();
                assert_eq!(ok.version, "1.5.1");
                assert_eq!(ok.email, "qa@example.test");
                assert_eq!(ok.buckets["gemini-5h"].0, Some(64.0));

                fs::write(root.join("mode"), "unauth").unwrap();
                assert_eq!(
                    read_legacy_usage(&installed, &app_dir).await,
                    Err(AgyError::AuthRequired)
                );

                // 70 KiB output exceeds new 64 KiB low-memory cap:
                fs::write(root.join("mode"), "over64k").unwrap();
                assert_eq!(
                    read_legacy_usage(&installed, &app_dir).await,
                    Err(AgyError::OutputTooLarge)
                );
            });
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let tools_dir = root.join("tools");
        fs::create_dir_all(&tools_dir).unwrap();
        let fake_curl = tools_dir.join("fake-curl");
        fs::write(
            &fake_curl,
            r#"#!/bin/sh
OUT=""
while [ "$#" -gt 0 ]; do
  if [ "$1" = "-o" ]; then
    OUT="$2"
    shift 2
  else
    shift 1
  fi
done
IMODE="$(cat "$HOME/install-mode")"
if [ "$IMODE" = "html" ]; then
  printf '<html>404 Not Found - padding padding padding padding padding padding padding padding padding padding padding padding padding padding</html>' > "$OUT"
  exit 0
fi
if [ "$IMODE" = "need_sudo" ]; then
  cat > "$OUT" <<'EOF'
#!/bin/bash
# Padding comment to exceed the 128-byte minimum safety validation threshold enforced on downloaded installer scripts before execution.
echo "sudo: a terminal is required to read the password" >&2
exit 1
EOF
  exit 0
fi
if [ "$IMODE" = "slow" ]; then
  cat > "$OUT" <<'EOF'
#!/bin/bash
# Padding comment to exceed the 128-byte minimum safety validation threshold enforced on downloaded installer scripts before execution.
sleep 30
EOF
  exit 0
fi
cat > "$OUT" <<'EOF'
#!/bin/bash
set -e
mkdir -p "$HOME/.local/bin"
cat > "$HOME/.local/bin/agy" <<'AGYEOF'
#!/bin/sh
if [ -n "$UNSAFE_SECRET_ENV" ]; then
  echo "leaked env" >&2
  exit 99
fi
if [ "$1" = "--version" ]; then
  echo "Antigravity CLI v1.5.1"
  exit 0
fi
MODE="$(cat "$HOME/mode")"
if [ "$MODE" = "fallback" ]; then
  if [ "$3" = "--output-format" ]; then
    echo "error: unknown flag --output-format" >&2
    exit 2
  fi
  printf "Account: qa@example.test\n[Gemini Models Group]\n• 5-Hour Limit: 64%% remaining\n  Resets: 2099-01-01T00:00:00Z\n"
  exit 0
fi
if [ "$MODE" = "unauth" ]; then
  echo "Not authenticated. Please run agy acp --login" >&2
  exit 1
fi
if [ "$MODE" = "over64k" ]; then
  dd if=/dev/zero bs=1024 count=70 2>/dev/null
  exit 0
fi
exit 1
AGYEOF
chmod 700 "$HOME/.local/bin/agy"
EOF
exit 0
"#,
        )
        .unwrap();
        fs::set_permissions(&fake_curl, fs::Permissions::from_mode(0o700)).unwrap();

        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "google_antigravity::tests::isolated_stub_handles_64k_cap_auto_install_escalation_and_cancel_cleanup",
            ])
            .env_clear()
            .env(ENV_KEY, &root)
            .env("HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .env("UNSAFE_SECRET_ENV", "should-be-cleared")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

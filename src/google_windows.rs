use super::{
    apply_isolated_env, cli_version, ensure_workdir, executable, is_executable_file,
    parse_probe_event, read_bounded, timeout, AgyError, ParsedUsage, INSTALL_TIMEOUT,
    USAGE_TIMEOUT,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{
    ffi::{c_void, OsStr},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    process::Stdio,
    ptr::{null, null_mut},
};
use tokio::{
    net::windows::named_pipe::{NamedPipeServer, ServerOptions},
    process::{Child, Command},
};
use windows_sys::Win32::{
    Foundation::{LocalFree, HANDLE},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        },
        GetTokenInformation, TokenUser, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    },
    System::{
        Console::{ClosePseudoConsole, CreatePseudoConsole, COORD, HPCON},
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
        Pipes::CreatePipe,
        Threading::{
            CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess,
            InitializeProcThreadAttributeList, OpenProcessToken, UpdateProcThreadAttribute,
            CREATE_NEW_CONSOLE, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT,
            EXTENDED_STARTUPINFO_PRESENT, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_JOB_LIST,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTF_USESHOWWINDOW, STARTUPINFOEXW,
        },
    },
};

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

fn job() -> io::Result<OwnedHandle> {
    // The sole job handle owns the entire CLI process tree.
    unsafe {
        let raw = CreateJobObjectW(null(), null());
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let handle = OwnedHandle::from_raw_handle(raw);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        check(SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ))?;
        Ok(handle)
    }
}

pub(super) fn spawn(cmd: &mut Command, visible: bool) -> io::Result<(OwnedHandle, Child)> {
    let job = job()?;
    let child = cmd
        .creation_flags(if visible {
            CREATE_NEW_CONSOLE
        } else {
            CREATE_NO_WINDOW
        })
        .kill_on_drop(true)
        .spawn()?;
    let process = child
        .raw_handle()
        .ok_or_else(|| io::Error::other("missing process handle"))?;
    check(unsafe { AssignProcessToJobObject(job.as_raw_handle(), process) })?;
    Ok((job, child))
}

fn powershell() -> Result<PathBuf, AgyError> {
    let system = std::env::var_os("SystemRoot").ok_or(AgyError::LaunchFailed)?;
    Ok(PathBuf::from(system).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
}

pub(crate) fn powershell_command(script: &str) -> String {
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    format!(
        "powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand {}",
        STANDARD.encode(utf16)
    )
}

pub async fn open_desktop() -> bool {
    let Ok(shell) = powershell() else {
        return false;
    };
    let mut cmd = Command::new(shell);
    cmd.args([
        "-NoLogo", "-NoProfile", "-NonInteractive", "-Command",
        "$app=Get-StartApps | Where-Object { $_.Name -in @('Google Antigravity', 'Antigravity') } | Select-Object -First 1; if (!$app) { exit 1 }; Start-Process -FilePath ('shell:AppsFolder\\' + $app.AppID) -ErrorAction Stop",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    // The user's shell launch must outlive this command.
    cmd.creation_flags(CREATE_NO_WINDOW).kill_on_drop(true);
    timeout(super::VERSION_TIMEOUT, cmd.status())
        .await
        .is_ok_and(|r| r.is_ok_and(|s| s.success()))
}

pub(super) async fn install(app_dir: &Path) -> Result<PathBuf, AgyError> {
    use super::OFFICIAL_INSTALL_URL;
    let workdir = ensure_workdir(app_dir)?;
    let temp = tempfile::tempdir_in(&workdir).map_err(|_| AgyError::Io)?;
    let destination = super::candidate_paths()
        .into_iter()
        .next()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .ok_or(AgyError::NotInstalled)?;
    let mut cmd = Command::new(powershell()?);
    cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!(
            "$ErrorActionPreference='Stop'; $script=Invoke-RestMethod -Uri '{OFFICIAL_INSTALL_URL}' -TimeoutSec 60; & ([scriptblock]::Create($script)) --dir $env:CODEX_RESET_AGY_INSTALL_DIR"
        ))
        // The official script stages under LOCALAPPDATA; give this install
        // its own staging while keeping the final CLI in the official path.
        .env("LOCALAPPDATA", temp.path())
        .env("CODEX_RESET_AGY_INSTALL_DIR", destination)
        .env("TEMP", temp.path())
        .env("TMP", temp.path())
        .current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let (_job, mut child) = spawn(&mut cmd, false).map_err(|_| AgyError::LaunchFailed)?;
    let status = timeout(INSTALL_TIMEOUT, child.wait())
        .await
        .map_err(|_| AgyError::Timeout)?
        .map_err(|_| AgyError::Io)?;
    if !status.success() {
        return Err(AgyError::InstallNetworkFailed);
    }
    let bin = executable()?;
    cli_version(&bin, app_dir).await?;
    Ok(bin)
}

pub struct TerminalSession {
    _job: OwnedHandle,
    _child: Child,
}

fn terminal(bin: &Path, app_dir: &Path, args: &[&str]) -> Result<TerminalSession, AgyError> {
    let bin = is_executable_file(bin).ok_or(AgyError::NotInstalled)?;
    let mut cmd = Command::new(bin);
    apply_isolated_env(&mut cmd);
    cmd.args(args).current_dir(ensure_workdir(app_dir)?);
    let (job, child) = spawn(&mut cmd, true).map_err(|_| AgyError::LaunchFailed)?;
    Ok(TerminalSession {
        _job: job,
        _child: child,
    })
}

pub async fn launch_terminal_login(
    bin: &Path,
    app_dir: &Path,
) -> Result<TerminalSession, AgyError> {
    terminal(bin, app_dir, &["acp", "--login"])
}

pub async fn launch_terminal_switch(
    bin: &Path,
    app_dir: &Path,
) -> Result<TerminalSession, AgyError> {
    terminal(bin, app_dir, &[])
}

struct LocalAllocation(*mut c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

fn user_pipe(name: &str) -> io::Result<NamedPipeServer> {
    // Grant access only to the process token's user SID, even when elevated.
    unsafe {
        let mut token = null_mut();
        check(OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY,
            &mut token,
        ))?;
        let token = OwnedHandle::from_raw_handle(token);
        let mut bytes = 0;
        GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut bytes);
        let mut storage = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        check(GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            storage.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        ))?;
        let user = &*storage.as_ptr().cast::<TOKEN_USER>();
        let mut sid = null_mut();
        check(ConvertSidToStringSidW(user.User.Sid, &mut sid))?;
        let _sid = LocalAllocation(sid.cast());
        let length = (0..).find(|&i| *sid.add(i) == 0).unwrap();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(sid, length));
        let sddl = wide(format!("D:P(A;;GA;;;{sid})"));
        let mut descriptor = null_mut();
        check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        ))?;
        let _descriptor = LocalAllocation(descriptor);
        let mut security = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .access_outbound(false)
            .create_with_security_attributes_raw(
                name,
                (&mut security as *mut SECURITY_ATTRIBUTES).cast(),
            )
    }
}

fn console_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    unsafe {
        let (mut read, mut write) = (null_mut(), null_mut());
        check(CreatePipe(&mut read, &mut write, null(), 0))?;
        Ok((
            OwnedHandle::from_raw_handle(read),
            OwnedHandle::from_raw_handle(write),
        ))
    }
}

struct Console(HPCON);

impl Drop for Console {
    fn drop(&mut self) {
        unsafe { ClosePseudoConsole(self.0) };
    }
}

struct Attributes(*mut c_void);

impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.0) };
    }
}

struct Probe {
    _job: OwnedHandle,
    _input: OwnedHandle,
    _console: Console,
    process: OwnedHandle,
}

fn start_probe(bin: &Path, cwd: &Path, args: &[&OsStr], path: &OsStr) -> io::Result<Probe> {
    let (input_read, input_write) = console_pipe()?;
    let (output_read, output_write) = console_pipe()?;
    // Drain independently while the console is alive, including during Drop.
    std::thread::Builder::new().spawn(move || {
        let _ = io::copy(&mut File::from(output_read), &mut io::sink());
    })?;
    let mut handle = 0;
    let result = unsafe {
        CreatePseudoConsole(
            COORD { X: 100, Y: 30 },
            input_read.as_raw_handle(),
            output_write.as_raw_handle(),
            0,
            &mut handle,
        )
    };
    if result < 0 {
        return Err(io::Error::from_raw_os_error(result));
    }
    drop(output_write);
    drop(input_read);
    let console = Console(handle);
    let job = job()?;
    let job_handle: HANDLE = job.as_raw_handle();

    let mut env_command = Command::new(bin);
    apply_isolated_env(&mut env_command);
    env_command.env("PATH", path);
    let mut vars: Vec<_> = env_command.as_std().get_envs().collect();
    vars.sort_unstable_by_key(|(key, _)| key.to_string_lossy().to_ascii_uppercase());
    let mut env = Vec::new();
    for (key, value) in vars {
        if let Some(value) = value {
            env.extend(key.encode_wide().chain(['=' as u16]).chain(wide(value)));
        }
    }
    env.push(0);

    let mut line = quoted_args(bin, args);

    unsafe {
        let mut bytes: usize = 0;
        InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut bytes);
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        check(InitializeProcThreadAttributeList(list, 2, 0, &mut bytes))?;
        let _attributes = Attributes(list);
        check(UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            console.0 as *const c_void,
            size_of::<HPCON>(),
            null_mut(),
            null(),
        ))?;
        check(UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
            (&job_handle as *const HANDLE).cast(),
            size_of::<HANDLE>(),
            null_mut(),
            null(),
        ))?;
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        // Keep the probe's pseudoconsole, but never request a visible window.
        startup.StartupInfo.dwFlags = STARTF_USESHOWWINDOW;
        startup.StartupInfo.wShowWindow = 0; // SW_HIDE
        startup.lpAttributeList = list;
        let mut process = PROCESS_INFORMATION::default();
        check(CreateProcessW(
            wide(bin).as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            0,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            env.as_ptr().cast(),
            wide(cwd).as_ptr(),
            &startup.StartupInfo,
            &mut process,
        ))?;
        drop(OwnedHandle::from_raw_handle(process.hThread));
        Ok(Probe {
            _job: job,
            _input: input_write,
            _console: console,
            process: OwnedHandle::from_raw_handle(process.hProcess),
        })
    }
}

fn quoted_args(bin: &Path, args: &[&OsStr]) -> Vec<u16> {
    let mut line = Vec::new();
    for arg in std::iter::once(bin.as_os_str()).chain(args.iter().copied()) {
        if !line.is_empty() {
            line.push(' ' as u16);
        }
        line.push('"' as u16);
        let mut slashes = 0;
        for c in arg.encode_wide() {
            if c == '\\' as u16 {
                slashes += 1;
                continue;
            }
            if c == '"' as u16 {
                slashes = 2 * slashes + 1;
            }
            line.extend(std::iter::repeat_n('\\' as u16, slashes));
            line.push(c);
            slashes = 0;
        }
        line.extend(std::iter::repeat_n('\\' as u16, 2 * slashes));
        line.push('"' as u16);
    }
    line.push(0);
    line
}

pub(crate) const PROBE_EVENT_ARG: &str = "--antigravity-probe-event";

fn probe_pipe(id: uuid::Uuid) -> String {
    format!(r"\\.\pipe\codex-reset-{id}")
}

// The release binary uses the Windows GUI subsystem. This mode only forwards
// one stdin event, before Tauri, the tray or any refresh tasks are started.
pub(crate) fn forward_probe_event() -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

    let id = std::env::args_os()
        .nth(2)
        .and_then(|arg| arg.to_str()?.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing probe id"))?;
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(super::MAX_OUTPUT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > super::MAX_OUTPUT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "probe event too large",
        ));
    }
    let path = probe_pipe(id);
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
    let mut pipe = loop {
        match OpenOptions::new()
            .write(true)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&path)
        {
            Ok(pipe) => break pipe,
            Err(e)
                if e.raw_os_error()
                    == Some(windows_sys::Win32::Foundation::ERROR_PIPE_BUSY as i32)
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) => return Err(e),
        }
    };
    pipe.write_all(&bytes)
}

pub(super) async fn read_identified_statusline(
    bin: &Path,
    cwd: &Path,
    version: &str,
) -> Result<ParsedUsage, AgyError> {
    let id = uuid::Uuid::new_v4();
    let pipe = user_pipe(&probe_pipe(id)).map_err(|_| AgyError::IdentityMissing)?;
    // A unique bare command works with cmd, PowerShell and sh without putting
    // the user's install path into shell syntax. Only the probe gets this PATH.
    let name = format!("quota-{id}.exe");
    let relay_dir = tempfile::tempdir_in(cwd).map_err(|_| AgyError::Io)?;
    let relay = relay_dir.path().join(&name);
    let exe = std::env::current_exe().map_err(|_| AgyError::Io)?;
    if fs::hard_link(&exe, &relay).is_err() {
        // Install and per-user data directories can be on different volumes.
        fs::copy(&exe, &relay).map_err(|_| AgyError::Io)?;
    }
    let settings = serde_json::json!({"statusLine": {
        "enabled": true, "type": "command",
        "command": format!("{name} {PROBE_EVENT_ARG} {id}")
    }});
    let path = std::env::join_paths(
        std::iter::once(relay_dir.path().to_owned())
            .chain(std::env::split_paths(&super::normalized_path())),
    )
    .map_err(|_| AgyError::Io)?;
    let probe = start_probe(
        bin,
        cwd,
        &[OsStr::new("--settings"), OsStr::new(&settings.to_string())],
        &path,
    )
    .map_err(|_| AgyError::IdentityMissing)?;
    read_probe(pipe, &probe, version).await
}

async fn read_probe(
    mut pipe: NamedPipeServer,
    probe: &Probe,
    version: &str,
) -> Result<ParsedUsage, AgyError> {
    let result = timeout(USAGE_TIMEOUT, async {
        loop {
            // Windows does not make a process handle pollable through Tokio.
            loop {
                if let Ok(connection) =
                    timeout(std::time::Duration::from_millis(100), pipe.connect()).await
                {
                    connection.map_err(|_| AgyError::IdentityMissing)?;
                    break;
                }
                let wait = unsafe {
                    windows_sys::Win32::System::Threading::WaitForSingleObject(
                        probe.process.as_raw_handle(),
                        0,
                    )
                };
                if wait != windows_sys::Win32::Foundation::WAIT_TIMEOUT {
                    return Err(AgyError::IdentityMissing);
                }
            }
            let bytes = read_bounded(&mut pipe).await?;
            pipe.disconnect().map_err(|_| AgyError::IdentityMissing)?;
            if let Some(report) = parse_probe_event(&bytes, version) {
                return Ok(report);
            }
        }
    })
    .await;
    result.unwrap_or(Err(AgyError::IdentityMissing))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    #[tokio::test]
    async fn probe_uses_one_event_and_closes_the_console_process() {
        let base = tempfile::tempdir().unwrap();
        let cwd = base.path().join("상태 줄");
        std::fs::create_dir(&cwd).unwrap();
        let id = format!("codex-reset-{}", uuid::Uuid::new_v4());
        let pipe = user_pipe(&format!(r"\\.\pipe\{id}")).unwrap();
        // This fixture exercises CreateProcessW quoting, ConPTY, and the real
        // per-user pipe. An identity-only event must not label another event.
        let script = format!(
            r#"
if ((Get-Location).Path -ne {}) {{ exit 2 }}
function Send-Event($line) {{
    $p = [IO.Pipes.NamedPipeClientStream]::new('.', '{id}', 'Out')
    $p.Connect(2000)
    try {{
        $data = [Text.Encoding]::UTF8.GetBytes($line)
        $p.Write($data, 0, $data.Length)
    }} finally {{ $p.Dispose() }}
    Start-Sleep -Milliseconds 150
}}
Send-Event '{{"product":"antigravity","version":"1.5.25","email":"old@example.test"}}'
Send-Event '{{"product":"antigravity","version":"1.5.25","quota":{{"gemini-weekly":{{"remaining_fraction":0.99}}}}}}'
Send-Event '{{"product":"antigravity","version":"1.5.25","email":"current@example.test","quota":{{"gemini-weekly":{{"remaining_fraction":0.75}}}}}}'
Start-Sleep -Seconds 30
"#,
            super::super::shell_quote(cwd.to_str().unwrap())
        );
        let args = ["-NoProfile", "-NonInteractive", "-Command", &script].map(OsStr::new);
        let probe = start_probe(
            &powershell().unwrap(),
            &cwd,
            &args,
            &super::super::normalized_path(),
        )
        .unwrap();
        let report = read_probe(pipe, &probe, "1.5.25").await.unwrap();
        assert_eq!(report.email, "current@example.test");
        assert_eq!(report.buckets["gemini-weekly"].0, Some(75.0));
        let Probe {
            _job,
            _input,
            _console,
            process,
        } = probe;
        drop(_job);
        assert_eq!(
            unsafe {
                WaitForSingleObject(
                    process.as_raw_handle(),
                    Duration::from_secs(3).as_millis() as u32,
                )
            },
            0
        );
    }
}

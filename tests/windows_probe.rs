#![cfg(windows)]

use std::{fs, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::ServerOptions,
    process::Command,
    time::timeout,
};
use uuid::Uuid;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

#[tokio::test]
async fn probe_callback_forwards_one_event_and_exits_without_a_tray() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("공백 & 괄호 (test)");
    let id = Uuid::new_v4();
    let relay_dir = cwd.join(format!("probe-{id}"));
    fs::create_dir_all(&relay_dir).unwrap();
    let name = format!("quota-{id}.exe");
    fs::copy(env!("CARGO_BIN_EXE_codex-reset"), relay_dir.join(&name)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(relay_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut pipe = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .access_outbound(false)
        .create(format!(r"\\.\pipe\codex-reset-{id}"))
        .unwrap();
    let event = br#"{"product":"antigravity","email":"qa@example.test","quota":{}}"#;
    let mut child = Command::new("cmd.exe")
        .args([
            "/d",
            "/c",
            &format!("{name} --antigravity-probe-event {id}"),
        ])
        .env("PATH", path)
        .current_dir(&cwd)
        .env("LOCALAPPDATA", root.path())
        .stdin(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    timeout(Duration::from_secs(10), async {
        child.stdin.take().unwrap().write_all(event).await.unwrap();
        pipe.connect().await.unwrap();
        let mut received = Vec::new();
        pipe.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, event);
        assert!(child.wait().await.unwrap().success());
    })
    .await
    .expect("probe callback did not finish");
    assert!(!root.path().join("local.codexreset.desktop/logs").exists());
}

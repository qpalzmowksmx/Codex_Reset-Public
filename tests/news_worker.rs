use std::time::Duration;
use tokio::{process::Command, time::timeout};

#[tokio::test]
async fn news_worker_reports_fetch_errors_without_starting_the_tray() {
    let home = tempfile::tempdir().unwrap();
    // An invalid If-None-Match header fails before any network request.
    let output = timeout(
        Duration::from_secs(10),
        Command::new(env!("CARGO_BIN_EXE_codex-reset"))
            .args(["--fetch-news", "invalid\netag"])
            .env("HOME", home.path())
            .env("LOCALAPPDATA", home.path())
            .env("XDG_STATE_HOME", home.path())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("news worker did not exit")
    .unwrap();
    assert!(output.status.success());
    let result: Result<serde_json::Value, String> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result.unwrap_err(), "공식 RSS 조회 실패");
    assert!(!home
        .path()
        .join("Library/Logs/local.codexreset.desktop")
        .exists());
    assert!(!home.path().join("local.codexreset.desktop/logs").exists());
}

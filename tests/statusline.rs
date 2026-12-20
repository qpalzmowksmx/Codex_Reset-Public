use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

fn collect(dir: &Path, command_id: Uuid, session_id: Uuid, payload: &[u8]) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_codex-reset"))
        .arg("--statusline")
        .arg(dir)
        .arg(command_id.to_string())
        .arg("--pass")
        .env_clear()
        .env("HOME", dir)
        .env("CODEX_RESET_CONNECTION", session_id.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(payload).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("status line helper did not exit");
        }
        thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn approved_session_reaches_the_real_collector_and_preserves_existing_command_input() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let connection = Uuid::new_v4();
    let private = dir.join("statusline");
    let folder = private.join(connection.to_string());
    fs::create_dir_all(&folder).unwrap();
    let key = [14u8; 32];
    let identity = ring::hmac::sign(
        &ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key),
        b"user@example.test",
    );
    fs::write(private.join("identity-key"), key).unwrap();
    fs::write(
        folder.join("binding.json"),
        json!({"product":"antigravity","profile_dir":null,"identity":identity.as_ref()})
            .to_string(),
    )
    .unwrap();
    fs::write(dir.join("accounts.json"),json!({"profiles":[{"id":Uuid::new_v4(),"product":"antigravity","alias":"QA","connection":connection,"bucket":null}],"pins":[]}).to_string()).unwrap();
    let data=br#"{"email":"user@example.test","version":"1.2.3","product":"antigravity","quota":{"gemini-weekly":{"remaining_fraction":0.29}},"conversation_title":"unused-private-data"}"#;
    let ignored = collect(dir, connection, Uuid::new_v4(), data);
    assert!(ignored.status.success());
    assert_eq!(ignored.stdout, data);
    let path = folder.join("quota.json");
    assert!(!path.exists());
    let accepted = collect(dir, connection, connection, data);
    assert!(accepted.status.success());
    assert_eq!(accepted.stdout, data);
    assert!(accepted.stderr.is_empty());
    let raw = fs::read_to_string(path).unwrap();
    assert!(!raw.contains("user@example.test"));
    assert!(!raw.contains("unused-private-data"));
    let saved: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(saved["buckets"]["gemini-weekly"]["percent"], 29.0);
    assert!(!dir.join("Library/Logs").exists());
}

#[test]
fn direct_cli_profile_accepts_antigravity_cli_statusline_with_prerelease_version() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let connection = Uuid::new_v4();
    let private = dir.join("statusline");
    let folder = private.join(connection.to_string());
    fs::create_dir_all(&folder).unwrap();
    let key = [21u8; 32];
    let identity = ring::hmac::sign(
        &ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key),
        b"hybrid@example.test",
    );
    fs::write(private.join("identity-key"), key).unwrap();
    fs::write(
        folder.join("binding.json"),
        json!({"product":"antigravity","profile_dir":null,"identity":identity.as_ref()})
            .to_string(),
    )
    .unwrap();
    fs::write(
        dir.join("accounts.json"),
        json!({
            "profiles": [{
                "id": Uuid::new_v4(),
                "product": "antigravity",
                "alias": "Hybrid",
                "connection": connection,
                "bucket": null,
                "googleMode": "directCli"
            }],
            "pins": []
        })
        .to_string(),
    )
    .unwrap();
    let data = br#"{"email":"hybrid@example.test","version":"1.5.0-rc.1","product":"antigravity-cli","quota":{"google-gemini-5h":{"remaining_fraction":0.61,"reset_time":"2099-01-01T00:00:00Z"},"3p-weekly":{"remaining_fraction":1.0}}}"#;
    let accepted = collect(dir, connection, connection, data);
    assert!(accepted.status.success());
    assert_eq!(accepted.stdout, data);
    let raw = fs::read_to_string(folder.join("quota.json")).unwrap();
    assert!(!raw.contains("hybrid@example.test"));
    let saved: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(saved["version"], "1.5.0-rc.1");
    assert_eq!(saved["buckets"]["google-gemini-5h"]["percent"], 61.0);
    assert_eq!(saved["buckets"]["3p-weekly"]["percent"], 100.0);
    assert_eq!(saved["initial_gemini_choices"], json!(["google-gemini-5h"]));
}

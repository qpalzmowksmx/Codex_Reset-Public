use serde_json::{json, Value};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const LIMIT: u64 = 256 * 1024;
static SERIAL: Mutex<()> = Mutex::new(());
static RUN: OnceLock<String> = OnceLock::new();

pub fn folder() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    return Some(
        PathBuf::from(std::env::var_os("HOME")?).join("Library/Logs/local.codexreset.desktop"),
    );
    #[cfg(target_os = "windows")]
    return Some(
        PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("local.codexreset.desktop/logs"),
    );
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    Some(
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/state")))?
            .join("local.codexreset.desktop/logs"),
    )
}

fn append(dir: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    let path = dir.join("startup.jsonl");
    if fs::metadata(&path).is_ok_and(|m| m.len() + bytes.len() as u64 > LIMIT) {
        let prev = dir.join("startup.1.jsonl");
        if prev.exists() {
            let oldest = dir.join("startup.2.jsonl");
            if oldest.exists() {
                fs::remove_file(&oldest)?;
            }
            fs::rename(&prev, oldest)?;
        }
        fs::rename(&path, prev)?;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(bytes)
}

fn record(stage: &'static str, result: &'static str, details: Value) {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let now = chrono::Utc::now();
    let id = RUN.get_or_init(|| format!("{}-{}", std::process::id(), now.timestamp_micros()));
    let mut line = json!({"time":now.to_rfc3339(),"run":id,"pid":std::process::id(),
        "version":VERSION,"build":VERSION,"stage":stage,"result":result});
    if !details.is_null() {
        line["details"] = details;
    }
    let mut bytes = line.to_string().into_bytes();
    bytes.push(b'\n');
    if !folder().is_some_and(|dir| append(&dir, &bytes).is_ok()) {
        #[cfg(target_os = "macos")]
        {
            use std::ffi::{c_char, CString};
            extern "C" {
                fn quota_log_fallback(stage: *const c_char, result: *const c_char);
            }
            let stage = CString::new(stage).unwrap();
            let result = CString::new(result).unwrap();
            unsafe {
                quota_log_fallback(stage.as_ptr(), result.as_ptr());
            }
        }
        #[cfg(not(target_os = "macos"))]
        eprintln!("{stage}: {result}");
    }
}

pub fn event(stage: &'static str, result: &'static str) {
    record(stage, result, Value::Null);
}

pub fn start() {
    let path = std::env::current_exe().unwrap_or_default();
    let location = if path.starts_with("/Applications") {
        "Applications"
    } else if path.starts_with("/Volumes") {
        "volume"
    } else if path.components().any(|p| p.as_os_str() == "target") {
        "development"
    } else {
        "other"
    };
    record("start", "ok", json!({"location":location}));
}

#[cfg(target_os = "macos")]
pub extern "C" fn displays() {
    extern "C" {
        fn quota_display_summary(count: *mut u32, location: *mut u32);
    }
    let (mut count, mut location) = (0, 0);
    unsafe {
        quota_display_summary(&mut count, &mut location);
    }
    let location = match location {
        1 => "primary",
        2 => "secondary",
        3 => "both",
        _ => "unknown",
    };
    record(
        "display",
        "observed",
        json!({"count":count,"statusLayer":location}),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keeps_two_private_previous_files() {
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path().join("logs");
        for n in 0..4 {
            append(&dir, &vec![n; LIMIT as usize]).unwrap();
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
        for (path, n) in [
            ("startup.jsonl", 3),
            ("startup.1.jsonl", 2),
            ("startup.2.jsonl", 1),
        ] {
            assert_eq!(fs::read(dir.join(path)).unwrap()[0], n);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(dir.join(path)).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
    }
}

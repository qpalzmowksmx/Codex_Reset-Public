use crate::{
    account::{Row, View},
    registry::{Product, Registry},
    storage,
};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use rust_decimal::{prelude::ToPrimitive, Decimal};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use uuid::Uuid;

const RECONNECT: &str = "계정 신원 확인 실패 · 재연결 필요";
const WAIT: &str = "공식 도구의 사용량 대기";
const FAILURE: &str = "상태줄 조회 실패";
#[derive(Serialize, Deserialize)]
struct Binding {
    product: Product,
    profile_dir: Option<PathBuf>,
    identity: Vec<u8>,
}
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    confirmed_windows: BTreeSet<String>,
    #[serde(default)]
    pub from_statusline: bool,
    #[serde(default)]
    initial_gemini_choices: Option<Vec<String>>,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub cached: bool,
    pub revoked: bool,
    failed: bool,
    active: BTreeSet<String>,
    buckets: BTreeMap<String, Observation>,
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Observation {
    percent: Option<f64>,
    reset: Option<i64>,
    received: i64,
}
fn root(dir: &Path) -> PathBuf {
    dir.join("statusline")
}
fn folder(dir: &Path, id: Uuid) -> PathBuf {
    root(dir).join(id.to_string())
}
fn binding(dir: &Path, id: Uuid) -> Result<Binding, String> {
    let file = File::open(folder(dir, id).join("binding.json")).map_err(|_| RECONNECT)?;
    serde_json::from_reader(file).map_err(|_| RECONNECT.into())
}

#[cfg(target_os = "macos")]
pub fn binding_matches(dir: &Path, id: Uuid, digest: &[u8]) -> Result<bool, String> {
    let binding = binding(dir, id)?;
    Ok(binding.product == Product::Antigravity && binding.identity == digest)
}
pub fn profile_dir(dir: &Path, id: Uuid) -> Option<PathBuf> {
    binding(dir, id).ok()?.profile_dir
}
pub fn watch_dir(dir: &Path) -> std::io::Result<PathBuf> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    let path = root(dir);
    builder.create(&path)?;
    Ok(path)
}
fn lock(path: &Path) -> Result<File, String> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|_| FAILURE)?;
    file.lock().map_err(|_| FAILURE)?;
    Ok(file)
}
pub(crate) fn digest(dir: &Path, email: &str, create: bool) -> Result<Vec<u8>, String> {
    if create {
        watch_dir(dir).map_err(|_| FAILURE)?;
    }
    let path = root(dir).join("identity-key");
    let _guard = lock(&root(dir).join("identity.lock"))?;
    let key = match fs::read(&path) {
        Ok(bytes) if bytes.len() == 32 => bytes,
        Err(e) if create && e.kind() == std::io::ErrorKind::NotFound => {
            let mut bytes = vec![0; 32];
            SystemRandom::new().fill(&mut bytes).map_err(|_| FAILURE)?;
            let mut tmp = tempfile::NamedTempFile::new_in(root(dir)).map_err(|_| FAILURE)?;
            tmp.write_all(&bytes)
                .and_then(|_| tmp.as_file().sync_all())
                .map_err(|_| FAILURE)?;
            tmp.persist(path).map_err(|_| FAILURE)?;
            bytes
        }
        _ => return Err(RECONNECT.into()),
    };
    let email = email.trim().to_lowercase();
    if !email.contains('@') || email.len() > 320 || email.chars().any(char::is_whitespace) {
        return Err(RECONNECT.into());
    }
    Ok(
        hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &key), email.as_bytes())
            .as_ref()
            .to_vec(),
    )
}
fn subscription_identity(v: &Value) -> Option<&str> {
    if v["loggedIn"] != true
        || v["authMethod"] != "claude.ai"
        || !matches!(
            v["subscriptionType"]
                .as_str()
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("pro" | "max" | "ultra" | "team" | "enterprise")
        )
    {
        return None;
    }
    v["email"].as_str()
}
#[cfg(not(windows))]
fn claude_binary() -> Option<PathBuf> {
    let mut paths = vec![
        PathBuf::from("/opt/homebrew/bin/claude"),
        PathBuf::from("/usr/local/bin/claude"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        paths.insert(0, PathBuf::from(home).join(".local/bin/claude"));
    }
    paths.into_iter().find(|p| p.is_file())
}

#[cfg(windows)]
pub(crate) fn claude_binary() -> Option<PathBuf> {
    let mut directories = Vec::new();
    if let Some(home) = std::env::var_os("USERPROFILE") {
        directories.push(PathBuf::from(home).join(".local").join("bin"));
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        directories.push(PathBuf::from(appdata).join("npm"));
    }
    if let Some(path) = std::env::var_os("PATH") {
        directories.extend(std::env::split_paths(&path).filter(|path| path.is_absolute()));
    }
    directories
        .iter()
        .flat_map(|dir| ["claude.exe", "claude.cmd"].map(|name| dir.join(name)))
        .find(|path| path.is_file())
}

async fn claude_identity(profile: &Path, session_environment: bool) -> Result<String, String> {
    let binary = claude_binary().ok_or("공식 Claude CLI를 찾을 수 없습니다.")?;
    let mut cmd = tokio::process::Command::new(binary);
    if !session_environment {
        cmd.env_clear();
    }
    cmd.args(["auth", "status"])
        .env("CLAUDE_CONFIG_DIR", profile)
        .current_dir(profile)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for key in [
        "HOME",
        "PATH",
        "TMPDIR",
        "SystemRoot",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "COMSPEC",
        "PATHEXT",
        "TEMP",
        "TMP",
    ] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    #[cfg(windows)]
    cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    // The Windows npm launcher may need a cold Node.js start.
    let deadline = Duration::from_secs(if cfg!(windows) { 10 } else { 4 });
    let out = tokio::time::timeout(deadline, cmd.output())
        .await
        .map_err(|_| FAILURE)?
        .map_err(|_| FAILURE)?;
    let value: Value = serde_json::from_slice(&out.stdout).map_err(|_| RECONNECT)?;
    if !out.status.success()
        || value["configDirectory"]
            .as_str()
            .is_some_and(|path| Path::new(path).canonicalize().ok().as_deref() != Some(profile))
    {
        return Err(RECONNECT.into());
    }
    subscription_identity(&value)
        .map(str::to_owned)
        .ok_or_else(|| RECONNECT.into())
}
pub async fn bind(
    dir: &Path,
    product: Product,
    profile: Option<PathBuf>,
    email: Option<String>,
) -> Result<Uuid, String> {
    watch_dir(dir).map_err(|_| FAILURE)?;
    let profile = profile
        .filter(|_| product == Product::Claude)
        .filter(|p| p.is_absolute())
        .and_then(|p| p.canonicalize().ok());
    let email = match product {
        Product::Claude => {
            let p = profile
                .as_deref()
                .filter(|p| p.is_absolute() && p.is_dir())
                .ok_or("공식 프로필 디렉터리의 절대 경로가 필요합니다.")?;
            claude_identity(p, false).await?
        }
        Product::Antigravity => email.ok_or(RECONNECT)?,
        _ => return Err("상태줄 연결 대상이 아닙니다.".into()),
    };
    let binding = Binding {
        product,
        profile_dir: profile,
        identity: digest(dir, &email, true)?,
    };
    let id = Uuid::new_v4();
    save_binding(dir, id, &binding)?;
    Ok(id)
}
pub fn bind_digest(dir: &Path, product: Product, identity: Vec<u8>) -> Result<Uuid, String> {
    watch_dir(dir).map_err(|_| FAILURE)?;
    if identity.len() != 32 {
        return Err(RECONNECT.into());
    }
    let id = Uuid::new_v4();
    let binding = Binding {
        product,
        profile_dir: None,
        identity,
    };
    save_binding(dir, id, &binding)?;
    Ok(id)
}
fn save_binding(dir: &Path, id: Uuid, binding: &Binding) -> Result<(), String> {
    let folder = folder(dir, id);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&folder)
            .map_err(|_| FAILURE)?;
    }
    #[cfg(not(unix))]
    fs::create_dir(&folder).map_err(|_| FAILURE)?;
    storage::save(&folder.join("binding.json"), binding).map_err(|_| FAILURE.into())
}
pub(crate) fn valid_version(s: &str) -> bool {
    s.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && s.len() < 64
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'+'))
}
pub fn valid_bucket_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 96
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}
pub fn is_third_party_bucket(s: &str) -> bool {
    s.split(['-', '_', '.']).any(|seg| {
        matches!(
            seg.to_ascii_lowercase().as_str(),
            "3p" | "thirdparty" | "claude" | "anthropic" | "gpt" | "openai" | "oss" | "partner"
        )
    })
}
pub fn selectable_antigravity_bucket(s: &str) -> bool {
    valid_bucket_id(s) && !is_third_party_bucket(s)
}
pub fn gemini_bucket(s: &str) -> bool {
    selectable_antigravity_bucket(s)
        && s.split(['-', '_', '.'])
            .any(|seg| seg.eq_ignore_ascii_case("gemini"))
}
pub fn official_reset_optional(product: Product, row: &Row) -> bool {
    product == Product::Antigravity
        && row.remaining == Some(100.0)
        && (row.name.eq_ignore_ascii_case("gemini-5h")
            || row.name.eq_ignore_ascii_case("gemini_5h"))
}
pub(crate) fn quota(v: &Value, product: Product) -> BTreeMap<String, (Option<f64>, Option<i64>)> {
    let mut out = BTreeMap::new();
    match product {
        Product::Claude => {
            for name in ["five_hour", "seven_day"] {
                if let Some(bucket) = v["rate_limits"].get(name).filter(|b| b.is_object()) {
                    out.insert(
                        name.into(),
                        (
                            decimal_ratio(&bucket["used_percentage"], Decimal::ONE_HUNDRED)
                                .and_then(|n| (Decimal::ONE_HUNDRED - n).to_f64()),
                            bucket["resets_at"].as_i64(),
                        ),
                    );
                }
            }
        }
        Product::Antigravity => {
            if let Some(buckets) = v["quota"].as_object() {
                for (name, b) in buckets.iter().filter(|(k, _)| valid_bucket_id(k)).take(128) {
                    let fraction = decimal_ratio(&b["remaining_fraction"], Decimal::ONE)
                        .filter(|_| matches!(b.get("disabled"), None | Some(Value::Bool(false))));
                    let reset = crate::google_antigravity::parse_reset_value(&b["reset_time"]);
                    out.insert(
                        name.clone(),
                        (
                            fraction.and_then(|n| (n * Decimal::ONE_HUNDRED).to_f64()),
                            reset,
                        ),
                    );
                }
            }
        }
        _ => (),
    }
    out
}
fn decimal_ratio(value: &Value, max: Decimal) -> Option<Decimal> {
    let n = value.as_number()?.to_string().parse::<Decimal>().ok()?;
    (Decimal::ZERO..=max).contains(&n).then_some(n)
}
impl Snapshot {
    #[cfg(any(target_os = "macos", windows, test))]
    pub fn confirms_window(&self, version: &str, row: &Row, checked: Option<i64>) -> bool {
        !self.cached
            && !self.revoked
            && self.from_statusline
            && self.version == version
            && self.confirmed_windows.contains(&row.name)
            && self.buckets.get(&row.name).is_some_and(|obs| {
                Some(obs.received) == checked
                    && obs.percent == row.remaining
                    && obs.reset == row.reset
            })
    }

    pub fn from_report(report: &crate::google_antigravity::ParsedUsage, now: i64) -> Self {
        let mut snapshot = Self {
            from_statusline: report.from_statusline,
            confirmed_windows: report.confirmed_windows.clone(),
            ..Self::default()
        };
        snapshot.observe_direct(&report.version, &report.buckets, report.cached, now);
        snapshot
    }

    fn observe(&mut self, product: Product, v: &Value, now: i64) {
        self.failed = false;
        self.cached = false;
        self.version = v["version"]
            .as_str()
            .filter(|s| valid_version(s))
            .unwrap_or("")
            .into();
        self.active.clear();
        for (name, (percent, reset)) in quota(v, product) {
            self.active.insert(name.clone());
            let record = self.buckets.entry(name).or_insert(Observation {
                percent,
                reset,
                received: now,
            });
            if (record.percent, record.reset) != (percent, reset) {
                *record = Observation {
                    percent,
                    reset,
                    received: now,
                };
            }
        }
        self.record_initial_gemini_choices(product, now);
    }

    pub fn observe_direct(
        &mut self,
        version: &str,
        parsed: &BTreeMap<String, (Option<f64>, Option<i64>)>,
        cached: bool,
        now: i64,
    ) {
        self.failed = false;
        self.cached = cached;
        self.version = if valid_version(version) {
            version.to_owned()
        } else {
            String::new()
        };
        self.active.clear();
        for (name, &(percent, reset)) in parsed {
            if !valid_bucket_id(name) {
                continue;
            }
            self.active.insert(name.clone());
            let record = self.buckets.entry(name.clone()).or_insert(Observation {
                percent,
                reset,
                received: now,
            });
            // A completed active poll is a new observation even when its
            // account-bound values came via the temporary status line.
            if !cached || (record.percent, record.reset) != (percent, reset) {
                *record = Observation {
                    percent,
                    reset,
                    received: now,
                };
            }
        }
        self.record_initial_gemini_choices(Product::Antigravity, now);
    }

    fn record_initial_gemini_choices(&mut self, product: Product, now: i64) {
        if product == Product::Antigravity && self.initial_gemini_choices.is_none() {
            let names: Vec<_> = self
                .active
                .iter()
                .filter(|k| gemini_bucket(k))
                .filter(|k| {
                    let o = &self.buckets[*k];
                    o.percent.is_some() && o.reset.is_none_or(|t| t > now)
                })
                .cloned()
                .collect();
            if !names.is_empty() {
                self.initial_gemini_choices = Some(names);
            }
        }
    }

    pub fn view(&self, product: Product, bucket: Option<&str>, now: i64) -> View {
        let mut view = View {
            status: WAIT.into(),
            ..Default::default()
        };
        if self.revoked || self.failed {
            view.status = if self.revoked { RECONNECT } else { FAILURE }.into();
            return view;
        }
        for name in &self.active {
            let Some(obs) = self.buckets.get(name) else {
                continue;
            };
            let fresh = now >= obs.received
                && now < obs.received.saturating_add(900)
                && obs.reset.is_none_or(|t| t > now);
            let slot = if product == Product::Antigravity && is_third_party_bucket(name) {
                "thirdParty"
            } else {
                "statusLine"
            };
            view.rows.push(Row {
                name: name.clone(),
                slot: slot.into(),
                remaining: obs.percent.filter(|_| fresh),
                minutes: None,
                reset: obs.reset,
                representative: false,
            });
        }
        let mut valid = view
            .rows
            .iter()
            .filter(|r| r.remaining.is_some() && r.slot != "thirdParty");
        let first = valid.next();
        let selected = match product {
            Product::Claude => first.map(|r| r.name.as_str()),
            _ => bucket
                .filter(|b| selectable_antigravity_bucket(b))
                .or_else(|| {
                    self.initial_gemini_choices
                        .as_deref()
                        .and_then(|choices| match choices {
                            [single] => Some(single.as_str()),
                            _ => None,
                        })
                }),
        }
        .map(str::to_owned);
        if let Some(row) = view
            .rows
            .iter_mut()
            .find(|r| r.slot != "thirdParty" && Some(&r.name) == selected.as_ref())
        {
            row.representative = true;
        }
        view.checked = selected
            .as_ref()
            .and_then(|s| self.buckets.get(s))
            .or_else(|| {
                self.active
                    .iter()
                    .filter(|k| !is_third_party_bucket(k))
                    .filter_map(|k| self.buckets.get(k))
                    .max_by_key(|o| o.received)
            })
            .or_else(|| {
                self.active
                    .iter()
                    .filter_map(|k| self.buckets.get(k))
                    .max_by_key(|o| o.received)
            })
            .map(|o| o.received);
        if !view.rows.is_empty() {
            view.status = if view.remaining().is_some() {
                "로컬 QA · 공식 상태줄"
            } else if selected.is_none()
                && view
                    .rows
                    .iter()
                    .filter(|r| r.remaining.is_some() && r.slot != "thirdParty")
                    .count()
                    > 1
            {
                "대표 Gemini 한도를 선택해 주세요."
            } else {
                "사용량 미확인 · 만료 또는 비율 없음"
            }
            .into();
        }
        view
    }
    pub fn deadline(&self, now: i64) -> Option<i64> {
        self.active
            .iter()
            .filter_map(|k| self.buckets.get(k))
            .filter(|o| o.percent.is_some())
            .map(|o| {
                o.reset
                    .filter(|&t| t > 0)
                    .unwrap_or(i64::MAX)
                    .min(o.received.saturating_add(900))
            })
            .filter(|t| *t > now)
            .min()
    }
}
pub fn load(dir: &Path, id: Uuid) -> Result<Snapshot, String> {
    if !folder(dir, id).join("binding.json").is_file() {
        return Err(RECONNECT.into());
    }
    storage::load(&folder(dir, id).join("quota.json")).map_err(|_| FAILURE.into())
}
pub fn load_direct(dir: &Path, id: Uuid) -> Result<Snapshot, String> {
    if !folder(dir, id).join("binding.json").is_file() {
        return Err(RECONNECT.into());
    }
    storage::load(&folder(dir, id).join("direct.json")).map_err(|_| FAILURE.into())
}
pub fn ingest_direct(
    dir: &Path,
    id: Uuid,
    parsed: &crate::google_antigravity::ParsedUsage,
    now: i64,
) -> Result<Snapshot, String> {
    let folder = folder(dir, id);
    let _guard = lock(&folder.join("collector.lock"))?;
    let b = binding(dir, id)?;
    if b.product != Product::Antigravity {
        return Err(RECONNECT.into());
    }
    let mut snap = load_direct(dir, id)?;
    if snap.revoked {
        return Err(RECONNECT.into());
    }
    let candidate = digest(dir, &parsed.email, false)?;
    if b.identity != candidate {
        snap.revoked = true;
    } else {
        snap.from_statusline = parsed.from_statusline;
        snap.confirmed_windows.clone_from(&parsed.confirmed_windows);
        snap.observe_direct(&parsed.version, &parsed.buckets, parsed.cached, now);
    }
    storage::save(&folder.join("direct.json"), &snap).map_err(|_| FAILURE)?;
    Ok(snap)
}
pub fn merged_antigravity_view(
    direct: Option<&Snapshot>,
    statusline: Option<&Snapshot>,
    bucket: Option<&str>,
    now: i64,
) -> (View, Option<(&'static str, String, String)>) {
    if direct.is_some_and(|s| s.revoked) || statusline.is_some_and(|s| s.revoked) {
        return (
            View {
                status: RECONNECT.into(),
                ..Default::default()
            },
            None,
        );
    }
    let names: BTreeSet<String> = direct
        .into_iter()
        .flat_map(|s| s.active.iter().cloned())
        .chain(
            statusline
                .into_iter()
                .flat_map(|s| s.active.iter().cloned()),
        )
        .collect();
    if names.is_empty() {
        let status = if direct.is_some_and(|s| s.failed) || statusline.is_some_and(|s| s.failed) {
            FAILURE
        } else {
            WAIT
        };
        return (
            View {
                status: status.into(),
                signed_in: direct.is_some(),
                ..Default::default()
            },
            None,
        );
    }

    let mut view = View {
        status: WAIT.into(),
        signed_in: direct.is_some(),
        ..Default::default()
    };
    // Track per-bucket metadata: (received, source_key, version, cached)
    let mut meta: BTreeMap<String, (i64, &'static str, String, bool)> = BTreeMap::new();
    for name in &names {
        let d_obs = direct.filter(|s| s.active.contains(name)).and_then(|s| {
            s.buckets.get(name).map(|o| {
                (
                    o,
                    if s.from_statusline {
                        "statusline"
                    } else {
                        "agy-usage"
                    },
                    &s.version,
                    s.cached,
                )
            })
        });
        let s_obs = statusline
            .filter(|s| s.active.contains(name))
            .and_then(|s| {
                s.buckets
                    .get(name)
                    .map(|o| (o, "statusline", &s.version, s.cached))
            });
        let chosen = match (d_obs, s_obs) {
            (Some(d), Some(s)) => {
                if s.0.received > d.0.received {
                    s
                } else {
                    d
                }
            }
            (Some(d), None) => d,
            (None, Some(s)) => s,
            (None, None) => continue,
        };
        let (obs, source_key, ver, cached) = chosen;
        // Older snapshots stored the CLI's "no reset" sentinel as Unix epoch.
        let reset = obs.reset.filter(|&t| t > 0);
        let fresh = now >= obs.received
            && now < obs.received.saturating_add(900)
            && reset.is_none_or(|t| t > now);
        let slot = if is_third_party_bucket(name) {
            "thirdParty"
        } else if source_key == "agy-usage" {
            "agyUsage"
        } else {
            "statusLine"
        };
        view.rows.push(Row {
            name: name.clone(),
            slot: slot.into(),
            remaining: obs.percent.filter(|_| fresh),
            minutes: None,
            reset,
            representative: false,
        });
        meta.insert(
            name.clone(),
            (obs.received, source_key, ver.clone(), cached),
        );
    }

    let choices_source = match (direct, statusline) {
        (Some(d), Some(s)) => {
            let d_max = d
                .active
                .iter()
                .filter_map(|k| d.buckets.get(k))
                .map(|o| o.received)
                .max();
            let s_max = s
                .active
                .iter()
                .filter_map(|k| s.buckets.get(k))
                .map(|o| o.received)
                .max();
            if s_max > d_max {
                s.initial_gemini_choices
                    .as_deref()
                    .or(d.initial_gemini_choices.as_deref())
            } else {
                d.initial_gemini_choices
                    .as_deref()
                    .or(s.initial_gemini_choices.as_deref())
            }
        }
        (Some(d), None) => d.initial_gemini_choices.as_deref(),
        (None, Some(s)) => s.initial_gemini_choices.as_deref(),
        (None, None) => None,
    };

    let selected = bucket
        .filter(|b| selectable_antigravity_bucket(b))
        .or_else(|| {
            choices_source.and_then(|choices| match choices {
                [single] => Some(single.as_str()),
                _ => None,
            })
        })
        .map(str::to_owned);

    let mut rep_meta = None;
    if let Some(row) = view
        .rows
        .iter_mut()
        .find(|r| r.slot != "thirdParty" && Some(&r.name) == selected.as_ref())
    {
        row.representative = true;
        if let Some((rec, src, ver, cached)) = meta.get(&row.name) {
            rep_meta = Some((row.clone(), *rec, *src, ver.clone(), *cached));
        }
    }

    view.checked = rep_meta
        .as_ref()
        .map(|(_, rec, _, _, _)| *rec)
        .or_else(|| {
            meta.iter()
                .filter(|(k, _)| !is_third_party_bucket(k))
                .map(|(_, (rec, _, _, _))| *rec)
                .max()
        })
        .or_else(|| meta.values().map(|(rec, _, _, _)| *rec).max());

    let qa_candidate = rep_meta.as_ref().and_then(|(row, _, src, ver, cached)| {
        (!cached
            && !ver.is_empty()
            && row.remaining.is_some()
            && (row.reset.is_some() || official_reset_optional(Product::Antigravity, row)))
        .then(|| (*src, ver.clone(), row.name.clone()))
    });

    if let Some((ref row, _, src, _, cached)) = rep_meta {
        if row.remaining.is_some() {
            view.status = if cached {
                "캐시된 응답 · 대조 보류".into()
            } else if src == "agy-usage" {
                "로컬 QA · 공식 agy /usage".into()
            } else {
                "로컬 QA · 공식 상태줄".into()
            };
        } else {
            view.status = "사용량 미확인 · 만료 또는 비율 없음".into();
        }
    } else if selected.is_none()
        && view
            .rows
            .iter()
            .filter(|r| r.remaining.is_some() && r.slot != "thirdParty")
            .count()
            > 1
    {
        view.status = "대표 Gemini 한도를 선택해 주세요.".into();
    } else {
        view.status = "사용량 미확인 · 만료 또는 비율 없음".into();
    }

    (view, qa_candidate)
}
async fn ingest(dir: &Path, id: Uuid, input: &[u8]) -> Result<(), String> {
    let approved = || -> Result<(), String> {
        Registry::load(dir)?
            .profiles
            .iter()
            .any(|p| p.connection == Some(id))
            .then_some(())
            .ok_or(RECONNECT.into())
    };
    approved()?;
    let folder = folder(dir, id);
    let _guard = lock(&folder.join("collector.lock"))?;
    approved()?;
    let b = binding(dir, id)?;
    let mut snap = load(dir, id)?;
    if snap.revoked {
        return Err(RECONNECT.into());
    }
    let old = snap.clone();
    let data = serde_json::from_slice::<Value>(input);
    if let Ok(v) = data {
        let email = match b.product {
            Product::Antigravity
                if matches!(
                    v["product"].as_str(),
                    Some("antigravity" | "antigravity-cli")
                ) || (v.get("product").is_none()
                    && v.get("quota").is_some_and(Value::is_object)
                    && v.get("rate_limits").is_none()) =>
            {
                v["email"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or(RECONNECT.to_string())
            }
            Product::Claude
                if b.profile_dir.as_deref()
                    == std::env::var_os("CLAUDE_CONFIG_DIR")
                        .map(PathBuf::from)
                        .and_then(|p| p.canonicalize().ok())
                        .as_deref() =>
            {
                claude_identity(b.profile_dir.as_deref().ok_or(RECONNECT)?, true).await
            }
            _ => Err(RECONNECT.into()),
        };
        if email.and_then(|s| digest(dir, &s, false)).ok().as_ref() != Some(&b.identity) {
            snap.revoked = true
        } else {
            snap.observe(b.product, &v, chrono::Utc::now().timestamp())
        }
    } else {
        snap.failed = true
    }
    if snap != old {
        approved()?;
        storage::save(&folder.join("quota.json"), &snap).map_err(|_| FAILURE)?;
    }
    Ok(())
}
// Invoked before Tauri so a status line never creates a window or starts a scheduler.
pub fn helper_entry() -> bool {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--statusline")) {
        return false;
    }
    let dir = args.next().map(PathBuf::from);
    let id = args.next().and_then(|s| s.to_str()?.parse::<Uuid>().ok());
    let mut bytes = Vec::new();
    if std::io::stdin()
        .take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return true;
    }
    if args.next().as_deref() == Some(std::ffi::OsStr::new("--pass")) {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(&bytes);
        let _ = std::io::copy(&mut std::io::stdin(), &mut stdout);
    }
    if let (Some(dir), Some(id)) = (dir, id) {
        if std::env::var("CODEX_RESET_CONNECTION").ok().as_deref() == Some(&id.to_string()) {
            if bytes.len() > 1024 * 1024 {
                bytes.clear();
            }
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| FAILURE.to_owned())
                .and_then(|runtime| runtime.block_on(ingest(&dir, id, &bytes)));
            if result.is_err() {
                std::process::exit(1);
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Edit;
    use serde_json::json;

    #[cfg(windows)]
    #[test]
    fn claude_identity_passes_a_unicode_profile_as_one_path() {
        const ROOT: &str = "CODEX_RESET_TEST_CLAUDE_ROOT";
        if let Some(root) = std::env::var_os(ROOT) {
            let profile = PathBuf::from(root)
                .join("한글 profile")
                .canonicalize()
                .unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            assert_eq!(
                runtime.block_on(claude_identity(&profile, false)).unwrap(),
                "claude@example.test"
            );
            return;
        }

        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let bin = home.join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir(home.join("한글 profile")).unwrap();
        let fixture = crate::google_antigravity::powershell_command(
            r#"[Console]::OutputEncoding=[Text.Encoding]::UTF8;
               if (!(Test-Path -LiteralPath $env:CLAUDE_CONFIG_DIR -PathType Container) -or
                   !($env:CLAUDE_CONFIG_DIR.EndsWith('한글 profile'))) { exit 2 };
               @{loggedIn=$true;authMethod='claude.ai';subscriptionType='pro';
                 email='claude@example.test';configDirectory=$env:CLAUDE_CONFIG_DIR} | ConvertTo-Json -Compress"#,
        );
        fs::write(
            bin.join("claude.cmd"),
            format!("@echo off\r\nif not \"%*\"==\"auth status\" exit /b 2\r\n{fixture}\r\n"),
        )
        .unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "provider::tests::claude_identity_passes_a_unicode_profile_as_one_path",
            ])
            .env(ROOT, home)
            .env("USERPROFILE", home)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
    }

    #[cfg(unix)]
    #[test]
    fn scoped_claude_identity_command_isolated() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "QUOTA_TEST_ISOLATED_CLAUDE";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            let profile = root.join("profile").canonicalize().unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async{
                let email=claude_identity(&profile,false).await.unwrap();
                assert_eq!(email,"first@example.test");
                let id=bind(&root,Product::Claude,Some(profile.clone()),None).await.unwrap();
                let mut registry=Registry::default();
                registry.apply(Edit::Add{product:Product::Claude,alias:"test".into()}).unwrap();
                registry.profiles[1].connection=Some(id);registry.save(&root).unwrap();
                let data=br#"{"version":"2.1.300","rate_limits":{"five_hour":{"used_percentage":51.8,"resets_at":4102444800}}}"#;
                ingest(&root,id,data).await.unwrap();
                let view=load(&root,id).unwrap().view(Product::Claude,None,chrono::Utc::now().timestamp());
                assert_eq!(view.remaining(),Some(48.2));
                fs::write(profile.join("identity-fixture"),"next@example.test").unwrap();
                ingest(&root,id,data).await.unwrap();
                assert!(load(&root,id).unwrap().revoked);
            });
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let bin = root.join(".local/bin");
        let profile = root.join("profile");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir(&profile).unwrap();
        fs::write(profile.join("identity-fixture"), "first@example.test").unwrap();
        let cli = bin.join("claude");
        fs::write(&cli,br#"#!/bin/sh
[ "$#" = 2 ] && [ "$1" = auth ] && [ "$2" = status ] || exit 1
printf '{"loggedIn":true,"authMethod":"claude.ai","subscriptionType":"pro","email":"%s","configDirectory":"%s"}' "$(cat "$CLAUDE_CONFIG_DIR/identity-fixture")" "$CLAUDE_CONFIG_DIR"
"#).unwrap();
        fs::set_permissions(cli, fs::Permissions::from_mode(0o700)).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "provider::tests::scoped_claude_identity_command_isolated",
            ])
            .env_clear()
            .env(CHILD, &root)
            .env("HOME", &root)
            .env("PATH", "/usr/bin:/bin")
            .env("CLAUDE_CONFIG_DIR", &profile)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
    }

    #[test]
    fn claude_subscription_identity_and_quota_use_only_official_fields() {
        let mut auth = json!({"loggedIn":true,"authMethod":"claude.ai","subscriptionType":"Max","email":"a@example.test"});
        assert_eq!(subscription_identity(&auth), Some("a@example.test"));
        auth["subscriptionType"] = json!("Ultra");
        assert_eq!(subscription_identity(&auth), Some("a@example.test"));
        auth["authMethod"] = json!("api_key");
        assert!(subscription_identity(&auth).is_none());
        let mut s = Snapshot::default();
        let payload = json!({"context_window":{"remaining_percentage":100},"rate_limits":{
            "five_hour":{"used_percentage":100.2},"seven_day":{"used_percentage":99.75,"resets_at":1800}
        }});
        s.observe(Product::Claude, &payload, 1000);
        let v = s.view(Product::Claude, None, 1000);
        assert_eq!(v.remaining(), Some(0.25));
        assert_eq!(v.label(), "<1%");
        s.observe(Product::Claude, &payload, 1600);
        assert_eq!(s.view(Product::Claude, None, 1600).checked, Some(1000));
        assert_eq!(s.view(Product::Claude, None, 1800).label(), "—");
        let mut changed = payload;
        changed["rate_limits"]["five_hour"] = json!({"used_percentage":100});
        s.observe(Product::Claude, &changed, 1700);
        assert_eq!(s.view(Product::Claude, None, 1700).label(), "0%");
        assert_eq!(s.view(Product::Claude, None, 2600).label(), "—");
    }

    #[test]
    fn gemini_selection_does_not_drift_when_quota_fields_change() {
        let mut s = Snapshot::default();
        let mut v = json!({"quota":{
            "gemini-a":{"remaining_fraction":0.9378},"gemini-b":{"remaining_fraction":0.0},
            "gemini-disabled":{"remaining_fraction":1,"disabled":true},"gemini-count":{"remaining_amount":10},
            "other":{"remaining_fraction":1}
        }});
        s.observe(Product::Antigravity, &v, 1000);
        assert_eq!(s.view(Product::Antigravity, None, 1000).remaining(), None);
        assert_eq!(
            s.view(Product::Antigravity, Some("gemini-b"), 1000).label(),
            "0%"
        );
        let mut single = Snapshot::default();
        v["quota"].as_object_mut().unwrap().remove("gemini-b");
        single.observe(Product::Antigravity, &v, 1000);
        assert_eq!(single.view(Product::Antigravity, None, 1000).label(), "93%");
        v["quota"]["gemini-b"] = json!({"remaining_fraction":0.2});
        single.observe(Product::Antigravity, &v, 1600);
        assert_eq!(
            single.view(Product::Antigravity, None, 1600).checked,
            Some(1000)
        );
        assert_eq!(
            single.view(Product::Antigravity, None, 1900).remaining(),
            None
        );
    }
    #[tokio::test]
    async fn collector_rejects_wrong_identity_and_retired_connections_without_storing_payload() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut registry = Registry::default();
        registry
            .apply(Edit::Add {
                product: Product::Antigravity,
                alias: "test".into(),
            })
            .unwrap();
        let profile = registry.profiles.last().unwrap().id;
        let bind_email =
            |email: &str| bind(root, Product::Antigravity, None, Some(email.to_owned()));
        let a = bind_email("a@example.test").await.unwrap();
        registry.get_mut(profile).unwrap().connection = Some(a);
        registry.save(root).unwrap();
        let mut payload = json!({"product":"antigravity","version":"1.4.5","email":"a@example.test","conversation_title":"private-marker","quota":{"gemini-weekly":{"remaining_fraction":0.42,"reset_time":"2100-01-01T00:00:00Z"}}});
        ingest(root, a, &serde_json::to_vec(&payload).unwrap())
            .await
            .unwrap();
        let now = chrono::Utc::now().timestamp();
        assert_eq!(
            load(root, a)
                .unwrap()
                .view(Product::Antigravity, None, now)
                .label(),
            "42%"
        );
        let file = folder(root, a).join("quota.json");
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        ingest(root, a, &serde_json::to_vec(&payload).unwrap())
            .await
            .unwrap();
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), modified);
        for path in [
            file.clone(),
            folder(root, a).join("binding.json"),
            root.join("accounts.json"),
        ] {
            let contents = fs::read_to_string(path).unwrap();
            for secret in ["a@example.test", "private-marker", "conversation_title"] {
                assert!(!contents.contains(secret));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(file).unwrap().permissions().mode() & 0o077, 0);
            assert_eq!(
                fs::metadata(super::root(root))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o077,
                0
            );
        }
        payload["email"] = json!("b@example.test");
        ingest(root, a, &serde_json::to_vec(&payload).unwrap())
            .await
            .unwrap();
        assert!(load(root, a).unwrap().revoked);
        let b = bind_email("b@example.test").await.unwrap();
        assert_ne!(b, a);
        registry.get_mut(profile).unwrap().connection = Some(b);
        registry.save(root).unwrap();
        assert!(ingest(root, a, &serde_json::to_vec(&payload).unwrap())
            .await
            .is_err());
        assert!(load(root, b).unwrap().active.is_empty());
        ingest(root, b, &serde_json::to_vec(&payload).unwrap())
            .await
            .unwrap();
        assert!(!load(root, b).unwrap().revoked);
        registry.apply(Edit::Remove { id: profile }).unwrap();
        registry.save(root).unwrap();
        assert!(ingest(root, b, b"{}").await.is_err());
    }

    #[test]
    fn active_statusline_poll_keeps_verified_zero_fresh_until_polls_stop() {
        let payload = json!({"quota":{
            "gemini-5h":{"remaining_fraction":0,"reset_time":"2099-01-01T00:00:00Z"},
            "3p-5h":{"remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}
        }});
        let buckets = quota(&payload, Product::Antigravity);
        assert_eq!(buckets["3p-5h"], (Some(100.0), None));
        let mut snap = Snapshot {
            from_statusline: true,
            ..Default::default()
        };
        for now in [1000, 1300, 1600, 1900] {
            snap.observe_direct("1.5.25", &buckets, false, now);
        }
        let view_at = |now| merged_antigravity_view(Some(&snap), None, Some("gemini-5h"), now);
        let (view, qa) = view_at(2100);
        assert_eq!(view.label(), "0%");
        assert_eq!(view.checked, Some(1900));
        assert_eq!(
            qa,
            Some(("statusline", "1.5.25".into(), "gemini-5h".into()))
        );
        assert_eq!(view_at(2800).0.label(), "—");
    }

    #[test]
    fn antigravity_prerelease_version_3p_filtering_and_hybrid_merge_rules() {
        let mut status_snap = Snapshot::default();
        let payload = json!({
            "product": "antigravity-cli",
            "version": "1.5.0-beta.2+build4",
            "email": "user@example.test",
            "quota": {
                "google-gemini-5h": {"remaining_fraction": 0.45, "reset_time": "2099-01-01T05:00:00Z"},
                "3p-weekly": {"remaining_fraction": 0.90, "reset_time": "2099-01-04T00:00:00Z"}
            }
        });
        status_snap.observe(Product::Antigravity, &payload, 1000);
        assert_eq!(status_snap.version, "1.5.0-beta.2+build4");

        // Single Gemini bucket auto-selected; 3p bucket excluded from representative selection:
        let (v1, qa1) = merged_antigravity_view(None, Some(&status_snap), None, 1000);
        assert_eq!(v1.label(), "45%");
        assert_eq!(
            qa1,
            Some((
                "statusline",
                "1.5.0-beta.2+build4".into(),
                "google-gemini-5h".into()
            ))
        );
        assert!(v1
            .rows
            .iter()
            .any(|r| r.name == "3p-weekly" && r.slot == "thirdParty" && !r.representative));

        // Direct active poll at t=1700 with identical value refreshes timestamp when cached=false:
        let mut direct_snap = Snapshot::default();
        let mut direct_buckets = BTreeMap::new();
        direct_buckets.insert("google-gemini-5h".into(), (Some(45.0), Some(4_070_926_800)));
        direct_snap.observe_direct("1.5.0-beta.2+build4", &direct_buckets, false, 1000);
        direct_snap.observe_direct("1.5.0-beta.2+build4", &direct_buckets, false, 1700);
        let (v_fresh, qa_fresh) =
            merged_antigravity_view(Some(&direct_snap), Some(&status_snap), None, 2000);
        assert_eq!(v_fresh.label(), "45%");
        assert_eq!(
            qa_fresh,
            Some((
                "agy-usage",
                "1.5.0-beta.2+build4".into(),
                "google-gemini-5h".into()
            ))
        );

        // Cached direct poll blocks QA candidate approval and does not advance unchanged timestamp:
        let mut cached_snap = Snapshot::default();
        cached_snap.observe_direct("1.5.0-beta.2+build4", &direct_buckets, true, 1000);
        cached_snap.observe_direct("1.5.0-beta.2+build4", &direct_buckets, true, 1700);
        assert_eq!(cached_snap.buckets["google-gemini-5h"].received, 1000);
        let (_, qa_cached) = merged_antigravity_view(Some(&cached_snap), None, None, 1100);
        assert!(qa_cached.is_none());

        // Revocation in either source immediately revokes merged view:
        status_snap.revoked = true;
        let (v_revoked, qa_revoked) =
            merged_antigravity_view(Some(&direct_snap), Some(&status_snap), None, 1700);
        assert_eq!(v_revoked.label(), "—");
        assert!(qa_revoked.is_none());
    }
}

use notify::Watcher;
use refresh::{Account, Mode, Trigger};
#[cfg(target_os = "macos")]
use registry::GoogleReadHold;
use registry::{Edit, GoogleMode, Product, Profile, Registry};
use serde::Serialize;
use std::{
    collections::HashMap,
    path::PathBuf,
    time::{Duration, SystemTime},
};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::{oneshot, Mutex, Notify};
use uuid::Uuid;

const AGY_MIN_INTERVAL_SECS: u64 = 180;
const AGY_MANUAL_DEBOUNCE: Duration = Duration::from_secs(15);
#[cfg(not(target_os = "macos"))]
const INSTALL_CONFIRM_REQUIRED: &str = "INSTALL_CONFIRM_REQUIRED";

#[derive(Clone)]
struct PendingGoogleBind {
    masked_email: String,
    digest: Vec<u8>,
    snapshot: provider::Snapshot,
    #[cfg(target_os = "macos")]
    intent: MacGoogleBindIntent,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MacGoogleBindIntent {
    target: (GoogleMode, Option<Uuid>),
    owner: Option<(Uuid, Option<Uuid>)>,
    transfer: bool,
}

#[cfg(target_os = "macos")]
impl MacGoogleBindIntent {
    fn capture(registry: &Registry, id: Uuid, transfer: bool) -> Result<Self, String> {
        let p = registry.get(id)?;
        if p.product != Product::Antigravity {
            return Err("Google Antigravity 계정에서만 사용할 수 있습니다.".into());
        }
        let owner = registry
            .profiles
            .iter()
            .find(|other| other.google_mode == GoogleMode::DirectCli)
            .map(|other| (other.id, other.connection));
        if owner.is_some_and(|(owner, _)| owner != id) && !transfer {
            return Err("다른 Google 계정이 이미 직접 연결되어 있습니다.".into());
        }
        Ok(Self {
            target: (p.google_mode, p.connection),
            owner,
            transfer,
        })
    }
}

struct Accounts {
    registry: Registry,
    load_error: Option<String>,
    runtime: HashMap<Uuid, Account>,
    snapshots: HashMap<Uuid, Result<provider::Snapshot, String>>,
    direct_snapshots: HashMap<Uuid, Result<provider::Snapshot, String>>,
    pending_google: HashMap<Uuid, PendingGoogleBind>,
    manual_login_cmd: HashMap<Uuid, String>,
    mode: Mode,
}
struct Desktop {
    dir: PathBuf,
    accounts: Mutex<Accounts>,
    schedule_changed: Notify,
    #[cfg(target_os = "macos")]
    google_probe: std::sync::Arc<Mutex<()>>,
    #[cfg(not(target_os = "macos"))]
    google_login_check: Notify,
    rss_wake: Notify,
    news: news::News,
}
fn uses_runtime(p: &Profile) -> bool {
    p.product == Product::Codex
        || (p.product == Product::Antigravity && p.google_mode == GoogleMode::DirectCli)
}
fn new_runtime_account(p: &Profile, preferences: &std::path::Path) -> Account {
    if p.product == Product::Antigravity {
        let rt = Account::load_with_policy(preferences, AGY_MIN_INTERVAL_SECS, true);
        #[cfg(target_os = "macos")]
        let rt = {
            let mut rt = rt;
            if let Some(hold) = p.google_read_hold.filter(|h| h.waits_for_user()) {
                rt.mark_signed_out(hold.message().into());
            }
            rt
        };
        rt
    } else {
        Account::load(preferences)
    }
}
impl Desktop {
    fn new(dir: PathBuf) -> Self {
        google_antigravity::cleanup_temp_artifacts(&dir);
        let (registry, load_error) = match Registry::load(&dir) {
            Ok(r) => (r, None),
            Err(e) => (
                Registry {
                    profiles: vec![],
                    pins: vec![],
                },
                Some(e),
            ),
        };
        let preferences = dir.join("refresh-mode.json");
        let mode = Account::load(&preferences).mode;
        let runtime = registry
            .profiles
            .iter()
            .filter(|p| uses_runtime(p))
            .map(|p| (p.id, new_runtime_account(p, &preferences)))
            .collect();
        Self {
            accounts: Mutex::new(Accounts {
                registry,
                load_error,
                runtime,
                snapshots: HashMap::new(),
                direct_snapshots: HashMap::new(),
                pending_google: HashMap::new(),
                manual_login_cmd: HashMap::new(),
                mode,
            }),
            news: news::News::new(dir.clone()),
            dir,
            schedule_changed: Notify::new(),
            #[cfg(target_os = "macos")]
            google_probe: Default::default(),
            #[cfg(not(target_os = "macos"))]
            google_login_check: Notify::new(),
            rss_wake: Notify::new(),
        }
    }
}
impl Accounts {
    fn release_transient(&mut self, id: Option<Uuid>) {
        if let Some(target) = id {
            self.pending_google.remove(&target);
            self.manual_login_cmd.remove(&target);
        }
        self.pending_google.shrink_to_fit();
        self.manual_login_cmd.shrink_to_fit();
    }

    fn is_qa_matched(
        &self,
        p: &Profile,
        view: &account::View,
        qa: Option<&(&'static str, String, String)>,
    ) -> bool {
        let Some((src, ver, bucket)) = qa else {
            return false;
        };
        if (p.qa_match.as_ref() == Some(&(ver.clone(), bucket.clone()))
            && p.effective_qa_source() == Some(*src))
            || p.verified_windows
                .get(bucket)
                .is_some_and(|(v, s)| v == ver && s == src)
        {
            return true;
        }
        #[cfg(any(target_os = "macos", windows, test))]
        if p.product == Product::Antigravity
            && *src == "statusline"
            && p.effective_qa_source() == Some(*src)
            && p.qa_match.as_ref().is_some_and(|(v, _)| v == ver)
        {
            let snapshot = p
                .connection
                .and_then(|c| self.direct_snapshots.get(&c))
                .and_then(|s| s.as_ref().ok());
            return snapshot.is_some_and(|s| {
                view.rows.iter().any(|row| {
                    row.representative && row.name == *bucket && s.confirms_window(ver, row, view.checked)
                })
            });
        }
        #[cfg(not(any(target_os = "macos", windows, test)))]
        let _ = view;
        false
    }

    fn commit(&mut self, dir: &std::path::Path, mut next: Registry) -> Result<(), String> {
        if let Some(e) = &self.load_error {
            return Err(e.clone());
        }
        for p in &mut next.profiles {
            if p.connection.is_none()
                || self.registry.get(p.id).ok().and_then(|old| old.connection) != p.connection
            {
                p.verified_windows.clear();
                #[cfg(target_os = "macos")]
                {
                    p.google_read_hold = None;
                }
            }
        }
        next.save(dir)?;
        for (id, acc) in &mut self.runtime {
            let keep = next.get(*id).is_ok_and(uses_runtime);
            if !keep {
                if let Some(tx) = acc.cancel.take() {
                    let _ = tx.send(());
                }
            }
        }
        self.runtime
            .retain(|id, _| next.get(*id).is_ok_and(uses_runtime));
        self.pending_google.retain(|id, _pending| {
            #[cfg(target_os = "macos")]
            {
                let intent = _pending.intent;
                MacGoogleBindIntent::capture(&next, *id, intent.transfer)
                    .is_ok_and(|current| current == intent)
            }
            #[cfg(not(target_os = "macos"))]
            next.get(*id)
                .is_ok_and(|p| p.google_mode == GoogleMode::DirectCli)
        });
        self.manual_login_cmd.retain(|id, _| {
            next.get(*id)
                .is_ok_and(|p| p.google_mode == GoogleMode::DirectCli)
        });
        self.snapshots
            .retain(|id, _| next.profiles.iter().any(|p| p.connection == Some(*id)));
        self.direct_snapshots.retain(|id, _| {
            next.profiles
                .iter()
                .any(|p| p.google_mode == GoogleMode::DirectCli && p.connection == Some(*id))
        });
        self.release_transient(None);
        self.snapshots.shrink_to_fit();
        self.direct_snapshots.shrink_to_fit();

        let prefs = dir.join("refresh-mode.json");
        for p in next.profiles.iter().filter(|p| uses_runtime(p)) {
            let entry = self
                .runtime
                .entry(p.id)
                .or_insert_with(|| new_runtime_account(p, &prefs));
            entry.mode = self.mode;
        }
        self.registry = next;
        Ok(())
    }

    fn merged_view_and_qa(
        &self,
        p: &Profile,
        now: i64,
    ) -> (account::View, Option<(&'static str, String, String)>) {
        self.view_for_bucket(p, p.bucket.as_deref(), now)
    }

    fn view_for_bucket(
        &self,
        p: &Profile,
        bucket: Option<&str>,
        now: i64,
    ) -> (account::View, Option<(&'static str, String, String)>) {
        if p.product == Product::Codex {
            let view = self
                .runtime
                .get(&p.id)
                .map(|a| a.view.current(now))
                .unwrap_or_default();
            return (view, None);
        }
        if p.product == Product::Antigravity && p.google_mode == GoogleMode::DirectCli {
            if self.pending_google.contains_key(&p.id) {
                return (
                    account::View {
                        status:
                            "공식 CLI에 로그인된 계정을 확인했습니다. 아래에서 바로 연결해 주세요."
                                .into(),
                        ..Default::default()
                    },
                    None,
                );
            }
            if let Some(rt) = self.runtime.get(&p.id) {
                if rt.view.installing || rt.view.signing_in || rt.view.needs_identity {
                    return (rt.view.clone(), None);
                }
                #[cfg(not(target_os = "macos"))]
                if matches!(rt.last_result, Some("auth_required" | "not_installed")) {
                    return (rt.view.clone(), None);
                }
            }
            let Some(conn) = p.connection else {
                let status = self
                    .runtime
                    .get(&p.id)
                    .filter(|rt| !rt.view.status.is_empty() && rt.view.status != "확인 대기 중")
                    .map(|rt| rt.view.status.clone())
                    .unwrap_or_else(|| "Google 계정으로 로그인해 주세요.".into());
                let busy = self.runtime.get(&p.id).is_some_and(|rt| rt.view.busy);
                return (
                    account::View {
                        status,
                        busy,
                        ..Default::default()
                    },
                    None,
                );
            };
            let d_res = self.direct_snapshots.get(&conn);
            let s_res = self.snapshots.get(&conn);
            if let Some(Err(e)) = d_res {
                return (
                    account::View {
                        status: e.clone(),
                        ..Default::default()
                    },
                    None,
                );
            }
            let d_ok = d_res.and_then(|r| r.as_ref().ok());
            let s_ok = s_res.and_then(|r| r.as_ref().ok());
            let (mut merged, qa) = provider::merged_antigravity_view(d_ok, s_ok, bucket, now);
            if let Some(rt) = self.runtime.get(&p.id) {
                merged.busy = rt.view.busy;
                #[cfg(target_os = "macos")]
                if !merged.status.contains("재연결") {
                    if let Some(hold) = p.google_read_hold {
                        merged.status = hold.message().into();
                        merged.needs_identity = hold == GoogleReadHold::Identity;
                        return (merged, qa);
                    }
                    if matches!(rt.last_result, Some("timeout" | "offline")) {
                        merged.status = rt.view.status.clone();
                        return (merged, qa);
                    }
                }
                if merged.remaining().is_none()
                    && !merged.status.contains("재연결")
                    && !merged.status.contains("대표 Gemini")
                    && rt.consecutive_errors > 0
                    && !rt.view.status.is_empty()
                {
                    merged.status = rt.view.status.clone();
                } else if merged.rows.is_empty() && self.mode == Mode::Manual && !rt.view.busy {
                    merged.status = "수동 확인: 새로고침을 눌러 주세요.".into();
                }
            }
            return (merged, qa);
        }

        let status = match (p.product, p.connection) {
            (_, None) => "공식 화면에서 확인",
            (Product::Antigravity, Some(id)) => match self.snapshots.get(&id) {
                Some(Ok(s)) => {
                    return provider::merged_antigravity_view(None, Some(s), bucket, now)
                }
                Some(Err(e)) => e.as_str(),
                None if self.mode == Mode::Manual => "수동 확인: 새로고침을 눌러 주세요.",
                None => "공식 도구의 사용량 대기",
            },
            (Product::Claude, Some(id)) => match self.snapshots.get(&id) {
                Some(Ok(s)) => {
                    let view = s.view(Product::Claude, p.bucket.as_deref(), now);
                    let qa = view
                        .rows
                        .iter()
                        .find(|r| r.representative && r.remaining.is_some() && r.reset.is_some())
                        .filter(|_| !s.version.is_empty())
                        .map(|r| ("statusline", s.version.clone(), r.name.clone()));
                    return (view, qa);
                }
                Some(Err(e)) => e.as_str(),
                None if self.mode == Mode::Manual => "수동 확인: 새로고침을 눌러 주세요.",
                None => "공식 도구의 사용량 대기",
            },
            _ => "공식 화면에서 확인",
        };
        (
            account::View {
                status: status.into(),
                ..Default::default()
            },
            None,
        )
    }

    #[cfg(any(target_os = "macos", windows, test))]
    fn google_tray_slot(&self, p: &Profile, now: i64) -> tray::Slot {
        let value = |id| {
            let (view, qa) = self.view_for_bucket(p, Some(id), now);
            let Some(qa) = qa.as_ref() else {
                return (None, view.status);
            };
            if !self.is_qa_matched(p, &view, Some(qa)) {
                return (None, "공식 화면 대조 필요".into());
            }
            let Some(n) = view
                .rows
                .iter()
                .find(|r| r.representative && r.name == id)
                .and_then(|r| r.remaining)
            else {
                return (None, view.status);
            };
            let label = if n > 0.0 && n < 1.0 {
                "<1".into()
            } else {
                format!("{}", n.round() as u32)
            };
            (Some(label), String::new())
        };
        let five = value("gemini-5h");
        let week = value("gemini-weekly");
        let spoken = |(value, reason): &(Option<String>, String)| {
            value
                .as_ref()
                .map(|s| format!("{s}%"))
                .unwrap_or_else(|| format!("— ({reason})"))
        };
        let detail = format!(
            "{} · {} · 5시간 {} · 주간 {}",
            p.product.title(),
            p.alias,
            spoken(&five),
            spoken(&week)
        );
        let compact = |value: &Option<String>| {
            value.as_ref().map_or("—".into(), |n| format!("{n}%"))
        };
        let summary = format!("5시간 {} · 주간 {}", compact(&five.0), compact(&week.0));
        (
            self.registry.code(p),
            format!(
                "{}/{}",
                five.0.as_deref().unwrap_or("—"),
                week.0.as_deref().unwrap_or("—")
            ),
            detail,
            tray_tooltip(p, &summary),
        )
    }
}

// Windows notification-area tooltips allow 127 UTF-16 code units. Keep
// account and window names in each line; the menu carries the full details.
fn tray_tooltip(p: &Profile, summary: &str) -> String {
    let product = match p.product {
        Product::Codex => "Codex",
        Product::Antigravity => "Google Antigravity",
        Product::Claude => "Claude",
        product => product.title(),
    };
    // Two compact lines plus a newline must fit the Windows tooltip.
    let alias_budget = 63usize
        .saturating_sub(product.encode_utf16().count() + summary.encode_utf16().count() + 6)
        .min(15);
    let truncated = p.alias.encode_utf16().count() > alias_budget;
    let mut units = 0;
    let mut alias: String = p
        .alias
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= alias_budget.saturating_sub(usize::from(truncated))
        })
        .collect();
    if truncated && alias_budget > 0 {
        alias.push('…');
    }
    format!("{product} · {alias} · {summary}")
}

fn usage_tray_slot(
    p: &Profile,
    code: String,
    view: &account::View,
    pending: bool,
    now: i64,
) -> (tray::Slot, Option<Duration>) {
    let codex = view
        .codex_tray
        .as_ref()
        .filter(|_| cfg!(windows) && p.product == Product::Codex);
    if let Some(codex) = codex.filter(|c| {
        matches!(
            c.plan,
            account::CodexPlan::Plus | account::CodexPlan::Pro(_)
        )
    }) {
        let five = codex.five_hour.and_then(|i| view.rows.get(i));
        let weekly = codex.weekly.and_then(|i| view.rows.get(i));
        let paired = codex.plan == account::CodexPlan::Plus || (five.is_some() && weekly.is_some());
        let plan = codex.plan.label();
        let mut labels = Vec::with_capacity(2);
        let mut detail = plan.to_owned();
        let mut summary = format!("{plan} 잔량");
        for (period, row) in [("5시간", five), ("주간", weekly)] {
            if !paired && row.is_none() {
                continue;
            }
            let remaining = row.and_then(|r| r.remaining);
            let value = account::remaining_label(remaining);
            labels.push(value.trim_end_matches('%').to_owned());
            let expired = row.is_some_and(|r| view.window_expired(r, now));
            let reason = if remaining.is_some() {
                " 남음"
            } else if expired {
                " (만료)"
            } else {
                " (미제공)"
            };
            detail.push_str(&format!(" · {period} {value}{reason}"));
            summary.push_str(&format!(" {period} {value}"));
        }
        let label = if labels.is_empty() {
            detail.push_str(" · 시간창 정보 없음");
            summary.push_str(" · —");
            "—".into()
        } else {
            labels.join("/")
        };
        return finish_usage_tray_slot(p, code, label, detail, summary, weekly, now);
    }
    let label = if pending { "—".into() } else { view.label() };
    let rep = view.rows.iter().find(|r| r.representative);
    let window = rep.and_then(|row| match (row.name.as_str(), row.minutes) {
        (_, Some(account::WEEK_MINUTES)) if cfg!(windows) && p.product == Product::Codex => {
            Some("주간".into())
        }
        ("five_hour", _) => Some("5시간".into()),
        ("seven_day", _) => Some("주간".into()),
        (_, Some(m)) if m % 1440 == 0 => Some(format!("{}일", m / 1440)),
        (_, Some(m)) if m % 60 == 0 => Some(format!("{}시간", m / 60)),
        (_, Some(m)) => Some(format!("{m}분")),
        _ => None,
    });
    let mut detail = if pending {
        "공식 사용량 QA 대조 대기".into()
    } else if view.remaining().is_some() {
        format!("{label} 남음")
    } else {
        view.status.clone()
    };
    let mut summary = label.clone();
    if let Some(period) = window {
        detail = format!("{period} · {detail}");
        summary = format!("{period} {label}");
    }
    if let Some(codex) = codex {
        let plan = codex.plan.label();
        detail = format!("{plan} · {detail}");
        summary = if view.remaining().is_some() {
            format!("{plan} · {summary} 남음")
        } else {
            format!("{plan} · {summary}")
        };
    }
    let weekly = codex.and(view.codex_weekly_row.and_then(|i| view.rows.get(i)));
    finish_usage_tray_slot(p, code, label, detail, summary, weekly, now)
}

fn finish_usage_tray_slot(
    p: &Profile,
    code: String,
    label: String,
    mut detail: String,
    mut summary: String,
    weekly: Option<&account::Row>,
    now: i64,
) -> (tray::Slot, Option<Duration>) {
    let mut next_update = None;
    if let Some(row) = weekly {
        let (full, compact, wait) = weekly_tray_countdown(row.reset, now);
        detail = format!("{detail} · {full}");
        summary = format!("{summary} · {compact}");
        next_update = wait;
    }
    let title = format!("{} · {} · {detail}", p.product.title(), p.alias);
    ((code, label, title, tray_tooltip(p, &summary)), next_update)
}

fn weekly_tray_countdown(reset: Option<i64>, now: i64) -> (String, String, Option<Duration>) {
    let Some(reset) = reset else {
        return (
            "주간 리셋 시각 미제공".into(),
            "주간 리셋 미제공".into(),
            None,
        );
    };
    if reset <= now {
        return (
            "주간 리셋 예정 시각 지남".into(),
            "주간 리셋 시각 지남".into(),
            None,
        );
    }
    let seconds = reset.abs_diff(now);
    let days = seconds as f64 / 86_400.0;
    let percent = (seconds as f64 / (account::WEEK_MINUTES * 60) as f64 * 100.0).min(100.0);
    let tenths = |value: f64, unit: &str| {
        if value < 0.05 {
            format!("0.1{unit} 미만")
        } else {
            // JS toFixed rounds exact ties upward; Rust's formatter rounds to even.
            // Of the exact binary ties at one decimal place, only x.25 rounds down.
            let value = if value.fract() == 0.25 {
                value.next_up()
            } else {
                value
            };
            format!("{value:.1}{unit}")
        }
    };
    let days = tenths(days, "일");
    let percent = tenths(percent, "%");
    let compact = |text: &str| match text.strip_suffix(" 미만") {
        Some(bound) => format!("<{bound}"),
        None => text.to_owned(),
    };
    (
        format!("주간 리셋까지 {days} · 주기의 {percent} 남음"),
        format!("주간 리셋 {}({})", compact(&days), compact(&percent)),
        Some(Duration::from_secs(seconds.min(60))),
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GoogleCliInfo {
    installed: bool,
    install_url: &'static str,
    direct_owner_id: Option<Uuid>,
    direct_owner_alias: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PanelProfile {
    #[serde(flatten)]
    profile: Profile,
    source: &'static str,
    view: account::View,
    command: Option<String>,
    launch: Option<String>,
    matched: bool,
    candidate: Option<(String, String)>,
    candidate_source: Option<&'static str>,
    official_reset_optional: bool,
    pending_email: Option<String>,
    manual_login_command: Option<String>,
}
fn collector_command(dir: &std::path::Path, id: Uuid) -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    #[cfg(windows)]
    {
        let exe = google_antigravity::shell_quote(exe.to_str()?);
        let arguments = format!("--statusline \"{}\" {id}", dir.to_str()?);
        let args = google_antigravity::shell_quote(&arguments);
        Some(google_antigravity::powershell_command(&format!(
            "$i=[Diagnostics.ProcessStartInfo]::new({exe},{args}); \
             $i.UseShellExecute=$false; $i.RedirectStandardInput=$true; $i.CreateNoWindow=$true; \
             $p=[Diagnostics.Process]::Start($i); try {{ \
             [Console]::OpenStandardInput().CopyTo($p.StandardInput.BaseStream); \
             $p.StandardInput.Close(); $p.WaitForExit(); exit $p.ExitCode \
             }} finally {{ $p.Dispose() }}"
        )))
    }
    #[cfg(not(windows))]
    Some(format!(
        "{} --statusline {} {id}",
        google_antigravity::shell_quote(exe.to_str()?),
        google_antigravity::shell_quote(dir.to_str()?)
    ))
}
fn launch_command(dir: &std::path::Path, p: &Profile) -> Option<String> {
    let id = p.connection?;
    #[cfg(windows)]
    {
        let (directory, binary) = match p.product {
            Product::Claude => (
                format!(
                    "$env:CLAUDE_CONFIG_DIR = {}; ",
                    google_antigravity::shell_quote(provider::profile_dir(dir, id)?.to_str()?)
                ),
                provider::claude_binary()?,
            ),
            Product::Antigravity => (String::new(), google_antigravity::executable().ok()?),
            _ => return None,
        };
        Some(format!(
            "{directory}$env:CODEX_RESET_CONNECTION = '{id}'; & {}",
            google_antigravity::shell_quote(binary.to_str()?)
        ))
    }
    #[cfg(not(windows))]
    {
    let env = format!("CODEX_RESET_CONNECTION={id}");
    match p.product {
        Product::Claude => Some(format!(
            "CLAUDE_CONFIG_DIR={} {env} claude",
            google_antigravity::shell_quote(provider::profile_dir(dir, id)?.to_str()?)
        )),
        Product::Antigravity => Some(format!("{env} agy")),
        _ => None,
    }
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PanelState {
    accounts: Vec<PanelProfile>,
    pins: Vec<Uuid>,
    refresh_mode: Mode,
    news: news::Snapshot,
    account_error: Option<String>,
    google_cli: GoogleCliInfo,
}
#[tauri::command]
async fn state(app: State<'_, Desktop>) -> Result<PanelState, String> {
    let news = app.news.snapshot().await;
    let installed = google_antigravity::executable().is_ok();
    let a = app.accounts.lock().await;
    let now = chrono::Utc::now().timestamp();
    let direct_owner = a
        .registry
        .profiles
        .iter()
        .find(|p| p.product == Product::Antigravity && p.google_mode == GoogleMode::DirectCli);
    let google_cli = GoogleCliInfo {
        installed,
        install_url: google_antigravity::OFFICIAL_INSTALL_URL,
        direct_owner_id: direct_owner.map(|p| p.id),
        direct_owner_alias: direct_owner.map(|p| p.alias.clone()),
    };
    let accounts = a
        .registry
        .profiles
        .iter()
        .map(|p| {
            let (view, qa) = a.merged_view_and_qa(p, now);
            let matched = a.is_qa_matched(p, &view, qa.as_ref());
            let candidate = qa.as_ref().map(|(_, v, b)| (v.clone(), b.clone()));
            let candidate_source = qa.as_ref().map(|(src, _, _)| *src);
            PanelProfile {
                profile: p.clone(),
                source: p.product.title(),
                official_reset_optional: view.rows.iter().any(|row| {
                    row.representative && provider::official_reset_optional(p.product, row)
                }),
                view,
                matched,
                candidate,
                candidate_source,
                pending_email: a.pending_google.get(&p.id).map(|g| g.masked_email.clone()),
                manual_login_command: a.manual_login_cmd.get(&p.id).cloned(),
                launch: launch_command(&app.dir, p),
                command: p.connection.and_then(|id| collector_command(&app.dir, id)),
            }
        })
        .collect();
    Ok(PanelState {
        accounts,
        pins: a.registry.pins.clone(),
        news,
        refresh_mode: a.mode,
        account_error: a.load_error.clone(),
        google_cli,
    })
}
fn panel_changed(app: &AppHandle) {
    if app.get_webview_window("main").is_some() {
        let _ = app.emit("state-changed", ());
    }
}
#[tauri::command]
async fn set_refresh_mode(app: AppHandle, mode: Mode) -> Result<(), String> {
    let desktop = app.state::<Desktop>();
    let mut a = desktop.accounts.lock().await;
    storage::save(&desktop.dir.join("refresh-mode.json"), &mode).map_err(|_| "설정 저장 실패")?;
    a.mode = mode;
    for account in a.runtime.values_mut() {
        account.mode = mode;
    }
    desktop.schedule_changed.notify_one();
    panel_changed(&app);
    Ok(())
}
fn verify_official_row(
    product: Product,
    row: &account::Row,
    percent: f64,
    reset: Option<i64>,
) -> Result<(), String> {
    let matches_percent = row.remaining.is_some_and(|n| {
        (n - percent).abs() < 1e-8
            || (product == Product::Antigravity && percent.fract() == 0.0 && n.round() == percent)
    });
    if !matches_percent {
        return Err("비율이 다릅니다. 공식 화면에서 선택한 한도의 비율을 확인하세요.".into());
    }
    if percent == 100.0 && provider::official_reset_optional(product, row) {
        return Ok(());
    }
    let reset = reset.ok_or("선택한 한도의 공식 리셋 시각을 입력하세요.")?;
    if product == Product::Antigravity {
        if !row.reset.is_some_and(|actual| actual.abs_diff(reset) <= 3600) {
            return Err("리셋 시각이 다릅니다. 선택한 한도와 같은 행에 표시된 날짜와 정각을 확인하세요. 앞뒤 1시간 이내여야 합니다.".into());
        }
    } else if row.reset != Some(reset) {
        return Err("리셋 시각이 다릅니다. 선택한 한도와 같은 행의 날짜·시각(초 포함)을 확인하세요. 다른 한도의 리셋 안내는 사용할 수 없습니다.".into());
    }
    Ok(())
}

#[tauri::command]
async fn manage_account(app: AppHandle, edit: Edit) -> Result<Option<Uuid>, String> {
    let desktop = app.state::<Desktop>();
    let mut a = desktop.accounts.lock().await;
    let mut next = a.registry.clone();
    let adding = matches!(edit, Edit::Add { .. });
    if let Edit::Verify {
        id,
        connection,
        candidate,
        source,
        percent,
        reset,
    } = edit
    {
        let p = next.get_mut(id)?;
        let (view, qa) = a.merged_view_and_qa(p, chrono::Utc::now().timestamp());
        let expected_src = source.as_deref().unwrap_or("statusline");
        let actual = qa.as_ref().map(|(s, v, b)| (*s, (v.clone(), b.clone())));
        if p.connection != Some(connection) || actual != Some((expected_src, candidate.clone())) {
            return Err(
                "연결 또는 대조할 한도가 바뀌었습니다. 공식 화면을 다시 확인하세요.".into(),
            );
        }
        let row = view
            .rows
            .iter()
            .find(|r| r.representative)
            .ok_or("대표 한도를 선택해 주세요.")?;
        verify_official_row(p.product, row, percent, reset)?;
        if p.product == Product::Antigravity {
            if let Some((v, b)) = &p.qa_match {
                p.verified_windows.insert(
                    b.clone(),
                    (
                        v.clone(),
                        p.effective_qa_source().unwrap_or("statusline").into(),
                    ),
                );
            }
            p.verified_windows.insert(
                candidate.1.clone(),
                (candidate.0.clone(), expected_src.into()),
            );
        }
        p.qa_match = Some(candidate);
        p.qa_source = Some(expected_src.to_owned());
    } else {
        next.apply(edit)?;
    }
    let added = if adding {
        next.profiles.last().map(|p| p.id)
    } else {
        None
    };
    a.commit(&desktop.dir, next)?;
    desktop.schedule_changed.notify_one();
    panel_changed(&app);
    Ok(added)
}
#[tauri::command]
async fn connect_profile(
    app: AppHandle,
    id: Uuid,
    profile_dir: Option<PathBuf>,
    email: Option<String>,
    qa: bool,
) -> Result<(), String> {
    if !qa {
        return Err("실계정 대조용 QA 연결에 동의해 주세요.".into());
    }
    let desktop = app.state::<Desktop>();
    let profile = desktop.accounts.lock().await.registry.get(id)?.clone();
    let connection = provider::bind(&desktop.dir, profile.product, profile_dir, email).await?;
    let mut a = desktop.accounts.lock().await;
    let mut next = a.registry.clone();
    if let Some(path) = provider::profile_dir(&desktop.dir, connection) {
        for other in next
            .profiles
            .iter_mut()
            .filter(|p| p.id != id && p.product == Product::Claude)
        {
            if other
                .connection
                .and_then(|c| provider::profile_dir(&desktop.dir, c))
                .as_ref()
                == Some(&path)
            {
                other.connection = None;
                other.bucket = None;
                other.qa_match = None;
                other.qa_source = None;
            }
        }
    }
    let p = next.get_mut(id)?;
    if p.connection != profile.connection {
        return Err("계정 연결이 변경되었습니다.".into());
    }
    p.connection = Some(connection);
    if p.product == Product::Antigravity && p.google_mode == GoogleMode::OfficialScreen {
        p.google_mode = GoogleMode::StatusLineOnly;
    }
    p.bucket = None;
    p.qa_match = None;
    p.qa_source = None;
    a.commit(&desktop.dir, next)?;
    desktop.schedule_changed.notify_one();
    panel_changed(&app);
    Ok(())
}
#[tauri::command]
async fn open_usage(product: Product, guide: bool) -> Result<(), String> {
    let (url, help) = match product {
        Product::Claude => (
            "https://claude.ai/settings/usage",
            "https://support.claude.com/en/articles/9797557-usage-limit-best-practices",
        ),
        Product::GeminiApp => (
            "https://gemini.google.com/",
            "https://support.google.com/gemini/answer/16275805",
        ),
        Product::Antigravity => {
            let help = "https://antigravity.google/docs/settings/";
            if !guide {
                #[cfg(windows)]
                if google_antigravity::open_desktop().await {
                    return Ok(());
                }
                #[cfg(target_os = "macos")]
                if tokio::process::Command::new("/usr/bin/open")
                    .args(["-b", "com.google.antigravity"])
                    .status()
                    .await
                    .is_ok_and(|s| s.success())
                {
                    return Ok(());
                }
                #[cfg(not(windows))]
                return Err(
                    "Antigravity 앱을 열지 못했습니다. 설치 여부를 확인하거나 공식 안내를 여세요."
                        .into(),
                );
            }
            (help, help)
        }
        Product::Codex => return Err("Codex는 상세 창에서 한도를 확인하세요.".into()),
    };
    tauri::async_runtime::spawn_blocking(move || open::that(if guide { help } else { url }))
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| format!("기본 브라우저를 열지 못했습니다. 공식 안내: {help}"))
}

#[tauri::command]
async fn open_google_cli_install() -> Result<(), String> {
    let help = "https://antigravity.google/docs/getting-started/?tab=cli#download-and-install";
    tauri::async_runtime::spawn_blocking(move || open::that(help))
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| format!("기본 브라우저를 열지 못했습니다. 공식 안내: {help}"))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliPreflightStatus {
    installed: bool,
    version: Option<String>,
    direct_supported: bool,
    reason: Option<String>,
}

#[tauri::command]
async fn google_cli_status(app: State<'_, Desktop>) -> Result<CliPreflightStatus, String> {
    let Ok(bin) = google_antigravity::executable() else {
        return Ok(CliPreflightStatus {
            installed: false,
            version: None,
            direct_supported: false,
            reason: Some(google_antigravity::AgyError::NotInstalled.message().into()),
        });
    };
    #[cfg(target_os = "macos")]
    let version = {
        let _ = app;
        tauri::async_runtime::spawn_blocking(move || google_antigravity::mac_cli_version(&bin))
            .await
            .map_err(|_| "CLI 정보를 확인하지 못했습니다.".to_string())?
            .map(str::to_owned)
    };
    #[cfg(not(target_os = "macos"))]
    let version = google_antigravity::cli_version(&bin, &app.dir).await;
    match version {
        Ok(version) => Ok(CliPreflightStatus {
            installed: true,
            version: Some(version),
            direct_supported: true,
            reason: None,
        }),
        Err(e) => Ok(CliPreflightStatus {
            installed: true,
            version: None,
            direct_supported: false,
            reason: Some(e.message().into()),
        }),
    }
}

#[cfg(any(not(target_os = "macos"), test))]
fn finalize_google_bind(
    a: &mut Accounts,
    dir: &std::path::Path,
    id: Uuid,
    digest: Vec<u8>,
    snap: provider::Snapshot,
) -> Result<(), String> {
    save_google_bind(a, dir, a.registry.clone(), id, digest, snap)
}

fn save_google_bind(
    a: &mut Accounts,
    dir: &std::path::Path,
    mut next: Registry,
    id: Uuid,
    digest: Vec<u8>,
    snap: provider::Snapshot,
) -> Result<(), String> {
    let p = next.get_mut(id)?;
    if p.product != Product::Antigravity || p.google_mode != GoogleMode::DirectCli {
        return Err("Google Antigravity 직접 연결 모드가 아닙니다.".into());
    }
    let conn = provider::bind_digest(dir, Product::Antigravity, digest)?;
    let now = chrono::Utc::now().timestamp();
    let folder = dir.join("statusline").join(conn.to_string());
    storage::save(&folder.join("direct.json"), &snap).map_err(|_| "한도 저장 실패")?;

    p.connection = Some(conn);
    p.bucket = None;
    p.qa_match = None;
    p.qa_source = None;
    a.commit(dir, next)?;
    a.direct_snapshots.insert(conn, Ok(snap.clone()));
    a.release_transient(Some(id));
    if let Some(rt) = a.runtime.get_mut(&id) {
        let (view, _) = provider::merged_antigravity_view(Some(&snap), None, None, now);
        rt.last_result = Some("success");
        rt.finish(Ok(view), SystemTime::now());
    }
    crate::diagnostics::event("agy_bind", "ok");
    Ok(())
}

#[tauri::command]
async fn confirm_google_bind(app: AppHandle, id: Uuid) -> Result<(), String> {
    let desktop = app.state::<Desktop>();
    let mut a = desktop.accounts.lock().await;
    #[cfg(target_os = "macos")]
    let pending = a
        .pending_google
        .get(&id)
        .cloned()
        .ok_or("승인 대기 중인 Google 계정이 없습니다.")?;
    #[cfg(not(target_os = "macos"))]
    let pending = a
        .pending_google
        .remove(&id)
        .ok_or("승인 대기 중인 Google 계정이 없습니다.")?;
    #[cfg(target_os = "macos")]
    {
        let _probe = desktop
            .google_probe
            .try_lock()
            .map_err(|_| "Google 잔량 확인 중입니다.")?;
        let intent = pending.intent;
        if MacGoogleBindIntent::capture(&a.registry, id, intent.transfer)? != intent {
            return Err("연결이 변경되었습니다. 다시 확인해 주세요.".into());
        }
        let mut next = a.registry.clone();
        next.apply(Edit::SetGoogleMode {
            id,
            mode: GoogleMode::DirectCli,
            transfer: intent.transfer,
        })?;
        save_google_bind(&mut a, &desktop.dir, next, id, pending.digest, pending.snapshot)?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        a.pending_google.shrink_to_fit();
        finalize_google_bind(&mut a, &desktop.dir, id, pending.digest, pending.snapshot)?;
    }
    desktop.schedule_changed.notify_one();
    panel_changed(&app);
    Ok(())
}

#[tauri::command]
async fn confirm_google_login(app: AppHandle, id: Uuid) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    return check_macos_google(app, id, false, false).await;
    #[cfg(not(target_os = "macos"))]
    {
        let desktop = app.state::<Desktop>();
        if !desktop
            .accounts
            .lock()
            .await
            .runtime
            .get(&id)
            .is_some_and(|rt| rt.view.signing_in)
        {
            return Err("현재 확인 대기 중인 Google 로그인이 없습니다.".into());
        }
        desktop.google_login_check.notify_one();
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
async fn cancel_and_reset_unbound(desktop: &Desktop, id: Uuid, message: &str, delay_cleanup: bool) {
    let mut a = desktop.accounts.lock().await;
    a.release_transient(Some(id));
    if a.registry
        .get(id)
        .is_ok_and(|p| p.google_mode == GoogleMode::DirectCli && p.connection.is_none())
    {
        let mut next = a.registry.clone();
        if next
            .apply(Edit::SetGoogleMode {
                id,
                mode: GoogleMode::OfficialScreen,
                transfer: false,
            })
            .is_ok()
        {
            let _ = a.commit(&desktop.dir, next);
        }
    } else if let Some(rt) = a.runtime.get_mut(&id) {
        rt.mark_signed_out(message.into());
    }
    drop(a);
    let cleanup_dir = desktop.dir.clone();
    if delay_cleanup {
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            google_antigravity::cleanup_temp_artifacts(&cleanup_dir);
        });
    } else {
        google_antigravity::cleanup_temp_artifacts(&cleanup_dir);
    }
}

#[cfg(not(target_os = "macos"))]
async fn start_google_connect_flow(
    app: AppHandle,
    id: Uuid,
    transfer: bool,
    switch_account: bool,
    allow_install: bool,
) -> Result<(), String> {
    let initial_bin = google_antigravity::executable().ok();
    let desktop = app.state::<Desktop>();
    google_antigravity::cleanup_temp_artifacts(&desktop.dir);

    let (previous_identity, mut rx) = {
        let mut a = desktop.accounts.lock().await;
        let current = a.registry.get(id)?.clone();
        if current.product != Product::Antigravity {
            return Err("Google Antigravity 계정에서만 사용할 수 있습니다.".into());
        }
        let conflict = a.registry.profiles.iter().any(|p| {
            p.id != id
                && p.product == Product::Antigravity
                && p.google_mode == GoogleMode::DirectCli
        });
        if conflict && !transfer {
            return Err(
                "다른 Google Antigravity 계정이 이미 공식 CLI에 직접 연결되어 있습니다.".into(),
            );
        }
        if initial_bin.is_none() && !allow_install {
            return Err(INSTALL_CONFIRM_REQUIRED.into());
        }
        if a.runtime.get(&id).is_some_and(|rt| rt.view.busy) {
            return Ok(());
        }

        let prev_digest = if switch_account {
            current.connection.and_then(|c| {
                let path = desktop
                    .dir
                    .join("statusline")
                    .join(c.to_string())
                    .join("binding.json");
                std::fs::read(path)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                    .and_then(|v| v["identity"].as_array().cloned())
                    .map(|arr| {
                        arr.into_iter()
                            .filter_map(|n| n.as_u64().map(|x| x as u8))
                            .collect::<Vec<u8>>()
                    })
            })
        } else {
            None
        };

        let mut next = a.registry.clone();
        next.apply(Edit::SetGoogleMode {
            id,
            mode: GoogleMode::DirectCli,
            transfer,
        })?;
        if switch_account {
            let p = next.get_mut(id)?;
            p.connection = None;
            p.bucket = None;
            p.qa_match = None;
            p.qa_source = None;
        }
        a.release_transient(Some(id));
        a.commit(&desktop.dir, next)?;

        let (tx, rx) = oneshot::channel();
        let rt = a.runtime.get_mut(&id).ok_or("계정 없음")?;
        rt.cancel = Some(tx);
        rt.view = account::View {
            busy: true,
            installing: initial_bin.is_none(),
            signing_in: false,
            status: if initial_bin.is_none() {
                "공식 Antigravity CLI 자동 설치 중… (권한 확인이 필요하면 터미널이 열립니다)".into()
            } else if switch_account {
                "터미널 로그인 준비 중…".into()
            } else {
                "기존 Google 로그인 세션 확인 중…".into()
            },
            ..Default::default()
        };
        (prev_digest, rx)
    };
    desktop.schedule_changed.notify_one();
    panel_changed(&app);

    let dir = desktop.dir.clone();
    tauri::async_runtime::spawn(async move {
        let mut active_bin = initial_bin;
        #[cfg(not(windows))]
        let mut escalated_bootstrap = false;

        // Step 2: Non-root automatic installation when agy is missing
        if active_bin.is_none() {
            let install_res = tokio::select! {
                _ = &mut rx => {
                    let desktop = app.state::<Desktop>();
                    cancel_and_reset_unbound(&desktop, id, "설치를 취소했습니다.", false).await;
                    desktop.schedule_changed.notify_one();
                    panel_changed(&app);
                    return;
                }
                res = google_antigravity::install_official_cli(&dir) => res,
            };
            match install_res {
                Ok(bin) => {
                    crate::diagnostics::event("agy_install", "ok");
                    active_bin = Some(bin);
                }
                #[cfg(not(windows))]
                Err(google_antigravity::AgyError::NeedsTerminalEscalation) => {
                    crate::diagnostics::event("agy_install", "escalate_terminal");
                    escalated_bootstrap = true;
                }
                Err(err) => {
                    crate::diagnostics::event("agy_install", err.code());
                    google_antigravity::cleanup_temp_artifacts(&dir);
                    let desktop = app.state::<Desktop>();
                    let mut a = desktop.accounts.lock().await;
                    a.release_transient(Some(id));
                    if let Some(rt) = a.runtime.get_mut(&id) {
                        rt.mark_signed_out(err.message().into());
                    }
                    drop(a);
                    desktop.schedule_changed.notify_one();
                    panel_changed(&app);
                    return;
                }
            }
        }

        // Step 3: Existing session probe (skips Terminal completely if already logged in!)
        if let Some(ref bin) = active_bin {
            if !switch_account {
                {
                    let desktop = app.state::<Desktop>();
                    let mut a = desktop.accounts.lock().await;
                    if let Some(rt) = a.runtime.get_mut(&id) {
                        rt.view.installing = false;
                        rt.view.status = "기존 Google 로그인 세션 확인 중…".into();
                    }
                }
                panel_changed(&app);

                let probe_res = tokio::select! {
                    _ = &mut rx => {
                        let desktop = app.state::<Desktop>();
                        cancel_and_reset_unbound(&desktop, id, "연결을 취소했습니다.", false).await;
                        desktop.schedule_changed.notify_one();
                        panel_changed(&app);
                        return;
                    }
                    res = google_antigravity::read_usage(bin, &dir) => res,
                };
                match probe_res {
                    Ok(parsed) => match provider::digest(&dir, &parsed.email, true) {
                        Ok(digest) => {
                            let masked = google_antigravity::mask_email(&parsed.email);
                            let desktop = app.state::<Desktop>();
                            let mut a = desktop.accounts.lock().await;
                            if a.registry
                                .get(id)
                                .is_ok_and(|p| p.google_mode == GoogleMode::DirectCli)
                            {
                                a.pending_google.insert(
                                    id,
                                    PendingGoogleBind {
                                        masked_email: masked,
                                        digest,
                                        snapshot: provider::Snapshot::from_report(
                                            &parsed,
                                            chrono::Utc::now().timestamp(),
                                        ),
                                    },
                                );
                                if let Some(rt) = a.runtime.get_mut(&id) {
                                    rt.cancel = None;
                                    rt.view.busy = false;
                                    rt.view.installing = false;
                                    rt.view.signing_in = false;
                                }
                                crate::diagnostics::event("agy_probe", "existing_session");
                            }
                            drop(a);
                            desktop.schedule_changed.notify_one();
                            panel_changed(&app);
                            return;
                        }
                        Err(message) => {
                            let desktop = app.state::<Desktop>();
                            if let Some(rt) = desktop.accounts.lock().await.runtime.get_mut(&id) {
                                rt.finish(Err(message), SystemTime::now());
                            }
                            panel_changed(&app);
                            return;
                        }
                    },
                    Err(google_antigravity::AgyError::AuthRequired) => {
                        // Proceed to Step 4: On-demand Terminal.app login
                    }
                    Err(err) => {
                        crate::diagnostics::event("agy_probe", err.code());
                        let desktop = app.state::<Desktop>();
                        let mut a = desktop.accounts.lock().await;
                        a.release_transient(Some(id));
                        if let Some(rt) = a.runtime.get_mut(&id) {
                            if err == google_antigravity::AgyError::IdentityMissing {
                                rt.require_google_identity();
                            } else {
                                rt.mark_signed_out(err.message().into());
                            }
                        }
                        drop(a);
                        desktop.schedule_changed.notify_one();
                        panel_changed(&app);
                        return;
                    }
                }
            }
        }

        // Step 4: On-demand Terminal.app launch (bootstrap or login or switch)
        let launch = || async {
            let bin = active_bin.as_ref()?;
            let (result, status) = if switch_account {
                (
                    google_antigravity::launch_terminal_switch(bin, &dir).await,
                    "열린 터미널에서 기존 계정을 /logout 한 뒤 새 Google 계정으로 로그인해 주세요.",
                )
            } else {
                (
                    google_antigravity::launch_terminal_login(bin, &dir).await,
                    "열린 터미널·브라우저에서 Google 로그인을 마친 뒤 완료 확인을 눌러 주세요.",
                )
            };
            Some((result, google_antigravity::manual_login_command(bin), 300, status))
        };
        #[cfg(not(windows))]
        let launch = if escalated_bootstrap {
            let res = google_antigravity::launch_terminal_bootstrap(&dir).await;
            Some((
                res,
                Some(google_antigravity::manual_bootstrap_command()),
                600u64,
                "열린 터미널에서 공식 CLI 설치 승인 및 Google 로그인을 마쳐 주세요.",
            ))
        } else {
            launch().await
        };
        #[cfg(windows)]
        let launch = launch().await;
        let Some((launch_res, manual_fallback, wait_secs, active_status)) = launch else {
            return;
        };
        let (terminal, status) = match launch_res {
            Ok(session) => (Some(session), active_status),
            Err(e) => {
                crate::diagnostics::event("agy_login", e.code());
                (None, e.message())
            }
        };

        {
            let desktop = app.state::<Desktop>();
            let mut a = desktop.accounts.lock().await;
            if !a
                .registry
                .get(id)
                .is_ok_and(|p| p.google_mode == GoogleMode::DirectCli)
            {
                google_antigravity::cleanup_temp_artifacts(&dir);
                return;
            }
            if let Some(cmd) = manual_fallback {
                a.manual_login_cmd.insert(id, cmd);
            }
            if let Some(rt) = a.runtime.get_mut(&id) {
                rt.view = account::View {
                    busy: true,
                    installing: false,
                    signing_in: true,
                    status: status.into(),
                    ..Default::default()
                };
            }
        }
        app.state::<Desktop>().schedule_changed.notify_one();
        panel_changed(&app);

        let desktop = app.state::<Desktop>();
        let wait = tokio::time::timeout(Duration::from_secs(wait_secs), async {
            loop {
                tokio::select! {
                    _ = &mut rx => return Err("canceled"),
                    _ = desktop.google_login_check.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
                let Some(bin) = active_bin
                    .clone()
                    .or_else(|| google_antigravity::executable().ok())
                else {
                    continue;
                };
                let report = tokio::select! {
                    _ = &mut rx => return Err("canceled"),
                    result = google_antigravity::read_usage(&bin, &dir) => result,
                };
                if report == Err(google_antigravity::AgyError::IdentityMissing) {
                    return Err("identity_missing");
                }
                if let Ok(parsed) = report {
                    if let Ok(digest) = provider::digest(&dir, &parsed.email, true) {
                        if let Some(ref prev) = previous_identity {
                            if prev == &digest {
                                continue;
                            }
                        }
                        return Ok((digest, parsed));
                    }
                }
            }
        })
        .await;
        drop(terminal);

        let desktop = app.state::<Desktop>();
        match wait {
            Ok(Ok((digest, parsed))) => {
                let mut a = desktop.accounts.lock().await;
                if a.registry
                    .get(id)
                    .is_ok_and(|p| p.google_mode == GoogleMode::DirectCli && p.connection.is_none())
                {
                    if let Err(message) = finalize_google_bind(
                        &mut a,
                        &desktop.dir,
                        id,
                        digest,
                        provider::Snapshot::from_report(&parsed, chrono::Utc::now().timestamp()),
                    ) {
                        if let Some(rt) = a.runtime.get_mut(&id) {
                            rt.finish(Err(message), SystemTime::now());
                        }
                    }
                } else {
                    a.release_transient(Some(id));
                }
                drop(a);
                google_antigravity::cleanup_temp_artifacts(&desktop.dir);
            }
            Ok(Err("identity_missing")) => {
                let mut a = desktop.accounts.lock().await;
                a.release_transient(Some(id));
                if let Some(rt) = a.runtime.get_mut(&id) {
                    rt.require_google_identity();
                }
                google_antigravity::cleanup_temp_artifacts(&desktop.dir);
            }
            Ok(Err(_)) => {
                cancel_and_reset_unbound(&desktop, id, "로그인을 취소했습니다.", true).await;
            }
            Err(_) => {
                crate::diagnostics::event("agy_login", "timeout");
                let mut a = desktop.accounts.lock().await;
                a.release_transient(Some(id));
                if let Some(rt) = a.runtime.get_mut(&id) {
                    rt.mark_signed_out(
                        "로그인 대기 시간 초과 · 로그인을 마쳤다면 다시 버튼을 눌러 연결하세요."
                            .into(),
                    );
                }
                drop(a);
                google_antigravity::cleanup_temp_artifacts(&desktop.dir);
            }
        }
        desktop.schedule_changed.notify_one();
        panel_changed(&app);
    });
    Ok(())
}

#[tauri::command]
async fn google_connect(
    app: AppHandle,
    id: Uuid,
    transfer: bool,
    switch_account: bool,
    allow_install: bool,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let _ = allow_install;
        check_macos_google(app, id, transfer, switch_account).await
    }
    #[cfg(not(target_os = "macos"))]
    start_google_connect_flow(app, id, transfer, switch_account, allow_install).await
}

#[cfg(target_os = "macos")]
fn save_google_read_hold(
    accounts: &mut Accounts,
    dir: &std::path::Path,
    id: Uuid,
    hold: Option<GoogleReadHold>,
) -> Result<(), String> {
    if accounts.registry.get(id)?.google_read_hold != hold {
        let mut next = accounts.registry.clone();
        next.get_mut(id)?.google_read_hold = hold;
        accounts.commit(dir, next)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn finish_macos_google_error(
    accounts: &mut Accounts,
    dir: &std::path::Path,
    id: Uuid,
    error: &google_antigravity::AgyError,
) -> Result<(), String> {
    use google_antigravity::AgyError;
    let hold = match error {
        AgyError::AuthRequired => Some(GoogleReadHold::Login),
        AgyError::IdentityMissing => Some(GoogleReadHold::Identity),
        AgyError::UnverifiedCli => Some(GoogleReadHold::UnverifiedCli),
        AgyError::NotInstalled => Some(GoogleReadHold::MissingCli),
        _ => None,
    };
    if let Some(rt) = accounts.runtime.get_mut(&id) {
        if rt.last_result != Some(error.code()) {
            diagnostics::event("agy_read", error.code());
            rt.last_result = Some(error.code());
        }
        if let Some(hold) = hold {
            rt.mark_signed_out(hold.message().into());
        } else {
            let message = if *error == AgyError::Timeout {
                "조회 지연 · Antigravity 응답 시간 초과"
            } else {
                error.message()
            };
            rt.finish(Err(message.into()), SystemTime::now());
        }
    }
    if hold.is_some()
        || (accounts.registry.get(id)?.google_read_hold == Some(GoogleReadHold::UnverifiedCli)
            && *error != AgyError::Io)
    {
        save_google_read_hold(accounts, dir, id, hold)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn finish_macos_google_report(
    accounts: &mut Accounts,
    dir: &std::path::Path,
    id: Uuid,
    conn: Uuid,
    report: &google_antigravity::ParsedUsage,
    now: i64,
) -> Result<bool, String> {
    let snap = provider::ingest_direct(dir, conn, report, now)?;
    let revoked = snap.revoked;
    accounts.direct_snapshots.insert(conn, Ok(snap));
    save_google_read_hold(accounts, dir, id, None)?;
    if let Some(rt) = accounts.runtime.get_mut(&id) {
        let result = if revoked {
            "identity_mismatch"
        } else {
            "success"
        };
        if rt.last_result != Some(result) {
            diagnostics::event("agy_read", result);
            rt.last_result = Some(result);
        }
    }
    let (view, _) = accounts.merged_view_and_qa(accounts.registry.get(id)?, now);
    if let Some(rt) = accounts.runtime.get_mut(&id) {
        if revoked {
            rt.mark_signed_out(view.status);
        } else {
            rt.finish(Ok(view), SystemTime::now());
        }
    }
    Ok(revoked)
}

#[cfg(target_os = "macos")]
async fn check_macos_google(
    app: AppHandle,
    id: Uuid,
    transfer: bool,
    switch_account: bool,
) -> Result<(), String> {
    let desktop = app.state::<Desktop>();
    let probe = desktop
        .google_probe
        .try_lock()
        .map_err(|_| "Google 잔량 확인 중입니다.")?;
    let result = async {
        let intent = {
            let a = desktop.accounts.lock().await;
            if a.runtime.get(&id).is_some_and(|rt| rt.view.busy) {
                return Err("Google 잔량 확인 중입니다.".into());
            }
            MacGoogleBindIntent::capture(&a.registry, id, transfer)?
        };
        let report = match google_antigravity::executable() {
            Ok(bin) => google_antigravity::read_usage(&bin, &desktop.dir).await,
            Err(error) => Err(error),
        };
        let mut a = desktop.accounts.lock().await;
        if MacGoogleBindIntent::capture(&a.registry, id, transfer)? != intent {
            return Err("연결이 변경되었습니다. 다시 확인해 주세요.".into());
        }
        a.release_transient(Some(id));
        let (mode, connection) = intent.target;
        let report = match report {
            Ok(report) => report,
            Err(error) => {
                if mode == GoogleMode::DirectCli && connection.is_some() {
                    finish_macos_google_error(&mut a, &desktop.dir, id, &error)?;
                }
                return Err(error.message().into());
            }
        };
        let now = chrono::Utc::now().timestamp();
        if mode == GoogleMode::DirectCli && !switch_account {
            if let Some(conn) = connection {
                let before = provider::load_direct(&desktop.dir, conn)?;
                if !before.revoked {
                    if finish_macos_google_report(&mut a, &desktop.dir, id, conn, &report, now)? {
                        return Err("계정이 변경되었습니다. 계정 전환으로 새 연결을 승인해 주세요.".into());
                    }
                    return Ok(());
                }
            }
        }
        let digest = provider::digest(&desktop.dir, &report.email, true)?;
        if switch_account {
            if let Some(conn) = connection {
                if provider::binding_matches(&desktop.dir, conn, &digest)? {
                    return Err("기존 Google 계정이 로그인되어 있습니다. 터미널에서 계정을 바꾼 뒤 연결을 확인해 주세요.".into());
                }
                if mode == GoogleMode::DirectCli
                    && !provider::load_direct(&desktop.dir, conn)?.revoked
                {
                    let snap = provider::ingest_direct(&desktop.dir, conn, &report, now)?;
                    a.direct_snapshots.insert(conn, Ok(snap));
                }
            }
        }
        a.pending_google.insert(
            id,
            PendingGoogleBind {
                masked_email: google_antigravity::mask_email(&report.email),
                digest,
                snapshot: provider::Snapshot::from_report(&report, now),
                intent,
            },
        );
        Ok(())
    }
    .await;
    drop(probe);
    desktop.schedule_changed.notify_one();
    panel_changed(&app);
    result
}

#[tauri::command]
async fn copy_google_login_command() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use tokio::io::AsyncWriteExt;
        let bin = google_antigravity::executable().map_err(|e| e.message())?;
        let command = google_antigravity::manual_login_command(&bin)
            .ok_or("로그인 명령을 읽을 수 없습니다.")?;
        let error = "로그인 명령을 클립보드에 복사하지 못했습니다.";
        let mut child = tokio::process::Command::new("/usr/bin/pbcopy")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| error)?;
        child
            .stdin
            .take()
            .ok_or(error)?
            .write_all(command.as_bytes())
            .await
            .map_err(|_| error)?;
        if child.wait().await.is_ok_and(|status| status.success()) {
            return Ok(());
        }
        Err(error.into())
    }
    #[cfg(not(target_os = "macos"))]
    Err("macOS에서만 사용할 수 있습니다.".into())
}

async fn begin(app: AppHandle, id: Uuid, trigger: Trigger) -> Result<(), String> {
    let desktop = app.state::<Desktop>();
    let mut a = desktop.accounts.lock().await;
    let p = a.registry.get(id)?.clone();

    if p.product == Product::Antigravity && p.google_mode == GoogleMode::DirectCli {
        if trigger == Trigger::Login {
            let switch_account = p.connection.is_some();
            drop(a);
            #[cfg(target_os = "macos")]
            return check_macos_google(app, id, false, switch_account).await;
            #[cfg(not(target_os = "macos"))]
            return start_google_connect_flow(app, id, false, switch_account, false).await;
        }
        let Some(conn) = p.connection else {
            return Err("Google 계정으로 먼저 로그인해 주세요.".into());
        };
        if let Some(c) = p.connection {
            a.snapshots.insert(c, provider::load(&desktop.dir, c));
        }
        #[cfg(target_os = "macos")]
        let probe = {
            if trigger == Trigger::Timer
                && p.google_read_hold.is_some_and(GoogleReadHold::waits_for_user)
            {
                return Ok(());
            }
            if a.pending_google.contains_key(&id) {
                return Ok(());
            }
            match desktop.google_probe.clone().try_lock_owned() {
                Ok(probe) => probe,
                Err(_) => return Ok(()),
            }
        };
        let account = a.runtime.get_mut(&id).ok_or("계정 없음")?;
        if trigger == Trigger::Refresh {
            let now = SystemTime::now();
            if let Some(prev) = account.last_manual_refresh {
                if now
                    .duration_since(prev)
                    .is_ok_and(|d| d < AGY_MANUAL_DEBOUNCE)
                {
                    return Err("잠시 후 다시 새로고침해 주세요. (최소 15초 간격)".into());
                }
            }
            account.last_manual_refresh = Some(now);
        }
        if !account.start(trigger) {
            return Ok(());
        }
        let (tx, rx) = oneshot::channel();
        account.cancel = Some(tx);
        let dir = desktop.dir.clone();
        drop(a);
        desktop.schedule_changed.notify_one();
        panel_changed(&app);

        tauri::async_runtime::spawn(async move {
            let usage_res = tokio::select! {
                _ = rx => None,
                report = async {
                    let bin = google_antigravity::executable()?;
                    google_antigravity::read_usage(&bin, &dir).await
                } => Some(report),
            };
            let desktop = app.state::<Desktop>();
            let Some(usage_res) = usage_res else {
                #[cfg(target_os = "macos")]
                drop(probe);
                desktop.schedule_changed.notify_one();
                return;
            };
            let mut a = desktop.accounts.lock().await;
            let still_valid = a.registry.get(id).is_ok_and(|cur| {
                cur.product == Product::Antigravity
                    && cur.google_mode == GoogleMode::DirectCli
                    && cur.connection == Some(conn)
            });
            if !still_valid {
                #[cfg(target_os = "macos")]
                {
                    drop(probe);
                    desktop.schedule_changed.notify_one();
                }
                return;
            }
            let now = chrono::Utc::now().timestamp();
            #[cfg(target_os = "macos")]
            match usage_res {
                Ok(parsed) => {
                    if let Err(error) =
                        finish_macos_google_report(&mut a, &desktop.dir, id, conn, &parsed, now)
                    {
                        if let Some(rt) = a.runtime.get_mut(&id) {
                            rt.finish(Err(error), SystemTime::now());
                        }
                    }
                }
                Err(err) => {
                    if let Err(message) = finish_macos_google_error(&mut a, &desktop.dir, id, &err) {
                        if let Some(rt) = a.runtime.get_mut(&id) {
                            // Keep the scheduler paused even when writing the hold failed.
                            rt.mark_signed_out(message);
                        }
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            match usage_res {
                Ok(parsed) => match provider::ingest_direct(&desktop.dir, conn, &parsed, now) {
                    Ok(snap) => {
                        let revoked = snap.revoked;
                        a.direct_snapshots.insert(conn, Ok(snap));
                        if let Some(rt) = a.runtime.get_mut(&id) {
                            rt.view.needs_identity = false;
                            let result = if revoked { "identity_mismatch" } else { "success" };
                            if rt.last_result != Some(result) {
                                crate::diagnostics::event("agy_read", result);
                                rt.last_result = Some(result);
                            }
                        }
                        let (merged, _) =
                            a.merged_view_and_qa(&a.registry.get(id).unwrap().clone(), now);
                        if let Some(rt) = a.runtime.get_mut(&id) {
                            if revoked {
                                rt.mark_signed_out(merged.status);
                            } else {
                                rt.finish(Ok(merged), SystemTime::now());
                            }
                        }
                    }
                    Err(e) => {
                        if let Some(rt) = a.runtime.get_mut(&id) {
                            rt.finish(Err(e), SystemTime::now());
                        }
                    }
                },
                Err(err) => {
                    let code = err.code();
                    if let Some(rt) = a.runtime.get_mut(&id) {
                        if rt.last_result != Some(code) {
                            crate::diagnostics::event("agy_read", code);
                            rt.last_result = Some(code);
                        }
                        if err == google_antigravity::AgyError::IdentityMissing {
                            rt.require_google_identity();
                        } else if matches!(
                            err,
                            google_antigravity::AgyError::NotInstalled
                                | google_antigravity::AgyError::AuthRequired
                        ) {
                            rt.mark_signed_out(err.message().into());
                        } else {
                            rt.finish(Err(err.message().into()), SystemTime::now());
                        }
                    }
                }
            }
            #[cfg(target_os = "macos")]
            drop(probe);
            desktop.schedule_changed.notify_one();
            panel_changed(&app);
        });
        return Ok(());
    }

    if p.product != Product::Codex {
        if trigger == Trigger::Refresh {
            if let Some(c) = p.connection {
                a.snapshots.insert(c, provider::load(&desktop.dir, c));
            }
            desktop.schedule_changed.notify_one();
            panel_changed(&app);
            return Ok(());
        }
        return Err("공식 CLI에서 로그인해 주세요.".into());
    }
    let account = a.runtime.get_mut(&id).ok_or("계정 없음")?;
    if !account.start(trigger) {
        return Ok(());
    }
    let cancelled = if trigger == Trigger::Login {
        let (tx, rx) = oneshot::channel();
        account.cancel = Some(tx);
        Some(rx)
    } else {
        None
    };
    let home = p.home(&desktop.dir);
    drop(a);
    desktop.schedule_changed.notify_one();
    panel_changed(&app);
    tauri::async_runtime::spawn(async move {
        let result = match account::executable() {
            Ok(bin) => account::read(&bin, &home, cancelled).await,
            Err(e) => Err(e),
        };
        let desktop = app.state::<Desktop>();
        let mut a = desktop.accounts.lock().await;
        if let Some(account) = a.runtime.get_mut(&id) {
            let outcome = match &result {
                Err(_) => "failed",
                Ok(v) if !v.signed_in => "signed_out",
                Ok(_) => "success",
            };
            if account.last_result != Some(outcome) {
                crate::diagnostics::event("account_read", outcome);
                account.last_result = Some(outcome);
            }
            account.finish(result, SystemTime::now());
        }
        desktop.schedule_changed.notify_one();
        panel_changed(&app);
    });
    Ok(())
}
async fn schedule_account(app: AppHandle) {
    let desktop = app.state::<Desktop>();
    let handle = app.clone();
    let watcher = provider::watch_dir(&desktop.dir).ok().and_then(|path| {
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if event.is_err()
                    || event.is_ok_and(|e| {
                        !matches!(e.kind, notify::EventKind::Access(_))
                            && e.paths
                                .iter()
                                .any(|p| p.ends_with("quota.json") || p.ends_with("direct.json"))
                    })
                {
                    handle.state::<Desktop>().schedule_changed.notify_one();
                }
            })
            .ok()?;
        watcher
            .watch(&path, notify::RecursiveMode::Recursive)
            .ok()?;
        Some(watcher)
    });
    let mut last = None;
    loop {
        let mut a = desktop.accounts.lock().await;
        let now = chrono::Utc::now().timestamp();
        let mut delay = None;
        let mut due = Vec::new();
        let mut changed = false;
        for p in a.registry.profiles.clone() {
            let mut profile_wait: Option<Duration> = None;
            let mut push_wait = |d: Option<Duration>| {
                if let Some(d) = d {
                    profile_wait = Some(profile_wait.unwrap_or(Duration::MAX).min(d));
                }
            };

            if let Some(c) = p.connection {
                if a.mode != Mode::Manual || a.snapshots.contains_key(&c) {
                    let data = provider::load(&desktop.dir, c);
                    if a.mode != Mode::Manual || data.as_ref().is_ok_and(|s| s.revoked) {
                        changed |= a.snapshots.get(&c) != Some(&data);
                        a.snapshots.insert(c, data);
                    }
                }
                if p.product == Product::Antigravity && p.google_mode == GoogleMode::DirectCli {
                    if a.mode != Mode::Manual || a.direct_snapshots.contains_key(&c) {
                        let d_data = provider::load_direct(&desktop.dir, c);
                        if a.mode != Mode::Manual || d_data.as_ref().is_ok_and(|s| s.revoked) {
                            changed |= a.direct_snapshots.get(&c) != Some(&d_data);
                            a.direct_snapshots.insert(c, d_data);
                        }
                    }
                    let revoked = a
                        .snapshots
                        .get(&c)
                        .is_some_and(|s| s.as_ref().is_ok_and(|x| x.revoked))
                        || a.direct_snapshots
                            .get(&c)
                            .is_some_and(|s| s.as_ref().is_ok_and(|x| x.revoked));
                    if revoked {
                        if let Some(rt) = a.runtime.get_mut(&p.id) {
                            rt.mark_signed_out("계정 신원 확인 실패 · 재연결 필요".into());
                        }
                    }
                }
                let s_exp = a
                    .snapshots
                    .get(&c)
                    .and_then(|s| s.as_ref().ok())
                    .and_then(|s| s.deadline(now))
                    .map(|t| Duration::from_secs((t - now) as u64));
                let d_exp = a
                    .direct_snapshots
                    .get(&c)
                    .and_then(|s| s.as_ref().ok())
                    .and_then(|s| s.deadline(now))
                    .map(|t| Duration::from_secs((t - now) as u64));
                push_wait(s_exp);
                push_wait(d_exp);
                if watcher.is_none() && a.mode != Mode::Manual {
                    push_wait(Some(Duration::from_secs(60)));
                }
            }

            let can_poll_runtime = p.product == Product::Codex
                || (p.product == Product::Antigravity
                    && p.google_mode == GoogleMode::DirectCli
                    && p.connection.is_some()
                    && !a.pending_google.contains_key(&p.id));

            if can_poll_runtime {
                if let Some(account) = a.runtime.get(&p.id) {
                    #[cfg(target_os = "macos")]
                    let d = if p.product == Product::Antigravity
                        && (p.google_read_hold.is_some_and(GoogleReadHold::waits_for_user)
                            || desktop.google_probe.try_lock().is_err())
                    {
                        None
                    } else {
                        account.delay(SystemTime::now())
                    };
                    #[cfg(not(target_os = "macos"))]
                    let d = account.delay(SystemTime::now());
                    if d == Some(Duration::ZERO) {
                        due.push(p.id);
                    }
                    push_wait(d);
                    if p.product == Product::Codex {
                        push_wait(
                            account
                                .view
                                .deadline(now)
                                .map(|t| Duration::from_secs((t - now) as u64)),
                        );
                    }
                }
            }

            if let Some(d) = profile_wait {
                delay = Some(delay.unwrap_or(Duration::MAX).min(d));
            }
        }
        let pins: Vec<_> = a
            .registry
            .pins
            .iter()
            .filter_map(|id| a.registry.get(*id).ok())
            .map(|p| {
                #[cfg(any(target_os = "macos", windows))]
                if p.product == Product::Antigravity {
                    return a.google_tray_slot(p, now);
                }
                let (v, qa) = a.merged_view_and_qa(p, now);
                let matched = p.product == Product::Codex || a.is_qa_matched(p, &v, qa.as_ref());
                let pending = p.product != Product::Codex && v.remaining().is_some() && !matched;
                let (slot, next_update) = usage_tray_slot(p, a.registry.code(p), &v, pending, now);
                if let Some(wait) = next_update {
                    delay = Some(delay.unwrap_or(Duration::MAX).min(wait));
                }
                slot
            })
            .collect();
        drop(a);
        if last.as_ref() != Some(&pins) {
            tray::update_accounts(&app, &pins);
            last = Some(pins);
            changed = true;
        }
        if changed {
            panel_changed(&app);
        }
        if !due.is_empty() {
            for id in due {
                let _ = begin(app.clone(), id, Trigger::Timer).await;
            }
            continue;
        }
        match delay {
            None => desktop.schedule_changed.notified().await,
            Some(d) => {
                tokio::select! {
                    _ = tokio::time::sleep(d) => panel_changed(&app),
                    _ = desktop.schedule_changed.notified() => ()
                }
            }
        }
    }
}
#[tauri::command]
async fn refresh(app: AppHandle, id: Uuid) -> Result<(), String> {
    begin(app, id, Trigger::Refresh).await
}
#[tauri::command]
async fn login(app: AppHandle, id: Uuid) -> Result<(), String> {
    begin(app, id, Trigger::Login).await
}
#[tauri::command]
async fn cancel_login(app: AppHandle, id: Uuid) -> Result<(), String> {
    let desktop = app.state::<Desktop>();
    let mut a = desktop.accounts.lock().await;
    let had_pending = a.pending_google.contains_key(&id);
    a.release_transient(Some(id));
    #[cfg(target_os = "macos")]
    if had_pending {
        drop(a);
        desktop.schedule_changed.notify_one();
        panel_changed(&app);
        return Ok(());
    }
    let mut changed_registry = false;
    if had_pending
        && a.registry
            .get(id)
            .is_ok_and(|p| p.google_mode == GoogleMode::DirectCli && p.connection.is_none())
    {
        let mut next = a.registry.clone();
        next.apply(Edit::SetGoogleMode {
            id,
            mode: GoogleMode::OfficialScreen,
            transfer: false,
        })?;
        a.commit(&desktop.dir, next)?;
        changed_registry = true;
    }
    if !changed_registry {
        if let Some(tx) = a.runtime.get_mut(&id).and_then(|acc| acc.cancel.take()) {
            let _ = tx.send(());
        }
    }
    drop(a);
    desktop.schedule_changed.notify_one();
    panel_changed(&app);
    Ok(())
}

#[cfg(test)]
mod desktop_tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn codex_tray_selects_windows_by_account_plan_and_duration() {
        use serde_json::{json, Value};

        let mut profile = Registry::default().profiles.remove(0);
        profile.alias = "🚀".repeat(32);
        let now = 1_800_000_000;
        let five = json!({"windowDurationMins":300,"usedPercent":28,"resetsAt":now+300});
        let week = json!({"windowDurationMins":10080,"usedPercent":61,"resetsAt":now+600});
        let mut report = json!({"rateLimits": {"planType":"pro"}, "rateLimitsByLimitId": {
            "codex":{"primary":week, "secondary":five},
            "other":{"planType":"pro","primary":five,"secondary":week}
        }});
        let slot = |data: &Value, plan: Value, at| {
            let mut view = account::present(data.clone(), &plan).unwrap();
            view.checked = Some(now);
            usage_tray_slot(&profile, "O".into(), &view.current(at), false, at).0
        };
        let plus = slot(&report, json!("plus"), now);
        assert_eq!(plus.1, "72/39");
        assert!(plus.2.contains("Plus · 5시간 72% 남음 · 주간 39% 남음"));
        assert!(plus.3.contains("5시간 72% 주간 39%"));
        assert!(plus.3.encode_utf16().count() <= 63);
        let short_expired = slot(&report, json!("plus"), now + 300);
        assert_eq!(short_expired.1, "—/39");
        assert!(short_expired.2.contains("5시간 — (만료)"));
        assert!(short_expired.2.contains("주간 리셋까지"));
        assert_eq!(slot(&report, json!("plus"), now + 900).1, "—/—");

        report["rateLimitsByLimitId"]["codex"]["secondary"] = Value::Null;
        report["rateLimitsByLimitId"]["codex"]["primary"]["usedPercent"] = json!(39);
        for plan in ["prolite", "pro", "promax"] {
            assert_eq!(slot(&report, json!(plan), now).1, "61", "{plan}");
        }
        let bucket = &mut report["rateLimitsByLimitId"]["codex"];
        bucket["secondary"] = five.clone();
        bucket["planType"] = json!("plus");
        assert_eq!(slot(&report, json!("unknown"), now).1, "72/61");
        let conflict = slot(&report, json!("pro"), now);
        assert_eq!(conflict.1, "61%");
        assert!(conflict.2.contains("요금제 미확인"));
        assert_eq!(slot(&report, json!("new_plan"), now).1, "61%");

        let bucket = &mut report["rateLimitsByLimitId"]["codex"];
        bucket["planType"] = Value::Null;
        bucket["primary"]["resetsAt"] = json!(now + 100);
        let weekly_expired = slot(&report, json!("promax"), now + 100);
        assert_eq!(weekly_expired.1, "72/—");
        assert!(weekly_expired.2.contains("리셋 예정 시각 지남"));
        assert_eq!(slot(&report, json!("edu_pro"), now).1, "61%");
        report["rateLimitsByLimitId"]["codex"]["primary"] = five.clone();
        assert_eq!(slot(&report, json!("plus"), now).1, "—/—");
        report["rateLimitsByLimitId"]
            .as_object_mut()
            .unwrap()
            .remove("codex");
        assert_eq!(slot(&report, json!("plus"), now).1, "—/—");

        for (short, long, expected) in [(100, 25, "0/75"), (0, 0, "100/100")] {
            let legacy = json!({"rateLimits":{
                "primary":{"windowDurationMins":300,"usedPercent":short},
                "secondary":{"windowDurationMins":10080,"usedPercent":long}
            }});
            assert_eq!(slot(&legacy, json!("plus"), now).1, expected);
        }
        let legacy = json!({"rateLimits":{"primary":{
            "windowDurationMins":300,"usedPercent":99.5
        }}});
        assert_eq!(slot(&legacy, json!("plus"), now).1, "<1/—");
        assert_eq!(slot(&legacy, json!("pro"), now).1, "<1");
        let signed_out =
            usage_tray_slot(&profile, "O".into(), &account::View::default(), false, now).0;
        assert_eq!(signed_out.1, "—");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn codex_tray_keeps_plan_and_quota_with_each_pinned_profile() {
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        Registry::default().save(dir.path()).unwrap();
        let desktop = Desktop::new(dir.path().into());
        let mut accounts = desktop.accounts.lock().await;
        let mut registry = accounts.registry.clone();
        registry
            .apply(Edit::Add {
                product: Product::Codex,
                alias: "Plus fixture".into(),
            })
            .unwrap();
        let pro = Uuid::nil();
        let plus = registry.profiles.last().unwrap().id;
        registry.apply(Edit::Pins { ids: vec![plus, pro] }).unwrap();
        accounts.commit(dir.path(), registry).unwrap();

        let mut report = json!({"rateLimits": {
            "primary":{"windowDurationMins":300,"usedPercent":28},
            "secondary":{"windowDurationMins":10080,"usedPercent":61}
        }});
        let plus_view = account::present(report.clone(), &json!("plus")).unwrap();
        let now = plus_view.checked.unwrap();
        report["rateLimits"]["primary"] = serde_json::Value::Null;
        report["rateLimits"]["secondary"]["usedPercent"] = json!(39);
        let mut pro_view = account::present(report, &json!("pro")).unwrap();
        pro_view.checked = Some(now);
        let finished = SystemTime::now();
        accounts.runtime.get_mut(&plus).unwrap().finish(Ok(plus_view), finished);
        accounts.runtime.get_mut(&pro).unwrap().finish(Ok(pro_view.clone()), finished);

        let pinned_labels = |accounts: &Accounts| {
            accounts.registry.pins.iter().map(|id| {
                let profile = accounts.registry.get(*id).unwrap();
                let (view, _) = accounts.merged_view_and_qa(profile, now);
                usage_tray_slot(profile, accounts.registry.code(profile), &view, false, now).0.1
            }).collect::<Vec<_>>()
        };
        assert_eq!(pinned_labels(&accounts), ["72/39", "61"]);
        accounts.registry.apply(Edit::Pins { ids: vec![pro, plus] }).unwrap();
        assert_eq!(pinned_labels(&accounts), ["61", "72/39"]);
        let runtime = accounts.runtime.get_mut(&plus).unwrap();
        assert!(runtime.start(Trigger::Login));
        assert!(!runtime.start(Trigger::Refresh));
        assert_eq!(pinned_labels(&accounts), ["61", "—"]);
        accounts.runtime.get_mut(&plus).unwrap().finish(Ok(pro_view), finished);
        assert_eq!(pinned_labels(&accounts), ["61", "61"]);
        accounts.runtime.get_mut(&plus).unwrap().finish(Ok(account::View::default()), finished);
        assert_eq!(pinned_labels(&accounts), ["61", "—"]);
    }

    #[cfg(windows)]
    #[test]
    fn codex_tray_shows_weekly_time_separately_from_quota() {
        let mut profile = Registry::default().profiles.remove(0);
        profile.alias = "🚀".repeat(32);
        let now = 1_800_000_000;
        let reset = now + 561_600; // 6 days, 12 hours
        let mut report = serde_json::json!({"rateLimits": {}, "rateLimitsByLimitId": {
            "codex": {"limitName": "Test", "secondary": {
                "windowDurationMins": 10080, "usedPercent": 39, "resetsAt": reset
            }},
            "other": {"limitName": "Test", "secondary": {
                "windowDurationMins": 10080, "usedPercent": 0, "resetsAt": now
            }}
        }});
        let slot = |data, at| {
            let view = account::present(data, &serde_json::Value::Null).unwrap();
            usage_tray_slot(&profile, "O".into(), &view, false, at)
        };
        let ((_, label, menu, tooltip), delay) = slot(report.clone(), now);
        assert_eq!(label, "61%");
        assert!(menu.contains("61% 남음 · 주간 리셋까지 6.5일 · 주기의 92.9% 남음"));
        assert!(tooltip.contains("61% 남음 · 주간 리셋 6.5일(92.9%)"));
        assert!(tooltip.encode_utf16().count() <= 63);
        assert_eq!(delay, Some(Duration::from_secs(60)));

        let group = &mut report["rateLimitsByLimitId"]["codex"];
        group["primary"] = serde_json::json!({"windowDurationMins": 300, "usedPercent": 10});
        let ((_, label, menu, _), _) = slot(report.clone(), reset - 302_400);
        assert_eq!(label, "90%");
        assert!(menu.contains("5시간 · 90% 남음 · 주간 리셋까지 3.5일 · 주기의 50.0% 남음"));
        let ((_, _, menu, _), delay) = slot(report.clone(), reset - 1);
        assert!(menu.contains("0.1일 미만 · 주기의 0.1% 미만"));
        assert_eq!(delay, Some(Duration::from_secs(1)));
        let ((_, _, menu, _), delay) = slot(report.clone(), reset);
        assert!(menu.contains("리셋 예정 시각 지남"));
        assert_eq!(delay, None);
        report["rateLimitsByLimitId"]["codex"]["secondary"]["resetsAt"] = serde_json::Value::Null;
        let ((_, _, menu, _), delay) = slot(report.clone(), now);
        assert!(menu.contains("주간 리셋 시각 미제공"));
        assert_eq!(delay, None);
        report["rateLimitsByLimitId"]["codex"]["secondary"] = serde_json::Value::Null;
        let ((_, _, menu, _), delay) = slot(report, now);
        assert!(!menu.contains("주간"));
        assert_eq!(delay, None);
    }

    #[test]
    fn antigravity_official_reset_accepts_one_hour_on_either_side() {
        let midnight = 86_400;
        let mut row = account::Row {
            name: "gemini-weekly".into(),
            slot: "statusLine".into(),
            remaining: Some(74.6),
            reset: Some(midnight),
            minutes: None,
            representative: true,
        };
        assert!(verify_official_row(Product::Antigravity, &row, 75.0, Some(midnight)).is_ok());
        assert!(verify_official_row(Product::Antigravity, &row, 74.0, Some(midnight)).is_err());
        assert!(verify_official_row(Product::Claude, &row, 75.0, Some(midnight)).is_err());
        assert!(verify_official_row(Product::Claude, &row, 74.6, Some(midnight)).is_ok());
        assert!(verify_official_row(Product::Claude, &row, 74.6, Some(midnight + 1)).is_err());

        for bucket in ["gemini-5h", "gemini-weekly"] {
            row.name = bucket.into();
            for (offset, accepted) in [(-3601, false), (-3600, true), (3600, true), (3601, false)] {
                row.reset = Some(midnight + offset);
                assert_eq!(
                    verify_official_row(Product::Antigravity, &row, 75.0, Some(midnight)).is_ok(),
                    accepted,
                    "{bucket}: {offset} seconds from midnight"
                );
            }
        }
        row.reset = None;
        assert!(verify_official_row(Product::Antigravity, &row, 75.0, Some(midnight)).is_err());
    }

    #[test]
    fn full_gemini_five_hour_limit_can_be_verified_without_a_reset() {
        let mut snapshot = provider::Snapshot::default();
        let five = "gemini-5h";
        let weekly = "gemini-weekly";
        let mut buckets = [
            (five.to_owned(), (Some(100.0), None)),
            (weekly.to_owned(), (Some(100.0), None)),
        ]
        .into();
        snapshot.observe_direct("1.5.25", &buckets, false, 1000);
        for (direct, statusline) in [(Some(&snapshot), None), (None, Some(&snapshot))] {
            let (view, qa) = provider::merged_antigravity_view(direct, statusline, Some(five), 1001);
            assert_eq!(qa.unwrap().2, five);
            let row = view.rows.iter().find(|r| r.representative).unwrap();
            assert!(verify_official_row(Product::Antigravity, row, 100.0, None).is_ok());
            assert!(verify_official_row(Product::Antigravity, row, 99.0, None).is_err());
            assert!(verify_official_row(Product::Claude, row, 100.0, None).is_err());
            let (_, stale) = provider::merged_antigravity_view(direct, statusline, Some(five), 1900);
            assert!(stale.is_none());
            let (view, qa) = provider::merged_antigravity_view(direct, statusline, Some(weekly), 1001);
            assert!(qa.is_none());
            let row = view.rows.iter().find(|r| r.representative).unwrap();
            assert!(verify_official_row(Product::Antigravity, row, 100.0, None).is_err());
        }
        buckets.insert(five.to_owned(), (Some(99.9), Some(5000)));
        snapshot.observe_direct("1.5.25", &buckets, false, 1002);
        let (view, _) = provider::merged_antigravity_view(Some(&snapshot), None, Some(five), 1002);
        let row = view.rows.iter().find(|r| r.representative).unwrap();
        assert!(verify_official_row(Product::Antigravity, row, 100.0, None).is_err());
        assert!(verify_official_row(Product::Antigravity, row, 100.0, Some(5000)).is_ok());
    }

    #[tokio::test]
    async fn legacy_home_migration_and_independent_account_operations() {
        let dir = tempfile::tempdir().unwrap();
        storage::save(&dir.path().join("refresh-mode.json"), &Mode::Manual).unwrap();
        for _ in 0..2 {
            let desktop = Desktop::new(dir.path().into());
            let a = desktop.accounts.lock().await;
            assert_eq!(a.registry.profiles.len(), 1);
            assert_eq!(
                a.registry.profiles[0].home(dir.path()),
                dir.path().join("CodexHome")
            );
            assert_eq!(a.runtime[&Uuid::nil()].delay(SystemTime::now()), None);
        }
        let desktop = Desktop::new(dir.path().into());
        let mut a = desktop.accounts.lock().await;
        let mut next = a.registry.clone();
        next.apply(Edit::Add {
            product: Product::Codex,
            alias: "B".into(),
        })
        .unwrap();
        let b = next.profiles[1].id;
        next.apply(Edit::Pins {
            ids: vec![Uuid::nil(), b],
        })
        .unwrap();
        assert_eq!(next.code(&next.profiles[1]), "O2");
        assert_ne!(
            next.profiles[0].home(dir.path()),
            next.profiles[1].home(dir.path())
        );
        a.commit(dir.path(), next).unwrap();
        assert!(a
            .runtime
            .get_mut(&Uuid::nil())
            .unwrap()
            .start(Trigger::Refresh));
        let second = a.runtime.get_mut(&b).unwrap();
        assert!(second.start(Trigger::Login));
        let (tx, mut rx) = oneshot::channel();
        second.cancel = Some(tx);
        second.cancel.take().unwrap().send(()).unwrap();
        assert!(rx.try_recv().is_ok());
        assert!(a.runtime[&Uuid::nil()].view.busy);
        let mut next = a.registry.clone();
        next.apply(Edit::Remove { id: Uuid::nil() }).unwrap();
        a.commit(dir.path(), next).unwrap();
        assert!(!a.runtime.contains_key(&Uuid::nil()));
        assert!(a.runtime[&b].view.signing_in);
        let r = Registry::load(dir.path()).unwrap();
        assert_eq!(r.pins, vec![b]);
        assert_eq!(r.profiles.len(), 1);
    }
    #[tokio::test]
    async fn unreadable_registry_remains_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.json");
        std::fs::write(&path, b"invalid").unwrap();
        let desktop = Desktop::new(dir.path().into());
        let mut a = desktop.accounts.lock().await;
        assert!(a.registry.profiles.is_empty());
        assert!(a.commit(dir.path(), Registry::default()).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"invalid");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn google_hold_survives_restart_and_only_pauses_its_connection() {
        use google_antigravity::AgyError;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        storage::save(&root.join("refresh-mode.json"), &Mode::Adaptive).unwrap();
        let desktop = Desktop::new(root.into());
        let mut a = desktop.accounts.lock().await;
        let mut next = a.registry.clone();
        next.apply(Edit::Add { product: Product::Antigravity, alias: "Google".into() }).unwrap();
        let id = next.profiles[1].id;
        next.apply(Edit::SetGoogleMode { id, mode: GoogleMode::DirectCli, transfer: false }).unwrap();
        let email = "qa@example.test";
        let digest = provider::digest(root, email, true).unwrap();
        let report = google_antigravity::parse_usage_json(
            r#"{"email":"qa@example.test","quota":{"gemini-weekly":{"remaining_fraction":0.7}}}"#,
            "1.5.25",
        ).unwrap();
        let now = chrono::Utc::now().timestamp();
        save_google_bind(&mut a, root, next, id, digest, provider::Snapshot::from_report(&report, now))
            .unwrap();
        let conn = a.registry.get(id).unwrap().connection.unwrap();
        finish_macos_google_error(&mut a, root, id, &AgyError::UnverifiedCli).unwrap();
        assert_eq!(a.runtime[&id].delay(SystemTime::now()), None);
        drop(a);
        let upgraded = Desktop::new(root.into());
        let mut a = upgraded.accounts.lock().await;
        assert_eq!(a.runtime[&id].delay(SystemTime::now()), Some(Duration::ZERO));
        finish_macos_google_error(&mut a, root, id, &AgyError::AuthRequired).unwrap();
        drop(a);

        let restarted = Desktop::new(root.into());
        let mut a = restarted.accounts.lock().await;
        let p = a.registry.get(id).unwrap();
        assert_eq!(p.connection, Some(conn));
        assert_eq!(p.google_read_hold, Some(GoogleReadHold::Login));
        assert_eq!(a.runtime[&id].delay(SystemTime::now()), None);
        assert_eq!(a.runtime[&Uuid::nil()].delay(SystemTime::now()), Some(Duration::ZERO));
        assert!(!finish_macos_google_report(&mut a, root, id, conn, &report, now + 1).unwrap());
        assert_eq!(Registry::load(root).unwrap().get(id).unwrap().google_read_hold, None);
        assert!(a.runtime[&id].delay(SystemTime::now()).is_some());
        finish_macos_google_error(&mut a, root, id, &AgyError::Timeout).unwrap();
        let view = a.merged_view_and_qa(a.registry.get(id).unwrap(), now + 1).0;
        assert_eq!(view.checked, Some(now + 1));
        assert!(view.status.starts_with("조회 지연"));
        assert!(a.runtime[&id].delay(SystemTime::now()).is_some());
        assert_eq!(a.registry.get(id).unwrap().google_read_hold, None);
    }

    #[tokio::test]
    async fn single_direct_google_slot_transient_shrink_and_hybrid_qa_gate() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Verify leftover temp launcher artifacts are wiped at Desktop::new startup:
        let workdir = root.join("antigravity-workdir");
        std::fs::create_dir_all(&workdir).unwrap();
        std::fs::write(workdir.join("bootstrap.command"), "stale").unwrap();
        std::fs::write(workdir.join("install.sh"), "stale").unwrap();

        let desktop = Desktop::new(root.into());
        assert!(!workdir.join("bootstrap.command").exists());
        assert!(!workdir.join("install.sh").exists());

        let mut a = desktop.accounts.lock().await;
        let mut next = a.registry.clone();
        next.apply(Edit::Add {
            product: Product::Antigravity,
            alias: "G-One".into(),
        })
        .unwrap();
        next.apply(Edit::Add {
            product: Product::Antigravity,
            alias: "G-Two".into(),
        })
        .unwrap();
        let g1 = next.profiles[1].id;
        let g2 = next.profiles[2].id;
        next.apply(Edit::SetGoogleMode {
            id: g1,
            mode: GoogleMode::DirectCli,
            transfer: false,
        })
        .unwrap();
        assert!(next
            .apply(Edit::SetGoogleMode {
                id: g2,
                mode: GoogleMode::DirectCli,
                transfer: false,
            })
            .is_err());
        next.apply(Edit::SetGoogleMode {
            id: g2,
            mode: GoogleMode::DirectCli,
            transfer: true,
        })
        .unwrap();
        assert_eq!(
            next.get(g1).unwrap().google_mode,
            GoogleMode::OfficialScreen
        );
        assert_eq!(next.get(g2).unwrap().google_mode, GoogleMode::DirectCli);
        a.commit(root, next).unwrap();

        // Populate transient buffers and verify finalize_google_bind releases capacity to 0:
        #[cfg(target_os = "macos")]
        let intent = MacGoogleBindIntent::capture(&a.registry, g2, false).unwrap();
        a.pending_google.insert(
            g2,
            PendingGoogleBind {
                #[cfg(target_os = "macos")]
                intent,
                masked_email: "g***@e***.test".into(),
                digest: vec![0; 32],
                snapshot: Default::default(),
            },
        );
        a.manual_login_cmd.insert(g2, "'agy' acp --login".into());

        let digest = provider::digest(root, "google.user@example.test", true).unwrap();
        let mut buckets = std::collections::BTreeMap::new();
        buckets.insert("gemini-5h".to_owned(), (Some(78.5), Some(4_102_444_800)));
        buckets.insert("3p-weekly".to_owned(), (Some(100.0), Some(4_102_444_800)));
        let mut snapshot = provider::Snapshot::default();
        snapshot.observe_direct(
            "1.5.2-rc.1",
            &buckets,
            false,
            chrono::Utc::now().timestamp(),
        );
        a.runtime.get_mut(&g2).unwrap().last_result = Some("auth_required");
        finalize_google_bind(&mut a, root, g2, digest, snapshot).unwrap();

        assert_eq!(a.pending_google.capacity(), 0);
        assert_eq!(a.manual_login_cmd.capacity(), 0);

        let now = chrono::Utc::now().timestamp();
        let p2 = a.registry.get(g2).unwrap().clone();
        let (view, qa) = a.merged_view_and_qa(&p2, now);
        assert_eq!(view.remaining(), Some(78.5));
        assert_eq!(
            qa,
            Some(("agy-usage", "1.5.2-rc.1".into(), "gemini-5h".into()))
        );
        assert!(!a.is_qa_matched(&p2, &view, qa.as_ref()));

        let conn = p2.connection.unwrap();
        let mut verified = a.registry.clone();
        let vp = verified.get_mut(g2).unwrap();
        vp.qa_match = Some(("1.5.2-rc.1".into(), "gemini-5h".into()));
        vp.qa_source = Some("agy-usage".into());
        a.commit(root, verified).unwrap();
        let p2 = a.registry.get(g2).unwrap().clone();
        let (view, qa_after) = a.merged_view_and_qa(&p2, now);
        assert!(a.is_qa_matched(&p2, &view, qa_after.as_ref()));

        // The panel view includes the in-flight flag while the direct read is running.
        assert!(a.runtime.get_mut(&g2).unwrap().start(Trigger::Refresh));
        let (merged, _) = a.merged_view_and_qa(&p2, now);
        assert!(merged.busy);
        let finished = SystemTime::now();
        let account = a.runtime.get_mut(&g2).unwrap();
        account.finish(Ok(merged), finished);
        assert!(!account.view.busy);
        assert_eq!(account.delay(finished), Some(Duration::from_secs(300)));
        assert!(account.start(Trigger::Refresh));

        for file in [
            root.join("accounts.json"),
            root.join("statusline")
                .join(conn.to_string())
                .join("binding.json"),
            root.join("statusline")
                .join(conn.to_string())
                .join("direct.json"),
        ] {
            let text = std::fs::read_to_string(file).unwrap();
            assert!(!text.contains("google.user@example.test"));
        }

        let wrong = google_antigravity::ParsedUsage {
            confirmed_windows: Default::default(),
            from_statusline: true,
            version: "1.5.2-rc.1".into(),
            email: "different.account@example.test".into(),
            buckets,
            cached: false,
        };
        let revoked_snap = provider::ingest_direct(root, conn, &wrong, now + 10).unwrap();
        assert!(revoked_snap.revoked);
        a.direct_snapshots.insert(conn, Ok(revoked_snap));
        let (v_after, qa_revoked) = a.merged_view_and_qa(&p2, now + 10);
        assert_eq!(v_after.label(), "—");
        assert!(!a.is_qa_matched(&p2, &v_after, qa_revoked.as_ref()));
    }

    #[tokio::test]
    async fn google_menu_pair_keeps_window_order_and_expires_each_side() {
        let dir = tempfile::tempdir().unwrap();
        let desktop = Desktop::new(dir.path().into());
        let mut a = desktop.accounts.lock().await;
        let mut registry = a.registry.clone();
        registry
            .apply(Edit::Add {
                product: Product::Antigravity,
                alias: "G".into(),
            })
            .unwrap();
        let p = registry.profiles.last_mut().unwrap();
        let conn = Uuid::new_v4();
        p.connection = Some(conn);
        p.google_mode = GoogleMode::DirectCli;
        p.bucket = Some("gemini-weekly".into());
        p.qa_match = Some(("1.5.25".into(), "gemini-5h".into()));
        p.qa_source = Some("statusline".into());
        let profile = p.clone();
        a.commit(dir.path(), registry).unwrap();
        let report = google_antigravity::ParsedUsage {
            email: "demo@example.test".into(),
            version: "1.5.25".into(),
            cached: false,
            from_statusline: true,
            buckets: [
                ("gemini-5h".into(), (Some(0.0), Some(1100))),
                ("gemini-weekly".into(), (Some(74.6), Some(5000))),
                ("3p-weekly".into(), (Some(100.0), Some(5000))),
            ]
            .into(),
            confirmed_windows: ["gemini-weekly".into()].into(),
        };
        a.direct_snapshots
            .insert(conn, Ok(provider::Snapshot::from_report(&report, 1000)));
        assert_eq!(a.google_tray_slot(&profile, 1050).1, "0/75");
        let (view, qa) = a.merged_view_and_qa(&profile, 1050);
        assert!(a.is_qa_matched(&profile, &view, qa.as_ref()));
        assert_eq!(a.google_tray_slot(&profile, 1100).1, "—/75");
        assert_eq!(a.google_tray_slot(&profile, 1900).1, "—/—");
        let mut unchecked = report;
        unchecked.confirmed_windows.clear();
        a.direct_snapshots
            .insert(conn, Ok(provider::Snapshot::from_report(&unchecked, 1000)));
        assert_eq!(a.google_tray_slot(&profile, 1050).1, "0/—");
    }

    #[tokio::test]
    async fn legacy_v023_antigravity_accounts_migrate_and_duplicate_direct_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pid = Uuid::new_v4();
        let conn = provider::bind(
            root,
            Product::Antigravity,
            None,
            Some("legacy@example.test".into()),
        )
        .await
        .unwrap();
        let legacy_json = serde_json::json!({
            "profiles": [{
                "id": pid,
                "product": "antigravity",
                "alias": "LegacyG",
                "connection": conn,
                "bucket": "gemini-weekly",
                "qa_match": ["1.4.0", "gemini-weekly"]
            }],
            "pins": [pid]
        });
        std::fs::write(root.join("accounts.json"), legacy_json.to_string()).unwrap();
        let reg = Registry::load(root).unwrap();
        assert_eq!(reg.profiles[0].google_mode, GoogleMode::StatusLineOnly);
        assert_eq!(
            reg.profiles[0].qa_match,
            Some(("1.4.0".into(), "gemini-weekly".into()))
        );
        assert_eq!(reg.profiles[0].effective_qa_source(), Some("statusline"));

        let corrupt = serde_json::json!({
            "profiles": [
                {"id": Uuid::new_v4(), "product": "antigravity", "alias": "A", "connection": null, "bucket": null, "googleMode": "directCli"},
                {"id": Uuid::new_v4(), "product": "antigravity", "alias": "B", "connection": null, "bucket": null, "googleMode": "directCli"}
            ],
            "pins": []
        });
        std::fs::write(root.join("accounts.json"), corrupt.to_string()).unwrap();
        assert!(Registry::load(root).is_err());
    }
}

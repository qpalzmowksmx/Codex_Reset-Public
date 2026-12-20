use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

pub const WEEK_MINUTES: i64 = 7 * 24 * 60;
const FIVE_HOUR_MINUTES: i64 = 5 * 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodexPlan {
    Plus,
    Pro(&'static str),
    Other(&'static str),
    Unknown,
}

impl CodexPlan {
    pub fn label(self) -> &'static str {
        match self {
            Self::Plus => "Plus",
            Self::Pro(label) | Self::Other(label) => label,
            Self::Unknown => "요금제 미확인",
        }
    }

    fn from_value(value: &Value) -> Self {
        match value.as_str() {
            Some("plus") => Self::Plus,
            Some("prolite") => Self::Pro("Pro Lite"),
            Some("pro") => Self::Pro("Pro"),
            Some("promax") => Self::Pro("Pro Max"),
            Some("free") => Self::Other("Free"),
            Some("go") => Self::Other("Go"),
            Some(
                "team"
                | "business"
                | "self_serve_business_prolite"
                | "self_serve_business_usage_based",
            ) => Self::Other("Business"),
            Some(
                "enterprise" | "ent26" | "enterprise_cbp_automation" | "enterprise_cbp_usage_based",
            ) => Self::Other("Enterprise"),
            Some("edu" | "edu_plus" | "edu_pro") => Self::Other("Edu"),
            Some("sci" | "sci_plus") => Self::Other("Science"),
            _ => Self::Unknown,
        }
    }

    fn resolve(account: &Value, bucket: &Value) -> Self {
        let missing = |value: &Value| value.is_null() || value.as_str() == Some("unknown");
        if missing(account) {
            return Self::from_value(bucket);
        }
        let plan = Self::from_value(account);
        let quota_plan = Self::from_value(bucket);
        if missing(bucket)
            || quota_plan == plan
            || matches!((plan, quota_plan), (Self::Pro(_), Self::Pro(_)))
        {
            plan
        } else {
            Self::Unknown
        }
    }
}

#[derive(Clone)]
pub struct CodexTray {
    pub plan: CodexPlan,
    pub five_hour: Option<usize>,
    pub weekly: Option<usize>,
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    pub status: String,
    pub rows: Vec<Row>,
    #[serde(skip)]
    pub codex_weekly_row: Option<usize>,
    #[serde(skip)]
    pub codex_tray: Option<CodexTray>,
    pub credits: Option<u32>,
    pub credit_expiries: Vec<Option<i64>>,
    pub checked: Option<i64>,
    pub busy: bool,
    pub signed_in: bool,
    pub signing_in: bool,
    pub installing: bool,
    pub needs_identity: bool,
}

#[derive(Clone, Serialize)]
pub struct Row {
    pub name: String,
    pub slot: String,
    pub remaining: Option<f64>,
    pub minutes: Option<i64>,
    pub reset: Option<i64>,
    pub representative: bool,
}

impl View {
    pub fn deadline(&self, now: i64) -> Option<i64> {
        let expiry = self.checked?.saturating_add(900);
        self.rows
            .iter()
            .filter(|r| r.remaining.is_some())
            .map(|r| r.reset.unwrap_or(expiry).min(expiry))
            .filter(|t| *t > now)
            .min()
    }

    pub fn current(&self, now: i64) -> Self {
        let mut view = self.clone();
        for row in &mut view.rows {
            if self.window_expired(row, now) {
                row.remaining = None;
            }
        }
        if self.remaining().is_some() && view.remaining().is_none() {
            view.status = "한도 만료 · 새로고침 필요".into();
        }
        view
    }
    pub fn window_expired(&self, row: &Row, now: i64) -> bool {
        self.checked
            .is_some_and(|t| now < t || now >= t.saturating_add(900))
            || row.reset.is_some_and(|t| t <= now)
    }
    pub fn remaining(&self) -> Option<f64> {
        self.rows
            .iter()
            .find(|r| r.representative)
            .and_then(|r| r.remaining)
    }

    pub fn label(&self) -> String {
        remaining_label(self.remaining())
    }
}

pub fn remaining_label(remaining: Option<f64>) -> String {
    match remaining {
        Some(v) if v > 0.0 && v < 1.0 => "<1%".into(),
        Some(v) => format!("{}%", v.floor()),
        None => "—".into(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Window {
    used_percent: Option<f64>,
    window_duration_mins: Option<i64>,
    resets_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bucket {
    limit_id: Option<String>,
    limit_name: Option<String>,
    #[serde(default)]
    plan_type: Value,
    primary: Option<Window>,
    secondary: Option<Window>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Credits {
    available_count: Option<u32>,
    credits: Option<Vec<CreditDetail>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreditDetail {
    status: Option<String>,
    expires_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Limits {
    rate_limits: Bucket,
    rate_limits_by_limit_id: Option<BTreeMap<String, Bucket>>,
    rate_limit_reset_credits: Option<Credits>,
}

pub(crate) fn present(data: Value, account_plan: &Value) -> Result<View, String> {
    let limits: Limits =
        serde_json::from_value(data).map_err(|_| "Codex 한도 응답 형식을 확인할 수 없습니다.")?;
    let mut buckets = limits.rate_limits_by_limit_id.unwrap_or_default();
    if buckets.is_empty() {
        let id = limits
            .rate_limits
            .limit_id
            .clone()
            .unwrap_or_else(|| "codex".into());
        buckets.insert(id, limits.rate_limits);
    }
    let main = buckets.remove_entry("codex");
    let plan = CodexPlan::resolve(
        account_plan,
        main.as_ref()
            .map_or(&Value::Null, |(_, bucket)| &bucket.plan_type),
    );
    let mut rows = Vec::new();
    let mut selected = false;
    let mut codex_weekly_row = None;
    let mut codex_tray = CodexTray {
        plan,
        five_hour: None,
        weekly: None,
    };
    for (key, bucket) in main.into_iter().chain(buckets) {
        let is_main = key == "codex";
        let first = rows.len();
        let name = bucket.limit_name.unwrap_or(key);
        for (slot, window) in [("primary", bucket.primary), ("secondary", bucket.secondary)] {
            if let Some(w) = window {
                let remaining = w
                    .used_percent
                    .filter(|n| (0.0..=100.0).contains(n))
                    .map(|n| 100.0 - n);
                let representative = !selected && remaining.is_some();
                selected |= representative;
                rows.push(Row {
                    name: name.clone(),
                    slot: slot.into(),
                    remaining,
                    minutes: w.window_duration_mins,
                    reset: w.resets_at,
                    representative,
                });
            }
        }
        // Only pair windows from this bucket; display names need not be unique.
        let group = &rows[first..];
        if is_main {
            let unique_window = |minutes| {
                let mut matches = group
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.minutes == Some(minutes));
                let (offset, _) = matches.next()?;
                matches.next().is_none().then_some(first + offset)
            };
            codex_tray.five_hour = unique_window(FIVE_HOUR_MINUTES);
            codex_tray.weekly = unique_window(WEEK_MINUTES);
        }
        if let Some(rep) = group.iter().position(|r| r.representative) {
            codex_weekly_row = if group[rep].minutes == Some(WEEK_MINUTES) {
                Some(first + rep)
            } else {
                group
                    .iter()
                    .position(|r| r.minutes == Some(WEEK_MINUTES))
                    .map(|offset| first + offset)
            };
        }
    }
    let summary = limits.rate_limit_reset_credits.as_ref();
    let credits = summary.and_then(|s| s.available_count);
    let mut credit_expiries: Vec<_> = summary
        .filter(|_| credits != Some(0))
        .and_then(|s| s.credits.as_ref())
        .into_iter()
        .flatten()
        .filter(|c| c.status.as_deref() == Some("available"))
        .map(|c| c.expires_at)
        .collect();
    credit_expiries.sort_unstable_by_key(|expiry| (expiry.is_none(), *expiry));
    Ok(View {
        status: if selected {
            "".into()
        } else {
            "시간창 정보 없음".into()
        },
        rows,
        codex_weekly_row,
        codex_tray: Some(codex_tray),
        signed_in: true,
        credits,
        credit_expiries,
        checked: Some(chrono::Utc::now().timestamp()),
        busy: false,
        signing_in: false,
        needs_identity: false,
        installing: false,
    })
}

pub fn executable() -> Result<PathBuf, String> {
    let current = std::env::current_exe().map_err(|_| "앱 경로 확인 실패")?;
    Ok(current.with_file_name(format!("codex{}", std::env::consts::EXE_SUFFIX)))
}

struct Server {
    _child: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    id: u32,
    login_event: Option<Value>,
}

impl Server {
    async fn start(binary: &Path, home: &Path) -> Result<Self, String> {
        let mut dir = std::fs::DirBuilder::new();
        dir.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dir.mode(0o700);
        }
        dir.create(home).map_err(|_| "전용 Codex 홈 생성 실패")?;
        let mut cmd = Command::new(binary);
        cmd.args([
            "-c",
            "cli_auth_credentials_store=\"file\"",
            "app-server",
            "--listen",
            "stdio://",
        ])
        .current_dir(home)
        .env_clear()
        .env("CODEX_HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
        for key in [
            "HOME",
            "PATH",
            "TMPDIR",
            "TMP",
            "TEMP",
            "USERPROFILE",
            "SystemRoot",
            "LOCALAPPDATA",
            "APPDATA",
            "LANG",
            "HTTPS_PROXY",
            "NO_PROXY",
            "SSL_CERT_FILE",
        ] {
            if let Some(v) = std::env::var_os(key) {
                cmd.env(key, v);
            }
        }
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        let mut child = cmd
            .spawn()
            .map_err(|_| "포함된 공식 Codex를 실행할 수 없습니다.")?;
        let input = child.stdin.take().ok_or("Codex 입력 연결 실패")?;
        let output = BufReader::new(child.stdout.take().ok_or("Codex 출력 연결 실패")?).lines();
        let mut s = Self {
            _child: child,
            input,
            output,
            id: 0,
            login_event: None,
        };
        s.request("initialize", Some(json!({"clientInfo":{"name":"codex_quota_bar","version":env!("CARGO_PKG_VERSION")}}))).await?;
        s.send(json!({"method":"initialized","params":{}})).await?;
        Ok(s)
    }

    async fn send(&mut self, msg: Value) -> Result<(), String> {
        self.input
            .write_all(format!("{msg}\n").as_bytes())
            .await
            .map_err(|_| "Codex 연결이 종료되었습니다.".to_string())
    }

    async fn message(&mut self) -> Result<Value, String> {
        let line = self
            .output
            .next_line()
            .await
            .map_err(|_| "Codex 응답 읽기 실패")?
            .ok_or("Codex 연결 종료")?;
        serde_json::from_str(&line).map_err(|_| "Codex JSON 응답 오류".into())
    }

    async fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value, String> {
        self.id += 1;
        let mut msg = json!({"id":self.id,"method":method});
        if let Some(p) = params {
            msg["params"] = p;
        }
        timeout(Duration::from_secs(45), async {
            self.send(msg).await?;
            loop {
                let mut reply = self.message().await?;
                if reply["method"] == "account/login/completed" {
                    self.login_event = Some(reply["params"].clone());
                }
                if reply.get("method").is_some() || reply["id"] != self.id {
                    continue;
                }
                if let Some(code) = reply.pointer("/error/code") {
                    return Err(format!(
                        "Codex {method} 실패 ({code}). 연결 또는 로그인을 확인해 주세요."
                    ));
                }
                return reply
                    .get_mut("result")
                    .map(Value::take)
                    .ok_or_else(|| "Codex 결과 누락".into());
            }
        })
        .await
        .map_err(|_| "Codex 응답 시간 초과")?
    }

    async fn login(
        &mut self,
        mut cancel: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<(), String> {
        let result = self
            .request("account/login/start", Some(json!({"type":"chatgpt"})))
            .await?;
        let id = result["loginId"].as_str().ok_or("로그인 ID 누락")?;
        let url = url::Url::parse(result["authUrl"].as_str().ok_or("로그인 주소 누락")?)
            .map_err(|_| "로그인 주소 오류")?;
        if url.scheme() != "https"
            || !matches!(url.host_str(), Some("auth.openai.com" | "chatgpt.com"))
        {
            return Err("공식 로그인 주소를 확인할 수 없습니다.".into());
        }
        if cancel.try_recv().is_ok() {
            self.request("account/login/cancel", Some(json!({"loginId":id})))
                .await?;
            return Err("로그인을 취소했습니다.".into());
        }
        open::that_detached(url.as_str()).map_err(|_| "기본 브라우저 열기 실패")?;
        timeout(Duration::from_secs(300), async {
            loop {
                if let Some(event) = self.login_event.take() {
                    if event["loginId"] == id {
                        return if event["success"] == true {
                            Ok(())
                        } else {
                            Err("로그인이 완료되지 않았습니다.".into())
                        };
                    }
                }
                let msg = tokio::select! {
                    msg = self.message() => msg?,
                    _ = &mut cancel => {
                        self.request("account/login/cancel", Some(json!({"loginId":id}))).await?;
                        return Err("로그인을 취소했습니다.".into());
                    }
                };
                if msg["method"] == "account/login/completed" {
                    self.login_event = Some(msg["params"].clone());
                }
            }
        })
        .await
        .map_err(|_| "로그인 승인 시간 초과")?
    }
}

pub async fn read(
    binary: &Path,
    home: &Path,
    login: Option<tokio::sync::oneshot::Receiver<()>>,
) -> Result<View, String> {
    let mut s = Server::start(binary, home).await?;
    if let Some(cancel) = login {
        s.login(cancel).await?;
    }
    let status = s
        .request("account/read", Some(json!({"refreshToken":false})))
        .await?;
    match status.get("account") {
        Some(Value::Null) => Ok(View {
            status: "ChatGPT 구독 계정으로 로그인해 주세요.".into(),
            ..View::default()
        }),
        Some(account) if account["type"] == "chatgpt" => present(
            s.request("account/rateLimits/read", None).await?,
            &account["planType"],
        ),
        _ => Err("ChatGPT 구독 계정 정보를 확인할 수 없습니다.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lists_available_expiries_in_order_preserving_ties_and_unknowns() {
        let details = json!([
            {"status":"available","expiresAt":1796774400},
            {"status":"available","expiresAt":1796774400},
            {"status":"available","expiresAt":null},
            {"status":"consumed","expiresAt":1781136000},
            {"status":"available","expiresAt":1796169600}
        ]);
        let view = |summary| {
            present(
                json!({"rateLimits":{}, "rateLimitResetCredits":summary}),
                &Value::Null,
            )
            .unwrap()
        };
        assert_eq!(
            view(json!({"availableCount":5,"credits":details})).credit_expiries,
            [Some(1796169600), Some(1796774400), Some(1796774400), None]
        );
        assert_eq!(view(json!({"credits":details})).credits, None);
        assert!(view(json!({"availableCount":0,"credits":details}))
            .credit_expiries
            .is_empty());
        assert!(view(json!({"availableCount":1})).credit_expiries.is_empty());
    }
    #[tokio::test]
    async fn official_sidecar_isolated_login_preflight() {
        let binary = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("binaries")
            .join(format!(
                "codex-{}{}",
                env!("CODEX_TARGET"),
                std::env::consts::EXE_SUFFIX
            ));
        let home = tempfile::tempdir().unwrap();
        let mut server = Server::start(&binary, home.path()).await.unwrap();
        let account = server
            .request("account/read", Some(json!({"refreshToken":false})))
            .await
            .unwrap();
        assert_eq!(account.get("account"), Some(&Value::Null));
        assert!(server
            .request("account/rateLimits/read", None)
            .await
            .is_err());
        let login = server
            .request("account/login/start", Some(json!({"type":"chatgpt"})))
            .await
            .unwrap();
        let url = url::Url::parse(login["authUrl"].as_str().unwrap()).unwrap();
        assert_eq!(url.scheme(), "https");
        assert!(matches!(
            url.host_str(),
            Some("auth.openai.com" | "chatgpt.com")
        ));
        let canceled = server
            .request(
                "account/login/cancel",
                Some(json!({"loginId":login["loginId"]})),
            )
            .await
            .unwrap();
        assert_eq!(canceled["status"], "canceled");
    }
    #[test]
    fn matches_contract_examples() {
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/API_DATA.json")).unwrap();
        let example = &fixture["codex"]["multipleWindows"];
        let result = &example["response"]["result"];
        let view = present(result.clone(), &Value::Null).unwrap();
        assert_eq!(view.label(), "72%");
        assert_eq!(
            view.rows.iter().map(|r| r.remaining).collect::<Vec<_>>(),
            [Some(72.0), Some(39.0), Some(0.0)]
        );
        assert_eq!(view.rows[0].reset, Some(1796169600));
        for case in fixture["codex"]["zeroAndUnknownCases"].as_array().unwrap() {
            let mut data = result.clone();
            data["rateLimitResetCredits"] = case["resultFields"]["rateLimitResetCredits"].clone();
            let text = present(data, &Value::Null)
                .unwrap()
                .credits
                .map(|n| format!("{n}개"))
                .unwrap_or("정보 없음".into());
            assert_eq!(text, case["expected"].as_str().unwrap());
        }
        let legacy = &fixture["codex"]["legacySingleBucket"]["response"]["result"];
        assert_eq!(present(legacy.clone(), &Value::Null).unwrap().label(), "4%");
    }
}

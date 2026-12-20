use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};

use crate::storage;
use chrono::{DateTime, Utc};
use reqwest::{header, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

const FEED: &str = "https://learn.chatgpt.com/docs/changelog/rss.xml";
pub const FETCH_ARG: &str = "--fetch-news";
const DAY: i64 = 24 * 60 * 60;
const MAX_BYTES: usize = 24 * 1024 * 1024;
const STORAGE_ERROR: &str = "공지 상태 파일을 저장할 수 없습니다.";

#[derive(Clone, Serialize, Deserialize)]
pub struct Post {
    title: String,
    link: String,
    created: i64,
}

pub fn official_article(link: &str) -> bool {
    url::Url::parse(link).is_ok_and(|u| {
        u.scheme() == "https"
            && u.username().is_empty()
            && u.password().is_none()
            && u.port().is_none()
            && matches!(
                (u.host_str(), u.path().trim_end_matches('/')),
                (Some("developers.openai.com"), "/codex/changelog")
                    | (Some("learn.chatgpt.com"), "/docs/changelog")
            )
    })
}

fn parse(xml: &str) -> Result<Vec<Post>, &'static str> {
    let invalid = "공식 RSS 응답 형식을 확인할 수 없습니다.";
    let doc = roxmltree::Document::parse(xml).map_err(|_| invalid)?;
    let root = doc.root_element();
    let channel = root
        .children()
        .find(|e| e.has_tag_name("channel"))
        .ok_or(invalid)?;
    if !root.has_tag_name("rss") {
        return Err(invalid);
    }
    let mut posts = Vec::new();
    for item in channel.children().filter(|e| e.has_tag_name("item")) {
        let field = |name: &str| {
            item.children()
                .find(|e| e.has_tag_name(name))
                .and_then(|e| e.text())
                .map(str::trim)
        };
        let title = field("title").filter(|t| !t.is_empty()).ok_or(invalid)?;
        let link = field("link").ok_or(invalid)?;
        let text = format!("{} {}", title, field("description").unwrap_or("")).to_lowercase();
        let words: Vec<_> = text.split(|c: char| !c.is_alphanumeric()).collect();
        if !words
            .iter()
            .any(|w| matches!(*w, "reset" | "resets" | "resetting"))
            || !words.iter().any(|w| {
                matches!(
                    *w,
                    "limits" | "limit" | "usage" | "quota" | "quotas" | "credits"
                )
            })
        {
            continue;
        }
        if !official_article(link) {
            continue;
        }
        if !link.contains("/codex/changelog") && !words.contains(&"codex") {
            continue;
        }
        let created = DateTime::parse_from_rfc2822(field("pubDate").ok_or(invalid)?)
            .map_err(|_| invalid)?
            .timestamp();
        posts.push(Post {
            title: title.into(),
            link: link.into(),
            created,
        });
    }
    posts.sort_by_key(|p| std::cmp::Reverse(p.created));
    let mut links = std::collections::HashSet::new();
    posts.retain(|p| links.insert(p.link.clone()));
    posts.truncate(10);
    Ok(posts)
}

#[derive(Serialize, Deserialize)]
enum Feed {
    New {
        posts: Vec<Post>,
        etag: Option<String>,
    },
    Unchanged,
}

async fn fetch(etag: Option<&str>) -> Result<Feed, &'static str> {
    let fail = "공식 RSS 조회 실패";
    let mut request = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| fail)?
        .get(FEED);
    if let Some(etag) = etag {
        request = request.header(header::IF_NONE_MATCH, etag);
    }
    let mut response = request.send().await.map_err(|_| fail)?;
    if response.status() == StatusCode::NOT_MODIFIED && etag.is_some() {
        return Ok(Feed::Unchanged);
    }
    if !response.status().is_success() {
        return Err(fail);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| fail)? {
        if bytes.len() + chunk.len() > MAX_BYTES {
            return Err("RSS 응답 크기 초과");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Feed::New {
        posts: parse(std::str::from_utf8(&bytes).map_err(|_| fail)?)?,
        etag: response
            .headers()
            .get(header::ETAG)
            .and_then(|tag| tag.to_str().ok())
            .map(str::to_owned),
    })
}

// Fetch and parse in a short-lived process; the tray only needs the filtered posts.
#[tokio::main(flavor = "current_thread")]
pub async fn write_feed() -> io::Result<()> {
    let etag = std::env::args_os()
        .nth(2)
        .and_then(|s| s.into_string().ok());
    let feed = fetch(etag.as_deref()).await;
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, &feed)?;
    output.flush()
}

async fn fetch_in_worker(etag: Option<&str>) -> Result<Feed, String> {
    let failed = "공지 조회 프로세스 실행 실패";
    let mut command = tokio::process::Command::new(std::env::current_exe().map_err(|_| failed)?);
    command
        .arg(FETCH_ARG)
        .args(etag)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    let child = command.spawn().map_err(|_| failed)?;
    let output = tokio::time::timeout(Duration::from_secs(45), child.wait_with_output())
        .await
        .map_err(|_| "공지 조회 시간 초과")?
        .map_err(|_| failed)?;
    if !output.status.success() {
        return Err(failed.into());
    }
    serde_json::from_slice(&output.stdout).map_err(|_| "공지 조회 결과 읽기 실패")?
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    status: String,
    attempted: Option<i64>,
    checked: Option<i64>,
    posts: Vec<Post>,
    #[serde(skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
}

impl Snapshot {
    fn delay(&self, now: i64) -> Duration {
        let seconds = self.attempted.map_or(0, |at| {
            at.saturating_add(DAY).saturating_sub(now).clamp(0, DAY)
        });
        Duration::from_secs(seconds as u64)
    }

    fn finish(&mut self, result: Result<Feed, String>, now: i64) {
        match result {
            Ok(Feed::New { posts, etag }) => {
                self.posts = posts;
                self.etag = etag;
            }
            Ok(Feed::Unchanged) => (),
            Err(error) => {
                self.status = error;
                return;
            }
        }
        self.checked = Some(now);
        self.status = if self.posts.is_empty() {
            "공식 RSS에서 확인된 리셋 관련 공지 없음"
        } else {
            "OpenAI 공식 변경 내역"
        }
        .into();
    }
}

pub struct News {
    path: PathBuf,
    state: Mutex<Snapshot>,
}

impl News {
    pub fn new(dir: PathBuf) -> Self {
        let path = dir.join("codex-rss.json");
        let state = storage::load(&path).unwrap_or_else(|_| Snapshot {
            status: "공지 상태 파일을 읽을 수 없습니다.".into(),
            ..Default::default()
        });
        Self {
            path,
            state: Mutex::new(state),
        }
    }

    pub async fn snapshot(&self) -> Snapshot {
        self.state.lock().await.clone()
    }

    pub async fn tick(&self) -> Duration {
        let now = Utc::now().timestamp();
        let mut state = self.state.lock().await;
        let delay = state.delay(now);
        if !delay.is_zero() {
            return delay;
        }
        // Coordinate two running copies and persist the attempt before contacting the feed.
        let lock = (|| -> std::io::Result<fs::File> {
            fs::create_dir_all(self.path.parent().unwrap())?;
            fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .read(true)
                .open(self.path.with_extension("lock"))
        })();
        let Ok(lock) = lock else {
            state.status = STORAGE_ERROR.into();
            return Duration::from_secs(300);
        };
        match lock.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => return Duration::from_secs(30),
            Err(_) => {
                state.status = STORAGE_ERROR.into();
                return Duration::from_secs(300);
            }
        }
        match storage::load(&self.path) {
            Ok(saved) => *state = saved,
            Err(_) => {
                state.status = "공지 상태 파일을 읽을 수 없습니다.".into();
                return Duration::from_secs(300);
            }
        }
        let delay = state.delay(now);
        if !delay.is_zero() {
            return delay;
        }
        state.attempted = Some(now);
        state.status = "공식 RSS 조회 시도 · 마지막 성공 결과 기준".into();
        if storage::save(&self.path, &*state).is_err() {
            state.status = STORAGE_ERROR.into();
            return state.delay(now);
        }
        let etag = state.etag.clone();
        drop(state);
        let result = fetch_in_worker(etag.as_deref()).await;
        let mut state = self.state.lock().await;
        let now = Utc::now().timestamp();
        state.finish(result, now);
        if storage::save(&self.path, &*state).is_err() {
            state.status = STORAGE_ERROR.into();
        }
        state.delay(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_reset_articles_only() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/API_DATA.json")).unwrap();
        let xml = fixture["rssAnnouncements"]["exampleXml"].as_str().unwrap();
        let posts = parse(xml).unwrap();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].created, 1781136000);
        assert_eq!(posts[0].title, "Usage resets and Browser Developer mode");
        assert!(
            parse(&xml.replace("developers.openai.com", "developers.openai.com.example.org"))
                .unwrap()
                .is_empty()
        );
        assert!(parse("<html/>").is_err());
    }

    #[test]
    fn daily_attempt_persists_and_errors_preserve_last_success() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rss.json");
        let mut s = Snapshot {
            attempted: Some(100),
            ..Default::default()
        };
        s.finish(
            Ok(Feed::New {
                posts: vec![Post {
                    title: "Example".into(),
                    link: "example".into(),
                    created: 80,
                }],
                etag: Some("\"v1\"".into()),
            }),
            101,
        );
        s.finish(Err("offline".into()), 103);
        storage::save(&path, &s).unwrap();
        let mut s: Snapshot = storage::load(&path).unwrap();
        assert_eq!(s.checked, Some(101));
        assert_eq!(s.posts.len(), 1);
        assert_eq!(s.delay(100), Duration::from_secs(86_400));
        assert_eq!(s.delay(100 + DAY - 1), Duration::from_secs(1));
        assert_eq!(s.delay(100 + DAY), Duration::ZERO);
        s.finish(Ok(Feed::Unchanged), 100 + DAY);
        assert_eq!(s.checked, Some(100 + DAY));
        assert_eq!(s.posts.len(), 1);
        assert_eq!(s.etag.as_deref(), Some("\"v1\""));
    }
}

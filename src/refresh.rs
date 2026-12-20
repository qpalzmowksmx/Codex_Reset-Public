use crate::{account::View, storage};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    time::{Duration, SystemTime},
};
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    #[default]
    Adaptive,
    OneMinute,
    FiveMinutes,
    FifteenMinutes,
    Manual,
}

impl Mode {
    fn interval(self, remaining: Option<f64>) -> Option<Duration> {
        let minutes = match self {
            Self::Adaptive if remaining.is_some_and(|n| n <= 20.0) => 1,
            Self::Adaptive | Self::FiveMinutes => 5,
            Self::OneMinute => 1,
            Self::FifteenMinutes => 15,
            Self::Manual => return None,
        };
        Some(Duration::from_secs(minutes * 60))
    }

    pub fn interval_with_floor(self, remaining: Option<f64>, min_secs: u64) -> Option<Duration> {
        self.interval(remaining)
            .map(|d| d.max(Duration::from_secs(min_secs)))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Timer,
    Refresh,
    Login,
}

#[derive(Default)]
pub struct Account {
    pub last_result: Option<&'static str>,
    pub view: View,
    pub mode: Mode,
    pub cancel: Option<oneshot::Sender<()>>,
    pub min_interval_secs: u64,
    pub backoff_enabled: bool,
    pub consecutive_errors: u32,
    pub last_manual_refresh: Option<SystemTime>,
    finished: Option<SystemTime>,
    signed_out: bool,
}

impl Account {
    pub fn load(path: &Path) -> Self {
        Self::load_with_policy(path, 60, false)
    }

    pub fn load_with_policy(path: &Path, min_interval_secs: u64, backoff_enabled: bool) -> Self {
        let (mode, status) = match storage::load(path) {
            Ok(Mode::Manual) => (Mode::Manual, "수동 확인: 새로고침을 눌러 주세요."),
            Ok(mode) => (mode, "확인 대기 중"),
            Err(_) => (
                Mode::Manual,
                "설정을 읽지 못해 자동 확인을 껐습니다. 주기를 다시 선택해 주세요.",
            ),
        };
        Self {
            mode,
            min_interval_secs,
            backoff_enabled,
            view: View {
                status: status.into(),
                ..View::default()
            },
            ..Self::default()
        }
    }

    pub fn delay(&self, now: SystemTime) -> Option<Duration> {
        if self.view.busy || self.signed_out || self.view.needs_identity {
            return None;
        }
        let mut interval = self
            .mode
            .interval_with_floor(self.view.remaining(), self.min_interval_secs.max(60))?;
        if self.backoff_enabled && self.consecutive_errors > 0 {
            let shift = (self.consecutive_errors - 1).min(3);
            let backoff = Duration::from_secs((300u64.saturating_mul(1u64 << shift)).min(1800));
            interval = interval.max(backoff);
        }
        let elapsed = self.finished.and_then(|at| now.duration_since(at).ok());
        Some(elapsed.map_or(Duration::ZERO, |age| interval.saturating_sub(age)))
    }

    // Recheck under the same lock that marks the request busy: a timer can fire
    // while the user switches to manual mode or starts a foreground refresh.
    pub fn start(&mut self, trigger: Trigger) -> bool {
        if self.view.busy
            || (trigger == Trigger::Timer && self.delay(SystemTime::now()) != Some(Duration::ZERO))
        {
            return false;
        }
        if trigger == Trigger::Login {
            self.view = View {
                signing_in: true,
                status: "브라우저에서 로그인해 주세요.".into(),
                ..View::default()
            };
        } else {
            self.view.status = "확인 중…".into();
        }
        self.view.busy = true;
        true
    }

    pub fn finish(&mut self, result: Result<View, String>, now: SystemTime) {
        self.finished = Some(now);
        self.cancel = None;
        if result.is_err() {
            self.consecutive_errors = self.consecutive_errors.saturating_add(1);
        } else {
            self.consecutive_errors = 0;
        }
        // A confirmed sign-out waits for user input. A network error can be retried.
        self.signed_out = matches!(&result, Ok(view) if !view.signed_in);
        self.view = result.unwrap_or_else(|status| View {
            status,
            checked: self.view.checked,
            ..View::default()
        });
        self.view.busy = false;
    }

    pub fn mark_signed_out(&mut self, status: String) {
        self.cancel = None;
        self.consecutive_errors = 0;
        self.signed_out = true;
        self.view = View {
            status,
            ..View::default()
        };
    }

    #[cfg(not(target_os = "macos"))]
    pub fn require_google_identity(&mut self) {
        self.finish(
            Ok(View {
                needs_identity: true,
                signed_in: true,
                status: crate::google_antigravity::AgyError::IdentityMissing
                    .message()
                    .into(),
                ..View::default()
            }),
            SystemTime::now(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn low_quota_threshold_is_inclusive_only_in_adaptive_mode() {
        for (remaining, seconds) in [
            (None, 300),
            (Some(21.0), 300),
            (Some(20.0), 60),
            (Some(0.0), 60),
        ] {
            assert_eq!(
                Mode::Adaptive.interval(remaining),
                Some(Duration::from_secs(seconds))
            );
            assert_eq!(
                Mode::FiveMinutes.interval(remaining),
                Some(Duration::from_secs(300))
            );
            assert_eq!(Mode::Manual.interval(remaining), None);
        }
    }

    #[test]
    fn manual_busy_and_signed_out_do_not_spawn_scheduled_reads() {
        let mut a = Account {
            mode: Mode::Manual,
            ..Default::default()
        };
        assert!(!a.start(Trigger::Timer));
        assert!(a.start(Trigger::Refresh));
        assert!(!a.start(Trigger::Refresh));
        a.mode = Mode::Adaptive;
        assert_eq!(a.delay(UNIX_EPOCH), None);
        a.finish(Ok(View::default()), UNIX_EPOCH);
        assert!(!a.start(Trigger::Timer));
        assert!(a.start(Trigger::Login));
        a.finish(Err("offline".into()), UNIX_EPOCH);
        assert_eq!(a.delay(UNIX_EPOCH), Some(Duration::from_secs(300)));
    }

    #[test]
    fn changing_interval_recalculates_from_the_last_completed_read() {
        let mut a = Account::default();
        let now = UNIX_EPOCH + Duration::from_secs(120);
        a.finish(
            Ok(View {
                signed_in: true,
                ..View::default()
            }),
            UNIX_EPOCH,
        );
        assert_eq!(a.delay(now), Some(Duration::from_secs(180)));
        a.mode = Mode::OneMinute;
        assert_eq!(a.delay(now), Some(Duration::ZERO));
        a.mode = Mode::Manual;
        assert_eq!(a.delay(now), None);
    }

    #[test]
    fn preference_survives_restart_without_startup_poll_in_manual_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh.json");
        assert_eq!(Account::load(&path).mode, Mode::Adaptive);
        storage::save(&path, &Mode::Manual).unwrap();
        assert_eq!(Account::load(&path).delay(SystemTime::now()), None);
    }

    #[test]
    fn antigravity_floor_and_exponential_backoff_preserve_codex_behavior() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh.json");
        storage::save(&path, &Mode::OneMinute).unwrap();
        let mut agy = Account::load_with_policy(&path, 180, true);
        agy.finish(
            Ok(View {
                signed_in: true,
                ..View::default()
            }),
            UNIX_EPOCH,
        );
        // OneMinute mode is clamped to 180s floor for Antigravity DirectCli:
        assert_eq!(agy.delay(UNIX_EPOCH), Some(Duration::from_secs(180)));

        // Adaptive low-quota (<= 20%) is also clamped to 180s floor:
        agy.mode = Mode::Adaptive;
        agy.view.rows.push(crate::account::Row {
            name: "gemini-5h".into(),
            slot: "agyUsage".into(),
            remaining: Some(10.0),
            minutes: None,
            reset: None,
            representative: true,
        });
        assert_eq!(agy.delay(UNIX_EPOCH), Some(Duration::from_secs(180)));

        // Exponential backoff: 300s -> 600s -> 1200s -> 1800s cap -> resets on Ok:
        for expected in [300, 600, 1200, 1800, 1800] {
            agy.finish(Err("rate limit".into()), UNIX_EPOCH);
            assert_eq!(agy.delay(UNIX_EPOCH), Some(Duration::from_secs(expected)));
        }
        agy.finish(
            Ok(View {
                signed_in: true,
                ..View::default()
            }),
            UNIX_EPOCH,
        );
        assert_eq!(agy.consecutive_errors, 0);
        assert_eq!(agy.delay(UNIX_EPOCH), Some(Duration::from_secs(300)));
    }
}

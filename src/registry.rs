use crate::storage;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Product {
    Codex,
    Claude,
    Antigravity,
    GeminiApp,
}

impl Product {
    pub fn title(self) -> &'static str {
        match self {
            Self::Codex => "OpenAI Codex",
            Self::Claude => "Claude 개인 구독",
            Self::Antigravity => "Google Antigravity · 모델 한도",
            Self::GeminiApp => "Google Gemini 앱",
        }
    }
    fn code(self) -> &'static str {
        match self {
            Self::Codex => "O",
            Self::Claude => "C",
            _ => "G",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GoogleMode {
    #[default]
    OfficialScreen,
    DirectCli,
    StatusLineOnly,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GoogleReadHold {
    Login,
    Identity,
    UnverifiedCli,
    MissingCli,
}

#[cfg(target_os = "macos")]
impl GoogleReadHold {
    pub fn waits_for_user(self) -> bool {
        // An app update may now recognize the installed binary. It can check the
        // bytes once at startup without running an unknown CLI.
        self != Self::UnverifiedCli
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Login => "Google 로그인 필요",
            Self::Identity => "계정 확인 필요 · 이 응답에서 Google 계정을 확인할 수 없습니다.",
            Self::UnverifiedCli => crate::google_antigravity::AgyError::UnverifiedCli.message(),
            Self::MissingCli => crate::google_antigravity::AgyError::NotInstalled.message(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub id: Uuid,
    pub product: Product,
    pub alias: String,
    pub connection: Option<Uuid>,
    pub bucket: Option<String>,
    #[serde(default, alias = "google_mode")]
    pub google_mode: GoogleMode,
    #[cfg(target_os = "macos")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google_read_hold: Option<GoogleReadHold>,
    #[serde(default, alias = "qa_match")]
    pub qa_match: Option<(String, String)>,
    #[serde(default, alias = "qa_source")]
    pub qa_source: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub verified_windows: std::collections::BTreeMap<String, (String, String)>,
}
impl Profile {
    pub fn home(&self, dir: &Path) -> PathBuf {
        if self.id.is_nil() {
            dir.join("CodexHome")
        } else {
            dir.join("CodexProfiles").join(self.id.to_string())
        }
    }
    pub fn effective_qa_source(&self) -> Option<&str> {
        self.qa_match
            .as_ref()
            .map(|_| self.qa_source.as_deref().unwrap_or("statusline"))
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Registry {
    pub profiles: Vec<Profile>,
    pub pins: Vec<Uuid>,
}
impl Default for Registry {
    fn default() -> Self {
        Self {
            profiles: vec![Profile {
                id: Uuid::nil(),
                product: Product::Codex,
                alias: "Codex".into(),
                connection: None,
                bucket: None,
                google_mode: GoogleMode::OfficialScreen,
                #[cfg(target_os = "macos")]
                google_read_hold: None,
                qa_match: None,
                qa_source: None,
                verified_windows: Default::default(),
            }],
            pins: vec![Uuid::nil()],
        }
    }
}
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Edit {
    Add {
        product: Product,
        alias: String,
    },
    Rename {
        id: Uuid,
        alias: String,
    },
    Remove {
        id: Uuid,
    },
    Pins {
        ids: Vec<Uuid>,
    },
    Bucket {
        id: Uuid,
        bucket: String,
    },
    Disconnect {
        id: Uuid,
    },
    SetGoogleMode {
        id: Uuid,
        mode: GoogleMode,
        #[serde(default)]
        transfer: bool,
    },
    Verify {
        id: Uuid,
        connection: Uuid,
        candidate: (String, String),
        #[serde(default)]
        source: Option<String>,
        percent: f64,
        reset: Option<i64>,
    },
}
impl Registry {
    pub fn load(dir: &Path) -> Result<Self, String> {
        let mut registry: Self = storage::load(&dir.join("accounts.json"))
            .map_err(|_| "계정 목록을 읽지 못했습니다.")?;
        for p in &mut registry.profiles {
            if p.product == Product::Antigravity
                && p.google_mode == GoogleMode::OfficialScreen
                && p.connection.is_some()
            {
                p.google_mode = GoogleMode::StatusLineOnly;
            }
        }
        let mut ids = std::collections::HashSet::new();
        let mut connections = std::collections::HashSet::new();
        let mut direct_google = 0usize;
        if registry.profiles.iter().any(|p| {
            if p.product == Product::Antigravity && p.google_mode == GoogleMode::DirectCli {
                direct_google += 1;
            }
            !ids.insert(p.id)
                || (p.id.is_nil() && p.product != Product::Codex)
                || (p.google_mode != GoogleMode::OfficialScreen
                    && p.product != Product::Antigravity)
                || (p.product == Product::Antigravity
                    && p.google_mode == GoogleMode::OfficialScreen
                    && p.connection.is_some())
                || p.connection.is_some_and(|c| {
                    !matches!(p.product, Product::Claude | Product::Antigravity)
                        || !connections.insert(c)
                })
        }) || direct_google > 1
            || registry.pins.len() > 3
            || registry
                .pins
                .iter()
                .enumerate()
                .any(|(i, id)| !ids.contains(id) || registry.pins[..i].contains(id))
        {
            return Err("계정 목록이 손상되었습니다.".into());
        }
        Ok(registry)
    }
    pub fn save(&self, dir: &Path) -> Result<(), String> {
        storage::save(&dir.join("accounts.json"), self)
            .map_err(|_| "계정 목록을 저장하지 못했습니다.".into())
    }
    pub fn get(&self, id: Uuid) -> Result<&Profile, String> {
        self.profiles
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| "계정을 찾지 못했습니다.".into())
    }
    pub fn get_mut(&mut self, id: Uuid) -> Result<&mut Profile, String> {
        self.profiles
            .iter_mut()
            .find(|p| p.id == id)
            .ok_or_else(|| "계정을 찾지 못했습니다.".into())
    }
    pub fn code(&self, p: &Profile) -> String {
        let code = p.product.code();
        let mut same = self
            .pins
            .iter()
            .filter_map(|id| self.get(*id).ok())
            .filter(|other| other.product.code() == code);
        if same.clone().count() > 1 {
            format!(
                "{code}{}",
                same.position(|other| other.id == p.id).unwrap_or_default() + 1
            )
        } else {
            code.into()
        }
    }
    pub fn apply(&mut self, edit: Edit) -> Result<(), String> {
        let alias = |s: String| {
            if s.trim().is_empty() || s.chars().count() > 64 || s.chars().any(char::is_control) {
                Err("별칭은 1–64자로 입력해 주세요.".to_string())
            } else {
                Ok(s.trim().to_owned())
            }
        };
        match edit {
            Edit::Add {
                product,
                alias: name,
            } => self.profiles.push(Profile {
                id: Uuid::new_v4(),
                product,
                alias: alias(name)?,
                connection: None,
                bucket: None,
                google_mode: GoogleMode::OfficialScreen,
                #[cfg(target_os = "macos")]
                google_read_hold: None,
                qa_match: None,
                qa_source: None,
                verified_windows: Default::default(),
            }),
            Edit::Rename { id, alias: name } => self.get_mut(id)?.alias = alias(name)?,
            Edit::Remove { id } => {
                self.get(id)?;
                self.profiles.retain(|p| p.id != id);
                self.pins.retain(|p| *p != id);
            }
            Edit::Pins { ids } => {
                if ids.len() > 3
                    || ids
                        .iter()
                        .enumerate()
                        .any(|(i, id)| ids[..i].contains(id) || self.get(*id).is_err())
                {
                    return Err("중복 없이 최대 세 계정을 선택해 주세요.".into());
                }
                self.pins = ids;
            }
            Edit::Bucket { id, bucket } => {
                if !crate::provider::selectable_antigravity_bucket(&bucket)
                    || self.get(id)?.product != Product::Antigravity
                {
                    return Err("Gemini 모델 한도 버킷을 선택해 주세요.".into());
                }
                self.get_mut(id)?.bucket = Some(bucket);
            }
            Edit::Disconnect { id } => {
                let p = self.get_mut(id)?;
                p.connection = None;
                p.bucket = None;
                p.qa_match = None;
                p.qa_source = None;
                if p.product == Product::Antigravity {
                    p.google_mode = GoogleMode::OfficialScreen;
                }
            }
            Edit::SetGoogleMode { id, mode, transfer } => {
                if self.get(id)?.product != Product::Antigravity {
                    return Err("Google Antigravity 계정에서만 변경할 수 있습니다.".into());
                }
                if mode == GoogleMode::DirectCli {
                    let conflict = self.profiles.iter().any(|p| {
                        p.id != id
                            && p.product == Product::Antigravity
                            && p.google_mode == GoogleMode::DirectCli
                    });
                    if conflict && !transfer {
                        return Err(
                            "다른 Google Antigravity 계정이 이미 공식 CLI에 직접 연결되어 있습니다."
                                .into(),
                        );
                    }
                    if conflict {
                        for other in &mut self.profiles {
                            if other.id != id
                                && other.product == Product::Antigravity
                                && other.google_mode == GoogleMode::DirectCli
                            {
                                other.google_mode = GoogleMode::OfficialScreen;
                                other.connection = None;
                                other.bucket = None;
                                other.qa_match = None;
                                other.qa_source = None;
                            }
                        }
                    }
                }
                let p = self.get_mut(id)?;
                if mode == GoogleMode::OfficialScreen {
                    p.connection = None;
                    p.bucket = None;
                    p.qa_match = None;
                    p.qa_source = None;
                }
                p.google_mode = mode;
            }
            Edit::Verify { .. } => return Err("공식 한도 대조가 필요합니다.".into()),
        }
        Ok(())
    }
}

use std::cmp::Ordering;
use std::time::Duration;

use serde::Deserialize;
use wasi_fetch::Client;

#[cfg(feature = "text")]
use pumpkin_plugin_api::TextComponent;

#[cfg(feature = "text")]
use crate::text::{ExaPrefix, clickable_url, legacy};

/// Информация о доступном обновлении.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub html_url: String,
    pub release_name: Option<String>,
}

/// Результат проверки обновлений (с graceful fallback при отсутствии сети или `http.outbound`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckResult {
    UpToDate { current: String },
    UpdateAvailable(UpdateInfo),
    Unavailable { reason: String },
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

/// Клиент проверки обновлений на GitHub Releases API.
#[derive(Debug, Clone)]
pub struct GitHubUpdater {
    owner: String,
    repo: String,
    current_version: String,
    user_agent: String,
    timeout: Duration,
    allow_prerelease: bool,
}

impl GitHubUpdater {
    #[must_use]
    pub fn new(
        owner: impl Into<String>,
        repo: impl Into<String>,
        current_version: impl Into<String>,
    ) -> Self {
        let owner = owner.into();
        let repo = repo.into();
        let current_version = current_version.into();
        let user_agent = format!("{repo}/{current_version} (Pumpkin-MC-Plugin)");

        Self {
            owner,
            repo,
            current_version,
            user_agent,
            timeout: Duration::from_secs(10),
            allow_prerelease: false,
        }
    }

    #[must_use]
    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = ua.into();
        self
    }

    #[must_use]
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    #[must_use]
    pub const fn allow_prerelease(mut self, allow: bool) -> Self {
        self.allow_prerelease = allow;
        self
    }

    /// Выполняет HTTP GET к GitHub Releases API (`latest`).
    ///
    /// Никогда не паникует: при отсутствии capability `http.outbound`, таймауте или
    /// ошибке сети возвращает `UpdateCheckResult::Unavailable`.
    pub async fn check(&self) -> UpdateCheckResult {
        let url = format!(
            "https://api.github.com/repos/{}/{}/releases/latest",
            self.owner, self.repo
        );

        let response = match Client::new()
            .get(&url)
            .header("user-agent", &self.user_agent)
            .header("accept", "application/vnd.github+json")
            .timeout(self.timeout)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                tracing::debug!(
                    repo = %format!("{}/{}", self.owner, self.repo),
                    error = %err,
                    "update check request failed (missing http.outbound or network error)"
                );
                return UpdateCheckResult::Unavailable {
                    reason: err.to_string(),
                };
            }
        };

        let status = response.status();
        if !status.is_success() {
            return UpdateCheckResult::Unavailable {
                reason: format!("GitHub API returned HTTP {status}"),
            };
        }

        let release = match response.into_body().json::<GitHubRelease>().await {
            Ok(rel) => rel,
            Err(err) => {
                return UpdateCheckResult::Unavailable {
                    reason: format!("invalid GitHub release JSON: {err}"),
                };
            }
        };

        if release.draft || (release.prerelease && !self.allow_prerelease) {
            return UpdateCheckResult::UpToDate {
                current: self.current_version.clone(),
            };
        }

        let latest_clean = release.tag_name.trim().trim_start_matches(['v', 'V']);
        let current_clean = self.current_version.trim().trim_start_matches(['v', 'V']);

        if is_newer_version(current_clean, latest_clean) {
            UpdateCheckResult::UpdateAvailable(UpdateInfo {
                current_version: self.current_version.clone(),
                latest_version: release.tag_name,
                html_url: release.html_url,
                release_name: release.name,
            })
        } else {
            UpdateCheckResult::UpToDate {
                current: self.current_version.clone(),
            }
        }
    }
}

#[cfg(feature = "text")]
impl UpdateInfo {
    /// Формирует кликабельное уведомление об обновлении с URL на релиз.
    #[must_use]
    pub fn to_component(
        &self,
        prefix: Option<&ExaPrefix>,
        hover_hint_legacy: Option<&str>,
    ) -> TextComponent {
        let msg = legacy(&format!(
            "&eДоступно обновление: &c{} &7-> &a{} ",
            self.current_version, self.latest_version
        ));
        let link = clickable_url(
            "&b&n[Скачать релиз]",
            &self.html_url,
            hover_hint_legacy.or(Some("&7Нажмите, чтобы открыть страницу релиза")),
        );
        let full = msg.add_child(link);
        match prefix {
            Some(pfx) => pfx.component(full),
            None => full,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct SimpleSemVer<'a> {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Option<&'a str>,
}

impl<'a> SimpleSemVer<'a> {
    fn parse(raw: &'a str) -> Option<Self> {
        let cleaned = raw.trim().trim_start_matches(['v', 'V']);
        let without_build = cleaned.split('+').next()?;
        let (core, pre) = match without_build.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next().unwrap_or("0").parse().ok()?;
        let patch = parts.next().unwrap_or("0").parse().ok()?;
        Some(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

impl Ord for SimpleSemVer<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| match (self.pre, other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater, // стабильный релиз новее пре-релиза
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for SimpleSemVer<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (SimpleSemVer::parse(current), SimpleSemVer::parse(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => {
            let a = current.trim().trim_start_matches(['v', 'V']);
            let b = candidate.trim().trim_start_matches(['v', 'V']);
            a != b
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_and_prereleases() {
        assert!(is_newer_version("0.2.0", "v0.3.0"));
        assert!(is_newer_version("1.0.0-beta.1", "1.0.0"));
        assert!(!is_newer_version("1.0.0", "1.0.0-rc.1"));
        assert!(!is_newer_version("1.2.3", "v1.2.3"));
    }
}
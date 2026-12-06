//! Runtime configuration, read once from environment variables.

use std::time::Duration;

pub const PREDICT_MAINNET: &str = "https://api.predict.fun";

#[derive(Debug, Clone)]
pub struct Config {
    /// Port to listen on. Railway provides it as `PORT`.
    pub port: u16,
    /// Predict REST base URL, without `/v1`.
    pub predict_base: String,
    /// Predict API key. Mainnet rejects every request without one.
    pub predict_api_key: Option<String>,
    pub gamma_base: String,
    pub clob_base: String,
    /// How often prices are refreshed.
    pub scan_interval: Duration,
    /// How often the list of matched markets is rebuilt.
    pub catalog_interval: Duration,
    /// Most pairs whose full order books are fetched per scan.
    pub depth_limit: usize,
    /// Whether to collect Predict's Chinese translations of market titles.
    pub translate_titles: bool,
    /// How often the full order books of the markets on the board are read, for
    /// quotes that look past dust. `None` leaves them unread.
    pub depth_interval: Option<Duration>,
    /// Where lasting records go: `DATA_DIR`, or the mount path of a Railway volume.
    /// `None` keeps them in memory.
    pub data_dir: Option<std::path::PathBuf>,
    /// How long records are kept.
    pub records_retention: Duration,
    /// Polymarket's Data API, which serves a wallet's trades.
    pub poly_data_base: String,
    /// The commit this deployment was built from, when the host says: Railway
    /// sets `RAILWAY_GIT_COMMIT_SHA` on deployments triggered from GitHub.
    pub commit: Option<String>,
    /// Its repository on GitHub as `owner/name`, for linking to the commit.
    pub repository: Option<String>,
}

impl Config {
    pub fn from_env() -> Self {
        let predict_base = var("PREDICT_API_BASE").unwrap_or_else(|| PREDICT_MAINNET.to_string());
        Config {
            port: parsed("PORT", 8080),
            predict_base: predict_base
                .trim_end_matches('/')
                .trim_end_matches("/v1")
                .to_string(),
            predict_api_key: var("PREDICT_API_KEY"),
            gamma_base: var("POLYMARKET_GAMMA_BASE")
                .unwrap_or_else(|| "https://gamma-api.polymarket.com".into()),
            clob_base: var("POLYMARKET_CLOB_BASE")
                .unwrap_or_else(|| "https://clob.polymarket.com".into()),
            scan_interval: Duration::from_secs(parsed("SCAN_INTERVAL_SECS", 15).clamp(5, 3600)),
            catalog_interval: Duration::from_secs(
                parsed("CATALOG_REFRESH_SECS", 900).clamp(60, 86_400),
            ),
            depth_limit: parsed("DEPTH_PAIRS_LIMIT", 300).clamp(10, 500),
            translate_titles: !switched_off(var("TRANSLATE_TITLES").as_deref()),
            depth_interval: Some(parsed("DEPTH_REFRESH_SECS", 60))
                .filter(|secs| *secs > 0)
                .map(|secs: u64| Duration::from_secs(secs.clamp(15, 3600))),
            data_dir: var("DATA_DIR")
                .or_else(|| var("RAILWAY_VOLUME_MOUNT_PATH"))
                .map(std::path::PathBuf::from),
            records_retention: Duration::from_secs(
                parsed("RECORDS_RETENTION_DAYS", 90u64).clamp(1, 3650) * 86_400,
            ),
            poly_data_base: var("POLYMARKET_DATA_BASE")
                .unwrap_or_else(|| "https://data-api.polymarket.com".into())
                .trim_end_matches('/')
                .to_string(),
            commit: var("RAILWAY_GIT_COMMIT_SHA")
                .or_else(|| var("GIT_COMMIT"))
                .and_then(|sha| commit_id(&sha)),
            repository: var("RAILWAY_GIT_REPO_OWNER")
                .zip(var("RAILWAY_GIT_REPO_NAME"))
                .map(|(owner, name)| format!("{owner}/{name}"))
                .filter(|repository| is_repository(repository)),
        }
    }

    /// Whether Predict will refuse us for lack of a key.
    pub fn missing_key(&self) -> bool {
        self.predict_api_key.is_none() && !self.is_testnet()
    }

    pub fn is_testnet(&self) -> bool {
        self.predict_base.contains("testnet")
    }

    pub fn network(&self) -> &'static str {
        if self.is_testnet() {
            "testnet"
        } else {
            "mainnet"
        }
    }
}

/// A commit id as given by the host, lower-cased. `None` for anything that is
/// not one, so that nothing else can end up on the page in its place.
fn commit_id(raw: &str) -> Option<String> {
    let sha = raw.trim().to_ascii_lowercase();
    ((7..=64).contains(&sha.len()) && sha.chars().all(|c| c.is_ascii_hexdigit())).then_some(sha)
}

/// Whether this reads as `owner/name` of a GitHub repository.
fn is_repository(raw: &str) -> bool {
    let part = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    raw.split_once('/')
        .is_some_and(|(owner, name)| part(owner) && part(name))
}

/// Whether an on-by-default switch was turned off: `0`, `false`, `off` or `no`, in any case.
fn switched_off(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| {
        ["0", "false", "off", "no"]
            .iter()
            .any(|off| value.eq_ignore_ascii_case(off))
    })
}

/// A variable's value, treating unset and blank alike.
fn var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parsed<T: std::str::FromStr + Copy>(name: &str, default: T) -> T {
    match var(name) {
        None => default,
        Some(raw) => raw.parse().unwrap_or_else(|_| {
            tracing::warn!("ignoring {name}={raw:?}: not a valid value, using the default");
            default
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_switch_is_off_only_when_it_says_so() {
        for off in ["0", "false", "False", "OFF", "no"] {
            assert!(switched_off(Some(off)), "{off}");
        }
        for on in ["1", "true", "yes", "anything"] {
            assert!(!switched_off(Some(on)), "{on}");
        }
        assert!(!switched_off(None));
    }

    #[test]
    fn only_a_commit_id_is_taken_for_one() {
        assert_eq!(
            commit_id(" D0BEB8F5C55B36DF7D674D55965A23B8D54AD69B\n").as_deref(),
            Some("d0beb8f5c55b36df7d674d55965a23b8d54ad69b")
        );
        assert_eq!(commit_id("dfee3ac").as_deref(), Some("dfee3ac"));
        for not_one in ["", "abc", "main", "<b>dfee3ac</b>", "dfee3ac; rm -rf"] {
            assert_eq!(commit_id(not_one), None, "{not_one}");
        }
        assert!(is_repository("7CCCCC21X/S222") && is_repository("some-org/some.repo_1"));
        for not_one in ["S222", "a/b/c", "a/", "/b", "a b/c", "a/b?x=1"] {
            assert!(!is_repository(not_one), "{not_one}");
        }
    }
}

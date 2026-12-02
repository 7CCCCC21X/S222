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
}

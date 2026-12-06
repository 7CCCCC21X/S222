//! HTTP plumbing shared by both venue clients: one error type, retries with
//! backoff, and a gate that keeps requests inside a rate limit read from
//! response headers.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::HeaderMap;
use reqwest::{RequestBuilder, StatusCode};
use serde::de::DeserializeOwned;
use tokio::sync::Mutex;
use tokio::time::Instant;

/// Requests that fail for a reason worth retrying are sent this many times in all.
const ATTEMPTS: u32 = 4;
/// Longest wait for a rate limit window to reset before giving up on a request.
const MAX_RESET_WAIT: Duration = Duration::from_secs(65);

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("{venue} rejected the credentials (HTTP {status}): {message}")]
    Unauthorized {
        venue: &'static str,
        status: u16,
        message: String,
    },
    #[error("{venue} {path}: HTTP {status}: {message}")]
    Status {
        venue: &'static str,
        path: String,
        status: u16,
        message: String,
    },
    #[error("{venue} {path}: {source}")]
    Transport {
        venue: &'static str,
        path: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("{venue} {path}: unexpected response: {message}")]
    Decode {
        venue: &'static str,
        path: String,
        message: String,
    },
}

impl ApiError {
    /// The HTTP status the venue answered with, when the failure is one.
    pub fn status(&self) -> Option<u16> {
        match self {
            ApiError::Unauthorized { status, .. } | ApiError::Status { status, .. } => {
                Some(*status)
            }
            ApiError::Transport { .. } | ApiError::Decode { .. } => None,
        }
    }

    /// Whether `venue` refused our credentials.
    pub fn is_refusal_by(&self, venue: &str) -> bool {
        matches!(self, ApiError::Unauthorized { venue: refused_by, .. } if *refused_by == venue)
    }
}

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("spread-radar/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(60))
        .build()
        .expect("HTTP client configuration is valid")
}

/// Tracks a venue's rate limit from the `RateLimit-*` headers of its responses and
/// holds requests back while the current window is nearly spent.
#[derive(Debug, Default)]
pub struct RateGate {
    state: Mutex<GateState>,
}

#[derive(Debug, Default)]
struct GateState {
    limit: Option<u32>,
    remaining: Option<u32>,
    resets_at: Option<Instant>,
}

impl RateGate {
    /// Requests kept in hand for calls already in flight, whose responses have not
    /// yet lowered `remaining`.
    const RESERVE: u32 = 12;

    async fn acquire(&self) {
        loop {
            let wait = {
                let mut state = self.state.lock().await;
                let now = Instant::now();
                if state.resets_at.is_some_and(|at| at <= now) {
                    // The window turned over: its first response sets the budget afresh.
                    state.remaining = None;
                    state.resets_at = None;
                }
                match (state.remaining, state.resets_at) {
                    (Some(left), Some(at)) if left <= Self::RESERVE => at - now,
                    _ => {
                        // Counted against the window as it goes out, so that
                        // requests sent together do not all go by the same figure
                        // until their answers come back.
                        if let Some(left) = state.remaining.as_mut() {
                            *left = left.saturating_sub(1);
                        }
                        Duration::ZERO
                    }
                }
            };
            if wait.is_zero() {
                return;
            }
            // Every caller waits out the window, not only the first to find it spent.
            tracing::debug!(
                "rate limit nearly spent, waiting {:.1}s",
                wait.as_secs_f32()
            );
            tokio::time::sleep(wait.min(MAX_RESET_WAIT) + jitter(400)).await;
        }
    }

    async fn observe(&self, status: StatusCode, headers: &HeaderMap) {
        let number = |name: &str| headers.get(name)?.to_str().ok()?.trim().parse::<u32>().ok();
        let (limit, remaining, reset) = (
            number("ratelimit-limit"),
            number("ratelimit-remaining"),
            number("ratelimit-reset"),
        );
        let now = Instant::now();
        let mut state = self.state.lock().await;
        if remaining.is_none() && limit.is_none() {
            // Refused for going too fast, with only a time to come back: that holds
            // every request back, not only the one refused.
            if status == StatusCode::TOO_MANY_REQUESTS
                && let Some(wait) = reset_wait(headers)
            {
                state.remaining = Some(0);
                state.resets_at = Some(now + wait.min(MAX_RESET_WAIT));
            }
            return;
        }
        state.limit = limit.or(state.limit);
        let resets_at = reset.map(|secs| now + Duration::from_secs(u64::from(secs)));
        // Answers come back in any order. Within one window the budget only goes
        // down, so an earlier answer arriving late does not raise it again.
        let same_window = matches!(
            (state.resets_at, resets_at),
            (Some(known), Some(new)) if known > now && new <= known + Duration::from_secs(2)
        );
        if same_window {
            state.remaining = match (state.remaining, remaining) {
                (Some(known), Some(new)) => Some(known.min(new)),
                (known, new) => new.or(known),
            };
        } else {
            state.remaining = remaining;
            state.resets_at = resets_at;
        }
    }

    /// The per-minute limit last reported by the venue.
    pub async fn limit(&self) -> Option<u32> {
        self.state.lock().await.limit
    }

    /// The part of the current window's budget that is left, from 0 to 1. `None`
    /// until the venue has reported one, and once that window has turned over.
    pub async fn headroom(&self) -> Option<f64> {
        let state = self.state.lock().await;
        let (limit, left, resets_at) = (state.limit?, state.remaining?, state.resets_at?);
        (Instant::now() < resets_at && limit > 0).then(|| f64::from(left) / f64::from(limit))
    }
}

/// A few hundred milliseconds of spread so parallel retries do not land together.
fn jitter(max_ms: u64) -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    Duration::from_millis(u64::from(nanos) % max_ms.max(1))
}

/// Wait before the retry that follows the `attempt`-th try: 0.5s, 1s, 2s.
fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(250 * 2u64.pow(attempt)) + jitter(200)
}

/// Seconds a 429 response asks us to wait, from whichever header carries it.
fn reset_wait(headers: &HeaderMap) -> Option<Duration> {
    ["ratelimit-reset", "retry-after"]
        .iter()
        .find_map(|name| {
            headers
                .get(*name)?
                .to_str()
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()
        })
        .map(Duration::from_secs)
}

/// Sends the request `build` makes and decodes its JSON body, retrying rate limits,
/// server errors and network failures. `build` is called once per attempt.
pub async fn fetch_json<T: DeserializeOwned>(
    venue: &'static str,
    path: &str,
    gate: Option<&RateGate>,
    build: impl Fn() -> RequestBuilder,
) -> Result<T, ApiError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        if let Some(gate) = gate {
            gate.acquire().await;
        }
        let retryable = match build().send().await {
            Ok(response) => {
                let status = response.status();
                if let Some(gate) = gate {
                    gate.observe(status, response.headers()).await;
                }
                if status.is_success() {
                    let body = response
                        .bytes()
                        .await
                        .map_err(|source| ApiError::Transport {
                            venue,
                            path: path.to_string(),
                            source,
                        })?;
                    return serde_json::from_slice(&body).map_err(|e| ApiError::Decode {
                        venue,
                        path: path.to_string(),
                        message: format!("{e}; body starts with {:?}", snippet(&body)),
                    });
                }
                let wait = if status == StatusCode::TOO_MANY_REQUESTS {
                    Some(
                        reset_wait(response.headers())
                            .unwrap_or_else(|| backoff(attempt))
                            .min(MAX_RESET_WAIT),
                    )
                } else if status.is_server_error() {
                    Some(backoff(attempt))
                } else {
                    None
                };
                let message = snippet(&response.bytes().await.unwrap_or_default());
                let error = match status {
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ApiError::Unauthorized {
                        venue,
                        status: status.as_u16(),
                        message,
                    },
                    _ => ApiError::Status {
                        venue,
                        path: path.to_string(),
                        status: status.as_u16(),
                        message,
                    },
                };
                (error, wait)
            }
            Err(source) => (
                ApiError::Transport {
                    venue,
                    path: path.to_string(),
                    source,
                },
                Some(backoff(attempt)),
            ),
        };
        match retryable {
            (error, Some(wait)) if attempt < ATTEMPTS => {
                tracing::debug!("{error}; retrying in {:.1}s", wait.as_secs_f32());
                tokio::time::sleep(wait + jitter(200)).await;
            }
            (error, _) => return Err(error),
        }
    }
}

/// The start of a response body, for error messages.
fn snippet(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    match text.char_indices().nth(240) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_string(),
    }
}

/// A JSON list that skips the items it cannot decode instead of failing as a whole,
/// so one market in an unexpected shape does not hide the rest of its page.
#[derive(Debug)]
pub struct Lenient<T>(pub Vec<T>);

impl<'de, T: DeserializeOwned> serde::Deserialize<'de> for Lenient<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Vec::<serde_json::Value>::deserialize(deserializer)?;
        let total = raw.len();
        let items: Vec<T> = raw
            .into_iter()
            .filter_map(|value| match serde_json::from_value(value) {
                Ok(item) => Some(item),
                Err(error) => {
                    tracing::debug!("skipping an item that does not decode: {error}");
                    None
                }
            })
            .collect();
        if items.len() < total {
            tracing::warn!(
                "skipped {} of {total} items that did not decode",
                total - items.len()
            );
        }
        Ok(Lenient(items))
    }
}

/// Decodes a field that may be `null` or missing as its default value.
pub fn nullable<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + serde::Deserialize<'de>,
{
    Ok(<Option<T> as serde::Deserialize>::deserialize(deserializer)?.unwrap_or_default())
}

/// Decodes an optional part of an item, giving `None` rather than an error when
/// it is missing, `null` or in an unexpected shape: a part the item can do
/// without should not cost the whole item.
pub fn soft<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// Decodes a number that some endpoints send as a JSON number and others as a
/// decimal string. Anything else, including `null` and `""`, is `None`.
pub fn flexible_number<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<f64>, D::Error> {
    let value = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|n| n.is_finite()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Item {
        id: u64,
        #[serde(default, deserialize_with = "nullable")]
        name: String,
        #[serde(default, deserialize_with = "flexible_number")]
        rate: Option<f64>,
    }

    #[test]
    fn lenient_list_skips_only_the_broken_items() {
        let json = r#"[{"id":1,"name":null,"rate":"0.05"},{"id":"oops"},{"id":3,"rate":0.01},{"id":4,"rate":""}]"#;
        let Lenient(items) = serde_json::from_str::<Lenient<Item>>(json).unwrap();
        assert_eq!(
            items,
            vec![
                Item {
                    id: 1,
                    name: String::new(),
                    rate: Some(0.05)
                },
                Item {
                    id: 3,
                    name: String::new(),
                    rate: Some(0.01)
                },
                Item {
                    id: 4,
                    name: String::new(),
                    rate: None
                },
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn gate_holds_every_caller_until_the_window_resets() {
        let gate = RateGate::default();
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("ratelimit-limit", "240"),
            ("ratelimit-remaining", "5"),
            ("ratelimit-reset", "30"),
        ] {
            headers.insert(name, value.parse().unwrap());
        }
        gate.observe(StatusCode::OK, &headers).await;
        assert_eq!(gate.limit().await, Some(240));

        // Five requests left is inside the reserve: both callers wait out the 30 seconds.
        let started = Instant::now();
        tokio::join!(gate.acquire(), gate.acquire());
        assert!(started.elapsed() >= Duration::from_secs(30));

        // With budget to spare nobody waits.
        headers.insert("ratelimit-remaining", "200".parse().unwrap());
        gate.observe(StatusCode::OK, &headers).await;
        let started = Instant::now();
        gate.acquire().await;
        assert_eq!(started.elapsed(), Duration::ZERO);

        // Responses without rate limit headers leave the gate as it was.
        gate.observe(StatusCode::OK, &HeaderMap::new()).await;
        assert_eq!(gate.limit().await, Some(240));

        // How much of the window is left is known until the window turns over.
        assert_eq!(RateGate::default().headroom().await, None);
        headers.insert("ratelimit-remaining", "60".parse().unwrap());
        gate.observe(StatusCode::OK, &headers).await;
        assert_eq!(gate.headroom().await, Some(0.25));
        tokio::time::sleep(Duration::from_secs(31)).await;
        assert_eq!(gate.headroom().await, None);
    }

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, reqwest::header::HeaderValue::from_static(value));
        }
        map
    }

    async fn remaining(gate: &RateGate) -> Option<u32> {
        gate.state.lock().await.remaining
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_answer_does_not_raise_the_budget_of_its_window() {
        let gate = RateGate::default();
        let ok = StatusCode::OK;
        gate.observe(
            ok,
            &headers(&[
                ("ratelimit-limit", "100"),
                ("ratelimit-remaining", "50"),
                ("ratelimit-reset", "30"),
            ]),
        )
        .await;
        // An answer to a request sent earlier, still counting fewer requests.
        gate.observe(
            ok,
            &headers(&[
                ("ratelimit-limit", "100"),
                ("ratelimit-remaining", "80"),
                ("ratelimit-reset", "30"),
            ]),
        )
        .await;
        assert_eq!(remaining(&gate).await, Some(50));
        // A new window starts afresh.
        tokio::time::advance(Duration::from_secs(31)).await;
        gate.observe(
            ok,
            &headers(&[
                ("ratelimit-limit", "100"),
                ("ratelimit-remaining", "99"),
                ("ratelimit-reset", "60"),
            ]),
        )
        .await;
        assert_eq!(remaining(&gate).await, Some(99));
        assert_eq!(gate.limit().await, Some(100));
    }

    #[tokio::test(start_paused = true)]
    async fn requests_count_as_they_go_out_and_wait_once_the_budget_is_spent() {
        let gate = RateGate::default();
        gate.observe(
            StatusCode::OK,
            &headers(&[("ratelimit-remaining", "20"), ("ratelimit-reset", "30")]),
        )
        .await;
        let started = Instant::now();
        for _ in 0..8 {
            gate.acquire().await;
        }
        // Eight went out at once, before any answer: the gate counted them itself.
        assert_eq!(remaining(&gate).await, Some(12));
        assert!(started.elapsed() < Duration::from_secs(1));
        // The ninth waits for the window to turn over.
        gate.acquire().await;
        assert!(started.elapsed() >= Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_that_names_only_a_time_holds_everyone_back() {
        let gate = RateGate::default();
        gate.observe(
            StatusCode::TOO_MANY_REQUESTS,
            &headers(&[("retry-after", "7")]),
        )
        .await;
        let started = Instant::now();
        gate.acquire().await;
        assert!(started.elapsed() >= Duration::from_secs(7));
        // Other answers without rate headers change nothing.
        gate.observe(StatusCode::OK, &headers(&[])).await;
        assert_eq!(remaining(&gate).await, None);
    }

    #[test]
    fn snippet_cuts_long_bodies_on_a_character_boundary() {
        assert_eq!(snippet(b"  short  "), "short");
        let long = "价".repeat(300);
        let cut = snippet(long.as_bytes());
        assert_eq!(cut.chars().count(), 241);
        assert!(cut.ends_with('…'));
    }
}

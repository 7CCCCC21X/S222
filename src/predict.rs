//! Client for the Predict REST API (<https://dev.predict.fun>).
//!
//! Only public market data is read. Mainnet needs an API key on every request,
//! sent as `x-api-key`; testnet works without one.

use std::collections::HashMap;
use std::time::Duration;

use futures::{FutureExt, StreamExt, TryStreamExt};
use reqwest::RequestBuilder;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::arb::{Book, Level, Top};
use crate::config::Config;
use crate::http::{ApiError, Lenient, RateGate, fetch_json, flexible_number, nullable, soft};
use crate::trace::{Fetched, Fill, Role, Side, Venue as TraceVenue};

pub const VENUE: &str = "Predict";
/// Largest page `GET /v1/markets` serves.
const PAGE_SIZE: usize = 100;
/// Most markets `GET /v1/markets/quotes` takes, when the ids are sent as repeated parameters.
const QUOTES_BATCH: usize = 500;
/// Most markets `GET /v1/markets/orderbooks` takes.
const BOOKS_BATCH: usize = 100;
/// Most points one page of a time series holds.
const SERIES_PAGE: usize = 250;

pub struct PredictClient {
    http: reqwest::Client,
    base: String,
    api_key: Option<String>,
    /// Budget of the catalogue routes ("everything else" in Predict's rate limits).
    general: RateGate,
    /// Budget of the trading routes, which the quote endpoints count against.
    trading: RateGate,
}

/// A market as listed by `GET /v1/markets`, reduced to the fields used here.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Market {
    pub id: u64,
    #[serde(default, deserialize_with = "nullable")]
    pub title: String,
    #[serde(default, deserialize_with = "nullable")]
    pub question: String,
    #[serde(default, deserialize_with = "nullable")]
    pub status: String,
    #[serde(default, deserialize_with = "nullable")]
    pub trading_status: String,
    #[serde(default, deserialize_with = "nullable")]
    pub is_neg_risk: bool,
    #[serde(default, deserialize_with = "nullable")]
    pub is_yield_bearing: bool,
    /// Taker fee in basis points. Absent, or out of all reason, it is unknown,
    /// which is not the same as none: see [`Market::fee_bps`].
    #[serde(default, deserialize_with = "flexible_number")]
    pub fee_rate_bps: Option<f64>,
    #[serde(default, deserialize_with = "nullable")]
    pub outcomes: Vec<Outcome>,
    /// Condition ids of the same question on Polymarket, when Predict mirrors one.
    #[serde(default, deserialize_with = "nullable")]
    pub polymarket_condition_ids: Vec<String>,
    #[serde(default, deserialize_with = "nullable")]
    pub category_slug: String,
    pub decimal_precision: Option<u8>,
    #[serde(default, deserialize_with = "nullable")]
    pub market_variant: String,
    /// The recurring up/down series this market is a round of, such as `btc-updown-5m`.
    pub series_slug: Option<String>,
    pub stats: Option<Stats>,
    #[serde(default, deserialize_with = "soft")]
    pub rewards: Option<Rewards>,
    /// How far apart, in USD, the best bid and ask may be before the market stops
    /// counting towards rewards.
    #[serde(default, deserialize_with = "flexible_number")]
    pub spread_threshold: Option<f64>,
    /// How many shares an order needs before it counts towards rewards.
    #[serde(default, deserialize_with = "flexible_number")]
    pub share_threshold: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Outcome {
    #[serde(default, deserialize_with = "nullable")]
    pub name: String,
    /// 1 for the outcome the order book is priced in, 2 for the other.
    #[serde(default, deserialize_with = "nullable")]
    pub index_set: u32,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    #[serde(default, deserialize_with = "nullable")]
    pub total_liquidity_usd: f64,
    #[serde(default, deserialize_with = "nullable")]
    pub volume24h_usd: f64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Rewards {
    /// The reward period running now, if any.
    pub current: Option<RewardPeriod>,
    /// Every past and future reward period.
    #[serde(default, deserialize_with = "nullable")]
    pub schedule: Vec<RewardPeriod>,
}

/// A span during which a market's resting orders earn Predict Points.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewardPeriod {
    /// Reward points per hour shared by qualifying resting orders.
    #[serde(default, deserialize_with = "nullable")]
    pub hourly_rate: f64,
    /// Start and end of the period, in unix seconds.
    #[serde(default, deserialize_with = "timestamp")]
    pub starts_at: Option<i64>,
    #[serde(default, deserialize_with = "timestamp")]
    pub ends_at: Option<i64>,
}

/// Decodes a timestamp such as `2027-01-01T05:00:00.000Z` into unix seconds.
/// Anything else is `None`.
fn timestamp<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
    let value = <serde_json::Value as Deserialize>::deserialize(deserializer)?;
    Ok(value
        .as_str()
        .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
        .map(|time| time.timestamp()))
}

/// The highest taker fee taken at face value. Predict charges 200 bps on every
/// market; a figure far above that is a mistake, not a fee to price with.
const MAX_FEE_BPS: f64 = 1000.0;

impl Market {
    /// The taker fee in basis points, when Predict gave a believable one.
    pub fn fee_bps(&self) -> Option<f64> {
        self.fee_rate_bps
            .filter(|bps| (0.0..=MAX_FEE_BPS).contains(bps))
    }

    /// Names of the two outcomes, the one the book is priced in first. `None`
    /// unless the market has exactly those two.
    pub fn outcome_names(&self) -> Option<[String; 2]> {
        if self.outcomes.len() != 2 {
            return None;
        }
        let name = |index_set| {
            self.outcomes
                .iter()
                .find(|o| o.index_set == index_set)
                .map(|o| o.name.clone())
        };
        Some([name(1)?, name(2)?])
    }
}

/// A market's wording in another language, from Predict's own translations.
#[derive(Debug, Clone, PartialEq)]
pub struct Translation {
    pub market_id: u64,
    /// The full question. Absent where Predict only translated the short label.
    pub question: Option<String>,
    /// The market's short label within its category, such as a team or a line.
    pub label: Option<String>,
    /// Names of the two outcomes, the one the book is priced in first.
    pub outcomes: Option<[String; 2]>,
}

/// The translations of one category: its own title and its markets.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CategoryTranslation {
    pub title: Option<String>,
    pub markets: Vec<Translation>,
}

#[derive(Deserialize)]
struct RawTranslations {
    #[serde(default, deserialize_with = "nullable")]
    translations: HashMap<String, RawCategoryTranslation>,
}

#[derive(Deserialize)]
struct RawCategoryTranslation {
    category: Option<RawCategoryFields>,
    #[serde(default, deserialize_with = "nullable")]
    markets: Vec<RawMarketTranslation>,
}

#[derive(Deserialize)]
struct RawCategoryFields {
    title: Option<String>,
}

#[derive(Deserialize)]
struct RawMarketTranslation {
    id: u64,
    title: Option<String>,
    question: Option<String>,
    #[serde(default, deserialize_with = "nullable")]
    outcomes: Vec<RawOutcomeTranslation>,
}

#[derive(Deserialize)]
struct RawOutcomeTranslation {
    /// Matches the outcome's `indexSet`.
    #[serde(default, deserialize_with = "nullable")]
    index: u32,
    #[serde(default, deserialize_with = "nullable")]
    name: String,
}

impl RawCategoryTranslation {
    fn into_translation(self) -> CategoryTranslation {
        let text = |value: Option<String>| {
            value
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        CategoryTranslation {
            title: text(self.category.and_then(|c| c.title)),
            markets: self
                .markets
                .into_iter()
                .map(|market| {
                    let name = |index| {
                        text(
                            market
                                .outcomes
                                .iter()
                                .find(|o| o.index == index)
                                .map(|o| o.name.clone()),
                        )
                    };
                    Translation {
                        market_id: market.id,
                        outcomes: name(1).zip(name(2)).map(|(first, second)| [first, second]),
                        question: text(market.question),
                        label: text(market.title),
                    }
                })
                .collect(),
        }
    }
}

/// Percent-encodes everything but unreserved characters, for use as one path segment.
fn path_segment(raw: &str) -> String {
    raw.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(byte).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// A match event of `GET /v1/orders/matches`: one settlement, with the taker's
/// fill and every maker's.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMatch {
    market: RawMatchMarket,
    taker: RawOrderFill,
    #[serde(default, deserialize_with = "nullable")]
    makers: Vec<RawOrderFill>,
    #[serde(default, deserialize_with = "nullable")]
    transaction_hash: String,
    #[serde(default, deserialize_with = "nullable")]
    executed_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMatchMarket {
    id: u64,
    #[serde(default, deserialize_with = "nullable")]
    title: String,
    #[serde(default, deserialize_with = "nullable")]
    question: String,
    #[serde(default, deserialize_with = "nullable")]
    polymarket_condition_ids: Vec<String>,
}

/// One side of a match. Amounts and prices are decimal strings in wei (10^18).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawOrderFill {
    /// `Bid` for a buy, `Ask` for a sale.
    #[serde(default, deserialize_with = "nullable")]
    quote_type: String,
    #[serde(default, deserialize_with = "nullable")]
    amount: String,
    #[serde(default, deserialize_with = "nullable")]
    price: String,
    outcome: Option<RawFillOutcome>,
    #[serde(default, deserialize_with = "nullable")]
    signer: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFillOutcome {
    #[serde(default, deserialize_with = "nullable")]
    name: String,
    #[serde(default, deserialize_with = "nullable")]
    index_set: u32,
}

/// A wei amount as a plain number: `"520000000000000000"` is 0.52.
fn from_wei(raw: &str) -> Option<f64> {
    let value: f64 = raw.trim().parse().ok()?;
    Some(value / 1e18).filter(|v| v.is_finite())
}

impl RawMatch {
    /// The fills in this match that belong to `address`: its taker order, and
    /// each of its maker orders.
    fn fills_of(self, address: &str) -> Vec<Fill> {
        let at = chrono::DateTime::parse_from_rfc3339(&self.executed_at)
            .map(|t| t.timestamp_millis())
            .unwrap_or_default();
        let market = self.market;
        let title = if market.question.is_empty() {
            market.title
        } else {
            market.question
        };
        let condition = market
            .polymarket_condition_ids
            .first()
            .map(|c| c.to_lowercase());
        let linked = !market.polymarket_condition_ids.is_empty();
        let tx = self.transaction_hash;
        let roles = std::iter::once((Role::Taker, self.taker))
            .chain(self.makers.into_iter().map(|m| (Role::Maker, m)));
        roles
            .filter(|(_, fill)| fill.signer.eq_ignore_ascii_case(address))
            .filter_map(|(role, fill)| {
                let side = match fill.quote_type.as_str() {
                    "Bid" | "BID" | "bid" => Side::Buy,
                    "Ask" | "ASK" | "ask" => Side::Sell,
                    _ => return None,
                };
                let outcome = fill.outcome?;
                Some(Fill {
                    venue: TraceVenue::Predict,
                    address: address.to_lowercase(),
                    at,
                    market_id: Some(market.id),
                    condition_id: condition.clone(),
                    linked,
                    title: title.clone(),
                    outcome: outcome.name,
                    first_outcome: match outcome.index_set {
                        1 => Some(true),
                        2 => Some(false),
                        _ => None,
                    },
                    token: None,
                    side,
                    role: Some(role),
                    price: from_wei(&fill.price)?,
                    shares: from_wei(&fill.amount)?,
                    tx: tx.clone(),
                })
            })
            .collect()
    }
}

/// One page of `GET /v1/markets`.
pub struct MarketsPage {
    pub markets: Vec<Market>,
    /// Cursor of the next page; `None` on the last one.
    pub cursor: Option<String>,
}

#[derive(Deserialize)]
struct Envelope<T> {
    data: T,
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Quote {
    market_id: u64,
    best_bid: Option<PriceLevel>,
    best_ask: Option<PriceLevel>,
}

#[derive(Deserialize)]
struct PriceLevel {
    price: f64,
    size: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawBook {
    market_id: u64,
    #[serde(default, deserialize_with = "nullable")]
    asks: Vec<Vec<f64>>,
    #[serde(default, deserialize_with = "nullable")]
    bids: Vec<Vec<f64>>,
}

impl RawBook {
    fn into_book(self) -> (u64, Book) {
        let levels = |raw: Vec<Vec<f64>>| -> Vec<Level> {
            raw.iter()
                .filter(|l| l.len() >= 2)
                .map(|l| Level {
                    price: l[0],
                    size: l[1],
                })
                .collect()
        };
        (
            self.market_id,
            Book::new(levels(self.bids), levels(self.asks)),
        )
    }
}

#[derive(Deserialize)]
struct Series {
    #[serde(default, deserialize_with = "nullable")]
    series: Vec<SeriesPoint>,
}

#[derive(Deserialize)]
struct SeriesPoint {
    x: f64,
    y: f64,
}

/// Splits `items` into owned batches of at most `size`.
fn batches<T: Clone>(items: &[T], size: usize) -> Vec<Vec<T>> {
    items.chunks(size).map(<[T]>::to_vec).collect()
}

impl PredictClient {
    pub fn new(cfg: &Config) -> Self {
        PredictClient {
            http: crate::http::client(),
            base: format!("{}/v1", cfg.predict_base),
            api_key: cfg.predict_api_key.clone(),
            general: RateGate::default(),
            trading: RateGate::default(),
        }
    }

    fn get(&self, path: &str) -> RequestBuilder {
        let request = self.http.get(format!("{}{path}", self.base));
        match &self.api_key {
            Some(key) => request.header("x-api-key", key),
            None => request,
        }
    }

    async fn fetch<T: DeserializeOwned>(
        &self,
        gate: &RateGate,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T, ApiError> {
        fetch_json(VENUE, path, Some(gate), || self.get(path).query(query)).await
    }

    /// One page of the markets that accept orders, in the platform's own order.
    pub async fn markets_page(&self, cursor: Option<&str>) -> Result<MarketsPage, ApiError> {
        let mut query = vec![
            ("first", PAGE_SIZE.to_string()),
            ("status", "OPEN".to_string()),
            ("includeStats", "true".to_string()),
        ];
        if let Some(cursor) = cursor {
            query.push(("after", cursor.to_string()));
        }
        let page: Envelope<Lenient<Market>> = self.fetch(&self.general, "/markets", &query).await?;
        Ok(MarketsPage {
            markets: page.data.0,
            cursor: page.cursor.filter(|c| !c.is_empty()),
        })
    }

    /// How long to leave between catalogue pages so that paging through every
    /// market uses at most 40% of the per-minute budget.
    pub async fn catalog_pace(&self) -> Duration {
        let per_minute = self.general.limit().await.unwrap_or(240).max(1);
        Duration::from_secs_f64(60.0 / (f64::from(per_minute) * 0.4))
    }

    /// Requests a minute Predict allows on its general routes, the order books
    /// of many markets at once among them.
    pub async fn general_limit(&self) -> u32 {
        self.general.limit().await.unwrap_or(240)
    }

    /// Whether less than `share` of this minute's budget for those routes is left.
    pub async fn general_budget_below(&self, share: f64) -> bool {
        self.general
            .headroom()
            .await
            .is_some_and(|left| left < share)
    }

    /// How long to leave between translation requests: a quarter of the per-minute
    /// budget at most, so that fetching titles never crowds out the scanner.
    pub async fn translation_pace(&self) -> Duration {
        let per_minute = self.general.limit().await.unwrap_or(240).max(1);
        Duration::from_secs_f64(60.0 / (f64::from(per_minute) * 0.25))
    }

    /// Predict's translation of a category and its markets into `language` (a code
    /// from `GET /v1/languages`, such as `zh-CN`). `None` when there is none yet.
    pub async fn category_translation(
        &self,
        slug: &str,
        language: &str,
    ) -> Result<Option<CategoryTranslation>, ApiError> {
        let path = format!("/categories/{}/translations", path_segment(slug));
        let query = [("languages", language.to_string())];
        let mut raw: RawTranslations = self.fetch(&self.general, &path, &query).await?;
        Ok(raw
            .translations
            .remove(language)
            .map(RawCategoryTranslation::into_translation))
    }

    /// Best bid and ask of each market that has a live book. Markets without one are absent.
    pub async fn quotes(&self, ids: &[u64]) -> Result<HashMap<u64, Top>, ApiError> {
        let batches = futures::stream::iter(batches(ids, QUOTES_BATCH)).map(|chunk| {
            async move {
                // Repeated `ids` parameters: the comma-separated form is capped well below 500 ids.
                let query: Vec<(&str, String)> =
                    chunk.iter().map(|id| ("ids", id.to_string())).collect();
                let quotes: Envelope<Lenient<Quote>> =
                    self.fetch(&self.trading, "/markets/quotes", &query).await?;
                Ok::<_, ApiError>(quotes.data.0)
            }
            .boxed()
        });
        let quotes: Vec<Vec<Quote>> = batches.buffer_unordered(4).try_collect().await?;
        Ok(quotes
            .into_iter()
            .flatten()
            .map(|q| {
                let valid = |l: &&PriceLevel| l.price > 0.0 && l.price < 1.0 && l.size > 0.0;
                let (bid, ask) = (
                    q.best_bid.as_ref().filter(valid),
                    q.best_ask.as_ref().filter(valid),
                );
                let top = Top {
                    bid: bid.map(|l| l.price),
                    bid_size: bid.map(|l| l.size),
                    ask: ask.map(|l| l.price),
                    ask_size: ask.map(|l| l.size),
                };
                (q.market_id, top)
            })
            .collect())
    }

    /// Full order books, priced in each market's first outcome. Markets without a book are absent.
    pub async fn orderbooks(&self, ids: &[u64]) -> Result<HashMap<u64, Book>, ApiError> {
        let batches = futures::stream::iter(batches(ids, BOOKS_BATCH)).map(|chunk| {
            async move {
                let query: Vec<(&str, String)> =
                    chunk.iter().map(|id| ("ids", id.to_string())).collect();
                let books: Envelope<Lenient<RawBook>> = self
                    .fetch(&self.general, "/markets/orderbooks", &query)
                    .await?;
                Ok::<_, ApiError>(books.data.0)
            }
            .boxed()
        });
        let books: Vec<Vec<RawBook>> = batches.buffer_unordered(3).try_collect().await?;
        Ok(books
            .into_iter()
            .flatten()
            .map(RawBook::into_book)
            .collect())
    }

    /// What `address` traded since `from_ms`, newest first, as maker or taker, at
    /// most `max_pages` pages of 150 settlements.
    pub async fn wallet_fills(
        &self,
        address: &str,
        from_ms: i64,
        max_pages: usize,
    ) -> Result<Fetched, ApiError> {
        let mut fetched = Fetched::default();
        let mut cursor: Option<String> = None;
        for page in 0..max_pages {
            let mut query = vec![
                ("first", "150".to_string()),
                ("signerAddress", address.to_string()),
                ("executedAfter", from_ms.to_string()),
            ];
            if let Some(cursor) = &cursor {
                query.push(("after", cursor.clone()));
            }
            // The orders routes count against the trading budget.
            let matches: Envelope<Lenient<RawMatch>> =
                self.fetch(&self.trading, "/orders/matches", &query).await?;
            let empty = matches.data.0.is_empty();
            fetched
                .fills
                .extend(matches.data.0.into_iter().flat_map(|m| m.fills_of(address)));
            cursor = matches.cursor.filter(|c| !c.is_empty());
            if cursor.is_none() || empty {
                break;
            }
            fetched.truncated = page + 1 == max_pages;
        }
        Ok(fetched)
    }

    /// The full order book of one market.
    pub async fn orderbook(&self, id: u64) -> Result<Book, ApiError> {
        let book: Envelope<RawBook> = self
            .fetch(&self.trading, &format!("/markets/{id}/orderbook"), &[])
            .await?;
        Ok(book.data.into_book().1)
    }

    /// The market's chance history as `(unix seconds, probability)` points, oldest
    /// first. Predict reports it in whole percent, so it is coarser than the book.
    pub async fn chance_history(
        &self,
        id: u64,
        from: i64,
        resolution: &str,
    ) -> Result<Vec<(i64, f64)>, ApiError> {
        let path = format!("/markets/{id}/timeseries");
        let mut points = Vec::new();
        let mut cursor: Option<String> = None;
        // A month of hourly points is three pages; the cap only guards against a cursor that never ends.
        for _ in 0..6 {
            let mut query = vec![
                ("metric", "chance".to_string()),
                ("from", from.to_string()),
                ("resolution", resolution.to_string()),
                ("limit", SERIES_PAGE.to_string()),
            ];
            if let Some(cursor) = &cursor {
                query.push(("after", cursor.clone()));
            }
            let page: Envelope<Series> = self.fetch(&self.general, &path, &query).await?;
            points.extend(page.data.series.iter().map(|p| (p.x as i64, p.y / 100.0)));
            cursor = page.cursor.filter(|c| !c.is_empty());
            if cursor.is_none() {
                break;
            }
        }
        Ok(points)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_a_market_listing() {
        let json = r#"{"success":true,"cursor":"MTQzMzk=","data":[
          {"id":12742,"title":"0","question":"Will no Fed rate cuts happen in 2026?","tradingStatus":"OPEN",
           "status":"REGISTERED","isNegRisk":true,"isYieldBearing":true,"feeRateBps":200,"decimalPrecision":3,
           "outcomes":[{"name":"No","indexSet":2,"onChainId":"2"},{"name":"Yes","indexSet":1,"onChainId":"1"}],
           "polymarketConditionIds":["0xabc"],"categorySlug":"how-many-fed-rate-cuts-in-2026","marketVariant":"DEFAULT",
           "spreadThreshold":0.06,"shareThreshold":100,
           "rewards":{"current":{"hourlyRate":40,"startsAt":"2026-07-21T14:15:00.000Z","endsAt":"soon"},
                      "schedule":[{"hourlyRate":10,"startsAt":"2026-07-01T00:00:00.000Z","endsAt":"2026-07-21T14:15:00.000Z"}]},
           "stats":{"totalLiquidityUsd":1500.5,"liquidity3cAskUsd":1,"volumeTotalUsd":9,"volume24hUsd":3.25}},
          {"id":7,"question":null,"outcomes":null,"polymarketConditionIds":null,"stats":null,"rewards":{"current":null}},
          {"id":"not a number"}
        ]}"#;
        let page: Envelope<Lenient<Market>> = serde_json::from_str(json).unwrap();
        assert_eq!(page.cursor.as_deref(), Some("MTQzMzk="));
        let markets = page.data.0;
        assert_eq!(markets.len(), 2);

        let m = &markets[0];
        assert_eq!(
            (m.id, m.fee_bps(), m.decimal_precision),
            (12742, Some(200.0), Some(3))
        );
        assert_eq!(
            m.outcome_names(),
            Some(["Yes".to_string(), "No".to_string()])
        );
        assert_eq!(m.polymarket_condition_ids, vec!["0xabc"]);
        assert_eq!(m.stats.unwrap().volume24h_usd, 3.25);
        let rewards = m.rewards.as_ref().unwrap();
        let current = rewards.current.as_ref().unwrap();
        // A date that does not read is left out; it does not cost the period.
        assert_eq!(
            (current.hourly_rate, current.starts_at, current.ends_at),
            (40.0, Some(1_784_643_300), None)
        );
        assert_eq!(rewards.schedule[0].ends_at, Some(1_784_643_300));
        assert_eq!(
            (m.spread_threshold, m.share_threshold),
            (Some(0.06), Some(100.0))
        );

        let sparse = &markets[1];
        assert!(sparse.question.is_empty() && sparse.polymarket_condition_ids.is_empty());
        assert_eq!(sparse.outcome_names(), None);
        // No fee given is an unknown fee, not a free market.
        assert_eq!(sparse.fee_bps(), None);
        assert!(sparse.rewards.as_ref().unwrap().current.is_none());
        assert_eq!(
            (sparse.spread_threshold, sparse.share_threshold),
            (None, None)
        );
    }

    #[test]
    fn a_match_yields_the_fills_of_the_wallet_looked_up() {
        // Shaped like a live response: a taker buying "Down" against two makers.
        let json = r#"{"success":true,"cursor":"next","data":[{
          "market":{"id":5040570,"title":"BTC 15m","question":"Bitcoin Up or Down - December 5, 7:45PM-8PM ET",
                    "categorySlug":"btc-updown-15m","polymarketConditionIds":["0xABC"],"outcomes":[]},
          "taker":{"quoteType":"Bid","amount":"31500000000000000000","price":"520000000000000000",
                   "outcome":{"name":"Down","indexSet":2},"signer":"0xAC0DBa369AdB70c7BabF6430Ac4844782Cb19Ace","hash":"0x1"},
          "amountFilled":"31500000000000000000","priceExecuted":"520000000000000000",
          "makers":[
            {"quoteType":"Bid","amount":"20000000000000000000","price":"480000000000000000",
             "outcome":{"name":"Up","indexSet":1},"signer":"0x2625FDF816863920d59974488da2f11BFD57C14e","hash":"0x2"},
            {"quoteType":"Ask","amount":"11500000000000000000","price":"520000000000000000",
             "outcome":{"name":"Down","indexSet":2},"signer":"0x2625fdf816863920d59974488da2f11bfd57c14e","hash":"0x3"}
          ],
          "transactionHash":"0xtx","executedAt":"2026-12-06T00:43:42.000Z"}]}"#;
        let page: Envelope<Lenient<RawMatch>> = serde_json::from_str(json).unwrap();
        assert_eq!(page.cursor.as_deref(), Some("next"));
        let raw = page.data.0;

        // A maker in two orders of the same settlement: a fill for each, whatever the case of the address.
        let maker = "0x2625fdf816863920d59974488da2f11bfd57c14e";
        let fills = raw.into_iter().next().unwrap().fills_of(maker);
        assert_eq!(fills.len(), 2);
        let first = &fills[0];
        assert_eq!(
            (
                first.role,
                first.side,
                first.outcome.as_str(),
                first.first_outcome
            ),
            (Some(Role::Maker), Side::Buy, "Up", Some(true))
        );
        assert!((first.price - 0.48).abs() < 1e-12 && (first.shares - 20.0).abs() < 1e-9);
        assert_eq!(
            (first.market_id, first.condition_id.as_deref()),
            (Some(5040570), Some("0xabc"))
        );
        assert_eq!(
            first.title,
            "Bitcoin Up or Down - December 5, 7:45PM-8PM ET"
        );
        assert_eq!(first.at, 1_796_517_822_000);
        assert!(first.linked && first.address == maker && first.tx == "0xtx");
        assert_eq!(
            (fills[1].side, fills[1].first_outcome),
            (Side::Sell, Some(false))
        );

        // The taker sees one fill; a stranger none.
        let page: Envelope<Lenient<RawMatch>> = serde_json::from_str(json).unwrap();
        let taker = page.data.0.into_iter().next().unwrap();
        let fills = taker.fills_of("0xac0dba369adb70c7babf6430ac4844782cb19ace");
        assert_eq!(fills.len(), 1);
        assert_eq!(
            (fills[0].role, fills[0].first_outcome),
            (Some(Role::Taker), Some(false))
        );
        let page: Envelope<Lenient<RawMatch>> = serde_json::from_str(json).unwrap();
        assert!(
            page.data
                .0
                .into_iter()
                .next()
                .unwrap()
                .fills_of("0x0000000000000000000000000000000000000001")
                .is_empty()
        );
        assert_eq!(from_wei("abc"), None);
    }

    #[test]
    fn decodes_a_category_translation() {
        let json = r#"{"translations":{"zh-CN":{"category":{"shortTitle":null,"title":"2026年美联储会进行多少次降息？"},"markets":[
          {"description":"","id":12743,"outcomes":[{"index":2,"name":"否"},{"index":1,"name":"是"}],"question":"2026年美联储会降息1次吗？","title":"1次 (25个基点)"},
          {"id":9,"outcomes":[{"index":1,"name":"BTF"}],"question":null,"title":"比赛获胜者"},
          {"id":10,"outcomes":null,"question":"  ","title":null}
        ]}}}"#;
        let mut raw: RawTranslations = serde_json::from_str(json).unwrap();
        let category = raw.translations.remove("zh-CN").unwrap().into_translation();
        assert_eq!(
            category.title.as_deref(),
            Some("2026年美联储会进行多少次降息？")
        );
        assert_eq!(
            category.markets[0],
            Translation {
                market_id: 12743,
                question: Some("2026年美联储会降息1次吗？".into()),
                label: Some("1次 (25个基点)".into()),
                outcomes: Some(["是".into(), "否".into()]),
            }
        );
        // Only a label, and one outcome short of a pair.
        assert_eq!(
            (
                category.markets[1].question.as_deref(),
                category.markets[1].label.as_deref()
            ),
            (None, Some("比赛获胜者"))
        );
        assert_eq!(category.markets[1].outcomes, None);
        // Blank strings count as missing.
        assert_eq!(
            (&category.markets[2].question, &category.markets[2].label),
            (&None, &None)
        );
        // A language without translations is simply absent.
        let empty: RawTranslations = serde_json::from_str(r#"{"translations":{}}"#).unwrap();
        assert!(empty.translations.is_empty());
    }

    #[test]
    fn a_fee_is_taken_at_face_value_only_when_believable_and_binary_means_two() {
        let market = |json: serde_json::Value| serde_json::from_value::<Market>(json).unwrap();
        let fee = |raw: serde_json::Value| {
            market(serde_json::json!({"id": 1, "feeRateBps": raw})).fee_bps()
        };
        assert_eq!(fee(serde_json::json!(200)), Some(200.0));
        assert_eq!(fee(serde_json::json!("150")), Some(150.0));
        assert_eq!(fee(serde_json::json!(0)), Some(0.0));
        for odd in [
            serde_json::json!(null),
            serde_json::json!(-5),
            serde_json::json!(25_000),
            serde_json::json!("lots"),
        ] {
            assert_eq!(fee(odd), None);
        }
        // A third outcome, whatever its index, makes a market that is not binary.
        let three = market(serde_json::json!({"id": 2, "outcomes": [
            {"name": "Yes", "indexSet": 1}, {"name": "No", "indexSet": 2}, {"name": "Maybe", "indexSet": 4}
        ]}));
        assert_eq!(three.outcome_names(), None);
    }

    #[test]
    fn path_segments_are_escaped() {
        assert_eq!(
            path_segment("btc-updown-5m-1796238300"),
            "btc-updown-5m-1796238300"
        );
        assert_eq!(path_segment("a/b?c d"), "a%2Fb%3Fc%20d");
    }

    #[test]
    fn decodes_books_in_any_order() {
        let json = r#"{"marketId":1,"updateTimestampMs":5,"asks":[[0.493,20003],[0.492,30192.26]],"bids":[[0.49,1365.44],[0.491,303518.1]]}"#;
        let (id, book) = serde_json::from_str::<RawBook>(json).unwrap().into_book();
        assert_eq!(id, 1);
        assert_eq!(book.top().bid, Some(0.491));
        assert_eq!(book.top().ask, Some(0.492));
        assert_eq!(book.top().ask_size, Some(30192.26));
    }
}

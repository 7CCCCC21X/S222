//! Client for Polymarket's public market data: the Gamma API for market
//! metadata and the CLOB API for prices and order books. Neither needs a key.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use futures::{FutureExt, StreamExt, TryStreamExt};
use serde::Deserialize;

use crate::arb::{Book, Level, Top};
use crate::config::Config;
use crate::http::{ApiError, Lenient, fetch_json, flexible_number, nullable};
use crate::trace::{Fetched, Fill, Side, Venue as TraceVenue};

const VENUE: &str = "Polymarket";
/// Most condition ids one Gamma request can carry before its URL is refused as too long.
pub const GAMMA_BATCH: usize = 100;
/// `POST /prices` takes 500 entries, and each token needs one per side.
const PRICES_BATCH: usize = 250;
/// Most token ids `POST /books` takes.
const BOOKS_BATCH: usize = 500;

pub struct PolyClient {
    http: reqwest::Client,
    gamma: String,
    clob: String,
    /// The Data API, which serves a wallet's trades.
    data: String,
}

/// A page of `GET /v2/trades` on the Data API.
#[derive(Deserialize)]
struct TradesPage {
    data: Lenient<RawTrade>,
    pagination: Option<TradesPagination>,
}

#[derive(Deserialize)]
struct TradesPagination {
    #[serde(default, deserialize_with = "nullable")]
    next_cursor: String,
    #[serde(default, deserialize_with = "nullable")]
    has_more: bool,
}

/// One fill of a wallet, from its own side.
#[derive(Deserialize)]
struct RawTrade {
    /// `BUY` or `SELL`.
    #[serde(default, deserialize_with = "nullable")]
    side: String,
    #[serde(default, deserialize_with = "nullable")]
    token_id: String,
    #[serde(default, deserialize_with = "nullable")]
    condition_id: String,
    #[serde(default, deserialize_with = "flexible_number")]
    size: Option<f64>,
    #[serde(default, deserialize_with = "flexible_number")]
    price: Option<f64>,
    /// Block time, unix seconds.
    #[serde(default, deserialize_with = "nullable")]
    timestamp: i64,
    #[serde(default, deserialize_with = "nullable")]
    title: String,
    #[serde(default, deserialize_with = "nullable")]
    outcome: String,
    #[serde(default, deserialize_with = "nullable")]
    transaction_hash: String,
}

impl RawTrade {
    fn into_fill(self, address: &str) -> Option<Fill> {
        let side = match self.side.to_ascii_uppercase().as_str() {
            "BUY" => Side::Buy,
            "SELL" => Side::Sell,
            _ => return None,
        };
        Some(Fill {
            venue: TraceVenue::Poly,
            address: address.to_lowercase(),
            at: self.timestamp * 1000,
            market_id: None,
            condition_id: Some(self.condition_id.to_lowercase()).filter(|c| !c.is_empty()),
            linked: true,
            title: self.title,
            outcome: self.outcome,
            first_outcome: None,
            token: Some(self.token_id).filter(|t| !t.is_empty()),
            side,
            role: None,
            price: self.price?,
            shares: self.size?,
            tx: self.transaction_hash,
        })
    }
}

/// A market as listed by the Gamma API, reduced to the fields used here.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GammaMarket {
    #[serde(default, deserialize_with = "nullable")]
    pub condition_id: String,
    #[serde(default, deserialize_with = "nullable")]
    pub question: String,
    #[serde(default, deserialize_with = "nullable")]
    pub slug: String,
    /// Outcome names, in the order of `clob_token_ids`.
    #[serde(default, deserialize_with = "json_list")]
    pub outcomes: Vec<String>,
    /// The CLOB token of each outcome.
    #[serde(default, deserialize_with = "json_list")]
    pub clob_token_ids: Vec<String>,
    pub end_date: Option<String>,
    /// Kick-off of the fixture a sports market is about.
    pub game_start_time: Option<String>,
    pub accepting_orders: Option<bool>,
    pub closed: Option<bool>,
    /// Where UMA's resolution of the market stands: `proposed`, `disputed`,
    /// `resolved`, or nothing while no outcome has been put forward. Trading
    /// carries on meanwhile.
    pub uma_resolution_status: Option<String>,
    pub fees_enabled: Option<bool>,
    pub fee_schedule: Option<FeeSchedule>,
    /// Name of the fee schedule, such as `sports_fees_v3`. It doubles as a category.
    pub fee_type: Option<String>,
    #[serde(default, deserialize_with = "flexible_number")]
    pub liquidity_num: Option<f64>,
    #[serde(default, deserialize_with = "flexible_number")]
    pub volume24hr: Option<f64>,
    #[serde(default, deserialize_with = "nullable")]
    pub events: Vec<GammaEvent>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GammaEvent {
    #[serde(default, deserialize_with = "nullable")]
    pub slug: String,
}

/// Parameters of `fee = shares * rate * (p * (1 - p)) ^ exponent`, charged to takers.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct FeeSchedule {
    #[serde(default, deserialize_with = "flexible_number")]
    pub rate: Option<f64>,
    #[serde(default, deserialize_with = "flexible_number")]
    pub exponent: Option<f64>,
}

impl GammaMarket {
    /// `(rate, exponent)` of the taker fee; a zero rate when the market charges none.
    pub fn taker_fee(&self) -> (f64, f64) {
        match (self.fees_enabled, self.fee_schedule) {
            (Some(true), Some(schedule)) => (
                schedule.rate.unwrap_or(0.0).max(0.0),
                schedule.exponent.unwrap_or(1.0),
            ),
            _ => (0.0, 1.0),
        }
    }

    /// Whether an outcome has been put forward on Polymarket and its resolution is
    /// under way, while the market may still be trading.
    pub fn resolution_underway(&self) -> bool {
        matches!(
            self.uma_resolution_status.as_deref().map(str::trim),
            Some(status) if !status.is_empty()
        )
    }

    pub fn end_time(&self) -> Option<DateTime<Utc>> {
        self.end_date.as_deref().and_then(parse_time)
    }

    pub fn game_start(&self) -> Option<DateTime<Utc>> {
        self.game_start_time.as_deref().and_then(parse_time)
    }

    /// Link to the market on polymarket.com.
    pub fn url(&self) -> String {
        match self
            .events
            .first()
            .map(|e| e.slug.as_str())
            .filter(|s| !s.is_empty())
        {
            Some(event) => format!("https://polymarket.com/event/{event}/{}", self.slug),
            None => format!("https://polymarket.com/market/{}", self.slug),
        }
    }
}

/// Parses the timestamp spellings Gamma uses: RFC 3339 (`2027-01-01T04:59:00Z`) and
/// Postgres style (`2026-08-08 15:00:00+00`).
fn parse_time(raw: &str) -> Option<DateTime<Utc>> {
    let mut text = raw.trim().replacen(' ', "T", 1);
    // An offset given in hours only ("+00") needs its minutes to be RFC 3339.
    let sign = text
        .rfind(['+', '-'])
        .filter(|&at| at > 10 && text.len() - at == 3);
    if sign.is_some() {
        text.push_str(":00");
    }
    DateTime::parse_from_rfc3339(&text)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// Gamma sends some lists as a JSON string holding a JSON array (`"[\"Yes\", \"No\"]"`).
fn json_list<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        List(Vec<String>),
        Text(String),
        Other(serde::de::IgnoredAny),
    }
    Ok(match <Raw as Deserialize>::deserialize(deserializer)? {
        Raw::List(list) => list,
        Raw::Text(text) => serde_json::from_str(&text).unwrap_or_default(),
        Raw::Other(_) => Vec::new(),
    })
}

#[derive(Deserialize)]
struct RawBook {
    #[serde(default, deserialize_with = "nullable")]
    asset_id: String,
    #[serde(default, deserialize_with = "nullable")]
    bids: Vec<RawLevel>,
    #[serde(default, deserialize_with = "nullable")]
    asks: Vec<RawLevel>,
}

#[derive(Deserialize)]
struct RawLevel {
    #[serde(default, deserialize_with = "flexible_number")]
    price: Option<f64>,
    #[serde(default, deserialize_with = "flexible_number")]
    size: Option<f64>,
}

impl RawBook {
    fn into_book(self) -> (String, Book) {
        let levels = |raw: Vec<RawLevel>| -> Vec<Level> {
            raw.iter()
                .filter_map(|l| {
                    Some(Level {
                        price: l.price?,
                        size: l.size?,
                    })
                })
                .collect()
        };
        (
            self.asset_id,
            Book::new(levels(self.bids), levels(self.asks)),
        )
    }
}

#[derive(Deserialize)]
struct SidePrices {
    /// Best bid: the price a buy order would have to beat.
    #[serde(default, rename = "BUY", deserialize_with = "flexible_number")]
    buy: Option<f64>,
    /// Best ask.
    #[serde(default, rename = "SELL", deserialize_with = "flexible_number")]
    sell: Option<f64>,
}

#[derive(Deserialize)]
struct PriceHistory {
    #[serde(default, deserialize_with = "nullable")]
    history: Vec<PricePoint>,
}

#[derive(Deserialize)]
struct PricePoint {
    t: i64,
    p: f64,
}

/// Splits `items` into owned batches of at most `size`.
fn batches<T: Clone>(items: &[T], size: usize) -> Vec<Vec<T>> {
    items.chunks(size).map(<[T]>::to_vec).collect()
}

impl PolyClient {
    pub fn new(cfg: &Config) -> Self {
        PolyClient {
            http: crate::http::client(),
            gamma: cfg.gamma_base.trim_end_matches('/').to_string(),
            clob: cfg.clob_base.trim_end_matches('/').to_string(),
            data: cfg.poly_data_base.trim_end_matches('/').to_string(),
        }
    }

    /// What `user` traded since `from_ms`, newest first, as maker or taker, at
    /// most `max_pages` pages of 1,000 fills. `user` is the proxy wallet a
    /// Polymarket profile shows.
    pub async fn wallet_fills(
        &self,
        user: &str,
        from_ms: i64,
        max_pages: usize,
    ) -> Result<Fetched, ApiError> {
        let url = format!("{}/v2/trades", self.data);
        // The feed's cursor carries the seek anchor only: every page restates the filters.
        let filters = vec![
            ("user", user.to_string()),
            ("taker_only", "false".to_string()),
            ("start", (from_ms / 1000).max(1).to_string()),
        ];
        let mut fetched = Fetched::default();
        let mut cursor: Option<String> = None;
        for page in 0..max_pages {
            let mut query = filters.clone();
            match &cursor {
                Some(cursor) => query.push(("cursor", cursor.clone())),
                None => query.push(("limit", "1000".to_string())),
            }
            let trades: TradesPage = fetch_json(VENUE, "/v2/trades", None, || {
                self.http.get(&url).query(&query)
            })
            .await?;
            fetched
                .fills
                .extend(trades.data.0.into_iter().filter_map(|t| t.into_fill(user)));
            cursor = trades
                .pagination
                .filter(|p| p.has_more)
                .map(|p| p.next_cursor)
                .filter(|c| !c.is_empty());
            if cursor.is_none() {
                break;
            }
            fetched.truncated = page + 1 == max_pages;
        }
        Ok(fetched)
    }

    /// Markets still open for the given condition ids. Closed ones are left out.
    pub async fn markets(&self, condition_ids: &[String]) -> Result<Vec<GammaMarket>, ApiError> {
        let batches = futures::stream::iter(batches(condition_ids, GAMMA_BATCH)).map(|chunk| {
            async move {
                let mut query: Vec<(&str, String)> = vec![("limit", chunk.len().to_string())];
                query.extend(chunk.iter().map(|id| ("condition_ids", id.clone())));
                let url = format!("{}/markets", self.gamma);
                let markets: Lenient<GammaMarket> = fetch_json(VENUE, "/markets", None, || {
                    self.http.get(&url).query(&query)
                })
                .await?;
                Ok::<_, ApiError>(markets.0)
            }
            .boxed()
        });
        let markets: Vec<Vec<GammaMarket>> = batches.buffer_unordered(4).try_collect().await?;
        Ok(markets.into_iter().flatten().collect())
    }

    /// Best bid and ask price of each token, without sizes. Tokens the CLOB does not know are absent.
    pub async fn prices(&self, tokens: &[String]) -> Result<HashMap<String, Top>, ApiError> {
        let batches = futures::stream::iter(batches(tokens, PRICES_BATCH)).map(|chunk| {
            async move {
                let body: Vec<serde_json::Value> = chunk
                    .iter()
                    .flat_map(|token| {
                        ["BUY", "SELL"]
                            .map(|side| serde_json::json!({ "token_id": token, "side": side }))
                    })
                    .collect();
                let url = format!("{}/prices", self.clob);
                let prices: HashMap<String, SidePrices> =
                    fetch_json(VENUE, "/prices", None, || self.http.post(&url).json(&body)).await?;
                Ok::<_, ApiError>(prices)
            }
            .boxed()
        });
        let prices: Vec<HashMap<String, SidePrices>> =
            batches.buffer_unordered(6).try_collect().await?;
        Ok(prices
            .into_iter()
            .flatten()
            .map(|(token, side)| {
                // The CLOB answers "0" for an empty side.
                let quoted = |p: &f64| *p > 0.0 && *p < 1.0;
                let top = Top {
                    bid: side.buy.filter(quoted),
                    ask: side.sell.filter(quoted),
                    ..Top::default()
                };
                (token, top)
            })
            .collect())
    }

    /// Full order books by token id. Each is priced in its own token.
    pub async fn books(&self, tokens: &[String]) -> Result<HashMap<String, Book>, ApiError> {
        let batches = futures::stream::iter(batches(tokens, BOOKS_BATCH)).map(|chunk| {
            async move {
                let body: Vec<serde_json::Value> = chunk
                    .iter()
                    .map(|token| serde_json::json!({ "token_id": token }))
                    .collect();
                let url = format!("{}/books", self.clob);
                let books: Lenient<RawBook> =
                    fetch_json(VENUE, "/books", None, || self.http.post(&url).json(&body)).await?;
                Ok::<_, ApiError>(books.0)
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

    /// The full order book of one token.
    pub async fn book(&self, token: &str) -> Result<Book, ApiError> {
        let url = format!("{}/book", self.clob);
        let book: RawBook = fetch_json(VENUE, "/book", None, || {
            self.http.get(&url).query(&[("token_id", token)])
        })
        .await?;
        Ok(book.into_book().1)
    }

    /// A token's price history as `(unix seconds, price)` points, oldest first,
    /// one point every `fidelity_minutes`.
    pub async fn price_history(
        &self,
        token: &str,
        from: i64,
        fidelity_minutes: u32,
    ) -> Result<Vec<(i64, f64)>, ApiError> {
        let url = format!("{}/prices-history", self.clob);
        let query = [
            ("market", token.to_string()),
            ("startTs", from.to_string()),
            ("fidelity", fidelity_minutes.to_string()),
        ];
        let history: PriceHistory = fetch_json(VENUE, "/prices-history", None, || {
            self.http.get(&url).query(&query)
        })
        .await?;
        Ok(history.history.iter().map(|p| (p.t, p.p)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn decodes_a_page_of_a_wallets_trades() {
        // Shaped like a live /v2/trades response.
        let json = r#"{"data":[
          {"proxy_wallet":"0x35f7738e80ce11986778426f9054c09b453e89f4","side":"SELL","token_id":"111",
           "condition_id":"0x0F49DB","size":31.51,"price":0.0886347191,"timestamp":1796504515,
           "title":"Will Gavin Newsom win the 2028 Democratic presidential nomination?","slug":"newsom",
           "icon":"","event_slug":"democratic-presidential-nominee-2028","outcome":"Yes","outcome_index":0,
           "name":"","pseudonym":"","bio":"","profile_image":"","profile_image_optimized":"",
           "transaction_hash":"0x2522"},
          {"proxy_wallet":"0x35f7738e80ce11986778426f9054c09b453e89f4","side":"BUY","token_id":"222",
           "condition_id":"0x0f49db","size":"10","price":"0.91","timestamp":1796504469,"title":"","outcome":"No",
           "outcome_index":1,"transaction_hash":"0x2e7b"},
          {"side":"HOLD","size":1,"price":0.5,"timestamp":1}
        ],"pagination":{"limit":3,"offset":0,"has_more":true,"next_cursor":"abc"}}"#;
        let page: TradesPage = serde_json::from_str(json).unwrap();
        let next = page.pagination.as_ref().unwrap();
        assert!(next.has_more && next.next_cursor == "abc");
        let user = "0x35F7738E80CE11986778426F9054C09B453E89F4";
        let fills: Vec<Fill> = page
            .data
            .0
            .into_iter()
            .filter_map(|t| t.into_fill(user))
            .collect();
        // A side that is neither buying nor selling is not a fill.
        assert_eq!(fills.len(), 2);
        let sale = &fills[0];
        assert_eq!(
            (sale.venue, sale.side, sale.role),
            (TraceVenue::Poly, Side::Sell, None)
        );
        assert_eq!(
            (sale.condition_id.as_deref(), sale.token.as_deref()),
            (Some("0x0f49db"), Some("111"))
        );
        assert_eq!(
            (sale.at, sale.price, sale.shares),
            (1_796_504_515_000, 0.0886347191, 31.51)
        );
        assert_eq!(sale.address, user.to_lowercase());
        // Numbers sent as strings read the same.
        assert_eq!(
            (fills[1].side, fills[1].price, fills[1].shares),
            (Side::Buy, 0.91, 10.0)
        );
    }

    #[test]
    fn decodes_a_gamma_market() {
        let json = r#"[{"id":"559651","question":"Xi Jinping out before 2027?","conditionId":"0xA467","slug":"xi-out",
          "endDate":"2027-01-01T04:59:00Z","gameStartTime":"2026-08-08 15:00:00+00",
          "outcomes":"[\"Yes\", \"No\"]","clobTokenIds":"[\"111\", \"222\"]",
          "liquidityNum":323960.69,"volume24hr":35511,"acceptingOrders":true,"feesEnabled":true,"feeType":"politics_fees",
          "feeSchedule":{"exponent":1,"rate":"0.01","takerOnly":true,"rebateRate":0.25},
          "events":[{"id":"30828","slug":"xi-jinping-out-before-2027","title":"x"}]},
         {"conditionId":"0xB","question":"no fees","slug":"plain","outcomes":["A","B"],"clobTokenIds":null,
          "feesEnabled":false,"feeSchedule":null,"volume24hr":null}]"#;
        let Lenient(markets) = serde_json::from_str::<Lenient<GammaMarket>>(json).unwrap();
        let m = &markets[0];
        assert_eq!(m.outcomes, vec!["Yes", "No"]);
        assert_eq!(m.clob_token_ids, vec!["111", "222"]);
        assert_eq!(m.taker_fee(), (0.01, 1.0));
        assert_eq!(m.volume24hr, Some(35511.0));
        assert_eq!(
            m.end_time(),
            Some(Utc.with_ymd_and_hms(2027, 1, 1, 4, 59, 0).unwrap())
        );
        assert_eq!(
            m.game_start(),
            Some(Utc.with_ymd_and_hms(2026, 8, 8, 15, 0, 0).unwrap())
        );
        assert_eq!(
            m.url(),
            "https://polymarket.com/event/xi-jinping-out-before-2027/xi-out"
        );

        let plain = &markets[1];
        assert_eq!(plain.outcomes, vec!["A", "B"]);
        assert!(plain.clob_token_ids.is_empty());
        assert_eq!(plain.taker_fee(), (0.0, 1.0));
        assert_eq!((plain.end_time(), plain.volume24hr), (None, None));
        assert_eq!(plain.url(), "https://polymarket.com/market/plain");
    }

    #[test]
    fn parses_every_timestamp_spelling() {
        let expected = Utc.with_ymd_and_hms(2026, 12, 6, 4, 59, 59).unwrap();
        assert_eq!(parse_time("2026-12-06T04:59:59Z"), Some(expected));
        assert_eq!(
            parse_time("2026-12-06T04:59:59.999Z").map(|t| t.timestamp()),
            Some(expected.timestamp())
        );
        assert_eq!(parse_time("2026-12-06 04:59:59+00"), Some(expected));
        assert_eq!(parse_time("2026-12-05 23:59:59-05"), Some(expected));
        assert_eq!(parse_time("2026-12-06 04:59:59+00:00"), Some(expected));
        assert_eq!(parse_time("2026-12-06"), None);
        assert_eq!(parse_time(""), None);
    }

    #[test]
    fn decodes_books_whose_best_levels_come_last() {
        // The CLOB lists bids ascending and asks descending, as strings.
        let json = r#"{"market":"0x6c","asset_id":"4436","timestamp":"1","bids":[{"price":"0.01","size":"1006.53"},{"price":"0.09","size":"93.26"}],
          "asks":[{"price":"0.99","size":"8.39"},{"price":"0.17","size":"0.2"}],"min_order_size":"5","tick_size":"0.01"}"#;
        let (token, book) = serde_json::from_str::<RawBook>(json).unwrap().into_book();
        assert_eq!(token, "4436");
        assert_eq!(
            book.top(),
            Top {
                bid: Some(0.09),
                bid_size: Some(93.26),
                ask: Some(0.17),
                ask_size: Some(0.2)
            }
        );
    }

    #[test]
    fn decodes_side_prices() {
        let json = r#"{"1":{"BUY":"0.989","SELL":"0.99"},"2":{"BUY":"0","SELL":"0.001"},"3":{}}"#;
        let prices: HashMap<String, SidePrices> = serde_json::from_str(json).unwrap();
        assert_eq!(
            (prices["1"].buy, prices["1"].sell),
            (Some(0.989), Some(0.99))
        );
        assert_eq!(prices["2"].buy, Some(0.0));
        assert_eq!((prices["3"].buy, prices["3"].sell), (None, None));
    }
}

//! HTTP surface: the dashboard's static files and the JSON API behind it.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures::FutureExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tower_http::compression::CompressionLayer;

use crate::arb::{self, Book, Direction, Fee, Legs, Level, Outcome, Top};
use crate::buy;
use crate::depth::{self, Depths, Venue};
use crate::model::{Depth, Group, MIN_COUNTED_PROFIT, Pair, PairState, Reward, RewardSpan, Solo};
use crate::scanner::App;
use crate::trace::{self, OnRecord};
use crate::translate::{Translated, Translations};

const INDEX_HTML: &str = include_str!("../web/index.html");
/// The dashboard's files, compiled into the binary: `(name, content type, body)`.
const ASSETS: [(&str, &str, &str); 8] = [
    (
        "app.css",
        "text/css; charset=utf-8",
        include_str!("../web/app.css"),
    ),
    ("app.js", JAVASCRIPT, include_str!("../web/app.js")),
    ("charts.js", JAVASCRIPT, include_str!("../web/charts.js")),
    ("detail.js", JAVASCRIPT, include_str!("../web/detail.js")),
    ("labels.js", JAVASCRIPT, include_str!("../web/labels.js")),
    ("theme.js", JAVASCRIPT, include_str!("../web/theme.js")),
    ("trace.js", JAVASCRIPT, include_str!("../web/trace.js")),
    ("util.js", JAVASCRIPT, include_str!("../web/util.js")),
];
const JAVASCRIPT: &str = "text/javascript; charset=utf-8";
/// Pairs quoted wider than this on either venue have no meaningful mid price, so
/// they are left off the gap chart.
const CHART_MAX_WIDTH: f64 = 0.10;

/// Rows served per request unless the client asks otherwise, and the most it may ask for.
const DEFAULT_ROWS: usize = 100;
const MAX_ROWS: usize = 500;
/// Price levels of each side of a book sent to the detail view.
const BOOK_LEVELS: usize = 40;
/// How far off a bound a figure may be and still meet it. See [`at_least`].
const BOUND_SLACK: f64 = 1e-9;
/// How long a pair's live books and price history are reused before being fetched again.
const DETAIL_TTL: Duration = Duration::from_secs(3);
const SERIES_TTL: Duration = Duration::from_secs(60);
/// Most cached responses kept per cache.
const CACHE_ENTRIES: usize = 400;
/// Most uncached detail and history lookups served per minute, across all visitors.
/// Each costs a request or more against the Predict key the scanner also runs on.
const LOOKUPS_PER_MINUTE: u32 = 90;
/// Most wallet lookups served per minute, across all visitors. Each pages through
/// up to [`TRACE_PREDICT_PAGES`] and [`TRACE_POLY_PAGES`] pages per wallet.
const TRACES_PER_MINUTE: u32 = 10;
/// How long a wallet lookup is served again before both venues are asked afresh.
const TRACE_TTL: Duration = Duration::from_secs(60);
/// Pages of fills read per wallet: 150 settlements a page on Predict, 1,000
/// fills a page on Polymarket.
const TRACE_PREDICT_PAGES: usize = 20;
const TRACE_POLY_PAGES: usize = 5;
/// What the dashboard's own pages may load: only this origin.
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
     img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Which kind of market a cached answer is about. A market can move from one
/// kind to the other between catalog builds, and the answers differ in shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Pair,
    Solo,
}

/// A pair's live books as last read, and when, in unix milliseconds.
struct PairBooks {
    predict: Book,
    poly: Book,
    at: i64,
}

#[derive(Clone)]
struct Ctx {
    app: Arc<App>,
    /// Live books, by market. What is made of them depends on the request (the
    /// size and budget it quotes for), so the books are kept, not the answer.
    pair_books: Cache<u64, Arc<PairBooks>>,
    solo_books: Cache<u64, Arc<(Book, i64)>>,
    series: Cache<(Kind, u64, &'static str)>,
    /// Bounds how many visitors can make us call the venues at once.
    upstream: Arc<Semaphore>,
    /// Bounds how often they can, so browsing cannot starve the scanner of its API quota.
    budget: Arc<Mutex<Budget>>,
    /// Wallet lookups, which page through both venues' fills: kept a minute, and few a minute.
    traces: Arc<Mutex<HashMap<String, (Instant, Bytes)>>>,
    trace_budget: Arc<Mutex<Budget>>,
}

/// A count of venue lookups allowed per minute, shared by all visitors.
struct Budget {
    window_started: Instant,
    used: u32,
    limit: u32,
}

impl Budget {
    fn new(limit: u32) -> Budget {
        Budget {
            window_started: Instant::now(),
            used: 0,
            limit,
        }
    }

    fn take(&mut self, now: Instant) -> bool {
        if now.duration_since(self.window_started) >= Duration::from_secs(60) {
            self.window_started = now;
            self.used = 0;
        }
        self.used += 1;
        self.used <= self.limit
    }
}

impl Ctx {
    /// The Chinese wording of a market someone opened. When there is none yet, its
    /// category goes to the front of the translation queue.
    fn translated(&self, market_id: u64, category_slug: &str) -> Option<Arc<Translated>> {
        let found = self.app.translations().get(market_id).cloned();
        if found.is_none() && self.app.cfg.translate_titles {
            self.app
                .translations_mut()
                .prioritize([category_slug], Instant::now());
        }
        found
    }

    /// Queues the categories of the untranslated rows a reader of Chinese was just
    /// shown. Returns how many of those rows have a translation on its way, as
    /// opposed to none that Predict could give when last asked.
    fn expect_titles(&self, lang: &Option<String>, untranslated: Vec<&str>) -> usize {
        if !wants_chinese(lang) || !self.app.cfg.translate_titles {
            return 0;
        }
        let now = Instant::now();
        let mut translations = self.app.translations_mut();
        let pending = untranslated
            .iter()
            .filter(|slug| translations.due(slug, now))
            .count();
        translations.prioritize(untranslated, now);
        pending
    }

    /// Waits for a slot to call the venues, or refuses when this minute's budget is spent.
    async fn lookup_permit(&self) -> Result<tokio::sync::SemaphorePermit<'_>, ApiFailure> {
        if !self
            .budget
            .lock()
            .expect("budget lock")
            .take(Instant::now())
        {
            return Err(ApiFailure(
                StatusCode::TOO_MANY_REQUESTS,
                "too many order book lookups this minute, try again shortly".into(),
            ));
        }
        Ok(self
            .upstream
            .acquire()
            .await
            .expect("semaphore is never closed"))
    }
}

pub fn router(app: Arc<App>) -> Router {
    let ctx = Ctx {
        app,
        pair_books: Cache::default(),
        solo_books: Cache::default(),
        series: Cache::default(),
        upstream: Arc::new(Semaphore::new(6)),
        budget: Arc::new(Mutex::new(Budget::new(LOOKUPS_PER_MINUTE))),
        traces: Arc::default(),
        trace_budget: Arc::new(Mutex::new(Budget::new(TRACES_PER_MINUTE))),
    };
    Router::new()
        .route("/", get(index))
        .route("/assets/{file}", get(asset_file))
        .route("/healthz", get(|| async { "ok" }))
        .route("/api/status", get(status))
        .route("/api/pairs", get(pairs))
        .route("/api/pairs/{id}", get(pair_detail))
        .route("/api/pairs/{id}/series", get(pair_series))
        .route("/api/buys", get(buys))
        .route("/api/solo", get(solos))
        .route("/api/solo/{id}", get(solo_detail))
        .route("/api/solo/{id}/series", get(solo_series))
        .route("/api/titles", get(titles))
        .route("/api/trace", get(trace_wallets))
        .route("/api/records", get(records))
        .layer(CompressionLayer::new())
        .layer(axum::middleware::map_response(security_headers))
        .with_state(ctx)
}

/// Headers that keep the dashboard from being framed, sniffed, or made to load
/// anything from elsewhere. Market names come from the venues, so the page is
/// built to treat them as text, and this is the second line of defence.
async fn security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
    ] {
        headers.insert(name, header::HeaderValue::from_static(value));
    }
    response
}

async fn index(headers: HeaderMap) -> Response {
    asset(&headers, "text/html; charset=utf-8", INDEX_HTML)
}

async fn asset_file(headers: HeaderMap, Path(file): Path<String>) -> Response {
    match ASSETS.iter().find(|(name, _, _)| *name == file) {
        Some((_, content_type, body)) => asset(&headers, content_type, body),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Serves an embedded file. The browser keeps it but asks each time whether it
/// changed, so a new deployment is picked up on the next page load.
fn asset(headers: &HeaderMap, content_type: &'static str, body: &'static str) -> Response {
    let etag = format!("\"{:016x}\"", fnv1a(body.as_bytes()));
    let cached = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        == Some(etag.as_str());
    let common = [
        (header::ETAG, etag),
        (header::CACHE_CONTROL, "no-cache".to_string()),
    ];
    if cached {
        (StatusCode::NOT_MODIFIED, common).into_response()
    } else {
        (common, [(header::CONTENT_TYPE, content_type)], body).into_response()
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// A small time-limited cache, of serialised JSON responses unless told otherwise.
struct Cache<K, V = Bytes>(Arc<Mutex<HashMap<K, (Instant, V)>>>);

impl<K, V> Default for Cache<K, V> {
    fn default() -> Self {
        Cache(Arc::default())
    }
}

impl<K, V> Clone for Cache<K, V> {
    fn clone(&self) -> Self {
        Cache(self.0.clone())
    }
}

impl<K: std::hash::Hash + Eq + Copy, V: Clone> Cache<K, V> {
    fn get(&self, key: K, ttl: Duration) -> Option<V> {
        let entries = self.0.lock().expect("cache lock");
        entries
            .get(&key)
            .filter(|(at, _)| at.elapsed() < ttl)
            .map(|(_, value)| value.clone())
    }

    /// Remembers `value` under `key` and hands it back. A full cache first lets
    /// go of what has expired; if it is still full, only keys it holds already
    /// are refreshed.
    fn put(&self, key: K, ttl: Duration, value: V) -> V {
        let mut entries = self.0.lock().expect("cache lock");
        if entries.len() >= CACHE_ENTRIES {
            entries.retain(|_, (at, _)| at.elapsed() < ttl);
        }
        if entries.len() < CACHE_ENTRIES || entries.contains_key(&key) {
            entries.insert(key, (Instant::now(), value.clone()));
        }
        value
    }
}

impl<K: std::hash::Hash + Eq + Copy> Cache<K> {
    /// Serialises `value`, remembers it under `key`, and returns the bytes.
    fn put_json(&self, key: K, ttl: Duration, value: &Value) -> Bytes {
        self.put(key, ttl, Bytes::from(value.to_string()))
    }
}

/// Answers with JSON that is already serialised.
fn json_body(body: Bytes) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// An error answered as `{ "error": … }` with a matching status.
struct ApiFailure(StatusCode, String);

impl IntoResponse for ApiFailure {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Rounds to `places` decimals, so that JSON carries `0.9845`, not `0.9845000000000002`.
fn round(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    // Adding zero turns a negative zero, which is what an empty sum of floats
    // comes to, into the plain one: JSON would carry `-0.0` and a page show "-0".
    (value * scale).round() / scale + 0.0
}

fn round_opt(value: Option<f64>, places: i32) -> Option<f64> {
    value.map(|v| round(v, places))
}

async fn status(State(ctx): State<Ctx>) -> Json<Value> {
    let app = &ctx.app;
    let (health, catalog, snapshot) = (app.health(), app.catalog(), app.snapshot());
    let now = now_ms();
    let scan_ms = app.cfg.scan_interval.as_millis() as i64;
    let state = if app.cfg.missing_key() {
        "needs_key"
    } else if health.unauthorized {
        "unauthorized"
    } else {
        match &snapshot {
            None => "loading",
            Some(s) if now - s.at > 3 * scan_ms + 30_000 => "stale",
            Some(_) => "ok",
        }
    };
    Json(json!({
        "state": state,
        "network": app.cfg.network(),
        "now": now,
        "scan_interval_secs": app.cfg.scan_interval.as_secs(),
        "min_counted_profit": MIN_COUNTED_PROFIT,
        "catalog": catalog.as_ref().map(|c| json!({
            "built_at": c.built_at,
            "complete": c.complete,
            "pairs": c.pairs.len(),
            "solos": c.solos.len(),
            "predict_open": c.predict_open,
            "linked": c.linked,
        })),
        "translations": app.cfg.translate_titles.then(|| {
            let translations = app.translations();
            json!({ "markets": translations.len(), "waiting": translations.waiting_count() })
        }),
        // Order books kept for quotes by size: how many are on hand, of how many wanted.
        "depth": app.cfg.depth_interval.map(|round| {
            let (books, wanted) = app.depths().progress();
            json!({ "books": books, "wanted": wanted, "interval_secs": round.as_secs() })
        }),
        "catalog_pages": health.catalog_pages,
        "prices": snapshot.as_ref().map(|s| json!({
            "at": s.at,
            "took_ms": s.took_ms,
            "depth_skipped": s.depth_skipped,
        })),
        "totals": snapshot.as_ref().map(|s| totals_json(&s.totals)),
        "errors": { "catalog": health.catalog_error, "prices": health.price_error },
        "version": env!("CARGO_PKG_VERSION"),
        "records": records_json(app),
        // Which build is answering: a site that deploys from a branch can lag behind it.
        "build": {
            "commit": app.cfg.commit,
            "repository": app.cfg.repository,
            "started_at": app.started_at,
        },
    }))
}

fn totals_json(totals: &crate::model::Totals) -> Value {
    json!({
        "pairs": totals.pairs,
        "two_sided": totals.two_sided,
        "arbs": totals.arbs,
        "profit": round(totals.profit, 2),
        "capital": round(totals.capital, 2),
        "best_apy": round_opt(totals.best_apy, 5),
    })
}

/// Query parameters of `GET /api/pairs`. Blank or unparsable values are ignored
/// rather than refused, so a half-typed filter never breaks the board.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PairsQuery {
    sort: Option<String>,
    /// `asc` or `desc`. Defaults to `desc`.
    order: Option<String>,
    limit: Option<String>,
    offset: Option<String>,
    /// Words that must all appear in the question.
    q: Option<String>,
    /// Comma-separated groups to keep.
    groups: Option<String>,
    /// Least net edge per share at the top of book, in USD.
    min_net: Option<String>,
    /// Least USD a taker can lock in.
    min_profit: Option<String>,
    min_apy: Option<String>,
    /// Least and most days left until Polymarket's end date.
    min_days: Option<String>,
    max_days: Option<String>,
    /// Least absolute gap between the two mid prices.
    min_gap: Option<String>,
    min_maker: Option<String>,
    /// Widest bid-ask spread allowed on either venue.
    max_width: Option<String>,
    min_predict_volume: Option<String>,
    min_poly_liquidity: Option<String>,
    /// Keep only pairs quoted on both sides on both venues.
    two_sided: Option<String>,
    /// Keep only pairs with a positive net edge.
    crossed: Option<String>,
    /// Keep markets whose resolution is under way (hidden by default).
    resolving: Option<String>,
    /// Which single-fixture markets to keep: `all` (the default), `pregame` for
    /// those not yet kicked off, or `none`.
    matches: Option<String>,
    /// Keep only markets with a Predict reward period running now.
    rewarded: Option<String>,
    /// Least Predict Points per hour of the running reward period.
    min_reward: Option<String>,
    /// Quote every market for this many shares at once, so that orders too
    /// small to fill that do not set its prices.
    min_shares: Option<String>,
    /// Also return one point per matching pair for the gap chart.
    points: Option<String>,
    /// `zh` when the reader wants Chinese titles: untranslated rows are then fetched first.
    lang: Option<String>,
}

/// Which single-fixture markets a request keeps.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fixtures {
    All,
    /// Only those that have not kicked off.
    Pregame,
    None,
}

impl Fixtures {
    fn parse(raw: &Option<String>) -> Fixtures {
        match raw.as_deref().map(str::trim) {
            Some("none") => Fixtures::None,
            Some("pregame") => Fixtures::Pregame,
            _ => Fixtures::All,
        }
    }

    fn keeps(self, pair: &Pair, now_secs: i64) -> bool {
        match self {
            Fixtures::All => true,
            Fixtures::Pregame => !pair.in_play(now_secs),
            Fixtures::None => !pair.is_match(),
        }
    }
}

/// What a reader typed or pasted into the search box. Every part has to hold for
/// a market: words are looked for in what is written about it, in any of its
/// texts and in any order; a link has to lead to it.
struct Search {
    words: Vec<String>,
    links: Vec<Link>,
    /// Whether a word holds anything beyond ASCII, Chinese in practice.
    beyond_ascii: bool,
}

/// What a market can be found by.
struct Subject<'a> {
    /// What is written about it: its question on each venue, its translated
    /// question, and the translated title of the event it belongs to.
    texts: [&'a str; 4],
    /// The slug of that event on Predict, which also ends the address of its page there.
    category_slug: &'a str,
    /// Its page on Polymarket. Empty for a market only Predict lists.
    poly_url: &'a str,
}

impl<'a> Subject<'a> {
    fn of_pair(pair: &'a Pair, translations: &'a Translations) -> Subject<'a> {
        Subject {
            texts: [
                pair.question.as_str(),
                pair.poly_question.as_str(),
                translations
                    .get(pair.id)
                    .map_or("", |translated| translated.question.as_str()),
                translations.category(&pair.category_slug).unwrap_or(""),
            ],
            category_slug: &pair.category_slug,
            poly_url: &pair.poly_url,
        }
    }

    fn of_solo(solo: &'a Solo, translations: &'a Translations) -> Subject<'a> {
        Subject {
            texts: [
                solo.question.as_str(),
                "",
                translations
                    .get(solo.id)
                    .map_or("", |translated| translated.question.as_str()),
                translations.category(&solo.category_slug).unwrap_or(""),
            ],
            category_slug: &solo.category_slug,
            poly_url: "",
        }
    }
}

/// A pasted link to a page on Predict or Polymarket, reduced to the last part of
/// its path. That is the slug of an event, or of one market of an event:
/// `predict.fun/zh-cn/market/{event}`, `polymarket.com/event/{event}` and
/// `polymarket.com/event/{event}/{market}` are the shapes seen. The venues name
/// their events alike, so the slug is tried against both whichever site it came from.
#[derive(Debug, PartialEq)]
struct Link {
    slug: String,
    /// How the address of one market's page on Polymarket ends.
    market_ending: String,
    /// What the address of any market of an event on Polymarket holds.
    event_part: String,
}

impl Link {
    /// Reads a lower-cased word as a link. `None` for anything that is not an
    /// address on one of the two venues, or has no path to speak of.
    fn parse(word: &str) -> Option<Link> {
        let address = ["https://", "http://"]
            .iter()
            .find_map(|scheme| word.strip_prefix(scheme))
            .unwrap_or(word);
        let path = address.split(['?', '#']).next().unwrap_or_default();
        let mut segments = path.split('/').filter(|segment| !segment.is_empty());
        let host = segments.next()?;
        let on = |site: &str| {
            host == site
                || host
                    .strip_suffix(site)
                    .is_some_and(|sub| sub.ends_with('.'))
        };
        if !on("predict.fun") && !on("polymarket.com") {
            return None;
        }
        // Whatever clung to the end when it was copied out of a sentence is not part of it.
        let is_slug_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        let slug = segments.next_back()?.trim_end_matches(|c| !is_slug_char(c));
        (!slug.is_empty()).then(|| Link {
            slug: slug.to_string(),
            market_ending: format!("/{slug}"),
            event_part: format!("/event/{slug}/"),
        })
    }

    fn leads_to(&self, market: &Subject) -> bool {
        market.category_slug.eq_ignore_ascii_case(&self.slug)
            || market.poly_url.ends_with(&self.market_ending)
            || market.poly_url.contains(&self.event_part)
    }
}

impl Search {
    fn parse(raw: &Option<String>) -> Search {
        let mut search = Search {
            words: Vec::new(),
            links: Vec::new(),
            beyond_ascii: false,
        };
        for word in raw.as_deref().unwrap_or_default().split_whitespace() {
            let word = fold(word);
            match Link::parse(&word) {
                Some(link) => search.links.push(link),
                None => {
                    search.beyond_ascii |= !word.is_ascii();
                    search.words.push(word);
                }
            }
        }
        search
    }

    /// Whether the search asks for anything.
    fn is_active(&self) -> bool {
        !self.words.is_empty() || !self.links.is_empty()
    }

    fn finds(&self, market: &Subject) -> bool {
        self.links.iter().all(|link| link.leads_to(market)) && self.finds_words(market)
    }

    /// Whether every word is found in what is written about the market, or in
    /// the slug of its event.
    fn finds_words(&self, market: &Subject) -> bool {
        if self.words.is_empty() {
            return true;
        }
        let spaced = market
            .texts
            .iter()
            .chain([&market.category_slug])
            .map(|text| fold(text))
            .collect::<Vec<_>>()
            .join("\n");
        if !self.beyond_ascii {
            return self.words.iter().all(|word| spaced.contains(word.as_str()));
        }
        // Chinese runs on without spaces, yet translations set numbers and Latin
        // words apart with them ("赢得 2028 年民主党…"), and a reader typing or
        // pasting the same thing may not. Words with Chinese in them are
        // therefore looked for with the spaces taken out of the text.
        let compact: String = spaced
            .chars()
            .filter(|c| *c == '\n' || !c.is_whitespace())
            .collect();
        self.words.iter().all(|word| {
            let text = if word.is_ascii() { &spaced } else { &compact };
            text.contains(word.as_str())
        })
    }
}

/// Lower-cases a text and evens out the full-width forms of ASCII characters
/// ("？", "：", "２０２８"), which Chinese text mixes freely with the plain ones.
fn fold(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(u32::from(c) - 0xfee0).unwrap_or(c),
            '\u{3000}' => ' ',
            _ => c,
        })
        .flat_map(char::to_lowercase)
        .collect()
}

fn wants_chinese(lang: &Option<String>) -> bool {
    lang.as_deref().is_some_and(|l| l.starts_with("zh"))
}

/// The page of a list a request asks for: `(offset, limit)`.
fn page_of(offset: &Option<String>, limit: &Option<String>) -> (usize, usize) {
    let limit = number(limit)
        .map_or(DEFAULT_ROWS, |n| n as usize)
        .clamp(1, MAX_ROWS);
    (number(offset).map_or(0, |n| n.max(0.0) as usize), limit)
}

/// Orders by an optional figure: rows without it go last whichever way the rest runs.
fn by_figure(a: Option<f64>, b: Option<f64>, descending: bool) -> Ordering {
    match (a, b) {
        (Some(x), Some(y)) => {
            let ordering = x.total_cmp(&y);
            if descending {
                ordering.reverse()
            } else {
                ordering
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Whether a figure reaches a lower bound. A missing figure fails any bound set
/// on it. Figures worked out in binary land a hair either side of the decimals
/// they stand for (3c can come out as 0.029999…), so the bound is met within a hair.
fn at_least(value: Option<f64>, min: Option<f64>) -> bool {
    min.is_none_or(|min| value.is_some_and(|v| v >= min - BOUND_SLACK))
}

/// The same for an upper bound.
fn at_most(value: Option<f64>, max: Option<f64>) -> bool {
    max.is_none_or(|max| value.is_some_and(|v| v <= max + BOUND_SLACK))
}

fn number(raw: &Option<String>) -> Option<f64> {
    raw.as_deref()?
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
}

fn flag(raw: &Option<String>, default: bool) -> bool {
    match raw.as_deref().map(str::trim) {
        Some("1" | "true" | "yes" | "on") => true,
        Some("0" | "false" | "no" | "off") => false,
        _ => default,
    }
}

/// The figures a pair is filtered and sorted by.
struct Row<'a> {
    pair: &'a Pair,
    /// Its prices as the row shows them: the scan's, or quotes for a size.
    state: &'a PairState,
    /// The top of both books as the scan read them, dust included.
    raw: &'a PairState,
    days: Option<f64>,
    gap: Option<f64>,
    /// The wider of the two venues' bid-ask spreads, when both are two-sided.
    width: Option<f64>,
    maker: Option<f64>,
    net: Option<f64>,
    roi: Option<f64>,
    apy: Option<f64>,
    /// The Predict reward period running now.
    reward: Option<RewardSpan>,
    /// The next one to start.
    reward_next: Option<RewardSpan>,
}

impl<'a> Row<'a> {
    fn new(pair: &'a Pair, state: &'a PairState, raw: &'a PairState, now_secs: i64) -> Row<'a> {
        let days = pair.days_left(now_secs);
        let roi = state.depth.and_then(|d| d.fill.roi());
        Row {
            pair,
            state,
            raw,
            days,
            gap: state.gap(),
            width: spread(&state.predict)
                .zip(spread(&state.poly))
                .map(|(a, b)| a.max(b)),
            maker: state.maker_edge(),
            net: state.edge.map(|e| e.net),
            roi,
            apy: roi.zip(days).map(|(roi, days)| arb::annualized(roi, days)),
            reward: pair.reward.active(now_secs),
            reward_next: pair.reward.upcoming(now_secs),
        }
    }

    fn profit(&self) -> Option<f64> {
        self.state.depth.map(|d| d.fill.profit)
    }

    fn sort_key(&self, key: &str) -> Option<f64> {
        match key {
            "profit" => self.profit(),
            "net" => self.net,
            "roi" => self.roi,
            "apy" => self.apy,
            "cost" => self.state.depth.map(|d| d.fill.cost),
            "gap" => self.gap.map(f64::abs),
            "maker" => self.maker,
            "days" => self.days,
            "predict_volume" => Some(self.pair.predict_volume24h),
            "predict_liquidity" => Some(self.pair.predict_liquidity),
            "poly_volume" => Some(self.pair.poly_volume24h),
            "poly_liquidity" => Some(self.pair.poly_liquidity),
            "reward" => self.reward.map(|span| span.rate),
            _ => None,
        }
    }

    fn json(&self, now_secs: i64, translated: Option<&Translated>) -> Value {
        let (pair, state) = (self.pair, self.state);
        json!({
            "id": pair.id,
            "title": pair.question,
            "title_zh": translated.map(|t| &t.question),
            // What the market is called on its Predict page among the event's others.
            "label": pair.label,
            "label_zh": translated.and_then(|t| t.label.as_ref()),
            "outcomes_zh": translated.and_then(|t| t.outcomes.as_ref()),
            "group": pair.group,
            "resolving": pair.resolving,
            "predict_resolving": pair.predict_resolving,
            "poly_resolving": pair.poly_resolving,
            "fee_known": pair.predict_fee_known,
            "yield_bearing": pair.yield_bearing,
            "match": pair.is_match(),
            "in_play": pair.in_play(now_secs),
            "by_index": !pair.aligned_by_name,
            "end": pair.end_ts,
            "days": round_opt(self.days, 2),
            "predict": venue_json(&state.predict, &self.raw.predict, &pair.predict_url, pair.predict_volume24h, pair.predict_liquidity),
            "poly": venue_json(&state.poly, &self.raw.poly, &pair.poly_url, pair.poly_volume24h, pair.poly_liquidity),
            "outcomes": { "predict": pair.predict_outcomes, "poly": pair.poly_outcomes },
            // Whether rewards count is Predict's call on the book as it stands, dust and all.
            "reward": reward_json(&pair.reward, self.reward, &self.raw.predict),
            "reward_next": self.reward_next.map(span_json),
            "gap": round_opt(self.gap, 5),
            "edge": state.edge.map(|e| json!({
                "dir": e.dir,
                "yes_price": round(e.yes_price, 4),
                "no_price": round(e.no_price, 4),
                "gross": round(e.gross, 5),
                "net": round(e.net, 5),
            })),
            "depth": state.depth.map(|d| depth_json(&d, self.days)),
            "hedge": {
                "bid_max": round_opt(state.hedge.bid_max, 5),
                "ask_min": round_opt(state.hedge.ask_min, 5),
                "buy_edge": round_opt(state.hedge.buy_edge, 5),
                "sell_edge": round_opt(state.hedge.sell_edge, 5),
            },
            "maker": round_opt(self.maker, 5),
        })
    }
}

/// The reward period running on a market and what earning from it takes; `null`
/// when none runs. `counting` tells whether the book is tight enough right now.
fn reward_json(reward: &Reward, running: Option<RewardSpan>, top: &Top) -> Value {
    let Some(span) = running else {
        return Value::Null;
    };
    json!({
        "rate": span.rate,
        "ends": Some(span.ends).filter(|ends| *ends != i64::MAX),
        "max_spread": reward.max_spread,
        "min_shares": reward.min_shares,
        "counting": reward.counts(top),
    })
}

/// A reward period that has yet to start.
fn span_json(span: RewardSpan) -> Value {
    json!({
        "rate": span.rate,
        "starts": span.starts,
        "ends": Some(span.ends).filter(|ends| *ends != i64::MAX),
    })
}

/// `ask - bid` of a two-sided book.
fn spread(top: &Top) -> Option<f64> {
    Some(top.ask? - top.bid?)
}

/// A venue's quote for a market. `raw` is the top of its book as read; where the
/// quote is for a size and that moved a price off the top, `top` says what was
/// passed over.
fn venue_json(top: &Top, raw: &Top, url: &str, volume24h: f64, liquidity: f64) -> Value {
    let passed_over = (top.bid != raw.bid || top.ask != raw.ask).then(|| {
        json!({
            "bid": raw.bid,
            "bid_size": round_opt(raw.bid_size, 2),
            "ask": raw.ask,
            "ask_size": round_opt(raw.ask_size, 2),
        })
    });
    json!({
        "bid": top.bid,
        "bid_size": round_opt(top.bid_size, 2),
        "ask": top.ask,
        "ask_size": round_opt(top.ask_size, 2),
        "mid": round_opt(top.mid(), 5),
        "top": passed_over,
        "url": url,
        "volume24h": round(volume24h, 0),
        "liquidity": round(liquidity, 0),
    })
}

/// The books kept between scans, read under one lock for the whole of a request:
/// a second read lock taken while the scanner waits to write would never come.
/// See [`Depths::book_now`].
struct Kept<'a> {
    depths: std::sync::RwLockReadGuard<'a, Depths>,
    now_ms: i64,
    stale_after: Duration,
}

impl<'a> Kept<'a> {
    /// `None` when the server keeps no books.
    fn of(app: &'a App) -> Option<Kept<'a>> {
        let round = app.cfg.depth_interval?;
        Some(Kept {
            depths: app.depths(),
            now_ms: now_ms(),
            stale_after: depth::stale_after(round),
        })
    }

    /// A market's book on one venue as best known now, and when the kept part was read.
    fn book(&self, venue: Venue, id: u64, fresh: &Top) -> (Book, Option<i64>) {
        self.depths
            .book_now(venue, id, fresh, self.now_ms, self.stale_after)
    }

    fn quote(&self, venue: Venue, id: u64, fresh: &Top, shares: f64) -> Top {
        self.depths
            .quote(venue, id, fresh, shares, self.now_ms, self.stale_after)
    }

    /// The average price of `shares` at once on one venue, by the book as best
    /// known now. See [`Book::average_at`].
    fn average(&self, venue: Venue, id: u64, fresh: &Top, shares: f64) -> Top {
        self.book(venue, id, fresh).0.average_at(shares)
    }
}

/// Quotes for a number of shares at once, worked out from the books kept between
/// scans. See [`Depths::quote`].
struct Sizing<'a> {
    shares: f64,
    kept: Kept<'a>,
}

impl<'a> Sizing<'a> {
    /// `None` unless a size was asked for and books are being kept.
    fn of(app: &'a App, raw: &Option<String>) -> Option<Sizing<'a>> {
        let shares = shares_asked(raw)?;
        Some(Sizing {
            shares,
            kept: Kept::of(app)?,
        })
    }

    fn top(&self, venue: Venue, id: u64, fresh: &Top) -> Top {
        self.kept.quote(venue, id, fresh, self.shares)
    }

    /// A pair priced for the size on both venues.
    fn pair(&self, pair: &Pair, scanned: &PairState) -> PairState {
        let predict = self.top(Venue::Predict, pair.id, &scanned.predict);
        let poly = self.top(Venue::Poly, pair.id, &scanned.poly);
        sized_state(pair, predict, poly, scanned.depth, self.shares)
    }
}

/// The size a request wants quotes for, when it wants any.
fn shares_asked(raw: &Option<String>) -> Option<f64> {
    number(raw).filter(|shares| *shares > 0.0)
}

/// A pair's state from quotes for `shares`. What its books lock in was walked in
/// full and stands when it comes to at least that many shares; a smaller
/// opportunity is one made of dust.
fn sized_state(
    pair: &Pair,
    predict: Top,
    poly: Top,
    walked: Option<Depth>,
    shares: f64,
) -> PairState {
    let mut state = PairState::from_tops(pair, predict, poly);
    state.depth = walked.filter(|depth| depth.fill.shares + 1e-9 >= shares);
    state
}

fn depth_json(depth: &Depth, days: Option<f64>) -> Value {
    let roi = depth.fill.roi();
    json!({
        "dir": depth.dir,
        "shares": round(depth.fill.shares, 2),
        "cost": round(depth.fill.cost, 2),
        "profit": round(depth.fill.profit, 2),
        "avg_yes": round(depth.fill.avg_yes, 5),
        "avg_no": round(depth.fill.avg_no, 5),
        "roi": round_opt(roi, 6),
        "apy": round_opt(roi.zip(days).map(|(roi, days)| arb::annualized(roi, days)), 5),
    })
}

async fn pairs(State(ctx): State<Ctx>, Query(query): Query<PairsQuery>) -> Json<Value> {
    let Some(snapshot) = ctx.app.snapshot() else {
        return Json(json!({ "at": null, "total": 0, "rows": [], "points": [], "summary": null }));
    };
    let now_secs = now_ms() / 1000;

    let search = Search::parse(&query.q);
    let groups = groups_of(&query.groups);
    let (min_net, min_profit, min_apy) = (
        number(&query.min_net),
        number(&query.min_profit),
        number(&query.min_apy),
    );
    let (min_days, max_days) = (number(&query.min_days), number(&query.max_days));
    let (min_gap, min_maker, max_width) = (
        number(&query.min_gap),
        number(&query.min_maker),
        number(&query.max_width),
    );
    let (min_volume, min_liquidity) = (
        number(&query.min_predict_volume),
        number(&query.min_poly_liquidity),
    );
    let (two_sided, crossed) = (flag(&query.two_sided, false), flag(&query.crossed, false));
    let show_resolving = flag(&query.resolving, false);
    let fixtures = Fixtures::parse(&query.matches);
    let (rewarded, min_reward) = (flag(&query.rewarded, false), number(&query.min_reward));

    let translations = ctx.app.translations();
    // Single fixtures that pass every other filter: what the fixture choice alone hides.
    let mut hidden_matches = 0;
    // What the search finds before any other filter has its say, so that a reader
    // can be told when those are what stands between them and a market.
    let (searching, mut found) = (search.is_active(), 0);
    // What a pair is, as opposed to what its prices are, decides first: only the
    // pairs left are priced for a size.
    let picked: Vec<(&Pair, &PairState)> = snapshot
        .catalog
        .pairs
        .iter()
        .zip(&snapshot.states)
        .filter(|(pair, _)| {
            let hit = !searching || search.finds(&Subject::of_pair(pair, &translations));
            found += usize::from(hit);
            hit
        })
        .filter(|(pair, _)| {
            (show_resolving || !pair.resolving)
                && groups.as_ref().is_none_or(|g| g.contains(&pair.group))
                && at_least(Some(pair.predict_volume24h), min_volume)
                && at_least(Some(pair.poly_liquidity), min_liquidity)
        })
        .collect();

    // Asked to quote for a size, the pairs left are priced again from the kept books.
    let sizing = Sizing::of(&ctx.app, &query.min_shares);
    let sized: Option<Vec<PairState>> = sizing.as_ref().map(|sizing| {
        picked
            .iter()
            .map(|(pair, state)| sizing.pair(pair, state))
            .collect()
    });
    let min_shares = sizing.map(|sizing| sizing.shares);

    let mut rows: Vec<Row> = picked
        .iter()
        .enumerate()
        .map(|(k, &(pair, raw))| {
            let state = sized.as_ref().map_or(raw, |sized| &sized[k]);
            Row::new(pair, state, raw, now_secs)
        })
        .filter(|row| {
            (!two_sided || row.state.two_sided())
                && (!crossed || row.net.is_some_and(|net| net > 0.0))
                && at_least(row.net, min_net)
                && at_least(row.profit(), min_profit)
                && at_least(row.apy, min_apy)
                && at_least(row.gap.map(f64::abs), min_gap)
                && at_least(row.maker, min_maker)
                && at_least(row.days, min_days)
                && at_most(row.days, max_days)
                && at_most(row.width, max_width)
                && (!rewarded || row.reward.is_some())
                && at_least(row.reward.map(|span| span.rate), min_reward)
        })
        .filter(|row| {
            let kept = fixtures.keeps(row.pair, now_secs);
            hidden_matches += usize::from(!kept);
            kept
        })
        .collect();

    let sort = query.sort.as_deref().unwrap_or("profit");
    let descending = query.order.as_deref() != Some("asc");
    rows.sort_by(|a, b| {
        by_figure(a.sort_key(sort), b.sort_key(sort), descending)
            // Then the larger net edge, so an unsortable tail is still in a useful order.
            .then_with(|| {
                b.net
                    .unwrap_or(f64::MIN)
                    .total_cmp(&a.net.unwrap_or(f64::MIN))
            })
            .then_with(|| a.pair.id.cmp(&b.pair.id))
    });

    let counted: Vec<&Row> = rows
        .iter()
        .filter(|r| r.profit().is_some_and(|p| p >= MIN_COUNTED_PROFIT))
        .collect();
    let summary = json!({
        "matching": rows.len(),
        "two_sided": rows.iter().filter(|r| r.state.two_sided()).count(),
        "crossed": rows.iter().filter(|r| r.net.is_some_and(|net| net > 0.0)).count(),
        "arbs": counted.len(),
        "profit": round(counted.iter().filter_map(|r| r.profit()).sum(), 2),
        "capital": round(counted.iter().filter_map(|r| r.state.depth.map(|d| d.fill.cost)).sum(), 2),
        "best_net": round_opt(rows.iter().filter_map(|r| r.net).max_by(f64::total_cmp), 5),
        "best_apy": round_opt(counted.iter().filter_map(|r| r.apy).max_by(f64::total_cmp), 5),
        "rewarded": rows.iter().filter(|r| r.reward.is_some()).count(),
        "reward_rate": round(rows.iter().filter_map(|r| r.reward).map(|span| span.rate).sum(), 0),
        "hidden_matches": hidden_matches,
        // For resting orders on Predict: how many leave room at today's best
        // prices, the most room, and how much trades where they would rest. A book
        // with one side empty prices a resting order against nothing anyone trades
        // (a lone 99.9¢ ask), so only books quoted both ways on both venues count.
        "makers": rows.iter().filter(|r| r.state.two_sided() && r.maker.is_some_and(|m| m > 0.0)).count(),
        "best_maker": round_opt(
            rows.iter()
                .filter(|r| r.state.two_sided())
                .filter_map(|r| r.maker)
                .max_by(f64::total_cmp),
            5
        ),
        "predict_volume": round(rows.iter().map(|r| r.pair.predict_volume24h).sum(), 0),
        // For the gap between mid prices: the widest either way, and which way they lean.
        "best_gap": round_opt(
            rows.iter()
                .filter_map(|r| r.gap)
                .max_by(|a, b| a.abs().total_cmp(&b.abs())),
            5
        ),
        "predict_above": rows.iter().filter(|r| r.gap.is_some_and(|g| g > 0.0)).count(),
        "predict_below": rows.iter().filter(|r| r.gap.is_some_and(|g| g < 0.0)).count(),
    });

    // One point per tightly quoted pair for the gap chart: [id, Polymarket mid, gap, net edge].
    let points: Vec<Value> = if flag(&query.points, false) {
        rows.iter()
            .filter_map(|row| {
                let (poly_mid, gap) = (row.state.poly.mid()?, row.gap?);
                if row.width? > CHART_MAX_WIDTH + 1e-9 {
                    return None;
                }
                Some(json!([
                    row.pair.id,
                    round(poly_mid, 4),
                    round(gap, 4),
                    round_opt(row.net, 4)
                ]))
            })
            .collect()
    } else {
        Vec::new()
    };

    let (offset, limit) = page_of(&query.offset, &query.limit);
    let shown = || rows.iter().skip(offset).take(limit);
    let page: Vec<Value> = shown()
        .map(|row| row.json(now_secs, translations.get(row.pair.id).map(Arc::as_ref)))
        .collect();
    let untranslated: Vec<&str> = shown()
        .filter(|row| translations.get(row.pair.id).is_none())
        .map(|row| row.pair.category_slug.as_str())
        .collect();
    // What the same search finds among the markets only Predict lists, so that
    // someone looking for one of those from here can be pointed to it.
    let elsewhere = match searching {
        true => snapshot
            .catalog
            .solos
            .iter()
            .filter(|solo| search.finds(&Subject::of_solo(solo, &translations)))
            .count(),
        false => 0,
    };
    drop(translations);
    let titles_pending = ctx.expect_titles(&query.lang, untranslated);

    Json(json!({
        "at": snapshot.at,
        "total": rows.len(),
        "offset": offset,
        "rows": page,
        "titles_pending": titles_pending,
        "found": searching.then_some(found),
        "elsewhere": elsewhere,
        "min_shares": min_shares,
        "points": points,
        "summary": summary,
    }))
}

/// The groups a comma-separated filter names; `None` when it names none.
fn groups_of(raw: &Option<String>) -> Option<Vec<Group>> {
    let list = raw.as_deref().filter(|g| !g.trim().is_empty())?;
    let wanted: Vec<&str> = list.split(',').map(str::trim).collect();
    Some(
        Group::ALL
            .into_iter()
            .filter(|g| wanted.contains(&g.key()))
            .collect(),
    )
}

/// Query parameters of `GET /api/solo`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SoloQuery {
    sort: Option<String>,
    order: Option<String>,
    limit: Option<String>,
    offset: Option<String>,
    q: Option<String>,
    groups: Option<String>,
    min_predict_volume: Option<String>,
    /// Widest bid-ask spread allowed.
    max_width: Option<String>,
    /// Keep only markets quoted on both sides.
    two_sided: Option<String>,
    /// Keep the rounds of up/down series (hidden by default: thousands, each alive for minutes).
    rounds: Option<String>,
    resolving: Option<String>,
    /// Keep only markets with a reward period running now.
    rewarded: Option<String>,
    /// Least Predict Points per hour of the running reward period.
    min_reward: Option<String>,
    /// Quote every market for this many shares at once.
    min_shares: Option<String>,
    lang: Option<String>,
}

/// A Predict-only market as a row. `top` is its quote as shown, `raw` the top of
/// its book as the scan read it.
fn solo_json(
    solo: &Solo,
    top: &Top,
    raw: &Top,
    now_secs: i64,
    translated: Option<&Translated>,
) -> Value {
    json!({
        "id": solo.id,
        "title": solo.question,
        "title_zh": translated.map(|t| &t.question),
        "outcomes": solo.outcomes,
        "outcomes_zh": translated.and_then(|t| t.outcomes.as_ref()),
        "group": solo.group,
        "variant": solo.variant,
        "round": solo.round,
        "resolving": solo.resolving,
        "predict": venue_json(top, raw, &solo.url, solo.volume24h, solo.liquidity),
        "width": round_opt(spread(top), 5),
        "reward": reward_json(&solo.reward, solo.reward.active(now_secs), raw),
        "reward_next": solo.reward.upcoming(now_secs).map(span_json),
    })
}

/// A Predict-only market on its way to the list.
struct SoloRow<'a> {
    solo: &'a Solo,
    /// Its quote as the row shows it: the scan's, or one for a size.
    top: &'a Top,
    /// The top of its book as the scan read it.
    raw: &'a Top,
    /// The reward period running now.
    reward: Option<RewardSpan>,
}

/// Markets that only Predict lists, with their top of book.
async fn solos(State(ctx): State<Ctx>, Query(query): Query<SoloQuery>) -> Json<Value> {
    let Some(snapshot) = ctx.app.snapshot() else {
        return Json(json!({ "at": null, "total": 0, "rows": [], "summary": null }));
    };
    let search = Search::parse(&query.q);
    let groups = groups_of(&query.groups);
    let (min_volume, max_width) = (number(&query.min_predict_volume), number(&query.max_width));
    let two_sided = flag(&query.two_sided, false);
    let (show_rounds, show_resolving) = (flag(&query.rounds, false), flag(&query.resolving, false));
    let (rewarded, min_reward) = (flag(&query.rewarded, false), number(&query.min_reward));
    let now_secs = now_ms() / 1000;

    // Asked to quote for a size, every market is priced again from the kept books.
    let sizing = Sizing::of(&ctx.app, &query.min_shares);
    let sized: Option<Vec<Top>> = sizing.as_ref().map(|sizing| {
        let solos = snapshot.catalog.solos.iter().zip(&snapshot.solo_tops);
        solos
            .map(|(solo, top)| sizing.top(Venue::Predict, solo.id, top))
            .collect()
    });
    let min_shares = sizing.map(|sizing| sizing.shares);
    let tops: &[Top] = sized.as_deref().unwrap_or(&snapshot.solo_tops);

    let translations = ctx.app.translations();
    // Rounds of up/down series that pass every other filter: what leaving them out hides.
    let mut hidden_rounds = 0;
    // What the search finds before any other filter has its say.
    let (searching, mut found) = (search.is_active(), 0);
    let mut rows: Vec<SoloRow> = snapshot
        .catalog
        .solos
        .iter()
        .zip(tops.iter().zip(&snapshot.solo_tops))
        .filter(|(solo, _)| {
            let hit = !searching || search.finds(&Subject::of_solo(solo, &translations));
            found += usize::from(hit);
            hit
        })
        .filter(|(solo, (top, _))| {
            (show_resolving || !solo.resolving)
                && (!two_sided || top.two_sided())
                && groups.as_ref().is_none_or(|g| g.contains(&solo.group))
                && at_least(Some(solo.volume24h), min_volume)
                && at_most(spread(top), max_width)
        })
        .map(|(solo, (top, raw))| SoloRow {
            solo,
            top,
            raw,
            reward: solo.reward.active(now_secs),
        })
        .filter(|row| {
            (!rewarded || row.reward.is_some())
                && at_least(row.reward.map(|span| span.rate), min_reward)
        })
        .filter(|row| {
            let kept = show_rounds || !row.solo.round;
            hidden_rounds += usize::from(!kept);
            kept
        })
        .collect();

    let sort = query.sort.as_deref().unwrap_or("predict_volume");
    let descending = query.order.as_deref() != Some("asc");
    let figure = |row: &SoloRow| match sort {
        "predict_liquidity" => Some(row.solo.liquidity),
        "reward" => row.reward.map(|span| span.rate),
        "width" => spread(row.top),
        "mid" => row.top.mid(),
        _ => Some(row.solo.volume24h),
    };
    rows.sort_by(|a, b| {
        by_figure(figure(a), figure(b), descending)
            .then_with(|| b.solo.volume24h.total_cmp(&a.solo.volume24h))
            .then_with(|| a.solo.id.cmp(&b.solo.id))
    });

    let summary = json!({
        "matching": rows.len(),
        "two_sided": rows.iter().filter(|row| row.top.two_sided()).count(),
        "rewarded": rows.iter().filter(|row| row.reward.is_some()).count(),
        "reward_rate": round(rows.iter().filter_map(|row| row.reward).map(|span| span.rate).sum(), 0),
        "volume24h": round(rows.iter().map(|row| row.solo.volume24h).sum(), 0),
        "liquidity": round(rows.iter().map(|row| row.solo.liquidity).sum(), 0),
        "hidden_rounds": hidden_rounds,
    });
    let (offset, limit) = page_of(&query.offset, &query.limit);
    let shown = || rows.iter().skip(offset).take(limit);
    let page: Vec<Value> = shown()
        .map(|row| {
            let translated = translations.get(row.solo.id).map(Arc::as_ref);
            solo_json(row.solo, row.top, row.raw, now_secs, translated)
        })
        .collect();
    let untranslated: Vec<&str> = shown()
        .filter(|row| translations.get(row.solo.id).is_none())
        .map(|row| row.solo.category_slug.as_str())
        .collect();
    // What the same search finds among the pairs.
    let elsewhere = match searching {
        true => snapshot
            .catalog
            .pairs
            .iter()
            .filter(|pair| search.finds(&Subject::of_pair(pair, &translations)))
            .count(),
        false => 0,
    };
    drop(translations);
    let titles_pending = ctx.expect_titles(&query.lang, untranslated);

    Json(json!({
        "at": snapshot.at,
        "total": rows.len(),
        "offset": offset,
        "rows": page,
        "titles_pending": titles_pending,
        "found": searching.then_some(found),
        "elsewhere": elsewhere,
        "min_shares": min_shares,
        "summary": summary,
    }))
}

/// Query parameters of `GET /api/buys`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct BuysQuery {
    sort: Option<String>,
    order: Option<String>,
    limit: Option<String>,
    offset: Option<String>,
    q: Option<String>,
    groups: Option<String>,
    /// USD to spend on one outcome: [`DEFAULT_BUDGET`] unless given, and `0` for
    /// the best offer alone, whatever it holds.
    budget: Option<String>,
    /// Polymarket's price for the same outcome to measure against: `ask` (the
    /// default), `mid` or `bid`.
    anchor: Option<String>,
    /// `first` or `second` for one of the two outcomes only (Yes or No, mostly).
    outcome: Option<String>,
    /// Least discount per share, in USD. Without it, anything above zero.
    min_discount: Option<String>,
    /// Least discount as a yearly return, counted to the end date.
    min_apy: Option<String>,
    /// Least USD that can be spent with every share at least `min_discount` under the reference.
    min_room: Option<String>,
    /// Range of the all-in average price paid per share, in USD.
    min_price: Option<String>,
    max_price: Option<String>,
    /// Widest bid-ask spread allowed on Polymarket: past it, its prices say little
    /// about what the outcome is worth.
    max_poly_width: Option<String>,
    /// Widest bid-ask spread allowed on Predict.
    max_predict_width: Option<String>,
    min_poly_volume: Option<String>,
    min_predict_volume: Option<String>,
    min_days: Option<String>,
    max_days: Option<String>,
    matches: Option<String>,
    resolving: Option<String>,
    /// Keep pairs whose outcomes line up by their order alone (hidden by default):
    /// which outcome is which there is the guess of a machine.
    by_index: Option<String>,
    /// Measure against Polymarket's average price for this many shares at once,
    /// so that dust at the top of its book sets no reference.
    min_shares: Option<String>,
    lang: Option<String>,
}

/// USD a buy is priced for when a request names no budget.
const DEFAULT_BUDGET: f64 = 100.0;

/// The budget a request asks a buy to be priced for: [`DEFAULT_BUDGET`] unless
/// it names one, and none (the best offer alone) for zero.
fn budget_of(raw: &Option<String>) -> Option<f64> {
    match number(raw) {
        None => Some(DEFAULT_BUDGET),
        Some(budget) => Some(budget).filter(|budget| *budget > 0.0),
    }
}

/// One outcome of a pair as a buy on Predict, measured against Polymarket.
struct BuyRow<'a> {
    pair: &'a Pair,
    /// Both venues' top of book as the scan read them, in the first outcome.
    raw: &'a PairState,
    quote: buy::Quote,
    days: Option<f64>,
    /// When the kept book behind Predict's best offer was read, where there is one.
    depth_at: Option<i64>,
}

impl BuyRow<'_> {
    fn apy(&self) -> Option<f64> {
        self.days
            .map(|days| arb::annualized(self.quote.roi(), days))
    }

    fn sort_key(&self, key: &str) -> Option<f64> {
        let quote = &self.quote;
        match key {
            "roi" => Some(quote.roi()),
            "apy" => self.apy(),
            "value" => Some(quote.value()),
            "room" => Some(quote.room.cost),
            "avg" => Some(quote.avg()),
            "days" => self.days,
            "poly_width" => spread(&quote.poly),
            "poly_volume" => Some(self.pair.poly_volume24h),
            "predict_volume" => Some(self.pair.predict_volume24h),
            _ => Some(quote.discount),
        }
    }

    fn json(&self, now_secs: i64, translated: Option<&Translated>) -> Value {
        let (pair, quote) = (self.pair, &self.quote);
        let outcome = quote.outcome;
        let predict = outcome.top(&self.raw.predict);
        json!({
            "id": pair.id,
            "title": pair.question,
            "title_zh": translated.map(|t| &t.question),
            "label": pair.label,
            "label_zh": translated.and_then(|t| t.label.as_ref()),
            "outcomes": { "predict": pair.predict_outcomes, "poly": pair.poly_outcomes },
            "outcomes_zh": translated.and_then(|t| t.outcomes.as_ref()),
            "group": pair.group,
            "resolving": pair.resolving,
            "predict_resolving": pair.predict_resolving,
            "poly_resolving": pair.poly_resolving,
            "match": pair.is_match(),
            "in_play": pair.in_play(now_secs),
            "by_index": !pair.aligned_by_name,
            "fee_bps": pair.predict_fee_bps,
            "fee_known": pair.predict_fee_known,
            "yield_bearing": pair.yield_bearing,
            "end": pair.end_ts,
            "days": round_opt(self.days, 2),
            // Which outcome to buy: its place among the names in `outcomes`.
            "outcome": outcome,
            // The outcome's own prices on each venue.
            "predict": venue_json(&predict, &predict, &pair.predict_url, pair.predict_volume24h, pair.predict_liquidity),
            "poly": venue_json(&quote.poly, &outcome.top(&self.raw.poly), &pair.poly_url, pair.poly_volume24h, pair.poly_liquidity),
            "poly_width": round_opt(spread(&quote.poly), 5),
            "quote": quote_json(quote, self.days),
            "depth_at": self.depth_at,
        })
    }
}

/// A book made of a top of book alone.
fn top_book(top: &Top) -> Book {
    let level = |price: Option<f64>, size: Option<f64>| {
        Some(Level {
            price: price?,
            size: size?,
        })
    };
    Book {
        bids: level(top.bid, top.bid_size).into_iter().collect(),
        asks: level(top.ask, top.ask_size).into_iter().collect(),
    }
}

/// Outcomes that cost less on Predict, fee included, than Polymarket's price for
/// the same outcome: bought outright, nothing hedged.
async fn buys(State(ctx): State<Ctx>, Query(query): Query<BuysQuery>) -> Json<Value> {
    let Some(snapshot) = ctx.app.snapshot() else {
        return Json(json!({ "at": null, "total": 0, "rows": [], "summary": null }));
    };
    let now = now_ms();
    let now_secs = now / 1000;

    let search = Search::parse(&query.q);
    let groups = groups_of(&query.groups);
    let anchor = buy::Anchor::parse(query.anchor.as_deref());
    let budget = budget_of(&query.budget);
    let outcomes: &[Outcome] = match query.outcome.as_deref().map(str::trim) {
        Some("first") => &[Outcome::First],
        Some("second") => &[Outcome::Second],
        _ => &Outcome::BOTH,
    };
    let min_discount = number(&query.min_discount);
    let enough = |discount: f64| match min_discount {
        Some(min) => discount >= min - BOUND_SLACK,
        None => discount > BOUND_SLACK,
    };
    let (min_apy, min_room) = (number(&query.min_apy), number(&query.min_room));
    let (min_price, max_price) = (number(&query.min_price), number(&query.max_price));
    let (max_poly_width, max_predict_width) = (
        number(&query.max_poly_width),
        number(&query.max_predict_width),
    );
    let (min_poly_volume, min_predict_volume) = (
        number(&query.min_poly_volume),
        number(&query.min_predict_volume),
    );
    let (min_days, max_days) = (number(&query.min_days), number(&query.max_days));
    let fixtures = Fixtures::parse(&query.matches);
    let (show_resolving, show_by_index) =
        (flag(&query.resolving, false), flag(&query.by_index, false));

    // Predict's books behind the scan's top, and Polymarket's prices for a size.
    let kept = Kept::of(&ctx.app);
    let shares = shares_asked(&query.min_shares).filter(|_| kept.is_some());

    let translations = ctx.app.translations();
    let (searching, mut found) = (search.is_active(), 0);
    // What passes every other filter but is left out by default.
    let (mut hidden_matches, mut hidden_by_index) = (0, 0);
    // Of the outcomes the least discount alone keeps off the list, the one that
    // comes closest for the budget: what to point to when nothing is listed.
    let mut nearest: buy::Nearest<BuyRow> = buy::Nearest::default();
    let poly_of = |pair: &Pair, raw: &PairState| match (&kept, shares) {
        (Some(kept), Some(shares)) => kept.average(Venue::Poly, pair.id, &raw.poly, shares),
        _ => raw.poly,
    };
    let mut rows: Vec<BuyRow> = Vec::new();
    for (pair, raw) in snapshot.catalog.pairs.iter().zip(&snapshot.states) {
        if searching {
            if !search.finds(&Subject::of_pair(pair, &translations)) {
                continue;
            }
            found += 1;
        }
        let days = pair.days_left(now_secs);
        let wanted = (show_resolving || !pair.resolving)
            && groups.as_ref().is_none_or(|g| g.contains(&pair.group))
            && at_least(Some(pair.poly_volume24h), min_poly_volume)
            && at_least(Some(pair.predict_volume24h), min_predict_volume)
            && at_least(days, min_days)
            && at_most(days, max_days)
            && at_most(spread(&raw.predict), max_predict_width);
        if !wanted {
            continue;
        }
        let poly = poly_of(pair, raw);
        if !at_most(spread(&poly), max_poly_width) {
            continue;
        }
        // Shown, if it qualifies, rather than counted among what is left out by default.
        let visible = fixtures.keeps(pair, now_secs) && (show_by_index || pair.aligned_by_name);
        let fee = pair.predict_fee();
        let mut book: Option<(Book, Option<i64>)> = None;
        for &outcome in outcomes {
            // The best offer is the best case: a budget that reaches past it only
            // pays more a share, so a market that fails here fails for any budget.
            let (Some(ask), Some(reference)) = (
                outcome.top(&raw.predict).ask,
                anchor.price(&outcome.top(&poly)),
            ) else {
                continue;
            };
            let at_best = reference - fee.unit_cost(ask);
            // The closest call is only wanted while nothing is listed.
            let may_be_nearest = visible && rows.is_empty() && nearest.may_beat(at_best);
            if !enough(at_best) && !may_be_nearest {
                continue;
            }
            let (predict, depth_at) = book.get_or_insert_with(|| match &kept {
                Some(kept) => kept.book(Venue::Predict, pair.id, &raw.predict),
                None => (top_book(&raw.predict), None),
            });
            let discount_floor = min_discount.unwrap_or(0.0);
            let Some(quote) =
                buy::quote(outcome, predict, fee, &poly, anchor, budget, discount_floor)
            else {
                continue;
            };
            let row = BuyRow {
                pair,
                raw,
                quote,
                days,
                depth_at: *depth_at,
            };
            if !enough(quote.discount) {
                if may_be_nearest {
                    nearest.offer(row, quote.discount);
                }
                continue;
            }
            let avg = Some(quote.avg());
            let kept_in = at_least(row.apy(), min_apy)
                && at_least(Some(quote.room.cost), min_room)
                && at_least(avg, min_price)
                && at_most(avg, max_price);
            if !kept_in {
                continue;
            }
            if !fixtures.keeps(pair, now_secs) {
                hidden_matches += 1;
            } else if !(show_by_index || pair.aligned_by_name) {
                hidden_by_index += 1;
            } else {
                rows.push(row);
            }
        }
    }

    let sort = query.sort.as_deref().unwrap_or("discount");
    let descending = query.order.as_deref() != Some("asc");
    rows.sort_by(|a, b| {
        by_figure(a.sort_key(sort), b.sort_key(sort), descending)
            .then_with(|| b.quote.discount.total_cmp(&a.quote.discount))
            .then_with(|| a.pair.id.cmp(&b.pair.id))
            .then_with(|| a.quote.outcome.index().cmp(&b.quote.outcome.index()))
    });

    let markets: std::collections::HashSet<u64> = rows.iter().map(|row| row.pair.id).collect();
    let best = |figure: fn(&BuyRow) -> Option<f64>| {
        round_opt(rows.iter().filter_map(figure).max_by(f64::total_cmp), 5)
    };
    let summary = json!({
        "matching": rows.len(),
        "markets": markets.len(),
        "best_discount": best(|row| Some(row.quote.discount)),
        "best_roi": best(|row| Some(row.quote.roi())),
        "best_apy": best(|row| row.apy()),
        "cost": round(rows.iter().map(|row| row.quote.bought.cost).sum(), 2),
        "value": round(rows.iter().map(|row| row.quote.value()).sum(), 2),
        "room": round(rows.iter().map(|row| row.quote.room.cost).sum(), 2),
        "short": rows.iter().filter(|row| !row.quote.filled).count(),
        "unknown_fee": rows.iter().filter(|row| !row.pair.predict_fee_known).count(),
        "hidden_matches": hidden_matches,
        "hidden_by_index": hidden_by_index,
    });

    let (offset, limit) = page_of(&query.offset, &query.limit);
    let shown = || rows.iter().skip(offset).take(limit);
    let page: Vec<Value> = shown()
        .map(|row| row.json(now_secs, translations.get(row.pair.id).map(Arc::as_ref)))
        .collect();
    let untranslated: Vec<&str> = shown()
        .filter(|row| translations.get(row.pair.id).is_none())
        .map(|row| row.pair.category_slug.as_str())
        .collect();
    let elsewhere = match searching {
        true => snapshot
            .catalog
            .solos
            .iter()
            .filter(|solo| search.finds(&Subject::of_solo(solo, &translations)))
            .count(),
        false => 0,
    };
    // Nothing listed: the closest call, priced for the budget like a row.
    let nearest = nearest
        .into_inner()
        .filter(|_| rows.is_empty())
        .map(|row| row.json(now_secs, translations.get(row.pair.id).map(Arc::as_ref)));
    drop(translations);
    drop(kept);
    let titles_pending = ctx.expect_titles(&query.lang, untranslated);

    Json(json!({
        "at": snapshot.at,
        "now": now,
        "total": rows.len(),
        "offset": offset,
        "rows": page,
        "titles_pending": titles_pending,
        // Markets the search finds, and how many of them are listed: a market
        // can be listed twice, once for each outcome.
        "found": searching.then_some(found),
        "listed": markets.len(),
        "elsewhere": elsewhere,
        "budget": budget,
        "anchor": anchor,
        "min_discount": min_discount,
        "min_shares": shares,
        "nearest": nearest,
        "summary": summary,
    }))
}

fn levels_json(levels: &[Level]) -> Vec<Value> {
    levels
        .iter()
        .take(BOOK_LEVELS)
        .map(|l| json!([l.price, round(l.size, 2)]))
        .collect()
}

/// A leg as a taker meets it, level by level: `[price, all-in cost of one share
/// kept, shares kept]`. Fees taken in shares shrink the last figure.
fn leg_json(asks: &[Level], fee: Fee) -> Vec<Value> {
    ladder_json(&asks[..asks.len().min(BOOK_LEVELS)], fee)
}

/// [`leg_json`] for every level: a budget is walked down the whole book.
fn ladder_json(asks: &[Level], fee: Fee) -> Vec<Value> {
    asks.iter()
        .map(|l| {
            json!([
                l.price,
                round(fee.unit_cost(l.price), 6),
                round(l.size * fee.net_per_gross(l.price), 2)
            ])
        })
        .collect()
}

fn book_json(book: &Book) -> Value {
    json!({ "bids": levels_json(&book.bids), "asks": levels_json(&book.asks) })
}

/// A pair's live books, read afresh unless they were a moment ago.
async fn live_pair_books(ctx: &Ctx, pair: &Pair) -> Result<Arc<PairBooks>, ApiFailure> {
    if let Some(books) = ctx.pair_books.get(pair.id, DETAIL_TTL) {
        return Ok(books);
    }
    let books = {
        let _permit = ctx.lookup_permit().await?;
        tokio::try_join!(
            ctx.app.predict.orderbook(pair.id),
            ctx.app.poly.book(&pair.poly_token)
        )
    };
    let (predict, poly) = books.map_err(upstream_failed)?;
    let books = Arc::new(PairBooks {
        predict,
        poly,
        at: now_ms(),
    });
    Ok(ctx.pair_books.put(pair.id, DETAIL_TTL, books))
}

/// Live order books of one pair, with both directions priced against them, and
/// each outcome priced for buying outright on Predict.
async fn pair_detail(
    State(ctx): State<Ctx>,
    Path(id): Path<u64>,
    Query(query): Query<DetailQuery>,
) -> Result<Json<Value>, ApiFailure> {
    let catalog = ctx.app.catalog().ok_or_else(loading)?;
    let pair = catalog.pairs.iter().find(|p| p.id == id).ok_or_else(|| {
        ApiFailure(
            StatusCode::NOT_FOUND,
            format!("no matched market with id {id}"),
        )
    })?;
    let books = live_pair_books(&ctx, pair).await?;
    let (predict, poly) = (&books.predict, &books.poly);
    let shares = query.shares(&ctx.app);

    let now = now_ms();
    let raw = PairState::from_books(pair, predict, poly);
    // Asked to quote for a size, the live books answer exactly.
    let sized = shares.map(|shares| {
        let (predict, poly) = (predict.top_at(shares), poly.top_at(shares));
        sized_state(pair, predict, poly, raw.depth, shares)
    });
    let state = sized.as_ref().unwrap_or(&raw);
    let row = Row::new(pair, state, &raw, now / 1000);
    let translated = ctx.translated(id, &pair.category_slug);
    let directions: Vec<Value> = [Direction::PredictYes, Direction::PolyYes]
        .into_iter()
        .map(|dir| {
            let edge = arb::top_edge(
                dir,
                &state.predict,
                &state.poly,
                pair.predict_fee(),
                pair.poly_fee(),
            );
            let legs = Legs::new(dir, predict, poly, pair.predict_fee(), pair.poly_fee());
            json!({
                "dir": dir,
                "yes_price": edge.map(|e| e.yes_price),
                "no_price": edge.map(|e| e.no_price),
                "yes_fee": round_opt(edge.map(|e| legs.yes_fee.per_share(e.yes_price)), 5),
                "no_fee": round_opt(edge.map(|e| legs.no_fee.per_share(e.no_price)), 5),
                "gross": round_opt(edge.map(|e| e.gross), 5),
                "net": round_opt(edge.map(|e| e.net), 5),
                "fill": depth_json(&Depth { dir, fill: legs.walk() }, row.days),
                "yes_leg": leg_json(&legs.yes, legs.yes_fee),
                "no_leg": leg_json(&legs.no, legs.no_fee),
            })
        })
        .collect();
    let history: Vec<Value> = ctx
        .app
        .pair_history(id)
        .iter()
        .map(|p| {
            json!([
                p.at,
                round(f64::from(p.net), 5),
                round(f64::from(p.profit), 2),
                round(f64::from(p.cost), 2)
            ])
        })
        .collect();

    Ok(Json(json!({
        // When the books were read: the page says how old the prices it shows are.
        "at": books.at,
        "now": now,
        "min_shares": shares,
        "pair": row.json(now / 1000, translated.as_deref()),
        "info": {
            "predict_outcomes": pair.predict_outcomes,
            "poly_outcomes": pair.poly_outcomes,
            "poly_question": pair.poly_question,
            "poly_condition_id": pair.poly_condition_id,
            "aligned_by_name": pair.aligned_by_name,
            "predict_fee_bps": pair.predict_fee_bps,
            "predict_fee_known": pair.predict_fee_known,
            "predict_precision": pair.predict_precision,
            "poly_fee_rate": pair.poly_fee_rate,
            "poly_fee_exponent": pair.poly_fee_exponent,
            "poly_fee_type": pair.poly_fee_type,
            "neg_risk": pair.neg_risk,
            "yield_bearing": pair.yield_bearing,
            "variant": pair.variant,
            "game_start": pair.game_start_ts,
        },
        "books": { "predict": book_json(predict), "poly": book_json(poly) },
        "directions": directions,
        "buy": buy_detail(pair, predict, poly, shares, &query, row.days),
        "history": history,
    })))
}

/// Polymarket's best bid and ask of an outcome, as prices only.
fn prices_json(top: &Top) -> Value {
    json!({
        "bid": top.bid,
        "ask": top.ask,
        "mid": round_opt(top.mid(), 5),
        "width": round_opt(spread(top), 5),
    })
}

/// One outcome bought outright on Predict, against Polymarket.
fn quote_json(quote: &buy::Quote, days: Option<f64>) -> Value {
    json!({
        "best": quote.best.price,
        "best_size": round(quote.best.size, 2),
        "best_unit": round(quote.best_unit, 6),
        "avg": round(quote.avg(), 6),
        "worst": (quote.bought.levels > 0).then_some(quote.bought.worst),
        "shares": round(quote.bought.shares, 2),
        "cost": round(quote.bought.cost, 2),
        "levels": quote.bought.levels,
        "filled": quote.filled,
        "reference": round(quote.reference, 5),
        "discount": round(quote.discount, 5),
        "roi": round(quote.roi(), 6),
        "apy": round_opt(days.map(|days| arb::annualized(quote.roi(), days)), 5),
        "value": round(quote.value(), 2),
        "room": { "shares": round(quote.room.shares, 2), "cost": round(quote.room.cost, 2) },
    })
}

/// Both outcomes of a pair priced for buying outright on Predict from its live
/// books: for the budget asked, and level by level, so the page can price any
/// other budget without asking again.
fn buy_detail(
    pair: &Pair,
    predict: &Book,
    poly: &Book,
    shares: Option<f64>,
    query: &DetailQuery,
    days: Option<f64>,
) -> Value {
    let anchor = buy::Anchor::parse(query.anchor.as_deref());
    let budget = budget_of(&query.budget);
    let min_discount = number(&query.min_discount).unwrap_or(0.0);
    // Polymarket's price to measure against: its top, or its average over the
    // size the list quotes for, as in the list.
    let poly_top = shares.map_or_else(|| poly.top(), |shares| poly.average_at(shares));
    let fee = pair.predict_fee();
    let outcomes: Vec<Value> = Outcome::BOTH
        .into_iter()
        .map(|outcome| {
            let quote = buy::quote(
                outcome,
                predict,
                fee,
                &poly_top,
                anchor,
                budget,
                min_discount,
            );
            json!({
                "outcome": outcome,
                "ladder": ladder_json(&outcome.asks(predict), fee),
                "poly": prices_json(&outcome.top(&poly_top)),
                "quote": quote.map(|quote| quote_json(&quote, days)),
            })
        })
        .collect();
    json!({
        "anchor": anchor,
        "budget": budget,
        "min_discount": min_discount,
        "fee_known": pair.predict_fee_known,
        "outcomes": outcomes,
    })
}

/// Query parameters of the two detail endpoints.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DetailQuery {
    /// Quote the market for this many shares at once, as the list was asked to.
    min_shares: Option<String>,
    /// For buying outright: the USD to spend, Polymarket's price to measure
    /// against, and the least discount, as in `GET /api/buys` and with the
    /// same defaults.
    budget: Option<String>,
    anchor: Option<String>,
    min_discount: Option<String>,
}

impl DetailQuery {
    /// The size to quote for. As in the lists, none unless books are being kept.
    fn shares(&self, app: &App) -> Option<f64> {
        shares_asked(&self.min_shares).filter(|_| app.cfg.depth_interval.is_some())
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SeriesQuery {
    range: Option<String>,
}

/// A window of price history, `1d`, `1w` or `1m` back from now.
struct Window {
    name: &'static str,
    seconds: i64,
    /// Predict's bucket size.
    resolution: &'static str,
    /// Polymarket's minutes per point.
    fidelity: u32,
}

impl Window {
    fn parse(raw: Option<&str>) -> Window {
        match raw {
            Some("1w") => Window {
                name: "1w",
                seconds: 7 * 86_400,
                resolution: "1h",
                fidelity: 60,
            },
            Some("1m") => Window {
                name: "1m",
                seconds: 30 * 86_400,
                resolution: "1h",
                fidelity: 60,
            },
            _ => Window {
                name: "1d",
                seconds: 86_400,
                resolution: "5m",
                fidelity: 5,
            },
        }
    }
}

fn series_json(series: &[(i64, f64)]) -> Vec<Value> {
    series
        .iter()
        .map(|(t, p)| json!([t, round(*p, 4)]))
        .collect()
}

fn loading() -> ApiFailure {
    ApiFailure(
        StatusCode::SERVICE_UNAVAILABLE,
        "still loading markets".into(),
    )
}

fn upstream_failed(error: crate::http::ApiError) -> ApiFailure {
    ApiFailure(StatusCode::BAD_GATEWAY, error.to_string())
}

/// Both venues' own price history of one pair. One venue failing to answer
/// does not cost the other's: its series comes back empty, with the reason.
async fn pair_series(
    State(ctx): State<Ctx>,
    Path(id): Path<u64>,
    Query(query): Query<SeriesQuery>,
) -> Result<Response, ApiFailure> {
    let window = Window::parse(query.range.as_deref());
    let catalog = ctx.app.catalog().ok_or_else(loading)?;
    let pair = catalog.pairs.iter().find(|p| p.id == id).ok_or_else(|| {
        ApiFailure(
            StatusCode::NOT_FOUND,
            format!("no matched market with id {id}"),
        )
    })?;
    let key = (Kind::Pair, id, window.name);
    if let Some(cached) = ctx.series.get(key, SERIES_TTL) {
        return Ok(json_body(cached));
    }

    let from = now_ms() / 1000 - window.seconds;
    let (predict, poly) = {
        let _permit = ctx.lookup_permit().await?;
        tokio::join!(
            ctx.app
                .predict
                .chance_history(pair.id, from, window.resolution),
            ctx.app
                .poly
                .price_history(&pair.poly_token, from, window.fidelity)
        )
    };
    if let (Err(error), Err(_)) = (&predict, &poly) {
        return Err(ApiFailure(StatusCode::BAD_GATEWAY, error.to_string()));
    }
    let failed = predict.is_err() || poly.is_err();
    let reason = |side: &Result<Vec<(i64, f64)>, crate::http::ApiError>| {
        side.as_ref().err().map(ToString::to_string)
    };
    let series = json!({
        "range": window.name,
        "from": from,
        "predict": predict.as_deref().map(series_json).unwrap_or_default(),
        "poly": poly.as_deref().map(series_json).unwrap_or_default(),
        "errors": { "predict": reason(&predict), "poly": reason(&poly) },
    });
    // Half an answer is not kept: the next request asks both venues again.
    if failed {
        return Ok(Json(series).into_response());
    }
    Ok(json_body(ctx.series.put_json(key, SERIES_TTL, &series)))
}

fn find_solo(catalog: &crate::model::Catalog, id: u64) -> Result<&Solo, ApiFailure> {
    catalog.solos.iter().find(|s| s.id == id).ok_or_else(|| {
        ApiFailure(
            StatusCode::NOT_FOUND,
            format!("no Predict-only market with id {id}"),
        )
    })
}

/// The live order book of one Predict-only market.
async fn solo_detail(
    State(ctx): State<Ctx>,
    Path(id): Path<u64>,
    Query(query): Query<DetailQuery>,
) -> Result<Json<Value>, ApiFailure> {
    let catalog = ctx.app.catalog().ok_or_else(loading)?;
    let solo = find_solo(&catalog, id)?;
    let shares = query.shares(&ctx.app);
    let live = match ctx.solo_books.get(id, DETAIL_TTL) {
        Some(live) => live,
        None => {
            let book = {
                let _permit = ctx.lookup_permit().await?;
                ctx.app.predict.orderbook(id).await
            }
            .map_err(upstream_failed)?;
            ctx.solo_books
                .put(id, DETAIL_TTL, Arc::new((book, now_ms())))
        }
    };
    let (book, at) = (&live.0, live.1);
    let translated = ctx.translated(id, &solo.category_slug);
    let (now, raw) = (now_ms(), book.top());
    let top = shares.map_or(raw, |shares| book.top_at(shares));
    Ok(Json(json!({
        "at": at,
        "now": now,
        "min_shares": shares,
        "market": solo_json(solo, &top, &raw, now / 1000, translated.as_deref()),
        "info": { "fee_bps": solo.fee_bps, "fee_known": solo.fee_known, "precision": solo.precision },
        "book": book_json(book),
    })))
}

/// Predict's own price history of one Predict-only market.
async fn solo_series(
    State(ctx): State<Ctx>,
    Path(id): Path<u64>,
    Query(query): Query<SeriesQuery>,
) -> Result<Response, ApiFailure> {
    let window = Window::parse(query.range.as_deref());
    let catalog = ctx.app.catalog().ok_or_else(loading)?;
    find_solo(&catalog, id)?;
    let key = (Kind::Solo, id, window.name);
    if let Some(cached) = ctx.series.get(key, SERIES_TTL) {
        return Ok(json_body(cached));
    }
    let from = now_ms() / 1000 - window.seconds;
    let predict = {
        let _permit = ctx.lookup_permit().await?;
        ctx.app
            .predict
            .chance_history(id, from, window.resolution)
            .await
    }
    .map_err(upstream_failed)?;
    let series = json!({ "range": window.name, "from": from, "predict": series_json(&predict) });
    Ok(json_body(ctx.series.put_json(key, SERIES_TTL, &series)))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct TitlesQuery {
    lang: Option<String>,
}

/// The question of every matched market by id, for labelling chart points whose
/// row is not on the page; in Chinese where `lang=zh` asks for it and a
/// translation exists. `translated` counts the translations collected so far, so
/// the client can tell when asking again is worth it.
async fn titles(State(ctx): State<Ctx>, Query(query): Query<TitlesQuery>) -> Response {
    let catalog = ctx.app.catalog();
    let chinese = wants_chinese(&query.lang);
    let translations = ctx.app.translations();
    let titles: serde_json::Map<String, Value> = catalog
        .iter()
        .flat_map(|c| c.pairs.iter())
        .map(|pair| {
            let translated = translations.get(pair.id).filter(|_| chinese);
            let title = translated.map_or(pair.question.as_str(), |t| t.question.as_str());
            (pair.id.to_string(), Value::String(title.to_string()))
        })
        .collect();
    let body = json!({
        "version": catalog.map(|c| c.built_at),
        "translated": translations.len(),
        "titles": titles,
    });
    drop(translations);
    (
        [(header::CACHE_CONTROL, "private, max-age=600")],
        Json(body),
    )
        .into_response()
}

/// Where the records are kept, since when, and how many there are.
fn records_json(app: &App) -> Value {
    let storage = app.records.storage();
    let (since, episodes) = app.records.extent().unwrap_or_default();
    json!({
        "persistent": storage.persistent,
        "path": storage.path,
        "problem": storage.problem,
        "retention_days": app.cfg.records_retention.as_secs() / 86_400,
        "since": since,
        "episodes": episodes,
    })
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct TraceQuery {
    /// One to three wallets, or any text with them in it, such as profile links.
    address: Option<String>,
    /// How many days back to look, 1 to 90. Seven by default.
    days: Option<String>,
    /// How many minutes from an opportunity on record a fill may be and still count
    /// as made at the time, 1 to 120. Five by default.
    window: Option<String>,
}

/// What a wallet traded on either venue, market by market, against what the
/// scanner had on record at the time.
async fn trace_wallets(
    State(ctx): State<Ctx>,
    Query(query): Query<TraceQuery>,
) -> Result<Response, ApiFailure> {
    let addresses = trace::addresses_in(query.address.as_deref().unwrap_or_default());
    if addresses.is_empty() {
        return Err(ApiFailure(
            StatusCode::BAD_REQUEST,
            "no wallet address: paste one, 0x followed by 40 hex digits".into(),
        ));
    }
    let days = number(&query.days)
        .map_or(7, |d| d.round() as i64)
        .clamp(1, 90);
    let window_min = number(&query.window)
        .map_or(5, |w| w.round() as i64)
        .clamp(1, 120);
    let key = format!("{}|{days}|{window_min}", addresses.join(","));
    if let Some((at, body)) = ctx.traces.lock().expect("trace cache lock").get(&key)
        && at.elapsed() < TRACE_TTL
    {
        return Ok(json_body(body.clone()));
    }
    if !ctx
        .trace_budget
        .lock()
        .expect("budget lock")
        .take(Instant::now())
    {
        return Err(ApiFailure(
            StatusCode::TOO_MANY_REQUESTS,
            "too many wallet lookups this minute, try again shortly".into(),
        ));
    }

    let now = now_ms();
    let from = now - days * 86_400_000;
    let window_ms = window_min * 60_000;
    // Every wallet on both venues at once: an address is usually only on one.
    let app = &ctx.app;
    let lookups = addresses.iter().flat_map(|address| {
        let predict = async move {
            let fetched = app
                .predict
                .wallet_fills(address, from, TRACE_PREDICT_PAGES)
                .await;
            (trace::Venue::Predict, address, fetched)
        };
        let poly = async move {
            let fetched = app.poly.wallet_fills(address, from, TRACE_POLY_PAGES).await;
            (trace::Venue::Poly, address, fetched)
        };
        [predict.boxed(), poly.boxed()]
    });
    let results = futures::future::join_all(lookups).await;
    let mut fills = Vec::new();
    let mut venues = Vec::new();
    for (venue, address, fetched) in results {
        let (count, truncated, oldest, error) = match fetched {
            Ok(fetched) => {
                let (count, oldest) = (fetched.fills.len(), fetched.oldest());
                fills.extend(fetched.fills);
                (count, fetched.truncated, oldest, None)
            }
            Err(error) => (0, false, None, Some(error.to_string())),
        };
        venues.push(json!({
            "venue": venue,
            "address": address,
            "fills": count,
            // A busy wallet fills the page limit before the window's start: then
            // its fills reach back only to the oldest one.
            "truncated": truncated,
            "oldest": oldest,
            "error": error,
        }));
    }

    // The records of the markets traded, over the window of the lookup.
    let ids: Vec<u64> = fills
        .iter()
        .filter_map(|f| f.market_id)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let conditions: Vec<String> = fills
        .iter()
        .filter_map(|f| f.condition_id.clone())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let app = ctx.app.clone();
    let on_record = tokio::task::spawn_blocking(move || -> rusqlite::Result<OnRecord> {
        Ok(OnRecord {
            episodes: app.records.episodes_of(
                &ids,
                &conditions,
                from - window_ms,
                now + window_ms,
            )?,
            coverage: app.records.coverage(from - window_ms, now)?,
        })
    })
    .await
    .map_err(|e| ApiFailure(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| {
        ApiFailure(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("records unreadable: {e}"),
        )
    })?;

    let catalog = ctx.app.catalog().unwrap_or_default();
    let (markets, summary) = {
        let translations = ctx.app.translations();
        trace::analyse(&fills, &catalog, &translations, &on_record, window_ms)
    };
    // Titles not yet translated go to the front of the queue, for the next look.
    let traded: std::collections::HashSet<u64> = fills.iter().filter_map(|f| f.market_id).collect();
    let untranslated: Vec<&str> = {
        let translations = ctx.app.translations();
        catalog
            .pairs
            .iter()
            .filter(|p| traded.contains(&p.id) && translations.get(p.id).is_none())
            .map(|p| p.category_slug.as_str())
            .collect()
    };
    ctx.expect_titles(&Some("zh".to_string()), untranslated);
    let body = json!({
        "addresses": addresses,
        "from": from,
        "to": now,
        "days": days,
        "window_min": window_min,
        "venues": venues,
        "records": records_json(&ctx.app),
        "coverage": on_record.coverage.iter().map(|span| [span.from, span.to]).collect::<Vec<_>>(),
        "summary": summary,
        "markets": markets,
    });
    let body = Bytes::from(body.to_string());
    let mut traces = ctx.traces.lock().expect("trace cache lock");
    traces.retain(|_, (at, _)| at.elapsed() < TRACE_TTL);
    traces.insert(key, (Instant::now(), body.clone()));
    Ok(json_body(body))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RecordsQuery {
    /// How many days back, 1 to 3650. Seven by default.
    days: Option<String>,
    /// Most rows, 1 to 1,000. Two hundred by default.
    limit: Option<String>,
    /// Least USD the books would have locked in. None by default.
    min_profit: Option<String>,
}

/// The opportunities on record, latest first.
async fn records(
    State(ctx): State<Ctx>,
    Query(query): Query<RecordsQuery>,
) -> Result<Response, ApiFailure> {
    let days = number(&query.days)
        .map_or(7, |d| d.round() as i64)
        .clamp(1, 3650);
    let limit = number(&query.limit)
        .map_or(200, |l| l.round() as usize)
        .clamp(1, 1000);
    let from = now_ms() - days * 86_400_000;
    let min_profit = number(&query.min_profit).unwrap_or(0.0).max(0.0);
    let app = ctx.app.clone();
    let episodes = tokio::task::spawn_blocking(move || app.records.recent(from, min_profit, limit))
        .await
        .map_err(|e| ApiFailure(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| {
            ApiFailure(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("records unreadable: {e}"),
            )
        })?;
    let catalog = ctx.app.catalog().unwrap_or_default();
    let on_board: HashMap<u64, &Pair> = catalog.pairs.iter().map(|p| (p.id, p)).collect();
    let rows: Vec<Value> = {
        let translations = ctx.app.translations();
        episodes
            .iter()
            .map(|e| {
                let mut row = trace::episode_json(e);
                let translated = translations.get(e.market_id);
                row["title_zh"] = json!(translated.map(|t| &t.question));
                // The outcomes' own names, for the market still listed: a team, a line.
                let pair = on_board.get(&e.market_id);
                row["on_board"] = json!(pair.is_some());
                row["outcomes"] = json!(pair.map(|p| &p.predict_outcomes));
                row["outcomes_zh"] = json!(translated.and_then(|t| t.outcomes.as_ref()));
                row
            })
            .collect()
    };
    Ok(Json(json!({ "records": records_json(&ctx.app), "rows": rows })).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_keeps_json_numbers_short() {
        assert_eq!(round(0.984_500_000_000_000_2, 4), 0.9845);
        assert_eq!(round(-0.004_999, 3), -0.005);
        // An empty sum of floats is a negative zero; it goes out as a plain one.
        let nothing: f64 = std::iter::empty::<f64>().sum();
        assert_eq!(
            serde_json::to_string(&json!(round(nothing, 0))).unwrap(),
            "0.0"
        );
        assert_eq!(
            serde_json::to_string(&json!(round(-0.0004, 2))).unwrap(),
            "0.0"
        );
        assert_eq!(round_opt(None, 2), None);
        assert_eq!(
            serde_json::to_string(&json!(round(0.1 + 0.2, 5))).unwrap(),
            "0.3"
        );
    }

    /// A market of the event the search was first reported on, as it is searched.
    fn newsom<'a>() -> Subject<'a> {
        Subject {
            texts: [
                "Will Gavin Newsom win the 2028 Democratic presidential nomination?",
                "Will Gavin Newsom win the 2028 Democratic presidential nomination?",
                "加文·纽森会赢得 2028 年民主党总统候选人提名吗？",
                "2028年民主党总统候选人",
            ],
            category_slug: "democratic-presidential-nominee-2028",
            poly_url: "https://polymarket.com/event/democratic-presidential-nominee-2028/will-gavin-newsom-win-the-2028-democratic-presidential-nomination-568",
        }
    }

    fn finds(query: &str) -> bool {
        Search::parse(&Some(query.to_string())).finds(&newsom())
    }

    #[test]
    fn search_reads_past_spacing_and_looks_at_every_text() {
        // The event's title as Predict's page shows it.
        assert!(finds("2028年民主党总统候选人"));
        // The question, with the spaces Predict sets around the year or without them.
        assert!(finds("会赢得2028年民主党总统候选人提名"));
        assert!(finds("纽森会赢得 2028 年民主党"));
        // Words may come from different texts: a name from one, the event from another.
        assert!(finds("newsom 民主党") && finds("纽森 nominee"));
        assert!(finds("Democratic Presidential Nominee 2028"));
        // Full-width punctuation and digits read like the plain ones.
        assert!(finds("提名吗?") && finds("２０２８年民主党"));
        assert!(!finds("共和党") && !finds("newsom vance") && !finds("2029年民主党"));
        // Latin words are only found as written, never across a space.
        assert!(finds("win the") && !finds("winthe"));

        assert!(finds("  ") && Search::parse(&None).finds(&newsom()));
        assert!(!Search::parse(&Some("  ".into())).is_active());
        assert_eq!(fold("ＡＢＣ：１２３？　x"), "abc:123? x");
    }

    #[test]
    fn a_pasted_link_finds_the_market_it_leads_to() {
        // Predict's page of the event, as the address bar shows it or as it is copied.
        assert!(finds(
            "predict.fun/zh-cn/market/democratic-presidential-nominee-2028"
        ));
        assert!(finds(
            "https://predict.fun/market/democratic-presidential-nominee-2028?ref=x#top"
        ));
        assert!(finds(
            "HTTPS://WWW.PREDICT.FUN/market/Democratic-Presidential-Nominee-2028/"
        ));
        // Polymarket's page of the event, and of this one market.
        assert!(finds(
            "https://polymarket.com/event/democratic-presidential-nominee-2028"
        ));
        assert!(finds(
            "https://polymarket.com/zh/event/democratic-presidential-nominee-2028/will-gavin-newsom-win-the-2028-democratic-presidential-nomination-568?tid=1"
        ));
        // A link narrows like any other part of the search.
        assert!(finds(
            "predict.fun/market/democratic-presidential-nominee-2028 纽森"
        ));
        assert!(!finds(
            "predict.fun/market/democratic-presidential-nominee-2028 vance"
        ));

        // Another event, another market of this event, or only the start of this one's slug.
        assert!(!finds(
            "predict.fun/market/republican-presidential-nominee-2028"
        ));
        assert!(!finds(
            "polymarket.com/event/democratic-presidential-nominee-2028/will-pete-buttigieg-win-568"
        ));
        assert!(!finds("predict.fun/market/democratic-presidential-nominee"));
        // A market only Predict lists has no page on Polymarket to be found by, but
        // the venues name their events alike, so the event's name still finds it.
        let solo = Subject {
            poly_url: "",
            ..newsom()
        };
        let search = |query: &str| Search::parse(&Some(query.to_string()));
        assert!(search("predict.fun/market/democratic-presidential-nominee-2028").finds(&solo));
        assert!(search("polymarket.com/event/democratic-presidential-nominee-2028").finds(&solo));
        assert!(
            !search("polymarket.com/event/x/will-gavin-newsom-win-the-2028-democratic-presidential-nomination-568")
                .finds(&solo)
        );
    }

    #[test]
    fn only_addresses_on_the_two_venues_are_read_as_links() {
        let slug = |word: &str| Link::parse(word).map(|link| link.slug);
        assert_eq!(
            slug("predict.fun/zh-cn/market/some-event").as_deref(),
            Some("some-event")
        );
        assert_eq!(
            slug("https://polymarket.com/event/a/b?tid=1").as_deref(),
            Some("b")
        );
        // Copied out of a sentence, with what followed it.
        assert_eq!(
            slug("https://predict.fun/market/some-event).").as_deref(),
            Some("some-event")
        );
        // Words with a slash in them, other sites, and a venue's front page stay words.
        for word in [
            "o/u",
            "2.5/3.5",
            "up/down",
            "https://example.com/market/x",
            "predict.fun",
            "https://polymarket.com/",
        ] {
            assert_eq!(Link::parse(word), None, "{word}");
        }
        // A site that merely ends the same way is not the venue.
        assert_eq!(Link::parse("notpredict.fun/market/x"), None);
    }

    #[test]
    fn query_values_are_read_leniently() {
        assert_eq!(number(&Some(" 0.5 ".into())), Some(0.5));
        assert_eq!(number(&Some("".into())), None);
        assert_eq!(number(&Some("abc".into())), None);
        assert_eq!(number(&Some("NaN".into())), None);
        assert_eq!(number(&None), None);
        assert!(flag(&Some("1".into()), false) && flag(&Some("true".into()), false));
        assert!(!flag(&Some("0".into()), true) && !flag(&Some("false".into()), true));
        assert!(flag(&Some("maybe".into()), true) && !flag(&None, false));
    }

    #[test]
    fn budget_refuses_past_the_limit_and_refills_each_minute() {
        let start = Instant::now();
        let mut budget = Budget::new(LOOKUPS_PER_MINUTE);
        budget.window_started = start;
        assert!((0..LOOKUPS_PER_MINUTE).all(|_| budget.take(start)));
        assert!(!budget.take(start + Duration::from_secs(59)));
        assert!(budget.take(start + Duration::from_secs(60)));
    }

    #[test]
    fn cache_expires_entries() {
        let cache: Cache<u64> = Cache::default();
        assert_eq!(
            cache.put_json(1, Duration::from_secs(60), &json!({ "a": 1 })),
            r#"{"a":1}"#
        );
        assert_eq!(
            cache.get(1, Duration::from_secs(60)).as_deref(),
            Some(br#"{"a":1}"#.as_slice())
        );
        assert_eq!(cache.get(1, Duration::ZERO), None);
        assert_eq!(cache.get(2, Duration::from_secs(60)), None);
    }

    #[test]
    fn a_full_cache_still_refreshes_what_it_holds() {
        let (cache, ttl): (Cache<usize, u32>, _) = (Cache::default(), Duration::from_secs(60));
        for key in 0..CACHE_ENTRIES {
            cache.put(key, ttl, 1);
        }
        // Nothing has expired, so nothing new gets in...
        assert_eq!(cache.put(CACHE_ENTRIES, ttl, 1), 1);
        assert_eq!(cache.get(CACHE_ENTRIES, ttl), None);
        // ...but a key it holds takes its new value rather than keeping the old one.
        cache.put(7, ttl, 2);
        assert_eq!(cache.get(7, ttl), Some(2));
    }

    #[test]
    fn bounds_are_met_within_a_hair() {
        // 3c worked out in binary, as the reviews found it.
        let three_cents = 0.36 - 0.33;
        assert!(three_cents < 0.03);
        assert!(at_least(Some(three_cents), Some(0.03)));
        assert!(at_most(Some(0.37 - 0.36), Some(0.01)));
        assert!(!at_least(Some(0.0299), Some(0.03)) && !at_most(Some(0.0101), Some(0.01)));
        // A missing figure fails a bound, and no bound passes anything.
        assert!(!at_least(None, Some(0.0)) && at_least(None, None) && at_most(None, None));
    }

    #[test]
    fn assets_revalidate_by_etag() {
        let first = asset(&HeaderMap::new(), "text/css", "body{}");
        assert_eq!(first.status(), StatusCode::OK);
        let etag = first.headers()[header::ETAG].clone();
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, etag);
        assert_eq!(
            asset(&headers, "text/css", "body{}").status(),
            StatusCode::NOT_MODIFIED
        );
        assert_eq!(
            asset(&headers, "text/css", "body{color:red}").status(),
            StatusCode::OK
        );
    }
}

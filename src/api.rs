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
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tower_http::compression::CompressionLayer;

use crate::arb::{self, Book, Direction, Fee, Legs, Level, Top};
use crate::model::{Depth, Group, MIN_COUNTED_PROFIT, Pair, PairState};
use crate::scanner::App;

const INDEX_HTML: &str = include_str!("../web/index.html");
/// The dashboard's files, compiled into the binary: `(name, content type, body)`.
const ASSETS: [(&str, &str, &str); 5] = [
    (
        "app.css",
        "text/css; charset=utf-8",
        include_str!("../web/app.css"),
    ),
    ("app.js", JAVASCRIPT, include_str!("../web/app.js")),
    ("charts.js", JAVASCRIPT, include_str!("../web/charts.js")),
    ("theme.js", JAVASCRIPT, include_str!("../web/theme.js")),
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
/// How long a pair's live books and price history are reused before being fetched again.
const DETAIL_TTL: Duration = Duration::from_secs(3);
const SERIES_TTL: Duration = Duration::from_secs(60);
/// Most cached responses kept per cache.
const CACHE_ENTRIES: usize = 400;
/// Most uncached detail and history lookups served per minute, across all visitors.
/// Each costs a request or more against the Predict key the scanner also runs on.
const LOOKUPS_PER_MINUTE: u32 = 90;
/// What the dashboard's own pages may load: only this origin.
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
     img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

#[derive(Clone)]
struct Ctx {
    app: Arc<App>,
    details: Cache<u64>,
    series: Cache<(u64, &'static str)>,
    /// Bounds how many visitors can make us call the venues at once.
    upstream: Arc<Semaphore>,
    /// Bounds how often they can, so browsing cannot starve the scanner of its API quota.
    budget: Arc<Mutex<Budget>>,
}

/// A count of venue lookups allowed per minute, shared by all visitors.
struct Budget {
    window_started: Instant,
    used: u32,
}

impl Budget {
    fn take(&mut self, now: Instant) -> bool {
        if now.duration_since(self.window_started) >= Duration::from_secs(60) {
            *self = Budget {
                window_started: now,
                used: 0,
            };
        }
        self.used += 1;
        self.used <= LOOKUPS_PER_MINUTE
    }
}

impl Ctx {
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
        details: Cache::default(),
        series: Cache::default(),
        upstream: Arc::new(Semaphore::new(6)),
        budget: Arc::new(Mutex::new(Budget {
            window_started: Instant::now(),
            used: 0,
        })),
    };
    Router::new()
        .route("/", get(index))
        .route("/assets/{file}", get(asset_file))
        .route("/healthz", get(|| async { "ok" }))
        .route("/api/status", get(status))
        .route("/api/pairs", get(pairs))
        .route("/api/pairs/{id}", get(pair_detail))
        .route("/api/pairs/{id}/series", get(pair_series))
        .route("/api/board", get(board))
        .route("/api/titles", get(titles))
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

/// A small time-limited cache of serialised JSON responses.
struct Cache<K>(Arc<Mutex<HashMap<K, (Instant, Bytes)>>>);

impl<K> Default for Cache<K> {
    fn default() -> Self {
        Cache(Arc::default())
    }
}

impl<K> Clone for Cache<K> {
    fn clone(&self) -> Self {
        Cache(self.0.clone())
    }
}

impl<K: std::hash::Hash + Eq + Copy> Cache<K> {
    fn get(&self, key: K, ttl: Duration) -> Option<Bytes> {
        let entries = self.0.lock().expect("cache lock");
        entries
            .get(&key)
            .filter(|(at, _)| at.elapsed() < ttl)
            .map(|(_, body)| body.clone())
    }

    /// Serialises `value`, remembers it under `key`, and returns the bytes.
    fn put(&self, key: K, ttl: Duration, value: &Value) -> Bytes {
        let body = Bytes::from(value.to_string());
        let mut entries = self.0.lock().expect("cache lock");
        if entries.len() >= CACHE_ENTRIES {
            entries.retain(|_, (at, _)| at.elapsed() < ttl);
        }
        if entries.len() < CACHE_ENTRIES {
            entries.insert(key, (Instant::now(), body.clone()));
        }
        body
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
    (value * scale).round() / scale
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
            "predict_open": c.predict_open,
            "linked": c.linked,
        })),
        "catalog_pages": health.catalog_pages,
        "prices": snapshot.as_ref().map(|s| json!({
            "at": s.at,
            "took_ms": s.took_ms,
            "depth_skipped": s.depth_skipped,
        })),
        "totals": snapshot.as_ref().map(|s| totals_json(&s.totals)),
        "errors": { "catalog": health.catalog_error, "prices": health.price_error },
        "version": env!("CARGO_PKG_VERSION"),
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
    /// Keep sports markets whose fixture has started (shown by default).
    in_play: Option<String>,
    /// Also return one point per matching pair for the gap chart.
    points: Option<String>,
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
    state: &'a PairState,
    days: Option<f64>,
    gap: Option<f64>,
    /// The wider of the two venues' bid-ask spreads, when both are two-sided.
    width: Option<f64>,
    maker: Option<f64>,
    net: Option<f64>,
    roi: Option<f64>,
    apy: Option<f64>,
}

impl<'a> Row<'a> {
    fn new(pair: &'a Pair, state: &'a PairState, now_secs: i64) -> Row<'a> {
        let days = pair.days_left(now_secs);
        let roi = state.depth.and_then(|d| d.fill.roi());
        Row {
            pair,
            state,
            days,
            gap: state.gap(),
            width: spread(&state.predict)
                .zip(spread(&state.poly))
                .map(|(a, b)| a.max(b)),
            maker: state.maker_edge(),
            net: state.edge.map(|e| e.net),
            roi,
            apy: roi.zip(days).map(|(roi, days)| arb::annualized(roi, days)),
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
            "reward" => self.pair.reward_rate,
            _ => None,
        }
    }

    fn json(&self, now_secs: i64) -> Value {
        let (pair, state) = (self.pair, self.state);
        json!({
            "id": pair.id,
            "title": pair.question,
            "group": pair.group,
            "resolving": pair.resolving,
            "in_play": pair.in_play(now_secs),
            "by_index": !pair.aligned_by_name,
            "end": pair.end_ts,
            "days": round_opt(self.days, 2),
            "predict": venue_json(&state.predict, &pair.predict_url, pair.predict_volume24h, pair.predict_liquidity),
            "poly": venue_json(&state.poly, &pair.poly_url, pair.poly_volume24h, pair.poly_liquidity),
            "outcomes": { "predict": pair.predict_outcomes, "poly": pair.poly_outcomes },
            "reward": pair.reward_rate,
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

/// `ask - bid` of a two-sided book.
fn spread(top: &Top) -> Option<f64> {
    Some(top.ask? - top.bid?)
}

fn venue_json(top: &Top, url: &str, volume24h: f64, liquidity: f64) -> Value {
    json!({
        "bid": top.bid,
        "bid_size": round_opt(top.bid_size, 2),
        "ask": top.ask,
        "ask_size": round_opt(top.ask_size, 2),
        "mid": round_opt(top.mid(), 5),
        "url": url,
        "volume24h": round(volume24h, 0),
        "liquidity": round(liquidity, 0),
    })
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

    let words: Vec<String> = query
        .q
        .as_deref()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_lowercase)
        .collect();
    let groups: Option<Vec<Group>> = query
        .groups
        .as_deref()
        .filter(|g| !g.trim().is_empty())
        .map(|list| {
            let wanted: Vec<&str> = list.split(',').map(str::trim).collect();
            Group::ALL
                .into_iter()
                .filter(|g| wanted.contains(&g.key()))
                .collect()
        });
    let (min_net, min_profit, min_apy) = (
        number(&query.min_net),
        number(&query.min_profit),
        number(&query.min_apy),
    );
    let (max_days, min_gap, min_maker) = (
        number(&query.max_days),
        number(&query.min_gap),
        number(&query.min_maker),
    );
    let max_width = number(&query.max_width);
    let (min_volume, min_liquidity) = (
        number(&query.min_predict_volume),
        number(&query.min_poly_liquidity),
    );
    let (two_sided, crossed) = (flag(&query.two_sided, false), flag(&query.crossed, false));
    let (show_resolving, show_in_play) =
        (flag(&query.resolving, false), flag(&query.in_play, true));
    // A missing figure fails any minimum set on it.
    let at_least = |value: Option<f64>, min: Option<f64>| {
        min.is_none_or(|min| value.is_some_and(|v| v >= min))
    };

    let mut rows: Vec<Row> = snapshot
        .catalog
        .pairs
        .iter()
        .zip(&snapshot.states)
        .filter(|(pair, state)| {
            (show_resolving || !pair.resolving)
                && (show_in_play || !pair.in_play(now_secs))
                && (!two_sided || state.two_sided())
                && groups.as_ref().is_none_or(|g| g.contains(&pair.group))
                && min_volume.is_none_or(|min| pair.predict_volume24h >= min)
                && min_liquidity.is_none_or(|min| pair.poly_liquidity >= min)
                && (words.is_empty() || {
                    let title = pair.question.to_lowercase();
                    words.iter().all(|word| title.contains(word.as_str()))
                })
        })
        .map(|(pair, state)| Row::new(pair, state, now_secs))
        .filter(|row| {
            (!crossed || row.net.is_some_and(|net| net > 0.0))
                && at_least(row.net, min_net)
                && at_least(row.profit(), min_profit)
                && at_least(row.apy, min_apy)
                && at_least(row.gap.map(f64::abs), min_gap)
                && at_least(row.maker, min_maker)
                && max_days.is_none_or(|max| row.days.is_some_and(|days| days <= max))
                && max_width.is_none_or(|max| row.width.is_some_and(|width| width <= max + 1e-9))
        })
        .collect();

    let sort = query.sort.as_deref().unwrap_or("profit");
    let descending = query.order.as_deref() != Some("asc");
    rows.sort_by(|a, b| {
        // Pairs without the figure go last whichever way the rest is ordered.
        let by_key = match (a.sort_key(sort), b.sort_key(sort)) {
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
        };
        // Then the larger net edge, so an unsortable tail is still in a useful order.
        by_key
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

    let limit = number(&query.limit)
        .map_or(DEFAULT_ROWS, |n| n as usize)
        .clamp(1, MAX_ROWS);
    let offset = number(&query.offset).map_or(0, |n| n.max(0.0) as usize);
    let page: Vec<Value> = rows
        .iter()
        .skip(offset)
        .take(limit)
        .map(|row| row.json(now_secs))
        .collect();

    Json(json!({
        "at": snapshot.at,
        "total": rows.len(),
        "offset": offset,
        "rows": page,
        "points": points,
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
    asks.iter()
        .take(BOOK_LEVELS)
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

/// Live order books of one pair, with both directions priced against them.
async fn pair_detail(State(ctx): State<Ctx>, Path(id): Path<u64>) -> Result<Response, ApiFailure> {
    let catalog = ctx.app.catalog().ok_or(ApiFailure(
        StatusCode::SERVICE_UNAVAILABLE,
        "still loading markets".into(),
    ))?;
    let pair = catalog.pairs.iter().find(|p| p.id == id).ok_or(ApiFailure(
        StatusCode::NOT_FOUND,
        format!("no matched market with id {id}"),
    ))?;
    if let Some(cached) = ctx.details.get(id, DETAIL_TTL) {
        return Ok(json_body(cached));
    }

    let books = {
        let _permit = ctx.lookup_permit().await?;
        tokio::try_join!(
            ctx.app.predict.orderbook(pair.id),
            ctx.app.poly.book(&pair.poly_token)
        )
    };
    let (predict, poly) = books.map_err(|e| ApiFailure(StatusCode::BAD_GATEWAY, e.to_string()))?;

    let now = now_ms();
    let state = PairState::from_books(pair, &predict, &poly);
    let row = Row::new(pair, &state, now / 1000);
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
            let legs = Legs::new(dir, &predict, &poly, pair.predict_fee(), pair.poly_fee());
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

    let detail = json!({
        "at": now,
        "pair": row.json(now / 1000),
        "info": {
            "predict_outcomes": pair.predict_outcomes,
            "poly_outcomes": pair.poly_outcomes,
            "poly_question": pair.poly_question,
            "poly_condition_id": pair.poly_condition_id,
            "aligned_by_name": pair.aligned_by_name,
            "predict_fee_bps": pair.predict_fee_bps,
            "predict_precision": pair.predict_precision,
            "poly_fee_rate": pair.poly_fee_rate,
            "poly_fee_exponent": pair.poly_fee_exponent,
            "poly_fee_type": pair.poly_fee_type,
            "neg_risk": pair.neg_risk,
            "yield_bearing": pair.yield_bearing,
            "variant": pair.variant,
            "game_start": pair.game_start_ts,
        },
        "books": { "predict": book_json(&predict), "poly": book_json(&poly) },
        "directions": directions,
        "history": history,
    });
    Ok(json_body(ctx.details.put(id, DETAIL_TTL, &detail)))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SeriesQuery {
    range: Option<String>,
}

/// Both venues' own price history of one pair: `1d`, `1w` or `1m` back from now.
async fn pair_series(
    State(ctx): State<Ctx>,
    Path(id): Path<u64>,
    Query(query): Query<SeriesQuery>,
) -> Result<Response, ApiFailure> {
    // (range, seconds back, Predict bucket, Polymarket minutes per point)
    let (range, span, resolution, fidelity) = match query.range.as_deref() {
        Some("1w") => ("1w", 7 * 86_400, "1h", 60),
        Some("1m") => ("1m", 30 * 86_400, "1h", 60),
        _ => ("1d", 86_400, "5m", 5),
    };
    let catalog = ctx.app.catalog().ok_or(ApiFailure(
        StatusCode::SERVICE_UNAVAILABLE,
        "still loading markets".into(),
    ))?;
    let pair = catalog.pairs.iter().find(|p| p.id == id).ok_or(ApiFailure(
        StatusCode::NOT_FOUND,
        format!("no matched market with id {id}"),
    ))?;
    if let Some(cached) = ctx.series.get((id, range), SERIES_TTL) {
        return Ok(json_body(cached));
    }

    let from = now_ms() / 1000 - span;
    let fetched = {
        let _permit = ctx.lookup_permit().await?;
        tokio::try_join!(
            ctx.app.predict.chance_history(pair.id, from, resolution),
            ctx.app.poly.price_history(&pair.poly_token, from, fidelity)
        )
    };
    let (predict, poly) =
        fetched.map_err(|e| ApiFailure(StatusCode::BAD_GATEWAY, e.to_string()))?;
    let points = |series: &[(i64, f64)]| -> Vec<Value> {
        series
            .iter()
            .map(|(t, p)| json!([t, round(*p, 4)]))
            .collect()
    };
    let series =
        json!({ "range": range, "from": from, "predict": points(&predict), "poly": points(&poly) });
    Ok(json_body(ctx.series.put((id, range), SERIES_TTL, &series)))
}

/// The question of every matched market by id, for labelling chart points whose
/// row is not on the page. It only changes when the catalog is rebuilt, so the
/// client asks for it by catalog version and may keep it.
async fn titles(State(ctx): State<Ctx>) -> Response {
    let catalog = ctx.app.catalog();
    let titles: serde_json::Map<String, Value> = catalog
        .iter()
        .flat_map(|c| c.pairs.iter())
        .map(|pair| (pair.id.to_string(), Value::String(pair.question.clone())))
        .collect();
    let body = json!({ "version": catalog.map(|c| c.built_at), "titles": titles });
    (
        [(header::CACHE_CONTROL, "private, max-age=600")],
        Json(body),
    )
        .into_response()
}

/// The board's headline figures over the last day, one point a minute:
/// `[unix seconds, opportunities, profit, capital, two-sided pairs, pairs]`.
async fn board(State(ctx): State<Ctx>) -> Json<Value> {
    let points: Vec<Value> = ctx
        .app
        .board_history()
        .iter()
        .map(|p| {
            let t = &p.totals;
            json!([
                p.at,
                t.arbs,
                round(t.profit, 2),
                round(t.capital, 2),
                t.two_sided,
                t.pairs
            ])
        })
        .collect();
    Json(json!({ "points": points, "min_counted_profit": MIN_COUNTED_PROFIT }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_keeps_json_numbers_short() {
        assert_eq!(round(0.984_500_000_000_000_2, 4), 0.9845);
        assert_eq!(round(-0.004_999, 3), -0.005);
        assert_eq!(round_opt(None, 2), None);
        assert_eq!(
            serde_json::to_string(&json!(round(0.1 + 0.2, 5))).unwrap(),
            "0.3"
        );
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
        let mut budget = Budget {
            window_started: start,
            used: 0,
        };
        assert!((0..LOOKUPS_PER_MINUTE).all(|_| budget.take(start)));
        assert!(!budget.take(start + Duration::from_secs(59)));
        assert!(budget.take(start + Duration::from_secs(60)));
    }

    #[test]
    fn cache_expires_entries() {
        let cache: Cache<u64> = Cache::default();
        assert_eq!(
            cache.put(1, Duration::from_secs(60), &json!({ "a": 1 })),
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

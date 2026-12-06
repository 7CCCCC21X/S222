//! End-to-end tests: the scanner and the HTTP API against a local stand-in for
//! both venues, so the whole path is exercised without the network.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::arb::Direction;
use crate::config::Config;
use crate::predict;
use crate::scanner::App;

const KEY: &str = "test-key";

/// A stand-in for Predict (under `/v1`), Gamma (under `/gamma`) and the CLOB (under `/clob`).
#[derive(Default)]
struct Venues {
    /// How many more times `/clob/prices` answers 500 before it works.
    price_failures: AtomicUsize,
    price_calls: AtomicUsize,
    /// Calls for a wallet's fills, on either venue.
    wallet_calls: AtomicUsize,
}

/// A wallet that trades on Predict, and one that hedges on Polymarket.
const PREDICT_WALLET: &str = "0x00000000000000000000000000000000000000AA";
const POLY_WALLET: &str = "0x00000000000000000000000000000000000000bb";

/// A Predict fill: the settlement `minutes_ago`, with the wallet on the side given.
fn predict_match(
    market: Value,
    minutes_ago: i64,
    as_maker: bool,
    outcome: (&str, u32),
    price: &str,
) -> Value {
    let at = chrono::Utc::now() - chrono::Duration::minutes(minutes_ago);
    let fill = |signer: &str| {
        json!({ "quoteType": "Bid", "amount": "200000000000000000000", "price": price,
                "outcome": { "name": outcome.0, "indexSet": outcome.1 }, "signer": signer, "hash": "0xh" })
    };
    let other = "0x0000000000000000000000000000000000000Ccc";
    let (taker, maker) = if as_maker {
        (other, PREDICT_WALLET)
    } else {
        (PREDICT_WALLET, other)
    };
    json!({
        "market": market, "taker": fill(taker), "makers": [fill(maker)],
        "transactionHash": format!("0xtx{minutes_ago}"),
        "executedAt": at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    })
}

/// Predict's settlements, filtered by the wallet in them as Predict does.
async fn predict_matches(
    State(venues): State<Arc<Venues>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    venues.wallet_calls.fetch_add(1, Ordering::SeqCst);
    assert_eq!(query["first"], "150");
    assert!(query["executedAfter"].parse::<i64>().unwrap() > 0);
    let linked = |id: u64, condition: &str| json!({ "id": id, "title": "t", "question": format!("Question {id}?"), "polymarketConditionIds": [condition] });
    let data = if query["signerAddress"].eq_ignore_ascii_case(PREDICT_WALLET) {
        vec![
            // YES on the market that crosses, a minute ago, from a resting order.
            predict_match(
                linked(1, "0xAAA"),
                1,
                true,
                ("Yes", 1),
                "320000000000000000",
            ),
            // The fair market, two hours ago: before scanning began.
            predict_match(
                linked(2, "0xbbb"),
                120,
                false,
                ("No", 2),
                "500000000000000000",
            ),
            // The market only Predict lists.
            predict_match(
                json!({ "id": 3, "question": "Only on Predict", "polymarketConditionIds": [] }),
                2,
                false,
                ("Yes", 1),
                "150000000000000000",
            ),
        ]
    } else {
        Vec::new()
    };
    predict_reply(
        &headers,
        json!({ "success": true, "cursor": null, "data": data }),
    )
}

/// Polymarket's trade feed for a wallet.
async fn poly_trades(
    State(venues): State<Arc<Venues>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    venues.wallet_calls.fetch_add(1, Ordering::SeqCst);
    assert_eq!(
        (query["taker_only"].as_str(), query.get("offset")),
        ("false", None)
    );
    let user = query["user"].as_str();
    if user == "0x00000000000000000000000000000000000000dd" {
        // A protocol contract, which the feed refuses.
        let refusal = json!({ "error": "user is a protocol contract", "code": "invalid_request", "retryable": false, "trace_id": "t" });
        return (StatusCode::BAD_REQUEST, Json(refusal)).into_response();
    }
    let data = if user.eq_ignore_ascii_case(POLY_WALLET) {
        // The hedge: NO on Polymarket, half a minute after the Predict leg.
        let at = chrono::Utc::now().timestamp() - 30;
        vec![
            json!({ "proxy_wallet": POLY_WALLET, "side": "BUY", "token_id": "a-no", "condition_id": "0xaaa",
                     "size": 190.5, "price": 0.64, "timestamp": at, "title": "Will the first thing happen?",
                     "outcome": "No", "outcome_index": 1, "transaction_hash": "0xpoly" }),
        ]
    } else {
        Vec::new()
    };
    Json(json!({ "data": data, "pagination": { "limit": 1000, "offset": 0, "has_more": false, "next_cursor": null } })).into_response()
}

fn predict_market(id: u64, question: &str, condition: Option<&str>, trading: &str) -> Value {
    json!({
        "id": id, "title": question, "question": question, "description": "…",
        "status": "REGISTERED", "tradingStatus": trading, "isNegRisk": false, "isYieldBearing": true,
        "feeRateBps": 200, "decimalPrecision": 2, "categorySlug": format!("slug-{id}"), "marketVariant": "DEFAULT",
        "outcomes": [{ "name": "Yes", "indexSet": 1, "onChainId": "1" }, { "name": "No", "indexSet": 2, "onChainId": "2" }],
        "polymarketConditionIds": condition.into_iter().collect::<Vec<_>>(),
        "rewards": { "current": null, "schedule": [] },
        "stats": { "totalLiquidityUsd": 1000.0, "liquidity3cAskUsd": 10.0, "volumeTotalUsd": 500.0, "volume24hUsd": 50.0 * id as f64 },
    })
}

/// Gives a market a reward period that is running: `rate` points an hour, for as
/// long as its best bid and ask are no further apart than `max_spread`. A day at
/// ten times the rate follows it.
fn rewarded(mut market: Value, rate: u32, max_spread: f64) -> Value {
    let period = json!({ "hourlyRate": rate, "startsAt": "2020-01-01T00:00:00.000Z", "endsAt": REWARDS_END });
    let next = json!({ "hourlyRate": rate * 10, "startsAt": REWARDS_END, "endsAt": "2099-01-02T00:00:00.000Z" });
    market["rewards"] = json!({ "current": period, "schedule": [period, next] });
    market["spreadThreshold"] = json!(max_spread);
    market["shareThreshold"] = json!(100);
    market
}

const REWARDS_END: &str = "2099-01-01T00:00:00.000Z";
/// `REWARDS_END` in unix seconds.
const REWARDS_END_SECS: i64 = 4_070_908_800;

/// Predict's listing, two pages: an arbitrage, a fair market, an unlinked one, one
/// that is not open for taking, and one whose Polymarket twin has closed. The second
/// and the third pay rewards; the third's book is too wide to earn them.
fn predict_pages() -> [Vec<Value>; 2] {
    let second = predict_market(2, "Will the second thing happen?", Some("0xbbb"), "OPEN");
    let third = predict_market(3, "Only on Predict", None, "OPEN");
    [
        vec![
            predict_market(1, "Will the first thing happen?", Some("0xAAA"), "OPEN"),
            rewarded(second, 50, 0.06),
        ],
        vec![
            rewarded(third, 300, 0.02),
            predict_market(4, "Not matching yet", Some("0xddd"), "MATCHING_NOT_ENABLED"),
            predict_market(5, "Closed on Polymarket", Some("0xeee"), "OPEN"),
        ],
    ]
}

fn gamma_markets() -> Vec<Value> {
    vec![
        json!({
            "conditionId": "0xaaa", "question": "Will the first thing happen?", "slug": "first", "endDate": "2030-01-01T00:00:00Z",
            "outcomes": "[\"Yes\", \"No\"]", "clobTokenIds": "[\"a-yes\", \"a-no\"]", "acceptingOrders": true,
            "feesEnabled": true, "feeType": "economics_fees", "feeSchedule": { "rate": 0.01, "exponent": 1, "takerOnly": true },
            "liquidityNum": 5000.5, "volume24hr": 120, "events": [{ "slug": "first-event" }],
        }),
        json!({
            "conditionId": "0xBBB", "question": "Will the second thing happen?", "slug": "second", "endDate": "2029-01-01T00:00:00Z",
            "gameStartTime": "2020-01-01 15:00:00+00",
            "outcomes": "[\"Yes\", \"No\"]", "clobTokenIds": "[\"b-yes\", \"b-no\"]", "acceptingOrders": true,
            "feesEnabled": true, "feeType": "sports_fees_v3", "feeSchedule": { "rate": 0.05, "exponent": 1 },
            "liquidityNum": 9000, "volume24hr": null, "events": [],
        }),
        json!({
            "conditionId": "0xddd", "question": "Not matching yet", "slug": "fourth",
            "outcomes": "[\"Yes\", \"No\"]", "clobTokenIds": "[\"d-yes\", \"d-no\"]",
        }),
    ]
}

/// The bids and the asks of a book as `[price, size]`, in no particular order.
type Sides = (Vec<[f64; 2]>, Vec<[f64; 2]>);

fn predict_book(id: u64) -> Option<Sides> {
    match id {
        1 => Some((vec![[0.30, 500.0]], vec![[0.35, 300.0], [0.32, 200.0]])),
        2 => Some((vec![[0.50, 100.0]], vec![[0.52, 100.0]])),
        3 => Some((vec![[0.10, 40.0], [0.12, 60.0]], vec![[0.15, 70.0]])),
        _ => None,
    }
}

fn poly_book(token: &str) -> Option<Sides> {
    match token {
        "a-yes" => Some((vec![[0.34, 100.0], [0.36, 150.0]], vec![[0.37, 400.0]])),
        "b-yes" => Some((vec![[0.50, 800.0]], vec![[0.51, 900.0]])),
        _ => None,
    }
}

fn best(levels: &[[f64; 2]], highest: bool) -> Option<[f64; 2]> {
    levels
        .iter()
        .copied()
        .reduce(|a, b| if (b[0] > a[0]) == highest { b } else { a })
}

/// Repeated values of one query parameter.
fn values(query: &[(String, String)], name: &str) -> Vec<String> {
    query
        .iter()
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
        .collect()
}

fn predict_reply(headers: &HeaderMap, body: Value) -> Response {
    if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some(KEY) {
        let refusal = json!({ "success": false, "code": 401, "error": "unauthorized", "message": "invalid api key" });
        return (StatusCode::UNAUTHORIZED, Json(refusal)).into_response();
    }
    let limits = [
        ("ratelimit-limit", "6000"),
        ("ratelimit-remaining", "5990"),
        ("ratelimit-reset", "30"),
    ];
    (limits, Json(body)).into_response()
}

async fn predict_markets(
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    assert_eq!(
        (
            query["first"].as_str(),
            query["status"].as_str(),
            query["includeStats"].as_str()
        ),
        ("100", "OPEN", "true")
    );
    let [first, second] = predict_pages();
    let body = match query.get("after").map(String::as_str) {
        None => json!({ "success": true, "cursor": "page-2", "data": first }),
        Some("page-2") => json!({ "success": true, "cursor": null, "data": second }),
        Some(other) => panic!("unexpected cursor {other}"),
    };
    predict_reply(&headers, body)
}

async fn predict_quotes(
    headers: HeaderMap,
    Query(query): Query<Vec<(String, String)>>,
) -> Response {
    let quotes: Vec<Value> = values(&query, "ids")
        .iter()
        .filter_map(|id| {
            let id: u64 = id.parse().unwrap();
            let (bids, asks) = predict_book(id)?;
            let level = |l: [f64; 2]| json!({ "price": l[0], "size": l[1] });
            Some(json!({
                "marketId": id, "updateTimestampMs": 1,
                "bestBid": best(&bids, true).map(level), "bestAsk": best(&asks, false).map(level),
            }))
        })
        .collect();
    predict_reply(&headers, json!({ "success": true, "data": quotes }))
}

fn predict_book_json(id: u64) -> Option<Value> {
    predict_book(id).map(|(bids, asks)| json!({ "marketId": id, "updateTimestampMs": 1, "bids": bids, "asks": asks }))
}

async fn predict_books(headers: HeaderMap, Query(query): Query<Vec<(String, String)>>) -> Response {
    let books: Vec<Value> = values(&query, "ids")
        .iter()
        .filter_map(|id| predict_book_json(id.parse().unwrap()))
        .collect();
    predict_reply(&headers, json!({ "success": true, "data": books }))
}

async fn predict_one_book(headers: HeaderMap, Path(id): Path<u64>) -> Response {
    predict_reply(
        &headers,
        json!({ "success": true, "data": predict_book_json(id) }),
    )
}

async fn predict_series(
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    assert_eq!(query["metric"], "chance");
    let from: i64 = query["from"].parse().unwrap();
    let series = json!([{ "x": from + 60, "y": 31 }, { "x": from + 120, "y": 32 }]);
    predict_reply(
        &headers,
        json!({ "success": true, "cursor": null, "data": { "resolution": query["resolution"], "series": series } }),
    )
}

/// Chinese for the first category only; the others have no translation yet.
async fn predict_translations(
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    assert_eq!(query["languages"], "zh-CN");
    let translations = match slug.as_str() {
        "slug-1" => json!({ "zh-CN": {
            "category": { "title": "2028 年大事件", "shortTitle": null },
            "markets": [{ "id": 1, "title": "第一", "question": "第一件事会发生吗？", "description": "",
                          "outcomes": [{ "index": 1, "name": "是" }, { "index": 2, "name": "否" }] }],
        }}),
        "slug-404" => {
            let missing = json!({ "success": false, "code": 404, "error": "not_found", "message": "no such category" });
            return (StatusCode::NOT_FOUND, Json(missing)).into_response();
        }
        _ => json!({}),
    };
    predict_reply(&headers, json!({ "translations": translations }))
}

async fn gamma(Query(query): Query<Vec<(String, String)>>) -> Json<Vec<Value>> {
    let wanted: Vec<String> = values(&query, "condition_ids")
        .iter()
        .map(|id| id.to_lowercase())
        .collect();
    Json(
        gamma_markets()
            .into_iter()
            .filter(|m| wanted.contains(&m["conditionId"].as_str().unwrap().to_lowercase()))
            .collect(),
    )
}

async fn clob_prices(State(venues): State<Arc<Venues>>, Json(body): Json<Vec<Value>>) -> Response {
    venues.price_calls.fetch_add(1, Ordering::SeqCst);
    let failing = venues
        .price_failures
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
            left.checked_sub(1)
        });
    if failing.is_ok() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "upstream hiccup").into_response();
    }
    let mut prices = serde_json::Map::new();
    for entry in &body {
        let token = entry["token_id"].as_str().unwrap();
        let Some((bids, asks)) = poly_book(token) else {
            continue;
        };
        let side = entry["side"].as_str().unwrap();
        let price = if side == "BUY" {
            best(&bids, true)
        } else {
            best(&asks, false)
        }
        .map_or(0.0, |l| l[0]);
        prices.entry(token).or_insert_with(|| json!({}))[side] = json!(price.to_string());
    }
    Json(Value::Object(prices)).into_response()
}

/// A book in the CLOB's shape: strings, with the best level of each side last.
fn clob_book_json(token: &str) -> Option<Value> {
    let (mut bids, mut asks) = poly_book(token)?;
    bids.sort_by(|a, b| a[0].total_cmp(&b[0]));
    asks.sort_by(|a, b| b[0].total_cmp(&a[0]));
    let levels = |side: &[[f64; 2]]| -> Vec<Value> {
        side.iter()
            .map(|l| json!({ "price": l[0].to_string(), "size": l[1].to_string() }))
            .collect()
    };
    Some(
        json!({ "market": "0x", "asset_id": token, "timestamp": "1", "bids": levels(&bids), "asks": levels(&asks) }),
    )
}

async fn clob_books(Json(body): Json<Vec<Value>>) -> Json<Vec<Value>> {
    Json(
        body.iter()
            .filter_map(|entry| clob_book_json(entry["token_id"].as_str().unwrap()))
            .collect(),
    )
}

async fn clob_one_book(Query(query): Query<HashMap<String, String>>) -> Json<Value> {
    Json(clob_book_json(&query["token_id"]).unwrap())
}

async fn clob_history(Query(query): Query<HashMap<String, String>>) -> Json<Value> {
    let from: i64 = query["startTs"].parse().unwrap();
    assert_eq!(query["market"], "a-yes");
    Json(json!({ "history": [{ "t": from + 30, "p": 0.36 }, { "t": from + 90, "p": 0.365 }] }))
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{address}")
}

/// Starts the stand-in venues and returns a configuration pointing at them.
async fn start_venues(key: Option<&str>) -> (Arc<Venues>, Config) {
    static TLS: Once = Once::new();
    TLS.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    let venues = Arc::new(Venues::default());
    let router = Router::new()
        .route("/v1/markets", get(predict_markets))
        .route("/v1/markets/quotes", get(predict_quotes))
        .route("/v1/markets/orderbooks", get(predict_books))
        .route("/v1/markets/{id}/orderbook", get(predict_one_book))
        .route("/v1/markets/{id}/timeseries", get(predict_series))
        .route(
            "/v1/categories/{slug}/translations",
            get(predict_translations),
        )
        .route("/gamma/markets", get(gamma))
        .route("/clob/prices", post(clob_prices))
        .route("/clob/books", post(clob_books))
        .route("/clob/book", get(clob_one_book))
        .route("/clob/prices-history", get(clob_history))
        .route("/v1/orders/matches", get(predict_matches))
        .route("/data/v2/trades", get(poly_trades))
        .with_state(venues.clone());
    let base = serve(router).await;
    let config = Config {
        port: 0,
        // Not a testnet host, so the key is required as on mainnet.
        predict_base: base.clone(),
        predict_api_key: key.map(String::from),
        gamma_base: format!("{base}/gamma"),
        clob_base: format!("{base}/clob"),
        scan_interval: Duration::from_secs(15),
        catalog_interval: Duration::from_secs(900),
        depth_limit: 50,
        depth_interval: Some(Duration::from_secs(60)),
        data_dir: None,
        records_retention: Duration::from_secs(90 * 86_400),
        poly_data_base: format!("{base}/data"),
        commit: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
        repository: Some("someone/spread-radar".to_string()),
        // The tests fetch translations themselves, where they need them.
        translate_titles: true,
    };
    (venues, config)
}

async fn get_json(url: &str) -> (u16, Value) {
    let response = crate::http::client().get(url).send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap())
}

fn close(actual: &Value, expected: f64, tolerance: f64) {
    let actual = actual
        .as_f64()
        .unwrap_or_else(|| panic!("{actual} is not a number"));
    assert!(
        (actual - expected).abs() <= tolerance,
        "{actual} is not within {tolerance} of {expected}"
    );
}

/// What walking pair 1's books should lock in, worked out by hand:
/// YES on Predict at 0.32 (200 offered, 2% fee in shares leaves 196), NO on
/// Polymarket at 0.64 (150 offered) then 0.66 (100 offered), fee 0.01 * p * (1 - p).
fn expected_fill() -> (f64, f64) {
    let yes = 0.32 / 0.98;
    let first = 1.0 - yes - (0.64 + 0.01 * 0.64 * 0.36);
    let second = 1.0 - yes - (0.66 + 0.01 * 0.66 * 0.34);
    // The walk stops there: the next YES level, 0.35, costs more than NO at 0.66 leaves.
    (196.0, 150.0 * first + 46.0 * second)
}

#[tokio::test]
async fn scans_both_venues_and_serves_the_board() {
    let (_venues, config) = start_venues(Some(KEY)).await;
    let app = App::new(config);
    app.run_once().await.unwrap();

    // Five open markets, three linked and open for taking, two with an open twin.
    let catalog = app.catalog().unwrap();
    assert!(catalog.complete);
    assert_eq!(
        (catalog.predict_open, catalog.linked, catalog.pairs.len()),
        (5, 2 + 1, 2)
    );
    assert_eq!(
        catalog.pairs.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(catalog.pairs[0].poly_token, "a-yes");
    // The one open market Predict does not link anywhere is kept on its own.
    assert_eq!(
        catalog.solos.iter().map(|s| s.id).collect::<Vec<_>>(),
        vec![3]
    );

    let snapshot = app.snapshot().unwrap();
    let (shares, profit) = expected_fill();
    assert_eq!(
        (
            snapshot.totals.pairs,
            snapshot.totals.two_sided,
            snapshot.totals.arbs
        ),
        (2, 2, 1)
    );
    let depth = snapshot.states[0].depth.unwrap();
    assert_eq!(depth.dir, Direction::PredictYes);
    assert!((depth.fill.shares - shares).abs() < 1e-9 && (depth.fill.profit - profit).abs() < 1e-9);
    assert!(snapshot.states[1].depth.is_none());
    assert!(snapshot.states[1].edge.unwrap().net < 0.0);
    assert_eq!(
        (snapshot.solo_tops[0].bid, snapshot.solo_tops[0].ask),
        (Some(0.12), Some(0.15))
    );

    let api = serve(crate::api::router(app.clone())).await;
    let (_, status) = get_json(&format!("{api}/api/status")).await;
    assert_eq!(
        (status["state"].as_str(), status["network"].as_str()),
        (Some("ok"), Some("mainnet"))
    );
    assert_eq!(status["totals"]["arbs"], 1);
    assert_eq!(
        (
            status["catalog"]["pairs"].as_u64(),
            status["catalog"]["solos"].as_u64()
        ),
        (Some(2), Some(1))
    );
    assert_eq!(status["translations"]["markets"], 0);

    // The board: best opportunity first, with its depth and one chart point per pair.
    let (_, board) = get_json(&format!("{api}/api/pairs?points=1")).await;
    assert_eq!(
        (
            board["total"].as_u64(),
            board["rows"].as_array().unwrap().len()
        ),
        (Some(2), 2)
    );
    let row = &board["rows"][0];
    assert_eq!(
        (row["id"].as_u64(), row["group"].as_str()),
        (Some(1), Some("economics"))
    );
    assert_eq!(row["edge"]["dir"], "predict_yes");
    assert_eq!(
        (
            row["edge"]["yes_price"].as_f64(),
            row["edge"]["no_price"].as_f64()
        ),
        (Some(0.32), Some(0.64))
    );
    close(&row["depth"]["shares"], shares, 0.005);
    close(&row["depth"]["profit"], profit, 0.005);
    close(&row["gap"], 0.31 - 0.365, 1e-6);
    assert_eq!(row["predict"]["url"], "https://predict.fun/market/slug-1");
    assert_eq!(
        row["poly"]["url"],
        "https://polymarket.com/event/first-event/first"
    );
    assert_eq!(board["rows"][1]["depth"], Value::Null);
    assert_eq!(board["points"].as_array().unwrap().len(), 2);
    assert_eq!(board["summary"]["arbs"], 1);

    // Filters and sorting.
    let total = async |query: &str| {
        get_json(&format!("{api}/api/pairs?{query}")).await.1["total"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(total("q=second+thing").await, 1);
    assert_eq!(total("q=nothing-like-this").await, 0);
    // A pasted link finds what it leads to: Predict's page of the event, or
    // Polymarket's page of the event or of the one market.
    assert_eq!(total("q=https://predict.fun/zh-cn/market/slug-1").await, 1);
    assert_eq!(total("q=polymarket.com/event/first-event").await, 1);
    assert_eq!(
        total("q=https://polymarket.com/event/first-event/first?tid=1").await,
        1
    );
    assert_eq!(total("q=https://polymarket.com/market/second").await, 1);
    assert_eq!(total("q=https://predict.fun/market/slug-9").await, 0);
    assert_eq!(total("q=https://predict.fun/market/slug-1+second").await, 0);
    // The third market is only on Predict. Its link finds no pair, but the answer
    // says that the other list has it, and the other way round.
    let found = async |list: &str, query: &str| {
        let (_, body) = get_json(&format!("{api}/api/{list}?{query}")).await;
        (body["total"].as_u64().unwrap(), body["elsewhere"].as_u64())
    };
    assert_eq!(
        found("pairs", "q=predict.fun/market/slug-3").await,
        (0, Some(1))
    );
    assert_eq!(
        found("solo", "q=predict.fun/market/slug-3").await,
        (1, Some(0))
    );
    assert_eq!(found("solo", "q=first").await, (0, Some(1)));
    // Without a search there is nowhere to point.
    assert_eq!(found("pairs", "").await, (2, Some(0)));
    // A search says what it found before the other filters had their say: here the
    // second market, which hiding single fixtures then keeps off the list.
    let (_, kept_out) = get_json(&format!("{api}/api/pairs?q=second&matches=none")).await;
    assert_eq!(
        (kept_out["total"].as_u64(), kept_out["found"].as_u64()),
        (Some(0), Some(1))
    );
    let (_, plain) = get_json(&format!("{api}/api/pairs")).await;
    assert_eq!(plain["found"], Value::Null);
    let (_, solo) = get_json(&format!("{api}/api/solo?q=predict&min_predict_volume=1000")).await;
    assert_eq!(
        (solo["total"].as_u64(), solo["found"].as_u64()),
        (Some(0), Some(1))
    );
    assert_eq!(total("crossed=1").await, 1);
    assert_eq!(total("groups=sports").await, 1);
    assert_eq!(total("groups=sports,economics").await, 2);
    assert_eq!(total("min_profit=100").await, 0);
    assert_eq!(total("min_profit=&max_days=abc").await, 2);
    assert_eq!(total("min_poly_liquidity=6000").await, 1);
    // Time left: both end years from now; no bound keeps both, an impossible one neither.
    assert_eq!(total("min_days=30").await, 2);
    assert_eq!(total("min_days=100000").await, 0);
    assert_eq!(total("max_days=1").await, 0);
    // Fixtures: the second pair is a match that kicked off in 2020.
    assert_eq!(total("matches=all").await, 2);
    assert_eq!(total("matches=pregame").await, 1);
    assert_eq!(total("matches=none").await, 1);
    assert_eq!(
        (
            board["rows"][0]["match"].as_bool(),
            board["rows"][1]["match"].as_bool()
        ),
        (Some(false), Some(true))
    );
    assert_eq!(board["rows"][1]["in_play"], true);
    let (_, by_days) = get_json(&format!("{api}/api/pairs?sort=days&order=asc")).await;
    assert_eq!(by_days["rows"][0]["id"], 2);
    let (_, paged) = get_json(&format!("{api}/api/pairs?limit=1&offset=1")).await;
    assert_eq!(
        (
            paged["rows"].as_array().unwrap().len(),
            paged["rows"][0]["id"].as_u64()
        ),
        (1, Some(2))
    );

    // Detail: live books, both directions, and each leg level by level.
    let (code, detail) = get_json(&format!("{api}/api/pairs/1")).await;
    assert_eq!(code, 200);
    assert_eq!(detail["books"]["predict"]["asks"][0], json!([0.32, 200.0]));
    assert_eq!(detail["books"]["poly"]["bids"][0], json!([0.36, 150.0]));
    let [forward, backward] = detail["directions"].as_array().unwrap().as_slice() else {
        panic!("two directions")
    };
    assert_eq!(
        (forward["dir"].as_str(), backward["dir"].as_str()),
        (Some("predict_yes"), Some("poly_yes"))
    );
    close(&forward["fill"]["profit"], profit, 0.005);
    close(&forward["yes_leg"][0][1], 0.32 / 0.98, 1e-6);
    close(&forward["yes_leg"][0][2], 196.0, 1e-6);
    close(&forward["no_leg"][0][0], 0.64, 1e-9);
    assert_eq!(backward["fill"]["shares"].as_f64(), Some(0.0));
    assert!(backward["net"].as_f64().unwrap() < 0.0);
    assert_eq!(detail["info"]["poly_fee_rate"].as_f64(), Some(0.01));
    assert_eq!(detail["history"].as_array().unwrap().len(), 1);

    let (code, missing) = get_json(&format!("{api}/api/pairs/999")).await;
    assert_eq!(code, 404);
    assert!(missing["error"].as_str().unwrap().contains("999"));

    // Venue price history: Predict's percent is turned into a probability.
    let (_, series) = get_json(&format!("{api}/api/pairs/1/series?range=1w")).await;
    assert_eq!(series["range"], "1w");
    assert_eq!(series["predict"][1][1].as_f64(), Some(0.32));
    assert_eq!(series["poly"][0][1].as_f64(), Some(0.36));

    let (_, titles) = get_json(&format!("{api}/api/titles")).await;
    assert_eq!(titles["titles"]["2"], "Will the second thing happen?");

    // Predict-only markets: a list, a live book and Predict's own history.
    let (_, solo) = get_json(&format!("{api}/api/solo")).await;
    assert_eq!(
        (solo["total"].as_u64(), solo["rows"][0]["id"].as_u64()),
        (Some(1), Some(3))
    );
    assert_eq!(solo["rows"][0]["title"], "Only on Predict");
    assert_eq!(solo["rows"][0]["predict"]["bid"].as_f64(), Some(0.12));
    close(&solo["rows"][0]["width"], 0.03, 1e-9);
    assert_eq!(
        (
            solo["summary"]["matching"].as_u64(),
            solo["summary"]["two_sided"].as_u64()
        ),
        (Some(1), Some(1))
    );
    let solo_total = async |query: &str| {
        get_json(&format!("{api}/api/solo?{query}")).await.1["total"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(solo_total("q=predict").await, 1);
    assert_eq!(solo_total("q=polymarket").await, 0);
    assert_eq!(solo_total("max_width=0.01").await, 0);
    assert_eq!(solo_total("min_predict_volume=1000").await, 0);
    let (code, book) = get_json(&format!("{api}/api/solo/3")).await;
    assert_eq!(code, 200);
    assert_eq!(book["book"]["bids"], json!([[0.12, 60.0], [0.1, 40.0]]));
    assert_eq!(book["market"]["predict"]["ask"].as_f64(), Some(0.15));
    // A pair is not a Predict-only market, and the other way round.
    assert_eq!(get_json(&format!("{api}/api/solo/1")).await.0, 404);
    assert_eq!(get_json(&format!("{api}/api/pairs/3")).await.0, 404);
    let (_, series) = get_json(&format!("{api}/api/solo/3/series")).await;
    assert_eq!(
        (
            series["range"].as_str(),
            series["predict"].as_array().unwrap().len()
        ),
        (Some("1d"), 2)
    );

    // The dashboard's own files.
    let http = crate::http::client();
    let page = http.get(&api).send().await.unwrap();
    assert!(
        page.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    assert!(
        page.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("script-src 'self'")
    );
    assert_eq!(page.headers()["x-content-type-options"], "nosniff");
    let html = page.text().await.unwrap();
    assert!(html.contains("价差雷达"));
    // The policy forbids inline scripts, so the page must not carry any.
    assert!(!html.contains("<script>"));
    for file in [
        "app.js",
        "charts.js",
        "detail.js",
        "labels.js",
        "util.js",
        "theme.js",
        "trace.js",
        "app.css",
    ] {
        let asset = http
            .get(format!("{api}/assets/{file}"))
            .send()
            .await
            .unwrap();
        assert_eq!(asset.status(), 200, "{file}");
        let etag = asset.headers()["etag"].clone();
        let again = http
            .get(format!("{api}/assets/{file}"))
            .header("if-none-match", etag)
            .send()
            .await
            .unwrap();
        assert_eq!(again.status(), 304, "{file}");
    }
    assert_eq!(
        http.get(format!("{api}/assets/secret.txt"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        http.get(format!("{api}/healthz"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "ok"
    );
}

#[tokio::test]
async fn chinese_titles_are_fetched_served_and_searchable() {
    let (_venues, config) = start_venues(Some(KEY)).await;
    let app = App::new(config);
    app.run_once().await.unwrap();
    let api = serve(crate::api::router(app.clone())).await;

    // Nothing is translated yet. Asking for Chinese puts what was shown at the front
    // of the queue, and says how many titles are on their way.
    let (_, board) = get_json(&format!("{api}/api/pairs?lang=zh")).await;
    assert_eq!(board["rows"][0]["title_zh"], Value::Null);
    assert_eq!(board["titles_pending"], 2);
    assert_eq!(app.translations().waiting(), ["slug-2", "slug-1"]);
    let catalog = app.catalog().unwrap();
    let backlog = |now| crate::translate::backlog(&catalog, &app.translations(), now);
    // Lasting questions first, then Predict-only ones, then single fixtures.
    assert_eq!(backlog(Instant::now()), ["slug-1", "slug-3", "slug-2"]);
    // Without the language, nothing is queued.
    get_json(&format!("{api}/api/solo")).await;
    assert_eq!(app.translations().waiting().len(), 2);
    get_json(&format!("{api}/api/solo?lang=zh")).await;
    assert_eq!(app.translations().waiting()[0], "slug-3");

    // One category has a translation, one has none, one is unknown to Predict.
    for slug in ["slug-1", "slug-2", "slug-404"] {
        crate::translate::fetch(&app, slug).await.unwrap();
    }
    assert_eq!(app.translations().len(), 1);

    let (_, board) = get_json(&format!("{api}/api/pairs?lang=zh")).await;
    let row = &board["rows"][0];
    assert_eq!(
        (row["title"].as_str(), row["title_zh"].as_str()),
        (
            Some("Will the first thing happen?"),
            Some("第一件事会发生吗？")
        )
    );
    assert_eq!(row["outcomes_zh"], json!(["是", "否"]));
    assert_eq!(board["rows"][1]["title_zh"], Value::Null);
    // The second market has no translation to wait for: Predict was asked a moment
    // ago and had none. Its category is not queued again until some time has passed.
    assert_eq!(board["titles_pending"], 0);
    assert_eq!(app.translations().waiting(), ["slug-3"]);
    assert_eq!(backlog(Instant::now()), ["slug-3"]);
    let later = Instant::now() + Duration::from_secs(15 * 60);
    assert_eq!(backlog(later), ["slug-3", "slug-2"]);

    // Search finds a market by either wording.
    let total = async |query: &str| {
        get_json(&format!("{api}/api/pairs?{query}")).await.1["total"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(total("q=%E7%AC%AC%E4%B8%80").await, 1);
    assert_eq!(total("q=first").await, 1);
    assert_eq!(total("q=%E7%AC%AC%E4%BA%8C").await, 0);
    // And by the title of the event it belongs to, typed with the spaces Predict
    // puts around numbers ("2028 年大事件") or without them, or by the event's slug.
    assert_eq!(total("q=2028%E5%B9%B4%E5%A4%A7%E4%BA%8B%E4%BB%B6").await, 1);
    assert_eq!(
        total("q=2028+%E5%B9%B4%E5%A4%A7%E4%BA%8B%E4%BB%B6").await,
        1
    );
    assert_eq!(total("q=slug-1").await, 1);
    assert_eq!(total("q=2029%E5%B9%B4%E5%A4%A7%E4%BA%8B%E4%BB%B6").await, 0);

    let (_, zh) = get_json(&format!("{api}/api/titles?lang=zh")).await;
    assert_eq!(
        (zh["titles"]["1"].as_str(), zh["titles"]["2"].as_str()),
        (
            Some("第一件事会发生吗？"),
            Some("Will the second thing happen?")
        )
    );
    assert_eq!(zh["translated"], 1);
    let (_, en) = get_json(&format!("{api}/api/titles")).await;
    assert_eq!(en["titles"]["1"], "Will the first thing happen?");

    let (_, detail) = get_json(&format!("{api}/api/pairs/1")).await;
    assert_eq!(detail["pair"]["title_zh"], "第一件事会发生吗？");
    let (_, status) = get_json(&format!("{api}/api/status")).await;
    assert_eq!(status["translations"]["markets"], 1);
}

#[tokio::test]
async fn predict_points_can_be_filtered_and_summed() {
    let (_venues, config) = start_venues(Some(KEY)).await;
    let app = App::new(config);
    app.run_once().await.unwrap();
    let api = serve(crate::api::router(app.clone())).await;
    let terms = |rate: f64, max_spread: f64, counting: bool| json!({ "rate": rate, "ends": REWARDS_END_SECS, "max_spread": max_spread, "min_shares": 100.0, "counting": counting });

    // Of the two pairs, the second has a reward period running, and a book tight enough to earn.
    let (_, board) = get_json(&format!("{api}/api/pairs?sort=reward")).await;
    let ids: Vec<u64> = board["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_u64().unwrap())
        .collect();
    assert_eq!(ids, [2, 1]);
    assert_eq!(board["rows"][0]["reward"], terms(50.0, 0.06, true));
    assert_eq!(board["rows"][1]["reward"], Value::Null);
    // The period after the running one is announced too.
    assert_eq!(
        board["rows"][0]["reward_next"],
        json!({ "rate": 500.0, "starts": REWARDS_END_SECS, "ends": REWARDS_END_SECS + 86_400 })
    );
    assert_eq!(board["rows"][1]["reward_next"], Value::Null);
    let summary = &board["summary"];
    assert_eq!(
        (
            summary["rewarded"].as_u64(),
            summary["reward_rate"].as_f64(),
            summary["hidden_matches"].as_u64()
        ),
        (Some(1), Some(50.0), Some(0))
    );

    let pairs = async |query: &str| get_json(&format!("{api}/api/pairs?{query}")).await.1;
    let only = pairs("rewarded=1").await;
    assert_eq!(
        (only["total"].as_u64(), only["rows"][0]["id"].as_u64()),
        (Some(1), Some(2))
    );
    assert_eq!(pairs("min_reward=50").await["total"], 1);
    assert_eq!(pairs("min_reward=51").await["total"], 0);
    // The rewarded pair is a single fixture. Hiding fixtures says how many it hid.
    let hidden = pairs("rewarded=1&matches=none").await;
    assert_eq!(
        (
            hidden["total"].as_u64(),
            hidden["summary"]["hidden_matches"].as_u64()
        ),
        (Some(0), Some(1))
    );
    // Without the reward filter, only what the other filters let through is counted as hidden.
    assert_eq!(
        pairs("matches=none&q=first").await["summary"]["hidden_matches"],
        0
    );

    // The Predict-only market pays more, but its book is wider than its rewards allow.
    let solos = async |query: &str| get_json(&format!("{api}/api/solo?{query}")).await.1;
    let solo = solos("rewarded=1").await;
    assert_eq!(solo["total"], 1);
    assert_eq!(solo["rows"][0]["reward"], terms(300.0, 0.02, false));
    assert_eq!(
        (
            solo["summary"]["rewarded"].as_u64(),
            solo["summary"]["reward_rate"].as_f64()
        ),
        (Some(1), Some(300.0))
    );
    assert_eq!(solos("min_reward=300").await["total"], 1);
    assert_eq!(solos("min_reward=301").await["total"], 0);

    // The detail views carry the same terms.
    let (_, detail) = get_json(&format!("{api}/api/pairs/2")).await;
    assert_eq!(detail["pair"]["reward"], terms(50.0, 0.06, true));
    let (_, detail) = get_json(&format!("{api}/api/solo/3")).await;
    assert_eq!(detail["market"]["reward"], terms(300.0, 0.02, false));
    assert_eq!(detail["market"]["reward_next"]["rate"], 3000.0);
    let (_, detail) = get_json(&format!("{api}/api/pairs/1")).await;
    assert_eq!(detail["pair"]["reward"], Value::Null);
}

#[tokio::test]
async fn quotes_for_a_size_look_past_small_orders() {
    let (_venues, config) = start_venues(Some(KEY)).await;
    let app = App::new(config);
    app.run_once().await.unwrap();
    let api = serve(crate::api::router(app.clone())).await;
    let pairs = async |query: &str| {
        get_json(&format!(
            "{api}/api/pairs?sort=predict_volume&order=asc&{query}"
        ))
        .await
        .1
    };
    let (_, status) = get_json(&format!("{api}/api/status")).await;
    // The scan kept the books of the pair that crossed; nothing else has been read yet.
    assert_eq!(status["depth"]["books"], 1);
    assert_eq!(status["depth"]["interval_secs"], 60);
    // Which build is answering, and since when.
    assert_eq!(
        status["build"]["commit"],
        "0123456789abcdef0123456789abcdef01234567"
    );
    assert_eq!(status["build"]["repository"], "someone/spread-radar");
    assert!(status["build"]["started_at"].as_i64().unwrap() <= status["now"].as_i64().unwrap());

    // As scanned: the first pair crosses at the top of both books for 196 shares.
    let plain = pairs("").await;
    let first = &plain["rows"][0];
    assert_eq!(
        (first["id"].as_u64(), plain["min_shares"].clone()),
        (Some(1), Value::Null)
    );
    assert_eq!(first["predict"]["ask"].as_f64(), Some(0.32));
    assert_eq!(first["predict"]["top"], Value::Null);
    close(&first["depth"]["shares"], 196.0, 1e-6);

    // A hundred shares are there at the top of every book: nothing changes.
    let hundred = pairs("min_shares=100").await;
    assert_eq!(hundred["min_shares"].as_f64(), Some(100.0));
    let first = &hundred["rows"][0];
    assert_eq!(
        (
            first["predict"]["ask"].as_f64(),
            first["poly"]["bid"].as_f64()
        ),
        (Some(0.32), Some(0.36))
    );
    assert_eq!(
        (
            first["predict"]["top"].clone(),
            first["poly"]["top"].clone()
        ),
        (Value::Null, Value::Null)
    );
    assert!(first["depth"].is_object() && first["edge"]["net"].as_f64().unwrap() > 0.0);
    assert_eq!(hundred["summary"]["arbs"], 1);

    // 250 are not. On Predict the offer of 200 at 32 cents is passed over for the
    // one behind it; on Polymarket 250 can only be sold down to 34. At those
    // prices nothing crosses, and what crossed was too small to count.
    let more = pairs("min_shares=250").await;
    let first = &more["rows"][0];
    assert_eq!(
        (
            first["predict"]["bid"].as_f64(),
            first["predict"]["ask"].as_f64(),
            first["predict"]["ask_size"].as_f64()
        ),
        (Some(0.30), Some(0.35), Some(500.0))
    );
    assert_eq!(
        first["predict"]["top"],
        json!({ "bid": 0.30, "bid_size": 500.0, "ask": 0.32, "ask_size": 200.0 })
    );
    assert_eq!(
        (
            first["poly"]["bid"].as_f64(),
            first["poly"]["bid_size"].as_f64(),
            first["poly"]["ask"].as_f64()
        ),
        (Some(0.34), Some(250.0), Some(0.37))
    );
    assert_eq!(first["poly"]["top"]["bid"].as_f64(), Some(0.36));
    assert!(first["edge"]["net"].as_f64().unwrap() < 0.0);
    assert_eq!(first["depth"], Value::Null);
    assert_eq!(
        (
            more["summary"]["arbs"].as_u64(),
            more["summary"]["crossed"].as_u64()
        ),
        (Some(0), Some(0))
    );
    assert_eq!(pairs("min_shares=250&crossed=1").await["total"], 0);
    assert_eq!(pairs("crossed=1").await["total"], 1);
    // The first pair's mids are 31c and 36.5c apart, which binary makes 0.054999…:
    // a bound of 5.5c still lets it through.
    assert_eq!(pairs("min_gap=0.055").await["total"], 1);
    // The break-even prices of a maker follow: hedging 250 shares means selling down to 34.
    assert!(
        first["hedge"]["bid_max"].as_f64().unwrap()
            < plain["rows"][0]["hedge"]["bid_max"].as_f64().unwrap()
    );

    // The second pair did not cross, so its Polymarket book has not been read:
    // prices without sizes cannot vouch for any number of shares.
    let second = &pairs("min_shares=50").await["rows"][1];
    assert_eq!(
        (second["id"].as_u64(), second["predict"]["bid"].as_f64()),
        (Some(2), Some(0.50))
    );
    assert_eq!(
        (second["poly"]["bid"].clone(), second["poly"]["ask"].clone()),
        (Value::Null, Value::Null)
    );

    // A sweep reads every book, and the quotes follow.
    crate::depth::sweep_once(&app).await;
    let (_, status) = get_json(&format!("{api}/api/status")).await;
    assert_eq!(status["depth"]["books"], 3);
    let second = &pairs("min_shares=50").await["rows"][1];
    assert_eq!(
        (
            second["poly"]["bid"].as_f64(),
            second["poly"]["ask"].as_f64()
        ),
        (Some(0.50), Some(0.51))
    );
    // More than a book holds has no quote on that side, and so no two-sided market.
    let deep = pairs("min_shares=1000").await;
    assert_eq!(
        (
            deep["rows"][0]["predict"]["bid"].clone(),
            deep["rows"][0]["predict"]["ask"].clone()
        ),
        (Value::Null, Value::Null)
    );
    assert_eq!(pairs("min_shares=1000&two_sided=1").await["total"], 0);
    assert_eq!(pairs("two_sided=1").await["total"], 2);

    // The market only Predict lists: 80 shares can be sold through two bids, but only 70 are offered.
    let (_, solo) = get_json(&format!("{api}/api/solo?min_shares=80")).await;
    let row = &solo["rows"][0];
    assert_eq!(
        (
            row["predict"]["bid"].as_f64(),
            row["predict"]["bid_size"].as_f64(),
            row["predict"]["ask"].clone(),
            row["width"].clone()
        ),
        (Some(0.10), Some(100.0), Value::Null, Value::Null)
    );
    assert_eq!(
        row["predict"]["top"],
        json!({ "bid": 0.12, "bid_size": 60.0, "ask": 0.15, "ask_size": 70.0 })
    );
    // Rewards are judged on the book as it stands, which is three cents wide.
    assert_eq!(row["reward"]["counting"], false);
    assert_eq!(solo["min_shares"].as_f64(), Some(80.0));

    // The detail views quote their live books for the same size.
    let (_, detail) = get_json(&format!("{api}/api/pairs/1?min_shares=250")).await;
    assert_eq!(detail["pair"]["predict"]["ask"].as_f64(), Some(0.35));
    assert_eq!(detail["pair"]["depth"], Value::Null);
    // ...while still showing everything the books hold.
    assert_eq!(detail["books"]["predict"]["asks"][0], json!([0.32, 200.0]));
    let (_, detail) = get_json(&format!("{api}/api/pairs/1")).await;
    assert!(detail["pair"]["depth"].is_object());
    let (_, detail) = get_json(&format!("{api}/api/solo/3?min_shares=80")).await;
    assert_eq!(detail["market"]["predict"]["bid"].as_f64(), Some(0.10));
    // Nonsense for a size asks for nothing.
    assert_eq!(pairs("min_shares=-5").await["min_shares"], Value::Null);
    assert_eq!(
        pairs("min_shares=abc").await["rows"][0]["predict"]["ask"].as_f64(),
        Some(0.32)
    );
}

#[tokio::test]
async fn outcomes_cheaper_on_predict_are_listed_for_buying_outright() {
    let (_venues, config) = start_venues(Some(KEY)).await;
    let app = App::new(config);
    app.run_once().await.unwrap();
    let api = serve(crate::api::router(app.clone())).await;
    let buys = async |query: &str| get_json(&format!("{api}/api/buys?{query}")).await.1;

    // The first pair's YES is offered at 32 cents on Predict, 32.65 a share kept
    // after the fee; Polymarket offers it at 37. Its NO costs 70.6 on Predict and
    // 64 on Polymarket: dearer, so not listed. The second pair is dearer either way.
    let plain = buys("").await;
    assert_eq!(
        (plain["total"].as_u64(), plain["listed"].as_u64()),
        (Some(1), Some(1))
    );
    assert_eq!(
        (plain["budget"].as_f64(), plain["anchor"].as_str()),
        (Some(100.0), Some("ask"))
    );
    let row = &plain["rows"][0];
    assert_eq!(
        (row["id"].as_u64(), row["outcome"].as_str()),
        (Some(1), Some("first"))
    );
    assert_eq!(row["outcomes"]["predict"], json!(["Yes", "No"]));
    assert_eq!(
        (
            row["predict"]["ask"].as_f64(),
            row["predict"]["bid"].as_f64()
        ),
        (Some(0.32), Some(0.30))
    );
    assert_eq!(
        (row["poly"]["bid"].as_f64(), row["poly"]["ask"].as_f64()),
        (Some(0.36), Some(0.37))
    );
    assert_eq!(row["fee_known"], true);
    // $100 takes all 196 shares kept at 32c ($64), then $36 worth at 35c.
    let quote = &row["quote"];
    assert_eq!(quote["best"].as_f64(), Some(0.32));
    close(&quote["best_unit"], 0.32 / 0.98, 1e-6);
    close(&quote["cost"], 100.0, 1e-6);
    close(&quote["shares"], 196.0 + 36.0 / (0.35 / 0.98), 0.01);
    let avg = 100.0 / (196.0 + 36.0 / (0.35 / 0.98));
    close(&quote["avg"], avg, 1e-6);
    assert_eq!(
        (
            quote["levels"].as_u64(),
            quote["worst"].as_f64(),
            quote["filled"].as_bool()
        ),
        (Some(2), Some(0.35), Some(true))
    );
    close(&quote["reference"], 0.37, 1e-9);
    close(&quote["discount"], 0.37 - avg, 1e-5);
    close(&quote["roi"], (0.37 - avg) / avg, 1e-5);
    // Every share in the book costs less than 37c kept: all of it could be had.
    close(&quote["room"]["cost"], 0.32 * 200.0 + 0.35 * 300.0, 0.01);
    // The scan read this pair's full books, since it crosses.
    assert_eq!(row["depth_at"], plain["at"]);
    let summary = &plain["summary"];
    assert_eq!(
        (
            summary["matching"].as_u64(),
            summary["short"].as_u64(),
            summary["hidden_by_index"].as_u64()
        ),
        (Some(1), Some(0), Some(0))
    );
    close(&summary["best_discount"], 0.37 - avg, 1e-5);

    // Without a budget only the best offer counts.
    let top = buys("budget=0").await;
    assert_eq!(top["budget"], Value::Null);
    close(
        &top["rows"][0]["quote"]["discount"],
        0.37 - 0.32 / 0.98,
        1e-5,
    );
    close(&top["rows"][0]["quote"]["shares"], 196.0, 1e-6);
    // Measured against Polymarket's mid price or its bid, the discount shrinks.
    close(
        &buys("anchor=mid").await["rows"][0]["quote"]["discount"],
        0.365 - avg,
        1e-5,
    );
    close(
        &buys("anchor=bid").await["rows"][0]["quote"]["discount"],
        0.36 - avg,
        1e-5,
    );
    // Polymarket's prices for a size are averages: 250 shares sold there fetch
    // 35.2c each, 150 at 36c and 100 at 34c (the last of them going for 34c).
    close(
        &buys("anchor=bid&min_shares=250").await["rows"][0]["quote"]["reference"],
        0.352,
        1e-9,
    );
    assert_eq!(buys("outcome=second").await["total"], 0);
    assert_eq!(buys("outcome=first").await["total"], 1);

    // A least discount of 4c rules out the $100 buy but not the best offer alone,
    // and only the shares at 32c are that far under 37c.
    let none = buys("min_discount=0.04").await;
    assert_eq!(none["total"], 0);
    // With nothing listed, the closest call is named: the best offer clears 4c,
    // the $100 average does not.
    let nearest = &none["nearest"];
    assert_eq!(
        (nearest["id"].as_u64(), nearest["outcome"].as_str()),
        (Some(1), Some("first"))
    );
    close(&nearest["quote"]["discount"], 0.37 - avg, 1e-5);
    assert_eq!(plain["nearest"], Value::Null);
    let deep = buys("min_discount=0.04&budget=0").await;
    close(&deep["rows"][0]["quote"]["room"]["cost"], 64.0, 0.01);
    // Below zero to see what nearly pays: the second pair, a fixture, both ways.
    // Its Predict book has not been read past the top, so $100 is not spent.
    let near = buys("min_discount=-0.02").await;
    assert_eq!(near["total"], 3);
    let second: Vec<&Value> = near["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["id"] == 2)
        .collect();
    assert_eq!(second.len(), 2);
    assert!(
        second.iter().all(|r| r["quote"]["filled"] == false
            && r["depth_at"].is_null()
            && r["match"] == true)
    );
    assert_eq!(near["summary"]["short"], 2);
    assert_eq!(
        buys("min_discount=-0.02&matches=none").await["summary"]["hidden_matches"],
        2
    );
    assert_eq!(buys("min_discount=-0.02&outcome=second").await["total"], 1);

    // The maker and gap views have figures of their own.
    let (_, board) = get_json(&format!("{api}/api/pairs")).await;
    let figures = &board["summary"];
    let matching = figures["matching"].as_u64().unwrap();
    let leaning =
        figures["predict_above"].as_u64().unwrap() + figures["predict_below"].as_u64().unwrap();
    assert!(matching > 0 && leaning <= matching);
    assert!(figures["best_gap"].is_f64() && figures["predict_volume"].is_f64());
    assert!(figures["makers"].as_u64().unwrap() <= matching);

    // The other bounds.
    assert_eq!(buys("max_poly_width=0.005").await["total"], 0);
    // Polymarket's spread is 37 - 36, which comes out a hair over 0.01 in binary.
    assert_eq!(buys("max_poly_width=0.01").await["total"], 1);
    assert_eq!(buys("min_room=170").await["total"], 0);
    assert_eq!(buys("min_room=150").await["total"], 1);
    assert_eq!(buys("max_price=0.3").await["total"], 0);
    assert_eq!(buys("min_price=0.3&max_price=0.4").await["total"], 1);
    assert_eq!(buys("min_poly_volume=1000").await["total"], 0);
    assert_eq!(buys("min_apy=10").await["total"], 0);
    assert_eq!(buys("max_days=30").await["total"], 0);
    let found = buys("q=first").await;
    assert_eq!(
        (found["found"].as_u64(), found["listed"].as_u64()),
        (Some(1), Some(1))
    );
    let sorted = buys("min_discount=-0.02&sort=avg&order=asc").await;
    let avgs: Vec<f64> = sorted["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["quote"]["avg"].as_f64().unwrap())
        .collect();
    assert!(avgs.windows(2).all(|w| w[0] <= w[1]), "{avgs:?}");

    // A sweep reads the second pair's books too: its NO is now walked past the top.
    crate::depth::sweep_once(&app).await;
    let near = buys("min_discount=-0.02&outcome=second").await;
    assert!(near["rows"][0]["depth_at"].is_i64());

    // The pair's own page prices both outcomes from its live books, for the same
    // budget and measure, with each outcome's ladder to price any other budget.
    let (_, detail) = get_json(&format!("{api}/api/pairs/1?budget=100&anchor=ask")).await;
    let buy = &detail["buy"];
    assert_eq!(
        (
            buy["anchor"].as_str(),
            buy["budget"].as_f64(),
            buy["fee_known"].as_bool()
        ),
        (Some("ask"), Some(100.0), Some(true))
    );
    let yes = &buy["outcomes"][0];
    assert_eq!(yes["outcome"], "first");
    close(&yes["quote"]["discount"], 0.37 - avg, 1e-5);
    assert_eq!(yes["ladder"][0], json!([0.32, 0.326531, 196.0]));
    assert_eq!(
        (yes["poly"]["bid"].as_f64(), yes["poly"]["ask"].as_f64()),
        (Some(0.36), Some(0.37))
    );
    let no = &buy["outcomes"][1];
    assert_eq!(
        (no["outcome"].as_str(), no["poly"]["ask"].as_f64()),
        (Some("second"), Some(0.64))
    );
    // For a size, the same average as the list goes by.
    let (_, sized) = get_json(&format!("{api}/api/pairs/1?min_shares=250&anchor=bid")).await;
    close(&sized["buy"]["outcomes"][0]["poly"]["bid"], 0.352, 1e-9);
    assert!(no["quote"]["discount"].as_f64().unwrap() < 0.0);
    // When the books were read, for the page to say how old its prices are.
    assert!(detail["at"].as_i64().unwrap() <= detail["now"].as_i64().unwrap());
    assert_eq!(detail["info"]["predict_fee_known"], true);
    // The books are kept a moment; what is made of them follows each request.
    // A size just under and just over the 200 offered at 32c are told apart.
    let (_, under) = get_json(&format!("{api}/api/pairs/1?min_shares=199.9")).await;
    let (_, over) = get_json(&format!("{api}/api/pairs/1?min_shares=200.1")).await;
    assert_eq!(
        (
            under["pair"]["predict"]["ask"].as_f64(),
            over["pair"]["predict"]["ask"].as_f64()
        ),
        (Some(0.32), Some(0.35))
    );
}

#[tokio::test]
async fn a_wallet_is_traced_against_the_records() {
    let (venues, config) = start_venues(Some(KEY)).await;
    let app = App::new(config);
    // One scan: the first pair crosses, so an opportunity goes on record.
    app.run_once().await.unwrap();
    let api = serve(crate::api::router(app.clone())).await;

    let (_, status) = get_json(&format!("{api}/api/status")).await;
    let records = &status["records"];
    assert_eq!(
        (
            records["persistent"].as_bool(),
            records["episodes"].as_u64()
        ),
        (Some(false), Some(1))
    );
    assert_eq!(records["problem"], Value::Null);
    assert!(records["since"].as_i64().unwrap() > 0);
    let (_, listed) = get_json(&format!("{api}/api/records")).await;
    let row = &listed["rows"][0];
    assert_eq!(
        (
            row["market_id"].as_u64(),
            row["dir"].as_str(),
            row["on_board"].as_bool()
        ),
        (Some(1), Some("predict_yes"), Some(true))
    );
    assert!(row["best_profit"].as_f64().unwrap() > 0.0);

    // Both wallets, pasted with whatever came along.
    let pasted = format!("predict.fun/profile/{PREDICT_WALLET}, {POLY_WALLET}");
    let url = format!(
        "{api}/api/trace?address={}&days=1&window=5",
        urlencode(&pasted)
    );
    let (code, trace) = get_json(&url).await;
    assert_eq!(code, 200, "{trace}");
    assert_eq!(trace["addresses"].as_array().unwrap().len(), 2);
    // Each wallet on each venue: the Predict one only trades there, the other only on Polymarket.
    let fetched: Vec<(String, String, u64)> = trace["venues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            (
                v["venue"].as_str().unwrap().into(),
                v["address"].as_str().unwrap()[40..].into(),
                v["fills"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        fetched,
        [
            ("predict".into(), "aa".into(), 3),
            ("poly".into(), "aa".into(), 0),
            ("predict".into(), "bb".into(), 0),
            ("poly".into(), "bb".into(), 1)
        ]
    );
    let summary = &trace["summary"];
    assert_eq!(
        (
            summary["markets"].as_u64(),
            summary["recorded"].as_u64(),
            summary["no_data"].as_u64(),
            summary["untracked"].as_u64()
        ),
        (Some(3), Some(1), Some(1), Some(1))
    );
    let market = |id: u64| {
        trace["markets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["market_id"] == id)
            .unwrap()
            .clone()
    };
    // The crossing market: the Predict leg as maker and the Polymarket hedge, both on record, both its direction.
    let first = market(1);
    assert_eq!(
        (first["verdict"].as_str(), first["kind"].as_str()),
        (Some("recorded"), Some("pair"))
    );
    let fills = first["fills"].as_array().unwrap();
    assert_eq!(fills.len(), 2);
    for fill in fills {
        assert_eq!(
            (
                fill["verdict"].as_str(),
                fill["dir"].as_str(),
                fill["dir_match"].as_bool()
            ),
            (Some("recorded"), Some("predict_yes"), Some(true)),
            "{fill}"
        );
    }
    let predict_leg = fills.iter().find(|f| f["venue"] == "predict").unwrap();
    assert_eq!(
        (
            predict_leg["role"].as_str(),
            predict_leg["shares"].as_f64(),
            predict_leg["price"].as_f64()
        ),
        (Some("maker"), Some(200.0), Some(0.32))
    );
    // YES at 32 cents and NO at 64: 96 cents a pair, 190.5 pairs.
    assert_eq!(
        (
            first["buys"]["pair_cost"].as_f64(),
            first["buys"]["matched"].as_f64()
        ),
        (Some(0.96), Some(190.5))
    );
    assert_eq!(first["records"].as_array().unwrap().len(), 1);
    assert_eq!(first["predict_url"], "https://predict.fun/market/slug-1");
    // Two hours ago nobody was looking; the market only on Predict is not one the scanner watches.
    assert_eq!(market(2)["verdict"], "no_data");
    assert_eq!(
        (market(3)["verdict"].as_str(), market(3)["kind"].as_str()),
        (Some("untracked"), Some("solo"))
    );

    // The same lookup again is served from memory.
    let calls = venues.wallet_calls.load(Ordering::SeqCst);
    assert_eq!(calls, 4);
    assert_eq!(get_json(&url).await.1, trace);
    assert_eq!(venues.wallet_calls.load(Ordering::SeqCst), calls);

    // A venue that refuses a wallet says so, without failing the lookup.
    let (code, refused) = get_json(&format!(
        "{api}/api/trace?address=0x00000000000000000000000000000000000000dd"
    ))
    .await;
    assert_eq!(code, 200);
    let poly = refused["venues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["venue"] == "poly")
        .unwrap()
        .clone();
    assert!(
        poly["error"]
            .as_str()
            .unwrap()
            .contains("protocol contract"),
        "{poly}"
    );
    assert_eq!(refused["summary"]["markets"], 0);
    // Without an address there is nothing to look up.
    let (code, failure) = get_json(&format!("{api}/api/trace?address=hello")).await;
    assert_eq!(code, 400);
    assert!(failure["error"].as_str().unwrap().contains("0x"));
}

/// Percent-encodes a query value.
fn urlencode(raw: &str) -> String {
    raw.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

#[tokio::test]
async fn a_rejected_key_is_reported_as_such() {
    let (_venues, config) = start_venues(Some("wrong-key")).await;
    let error = App::new(config).run_once().await.unwrap_err();
    assert!(error.is_refusal_by(predict::VENUE), "{error}");
    assert!(error.to_string().contains("invalid api key"), "{error}");
}

#[tokio::test]
async fn a_failing_upstream_is_retried() {
    let (venues, config) = start_venues(Some(KEY)).await;
    venues.price_failures.store(1, Ordering::SeqCst);
    let app = App::new(config);
    app.run_once().await.unwrap();
    assert_eq!(venues.price_calls.load(Ordering::SeqCst), 2);
    assert_eq!(app.snapshot().unwrap().totals.arbs, 1);
}

#[tokio::test]
async fn without_a_key_nothing_is_scanned_and_the_status_says_why() {
    let (venues, config) = start_venues(None).await;
    let app = App::new(config);
    app.spawn();
    let api = serve(crate::api::router(app.clone())).await;
    let (_, status) = get_json(&format!("{api}/api/status")).await;
    assert_eq!(status["state"], "needs_key");
    assert_eq!(status["catalog"], Value::Null);
    let (_, board) = get_json(&format!("{api}/api/pairs")).await;
    assert_eq!(board["total"], 0);
    let (code, _) = get_json(&format!("{api}/api/pairs/1")).await;
    assert_eq!(code, 503);
    assert_eq!(venues.price_calls.load(Ordering::SeqCst), 0);
}

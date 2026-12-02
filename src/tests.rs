//! End-to-end tests: the scanner and the HTTP API against a local stand-in for
//! both venues, so the whole path is exercised without the network.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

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

/// Predict's listing, two pages: an arbitrage, a fair market, an unlinked one, one
/// that is not open for taking, and one whose Polymarket twin has closed.
fn predict_pages() -> [Vec<Value>; 2] {
    [
        vec![
            predict_market(1, "Will the first thing happen?", Some("0xAAA"), "OPEN"),
            predict_market(2, "Will the second thing happen?", Some("0xbbb"), "OPEN"),
        ],
        vec![
            predict_market(3, "Only on Predict", None, "OPEN"),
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
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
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
        .route("/gamma/markets", get(gamma))
        .route("/clob/prices", post(clob_prices))
        .route("/clob/books", post(clob_books))
        .route("/clob/book", get(clob_one_book))
        .route("/clob/prices-history", get(clob_history))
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

    let api = serve(crate::api::router(app.clone())).await;
    let (_, status) = get_json(&format!("{api}/api/status")).await;
    assert_eq!(
        (status["state"].as_str(), status["network"].as_str()),
        (Some("ok"), Some("mainnet"))
    );
    assert_eq!(status["totals"]["arbs"], 1);
    assert_eq!(status["catalog"]["pairs"], 2);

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
    assert_eq!(total("crossed=1").await, 1);
    assert_eq!(total("groups=sports").await, 1);
    assert_eq!(total("groups=sports,economics").await, 2);
    assert_eq!(total("min_profit=100").await, 0);
    assert_eq!(total("min_profit=&max_days=abc").await, 2);
    assert_eq!(total("min_poly_liquidity=6000").await, 1);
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
    let (_, history) = get_json(&format!("{api}/api/board")).await;
    assert_eq!(history["points"].as_array().unwrap().len(), 1);
    assert_eq!(history["points"][0][1], 1);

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
    for file in ["app.js", "charts.js", "util.js", "theme.js", "app.css"] {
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

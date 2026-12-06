//! Background work: keeps the catalog of matched markets and their prices current.
//!
//! Two loops run side by side. The catalog loop pages through Predict's open
//! markets and looks each linked one up on Polymarket. The price loop reads the
//! top of both books for every pair, then the full books of the pairs that cross.
//! A third, in `translate`, collects Chinese titles, and a fourth, in `depth`,
//! keeps the full order books of everything quoted.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::arb::Top;
use crate::buy;
use crate::config::Config;
use crate::depth::{self, Depths, Venue};
use crate::http::ApiError;
use crate::model::{Catalog, Pair, PairState, Snapshot, Solo};
use crate::polymarket::PolyClient;
use crate::predict::{self, Market, PredictClient};
use crate::records::Records;
use crate::translate::{self, Translations};

/// History is kept at most this long, at one point per minute.
const HISTORY_SPAN_SECS: i64 = 24 * 3600;
const HISTORY_STEP_SECS: i64 = 60;
/// Most pairs whose history is kept; the ones updated longest ago are dropped first.
const HISTORY_MAX_PAIRS: usize = 3000;
/// While the first catalog loads, what has been matched so far is published this often.
const PARTIAL_PUBLISH_PAGES: usize = 8;
/// Pairs whose full books a scan reads besides the crossing ones: those where one
/// outcome costs least on Predict next to Polymarket's price, for the outright-buy list.
const CHEAP_PAIRS: usize = 60;

/// Everything the HTTP handlers and the background loops share.
pub struct App {
    pub cfg: Config,
    pub predict: PredictClient,
    pub poly: PolyClient,
    catalog: RwLock<Option<Arc<Catalog>>>,
    snapshot: RwLock<Option<Arc<Snapshot>>>,
    health: Mutex<Health>,
    history: Mutex<History>,
    translations: RwLock<Translations>,
    depths: RwLock<Depths>,
    /// Wakes the price loop when a complete catalog has just been published.
    catalog_ready: Notify,
    /// When this process started, in unix milliseconds.
    pub started_at: i64,
    /// The opportunities seen, and when scans were coming in, kept for looking back.
    pub records: Records,
}

/// Progress and failures of the background loops, for the status endpoint.
#[derive(Debug, Clone, Default)]
pub struct Health {
    /// Predict refused our API key (or the lack of one).
    pub unauthorized: bool,
    pub catalog_error: Option<String>,
    pub price_error: Option<String>,
    /// Pages of Predict's listing read by the refresh that is running, if one is.
    pub catalog_pages: Option<usize>,
}

/// One minute of a pair's locked-in opportunity.
#[derive(Debug, Clone, Copy)]
pub struct EdgePoint {
    pub at: i64,
    /// Net edge per share at the top of both books.
    pub net: f32,
    /// USD a taker could lock in.
    pub profit: f32,
    /// USD needed to do so.
    pub cost: f32,
}

#[derive(Debug, Default)]
struct History {
    pairs: HashMap<u64, VecDeque<EdgePoint>>,
    last_recorded: i64,
}

impl App {
    pub fn new(cfg: Config) -> Arc<App> {
        let records = Records::open(cfg.data_dir.as_deref(), cfg.records_retention);
        Arc::new(App {
            predict: PredictClient::new(&cfg),
            poly: PolyClient::new(&cfg),
            cfg,
            catalog: RwLock::default(),
            snapshot: RwLock::default(),
            health: Mutex::default(),
            history: Mutex::default(),
            translations: RwLock::default(),
            depths: RwLock::default(),
            catalog_ready: Notify::new(),
            started_at: now_ms(),
            records,
        })
    }

    pub fn catalog(&self) -> Option<Arc<Catalog>> {
        self.catalog.read().expect("catalog lock").clone()
    }

    pub fn snapshot(&self) -> Option<Arc<Snapshot>> {
        self.snapshot.read().expect("snapshot lock").clone()
    }

    pub fn health(&self) -> Health {
        self.health.lock().expect("health lock").clone()
    }

    fn set_health(&self, update: impl FnOnce(&mut Health)) {
        update(&mut self.health.lock().expect("health lock"));
    }

    fn publish_catalog(&self, catalog: Catalog) {
        let complete = catalog.complete;
        *self.catalog.write().expect("catalog lock") = Some(Arc::new(catalog));
        if complete {
            // Price it right away rather than at the next tick, so that the board
            // never shows a finished catalog beside prices of an unfinished one.
            self.catalog_ready.notify_one();
        }
    }

    /// The Chinese titles collected so far.
    pub fn translations(&self) -> RwLockReadGuard<'_, Translations> {
        self.translations.read().expect("translations lock")
    }

    pub fn translations_mut(&self) -> RwLockWriteGuard<'_, Translations> {
        self.translations.write().expect("translations lock")
    }

    /// The order books kept between scans.
    pub fn depths(&self) -> RwLockReadGuard<'_, Depths> {
        self.depths.read().expect("depths lock")
    }

    pub fn depths_mut(&self) -> RwLockWriteGuard<'_, Depths> {
        self.depths.write().expect("depths lock")
    }

    pub fn pair_history(&self, id: u64) -> Vec<EdgePoint> {
        let history = self.history.lock().expect("history lock");
        history
            .pairs
            .get(&id)
            .map(|points| points.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Starts the background loops. They run until the process exits.
    pub fn spawn(self: &Arc<App>) {
        if self.cfg.missing_key() {
            tracing::warn!(
                "PREDICT_API_KEY is not set: Predict mainnet refuses requests without one, nothing will be scanned"
            );
            self.set_health(|h| h.unauthorized = true);
            return;
        }
        tokio::spawn(catalog_loop(self.clone()));
        tokio::spawn(price_loop(self.clone()));
        if self.cfg.translate_titles {
            tokio::spawn(translate::run(self.clone()));
        }
        if let Some(round) = self.cfg.depth_interval {
            tokio::spawn(depth::run(self.clone(), round));
        }
        tokio::spawn(flush_loop(self.clone()));
    }
}

#[cfg(test)]
impl App {
    /// Runs one catalog refresh and one price scan, as the background loops would.
    pub async fn run_once(self: &Arc<App>) -> Result<(), ApiError> {
        let catalog = refresh_catalog(self).await?;
        self.publish_catalog(catalog);
        let snapshot = scan(self, self.catalog().expect("just published")).await?;
        record_history(self, &snapshot);
        self.records.observe(&snapshot);
        *self.snapshot.write().expect("snapshot lock") = Some(Arc::new(snapshot));
        Ok(())
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Writes the records once a minute.
async fn flush_loop(app: Arc<App>) {
    let mut ticker = tokio::time::interval(Duration::from_secs(60));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let app = app.clone();
        let written = tokio::task::spawn_blocking(move || app.records.flush(now_ms())).await;
        match written {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!("could not write the records: {error}"),
            Err(error) => tracing::warn!("writing the records failed: {error}"),
        }
    }
}

async fn catalog_loop(app: Arc<App>) {
    loop {
        let started = Instant::now();
        let wait = match refresh_catalog(&app).await {
            Ok(catalog) => {
                tracing::info!(
                    pairs = catalog.pairs.len(),
                    predict_open = catalog.predict_open,
                    linked = catalog.linked,
                    secs = started.elapsed().as_secs(),
                    "catalog refreshed"
                );
                app.publish_catalog(catalog);
                app.set_health(|h| {
                    h.catalog_error = None;
                    h.unauthorized = false;
                });
                app.cfg.catalog_interval
            }
            Err(error) => {
                tracing::warn!("catalog refresh failed: {error}");
                app.set_health(|h| {
                    h.unauthorized = error.is_refusal_by(predict::VENUE);
                    h.catalog_error = Some(error.to_string());
                });
                // Without any catalog nothing works, so try again soon.
                if app.catalog().is_some_and(|c| c.complete) {
                    app.cfg.catalog_interval
                } else {
                    Duration::from_secs(30)
                }
            }
        };
        app.set_health(|h| h.catalog_pages = None);
        tokio::time::sleep(wait).await;
    }
}

/// Whether a Predict market is open for taking as well as making. Markets that
/// only accept resting orders, or none, cannot be traded against.
fn tradable(market: &Market) -> bool {
    market.trading_status == "OPEN"
}

/// Looks up the Polymarket twins of one page of Predict markets and joins them.
async fn match_page(app: Arc<App>, markets: Vec<Market>) -> Result<Vec<Pair>, ApiError> {
    let ids: Vec<String> = markets
        .iter()
        .flat_map(|m| m.polymarket_condition_ids.iter().cloned())
        .collect();
    let twins = app.poly.markets(&ids).await?;
    // Closed markets should be absent from the lookup; ones that stopped taking
    // orders, or slipped through closed, are dropped here.
    let by_condition: HashMap<String, _> = twins
        .iter()
        .filter(|t| t.accepting_orders != Some(false) && t.closed != Some(true))
        .map(|t| (t.condition_id.to_lowercase(), t))
        .collect();
    let now_secs = chrono::Utc::now().timestamp();
    Ok(markets
        .iter()
        .filter_map(|market| {
            let twin = market
                .polymarket_condition_ids
                .iter()
                .find_map(|id| by_condition.get(&id.to_lowercase()))?;
            Pair::build(market, twin, now_secs)
        })
        .collect())
}

/// The Polymarket lookups of a catalog refresh, in the order of Predict's pages.
/// Whatever is still running when the refresh is given up is stopped with it.
#[derive(Default)]
struct Matching(VecDeque<JoinHandle<Result<Vec<Pair>, ApiError>>>);

impl Matching {
    /// Adds the pairs of the lookups done so far to `pairs`, in order, stopping at
    /// the first still running. `all` waits for every one instead.
    async fn collect(&mut self, pairs: &mut Vec<Pair>, all: bool) -> Result<(), ApiError> {
        while self.0.front().is_some_and(|task| all || task.is_finished()) {
            let task = self.0.pop_front().expect("a task was just seen");
            pairs.extend(task.await.expect("matching task panicked")?);
        }
        Ok(())
    }
}

impl Drop for Matching {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

/// Pages through every open Predict market and pairs the linked ones. While no
/// complete catalog exists yet, publishes what it has every few pages so the
/// board fills in as the first load progresses.
async fn refresh_catalog(app: &Arc<App>) -> Result<Catalog, ApiError> {
    let first_load = !app.catalog().is_some_and(|c| c.complete);
    let mut catalog = Catalog::default();
    let mut seen: HashSet<u64> = HashSet::new();
    let mut matching = Matching::default();
    let mut cursor: Option<String> = None;
    let mut pages = 0;

    loop {
        let started = Instant::now();
        let page = app.predict.markets_page(cursor.as_deref()).await?;
        pages += 1;
        app.set_health(|h| h.catalog_pages = Some(pages));

        // Listings shift while they are paged, so a market can show up twice.
        let fresh: Vec<Market> = page
            .markets
            .into_iter()
            .filter(|m| seen.insert(m.id))
            .collect();
        catalog.predict_open += fresh.len();
        let (linked, unlinked): (Vec<Market>, Vec<Market>) = fresh
            .into_iter()
            .filter(tradable)
            .partition(|m| !m.polymarket_condition_ids.is_empty());
        catalog.linked += linked.len();
        let now_secs = chrono::Utc::now().timestamp();
        catalog.solos.extend(
            unlinked
                .iter()
                .filter_map(|market| Solo::build(market, now_secs)),
        );
        if !linked.is_empty() {
            matching
                .0
                .push_back(tokio::spawn(match_page(app.clone(), linked)));
        }

        cursor = page.cursor;
        let last = cursor.is_none();
        let publish = first_load && pages % PARTIAL_PUBLISH_PAGES == 0;
        // Lookups that are done are taken in as the pages go by, so that a failure
        // ends the refresh at once rather than after the last page.
        matching
            .collect(&mut catalog.pairs, last || publish)
            .await?;
        if last {
            break;
        }
        if publish {
            app.publish_catalog(Catalog {
                pairs: catalog.pairs.clone(),
                solos: catalog.solos.clone(),
                built_at: now_ms(),
                complete: false,
                predict_open: catalog.predict_open,
                linked: catalog.linked,
            });
        }
        if let Some(rest) = app
            .predict
            .catalog_pace()
            .await
            .checked_sub(started.elapsed())
        {
            tokio::time::sleep(rest).await;
        }
    }

    catalog.built_at = now_ms();
    catalog.complete = true;
    Ok(catalog)
}

async fn price_loop(app: Arc<App>) {
    let mut ticker = tokio::time::interval(app.cfg.scan_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            () = app.catalog_ready.notified() => ticker.reset(),
        }
        let Some(catalog) = app.catalog() else {
            // Poll quickly until the first pairs arrive.
            ticker.reset_after(Duration::from_secs(1));
            continue;
        };
        if catalog.pairs.is_empty() && catalog.solos.is_empty() {
            continue;
        }
        match scan(&app, catalog).await {
            Ok(snapshot) => {
                tracing::debug!(
                    pairs = snapshot.totals.pairs,
                    arbs = snapshot.totals.arbs,
                    took_ms = snapshot.took_ms,
                    "prices refreshed"
                );
                record_history(&app, &snapshot);
                app.records.observe(&snapshot);
                *app.snapshot.write().expect("snapshot lock") = Some(Arc::new(snapshot));
                app.set_health(|h| h.price_error = None);
            }
            Err(error) => {
                tracing::warn!("price scan failed: {error}");
                app.set_health(|h| {
                    h.unauthorized |= error.is_refusal_by(predict::VENUE);
                    h.price_error = Some(error.to_string());
                });
            }
        }
    }
}

/// Reads prices for every pair of the catalog and works out what they are worth.
async fn scan(app: &App, catalog: Arc<Catalog>) -> Result<Snapshot, ApiError> {
    let started = Instant::now();
    let pairs = &catalog.pairs;
    // One round of Predict quotes covers the pairs and the Predict-only markets alike.
    let ids: Vec<u64> = pairs
        .iter()
        .map(|p| p.id)
        .chain(catalog.solos.iter().map(|s| s.id))
        .collect();
    let tokens: Vec<String> = pairs.iter().map(|p| p.poly_token.clone()).collect();

    // Top of book for everything: cheap, and enough to tell which pairs cross.
    let (quotes, prices) = tokio::try_join!(app.predict.quotes(&ids), app.poly.prices(&tokens))?;
    let at = now_ms();
    let mut states: Vec<PairState> = pairs
        .iter()
        .map(|pair| {
            let predict = quotes.get(&pair.id).copied().unwrap_or_default();
            let poly = prices.get(&pair.poly_token).copied().unwrap_or_default();
            PairState::from_tops(pair, predict, poly)
        })
        .collect();

    let solo_tops: Vec<Top> = catalog
        .solos
        .iter()
        .map(|solo| quotes.get(&solo.id).copied().unwrap_or_default())
        .collect();

    // Full books for the pairs that cross: the top level alone says nothing about
    // how much can actually be taken. And for those cheapest to buy outright on
    // Predict, so that what that list shows of them is as fresh as the scan.
    let (crossing, depth_skipped) = crossing_pairs(&states, app.cfg.depth_limit);
    let cheap = cheap_pairs(pairs, &states, &crossing, CHEAP_PAIRS);
    let focus: Vec<usize> = crossing.iter().chain(&cheap).copied().collect();
    if !focus.is_empty() {
        let focus_ids: Vec<u64> = focus.iter().map(|&i| pairs[i].id).collect();
        let focus_tokens: Vec<String> =
            focus.iter().map(|&i| pairs[i].poly_token.clone()).collect();
        match tokio::try_join!(
            app.predict.orderbooks(&focus_ids),
            app.poly.books(&focus_tokens)
        ) {
            Ok((predict_books, poly_books)) => {
                // These books are as fresh as books get: keep them for sized quotes too.
                let mut depths = app.depths_mut();
                for &i in &focus {
                    let pair = &pairs[i];
                    let (predict, poly) = (
                        predict_books.get(&pair.id),
                        poly_books.get(&pair.poly_token),
                    );
                    depths.store(Venue::Predict, pair.id, predict, at);
                    depths.store(Venue::Poly, pair.id, poly, at);
                    // A pair whose book is missing on either side keeps its top-of-book state.
                    if let (Some(predict), Some(poly)) = (predict, poly) {
                        states[i] = PairState::from_books(pair, predict, poly);
                    }
                }
            }
            // Top-of-book figures are still right; only the sizes are missing this round.
            Err(error) => tracing::warn!("order books unavailable this scan: {error}"),
        }
    }

    Ok(Snapshot {
        at,
        totals: Snapshot::totals_of(pairs, &states, at / 1000),
        states,
        catalog,
        solo_tops,
        took_ms: started.elapsed().as_millis() as u64,
        depth_skipped,
    })
}

/// Indices of the pairs with a positive net edge at the top of book, best first and
/// at most `limit` of them, with how many were left out.
fn crossing_pairs(states: &[PairState], limit: usize) -> (Vec<usize>, usize) {
    let mut crossing: Vec<(usize, f64)> = states
        .iter()
        .enumerate()
        .filter_map(|(i, state)| Some((i, state.edge?.net)))
        .filter(|(_, net)| *net > 0.0)
        .collect();
    crossing.sort_by(|a, b| b.1.total_cmp(&a.1));
    let skipped = crossing.len().saturating_sub(limit);
    (
        crossing.into_iter().take(limit).map(|(i, _)| i).collect(),
        skipped,
    )
}

/// Indices of the pairs not among `crossing` where one outcome costs less on
/// Predict, fee included, than Polymarket's ask for it: at most `limit` of them,
/// cheapest first. Only pairs the outright-buy list shows by default count: no
/// single fixtures, none whose resolution is under way, whose outcomes line up by
/// order alone or whose fee is not known, and none whose Polymarket spread is too
/// wide for its prices to go by (where a mid of 5c and 95c would look like a
/// bargain at 40c).
fn cheap_pairs(
    pairs: &[Pair],
    states: &[PairState],
    crossing: &[usize],
    limit: usize,
) -> Vec<usize> {
    let crossing: HashSet<usize> = crossing.iter().copied().collect();
    let mut cheap: Vec<(usize, f64)> = pairs
        .iter()
        .zip(states)
        .enumerate()
        .filter(|(i, (pair, state))| {
            let poly_width = state
                .poly
                .ask
                .zip(state.poly.bid)
                .map(|(ask, bid)| ask - bid);
            !crossing.contains(i)
                && !pair.is_match()
                && !pair.resolving
                && pair.aligned_by_name
                && pair.predict_fee_known
                && poly_width.is_some_and(|width| width <= buy::LISTED_POLY_WIDTH + 1e-9)
        })
        .filter_map(|(i, (pair, state))| Some((i, buy::top_discount(pair, state)?)))
        .filter(|(_, discount)| *discount > 0.0)
        .collect();
    cheap.sort_by(|a, b| b.1.total_cmp(&a.1));
    cheap.truncate(limit);
    cheap.into_iter().map(|(i, _)| i).collect()
}

/// Appends this scan to the in-memory history, at most once a minute.
fn record_history(app: &App, snapshot: &Snapshot) {
    let at = snapshot.at / 1000;
    let mut history = app.history.lock().expect("history lock");
    if at - history.last_recorded < HISTORY_STEP_SECS {
        return;
    }
    history.last_recorded = at;
    let horizon = at - HISTORY_SPAN_SECS;

    let mut live: HashSet<u64> = HashSet::new();
    for (pair, state) in snapshot.catalog.pairs.iter().zip(&snapshot.states) {
        let Some(depth) = state.depth else { continue };
        live.insert(pair.id);
        history
            .pairs
            .entry(pair.id)
            .or_default()
            .push_back(EdgePoint {
                at,
                net: state.edge.map_or(0.0, |e| e.net) as f32,
                profit: depth.fill.profit as f32,
                cost: depth.fill.cost as f32,
            });
    }
    history.pairs.retain(|id, points| {
        // Mark the minute an opportunity closed, so its chart drops to zero there.
        if !live.contains(id) && points.back().is_some_and(|p| p.profit > 0.0) {
            points.push_back(EdgePoint {
                at,
                net: 0.0,
                profit: 0.0,
                cost: 0.0,
            });
        }
        while points.front().is_some_and(|p| p.at < horizon) {
            points.pop_front();
        }
        !points.is_empty()
    });
    if history.pairs.len() > HISTORY_MAX_PAIRS {
        let mut by_age: Vec<(i64, u64)> = history
            .pairs
            .iter()
            .map(|(id, points)| (points.back().map_or(0, |p| p.at), *id))
            .collect();
        by_age.sort_unstable();
        for (_, id) in by_age.iter().take(history.pairs.len() - HISTORY_MAX_PAIRS) {
            history.pairs.remove(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::polymarket::GammaMarket;
    use crate::predict::Market;

    /// A plain pair at Predict's 2% fee, or a single fixture when given a kick-off.
    fn pair(id: u64, kick_off: Option<&str>) -> Pair {
        let market: Market = serde_json::from_value(serde_json::json!({
            "id": id, "question": format!("Question {id}?"), "title": format!("Question {id}?"),
            "status": "REGISTERED", "tradingStatus": "OPEN", "feeRateBps": 200,
            "categorySlug": format!("q{id}"), "marketVariant": "DEFAULT",
            "outcomes": [{"name": "Yes", "indexSet": 1}, {"name": "No", "indexSet": 2}],
            "polymarketConditionIds": [format!("0x{id}")]
        }))
        .unwrap();
        let mut twin = serde_json::json!({
            "conditionId": format!("0x{id}"), "question": format!("Question {id}?"), "slug": format!("q{id}"),
            "outcomes": "[\"Yes\",\"No\"]", "clobTokenIds": "[\"1\",\"2\"]", "endDate": "2030-01-01T00:00:00Z"
        });
        if let Some(start) = kick_off {
            twin["gameStartTime"] = start.into();
        }
        let twin: GammaMarket = serde_json::from_value(twin).unwrap();
        Pair::build(&market, &twin, 1_798_761_600).unwrap()
    }

    fn top(bid: f64, ask: f64) -> Top {
        Top {
            bid: Some(bid),
            ask: Some(ask),
            ..Top::default()
        }
    }

    #[test]
    fn the_books_read_for_buying_outright_are_those_the_list_shows_by_default() {
        let pairs = vec![
            pair(1, None),
            pair(2, Some("2020-01-01 15:00:00+00")),
            pair(3, None),
            pair(4, None),
            pair(5, None),
        ];
        // Predict offers YES at 40c everywhere, 40.8c a share kept after its fee.
        let polys = [
            // Polymarket offers it at 45c: 4.2c cheaper on Predict.
            top(0.44, 0.45),
            // Cheaper still, but a fixture, which the list hides by default.
            top(0.49, 0.50),
            // A mid of 50c would make 40c look a bargain; a 90c spread says nothing.
            top(0.05, 0.95),
            // Offered at 48c there: the cheapest that counts.
            top(0.46, 0.48),
            // No cheaper on Predict.
            top(0.39, 0.40),
        ];
        let states: Vec<PairState> = pairs
            .iter()
            .zip(polys)
            .map(|(pair, poly)| PairState::from_tops(pair, top(0.38, 0.40), poly))
            .collect();
        assert_eq!(cheap_pairs(&pairs, &states, &[], 10), vec![3, 0]);
        // Crossing pairs have their books read anyway; and the limit holds.
        assert_eq!(cheap_pairs(&pairs, &states, &[3], 10), vec![0]);
        assert_eq!(cheap_pairs(&pairs, &states, &[], 1), vec![3]);
    }
}

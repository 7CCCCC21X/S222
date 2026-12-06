//! Order books kept between scans, so that a quote can be worked out for a
//! number of shares rather than read off the top of the book.
//!
//! A scan reads only the best bid and ask of every market. That is enough to
//! tell which pairs cross, but the best level may be a few shares of dust, and
//! a price nobody can trade at in any size says little. This module sweeps both
//! venues' full books in the background, at a pace their rate limits allow, and
//! keeps the first levels of each. From those a quote can be had for any size.
//!
//! Markets that stay on the board for weeks are read every round. Single
//! fixtures and rounds of up/down series, of which there are far more, share
//! what is left of the budget and come round every few minutes.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::arb::{Book, Level, Top};
use crate::model::Snapshot;
use crate::scanner::App;

/// Levels kept per side of a book.
const LEVELS: usize = 24;
/// The share of Predict's general rate limit a sweep may use.
const BUDGET_SHARE: f64 = 0.25;
/// Markets read per step of a round. Books are stored step by step, so a
/// failure costs one step rather than the round.
const STEP: usize = 1000;
/// Markets Predict takes per order book request.
const PREDICT_BATCH: usize = 100;
/// Fleeting markets come round no faster than once in this many rounds, however
/// large the budget: they are most of the traffic, and the least looked at.
const FLEETING_ROUNDS: usize = 3;
/// A book older than this many rounds is no longer trusted for a quote...
const STALE_ROUNDS: u32 = 5;
/// ...nor is one older than this, however long a round is.
const STALE_AT_LEAST: Duration = Duration::from_secs(600);
/// Fleeting markets are left for a later round once less than this much of the
/// minute's request budget remains: the scan and the catalog draw on it too, and
/// neither should wait on a sweep.
const YIELD_BELOW: f64 = 0.3;
/// Sizes this close count as equal.
const EPS: f64 = 1e-9;

/// Which venue's book is meant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Venue {
    Predict,
    Poly,
}

/// A venue's book for one market, as last read.
#[derive(Debug, Clone)]
struct Ladder {
    book: Book,
    /// When it was read, in unix milliseconds.
    at: i64,
}

/// The first levels of both venues' books, by Predict market id.
#[derive(Debug, Default)]
pub struct Depths {
    predict: HashMap<u64, Ladder>,
    poly: HashMap<u64, Ladder>,
    /// Markets the sweep reads, for telling how far along it is.
    wanted: usize,
}

impl Depths {
    fn books(&self, venue: Venue) -> &HashMap<u64, Ladder> {
        match venue {
            Venue::Predict => &self.predict,
            Venue::Poly => &self.poly,
        }
    }

    /// Keeps a freshly read book, or forgets the market's when it has none any more.
    pub fn store(&mut self, venue: Venue, id: u64, book: Option<&Book>, at: i64) {
        let books = match venue {
            Venue::Predict => &mut self.predict,
            Venue::Poly => &mut self.poly,
        };
        match book {
            Some(book) => {
                let book = book.clone().shortened(LEVELS);
                books.insert(id, Ladder { book, at });
            }
            None => {
                books.remove(&id);
            }
        }
    }

    /// Markets with a Predict book on hand, and markets the sweep reads.
    pub fn progress(&self) -> (usize, usize) {
        (self.predict.len(), self.wanted)
    }

    /// A market's book on one venue as best known now, and when the kept book
    /// behind its top was read, where there is a recent one.
    ///
    /// `fresh` is its top of book from the latest scan, newer than any book kept
    /// here, so each side starts there. Behind it go the kept book's levels at
    /// worse prices: whatever rested at better ones has been taken or pulled
    /// since, or it would still be the top. Where the scan gave a price but no
    /// size (Polymarket's does), the kept book says what rests at that price too.
    /// A side with nothing resting now is empty, whatever the kept book held; one
    /// with no recent book to look into is the fresh top alone.
    pub fn book_now(
        &self,
        venue: Venue,
        id: u64,
        fresh: &Top,
        now_ms: i64,
        stale_after: Duration,
    ) -> (Book, Option<i64>) {
        let kept = self
            .books(venue)
            .get(&id)
            .filter(|ladder| now_ms - ladder.at <= stale_after.as_millis() as i64);
        let bids = side_now(
            fresh.bid,
            fresh.bid_size,
            kept.map(|ladder| ladder.book.bids.as_slice()),
            |a, b| a < b - EPS,
        );
        let asks = side_now(
            fresh.ask,
            fresh.ask_size,
            kept.map(|ladder| ladder.book.asks.as_slice()),
            |a, b| a > b + EPS,
        );
        (Book { bids, asks }, kept.map(|ladder| ladder.at))
    }

    /// The quote of a market for `shares` at once on one venue: on each side, the
    /// price of the level where what rests from the best down adds up to that
    /// many shares, by the book as best known now (see [`Depths::book_now`]). A
    /// side that does not hold that many shares has no quote.
    pub fn quote(
        &self,
        venue: Venue,
        id: u64,
        fresh: &Top,
        shares: f64,
        now_ms: i64,
        stale_after: Duration,
    ) -> Top {
        if shares <= EPS {
            return *fresh;
        }
        let (book, _) = self.book_now(venue, id, fresh, now_ms, stale_after);
        book.top_at(shares)
    }

    /// Forgets the books of markets no longer on the list.
    fn retain(&mut self, live: &HashSet<u64>) {
        self.predict.retain(|id, _| live.contains(id));
        self.poly.retain(|id, _| live.contains(id));
    }
}

/// One side of a book as best known now: the fresh best level, then the kept
/// levels `worse` than it. With no size for the fresh level, the kept book's
/// levels at its price stand in for it.
fn side_now(
    price: Option<f64>,
    size: Option<f64>,
    kept: Option<&[Level]>,
    worse: impl Fn(f64, f64) -> bool,
) -> Vec<Level> {
    let Some(price) = price else {
        return Vec::new();
    };
    let kept = kept.unwrap_or_default();
    match size {
        Some(size) => std::iter::once(Level { price, size })
            .chain(kept.iter().filter(|l| worse(l.price, price)).copied())
            .collect(),
        None => kept
            .iter()
            .filter(|l| !worse(price, l.price))
            .copied()
            .collect(),
    }
}

/// How old a kept book may be and still be asked for a quote.
pub fn stale_after(round: Duration) -> Duration {
    (round * STALE_ROUNDS).max(STALE_AT_LEAST)
}

/// A market whose books a sweep reads.
#[derive(Debug, Clone, PartialEq)]
struct Target {
    id: u64,
    /// The Polymarket token of a pair. `None` for a market only Predict lists.
    token: Option<String>,
}

/// The markets quoted on Predict in a scan: those that stay on the board for
/// weeks, then single fixtures and rounds of up/down series. A market nobody
/// quotes on Predict has no book there to read, and nothing to compare.
fn targets(snapshot: &Snapshot) -> (Vec<Target>, Vec<Target>) {
    let quoted = |top: &Top| top.bid.is_some() || top.ask.is_some();
    let (mut lasting, mut fleeting) = (Vec::new(), Vec::new());
    let catalog = &snapshot.catalog;
    for (pair, state) in catalog.pairs.iter().zip(&snapshot.states) {
        if quoted(&state.predict) {
            let target = Target {
                id: pair.id,
                token: Some(pair.poly_token.clone()),
            };
            match pair.is_match() {
                true => fleeting.push(target),
                false => lasting.push(target),
            }
        }
    }
    for (solo, top) in catalog.solos.iter().zip(&snapshot.solo_tops) {
        if quoted(top) {
            let target = Target {
                id: solo.id,
                token: None,
            };
            match solo.round {
                true => fleeting.push(target),
                false => lasting.push(target),
            }
        }
    }
    (lasting, fleeting)
}

/// How many of the fleeting markets a round can take on top of all the lasting
/// ones, with `requests` order book requests to spend on Predict.
fn fleeting_share(requests: usize, lasting: usize, fleeting: usize) -> usize {
    let spare = requests.saturating_sub(lasting.div_ceil(PREDICT_BATCH));
    // Always some, so that they come round eventually however small the budget.
    (spare.max(1) * PREDICT_BATCH).min(fleeting.div_ceil(FLEETING_ROUNDS))
}

/// Sweeps the books until the process exits, one round every `round`.
pub async fn run(app: Arc<App>, round: Duration) {
    // Where the next round picks up among the fleeting markets.
    let mut cursor = 0;
    loop {
        let started = Instant::now();
        if let Some(snapshot) = app.snapshot() {
            let (lasting, fleeting) = targets(&snapshot);
            let per_minute = f64::from(app.predict.general_limit().await);
            let requests = (per_minute * BUDGET_SHARE * round.as_secs_f64() / 60.0) as usize;
            let take = fleeting_share(requests, lasting.len(), fleeting.len());
            let turn: Vec<Target> = fleeting
                .iter()
                .cycle()
                .skip(cursor)
                .take(take)
                .cloned()
                .collect();

            let live: HashSet<u64> = lasting.iter().chain(&fleeting).map(|t| t.id).collect();
            {
                let mut depths = app.depths_mut();
                depths.retain(&live);
                depths.wanted = live.len();
            }
            sweep(&app, &lasting, false).await;
            // The rotation moves on by what was read, so nothing is skipped for good.
            let taken = sweep(&app, &turn, true).await;
            cursor = (cursor + taken) % fleeting.len().max(1);
            tracing::debug!(
                lasting = lasting.len(),
                fleeting = taken,
                of_fleeting = fleeting.len(),
                took_ms = started.elapsed().as_millis() as u64,
                "order books swept"
            );
        }
        tokio::time::sleep(
            round
                .saturating_sub(started.elapsed())
                .max(Duration::from_secs(1)),
        )
        .await;
    }
}

/// Reads and keeps both venues' books of these markets, a step at a time.
/// `yielding` stops it between steps when Predict's request budget runs low.
/// Returns how many of the markets it got to.
async fn sweep(app: &App, markets: &[Target], yielding: bool) -> usize {
    let mut taken = 0;
    for step in markets.chunks(STEP) {
        if yielding && app.predict.general_budget_below(YIELD_BELOW).await {
            break;
        }
        taken += step.len();
        let ids: Vec<u64> = step.iter().map(|t| t.id).collect();
        let tokens: Vec<String> = step.iter().filter_map(|t| t.token.clone()).collect();
        let (predict, poly) = tokio::join!(app.predict.orderbooks(&ids), app.poly.books(&tokens));
        let at = chrono::Utc::now().timestamp_millis();
        let mut depths = app.depths_mut();
        // A venue that failed keeps what was read before; the next round tries again.
        match predict {
            Ok(books) => {
                for target in step {
                    depths.store(Venue::Predict, target.id, books.get(&target.id), at);
                }
            }
            Err(error) => tracing::debug!("Predict order books unavailable this round: {error}"),
        }
        match poly {
            Ok(books) => {
                for target in step {
                    if let Some(token) = &target.token {
                        depths.store(Venue::Poly, target.id, books.get(token), at);
                    }
                }
            }
            Err(error) => tracing::debug!("Polymarket order books unavailable this round: {error}"),
        }
    }
    taken
}

/// One round over every market, for tests.
#[cfg(test)]
pub async fn sweep_once(app: &App) {
    let snapshot = app.snapshot().expect("a scan to sweep after");
    let (lasting, fleeting) = targets(&snapshot);
    sweep(app, &lasting, false).await;
    sweep(app, &fleeting, false).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;
    const FRESH: Duration = Duration::from_secs(600);

    fn lv(price: f64, size: f64) -> Level {
        Level { price, size }
    }

    /// Three shares bid at 30 cents over a real bid at 28; two offered at 31 under a real offer at 35.
    fn dusty() -> Book {
        Book::new(
            vec![lv(0.30, 3.0), lv(0.28, 400.0), lv(0.27, 900.0)],
            vec![lv(0.31, 2.0), lv(0.35, 250.0), lv(0.36, 800.0)],
        )
    }

    fn top(bid: Option<(f64, f64)>, ask: Option<(f64, f64)>) -> Top {
        Top {
            bid: bid.map(|(price, _)| price),
            bid_size: bid.map(|(_, size)| size),
            ask: ask.map(|(price, _)| price),
            ask_size: ask.map(|(_, size)| size),
        }
    }

    fn depths_with(venue: Venue, book: &Book, at: i64) -> Depths {
        let mut depths = Depths::default();
        depths.store(venue, 7, Some(book), at);
        depths
    }

    #[test]
    fn a_quote_for_a_size_skips_the_dust_and_reports_what_rests_there() {
        let depths = depths_with(Venue::Predict, &dusty(), NOW);
        let fresh = dusty().top();
        let quote = |shares| depths.quote(Venue::Predict, 7, &fresh, shares, NOW, FRESH);
        // Two shares trade at the top of both sides; a third is only bid for there.
        assert_eq!(quote(2.0), fresh);
        assert_eq!(quote(3.0), top(Some((0.30, 3.0)), Some((0.35, 252.0))));
        // A hundred go through the dust to the orders behind it.
        assert_eq!(quote(100.0), top(Some((0.28, 403.0)), Some((0.35, 252.0))));
        assert_eq!(quote(500.0).bid, Some(0.27));
        assert_eq!(quote(500.0).ask, Some(0.36));
        // More than the book holds has no quote.
        assert_eq!(quote(5000.0), Top::default());
    }

    #[test]
    fn the_fresh_top_wins_where_it_is_enough_and_bounds_the_rest() {
        let depths = depths_with(Venue::Predict, &dusty(), NOW - 30_000);
        let quote = |fresh: &Top| depths.quote(Venue::Predict, 7, fresh, 100.0, NOW, FRESH);
        // Since the book was read, a real order took the top of each side: no need to look deeper.
        let improved = top(Some((0.29, 150.0)), Some((0.33, 120.0)));
        assert_eq!(quote(&improved), improved);
        // The book moved against us: everything the old one held at 28c and 35c
        // is gone, or it would still be the top. Five shares rest at the new top
        // and nothing is known behind them, so a hundred have no price. (This
        // used to read "26c for 403 shares": the new price with the old sizes.)
        let worse = top(Some((0.26, 5.0)), Some((0.37, 5.0)));
        assert_eq!(quote(&worse), Top::default());
        // Where the old book had levels behind the new top, those still count.
        let between = top(Some((0.275, 50.0)), Some((0.355, 50.0)));
        assert_eq!(
            quote(&between),
            top(Some((0.27, 950.0)), Some((0.36, 850.0)))
        );
        // A side with nothing resting now has no quote, whatever the old book held.
        let one_sided = top(Some((0.30, 3.0)), None);
        assert_eq!(quote(&one_sided), top(Some((0.28, 403.0)), None));
    }

    #[test]
    fn without_a_recent_book_only_a_big_enough_top_is_quoted() {
        let fresh = top(Some((0.30, 3.0)), Some((0.31, 500.0)));
        // No book at all: the bid is dust and nothing says what is behind it.
        let none = Depths::default();
        assert_eq!(
            none.quote(Venue::Predict, 7, &fresh, 100.0, NOW, FRESH),
            top(None, Some((0.31, 500.0)))
        );
        // A book too old to trust is as good as none.
        let old = depths_with(Venue::Predict, &dusty(), NOW - 601_000);
        assert_eq!(
            old.quote(Venue::Predict, 7, &fresh, 100.0, NOW, FRESH).bid,
            None
        );
        // Polymarket's scan carries no sizes, so its quote always comes from the book.
        let poly = depths_with(Venue::Poly, &dusty(), NOW);
        let prices_only = Top {
            bid: Some(0.30),
            ask: Some(0.31),
            ..Top::default()
        };
        assert_eq!(
            poly.quote(Venue::Poly, 7, &prices_only, 100.0, NOW, FRESH),
            top(Some((0.28, 403.0)), Some((0.35, 252.0)))
        );
        assert_eq!(
            Depths::default().quote(Venue::Poly, 7, &prices_only, 100.0, NOW, FRESH),
            Top::default()
        );
    }

    #[test]
    fn the_book_now_says_when_what_is_behind_its_top_was_read() {
        let depths = depths_with(Venue::Predict, &dusty(), NOW - 30_000);
        let fresh = top(Some((0.29, 150.0)), Some((0.33, 120.0)));
        let (book, at) = depths.book_now(Venue::Predict, 7, &fresh, NOW, FRESH);
        assert_eq!(at, Some(NOW - 30_000));
        assert_eq!(
            book.bids,
            vec![lv(0.29, 150.0), lv(0.28, 400.0), lv(0.27, 900.0)]
        );
        assert_eq!(
            book.asks,
            vec![lv(0.33, 120.0), lv(0.35, 250.0), lv(0.36, 800.0)]
        );
        // Without a recent kept book there is only the top, and no time to give.
        let (book, at) = Depths::default().book_now(Venue::Predict, 7, &fresh, NOW, FRESH);
        assert_eq!((book.bids.len(), book.asks.len(), at), (1, 1, None));
        // No size at the top is no quote at all for a size, but the top itself stands.
        let none = Depths::default();
        let prices_only = Top {
            bid: Some(0.30),
            ask: Some(0.31),
            ..Top::default()
        };
        assert_eq!(
            none.quote(Venue::Poly, 7, &prices_only, 0.0, NOW, FRESH),
            prices_only
        );
    }

    #[test]
    fn books_are_replaced_dropped_and_forgotten() {
        let mut depths = depths_with(Venue::Predict, &dusty(), NOW);
        depths.store(Venue::Poly, 7, Some(&dusty()), NOW);
        depths.store(Venue::Predict, 8, Some(&dusty()), NOW);
        assert_eq!(depths.progress().0, 2);
        // A market whose book came back empty has none any more.
        depths.store(Venue::Predict, 8, None, NOW);
        assert_eq!(depths.progress().0, 1);
        // A market that left the list takes both its books with it.
        depths.retain(&HashSet::from([9]));
        assert!(depths.predict.is_empty() && depths.poly.is_empty());
    }

    #[test]
    fn fleeting_markets_share_what_the_lasting_ones_leave() {
        // 62 requests a round, 2,950 lasting markets: 30 requests, 32 left for 3,200 fleeting ones.
        assert_eq!(fleeting_share(62, 2_950, 11_000), 3_200);
        // However large the budget, they come round once in three rounds at most.
        assert_eq!(fleeting_share(250, 2_950, 11_000), 3_667);
        assert_eq!(fleeting_share(250, 2_950, 5), 2);
        // A budget the lasting ones exhaust still moves the rotation along.
        assert_eq!(fleeting_share(10, 2_950, 11_000), 100);
        assert_eq!(fleeting_share(62, 0, 0), 0);
        assert_eq!(
            stale_after(Duration::from_secs(60)),
            Duration::from_secs(600)
        );
        assert_eq!(
            stale_after(Duration::from_secs(300)),
            Duration::from_secs(1500)
        );
    }
}

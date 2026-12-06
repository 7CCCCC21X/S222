//! Buying one outcome outright on Predict, with Polymarket's prices for the same
//! outcome as the yardstick.
//!
//! Nothing is hedged here. What such a buy is worth depends on how the market
//! resolves, or on what the shares fetch if sold before then; Polymarket's book
//! is the market's best guess of that. Buying for less on Predict, fees included,
//! is buying at a discount to that guess. How good a guess it is shows in how far
//! apart Polymarket's bid and ask are, so both travel with every figure.

use serde::Serialize;

use crate::arb::{self, Book, Buy, Fee, Level, Outcome, Top};
use crate::model::{Pair, PairState};

/// Which of Polymarket's prices for the outcome a buy is measured against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Anchor {
    /// What buying the same outcome on Polymarket costs: one buy against another.
    Ask,
    /// Halfway between its bid and ask.
    Mid,
    /// What it could be sold for there at once: the strictest measure.
    Bid,
}

impl Anchor {
    /// The anchor a request names; the ask unless it names another.
    pub fn parse(raw: Option<&str>) -> Anchor {
        match raw.map(str::trim) {
            Some("mid") => Anchor::Mid,
            Some("bid") => Anchor::Bid,
            _ => Anchor::Ask,
        }
    }

    /// The price this anchor reads off one outcome's top of book.
    pub fn price(self, top: &Top) -> Option<f64> {
        match self {
            Anchor::Ask => top.ask,
            Anchor::Mid => top.mid(),
            Anchor::Bid => top.bid,
        }
    }
}

/// One outcome of a pair bought outright on Predict, against Polymarket.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quote {
    pub outcome: Outcome,
    /// The outcome's best offer on Predict.
    pub best: Level,
    /// What one share kept costs at that offer, fee included.
    pub best_unit: f64,
    /// What the budget buys, taking Predict's offers from the best.
    pub bought: Buy,
    /// Whether the budget was spent in full: a book too thin for it buys less.
    pub filled: bool,
    /// Polymarket's best bid and ask for the same outcome.
    pub poly: Top,
    /// The price measured against, as the anchor reads it.
    pub reference: f64,
    /// `reference` less the all-in average paid: positive where Predict is cheaper.
    pub discount: f64,
    /// What can be bought while each next share kept still costs no more than the
    /// reference less the least discount asked for.
    pub room: Buy,
}

impl Quote {
    /// All-in USD per share kept.
    pub fn avg(&self) -> f64 {
        self.bought.avg().unwrap_or(self.best_unit)
    }

    /// The discount as a return on what is paid, should the reference be right.
    pub fn roi(&self) -> f64 {
        self.discount / self.avg()
    }

    /// The discount in USD, over what the budget buys.
    pub fn value(&self) -> f64 {
        self.discount * self.bought.shares
    }
}

/// Prices buying `outcome` on Predict from `predict`, its book priced in the first
/// outcome, against Polymarket's top of book `poly`, priced the same way.
/// `budget` is the USD to spend; without one only the best offer is bought.
/// `None` when Predict offers none of the outcome or the anchor has no price.
pub fn quote(
    outcome: Outcome,
    predict: &Book,
    fee: Fee,
    poly: &Top,
    anchor: Anchor,
    budget: Option<f64>,
    min_discount: f64,
) -> Option<Quote> {
    let asks = outcome.asks(predict);
    let best = *asks.first()?;
    let poly = outcome.top(poly);
    let reference = anchor.price(&poly)?;
    let bought = match budget {
        Some(budget) => arb::buy(&asks, fee, Some(budget), None),
        None => arb::buy(&asks[..1], fee, None, None),
    };
    let best_unit = fee.unit_cost(best.price);
    let avg = bought.avg().unwrap_or(best_unit);
    Some(Quote {
        outcome,
        best,
        best_unit,
        bought,
        // Half a cent short is spent in full: sizes come rounded.
        filled: budget.is_none_or(|budget| bought.cost + 0.005 >= budget),
        poly,
        reference,
        discount: reference - avg,
        room: arb::buy(&asks, fee, None, Some(reference - min_discount.max(0.0))),
    })
}

/// The widest Polymarket spread the page lists by default, in USD: past it, its
/// prices say little about what an outcome is worth.
pub const LISTED_POLY_WIDTH: f64 = 0.03;

/// How much less the cheaper outcome costs on Predict, fee included, than
/// Polymarket's ask for it, at the top of both books: the list's default measure.
/// Picks the pairs whose full books a scan reads besides the crossing ones.
pub fn top_discount(pair: &Pair, state: &PairState) -> Option<f64> {
    Outcome::BOTH
        .into_iter()
        .filter_map(|outcome| {
            let ask = outcome.top(&state.predict).ask?;
            let reference = Anchor::Ask.price(&outcome.top(&state.poly))?;
            Some(reference - pair.predict_fee().unit_cost(ask))
        })
        .max_by(f64::total_cmp)
}

/// Of the outcomes a least discount keeps off a list, the one that comes closest
/// for the budget: what to point to when nothing is listed.
pub struct Nearest<T> {
    best: Option<(T, f64)>,
}

impl<T> Default for Nearest<T> {
    fn default() -> Self {
        Self { best: None }
    }
}

impl<T> Nearest<T> {
    /// Whether an outcome whose best offer leaves `at_best` a share could still come
    /// closer. A budget that reaches past the best offer only pays more a share, so
    /// a book is worth walking for this only if its best offer beats the closest so far.
    pub fn may_beat(&self, at_best: f64) -> bool {
        self.best
            .as_ref()
            .is_none_or(|(_, discount)| at_best > *discount)
    }

    /// Weighs an outcome by the discount its budget gets, not by its best offer:
    /// a few shares offered cheaply say nothing of what the budget pays.
    pub fn offer(&mut self, item: T, discount: f64) {
        if self.may_beat(discount) {
            self.best = Some((item, discount));
        }
    }

    pub fn into_inner(self) -> Option<T> {
        self.best.map(|(item, _)| item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREDICT: Fee = Fee::Predict { bps: 200.0 };

    fn lv(price: f64, size: f64) -> Level {
        Level { price, size }
    }

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-6, "{a} != {b}");
    }

    fn top(bid: f64, ask: f64) -> Top {
        Top {
            bid: Some(bid),
            ask: Some(ask),
            ..Top::default()
        }
    }

    /// Predict's YES book: bids at 33c and 32c, so NO is offered at 67c and 68c.
    fn predict() -> Book {
        Book::new(
            vec![lv(0.33, 100.0), lv(0.32, 400.0)],
            vec![lv(0.36, 50.0), lv(0.40, 500.0)],
        )
    }

    #[test]
    fn buying_no_at_67_against_a_polymarket_offer_at_70() {
        // Polymarket's YES book 30c / 36c: NO is bid 64c and offered 70c there.
        let poly = top(0.30, 0.36);
        let q = quote(
            Outcome::Second,
            &predict(),
            PREDICT,
            &poly,
            Anchor::Ask,
            None,
            0.0,
        )
        .unwrap();
        assert_eq!(q.best, lv(0.67, 100.0));
        // 67c a share plus Predict's fee, taken in shares, is about 67.67c a share kept.
        close(q.best_unit, 0.67 / PREDICT.net_per_gross(0.67));
        close(q.avg(), q.best_unit);
        assert_eq!((q.poly.bid, q.poly.ask), (Some(0.64), Some(0.70)));
        close(q.reference, 0.70);
        assert!((q.discount - 0.0233).abs() < 1e-4);
        assert!(q.filled);
        // Measured against Polymarket's mid or bid, the same buy looks less good.
        let mid = quote(
            Outcome::Second,
            &predict(),
            PREDICT,
            &poly,
            Anchor::Mid,
            None,
            0.0,
        )
        .unwrap();
        close(mid.reference, 0.67);
        assert!(mid.discount < 0.0);
        let bid = quote(
            Outcome::Second,
            &predict(),
            PREDICT,
            &poly,
            Anchor::Bid,
            None,
            0.0,
        )
        .unwrap();
        close(bid.reference, 0.64);
    }

    #[test]
    fn a_budget_walks_the_book_and_says_when_it_runs_out() {
        let poly = top(0.30, 0.36);
        // $100 takes all 100 NO at 67c, then $33 worth at 68c.
        let q = quote(
            Outcome::Second,
            &predict(),
            PREDICT,
            &poly,
            Anchor::Ask,
            Some(100.0),
            0.0,
        )
        .unwrap();
        close(q.bought.cost, 100.0);
        assert_eq!((q.bought.levels, q.bought.worst), (2, 0.68));
        assert!(q.avg() > q.best_unit && q.filled);
        close(q.value(), q.discount * q.bought.shares);
        close(q.roi(), q.discount / q.avg());
        // More than the book holds buys what there is.
        let deep = quote(
            Outcome::Second,
            &predict(),
            PREDICT,
            &poly,
            Anchor::Ask,
            Some(10_000.0),
            0.0,
        )
        .unwrap();
        assert!(!deep.filled);
        close(deep.bought.cost, 67.0 + 400.0 * 0.68);
        // How much can be had with each share at least 1.5c under the reference:
        // at 67c, yes (67.67c); at 68c, no (68.65c is 1.35c under).
        let room = quote(
            Outcome::Second,
            &predict(),
            PREDICT,
            &poly,
            Anchor::Ask,
            None,
            0.015,
        )
        .unwrap();
        close(room.room.cost, 67.0);
        assert_eq!(room.room.levels, 1);
    }

    #[test]
    fn the_first_outcome_and_missing_prices() {
        let poly = top(0.38, 0.39);
        let q = quote(
            Outcome::First,
            &predict(),
            PREDICT,
            &poly,
            Anchor::Ask,
            None,
            0.0,
        )
        .unwrap();
        assert_eq!(q.best, lv(0.36, 50.0));
        close(q.reference, 0.39);
        // Nothing offered on Predict, or no Polymarket price to go by: nothing to say.
        let empty = Book::default();
        assert_eq!(
            quote(
                Outcome::First,
                &empty,
                PREDICT,
                &poly,
                Anchor::Ask,
                None,
                0.0
            ),
            None
        );
        let one_sided = Top {
            bid: Some(0.38),
            ..Top::default()
        };
        assert_eq!(
            quote(
                Outcome::First,
                &predict(),
                PREDICT,
                &one_sided,
                Anchor::Ask,
                None,
                0.0
            ),
            None
        );
        assert_eq!(
            quote(
                Outcome::First,
                &predict(),
                PREDICT,
                &one_sided,
                Anchor::Mid,
                None,
                0.0
            ),
            None
        );
        assert!(
            quote(
                Outcome::First,
                &predict(),
                PREDICT,
                &one_sided,
                Anchor::Bid,
                None,
                0.0
            )
            .is_some()
        );
        assert_eq!(Anchor::parse(Some("mid")), Anchor::Mid);
        assert_eq!(Anchor::parse(Some("bid")), Anchor::Bid);
        assert_eq!(Anchor::parse(Some("whatever")), Anchor::Ask);
        assert_eq!(Anchor::parse(None), Anchor::Ask);
    }

    #[test]
    fn the_closest_call_is_weighed_by_what_the_budget_pays_not_by_a_few_cheap_shares() {
        // A: YES offered at 18c, but only 0.19 shares of it, then at 60c; Polymarket asks 24c.
        let dust = Book::new(vec![], vec![lv(0.18, 0.19), lv(0.60, 1000.0)]);
        // B: YES offered at 30c, plenty of it; Polymarket asks 33c.
        let deep = Book::new(vec![], vec![lv(0.30, 1000.0)]);
        let priced = |book: &Book, poly: Top| {
            quote(
                Outcome::First,
                book,
                PREDICT,
                &poly,
                Anchor::Ask,
                Some(100.0),
                0.0,
            )
            .unwrap()
        };
        let (a, b) = (
            priced(&dust, top(0.23, 0.24)),
            priced(&deep, top(0.32, 0.33)),
        );
        // At the best offer A looks the closer of the two...
        let (a_best, b_best) = (0.24 - a.best_unit, 0.33 - b.best_unit);
        assert!(a_best > b_best);
        // ...but $100 pays nearly 60c a share for it.
        assert!(a.discount < 0.0 && b.discount > 0.0);
        for order in [
            [("a", &a, a_best), ("b", &b, b_best)],
            [("b", &b, b_best), ("a", &a, a_best)],
        ] {
            let mut nearest = Nearest::default();
            for (name, q, at_best) in order {
                if nearest.may_beat(at_best) {
                    nearest.offer(name, q.discount);
                }
            }
            assert_eq!(nearest.into_inner(), Some("b"));
        }
        // With B the closest call, a book whose best offer does no better is not walked.
        let mut nearest = Nearest::default();
        nearest.offer("b", b.discount);
        assert!(!nearest.may_beat(b.discount));
        assert!(nearest.may_beat(a_best));
    }
}

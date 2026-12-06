//! Pure pricing math: taker fees, cross-venue edges and depth walks. No I/O.
//!
//! Everything is expressed on the YES axis of a binary market: a price is the
//! USD cost of one YES share, in (0, 1). The NO side of a book is the YES side
//! mirrored: a YES bid at `p` is a NO ask at `1 - p`, at the same size. Both
//! venues document their books this way.
//!
//! A locked ("arbitrage") position buys YES on one venue and NO on the other.
//! One YES plus one NO pays exactly 1 USD however the market resolves, so the
//! position is profitable when the two legs cost less than 1 USD after fees.

use serde::Serialize;

/// Sizes and edges below this are treated as zero.
const EPS: f64 = 1e-9;

/// One price level of a YES book.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Level {
    pub price: f64,
    /// Shares resting at this price.
    pub size: f64,
}

/// A YES-denominated order book with the best level of each side first.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Book {
    /// Highest price first.
    pub bids: Vec<Level>,
    /// Lowest price first.
    pub asks: Vec<Level>,
}

impl Book {
    /// Builds a book from levels in any order, dropping levels that cannot trade
    /// (price outside (0, 1), or no size).
    pub fn new(bids: Vec<Level>, asks: Vec<Level>) -> Self {
        let keep = |l: &Level| {
            l.price.is_finite()
                && l.size.is_finite()
                && l.price > 0.0
                && l.price < 1.0
                && l.size > EPS
        };
        let mut bids: Vec<Level> = bids.into_iter().filter(keep).collect();
        let mut asks: Vec<Level> = asks.into_iter().filter(keep).collect();
        bids.sort_by(|a, b| b.price.total_cmp(&a.price));
        asks.sort_by(|a, b| a.price.total_cmp(&b.price));
        Book { bids, asks }
    }

    /// The asks of the NO side, best first: each YES bid seen from the other outcome.
    pub fn no_asks(&self) -> Vec<Level> {
        self.bids
            .iter()
            .map(|l| Level {
                price: complement(l.price),
                size: l.size,
            })
            .collect()
    }

    pub fn top(&self) -> Top {
        Top {
            bid: self.bids.first().map(|l| l.price),
            bid_size: self.bids.first().map(|l| l.size),
            ask: self.asks.first().map(|l| l.price),
            ask_size: self.asks.first().map(|l| l.size),
        }
    }

    /// The bid and ask someone trading `shares` at once should go by: on each
    /// side, the price of the level at which the size resting from the best level
    /// down adds up to that many shares, with the size resting up to there. An
    /// order too small to fill that on its own (dust at the top of the book)
    /// therefore does not set the price. A side that never holds that many
    /// shares has no quote.
    pub fn top_at(&self, shares: f64) -> Top {
        let (bid, ask) = (reach(&self.bids, shares), reach(&self.asks, shares));
        Top {
            bid: bid.map(|l| l.price),
            bid_size: bid.map(|l| l.size),
            ask: ask.map(|l| l.price),
            ask_size: ask.map(|l| l.size),
        }
    }

    /// The average price of trading `shares` at once on each side, from the best
    /// level down: what that many shares cost a share to buy, or fetch a share
    /// sold. Where [`Book::top_at`] gives the price of the last level reached,
    /// this weighs every level by what is taken from it, so 99 shares at 67c and
    /// one at 75c average 67.08c rather than 75c. A side that never holds that
    /// many shares has no price.
    pub fn average_at(&self, shares: f64) -> Top {
        // No size asked for is the plain top of the book, as with `top_at`.
        if shares <= EPS {
            return self.top();
        }
        let (bid, ask) = (average(&self.bids, shares), average(&self.asks, shares));
        Top {
            bid,
            bid_size: bid.map(|_| shares),
            ask,
            ask_size: ask.map(|_| shares),
        }
    }

    /// The same book with at most `levels` levels a side, in no more memory
    /// than those take: thousands of these are kept between scans.
    pub fn shortened(mut self, levels: usize) -> Book {
        for side in [&mut self.bids, &mut self.asks] {
            side.truncate(levels);
            side.shrink_to_fit();
        }
        self
    }
}

/// The level at which the sizes of `levels`, best first, add up to `shares`:
/// its price, and the size resting from the best level down to it.
fn reach(levels: &[Level], shares: f64) -> Option<Level> {
    let mut resting = 0.0;
    levels.iter().find_map(|level| {
        resting += level.size;
        (resting + EPS >= shares).then_some(Level {
            price: level.price,
            size: resting,
        })
    })
}

/// The average price of the first `shares` shares of `levels`, best first, or
/// `None` where they hold fewer.
fn average(levels: &[Level], shares: f64) -> Option<f64> {
    let (mut left, mut paid) = (shares, 0.0);
    for level in levels {
        let take = level.size.min(left);
        paid += take * level.price;
        left -= take;
        if left <= EPS {
            return Some(paid / shares);
        }
    }
    None
}

/// `1 - price`, rounded so that binary floating point does not leak into prices
/// (`1 - 0.62` is `0.38`, not `0.37999999999999995`).
pub fn complement(price: f64) -> f64 {
    ((1.0 - price) * 1e6).round() / 1e6
}

/// Best bid and ask of a YES book. Sizes are absent when only prices are known.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Top {
    pub bid: Option<f64>,
    pub bid_size: Option<f64>,
    pub ask: Option<f64>,
    pub ask_size: Option<f64>,
}

impl Top {
    /// Midpoint of the book, when both sides are quoted.
    pub fn mid(&self) -> Option<f64> {
        match (self.bid, self.ask) {
            (Some(b), Some(a)) => Some((a + b) / 2.0),
            _ => None,
        }
    }

    pub fn two_sided(&self) -> bool {
        self.bid.is_some() && self.ask.is_some()
    }
}

/// A venue's taker fee schedule.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fee {
    /// Predict: `bps / 10000 * min(p, 1 - p)` USD per share. On a buy it is taken
    /// out of the shares received, so buying one share nets slightly less than one.
    Predict { bps: f64 },
    /// Polymarket: `rate * (p * (1 - p)) ^ exponent` USDC per share.
    Polymarket { rate: f64, exponent: f64 },
}

impl Fee {
    /// Shares kept from each share bought at `price`.
    pub fn net_per_gross(&self, price: f64) -> f64 {
        match *self {
            Fee::Predict { bps } => 1.0 - bps / 10_000.0 * price.min(1.0 - price) / price,
            Fee::Polymarket { .. } => 1.0,
        }
    }

    /// All-in USD cost of ending up with exactly one share bought at `price` as a taker.
    pub fn unit_cost(&self, price: f64) -> f64 {
        match *self {
            Fee::Predict { .. } => price / self.net_per_gross(price),
            Fee::Polymarket { rate, exponent } => {
                price + rate * (price * (1.0 - price)).powf(exponent)
            }
        }
    }

    /// The fee part of [`Fee::unit_cost`].
    pub fn per_share(&self, price: f64) -> f64 {
        self.unit_cost(price) - price
    }
}

/// Which venue each leg of a locked position is bought on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Direction {
    /// Buy YES on Predict and NO on Polymarket.
    #[serde(rename = "predict_yes")]
    PredictYes,
    /// Buy YES on Polymarket and NO on Predict.
    #[serde(rename = "poly_yes")]
    PolyYes,
}

/// The edge of a locked position priced at the best level of both books.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct TopEdge {
    pub dir: Direction,
    /// Price paid for the YES leg.
    pub yes_price: f64,
    /// Price paid for the NO leg.
    pub no_price: f64,
    /// `1 - yes_price - no_price`: profit per share before fees.
    pub gross: f64,
    /// Profit per share after both taker fees.
    pub net: f64,
}

/// Edge of one direction at the top of both books, if both legs are quoted.
pub fn top_edge(
    dir: Direction,
    predict: &Top,
    poly: &Top,
    predict_fee: Fee,
    poly_fee: Fee,
) -> Option<TopEdge> {
    let (yes_price, no_price, yes_fee, no_fee) = match dir {
        Direction::PredictYes => (predict.ask?, complement(poly.bid?), predict_fee, poly_fee),
        Direction::PolyYes => (poly.ask?, complement(predict.bid?), poly_fee, predict_fee),
    };
    if !(yes_price > 0.0 && yes_price < 1.0 && no_price > 0.0 && no_price < 1.0) {
        return None;
    }
    Some(TopEdge {
        dir,
        yes_price,
        no_price,
        gross: 1.0 - yes_price - no_price,
        net: 1.0 - yes_fee.unit_cost(yes_price) - no_fee.unit_cost(no_price),
    })
}

/// The better of the two directions by net edge.
pub fn best_top_edge(
    predict: &Top,
    poly: &Top,
    predict_fee: Fee,
    poly_fee: Fee,
) -> Option<TopEdge> {
    let a = top_edge(Direction::PredictYes, predict, poly, predict_fee, poly_fee);
    let b = top_edge(Direction::PolyYes, predict, poly, predict_fee, poly_fee);
    match (a, b) {
        (Some(a), Some(b)) => Some(if b.net > a.net { b } else { a }),
        (a, b) => a.or(b),
    }
}

/// What a taker can lock in by walking both books while each extra share still pays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Fill {
    /// Locked YES+NO pairs (net of fees taken in shares).
    pub shares: f64,
    /// USD spent on both legs, fees included.
    pub cost: f64,
    /// USD locked in: `shares - cost`.
    pub profit: f64,
    /// Volume-weighted price paid for the YES leg, before fees.
    pub avg_yes: f64,
    /// Volume-weighted price paid for the NO leg, before fees.
    pub avg_no: f64,
}

impl Fill {
    /// Return on the capital tied up until resolution.
    pub fn roi(&self) -> Option<f64> {
        (self.cost > EPS).then(|| self.profit / self.cost)
    }
}

/// Walks the asks of the YES leg and of the NO leg together, taking size while the
/// next pair of shares still nets more than `min_edge` USD after fees.
pub fn walk(
    yes_asks: &[Level],
    yes_fee: Fee,
    no_asks: &[Level],
    no_fee: Fee,
    min_edge: f64,
) -> Fill {
    let (mut i, mut j) = (0, 0);
    let mut yes_left = yes_asks.first().map_or(0.0, |l| l.size);
    let mut no_left = no_asks.first().map_or(0.0, |l| l.size);
    let mut fill = Fill::default();
    let (mut yes_notional, mut no_notional) = (0.0, 0.0);

    while i < yes_asks.len() && j < no_asks.len() {
        let (py, pn) = (yes_asks[i].price, no_asks[j].price);
        let unit = yes_fee.unit_cost(py) + no_fee.unit_cost(pn);
        let edge = 1.0 - unit;
        if edge <= min_edge + EPS {
            break;
        }
        // Size is quoted in shares bought; a fee taken in shares shrinks what is kept.
        let (yes_keep, no_keep) = (yes_fee.net_per_gross(py), no_fee.net_per_gross(pn));
        if !(yes_keep > 0.0 && no_keep > 0.0) {
            // A fee that takes the whole share leaves nothing to lock in.
            break;
        }
        let pairs = (yes_left * yes_keep).min(no_left * no_keep);
        if pairs > EPS {
            fill.shares += pairs;
            fill.cost += pairs * unit;
            fill.profit += pairs * edge;
            yes_notional += pairs * py;
            no_notional += pairs * pn;
            yes_left -= pairs / yes_keep;
            no_left -= pairs / no_keep;
        }
        // A level is used up once what is left of it keeps nothing after fees. Judged
        // on what is kept, so that the side that bounded this step always moves on:
        // judged on what is left, a remainder just above nothing that keeps just
        // below it would stop both sides for good.
        if yes_left * yes_keep <= EPS {
            i += 1;
            yes_left = yes_asks.get(i).map_or(0.0, |l| l.size);
        }
        if no_left * no_keep <= EPS {
            j += 1;
            no_left = no_asks.get(j).map_or(0.0, |l| l.size);
        }
    }
    if fill.shares > EPS {
        fill.avg_yes = yes_notional / fill.shares;
        fill.avg_no = no_notional / fill.shares;
    }
    fill
}

/// The two legs of a locked position in one direction: the asks a taker lifts for
/// the YES leg and for the NO leg, each best first, with the fee of its venue.
pub struct Legs {
    pub yes: Vec<Level>,
    pub yes_fee: Fee,
    pub no: Vec<Level>,
    pub no_fee: Fee,
}

impl Legs {
    pub fn new(
        dir: Direction,
        predict: &Book,
        poly: &Book,
        predict_fee: Fee,
        poly_fee: Fee,
    ) -> Legs {
        match dir {
            Direction::PredictYes => Legs {
                yes: predict.asks.clone(),
                yes_fee: predict_fee,
                no: poly.no_asks(),
                no_fee: poly_fee,
            },
            Direction::PolyYes => Legs {
                yes: poly.asks.clone(),
                yes_fee: poly_fee,
                no: predict.no_asks(),
                no_fee: predict_fee,
            },
        }
    }

    /// What a taker can lock in by walking both legs while each extra share pays.
    pub fn walk(&self) -> Fill {
        walk(&self.yes, self.yes_fee, &self.no, self.no_fee, 0.0)
    }
}

/// Walks the books of both venues in one direction.
pub fn walk_direction(
    dir: Direction,
    predict: &Book,
    poly: &Book,
    predict_fee: Fee,
    poly_fee: Fee,
) -> Fill {
    Legs::new(dir, predict, poly, predict_fee, poly_fee).walk()
}

/// One of a market's two outcomes: the one its book is priced in, or the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    First,
    Second,
}

impl Outcome {
    pub const BOTH: [Outcome; 2] = [Outcome::First, Outcome::Second];

    /// Its place among the market's outcome names.
    pub fn index(self) -> usize {
        match self {
            Outcome::First => 0,
            Outcome::Second => 1,
        }
    }

    /// The asks a taker lifts to buy this outcome, best first.
    pub fn asks(self, book: &Book) -> Vec<Level> {
        match self {
            Outcome::First => book.asks.clone(),
            Outcome::Second => book.no_asks(),
        }
    }

    /// This outcome's best bid and ask, from a top of book priced in the first one.
    pub fn top(self, top: &Top) -> Top {
        match self {
            Outcome::First => *top,
            Outcome::Second => Top {
                bid: top.ask.map(complement),
                bid_size: top.ask_size,
                ask: top.bid.map(complement),
                ask_size: top.bid_size,
            },
        }
    }
}

/// What buying one outcome outright comes to, taking its asks from the best.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Buy {
    /// Shares received, after fees taken in shares.
    pub shares: f64,
    /// USD paid, fees included.
    pub cost: f64,
    /// Price of the last level bought from, before fees: the worst price paid.
    pub worst: f64,
    /// Levels bought from.
    pub levels: usize,
}

impl Buy {
    /// All-in USD per share received.
    pub fn avg(&self) -> Option<f64> {
        (self.shares > EPS).then(|| self.cost / self.shares)
    }
}

/// Buys from `asks`, best first, until `budget` USD is spent or the next level
/// costs more than `max_unit` USD a share all in, whichever comes first. With
/// neither, takes everything the asks hold.
pub fn buy(asks: &[Level], fee: Fee, budget: Option<f64>, max_unit: Option<f64>) -> Buy {
    let mut bought = Buy::default();
    for level in asks {
        let (unit, keep) = (fee.unit_cost(level.price), fee.net_per_gross(level.price));
        if !(unit.is_finite() && unit > 0.0 && keep > 0.0)
            || max_unit.is_some_and(|max| unit > max + EPS)
        {
            break;
        }
        let left = budget.map_or(f64::INFINITY, |budget| budget - bought.cost);
        if left <= EPS {
            break;
        }
        let take = (level.size * keep).min(left / unit);
        if take <= EPS {
            continue;
        }
        bought.shares += take;
        bought.cost += take * unit;
        bought.worst = level.price;
        bought.levels += 1;
    }
    bought
}

/// Simple annualisation of a return earned over `days`. Positions resolving within
/// a day are annualised as one day, so a late resolution cannot inflate the figure.
pub fn annualized(roi: f64, days: f64) -> f64 {
    roi * 365.0 / days.max(1.0)
}

/// Prices at which a resting (maker, fee-free) Predict order can be hedged at
/// break-even by taking on Polymarket the moment it fills.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Hedge {
    /// Highest YES bid on Predict whose fill can be covered by buying NO on Polymarket.
    pub bid_max: Option<f64>,
    /// Lowest YES ask on Predict whose fill can be covered by buying YES on Polymarket.
    pub ask_min: Option<f64>,
    /// Profit per share of joining Predict's best bid: `bid_max - best bid`.
    pub buy_edge: Option<f64>,
    /// Profit per share of joining Predict's best ask: `best ask - ask_min`.
    pub sell_edge: Option<f64>,
}

impl Hedge {
    /// The better of the two maker edges, with whether it is the buy side.
    pub fn best(&self) -> Option<(f64, bool)> {
        match (self.buy_edge, self.sell_edge) {
            (Some(b), Some(s)) => Some(if s > b { (s, false) } else { (b, true) }),
            (Some(b), None) => Some((b, true)),
            (None, Some(s)) => Some((s, false)),
            (None, None) => None,
        }
    }
}

pub fn hedge(predict: &Top, poly: &Top, poly_fee: Fee) -> Hedge {
    // Bought YES at b on Predict, cover with NO at 1 - poly.bid: b + cost(NO) <= 1.
    let bid_max = poly.bid.map(|b| 1.0 - poly_fee.unit_cost(complement(b)));
    // Bought NO at 1 - a on Predict, cover with YES at poly.ask: (1 - a) + cost(YES) <= 1.
    let ask_min = poly.ask.map(|a| poly_fee.unit_cost(a));
    Hedge {
        bid_max,
        ask_min,
        buy_edge: bid_max.zip(predict.bid).map(|(max, bid)| max - bid),
        sell_edge: ask_min.zip(predict.ask).map(|(min, ask)| ask - min),
    }
}

/// How a Predict market's two outcomes line up with its Polymarket twin's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alignment {
    /// Same order, and the outcome names agree.
    SameByName,
    /// Same order assumed: the names are spelled too differently to compare.
    SameByIndex,
    /// Opposite order, by name: Predict's first outcome is Polymarket's second.
    Reversed,
}

/// Compares outcome names to find which Polymarket outcome is Predict's first one.
/// Predict copies Polymarket's order, so names are only used to catch a reversal.
pub fn align_outcomes(predict: [&str; 2], poly: [&str; 2]) -> Alignment {
    let norm = |s: &str| {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    let (p, m) = (
        [norm(predict[0]), norm(predict[1])],
        [norm(poly[0]), norm(poly[1])],
    );
    // "Over 2.5" and "Over" name the same outcome, as do "Yes" and "yes".
    let agree =
        |a: &str, b: &str| a.len().min(b.len()) >= 2 && (a.starts_with(b) || b.starts_with(a));
    let hits = |x: bool, y: bool| u8::from(x) + u8::from(y);
    let straight = hits(agree(&p[0], &m[0]), agree(&p[1], &m[1]));
    let crossed = hits(agree(&p[0], &m[1]), agree(&p[1], &m[0]));
    if straight > crossed {
        // One matching name is enough to confirm the order: sports markets often
        // abbreviate one team ("WPG" for "Jets") and spell the other alike ("UTAH").
        Alignment::SameByName
    } else if crossed == 2 && straight == 0 {
        Alignment::Reversed
    } else {
        // Overturning the order takes both names. One alone is as likely a short
        // name that happens to start the other side's: of some 7,900 linked
        // markets, the one this caught ("CSU" against "CSUN Matadors") was in the
        // same order after all, as every other was.
        Alignment::SameByIndex
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREDICT: Fee = Fee::Predict { bps: 200.0 };
    const POLY: Fee = Fee::Polymarket {
        rate: 0.05,
        exponent: 1.0,
    };
    const FREE: Fee = Fee::Polymarket {
        rate: 0.0,
        exponent: 1.0,
    };

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "{a} != {b}");
    }

    fn lv(price: f64, size: f64) -> Level {
        Level { price, size }
    }

    fn top(bid: f64, ask: f64) -> Top {
        Top {
            bid: Some(bid),
            bid_size: None,
            ask: Some(ask),
            ask_size: None,
        }
    }

    #[test]
    fn a_quote_for_a_size_looks_past_dust_at_the_top() {
        // Three shares offered at 4.2 cents, two at 4.3, then a real order at 9.
        let book = Book::new(
            vec![lv(0.004, 5.0), lv(0.003, 40.0), lv(0.002, 800.0)],
            vec![lv(0.09, 500.0), lv(0.042, 3.0), lv(0.043, 2.0)],
        );
        assert_eq!(
            book.top(),
            Top {
                bid: Some(0.004),
                bid_size: Some(5.0),
                ask: Some(0.042),
                ask_size: Some(3.0),
            }
        );
        // For a hundred shares the dust does not count: the price is where a
        // hundred can be had, and the size is what rests up to there.
        assert_eq!(
            book.top_at(100.0),
            Top {
                bid: Some(0.002),
                bid_size: Some(845.0),
                ask: Some(0.09),
                ask_size: Some(505.0),
            }
        );
        // Small orders that add up to the size do set the price.
        assert_eq!(book.top_at(45.0).bid, Some(0.003));
        assert_eq!(book.top_at(5.0).ask, Some(0.043));
        // No size asked for is the plain top of the book.
        assert_eq!(book.top_at(0.0), book.top());
        // A side that never holds that many shares has no quote for them.
        let deep = book.top_at(600.0);
        assert_eq!((deep.bid, deep.ask), (Some(0.002), None));
        assert_eq!(Book::default().top_at(1.0), Top::default());
        // Shortening keeps the best levels of each side.
        let short = book.shortened(1);
        assert_eq!((short.bids.len(), short.asks[0].price), (1, 0.042));
    }

    #[test]
    fn an_average_for_a_size_weighs_each_level_by_what_is_taken() {
        // 99 shares offered at 67c, then 75c: a hundred cost 67.08c a share on
        // average, though the hundredth is at 75c.
        let book = Book::new(
            vec![lv(0.66, 50.0), lv(0.60, 50.0)],
            vec![lv(0.67, 99.0), lv(0.75, 400.0)],
        );
        let at = book.average_at(100.0);
        close(at.ask.unwrap(), 0.6708);
        assert_eq!(book.top_at(100.0).ask, Some(0.75));
        // Selling a hundred fetches 63c a share: half at 66c, half at 60c.
        close(at.bid.unwrap(), 0.63);
        assert_eq!((at.bid_size, at.ask_size), (Some(100.0), Some(100.0)));
        // Within the first level the average is that level's price.
        assert_eq!(book.average_at(10.0).ask, Some(0.67));
        assert_eq!(book.average_at(0.0), book.top());
        // A side that never holds that many shares has no price for them.
        let deep = book.average_at(200.0);
        assert_eq!(deep.bid, None);
        close(deep.ask.unwrap(), (99.0 * 0.67 + 101.0 * 0.75) / 200.0);
        assert_eq!(Book::default().average_at(1.0).ask, None);
    }

    #[test]
    fn predict_fee_matches_the_documented_examples() {
        // Predict docs: 100 shares at 0.50 with a 200 bps fee pay 50 USDT for 98 shares.
        close(PREDICT.net_per_gross(0.50) * 100.0, 98.0);
        // ...and at 0.99 they pay 99 USDT for about 99.9798 shares.
        assert!((PREDICT.net_per_gross(0.99) * 100.0 - 99.9798).abs() < 1e-4);
        // So one net share at 0.50 costs 0.50 / 0.98.
        close(PREDICT.unit_cost(0.50), 0.5 / 0.98);
    }

    #[test]
    fn polymarket_fee_matches_the_documented_table() {
        // Polymarket docs, 100 shares at rate 0.05: $1.25 at 0.50, $0.80 at 0.20 and at 0.80.
        close(POLY.per_share(0.50) * 100.0, 1.25);
        close(POLY.per_share(0.20) * 100.0, 0.80);
        close(POLY.per_share(0.80) * 100.0, 0.80);
        // ...and at rate 0.01: $0.21 at 0.30.
        close(
            Fee::Polymarket {
                rate: 0.01,
                exponent: 1.0,
            }
            .per_share(0.30)
                * 100.0,
            0.21,
        );
        close(FREE.unit_cost(0.37), 0.37);
    }

    #[test]
    fn complement_does_not_leak_floating_point() {
        assert_eq!(complement(0.62), 0.38);
        assert_eq!(complement(0.989), 0.011);
        assert_eq!(complement(0.001), 0.999);
    }

    #[test]
    fn book_is_sorted_and_cleaned() {
        let book = Book::new(
            vec![lv(0.40, 10.0), lv(0.45, 5.0), lv(0.0, 9.0), lv(0.30, 0.0)],
            vec![
                lv(0.60, 1.0),
                lv(0.50, 2.0),
                lv(1.0, 3.0),
                lv(f64::NAN, 3.0),
            ],
        );
        assert_eq!(book.bids, vec![lv(0.45, 5.0), lv(0.40, 10.0)]);
        assert_eq!(book.asks, vec![lv(0.50, 2.0), lv(0.60, 1.0)]);
        assert_eq!(book.no_asks(), vec![lv(0.55, 5.0), lv(0.60, 10.0)]);
        assert_eq!(book.top().mid(), Some(0.475));
    }

    #[test]
    fn top_edge_picks_the_crossing_direction() {
        // Predict offers YES at 0.985 while Polymarket bids 0.989: buy YES on Predict, NO on Polymarket.
        let (predict, poly) = (top(0.984, 0.985), top(0.989, 0.990));
        let edge = best_top_edge(
            &predict,
            &poly,
            PREDICT,
            Fee::Polymarket {
                rate: 0.01,
                exponent: 1.0,
            },
        )
        .unwrap();
        assert_eq!(edge.dir, Direction::PredictYes);
        close(edge.yes_price, 0.985);
        close(edge.no_price, 0.011);
        close(edge.gross, 0.004);
        // fees: Predict 2% of min(p, 1-p) grossed up, Polymarket 0.01 * p * (1-p).
        let expected = 1.0 - 0.985 / (1.0 - 0.02 * 0.015 / 0.985) - (0.011 + 0.01 * 0.011 * 0.989);
        close(edge.net, expected);
        assert!(edge.net > 0.0035 && edge.net < 0.004);

        // The other way round the books do not cross.
        let other = top_edge(Direction::PolyYes, &predict, &poly, PREDICT, POLY).unwrap();
        assert!(other.gross < 0.0);
    }

    #[test]
    fn top_edge_needs_both_legs() {
        let predict = Top {
            bid: None,
            bid_size: None,
            ask: Some(0.30),
            ask_size: None,
        };
        let poly = Top {
            bid: None,
            bid_size: None,
            ask: Some(0.20),
            ask_size: None,
        };
        assert_eq!(best_top_edge(&predict, &poly, PREDICT, POLY), None);
        let poly = top(0.35, 0.36);
        let edge = best_top_edge(&predict, &poly, PREDICT, POLY).unwrap();
        assert_eq!(edge.dir, Direction::PredictYes);
        close(edge.gross, 0.05);
    }

    #[test]
    fn walk_stops_where_the_edge_runs_out() {
        // YES asks at 0.40 x100 then 0.45 x100; NO asks at 0.50 x150 then 0.56 x100. No fees.
        let yes = [lv(0.40, 100.0), lv(0.45, 100.0)];
        let no = [lv(0.50, 150.0), lv(0.56, 100.0)];
        let fill = walk(&yes, FREE, &no, FREE, 0.0);
        // 100 @ (0.40 + 0.50) = +10, then 50 @ (0.45 + 0.50) = +2.5, then 0.45 + 0.56 > 1 stops.
        close(fill.shares, 150.0);
        close(fill.profit, 12.5);
        close(fill.cost, 137.5);
        close(fill.avg_yes, (100.0 * 0.40 + 50.0 * 0.45) / 150.0);
        close(fill.avg_no, 0.50);
        close(fill.roi().unwrap(), 12.5 / 137.5);
    }

    #[test]
    fn walk_takes_nothing_without_an_edge() {
        let fill = walk(&[lv(0.50, 100.0)], FREE, &[lv(0.50, 100.0)], FREE, 0.0);
        assert_eq!(fill, Fill::default());
        assert_eq!(fill.roi(), None);
        assert_eq!(walk(&[], FREE, &[lv(0.1, 5.0)], FREE, 0.0), Fill::default());
    }

    #[test]
    fn walk_accounts_for_fees_taken_in_shares() {
        // Buying 100 YES on Predict at 0.50 nets 98 shares, so only 98 pairs can be locked.
        let fill = walk(&[lv(0.50, 100.0)], PREDICT, &[lv(0.40, 1000.0)], FREE, 0.0);
        close(fill.shares, 98.0);
        // 50 USD for the YES leg plus 98 * 0.40 for the NO leg.
        close(fill.cost, 50.0 + 98.0 * 0.40);
        close(fill.profit, 98.0 - fill.cost);
    }

    #[test]
    fn walk_moves_past_a_level_that_keeps_nothing_after_fees() {
        // 1.01e-9 shares are something, but after Predict's 2% they are nothing.
        // Judged on what was left rather than what is kept, this walk never ended.
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let yes = [lv(0.50, 1.01e-9), lv(0.50, 100.0)];
            let fill = walk(&yes, PREDICT, &[lv(0.40, 1000.0)], FREE, 0.0);
            sender.send(fill).unwrap();
        });
        let fill = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the walk to finish");
        close(fill.shares, 98.0);
        // The same when a level is left with such a remainder part-way through.
        let yes = [lv(0.50, 100.0 + 1.01e-9), lv(0.51, 100.0)];
        let no = [lv(0.40, 98.0), lv(0.41, 1000.0)];
        let fill = walk(&yes, PREDICT, &no, FREE, 0.0);
        close(fill.shares, 98.0 + 100.0 * PREDICT.net_per_gross(0.51));
    }

    #[test]
    fn buying_one_outcome_walks_its_asks_within_a_budget_or_a_price() {
        let asks = [lv(0.40, 100.0), lv(0.45, 100.0), lv(0.60, 1000.0)];
        // $60 buys the 100 at 40c and $20 worth at 45c.
        let bought = buy(&asks, FREE, Some(60.0), None);
        close(bought.shares, 100.0 + 20.0 / 0.45);
        close(bought.cost, 60.0);
        assert_eq!((bought.worst, bought.levels), (0.45, 2));
        close(bought.avg().unwrap(), 60.0 / (100.0 + 20.0 / 0.45));
        // A price limit stops at the first level that costs more.
        let capped = buy(&asks, FREE, None, Some(0.50));
        close(capped.shares, 200.0);
        assert_eq!(capped.worst, 0.45);
        // A budget larger than the book takes all of it.
        let all = buy(&asks, FREE, Some(1e9), None);
        close(all.shares, 1200.0);
        assert_eq!(buy(&[], FREE, Some(10.0), None), Buy::default());
        assert_eq!(Buy::default().avg(), None);

        // Predict takes its fee in shares: 67c NO at 200 bps costs 67.67c a share kept,
        // 2.33c under a Polymarket offer at 70c.
        let no = [lv(0.67, 100.0), lv(0.72, 100.0)];
        let bought = buy(&no, PREDICT, None, Some(0.70));
        close(bought.cost, 67.0);
        close(bought.shares, 100.0 * PREDICT.net_per_gross(0.67));
        assert!((0.70 - bought.avg().unwrap() - 0.0233).abs() < 1e-4);
    }

    #[test]
    fn the_second_outcome_is_the_first_mirrored() {
        let book = Book::new(vec![lv(0.30, 50.0), lv(0.29, 10.0)], vec![lv(0.32, 80.0)]);
        assert_eq!(Outcome::First.asks(&book), book.asks);
        assert_eq!(
            Outcome::Second.asks(&book),
            vec![lv(0.70, 50.0), lv(0.71, 10.0)]
        );
        let top = Outcome::Second.top(&book.top());
        assert_eq!(
            (top.bid, top.bid_size, top.ask, top.ask_size),
            (Some(0.68), Some(80.0), Some(0.70), Some(50.0))
        );
        assert_eq!(Outcome::First.top(&book.top()), book.top());
        assert_eq!((Outcome::First.index(), Outcome::Second.index()), (0, 1));
    }

    #[test]
    fn walk_direction_uses_the_mirrored_book() {
        let predict = Book::new(vec![lv(0.30, 50.0)], vec![lv(0.32, 80.0)]);
        let poly = Book::new(vec![lv(0.36, 60.0)], vec![lv(0.37, 40.0)]);
        // YES on Predict at 0.32, NO on Polymarket at 1 - 0.36 = 0.64: 4c gross on 60 shares.
        let a = walk_direction(
            Direction::PredictYes,
            &predict,
            &poly,
            Fee::Predict { bps: 0.0 },
            FREE,
        );
        close(a.shares, 60.0);
        close(a.profit, 60.0 * 0.04);
        // YES on Polymarket at 0.37, NO on Predict at 0.70: no edge.
        let b = walk_direction(
            Direction::PolyYes,
            &predict,
            &poly,
            Fee::Predict { bps: 0.0 },
            FREE,
        );
        assert_eq!(b, Fill::default());
    }

    #[test]
    fn hedge_bounds_bracket_the_polymarket_book() {
        let (predict, poly) = (top(0.48, 0.52), top(0.495, 0.505));
        let h = hedge(&predict, &poly, FREE);
        close(h.bid_max.unwrap(), 0.495);
        close(h.ask_min.unwrap(), 0.505);
        close(h.buy_edge.unwrap(), 0.015);
        close(h.sell_edge.unwrap(), 0.015);
        // With a fee the bounds move against the maker.
        let h = hedge(&predict, &poly, POLY);
        assert!(h.bid_max.unwrap() < 0.495 && h.ask_min.unwrap() > 0.505);
        // Joining a Predict bid above the hedge price loses money.
        let h = hedge(&top(0.50, 0.51), &poly, FREE);
        close(h.buy_edge.unwrap(), -0.005);
        assert_eq!(h.best().map(|(_, buy)| buy), Some(false));
    }

    #[test]
    fn annualized_floors_at_one_day() {
        close(annualized(0.01, 36.5), 0.1);
        close(annualized(0.01, 0.1), 3.65);
        close(annualized(0.01, -5.0), 3.65);
    }

    #[test]
    fn outcomes_align_by_name_or_fall_back_to_index() {
        assert_eq!(
            align_outcomes(["Yes", "No"], ["Yes", "No"]),
            Alignment::SameByName
        );
        assert_eq!(
            align_outcomes(["Over 2.5", "Under 2.5"], ["Over", "Under"]),
            Alignment::SameByName
        );
        assert_eq!(
            align_outcomes(["No", "Yes"], ["Yes", "No"]),
            Alignment::Reversed
        );
        assert_eq!(
            align_outcomes(["Under 2.5", "Over 2.5"], ["Over", "Under"]),
            Alignment::Reversed
        );
        // One name in common confirms the order...
        assert_eq!(
            align_outcomes(["WPG", "UTAH"], ["Jets", "Utah"]),
            Alignment::SameByName
        );
        // ...but does not overturn it: that takes both.
        assert_eq!(
            align_outcomes(["UTAH", "WPG"], ["Jets", "Utah"]),
            Alignment::SameByIndex
        );
        // The one market a single name used to reverse, wrongly: "CSU" starts
        // "CSUN Matadors", but here it is the other team, Bakersfield.
        assert_eq!(
            align_outcomes(
                ["CSUNR", "CSU"],
                ["CSUN Matadors", "Bakersfield Roadrunners"]
            ),
            Alignment::SameByIndex
        );
        // Nothing in common: trust the order.
        assert_eq!(
            align_outcomes(["BOS", "CHA"], ["Celtics", "Hornets"]),
            Alignment::SameByIndex
        );
        assert_eq!(
            align_outcomes(["Y", "N"], ["Yes", "No"]),
            Alignment::SameByIndex
        );
    }
}

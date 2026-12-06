//! Looking back at a wallet: which markets it traded on either venue, and what
//! the scanner had on record for those markets at the time.
//!
//! Both venues publish every fill with the wallets on either side of it. A
//! wallet's fills are fetched for a window of days, put under the market they
//! were made in (a Polymarket fill under the Predict market paired with it), and
//! each one is held up against the records: was an opportunity on record within
//! a few minutes of it, in the direction the fill went, or was the scanner
//! looking and saw none, or was it not looking at all.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;
use serde_json::{Value, json};

use crate::arb::Direction;
use crate::model::Catalog;
use crate::records::{Episode, Span};
use crate::translate::Translations;

/// How many wallets one lookup takes at most.
pub const MAX_ADDRESSES: usize = 3;
/// Slack around each stretch of scanning: a fill within it of a scan was being watched.
const COVERAGE_SLACK_MS: i64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Venue {
    Predict,
    Poly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Buy,
    Sell,
}

/// Whether the wallet's order was resting in the book or took from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Maker,
    Taker,
}

/// One fill of a looked-up wallet, as either venue reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct Fill {
    pub venue: Venue,
    /// The looked-up wallet it belongs to, lower case.
    pub address: String,
    /// When it settled, in unix milliseconds.
    pub at: i64,
    /// The Predict market, when the fill was on Predict.
    pub market_id: Option<u64>,
    /// The Polymarket condition: of the market itself on Polymarket, of its twin on Predict.
    pub condition_id: Option<String>,
    /// Whether the Predict market says it has a twin on Polymarket.
    pub linked: bool,
    pub title: String,
    /// The outcome bought or sold, as the venue names it.
    pub outcome: String,
    /// On Predict, whether that is the market's first outcome, the one its book is priced in.
    pub first_outcome: Option<bool>,
    /// On Polymarket, the token traded: matched against a pair to tell which outcome it is.
    pub token: Option<String>,
    pub side: Side,
    /// Known on Predict; Polymarket's feed does not say.
    pub role: Option<Role>,
    pub price: f64,
    pub shares: f64,
    pub tx: String,
}

/// What one venue gave for one wallet.
#[derive(Debug, Clone, Default)]
pub struct Fetched {
    pub fills: Vec<Fill>,
    /// Whether there was more than the page limit allowed: then the fills reach
    /// back only to the oldest of them, not to the start of the window.
    pub truncated: bool,
}

impl Fetched {
    /// When the oldest fill fetched was made.
    pub fn oldest(&self) -> Option<i64> {
        self.fills.iter().map(|f| f.at).min()
    }
}

/// The wallets a lookup asks for: every `0x` address of 40 hex digits in the
/// text, so that a profile link can be pasted as well. Lower case, without
/// repeats, at most [`MAX_ADDRESSES`].
pub fn addresses_in(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 42 <= bytes.len() {
        let hex = |b: &u8| b.is_ascii_hexdigit();
        let starts = bytes[i] == b'0' && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X');
        let bounded_before = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        let bounded_after = bytes.get(i + 42).is_none_or(|b| !b.is_ascii_alphanumeric());
        if starts && bounded_before && bounded_after && bytes[i + 2..i + 42].iter().all(hex) {
            let address = text[i..i + 42].to_ascii_lowercase();
            if !found.contains(&address) {
                found.push(address);
            }
            i += 42;
        } else {
            i += 1;
        }
    }
    found.truncate(MAX_ADDRESSES);
    found
}

/// The direction of an opportunity a fill would be one leg of. Being long the
/// first outcome on Predict, or the other one on Polymarket, is the Predict-YES
/// leg; the opposite is the Polymarket-YES one. Selling an outcome of a binary
/// market is as good as buying the other, so a sale counts as the leg of the
/// other outcome. An outcome that cannot be placed says nothing.
fn leg_of(venue: Venue, side: Side, first: Option<bool>) -> Option<Direction> {
    let long_first = first? == (side == Side::Buy);
    match (venue, long_first) {
        (Venue::Predict, true) | (Venue::Poly, false) => Some(Direction::PredictYes),
        (Venue::Predict, false) | (Venue::Poly, true) => Some(Direction::PolyYes),
    }
}

/// How a fill or a market stands against the records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// An opportunity was on record around then.
    Recorded,
    /// The scanner was looking and had none on record.
    Missed,
    /// The scanner was not looking.
    NoData,
    /// Not a market listed on both venues, so not one the scanner watches.
    Untracked,
}

/// What a market is to the scanner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    /// Listed on both venues, on the board now.
    Pair,
    /// Only on Predict.
    Solo,
    /// Listed on both venues but no longer on the board, ended or delisted.
    Gone,
    /// Only on Polymarket.
    PolyOnly,
}

/// The records the lookup draws on, read for the window of the fills.
pub struct OnRecord {
    pub episodes: Vec<Episode>,
    pub coverage: Vec<Span>,
}

/// One market of a looked-up wallet, with its fills held up against the records.
struct Market<'a> {
    market_id: Option<u64>,
    condition_id: Option<String>,
    title: String,
    kind: Kind,
    fills: Vec<&'a Fill>,
    /// For each fill, whether its outcome is Predict's first one.
    firsts: Vec<Option<bool>>,
}

/// Puts the fills under their markets and holds each against the records.
/// `window_ms` is how far from an opportunity on record a fill may be and still
/// count as made at the time.
pub fn analyse(
    fills: &[Fill],
    catalog: &Catalog,
    translations: &Translations,
    records: &OnRecord,
    window_ms: i64,
) -> (Vec<Value>, Value) {
    let pairs_by_id: HashMap<u64, usize> = catalog
        .pairs
        .iter()
        .enumerate()
        .map(|(i, p)| (p.id, i))
        .collect();
    let pairs_by_condition: HashMap<String, usize> = catalog
        .pairs
        .iter()
        .enumerate()
        .map(|(i, p)| (p.poly_condition_id.to_lowercase(), i))
        .collect();
    let solos: HashSet<u64> = catalog.solos.iter().map(|s| s.id).collect();
    // A pair that has left the board can still be known from its records.
    let recorded_markets: HashMap<String, u64> = records
        .episodes
        .iter()
        .map(|e| (e.condition_id.clone(), e.market_id))
        .collect();
    let linked_ids: HashSet<u64> = fills
        .iter()
        .filter(|f| f.linked)
        .filter_map(|f| f.market_id)
        .chain(records.episodes.iter().map(|e| e.market_id))
        .collect();

    // Group by the Predict market where there is one, by the condition otherwise.
    let mut markets: BTreeMap<String, Market> = BTreeMap::new();
    for fill in fills {
        let condition = fill.condition_id.as_ref().map(|c| c.to_lowercase());
        let pair = fill
            .market_id
            .and_then(|id| pairs_by_id.get(&id))
            .or_else(|| condition.as_ref().and_then(|c| pairs_by_condition.get(c)))
            .map(|&i| &catalog.pairs[i]);
        let market_id = fill.market_id.or(pair.map(|p| p.id)).or_else(|| {
            condition
                .as_ref()
                .and_then(|c| recorded_markets.get(c).copied())
        });
        let condition = condition.or_else(|| pair.map(|p| p.poly_condition_id.to_lowercase()));
        let kind = match (market_id, pair) {
            (_, Some(_)) => Kind::Pair,
            (Some(id), None) if linked_ids.contains(&id) => Kind::Gone,
            (Some(id), None) if solos.contains(&id) => Kind::Solo,
            (Some(_), None) if fill.venue == Venue::Poly => Kind::Gone,
            (Some(_), None) => Kind::Solo,
            (None, None) => Kind::PolyOnly,
        };
        // Which outcome a Polymarket token is, only a pair can say.
        let first = match fill.venue {
            Venue::Predict => fill.first_outcome,
            Venue::Poly => pair
                .zip(fill.token.as_ref())
                .map(|(p, token)| *token == p.poly_token),
        };
        let key = match market_id {
            Some(id) => format!("p{id}"),
            None => format!("c{}", condition.clone().unwrap_or_default()),
        };
        let market = markets.entry(key).or_insert_with(|| Market {
            market_id,
            condition_id: condition.clone(),
            title: pair.map_or_else(|| fill.title.clone(), |p| p.question.clone()),
            kind,
            fills: Vec::new(),
            firsts: Vec::new(),
        });
        if market.condition_id.is_none() {
            market.condition_id = condition;
        }
        if market.title.is_empty() {
            market.title = fill.title.clone();
        }
        // A Predict fill knows best whether the market has a twin.
        if fill.venue == Venue::Predict && kind == Kind::Gone {
            market.kind = Kind::Gone;
        }
        market.fills.push(fill);
        market.firsts.push(first);
    }

    let mut tally: BTreeMap<Verdict, usize> = BTreeMap::new();
    let mut fills_on_record = 0;
    let mut rows: Vec<Value> = markets
        .into_values()
        .map(|market| {
            let row = market_json(
                &market,
                catalog,
                &pairs_by_id,
                translations,
                records,
                window_ms,
            );
            *tally.entry(row.0).or_default() += 1;
            fills_on_record += row.1;
            row.2
        })
        .collect();
    // Latest trading first.
    rows.sort_by(|a, b| b["last_at"].as_i64().cmp(&a["last_at"].as_i64()));
    let count = |verdict| tally.get(&verdict).copied().unwrap_or(0);
    let summary = json!({
        "markets": rows.len(),
        "fills": fills.len(),
        "fills_recorded": fills_on_record,
        "recorded": count(Verdict::Recorded),
        "missed": count(Verdict::Missed),
        "no_data": count(Verdict::NoData),
        "untracked": count(Verdict::Untracked),
    });
    (rows, summary)
}

/// A market as a row: its verdict, how many of its fills were on record, and the JSON.
fn market_json(
    market: &Market,
    catalog: &Catalog,
    pairs_by_id: &HashMap<u64, usize>,
    translations: &Translations,
    records: &OnRecord,
    window_ms: i64,
) -> (Verdict, usize, Value) {
    let tracked = matches!(market.kind, Kind::Pair | Kind::Gone);
    let episodes: Vec<&Episode> = records
        .episodes
        .iter()
        .filter(|e| {
            market.market_id == Some(e.market_id)
                || market.condition_id.as_deref() == Some(e.condition_id.as_str())
        })
        .collect();
    let covered = |at: i64| {
        records
            .coverage
            .iter()
            .any(|span| span.holds(at, COVERAGE_SLACK_MS))
    };

    let mut verdict = Verdict::Untracked;
    let mut on_record = 0;
    let mut used: Vec<usize> = Vec::new();
    let mut fills: Vec<Value> = Vec::new();
    for (fill, first) in market.fills.iter().zip(&market.firsts) {
        let dir = leg_of(fill.venue, fill.side, *first);
        // The episode nearest in time, within the window.
        let nearest = episodes
            .iter()
            .enumerate()
            .map(|(i, e)| (i, distance(fill.at, e)))
            .filter(|(_, d)| d.abs() <= window_ms)
            .min_by_key(|(_, d)| d.abs());
        let fill_verdict = match (tracked, nearest) {
            (false, _) => Verdict::Untracked,
            (true, Some(_)) => Verdict::Recorded,
            (true, None) if covered(fill.at) => Verdict::Missed,
            (true, None) => Verdict::NoData,
        };
        verdict = verdict.min(fill_verdict);
        on_record += usize::from(fill_verdict == Verdict::Recorded);
        if let Some((i, _)) = nearest
            && !used.contains(&i)
        {
            used.push(i);
        }
        fills.push(json!({
            "venue": fill.venue,
            "address": fill.address,
            "at": fill.at,
            "role": fill.role,
            "side": fill.side,
            "outcome": fill.outcome,
            "first": first,
            "price": round(fill.price, 6),
            "shares": round(fill.shares, 4),
            "usd": round(fill.price * fill.shares, 2),
            "tx": fill.tx,
            "dir": dir,
            "verdict": fill_verdict,
            "record": nearest.map(|(i, _)| i),
            // Before the episode began (negative), during it (0), or after it ended.
            "offset_ms": nearest.map(|(_, d)| d),
            "dir_match": nearest.zip(dir).map(|((i, _), dir)| episodes[i].dir == dir),
        }));
    }

    // What the wallet bought of each outcome, across both venues.
    let mut buys = [(0.0, 0.0); 2];
    for (fill, first) in market.fills.iter().zip(&market.firsts) {
        if fill.side == Side::Buy
            && let Some(first) = first
        {
            let bucket = &mut buys[usize::from(!*first)];
            bucket.0 += fill.shares;
            bucket.1 += fill.shares * fill.price;
        }
    }
    let side_json = |(shares, cost): (f64, f64)| {
        (shares > 0.0)
            .then(|| json!({ "shares": round(shares, 2), "avg": round(cost / shares, 5) }))
    };
    let pair_cost =
        (buys[0].0 > 0.0 && buys[1].0 > 0.0).then(|| buys[0].1 / buys[0].0 + buys[1].1 / buys[1].0);

    let pair = market
        .market_id
        .and_then(|id| pairs_by_id.get(&id))
        .map(|&i| &catalog.pairs[i]);
    let translated = market.market_id.and_then(|id| translations.get(id));
    let first_at = market.fills.iter().map(|f| f.at).min().unwrap_or_default();
    let last_at = market.fills.iter().map(|f| f.at).max().unwrap_or_default();
    let volume: f64 = market.fills.iter().map(|f| f.price * f.shares).sum();
    let row = json!({
        "market_id": market.market_id,
        "condition_id": market.condition_id,
        "title": market.title,
        "title_zh": translated.map(|t| &t.question),
        "outcomes": pair.map(|p| &p.predict_outcomes),
        "outcomes_zh": translated.and_then(|t| t.outcomes.as_ref()),
        "kind": market.kind,
        "tracked": tracked,
        "verdict": verdict,
        "first_at": first_at,
        "last_at": last_at,
        "volume": round(volume, 2),
        "buys": {
            "first": side_json(buys[0]),
            "second": side_json(buys[1]),
            "pair_cost": pair_cost.map(|c| round(c, 5)),
            "matched": pair_cost.map(|_| round(buys[0].0.min(buys[1].0), 2)),
        },
        "predict_url": pair.map(|p| &p.predict_url),
        "poly_url": pair.map(|p| &p.poly_url),
        "fills": fills,
        "records": episodes.iter().map(|e| episode_json(e)).collect::<Vec<_>>(),
        "records_near": used.len(),
    });
    (verdict, on_record, row)
}

/// How far a moment is from an episode: 0 inside it, negative before it began,
/// positive after it ended.
fn distance(at: i64, episode: &Episode) -> i64 {
    if at < episode.first_seen {
        at - episode.first_seen
    } else if at > episode.last_seen {
        at - episode.last_seen
    } else {
        0
    }
}

pub fn episode_json(e: &Episode) -> Value {
    json!({
        "market_id": e.market_id,
        "condition_id": e.condition_id,
        "question": e.question,
        "first_seen": e.first_seen,
        "last_seen": e.last_seen,
        "scans": e.scans,
        "resolving": e.resolving,
        "dir": e.dir,
        "peak_net": round(e.peak_net, 5),
        "yes_price": e.yes_price,
        "no_price": e.no_price,
        "best_profit": e.best_profit.map(|v| round(v, 2)),
        "best_shares": e.best_shares.map(|v| round(v, 2)),
        "best_cost": e.best_cost.map(|v| round(v, 2)),
    })
}

fn round(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round() / scale + 0.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Pair;
    use std::time::Duration;

    const T0: i64 = 1_800_000_000_000;
    const MINUTE: i64 = 60_000;
    const A: &str = "0x00000000000000000000000000000000000000aa";

    #[test]
    fn addresses_are_picked_out_of_whatever_was_pasted() {
        let text = "https://predict.fun/profile/0xAbCdEf0123456789abcdef0123456789ABCDEF01, \
                    polymarket.com/profile/0x1111111111111111111111111111111111111111?tab=activity \
                    0xabcdef0123456789abcdef0123456789abcdef01";
        assert_eq!(
            addresses_in(text),
            [
                "0xabcdef0123456789abcdef0123456789abcdef01",
                "0x1111111111111111111111111111111111111111"
            ]
        );
        // Too short, too long, or not hex: not an address.
        assert!(addresses_in("0x1234").is_empty());
        assert!(addresses_in("0x11111111111111111111111111111111111111112").is_empty());
        assert!(addresses_in("0xg111111111111111111111111111111111111111").is_empty());
        let many = (1..=5)
            .map(|k| format!("0x{:040x}", k))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(addresses_in(&many).len(), MAX_ADDRESSES);
    }

    #[test]
    fn a_buy_is_the_leg_of_one_direction() {
        assert_eq!(
            leg_of(Venue::Predict, Side::Buy, Some(true)),
            Some(Direction::PredictYes)
        );
        assert_eq!(
            leg_of(Venue::Poly, Side::Buy, Some(false)),
            Some(Direction::PredictYes)
        );
        assert_eq!(
            leg_of(Venue::Predict, Side::Buy, Some(false)),
            Some(Direction::PolyYes)
        );
        assert_eq!(
            leg_of(Venue::Poly, Side::Buy, Some(true)),
            Some(Direction::PolyYes)
        );
        // Selling YES is as good as buying NO.
        assert_eq!(
            leg_of(Venue::Predict, Side::Sell, Some(true)),
            Some(Direction::PolyYes)
        );
        assert_eq!(
            leg_of(Venue::Poly, Side::Sell, Some(true)),
            Some(Direction::PredictYes)
        );
        assert_eq!(leg_of(Venue::Poly, Side::Buy, None), None);
    }

    fn pair(id: u64, condition: &str) -> Pair {
        let market: crate::predict::Market = serde_json::from_value(serde_json::json!({
            "id": id, "question": format!("Question {id}?"),
            "outcomes": [{"name": "Yes", "indexSet": 1}, {"name": "No", "indexSet": 2}],
            "polymarketConditionIds": [condition]
        }))
        .unwrap();
        let twin: crate::polymarket::GammaMarket = serde_json::from_value(serde_json::json!({
            "conditionId": condition, "outcomes": ["Yes", "No"], "clobTokenIds": ["yes-token", "no-token"]
        }))
        .unwrap();
        Pair::build(&market, &twin, T0 / 1000).unwrap()
    }

    fn fill(venue: Venue, at: i64, market_id: Option<u64>, condition: &str) -> Fill {
        Fill {
            venue,
            address: A.into(),
            at,
            market_id,
            condition_id: Some(condition.into()),
            linked: true,
            title: "As the venue titles it".into(),
            outcome: "Yes".into(),
            first_outcome: Some(true),
            token: None,
            side: Side::Buy,
            role: Some(Role::Taker),
            price: 0.40,
            shares: 100.0,
            tx: "0xtx".into(),
        }
    }

    fn episode(market_id: u64, condition: &str, from: i64, to: i64, dir: Direction) -> Episode {
        Episode {
            market_id,
            condition_id: condition.into(),
            question: format!("Question {market_id}?"),
            first_seen: from,
            last_seen: to,
            scans: 3,
            resolving: false,
            dir,
            peak_net: 0.012,
            yes_price: 0.40,
            no_price: 0.58,
            best_profit: Some(4.0),
            best_shares: Some(300.0),
            best_cost: Some(296.0),
        }
    }

    #[test]
    fn fills_are_held_up_against_what_was_on_record() {
        let catalog = Catalog {
            pairs: vec![pair(1, "0xc1"), pair(2, "0xc2")],
            complete: true,
            ..Catalog::default()
        };
        let records = OnRecord {
            episodes: vec![episode(
                1,
                "0xc1",
                T0,
                T0 + 10 * MINUTE,
                Direction::PredictYes,
            )],
            // Scanning ran for the first hour only.
            coverage: vec![Span {
                from: T0 - 30 * MINUTE,
                to: T0 + 60 * MINUTE,
            }],
        };
        let mut hedge = fill(Venue::Poly, T0 + 12 * MINUTE, None, "0xC1");
        hedge.token = Some("no-token".into());
        hedge.price = 0.57;
        hedge.role = None;
        let fills = vec![
            // On market 1: a Predict YES buy during the episode, its Polymarket NO hedge just after.
            fill(Venue::Predict, T0 + 5 * MINUTE, Some(1), "0xc1"),
            hedge,
            // On market 2: one while scanning saw nothing, one after scanning stopped.
            fill(Venue::Predict, T0 + 20 * MINUTE, Some(2), "0xc2"),
            fill(Venue::Predict, T0 + 3 * 60 * MINUTE, Some(2), "0xc2"),
            // A market only on Polymarket.
            fill(Venue::Poly, T0, None, "0xff"),
        ];
        let (rows, summary) = analyse(
            &fills,
            &catalog,
            &Translations::default(),
            &records,
            5 * MINUTE,
        );
        assert_eq!(summary["markets"], 3);
        assert_eq!(
            (
                summary["recorded"].as_u64(),
                summary["missed"].as_u64(),
                summary["untracked"].as_u64()
            ),
            (Some(1), Some(1), Some(1))
        );
        assert_eq!(summary["fills_recorded"], 2);

        let by_id = |id: u64| rows.iter().find(|r| r["market_id"] == id).unwrap();
        let one = by_id(1);
        assert_eq!(one["verdict"], "recorded");
        assert_eq!(one["title"], "Question 1?");
        // Both fills match the episode and its direction; the hedge came two minutes after it ended.
        assert_eq!(one["fills"][0]["offset_ms"], 0);
        assert_eq!(one["fills"][0]["dir"], "predict_yes");
        assert_eq!(one["fills"][0]["dir_match"], true);
        assert_eq!(one["fills"][1]["venue"], "poly");
        assert_eq!(one["fills"][1]["first"], false);
        assert_eq!(one["fills"][1]["offset_ms"], 2 * MINUTE);
        assert_eq!(one["fills"][1]["dir_match"], true);
        // Bought YES at 40 and NO at 57: 97 cents a pair, a hundred pairs.
        assert_eq!(one["buys"]["pair_cost"], 0.97);
        assert_eq!(one["buys"]["matched"], 100.0);
        assert_eq!(one["records"].as_array().unwrap().len(), 1);

        let two = by_id(2);
        assert_eq!(two["verdict"], "missed");
        assert_eq!(two["fills"][0]["verdict"], "missed");
        assert_eq!(two["fills"][1]["verdict"], "no_data");
        assert_eq!(two["buys"]["pair_cost"], Value::Null);

        let poly_only = rows.iter().find(|r| r["kind"] == "poly_only").unwrap();
        assert_eq!(
            (
                poly_only["verdict"].as_str(),
                poly_only["tracked"].as_bool()
            ),
            (Some("untracked"), Some(false))
        );
        // Latest trading first.
        assert_eq!(rows[0]["market_id"], 2);
    }

    #[test]
    fn a_market_off_the_board_is_known_by_its_records_or_its_link() {
        let catalog = Catalog {
            solos: vec![],
            complete: true,
            ..Catalog::default()
        };
        let records = OnRecord {
            episodes: vec![episode(7, "0xc7", T0, T0 + MINUTE, Direction::PolyYes)],
            coverage: vec![Span {
                from: T0 - MINUTE,
                to: T0 + 2 * MINUTE,
            }],
        };
        // A Polymarket fill on a market that ended: its Predict twin comes from the records.
        let mut poly = fill(Venue::Poly, T0, None, "0xc7");
        poly.token = Some("whatever".into());
        // A Predict fill on a market without a twin, and one on a linked market that ended.
        let mut solo = fill(Venue::Predict, T0, Some(8), "");
        solo.linked = false;
        solo.condition_id = None;
        let gone = fill(Venue::Predict, T0, Some(9), "0xc9");
        let (rows, _) = analyse(
            &[poly, solo, gone],
            &catalog,
            &Translations::default(),
            &records,
            MINUTE,
        );
        let by_id = |id: u64| rows.iter().find(|r| r["market_id"] == id).unwrap();
        assert_eq!(
            (by_id(7)["kind"].as_str(), by_id(7)["verdict"].as_str()),
            (Some("gone"), Some("recorded"))
        );
        // Which outcome a token is cannot be told without the pair, so no direction either.
        assert_eq!(by_id(7)["fills"][0]["dir_match"], Value::Null);
        assert_eq!(
            (by_id(8)["kind"].as_str(), by_id(8)["verdict"].as_str()),
            (Some("solo"), Some("untracked"))
        );
        assert_eq!(
            (by_id(9)["kind"].as_str(), by_id(9)["verdict"].as_str()),
            (Some("gone"), Some("missed"))
        );
        let _ = Duration::ZERO;
    }
}

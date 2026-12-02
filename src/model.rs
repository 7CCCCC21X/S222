//! The scanner's view of the world: matched markets and their latest prices.

use std::sync::Arc;

use serde::Serialize;

use crate::arb::{self, Alignment, Book, Direction, Fee, Fill, Hedge, Top, TopEdge};
use crate::polymarket::GammaMarket;
use crate::predict::Market;

/// Coarse topic of a pair, used to filter the board.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Group {
    Sports,
    Esports,
    Politics,
    Crypto,
    Economics,
    Finance,
    Tech,
    Culture,
    Weather,
    Other,
}

impl Group {
    pub const ALL: [Group; 10] = [
        Group::Sports,
        Group::Esports,
        Group::Politics,
        Group::Crypto,
        Group::Economics,
        Group::Finance,
        Group::Tech,
        Group::Culture,
        Group::Weather,
        Group::Other,
    ];

    /// The name this group is filtered by and serialised as.
    pub fn key(self) -> &'static str {
        match self {
            Group::Sports => "sports",
            Group::Esports => "esports",
            Group::Politics => "politics",
            Group::Crypto => "crypto",
            Group::Economics => "economics",
            Group::Finance => "finance",
            Group::Tech => "tech",
            Group::Culture => "culture",
            Group::Weather => "weather",
            Group::Other => "other",
        }
    }

    /// Polymarket names each fee schedule after its category (`sports_fees_v3`,
    /// `politics_elections_fees`), which is the best topic label either API offers.
    /// Predict's variant tells esports from the other sports.
    fn classify(poly_fee_type: Option<&str>, predict_variant: &str) -> Group {
        let fee_type = poly_fee_type.unwrap_or_default();
        let topic = |prefix: &str| fee_type.starts_with(prefix);
        if predict_variant.starts_with("ESPORTS") {
            Group::Esports
        } else if topic("sports") || predict_variant.starts_with("SPORTS") {
            Group::Sports
        } else if topic("politics") {
            Group::Politics
        } else if topic("crypto") || predict_variant == "CRYPTO_UP_DOWN" {
            Group::Crypto
        } else if topic("economics") {
            Group::Economics
        } else if topic("finance") || predict_variant == "UP_DOWN" {
            // Up/down rounds outside crypto follow stocks, gold and oil.
            Group::Finance
        } else if topic("tech") {
            Group::Tech
        } else if topic("culture") {
            Group::Culture
        } else if topic("weather") {
            Group::Weather
        } else {
            Group::Other
        }
    }
}

/// One question listed on both venues, with what is needed to price it on each.
#[derive(Debug, Clone)]
pub struct Pair {
    /// Predict market id. Also this pair's id in the API.
    pub id: u64,
    pub question: String,
    pub group: Group,
    pub variant: String,
    /// An outcome has been proposed on Predict and resolution is under way.
    pub resolving: bool,
    pub neg_risk: bool,
    pub yield_bearing: bool,
    /// Predict's category for this market: its page there, and the unit translations come in.
    pub category_slug: String,
    pub predict_url: String,
    /// Names of the two outcomes on Predict. Prices are quoted in the first.
    pub predict_outcomes: [String; 2],
    pub predict_fee_bps: f64,
    pub predict_precision: u8,
    pub predict_liquidity: f64,
    pub predict_volume24h: f64,
    /// Reward points per hour for resting orders, while a reward period runs.
    pub reward_rate: Option<f64>,

    pub poly_condition_id: String,
    pub poly_question: String,
    pub poly_url: String,
    /// Polymarket's outcome names, reordered to line up with `predict_outcomes`.
    pub poly_outcomes: [String; 2],
    /// CLOB token of the outcome that matches Predict's first one.
    pub poly_token: String,
    /// Whether the outcome names confirmed the line-up, or only their order did.
    pub aligned_by_name: bool,
    pub poly_fee_rate: f64,
    pub poly_fee_exponent: f64,
    pub poly_fee_type: Option<String>,
    pub poly_liquidity: f64,
    pub poly_volume24h: f64,
    /// When Polymarket expects the market to end, in unix seconds.
    pub end_ts: Option<i64>,
    /// Kick-off of the fixture, for sports markets, in unix seconds.
    pub game_start_ts: Option<i64>,
}

impl Pair {
    /// Joins a Predict market with its Polymarket twin. `None` when either side is
    /// not a plain two-outcome market.
    pub fn build(market: &Market, twin: &GammaMarket) -> Option<Pair> {
        let predict_outcomes = market.outcome_names()?;
        let [first, second] = <[String; 2]>::try_from(twin.outcomes.clone()).ok()?;
        let [first_token, second_token] =
            <[String; 2]>::try_from(twin.clob_token_ids.clone()).ok()?;
        let predict_names = [predict_outcomes[0].as_str(), predict_outcomes[1].as_str()];
        let alignment = arb::align_outcomes(predict_names, [&first, &second]);
        let (poly_outcomes, poly_token) = match alignment {
            Alignment::Reversed => ([second, first], second_token),
            Alignment::SameByName | Alignment::SameByIndex => ([first, second], first_token),
        };
        if poly_token.is_empty() {
            return None;
        }
        let (poly_fee_rate, poly_fee_exponent) = twin.taker_fee();
        let stats = market.stats.unwrap_or_default();
        Some(Pair {
            id: market.id,
            question: display_question(market),
            group: Group::classify(twin.fee_type.as_deref(), &market.market_variant),
            variant: market.market_variant.clone(),
            resolving: is_resolving(market),
            neg_risk: market.is_neg_risk,
            yield_bearing: market.is_yield_bearing,
            category_slug: market.category_slug.clone(),
            predict_url: predict_url(&market.category_slug),
            predict_outcomes,
            predict_fee_bps: market.fee_rate_bps,
            predict_precision: market.decimal_precision.unwrap_or(2),
            predict_liquidity: stats.total_liquidity_usd,
            predict_volume24h: stats.volume24h_usd,
            reward_rate: reward_rate(market),
            poly_condition_id: twin.condition_id.clone(),
            poly_question: twin.question.clone(),
            poly_url: twin.url(),
            poly_outcomes,
            poly_token,
            aligned_by_name: alignment != Alignment::SameByIndex,
            poly_fee_rate,
            poly_fee_exponent,
            poly_fee_type: twin.fee_type.clone(),
            poly_liquidity: twin.liquidity_num.unwrap_or(0.0),
            poly_volume24h: twin.volume24hr.unwrap_or(0.0),
            end_ts: twin.end_time().map(|t| t.timestamp()),
            game_start_ts: twin.game_start().map(|t| t.timestamp()),
        })
    }

    pub fn predict_fee(&self) -> Fee {
        Fee::Predict {
            bps: self.predict_fee_bps,
        }
    }

    pub fn poly_fee(&self) -> Fee {
        Fee::Polymarket {
            rate: self.poly_fee_rate,
            exponent: self.poly_fee_exponent,
        }
    }

    /// Days until Polymarket expects the market to end. Negative once that has passed.
    pub fn days_left(&self, now_secs: i64) -> Option<f64> {
        self.end_ts.map(|end| (end - now_secs) as f64 / 86_400.0)
    }

    /// Whether this is a market on a single fixture (a game or a match), as opposed
    /// to one on a season, a tournament or anything outside sports.
    pub fn is_match(&self) -> bool {
        self.game_start_ts.is_some()
    }

    /// Whether the fixture a sports market is about has kicked off.
    pub fn in_play(&self, now_secs: i64) -> bool {
        self.game_start_ts.is_some_and(|start| start <= now_secs)
    }
}

fn predict_url(category_slug: &str) -> String {
    format!("https://predict.fun/market/{category_slug}")
}

fn display_question(market: &Market) -> String {
    if market.question.is_empty() {
        market.title.clone()
    } else {
        market.question.clone()
    }
}

/// An outcome has been proposed on Predict and resolution is under way.
fn is_resolving(market: &Market) -> bool {
    matches!(market.status.as_str(), "PRICE_PROPOSED" | "PRICE_DISPUTED")
}

/// Reward points per hour, while a reward period runs.
fn reward_rate(market: &Market) -> Option<f64> {
    let period = market.rewards.as_ref()?.current.as_ref()?;
    Some(period.hourly_rate).filter(|rate| *rate > 0.0)
}

/// A market that only Predict lists: nothing to compare it with, but a book to quote on.
#[derive(Debug, Clone)]
pub struct Solo {
    /// Predict market id.
    pub id: u64,
    pub question: String,
    pub group: Group,
    pub variant: String,
    /// One round of a recurring up/down series, alive for minutes to a day.
    pub round: bool,
    pub resolving: bool,
    pub category_slug: String,
    pub url: String,
    pub outcomes: [String; 2],
    pub fee_bps: f64,
    pub precision: u8,
    pub liquidity: f64,
    pub volume24h: f64,
    pub reward_rate: Option<f64>,
}

impl Solo {
    /// `None` when the market is not a plain two-outcome one.
    pub fn build(market: &Market) -> Option<Solo> {
        let stats = market.stats.unwrap_or_default();
        Some(Solo {
            id: market.id,
            question: display_question(market),
            group: Group::classify(None, &market.market_variant),
            round: market.series_slug.is_some() || market.market_variant.ends_with("UP_DOWN"),
            variant: market.market_variant.clone(),
            resolving: is_resolving(market),
            category_slug: market.category_slug.clone(),
            url: predict_url(&market.category_slug),
            outcomes: market.outcome_names()?,
            fee_bps: market.fee_rate_bps,
            precision: market.decimal_precision.unwrap_or(2),
            liquidity: stats.total_liquidity_usd,
            volume24h: stats.volume24h_usd,
            reward_rate: reward_rate(market),
        })
    }
}

/// The matched markets, rebuilt from both venues' listings every few minutes.
#[derive(Debug, Default)]
pub struct Catalog {
    pub pairs: Vec<Pair>,
    /// Markets open on Predict with no Polymarket twin.
    pub solos: Vec<Solo>,
    /// When this catalog was built, in unix milliseconds.
    pub built_at: i64,
    /// `false` while the very first listing is still being paged through.
    pub complete: bool,
    /// Markets accepting orders on Predict.
    pub predict_open: usize,
    /// Of those, the ones Predict links to a Polymarket condition.
    pub linked: usize,
}

/// What a taker can lock in on a pair right now, from both full order books.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Depth {
    pub dir: Direction,
    #[serde(flatten)]
    pub fill: Fill,
}

/// Latest prices of one pair and what follows from them.
#[derive(Debug, Clone, Copy, Default)]
pub struct PairState {
    pub predict: Top,
    /// Sizes are only known for pairs whose books were fetched.
    pub poly: Top,
    /// Best direction at the top of both books.
    pub edge: Option<TopEdge>,
    /// Present for pairs whose full books were walked and still crossed.
    pub depth: Option<Depth>,
    pub hedge: Hedge,
}

impl PairState {
    pub fn from_tops(pair: &Pair, predict: Top, poly: Top) -> PairState {
        PairState {
            predict,
            poly,
            edge: arb::best_top_edge(&predict, &poly, pair.predict_fee(), pair.poly_fee()),
            depth: None,
            hedge: arb::hedge(&predict, &poly, pair.poly_fee()),
        }
    }

    pub fn from_books(pair: &Pair, predict: &Book, poly: &Book) -> PairState {
        let mut state = PairState::from_tops(pair, predict.top(), poly.top());
        state.depth = best_depth(pair, predict, poly);
        state
    }

    /// `Predict mid - Polymarket mid`, when both books are two-sided.
    pub fn gap(&self) -> Option<f64> {
        Some(self.predict.mid()? - self.poly.mid()?)
    }

    pub fn two_sided(&self) -> bool {
        self.predict.two_sided() && self.poly.two_sided()
    }

    /// The better maker edge, see [`Hedge::best`].
    pub fn maker_edge(&self) -> Option<f64> {
        self.hedge.best().map(|(edge, _)| edge)
    }
}

/// Walks both directions and keeps the one that locks in more. `None` when the
/// books do not cross after fees.
pub fn best_depth(pair: &Pair, predict: &Book, poly: &Book) -> Option<Depth> {
    [Direction::PredictYes, Direction::PolyYes]
        .into_iter()
        .map(|dir| Depth {
            dir,
            fill: arb::walk_direction(dir, predict, poly, pair.predict_fee(), pair.poly_fee()),
        })
        .filter(|depth| depth.fill.profit > 0.0)
        .max_by(|a, b| a.fill.profit.total_cmp(&b.fill.profit))
}

/// Opportunities smaller than this many USD are not counted in the headline figures.
pub const MIN_COUNTED_PROFIT: f64 = 1.0;

/// Headline figures of one scan. Markets whose resolution is under way are left
/// out of the opportunity figures, as they are left off the board by default.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Totals {
    /// Matched pairs.
    pub pairs: usize,
    /// Pairs quoted on both sides on both venues.
    pub two_sided: usize,
    /// Pairs whose books cross after fees for at least [`MIN_COUNTED_PROFIT`].
    pub arbs: usize,
    /// USD those pairs lock in, summed.
    pub profit: f64,
    /// USD they tie up until resolution, summed.
    pub capital: f64,
    /// The best annualised return among them.
    pub best_apy: Option<f64>,
}

/// The result of one scan: every pair with its latest prices.
#[derive(Debug)]
pub struct Snapshot {
    /// When prices were read, in unix milliseconds.
    pub at: i64,
    pub catalog: Arc<Catalog>,
    /// One state per pair, in the catalog's order.
    pub states: Vec<PairState>,
    /// Best bid and ask of each Predict-only market, in the catalog's order.
    pub solo_tops: Vec<Top>,
    pub totals: Totals,
    /// How long the scan took.
    pub took_ms: u64,
    /// Pairs with a positive edge whose books were not fetched, because more pairs
    /// crossed than one scan looks at.
    pub depth_skipped: usize,
}

impl Snapshot {
    pub fn totals_of(pairs: &[Pair], states: &[PairState], now_secs: i64) -> Totals {
        let mut totals = Totals {
            pairs: states.len(),
            ..Totals::default()
        };
        for (pair, state) in pairs.iter().zip(states) {
            totals.two_sided += usize::from(state.two_sided());
            let Some(depth) = state
                .depth
                .filter(|d| d.fill.profit >= MIN_COUNTED_PROFIT && !pair.resolving)
            else {
                continue;
            };
            totals.arbs += 1;
            totals.profit += depth.fill.profit;
            totals.capital += depth.fill.cost;
            let apy = depth
                .fill
                .roi()
                .zip(pair.days_left(now_secs))
                .map(|(roi, days)| arb::annualized(roi, days));
            totals.best_apy = match (totals.best_apy, apy) {
                (Some(best), Some(apy)) => Some(best.max(apy)),
                (best, apy) => best.or(apy),
            };
        }
        totals
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arb::Level;

    fn market(json: serde_json::Value) -> Market {
        serde_json::from_value(json).unwrap()
    }

    fn twin(json: serde_json::Value) -> GammaMarket {
        serde_json::from_value(json).unwrap()
    }

    fn sample_pair() -> Pair {
        let market = market(serde_json::json!({
            "id": 42, "question": "Will it rain?", "title": "Rain", "status": "REGISTERED", "tradingStatus": "OPEN",
            "feeRateBps": 200, "decimalPrecision": 3, "categorySlug": "rain", "marketVariant": "DEFAULT",
            "outcomes": [{"name": "Yes", "indexSet": 1}, {"name": "No", "indexSet": 2}],
            "polymarketConditionIds": ["0xabc"],
            "stats": {"totalLiquidityUsd": 10.0, "volumeTotalUsd": 5.0, "volume24hUsd": 2.0},
            "rewards": {"current": {"hourlyRate": 40}}
        }));
        let twin = twin(serde_json::json!({
            "conditionId": "0xabc", "question": "Will it rain?", "slug": "rain", "outcomes": "[\"Yes\",\"No\"]",
            "clobTokenIds": "[\"111\",\"222\"]", "endDate": "2027-01-01T00:00:00Z", "feesEnabled": true,
            "feeType": "weather_fees", "feeSchedule": {"rate": 0.01, "exponent": 1}, "liquidityNum": 99.5,
            "events": [{"slug": "weather"}]
        }));
        Pair::build(&market, &twin).unwrap()
    }

    #[test]
    fn builds_a_pair_from_both_listings() {
        let pair = sample_pair();
        assert_eq!(
            (pair.id, pair.group, pair.poly_token.as_str()),
            (42, Group::Weather, "111")
        );
        assert!(pair.aligned_by_name && !pair.resolving);
        assert_eq!(pair.predict_url, "https://predict.fun/market/rain");
        assert_eq!(pair.poly_url, "https://polymarket.com/event/weather/rain");
        assert_eq!(pair.reward_rate, Some(40.0));
        assert_eq!(
            pair.poly_fee(),
            Fee::Polymarket {
                rate: 0.01,
                exponent: 1.0
            }
        );
        assert_eq!(pair.days_left(pair.end_ts.unwrap() - 43_200), Some(0.5));
    }

    #[test]
    fn reversed_outcomes_pick_the_other_token() {
        let market = market(serde_json::json!({
            "id": 1, "question": "Totals", "marketVariant": "SPORTS_MATCH", "status": "PRICE_PROPOSED",
            "outcomes": [{"name": "Under 2.5", "indexSet": 1}, {"name": "Over 2.5", "indexSet": 2}],
            "polymarketConditionIds": ["0x1"]
        }));
        let twin = twin(serde_json::json!({
            "conditionId": "0x1", "slug": "s", "outcomes": ["Over", "Under"], "clobTokenIds": ["over-token", "under-token"],
            "feeType": "sports_fees_v3", "gameStartTime": "2026-08-08 15:00:00+00"
        }));
        let pair = Pair::build(&market, &twin).unwrap();
        assert_eq!(pair.poly_token, "under-token");
        assert_eq!(
            pair.poly_outcomes,
            ["Under".to_string(), "Over".to_string()]
        );
        assert_eq!(pair.group, Group::Sports);
        assert!(pair.resolving);
        assert!(
            pair.in_play(pair.game_start_ts.unwrap())
                && !pair.in_play(pair.game_start_ts.unwrap() - 1)
        );
        // A kick-off time is what marks a single-fixture market.
        assert!(pair.is_match() && !sample_pair().is_match());
        assert_eq!(
            pair.poly_fee(),
            Fee::Polymarket {
                rate: 0.0,
                exponent: 1.0
            }
        );
    }

    #[test]
    fn markets_that_are_not_binary_do_not_pair() {
        let market =
            market(serde_json::json!({"id": 1, "outcomes": [{"name": "Yes", "indexSet": 1}]}));
        let two = twin(
            serde_json::json!({"conditionId": "0x1", "outcomes": ["Yes", "No"], "clobTokenIds": ["1", "2"]}),
        );
        assert!(Pair::build(&market, &two).is_none());
        let market = self::market(serde_json::json!({
            "id": 1, "outcomes": [{"name": "Yes", "indexSet": 1}, {"name": "No", "indexSet": 2}]
        }));
        let three = twin(
            serde_json::json!({"conditionId": "0x1", "outcomes": ["A", "B", "C"], "clobTokenIds": ["1", "2", "3"]}),
        );
        assert!(Pair::build(&market, &three).is_none());
        assert!(Pair::build(&market, &two).is_some());
    }

    #[test]
    fn predict_only_markets_become_solos() {
        let round = market(serde_json::json!({
            "id": 7, "question": "Bitcoin Up or Down - December 2, 10:30PM-10:45PM ET", "status": "REGISTERED",
            "marketVariant": "CRYPTO_UP_DOWN", "seriesSlug": "btc-updown-15m", "categorySlug": "btc-updown-15m-1796268600",
            "feeRateBps": 200, "decimalPrecision": 2,
            "outcomes": [{"name": "Down", "indexSet": 2}, {"name": "Up", "indexSet": 1}],
            "stats": {"totalLiquidityUsd": 2318.44, "volume24hUsd": 409.49},
            "rewards": {"current": {"hourlyRate": 3000}}
        }));
        let solo = Solo::build(&round).unwrap();
        assert_eq!((solo.id, solo.group, solo.round), (7, Group::Crypto, true));
        assert_eq!(solo.outcomes, ["Up".to_string(), "Down".to_string()]);
        assert_eq!(
            solo.url,
            "https://predict.fun/market/btc-updown-15m-1796268600"
        );
        assert_eq!((solo.volume24h, solo.reward_rate), (409.49, Some(3000.0)));

        let question = market(serde_json::json!({
            "id": 8, "title": "6-10", "question": "", "status": "PRICE_DISPUTED", "marketVariant": "TWEET_COUNT",
            "outcomes": [{"name": "Yes", "indexSet": 1}, {"name": "No", "indexSet": 2}]
        }));
        let solo = Solo::build(&question).unwrap();
        assert_eq!(
            (
                solo.question.as_str(),
                solo.group,
                solo.round,
                solo.resolving
            ),
            ("6-10", Group::Other, false, true)
        );
        assert_eq!(solo.reward_rate, None);

        let broken = market(serde_json::json!({"id": 9, "outcomes": []}));
        assert!(Solo::build(&broken).is_none());
    }

    #[test]
    fn groups_follow_the_fee_schedule_name() {
        assert_eq!(
            Group::classify(Some("politics_elections_fees"), "DEFAULT"),
            Group::Politics
        );
        assert_eq!(
            Group::classify(Some("crypto_fees_v2"), "DEFAULT"),
            Group::Crypto
        );
        assert_eq!(
            Group::classify(Some("sports_fees_v3"), "ESPORTS_CS2"),
            Group::Esports
        );
        assert_eq!(
            Group::classify(Some("sports_fees_v3"), "DEFAULT"),
            Group::Sports
        );
        assert_eq!(Group::classify(None, "SPORTS_NBA"), Group::Sports);
        assert_eq!(Group::classify(Some("zero_fees"), "DEFAULT"), Group::Other);
        assert_eq!(Group::classify(None, "DEFAULT"), Group::Other);
        assert_eq!(Group::classify(None, "CRYPTO_UP_DOWN"), Group::Crypto);
        assert_eq!(Group::classify(None, "UP_DOWN"), Group::Finance);
        for group in Group::ALL {
            assert_eq!(serde_json::to_value(group).unwrap(), group.key());
        }
    }

    #[test]
    fn state_from_books_finds_the_crossing_direction() {
        let pair = sample_pair();
        let lv = |price, size| Level { price, size };
        // Predict offers YES at 0.30; Polymarket bids 0.36, so NO costs 0.64 there.
        let predict = Book::new(vec![lv(0.28, 500.0)], vec![lv(0.30, 200.0)]);
        let poly = Book::new(vec![lv(0.36, 150.0)], vec![lv(0.37, 400.0)]);
        let state = PairState::from_books(&pair, &predict, &poly);
        let depth = state.depth.unwrap();
        assert_eq!(depth.dir, Direction::PredictYes);
        assert!((depth.fill.shares - 150.0).abs() < 1e-9);
        assert!(depth.fill.profit > 0.0 && depth.fill.profit < 150.0 * 0.06);
        assert_eq!(state.edge.unwrap().dir, Direction::PredictYes);
        assert!((state.gap().unwrap() - (0.29 - 0.365)).abs() < 1e-9);
        assert!(state.two_sided());

        let now = pair.end_ts.unwrap() - 10 * 86_400;
        let mut resolving = pair.clone();
        resolving.resolving = true;
        let pairs = [pair.clone(), pair.clone(), resolving];
        let totals = Snapshot::totals_of(&pairs, &[state, PairState::default(), state], now);
        // The third pair crosses too, but its market is being resolved.
        assert_eq!((totals.pairs, totals.two_sided, totals.arbs), (3, 2, 1));
        assert!((totals.profit - depth.fill.profit).abs() < 1e-9);
        let roi = depth.fill.roi().unwrap();
        assert!((totals.best_apy.unwrap() - roi * 36.5).abs() < 1e-9);

        // Books that do not cross leave no depth.
        let poly = Book::new(vec![lv(0.29, 150.0)], vec![lv(0.31, 400.0)]);
        assert_eq!(PairState::from_books(&pair, &predict, &poly).depth, None);
    }
}

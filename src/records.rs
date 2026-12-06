//! A lasting record of the opportunities the scanner saw, and of when it was
//! looking, so that a trade made in the past can be held up against what the
//! board showed at the time.
//!
//! Every scan, each pair whose books cross after fees extends its current
//! *episode*: when it was first and last seen crossing, the best net edge and
//! what it was made of, and the most its books would have locked in. A pair that
//! drops out for a scan or two, as books flicker, keeps its episode; one that
//! stays out for [`GRACE_MS`] closes it. Alongside, the stretches of time in
//! which scans were coming in are kept, so that "nothing was recorded" can be
//! told apart from "nobody was looking".
//!
//! Everything goes to SQLite: in a file when a data directory is given (a
//! Railway volume, for one), otherwise in memory for the life of the process.
//! Episodes are written once a minute while open and once more when they close,
//! so a process that is killed loses at most the last minute.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use rusqlite::{Connection, params};
use serde::Serialize;

use crate::arb::Direction;
use crate::model::Snapshot;

/// An opportunity unseen for this long is over. A shorter absence, a book that
/// flickered or a scan that failed, does not split it in two.
pub const GRACE_MS: i64 = 120_000;
/// A gap between two successful scans longer than this means the scanner was not
/// looking in between.
const COVERAGE_GAP_MS: i64 = 180_000;
/// How often old rows are pruned.
const PRUNE_EVERY_MS: i64 = 6 * 3600 * 1000;
const FILE_NAME: &str = "records.sqlite3";

/// One stretch of time in which a pair's books crossed after fees.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Episode {
    /// Predict market id.
    pub market_id: u64,
    /// Polymarket condition id, lower case.
    pub condition_id: String,
    pub question: String,
    /// First and last scan that saw it, in unix milliseconds.
    pub first_seen: i64,
    pub last_seen: i64,
    pub scans: u32,
    /// Whether an outcome had been proposed on Predict when it was last seen.
    pub resolving: bool,
    /// The direction, net edge per share and leg prices at the best moment.
    pub dir: Direction,
    pub peak_net: f64,
    pub yes_price: f64,
    pub no_price: f64,
    /// The most the books would have locked in, with the shares and money it took.
    pub best_profit: Option<f64>,
    pub best_shares: Option<f64>,
    pub best_cost: Option<f64>,
}

/// Where the records are kept.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Storage {
    /// Whether they outlive the process.
    pub persistent: bool,
    /// The database file, when there is one.
    pub path: Option<PathBuf>,
    /// Why a data directory that was asked for could not be used, if one could not.
    pub problem: Option<Problem>,
}

/// What went wrong with a data directory.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Problem {
    /// `permission_denied` for a directory the process may not write to, the
    /// usual case with a Railway volume and an image that does not run as root;
    /// `other` for anything else.
    pub code: &'static str,
    pub detail: String,
}

/// A stretch of time in which scans were coming in, in unix milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Span {
    pub from: i64,
    pub to: i64,
}

impl Span {
    /// Whether `at` falls inside, with `slack` either side.
    pub fn holds(&self, at: i64, slack: i64) -> bool {
        self.from - slack <= at && at <= self.to + slack
    }
}

/// The records and the bookkeeping that feeds them.
pub struct Records {
    db: Mutex<Connection>,
    tracking: Mutex<Tracking>,
    storage: Storage,
    retention_ms: i64,
    /// What is written: the start of the earliest stretch of scanning, and how
    /// many episodes. Read again on every flush, so that asking costs no query.
    written: Mutex<(Option<i64>, usize)>,
}

#[derive(Default)]
struct Tracking {
    open: HashMap<u64, Open>,
    /// Episodes that ended since the last flush, still to be written.
    closed: Vec<Open>,
    /// The stretch of scanning under way, and any that ended unwritten.
    coverage: Option<Covered>,
    ended: Vec<Covered>,
    last_pruned: i64,
}

#[derive(Clone)]
struct Open {
    /// Its row, once written.
    row: Option<i64>,
    episode: Episode,
    dirty: bool,
}

#[derive(Clone, Copy)]
struct Covered {
    row: Option<i64>,
    span: Span,
    dirty: bool,
}

impl Records {
    /// Opens the records in `dir`, or in memory when there is none or it cannot
    /// be used. Rows older than `retention` are pruned as time goes on.
    pub fn open(dir: Option<&Path>, retention: Duration) -> Records {
        let (db, storage) = match dir.map(on_disk) {
            Some(Ok((db, path))) => {
                let storage = Storage {
                    persistent: true,
                    path: Some(path),
                    problem: None,
                };
                (db, storage)
            }
            Some(Err(problem)) => {
                tracing::warn!(
                    "records stay in memory: {} ({})",
                    problem.detail,
                    problem.code
                );
                let storage = Storage {
                    persistent: false,
                    path: None,
                    problem: Some(problem),
                };
                (in_memory(), storage)
            }
            None => {
                let storage = Storage {
                    persistent: false,
                    path: None,
                    problem: None,
                };
                (in_memory(), storage)
            }
        };
        let written = count_written(&db).unwrap_or_default();
        Records {
            db: Mutex::new(db),
            tracking: Mutex::default(),
            storage,
            retention_ms: retention.as_millis() as i64,
            written: Mutex::new(written),
        }
    }

    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    /// Takes in one scan: extends, opens and closes episodes, and the stretch of scanning.
    pub fn observe(&self, snapshot: &Snapshot) {
        let at = snapshot.at;
        let mut tracking = self.tracking.lock().expect("records lock");

        // A long gap since the last scan ends one stretch of scanning and starts another.
        match tracking.coverage.as_mut() {
            Some(covered) if at - covered.span.to <= COVERAGE_GAP_MS => {
                covered.span.to = covered.span.to.max(at);
                covered.dirty = true;
            }
            _ => {
                let fresh = Covered {
                    row: None,
                    span: Span { from: at, to: at },
                    dirty: true,
                };
                if let Some(old) = tracking.coverage.replace(fresh) {
                    tracking.ended.push(old);
                }
            }
        }

        let pairs = snapshot.catalog.pairs.iter().zip(&snapshot.states);
        for (pair, state) in pairs {
            let Some(edge) = state.edge.filter(|edge| edge.net > 0.0) else {
                continue;
            };
            let depth = state.depth;
            let open = tracking.open.entry(pair.id).or_insert_with(|| Open {
                row: None,
                episode: Episode {
                    market_id: pair.id,
                    condition_id: pair.poly_condition_id.to_lowercase(),
                    question: pair.question.clone(),
                    first_seen: at,
                    last_seen: at,
                    scans: 0,
                    resolving: pair.resolving,
                    dir: edge.dir,
                    peak_net: edge.net,
                    yes_price: edge.yes_price,
                    no_price: edge.no_price,
                    best_profit: None,
                    best_shares: None,
                    best_cost: None,
                },
                dirty: true,
            });
            let episode = &mut open.episode;
            episode.last_seen = at;
            episode.scans += 1;
            episode.resolving = pair.resolving;
            if edge.net > episode.peak_net {
                episode.dir = edge.dir;
                episode.peak_net = edge.net;
                episode.yes_price = edge.yes_price;
                episode.no_price = edge.no_price;
            }
            if let Some(depth) =
                depth.filter(|d| d.fill.profit > episode.best_profit.unwrap_or(0.0))
            {
                episode.best_profit = Some(depth.fill.profit);
                episode.best_shares = Some(depth.fill.shares);
                episode.best_cost = Some(depth.fill.cost);
            }
            open.dirty = true;
        }

        // What has not been seen for a while is over.
        let over: Vec<u64> = tracking
            .open
            .iter()
            .filter(|(_, open)| at - open.episode.last_seen > GRACE_MS)
            .map(|(id, _)| *id)
            .collect();
        for id in over {
            if let Some(open) = tracking.open.remove(&id) {
                tracking.closed.push(open);
            }
        }
    }

    /// Writes what changed since the last flush, and prunes old rows now and then.
    pub fn flush(&self, now_ms: i64) -> rusqlite::Result<()> {
        let mut tracking = self.tracking.lock().expect("records lock");
        let mut db = self.db.lock().expect("records db lock");
        let tx = db.transaction()?;

        for open in tracking.open.values_mut().filter(|open| open.dirty) {
            open.row = Some(write_episode(&tx, open.row, &open.episode)?);
            open.dirty = false;
        }
        for open in std::mem::take(&mut tracking.closed) {
            write_episode(&tx, open.row, &open.episode)?;
        }
        for covered in std::mem::take(&mut tracking.ended) {
            write_span(&tx, covered.row, covered.span)?;
        }
        if let Some(covered) = tracking.coverage.as_mut().filter(|c| c.dirty) {
            covered.row = Some(write_span(&tx, covered.row, covered.span)?);
            covered.dirty = false;
        }

        if now_ms - tracking.last_pruned > PRUNE_EVERY_MS {
            let horizon = now_ms - self.retention_ms;
            tx.execute(
                "DELETE FROM episodes WHERE last_seen < ?1",
                params![horizon],
            )?;
            tx.execute(
                "DELETE FROM coverage WHERE last_scan < ?1",
                params![horizon],
            )?;
            tracking.last_pruned = now_ms;
        }
        tx.commit()?;
        *self.written.lock().expect("records count lock") = count_written(&db)?;
        Ok(())
    }

    /// Episodes of these markets (by Predict id or Polymarket condition id) that
    /// were under way at some point between `from` and `to`, oldest first.
    pub fn episodes_of(
        &self,
        market_ids: &[u64],
        conditions: &[String],
        from: i64,
        to: i64,
    ) -> rusqlite::Result<Vec<Episode>> {
        let conditions: Vec<String> = conditions.iter().map(|c| c.to_lowercase()).collect();
        let mut found = Vec::new();
        {
            let db = self.db.lock().expect("records db lock");
            let mut by_market = db.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM episodes WHERE market_id = ?1 AND last_seen >= ?2 AND first_seen <= ?3"
            ))?;
            for id in market_ids {
                let rows = by_market.query_map(params![*id as i64, from, to], read_episode)?;
                found.extend(rows.collect::<rusqlite::Result<Vec<_>>>()?);
            }
            let mut by_condition = db.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM episodes WHERE condition_id = ?1 AND last_seen >= ?2 AND first_seen <= ?3"
            ))?;
            for condition in &conditions {
                let rows = by_condition.query_map(params![condition, from, to], read_episode)?;
                found.extend(rows.collect::<rusqlite::Result<Vec<_>>>()?);
            }
        }
        // What is open is newer than its row, if it has one yet.
        let tracking = self.tracking.lock().expect("records lock");
        let wanted = |episode: &Episode| {
            (market_ids.contains(&episode.market_id) || conditions.contains(&episode.condition_id))
                && episode.last_seen >= from
                && episode.first_seen <= to
        };
        let live = tracking.open.values().chain(&tracking.closed);
        found.extend(live.map(|open| open.episode.clone()).filter(|e| wanted(e)));
        Ok(settle(found))
    }

    /// Episodes under way at some point since `from` whose books would have locked
    /// in at least `min_profit`, latest first, at most `limit`.
    pub fn recent(
        &self,
        from: i64,
        min_profit: f64,
        limit: usize,
    ) -> rusqlite::Result<Vec<Episode>> {
        let mut found = {
            let db = self.db.lock().expect("records db lock");
            let mut query = db.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM episodes WHERE last_seen >= ?1 AND COALESCE(best_profit, 0) >= ?2 \
                 ORDER BY last_seen DESC LIMIT ?3"
            ))?;
            let rows = query.query_map(params![from, min_profit, limit as i64], read_episode)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let tracking = self.tracking.lock().expect("records lock");
        let live = tracking.open.values().chain(&tracking.closed);
        found.extend(
            live.map(|open| open.episode.clone())
                .filter(|e| e.last_seen >= from && e.best_profit.unwrap_or(0.0) >= min_profit),
        );
        let mut found = settle(found);
        found.sort_by_key(|e| std::cmp::Reverse(e.last_seen));
        found.truncate(limit);
        Ok(found)
    }

    /// The stretches of scanning that overlap `from`..`to`, oldest first.
    pub fn coverage(&self, from: i64, to: i64) -> rusqlite::Result<Vec<Span>> {
        let mut spans = {
            let db = self.db.lock().expect("records db lock");
            let mut query = db.prepare_cached(
                "SELECT started, last_scan FROM coverage WHERE last_scan >= ?1 AND started <= ?2",
            )?;
            let rows = query.query_map(params![from, to], |row| {
                Ok(Span {
                    from: row.get(0)?,
                    to: row.get(1)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let tracking = self.tracking.lock().expect("records lock");
        // Unwritten stretches, and the latest state of the one under way.
        for covered in tracking.ended.iter().chain(&tracking.coverage) {
            spans.retain(|span| span.from != covered.span.from);
            if covered.span.to >= from && covered.span.from <= to {
                spans.push(covered.span);
            }
        }
        spans.sort_by_key(|span| span.from);
        Ok(spans)
    }

    /// When the earliest stretch of scanning still on record began, and how many
    /// episodes are on record. Costs no query.
    pub fn extent(&self) -> rusqlite::Result<(Option<i64>, usize)> {
        let (since, written) = *self.written.lock().expect("records count lock");
        let tracking = self.tracking.lock().expect("records lock");
        let unwritten = tracking
            .open
            .values()
            .chain(&tracking.closed)
            .filter(|open| open.row.is_none())
            .count();
        let started = tracking
            .ended
            .iter()
            .chain(&tracking.coverage)
            .map(|c| c.span.from)
            .min();
        let since = match (since, started) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        Ok((since, written + unwritten))
    }
}

/// The start of the earliest stretch of scanning written, and how many episodes are.
fn count_written(db: &Connection) -> rusqlite::Result<(Option<i64>, usize)> {
    let since: Option<i64> =
        db.query_row("SELECT MIN(started) FROM coverage", [], |row| row.get(0))?;
    let episodes: i64 = db.query_row("SELECT COUNT(*) FROM episodes", [], |row| row.get(0))?;
    Ok((since, episodes as usize))
}

const COLUMNS: &str = "market_id, condition_id, question, first_seen, last_seen, scans, resolving, \
     dir, peak_net, yes_price, no_price, best_profit, best_shares, best_cost";

/// The same episode can be both on record and still in hand: keep the newest
/// state of each, oldest first.
fn settle(found: Vec<Episode>) -> Vec<Episode> {
    let mut latest: HashMap<(u64, i64), Episode> = HashMap::new();
    for episode in found {
        let key = (episode.market_id, episode.first_seen);
        match latest.get(&key) {
            Some(known) if known.last_seen >= episode.last_seen && known.scans >= episode.scans => {
            }
            _ => {
                latest.insert(key, episode);
            }
        }
    }
    let mut episodes: Vec<Episode> = latest.into_values().collect();
    episodes.sort_by_key(|e| (e.first_seen, e.market_id));
    episodes
}

fn read_episode(row: &rusqlite::Row) -> rusqlite::Result<Episode> {
    let dir: String = row.get(7)?;
    Ok(Episode {
        market_id: row.get::<_, i64>(0)? as u64,
        condition_id: row.get(1)?,
        question: row.get(2)?,
        first_seen: row.get(3)?,
        last_seen: row.get(4)?,
        scans: row.get(5)?,
        resolving: row.get(6)?,
        dir: if dir == "poly_yes" {
            Direction::PolyYes
        } else {
            Direction::PredictYes
        },
        peak_net: row.get(8)?,
        yes_price: row.get(9)?,
        no_price: row.get(10)?,
        best_profit: row.get(11)?,
        best_shares: row.get(12)?,
        best_cost: row.get(13)?,
    })
}

fn direction_key(dir: Direction) -> &'static str {
    match dir {
        Direction::PredictYes => "predict_yes",
        Direction::PolyYes => "poly_yes",
    }
}

/// Inserts an episode, or updates its row. Returns the row.
fn write_episode(db: &Connection, row: Option<i64>, e: &Episode) -> rusqlite::Result<i64> {
    let values = params![
        e.market_id as i64,
        e.condition_id,
        e.question,
        e.first_seen,
        e.last_seen,
        e.scans,
        e.resolving,
        direction_key(e.dir),
        e.peak_net,
        e.yes_price,
        e.no_price,
        e.best_profit,
        e.best_shares,
        e.best_cost,
    ];
    match row {
        Some(row) => {
            let mut update = db.prepare_cached(&format!(
                "UPDATE episodes SET ({COLUMNS}) = (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14) WHERE id = ?15"
            ))?;
            let mut all: Vec<&dyn rusqlite::ToSql> = values.to_vec();
            all.push(&row);
            update.execute(all.as_slice())?;
            Ok(row)
        }
        None => {
            let mut insert = db.prepare_cached(&format!(
                "INSERT INTO episodes ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)"
            ))?;
            insert.execute(values)?;
            Ok(db.last_insert_rowid())
        }
    }
}

/// Inserts a stretch of scanning, or updates its row. Returns the row.
fn write_span(db: &Connection, row: Option<i64>, span: Span) -> rusqlite::Result<i64> {
    match row {
        Some(row) => {
            db.prepare_cached("UPDATE coverage SET started = ?1, last_scan = ?2 WHERE id = ?3")?
                .execute(params![span.from, span.to, row])?;
            Ok(row)
        }
        None => {
            db.prepare_cached("INSERT INTO coverage (started, last_scan) VALUES (?1, ?2)")?
                .execute(params![span.from, span.to])?;
            Ok(db.last_insert_rowid())
        }
    }
}

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS episodes (
        id INTEGER PRIMARY KEY,
        market_id INTEGER NOT NULL,
        condition_id TEXT NOT NULL,
        question TEXT NOT NULL,
        first_seen INTEGER NOT NULL,
        last_seen INTEGER NOT NULL,
        scans INTEGER NOT NULL,
        resolving INTEGER NOT NULL,
        dir TEXT NOT NULL,
        peak_net REAL NOT NULL,
        yes_price REAL NOT NULL,
        no_price REAL NOT NULL,
        best_profit REAL,
        best_shares REAL,
        best_cost REAL
    );
    CREATE INDEX IF NOT EXISTS episodes_by_market ON episodes (market_id, last_seen);
    CREATE INDEX IF NOT EXISTS episodes_by_condition ON episodes (condition_id, last_seen);
    CREATE INDEX IF NOT EXISTS episodes_by_time ON episodes (last_seen);
    CREATE TABLE IF NOT EXISTS coverage (
        id INTEGER PRIMARY KEY,
        started INTEGER NOT NULL,
        last_scan INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS coverage_by_time ON coverage (last_scan);
    PRAGMA user_version = 1;
";

fn in_memory() -> Connection {
    let db = Connection::open_in_memory().expect("an in-memory database always opens");
    db.execute_batch(SCHEMA)
        .expect("the schema applies to an empty database");
    db
}

/// Opens or creates the database in `dir`, and proves it can be written to.
fn on_disk(dir: &Path) -> Result<(Connection, PathBuf), Problem> {
    let path = dir.join(FILE_NAME);
    let problem = |error: &dyn std::fmt::Display, denied: bool| Problem {
        code: if denied { "permission_denied" } else { "other" },
        detail: format!("{}: {error}", path.display()),
    };
    std::fs::create_dir_all(dir)
        .map_err(|e| problem(&e, e.kind() == std::io::ErrorKind::PermissionDenied))?;
    let open = || -> rusqlite::Result<Connection> {
        let db = Connection::open(&path)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        db.execute_batch(SCHEMA)?;
        // A volume mounted read-only, or owned by another user, only says so on a write.
        db.execute_batch("BEGIN IMMEDIATE; COMMIT;")?;
        Ok(db)
    };
    open().map(|db| (db, path.clone())).map_err(|e| {
        let denied = matches!(
            e.sqlite_error_code(),
            Some(
                rusqlite::ErrorCode::CannotOpen
                    | rusqlite::ErrorCode::ReadOnly
                    | rusqlite::ErrorCode::PermissionDenied
            )
        );
        problem(&e, denied)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arb::{Fill, Top, TopEdge};
    use crate::model::{Catalog, Depth, Pair, PairState, Totals};
    use std::sync::Arc;

    const T0: i64 = 1_800_000_000_000;
    const SCAN: i64 = 15_000;

    fn pair(id: u64) -> Pair {
        let market: crate::predict::Market = serde_json::from_value(serde_json::json!({
            "id": id, "question": format!("Question {id}?"), "status": "REGISTERED",
            "outcomes": [{"name": "Yes", "indexSet": 1}, {"name": "No", "indexSet": 2}]
        }))
        .unwrap();
        let twin: crate::polymarket::GammaMarket = serde_json::from_value(serde_json::json!({
            "conditionId": format!("0xC{id}"), "outcomes": ["Yes", "No"], "clobTokenIds": ["1", "2"]
        }))
        .unwrap();
        Pair::build(&market, &twin, T0 / 1000).unwrap()
    }

    fn crossing(net: f64, profit: Option<f64>) -> PairState {
        PairState {
            predict: Top::default(),
            poly: Top::default(),
            edge: Some(TopEdge {
                dir: Direction::PolyYes,
                yes_price: 0.40,
                no_price: 0.58,
                gross: net + 0.01,
                net,
            }),
            depth: profit.map(|profit| Depth {
                dir: Direction::PolyYes,
                fill: Fill {
                    shares: profit * 50.0,
                    cost: profit * 49.0,
                    profit,
                    avg_yes: 0.40,
                    avg_no: 0.58,
                },
            }),
            hedge: Default::default(),
        }
    }

    fn flat() -> PairState {
        PairState::default()
    }

    /// A scan of two pairs at `at`.
    fn scan(at: i64, catalog: &Arc<Catalog>, states: Vec<PairState>) -> Snapshot {
        Snapshot {
            at,
            catalog: catalog.clone(),
            states,
            solo_tops: Vec::new(),
            totals: Totals::default(),
            took_ms: 0,
            depth_skipped: 0,
        }
    }

    fn catalog() -> Arc<Catalog> {
        Arc::new(Catalog {
            pairs: vec![pair(1), pair(2)],
            complete: true,
            ..Catalog::default()
        })
    }

    fn records() -> Records {
        Records::open(None, Duration::from_secs(90 * 86_400))
    }

    #[test]
    fn an_episode_spans_a_flicker_and_keeps_its_best_moment() {
        let (records, catalog) = (records(), catalog());
        records.observe(&scan(
            T0,
            &catalog,
            vec![crossing(0.004, Some(2.0)), flat()],
        ));
        records.observe(&scan(
            T0 + SCAN,
            &catalog,
            vec![crossing(0.009, Some(1.0)), flat()],
        ));
        // Gone for one scan: still the same episode.
        records.observe(&scan(T0 + 2 * SCAN, &catalog, vec![flat(), flat()]));
        records.observe(&scan(
            T0 + 3 * SCAN,
            &catalog,
            vec![crossing(0.002, Some(5.0)), flat()],
        ));
        records.flush(T0 + 3 * SCAN).unwrap();

        let found = records.episodes_of(&[1], &[], T0, T0 + 3_600_000).unwrap();
        assert_eq!(found.len(), 1);
        let episode = &found[0];
        assert_eq!(
            (episode.first_seen, episode.last_seen, episode.scans),
            (T0, T0 + 3 * SCAN, 3)
        );
        // The best edge and the best fill can come from different scans.
        assert_eq!(episode.peak_net, 0.009);
        assert_eq!(
            (episode.best_profit, episode.best_shares),
            (Some(5.0), Some(250.0))
        );
        assert_eq!(episode.condition_id, "0xc1");
        // Found by the Polymarket condition too, in any case.
        assert_eq!(
            records
                .episodes_of(&[], &["0xC1".into()], T0, T0 + 1)
                .unwrap()
                .len(),
            1
        );
        assert!(
            records
                .episodes_of(&[2], &[], T0, T0 + 3_600_000)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_long_absence_closes_an_episode_and_a_return_opens_another() {
        let (records, catalog) = (records(), catalog());
        records.observe(&scan(T0, &catalog, vec![crossing(0.004, None), flat()]));
        let mut at = T0;
        while at < T0 + GRACE_MS + SCAN {
            at += SCAN;
            records.observe(&scan(at, &catalog, vec![flat(), flat()]));
        }
        records.observe(&scan(
            at + SCAN,
            &catalog,
            vec![crossing(0.006, None), flat()],
        ));
        // Before anything is written, what is in hand already counts.
        let found = records.episodes_of(&[1], &[], T0, at + SCAN).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!((found[0].first_seen, found[0].last_seen), (T0, T0));
        assert_eq!(found[1].first_seen, at + SCAN);
        records.flush(at + SCAN).unwrap();
        assert_eq!(
            records.episodes_of(&[1], &[], T0, at + SCAN).unwrap(),
            found
        );
        assert_eq!(
            records.recent(T0, 0.0, 10).unwrap()[0].first_seen,
            at + SCAN
        );
        assert_eq!(records.extent().unwrap().1, 2);
    }

    #[test]
    fn scanning_is_covered_in_stretches_split_by_long_gaps() {
        let (records, catalog) = (records(), catalog());
        for k in 0..4 {
            records.observe(&scan(T0 + k * SCAN, &catalog, vec![flat(), flat()]));
        }
        // Ten minutes without a scan: a new stretch.
        let later = T0 + 3 * SCAN + 600_000;
        records.observe(&scan(later, &catalog, vec![flat(), flat()]));
        records.flush(later).unwrap();
        records.observe(&scan(later + SCAN, &catalog, vec![flat(), flat()]));
        let spans = records.coverage(T0, later + SCAN).unwrap();
        assert_eq!(
            spans,
            [
                Span {
                    from: T0,
                    to: T0 + 3 * SCAN
                },
                Span {
                    from: later,
                    to: later + SCAN
                },
            ]
        );
        assert!(spans[0].holds(T0 + 3 * SCAN + 60_000, 60_000));
        assert!(!spans[0].holds(T0 + 3 * SCAN + 60_001, 60_000));
        assert_eq!(records.extent().unwrap().0, Some(T0));
    }

    #[test]
    fn records_on_disk_outlive_the_process_and_old_ones_are_pruned() {
        let dir = std::env::temp_dir().join(format!("spread-radar-records-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let catalog = catalog();
        {
            let records = Records::open(Some(&dir), Duration::from_secs(86_400));
            assert!(records.storage().persistent);
            records.observe(&scan(
                T0,
                &catalog,
                vec![crossing(0.004, Some(3.0)), crossing(0.001, None)],
            ));
            records.flush(T0).unwrap();
        }
        let records = Records::open(Some(&dir), Duration::from_secs(86_400));
        assert_eq!(records.episodes_of(&[1, 2], &[], T0, T0).unwrap().len(), 2);
        assert_eq!(
            records.coverage(T0, T0).unwrap(),
            [Span { from: T0, to: T0 }]
        );
        // Two days on, a flush prunes what is older than the day kept.
        let later = T0 + 2 * 86_400_000;
        records.observe(&scan(later, &catalog, vec![flat(), flat()]));
        records.flush(later).unwrap();
        assert!(
            records
                .episodes_of(&[1, 2], &[], T0, later)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            records.coverage(T0, later).unwrap(),
            [Span {
                from: later,
                to: later
            }]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_directory_that_cannot_be_used_leaves_the_records_in_memory() {
        // A file where the directory should be.
        let blocker =
            std::env::temp_dir().join(format!("spread-radar-blocker-{}", std::process::id()));
        std::fs::write(&blocker, b"not a directory").unwrap();
        let records = Records::open(Some(&blocker.join("data")), Duration::from_secs(86_400));
        let storage = records.storage();
        assert!(!storage.persistent && storage.path.is_none());
        let problem = storage.problem.as_ref().unwrap();
        assert!(
            problem.detail.contains("records.sqlite3"),
            "{}",
            problem.detail
        );
        // They still work, for as long as the process lives.
        let catalog = catalog();
        records.observe(&scan(T0, &catalog, vec![crossing(0.004, None), flat()]));
        records.flush(T0).unwrap();
        assert_eq!(records.recent(T0, 0.0, 5).unwrap().len(), 1);
        let _ = std::fs::remove_file(&blocker);
    }
}

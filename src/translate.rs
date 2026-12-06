//! Chinese market titles, taken from Predict's own translations.
//!
//! Predict serves translations one category at a time, so they are collected in
//! the background at a gentle pace and kept in memory. Categories a visitor is
//! looking at jump the queue; the rest follow in the catalog's order. Rounds of
//! up/down series are only fetched on request: there are thousands of them and
//! each lives for minutes.
//!
//! Predict translates a market some time after listing it, and some markets
//! never. A category that still has an untranslated market is therefore asked
//! for again later, at growing intervals.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::http::ApiError;
use crate::model::Catalog;
use crate::predict::{CategoryTranslation, Translation};
use crate::scanner::App;

/// The language titles are translated into, as Predict's `GET /v1/languages` names it.
pub const LANGUAGE: &str = "zh-CN";
/// Failed requests for a category in a row before it is left alone for a while.
const MAX_ATTEMPTS: u8 = 3;
/// Most categories kept waiting on visitors' behalf; older requests fall off the end.
const MAX_URGENT: usize = 2000;

/// How long a category is left alone after being asked for `tries` times in a row
/// without every market it lists coming back translated.
fn retry_after(tries: u8) -> Duration {
    const MINUTE: u64 = 60;
    Duration::from_secs(match tries {
        0 => 0,
        1 => 15 * MINUTE,
        2 => 60 * MINUTE,
        3 => 4 * 60 * MINUTE,
        _ => 24 * 60 * MINUTE,
    })
}

/// A market's wording in Chinese.
#[derive(Debug, Clone, PartialEq)]
pub struct Translated {
    pub question: String,
    /// The market's short name within its category, such as a team or a line.
    pub label: Option<String>,
    /// Names of the two outcomes, the one the book is priced in first.
    pub outcomes: Option<[String; 2]>,
}

/// When a category was last asked for.
#[derive(Debug, Clone, Copy)]
struct Asked {
    at: Instant,
    /// Times in a row that this left one of its listed markets untranslated.
    tries: u8,
}

/// The translations collected so far, and which categories are still wanted.
#[derive(Debug, Default)]
pub struct Translations {
    markets: HashMap<u64, Arc<Translated>>,
    /// The translated title of each category: the event its markets belong to,
    /// which is what a reader copies from Predict's page to look it up here.
    categories: HashMap<String, String>,
    asked: HashMap<String, Asked>,
    /// Categories a visitor is waiting for, most recently requested first.
    urgent: VecDeque<String>,
    failures: HashMap<String, u8>,
    /// Categories the background loop has still to ask for.
    backlog: usize,
}

impl Translations {
    pub fn get(&self, market_id: u64) -> Option<&Arc<Translated>> {
        self.markets.get(&market_id)
    }

    /// The translated title of a category, by its slug.
    pub fn category(&self, slug: &str) -> Option<&str> {
        self.categories.get(slug).map(String::as_str)
    }

    /// Categories still waiting to be asked for, on a visitor's behalf or not.
    pub fn waiting_count(&self) -> usize {
        self.backlog + self.urgent.len()
    }

    /// Markets with a translated title.
    pub fn len(&self) -> usize {
        self.markets.len()
    }

    /// Whether asking Predict for this category could add something by now: it has
    /// not been asked for, or long enough ago for a missing translation to have appeared.
    pub fn due(&self, slug: &str, now: Instant) -> bool {
        self.asked
            .get(slug)
            .is_none_or(|asked| now.saturating_duration_since(asked.at) >= retry_after(asked.tries))
    }

    /// Moves the categories of untranslated markets to the front of the queue,
    /// except those asked for too recently to have changed.
    pub fn prioritize<'a>(&mut self, slugs: impl IntoIterator<Item = &'a str>, now: Instant) {
        for slug in slugs {
            if !self.due(slug, now) || self.urgent.iter().any(|queued| queued == slug) {
                continue;
            }
            self.urgent.push_front(slug.to_string());
        }
        self.urgent.truncate(MAX_URGENT);
    }

    /// Categories waiting on a visitor's behalf, next first.
    #[cfg(test)]
    pub fn waiting(&self) -> Vec<&str> {
        self.urgent.iter().map(String::as_str).collect()
    }

    /// Records what Predict returned for a category; `None` when it has no
    /// translation. `listed` are the catalog's markets in the category: while one
    /// of them is still untranslated, the category will be asked for again.
    fn store(
        &mut self,
        slug: &str,
        category: Option<CategoryTranslation>,
        listed: &[u64],
        now: Instant,
    ) {
        self.failures.remove(slug);
        self.urgent.retain(|queued| queued != slug);
        if let Some(category) = category {
            if let Some(title) = &category.title {
                self.categories.insert(slug.to_string(), title.clone());
            }
            for market in &category.markets {
                if let Some(question) = wording(category.title.as_deref(), market) {
                    let translated = Translated {
                        question,
                        label: market.label.clone(),
                        outcomes: market.outcomes.clone(),
                    };
                    self.markets.insert(market.market_id, Arc::new(translated));
                }
            }
        }
        let complete = listed.iter().all(|id| self.markets.contains_key(id));
        self.settle(slug, complete, now);
    }

    /// Notes that a category was asked for, and whether that left nothing to wait for.
    fn settle(&mut self, slug: &str, complete: bool, now: Instant) {
        let tries = match self.asked.get(slug) {
            _ if complete => 0,
            Some(asked) => asked.tries.saturating_add(1),
            None => 1,
        };
        self.asked
            .insert(slug.to_string(), Asked { at: now, tries });
    }

    /// Notes a failed request. Returns whether to try again right away; after a
    /// few failures in a row the category waits like one without a translation.
    fn failed(&mut self, slug: &str, now: Instant) -> bool {
        let attempts = self.failures.entry(slug.to_string()).or_default();
        *attempts += 1;
        if *attempts < MAX_ATTEMPTS {
            return true;
        }
        self.failures.remove(slug);
        self.urgent.retain(|queued| queued != slug);
        self.settle(slug, false, now);
        false
    }

    /// Forgets everything about markets and categories no longer in the catalog,
    /// so that a long-running service does not accumulate ended matches.
    fn retain(&mut self, catalog: &Catalog) {
        let (ids, slugs): (HashSet<u64>, HashSet<&str>) = markets(catalog).unzip();
        self.markets.retain(|id, _| ids.contains(id));
        self.categories
            .retain(|slug, _| slugs.contains(slug.as_str()));
        self.asked.retain(|slug, _| slugs.contains(slug.as_str()));
        self.failures
            .retain(|slug, _| slugs.contains(slug.as_str()));
    }
}

/// Every market in the catalog with its category: `(id, slug)`.
fn markets(catalog: &Catalog) -> impl Iterator<Item = (u64, &str)> {
    let pairs = catalog
        .pairs
        .iter()
        .map(|p| (p.id, p.category_slug.as_str()));
    let solos = catalog
        .solos
        .iter()
        .map(|s| (s.id, s.category_slug.as_str()));
    pairs.chain(solos)
}

/// The catalog's markets in one category.
fn listed_in(catalog: &Catalog, slug: &str) -> Vec<u64> {
    markets(catalog)
        .filter(|(_, category)| *category == slug)
        .map(|(id, _)| id)
        .collect()
}

/// The translated title of a market: its question, or failing that its short
/// label set after its category's title ("… vs …：比赛获胜者").
fn wording(category_title: Option<&str>, market: &Translation) -> Option<String> {
    match (&market.question, category_title, &market.label) {
        (Some(question), _, _) => Some(question.clone()),
        (None, Some(category), Some(label)) if category != label => {
            Some(format!("{category}：{label}"))
        }
        (None, _, _) => None,
    }
}

/// Categories to ask for without being asked, in order: those of untranslated
/// questions that are not single fixtures first (they stay on the board for
/// weeks), then of Predict-only questions, then of fixtures. Up/down rounds are
/// left out, and so is whatever was asked for too recently to have changed.
pub(crate) fn backlog(
    catalog: &Catalog,
    translations: &Translations,
    now: Instant,
) -> VecDeque<String> {
    let lasting = catalog
        .pairs
        .iter()
        .filter(|p| !p.is_match())
        .map(|p| (p.id, p.category_slug.as_str()));
    let solos = catalog
        .solos
        .iter()
        .filter(|s| !s.round)
        .map(|s| (s.id, s.category_slug.as_str()));
    let fixtures = catalog
        .pairs
        .iter()
        .filter(|p| p.is_match())
        .map(|p| (p.id, p.category_slug.as_str()));
    let mut seen = HashSet::new();
    lasting
        .chain(solos)
        .chain(fixtures)
        .filter(|(id, slug)| {
            !slug.is_empty()
                && translations.get(*id).is_none()
                && translations.due(slug, now)
                && seen.insert(*slug)
        })
        .map(|(_, slug)| slug.to_string())
        .collect()
}

/// Whether a queued category still has something to gain: one of its markets is
/// untranslated, and it has not just been asked for on someone else's behalf.
fn worth_asking(app: &App, slug: &str, now: Instant) -> bool {
    let Some(catalog) = app.catalog() else {
        return false;
    };
    let translations = app.translations();
    translations.due(slug, now)
        && listed_in(&catalog, slug)
            .iter()
            .any(|id| translations.get(*id).is_none())
}

/// Collects translations until the process exits.
pub async fn run(app: Arc<App>) {
    let mut queue: VecDeque<String> = VecDeque::new();
    let mut queue_built_from = 0;
    // Categories asked for since a full catalog's backlog was started, to report once it is done.
    let mut catching_up: Option<usize> = None;
    loop {
        let started = Instant::now();
        // A new catalog brings new markets and retires old ones; it is also when
        // categories that were left alone for a while are looked at again.
        if let Some(catalog) = app.catalog().filter(|c| c.built_at != queue_built_from) {
            let mut translations = app.translations_mut();
            if catalog.complete {
                translations.retain(&catalog);
            }
            queue = backlog(&catalog, &translations, started);
            queue_built_from = catalog.built_at;
            if catalog.complete && !queue.is_empty() {
                catching_up.get_or_insert(0);
            }
        }
        let next = {
            let mut translations = app.translations_mut();
            let next = translations
                .urgent
                .pop_front()
                .or_else(|| queue.pop_front());
            translations.backlog = queue.len();
            next
        };
        let Some(slug) = next else {
            if let Some(categories) = catching_up.take() {
                let markets = app.translations().len();
                tracing::info!(markets, categories, "titles translated");
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };
        if !worth_asking(&app, &slug, started) {
            continue;
        }
        if let Some(categories) = catching_up.as_mut() {
            *categories += 1;
        }
        if let Err(error) = fetch(&app, &slug).await {
            tracing::debug!("translation of {slug} failed: {error}");
            if app.translations_mut().failed(&slug, Instant::now()) {
                queue.push_back(slug);
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        if let Some(rest) = app
            .predict
            .translation_pace()
            .await
            .checked_sub(started.elapsed())
        {
            tokio::time::sleep(rest).await;
        }
    }
}

/// Fetches and stores the translation of one category.
pub async fn fetch(app: &App, slug: &str) -> Result<(), ApiError> {
    let category = match app.predict.category_translation(slug, LANGUAGE).await {
        Ok(category) => category,
        // Predict does not know the category (any more).
        Err(error) if error.status() == Some(404) => None,
        Err(error) => return Err(error),
    };
    let listed = app
        .catalog()
        .map(|catalog| listed_in(&catalog, slug))
        .unwrap_or_default();
    app.translations_mut()
        .store(slug, category, &listed, Instant::now());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    fn market(id: u64, question: Option<&str>, label: Option<&str>) -> Translation {
        Translation {
            market_id: id,
            question: question.map(String::from),
            label: label.map(String::from),
            outcomes: None,
        }
    }

    fn category(markets: Vec<Translation>) -> Option<CategoryTranslation> {
        Some(CategoryTranslation {
            title: Some("降息次数".into()),
            markets,
        })
    }

    #[test]
    fn wording_prefers_the_question_and_falls_back_to_category_and_label() {
        assert_eq!(
            wording(Some("事件"), &market(1, Some("会发生吗？"), Some("标签"))).as_deref(),
            Some("会发生吗？")
        );
        assert_eq!(
            wording(Some("A vs B"), &market(1, None, Some("比赛获胜者"))).as_deref(),
            Some("A vs B：比赛获胜者")
        );
        // A label alone, or one that only repeats the category, says too little.
        assert_eq!(wording(None, &market(1, None, Some("比赛获胜者"))), None);
        assert_eq!(wording(Some("平局"), &market(1, None, Some("平局"))), None);
        assert_eq!(wording(Some("事件"), &market(1, None, None)), None);
    }

    #[test]
    fn stores_translations_and_keeps_markets_without_one_untranslated() {
        let mut translations = Translations::default();
        let outcomes = Some(["是".to_string(), "否".to_string()]);
        let fed = category(vec![
            Translation {
                market_id: 1,
                question: Some("会降息吗？".into()),
                label: None,
                outcomes: outcomes.clone(),
            },
            market(2, None, None),
        ]);
        translations.store("fed", fed, &[1, 2], Instant::now());
        translations.store("untranslated", None, &[3], Instant::now());
        assert_eq!(translations.len(), 1);
        assert_eq!(
            translations.get(1).unwrap().as_ref(),
            &Translated {
                question: "会降息吗？".into(),
                label: None,
                outcomes
            }
        );
        assert!(translations.get(2).is_none() && translations.get(3).is_none());
    }

    #[test]
    fn a_category_with_an_untranslated_market_is_asked_for_again_at_growing_intervals() {
        let mut translations = Translations::default();
        let start = Instant::now();
        assert!(translations.due("fed", start));

        // Market 2 is listed, but Predict has no wording for it yet.
        let partial = || category(vec![market(1, Some("会降息吗？"), None)]);
        translations.store("fed", partial(), &[1, 2], start);
        assert!(!translations.due("fed", start + 14 * MINUTE));
        assert!(translations.due("fed", start + 15 * MINUTE));

        // Still missing a quarter of an hour later: the next look is an hour on, then four.
        let second = start + 15 * MINUTE;
        translations.store("fed", partial(), &[1, 2], second);
        assert!(!translations.due("fed", second + 59 * MINUTE));
        assert!(translations.due("fed", second + 60 * MINUTE));
        let third = second + 60 * MINUTE;
        translations.store("fed", None, &[1, 2], third);
        assert!(!translations.due("fed", third + 239 * MINUTE));
        assert!(translations.due("fed", third + 240 * MINUTE));
        // What was translated before stays, whatever a later answer leaves out.
        assert!(translations.get(1).is_some());

        // Once everything listed has a translation there is nothing to wait for, and
        // a market listed afterwards is fetched without delay.
        let both = category(vec![
            market(1, Some("会降息吗？"), None),
            market(2, Some("会加息吗？"), None),
        ]);
        translations.store("fed", both, &[1, 2], third + 240 * MINUTE);
        assert_eq!(translations.len(), 2);
        assert!(translations.due("fed", third + 240 * MINUTE));
    }

    #[test]
    fn visitors_requests_jump_the_queue_once() {
        let mut translations = Translations::default();
        let now = Instant::now();
        translations.store("no-translation", None, &[9], now);
        translations.prioritize(["a", "b", "no-translation"], now);
        translations.prioritize(["b", "c"], now);
        // Most recent first; nothing twice; nothing that was only just asked for.
        assert_eq!(translations.urgent, ["c", "b", "a"]);
        // An answer takes the category out of the queue.
        translations.store("b", None, &[], now);
        assert_eq!(translations.urgent, ["c", "a"]);
        // Later, the category without a translation is worth another look.
        translations.prioritize(["no-translation"], now + 15 * MINUTE);
        assert_eq!(translations.urgent, ["no-translation", "c", "a"]);
    }

    #[test]
    fn a_failing_category_is_left_alone_for_a_while_after_a_few_tries() {
        let mut translations = Translations::default();
        let now = Instant::now();
        translations.prioritize(["flaky"], now);
        assert!(translations.failed("flaky", now));
        assert!(translations.failed("flaky", now));
        assert!(translations.due("flaky", now));
        assert!(!translations.failed("flaky", now));
        assert!(!translations.due("flaky", now + 14 * MINUTE));
        assert!(translations.due("flaky", now + 15 * MINUTE));
        assert!(translations.urgent.is_empty());
    }
}

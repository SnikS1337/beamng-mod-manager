//! Измеримый benchmark поиска на сохранённых настоящих страницах сайтов.
//! Сеть не используется: адаптеры получают HTML только через [`FixtureFetcher`].
//!
//! Qrels независимы от кода поиска: URL, `source_id`, группы релевантности и
//! ожидаемые офферы выписаны в `fixtures/search/cases.json`. Пороги качества
//! проверяет отдельный тест, а этот модуль только измеряет и печатает метрики.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bmm_domain::models::{Listing, OfferKind};
use serde::Deserialize;
use url::Url;

use super::{SearchOptions, SearchResponse, SearchService, SourceStatus, query};
use crate::net::{FetchError, PageFetcher, PoliteFetcher, PoliteOptions, RawResponse};
use crate::sources::{self, ModSource};

const MIN_PRECISION_AT_10: f64 = 0.90;
const MIN_GROUP_RECALL: f64 = 0.95;
const MIN_MRR: f64 = 0.90;
const MIN_DETAIL_READINESS: f64 = 0.95;

#[derive(Debug, Deserialize)]
struct Qrels {
    version: u32,
    documents: Vec<Document>,
    cases: Vec<Case>,
}

#[derive(Debug, Deserialize)]
struct Document {
    key: String,
    source: String,
    source_id: String,
    url: String,
    /// Группа релевантности запроса, а не требование обязательной склейки.
    /// Уверенные дубли перечисляются отдельно в `duplicate_pairs`.
    group: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Case {
    name: String,
    query: String,
    sources: Vec<String>,
    search_fixtures: BTreeMap<String, String>,
    #[serde(default)]
    home_fixtures: BTreeMap<String, String>,
    relevant: Vec<String>,
    irrelevant: Vec<String>,
    #[serde(default)]
    duplicate_pairs: Vec<[String; 2]>,
    #[serde(default)]
    details: Vec<Detail>,
}

#[derive(Debug, Deserialize)]
struct Detail {
    key: String,
    fixture: String,
    offer_host: String,
    offer_kind: ExpectedOfferKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExpectedOfferKind {
    Direct,
    ExternalHost,
    PaidLink,
}

impl ExpectedOfferKind {
    fn matches(self, actual: OfferKind) -> bool {
        matches!(
            (self, actual),
            (Self::Direct, OfferKind::Direct)
                | (Self::ExternalHost, OfferKind::ExternalHost)
                | (Self::PaidLink, OfferKind::PaidLink)
        )
    }
}

#[derive(Debug, Clone)]
struct FetchCall {
    method: &'static str,
    url: String,
    form: Vec<(String, String)>,
}

/// Отдаёт только заранее разрешённые fixture-файлы. Неизвестный маршрут —
/// явная ошибка harness, а не повод незаметно подставить чужую страницу.
struct FixtureFetcher {
    routes: BTreeMap<String, String>,
    calls: Mutex<Vec<FetchCall>>,
    unrouted: Mutex<Vec<String>>,
}

impl FixtureFetcher {
    fn new(case: &Case, documents: &HashMap<&str, &Document>) -> Result<Self, String> {
        let root = fixtures_root();
        let mut routes = BTreeMap::new();
        for (source, fixture) in &case.search_fixtures {
            for variant in query::variants(&case.query) {
                let url = match source.as_str() {
                    "modland" => modland_search_url(&variant),
                    "stmods" => stmods_search_url(&variant),
                    "modsgaming" => modsgaming_search_url(&variant, 1),
                    "modhub" => modhub_search_url(&variant),
                    other => return Err(format!("неизвестный источник: {other}")),
                };
                add_route(&mut routes, "GET", &url, fixture, &root)?;
                if source == "stmods" {
                    add_route(&mut routes, "POST", &url, fixture, &root)?;
                }
                if source == "modsgaming" {
                    let broad = if variant.to_lowercase().contains("beamng") {
                        variant.clone()
                    } else {
                        format!("{variant} beamng.drive")
                    };
                    for page in 1..=2 {
                        let url = modsgaming_search_url(&broad, page);
                        add_route(&mut routes, "GET", &url, fixture, &root)?;
                    }
                }
            }
        }
        for (source, fixture) in &case.home_fixtures {
            let url = match source.as_str() {
                "modsgaming" => Url::parse("https://www.modsgaming.us/").unwrap(),
                other => return Err(format!("неизвестная главная: {other}")),
            };
            add_route(&mut routes, "GET", &url, fixture, &root)?;
        }
        for detail in &case.details {
            let document = documents
                .get(detail.key.as_str())
                .ok_or_else(|| format!("{}: нет документа для detail", detail.key))?;
            let url = Url::parse(&document.url).map_err(|error| error.to_string())?;
            add_route(&mut routes, "GET", &url, &detail.fixture, &root)?;
        }
        Ok(Self {
            routes,
            calls: Mutex::new(Vec::new()),
            unrouted: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> Vec<FetchCall> {
        self.calls.lock().unwrap().clone()
    }

    fn unrouted(&self) -> Vec<String> {
        self.unrouted.lock().unwrap().clone()
    }
}

impl PageFetcher for FixtureFetcher {
    fn get(&self, url: &Url) -> Result<RawResponse, FetchError> {
        self.answer("GET", url, Vec::new())
    }

    fn post_form(&self, url: &Url, form: &[(&str, &str)]) -> Result<RawResponse, FetchError> {
        if url.host_str() == Some("stmods.org")
            && url.path() == "/search.php"
            && (!form
                .iter()
                .any(|(key, value)| *key == "per_page_search" && *value == "50")
                || !form.iter().any(|(key, _)| *key == "search_order_by"))
        {
            return Err(FetchError::Message(
                "STMods: POST form не содержит параметры поиска".to_string(),
            ));
        }
        let form = form
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        self.answer("POST", url, form)
    }
}

impl FixtureFetcher {
    fn answer(
        &self,
        method: &'static str,
        url: &Url,
        form: Vec<(String, String)>,
    ) -> Result<RawResponse, FetchError> {
        self.calls.lock().unwrap().push(FetchCall {
            method,
            url: url.to_string(),
            form,
        });
        let key = format!("{method} {url}");
        let Some(text) = self.routes.get(&key) else {
            let request = format!("{method} {url}");
            self.unrouted.lock().unwrap().push(request.clone());
            return Err(FetchError::Message(format!(
                "нет fixture-маршрута: {request}"
            )));
        };
        Ok(RawResponse {
            status: 200,
            text: text.clone(),
            final_url: url.clone(),
            retry_after: None,
            etag: None,
            last_modified: None,
        })
    }
}

fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures")
}

fn fixture_path(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let path = Path::new(relative);
    if path.is_absolute()
        || !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(format!("некорректный путь fixture: {relative}"));
    }
    Ok(root.join(path))
}

fn read_fixture(root: &Path, relative: &str) -> Result<String, String> {
    let path = fixture_path(root, relative)?;
    std::fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))
}

fn add_route(
    routes: &mut BTreeMap<String, String>,
    method: &str,
    url: &Url,
    fixture: &str,
    root: &Path,
) -> Result<(), String> {
    routes.insert(format!("{method} {url}"), read_fixture(root, fixture)?);
    Ok(())
}

fn modland_search_url(query: &str) -> Url {
    let mut url = Url::parse("https://www.modland.net/search").unwrap();
    url.path_segments_mut().unwrap().push(query);
    url
}

fn stmods_search_url(query: &str) -> Url {
    let mut url = Url::parse("https://stmods.org/search.php").unwrap();
    url.query_pairs_mut()
        .append_pair("search_request", query)
        .append_pair("partition", "beamng");
    url
}

fn modsgaming_search_url(query: &str, page: u32) -> Url {
    let mut url = Url::parse("https://www.modsgaming.us/search/").unwrap();
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("q", query).append_pair("t", "0");
        if page > 1 {
            pairs.append_pair("p", &page.to_string());
        }
    }
    url
}

fn modhub_search_url(query: &str) -> Url {
    let mut url = Url::parse("https://www.modhub.us/search/").unwrap();
    url.path_segments_mut()
        .unwrap()
        .pop_if_empty()
        .push(query)
        .push("beamng-drive-mods");
    url
}

fn polite(fetcher: Arc<FixtureFetcher>) -> Arc<PoliteFetcher> {
    Arc::new(PoliteFetcher::new(
        fetcher,
        PoliteOptions {
            pause: Duration::ZERO,
            jitter: Duration::ZERO,
            retries: 0,
            backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
            cache_ttl: Duration::from_secs(60),
            cache_capacity: 64,
            failure_limit: 3,
            cooldown: Duration::from_secs(60),
        },
    ))
}

fn source_for(id: &str, fetcher: Arc<PoliteFetcher>) -> Arc<dyn ModSource> {
    match id {
        "modland" => Arc::new(sources::modland::ModlandSource::new(fetcher)),
        "stmods" => Arc::new(sources::stmods::StModsSource::new(fetcher)),
        "modsgaming" => Arc::new(sources::modsgaming::ModsGamingSource::new(fetcher)),
        "modhub" => Arc::new(sources::modhub::ModHubSource::new(fetcher)),
        other => panic!("неизвестный источник: {other}"),
    }
}

#[derive(Debug, Clone)]
struct RankedCard {
    place: usize,
    title: String,
    relevant: bool,
    keys: String,
}

#[derive(Debug, Clone)]
struct DetailFailure {
    key: String,
    reason: String,
}

/// Время поиска по ближайшему рангу: без интерполяции, только измеренные значения.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Latency {
    p50_ms: u64,
    p95_ms: u64,
    max_ms: u64,
}

/// Перцентили по ближайшему рангу. Пустой набор — нули, один замер — он же во всех
/// трёх полях. Nearest-rank выбран намеренно: на нескольких замерах интерполяция
/// выдавала бы «гладкий» p95, которого в реальности не было.
fn latency(samples: &[u64]) -> Latency {
    if samples.is_empty() {
        return Latency::default();
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let at = |percent: u64| {
        let rank = (percent as f64 / 100.0 * sorted.len() as f64).ceil() as usize;
        sorted[rank.clamp(1, sorted.len()) - 1]
    };
    Latency {
        p50_ms: at(50),
        p95_ms: at(95),
        max_ms: sorted[sorted.len() - 1],
    }
}

#[derive(Debug, Clone)]
struct CaseResult {
    name: String,
    query: String,
    cards: usize,
    listings: usize,
    /// Сколько занял сам поиск по сохранённым страницам.
    search_ms: u64,
    /// Сколько источников опрошено и сколько из них не ответило.
    source_queries: usize,
    source_errors: usize,
    precision_hits: usize,
    precision_slots: usize,
    recall_hits: usize,
    recall_total: usize,
    group_recall_hits: usize,
    group_recall_total: usize,
    reciprocal_rank: f64,
    expected_pairs: usize,
    predicted_pairs: usize,
    correct_pairs: usize,
    bound_listings: usize,
    known_details: usize,
    ready_details: usize,
    ranking: Vec<RankedCard>,
    missing: Vec<String>,
    false_merges: Vec<String>,
    missed_duplicates: Vec<String>,
    detail_failures: Vec<DetailFailure>,
    unknown_details: Vec<String>,
    sources: Vec<String>,
    harness_issues: Vec<String>,
}

impl CaseResult {
    fn precision_at_10(&self) -> f64 {
        ratio(self.precision_hits, self.precision_slots)
    }

    fn recall(&self) -> f64 {
        ratio(self.recall_hits, self.recall_total)
    }

    fn group_recall(&self) -> f64 {
        ratio(self.group_recall_hits, self.group_recall_total)
    }

    fn page_binding(&self) -> f64 {
        ratio(self.bound_listings, self.listings)
    }
}

#[derive(Debug, Clone, Copy)]
struct Metrics {
    cases: usize,
    precision_at_10: f64,
    precision_hits: usize,
    precision_slots: usize,
    recall: f64,
    recall_hits: usize,
    recall_total: usize,
    group_recall: f64,
    group_recall_hits: usize,
    group_recall_total: usize,
    mrr: f64,
    duplicate_precision: f64,
    duplicate_recall: f64,
    expected_pairs: usize,
    predicted_pairs: usize,
    correct_pairs: usize,
    false_merges: usize,
    page_binding: f64,
    bound_listings: usize,
    listings: usize,
    detail_readiness: f64,
    known_details: usize,
    ready_details: usize,
    unknown_details: usize,
    /// Время поиска по всем случаям: p50, p95 и максимум.
    p50_ms: u64,
    p95_ms: u64,
    max_ms: u64,
    /// Сколько источников опрошено и сколько не ответило.
    source_queries: usize,
    source_errors: usize,
    source_error_rate: f64,
    max_per_source: usize,
}

#[derive(Debug)]
struct Report {
    cases: Vec<CaseResult>,
    metrics: Metrics,
}

impl Report {
    fn new(cases: Vec<CaseResult>, max_per_source: usize) -> Self {
        let metrics = metrics(&cases, max_per_source);
        Self { cases, metrics }
    }

    fn harness_issues(&self) -> Vec<String> {
        self.cases
            .iter()
            .flat_map(|case| {
                case.harness_issues
                    .iter()
                    .map(|issue| format!("{}: {issue}", case.name))
            })
            .collect()
    }
}

impl fmt::Display for Report {
    fn fmt(&self, form: &mut fmt::Formatter<'_>) -> fmt::Result {
        let metrics = self.metrics;
        writeln!(
            form,
            "Benchmark: {} случаев, max_per_source={}",
            metrics.cases, metrics.max_per_source
        )?;
        writeln!(
            form,
            "precision@10: {:.4} ({}/{})",
            metrics.precision_at_10, metrics.precision_hits, metrics.precision_slots
        )?;
        writeln!(
            form,
            "recall (URL, диагностика): {:.4} ({}/{})",
            metrics.recall, metrics.recall_hits, metrics.recall_total
        )?;
        writeln!(
            form,
            "recall (группы): {:.4} ({}/{})",
            metrics.group_recall, metrics.group_recall_hits, metrics.group_recall_total
        )?;
        writeln!(form, "MRR: {:.4}", metrics.mrr)?;
        writeln!(
            form,
            "duplicate pair precision/recall: {:.4}/{:.4} (TP={}, expected={}, predicted={})",
            metrics.duplicate_precision,
            metrics.duplicate_recall,
            metrics.correct_pairs,
            metrics.expected_pairs,
            metrics.predicted_pairs
        )?;
        writeln!(form, "ложных склеек: {}", metrics.false_merges)?;
        writeln!(
            form,
            "page binding: {:.4} ({}/{})",
            metrics.page_binding, metrics.bound_listings, metrics.listings
        )?;
        writeln!(
            form,
            "detail→offer readiness: {:.4} ({}/{}), detail неизвестен: {}",
            metrics.detail_readiness,
            metrics.ready_details,
            metrics.known_details,
            metrics.unknown_details
        )?;
        writeln!(
            form,
            "время поиска: p50={} ms, p95={} ms, max={} ms",
            metrics.p50_ms, metrics.p95_ms, metrics.max_ms
        )?;
        writeln!(
            form,
            "источники: запросов={}, ошибок={} ({:.4})",
            metrics.source_queries, metrics.source_errors, metrics.source_error_rate
        )?;
        for case in &self.cases {
            writeln!(
                form,
                "  {}: precision@10={:.4}, recall URL={:.4}, recall групп={:.4}, MRR={:.4}, ложных склеек={}, page binding={:.4}, detail={}/{}, поиск={} ms, ошибок источников={}/{}",
                case.name,
                case.precision_at_10(),
                case.recall(),
                case.group_recall(),
                case.reciprocal_rank,
                case.predicted_pairs.saturating_sub(case.correct_pairs),
                case.page_binding(),
                case.ready_details,
                case.known_details,
                case.search_ms,
                case.source_errors,
                case.source_queries
            )?;
        }
        Ok(())
    }
}

fn ratio(hits: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        hits as f64 / total as f64
    }
}

fn metrics(cases: &[CaseResult], max_per_source: usize) -> Metrics {
    let precision_hits = cases.iter().map(|case| case.precision_hits).sum();
    let precision_slots = cases.iter().map(|case| case.precision_slots).sum();
    let recall_hits = cases.iter().map(|case| case.recall_hits).sum();
    let recall_total = cases.iter().map(|case| case.recall_total).sum();
    let group_recall_hits = cases.iter().map(|case| case.group_recall_hits).sum();
    let group_recall_total = cases.iter().map(|case| case.group_recall_total).sum();
    let expected_pairs = cases.iter().map(|case| case.expected_pairs).sum();
    let predicted_pairs = cases.iter().map(|case| case.predicted_pairs).sum();
    let correct_pairs = cases.iter().map(|case| case.correct_pairs).sum();
    let bound_listings = cases.iter().map(|case| case.bound_listings).sum();
    let listings = cases.iter().map(|case| case.listings).sum();
    let known_details = cases.iter().map(|case| case.known_details).sum();
    let ready_details = cases.iter().map(|case| case.ready_details).sum();
    let samples: Vec<u64> = cases.iter().map(|case| case.search_ms).collect();
    let latency = latency(&samples);
    let source_queries: usize = cases.iter().map(|case| case.source_queries).sum();
    let source_errors: usize = cases.iter().map(|case| case.source_errors).sum();
    Metrics {
        cases: cases.len(),
        precision_at_10: ratio(precision_hits, precision_slots),
        precision_hits,
        precision_slots,
        recall: ratio(recall_hits, recall_total),
        recall_hits,
        recall_total,
        group_recall: ratio(group_recall_hits, group_recall_total),
        group_recall_hits,
        group_recall_total,
        mrr: cases.iter().map(|case| case.reciprocal_rank).sum::<f64>() / cases.len().max(1) as f64,
        duplicate_precision: if predicted_pairs == 0 {
            1.0
        } else {
            ratio(correct_pairs, predicted_pairs)
        },
        duplicate_recall: if expected_pairs == 0 {
            1.0
        } else {
            ratio(correct_pairs, expected_pairs)
        },
        expected_pairs,
        predicted_pairs,
        correct_pairs,
        false_merges: predicted_pairs.saturating_sub(correct_pairs),
        page_binding: ratio(bound_listings, listings),
        bound_listings,
        listings,
        detail_readiness: ratio(ready_details, known_details),
        known_details,
        ready_details,
        unknown_details: cases.iter().map(|case| case.unknown_details.len()).sum(),
        p50_ms: latency.p50_ms,
        p95_ms: latency.p95_ms,
        max_ms: latency.max_ms,
        source_queries,
        source_errors,
        source_error_rate: ratio(source_errors, source_queries),
        max_per_source,
    }
}

fn run_benchmark() -> Report {
    let root = fixtures_root();
    let text = read_fixture(&root, "search/cases.json").expect("qrels benchmark");
    let qrels: Qrels = serde_json::from_str(&text).expect("корректный JSON qrels");
    validate_qrels(&qrels, &root);
    let documents: HashMap<&str, &Document> = qrels
        .documents
        .iter()
        .map(|document| (document.key.as_str(), document))
        .collect();
    let options = SearchOptions::default();
    let cases = qrels
        .cases
        .iter()
        .map(|case| run_case(case, &documents, &options))
        .collect();
    Report::new(cases, options.max_per_source)
}

fn run_case(
    case: &Case,
    documents: &HashMap<&str, &Document>,
    options: &SearchOptions,
) -> CaseResult {
    let fetcher = Arc::new(FixtureFetcher::new(case, documents).expect("маршруты fixture"));
    run_case_with_fetcher(case, documents, options, fetcher)
}

fn run_case_with_fetcher(
    case: &Case,
    documents: &HashMap<&str, &Document>,
    options: &SearchOptions,
    fetcher: Arc<FixtureFetcher>,
) -> CaseResult {
    let polite = polite(Arc::clone(&fetcher));
    let sources: Vec<Arc<dyn ModSource>> = case
        .sources
        .iter()
        .map(|id| source_for(id, Arc::clone(&polite)))
        .collect();
    let service = SearchService::new(
        sources,
        Arc::new(|_| SourceStatus::Ok),
        options.clone(),
        None,
    );
    let cancel = AtomicBool::new(false);
    let started = Instant::now();
    let response: SearchResponse = service.search(&case.query, &cancel, None);
    let search_ms = started.elapsed().as_millis() as u64;
    let mut harness_issues = Vec::new();
    let source_queries = response.sources.len();
    let source_errors = response
        .sources
        .iter()
        .filter(|report| report.status != SourceStatus::Ok)
        .count();

    let relevant: HashSet<&str> = case.relevant.iter().map(String::as_str).collect();
    let found_keys: HashSet<String> = response.listings.iter().map(listing_key).collect();
    let recall_hits = case
        .relevant
        .iter()
        .filter(|key| found_keys.contains(key.as_str()))
        .count();
    let missing: Vec<String> = case
        .relevant
        .iter()
        .filter(|key| !found_keys.contains(key.as_str()))
        .cloned()
        .collect();
    let expected_groups: HashSet<&str> = case
        .relevant
        .iter()
        .filter_map(|key| documents[key.as_str()].group.as_deref())
        .collect();
    let found_groups: HashSet<&str> = response
        .listings
        .iter()
        .filter(|listing| relevant.contains(listing_key(listing).as_str()))
        .filter_map(|listing| {
            documents
                .get(listing_key(listing).as_str())
                .and_then(|document| document.group.as_deref())
        })
        .collect();
    let group_recall_hits = expected_groups
        .iter()
        .filter(|group| found_groups.contains(**group))
        .count();

    let precision_slots = response.cards.len().min(10);
    let precision_hits = response
        .cards
        .iter()
        .take(10)
        .filter(|card| {
            card.listings
                .iter()
                .any(|listing| relevant.contains(listing_key(listing).as_str()))
        })
        .count();
    let first_relevant_rank = response.cards.iter().position(|card| {
        card.listings
            .iter()
            .any(|listing| relevant.contains(listing_key(listing).as_str()))
    });
    let reciprocal_rank = first_relevant_rank.map_or(0.0, |rank| 1.0 / (rank + 1) as f64);
    let ranking: Vec<RankedCard> = response
        .cards
        .iter()
        .take(10)
        .enumerate()
        .map(|(index, card)| RankedCard {
            place: index + 1,
            title: card.title.clone(),
            relevant: card
                .listings
                .iter()
                .any(|listing| relevant.contains(listing_key(listing).as_str())),
            keys: card
                .listings
                .iter()
                .map(listing_key)
                .collect::<Vec<_>>()
                .join("+"),
        })
        .collect();

    let expected_pairs: BTreeSet<(String, String)> = case
        .duplicate_pairs
        .iter()
        .map(|[left, right]| canonical_pair(left, right))
        .collect();
    let expected_links: BTreeSet<(String, String)> = case
        .duplicate_pairs
        .iter()
        .map(|[left, right]| (left.clone(), right.clone()))
        .collect();
    let mut predicted_pairs = BTreeSet::new();
    for card in &response.cards {
        for left in 0..card.listings.len() {
            for right in left + 1..card.listings.len() {
                predicted_pairs.insert(canonical_pair(
                    &listing_key(&card.listings[left]),
                    &listing_key(&card.listings[right]),
                ));
            }
        }
    }
    let correct_pairs = expected_pairs.intersection(&predicted_pairs).count();
    let false_merges: Vec<String> = predicted_pairs
        .difference(&expected_pairs)
        .map(|(left, right)| format!("{left}+{right}"))
        .collect();
    let missed_duplicates: Vec<String> = expected_links
        .into_iter()
        .filter(|(left, right)| !predicted_pairs.contains(&canonical_pair(left, right)))
        .map(|(left, right)| format!("{left}+{right}"))
        .collect();

    let mut bound_listings = 0;
    for listing in &response.listings {
        let bound = documents
            .get(listing_key(listing).as_str())
            .is_some_and(|document| {
                document.source == listing.source
                    && document.source_id == listing.source_id
                    && document.url == listing.url.as_str()
            });
        bound_listings += usize::from(bound);
        if !bound {
            harness_issues.push(format!(
                "page binding: {} {} {}",
                listing.source, listing.source_id, listing.url
            ));
        }
    }

    let detail_keys: HashSet<&str> = case
        .details
        .iter()
        .map(|detail| detail.key.as_str())
        .collect();
    let unknown_details: Vec<String> = case
        .relevant
        .iter()
        .filter(|key| !detail_keys.contains(key.as_str()))
        .cloned()
        .collect();
    let mut ready_details = 0;
    let mut detail_failures = Vec::new();
    for detail in &case.details {
        let document = documents[detail.key.as_str()];
        let source = service
            .sources()
            .iter()
            .find(|source| source.id() == document.source)
            .expect("источник detail");
        let url = Url::parse(&document.url).unwrap();
        match read_detail_offer(source.as_ref(), &url, &cancel) {
            Ok(offers)
                if offers.iter().any(|offer| {
                    offer.host.eq_ignore_ascii_case(&detail.offer_host)
                        && detail.offer_kind.matches(offer.kind)
                }) =>
            {
                ready_details += 1
            }
            Ok(offers) => detail_failures.push(DetailFailure {
                key: detail.key.clone(),
                reason: format!(
                    "ожидался {} {:?}, получено {offers:?}",
                    detail.offer_host, detail.offer_kind
                ),
            }),
            Err(error) => detail_failures.push(DetailFailure {
                key: detail.key.clone(),
                reason: error,
            }),
        }
    }

    let calls = fetcher.calls();
    harness_issues.extend(validate_calls(case, &calls, &fetcher.unrouted(), &response));

    let source_summaries = response
        .sources
        .iter()
        .map(|report| {
            format!(
                "{}: {:?}, count={}, note={:?}",
                report.source_id, report.status, report.count, report.note
            )
        })
        .collect();
    CaseResult {
        name: case.name.clone(),
        query: case.query.clone(),
        cards: response.cards.len(),
        listings: response.listings.len(),
        search_ms,
        source_queries,
        source_errors,
        precision_hits,
        precision_slots,
        recall_hits,
        recall_total: case.relevant.len(),
        group_recall_hits,
        group_recall_total: expected_groups.len(),
        reciprocal_rank,
        expected_pairs: expected_pairs.len(),
        predicted_pairs: predicted_pairs.len(),
        correct_pairs,
        bound_listings,
        known_details: case.details.len(),
        ready_details,
        ranking,
        missing,
        false_merges,
        missed_duplicates,
        detail_failures,
        unknown_details,
        sources: source_summaries,
        harness_issues,
    }
}

fn read_detail_offer(
    source: &dyn ModSource,
    url: &Url,
    cancel: &AtomicBool,
) -> Result<Vec<bmm_domain::models::Offer>, String> {
    let listing = source
        .listing(url, cancel)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "detail не прочитан".to_string())?;
    if listing.url != *url || listing.source != source.id() {
        return Err(format!(
            "detail привязан не к той странице: {} {}",
            listing.source, listing.url
        ));
    }
    source
        .offers(&listing, cancel)
        .map_err(|error| error.to_string())
}

fn listing_key(listing: &Listing) -> String {
    format!("{}:{}", listing.source, listing.source_id)
}

fn canonical_pair(left: &str, right: &str) -> (String, String) {
    if left <= right {
        (left.to_string(), right.to_string())
    } else {
        (right.to_string(), left.to_string())
    }
}

fn validate_calls(
    case: &Case,
    calls: &[FetchCall],
    unrouted: &[String],
    response: &SearchResponse,
) -> Vec<String> {
    let mut issues: Vec<String> = unrouted.to_vec();
    for report in &response.sources {
        if report.status != SourceStatus::Ok || report.pending || report.note.is_some() {
            issues.push(format!(
                "{}: статус {:?}, pending={}, note={:?}",
                report.source_id, report.status, report.pending, report.note
            ));
        }
    }
    if case.sources.iter().any(|source| source == "stmods")
        && !calls.iter().any(|call| {
            if call.method != "POST" {
                return false;
            }
            let Ok(url) = Url::parse(&call.url) else {
                return false;
            };
            url.host_str() == Some("stmods.org")
                && url.path() == "/search.php"
                && url
                    .query_pairs()
                    .any(|(key, value)| key == "search_request" && value == case.query.as_str())
                && url
                    .query_pairs()
                    .any(|(key, value)| key == "partition" && value == "beamng")
                && call
                    .form
                    .iter()
                    .any(|(key, value)| key.as_str() == "per_page_search" && value == "50")
                && call.form.iter().any(|(key, value)| {
                    key.as_str() == "search_order_by" && value == "`date_public` DESC"
                })
        })
    {
        issues.push(
            "STMods: POST query/form не соответствует запросу или параметрам BeamNG".to_string(),
        );
    }
    if case.sources.iter().any(|source| source == "modsgaming") {
        let home = calls
            .iter()
            .position(|call| call.method == "GET" && call.url == "https://www.modsgaming.us/");
        let exact = calls.iter().position(|call| {
            call.method == "GET"
                && Url::parse(&call.url).is_ok_and(|url| {
                    url.host_str() == Some("www.modsgaming.us")
                        && url.path() == "/search/"
                        && url
                            .query_pairs()
                            .any(|(key, value)| key == "q" && value == case.query.as_str())
                })
        });
        let broad = calls.iter().any(|call| {
            call.method == "GET"
                && Url::parse(&call.url).is_ok_and(|url| {
                    url.host_str() == Some("www.modsgaming.us")
                        && url.path() == "/search/"
                        && url.query_pairs().any(|(key, value)| {
                            key == "q" && value == format!("{} beamng.drive", case.query)
                        })
                })
        });
        if home.is_none() || exact.is_none_or(|exact| home.is_some_and(|home| exact < home)) {
            issues.push("ModsGaming: нет предварительного захода на главную".to_string());
        }
        if !broad {
            issues.push("ModsGaming: нет broad fallback beamng.drive".to_string());
        }
    }
    issues
}

fn validate_qrels(qrels: &Qrels, root: &Path) {
    assert_eq!(qrels.version, 1, "версия формата qrels");
    assert!(!qrels.cases.is_empty(), "нет случаев benchmark");
    let mut documents = HashMap::new();
    for document in &qrels.documents {
        assert!(
            documents.insert(document.key.as_str(), document).is_none(),
            "дубликат документа {}",
            document.key
        );
        assert_eq!(
            document.key,
            format!("{}:{}", document.source, document.source_id),
            "key должен совпадать с source:source_id"
        );
        let url = Url::parse(&document.url).expect("URL qrels");
        assert_eq!(url.scheme(), "https", "{}: нужен HTTPS", document.key);
        let host = url.host_str().unwrap_or_default();
        let valid_host = match document.source.as_str() {
            "modland" => host == "modland.net" || host.ends_with(".modland.net"),
            "stmods" => host == "stmods.org" || host.ends_with(".stmods.org"),
            "modsgaming" => host == "modsgaming.us" || host.ends_with(".modsgaming.us"),
            "modhub" => host == "modhub.us" || host.ends_with(".modhub.us"),
            other => panic!("неизвестный источник: {other}"),
        };
        assert!(valid_host, "{}: чужой host {host}", document.key);
    }
    for case in &qrels.cases {
        assert!(
            !case.query.trim().is_empty(),
            "{}: пустой запрос",
            case.name
        );
        assert!(!case.relevant.is_empty(), "{}: нет relevant", case.name);
        let source_set: HashSet<&str> = case.sources.iter().map(String::as_str).collect();
        assert_eq!(
            source_set.len(),
            case.sources.len(),
            "{}: повтор источника",
            case.name
        );
        assert_eq!(
            case.search_fixtures
                .keys()
                .map(String::as_str)
                .collect::<HashSet<_>>(),
            source_set,
            "{}: search_fixtures не совпадают с sources",
            case.name
        );
        assert!(
            case.home_fixtures
                .keys()
                .all(|source| source_set.contains(source.as_str())),
            "{}: лишняя главная",
            case.name
        );
        let relevant: HashSet<&str> = case.relevant.iter().map(String::as_str).collect();
        let irrelevant: HashSet<&str> = case.irrelevant.iter().map(String::as_str).collect();
        assert_eq!(
            relevant.len(),
            case.relevant.len(),
            "{}: повтор relevant",
            case.name
        );
        assert_eq!(
            irrelevant.len(),
            case.irrelevant.len(),
            "{}: повтор irrelevant",
            case.name
        );
        assert!(
            relevant.is_disjoint(&irrelevant),
            "{}: relevant и irrelevant пересекаются",
            case.name
        );
        for key in relevant.iter().chain(irrelevant.iter()) {
            let document = documents
                .get(key)
                .unwrap_or_else(|| panic!("{}: нет документа {key}", case.name));
            assert!(
                source_set.contains(document.source.as_str()),
                "{}: {key} из невыбранного источника",
                case.name
            );
            let fixture = &case.search_fixtures[&document.source];
            let html = read_fixture(root, fixture).expect("search fixture");
            let url = Url::parse(&document.url).unwrap();
            assert!(
                html.contains(url.path()),
                "{}: {key} отсутствует в {fixture}",
                case.name
            );
        }
        for key in &case.relevant {
            assert!(
                documents[key.as_str()].group.is_some(),
                "{}: у relevant {key} нет группы",
                case.name
            );
        }
        let mut pairs = HashSet::new();
        for [left, right] in &case.duplicate_pairs {
            assert!(
                relevant.contains(left.as_str()),
                "{}: левый дубль не relevant",
                case.name
            );
            assert!(
                relevant.contains(right.as_str()),
                "{}: правый дубль не relevant",
                case.name
            );
            assert_ne!(
                documents[left.as_str()].source,
                documents[right.as_str()].source,
                "{}: дубль внутри одного источника",
                case.name
            );
            let pair = canonical_pair(left, right);
            assert!(pairs.insert(pair), "{}: повтор duplicate_pairs", case.name);
        }
        let mut details = HashSet::new();
        for detail in &case.details {
            assert!(
                relevant.contains(detail.key.as_str()),
                "{}: detail не relevant",
                case.name
            );
            assert!(
                details.insert(detail.key.as_str()),
                "{}: повтор detail",
                case.name
            );
            read_fixture(root, &detail.fixture).expect("detail fixture");
        }
    }
}

fn print_baseline(report: &Report) {
    println!("{report}");
    for case in &report.cases {
        println!("\n[{}] запрос: {}", case.name, case.query);
        println!("  источники: {}", case.sources.join("; "));
        println!("  карточек={}, listings={}", case.cards, case.listings);
        println!(
            "  поиск={} ms, ошибок источников={}/{}",
            case.search_ms, case.source_errors, case.source_queries
        );
        for card in &case.ranking {
            println!(
                "  {:>2}. [{}] {} — {}",
                card.place,
                if card.relevant { "rel" } else { "irr" },
                card.title,
                card.keys
            );
        }
        if !case.missing.is_empty() {
            println!("  не найдены: {}", case.missing.join(", "));
        }
        if !case.false_merges.is_empty() {
            println!("  ложные склейки: {}", case.false_merges.join(", "));
        }
        if !case.missed_duplicates.is_empty() {
            println!("  пропущенные дубли: {}", case.missed_duplicates.join(", "));
        }
        for failure in &case.detail_failures {
            println!("  detail {}: {}", failure.key, failure.reason);
        }
        if !case.unknown_details.is_empty() {
            println!(
                "  detail неизвестен (не failure): {}",
                case.unknown_details.join(", ")
            );
        }
    }
    let issues = report.harness_issues();
    if !issues.is_empty() {
        println!("\nПроблемы harness:\n  {}", issues.join("\n  "));
    }
}

#[test]
#[ignore = "метрика: cargo test -p bmm-sources search_benchmark -- --ignored --nocapture"]
fn search_benchmark() {
    let report = run_benchmark();
    let issues = report.harness_issues();
    assert!(
        issues.is_empty(),
        "benchmark harness:\n  {}",
        issues.join("\n  ")
    );
    println!("{report}");
}

#[test]
#[ignore = "baseline: cargo test -p bmm-sources search_benchmark_baseline_report -- --ignored --nocapture"]
fn search_benchmark_baseline_report() {
    let report = run_benchmark();
    let issues = report.harness_issues();
    assert!(
        issues.is_empty(),
        "benchmark harness:\n  {}",
        issues.join("\n  ")
    );
    print_baseline(&report);
}

#[test]
fn fixture_search_quality_gate() {
    let report = run_benchmark();
    let issues = report.harness_issues();
    assert!(
        issues.is_empty(),
        "benchmark harness:\n  {}",
        issues.join("\n  ")
    );
    println!("{report}");
    let metrics = report.metrics;
    let mut failures = Vec::new();
    if metrics.false_merges != 0 {
        failures.push(format!("ложных склеек {} (нужно 0)", metrics.false_merges));
    }
    if metrics.precision_at_10 < MIN_PRECISION_AT_10 {
        failures.push(format!(
            "precision@10 {:.4} < {MIN_PRECISION_AT_10:.2}",
            metrics.precision_at_10
        ));
    }
    // URL recall — только диагностика: newest_only намеренно оставляет одну
    // самую свежую карточку версии, поэтому требование всех URL противоречило
    // бы контракту выдачи. Quality gate проверяет покрытие групп релевантных модов.
    if metrics.group_recall < MIN_GROUP_RECALL {
        failures.push(format!(
            "recall групп {:.4} < {MIN_GROUP_RECALL:.2}",
            metrics.group_recall
        ));
    }
    if metrics.mrr < MIN_MRR {
        failures.push(format!("MRR {:.4} < {MIN_MRR:.2}", metrics.mrr));
    }
    if metrics.page_binding != 1.0 {
        failures.push(format!("page binding {:.4} != 1.00", metrics.page_binding));
    }
    if metrics.known_details == 0 {
        failures.push("нет известных detail cases".to_string());
    } else if metrics.detail_readiness < MIN_DETAIL_READINESS {
        failures.push(format!(
            "detail→offer readiness {:.4} < {MIN_DETAIL_READINESS:.2}",
            metrics.detail_readiness
        ));
    }
    assert!(
        failures.is_empty(),
        "quality gate не пройден:\n  {}",
        failures.join("\n  ")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_qrels() -> Qrels {
        let text = read_fixture(&fixtures_root(), "search/cases.json").expect("qrels benchmark");
        serde_json::from_str(&text).expect("корректный JSON qrels")
    }

    #[test]
    fn latency_percentiles_use_nearest_rank() {
        let durations = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        let summary = latency(&durations);
        assert_eq!(summary.p50_ms, 5);
        assert_eq!(summary.p95_ms, 10);
        assert_eq!(summary.max_ms, 10);

        let one = latency(&[7]);
        assert_eq!(one.p50_ms, 7);
        assert_eq!(one.p95_ms, 7);

        let empty = latency(&[]);
        assert_eq!((empty.p50_ms, empty.p95_ms, empty.max_ms), (0, 0, 0));
    }

    #[test]
    fn unrouted_detail_get_is_reported_as_harness_issue() {
        let qrels = fixture_qrels();
        let documents: HashMap<&str, &Document> = qrels
            .documents
            .iter()
            .map(|document| (document.key.as_str(), document))
            .collect();
        let case = qrels
            .cases
            .iter()
            .find(|case| case.name == "bmw m8")
            .unwrap();
        let mut fetcher = FixtureFetcher::new(case, &documents).expect("маршруты fixture");
        let detail = &case.details[0];
        let url = Url::parse(&documents[detail.key.as_str()].url).unwrap();
        let request = format!("GET {url}");
        assert!(fetcher.routes.remove(&request).is_some());

        let result = run_case_with_fetcher(
            case,
            &documents,
            &SearchOptions::default(),
            Arc::new(fetcher),
        );

        assert_eq!(result.ready_details, 0);
        assert_eq!(result.detail_failures.len(), 1);
        assert!(result.detail_failures[0].reason.contains(&request));
        assert!(
            result.harness_issues.iter().any(|issue| issue == &request),
            "неизвестный detail GET должен стать harness issue: {:?}",
            result.harness_issues
        );
    }

    #[test]
    fn stmods_post_payload_is_validated() {
        let qrels = fixture_qrels();
        let case = qrels
            .cases
            .iter()
            .find(|case| case.name == "bmw m5")
            .unwrap();
        let response = SearchResponse {
            cards: Vec::new(),
            sources: Vec::new(),
            listings: Vec::new(),
        };
        let url = "https://stmods.org/search.php?search_request=bmw%20m5&partition=beamng";
        let form = vec![
            ("per_page_search".to_string(), "50".to_string()),
            (
                "search_order_by".to_string(),
                "`date_public` DESC".to_string(),
            ),
        ];
        let valid = FetchCall {
            method: "POST",
            url: url.to_string(),
            form: form.clone(),
        };
        let issues = validate_calls(case, std::slice::from_ref(&valid), &[], &response);
        assert!(issues.is_empty(), "корректный STMods POST: {issues:?}");

        let variants = [
            (
                "search_request",
                "https://stmods.org/search.php?search_request=bmw%20m8&partition=beamng",
                form.clone(),
            ),
            (
                "partition",
                "https://stmods.org/search.php?search_request=bmw%20m5&partition=cars",
                form.clone(),
            ),
            (
                "per_page_search",
                url,
                vec![
                    ("per_page_search".to_string(), "10".to_string()),
                    (
                        "search_order_by".to_string(),
                        "`date_public` DESC".to_string(),
                    ),
                ],
            ),
            (
                "missing_search_order_by",
                url,
                vec![("per_page_search".to_string(), "50".to_string())],
            ),
            (
                "wrong_search_order_by",
                url,
                vec![
                    ("per_page_search".to_string(), "50".to_string()),
                    (
                        "search_order_by".to_string(),
                        "`date_public` ASC".to_string(),
                    ),
                ],
            ),
        ];
        for (name, url, form) in variants {
            let call = FetchCall {
                method: "POST",
                url: url.to_string(),
                form,
            };
            let issues = validate_calls(case, std::slice::from_ref(&call), &[], &response);
            assert!(
                issues.iter().any(|issue| issue.starts_with("STMods:")),
                "{name}: повреждённый STMods POST должен стать harness issue: {issues:?}"
            );
        }
    }
}

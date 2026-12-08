//! Локальное предпочтение источника для запроса.
//!
//! Человек скачал мод из выдачи — значит, этот сайт для такого запроса ему
//! подошёл. Запоминаем только явный выбор и только как подсказку: при равной
//! релевантности карточка с выбранным сайтом встаёт выше. Более точное
//! совпадение предпочтение не перебивает, на одном выборе оно не включается.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Serialize;

use crate::atomic;

/// Сколько раз источник должен быть выбран, прежде чем он станет подсказкой.
/// Один клик — ещё не предпочтение: так случайность не выдаётся за привычку.
pub const MIN_CHOICES: u32 = 2;

/// Предел числа запросов, чтобы файл не рос бесконечно.
const MAX_QUERIES: usize = 512;

/// Предел счётчика одного источника: дальше хранить точное число незачем.
const MAX_CHOICES: u32 = 1000;

#[derive(Debug, thiserror::Error)]
pub enum PreferenceError {
    #[error("{0}")]
    Io(String),
}

/// Что запомнили: для запроса — сколько раз выбран каждый сайт.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreferenceEntry {
    pub query: String,
    pub source: String,
    pub choices: u32,
}

/// Подсказка для ранжирования. Реализация обязана быть дешёвой: её зовут на
/// каждом поиске.
pub trait RankingPreferences {
    /// Сайт, который человек чаще выбирал для этого запроса. `None` — мнения нет.
    fn preferred_source(&self, query: &str) -> Option<String>;
}

#[derive(Debug, Default)]
struct State {
    enabled: bool,
    items: BTreeMap<String, BTreeMap<String, u32>>,
}

pub struct PreferenceStore {
    path: Option<PathBuf>,
    state: Mutex<State>,
    load_warnings: Vec<String>,
}

impl PreferenceStore {
    pub fn new(path: Option<PathBuf>) -> Self {
        let (state, load_warnings) = match &path {
            Some(path) => load(path),
            None => (
                State {
                    enabled: true,
                    items: BTreeMap::new(),
                },
                Vec::new(),
            ),
        };
        Self {
            path,
            state: Mutex::new(state),
            load_warnings,
        }
    }

    pub fn load_warnings(&self) -> &[String] {
        &self.load_warnings
    }

    pub fn is_enabled(&self) -> bool {
        lock(&self.state).enabled
    }

    /// Сколько запросов запомнено — для настроек.
    pub fn queries(&self) -> usize {
        lock(&self.state).items.len()
    }

    pub fn entries(&self) -> Vec<PreferenceEntry> {
        let state = lock(&self.state);
        state
            .items
            .iter()
            .flat_map(|(query, sources)| {
                sources.iter().map(|(source, choices)| PreferenceEntry {
                    query: query.clone(),
                    source: source.clone(),
                    choices: *choices,
                })
            })
            .collect()
    }

    /// Запомнить выбор сайта для запроса. Выключенное обучение не пишет ничего.
    pub fn record(&self, query: &str, source: &str) -> Result<(), PreferenceError> {
        let query = normalize_query(query);
        let source = normalize_source(source);
        if query.is_empty() || source.is_empty() {
            return Ok(());
        }
        let mut state = lock(&self.state);
        if !state.enabled {
            return Ok(());
        }
        let previous = state.items.clone();
        make_room(&mut state.items, &query);
        let tally = state.items.entry(query).or_default();
        let choices = tally.entry(source).or_insert(0);
        *choices = choices.saturating_add(1).min(MAX_CHOICES);
        if let Err(error) = self.save_locked(&state) {
            state.items = previous;
            return Err(error);
        }
        Ok(())
    }

    pub fn set_enabled(&self, enabled: bool) -> Result<(), PreferenceError> {
        let mut state = lock(&self.state);
        if state.enabled == enabled {
            return Ok(());
        }
        let previous = state.enabled;
        state.enabled = enabled;
        if let Err(error) = self.save_locked(&state) {
            state.enabled = previous;
            return Err(error);
        }
        Ok(())
    }

    /// Забыть все выборы. Настройка «включено/выключено» остаётся как была.
    pub fn reset(&self) -> Result<(), PreferenceError> {
        let mut state = lock(&self.state);
        let previous = std::mem::take(&mut state.items);
        if let Err(error) = self.save_locked(&state) {
            state.items = previous;
            return Err(error);
        }
        Ok(())
    }

    fn save_locked(&self, state: &State) -> Result<(), PreferenceError> {
        let Some(path) = &self.path else {
            return Ok(());
        };

        #[derive(Serialize)]
        struct FileItem {
            query: String,
            source: String,
            choices: u32,
        }

        #[derive(Serialize)]
        struct FileModel {
            schema: i32,
            enabled: bool,
            items: Vec<FileItem>,
        }

        let model = FileModel {
            schema: 1,
            enabled: state.enabled,
            items: state
                .items
                .iter()
                .flat_map(|(query, sources)| {
                    sources.iter().map(|(source, choices)| FileItem {
                        query: query.clone(),
                        source: source.clone(),
                        choices: *choices,
                    })
                })
                .collect(),
        };
        let json = serde_json::to_string_pretty(&model)
            .map_err(|error| PreferenceError::Io(error.to_string()))?;
        atomic::write_atomic(path, json.as_bytes())
            .map_err(|error| PreferenceError::Io(error.to_string()))
    }
}

impl RankingPreferences for PreferenceStore {
    fn preferred_source(&self, query: &str) -> Option<String> {
        let query = normalize_query(query);
        if query.is_empty() {
            return None;
        }
        let state = lock(&self.state);
        if !state.enabled {
            return None;
        }
        let sources = state.items.get(&query)?;
        let (source, &best) = sources.iter().max_by_key(|(_, choices)| **choices)?;
        if best < MIN_CHOICES {
            return None;
        }
        // Ничья между сайтами — мнения нет: угадывать нечего.
        if sources.values().filter(|choices| **choices == best).count() > 1 {
            return None;
        }
        Some(source.clone())
    }
}

fn lock(state: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|error| error.into_inner())
}

fn normalize_query(query: &str) -> String {
    query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn normalize_source(source: &str) -> String {
    source.trim().to_ascii_lowercase()
}

/// Место под новый запрос: самый малополезный уходит, чтобы файл не рос вечно.
fn make_room(items: &mut BTreeMap<String, BTreeMap<String, u32>>, query: &str) {
    if items.contains_key(query) || items.len() < MAX_QUERIES {
        return;
    }
    let least = items
        .iter()
        .map(|(key, sources)| (key.clone(), sources.values().copied().sum::<u32>()))
        .min_by_key(|(_, total)| *total)
        .map(|(key, _)| key);
    if let Some(key) = least {
        items.remove(&key);
    }
}

fn load(path: &Path) -> (State, Vec<String>) {
    let mut state = State {
        enabled: true,
        items: BTreeMap::new(),
    };
    if !path.exists() {
        return (state, Vec::new());
    }
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            return (
                state,
                vec![format!(
                    "не удалось прочитать предпочтения поиска: {error}; обучение начнётся заново"
                )],
            );
        }
    };
    let value: serde_json::Value = match crate::json5_safe::from_str(&text) {
        Ok(value) => value,
        Err(_) => {
            return (
                state,
                vec!["файл предпочтений поиска повреждён; обучение начнётся заново".to_string()],
            );
        }
    };
    let Some(root) = value.as_object() else {
        return (
            state,
            vec![
                "файл предпочтений поиска имеет неверный формат; обучение начнётся заново"
                    .to_string(),
            ],
        );
    };
    if let Some(enabled) = root.get("enabled").and_then(serde_json::Value::as_bool) {
        state.enabled = enabled;
    }
    let Some(array) = root.get("items").and_then(serde_json::Value::as_array) else {
        return (state, Vec::new());
    };

    let mut skipped = 0;
    for item in array {
        let Some(object) = item.as_object() else {
            skipped += 1;
            continue;
        };
        let query = object
            .get("query")
            .and_then(serde_json::Value::as_str)
            .map(normalize_query)
            .filter(|query| !query.is_empty());
        let source = object
            .get("source")
            .and_then(serde_json::Value::as_str)
            .map(normalize_source)
            .filter(|source| !source.is_empty());
        let choices = object
            .get("choices")
            .and_then(serde_json::Value::as_u64)
            .and_then(|choices| u32::try_from(choices).ok())
            .filter(|choices| *choices > 0);
        let (Some(query), Some(source), Some(choices)) = (query, source, choices) else {
            skipped += 1;
            continue;
        };
        make_room(&mut state.items, &query);
        let tally = state.items.entry(query).or_default();
        let stored = tally.entry(source).or_insert(0);
        *stored = stored.saturating_add(choices).min(MAX_CHOICES);
    }

    let warnings = if skipped > 0 {
        vec![format!(
            "предпочтений поиска пропущено из-за неверной записи: {skipped}; остальные сохранены"
        )]
    } else {
        Vec::new()
    };
    (state, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_choice_is_not_a_preference() {
        let store = PreferenceStore::new(None);
        store.record("Toyota Sienna", "modland").unwrap();
        assert_eq!(store.preferred_source("Toyota Sienna"), None);
        store.record("Toyota Sienna", "modland").unwrap();
        assert_eq!(
            store.preferred_source("Toyota Sienna"),
            Some("modland".to_string())
        );
    }

    #[test]
    fn tie_between_sources_has_no_preference() {
        let store = PreferenceStore::new(None);
        for _ in 0..2 {
            store.record("bmw m5", "modland").unwrap();
            store.record("bmw m5", "stmods").unwrap();
        }
        assert_eq!(store.preferred_source("bmw m5"), None);
    }

    #[test]
    fn query_and_source_are_normalized() {
        let store = PreferenceStore::new(None);
        store.record("  Toyota   SIENNA ", " ModLand ").unwrap();
        store.record("toyota sienna", "modland").unwrap();
        assert_eq!(
            store.preferred_source("TOYOTA   sienna"),
            Some("modland".to_string())
        );
    }

    #[test]
    fn disabled_store_neither_learns_nor_advises() {
        let store = PreferenceStore::new(None);
        store.set_enabled(false).unwrap();
        store.record("bmw m5", "modland").unwrap();
        store.record("bmw m5", "modland").unwrap();
        assert_eq!(store.preferred_source("bmw m5"), None);
        assert_eq!(store.queries(), 0);

        store.set_enabled(true).unwrap();
        store.record("bmw m5", "modland").unwrap();
        store.record("bmw m5", "modland").unwrap();
        assert_eq!(
            store.preferred_source("bmw m5"),
            Some("modland".to_string())
        );
    }

    #[test]
    fn reset_forgets_choices_but_keeps_the_switch() {
        let store = PreferenceStore::new(None);
        store.set_enabled(false).unwrap();
        store.record("bmw m5", "modland").unwrap();
        store.set_enabled(true).unwrap();
        for _ in 0..2 {
            store.record("bmw m5", "modland").unwrap();
        }
        assert!(store.preferred_source("bmw m5").is_some());

        store.reset().unwrap();

        assert_eq!(store.preferred_source("bmw m5"), None);
        assert_eq!(store.queries(), 0);
        assert!(store.is_enabled());
    }

    #[test]
    fn file_round_trip_keeps_choices_and_switch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ranking.json");
        {
            let store = PreferenceStore::new(Some(path.clone()));
            for _ in 0..3 {
                store.record("gambler hills", "stmods").unwrap();
            }
            store.set_enabled(false).unwrap();
        }

        let store = PreferenceStore::new(Some(path));
        assert!(!store.is_enabled());
        assert_eq!(store.entries().len(), 1);
        assert_eq!(store.entries()[0].choices, 3);
        // Выключено — подсказки нет, даже если данные есть.
        assert_eq!(store.preferred_source("gambler hills"), None);
    }

    #[test]
    fn corrupt_file_starts_empty_without_blocking_saves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ranking.json");
        fs::write(&path, "{ это не json").unwrap();

        let store = PreferenceStore::new(Some(path.clone()));
        assert_eq!(store.queries(), 0);
        assert_eq!(store.load_warnings().len(), 1);

        store.record("bmw e34", "stmods").unwrap();
        store.record("bmw e34", "stmods").unwrap();
        assert_eq!(
            store.preferred_source("bmw e34"),
            Some("stmods".to_string())
        );
    }

    #[test]
    fn missing_file_starts_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = PreferenceStore::new(Some(dir.path().join("absent.json")));
        assert!(store.is_enabled());
        assert_eq!(store.queries(), 0);
        assert!(store.load_warnings().is_empty());
    }

    #[test]
    fn save_failure_rolls_back_the_choice() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, b"x").unwrap();
        // Родитель — файл, поэтому запись невозможна.
        let store = PreferenceStore::new(Some(blocker.join("ranking.json")));
        let result = store.record("bmw m5", "modland");
        assert!(result.is_err(), "{result:?}");
        assert_eq!(store.queries(), 0);
    }

    #[test]
    fn growth_is_capped() {
        let store = PreferenceStore::new(None);
        for index in 0..(MAX_QUERIES + 10) {
            let query = format!("query {index}");
            store.record(&query, "modland").unwrap();
            store.record(&query, "modland").unwrap();
        }
        assert_eq!(store.queries(), MAX_QUERIES);
    }
}

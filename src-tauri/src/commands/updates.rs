//! Проверка обновлений, скрытие версий и страницы модов.

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::Utc;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use bmm_checks::runner::SourceRunReport;
use bmm_checks::{
    BindingActions, UpdateCheckService, UpdateFinding, UpdateProgress, UpdateRunReport,
};
use bmm_domain::library::{LibraryStore, ModBinding};
use bmm_domain::versioning::UpdateStatus;
use bmm_sources::sources::SourceStatus;

use crate::error::AppError;
use crate::state::AppState;

mod types;
pub use types::*;

#[tauri::command]
pub async fn updates_snapshot(
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<UpdatesSnapshotDto, AppError> {
    snapshot_off_thread(state.inner().clone()).await
}

/// Снимок обновлений — в отдельном потоке: на большой библиотеке он собирается
/// заметно, а прямо в асинхронной команде занимал поток, который нужен остальным.
pub(crate) async fn snapshot_off_thread(
    state: Arc<AppState>,
) -> Result<UpdatesSnapshotDto, AppError> {
    tauri::async_runtime::spawn_blocking(move || build_snapshot(&state))
        .await
        .map_err(|error| AppError::new("task", error.to_string()))
}

fn progress_event(request_id: u64, progress: &UpdateProgress) -> UpdatesEventDto {
    UpdatesEventDto {
        followed: 0,
        coverage: None,
        request_id,
        phase: "progress".to_string(),
        progress: Some(progress_dto(progress)),
        findings: Vec::new(),
        hidden: Vec::new(),
        suggestions: Vec::new(),
        sources: Vec::new(),
        new_count: 0,
        up_to_date: 0,
        requests: 0,
        cancelled: false,
        stopped_by_time: false,
        error: None,
    }
}

fn page_search_service(state: &AppState) -> Option<Arc<bmm_sources::search::SearchService>> {
    let runtime = state.search.clone()?;
    let settings = state.settings.load().settings;
    let sources: Vec<Arc<dyn bmm_sources::sources::ModSource>> = runtime
        .service
        .sources()
        .iter()
        .filter(|source| {
            !settings
                .disabled_sources
                .iter()
                .any(|disabled| disabled.eq_ignore_ascii_case(source.id()))
        })
        .cloned()
        .collect();
    let fetcher = runtime.fetcher.clone();
    let options = runtime.service.options().clone();
    let decisions: Arc<dyn bmm_domain::matches::MatchDecisions + Send + Sync> =
        runtime.matches.clone();
    let notes = fetcher.notes();
    Some(Arc::new(
        bmm_sources::search::SearchService::new(
            sources,
            Arc::new(move |source| fetcher.status_of(source)),
            options,
            Some(decisions),
        )
        .with_notes(notes),
    ))
}

struct PageBusyGuard(Arc<AtomicBool>);

impl PageBusyGuard {
    fn acquire(busy: Arc<AtomicBool>) -> Option<Self> {
        if busy.swap(true, Ordering::SeqCst) {
            None
        } else {
            Some(Self(busy))
        }
    }
}

impl Drop for PageBusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Чем искать мод на сайтах: название из его архива (`info.json`), иначе из библиотеки.
fn page_title(state: &AppState, mod_id: &str) -> Option<String> {
    crate::commands::library::archive_title_of(state, mod_id)
        .or_else(|| state.library.get_mod(mod_id).map(|item| item.name))
}

fn run_page_search(
    app: &AppHandle,
    state: &AppState,
    request_id: u64,
    cancel: &AtomicBool,
    retry_recent: bool,
) -> bmm_checks::PageSearchReport {
    let Some(service) = page_search_service(state) else {
        return bmm_checks::PageSearchReport::default();
    };
    // Десятки привязок и отметок поиска — одной записью файла библиотеки.
    let _batch = state.library.batch();
    let store = state.library.clone();
    let app_for_progress = app.clone();
    let mut progress = |progress: &UpdateProgress| {
        let _ = app_for_progress.emit("updates://event", progress_event(request_id, progress));
    };
    let include_disabled = state.settings.load().settings.check_disabled_mods;
    bmm_checks::find_pages_until(
        store.as_ref(),
        service.as_ref(),
        Utc::now().fixed_offset(),
        cancel,
        include_disabled,
        retry_recent,
        &|mod_id| page_title(state, mod_id),
        &|mod_id| crate::commands::library::archive_author_of(state, mod_id),
        Some(&mut progress),
        bmm_checks::PAGE_SEARCH_TOTAL_BUDGET,
    )
}

/// Сайты, которые в этой проверке не открылись (блокировка, сайт лежит): их моды
/// ищем на других сайтах.
pub(crate) fn down_sites(report: &UpdateRunReport) -> Vec<String> {
    report
        .sources
        .iter()
        .filter(|source| source.status == SourceStatus::Unavailable)
        .map(|source| source.source.clone())
        .collect()
}

/// Моды с недоступных сайтов — на других сайтах. `only` — один мод.
fn run_fallback_search(
    app: Option<&AppHandle>,
    state: &AppState,
    request_id: u64,
    cancel: &AtomicBool,
    down: &[String],
    only: Option<&str>,
) -> bmm_checks::PageSearchReport {
    if down.is_empty() {
        return bmm_checks::PageSearchReport::default();
    }
    let Some(service) = page_search_service(state) else {
        return bmm_checks::PageSearchReport::default();
    };
    let _batch = state.library.batch();
    let mut progress = |progress: &UpdateProgress| {
        if let Some(app) = app {
            let _ = app.emit("updates://event", progress_event(request_id, progress));
        }
    };
    let include_disabled = state.settings.load().settings.check_disabled_mods;
    bmm_checks::find_fallback_pages(
        state.library.as_ref(),
        service.as_ref(),
        Utc::now().fixed_offset(),
        cancel,
        down,
        include_disabled,
        only,
        &|mod_id| page_title(state, mod_id),
        &|mod_id| crate::commands::library::archive_author_of(state, mod_id),
        Some(&mut progress),
    )
}

/// Подбор страниц после проверки: сначала запасные сайты модам с недоступных сайтов,
/// потом страницы модам без страниц. Подбор — подсказка: его сбой не съедает итог.
pub(crate) fn search_after_check(
    app: &AppHandle,
    state: &AppState,
    request_id: u64,
    cancel: &AtomicBool,
    report: &UpdateRunReport,
) -> bmm_checks::PageSearchReport {
    let down = down_sites(report);
    let fallback = std::panic::catch_unwind(AssertUnwindSafe(|| {
        run_fallback_search(Some(app), state, request_id, cancel, &down, None)
    }))
    .unwrap_or_default();
    if fallback.cancelled {
        return fallback;
    }
    let pages = std::panic::catch_unwind(AssertUnwindSafe(|| {
        run_page_search(app, state, request_id, cancel, false)
    }))
    .unwrap_or_default();
    add_page_reports(fallback, pages)
}

pub(crate) fn add_page_reports(
    first: bmm_checks::PageSearchReport,
    second: bmm_checks::PageSearchReport,
) -> bmm_checks::PageSearchReport {
    let mut skipped = first.skipped_sites;
    for site in second.skipped_sites {
        if !skipped.contains(&site) {
            skipped.push(site);
        }
    }
    bmm_checks::PageSearchReport {
        found: first.found + second.found,
        followed: first.followed + second.followed,
        searched: first.searched + second.searched,
        cancelled: first.cancelled || second.cancelled,
        skipped_sites: skipped,
    }
}

/// Взятые под наблюдение страницы проверяем сразу — но не после «Остановить»:
/// иначе отменённый поиск превращался в новую проверку на минуты.
pub(crate) fn recheck_after_pages(report: &bmm_checks::PageSearchReport) -> bool {
    report.followed > 0 && !report.cancelled
}

/// «Найти страницу» у одного мода: только он, без общей очереди.
fn run_single_page_search(
    state: &AppState,
    mod_id: &str,
    cancel: &AtomicBool,
) -> bmm_checks::PageSearchReport {
    let Some(service) = page_search_service(state) else {
        return bmm_checks::PageSearchReport::default();
    };
    let _batch = state.library.batch();
    bmm_checks::find_page_of(
        state.library.as_ref(),
        service.as_ref(),
        Utc::now().fixed_offset(),
        cancel,
        mod_id,
        &|mod_id| page_title(state, mod_id),
        &|mod_id| crate::commands::library::archive_author_of(state, mod_id),
    )
}

/// Вторые страницы для модов, у которых страница уже есть (только уверенные).
fn run_extra_page_search(
    app: &AppHandle,
    state: &AppState,
    request_id: u64,
    cancel: &AtomicBool,
) -> bmm_checks::PageSearchReport {
    let Some(service) = page_search_service(state) else {
        return bmm_checks::PageSearchReport::default();
    };
    let _batch = state.library.batch();
    let store = state.library.clone();
    let app_for_progress = app.clone();
    let mut progress = |progress: &UpdateProgress| {
        let _ = app_for_progress.emit("updates://event", progress_event(request_id, progress));
    };
    let include_disabled = state.settings.load().settings.check_disabled_mods;
    bmm_checks::find_extra_pages(
        store.as_ref(),
        service.as_ref(),
        Utc::now().fixed_offset(),
        cancel,
        include_disabled,
        &|mod_id| page_title(state, mod_id),
        &|mod_id| crate::commands::library::archive_author_of(state, mod_id),
        Some(&mut progress),
    )
}

#[tauri::command]
pub async fn updates_start(
    app: AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    force: bool,
    request_id: u64,
    only: Option<String>,
) -> Result<(), AppError> {
    start_updates(app, state.inner().clone(), force, request_id, only).await
}

/// Повтор после сбоя одного сайта: снимаем паузу и запускаем обычную проверку.
/// Свежие моды при этом не трогаются — пойдут только те, кому уже пора.
#[tauri::command]
pub async fn updates_retry_source(
    app: AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    source: String,
    request_id: u64,
) -> Result<(), AppError> {
    let state = state.inner().clone();
    if let Some(runtime) = &state.update {
        runtime.coordinator.resolve_human_check(&source);
    }
    start_updates(app, state, false, request_id, None).await
}

/// `only` — проверить один сайт (после прохождения его проверки «вы человек?»):
/// остальные сайты и поиск страниц не трогаются.
async fn start_updates(
    app: AppHandle,
    state: Arc<AppState>,
    force: bool,
    request_id: u64,
    only: Option<String>,
) -> Result<(), AppError> {
    let runtime = state
        .update
        .clone()
        .ok_or_else(|| AppError::new("updates", "Проверка обновлений недоступна."))?;
    let page_cancel = runtime.page_cancel.clone();
    let page_busy = runtime.page_busy.clone();
    let settings = state.settings.load().settings;
    {
        let mut enabled = runtime
            .enabled
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        enabled.clear();
        for source in runtime.sources.iter() {
            if !settings
                .disabled_sources
                .iter()
                .any(|disabled| disabled.eq_ignore_ascii_case(source.id()))
            {
                enabled.insert(source.id().to_string());
            }
        }
    }
    let coordinator = runtime.coordinator.clone();
    let names: HashMap<String, String> = runtime
        .sources
        .iter()
        .map(|source| (source.id().to_string(), source.display_name().to_string()))
        .collect();
    let state_for_task = state.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let app_for_progress = app.clone();
        // Сотни записей о проверке — одним пакетом: файл библиотеки пишется раз в 20 с и в конце.
        let batch = state_for_task.library.batch();
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let mut on_progress = |progress: &UpdateProgress| {
                let _ =
                    app_for_progress.emit("updates://event", progress_event(request_id, progress));
            };
            match only.as_deref() {
                Some(source) => coordinator.check_source(source, Some(&mut on_progress)),
                None => coordinator.check(force, Some(&mut on_progress)),
            }
        }));
        drop(batch);
        match result {
            Ok(mut report) => {
                // Моды без страницы ищем тем же ходом — но не после отмены.
                if !report.cancelled
                    && only.is_none()
                    && let Some(_guard) = PageBusyGuard::acquire(page_busy)
                {
                    // Сбрасываем отмену только когда поиск страниц действительно наш:
                    // иначе «Проверка» снимет отмену чужого поиска.
                    page_cancel.store(false, Ordering::SeqCst);
                    let pages = search_after_check(
                        &app,
                        &state_for_task,
                        request_id,
                        &page_cancel,
                        &report,
                    );
                    // Взятые под наблюдение сами — проверяем сразу, а не при следующем запуске.
                    if recheck_after_pages(&pages) {
                        let again = {
                            let _batch = state_for_task.library.batch();
                            coordinator.check(false, None)
                        };
                        report = merge_reports(report, again);
                    }
                }
                let snapshot = build_snapshot(&state_for_task);
                let event = done_event(request_id, snapshot, &report, &names, Some("done"), None);
                let _ = app.emit("updates://event", event);
            }
            Err(_) => {
                let _ = app.emit(
                    "updates://event",
                    UpdatesEventDto {
                        followed: 0,
                        coverage: None,
                        request_id,
                        phase: "error".to_string(),
                        progress: None,
                        findings: Vec::new(),
                        hidden: Vec::new(),
                        suggestions: Vec::new(),
                        sources: Vec::new(),
                        new_count: 0,
                        up_to_date: 0,
                        requests: 0,
                        cancelled: false,
                        stopped_by_time: false,
                        error: Some("Проверка не удалась: внутренняя ошибка.".to_string()),
                    },
                );
            }
        }
    });
    Ok(())
}

#[tauri::command]
pub async fn updates_cancel(state: tauri::State<'_, Arc<AppState>>) -> Result<(), AppError> {
    if let Some(runtime) = &state.update {
        runtime.coordinator.cancel();
        runtime.page_cancel.store(true, Ordering::SeqCst);
        runtime.check_cancel.store(true, Ordering::SeqCst);
    }
    Ok(())
}

/// Проверка одного мода по уже привязанной странице. Не трогает TTL и другие моды:
/// человек нажал «Проверить обновления» именно здесь.
#[tauri::command]
pub async fn updates_check_mod(
    state: tauri::State<'_, Arc<AppState>>,
    mod_id: String,
) -> Result<UpdatesSnapshotDto, AppError> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || check_mod_once(&state, &mod_id))
        .await
        .map_err(|error| AppError::new("task", error.to_string()))?
}

fn check_mod_once(state: &AppState, mod_id: &str) -> Result<UpdatesSnapshotDto, AppError> {
    let store = state.library.as_ref();
    let settings = state.settings.load().settings;
    let pages: Vec<ModBinding> = store
        .bindings()
        .into_iter()
        .filter(|binding| binding.mod_id == mod_id && binding.confirmed)
        .collect();
    if pages.is_empty() {
        return Err(AppError::new(
            "updates",
            "У мода нет страницы для проверки обновлений.",
        ));
    }
    let enabled: Vec<ModBinding> = pages
        .into_iter()
        .filter(|binding| {
            !settings
                .disabled_sources
                .iter()
                .any(|source| source.eq_ignore_ascii_case(&binding.source))
        })
        .collect();
    let runtime = state
        .update
        .as_ref()
        .ok_or_else(|| AppError::new("updates", "Проверка обновлений недоступна."))?;
    // Страниц несколько — сначала та, чей сайт открывается.
    let last = runtime
        .coordinator
        .last_report()
        .map(|report| report.sources)
        .unwrap_or_default();
    let down = snapshot::down_now(state, &last);
    let binding = enabled
        .iter()
        .find(|binding| !down.contains_key(&binding.source))
        .or_else(|| enabled.first())
        .cloned()
        .ok_or_else(|| AppError::new("updates", "Сайт этого мода выключен в настройках."))?;
    // Занимаем координатор до записи результата: полная проверка, начатая в это
    // время, подождёт, а не перепишет состояние параллельно.
    let Some(_hold) = runtime.coordinator.hold() else {
        return Err(AppError::new(
            "updates",
            "Проверка обновлений уже идёт. Дождитесь её окончания.",
        ));
    };
    runtime.check_cancel.store(false, Ordering::SeqCst);
    check_binding_with_cancel(state, runtime, &binding, &runtime.check_cancel)?;
    Ok(build_snapshot(state))
}

/// Открывает страницу мода и записывает, что на ней. Координатор должен быть занят.
fn check_binding_with_cancel(
    state: &AppState,
    runtime: &crate::state::UpdateRuntime,
    binding: &ModBinding,
    cancel: &AtomicBool,
) -> Result<(), AppError> {
    let store = state.library.as_ref();
    let mod_id = binding.mod_id.as_str();
    let source = runtime
        .sources
        .iter()
        .find(|source| source.id().eq_ignore_ascii_case(&binding.source))
        .ok_or_else(|| AppError::new("updates", "Сайт мода не найден."))?;
    let tracked = UpdateCheckService::tracked(store)
        .into_iter()
        .find(|tracked| tracked.mod_id == mod_id && tracked.source == binding.source)
        .ok_or_else(|| AppError::new("updates", "Мод не готов к проверке."))?;
    let listing = source
        .listing(&binding.url, cancel)
        .map_err(|error| AppError::new("updates", error.message))?
        .ok_or_else(|| {
            AppError::new(
                "updates",
                "Страница мода не открылась: возможно, её перенесли или удалили.",
            )
        })?;
    let _batch = state.library.batch();
    UpdateCheckService::apply_card(store, &tracked, &listing, Utc::now().fixed_offset());
    drop(_batch);
    // И файл за кнопкой «Скачать»: человек сам попросил проверить этот мод, страницу
    // файлообменника можно открыть.
    let previous = store
        .get_check(mod_id, &binding.source)
        .and_then(|check| check.last_file);
    let probe = source.probe_file(&listing, previous.as_ref(), true, cancel);
    if let Some(mut file) = probe.file {
        file.offer = bmm_sources::files::offer_url(&listing).map(|url| url.to_string());
        file.seen_at = Some(Utc::now().fixed_offset());
        UpdateCheckService::apply_file(store, mod_id, &binding.source, file);
    }
    Ok(())
}

/// «Поискать на других сайтах»: сайт обновления не открывается, а запасного нет.
/// Ищем мод на сайтах, которые открываются, и сразу смотрим найденные страницы.
#[tauri::command]
pub async fn updates_find_fallback(
    app: AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    mod_id: String,
) -> Result<UpdatesSnapshotDto, AppError> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || find_fallback_once(Some(&app), &state, &mod_id))
        .await
        .map_err(|error| AppError::new("task", error.to_string()))?
}

fn find_fallback_once(
    app: Option<&AppHandle>,
    state: &AppState,
    mod_id: &str,
) -> Result<UpdatesSnapshotDto, AppError> {
    let runtime = state
        .update
        .as_ref()
        .ok_or_else(|| AppError::new("updates", "Проверка обновлений недоступна."))?;
    let store = state.library.as_ref();
    let finding = UpdateCheckService::finding_for(store, mod_id)
        .ok_or_else(|| AppError::new("updates", "Обновления у этого мода уже нет."))?;
    let last = runtime
        .coordinator
        .last_report()
        .map(|report| report.sources)
        .unwrap_or_default();
    let mut down: Vec<String> = snapshot::down_now(state, &last).into_keys().collect();
    if !down.contains(&finding.source) {
        down.push(finding.source.clone());
    }
    let Some(_busy) = PageBusyGuard::acquire(runtime.page_busy.clone()) else {
        return Err(AppError::new(
            "pages",
            "Сейчас идёт поиск страниц. Попробуйте, когда он закончится.",
        ));
    };
    runtime.page_cancel.store(false, Ordering::SeqCst);
    let known: Vec<String> = store
        .bindings()
        .into_iter()
        .filter(|binding| binding.mod_id == mod_id)
        .map(|binding| binding.source)
        .collect();
    let report = run_fallback_search(app, state, 0, &runtime.page_cancel, &down, Some(mod_id));
    if report.followed > 0
        && let Some(_hold) = runtime.coordinator.hold()
    {
        let _batch = state.library.batch();
        for binding in store.bindings().into_iter().filter(|binding| {
            binding.mod_id == mod_id && binding.confirmed && !known.contains(&binding.source)
        }) {
            // Не открылась и эта — обновление на ней покажет следующая проверка.
            let _ = check_binding_with_cancel(state, runtime, &binding, &runtime.page_cancel);
        }
    }
    Ok(build_snapshot(state))
}

/// «Не проверять обновления» для одного мода. Возвращает снимок, чтобы окно
/// сразу показало новое состояние; «Отменить» — отдельной командой.
#[tauri::command]
pub async fn updates_decline_mod(
    state: tauri::State<'_, Arc<AppState>>,
    mod_id: String,
) -> Result<UpdatesSnapshotDto, AppError> {
    let state = state.inner().clone();
    if state
        .update
        .as_ref()
        .is_some_and(|runtime| runtime.coordinator.is_running())
    {
        return Err(AppError::new(
            "updates",
            "Проверка обновлений уже идёт. Дождитесь её окончания.",
        ));
    }
    let undo = BindingActions::decline(state.library.as_ref(), &mod_id)
        .ok_or_else(|| AppError::new("updates", "Мод не найден."))?;
    {
        let mut list = declined();
        list.retain(|item| item.mod_id != mod_id);
        list.push(undo);
        let excess = list.len().saturating_sub(16);
        list.drain(..excess);
    }
    snapshot_off_thread(state.clone()).await
}

/// «Отменить» после «Не проверять обновления».
#[tauri::command]
pub async fn updates_undo_decline(
    state: tauri::State<'_, Arc<AppState>>,
    mod_id: String,
) -> Result<UpdatesSnapshotDto, AppError> {
    let state = state.inner().clone();
    if state
        .update
        .as_ref()
        .is_some_and(|runtime| runtime.coordinator.is_running())
    {
        return Err(AppError::new(
            "updates",
            "Проверка обновлений уже идёт. Дождитесь её окончания.",
        ));
    }
    let undo = {
        let mut list = declined();
        let index = list
            .iter()
            .position(|item| item.mod_id == mod_id)
            .ok_or_else(|| AppError::new("updates", "Вернуть уже нечего."))?;
        list.remove(index)
    };
    if !BindingActions::undo(state.library.as_ref(), &undo) {
        return Err(AppError::new(
            "updates",
            "Не удалось вернуть проверку: мод изменился или удалён.",
        ));
    }
    snapshot_off_thread(state.clone()).await
}

/// Снять отказ «Не проверять» (например, после перезапуска, когда отменять
/// конкретную привязку уже нечего).
#[tauri::command]
pub async fn updates_resume_mod(
    state: tauri::State<'_, Arc<AppState>>,
    mod_id: String,
) -> Result<UpdatesSnapshotDto, AppError> {
    let state = state.inner().clone();
    if state
        .update
        .as_ref()
        .is_some_and(|runtime| runtime.coordinator.is_running())
    {
        return Err(AppError::new(
            "updates",
            "Проверка обновлений уже идёт. Дождитесь её окончания.",
        ));
    }
    let undone = {
        let mut list = declined();
        if let Some(index) = list.iter().position(|item| item.mod_id == mod_id) {
            let undo = list.remove(index);
            BindingActions::undo(state.library.as_ref(), &undo)
        } else {
            false
        }
    };
    if undone {
        return snapshot_off_thread(state.clone()).await;
    }
    BindingActions::resume_checking(state.library.as_ref(), &mod_id);
    snapshot_off_thread(state.clone()).await
}

static DECLINED: std::sync::Mutex<Vec<bmm_checks::DeclineUndo>> = std::sync::Mutex::new(Vec::new());

fn declined() -> std::sync::MutexGuard<'static, Vec<bmm_checks::DeclineUndo>> {
    DECLINED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[tauri::command]
pub async fn updates_dismiss(
    state: tauri::State<'_, Arc<AppState>>,
    mod_id: String,
) -> Result<UpdatesSnapshotDto, AppError> {
    let store = state.library.as_ref();
    let finding = UpdateCheckService::finding_for(store, &mod_id)
        .ok_or_else(|| AppError::new("updates", "Обновление не найдено."))?;
    UpdateCheckService::dismiss(store, &finding);
    snapshot_off_thread(state.inner().clone()).await
}

#[tauri::command]
pub async fn updates_restore(
    state: tauri::State<'_, Arc<AppState>>,
    mod_id: String,
) -> Result<UpdatesSnapshotDto, AppError> {
    UpdateCheckService::restore(state.library.as_ref(), &mod_id);
    snapshot_off_thread(state.inner().clone()).await
}

mod pages;
pub use pages::*;

/// Окно проверки — своё у каждого сайта: пока одно долго грузится, можно пройти
/// проверку другого сайта во втором окне.
fn check_label(site: CheckSite) -> String {
    format!("site-check-{}", site.id)
}
const CHECK_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const CHECK_POLL: Duration = Duration::from_millis(400);
/// Сколько подряд не читать DOM, прежде чем считать, что окно закрыли.
/// Перезагрузка и Cloudflare на секунды делают документ недоступным — это не закрытие.
const CHECK_CLOSED_MISSES: u32 = 25;
/// Сайты, чью проверку проходят прямо сейчас: по одному окну на сайт.
static CHECK_BUSY: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());

fn check_busy() -> std::sync::MutexGuard<'static, Vec<&'static str>> {
    CHECK_BUSY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Занять проверку сайта. `None` — у этого сайта окно проверки уже открыто.
fn claim_check(site: CheckSite) -> Option<BusyGuard> {
    let mut busy = check_busy();
    if busy.contains(&site.id) {
        return None;
    }
    busy.push(site.id);
    Some(BusyGuard(site.id))
}

/// Сайт за Cloudflare, чью проверку «вы человек?» проходит человек.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CheckSite {
    pub id: &'static str,
    pub name: &'static str,
    pub home: &'static str,
    /// Домен без «www.»: страница этого сайта значит, что он пустил.
    pub host: &'static str,
}

pub(crate) const CHECK_SITES: &[CheckSite] = &[
    CheckSite {
        id: "modland",
        name: "Modland",
        home: "https://www.modland.net/",
        host: "modland.net",
    },
    CheckSite {
        id: "modhub",
        name: "ModHub",
        home: "https://www.modhub.us/",
        host: "modhub.us",
    },
    CheckSite {
        id: bmm_sources::files::FILE_HOST_SOURCE,
        name: "ModsFire",
        home: "https://modsfire.com/",
        host: "modsfire.com",
    },
];

pub(crate) fn check_site(id: &str) -> Result<CheckSite, AppError> {
    CHECK_SITES
        .iter()
        .copied()
        .find(|site| site.id.eq_ignore_ascii_case(id))
        .ok_or_else(|| AppError::new("check", "Этот сайт не просит проверку."))
}

/// Окно проверки сайта: в нём человек проходит Cloudflare, а программа сама замечает,
/// что сайт пустил, и продолжает работу. У каждого сайта своё окно.
pub(crate) async fn open_site_check(
    app: AppHandle,
    state: Arc<AppState>,
    site: CheckSite,
    url: url::Url,
) -> Result<bool, AppError> {
    let Some(_busy) = claim_check(site) else {
        // Окно этого сайта уже открыто — показываем его, а не второе такое же.
        if let Some(window) = app.get_webview_window(&check_label(site)) {
            let _ = window.set_focus();
        }
        return Err(AppError::new(
            "check",
            format!("Проверка {} уже открыта.", site.name),
        ));
    };

    let window = check_window(&app, site, url.clone())?;
    let token = format!(
        "bmm-check-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or_default()
    );
    let reload = same_page(window.url().ok().as_ref(), &url);
    let _ = window.eval(format!(
        "document.documentElement && document.documentElement.setAttribute('data-bmm-check','{token}')"
    ));
    // Окно создаётся сразу на нужном адресе. Navigate на тот же адрес не перезагружает
    // документ, и метка старого документа осталась бы навсегда — проверка не увидит успех.
    if reload {
        let _ = window.eval("location.reload()");
    } else {
        window
            .navigate(url.clone())
            .map_err(|error| AppError::new("window", error.to_string()))?;
    }
    let _ = window.set_title(&format!("Проверка {}", site.name));
    let _ = window.set_focus();

    let worker_app = app.clone();
    let worker_window = window.clone();
    let passed = tauri::async_runtime::spawn_blocking(move || {
        wait_for_check(&worker_app, &worker_window, &token, site)
    })
    .await
    .map_err(|error| AppError::new("check", error.to_string()))?;

    // Окно могли закрыть сразу после проверки. Тогда true от DOM уже не придёт,
    // поэтому доступ подтверждаем тем же скрытым браузером, которым работает поиск.
    let closed = app.get_webview_window(&check_label(site)).is_none();
    let confirmed = if passed || closed {
        access_confirmed(&state, site, url.clone()).await
    } else {
        false
    };
    if confirmed {
        reset_check(&state, site);
        if !closed {
            let _ = window.close();
        }
    }
    Ok(confirmed)
}

/// Проверка настоящим запросом программы: видимая страница могла пустить,
/// а скрытый браузер всё ещё видеть заглушку. Тогда поиск запускать рано.
async fn access_confirmed(state: &Arc<AppState>, site: CheckSite, url: url::Url) -> bool {
    if !trusted_check_url(site, &url) {
        return false;
    }
    let Some(search) = state.search.clone() else {
        return false;
    };
    tauri::async_runtime::spawn_blocking(move || {
        // Recheck всегда идёт в транспорт, но сохраняет очередь/паузу хоста и не
        // обходит Retry-After сайта. ModsFire использует общий profile/cookies.
        let result = search
            .fetcher
            .recheck_source_if(site.id, &url, &|final_url| {
                trusted_check_url(site, final_url)
            });
        let Some(response) = result.response.as_ref() else {
            return false;
        };
        if !trusted_check_url(site, &url) || !trusted_check_url(site, &response.final_url) {
            search.fetcher.restore_human_check(site.id, &url);
            return false;
        }
        result.status == SourceStatus::Ok
    })
    .await
    .unwrap_or(false)
}

struct BusyGuard(&'static str);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        check_busy().retain(|site| *site != self.0);
    }
}

fn check_window(
    app: &AppHandle,
    site: CheckSite,
    url: url::Url,
) -> Result<WebviewWindow, AppError> {
    let label = check_label(site);
    if let Some(window) = app.get_webview_window(&label) {
        return Ok(window);
    }
    let builder = crate::with_browser_args!(WebviewWindowBuilder::new(
        app,
        &label,
        WebviewUrl::External(url)
    ))
    .on_navigation(|url| url.scheme() == "about" || bmm_sources::net::redirect_allowed(url))
    .title(format!("Проверка {}", site.name))
    .inner_size(980.0, 720.0)
    .min_inner_size(520.0, 420.0)
    .center();
    // Окно проверки — поверх программы и сворачивается вместе с ней: раньше второе
    // окно пряталось за первым, и его находили только по значку на панели задач.
    let builder = match app.get_webview_window("main") {
        Some(main) => builder
            .parent(&main)
            .map_err(|error| AppError::new("window", error.to_string()))?,
        None => builder,
    };
    let window = builder
        .build()
        .map_err(|error| AppError::new("window", error.to_string()))?;
    tile_check_windows(app);
    Ok(window)
}

/// «Проходим проверку… — показать окно»: окно проверки сайта на передний план.
/// `false` — окна уже нет (закрыли).
#[tauri::command]
pub fn site_check_focus(app: AppHandle, source: String) -> Result<bool, AppError> {
    let site = check_site(&source)?;
    let Some(window) = app.get_webview_window(&check_label(site)) else {
        return Ok(false);
    };
    let _ = window.unminimize();
    let _ = window.show();
    let _ = window.set_focus();
    Ok(true)
}

/// Открытые окна проверки — рядом, а не друг на друге: два окна делят экран пополам.
fn tile_check_windows(app: &AppHandle) {
    let open: Vec<WebviewWindow> = CHECK_SITES
        .iter()
        .filter_map(|site| app.get_webview_window(&check_label(*site)))
        .collect();
    if open.len() < 2 {
        return;
    }
    let Some(area) = open[0]
        .current_monitor()
        .ok()
        .flatten()
        .map(|monitor| *monitor.work_area())
    else {
        return;
    };
    let rects = check_window_rects(
        (
            area.position.x,
            area.position.y,
            area.size.width,
            area.size.height,
        ),
        open.len(),
    );
    for (window, (x, y, width, height)) in open.iter().zip(rects) {
        let _ = window.set_size(tauri::PhysicalSize::new(width, height));
        let _ = window.set_position(tauri::PhysicalPosition::new(x, y));
    }
}

/// Места окон проверки в рабочей области экрана `(x, y, ширина, высота)`: в ряд,
/// поровну, с отступами. Одно окно — как было (по центру), здесь не нужно.
pub(crate) fn check_window_rects(
    area: (i32, i32, u32, u32),
    count: usize,
) -> Vec<(i32, i32, u32, u32)> {
    const GAP: u32 = 16;
    let (x, y, width, height) = area;
    let count = u32::try_from(count.clamp(1, 4)).unwrap_or(1);
    let usable = width.saturating_sub(GAP * (count + 1));
    let each = (usable / count).max(1);
    let tall = height.saturating_sub(GAP * 2).max(1);
    (0..count)
        .map(|index| {
            let left = x + i32::try_from(GAP + index * (each + GAP)).unwrap_or(0);
            (left, y + i32::try_from(GAP).unwrap_or(0), each, tall)
        })
        .collect()
}

/// Пока окно открыто, смотрим на страницу: обычная страница сайта без маркера
/// старого документа и без cloudflare-заглушки означает, что сайт пустил.
fn wait_for_check(app: &AppHandle, window: &WebviewWindow, token: &str, site: CheckSite) -> bool {
    let deadline = Instant::now() + CHECK_TIMEOUT;
    let mut misses = 0;
    loop {
        if app.get_webview_window(&check_label(site)).is_none() || window.is_visible().is_err() {
            return false;
        }
        if Instant::now() >= deadline {
            return false;
        }
        match crate::browser_pages::document_html(window) {
            Ok(html) => {
                misses = 0;
                if let Ok(url) = window.url()
                    && page_passed(&html, token, &url, site)
                {
                    return true;
                }
            }
            Err(_) => {
                // Окно закрыли, а Tauri ещё держит его объект: не ждём полного таймаута.
                misses += 1;
                if misses >= CHECK_CLOSED_MISSES {
                    return false;
                }
            }
        }
        std::thread::sleep(CHECK_POLL);
    }
}

/// Проверку проходим там, где сайт её показал: Cloudflare может закрывать только
/// поиск, а главная открывается сразу. Тогда окно на главной закрывалось «пройдено»,
/// а следующий поиск снова упирался в проверку — и так по кругу.
pub(crate) fn check_url(site: CheckSite, home: url::Url, challenged: Option<url::Url>) -> url::Url {
    challenged
        .filter(|url| trusted_check_url(site, url))
        .unwrap_or(home)
}

fn trusted_check_url(site: CheckSite, url: &url::Url) -> bool {
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host_str().is_none()
    {
        return false;
    }
    url.host_str().is_some_and(|host| {
        let host = host.to_ascii_lowercase();
        host == site.host || host.ends_with(&format!(".{}", site.host))
    })
}

fn same_page(current: Option<&url::Url>, target: &url::Url) -> bool {
    current.is_some_and(|current| current == target)
}

fn page_passed(html: &str, token: &str, url: &url::Url, site: CheckSite) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    let own = host == site.host || host.ends_with(&format!(".{}", site.host));
    own && html.len() > 200
        && !html.contains(token)
        && !html.contains("id=\"main-frame-error\"")
        && !bmm_sources::net::is_challenge_page(html)
}

fn reset_check(state: &AppState, site: CheckSite) {
    if let Some(runtime) = &state.update {
        runtime.coordinator.resolve_human_check(site.id);
    }
    // Для ModsFire fetcher уже подтверждён в access_confirmed на challenged/home URL.
    // Повторный reset на главной стёр бы свежий ответ скрытого браузера. У остальных
    // сайтов сохраняем прежний путь: coordinator или, без него, reset на главной.
    if site.id == bmm_sources::files::FILE_HOST_SOURCE || state.update.is_some() {
        return;
    }
    if let Some(search) = &state.search
        && let Ok(home) = site.home.parse()
    {
        search.fetcher.reset_source(site.id, &home);
    }
}

fn check_target(state: &AppState, site: CheckSite) -> Result<url::Url, AppError> {
    let home: url::Url = site
        .home
        .parse()
        .map_err(|_| AppError::new("url", "Некорректный адрес сайта."))?;
    let challenged = state
        .search
        .as_ref()
        .and_then(|search| search.fetcher.challenged_url(site.id));
    Ok(check_url(site, home, challenged))
}

/// Повторная проверка после того, как человек прошёл CAPTCHA в уже открытом окне.
/// Новое окно не создаём и другие сайты не перезапускаем.
async fn confirm_check(state: &Arc<AppState>, site: CheckSite) -> bool {
    let Ok(url) = check_target(state, site) else {
        return false;
    };
    if !access_confirmed(state, site, url).await {
        return false;
    }
    reset_check(state, site);
    true
}

#[tauri::command]
pub async fn updates_confirm_check(
    state: tauri::State<'_, Arc<AppState>>,
    source: String,
) -> Result<bool, AppError> {
    let site = check_site(&source)?;
    Ok(confirm_check(state.inner(), site).await)
}

/// «Пройти проверку» для сайта за Cloudflare (Modland, ModHub, ModsFire).
#[tauri::command]
pub async fn updates_open_check(
    app: AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    source: String,
) -> Result<bool, AppError> {
    let site = check_site(&source)?;
    let state = state.inner().clone();
    let url = check_target(&state, site)?;
    open_site_check(app, state, site, url).await
}

mod snapshot;
pub(crate) use snapshot::*;

mod auto;
pub(crate) use auto::done_event;
pub use auto::spawn_auto_check;

#[cfg(test)]
mod tests {
    use super::auto::{contained, source_dto};
    use super::pages::{forget_lost, refollow, unfollow};
    use super::*;
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::sync::{Mutex, mpsc};

    use chrono::TimeZone;
    use url::Url;

    use bmm_checks::coordinator::UpdateCoordinator;
    use bmm_domain::clock::system_clock;
    use bmm_domain::library::{CheckState, InstalledMod, JsonLibraryStore, LibraryStore};
    use bmm_domain::matches::MatchDecisionStore;
    use bmm_domain::models::Listing;
    use bmm_domain::paths::AppPaths;
    use bmm_domain::settings::AppSettings;
    use bmm_domain::settings_store::SettingsStore;
    use bmm_packs::cache::PreviewCache;
    use bmm_sources::images::RemoteImageCache;
    use bmm_sources::net::{FetchError, PageFetcher, PoliteFetcher, PoliteOptions, RawResponse};
    use bmm_sources::search::{SearchOptions, SearchService};
    use bmm_sources::sources::{ModSource, SourceError};

    use crate::state::{SearchRuntime, UpdateRuntime};

    fn state() -> (tempfile::TempDir, AppState) {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let paths = AppPaths::at(&data);
        paths.ensure_dirs().unwrap();
        let settings = SettingsStore::with_system_clock(paths.settings());
        settings.save(&AppSettings::default()).unwrap();
        let library = Arc::new(JsonLibraryStore::new(
            data.join("library.json"),
            system_clock(),
        ));
        let state = AppState {
            paths,
            settings,
            library,
            previews: PreviewCache::new(data.join("previews")),
            load_lock: Mutex::new(()),
            live_lock: Mutex::new(()),
            previews_by_id: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            bridge_sent: Mutex::new(None),
            held_backups: Arc::new(Mutex::new(std::collections::HashSet::new())),
            preview_gate: Arc::new(tokio::sync::Semaphore::new(4)),
            deleted: Mutex::new(HashMap::new()),
            content_cache: Mutex::new(HashMap::new()),
            search: None,
            update: None,
            app_update: None,
            search_cancel: Mutex::new(None),
            last_search: Mutex::new(None),
            browse: Mutex::new(None),
        };
        (temp, state)
    }

    struct CheckFetcher {
        responses: Mutex<VecDeque<(Url, RawResponse)>>,
        calls: Mutex<Vec<Url>>,
        conditional_calls: Mutex<Vec<Url>>,
    }

    impl CheckFetcher {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(VecDeque::new()),
                calls: Mutex::new(Vec::new()),
                conditional_calls: Mutex::new(Vec::new()),
            })
        }

        fn push_response(&self, url: Url, response: RawResponse) {
            self.responses.lock().unwrap().push_back((url, response));
        }

        fn push(&self, url: Url, status: u16, text: String) {
            self.push_response(
                url.clone(),
                RawResponse {
                    status,
                    text,
                    final_url: url,
                    retry_after: None,
                    etag: None,
                    last_modified: None,
                },
            );
        }

        fn take_calls(&self) -> Vec<Url> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }

        fn take_conditional_calls(&self) -> Vec<Url> {
            std::mem::take(&mut *self.conditional_calls.lock().unwrap())
        }
    }

    impl PageFetcher for CheckFetcher {
        fn get(&self, url: &Url) -> Result<RawResponse, FetchError> {
            self.calls.lock().unwrap().push(url.clone());
            let (expected, response) = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("скрытый fetcher должен сделать ожидаемый запрос");
            assert_eq!(&expected, url, "confirm-check обратился не к тому адресу");
            Ok(response)
        }

        fn get_conditional(
            &self,
            url: &Url,
            _etag: Option<&str>,
            _last_modified: Option<&str>,
        ) -> Result<RawResponse, FetchError> {
            self.conditional_calls.lock().unwrap().push(url.clone());
            self.get(url)
        }
    }

    struct CheckEnv {
        _temp: tempfile::TempDir,
        state: Arc<AppState>,
        fetcher: Arc<PoliteFetcher>,
        fake: Arc<CheckFetcher>,
        resets: Arc<Mutex<Vec<String>>>,
    }

    fn check_env() -> CheckEnv {
        check_env_with(Duration::ZERO, Duration::ZERO)
    }

    fn check_env_with(cache_ttl: Duration, pause: Duration) -> CheckEnv {
        let (temp, mut state) = state();
        let fake = CheckFetcher::new();
        let fetcher = Arc::new(PoliteFetcher::new(
            fake.clone(),
            PoliteOptions {
                pause,
                jitter: Duration::ZERO,
                retries: 0,
                backoff: Duration::ZERO,
                max_backoff: Duration::ZERO,
                cache_ttl,
                cache_capacity: 8,
                failure_limit: 3,
                cooldown: Duration::from_secs(60),
            },
        ));
        let service = Arc::new(SearchService::new(
            Vec::new(),
            Arc::new(|_| SourceStatus::Ok),
            SearchOptions::default(),
            None,
        ));
        state.search = Some(Arc::new(SearchRuntime {
            fetcher: fetcher.clone(),
            service,
            matches: Arc::new(MatchDecisionStore::new(None, system_clock())),
            preferences: Arc::new(bmm_domain::preferences::PreferenceStore::new(None)),
            previews: Arc::new(RemoteImageCache::new(
                state.paths.root().join("search-previews"),
            )),
            sources: Arc::new(Vec::new()),
        }));
        let sources: Arc<Vec<Arc<dyn ModSource>>> = Arc::new(Vec::new());
        let factory_sources = Arc::clone(&sources);
        let store: Arc<dyn LibraryStore + Send + Sync> = state.library.clone();
        let resets = Arc::new(Mutex::new(Vec::new()));
        let reset_sink = Arc::clone(&resets);
        let coordinator = Arc::new(
            UpdateCoordinator::new(
                store,
                Arc::new(move || factory_sources.to_vec()),
                system_clock(),
            )
            .with_reset_source(Arc::new(move |source| {
                reset_sink.lock().unwrap().push(source.to_string());
            })),
        );
        state.update = Some(Arc::new(UpdateRuntime {
            coordinator,
            enabled: Arc::new(Mutex::new(HashSet::new())),
            sources,
            page_cancel: Arc::new(AtomicBool::new(false)),
            page_busy: Arc::new(AtomicBool::new(false)),
            check_cancel: Arc::new(AtomicBool::new(false)),
        }));
        CheckEnv {
            _temp: temp,
            state: Arc::new(state),
            fetcher,
            fake,
            resets,
        }
    }

    fn seed_challenge(env: &CheckEnv, source: &str, url: &Url) {
        env.fake.push(
            url.clone(),
            403,
            format!(
                "<html><head><title>Just a moment...</title></head><body>{}</body></html>",
                "challenge ".repeat(100)
            ),
        );
        assert_eq!(
            env.fetcher.get(source, url).status,
            SourceStatus::NeedsHumanCheck
        );
        env.state
            .library
            .set_source_status(source, bmm_domain::library::SourceStatus::NeedsHumanCheck);
        env.fake.take_calls();
    }

    #[test]
    fn confirm_check_uses_hidden_fetch_and_resets_only_modsfire() {
        let env = check_env();
        let site = check_site("modsfire").unwrap();
        let challenged = Url::parse("https://modsfire.com/file/abc?from=download").unwrap();
        let modland = Url::parse("https://www.modland.net/search/bmw").unwrap();
        seed_challenge(&env, "modsfire", &challenged);
        seed_challenge(&env, "modland", &modland);
        // Короткий ответ прошёл бы не по DOM-длине, но подтверждается именно fetcher.
        env.fake.push(challenged.clone(), 200, "ok".to_string());

        let confirmed = tauri::async_runtime::block_on(confirm_check(&env.state, site));

        assert!(confirmed);
        assert_eq!(env.fake.take_calls(), vec![challenged.clone()]);
        assert_eq!(env.fetcher.status_of("modsfire"), SourceStatus::Ok);
        assert_eq!(
            env.fetcher.status_of("modland"),
            SourceStatus::NeedsHumanCheck
        );
        assert_eq!(env.fetcher.challenged_url("modsfire"), None);
        assert_eq!(env.fetcher.challenged_url("modland"), Some(modland));
        assert_eq!(
            env.state.library.source_status("modsfire"),
            bmm_domain::library::SourceStatus::Ok
        );
        assert_eq!(
            env.state.library.source_status("modland"),
            bmm_domain::library::SourceStatus::NeedsHumanCheck
        );
        assert_eq!(&*env.resets.lock().unwrap(), &["modsfire".to_string()]);
    }

    #[test]
    fn confirm_check_keeps_modsfire_challenge_when_hidden_fetch_is_blocked() {
        let env = check_env();
        let site = check_site("modsfire").unwrap();
        let challenged = Url::parse("https://modsfire.com/file/still-blocked").unwrap();
        seed_challenge(&env, "modsfire", &challenged);
        env.fake.push(
            challenged.clone(),
            403,
            format!(
                "<html><head><title>Just a moment...</title></head><body>{}</body></html>",
                "still challenge ".repeat(100)
            ),
        );

        let confirmed = tauri::async_runtime::block_on(confirm_check(&env.state, site));

        assert!(!confirmed);
        assert_eq!(env.fake.take_calls(), vec![challenged.clone()]);
        assert_eq!(
            env.fetcher.status_of("modsfire"),
            SourceStatus::NeedsHumanCheck
        );
        assert_eq!(env.fetcher.challenged_url("modsfire"), Some(challenged));
        assert_eq!(
            env.state.library.source_status("modsfire"),
            bmm_domain::library::SourceStatus::NeedsHumanCheck
        );
        assert!(env.resets.lock().unwrap().is_empty());
    }

    #[test]
    fn confirm_check_rechecks_warmed_cache_with_one_fresh_transport_call() {
        let env = check_env_with(Duration::from_secs(60), Duration::ZERO);
        let site = check_site("modsfire").unwrap();
        let home: Url = site.home.parse().unwrap();
        let other = Url::parse("https://modsfire.com/other").unwrap();
        env.fake
            .push(other.clone(), 200, "other cached page".to_string());
        assert_eq!(env.fetcher.get("other", &other).status, SourceStatus::Ok);
        env.fake.push_response(
            home.clone(),
            RawResponse {
                status: 200,
                text: "old cached page".to_string(),
                final_url: home.clone(),
                retry_after: None,
                etag: Some("\"old\"".to_string()),
                last_modified: None,
            },
        );
        assert_eq!(env.fetcher.get("modsfire", &home).status, SourceStatus::Ok);
        env.fake.take_calls();
        env.fake.push(home.clone(), 200, "fresh page".to_string());

        let confirmed = tauri::async_runtime::block_on(confirm_check(&env.state, site));

        assert!(confirmed);
        assert_eq!(env.fake.take_calls(), vec![home.clone()]);
        assert!(env.fake.take_conditional_calls().is_empty());
        let fresh = env.fetcher.get("modsfire", &home);
        assert_eq!(fresh.response.unwrap().text, "fresh page");
        assert!(env.fake.take_calls().is_empty(), "свежий ответ запомнен");

        let other = env.fetcher.get("other", &other);
        assert_eq!(other.response.unwrap().text, "other cached page");
        assert!(
            env.fake.take_calls().is_empty(),
            "confirm не должен очищать глобальный кэш"
        );
    }

    #[test]
    fn confirm_check_keeps_challenge_when_fresh_recheck_has_a_site_error() {
        let env = check_env();
        let site = check_site("modsfire").unwrap();
        let challenged = Url::parse("https://modsfire.com/file/abc?from=download").unwrap();
        seed_challenge(&env, "modsfire", &challenged);
        env.fake
            .push(challenged.clone(), 500, "server error".to_string());

        let confirmed = tauri::async_runtime::block_on(confirm_check(&env.state, site));

        assert!(!confirmed);
        assert_eq!(env.fake.take_calls(), vec![challenged.clone()]);
        assert_eq!(
            env.fetcher.status_of("modsfire"),
            SourceStatus::NeedsHumanCheck
        );
        assert_eq!(env.fetcher.challenged_url("modsfire"), Some(challenged));
    }

    #[test]
    fn confirm_check_respects_site_retry_after_instead_of_resetting_the_host() {
        let env = check_env();
        let site = check_site("modsfire").unwrap();
        let home: Url = site.home.parse().unwrap();
        env.fake.push_response(
            home.clone(),
            RawResponse {
                status: 503,
                text: "busy".to_string(),
                final_url: home.clone(),
                retry_after: Some(Duration::from_secs(60)),
                etag: None,
                last_modified: None,
            },
        );
        assert_eq!(
            env.fetcher.get("modsfire", &home).status,
            SourceStatus::Unavailable
        );
        env.fake.take_calls();
        env.fake.push(home.clone(), 200, "too early".to_string());

        let confirmed = tauri::async_runtime::block_on(confirm_check(&env.state, site));

        assert!(!confirmed, "Retry-After сайта обходить нельзя");
        assert!(env.fake.take_calls().is_empty(), "транспорт не вызываем");
        assert_eq!(env.fetcher.status_of("modsfire"), SourceStatus::Unavailable);
        assert!(
            env.fetcher
                .message_of("modsfire")
                .unwrap()
                .contains("подождать")
        );
    }

    #[test]
    fn confirm_check_keeps_the_host_pause_between_requests() {
        let env = check_env_with(Duration::ZERO, Duration::from_millis(400));
        let site = check_site("modsfire").unwrap();
        let home: Url = site.home.parse().unwrap();
        seed_challenge(&env, "modsfire", &home);
        env.fake.push(home.clone(), 200, "fresh page".to_string());

        let started = Instant::now();
        let confirmed = tauri::async_runtime::block_on(confirm_check(&env.state, site));
        let elapsed = started.elapsed();

        assert!(confirmed);
        assert!(
            elapsed >= Duration::from_millis(300),
            "recheck должен ждать общую паузу хоста: {elapsed:?}"
        );
        assert_eq!(env.fake.take_calls(), vec![home]);
    }

    #[test]
    fn confirm_check_bypasses_our_failure_cooldown() {
        let env = check_env();
        let site = check_site("modsfire").unwrap();
        let home: Url = site.home.parse().unwrap();
        for _ in 0..3 {
            env.fake.push(home.clone(), 500, "server error".to_string());
            assert_eq!(
                env.fetcher.get("modsfire", &home).status,
                SourceStatus::Unavailable
            );
        }
        env.fake.take_calls();
        env.fake.push(home.clone(), 200, "fresh page".to_string());

        assert!(tauri::async_runtime::block_on(confirm_check(
            &env.state, site
        )));
        assert_eq!(env.fake.take_calls(), vec![home]);
    }

    #[test]
    fn access_confirmed_does_not_turn_a_site_error_into_a_human_check() {
        let env = check_env();
        let site = check_site("modsfire").unwrap();
        let home: Url = site.home.parse().unwrap();
        env.fake.push(home.clone(), 500, "server error".to_string());

        assert!(!tauri::async_runtime::block_on(access_confirmed(
            &env.state, site, home,
        )));
        assert_eq!(env.fetcher.status_of("modsfire"), SourceStatus::Ok);
        assert_eq!(env.fetcher.challenged_url("modsfire"), None);
    }

    struct BlockingSource {
        started: mpsc::Sender<()>,
    }

    impl ModSource for BlockingSource {
        fn id(&self) -> &'static str {
            "slow"
        }
        fn display_name(&self) -> &'static str {
            "Slow"
        }
        fn supports_search(&self) -> bool {
            true
        }
        fn home(&self) -> Url {
            Url::parse("https://slow.example.org/").unwrap()
        }
        fn owns(&self, _url: &Url) -> bool {
            true
        }
        fn is_mod_page(&self, _url: &Url) -> bool {
            true
        }
        fn feed_covers(&self, _url: &Url) -> bool {
            true
        }
        fn search(&self, _query: &str, _cancel: &AtomicBool) -> Result<Vec<Listing>, SourceError> {
            Ok(Vec::new())
        }
        fn feed_page(&self, _page: u32, _cancel: &AtomicBool) -> Result<Vec<Listing>, SourceError> {
            Ok(Vec::new())
        }
        fn listing(&self, _url: &Url, cancel: &AtomicBool) -> Result<Option<Listing>, SourceError> {
            let _ = self.started.send(());
            let deadline = Instant::now() + Duration::from_secs(2);
            while !cancel.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(SourceError::cancelled())
        }
    }

    #[test]
    fn single_check_uses_the_shared_cancel_flag() {
        let (_temp, state) = state();
        state.library.upsert_mod(InstalledMod {
            id: "m".to_string(),
            name: "Mod".to_string(),
            file_name: "m.zip".to_string(),
            version: None,
            size_bytes: Some(1),
            installed_at_utc: chrono::Utc::now().fixed_offset(),
            enabled: true,
        });
        let binding = ModBinding {
            mod_id: "m".to_string(),
            source: "slow".to_string(),
            source_id: "m".to_string(),
            url: Url::parse("https://slow.example.org/m").unwrap(),
            confirmed: true,
        };
        state.library.upsert_binding(binding.clone()).unwrap();
        let (sender, receiver) = mpsc::channel();
        let sources: Arc<Vec<Arc<dyn ModSource>>> =
            Arc::new(vec![Arc::new(BlockingSource { started: sender })]);
        let store: Arc<dyn LibraryStore + Send + Sync> = state.library.clone();
        let factory_sources = Arc::clone(&sources);
        let runtime = Arc::new(UpdateRuntime {
            coordinator: Arc::new(UpdateCoordinator::new(
                store,
                Arc::new(move || factory_sources.to_vec()),
                system_clock(),
            )),
            enabled: Arc::new(Mutex::new(HashSet::from(["slow".to_string()]))),
            sources,
            page_cancel: Arc::new(AtomicBool::new(false)),
            page_busy: Arc::new(AtomicBool::new(false)),
            check_cancel: Arc::new(AtomicBool::new(false)),
        });
        let state = Arc::new(state);
        let worker_state = Arc::clone(&state);
        let worker_runtime = Arc::clone(&runtime);
        let cancel = runtime.check_cancel.clone();
        let worker = std::thread::spawn(move || {
            check_binding_with_cancel(&worker_state, &worker_runtime, &binding, &cancel)
        });
        receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        let started = Instant::now();
        runtime.check_cancel.store(true, Ordering::SeqCst);
        let result = worker.join().unwrap();
        assert!(result.is_err());
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "{:?}",
            started.elapsed()
        );
    }

    fn instant() -> chrono::DateTime<chrono::FixedOffset> {
        chrono::Utc
            .timestamp_opt(1_760_000_000, 0)
            .single()
            .unwrap()
            .fixed_offset()
    }

    #[test]
    fn fallback_search_resets_and_uses_the_registered_cancel_flag() {
        let (_temp, mut state) = state();
        state.library.upsert_mod(InstalledMod {
            id: "m".to_string(),
            name: "Mod".to_string(),
            file_name: "m.zip".to_string(),
            version: Some("1.0".to_string()),
            size_bytes: Some(1),
            installed_at_utc: instant(),
            enabled: true,
        });
        state
            .library
            .upsert_binding(ModBinding {
                mod_id: "m".to_string(),
                source: "slow".to_string(),
                source_id: "m".to_string(),
                url: Url::parse("https://slow.example.org/m").unwrap(),
                confirmed: true,
            })
            .unwrap();
        state.library.save_check(CheckState {
            last_file: None,
            mod_id: "m".to_string(),
            source: "slow".to_string(),
            last_checked_utc: instant(),
            last_changed_utc: Some(instant()),
            last_version: Some("2.0".to_string()),
            last_size: Some(2),
            miss_count: 0,
            last_game_version: None,
            last_title: None,
        });
        let sources: Arc<Vec<Arc<dyn ModSource>>> = Arc::new(Vec::new());
        let factory_sources = Arc::clone(&sources);
        let runtime = Arc::new(UpdateRuntime {
            coordinator: Arc::new(UpdateCoordinator::new(
                state.library.clone(),
                Arc::new(move || factory_sources.to_vec()),
                system_clock(),
            )),
            enabled: Arc::new(Mutex::new(HashSet::new())),
            sources,
            page_cancel: Arc::new(AtomicBool::new(true)),
            page_busy: Arc::new(AtomicBool::new(false)),
            check_cancel: Arc::new(AtomicBool::new(false)),
        });
        state.update = Some(Arc::clone(&runtime));

        find_fallback_once(None, &state, "m").unwrap();

        assert!(
            !runtime.page_cancel.load(Ordering::SeqCst),
            "новый поиск не должен наследовать старую отмену"
        );
    }

    #[test]
    fn stopped_page_search_does_not_start_a_new_check() {
        let mut report = bmm_checks::PageSearchReport {
            followed: 2,
            ..Default::default()
        };
        assert!(recheck_after_pages(&report));
        report.cancelled = true;
        assert!(
            !recheck_after_pages(&report),
            "«Остановить» — значит остановить"
        );
        assert!(!recheck_after_pages(
            &bmm_checks::PageSearchReport::default()
        ));
    }

    #[test]
    fn coverage_counts_followed_declined_and_pageless_mods() {
        // «Новых версий нет» без этого звучало как «всё проверено», хотя моды без
        // страницы программа не проверяет вовсе.
        let (_temp, state) = state();
        let store = state.library.as_ref();
        for id in ["followed", "suggested", "declined", "plain"] {
            store.upsert_mod(InstalledMod {
                id: id.to_string(),
                name: id.to_string(),
                file_name: format!("{id}.zip"),
                version: None,
                size_bytes: Some(1),
                installed_at_utc: chrono::Utc::now().fixed_offset(),
                enabled: true,
            });
        }
        for (id, confirmed) in [("followed", true), ("suggested", false)] {
            store
                .upsert_binding(bmm_domain::library::ModBinding {
                    mod_id: id.to_string(),
                    source: "stmods".to_string(),
                    source_id: id.to_string(),
                    url: url::Url::parse(&format!("https://stmods.org/beamng_drive/mods/{id}/"))
                        .unwrap(),
                    confirmed,
                })
                .unwrap();
        }
        store.set_checking_declined("declined", true);
        let coverage = super::snapshot::coverage(&state);
        assert_eq!(coverage.mods, 4);
        assert_eq!(coverage.tracked, 1);
        assert_eq!(coverage.declined, 1);
        assert_eq!(
            coverage.without_page, 2,
            "предложение без подтверждения — ещё не страница"
        );
        assert_eq!(build_snapshot(&state).coverage.tracked, 1);
    }

    #[test]
    fn coverage_counts_copies_as_one_mod_and_honours_decline_on_any_copy() {
        use bmm_packs::duplicates::Duplicate;
        let copies: HashMap<String, Duplicate> =
            [("fx_copy", "fx"), ("car_copy", "car"), ("map_copy", "map")]
                .into_iter()
                .map(|(copy, of)| {
                    (
                        copy.to_string(),
                        Duplicate {
                            of: of.to_string(),
                            exact: true,
                        },
                    )
                })
                .collect();
        let followed: std::collections::HashSet<String> =
            ["car_copy".to_string()].into_iter().collect();
        let coverage = super::snapshot::tally(
            &["fx", "fx_copy", "car", "car_copy", "map", "map_copy"],
            &copies,
            &followed,
            // Отказались у копии, а не у основного файла.
            &|id| id == "map_copy",
        );
        assert_eq!(coverage.mods, 3);
        assert_eq!(
            coverage.tracked, 1,
            "следим за копией — группа отслеживается"
        );
        assert_eq!(
            coverage.declined, 1,
            "отказ у копии — вся группа без проверки"
        );
        assert_eq!(coverage.without_page, 1);
    }

    #[test]
    fn bind_error_codes_match_window_union() {
        use crate::test_support::ts_union;
        let codes = ts_union("unions.ts", "BindErrorCode");
        for code in [
            bmm_checks::pages::BindErrorCode::InvalidUrl,
            bmm_checks::pages::BindErrorCode::UnknownSite,
            bmm_checks::pages::BindErrorCode::NotModPage,
            bmm_checks::pages::BindErrorCode::ModMissing,
            bmm_checks::pages::BindErrorCode::PageMissing,
            bmm_checks::pages::BindErrorCode::HumanCheck,
            bmm_checks::pages::BindErrorCode::PageOpen,
        ] {
            assert!(codes.contains(code.as_str()), "окно не знает код {code:?}");
        }
    }

    #[test]
    fn updates_window_and_rust_agree_on_values() {
        use crate::test_support::ts_union;
        let statuses = ts_union("unions.ts", "UpdateStatusText");
        for status in [
            UpdateStatus::None,
            UpdateStatus::Likely,
            UpdateStatus::Possible,
        ] {
            assert!(statuses.contains(status_text(status)));
        }
        let phases = ts_union("unions.ts", "UpdatesPhase");
        for phase in ["progress", "done", "pages", "error", "auto"] {
            assert!(phases.contains(phase), "окно не знает этап {phase}");
        }
        let sites = ts_union("unions.ts", "UpdateSiteStatus");
        for status in ["ok", "human_check", "unavailable", "off"] {
            assert!(
                sites.contains(status),
                "окно не знает состояние сайта {status}"
            );
        }
        let sources = ts_union("unions.ts", "UpdateSourceStatus");
        let names = HashMap::from([("stmods".to_string(), "STMods".to_string())]);
        for status in [
            SourceStatus::Ok,
            SourceStatus::NeedsHumanCheck,
            SourceStatus::Unavailable,
        ] {
            let report = SourceRunReport {
                source: "stmods".to_string(),
                status,
                feed_pages_fetched: 1,
                cards_fetched: 2,
                postponed: 0,
                missing_mods: Vec::new(),
                unreadable_mods: Vec::new(),
                layout_changed: false,
                note: None,
                reach: None,
            };
            assert!(sources.contains(&source_dto(&report, &names).status));
        }
        let reaches = ts_union("unions.ts", "SiteReach");
        for reach in bmm_sources::reach::Reach::ALL {
            assert!(
                reaches.contains(reach.code()),
                "окно не знает причину {}",
                reach.code()
            );
        }
    }

    #[test]
    fn snapshot_finds_dismisses_and_suggests() {
        let (_temp, state) = state();
        let store = state.library.as_ref();
        store.upsert_mod(InstalledMod {
            id: "m1".to_string(),
            name: "BMW M2 G87".to_string(),
            file_name: "bmw.zip".to_string(),
            version: Some("1.0".to_string()),
            size_bytes: Some(100),
            installed_at_utc: instant(),
            enabled: true,
        });
        store
            .upsert_binding(ModBinding {
                mod_id: "m1".to_string(),
                source: "stmods".to_string(),
                source_id: "bmw".to_string(),
                url: "https://stmods.org/beamng_drive/mods/bmw/".parse().unwrap(),
                confirmed: true,
            })
            .unwrap();
        store.save_check(CheckState {
            last_file: None,
            mod_id: "m1".to_string(),
            source: "stmods".to_string(),
            last_checked_utc: instant(),
            last_changed_utc: Some(instant()),
            last_version: Some("1.5".to_string()),
            last_size: Some(120),
            miss_count: 0,
            last_game_version: Some("0.39".to_string()),
            last_title: None,
        });
        store.upsert_mod(InstalledMod {
            id: "m2".to_string(),
            name: "Audi RS6".to_string(),
            file_name: "audi.zip".to_string(),
            version: None,
            size_bytes: None,
            installed_at_utc: instant(),
            enabled: true,
        });
        store
            .upsert_binding(ModBinding {
                mod_id: "m2".to_string(),
                source: "stmods".to_string(),
                source_id: "audi".to_string(),
                url: "https://stmods.org/beamng_drive/mods/audi/"
                    .parse()
                    .unwrap(),
                confirmed: false,
            })
            .unwrap();

        let snapshot = build_snapshot(&state);
        assert_eq!(snapshot.findings.len(), 1);
        assert_eq!(snapshot.findings[0].mod_name, "BMW M2 G87");
        assert_eq!(snapshot.findings[0].latest_version.as_deref(), Some("1.5"));
        assert_eq!(snapshot.findings[0].status, "likely");
        assert_eq!(snapshot.suggestions.len(), 1);
        assert_eq!(snapshot.suggestions[0].mod_name, "Audi RS6");

        let finding = UpdateCheckService::finding_for(store, "m1").unwrap();
        UpdateCheckService::dismiss(store, &finding);
        let snapshot = build_snapshot(&state);
        assert!(snapshot.findings.is_empty());
        assert_eq!(snapshot.hidden.len(), 1);
        assert!(snapshot.hidden[0].dismissed);

        UpdateCheckService::restore(store, "m1");
        assert_eq!(build_snapshot(&state).findings.len(), 1);
    }

    #[test]
    fn check_window_detects_a_page_the_site_let_through() {
        let modland = check_site("modland").unwrap();
        let page = format!("<html><body>{}</body></html>", "Toyota Sienna ".repeat(30));
        let url = url::Url::parse("https://www.modland.net/search/sienna").unwrap();
        assert!(page_passed(&page, "bmm-check-2", &url, modland));
        let old = format!("{page} data-bmm-check=\"bmm-check-1\"");
        assert!(!page_passed(&old, "bmm-check-1", &url, modland));
        assert!(!page_passed(
            "<html><head><title>Один момент…</title></head></html>",
            "bmm-check-1",
            &url,
            modland
        ));
        assert!(!page_passed(
            "<html><body><div id=\"main-frame-error\">ERR_TIMED_OUT</div></body></html>",
            "bmm-check-1",
            &url,
            modland
        ));
        let other = url::Url::parse("https://stmods.org/beamng_drive/").unwrap();
        assert!(!page_passed(&page, "bmm-check-1", &other, modland));
    }

    #[test]
    fn modhub_check_counts_only_its_own_pages() {
        let modhub = check_site("modhub").unwrap();
        let page = format!("<html><body>{}</body></html>", "BMW M8 CS ".repeat(30));
        let own = url::Url::parse("https://www.modhub.us/category/beamng-drive-mods").unwrap();
        assert!(page_passed(&page, "bmm-check-1", &own, modhub));
        let modland = url::Url::parse("https://www.modland.net/").unwrap();
        assert!(!page_passed(&page, "bmm-check-1", &modland, modhub));
        assert!(check_site("stmods").is_err(), "STMods проверку не просит");
    }

    #[test]
    fn modsfire_is_registered_as_the_file_host_check_site() {
        let site = check_site(bmm_sources::files::FILE_HOST_SOURCE).unwrap();
        assert_eq!(site.id, "modsfire");
        assert_eq!(site.name, "ModsFire");
        assert_eq!(site.home, "https://modsfire.com/");
        assert_eq!(site.host, "modsfire.com");
    }

    #[test]
    fn modsfire_check_accepts_only_its_own_host() {
        let site = check_site("modsfire").unwrap();
        let home: Url = site.home.parse().unwrap();
        let challenged: Url = "https://modsfire.com/v62ZYDuU3xMxZzA?ref=download"
            .parse()
            .unwrap();
        assert_eq!(
            check_url(site, home.clone(), Some(challenged.clone())),
            challenged
        );
        assert_eq!(check_url(site, home.clone(), None), home.clone());
        for foreign in [
            "https://www.modland.net/search/bmw",
            "https://evilmodsfire.com/file",
            "https://modsfire.com.evil.example/file",
        ] {
            assert_eq!(
                check_url(site, home.clone(), Some(Url::parse(foreign).unwrap())),
                home,
                "чужой challenged URL не открываем: {foreign}"
            );
        }
        let page = format!("<html><body>{}</body></html>", "ModsFire ".repeat(30));
        assert!(page_passed(&page, "bmm-check-1", &challenged, site));
        assert!(!page_passed(
            &page,
            "bmm-check-1",
            &Url::parse("https://www.modland.net/").unwrap(),
            site
        ));
    }

    #[test]
    fn trusted_check_url_requires_https_without_credentials_and_keeps_query() {
        let site = check_site("modsfire").unwrap();
        let valid =
            Url::parse("https://download.modsfire.com/file/abc?from=download&token=a%2Fb").unwrap();
        assert!(trusted_check_url(site, &valid));
        assert_eq!(valid.query(), Some("from=download&token=a%2Fb"));

        for untrusted in [
            "http://modsfire.com/file/abc?from=download",
            "https://user:password@modsfire.com/file/abc",
            "https://user@modsfire.com/file/abc",
            "https://modsfire.com.evil.example/file/abc",
        ] {
            assert!(
                !trusted_check_url(site, &Url::parse(untrusted).unwrap()),
                "недоверенный URL принят: {untrusted}"
            );
        }
    }

    #[test]
    fn access_confirmed_rejects_foreign_final_and_restores_challenge() {
        let env = check_env();
        let site = check_site("modsfire").unwrap();
        let challenged = Url::parse("https://modsfire.com/file/abc?from=download").unwrap();
        seed_challenge(&env, "modsfire", &challenged);
        env.fake.push_response(
            challenged.clone(),
            RawResponse {
                status: 200,
                text: "foreign redirect".to_string(),
                final_url: Url::parse("https://evil.example/file/abc").unwrap(),
                retry_after: None,
                etag: None,
                last_modified: None,
            },
        );

        let confirmed =
            tauri::async_runtime::block_on(access_confirmed(&env.state, site, challenged.clone()));

        assert!(!confirmed, "чужой final URL не подтверждает доступ");
        assert_eq!(env.fake.take_calls(), vec![challenged.clone()]);
        assert_eq!(
            env.fetcher.status_of("modsfire"),
            SourceStatus::NeedsHumanCheck
        );
        assert_eq!(env.fetcher.challenged_url("modsfire"), Some(challenged));
        assert_eq!(
            env.state.library.source_status("modsfire"),
            bmm_domain::library::SourceStatus::NeedsHumanCheck
        );
    }

    #[test]
    fn access_confirmed_accepts_trusted_final_with_query() {
        let env = check_env();
        let site = check_site("modsfire").unwrap();
        let challenged = Url::parse("https://modsfire.com/file/abc?from=download").unwrap();
        seed_challenge(&env, "modsfire", &challenged);
        env.fake.push_response(
            challenged.clone(),
            RawResponse {
                status: 200,
                text: "ok".to_string(),
                final_url: Url::parse(
                    "https://download.modsfire.com/file/abc?from=download&token=fresh",
                )
                .unwrap(),
                retry_after: None,
                etag: None,
                last_modified: None,
            },
        );

        assert!(tauri::async_runtime::block_on(access_confirmed(
            &env.state, site, challenged,
        )));
        assert_eq!(env.fake.take_calls().len(), 1);
    }

    #[test]
    fn same_page_is_reloaded_instead_of_navigated() {
        let target = url::Url::parse("https://www.modland.net/").unwrap();
        assert!(same_page(Some(&target), &target));
        assert!(!same_page(None, &target));
        assert!(!same_page(
            Some(&url::Url::parse("https://www.modland.net/search").unwrap()),
            &target
        ));
    }

    #[test]
    fn contained_step_survives_panic() {
        assert_eq!(contained(|| 5), Some(5));
        let failed: Option<i32> = contained(|| panic!("сбой проверки"));
        assert_eq!(failed, None);
        // Поток продолжает работать после сбоя.
        assert_eq!(contained(|| "дальше"), Some("дальше"));
    }

    #[test]
    fn unfollow_and_undo_from_the_window() {
        let (_temp, state) = state();
        let mod_id = "unfollow-test-mod";
        state.library.upsert_mod(InstalledMod {
            id: mod_id.to_string(),
            name: "Mercedes-Benz ML".to_string(),
            file_name: "mb.zip".to_string(),
            version: None,
            size_bytes: Some(455_163_953),
            installed_at_utc: Utc::now().fixed_offset(),
            enabled: true,
        });
        state
            .library
            .upsert_binding(ModBinding {
                mod_id: mod_id.to_string(),
                source: "modsgaming".to_string(),
                source_id: "132573".to_string(),
                url: "https://modsgaming.ru/load/x/38-1-0-132573"
                    .parse()
                    .unwrap(),
                confirmed: true,
            })
            .unwrap();
        state.library.save_check(CheckState {
            last_file: None,
            mod_id: mod_id.to_string(),
            source: "modsgaming".to_string(),
            last_checked_utc: Utc::now().fixed_offset(),
            last_changed_utc: None,
            last_version: None,
            last_size: Some(347_110_113),
            miss_count: 0,
            last_game_version: None,
            last_title: None,
        });
        assert_eq!(build_snapshot(&state).findings.len(), 1);

        unfollow(&state, mod_id, "modsgaming").unwrap();
        assert!(build_snapshot(&state).findings.is_empty());
        assert!(
            unfollow(&state, mod_id, "modsgaming").is_err(),
            "уже не следим"
        );

        refollow(&state, mod_id, "modsgaming").unwrap();
        assert_eq!(build_snapshot(&state).findings.len(), 1);
        assert!(
            refollow(&state, mod_id, "modsgaming").is_err(),
            "вернуть второй раз нечего"
        );
    }

    #[test]
    fn update_on_a_site_that_does_not_open_offers_only_sites_that_do() {
        let (_temp, state) = state();
        let mut blocked = site_report("modland", 0, &[]);
        blocked.status = bmm_sources::sources::SourceStatus::Unavailable;
        blocked.note = Some("похоже на блокировку".to_string());
        blocked.reach = Some(bmm_sources::reach::Reach::Reset);
        let mut lying = site_report("modhub", 0, &[]);
        lying.status = bmm_sources::sources::SourceStatus::Unavailable;
        lying.note = None;
        let down = down_now(&state, &[blocked, lying, site_report("stmods", 2, &[])]);
        assert_eq!(down.len(), 2);
        assert_eq!(down["modland"].note, "похоже на блокировку");
        assert_eq!(down["modland"].reach.as_deref(), Some("reset"));
        assert_eq!(down["modhub"].note, "сайт не открылся при проверке");
        assert_eq!(down["modhub"].reach, None);

        let finding = UpdateFinding {
            mod_id: "car".to_string(),
            mod_name: "Car".to_string(),
            source: "modland".to_string(),
            status: UpdateStatus::Likely,
            installed_version: Some("1.0".to_string()),
            latest_version: Some("1.3".to_string()),
            url: url::Url::parse("https://modland.net/car").unwrap(),
            dismiss_key: "1.3".to_string(),
            is_dismissed: false,
            author_version: None,
            file_verdict: None,
            file_name: None,
            file_version: None,
            file_gone: false,
            alternatives: ["modhub", "stmods"]
                .into_iter()
                .map(|source| bmm_checks::service::UpdateAlternative {
                    source: source.to_string(),
                    url: url::Url::parse(&format!("https://{source}.test/car")).unwrap(),
                    latest_version: Some("1.3".to_string()),
                })
                .collect(),
        };
        let mut dto = finding_dto(&|id: &str| id.to_string(), finding);
        assert_eq!(dto.alternatives.len(), 2);
        mark_down(&mut dto, &down, &[]);
        assert_eq!(
            dto.site_down.as_ref().map(|down| down.note.as_str()),
            Some("похоже на блокировку")
        );
        let offered: Vec<&str> = dto
            .alternatives
            .iter()
            .map(|other| other.source.as_str())
            .collect();
        assert_eq!(offered, ["stmods"], "ModHub тоже не открывается");
        // Сайт открывается — ничего не меняется.
        let mut fine = dto.clone();
        fine.source = "stmods".to_string();
        fine.site_down = None;
        mark_down(&mut fine, &HashMap::new(), &[]);
        assert!(fine.site_down.is_none());
        assert_eq!(fine.alternatives.len(), 1);
        // Сайт выключен в настройках — с него не предлагаем.
        let mut off = fine.clone();
        mark_down(&mut off, &HashMap::new(), &["STMods".to_string()]);
        assert!(off.alternatives.is_empty());
    }

    #[test]
    fn sites_that_did_not_open_get_a_fallback_search() {
        let mut down = site_report("modland", 0, &[]);
        down.status = bmm_sources::sources::SourceStatus::Unavailable;
        let mut human = site_report("modhub", 0, &[]);
        human.status = bmm_sources::sources::SourceStatus::NeedsHumanCheck;
        let report = run_report(vec![site_report("stmods", 3, &[]), down, human], 4);
        assert_eq!(
            down_sites(&report),
            ["modland"],
            "проверку «вы человек?» проходят, а не обходят"
        );
        let first = bmm_checks::PageSearchReport {
            found: 1,
            followed: 1,
            searched: 2,
            cancelled: false,
            skipped_sites: vec!["modhub".to_string()],
        };
        let second = bmm_checks::PageSearchReport {
            found: 2,
            followed: 0,
            searched: 5,
            cancelled: true,
            skipped_sites: vec!["modhub".to_string(), "modland".to_string()],
        };
        let sum = add_page_reports(first, second);
        assert_eq!((sum.found, sum.followed, sum.searched), (3, 1, 7));
        assert!(sum.cancelled);
        assert_eq!(sum.skipped_sites, ["modhub", "modland"]);
        assert!(recheck_after_pages(&bmm_checks::PageSearchReport {
            followed: 1,
            ..bmm_checks::PageSearchReport::default()
        }));
    }

    fn site_report(source: &str, cards: u32, missing: &[&str]) -> SourceRunReport {
        SourceRunReport {
            source: source.to_string(),
            status: bmm_sources::sources::SourceStatus::Ok,
            feed_pages_fetched: 1,
            cards_fetched: cards,
            postponed: 0,
            missing_mods: missing.iter().map(|id| id.to_string()).collect(),
            unreadable_mods: Vec::new(),
            layout_changed: false,
            note: None,
            reach: None,
        }
    }

    fn run_report(sources: Vec<SourceRunReport>, requests: u32) -> UpdateRunReport {
        UpdateRunReport {
            findings: Vec::new(),
            sources,
            requests,
            up_to_date: 2,
            new_findings: Vec::new(),
            fresh_skipped: 5,
            cancelled: false,
            stopped_by_time: false,
            reused: false,
        }
    }

    #[test]
    fn check_opens_where_the_site_asked_for_it() {
        let site = CHECK_SITES[0];
        let home: url::Url = site.home.parse().unwrap();
        let search: url::Url = "https://www.modland.net/search/traffic".parse().unwrap();
        assert_eq!(check_url(site, home.clone(), Some(search.clone())), search);
        assert_eq!(check_url(site, home.clone(), None), home);
        // Чужой адрес в окно проверки сайта не открываем.
        let other: url::Url = "https://www.modhub.us/search/x".parse().unwrap();
        assert_eq!(check_url(site, home.clone(), Some(other)), home);
        let lookalike: url::Url = "https://evilmodland.net/".parse().unwrap();
        assert_eq!(check_url(site, home.clone(), Some(lookalike)), home);
    }

    #[test]
    fn each_site_has_its_own_check_window() {
        // Было: окно проверки одно на программу — пока Modland долго грузится, ModHub
        // не пройти.
        let modland = check_site("modland").unwrap();
        let modhub = check_site("modhub").unwrap();
        let modsfire = check_site("modsfire").unwrap();
        assert_ne!(check_label(modland), check_label(modhub));
        assert_ne!(check_label(modland), check_label(modsfire));
        assert_ne!(check_label(modhub), check_label(modsfire));
        let first = claim_check(modland).expect("Modland свободен");
        let second = claim_check(modhub).expect("ModHub можно проходить параллельно");
        let third = claim_check(modsfire).expect("ModsFire можно проходить параллельно");
        assert!(
            claim_check(modsfire).is_none(),
            "второе окно того же сайта не открываем"
        );
        drop(first);
        assert!(claim_check(modland).is_some(), "окно закрыли — снова можно");
        drop(second);
        drop(third);
    }

    #[test]
    fn two_check_windows_share_the_screen() {
        // Было: второе окно ложилось на первое, и его находили только на панели задач.
        let rects = check_window_rects((0, 0, 1920, 1040), 2);
        assert_eq!(rects.len(), 2);
        let (left, right) = (rects[0], rects[1]);
        assert_eq!(left.2, right.2, "поровну");
        assert!(
            left.0 + i32::try_from(left.2).unwrap() < right.0,
            "не перекрываются"
        );
        assert!(
            right.0 + i32::try_from(right.2).unwrap() <= 1920,
            "в пределах экрана"
        );
        assert!(left.3 <= 1040);
        // Экран со смещением (второй монитор) и предел числа окон.
        let shifted = check_window_rects((1920, 40, 1280, 984), 9);
        assert_eq!(shifted.len(), 4);
        assert!(shifted.iter().all(|rect| rect.0 >= 1920 && rect.1 >= 40));
    }

    #[test]
    fn second_pass_adds_to_the_site_report_instead_of_replacing_it() {
        let mut broken = site_report("stmods", 0, &["laurel"]);
        broken.layout_changed = true;
        let first = run_report(vec![broken, site_report("modsgaming", 3, &[])], 10);
        let mut again_stmods = site_report("stmods", 2, &["mb"]);
        again_stmods.status = bmm_sources::sources::SourceStatus::Unavailable;
        again_stmods.note = Some("Сайт не ответил.".to_string());
        let again = run_report(vec![again_stmods, site_report("modland", 1, &[])], 4);

        let merged = merge_reports(first, again);
        assert_eq!(merged.requests, 14);
        assert_eq!(merged.up_to_date, 4);
        assert_eq!(merged.fresh_skipped, 5);
        let stmods = merged
            .sources
            .iter()
            .find(|item| item.source == "stmods")
            .unwrap();
        assert_eq!(stmods.cards_fetched, 2);
        assert_eq!(stmods.feed_pages_fetched, 2);
        assert_eq!(stmods.missing_mods, vec!["laurel", "mb"]);
        assert!(stmods.layout_changed, "сбой первого хода не потерялся");
        assert_eq!(
            stmods.status,
            bmm_sources::sources::SourceStatus::Unavailable
        );
        assert_eq!(stmods.note.as_deref(), Some("Сайт не ответил."));
        assert_eq!(merged.sources.len(), 3);
        let modsgaming = merged
            .sources
            .iter()
            .find(|item| item.source == "modsgaming")
            .unwrap();
        assert_eq!(modsgaming.cards_fetched, 3);
    }

    #[test]
    fn lost_page_is_listed_and_can_be_searched_again() {
        let (_temp, state) = state();
        let store = state.library.as_ref();
        store.upsert_mod(InstalledMod {
            id: "m1".to_string(),
            name: "Old Car".to_string(),
            file_name: "old.zip".to_string(),
            version: Some("1.0".to_string()),
            size_bytes: Some(100),
            installed_at_utc: instant(),
            enabled: true,
        });
        store
            .upsert_binding(ModBinding {
                mod_id: "m1".to_string(),
                source: "stmods".to_string(),
                source_id: "old".to_string(),
                url: "https://stmods.org/beamng_drive/mods/old/".parse().unwrap(),
                confirmed: true,
            })
            .unwrap();
        let mut check = CheckState {
            last_file: None,
            mod_id: "m1".to_string(),
            source: "stmods".to_string(),
            last_checked_utc: instant(),
            last_changed_utc: None,
            last_version: Some("1.0".to_string()),
            last_size: None,
            miss_count: 1,
            last_game_version: None,
            last_title: None,
        };
        store.save_check(check.clone());
        assert!(
            build_snapshot(&state).lost.is_empty(),
            "один промах — ещё не пропажа"
        );

        check.miss_count = 2;
        store.save_check(check);
        let lost = build_snapshot(&state).lost;
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].mod_name, "Old Car");
        assert_eq!(lost[0].url, "https://stmods.org/beamng_drive/mods/old/");

        forget_lost(&state, "m1", "stmods", true).unwrap();
        assert!(build_snapshot(&state).lost.is_empty());
        assert!(store.bindings().is_empty());
        assert!(
            store.get_page_search("m1").is_none(),
            "новую страницу можно искать сразу"
        );
        assert!(forget_lost(&state, "m1", "stmods", false).is_err());
    }

    #[test]
    fn addon_preview_is_hidden() {
        let preview = || Some("http://bmm.localhost/preview/cup.png".to_string());
        assert_eq!(preview_for_role(Some("addon"), preview()), None);
        assert_eq!(preview_for_role(Some("vehicle"), preview()), preview());
        assert_eq!(preview_for_role(Some("map"), preview()), preview());
        assert_eq!(
            preview_for_role(None, preview()),
            preview(),
            "пока роль неизвестна, картинку не выключаем"
        );
    }

    #[test]
    fn snapshot_reports_sites_and_last_check() {
        let (_temp, state) = state();
        let snapshot = build_snapshot(&state);
        assert!(snapshot.sites.is_empty(), "без сайтов в тестовом окружении");
        assert_eq!(snapshot.last_checked, None);

        // Все моды отложены — записей о проверке нет, но время нажатия видно.
        let at = chrono::DateTime::parse_from_rfc3339("2026-10-24T10:00:00+00:00").unwrap();
        state.library.set_last_run(at);
        assert_eq!(
            build_snapshot(&state).last_checked.as_deref(),
            Some("2026-10-24T10:00:00+00:00")
        );
    }
}

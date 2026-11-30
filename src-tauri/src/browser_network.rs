//! Наблюдение за навигацией скрытого WebView2: текущий/итоговый адрес и
//! результат навигации. HTTP-статус главного документа читается из
//! PerformanceNavigationTiming в том же JS-eval, что и DOM.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauri::WebviewWindow;
use url::Url;

pub(crate) const EVENT_POLL: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum AttachState {
    #[default]
    Idle,
    Attaching,
    Attached,
    Failed,
}

#[derive(Default)]
struct AttachInner {
    state: AttachState,
    attempt_id: Option<u64>,
    next_attempt_id: u64,
    callback_started: bool,
}

/// Общее состояние регистрации COM-handlers для всех клонов NavigationEvents.
/// callback_started защищён тем же замком, поэтому timeout не может ошибочно
/// вернуть Idle одновременно с началом регистрации в COM-потоке.
#[derive(Default)]
pub(crate) struct ObserverAttachment {
    inner: Mutex<AttachInner>,
}

impl ObserverAttachment {
    fn lock(&self) -> std::sync::MutexGuard<'_, AttachInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn state(&self) -> AttachState {
        self.lock().state
    }

    /// `Some(attempt_id)` — вызывающий обязан зарегистрировать handlers,
    /// `None` — уже Attached.
    pub(crate) fn try_begin(&self) -> Result<Option<u64>, String> {
        let mut inner = self.lock();
        match inner.state {
            AttachState::Idle => {
                inner.next_attempt_id = inner.next_attempt_id.wrapping_add(1);
                let attempt_id = inner.next_attempt_id;
                inner.state = AttachState::Attaching;
                inner.attempt_id = Some(attempt_id);
                inner.callback_started = false;
                Ok(Some(attempt_id))
            }
            AttachState::Attached => Ok(None),
            AttachState::Attaching => Err("регистрация observer уже идёт".to_string()),
            AttachState::Failed => Err("регистрация observer завершилась ошибкой".to_string()),
        }
    }

    pub(crate) fn begin_callback(&self, attempt_id: u64) -> bool {
        let mut inner = self.lock();
        if inner.state != AttachState::Attaching
            || inner.attempt_id != Some(attempt_id)
            || inner.callback_started
        {
            return false;
        }
        inner.callback_started = true;
        true
    }

    /// `true` — callback этой попытки ещё не начинался и состояние безопасно
    /// возвращено в Idle. Поздний callback старой попытки уже не пройдёт gate.
    pub(crate) fn callback_timed_out(&self, attempt_id: u64) -> bool {
        let mut inner = self.lock();
        if inner.state != AttachState::Attaching
            || inner.attempt_id != Some(attempt_id)
            || inner.callback_started
        {
            return false;
        }
        inner.state = AttachState::Idle;
        inner.attempt_id = None;
        true
    }

    pub(crate) fn finish(&self, attempt_id: u64, success: bool) {
        let mut inner = self.lock();
        if inner.state == AttachState::Attaching && inner.attempt_id == Some(attempt_id) {
            inner.state = if success {
                AttachState::Attached
            } else {
                AttachState::Failed
            };
            inner.attempt_id = None;
        }
    }

    /// Сброс вызывает BrowserPages после восстановления attach; во время
    /// начавшегося callback состояние Attaching сбрасывать нельзя.
    pub(crate) fn reset(&self) {
        let mut inner = self.lock();
        inner.state = AttachState::Idle;
        inner.attempt_id = None;
        inner.callback_started = false;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandlerKind {
    NavigationStarting,
    SourceChanged,
    NavigationCompleted,
}

#[derive(Default)]
struct HandlerTokens {
    navigation_starting: Option<i64>,
    source_changed: Option<i64>,
    navigation_completed: Option<i64>,
}

impl HandlerTokens {
    fn take(&mut self, kind: HandlerKind) -> Option<i64> {
        match kind {
            HandlerKind::NavigationStarting => self.navigation_starting.take(),
            HandlerKind::SourceChanged => self.source_changed.take(),
            HandlerKind::NavigationCompleted => self.navigation_completed.take(),
        }
    }

    fn rollback(&mut self, mut remove: impl FnMut(HandlerKind, i64)) {
        for kind in [
            HandlerKind::NavigationCompleted,
            HandlerKind::SourceChanged,
            HandlerKind::NavigationStarting,
        ] {
            if let Some(token) = self.take(kind) {
                remove(kind, token);
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct NavigationSnapshot {
    pub(crate) target: Option<Url>,
    pub(crate) current: Option<Url>,
    pub(crate) final_url: Option<Url>,
    pub(crate) navigation_started: bool,
    pub(crate) navigation_completed: bool,
    pub(crate) error: Option<String>,
    pub(crate) navigation_id: Option<u64>,
    pub(crate) generation: u64,
}

#[derive(Clone, Default)]
pub(crate) struct NavigationEvents {
    state: Arc<Mutex<NavigationSnapshot>>,
    pub(crate) attachment: Arc<ObserverAttachment>,
}

impl NavigationEvents {
    pub(crate) fn begin(&self, target: &Url) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let generation = state.generation.wrapping_add(1);
        *state = NavigationSnapshot {
            target: Some(target.clone()),
            generation,
            ..NavigationSnapshot::default()
        };
    }

    pub(crate) fn navigation_started(&self, uri: &str, navigation_id: u64) {
        let Ok(uri) = Url::parse(uri) else { return };
        if is_blank_navigation(&uri) {
            return;
        }
        let mut snapshot = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let uri = without_fragment(uri);
        snapshot.current = Some(uri);
        snapshot.final_url = None;
        snapshot.navigation_started = true;
        snapshot.navigation_completed = false;
        snapshot.error = None;
        snapshot.navigation_id = Some(navigation_id);
        snapshot.generation = snapshot.generation.wrapping_add(1);
    }

    pub(crate) fn source_changed(&self, uri: &str) {
        let Ok(uri) = Url::parse(uri) else { return };
        if is_blank_navigation(&uri) {
            return;
        }
        let mut snapshot = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if snapshot.navigation_started {
            let uri = without_fragment(uri);
            snapshot.final_url = Some(uri);
        }
    }

    pub(crate) fn navigation_completed(
        &self,
        navigation_id: u64,
        is_success: bool,
        error: Option<String>,
    ) {
        let mut snapshot = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !snapshot.navigation_started || snapshot.navigation_id != Some(navigation_id) {
            return;
        }
        snapshot.navigation_completed = true;
        snapshot.error = if is_success {
            None
        } else {
            Some(error.unwrap_or_else(|| "WebView2 не сообщил причину ошибки".to_string()))
        };
    }

    pub(crate) fn snapshot(&self) -> NavigationSnapshot {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn reset_attachment(&self) {
        self.attachment.reset();
    }
}

fn is_blank_navigation(url: &Url) -> bool {
    // Unload WebView2 может перейти на about:blank: это не запрошенная страница.
    url.scheme() == "about"
}

fn without_fragment(mut url: Url) -> Url {
    url.set_fragment(None);
    url
}

#[cfg(windows)]
pub(crate) fn attach(window: &WebviewWindow, events: NavigationEvents) -> Result<(), String> {
    use std::sync::mpsc;

    const ATTACH_TIMEOUT: Duration = Duration::from_secs(5);
    let Some(attempt_id) = events.attachment.try_begin()? else {
        return Ok(());
    };
    let attachment = Arc::clone(&events.attachment);
    let callback_attachment = Arc::clone(&attachment);
    let (sender, receiver) = mpsc::channel();
    window
        .with_webview(move |platform| {
            if !callback_attachment.begin_callback(attempt_id) {
                return;
            }
            let result = platform::attach(platform, events);
            callback_attachment.finish(attempt_id, result.is_ok());
            let _ = sender.send(result);
        })
        .map_err(|error| {
            attachment.callback_timed_out(attempt_id);
            error.to_string()
        })?;
    receiver
        .recv_timeout(ATTACH_TIMEOUT)
        .map_err(|error| {
            attachment.callback_timed_out(attempt_id);
            error.to_string()
        })?
        .map_err(|error| error.to_string())
}

#[cfg(not(windows))]
pub(crate) fn attach(_window: &WebviewWindow, events: NavigationEvents) -> Result<(), String> {
    if let Some(attempt_id) = events.attachment.try_begin()? {
        events.attachment.finish(attempt_id, true);
    }
    Ok(())
}

#[cfg(windows)]
mod platform {
    use tauri::webview::PlatformWebview;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2, ICoreWebView2_2, ICoreWebView2NavigationCompletedEventArgs,
        ICoreWebView2NavigationStartingEventArgs,
    };
    use webview2_com::{
        NavigationCompletedEventHandler, NavigationStartingEventHandler, SourceChangedEventHandler,
        take_pwstr,
    };
    use windows_core::{Interface, PWSTR};

    use super::{HandlerKind, HandlerTokens, NavigationEvents};

    fn navigation_id(args: &ICoreWebView2NavigationStartingEventArgs) -> Option<u64> {
        let mut value = 0;
        // SAFETY: WebView2 пишет один u64 по переданному указателю.
        unsafe { args.NavigationId(&mut value).ok()? };
        Some(value)
    }

    fn completed_navigation_id(args: &ICoreWebView2NavigationCompletedEventArgs) -> Option<u64> {
        let mut value = 0;
        // SAFETY: WebView2 пишет один u64 по переданному указателю.
        unsafe { args.NavigationId(&mut value).ok()? };
        Some(value)
    }

    fn starting_uri(args: &ICoreWebView2NavigationStartingEventArgs) -> Option<String> {
        let mut value = PWSTR::null();
        // SAFETY: строку выделяет WebView2, `take_pwstr` её освобождает.
        unsafe { args.Uri(&mut value).ok()? };
        Some(take_pwstr(value))
    }

    fn source(webview: &ICoreWebView2) -> Option<String> {
        let mut value = PWSTR::null();
        // SAFETY: строку выделяет WebView2, `take_pwstr` её освобождает.
        unsafe { webview.Source(&mut value).ok()? };
        Some(take_pwstr(value))
    }

    pub(super) fn attach(
        platform: PlatformWebview,
        events: NavigationEvents,
    ) -> windows_core::Result<()> {
        // SAFETY: COM-вызовы идут на потоке webview, куда нас вызывает Tauri.
        let webview = unsafe { platform.controller().CoreWebView2()? };
        let webview: ICoreWebView2_2 = webview.cast()?;
        let mut handlers = HandlerTokens::default();
        let result = (|| -> windows_core::Result<()> {
            let events_for_start = events.clone();
            let mut token = Default::default();
            unsafe {
                webview.add_NavigationStarting(
                    &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                        let Some(args) = args else { return Ok(()) };
                        let Some(uri) = starting_uri(&args) else {
                            return Ok(());
                        };
                        let Some(navigation_id) = navigation_id(&args) else {
                            return Ok(());
                        };
                        events_for_start.navigation_started(&uri, navigation_id);
                        Ok(())
                    })),
                    &mut token,
                )?;
            }
            handlers.navigation_starting = Some(token);

            let events_for_source = events.clone();
            let mut token = Default::default();
            unsafe {
                webview.add_SourceChanged(
                    &SourceChangedEventHandler::create(Box::new(move |sender, _| {
                        let Some(sender) = sender else { return Ok(()) };
                        if let Some(uri) = source(&sender) {
                            events_for_source.source_changed(&uri);
                        }
                        Ok(())
                    })),
                    &mut token,
                )?;
            }
            handlers.source_changed = Some(token);

            let events_for_completed = events.clone();
            let mut token = Default::default();
            unsafe {
                webview.add_NavigationCompleted(
                    &NavigationCompletedEventHandler::create(Box::new(move |_, args| {
                        let Some(args) = args else { return Ok(()) };
                        let Some(navigation_id) = completed_navigation_id(&args) else {
                            return Ok(());
                        };
                        let mut is_success = windows_core::BOOL::default();
                        if args.IsSuccess(&mut is_success).is_err() {
                            events_for_completed.navigation_completed(
                                navigation_id,
                                false,
                                Some("WebView2 не сообщил результат навигации".to_string()),
                            );
                            return Ok(());
                        }
                        let error = if is_success.as_bool() {
                            None
                        } else {
                            let mut status = Default::default();
                            Some(if args.WebErrorStatus(&mut status).is_ok() {
                                format!("WebView2 error {}", status.0)
                            } else {
                                "WebView2 не сообщил причину ошибки".to_string()
                            })
                        };
                        events_for_completed.navigation_completed(
                            navigation_id,
                            is_success.as_bool(),
                            error,
                        );
                        Ok(())
                    })),
                    &mut token,
                )?;
            }
            handlers.navigation_completed = Some(token);
            Ok(())
        })();
        if result.is_err() {
            handlers.rollback(|kind, token| {
                // SAFETY: снимаем только токены, успешно возвращённые add_*.
                let _ = unsafe {
                    match kind {
                        HandlerKind::NavigationStarting => webview.remove_NavigationStarting(token),
                        HandlerKind::SourceChanged => webview.remove_SourceChanged(token),
                        HandlerKind::NavigationCompleted => {
                            webview.remove_NavigationCompleted(token)
                        }
                    }
                };
            });
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(raw: &str) -> Url {
        Url::parse(raw).unwrap()
    }

    fn start(events: &NavigationEvents, target: &Url, navigation_id: u64) {
        events.begin(target);
        events.navigation_started(target.as_str(), navigation_id);
    }

    #[test]
    fn snapshot_reset_discards_the_previous_navigation() {
        let events = NavigationEvents::default();
        let old_target = url("https://modland.net/old");
        let old_final = url("https://modland.net/redirected");
        start(&events, &old_target, 7);
        events.source_changed(old_final.as_str());
        events.navigation_completed(7, false, Some("WebView2 error 10".to_string()));

        let before = events.snapshot();
        assert_eq!(before.target, Some(old_target.clone()));
        assert_eq!(before.current, Some(old_target.clone()));
        assert_eq!(before.final_url, Some(old_final.clone()));
        assert!(before.navigation_started);
        assert!(before.navigation_completed);
        assert_eq!(before.error.as_deref(), Some("WebView2 error 10"));

        let new_target = url("https://modland.net/new");
        events.begin(&new_target);
        events.navigation_completed(7, true, None);
        events.source_changed(old_final.as_str());
        let after = events.snapshot();
        assert_eq!(after.target, Some(new_target.clone()));
        assert_eq!(after.current, None);
        assert_eq!(after.final_url, None);
        assert!(!after.navigation_started);
        assert!(!after.navigation_completed);
        assert_eq!(after.error, None);
        assert_eq!(after.navigation_id, None);
    }

    #[test]
    fn new_navigation_start_clears_the_previous_completion() {
        let events = NavigationEvents::default();
        let old = url("https://modland.net/old");
        let new = url("https://modland.net/new");
        start(&events, &old, 8);
        events.source_changed(old.as_str());
        events.navigation_completed(8, false, Some("old failure".to_string()));

        events.navigation_started(new.as_str(), 9);

        let snapshot = events.snapshot();
        assert_eq!(snapshot.current, Some(new));
        assert_eq!(snapshot.final_url, None);
        assert_eq!(snapshot.navigation_id, Some(9));
        assert!(!snapshot.navigation_completed);
        assert_eq!(snapshot.error, None);
    }

    #[test]
    fn late_about_blank_events_do_not_replace_active_navigation() {
        let events = NavigationEvents::default();
        let target = url("https://modland.net/active");
        start(&events, &target, 21);
        events.source_changed(target.as_str());
        events.navigation_completed(21, true, None);
        let before = events.snapshot();

        events.navigation_started("about:blank", 22);
        events.source_changed("about:blank");
        events.navigation_completed(22, true, None);

        let after = events.snapshot();
        assert_eq!(after.target, before.target);
        assert_eq!(after.current, before.current);
        assert_eq!(after.final_url, before.final_url);
        assert_eq!(after.navigation_id, before.navigation_id);
        assert_eq!(after.generation, before.generation);
        assert_eq!(after.navigation_started, before.navigation_started);
        assert_eq!(after.navigation_completed, before.navigation_completed);
        assert_eq!(after.error, before.error);
    }

    #[test]
    fn navigation_completion_ignores_stale_navigation_ids() {
        let events = NavigationEvents::default();
        let target = url("https://modhub.us/mod");
        start(&events, &target, 10);

        events.navigation_completed(9, false, Some("old failure".to_string()));
        let stale = events.snapshot();
        assert!(!stale.navigation_completed);
        assert_eq!(stale.error, None);

        events.navigation_completed(10, true, None);
        let current = events.snapshot();
        assert!(current.navigation_completed);
        assert_eq!(current.error, None);
    }

    #[test]
    fn browser_error_and_completion_are_recorded_together() {
        let events = NavigationEvents::default();
        let target = url("https://modland.net/mod");
        let final_url = url("https://modland.net/final");
        start(&events, &target, 12);
        events.source_changed(final_url.as_str());
        events.navigation_completed(12, false, Some("WebView2 error 13".to_string()));

        let snapshot = events.snapshot();
        assert!(snapshot.navigation_completed);
        assert_eq!(snapshot.error.as_deref(), Some("WebView2 error 13"));
        assert_eq!(snapshot.current, Some(target));
        assert_eq!(snapshot.final_url, Some(final_url));
    }

    #[test]
    fn attach_timeout_before_callback_returns_to_idle() {
        let attachment = ObserverAttachment::default();
        assert_eq!(attachment.state(), AttachState::Idle);
        let first = attachment.try_begin().unwrap().expect("первая попытка");
        assert_eq!(attachment.state(), AttachState::Attaching);

        assert!(attachment.callback_timed_out(first));
        assert_eq!(attachment.state(), AttachState::Idle);
        assert!(
            !attachment.begin_callback(first),
            "запоздалый callback не начинает регистрацию после timeout"
        );
        let second = attachment.try_begin().unwrap().expect("повторная попытка");
        assert_ne!(first, second);
    }

    #[test]
    fn attach_timeout_then_retry_ignores_a_late_callback_from_the_old_attempt() {
        let attachment = ObserverAttachment::default();
        let first = attachment.try_begin().unwrap().expect("первая попытка");
        assert!(attachment.callback_timed_out(first));
        assert_eq!(attachment.state(), AttachState::Idle);

        let second = attachment.try_begin().unwrap().expect("повторная попытка");
        assert_ne!(first, second, "retry получает новый nonce");
        assert!(
            !attachment.begin_callback(first),
            "late callback старой попытки не регистрирует handlers"
        );
        assert_eq!(attachment.state(), AttachState::Attaching);
        assert!(attachment.try_begin().is_err());

        attachment.finish(first, false);
        assert_eq!(
            attachment.state(),
            AttachState::Attaching,
            "старая попытка не завершает текущую"
        );
        assert!(attachment.begin_callback(second));
        assert!(!attachment.callback_timed_out(second));
        attachment.finish(second, true);
        assert_eq!(attachment.state(), AttachState::Attached);
    }

    #[test]
    fn attach_timeout_after_callback_keeps_registration_in_progress() {
        let attachment = ObserverAttachment::default();
        let attempt_id = attachment.try_begin().unwrap().expect("попытка");
        assert!(attachment.begin_callback(attempt_id));

        assert!(!attachment.callback_timed_out(attempt_id));
        assert_eq!(attachment.state(), AttachState::Attaching);
        assert!(attachment.try_begin().is_err(), "повторной регистрации нет");
        assert!(!attachment.begin_callback(attempt_id));

        attachment.finish(attempt_id, true);
        assert_eq!(attachment.state(), AttachState::Attached);
        assert_eq!(attachment.try_begin().unwrap(), None);
    }

    #[test]
    fn failed_attach_is_not_registered_again() {
        let attachment = ObserverAttachment::default();
        let attempt_id = attachment.try_begin().unwrap().expect("попытка");
        assert!(attachment.begin_callback(attempt_id));
        attachment.finish(attempt_id, false);

        assert_eq!(attachment.state(), AttachState::Failed);
        assert!(attachment.try_begin().is_err());
        attachment.reset();
        assert_eq!(attachment.state(), AttachState::Idle);
        assert!(attachment.try_begin().unwrap().is_some());
    }

    #[test]
    fn handler_rollback_removes_every_added_token_in_reverse_order() {
        let mut handlers = HandlerTokens {
            navigation_starting: Some(1),
            source_changed: Some(2),
            navigation_completed: Some(3),
        };
        let mut removed = Vec::new();

        handlers.rollback(|kind, token| removed.push((kind, token)));

        assert_eq!(
            removed,
            vec![
                (HandlerKind::NavigationCompleted, 3),
                (HandlerKind::SourceChanged, 2),
                (HandlerKind::NavigationStarting, 1),
            ]
        );
        handlers.rollback(|kind, token| removed.push((kind, token)));
        assert_eq!(removed.len(), 3, "токены удаляются только один раз");
    }
}

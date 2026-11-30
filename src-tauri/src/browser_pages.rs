//! Страницы Modland и ModHub за Cloudflare грузятся скрытым WebView2: обычный запрос сайт
//! не пускает. Окно живёт за краем экрана, страницы грузит по одной; куки общие
//! с окном проверки «вы человек?». Капчу программа не решает и не обходит.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use bmm_sources::net::{FetchError, PageFetcher, RawResponse, is_challenge_page};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use url::Url;

use crate::browser_network::{AttachState, EVENT_POLL, NavigationEvents, NavigationSnapshot};

/// Скрытые окна: у каждого сайта за Cloudflare своё, чтобы Modland и ModHub
/// грузились одновременно, а не по очереди в одном окне.
pub const MODLAND_LABEL: &str = "modland-pages";
pub const MODHUB_LABEL: &str = "modhub-pages";
/// Страницы файлов на modsfire: имя и размер файла за кнопкой «Скачать».
pub const FILE_PAGES_LABEL: &str = "file-pages";
const LOAD_TIMEOUT: Duration = Duration::from_secs(15);
// Cloudflare иногда снимает проверку сам за несколько секунд; ждём.
const SELF_CLEAR_WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(120);
const EVAL_TIMEOUT: Duration = Duration::from_secs(5);
/// DOM уже готов, а WebView2 ещё доставляет completion: коротко ждём событие.
const NETWORK_EVENT_WAIT: Duration = Duration::from_millis(750);
/// Те же пределы, что у обычного HTTP: страница и картинка не должны
/// занимать больше памяти только потому, что их принёс WebView2.
const MAX_HTML_BYTES: usize = 16 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;

pub struct BrowserPages {
    label: &'static str,
    /// Журнал загрузок: сколько страница ждала очереди и грузилась. По нему видно,
    /// что тормозит проверку, — без него остаётся только гадать.
    log: Option<std::path::PathBuf>,
    app: Mutex<Option<AppHandle>>,
    window: Mutex<Option<WebviewWindow>>,
    network: NavigationEvents,
    one: Mutex<()>,
}

impl BrowserPages {
    pub fn new(label: &'static str, log: Option<std::path::PathBuf>) -> Self {
        Self {
            label,
            log,
            app: Mutex::new(None),
            window: Mutex::new(None),
            network: NavigationEvents::default(),
            one: Mutex::new(()),
        }
    }

    /// Приложение создано — теперь можно открыть скрытое окно браузера.
    pub fn attach(&self, app: AppHandle) {
        *crate::state::lock(&self.app) = Some(app);
    }

    fn ensure_observer(&self, window: &WebviewWindow) -> Result<(), FetchError> {
        crate::browser_network::attach(window, self.network.clone())
            .map_err(|_| FetchError::Network)
    }

    fn window(&self) -> Result<WebviewWindow, FetchError> {
        let mut held = self.window.lock().map_err(|_| FetchError::Network)?;
        if let Some(window) = held.as_ref() {
            // Закрытое окно осталось в кэше — открываем заново.
            if window.url().is_ok() {
                if let Err(error) = self.ensure_observer(window) {
                    recover_failed_attachment(&self.network, true, || {});
                    return Err(error);
                }
                return Ok(window.clone());
            }
            *held = None;
            self.network.reset_attachment();
        }
        let app = self
            .app
            .lock()
            .map_err(|_| FetchError::Network)?
            .clone()
            .ok_or(FetchError::Network)?;
        if let Some(existing) = app.get_webview_window(self.label) {
            if let Err(error) = self.ensure_observer(&existing) {
                recover_failed_attachment(&self.network, false, || {
                    let _ = existing.close();
                });
                return Err(error);
            }
            *held = Some(existing.clone());
            return Ok(existing);
        }
        let created = crate::with_browser_args!(WebviewWindowBuilder::new(
            &app,
            self.label,
            WebviewUrl::External(blank_url())
        ))
        .on_navigation(|url| url.scheme() == "about" || bmm_sources::net::redirect_allowed(url))
        .title("Страницы сайтов")
        .position(-32000.0, -32000.0)
        .inner_size(1024.0, 900.0)
        .decorations(false)
        .skip_taskbar(true)
        .focused(false)
        // Окно не должно мешать: страницы грузятся и без показа, а проверку
        // «вы человек?» человек проходит в отдельном видимом окне.
        .visible(false)
        .build()
        .map_err(|_| FetchError::Network)?;
        if let Err(error) = self.ensure_observer(&created) {
            recover_failed_attachment(&self.network, false, || {
                let _ = created.close();
            });
            return Err(error);
        }
        *held = Some(created.clone());
        Ok(created)
    }

    fn guard_cancelled(&self, cancel: &AtomicBool) -> Result<MutexGuard<'_, ()>, FetchError> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(FetchError::Cancelled);
            }
            match self.one.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(TryLockError::WouldBlock) => std::thread::sleep(POLL),
                Err(TryLockError::Poisoned(_)) => return Err(FetchError::Network),
            }
        }
    }

    fn begin(
        &self,
        window: &WebviewWindow,
        url: &Url,
        operation_deadline: Instant,
    ) -> Result<DocumentTokens, FetchError> {
        if !is_web_url(url) {
            return Err(FetchError::Message(
                "Открывать можно только страницы http и https.".to_string(),
            ));
        }
        let tokens = next_document_tokens();
        // Сначала помечаем старый документ и ждём callback: после failed
        // navigation WebView2 может оставить тот же DOM с прежним URL.
        mark_document(window, &tokens.previous_token, operation_deadline)?;
        self.network.begin(url);
        if window.url().ok().is_some_and(|current| current == *url) {
            // Повторная загрузка того же адреса: navigate может не перезагрузить страницу.
            let _ = window.eval("location.reload()");
        } else {
            window
                .navigate(url.clone())
                .map_err(|_| FetchError::Network)?;
        }
        Ok(tokens)
    }
}

/// После ошибки регистрации закэшированный webview ещё пригоден для повторной
/// попытки. Не закэшированный закрываем, иначе следующий вызов возьмёт его снова.
/// Если callback уже начал регистрацию, состояние остаётся Attaching: сброс или
/// закрытие окна позволили бы зарегистрировать handlers дважды.
fn recover_failed_attachment(network: &NavigationEvents, cached: bool, close: impl FnOnce()) {
    if network.attachment.state() == AttachState::Attaching {
        return;
    }
    if !cached {
        close();
    }
    network.reset_attachment();
}

fn blank_url() -> Url {
    "about:blank"
        .parse()
        .expect("статический адрес about:blank")
}

/// Журнал не растёт бесконечно: дорос до предела — начинается заново.
const MAX_LOG_BYTES: u64 = 512 * 1024;

impl BrowserPages {
    fn note(&self, kind: &str, url: &Url, queued: Duration, loading: Duration, outcome: &str) {
        let Some(path) = &self.log else { return };
        use std::io::Write;
        if std::fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_LOG_BYTES) {
            let _ = std::fs::remove_file(path);
        }
        let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        else {
            return;
        };
        let _ = writeln!(
            file,
            "{}\t{}\t{kind}\tочередь {} мс\tзагрузка {} мс\t{outcome}\t{}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            self.label,
            queued.as_millis(),
            loading.as_millis(),
            url
        );
    }
}

fn outcome_of<T>(result: &Result<T, FetchError>, challenge: bool) -> String {
    match result {
        Ok(_) if challenge => "проверка Cloudflare".to_string(),
        Ok(_) => "готово".to_string(),
        Err(FetchError::Cancelled) => "отменено".to_string(),
        Err(error) => format!("ошибка: {}", error.user_message()),
    }
}

impl PageFetcher for BrowserPages {
    fn get(&self, url: &Url) -> Result<RawResponse, FetchError> {
        self.get_cancellable(url, &AtomicBool::new(false))
    }

    fn get_cancellable(&self, url: &Url, cancel: &AtomicBool) -> Result<RawResponse, FetchError> {
        let asked = Instant::now();
        let one = self.guard_cancelled(cancel);
        let queued = asked.elapsed();
        let started = Instant::now();
        let result = one.and_then(|_one| {
            let result = self.load_page(url, cancel);
            self.unload();
            result
        });
        let challenge = result
            .as_ref()
            .is_ok_and(|response| is_challenge_page(&response.text));
        self.note(
            "страница",
            url,
            queued,
            started.elapsed(),
            &outcome_of(&result, challenge),
        );
        result
    }

    fn get_bytes(&self, url: &Url) -> Result<Option<(String, Vec<u8>)>, FetchError> {
        self.get_bytes_cancellable(url, &AtomicBool::new(false))
    }

    fn get_bytes_cancellable(
        &self,
        url: &Url,
        cancel: &AtomicBool,
    ) -> Result<Option<(String, Vec<u8>)>, FetchError> {
        let asked = Instant::now();
        let one = self.guard_cancelled(cancel);
        let queued = asked.elapsed();
        let started = Instant::now();
        let result = one.and_then(|_one| {
            let result = self.load_bytes(url, cancel);
            self.unload();
            result
        });
        let challenge = result.as_ref().is_ok_and(Option::is_none);
        self.note(
            "картинка",
            url,
            queued,
            started.elapsed(),
            &outcome_of(&result, challenge),
        );
        result
    }
}

impl BrowserPages {
    /// Прочитанную страницу сразу закрываем пустой: иначе её реклама и скрипты
    /// работают в скрытом окне до следующей загрузки. За долгий поиск страниц это
    /// сотни страниц Modland и ModHub — память WebView росла до гигабайтов.
    fn unload(&self) {
        let window = self.window.lock().ok().and_then(|held| held.clone());
        if let Some(window) = window {
            let _ = window.navigate(blank_url());
        }
    }

    fn page_response(
        document: DocumentRead,
        snapshot: NavigationSnapshot,
    ) -> Result<RawResponse, FetchError> {
        if !document.status_supported {
            return Err(FetchError::Message(
                "Встроенный браузер не поддерживает чтение HTTP-статуса. Обновите Microsoft Edge WebView2 Runtime.".to_string(),
            ));
        }
        let status = document.status;
        if status != 0 {
            // WebView2 сообщает IsSuccess=false и для настоящих HTTP 4xx/5xx.
            // Статус главного документа важнее ошибки навигации, даже если HTML пуст.
            return Ok(RawResponse {
                status,
                text: document.html,
                final_url: document.href,
                retry_after: None,
                etag: None,
                last_modified: None,
            });
        }
        if looks_like_error_page(&document.html) {
            // Код ошибки на странице браузера говорит, как не открылся сайт.
            return Err(bmm_sources::reach::from_browser_page(&document.html)
                .map_or(FetchError::Network, FetchError::Unreachable));
        }
        if let Some(error) = snapshot.error {
            return Err(FetchError::Message(error));
        }
        if document.html.is_empty() {
            return Err(FetchError::Network);
        }
        Ok(RawResponse {
            status,
            text: document.html,
            final_url: document.href,
            retry_after: None,
            etag: None,
            last_modified: None,
        })
    }

    fn load_page(&self, url: &Url, cancel: &AtomicBool) -> Result<RawResponse, FetchError> {
        let operation_deadline = Instant::now() + LOAD_TIMEOUT + SELF_CLEAR_WAIT;
        let window = self.window()?;
        remaining(operation_deadline)?;
        let tokens = self.begin(&window, url, operation_deadline)?;
        let challenge_deadline = (Instant::now() + SELF_CLEAR_WAIT).min(operation_deadline);
        retry_navigation(
            operation_deadline,
            |deadline| wait_loaded(&window, url, &tokens, cancel, &self.network, deadline),
            |loaded| {
                let mut current = loaded;
                while is_challenge_page(&current.document.html)
                    && Instant::now() < challenge_deadline
                {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(FetchError::Cancelled);
                    }
                    if current.snapshot.error.is_some() {
                        break;
                    }
                    let pause = Duration::from_millis(600)
                        .min(challenge_deadline.saturating_duration_since(Instant::now()))
                        .min(remaining(operation_deadline)?);
                    std::thread::sleep(pause);
                    match read_document(&window, &tokens, &self.network, cancel, operation_deadline)
                    {
                        Ok(next) => current = next,
                        Err(error) => {
                            if matches!(
                                error,
                                FetchError::Unreachable(bmm_sources::reach::Reach::Stalled)
                            ) {
                                return Err(error);
                            }
                            let snapshot = self.network.snapshot();
                            if snapshot.error.is_none() {
                                return Err(error);
                            }
                            current = empty_loaded_document(snapshot, url);
                            break;
                        }
                    }
                }
                let snapshot = self.network.snapshot();
                if same_navigation(&current.snapshot, &snapshot) {
                    return Ok(Some(Self::page_response(current.document, snapshot)?));
                }
                Ok(None)
            },
        )
    }

    fn load_bytes(
        &self,
        url: &Url,
        cancel: &AtomicBool,
    ) -> Result<Option<(String, Vec<u8>)>, FetchError> {
        let operation_deadline = Instant::now() + LOAD_TIMEOUT + SELF_CLEAR_WAIT;
        let window = self.window()?;
        remaining(operation_deadline)?;
        let tokens = self.begin(&window, url, operation_deadline)?;
        let challenge_deadline = (Instant::now() + SELF_CLEAR_WAIT).min(operation_deadline);
        retry_navigation(
            operation_deadline,
            |deadline| wait_loaded(&window, url, &tokens, cancel, &self.network, deadline),
            |loaded| {
                let mut current = loaded;
                while is_challenge_page(&current.document.html)
                    && Instant::now() < challenge_deadline
                {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(FetchError::Cancelled);
                    }
                    if current.snapshot.error.is_some() {
                        break;
                    }
                    let pause = Duration::from_millis(600)
                        .min(challenge_deadline.saturating_duration_since(Instant::now()))
                        .min(remaining(operation_deadline)?);
                    std::thread::sleep(pause);
                    match read_document(&window, &tokens, &self.network, cancel, operation_deadline)
                    {
                        Ok(next) => current = next,
                        Err(error) => {
                            if matches!(
                                error,
                                FetchError::Unreachable(bmm_sources::reach::Reach::Stalled)
                            ) {
                                return Err(error);
                            }
                            let snapshot = self.network.snapshot();
                            if snapshot.error.is_none() {
                                return Err(error);
                            }
                            current = empty_loaded_document(snapshot, url);
                            break;
                        }
                    }
                }
                if cancel.load(Ordering::Relaxed) {
                    return Err(FetchError::Cancelled);
                }
                // У картинки нет HTML-status: ждём только completion/error текущей
                // навигации. Сам image_script проверяет xhr.status.
                let snapshot = wait_for_navigation_completion_until(
                    &self.network,
                    cancel,
                    NETWORK_EVENT_WAIT,
                    operation_deadline,
                )?;
                if !same_navigation(&current.snapshot, &snapshot) {
                    return Ok(None);
                }
                let page = current.document.html;
                if looks_like_error_page(&page) {
                    return Err(bmm_sources::reach::from_browser_page(&page)
                        .map_or(FetchError::Network, FetchError::Unreachable));
                }
                if let Some(error) = snapshot.error {
                    return Err(FetchError::Message(error));
                }
                if is_challenge_page(&page) {
                    return Ok(Some(None));
                }
                let timeout = Duration::from_secs(20).min(remaining(operation_deadline)?);
                let value =
                    eval_json_timeout(&window, &image_script(), timeout).map_err(|error| {
                        if Instant::now() >= operation_deadline {
                            FetchError::Unreachable(bmm_sources::reach::Reach::Stalled)
                        } else {
                            error
                        }
                    })?;
                Ok(Some(image_from_script(&value, MAX_IMAGE_BYTES)?))
            },
        )
    }
}

/// Ответ скрипта картинки: `null` — картинки нет, иначе `{type, data}` с base64.
fn image_from_script(
    value: &serde_json::Value,
    max_bytes: usize,
) -> Result<Option<(String, Vec<u8>)>, FetchError> {
    if value.is_null() {
        return Ok(None);
    }
    let content_type = value
        .get("type")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
    let encoded = value
        .get("data")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    let bytes = BASE64
        .decode(encoded)
        .map_err(|_| FetchError::Message("сайт отдал некорректную картинку".to_string()))?;
    if bytes.is_empty() || bytes.len() > max_bytes {
        return Ok(None);
    }
    Ok(Some((content_type, bytes)))
}

/// Картинку читаем из самой страницы: адрес уже открыт, поэтому это свой источник без CORS.
const IMAGE_SCRIPT: &str = r#"(() => {
  try {
    // Синхронный XHR не даёт включить responseType; бинарные байты читаем как latin-1.
    const xhr = new XMLHttpRequest();
    xhr.open('GET', location.href, false);
    xhr.overrideMimeType('text/plain; charset=x-user-defined');
    xhr.send(null);
    if (xhr.status < 200 || xhr.status >= 300) return null;
    const text = xhr.responseText;
    if (!text.length) return null;
    if (text.length > __MAX_IMAGE_BYTES__) return null;
    const bytes = new Uint8Array(text.length);
    for (let i = 0; i < text.length; i += 1) bytes[i] = text.charCodeAt(i) & 0xff;
    let binary = '';
    for (let i = 0; i < bytes.length; i += 8192) {
      binary += String.fromCharCode.apply(null, bytes.subarray(i, i + 8192));
    }
    return { type: xhr.getResponseHeader('Content-Type') || '', data: btoa(binary) };
  } catch (error) {
    return null;
  }
})()"#;

fn image_script() -> String {
    IMAGE_SCRIPT.replace("__MAX_IMAGE_BYTES__", &MAX_IMAGE_BYTES.to_string())
}

#[derive(Debug, Clone)]
struct DocumentTokens {
    previous_token: String,
    new_token: String,
}

fn next_document_tokens() -> DocumentTokens {
    static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
    let nonce = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    DocumentTokens {
        previous_token: format!("bmm-{nonce}:previous"),
        new_token: format!("bmm-{nonce}:new"),
    }
}

#[derive(Debug, Clone)]
struct DocumentRead {
    html: String,
    href: Url,
    ready: bool,
    token: Option<String>,
    status: u16,
    status_supported: bool,
}

#[derive(Debug, Clone)]
struct LoadedDocument {
    document: DocumentRead,
    snapshot: NavigationSnapshot,
}

fn same_navigation(left: &NavigationSnapshot, right: &NavigationSnapshot) -> bool {
    left.generation == right.generation
        && left.navigation_id.is_some()
        && left.navigation_id == right.navigation_id
}

fn remaining(deadline: Instant) -> Result<Duration, FetchError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or(FetchError::Unreachable(bmm_sources::reach::Reach::Stalled))
}

/// Смена navigation между DOM и status/completion повторяет чтение, но не
/// продлевает общий срок операции. `None` от attempt означает «навигация сменилась».
fn retry_navigation<T>(
    operation_deadline: Instant,
    mut wait_loaded: impl FnMut(Instant) -> Result<LoadedDocument, FetchError>,
    mut attempt: impl FnMut(LoadedDocument) -> Result<Option<T>, FetchError>,
) -> Result<T, FetchError> {
    let mut loaded = wait_loaded(operation_deadline)?;
    loop {
        remaining(operation_deadline)?;
        if let Some(value) = attempt(loaded.clone())? {
            return Ok(value);
        }
        remaining(operation_deadline)?;
        loaded = wait_loaded(operation_deadline)?;
    }
}

fn same_document_url(left: &Url, right: &Url) -> bool {
    let mut left = left.clone();
    let mut right = right.clone();
    left.set_fragment(None);
    right.set_fragment(None);
    left == right
}

fn href_belongs_to_snapshot(href: &Url, html: &str, snapshot: &NavigationSnapshot) -> bool {
    // После failed navigation Chromium показывает error DOM на служебном URL,
    // которого нет среди HTTP-адресов observer. Это тот же документ только при
    // одновременно записанной ошибке навигации и узнаваемом error DOM.
    if href.scheme() == "chrome-error" && snapshot.error.is_some() && looks_like_error_page(html) {
        return true;
    }
    if !is_web_url(href) {
        return false;
    }
    snapshot.navigation_id.is_some()
        && [&snapshot.target, &snapshot.current, &snapshot.final_url]
            .iter()
            .filter_map(|known| known.as_ref())
            .any(|known| same_document_url(known, href))
}

#[cfg(test)]
fn read_document_with(
    eval: impl FnMut() -> Result<DocumentRead, FetchError>,
    tokens: &DocumentTokens,
    network: &NavigationEvents,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<LoadedDocument, FetchError> {
    read_document_with_until(eval, tokens, network, cancel, Instant::now() + timeout)
}

fn read_document_with_until(
    mut eval: impl FnMut() -> Result<DocumentRead, FetchError>,
    tokens: &DocumentTokens,
    network: &NavigationEvents,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Result<LoadedDocument, FetchError> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(FetchError::Cancelled);
        }
        remaining(deadline)?;
        let before = network.snapshot();
        let document = match eval() {
            Ok(document) => document,
            Err(error) => {
                if matches!(&error, FetchError::Cancelled | FetchError::TooLarge) {
                    return Err(error);
                }
                std::thread::sleep(POLL.min(remaining(deadline)?));
                continue;
            }
        };
        remaining(deadline)?;
        let snapshot = network.snapshot();
        let fresh = document.token.as_deref() == Some(tokens.new_token.as_str());
        let not_previous = document.token.as_deref() != Some(tokens.previous_token.as_str());
        let belongs = href_belongs_to_snapshot(&document.href, &document.html, &snapshot);
        let same = same_navigation(&before, &snapshot) && belongs;
        let current_document = same && fresh;
        let known_http_error = same && not_previous && (400..=599).contains(&document.status);
        let browser_error = same
            && not_previous
            && snapshot.error.is_some()
            && looks_like_error_page(&document.html);
        if document.ready && (current_document || known_http_error || browser_error) {
            return Ok(LoadedDocument { document, snapshot });
        }
        std::thread::sleep(POLL.min(remaining(deadline)?));
    }
}

fn document_marker_script(token: &str) -> String {
    format!(
        "document.documentElement ? (document.documentElement.setAttribute('data-bmm-fetch','{token}'), true) : false"
    )
}

fn completed_document_marker_script(snapshot: &NavigationSnapshot, token: &str) -> Option<String> {
    if !snapshot.navigation_completed || snapshot.error.is_some() {
        return None;
    }
    Some(document_marker_script(token))
}

fn mark_document(
    window: &WebviewWindow,
    token: &str,
    operation_deadline: Instant,
) -> Result<(), FetchError> {
    let timeout = EVAL_TIMEOUT.min(remaining(operation_deadline)?);
    eval_json_timeout(window, &document_marker_script(token), timeout).map(|_| ())
}

fn read_document(
    window: &WebviewWindow,
    tokens: &DocumentTokens,
    network: &NavigationEvents,
    cancel: &AtomicBool,
    operation_deadline: Instant,
) -> Result<LoadedDocument, FetchError> {
    read_document_with_until(
        || {
            // Новый токен ставится только после успешного completion. Старый
            // DOM сохраняет previous_token и не проходит даже при позднем 4xx.
            if let Some(script) =
                completed_document_marker_script(&network.snapshot(), &tokens.new_token)
            {
                let timeout = EVAL_TIMEOUT.min(remaining(operation_deadline)?);
                eval_json_timeout(window, &script, timeout)?;
            }
            document_read_timeout(window, remaining(operation_deadline)?)
        },
        tokens,
        network,
        cancel,
        operation_deadline,
    )
}

fn wait_loaded(
    window: &WebviewWindow,
    target: &Url,
    tokens: &DocumentTokens,
    cancel: &AtomicBool,
    network: &NavigationEvents,
    operation_deadline: Instant,
) -> Result<LoadedDocument, FetchError> {
    match read_document(window, tokens, network, cancel, operation_deadline) {
        Ok(loaded) => Ok(loaded),
        Err(error) => {
            if matches!(
                error,
                FetchError::Unreachable(bmm_sources::reach::Reach::Stalled)
            ) {
                return Err(error);
            }
            let snapshot = network.snapshot();
            if snapshot.error.is_none() {
                Err(error)
            } else {
                Ok(empty_loaded_document(snapshot, target))
            }
        }
    }
}

fn empty_loaded_document(snapshot: NavigationSnapshot, target: &Url) -> LoadedDocument {
    let href = snapshot
        .final_url
        .clone()
        .or_else(|| snapshot.current.clone())
        .or_else(|| snapshot.target.clone())
        .unwrap_or_else(|| target.clone());
    LoadedDocument {
        document: DocumentRead {
            html: String::new(),
            href,
            ready: true,
            token: None,
            status: 0,
            // Это синтетический fallback после ошибки observer, не результат
            // feature detection: прежнюю обработку browser error сохраняем.
            status_supported: true,
        },
        snapshot,
    }
}

#[cfg(test)]
fn wait_for_navigation_completion(
    network: &NavigationEvents,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<NavigationSnapshot, FetchError> {
    wait_for_navigation_completion_until(network, cancel, timeout, Instant::now() + timeout)
}

fn wait_for_navigation_completion_until(
    network: &NavigationEvents,
    cancel: &AtomicBool,
    timeout: Duration,
    operation_deadline: Instant,
) -> Result<NavigationSnapshot, FetchError> {
    let generation = network.snapshot().generation;
    let deadline = (Instant::now() + timeout).min(operation_deadline);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(FetchError::Cancelled);
        }
        let snapshot = network.snapshot();
        if snapshot.generation != generation || snapshot.navigation_completed {
            return Ok(snapshot);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(FetchError::Unreachable(bmm_sources::reach::Reach::Stalled));
        }
        std::thread::sleep((deadline - now).min(EVENT_POLL));
    }
}

fn document_read(window: &WebviewWindow) -> Result<DocumentRead, FetchError> {
    document_read_timeout(window, EVAL_TIMEOUT)
}

fn document_read_timeout(
    window: &WebviewWindow,
    timeout: Duration,
) -> Result<DocumentRead, FetchError> {
    let value = eval_json_timeout(window, &document_script(MAX_HTML_BYTES), timeout)?;
    document_from_value(&value, MAX_HTML_BYTES)
}

pub(crate) fn document_html(window: &WebviewWindow) -> Result<String, FetchError> {
    document_read(window).map(|document| document.html)
}

fn document_script(limit: usize) -> String {
    format!(
        "(() => {{ const root = document.documentElement; const html = root ? root.outerHTML : ''; return {{ html: html.length > {limit} ? null : html, href: location.href, ready: document.readyState === 'complete', token: root ? root.getAttribute('data-bmm-fetch') : null, status: performance.getEntriesByType('navigation')[0]?.responseStatus || 0, statusSupported: typeof PerformanceResourceTiming !== 'undefined' && 'responseStatus' in PerformanceResourceTiming.prototype }}; }})()"
    )
}

fn document_from_value(
    value: &serde_json::Value,
    limit: usize,
) -> Result<DocumentRead, FetchError> {
    let html = html_from_value(value.get("html").ok_or(FetchError::Network)?, limit)?;
    let href = value
        .get("href")
        .and_then(|value| value.as_str())
        .ok_or(FetchError::Network)
        .and_then(|raw| Url::parse(raw).map_err(|_| FetchError::Network))?;
    let ready = value.get("ready").and_then(|value| value.as_bool()) == Some(true);
    let token = value
        .get("token")
        .and_then(|value| value.as_str())
        .map(str::to_string);
    let status = value
        .get("status")
        .and_then(|value| value.as_u64())
        .and_then(|status| u16::try_from(status).ok())
        .filter(|status| (100..=599).contains(status))
        .unwrap_or(0);
    // Отсутствующий или не-boolean флаг — ошибка протокола: безопаснее сообщить
    // о старом WebView2, чем выдать неизвестный статус за успешный ответ.
    let status_supported = value
        .get("statusSupported")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    Ok(DocumentRead {
        html,
        href,
        ready,
        token,
        status,
        status_supported,
    })
}

fn html_from_value(value: &serde_json::Value, limit: usize) -> Result<String, FetchError> {
    if value.is_null() {
        return Err(FetchError::TooLarge);
    }
    let html = value.as_str().unwrap_or_default();
    if html.len() > limit {
        return Err(FetchError::TooLarge);
    }
    Ok(html.to_string())
}

fn eval_json_timeout(
    window: &WebviewWindow,
    script: &str,
    timeout: Duration,
) -> Result<serde_json::Value, FetchError> {
    let (sender, receiver) = mpsc::channel();
    window
        .eval_with_callback(script, move |result| {
            let _ = sender.send(result);
        })
        .map_err(|_| FetchError::Network)?;
    let raw = receiver
        .recv_timeout(timeout)
        .map_err(|_| FetchError::Timeout)?;
    serde_json::from_str(&raw).map_err(|_| FetchError::Network)
}

fn is_web_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

fn looks_like_error_page(html: &str) -> bool {
    html.contains("id=\"main-frame-error\"") || html.contains("chrome-error://")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(raw: &str) -> Url {
        Url::parse(raw).unwrap()
    }

    fn tokens() -> DocumentTokens {
        DocumentTokens {
            previous_token: "previous".to_string(),
            new_token: "fresh".to_string(),
        }
    }

    fn document(html: &str, href: &Url, token: Option<&str>, status: u16) -> DocumentRead {
        DocumentRead {
            html: html.to_string(),
            href: href.clone(),
            ready: true,
            token: token.map(str::to_string),
            status,
            status_supported: true,
        }
    }

    #[test]
    fn failed_attach_recovery_closes_only_an_uncached_window() {
        for (cached, expected_closes) in [(true, 0), (false, 1)] {
            let network = NavigationEvents::default();
            let attempt_id = network.attachment.try_begin().unwrap().expect("попытка");
            assert!(network.attachment.begin_callback(attempt_id));
            network.attachment.finish(attempt_id, false);
            let closes = std::cell::Cell::new(0);

            recover_failed_attachment(&network, cached, || {
                closes.set(closes.get() + 1);
            });

            assert_eq!(closes.get(), expected_closes);
            assert_eq!(
                network.attachment.state(),
                crate::browser_network::AttachState::Idle
            );
            assert!(network.attachment.try_begin().unwrap().is_some());
        }
    }

    #[test]
    fn attach_timeout_during_callback_does_not_reset_or_close_the_window() {
        let network = NavigationEvents::default();
        let attempt_id = network.attachment.try_begin().unwrap().expect("попытка");
        assert!(network.attachment.begin_callback(attempt_id));
        let closes = std::cell::Cell::new(0);

        recover_failed_attachment(&network, false, || {
            closes.set(closes.get() + 1);
        });

        assert_eq!(closes.get(), 0);
        assert_eq!(
            network.attachment.state(),
            crate::browser_network::AttachState::Attaching
        );
        assert!(network.attachment.try_begin().is_err());
        assert!(!network.attachment.begin_callback(attempt_id));
        network.attachment.finish(attempt_id, true);
        assert_eq!(
            network.attachment.state(),
            crate::browser_network::AttachState::Attached
        );
        assert_eq!(network.attachment.try_begin().unwrap(), None);
    }

    #[test]
    fn read_page_is_replaced_by_blank_one() {
        // Пустая страница — та же, с которой окно создаётся: навигацию на неё окно
        // пропускает (схема about), а прежняя страница с рекламой выгружается.
        let blank = blank_url();
        assert_eq!(blank.as_str(), "about:blank");
        assert_eq!(blank.scheme(), "about");
        assert!(
            !is_web_url(&blank),
            "пустую страницу не принимаем за страницу сайта"
        );
    }

    #[test]
    fn snapshot_membership_rejects_blank_href_even_if_navigation_recorded_it() {
        let blank = blank_url();
        let snapshot = NavigationSnapshot {
            target: Some(url("https://modland.net/active")),
            current: Some(blank.clone()),
            final_url: Some(blank.clone()),
            navigation_started: true,
            navigation_completed: true,
            error: None,
            navigation_id: Some(1),
            generation: 2,
        };

        assert!(!href_belongs_to_snapshot(
            &blank,
            "<html><body>blank</body></html>",
            &snapshot
        ));
    }

    #[test]
    fn image_from_script_decodes_base64() {
        let value = serde_json::json!({"type": "image/png", "data": "iVBORw0KGgo="});
        let (kind, bytes) = image_from_script(&value, MAX_IMAGE_BYTES).unwrap().unwrap();
        assert_eq!(kind, "image/png");
        assert_eq!(bytes, b"\x89PNG\r\n\x1a\n");
        assert!(
            image_from_script(&serde_json::Value::Null, MAX_IMAGE_BYTES)
                .unwrap()
                .is_none()
        );
        let empty = serde_json::json!({"type": "image/png", "data": ""});
        assert!(
            image_from_script(&empty, MAX_IMAGE_BYTES)
                .unwrap()
                .is_none()
        );
        let broken = serde_json::json!({"type": "image/png", "data": "@@@"});
        assert!(image_from_script(&broken, MAX_IMAGE_BYTES).is_err());
    }

    #[test]
    fn image_payload_limit_is_enforced() {
        assert!(
            image_script().contains(&MAX_IMAGE_BYTES.to_string()),
            "в скрипт подставлен настоящий предел"
        );
        let bytes = b"\x89PNG\r\n\x1a\nx";
        let value = serde_json::json!({
            "type": "image/png",
            "data": BASE64.encode(bytes),
        });
        assert!(image_from_script(&value, bytes.len()).unwrap().is_some());
        assert!(
            image_from_script(&value, bytes.len() - 1)
                .unwrap()
                .is_none(),
            "картинка сверх предела не доходит до кеша"
        );
    }

    #[test]
    fn document_script_reads_final_main_navigation_status() {
        let script = document_script(MAX_HTML_BYTES);
        assert!(
            script.contains(
                "status: performance.getEntriesByType('navigation')[0]?.responseStatus || 0"
            ),
            "status берётся из финального navigation entry, а не из resource events"
        );
        assert!(
            script.contains(
                "statusSupported: typeof PerformanceResourceTiming !== 'undefined' && 'responseStatus' in PerformanceResourceTiming.prototype"
            ),
            "старый WebView2 явно сообщает об отсутствии responseStatus"
        );
    }

    #[test]
    fn html_limit_is_checked_before_and_after_the_script() {
        assert!(document_script(12).contains("> 12 ? null"));
        assert!(matches!(
            html_from_value(&serde_json::Value::Null, 12),
            Err(FetchError::TooLarge)
        ));
        assert_eq!(
            html_from_value(&serde_json::json!("abc"), 3).unwrap(),
            "abc"
        );
        assert!(matches!(
            html_from_value(&serde_json::json!("abcd"), 3),
            Err(FetchError::TooLarge)
        ));
    }

    #[test]
    fn only_http_and_https_are_web_urls() {
        for raw in ["https://modland.net/x", "http://example.org/a"] {
            assert!(is_web_url(&Url::parse(raw).unwrap()), "{raw}");
        }
        for raw in [
            "javascript:alert(1)",
            "file:///C:/Windows/System32/calc.exe",
            "data:text/html,hello",
        ] {
            assert!(!is_web_url(&Url::parse(raw).unwrap()), "{raw}");
        }
    }

    #[test]
    fn chrome_error_page_is_not_a_mod_page() {
        assert!(looks_like_error_page(
            "<html><body><div id=\"main-frame-error\">ERR_NAME_NOT_RESOLVED</div></body></html>"
        ));
        assert!(looks_like_error_page(
            "<html><body>chrome-error://chromewebdata/</body></html>"
        ));
        assert!(!looks_like_error_page(
            "<html><body>Toyota Sienna</body></html>"
        ));
    }

    #[test]
    fn document_parser_reads_html_href_ready_token_and_status_together() {
        let value = serde_json::json!({
            "html": "<html>page</html>",
            "href": "https://cdn.example.org/mod",
            "ready": true,
            "token": "fresh",
            "status": 403,
            "statusSupported": true
        });
        let document = document_from_value(&value, MAX_HTML_BYTES).unwrap();
        assert_eq!(document.html, "<html>page</html>");
        assert_eq!(document.href.as_str(), "https://cdn.example.org/mod");
        assert!(document.ready);
        assert_eq!(document.token.as_deref(), Some("fresh"));
        assert_eq!(document.status, 403);
        assert!(document.status_supported);

        let oversized = serde_json::json!({
            "html": null,
            "href": "https://cdn.example.org/mod",
            "ready": true,
            "token": "fresh",
            "status": 0
        });
        assert!(matches!(
            document_from_value(&oversized, MAX_HTML_BYTES),
            Err(FetchError::TooLarge)
        ));
    }

    #[test]
    fn unavailable_or_invalid_navigation_status_is_zero() {
        for value in [
            serde_json::json!({
                "html": "<html>page</html>",
                "href": "https://cdn.example.org/mod",
                "ready": true
            }),
            serde_json::json!({
                "html": "<html>page</html>",
                "href": "https://cdn.example.org/mod",
                "ready": true,
                "status": null
            }),
            serde_json::json!({
                "html": "<html>page</html>",
                "href": "https://cdn.example.org/mod",
                "ready": true,
                "status": -1
            }),
            serde_json::json!({
                "html": "<html>page</html>",
                "href": "https://cdn.example.org/mod",
                "ready": true,
                "status": 700
            }),
        ] {
            assert_eq!(
                document_from_value(&value, MAX_HTML_BYTES).unwrap().status,
                0
            );
        }
    }

    #[test]
    fn iframe_and_resource_statuses_do_not_replace_the_document_status() {
        let value = serde_json::json!({
            "html": "<html><iframe src=\"/frame\"></iframe>page</html>",
            "href": "https://cdn.example.org/mod",
            "ready": true,
            "token": "fresh",
            "status": 403,
            "iframeStatus": 200,
            "resourceStatus": 200
        });

        assert_eq!(
            document_from_value(&value, MAX_HTML_BYTES).unwrap().status,
            403
        );
    }

    #[test]
    fn cross_host_redirect_document_matches_the_active_navigation() {
        let events = NavigationEvents::default();
        let target = url("https://modland.net/mod");
        let redirected = url("https://cdn.example.org/mod");
        events.begin(&target);
        events.navigation_started(target.as_str(), 40);
        events.source_changed(redirected.as_str());
        events.navigation_completed(40, true, None);
        let document = DocumentRead {
            html: "<html>redirected</html>".to_string(),
            href: redirected.clone(),
            ready: true,
            token: Some("fresh".to_string()),
            status: 200,
            status_supported: true,
        };

        let loaded = read_document_with(
            || Ok(document.clone()),
            &tokens(),
            &events,
            &AtomicBool::new(false),
            Duration::from_secs(1),
        )
        .unwrap();

        assert_eq!(loaded.document.href, redirected);
        assert_eq!(loaded.snapshot.navigation_id, Some(40));
    }

    #[test]
    fn document_read_retries_instead_of_mixing_a_changed_navigation() {
        let events = NavigationEvents::default();
        let old = url("https://modland.net/old");
        let new = url("https://modland.net/new");
        events.begin(&old);
        events.navigation_started(old.as_str(), 41);
        let writer = events.clone();
        let mut reads = 0;

        let loaded = read_document_with(
            || {
                reads += 1;
                if reads == 1 {
                    writer.begin(&new);
                    writer.navigation_started(new.as_str(), 42);
                    Ok(DocumentRead {
                        html: "<html>old</html>".to_string(),
                        href: old.clone(),
                        ready: true,
                        token: Some("fresh".to_string()),
                        status: 200,
                        status_supported: true,
                    })
                } else {
                    writer.navigation_completed(42, true, None);
                    Ok(DocumentRead {
                        html: "<html>new</html>".to_string(),
                        href: new.clone(),
                        ready: true,
                        token: Some("fresh".to_string()),
                        status: 200,
                        status_supported: true,
                    })
                }
            },
            &tokens(),
            &events,
            &AtomicBool::new(false),
            Duration::from_secs(1),
        )
        .unwrap();

        assert_eq!(reads, 2);
        assert_eq!(loaded.document.html, "<html>new</html>");
        assert_eq!(loaded.document.href, new);
        assert_eq!(loaded.snapshot.navigation_id, Some(42));
    }

    #[test]
    fn document_read_retries_a_transient_eval_error() {
        let events = NavigationEvents::default();
        let target = url("https://modland.net/transient");
        events.begin(&target);
        events.navigation_started(target.as_str(), 45);
        events.navigation_completed(45, true, None);
        let mut reads = 0;

        let loaded = read_document_with(
            || {
                reads += 1;
                if reads == 1 {
                    Err(FetchError::Network)
                } else {
                    Ok(DocumentRead {
                        html: "<html>page</html>".to_string(),
                        href: target.clone(),
                        ready: true,
                        token: Some("fresh".to_string()),
                        status: 200,
                        status_supported: true,
                    })
                }
            },
            &tokens(),
            &events,
            &AtomicBool::new(false),
            Duration::from_secs(1),
        )
        .unwrap();

        assert_eq!(reads, 2);
        assert_eq!(loaded.document.html, "<html>page</html>");
    }

    #[test]
    fn document_read_requires_the_current_document_token() {
        let events = NavigationEvents::default();
        let target = url("https://modland.net/token");
        events.begin(&target);
        events.navigation_started(target.as_str(), 43);
        events.navigation_completed(43, true, None);
        let mut reads = 0;

        let loaded = read_document_with(
            || {
                reads += 1;
                Ok(DocumentRead {
                    html: "<html>page</html>".to_string(),
                    href: target.clone(),
                    ready: true,
                    token: Some(if reads == 1 { "stale" } else { "fresh" }.to_string()),
                    status: 200,
                    status_supported: true,
                })
            },
            &tokens(),
            &events,
            &AtomicBool::new(false),
            Duration::from_secs(1),
        )
        .unwrap();

        assert_eq!(reads, 2);
        assert_eq!(loaded.document.token.as_deref(), Some("fresh"));
        assert_eq!(loaded.snapshot.navigation_id, Some(43));
    }

    #[test]
    fn document_marker_script_requires_successful_completion() {
        let previous_script = document_marker_script("previous");
        assert!(previous_script.contains("data-bmm-fetch"));
        assert!(previous_script.contains("previous"));
        assert!(
            previous_script.contains(", true) : false"),
            "callback получает JSON-значение даже при успешной установке метки"
        );

        let target = url("https://modland.net/marker");
        let events = NavigationEvents::default();
        events.begin(&target);
        events.navigation_started(target.as_str(), 48);
        assert_eq!(
            completed_document_marker_script(&events.snapshot(), "fresh"),
            None
        );

        events.navigation_completed(48, false, Some("WebView2 error 13".to_string()));
        assert_eq!(
            completed_document_marker_script(&events.snapshot(), "fresh"),
            None
        );

        let successful = NavigationEvents::default();
        successful.begin(&target);
        successful.navigation_started(target.as_str(), 49);
        successful.navigation_completed(49, true, None);
        let script = completed_document_marker_script(&successful.snapshot(), "fresh").unwrap();
        assert!(script.contains("data-bmm-fetch"));
        assert!(script.contains("fresh"));
    }

    #[test]
    fn failed_same_url_navigation_rejects_previous_dom_then_accepts_new_403() {
        let events = NavigationEvents::default();
        let target = url("https://modland.net/same-url-old-dom");
        events.begin(&target);
        events.navigation_started(target.as_str(), 46);
        events.navigation_completed(46, false, Some("WebView2 error 10".to_string()));
        let tokens = tokens();
        let mut reads = 0;

        let loaded = read_document_with(
            || {
                reads += 1;
                if reads == 1 {
                    Ok(document(
                        "<html><body>old document</body></html>",
                        &target,
                        Some(&tokens.previous_token),
                        403,
                    ))
                } else {
                    Ok(document(
                        "<html><body>new Forbidden</body></html>",
                        &target,
                        None,
                        403,
                    ))
                }
            },
            &tokens,
            &events,
            &AtomicBool::new(false),
            Duration::from_millis(250),
        )
        .unwrap();

        assert_eq!(reads, 2, "старый DOM не принимается как новый 403");
        assert_eq!(
            loaded.document.html,
            "<html><body>new Forbidden</body></html>"
        );
        assert_eq!(loaded.document.status, 403);
    }

    #[test]
    fn late_about_blank_dom_is_not_accepted() {
        let events = NavigationEvents::default();
        let target = url("https://modland.net/active");
        events.begin(&target);
        events.navigation_started(target.as_str(), 54);
        events.source_changed(target.as_str());
        events.navigation_completed(54, true, None);
        events.navigation_started("about:blank", 55);
        events.source_changed("about:blank");
        events.navigation_completed(55, true, None);
        let blank = blank_url();

        let result = read_document_with(
            || {
                Ok(document(
                    "<html><body>blank</body></html>",
                    &blank,
                    Some("fresh"),
                    200,
                ))
            },
            &tokens(),
            &events,
            &AtomicBool::new(false),
            Duration::from_millis(40),
        );

        assert!(matches!(
            result,
            Err(FetchError::Unreachable(bmm_sources::reach::Reach::Stalled))
        ));
    }

    #[test]
    fn failed_navigation_rejects_previous_dom_then_accepts_new_browser_error() {
        let events = NavigationEvents::default();
        let target = url("https://modland.net/old-error-dom");
        events.begin(&target);
        events.navigation_started(target.as_str(), 52);
        events.navigation_completed(52, false, Some("WebView2 error 13".to_string()));
        let tokens = tokens();
        let error_html = "<html><div id=\"main-frame-error\">ERR_NAME_NOT_RESOLVED</div></html>";
        let mut reads = 0;

        let loaded = read_document_with(
            || {
                reads += 1;
                let token = (reads == 1).then_some(tokens.previous_token.as_str());
                Ok(document(error_html, &target, token, 0))
            },
            &tokens,
            &events,
            &AtomicBool::new(false),
            Duration::from_millis(250),
        )
        .unwrap();

        assert_eq!(reads, 2, "старый error DOM не принимается за новый");
        assert_eq!(loaded.document.html, error_html);
        assert_eq!(loaded.document.token, None);
    }

    #[test]
    fn chrome_error_href_is_accepted_for_the_failed_navigation() {
        let events = NavigationEvents::default();
        let target = url("https://does-not-exist.invalid/mod");
        let error_href = url("chrome-error://chromewebdata/");
        let error_html = "<html><head><title>does-not-exist.invalid</title></head><body><div id=\"main-frame-error\"><div class=\"error-code\">ERR_NAME_NOT_RESOLVED</div><p>DNS address not found</p></div></body></html>";
        events.begin(&target);
        events.navigation_started(target.as_str(), 53);
        events.navigation_completed(53, false, Some("WebView2 error 13".to_string()));
        let document = document(error_html, &error_href, None, 0);

        let loaded = read_document_with(
            || Ok(document.clone()),
            &tokens(),
            &events,
            &AtomicBool::new(false),
            Duration::from_millis(120),
        )
        .unwrap();

        assert_eq!(loaded.document.href, error_href);
        assert_eq!(loaded.document.status, 0);
        assert!(loaded.document.ready);
        assert!(same_navigation(&loaded.snapshot, &events.snapshot()));
        assert!(matches!(
            BrowserPages::page_response(loaded.document, loaded.snapshot),
            Err(FetchError::Unreachable(
                bmm_sources::reach::Reach::NoAddress
            ))
        ));
    }

    #[test]
    fn known_http_error_document_is_accepted_without_a_fresh_token() {
        let events = NavigationEvents::default();
        let target = url("https://modland.net/forbidden");
        events.begin(&target);
        events.navigation_started(target.as_str(), 47);
        events.navigation_completed(47, false, Some("WebView2 error 10".to_string()));
        let document = DocumentRead {
            html: "<html><body>Forbidden</body></html>".to_string(),
            href: target.clone(),
            ready: true,
            token: None,
            status: 403,
            status_supported: true,
        };

        let loaded = read_document_with(
            || Ok(document.clone()),
            &tokens(),
            &events,
            &AtomicBool::new(false),
            Duration::from_millis(40),
        )
        .unwrap();

        assert_eq!(loaded.document.html, document.html);
        assert_eq!(loaded.document.status, 403);
    }

    #[test]
    fn navigation_retry_stops_at_the_shared_operation_deadline() {
        let events = NavigationEvents::default();
        let target = url("https://modland.net/restarting");
        let deadline = Instant::now() + Duration::from_millis(250);
        let mut waits = 0usize;
        let mut attempts = 0usize;
        let started = Instant::now();

        let result: Result<(), FetchError> = retry_navigation(
            deadline,
            |operation_deadline| {
                remaining(operation_deadline)?;
                waits += 1;
                let navigation_id = 50 + waits as u64;
                events.begin(&target);
                events.navigation_started(target.as_str(), navigation_id);
                Ok(empty_loaded_document(events.snapshot(), &target))
            },
            |_| {
                std::thread::sleep(Duration::from_millis(5).min(remaining(deadline)?));
                attempts += 1;
                let navigation_id = 100 + attempts as u64;
                events.begin(&target);
                events.navigation_started(target.as_str(), navigation_id);
                Ok(None)
            },
        );

        assert!(matches!(
            result,
            Err(FetchError::Unreachable(bmm_sources::reach::Reach::Stalled))
        ));
        assert!(
            waits > 1,
            "несколько смен navigation не должны быть бесконечными"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn completion_wait_stops_at_the_operation_deadline() {
        let events = NavigationEvents::default();
        let target = url("https://modland.net/no-completion");
        events.begin(&target);
        events.navigation_started(target.as_str(), 51);
        let deadline = Instant::now() + Duration::from_millis(40);
        let started = Instant::now();

        let result = wait_for_navigation_completion_until(
            &events,
            &AtomicBool::new(false),
            Duration::from_secs(1),
            deadline,
        );

        assert!(matches!(
            result,
            Err(FetchError::Unreachable(bmm_sources::reach::Reach::Stalled))
        ));
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn non_html_image_completion_does_not_wait_for_html_status() {
        let events = NavigationEvents::default();
        let target = url("https://modland.net/preview.png");
        events.begin(&target);
        events.navigation_started(target.as_str(), 44);
        events.navigation_completed(44, true, None);
        let started = Instant::now();

        let snapshot = wait_for_navigation_completion(
            &events,
            &AtomicBool::new(false),
            Duration::from_secs(1),
        )
        .unwrap();

        assert!(snapshot.navigation_completed);
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn page_response_preserves_document_status_over_failed_navigation() {
        for status in [403u16, 404, 410, 503] {
            let events = NavigationEvents::default();
            let final_url = url("https://modland.net/blocked");
            events.begin(&final_url);
            events.navigation_started(final_url.as_str(), 4);
            events.source_changed(final_url.as_str());
            events.navigation_completed(4, false, Some("WebView2 error 10".to_string()));

            for html in ["", "<html><body>Site error</body></html>"] {
                let document = DocumentRead {
                    html: html.to_string(),
                    href: final_url.clone(),
                    ready: true,
                    token: None,
                    status,
                    status_supported: true,
                };
                let response = BrowserPages::page_response(document, events.snapshot())
                    .unwrap_or_else(|error| panic!("HTTP {status} потерян: {error:?}"));
                assert_eq!(response.status, status);
                assert_eq!(response.text, html);
                assert_eq!(response.final_url, final_url);
            }
        }
    }

    #[test]
    fn redirect_back_to_the_original_url_preserves_the_final_status() {
        let events = NavigationEvents::default();
        let original = url("https://modland.net/mod");
        let redirected = url("https://cdn.example.org/mod");
        events.begin(&original);
        events.navigation_started(original.as_str(), 60);
        events.source_changed(redirected.as_str());
        events.source_changed(original.as_str());
        events.navigation_completed(60, false, Some("WebView2 error 10".to_string()));
        let document = DocumentRead {
            html: "<html><body>Forbidden</body></html>".to_string(),
            href: original.clone(),
            ready: true,
            token: None,
            status: 403,
            status_supported: true,
        };

        let response = BrowserPages::page_response(document, events.snapshot()).unwrap();

        assert_eq!(response.status, 403);
        assert_eq!(response.final_url, original);
    }

    #[test]
    fn page_response_rejects_unsupported_response_status() {
        for status in [0, 200] {
            let value = serde_json::json!({
                "html": "<html><body>BMW E34</body></html>",
                "href": "https://modhub.us/mod",
                "ready": true,
                "token": "fresh",
                "status": status,
                "statusSupported": false
            });
            let document = document_from_value(&value, MAX_HTML_BYTES).unwrap();

            let error = BrowserPages::page_response(document, NavigationSnapshot::default())
                .expect_err("unsupported responseStatus не должен возвращать HTTP-ответ");

            match error {
                FetchError::Message(message) => {
                    assert!(message.contains("Обновите"), "{message}");
                    assert!(
                        message.contains("Microsoft Edge WebView2 Runtime"),
                        "{message}"
                    );
                }
                other => panic!("неожиданная ошибка: {other:?}"),
            }
        }
    }

    #[test]
    fn page_response_uses_zero_for_an_unknown_status() {
        let events = NavigationEvents::default();
        let final_url = url("https://modhub.us/mod");
        events.begin(&final_url);
        events.navigation_started(final_url.as_str(), 2);
        events.source_changed(final_url.as_str());
        let document = DocumentRead {
            html: "<html><body>BMW E34</body></html>".to_string(),
            href: final_url.clone(),
            ready: true,
            token: Some("fresh".to_string()),
            status: 0,
            status_supported: true,
        };

        let response = BrowserPages::page_response(document, events.snapshot()).unwrap();

        assert_eq!(response.status, 0, "неизвестный код не подменяется 200");
        assert_eq!(response.final_url, final_url);
    }

    #[test]
    fn page_response_reports_a_browser_error_without_html() {
        let events = NavigationEvents::default();
        let final_url = url("https://modland.net/unreachable");
        events.begin(&final_url);
        events.navigation_started(final_url.as_str(), 3);
        events.navigation_completed(3, false, Some("WebView2 error 13".to_string()));
        let document = DocumentRead {
            html: String::new(),
            href: final_url.clone(),
            ready: true,
            token: None,
            status: 0,
            status_supported: true,
        };

        let error = BrowserPages::page_response(document, events.snapshot())
            .expect_err("ошибка браузера без HTML — не успешная страница");
        match error {
            FetchError::Message(message) => assert!(message.contains("WebView2 error 13")),
            other => panic!("неожиданная ошибка: {other:?}"),
        }
    }
}

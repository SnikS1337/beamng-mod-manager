# Сборка и проверки

Приложение: Rust + Tauri 2 + SvelteKit 3 (SPA) + Svelte 5 + Tailwind CSS 4.

## Что нужно

- Windows 10/11 с Microsoft Edge WebView2 Runtime (обычно уже есть; при отсутствии
  установить отдельно — программа покажет ссылку при запуске);
- Node.js 24 (SvelteKit 3 требует минимум 22.17);
- Rust 1.95+ с target `x86_64-pc-windows-msvc`;
- Visual Studio Build Tools 2022: workload «C++ build tools» и Windows SDK.

TypeScript остаётся 6.0.x: svelte-check пока не поддерживает TypeScript 7.
`components.json` ссылается на старый алиас `$lib`; готовые shadcn-svelte-компоненты
лежат в `src/lib/components/ui` и собираются без CLI. Новые компоненты через CLI
добавлять после проверки, что он понимает SvelteKit 3 (конфиг в `vite.config.js`,
импорты `#lib/…`). Dependabot (`.github/dependabot.yml`) раз в неделю проверяет
npm, Cargo и GitHub Actions; PR идут в `main`.

## Обычная сборка (x64)

```bash
npm ci
npm run check
npm test
npm run build

cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets

npm run tauri dev
npm run tauri build -- --no-bundle
```

`tauri build` кладёт exe в `target/release/BeamModManager.exe`, с `--debug` — в
`target/debug/BeamModManager.exe` (интерфейс встроен, дев-сервер не нужен). Установщик
не используется: выпуск — один portable `.exe`; рядом в релизе отдельно лежит
`latest.json` с `format: "exe"` (по нему программа узнаёт о новой версии). Сколько
тестов сейчас — в [STATUS](STATUS.md).

## Типы для интерфейса

DTO команд описаны в Rust; TypeScript-типы для окна генерируются из них в
`src/lib/ipc/generated.ts`:

```bash
UPDATE_TS=1 cargo test -p bmm-desktop export_ts_types
```

Без `UPDATE_TS` этот тест проверяет, что `generated.ts` не отстал от Rust. Строковые
значения (`kind`, `status`, `phase`…) лежат в `src/lib/ipc/unions.ts` и сверяются
тестами. Тест `every_window_call_reaches_a_command_with_the_same_arguments` следит,
чтобы каждый `invoke()` окна попадал в зарегистрированную команду с теми же
аргументами.

## Фикстуры сайтов

Обычный CI работает только с сохранёнными страницами. Ручная live-проверка ленты и первой карточки каждого сайта:

```bash
cargo test -p bmm-sources live_site_layouts -- --ignored --nocapture
```

Чтобы сохранить новые датированные fixtures после успешного парсинга:

```bash
UPDATE_SITE_FIXTURES=1 cargo test -p bmm-sources live_site_layouts -- --ignored --nocapture
```

Старые fixtures не удаляются. Ответ `403` от Cloudflare помечается как ограничение доступа и не считается регрессом; для такого сайта страницу можно сохранить вручную в браузере по правилам `fixtures/README.md`.

## Benchmark и quality gate поиска

Fixture-first benchmark использует `fixtures/search/cases.json` и сохранённые
реальные search/list/detail HTML. Обычный gate входит в `cargo test` и проверяет
качество поиска без сети:

```bash
cargo test -p bmm-sources fixture_search_quality_gate -- --nocapture
```

Текущие пороги: P@10 = 1.0, recall групп = 1.0, MRR = 1.0, ложных склеек = 0,
привязка страницы = 1.0, готовность detail = 1.0. URL recall — только диагностика:
`newest_only` намеренно оставляет одну самую свежую карточку версии. Duplicate
recall тоже диагностический: сопоставление дублей намеренно консервативное.

Ручные метрики и baseline report остаются ignored и не заменяют gate:

```bash
cargo test -p bmm-sources search_benchmark -- --ignored --nocapture
cargo test -p bmm-sources search_benchmark_baseline_report -- --ignored --nocapture
```

## Если хост ARM64

Если Rust установлен как `aarch64-pc-windows-msvc`, а MSVC ARM64-тулсета нет,
собирайте x64 — он же релизный:

```bash
rustup toolchain install stable-x86_64-pc-windows-msvc --force-non-host --profile minimal
rustup component add rustfmt clippy --toolchain stable-x86_64-pc-windows-msvc
```

Запускайте команды из окружения MSVC x64. Можно через временный `.bat`:

```bat
@echo off
set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvarsall.bat" amd64 >nul
if errorlevel 1 exit /b 1
cargo +stable-x86_64-pc-windows-msvc %*
```

Для Tauri добавьте `set RUSTUP_TOOLCHAIN=stable-x86_64-pc-windows-msvc` и запускайте
`npm run tauri build -- --no-bundle --debug`, иначе Tauri возьмёт ARM64-хост.

## Почему имена крейтов без «update», «install», «setup»

Windows UAC считает exe с таким словом в имени установщиком и требует повышение
(ошибка 740). Поэтому крейты называются `bmm-app-release`, `bmm-packs`,
`bmm-checks`, а команды и тексты могут оставаться про обновления и установку.

## CI

`.github/workflows/ci.yml` — на каждый push и PR, `windows-2025`, x64: `npm ci`,
`svelte-check`, Vitest, сборка фронтенда, `cargo fmt`, `clippy -D warnings`,
`cargo test --all-targets` и доктесты (всё с `--locked`), `cargo check` на
минимальной версии Rust из `rust-version`. Полная release-сборка exe (с LTO, долгая) идёт на каждом push в `main`
и при ручном запуске (`workflow_dispatch`); в рабочих ветках её нет, чтобы CI был
быстрым. Готовый exe из `main` лежит в артефактах запуска.

Основная ветка — `main`; выпуск выполняется из `main` после зелёного CI.

## Подводные камни Windows

- Регистр в именах файлов не различается: `foo.svelte.ts` и `Foo.svelte` в одной папке
  для Vite — один файл. Тест `src/lib/shell/fileNames.test.ts` ловит такие пары.
- Git на Windows отдаёт файлы с CRLF: тесты, читающие исходники, заменяют `\r\n`.
- Уведомления Windows у переносной программы приходят от имени PowerShell — поэтому
  программа ими не пользуется (см. [DECISIONS](DECISIONS.md)).

## Демо в браузере

`npm run dev` показывает интерфейс без Rust: данные — заглушки из `src/lib/ipc/*.ts`
(5000 модов, находки обновлений, ответы сайтов по очереди). Демо должна вести себя
как программа (например, отменённое удаление возвращает карточку на её место, у
модов с обновлением есть страница), иначе проверка в браузере вводит в заблуждение.
Окно загрузки, панель задач и игра в демо недоступны.

## Релиз и обновление программы

`.github/workflows/release.yml` запускается только на тег `v*`, и тег должен стоять
на коммите из `main`. Перед тегом версия должна совпадать в `Cargo.toml`,
`package.json` и `src-tauri/tauri.conf.json`; workflow проверяет это и падает при
расхождении. Он же требует непустой раздел `## <версия>` в `CHANGES.md` и собирает с `--locked`.
Тесты и прочие проверки здесь не повторяются: публикация ждёт, пока на этом коммите
пройдёт CI (`ci.yml`), и без его успеха выпуск не выходит. Право писать в
репозиторий есть только у отдельного шага публикации.

Сборка публикует `BeamModManager-<версия>.exe`, считает SHA-256, пишет `latest.json`
с `format: "exe"` и создаёт GitHub Release. Приложение читает
`releases/latest/download/latest.json`, проверяет размер и хеш самого EXE и после
кнопки «Перезапустить» заменяет программу через отдельный процесс `--install-update`
с откатом. Старые ZIP-манифесты и распаковка остаются поддержаны для совместимости.

Порядок выпуска:

1. Перенести строки из «Не выпущено» в новый раздел `## <версия>` в `CHANGES.md`.
2. Поднять версию в `Cargo.toml`, `package.json` и `src-tauri/tauri.conf.json`
   (и `Cargo.lock` — `cargo check` обновит).
3. Дождаться зелёного CI на коммите `main` и поставить на него тег `v<версия>`. Выпуск — только по решению владельца проекта.

Если выпуск меняет способ проверки или установки обновления, проверьте обновление со
старой версии на новую до тега: 1.0.4 не смогла принять 1.0.5 сама.

## Значок

Исходники лежат в `design/icon`: `python3 tools/icon/make_icon.py` перерисовывает SVG и
PNG-размеры (нужны Playwright с Chromium и Pillow). Набор для приложения в
`src-tauri/icons` (ICO, ICNS, PNG и значки Store) собирается из крупного исходника:

```bash
npm run tauri icon -- design/icon/app-large.svg
```

Файлы в `src-tauri/icons` вручную не правим — при следующей сборке значка они заменятся.

## Данные при проверках

Приложение использует `%LOCALAPPDATA%\BeamModManager` (тот же каталог, что старая
версия). Тесты пишут только во временные каталоги. Для ручной проверки удобна
отдельная копия папки модов; чистый профиль программы — запуск exe с
`LOCALAPPDATA`, указывающим на пустую папку. Папка `.dev/` в корне исключена из git
(локальные скрипты, журналы, патчи).

Для сбора сведений о BeamNG на другой машине есть `tools/windows/collect-beamng-info.ps1`:
он только читает файлы игры и складывает zip на рабочем столе.

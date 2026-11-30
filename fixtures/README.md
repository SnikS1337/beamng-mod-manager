# Фикстуры

Сохранённые HTML-страницы сайтов для тестов Rust-адаптеров. Папка на источник:
`modland/`, `modhub/`, `modsgaming/`, `modsfire/` (страницы файлов), `stmods/`,
`beamng/` (официальный репозиторий). `search/` — `cases.json` с независимыми qrels
и реальные search/list/detail HTML для fixture-first benchmark. `game/` —
`db-5mods-0.39.4.json`, `db-5mods-bmw-off-0.39.4.json`, `db-empty-0.39.4.json` и
`startup-0.39.4.ini` настоящей игры 0.39.4 (тесты чтения и правки `db.json`),
`update/` — `latest-0.1.30.json`, старый ZIP-манифест без поля `format` для проверки
совместимости.

- `*-real.html` — настоящие страницы, сохранённые вручную с 2026-10-13. Скрипты, стили и служебные поля (IP,
  CSRF-токены) вырезаны; тест проверяет, что их там нет.
- `*-live-YYYY-MM-DD.html` — свежие снимки из ручного live-smoke. Они проходят те же проверки очистки и парсинга.
- Остальные (`list-page.html`, `mod-free.html` и др.) — упрощённые образцы, собранные до появления настоящих
  страниц. Их оставляют для старых тестов.

Правила:

- Новую страницу сохраняем целиком, вырезаем только скрипты, стили и служебные поля; дату и источник
  записываем в комментарий к тесту или в этот README.
- Страницы нужны только для тестов парсера: это сохранённые публичные страницы сайтов, программа их только читает.
- Когда сайт меняет вёрстку, добавляем новую версию страницы и обновляем тесты, старую не удаляем.

## Benchmark поиска

`fixtures/search/cases.json` содержит независимые qrels; поиск проверяется на них
и сохранённых реальных search/list/detail HTML. Обычный gate входит в `cargo test`:

```bash
cargo test -p bmm-sources fixture_search_quality_gate -- --nocapture
```

Ручные метрики и baseline report остаются ignored:

```bash
cargo test -p bmm-sources search_benchmark -- --ignored --nocapture
cargo test -p bmm-sources search_benchmark_baseline_report -- --ignored --nocapture
```

Текущий gate: P@10 = 1.0, recall групп = 1.0, MRR = 1.0, ложных склеек = 0,
привязка страницы = 1.0, готовность detail = 1.0. URL recall диагностический
из-за `newest_only`, duplicate recall — из-за консервативного сопоставления.

Живая проверка и сохранение свежих снимков:

```bash
cargo test -p bmm-sources live_site_layouts -- --ignored --nocapture
UPDATE_SITE_FIXTURES=1 cargo test -p bmm-sources live_site_layouts -- --ignored --nocapture
```

`403` от Cloudflare помечается как ограничение доступа и не сохраняется как fixture.

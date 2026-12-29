# Консолидированная приёмка Workspace

Работа объединяет ранее подготовленные изменения Draft PR #23 с Issues #20,
#21, #24 и #25. База: `main` 9ff6aa49f447548452a5a6aa7b7ff0206f3d8c07,
исходный PR HEAD 02c616158323795a5ea4537e1d3bfdfaff2a291e.

| Issue | Реализовано | Статус приёмки |
|---|---|---|
| #20 | Linux-specific signed manifest/product roles, блокировка встроенного Windows-updater при Linux mutation, безопасная ZIP-проверка, ручной workflow сборки подписанного/TEST пакета, quota helper, systemd/NGINX и инструкции миграции, резервного копирования и rollback. | Локальные тесты и статические проверки. CTL #30 остаётся OPEN: vendored workspacectl и pin отсутствуют. Реальный релиз и ALX-3 deployment не проверялись. |
| #21 | Module Node.js 24.23.0, Playwright 1.64.1 с зависимостью nodejs, проверенные Node hashes, SHA-256 для всех шести официальных Chromium/headless/FFmpeg архивов, checksum перед распаковкой, ограниченные загрузки и cache key. RU/EN каталог, офлайн сценарий. | Cargo unit + рендер рецепта. Реальный Docker startup/browser/ALX-3 остаётся NOT VERIFIED. Внутренний Chromium sandbox для недоверенного контента не подтверждён в UID 0 runtime. |
| #24 | Durable build ID/owner scope, статусы ожидания/сборки/экспорта/готовности/ошибки/reuse, безопасная ограниченная проекция реальных stdout/stderr, MCP status/log pagination, RU/EN панель. | Локальный OAuth/MCP E2E и браузерные synthetic views. Реальная первая сборка BuildKit на ALX-3 не запускалась. |
| #25 | Постоянный NPM cache, общий CAS verified public npm/crate/wheel, per-workspace native hydration, integrity и canonical URL allowlist, авторизация, bounded TTL/quota/cleanup preview, durable audit, восстановление corrupt/orphan, UI RU/EN. | Rust tests, два независимых native offline проекта; synthetic Chromium. Live download/Docker/ALX-3/private shared cache не проверялись; приватные зависимости намеренно остаются scoped. |

## Полный объединённый локальный gate (Linux)

- `cargo fmt --all -- --check`: PASS.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: PASS.
- `cargo test --workspace --locked -- --test-threads=2`: **342 passed / 0 failed / 9 ignored**.
  Один игнорируемый локальный протокольный тест затем запущен отдельно:
  `cargo test --locked -p workspace-server --test mcp_e2e -- --ignored --test-threads=1`: **1/1 PASS**, оставшиеся 8 требуют dedicated runtime.
- Web typecheck, production build: PASS; **16/16** web tests.
- `python3 scripts/test-linux-deployment.py`: **3/3**; `bash -n scripts/build-linux-release.sh`: PASS.
- `python3 scripts/test-hydrate-dependency-cache.py`: offline npm ci / Cargo locked offline / pip no-index require-hashes в двух независимых project roots: PASS.
- Официальные Node.js SHA-256 совпали с SHASUMS256.txt, браузерные архивы прочитаны по полным официальным HTTPS URL и сверены с закреплёнными хешами.
- Пакеты build diagnostics и dependency cache независимо проверены в Chromium на синтетических API-данных (без production credentials); реальные Docker/ALX-3 не проверялись.

Подробнее: [Linux deployment](LINUX_DEPLOYMENT.md), [MCP](MCP.md),
[Dependency cache](DEPENDENCY_CACHE.md), [Quality](QUALITY.md).

Hosted CI, merge, выпуск релиза, изменение CTL, production, реальные OAuth провайдеры
и deploy не выполнялись. Issues оставлены открытыми для принятия владельцем.

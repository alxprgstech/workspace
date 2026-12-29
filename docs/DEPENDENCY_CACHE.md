# Общий кеш зависимостей (#25)

По умолчанию сервер выделяет до 5 ГиБ и 10000 публичных записей в
`<storage.data_dir>/dependency-cache`. Секция `[dependency_cache]` в
config.example.toml задаёт max_mib, max_entries, ttl_seconds; изменение лимита
требует перезагрузки конфигурации сервера. Настраивайте лимит с запасом на
основной системный диск и staging runtime. Свободное место ОС не резервируется.

CAS хранит SHA-256 именованные файлы, метаданные включают отдельную точную
экосистему, имя, версию, URL, integrity и платформу. Npm и Cargo архивы
platform=any (исходники); wheel — точный тег файла, например py3-none-any.
Допускаются только HTTPS canonical registry.npmjs.org, static.crates.io и
files.pythonhosted.org, также разрешённые `network.allowlist`. Нет произвольных
URL, токенов, redirect или публичного доступа к приватной области. Существующий
HTTPS downloader проверяет публичные адреса DNS и закрепляет соединение.
network=none не меняется: скачивание совершает сервер, контейнеру передаётся
только проверенный файл через scoped staging и helper, с проверкой SHA перед
атомарной публикацией файла. Путь назначения относителен Workspace.

## Инструменты

- MCP `dependency_cache_stats`, `dependency_cache_list`, `dependency_cache_check`
  требуют workspace:read. Check проверяет фактические bytes/integrity.
- `dependency_cache_prepare` требует files:import, workspace_id, path и
  объект package: ecosystem, name, version, url, integrity, platform.
  Задавайте integrity только из lockfile или доверенных метаданных:
  `sha256:<lowercase hex>`, для npm также `sha512-<base64 SRI>`.
- Например pkg npm, version 1.2.3, URL
  https://registry.npmjs.org/pkg/-/pkg-1.2.3.tgz, platform any.
  Файл сохраняется под выбранным фиксированным путём и не распаковывается.
  Existing url_import/file_import без integrity остаются прежними частными
  импортами и намеренно НЕ наполняют общий кеш.
- UI «Кеш зависимостей» показывает публичные записи, реальное число
  попаданий/загрузок, сохранённый объём передачи, сортировку/поиск/страницы.
  Запись означает проверенный архив на момент последнего импорта, а не
  установленный пакет. Для общей очистки требуется администратор и
  same-origin/CSRF сессия; preview fingerprint связывает выбранные записи,
  сумму освобождения и пользователя, изменение состояния требует новый preview.
  Активная операция блокирует GC. Приватные файлы, node_modules, target, venv
  и Cargo/pip/npm writable caches не входят в общий индекс и не удаляются.

HTTP: /api/v1/dependency-cache (GET stats), /packages (GET filters),
/check и /prepare (POST), /cleanup (POST preview/confirm, admin only).
Для prepare в HTTP JSON используйте те же поля, что в MCP.

## Настоящее offline наполнение

Скачайте архивы всех зависимостей согласно lockfile через prepare. Сохраните
в отдельную папку, соберите локальный JSON-манифест:
`[{"ecosystem":"npm","name":"pkg","version":"1.2.3","file":"pkg-1.2.3.tgz","integrity":"sha512-..."}]`.
Колесо pip назовите оригинальным именем wheel; Cargo — name-version.crate.
Запустите **внутри** собственного workspace
`python hydrate-dependency-cache.py manifest.json downloads new-hydrated`.
Скрипт повторно проверяет хеши, не разрешает выход из папки архивов,
ограничивает распаковку Cargo, не запускает install scripts/npm registry.
Нативные команды после этого:

- npm: `npm ci --offline --ignore-scripts --no-audit --no-fund`
  (NPM_CONFIG_CACHE=/cache/npm в обоих режимах, см. #24).
- Cargo: `cargo --config new-hydrated/cargo-config.toml build --locked --offline`.
  Из каждого проверенного crate сформирован каталог vendor с
  .cargo-checksum.json; используется Cargo source replacement, а не
  фиктивный кеш tar-файлов. Git/path dependencies в общий CAS не входят.
- pip: `pip install --no-index --find-links new-hydrated/wheels --require-hashes -r requirements.txt`.
  Только wheels, совместимость проверяет pip; исходные sdist и запуск build
  backend автоматически не поддерживаются.

При неполной подборке, несовпадении lock hash или несовместимости команда
завершится явной ошибкой. Пакеты, требующие lifecycle scripts, external
toolchains или дополнительных скачиваний, нуждаются в отдельном разрешённом
offline наборе. Кеш общего сервера не устанавливает пакеты автоматически.

## Долговечность и ограничения

Однопроцессный lock на CAS предотвращает параллельный доступ второго сервера;
одна операция pinning, остальные prepare получают busy и повторяют позже.
Индекс заменяется атомарно, хеш файла проверяется перед каждой выдачей;
временные blobs учитываются по фактическому размеру. При рестарте orphan
blobs удаляются; durable журнал staging помогает убрать файлы прерванного
импорта при следующей подготовке. TTL сбор просроченных записей выполняется
при cache miss и по явному preview; при достижении лимита свежие записи не
вытесняются без решения администратора. Учет размера относится к blob bytes,
дополнительные служебные файлы индекса и runtime staging требуют дискового
запаса. Служебная метрика hits не является инвентаризацией установок.
Не используйте сетевой диск, не разделяющий корректные файловые lock/rename.
Если integrity повреждён, check сообщает отсутствие, повторный импорт
проверяет источник и публикует только валидный digest.

Приёмка на текущем стенде: синтетические tgz, crate и wheel проверены в двух
раздельных временных project roots посредством реальных npm ci, Cargo locked
offline и pip no-index require-hashes; каждый пакет дал контрольный ответ 42.
В Rust тестируются каноническое имя, URL, платформа, integrity, дедупликация,
restart, повреждение, блокировка активного GC и preview.
Тестовый браузер использует синтетические API-ответы.
**Не VERIFIED**: фактическая внешняя загрузка, Docker/WSL два рабочих
Workspace, Windows/ALX-3, перенос MP, измерение production трафика.

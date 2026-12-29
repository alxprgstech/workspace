# Linux x86_64 на ALX-3: подготовка и контролируемая приёмка (#20)

Этот контракт не является разрешением на deployment. Координированный CTL #30
использует собственный `workspacectl` и отдельную native-доставку Linux; встроенный
Windows updater на Linux не используется. Приёмка на настоящем dedicated
Rootless Docker, systemd user, ext4 project quotas и SSO ещё обязательна.

## Артефакт и доверие

Workflow linux-package сохраняет ручную TEST/подписанную сборку; отдельный `verified-ci` запускается только на push точного main, contents: read, защищённое окружение release-signing. Он выпускает только артефакт Actions `workspace-verified-ci-SHA-x86_64-RUN-ATTEMPT`, а не GitHub Release. Наружный Ed25519 manifest привязан к target/repository/ref/workflow/source SHA/run/attempt/architecture/version и SHA-256/размеру внутреннего stable ZIP. Для CTL обе подписи проверяются независимо по заранее enrolled ключам; TEST не допускается. Контракт требует защищённые refs, owner review и отдельно предоставленный ключ; настоящий CI artefact ещё не создан. Изменение контракта Windows release: создание тега больше НЕ подписывает и НЕ публикует автоматически. Для существующего release.yml требуются отдельный manual dispatch с sign=true, publish=true и защищённые release-signing/release-publish environments; TEST при sign=false никогда не использует production key. Это намеренный fail-closed переход, а не silent изменение. TEST использует ephemeral Ed25519 key и маркировку TEST; его public key приложен для CI-проверки. Production key хранить только в защищённом GitHub Environment release-signing с обязательным одобрением владельца и ограниченными refs; signing manual sign=true. Не кладите ключ в репозиторий, artifacts, output или логи. Перед установкой проверяются checksum и Ed25519 по отдельно доверенному public key, привязанному к настоящему release. Не доверяйте public key, вложенному в архив, и не запускайте бинарник из ещё не проверенного архива для собственной верификации. Используйте уже доверенный Workspace release verifier (или независимый проверенный verifier) с заранее закреплённым deploy/release-public-key.txt. Проверить manifest: product, format, Linux x86_64 platform, rootless_docker, stable channel, version, git_sha, schema из исходников текущего проверенного commit (11 или 12, migration compatibility 9–current; неизвестная будущая схема блокирует сборку), file hashes и ожидаемые role/path. Не устанавливать TEST, даже если его собственная подпись корректна.

Локальная сборка (только чистый проверенный checkout; Rust 1.100.0 по rust-toolchain.toml, Node 24, Python 3.11+, cc, file, readelf):

    PACKAGE_SIGN=false bash scripts/build-linux-release.sh

Для production: сперва bash scripts/build-linux-release.sh build без ключа, затем PACKAGE_SIGN=true PACKAGE_KEY=/путь/к/ключу bash scripts/build-linux-release.sh package (отдельный файл 0600 вне репозитория). Сборка web + native x86-64 server + musl helper/egress; checksum, signed manifest и quota helper в zip. Стабильный x86-64 baseline без AVX2, целевой CPU ALX-3 всё равно требует настоящего исполнения. Сборка, Docker и реальная приёмка здесь не запускались.

## Изолированная установка

1. Сначала инвентаризация: свободная память/диск, cgroups v2, отдельный mount и ext4 project quotas, штатные MP/SSO сервисы и их ресурсы. Не форматировать существующие диски; выделение нового ext4 раздела/LV размером не менее 20 GiB согласовать отдельно. Data root — отдельный mount /srv/alxprgs-workspace/data с project quota (prjquota), проверка mount source и отсутствия MP/SSO либо других project IDs. Без quota fail closed. Хранить control DB отдельно.
2. Создать dedicated Linux account alxworkspace со своим HOME, UID/GID и subuid/subgid; **не переиспользовать пользователя MP/SSO, UID 1000 или системный Docker**. Настроить rootless Docker отдельно под этим UID и включить lingering только для него. Проверить под этой учётной записью Docker info на явном unix:///run/user/<UID>/docker.sock: rootless, cgroup v2, systemd delegation, engine identity (engine_name в config должен совпадать с проверенным Name именно выделенного engine, не переименовывайте общий host) и отдельный Docker root (не системный /var/lib/docker). Не добавлять alxworkspace в docker group. Оператор должен выставить CPU/память/диск согласно фактическим лимитам дерева cgroup: контейнеры не наследуют автоматически лимиты control service.
3. Родители /srv и /srv/alxprgs-workspace root:root 0755, bin root:root 0755, control 0700 alxworkspace, data mount принадлежит alxworkspace, subdir workspaces принадлежит тому же UID. Root-owned /etc/alxprgs-workspace 0750 root:alxworkspace; config.toml и secrets.env root:alxworkspace 0640. Домашний каталог 0700; приватность и свободное место проверить. Бинарники/служба из **проверенного** архива: workspace, workspace-helper, workspace-egress установить в /srv/alxprgs-workspace/bin. Линуксовый quota helper из deploy/alxprgs-quota — /usr/sbin/alxprgs-quota root:root 0755; Python /usr/bin/python3 и fixed-path findmnt/repquota/setquota (util-linux/quota). Установка sudoers: сначала проверить копию командой visudo -cf, затем root:root 0440 /etc/sudoers.d/alxprgs-workspace-quota. Ровно эта команда и никакого generic sudo. Helper проверяет dedicated caller, mount, project/UUID/range, descriptor nofollow и ownership; фактические quota probes обязательны. Не используйте старый WSL helper, где hardcoded UID 1000.
4. Взять deploy/config.example.toml из пакета. Заменить socket на реально измеренный UID. Не угадывать image digest; проверить pinned образ в выделенном engine; никакой подстановки latest. Профиль ALX-3: пример 1 CPU, 2 GiB memory, 20 GiB storage, один job, 2 active workspaces; измерить реальное потребление вместе с MP/SSO. Network none по умолчанию. Не включать внешний egress без утверждённых доменов. Конфигурация проверяется workspace --config /etc/alxprgs-workspace/config.toml config check от alxworkspace.
5. Из защищённого источника положить оба WORKSPACE_SSO_CLIENT_SECRET и WORKSPACE_AUTH_KEY в secrets.env (не выполнять shell source и не выводить значения). Секреты Linux не сохраняются в DPAPI. Не храните secrets.env в release, journal или snapshot evidence. Проверить SSO callback/issuer и MCP audience. Установить workspace.service как root-owned systemd user unit в /etc/systemd/user/; включать только в user-manager alxworkspace, не глобально и не у других пользователей. Проверить systemctl --user daemon-reload и status; runtime init/accept и doctor выполнять в согласованном окне. Не включать NoNewPrivileges для control service, поскольку quota helper требует строго ограниченного sudo; sandbox нельзя ослаблять.
6. Dedicated TLS vhost, deploy/nginx.example.conf как location snippet, upstream loopback 127.0.0.1:8765, access_log off для OAuth URI, доверять X-Forwarded-For только от собственного proxy; проверить nginx -t без изменения MP/SSO vhost. Подтвердить /health (живой процесс) и /ready (готовность), необходимую Runtime status, doctor --quick, doctor/runtime accept (реальные проверки создают процессы и quota probes). Не путать health 200 с готовой песочницей. SSO/MCP smoke выполнять только после явного согласования.

## Windows → Linux: cutover с обратимым запасным путём

До остановки текущего Windows экземпляра создать проверенный backup и провести offline dry run на приватном стенде с отдельным портом/путями. Зафиксировать версию/schema и instance ID, список workspaces/artifacts/jobs, состояние OAuth/SSO и привязок. Не переносить активные контейнеры, Docker data root, сокеты, Windows update state. Сначала отключить новые задания через согласованный maintenance window, дождаться завершения/отмены всех незавершённых jobs используя штатные разрешённые действия и убедиться в отсутствии активных процессов. Остановить Windows процесс штатно, проверить SQLite WAL/SHM после остановки. Создать SQLite consistent backup (SQLite backup API или закрытая база вместе с необходимыми WAL/SHM) и выполнить PRAGMA integrity_check на копии. Сохранить private, encrypted offline копию data_dir, нужных artifacts/workspace files и конфигурации с manifest/checksum; не передавать их CI/Git. Проверить отсутствие symlinks/reparse points/опасных путей до импорта. Не переносить чужие файлы автоматически.

Сохранить прежний instance ID вместе с исходной таблицей SQLite; не создавать новую пустую БД поверх старой. Восстановить в staging control directory; проверка ID и целевого schema. Не пытаться расшифровать Windows secrets.dat на Linux: DPAPI привязан к оригинальной Windows учётной записи. Оба исходных WORKSPACE_SSO_CLIENT_SECRET и WORKSPACE_AUTH_KEY должен предоставить владелец из доверенного секретного хранилища/доступной исходной Windows установки, не отправляя их в чат, Git, CI; новый ключ нельзя генерировать для старого encrypted OAuth состояния. Проверить OAuth login, сохранённые users/permissions, необходимые файлы и отсутствие Windows-specific абсолютных путей. Если путь/формат нельзя корректно перенести через штатный интерфейс, cutover заблокирован, не править SQLite вручную ради «успеха».

Запустить только Linux стенд; подтвердить /health, /ready, runtime status, owner SSO, instance ID, files/artifacts, limits и isolation. Затем переключить исключительно Workspace TLS vhost, не трогать MP/SSO. Не держать активные Windows/Linux экземпляры с одним instance ID. Для rollback выключить Linux, не запускать Windows с новой схемой; восстановить оригинальную закрытую backup-копию Windows и исходный vhost. Если после cutover были новые записи, сначала остановить запись и согласовать отдельно перенос этих данных: не стирать их из-за rollback.

## CTL agreement / hand-off

CTL работает с согласованным Linux-контрактом `workspacectl`: update --check
читает exact-main verified-CI transport, update проверяет наружную и внутреннюю
подпись, inventory и ELF до исполнения, фиксирует immutable release generation,
закрывает admission, quiesce и проверяет root-only Unix status. Для запуска
native Linux layout обязательны root-owned `/srv/alxprgs/workspace/authority`,
`admission.lock` и временная `admission.closed` (не заменять inode lock). Shared
flock удерживается в фоновых jobs/builds, OAuth blocking storage, HTTP/MCP и
reaper; CTL exclusive flock гарантирует drain. При закрытом admission начало
нового native service требует root-owned per-boot SHA+transaction-bound
`/run/alxprgs-workspace-start.authority`. Unix socket
`/run/user/<UID>/workspace-operator.sock` принимает только root peer, не
публикуется через HTTP. `Q` требует закрытый marker и фактический exclusive
flock, завершает только данный instance compute/egress; `S` отдаёт bounded
identity/readiness. `migrate-staging --directory` мигрирует только отдельную
копию SQLite, отказывается от canonical native live/alias/hardlink.

CTL full backup шифрует control/workspace assets и standalone WAL snapshot;
restore stage проверяет AEAD и восстанавливает все поддержанные файлы. Реальная
активация full restore требует явного `--activate --allow-data-restore`, того же
host/UID/subid/filesystem/quota/instance, конфигурации и project mapping, а также
достаточного места для сохранения обеих поколений. Старые control/data
сохраняются в отдельном защищённом поколении плюс authenticated encrypted safety
backup; quota hard limits не ослабляются. Значения project IDs не используются
повторно (монотонный счётчик SQLite и отдельный root-owned retained-projects.json
для восстановления старого DB); quota clear запрещён для retained ID. Очистка
старых поколений не автоматическая, их inode/block usage учитывается. При
неподтверждённой quota/readiness admission остаётся закрытым. Детали см. в
[CTL native Workspace operator](https://github.com/alxprgstech/ctl/blob/main/docs/workspace-operator.md).

Контракт не означает фактическую production установку: реальный exact-main
подписанный CI transport, owner key enrollment, native Linux clean install,
signed update, invalid signature refusal, rollback/full restore,
cold host reboot/rootless services, real quota hard-limit/inode probe и live SSO
с изоляцией MP/SSO — **NOT VERIFIED**; нужны согласованные владелец и стенд.
Не запускайте production или release ради этой документации.

### Local Linux release trust admission

Before compile, the Linux release entry executes the quota parser/deployment
regression and release guard tests. Use the repository Rust 1.100.0 toolchain
and Node.js 24; compiler override environments are refused. Build and TEST
packaging do not accept a production key. A stable package requires the existing
Workspace-specific key, a regular owner-owned file (0400 or 0600, one link) outside
the checkout, and independent verification against the embedded public key.
A locally signed stable ZIP is not GitHub verified-CI provenance; do not forge
GITHUB_* variables, dispatch paid Actions, or replace a live runtime to bypass CTL.
Native verified-CI requires a real protected main-push run and separately approved
signing environment. Test package must fail production key verification.

# AGENTS.md — база знаний проекта

Единая точка входа для агентов и людей. Читай этот файл перед работой и **дописывай
журнал в конце** после значимых правок (правила ведения — раздел 8).

**Коммиты и пуш.** Делай коммит и пуш только по явной просьбе пользователя.
После разрешения разделяй изменения по смыслу и выполняй проверки перед пушем в `main`.

**Перед пушем — все проверки CI.** Сначала `cargo fmt --check` и
`cargo clippy --all-targets -- -D warnings` (из `src-tauri`), затем `cargo test --lib`.
Пуш без них ломает CI на GitHub: шаг Format падает, и тесты даже не запускаются.
Если `cargo fmt --check` показал расхождение — `cargo fmt`, потом повторить проверки.

Проект: **Zapret Tools** — Windows-хаб с аддонами (v2.0.0). Исходники аддонов вынесены
в отдельные репозитории: `CurnMen/Zapret-tools-Zapret` (открытый, аддон Zapret),
`CurnMen/Zapret-tools-Switcher` (открытый, свитчер раскладки) и
`CurnMen/Zapret-tools-Avalon` (закрытый, платный Avalon Atlas — поиск карт и OCR).
В этом репозитории — хаб и сервер лицензий. Аддоны распространяются отдельными
zip-пакетами и устанавливаются в хаб; платный аддон хаб скачивает с сервера лицензий.
Rust workspace + Tauri 2 у хаба, бэкенды аддонов — отдельные exe на общем shim;
фронтенд — HTML/CSS/JS без фреймворков, сборщика и npm-зависимостей. Подробности — раздел 2.1.

Репозиторий: https://github.com/CurnMen/Zapret-tools

---

## 1. Быстрый старт

| Задача | Команда | Ожидаемо |
|---|---|---|
| Проверка типов | `cargo check --workspace` | exit 0, без предупреждений |
| Тесты | `cargo test --workspace --lib` | `13` тестов хаба (тесты аддонов — в их репозиториях) |
| Упаковка аддонов | `python scripts/package-addons.py` в репозитории нужного аддона | zip-пакет в `dist/addons/` этого репозитория |
| Dev-запуск | `npm run tauri dev` | окно + консоль (в debug-сборке `eprintln!` виден в терминале) |
| Релиз + инсталлятор | `npm run tauri build` | `Finished release` + NSIS (нужен ключ подписи, см. ниже) |
| Пересборка установленной копии | `npm run redeploy` | сборка с ключом, тихая установка поверх прежней + запуск |
| Лог свитчера | `%TEMP%\zapret-tools-switcher.log` | пишется всегда, в том числе в релизе; при 2 МБ уезжает в `.log.1` |
| Консоль для агентов | `zapret-tools.exe cli status` | JSON: версия, конфиг, версии, запущенный winws; `cli help` — все команды |
| Проверка фронтенда | `node --check src/hub-api.js src/hub.js` (по одному файлу) | JS синтаксически валиден (сборщика нет) |

Артефакты хаба (корневой `target/` workspace): `target/release/zapret-tools.exe` и
`target/release/bundle/nsis/Zapret Tools_2.0.0_x64-setup.exe`. Пакеты аддонов
собираются в их собственных репозиториях.

**Перед релизной сборкой обязательно остановить запущенный `zapret-tools.exe`** — иначе
линковщик не перезапишет `.exe` («отказано в доступе»). Приложение живёт в трее, поэтому
одного закрытия окна недостаточно: `Stop-Process -Id <pid> -Force`.

**Локальная сборка и ключ подписи.** Приватный ключ лежит в
`src-tauri/keys/zapret-tools.key` (каталог в `.gitignore`). `npm run redeploy` сам
подставляет его в `TAURI_SIGNING_PRIVATE_KEY`. При ручном `npm run tauri build` без этой
переменной сборка завершается кодом 1 на шаге подписи updater (`.exe` и NSIS при этом уже
готовы). Сборка без подписи и без инсталлятора: `npm run build -- --no-bundle`.

**Установка и перезапуск.** Не запускай `redeploy`, установщики, обновление или замену аддонов, остановку и перезапуск установленного хаба без явного разрешения пользователя на конкретное действие. Сборку и тесты выполняй без установки, если пользователь не попросил иначе. Флаг `-Yes` допустим только после такого разрешения.

**Установленная копия.** `npm run redeploy` находит каталог установки по записи
деинсталлятора (нестандартный путь вроде `E:\zapret\Zapret Tools` тоже), останавливает
только процессы из этого каталога, ставит NSIS тихо (`/S /D=<каталог>`) и запускает.
Настройки в `%APPDATA%\com.zapret.tools` переустановка не затрагивает.

Минимум перед сдачей задачи и пушем (из корня): `cargo fmt --all -- --check`,
`cargo clippy --workspace --all-targets -- -D warnings`, `cargo check --workspace` +
`cargo test --workspace --lib`. GUI-прогон и ручные
сценарии ввода остаются за человеком (см. раздел 7).

---

## 2. Карта кода

> **v2.0.0.** Этот репозиторий — хаб и сервер лицензий. Старый общий `lib.rs` заменён
> на `src-tauri/src/lib.rs` (трей, обновления, протокол `addon`),
> `src-tauri/src/addons.rs` и `src-tauri/src/licenses.rs`; фронтенд — `src/hub-api.js`
> + `src/hub.js`; сервер — `cloudflare/license-worker/`. Исходники аддонов (zapret,
> switcher, avalon) вынесены в отдельные репозитории, см. шапку; описание модулей
> ниже относится к ним. Общая архитектура — раздел 2.1.

### `src-tauri/src/lib.rs` (~2630 строк) — конфиг, общие помощники, тесты Zapret, инструменты, `run()`

Разделы помечены маркерами `// ---------- Имя ----------` (номера строк на 21.11.2026,
после правок они плывут — ищи по маркеру или по имени функции):

| Что | Как найти |
|---|---|
| Конфиг, `Config`, команды корзины | начало файла, команды `get_trash_files`, `restore_trash_file`, `empty_trash` |
| Сканирование версий и списки | модуль `versions.rs`: `scan_versions`, `read_list_files`, `read_list_file`, `write_list_file`, `validate_list`, `smart_parse_domains`, `clean_and_validate`, `consolidate_subdomains` |
| Свитчер раскладки (хук, словари, подавление) | модуль `switcher.rs`: `run_switcher_listener`, `start_switcher_thread`, `replace_word`, `restore_clipboard` |
| hosts и авто-обновление hosts | модуль `hosts.rs`: `read_hosts`, `update_hosts`, `auto_update_hosts`, `hosts_file_path`, `split_hosts_entries`, `apply_auto_hosts_block` |
| Встроенные тесты Zapret | `// ---------- Встроенные тесты Zapret ----------` |
| Blockcheck | модуль `blockcheck.rs`: `run_blockcheck`, `save_blockcheck_strategy`, `run_blockcheck_worker`, `extract_blockcheck_strategies`, `hosts_blocks_youtube`, `format_environment_diagnostics` |
| Инструменты (`.exe` в папке версии) и настройки TgWsProxy | `// ---------- Инструменты ----------` (`find_tool_processes` ищет по имени exe); `// ---------- Настройки TgWsProxy ----------` (`get_tgws_config`, `save_tgws_config`, `restart_tgws`, `%APPDATA%\TgWsProxy\config.json`, тесты `tgws_tests`) |
| Тесты | модули `game_filter_tests`, `service_flags_tests`, `security_helpers_tests`, `hosts_temp_file_tests`, `update_tests`, `service_install_tests`; `blockcheck_parser_tests` в `blockcheck.rs`, свитчер-тесты (`switcher_tests`, `clipboard_restore_tests`, `double_shift_tests`, `declined_word_tests`) в `switcher.rs` |

Ключевые функции свитчера:

| Функция | Роль |
|---|---|
| `run_switcher_listener` | единственный поток `rdev::listen`, вся логика распознавания |
| `start_switcher_thread` | запуск хука + `SwitcherStartedGuard` (снимает флаг при выходе) |
| `is_double_shift` | условие второго нажатия Shift (окно 400 мс, без других клавиш) |
| `handle_finished_word` | автоправка завершённого слова (по пробелу/пунктуации) |
| `trigger_double_shift` | Double Shift: правка последнего слова или конвертация выделения |
| `replace_word` | Backspace'ы + вставка исправленного текста через буфер |
| `convert_selection_blocking` | Ctrl+Insert → чтение буфера → Shift+Insert |
| `clipboard_put` / `restore_clipboard` | подмена буфера и возврат прежнего содержимого |
| `restore_action` / `restore_is_current` | чистые решения «вернуть/очистить/не трогать» и проверка поколения |
| `suppress_for` / `end_suppression` | окно подавления хука (`fetch_max` + CAS) |
| `ensure_keyboard_layout` | переключение раскладки окна + фолбэк Alt+Shift |

### `src-tauri/src/logs.rs` (~150 строк) — лог и диагностика

`switcher_log` (stderr + файл, мьютекс, один `write_all`), `log_path`, `log_timestamp`
(локальное время), `rotate_log` (2 МБ → `.log.1`), `install_panic_hook`, команды
`get_log_tail` и `open_switcher_log` для вкладки «Диагностика».

### `src-tauri/src/win_cmd.rs` (~130 строк) — внешние процессы

`hide_console` (`CREATE_NO_WINDOW`), `ps_quote`, `decode_console_output` (UTF-8 → OEM),
`run_powershell` (UTF-8, без прав), `run_elevated_script` (UAC, результат через временный
файл, код передаётся через `-EncodedCommand`).

### `src-tauri/src/network.rs` (~385 строк) — сеть

DNS/DoH и блокировка QUIC. Адаптеры и их DNS читаются через `GetAdaptersAddresses`
(`system_adapters`), состояние правила — через COM `INetFwPolicy2`
(`firewall_rule_enabled`). Пути через PowerShell оставлены резервными
(`list_network_interfaces_blocking`, `get_dns_state_blocking`, `get_quic_block_state_blocking`).

### `src-tauri/src/switcher.rs` (~2640 строк) — свитчер раскладки

Последний шаг разбиения `lib.rs`. Содержит `SwitcherState`, `SwitcherConfig`, `Dictionaries`,
команды конфигурации и пользовательского словаря, `run_switcher_listener`,
`handle_finished_word`, `trigger_double_shift`, `replace_word`, `convert_selection_blocking`,
буфер (`SavedClipboard`, `clipboard_put`, `restore_clipboard`, `restore_action`),
раскладку (`key_to_char`, `ensure_keyboard_layout`), словари и тесты свитчера.
Команды зарегистрированы как `switcher::*`; `SwitcherState`, `lock_switcher`,
`load_dictionaries`, `start_switcher_thread`, `DICTIONARIES`, `now_ms`,
`normalize_for_lookup` проброшены в корень через `use`. Помощники, оставшиеся в
`lib.rs` (`exclusion_matches`, `get_active_process_name`, `simulate_layout_switch`),
открыты как `pub(crate)`.

### `src-tauri/src/blockcheck.rs` (~1250 строк) — blockcheck и диагностика окружения

Вынесено из `lib.rs` следом за `hosts.rs` вместе с тестами `blockcheck_parser_tests`.
Содержит `BlockcheckReport`, `BlockcheckJob`, `BlockcheckWorkerResult`, разбор .bat
(`logical_bat_lines`, `bat_variables`, `extract_winws_invocation`), проверку стратегий
(`run_strategy_blockcheck`, `probe_strategy`, `ipv4_first`), запуск blockcheck
(`run_blockcheck`, `run_blockcheck_worker`, `save_blockcheck_strategy`) и диагностику
окружения (`EnvironmentChecks`, `collect_environment_checks`, `hosts_blocks_youtube`,
`format_environment_diagnostics`). Команды зарегистрированы как `blockcheck::*`;
`run_blockcheck_worker` открыт наружу для `main.rs`.

### `src-tauri/src/hosts.rs` (~345 строк) — hosts и авто-обновление hosts

Вынесено из `lib.rs` следом за `versions.rs`. Содержит `HostsState`, `hosts_file_path`,
`split_hosts_entries`, `validate_hosts_entry`, `read_hosts`, `update_hosts`,
`sanitize_auto_hosts`, `apply_auto_hosts_block`, `auto_update_hosts` и константы маркеров.
Команды зарегистрированы как `hosts::*`; `hosts_file_path` доступен из `lib.rs`, а
помощники временных файлов (`unique_temp_path`, `create_locked_temp_file`,
`ps_read_locked_temp`) остались в `lib.rs` и открыты как `pub(crate)`.

### `src-tauri/src/versions.rs` (~480 строк) — сканирование версий и списки

Вынесено из `lib.rs` (первый шаг разбиения после `logs`/`win_cmd`/`network`).
Содержит `VersionInfo`, `FileInfo`, `scan_versions`, `is_winws_exe`/`has_winws_exe`,
`read_list_files`/`read_list_file`/`write_list_file`, `merge_text`, `split_zapret_line`,
`domain_regex`, `validate_list`, `smart_parse_domains`, `clean_and_validate`,
`consolidate_subdomains`. Команды зарегистрированы в `generate_handler!` как `versions::*`,
из `lib.rs` и `cli.rs` доступны через `pub(crate) use versions::{...}`.

### `src-tauri/src/clipboard.rs` (~250 строк) — буфер обмена через WinAPI

Отдельный модуль (`#[cfg(windows)]`), подключён как `use self::clipboard as win_clipboard`.
Содержит `ReadOutcome`, `read_text`, `get_text`, `set_text`, `clear` и приватный `with_open`.

### `src-tauri/src/main.rs` — 2 строки

`#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]` — в релизе консоли нет.
До `run()` разбираются два служебных режима: `--blockcheck-worker` и `cli`.

### `src-tauri/src/cli.rs` (~640 строк) — консоль для агентов

`zapret-tools.exe cli <команда>`: тот же бинарь и те же функции команд, но без окна,
без Tauri и без single-instance (`main.rs` разбирает `cli` до `run()`). Вывод — JSON в
stdout, ошибка — `{"error": ...}` в stderr с кодом 1, неверный вызов — код 2.
Команды: `status`, `versions`, `lists`, `get`/`set` (списки доменов), `strategies`,
`service`, `interfaces`, `dns get|set|reset`, `quic on|off|status`, `log`, `help`.
Корень и активная версия по умолчанию — из `%APPDATA%\com.zapret.tools\config.json`,
переопределяются `--root` и `--version`. Свитчер (хук клавиатуры) живёт только в GUI:
из консоли читаются его настройки, управление — нет. `attach_console` подключается к
консоли родителя: релизный бинарь собран с `windows_subsystem = "windows"` и без этого
потерял бы вывод в терминале. Новые команды добавляются в `dispatch` и выводят
`serde_json::Value`, а не форматированный текст.

### `src/index.html` (~1150 строк) + `src/app.js` (~2530 строк) — фронтенд

HTML и CSS в `index.html`, скрипт — отдельный `app.js` (`<script src>`; CSP без
`unsafe-inline` для скриптов), состояние в объекте `state`, обращения к бэкенду через
`invoke(...)`. Вкладки переключаются обработчиком `document.querySelectorAll('.tab')`,
каждая вкладка при активации грузит свои данные (`loadListsTab`, `loadNetworkTab`,
`loadHostsTab`, `loadToolsTab`, `loadTrashTab`, `loadDiagnosticsTab`).

---


## 2.1 Хаб и аддоны (v2.0.0)

**Zapret Tools 2.0.0 — хаб с аддонами.** Сам хаб не содержит утилит: он показывает
установленные аддоны вкладками сверху и управляет ими (установка, включение, перезапуск,
удаление). Утилиты распространяются отдельными zip-пакетами: `zapret-addon-<версия>.zip`,
`switcher-addon-<версия>.zip` и `avalon-addon-<версия>.zip`. Скачал пакет → «Установить аддон» в менеджере → аддон
появился в хабе.

### Раскладка workspace

| Путь | Что |
|---|---|
| `Cargo.toml` (корень) | workspace: `src-tauri`, `addons/addon-macros`, `addons/addon-shim`, `addons/zapret`, `addons/switcher`, `addons/avalon`; артефакты в корневом `target/` |
| `src-tauri/` | хаб: Tauri 2, `lib.rs` (трей, окно, обновления, протокол `addon`), `addons.rs` (менеджер аддонов), `main.rs` (режимы `addon-install`, `addon-uninstall`, `addon-list`) |
| `src/` | фронтенд хаба: `index.html` (CSS и SVG-спрайт), `hub-api.js` (`window.ZapretHub`: хелперы, тосты, консоль, `invoke`/`on` для аддонов), `hub.js` (сайдбар, менеджер, загрузка UI аддонов) |
| `addons/addon-shim/` | мини-замена Tauri для бэкендов аддонов (алиасится как `tauri`): `AppHandle` (папка данных, события, состояния), `State`, `serve()` — цикл JSON-RPC по stdin/stdout |
| `addons/addon-macros/` | no-op макрос `#[tauri::command]` |
| `addons/zapret/` | аддон Zapret: `manifest.json`, `icon.svg`, `ui/index.html` (фрагмент `#workspace-zapret`), `ui/panel.js`, `src/` (бывшие `lib.rs`, `versions.rs`, `hosts.rs`, `network.rs`, `blockcheck.rs`, `logs.rs`, `win_cmd.rs`, `cli.rs`, сгенерированный `dispatch.rs`) |
| `addons/switcher/` | аддон свитчера: `manifest.json`, `icon.svg`, `ui/index.html` (фрагмент `#workspace-switcher`), `ui/panel.js`, `src/` (`lib.rs`, `switcher.rs`, `clipboard.rs`, `logs.rs`, `dispatch.rs`) |
| `addons/avalon/` | аддон Avalon Atlas: `manifest.json`, `icon.svg`, `ui/{index.html,panel.js,style.css}` (фрагмент `#workspace-avalon`), `src/` (`lib.rs`, `main.rs`, `hotkeys.rs`, `overlay.rs`, `hud.rs`, `ocr.rs`, `models/`, `services/`, `utils/`, `dispatch.rs`), `resources/` (`static/` — карты и картинки, `binaries/` — Tesseract) |
| `scripts/gen_dispatcher.py` | генерирует `dispatch.rs` по `#[tauri::command]`-функциям модулей аддона |
| `scripts/package-addons.py` | собирает release exe аддонов и пакует `dist/addons/<id>-addon-<version>.zip` |

### Манифест и пакет аддона

`manifest.json` в корне пакета: `id`, `name`, `description`, `version`, `icon?`, `ui`,
`script`, `style?`, `backend` (например `backend/zapret-addon.exe`). Zip распаковывается в
`%APPDATA%\com.zapret.tools\addons\<id>\`; `config.json` аддона лежит там же и при
переустановке сохраняется. Ограничения: до 500 файлов и 200 МБ, защита от path traversal,
`id` — только строчные латинские буквы, цифры, `-`/`_`.

### Как хаб общается с аддонами

* Бэкенд аддона запускается хабом при старте (если аддон включён) с `--data-dir <папка аддона>`.
  Протокол — строки JSON по stdin/stdout: `{"id","method","params"}` →
  `{"id","ok","result"|"error"}`, события `{"event","payload"}` хаб отдаёт фронтенду
  Tauri-событием `addon-event` `{addon,event,payload}`.
* Фронтенд аддона загружается в окно хаба: файлы отдаёт кастомный протокол Tauri `addon`
  (`http://addon.localhost/<id>/<файл>`); CSP в `src-tauri/tauri.conf.json` разрешает
  `http://addon.localhost` в `script-src`, `style-src`, `img-src`, `font-src`, `media-src`,
  `connect-src`. Общие хелперы — `window.ZapretHub` (`src/hub-api.js`):
  `invoke(addon, cmd, args)`, `on(addon, event, handler)`, `$id`, `escapeHtml`, `logTo`,
  `showToast`, `showConfirm`. Команды `plugin:*`, `install_app_update`,
  `create_start_menu_shortcut` уходят напрямую в Tauri.
* Конфиг хаба — `%APPDATA%\com.zapret.tools\config.json` (`disabled_addons`,
  `auto_check_updates`). Старый общий конфиг мигрируется: `root_path`/`active_version` →
  `addons/zapret/config.json`, `switcher_*` → `addons/switcher/config.json`.

### Аддоны: формат и правила

* `addons/zapret/src/lib.rs` — UTF-8 BOM + CRLF (исторически). `ui/index.html` аддонов —
  фрагмент (без `<html>`/`<body>`), корневой элемент `#workspace-<id>`; обновлять
  `ui/panel.js` вместе с ним.
* Меняешь `#[tauri::command]` в аддоне — перегенерируй диспетчер:
  `python scripts/gen_dispatcher.py addons/zapret/src addons/zapret/src/dispatch.rs`
  (или `addons/switcher/src`, `addons/avalon/src`). Скрипт сам подставляет условные импорты `Config`/`SwitcherState`.
* У аддона может быть папка `resources/` — `package-addons.py` копирует её содержимое в корень
  пакета (`static/…`, `binaries/…`). Так устроен Avalon Atlas; лимит 500 файлов учитывает ресурсы.
* Сборка пакетов аддонов: `python scripts/package-addons.py` (или `--no-build`, если release
  exe уже собран). Результат — `dist/addons/` (в `.gitignore`), в релиз GitHub заливается
  workflow `release.yml`.
* Установка из консоли: `zapret-tools.exe addon-install <zip|папка>`, `addon-list`,
  `addon-uninstall <id>`; каталог данных можно переопределить переменной `APPDATA`.

## 3. Жёсткие правила проекта

1. **Фронтенд без фреймворков и сборки.** Никаких React/Vue/npm-пакетов в `src/`.
2. **Никаких видимых консольных окон.** Любой `Command::new("cmd"/"powershell"/...)`
   оборачивается в `hide_console(&mut command)` (`CREATE_NO_WINDOW`). Исключение —
   UAC-путь: `run_elevated_script` (там окно нужно для запроса прав). Тело скрипта
   передаётся через `-EncodedCommand` (UTF-16LE + Base64), без файла в `%TEMP%` —
   иначе его можно подменить до нажатия «Да» в UAC (TOCTOU). Файл hosts для UAC
   создаётся со случайным именем и удерживается открытым с `FILE_SHARE_READ`, пока
   привилегированный процесс его читает. Читать его можно только через
   `ps_read_locked_temp` (`FileShare.ReadWrite`): `[IO.File]::ReadAllText` открывает
   файл с `FileShare.Read` и падает с «файл используется другим процессом».
3. **Не ломать `showConfirm()`** и передачу `rootPath`/`versionPath` с фронтенда —
   на них завязаны все файловые операции.
4. **Боевых `unwrap()`/`expect()` в рабочем коде нет.** Ошибки — `Result<_, String>` для
   команд и `switcher_log` для фоновых потоков. `expect` допустим только у regex-констант
   (`OnceLock`) и в `#[cfg(test)]`.
5. **Писать в лог только через `switcher_log`** (`crate::logs`). Он потокобезопасен
   (мьютекс + один `write_all`), ротируется и дублирует в `%TEMP%\zapret-tools-switcher.log`.
   `eprintln!` в релизе уходит в никуда.
6. **Tauri-команды, которые запускают PowerShell или долго читают диск, обязаны быть
   `async` + `tokio::task::spawn_blocking`.** Синхронная команда выполняется в главном
   потоке и подвешивает окно (так было с вкладкой «Сеть»: 8,6 с фриза).
7. **Кодировки и переводы строк.** `lib.rs` — UTF-8 **с BOM и CRLF**; `clipboard.rs`,
   `logs.rs`, `win_cmd.rs`, `network.rs`, `versions.rs`, `hosts.rs`, `blockcheck.rs`,
   `switcher.rs`, `AGENTS.md` — LF без BOM; `src/index.html`,
   `src/app.js` — CRLF без BOM. Правя `lib.rs` скриптом, читай байты, нормализуй CRLF→LF для замен и возвращай
   LF→CRLF при записи, BOM сохраняй.
8. **`package.json` — без BOM.** Из него Tauri берёт версию (`"version": "../package.json"`);
   BOM ломает разбор и валит build-скрипт («expected value at line 1 column 1»).
9. **Один экземпляр приложения** (`tauri-plugin-single-instance`), один слушатель
   клавиатуры (`SWITCHER_STARTED` + `SwitcherStartedGuard`).
10. **Зависимости не раздувать.** Уже есть: tauri 2 (трей), tokio (full), regex, rdev,
    enigo, windows 0.58, sysinfo, reqwest (json), idna, psl.
11. **Словари встроены в бинарь** (`include_str!` + тест `embedded_dictionaries_load`),
    `bundle.resources` для них больше не используется — не возвращать.
12. **Команды из подмодулей регистрируются по полному пути**:
    `generate_handler![network::list_network_interfaces, ...]`. Модуль должен быть
    `pub(crate) mod`, иначе макрос не найдёт сгенерированный обработчик.
13. **Вывод внешних процессов декодируется через `decode_console_output`.** PowerShell 5.1
    при перенаправлении stdout/stderr пишет OEM-кодировку (cp866), а не UTF-8; чтение
    «как UTF-8» превращает кириллицу в `����`. Функция сначала пробует UTF-8, затем
    `MultiByteToWideChar(CP_OEMCP)`.
14. **Blockcheck с правами не дублирует логику.** Без админки `run_blockcheck` сразу
    показывает UAC и через `run_elevated_script` запускает тот же бинарь с
    `--blockcheck-worker` (без Tauri и без single-instance). Задание/результат — JSON
    во временной папке: файл задания держится открытым (`create_locked_temp_file`),
    результат создаётся с `create_new` (подставленный симлинк не перезапишется).
    Аргументы `Start-Process -ArgumentList` заключаются в кавычки вручную: путь с
    пробелами иначе разваливается на два аргумента.
    Внутри стратегии домены опрашиваются параллельно (`JoinSet`), диагностика окружения
    в духе `service.bat` собирается параллельно с базовым зондированием. Ожидание
    готовности `winws` адаптивное: первая проба через 1,2 с, повторы до 2,5 с, упавший
    процесс виден за 300 мс. Клиент **не держит idle-соединения**
    (`pool_max_idle_per_host(0)`): иначе соединение, открытое удачной стратегией,
    переиспользуется следующей и та «проходит» без своего обхода. Домены резолвятся
    заранее, IPv4 ставится перед IPv6: на машинах с «чёрной дырой» IPv6 первый connect
    съедал весь таймаут и рабочая стратегия ложно считалась нерабочей.
15. **Вывод `sc` разбирается по значению состояния, а не по подписи.** Строка
    локализована («STATE» / «СОСТОЯНИЕ» / «STATUS») и приходит в OEM-кодировке;
    `parse_sc_state` ищет последний токен `RUNNING/STOPPED/…`. Конфликты ищутся только
    по списку служб из `service.bat` (`GoodbyeDPI`, `discordfix_zapret`, `winws1`,
    `winws2`), а не по всему выводу `sc query`: иначе системная «Network Connectivity
    Assistant» попадала в конфликты.

---

## 4. Инварианты свитчера (почему сделано именно так)

- **Подавление хука** — не «флаг на время», а число-дедлайн в `AtomicU64`; ставится через
  `suppress_for` (`fetch_max`, окно не укорачивается) и снимается через `end_suppression`
  (CAS по своему значению). Правка держит 400 мс, конвертация выделения — 1,5 с + хвост.
- **Поколение буфера** — `CLIPBOARD_GENERATION`; `restore_clipboard` ждёт 250 мс и выходит,
  если поколение изменилось. Без этого быстрая печать затирала содержимое следующей правки.
- **Трёхзначное чтение буфера** — `ReadOutcome::{Text, Empty, Unavailable}`. «Пусто»
  подтверждается только `EnumClipboardFormats(0) == 0` (или терминатором в CF_UNICODETEXT);
  `GlobalSize < 2`, отсутствие текста при наличии других форматов, занятый буфер — это
  `Unavailable`, и такой буфер **не очищается**: восстановить прочитанное нельзя.
  Решение закреплено таблицей `restore_action` и тестами `clipboard_restore_tests`.
- **Служебные записи буфера не попадают в историю (Win+V)** — `set_text` после текста кладёт
  форматы `ExcludeClipboardContentFromMonitorProcessing`, `CanIncludeInClipboardHistory` и
  `CanUploadToCloudClipboard` со значением 0. Иначе каждая правка раскладки и каждый возврат
  прежнего текста добавляли бы записи в историю буфера.
- **Порядок правки** — сначала готовится буфер (`clipboard_put`), и только потом удаляются
  символы; если буфер занят, правка пропускается, чтобы не съесть слово.
- **Вставка** — Shift+Insert (не Shift+Ctrl+V и не Ctrl+V), чтобы не открывать DevTools в
  браузерах и не ломаться от зажатого Shift; фолбэк — `enigo.text()` одним батчем.
- **Double Shift** — ровно два нажатия Shift в пределах 400 мс, между ними не было других
  клавиш и колеса, модификаторы не зажаты (`is_double_shift`). Автоповтор зажатого Shift
  вторым нажатием не считается.
- **Очередь предложений словаря** — каждое событие `switcher-suggest-custom-word` попадает
  в `state.suggestions` (лимит 30, дубликаты по паре слов склеиваются), а не только в тост:
  тосты живут 12 секунд и исчезают, список — нет. Счётчик висит на вкладке «Свитчер».
  «Добавить» сохраняет только переведённое слово; «Скрыть» и закрытие тоста вызывают
  `decline_custom_word(original, translated, to_russian)`, поэтому пара больше не предлагается.
- **Отклонённое можно вернуть.** `DeclinedWord` хранит `original`, `translated` и
  `to_russian`; старые конфиги со строками читаются через `deserialize_declined_words`.
  В интерфейсе это компактные чипы в отдельном блоке «Отклонённые предложения» (виден
  и когда очередь предложений пуста), у каждого — «↺»: `remove_declined_word` снимает
  отказ и возвращает пару в `state.suggestions`.
- **Списки слов ограничены по высоте** (`.list-bounded`, 220 px): пользовательский словарь
  RU/EN — один общий список с меткой языка, а не две колонки, поэтому сотня слов не
  расталкивает вкладку «Свитчер». Строки `.exception-row` фиксированной высоты 32 px,
  длинный текст обрезается многоточием — высота списков не «пляшет».
- **Геометрия окна** живёт в `localStorage` (`zapretTools.windowGeometry`): сохраняем
  `innerSize()` и `outerPosition()` (в `setSize` уходит именно клиентский размер, иначе
  окно растёт на рамку), разрешения `allow-set-size`/`allow-set-position` даны в
  `capabilities/default.json`. Минимальный размер 960×680 задан в `tauri.conf.json`.
- **Глобальная консоль** подстраивает отступ под число строк: CSS-переменная
  `--log-drawer-space` = 36 px заголовка + до 168 px тела (`scrollHeight`, пересчёт
  при resize), поэтому одна строка не оставляет 220 px пустого места. Ограничение в
  100 строк единообразно (`>=`) и в `logTo`, и в списке стратегий. `[WARN]` (включая
  `[DIAG][WARN]`) подсвечивается жёлтым, а не зелёным.

---

- **Предсказание раскладки по ходу ввода.** Пока слово ещё печатается, свитчер меняет его, если набранное уже не начало слова текущего языка (базовый/пользовательский словарь, слово-исключение), а перевод по клавишам — начало слова другого языка: `ghbd` → `прив`. Минимум 3 буквы, только буквы без знаков, защита no-op та же, что при правке готового слова; словарь для проверки начала слова хранит отсортированные списки. После замены буфер слова и язык обновляются, а подавление хука не глотает Space/Enter/Tab, чтобы буфер не расходился с экраном.
- **Односимвольные слова тоже исправляются.** В `detect_layout_mistake` нет порога
  минимальной длины: «а», «в», «у», «я», «к», «о», «с», «и» — настоящие слова русского
  словаря. Что заменять, решает только наличие перевода в словаре противоположного языка,
  поэтому `f` → `а`, а `q` → `й` (нет в словаре) остаётся как есть.
- **Короткие латинские слова (1–2 буквы) не защищает английский словарь.** В нём есть
  мусорные токены «f», «ns», «dj» и т.п., из-за которых «а ты кто» в EN-раскладке
  (`f ns rnj`) превращалось в «f ns кто». Теперь для латинских слов до 2 букв решает
  русский словарь; настоящие английские «vs», «er», «ye» и пользовательский словарь
  по-прежнему защищают слово от замены. Русские короткие слова в RU-раскладке не трогаются.
- **Ядро Zapret 2.x — `bin\winws2.exe`.** Проверки не привязаны к имени `winws.exe`:
  скан версий, поиск запущенного процесса и разбор `.bat`-стратегий принимают оба имени
  (`is_winws_exe`, `has_winws_exe`). `%YoutubeWSOptions%`/`%YoutubeWSProfile%` в 2.x
  задаются в `service.bat`, поэтому blockcheck подмешивает переменные оттуда; значения
  с чужими подстановками очищаются, иначе winws2 получает мусорный аргумент.
## 5. Сборка, конфиг, релиз

- `src-tauri/tauri.conf.json`: `frontendDist: "../src"`, `withGlobalTauri: true`,
  `version: "../package.json"` (единственный источник версии), у окна `devtools: true`.
  В релизе DevTools требуют feature `devtools` в `Cargo.toml` (сейчас не включён намеренно).
  `security.csp` — не `null`: скрипты только внешние (`script-src 'self'`, без
  `unsafe-inline`), инлайн-стили и `style`-атрибуты разрешены (`style-src-attr`), внешние
  источники закрыты,
  IPC разрешён через `connect-src 'self' ipc: http://ipc.localhost`. Tauri добавляет nonce
  в `style-src`, из-за чего `'unsafe-inline'` там игнорируется; поэтому `style`-атрибуты
  разрешены отдельной директивой `style-src-attr 'unsafe-inline'`.
- CI: `.github/workflows/ci.yml` на Windows — `cargo fmt --check`, `cargo clippy
  --all-targets -D warnings`, `cargo test --lib`, `cargo build --release` (запускается
  на push в `main`, пулл-реквестах и вручную).
- `switcher_declined_words` в `config.json` — массив объектов
  `{"original", "translated", "to_russian"}`; массив строк из старых версий читается
  тем же полем и пересохраняется в новом формате.
- `Cargo.toml` держит версию крейта (`1.0.0`) — она не равна версии приложения автоматически;
  при релизе править `package.json` и `CHANGELOG.md`.
- `bundle.targets: ["nsis"]`, иконки в `src-tauri/icons/`.
- Плагины: dialog, opener, autostart, single-instance, updater.
- Лог: `switcher_log` пишет в `%TEMP%\zapret-tools-switcher.log`; при 2 МБ файл
  переименовывается в `zapret-tools-switcher.log.1` (прежний `.1` удаляется). Время —
  локальное `2026-11-21 18:05:34.889`.
- `.gitignore`: `node_modules/`, `src-tauri/target/`, `src-tauri/gen/`, `src-tauri/target-fix/`,
  `dist/`, `files/` (пользовательские документы), `*.log`.

---

## 6. Текущее состояние версии

Версия **2.0.10** (хаб с аддонами; список коммитов ниже — история версий 1.3.x). Источник — `package.json`; `CHANGELOG.md` описывает состав версии.

Закоммичено:

- `c6d87e9` — модуль `clipboard.rs` (трёхзначное чтение, фикс OOB по `GlobalSize`),
  безопасное восстановление буфера, `switcher_log` вместо `eprintln!`, `devtools`, встроенные словари.
- `e4512a0` — потокобезопасная запись в лог свитчера (мьютекс + один `write_all`).
- `f32a878` — сетевые команды стали `async` + `spawn_blocking`, `loadNetworkTab`
  грузит данные параллельно (было ~8,6 с фриза окна).
- `fcfa386` — этот файл.
- `6e27b92` — `SwitcherStartedGuard` (перезапуск свитчера после сбоя) и `install_panic_hook`.
- `b187565` — локальное время в логе и ротация при 2 МБ.
- `3ab888d` — вкладка «Диагностика» и индикация загрузки вкладки «Сеть».
- `64ffcd9` — сеть через `GetAdaptersAddresses` и COM вместо PowerShell.
- `a1cc008` — чистые `restore_action`/`restore_is_current`/`is_double_shift` + 8 тестов.
- `d4ffdfb` — версия из `package.json`, `CHANGELOG.md`.
- `9bbc76e` — BOM убран из `package.json`.
- `c735072` — модули `logs.rs`, `win_cmd.rs`, `network.rs`.

Рабочая копия чистая: `files/` и `src-tauri/target-fix/` в `.gitignore`.

---

## 7. Известные проблемы и ограничения

| Проблема | Детали |
|---|---|
| ~~Настройка «проверять обновления» мертва~~ | Решено: `auto_check_updates` управляет фоновой проверкой (`plugin:updater|check` через `scheduleAppUpdateCheck`), эндпоинт — `releases/latest/download/latest.json` репозитория `CurnMen/Zapret-tools`. Установка обновления автоматически не выполняется — показывается только уведомление |
| ~~Вкладка «Сеть» медленная~~ | Решено в `64ffcd9`: IP Helper + COM, три запроса ~0,04 с (было 8,6 с). Резервные пути через PowerShell остались |
| ~~`lib.rs` всё ещё ~7000 строк~~ | Решено 16.12.2026: `lib.rs` разбит до ~2630 строк. Модули: `logs`, `win_cmd`, `network`, `clipboard`, `cli`, `versions.rs` (версии и списки), `hosts.rs` (hosts и авто-обновление), `blockcheck.rs` (blockcheck и диагностика), `switcher.rs` (хук, правка, словари, буфер). Поведение и число тестов (72) не менялись. Дальнейшее дробление — только по новой задаче |
| GUI не тестируется агентом | Окно Tauri недоступно обычному браузеру. Запуск можно проверить через WebView2 CDP: `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9222`, затем `curl http://127.0.0.1:9222/json`. Клики, свитчер и UAC — руками |
| ~~Updater не настроен~~ | Решено: плагин подключён, эндпоинт и pubkey настоящие, обновления в `latest.json` подписаны; фронтенд проверяет версию и показывает тост |

---

## 8. Как вести журнал

1. После значимой правки добавь **одну строку** в таблицу журнала (раздел 9): дата,
   версия, что и зачем, файлы, чем проверено.
2. Если правка меняет правило или инвариант — обнови соответствующий раздел выше.
   Журнал не заменяет правила.
3. Историю не переписывай: устаревшее помечай в разделе 7, а не удаляй.
4. Раздел 6 держи в согласии с кодом: кто меняет состояние «закоммичено/нет», тот правит.
5. В журнал не пиши секреты, токены и содержимое пользовательских файлов.

---

## 9. Журнал

| Дата | Версия | Что сделано | Файлы | Проверено |
|---|---|---|---|---|
| 2026-11-21 | 1.0.0 | Буфер обмена вынесен в модуль; `ReadOutcome` различает «пусто» и «не прочитано»; `GlobalSize < 2` больше не считается пустым буфером | `clipboard.rs`, `lib.rs` | `cargo check`, `cargo test --lib` (32) |
| 2026-11-21 | 1.0.0 | Восстановление буфера не стирает содержимое, если пустота не доказана `EnumClipboardFormats` | `lib.rs` | `cargo test --lib` (32) |
| 2026-11-21 | 1.0.0 | `switcher_log` сериализован мьютексом — строки в логе больше не склеиваются | `lib.rs` | `cargo check`, `cargo test --lib` (32) |
| 2026-11-21 | 1.0.0 | Сетевые команды стали `async` + `spawn_blocking`, вкладка «Сеть» грузит данные параллельно (было 8,6 с фриза UI) | `lib.rs`, `index.html` | `cargo check`, `cargo test --lib` (32), релизная сборка |
| 2026-11-21 | 1.0.0 | Паники и сбои `rdev::listen` больше не теряются, свитчер перезапускается без рестарта приложения | `lib.rs` | `cargo check`, `cargo test --lib` (32) |
| 2026-11-21 | 1.0.0 | Лог: локальное время и ротация при 2 МБ (файл копился с 14.11) | `lib.rs` | `cargo check`, `cargo test --lib` (32) |
| 2026-11-21 | 1.0.0 | Вкладка «Диагностика» (200 строк лога, открыть, копировать) и индикация загрузки сети | `lib.rs`, `index.html` | `cargo check`, JS-синтаксис через `new Function`, `cargo test --lib` (32) |
| 2026-11-21 | 1.0.0 | Сеть через `GetAdaptersAddresses` + COM `INetFwPolicy2`: три запроса 0,04 с вместо 8,6 с | `lib.rs`, `Cargo.toml` | `cargo check`, `cargo test --lib` (32), замер пробным тестом (адаптеры и DNS совпали с PowerShell) |
| 2026-11-21 | 1.0.0 | Решения о восстановлении буфера и Double Shift вынесены в чистые функции и покрыты тестами (32 → 40) | `lib.rs` | `cargo test --lib` (40) |
| 2026-11-21 | 1.0.0 | Версия из `package.json` (`tauri.conf.json` → `../package.json`), `CHANGELOG.md`; BOM из `package.json` убран | `tauri.conf.json`, `package.json`, `CHANGELOG.md` | `cargo check` (build-скрипт читает версию) |
| 2026-11-21 | 1.0.0 | `logs.rs`, `win_cmd.rs`, `network.rs` вынесены из `lib.rs` (−630 строк), поведение не менялось | `lib.rs`, `logs.rs`, `win_cmd.rs`, `network.rs` | `cargo check`, `cargo test --lib` (40) |
| 2026-11-21 | 1.0.0 | Авто-обновление hosts из Flowseal (блок между маркерами, запись через UAC) и запуск `utils\test zapret.ps1` со скрытым окном и вводом по умолчанию | `lib.rs`, `index.html` | `cargo test --lib` (41), превью всех вкладок |
| 2026-11-21 | 1.0.0 | Пользовательский словарь RU/EN, запоминание отклонённых предложений, тост «Добавить в словарь?» | `lib.rs`, `index.html` | `cargo test --lib` (41), JS-синтаксис, ID-проверка |
| 2026-11-21 | 1.0.0 | Закрыт TOCTOU в UAC: `run_elevated_script` передаёт код через `-EncodedCommand` вместо `.ps1` в `%TEMP%`; добавлен тест Base64 UTF-16LE | `win_cmd.rs` | `cargo test --lib` (41), живой UAC-прогон |
| 2026-11-21 | 1.0.0 | CSP в `tauri.conf.json`: инлайн-стили/скрипты разрешены, внешние источники и `object-src` закрыты, IPC разрешён | `tauri.conf.json` | превью с meta-CSP по всем вкладкам, 0 ошибок консоли |
| 2026-11-21 | 1.0.0 | GitHub Actions CI: fmt, clippy `-D warnings`, тесты, release-сборка на `windows-latest` | `.github/workflows/ci.yml` | локально `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test --lib` (41) |
| 2026-11-22 | 1.0.0 | Консоль: вывод PowerShell декодируется из OEM (cp866), а не только UTF-8 — кириллица в тестах больше не `����`; текст ошибки UAC пишется в отдельный UTF-8-файл | `win_cmd.rs`, `lib.rs`, `Cargo.toml` | `cargo test --lib` (42), байты cp866 в тесте |
| 2026-11-22 | 1.0.0 | Предложение «Добавить в словарь?» добавляет только переведённое слово; исходная опечатка в словарь не попадает | `index.html` | JS-синтаксис, превью |
| 2026-11-22 | 1.0.0 | Перед тестами Zapret появилось подтверждение (до 30 минут, остановка `winws`, IPSet `any`) | `index.html` | превью: «Отмена» — 0 вызовов, «Да» — 1 вызов |
| 2026-11-22 | 1.0.0 | Очередь предложений словаря: список «Предложения словаря», счётчик на вкладке «Свитчер», «Добавить»/«Скрыть»/«Добавить все», дедупликация, лимит 30 | `index.html` | превью: 2 предложения, дубль, добавление из тоста, отказ, «Добавить все» (2 слова) |
| 2026-11-22 | 1.0.0 | Словари RU/EN объединены в один список с меткой языка и ограничением высоты 220 px; список предложений и «отклонённые» собраны в одном блоке | `index.html` | превью: 2 слова, метки RU/EN, удаление, «Добавить все», `max-height: 220px` |
| 2026-11-22 | 1.0.0 | Отклонённое предложение хранит пару слов и возвращается по «↺» (раньше `remove_declined_word` не существовала); отдельный компактный блок не пропадает вместе с очередью; строки списков — фиксированные 32 px | `lib.rs`, `index.html`, `AGENTS.md`, `CHANGELOG.md` | `cargo check`, `cargo test --lib` (44), JS-синтаксис |
| 2026-11-22 | 1.0.0 | P0-безопасность: скрипт вынесен в `app.js`, CSP без `unsafe-inline`; логи и имена файлов выводятся текстом; пути IPC проверяются; файл hosts для UAC — случайное имя + lock; `error_for_status` и проверка тега при скачивании | `lib.rs`, `win_cmd.rs`, `index.html`, `app.js`, `tauri.conf.json`, `AGENTS.md`, `CHANGELOG.md` | `cargo check`, `cargo test --lib` (49), `clippy -D warnings`, `node --check`, релиз; CDP: `app.js` загружен, вкладки работают, 0 CSP-ошибок |
| 2026-11-23 | 1.3.2 | Авто-обновление hosts падало с «файл используется другим процессом»: `ReadAllText` (FileShare.Read) конфликтовал с нашим дескриптором на запись. Чтение вынесено в `ps_read_locked_temp` (FileShare.ReadWrite), запись и удаление по-прежнему заблокированы | `lib.rs`, `AGENTS.md` | `cargo test --lib` (51), PowerShell читает залоченный файл и UTF-8 кириллицу; `fmt`, `clippy -D warnings` |
| 2026-11-23 | 1.3.2 | `npm run redeploy`: подстановка локального ключа подписи из `src-tauri/keys/`, поиск каталога установки по записи деинсталлятора, тихая установка с `/S /D=`, перезапуск; инструкции в README и AGENTS.md | `scripts/redeploy.ps1`, `README.md`, `AGENTS.md` | `npm run redeploy`: `.sig` создан, установлено в `E:\zapret\Zapret Tools` (версия 1.3.2), процесс запущен из каталога установки, `winws` жив |
| 2026-11-23 | 1.3.2 | Blockcheck без прав больше не сыплет `os error 740`: сразу UAC и привилегированный воркер того же бинаря (`--blockcheck-worker`), JSON-задание под lock. Домены внутри стратегии опрашиваются параллельно, добавлена диагностика окружения в духе `service.bat` | `lib.rs`, `main.rs`, `index.html`, `AGENTS.md` | `cargo test --lib` (53), `fmt`, `clippy`; воркер напрямую вернул UTF-8 отчёт; полный UAC-прогон: `OK`, отчёт без предупреждения о правах |
| 2026-11-23 | 1.3.2 | Геометрия окна восстанавливается (разрешения на set-size/set-position, сохранение `innerSize`), минимальный размер 960×680; консоль подстраивает отступ под число строк, убрана неоднородность при 1–2 сообщениях | `app.js`, `index.html`, `tauri.conf.json`, `capabilities/default.json` | превью: 1 строка — 94 px отступа, 13 строк — 212 px; перезапуск сохранения размера/позиции; `node --check` |
| 2026-11-25 | 1.3.3 | Аудит blockcheck: `sc` разбирается по значению состояния (OEM-вывод, любая локаль), конфликты ищутся только по службам из `service.bat`, добавлены BFE и залипший WinDivert; `hosts` предупреждает только о блокирующих `0.0.0.0`/`127.0.0.1`. Ожидание `winws` адаптивное (1,2–2,5 с), клиент без idle-соединений, IPv4 пробуется раньше IPv6 (иначе «чёрная дыра» IPv6 съедала таймаут и стратегия ложно проваливалась); путь `winws.exe` с пробелами больше не даёт `[SKIP]`; файлы задания/результата удаляются, аргументы `-ArgumentList` в кавычках, воркер без аргументов завершается с кодом 2, а не открывает GUI. Консоль: `[WARN]` жёлтый, лимит 100 без потери новой строки, отступ 36 + 1 + тело | `lib.rs`, `main.rs`, `app.js`, `index.html`, `AGENTS.md`, `CHANGELOG.md` | `cargo test --lib` (57), `fmt`, `clippy -D warnings`, `node --check`, превью, воркер на пути с пробелами |
| 2026-11-25 | 1.3.3 | DNS/DoH и блокировка QUIC больше не занимают главный поток: `set_dns`, `reset_dns`, `toggle_quic_block` стали `async`, UAC-PowerShell идёт через `spawn_blocking` (правило 6); окно остаётся отзывчивым, пока открыт запрос прав | `network.rs`, `AGENTS.md` | `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (57) |
| 2026-11-28 | 1.3.3 | Консольный режим `cli`: агенты и скрипты управляют списками, службой и сетью без окна, ответ в JSON | `cli.rs`, `main.rs`, `lib.rs`, `Cargo.toml`, `AGENTS.md`, `README.md` | `cargo fmt --all -- --check`, `cargo clippy --all-targets -D warnings`, `cargo test --lib` (57); `cli status/versions/lists/get/set` на живом конфиге и временной папке |
| 2026-12-04 | 1.3.3 | Свитчер исправляет односимвольные слова: снят порог `< 2` в `detect_layout_mistake`, поэтому предлоги и местоимения «а», «в», «у», «я» переводятся из чужой раскладки | `lib.rs`, `AGENTS.md` | `cargo check`, `cargo test --lib` (58) |
| 2026-12-04 | 1.3.3 | Совместимость с Zapret 2.0.0: ядро `winws2.exe` распознаётся в скане версий, поиске процесса и разборе стратегий; blockcheck берёт `%YoutubeWSProfile%`/`%YoutubeWSOptions%` из `service.bat`, значения с чужими подстановками очищаются; статус в UI больше не привязан к имени exe | `lib.rs`, `app.js`, `index.html`, `AGENTS.md` | `cargo check`, `cargo test --lib` (62), `node --check` |
| 2026-12-04 | 1.3.3 | Обновления: `download_zapret` качает архив тега (фолбэк main), клиент с connect/общим таймаутом, временные файлы убираются при любом исходе, существующая папка версии отодвигается в `*.backup-<ms>` (с откатом при ошибке) вместо «удалите вручную», флаги `utils\*.enabled` и отключённый IPSet (`any`/`none`) переносятся как были. Приложение: команда `install_app_update` (updater `download_and_install` + `restart`), тост «Установить», проверка раз в 6 ч. Zapret: тихая проверка при старте и раз в 6 ч, тост «Обновить» и версия на кнопке | `lib.rs`, `app.js`, `AGENTS.md` | `cargo check`, `cargo test --lib` (64), `node --check`, `fmt`; архив тега 2.0.0: корень `zapret-discord-youtube-2.0.0` |
| 2026-12-05 | 1.3.3 | Game Filter и YouTube WS применяются только переустановкой службы (в 2.0.0 это аргументы в `ImagePath`), поэтому после сохранения тост показывает кнопку «Переустановить» (`offerServiceReinstall` → `reinstallServiceAndTest`) вместо совета перезапустить службу | `app.js`, `AGENTS.md`, `CHANGELOG.md` | `node --check`, `cargo test --lib` (68), живой прогон после redeploy |
| 2026-12-05 | 1.3.3 | YouTube WS из 2.0.0 в UI: `get_youtube_ws_mode`/`set_youtube_ws_mode` читают и пишут `utils\youtube_ws.enabled` в формате `service.bat` (`mode=ws-disorder|ws-disorder2|ws-fake|disabled`), список в шапке рядом с Game Filter; неизвестное значение в файле трактуется как `ws-disorder`, запись мусора отклоняется | `lib.rs`, `app.js`, `index.html`, `AGENTS.md`, `CHANGELOG.md` | `cargo check`, `cargo test --lib` (68), `node --check`, `clippy -D warnings` |
| 2026-12-05 | 1.3.3 | Автоустановка службы через `service_auto.bat` падала: инъекция `zt_autoinstall` прыгала сразу на `:service_install`, минуя `:game_switch_status`, поэтому `%GameFilterTCP%`/`%GameFilterUDP%` подставлялись пустыми (`--filter-tcp=`, `--wf-tcp-out=...,`), `winws2` завершался, и служба падала с «неожиданно прервана». Добавлен `call :game_switch_status` в инъекцию и ассерт в тест | `lib.rs`, `AGENTS.md` | `cargo check`, `cargo test --lib` (66); живой прогон 2.0.0: ImagePath 4079 симв. побайтово совпал с бэкапом, служба Running, `winws2` 14,6 МБ |
| 2026-12-04 | 1.3.3 | Переустановка службы после обновления Zapret: стратегия читается из реестра (`zapret-discord-youtube`), ищется в новой версии по той же сортировке, что у `service.bat`; если её нет — установка отменяется, старая папка не удаляется. Установка и встроенные тесты идут в одном UAC. `service.bat` запускается через временную неинтерактивную копию `service_auto.bat` (stdin меню непригоден: статус-функции вычитывают поток). Кнопка «Переустановить службу и проверить» в списках; `install_strategy` переведён на тот же путь | `lib.rs`, `app.js`, `index.html`, `AGENTS.md`, `CHANGELOG.md` | `cargo fmt`, `cargo check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (66), `node --check` |
| 2026-12-08 | 1.3.3 | README приведён к текущему состоянию: версия 1.3.3 и 68 тестов вместо 1.3.1/49, описаны Game Filter и YouTube WS, свитчер раскладки, сеть (DNS/DoH, QUIC), hosts, тесты Zapret и Blockcheck, инструменты, диагностика; в раздел `cli` добавлены `strategies`, `service`, `interfaces`, `dns`, `quic`, `log`; в артефактах исправлено имя инсталлятора на 1.3.3 | `README.md`, `AGENTS.md` | `cargo test --lib` (68), `git describe` (6 коммитов после тега), время артефактов сборки |
| 2026-12-08 | 1.3.4 | Версия поднята до 1.3.4, чтобы шесть коммитов после тега `Zapret-Tools-V1.3.3` можно было выпустить обычным релизом: `package.json`, `package-lock.json`, `Cargo.toml`. В `CHANGELOG.md` появился раздел 1.3.4 (Zapret 2.0.0 и `winws2`, Game Filter и YouTube WS, переустановка службы после обновления, консольный режим `cli`), а послетеговые пункты убраны из раздела 1.3.3, в который не входили; README и имя инсталлятора в AGENTS.md переведены на 1.3.4 | `package.json`, `package-lock.json`, `src-tauri/Cargo.toml`, `src-tauri/Cargo.lock`, `CHANGELOG.md`, `README.md`, `AGENTS.md` | `cargo test --lib` (68), `git diff --stat`, поиск остатков 1.3.3 в версиях |
| 2026-12-11 | 1.3.4 | «Отклонённые предложения» в свитчере читались хуже списка предложений: чип показывал только исходное слово и мелкую «↺». Теперь это строки с парой «слово → перевод» и кнопкой «Вернуть», высота списка до 220 px, лишние стили `.chip*` удалены | `app.js`, `index.html`, `AGENTS.md` | `node --check`, CRLF сохранён |
| 2026-12-12 | 1.3.4 | Свитчер «очень часто» вставлял из буфера посторонний текст вместо исправления. Причин было три: `Shift+Insert` вставлял буфер без проверки, что в нём наше слово; прежний текст возвращался через 250 мс, и медленное приложение успевало вставить старую копию; копирование выделения принимало любой текст, даже если Ctrl+Insert ничего не скопировал. Теперь перед вставкой содержимое сверяется с нашим текстом (иначе ввод напрямую через `enigo.text`), возврат идёт через 800 мс и только пока в буфере наш текст, а копирование ждёт смены номера буфера (`GetClipboardSequenceNumber`); успешный `enigo.text` больше не считается неудачей | `src-tauri/src/lib.rs`, `src-tauri/src/clipboard.rs`, `AGENTS.md`, `README.md` | `cargo test --lib` (69), redeploy 1.3.4 и запуск; живой ввод не проверен |
| 2026-12-15 | 1.3.4 | Проверка: русские «в», «и», «а», «он» свитчер не трогает. Они есть в русском словаре (`100_000_russian_wordlist.txt`), а `detect_layout_mistake` сначала проверяет слово в словаре текущего языка и возвращает `None`. Добавлен тест `keeps_russian_short_words_with_embedded_dictionaries` на встроенных словарях: эти слова (и с заглавной) остаются как введены, а `jy` в EN-раскладке по-прежнему даёт «он»; код не менялся | `src-tauri/src/lib.rs`, `AGENTS.md`, `README.md` | `cargo check`, `cargo test --lib` (70), redeploy 1.3.4 и запуск (PID 33100); живой ввод не проверен |
| 2026-12-15 | 1.3.4 | Блок «Обновление ядра Zapret» выглядел странно: кнопка «Переустановить службу и проверить» с `white-space: nowrap` не влезала в сайдбар 264 px и вылезала за карточку вместе с иконкой. Для `.btn-block` (используется только здесь) разрешён перенос текста, высота по контенту (`min-height: 34px`), иконка и спиннер не сжимаются | `src/index.html`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-15 | 1.3.4 | В блоке «Обновление ядра Zapret» кнопки и подсказки читались как несвязанные: одинаковый отступ 8 px между всеми элементами и подсказка второй кнопки говорила про «новую версию». Теперь каждая кнопка с подсказкой в своей группе `.tool-group` (внутри 5 px, между группами 14 px), подсказка переустановки: «Стратегия берётся из реестра; если её нет — установка отменяется» | `src/index.html`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-15 | 1.3.4 | Обновление Zapret и переустановка службы — разные действия, поэтому в сайдбаре две отдельные карточки `.tool-box`: «Обновление ядра Zapret» и «Служба Zapret» (каждая со своей кнопкой и подсказкой) | `src/index.html`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-15 | 1.3.4 | Интерфейс перегружен: сверху появилась браузерная панель из двух вкладок `.workspace-tab` — «Zapret» (статус-панель, служба, фильтры, вложенные разделы без «Свитчера») и «Свитчер» (только его настройки и бейдж предложений). Блок `#tab-switcher` перенесён в `#workspace-switcher`; переключение вложенных вкладок в `app.js` ограничено `#workspace-zapret`, чтобы не гасить свитчер | `src/index.html`, `src/app.js`, `AGENTS.md` | `node --check src/app.js`, баланс `<div>`; живой вид не проверен |
| 2026-12-16 | 1.3.4 | «а ты кто» в EN-раскладке (`f ns rnj`) превращалось в «f ns кто»: `f` и `ns` есть в английском списке как мусорные токены, и автозамена их не трогала. Теперь для латинских слов до 2 букв решает русский словарь, а настоящие английские «vs», «er», «ye» и пользовательский словарь слово защищают. Добавлен тест `fixes_short_latin_words_with_embedded_dictionaries` | `src-tauri/src/lib.rs`, `AGENTS.md` | `cargo check`, `cargo test --lib`, redeploy; живой ввод не проверен |
| 2026-12-16 | 1.3.4 | «Переустановить службу и проверить» падало на тестах: `test zapret.ps1` отказывается работать, если служба `zapret` установлена. Теперь в одном повышенном скрипте служба ставится, затем снимается вместе с драйверами WinDivert и winws, идут тесты, а в `finally` служба возвращается на ту же стратегию. Добавлен тест `reinstall_test_body_removes_service_before_tests_and_restores_it_after` | `src-tauri/src/lib.rs`, `AGENTS.md` | `cargo check`, `cargo test --lib` (72), redeploy; живой прогон не проверен |
| 2026-12-16 | 1.3.4 | `cargo fmt --check` падал на строке 3695 (`switcher_log` про перехваченный буфер) — форматирование приведено к `rustfmt`, шаг fmt в CI снова зелёный; поведение не менялось | `src-tauri/src/lib.rs`, `AGENTS.md` | `cargo fmt --check`, `cargo check`, `cargo test --lib` (72) |
| 2026-12-16 | 1.3.4 | В AGENTS.md добавлено правило: перед пушем прогонять `cargo fmt --check` и `cargo clippy --all-targets -- -D warnings`, чтобы CI не падал на шаге Format | `AGENTS.md` | проверки: fmt, clippy, тесты |
| 2026-12-16 | 1.3.4 | `lib.rs` разбит: сканирование версий и списки вынесены в `versions.rs` (`VersionInfo`, `FileInfo`, `scan_versions`, `read_list_files`/`read_list_file`/`write_list_file`, `merge_text`, `split_zapret_line`, `validate_list`, `smart_parse_domains`, `clean_and_validate`, `consolidate_subdomains`, `domain_regex`). Только движение кода: команды в `generate_handler!` идут как `versions::*`, имена прокинуты через `pub(crate) use`; поведение и число тестов не менялись | `src-tauri/src/lib.rs`, `src-tauri/src/versions.rs`, `AGENTS.md` | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (72) |
| 2026-12-16 | 1.3.4 | `lib.rs` разбит дальше: hosts и авто-обновление hosts вынесены в `hosts.rs` (`HostsState`, `hosts_file_path`, `split_hosts_entries`, `validate_hosts_entry`, `read_hosts`, `update_hosts`, `sanitize_auto_hosts`, `apply_auto_hosts_block`, `auto_update_hosts`). Только движение кода: команды в `generate_handler!` идут как `hosts::*`, тесты hosts берут помощники из `crate::hosts`, число тестов не изменилось | `src-tauri/src/lib.rs`, `src-tauri/src/hosts.rs`, `AGENTS.md` | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (72) |
| 2026-12-16 | 1.3.4 | `lib.rs` разбит дальше: blockcheck и диагностика окружения вынесены в `blockcheck.rs` вместе с тестами `blockcheck_parser_tests` (`BlockcheckReport`, разбор .bat, `run_strategy_blockcheck`, `run_blockcheck`, `run_blockcheck_worker`, `save_blockcheck_strategy`, `EnvironmentChecks`, `hosts_blocks_youtube`). Только движение кода: команды в `generate_handler!` идут как `blockcheck::*`, `run_blockcheck_worker` открыт для `main.rs`, `is_running_as_admin` стал `pub(crate)`; число тестов не изменилось | `src-tauri/src/lib.rs`, `src-tauri/src/blockcheck.rs`, `AGENTS.md` | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (72) |
| 2026-12-16 | 1.3.4 | `lib.rs` разбит: свитчер раскладки вынесен в `switcher.rs` вместе с тестами `switcher_tests`, `clipboard_restore_tests`, `double_shift_tests`, `declined_word_tests` (`SwitcherState`, команды конфигурации и словаря, `run_switcher_listener`, `replace_word`, буфер и восстановление, `ensure_keyboard_layout`, словари). Только движение кода: команды в `generate_handler!` идут как `switcher::*`, в корень проброшены `SwitcherState`, `lock_switcher`, `load_dictionaries`, `start_switcher_thread`, `DICTIONARIES`, `now_ms`, `normalize_for_lookup`; `exclusion_matches`, `get_active_process_name`, `simulate_layout_switch` стали `pub(crate)`; число тестов не изменилось | `src-tauri/src/lib.rs`, `src-tauri/src/switcher.rs`, `AGENTS.md` | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (72) |
| 2026-12-17 | 1.3.4 | README: 70 → 72 теста; CHANGELOG 1.3.4: раздел «Структура кода» о разбиении `lib.rs` на `versions.rs`, `hosts.rs`, `blockcheck.rs`, `switcher.rs` | `README.md`, `CHANGELOG.md`, `AGENTS.md` | git diff, число тестов из `cargo test --lib` (72) |
| 2026-12-17 | 1.3.4 | `cli status --root PATH` игнорировал `--root`, если в конфиге задан корень: теперь `--root` важнее конфига, как в остальных командах | `src-tauri/src/cli.rs`, `AGENTS.md` | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (72), `cli status --root` |
| 2026-12-17 | 1.3.4 | `cli` молча принимал неизвестные опции (`--rooot`): теперь опечатка даёт ошибку вызова (код 2). Известные `--raw`/`--doh` — без значения, остальные требуют значение; добавлены тесты `args_tests` (72 → 74) | `src-tauri/src/cli.rs`, `README.md`, `AGENTS.md` | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (74) |
| 2026-12-17 | 1.3.4 | Тост «Словари свитчера не загружены» советовал проверить интернет, хотя словари встроены в бинарь. Текст заменён на совет перезапустить приложение и посмотреть диагностику | `src/app.js`, `AGENTS.md` | `node --check src/app.js` |
| 2026-12-17 | 1.3.4 | `logs.rs`: ветка `#[cfg(not(windows))]` ссылалась на перенесённый `now_ms` без импорта и не собралась бы вне Windows; теперь время берётся из `SystemTime` на месте | `src-tauri/src/logs.rs`, `AGENTS.md` | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (74) |
| 2026-12-17 | 1.3.4 | «Сменить папку» оставлял активной версию из старого корня: списки и запись шли по старому пути (и падали с «Путь вне выбранной папки»). Теперь при смене корня активная версия сбрасывается и выбирается первая из нового; если версий нет — подпись и блок списков очищаются | `src/app.js`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-17 | 1.3.4 | Вкладка «Инструменты» показывала ядро Zapret 2.0.0 (`winws2.exe`) как запускаемый инструмент, а запущенный `winws2` — как процесс с кнопкой «Остановить»: `list_tools` пропускал только `winws.exe`, `find_tool_processes` не фильтровал ядро. Теперь оба используют `is_winws_exe`; добавлен тест `tools_tests` (74 → 75) | `src-tauri/src/lib.rs`, `README.md`, `AGENTS.md` | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (75) |
| 2026-12-17 | 1.3.4 | Списки: быстрый клик по другому файлу мог получить содержимое предыдущего (гонка двух `setTimeout` в `selectListFile`) — добавлен номер запроса и путь версии на момент клика; «Сохранить» без активной версии падал на `state.activeVersion.path` — добавлена проверка. Свитчер: «Добавить все» очищал список предложений даже у слов, которые не удалось добавить, — теперь неудавшиеся остаются в списке | `src/app.js`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-17 | 1.3.4 | `manage_service` подставлял путь к `service.bat` в `-Command` без экранирования одинарных кавычек: путь с апострофом (`C:\Users\O'Brien\...`) ломал UAC-команду. Сборка команды вынесена в `build_manage_service_command` с удвоением кавычек; добавлен тест `service_command_tests` (75 → 76) | `src-tauri/src/lib.rs`, `README.md`, `AGENTS.md` | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (76) |
| 2026-12-17 | 1.3.4 | Обновление Zapret: флаги `utils` (`check_updates`, `game_filter`, `youtube_ws`), выключенные в старой версии (файла нет), оставались включёнными из архива новой. Теперь `sync_utils_flags` копирует включённые флаги и удаляет отсутствовавшие; добавлен тест. Создание ярлыка в меню Пуск экранирует апостроф в пути через `ps_quote` (тест) | `src-tauri/src/lib.rs`, `README.md`, `AGENTS.md` | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (78) |
| 2026-12-17 | 1.3.4 | Проверка обновлений Zapret не запускалась, если папку Zapret выбрали уже после старта окна: `scheduleZapretUpdateCheck()` вызывался только в `init`, теперь и при выборе активной версии в `scanVersions`. Свитчер: начальное состояние CapsLock читается из системы, иначе при включённом до запуска CapsLock регистр слов и Double Shift определялись неверно | `src/app.js`, `src-tauri/src/switcher.rs`, `AGENTS.md` | `node --check src/app.js`, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (78) |
| 2026-12-17 | 1.3.4 | `cli status --root PATH` сканировал версии по `--root`, но в JSON поле `config.root_path` показывало старый путь из конфига. Введён общий `effective_root`, `status` выводит действующий корень; добавлен тест (78 → 79) | `src-tauri/src/cli.rs`, `README.md`, `AGENTS.md` | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (79) |
| 2026-12-17 | 1.3.4 | Новый файл списка (запись, восстановление из корзины, `sync_github`, `cli set`) всегда попадал в `zapret-data/lists/`, даже если сборка использует `lists/`. Путь выбирает общий `list_file_path`: существующий файл остаётся на месте, новый идёт в имеющуюся папку версии; добавлен тест (79 → 80) | `src-tauri/src/versions.rs`, `src-tauri/src/lib.rs`, `README.md`, `AGENTS.md` | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (80) |
| 2026-12-17 | 1.3.4 | После смены активной версии в панели оставался выбранный файл от старой: если такого файла в новой версии нет, редактор и «Сохранить» работали с чужим именем. `loadListsTab` сбрасывает выбор и отменяет незавершённое чтение | `src/app.js`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-17 | 1.3.4 | Ошибка `scan_versions` при выборе папки или переключении версии уходила в unhandled rejection без сообщения пользователю. Обработчики «Сменить папку» и «Активировать» теперь показывают тост с причиной | `src/app.js`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-17 | 1.3.4 | При старте, если запущена другая версия Zapret, активная версия переключалась на неё, но карточка в списке версий и настройки фильтров оставались от прежней. Теперь вызывается `scanVersions(runningVersion.name)` | `src/app.js`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-17 | 1.3.4 | Кнопка «Сохранить .bat» у найденных Blockcheck стратегий брала текущую активную версию в момент клика: после переключения версии файл уходил не в ту сборку. Путь версии запоминается при показе результата | `src/app.js`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-17 | 1.3.4 | `cli` принимал `--raw=1`/`--doh=x` как обычный флаг и молча игнорировал значение. Теперь булевы опции со значением отклоняются с ошибкой вызова (код 2); добавлен тест (80 → 81) | `src-tauri/src/cli.rs`, `README.md`, `AGENTS.md` | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (81) |
| 2026-12-17 | 1.3.4 | Повторный вызов `showConfirm` поверх открытого окна перезаписывал обработчики кнопок: первый запрос никогда не получал ответ и его действие зависало. Теперь прежний запрос считается отменённым | `src/app.js`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-17 | 1.3.4 | Автопроверка списка после ввода могла прийти с ответом для старого текста и подсветить ошибки на уже исправленном файле. Ответ применяется, только если текст с момента запроса не менялся | `src/app.js`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-17 | 1.3.4 | Свитчер, список предложений: при ошибке сохранения отказа предложение всё равно исчезало из списка, а кнопки «Добавить»/«Скрыть»/удаления слова/«Вернуть» оставались заблокированными. `declineCustomWord` возвращает результат, элементы остаются в списке и кнопки разблокируются при ошибке | `src/app.js`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-17 | 1.3.4 | «Объединить папки» с совпадающими или вложенными путями уходила в бесконечную рекурсию `merge_dirs` (создавала папки, пока не кончится место/путь). `merge_folders` проверяет существование и пересечение папок после канонизации; добавлен тест (81 → 82) | `src-tauri/src/lib.rs`, `README.md`, `AGENTS.md` | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (82) |
| 2026-12-17 | 1.3.4 | Кнопка «Переустановить службу и проверить» перенесена из карточки сайдбара «Списки» в строку «Служба Windows» рядом с «Установить/Старт/Стоп/Удалить»: это действие той же службы. Подсказка перенесена в `title`, подпись сокращена до «Переустановить» | `src/index.html`, `src/app.js`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-17 | 1.3.4 | Быстрое добавление доменов без выбранного файла писало в скрытое поле редактора, а ошибки `smart_parse_domains`, `clean_and_validate` и `merge_folders` уходили в unhandled rejection без сообщения. Добавлены проверка выбранного файла и тосты об ошибках | `src/app.js`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-17 | 1.3.4 | Дизайн-проход: второстепенные настройки службы (фильтры, порты, YouTube WS, обновления) свёрнуты под строку «Настройки службы» с краткой сводкой состояния и запоминанием в `localStorage`; убрана дублирующая строка «Активная версия» над списками; в редакторе — Enter в поле быстрого добавления, Ctrl+S сохраняет файл, подсказка пустого редактора «Выберите файл в левой панели» | `src/index.html`, `src/app.js`, `AGENTS.md` | `node --check src/app.js`; макет проверен в headless-браузере, живой вид в приложении не проверен |
| 2026-12-17 | 1.3.4 | Свитчер: при ошибке `update_switcher_config` тумблер включения и добавление/удаление исключения откатываются (раньше интерфейс показывал применённое состояние и слал тост об успехе). Сеть: «Сбросить на автоматический» блокируется на время запроса — повторный клик больше не запускает второй UAC | `src/app.js`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-17 | 1.3.4 | Смена режима Game Filter при ошибке сохранения откатывается к прежнему значению (раньше селект показывал несохранённый режим) | `src/app.js`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-17 | 1.3.4 | Повторный клик по действию в тосте до его исчезновения больше не запускает действие дважды; окно подтверждения закрывается по Escape | `src/app.js`, `AGENTS.md` | `node --check src/app.js`; живой вид не проверен |
| 2026-12-17 | 1.3.4 | Создание ярлыка в меню Пуск: ошибка PowerShell больше не выдаётся за успех, а ошибка invoke показывается тостом | `src-tauri/src/lib.rs`, `src/app.js`, `AGENTS.md` | `node --check src/app.js`, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (82); живой вид не проверен |
| 2026-12-18 | 1.3.4 | «Переустановить» больше не запускает тесты: команда `reinstall_service` только переустанавливает службу на стратегии из реестра. Тесты перенесены из вкладки «Версии» в отдельную вкладку «Тесты»; `run_zapret_tests` при установленной службе снимает её перед тестами и возвращает на ту же стратегию в `finally`. Тест `tests_with_service_body_removes_service_and_restores_it_after` (82) | `src-tauri/src/lib.rs`, `src/app.js`, `src/index.html`, `AGENTS.md` | `node --check src/app.js`, `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (82); живой вид не проверен |
| 2026-12-18 | 1.3.4 | Свитчер: короткий русский обрывок без слова в словаре («ег» после удаления «о» из «его») автозаменялся в мусорный английский токен («tu») и уводил раскладку в английскую. Теперь короткие слова RU→EN (1–2 буквы) меняются только на настоящие английские слова из списка `REAL_ENGLISH_SHORT_WORDS` (или пользовательского словаря); односимвольные обрывки не трогаются. Тот же список используется для защиты коротких английских слов при EN→RU; добавлен тест `does_not_fix_short_russian_fragments_to_english_junk` (82 → 83) | `src-tauri/src/switcher.rs`, `README.md`, `AGENTS.md` | `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (83); живой вид не проверен |
| 2026-12-19 | 1.3.4 | Свитчер: автозамена не срабатывала, если в конце слова оставался знак, который в целевой раскладке тоже знак («ghbdtn&» → «привет?», «ghbdtn?» → «привет,»): слово искалось в словаре вместе со знаком и не находилось. Теперь словарь проверяется по слову без крайних небуквенных знаков; добавлен тест `detects_word_with_target_punctuation` (83 → 84) | `src-tauri/src/switcher.rs`, `README.md`, `AGENTS.md` | `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (84); живой ввод не проверен |
| 2026-12-19 | 1.3.4 | Свитчер: добавлено предсказание раскладки по ходу ввода, как в Caramba: если набранное ещё не является началом слова текущего языка, а перевод по клавишам — начало слова другого языка, слово сразу заменяется и раскладка переключается («ghbd» → «прив»). Минимум 3 буквы, только буквы; `Dictionaries` хранит отсортированные списки для быстрой проверки начала слова; тест `predicts_layout_while_typing` (84 → 85) | `src-tauri/src/switcher.rs`, `README.md`, `AGENTS.md` | `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (85); живой ввод не проверен |
| 2026-12-20 | 1.3.4 | Свитчер: каждая правка раскладки и возврат прежнего текста засоряли историю буфера (Win+V). Теперь `set_text` помечает запись форматами `ExcludeClipboardContentFromMonitorProcessing`, `CanIncludeInClipboardHistory` и `CanUploadToCloudClipboard` (значение 0), и история/облачный буфер её не сохраняют; тест `history_exclusion_formats_are_registered` (85 → 86) | `src-tauri/src/clipboard.rs`, `README.md`, `AGENTS.md` | `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib` (86); живой вид и ввод не проверены |
| 2026-12-20 | 1.3.4 | Ложное срабатывание Defender (`Trojan:Win32/Bearfoos.B!ml`) на свежую сборку. Добавлен NSIS-хук `src-tauri/windows/hooks.nsh`: перед копированием файлов (кроме тихой установки) спрашивает, добавить ли папку установки в исключения Windows Defender, и через UAC-`powershell` выполняет `Add-MpPreference -ExclusionPath`; в README — раздел «Если антивирус ругается» | `src-tauri/windows/hooks.nsh`, `src-tauri/tauri.conf.json`, `README.md`, `AGENTS.md` | `scripts/redeploy.ps1` (сборка NSIS с хуком, тихая установка, exit 0); проверка хука в интерактивной установке не выполнена |
| 2026-12-21 | 2.0.0 | Zapret Tools превращён в хаб с аддонами. Хаб (Tauri 2) хранит только менеджер аддонов, UI-оболочку и свои настройки; утилиты `zapret` и `switcher` вынесены в отдельные workspace-крейты `addons/zapret` и `addons/switcher` с собственными exe-бэкендами (JSON-RPC по stdin/stdout через `addons/addon-shim` и no-op `addons/addon-macros`), фрагментами UI (`ui/index.html`, `ui/panel.js`) и манифестами. `src-tauri/src/addons.rs` — установка/удаление/включение/перезапуск, протокол `addon` (`http://addon.localhost/<id>/<файл>`), миграция старого конфига. Фронтенд хаба: `src/hub-api.js` (`window.ZapretHub`), `src/hub.js`, новый `src/index.html`; `src/app.js` удалён, его код в `panel.js` аддонов. `gen_dispatcher.py` генерирует `dispatch.rs`; `package-addons.py` пакует `dist/addons/<id>-addon-<версия>.zip`; redeploy/CI/release обновлены под workspace и пакеты аддонов. Версия 2.0.0, `cargo test --workspace --lib`: 87 тестов (33 свитчер + 48 zapret + 6 хаб) | `Cargo.toml`, `src-tauri/src/*`, `src/*`, `addons/*`, `scripts/*`, `.github/workflows/*`, `README.md`, `AGENTS.md`, `CHANGELOG.md` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` (87), `node --check` для `hub-api.js`, `hub.js`, `panel.js`; `package-addons.py` и установка пакетов в изолированный `APPDATA` — см. итог; живой вид и ввод UI не проверены |
| 2026-12-22 | 2.0.0 | Добавлен аддон «Avalon Atlas» (`addons/avalon`): поиск карт, OCR мыши и области (Win32 `RegisterHotKey`, нативное окно выбора области на GDI, Tesseract), предпросмотр карты, копирование сведений, настройки горячих клавиш и языка (ru/zh/en). Бэкенд `avalon-addon` работает через addon-shim, 7 команд генерирует `gen_dispatcher.py`; UI — `#workspace-avalon` (`ui/index.html`, `panel.js`, `style.css`), манифест со `style`, 472 ресурса (~89 МБ) из `resources/` попадают в корень zip через `package-addons.py`. `cargo test --workspace --lib`: 103 теста (16 avalon + 33 свитчер + 48 zapret + 6 хаб) | `Cargo.toml`, `Cargo.lock`, `addons/avalon/*`, `scripts/*`, `.github/workflows/ci.yml`, `README.md`, `AGENTS.md`, `CHANGELOG.md` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` (103), `node --check` для JS; `package-addons.py` и установка пакета — см. итог; живой вид и ввод UI не проверен |
| 2026-12-22 | 2.0.0 | Avalon Atlas: удобнее в игре. После OCR по горячей клавише лучшая карта сразу копируется в буфер обмена (WinAPI, запись не попадает в историю Win+V; отключается `auto_copy`), поверх игры на мониторе активного окна показывается подсказка без перехвата фокуса и кликов (отдельное Win32-окно `hud.rs`, отключается `show_overlay`), в настройках — переключатель «Окно хаба поверх игры» (`always_on_top`, Tauri `setAlwaysOnTop`). События `ocr-results`/`ocr-error` и `get_ocr_state` получили поле `copied`, в `panel.js` — строки о копировании и три новых переключателя. `cargo test --workspace --lib`: 106 тестов (19 avalon + 33 свитчер + 48 zapret + 6 хаб) | `addons/avalon/src/{hud.rs,lib.rs,models/description.rs,models/config.rs,utils/clipboard.rs}`, `addons/avalon/ui/*`, `src-tauri/capabilities/default.json`, `README.md`, `AGENTS.md`, `CHANGELOG.md` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` (106), `node --check`; живой вид подсказки, копирование из игры и окно поверх игры не проверены |
| 2026-12-22 | 2.0.0 | Вкладки аддонов в хабе можно перетаскивать мышью (вкладка «Аддоны» остаётся справа): порядок хранится в localStorage `zapretHub.tabOrder`, при старте открывается первая вкладка из сохранённого порядка. Перетаскивание на pointer-событиях, а не на HTML5 DnD (окно хаба принимает файлы через Tauri), клик после перетаскивания подавляется. Тесты не менялись (106) | `src/hub.js`, `src/index.html`, `README.md`, `AGENTS.md`, `CHANGELOG.md` | `node --check src/hub.js`; живой ввод (перетаскивание мышью) не проверен |
| 2026-12-22 | 2.0.0 | Avalon Atlas: карточка поверх игры получила визуальные обозначения — цветная плашка уровня (T4–T8) и полоса слева в цвет уровня, значок «BR», значки сундуков/подземелий/ресурсов из `static/assets` (webp декодируется `image`, композитится на фон карточки и рисуется через `StretchDIBits`), галочка у строки «Скопировано в буфер обмена», статистика и заметки с переносом строк. Тест `icon_assets_decode_to_bgra` (106 тестов: 19 avalon + 33 свитчер + 48 zapret + 6 хаб) | `addons/avalon/src/{hud.rs,lib.rs,models/description.rs}`, `README.md`, `AGENTS.md`, `CHANGELOG.md` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` (106); живой вид карточки не проверен |
| 2026-12-22 | 2.0.0 | Вкладки аддона Zapret не переключались («Импорт», «Версии», «Корзина», «Тесты» и др.): `#blockcheckModal` был снаружи `#workspace-zapret` и отбрасывался хабом при загрузке UI, из-за чего `panel.js` падал на `$id('blockcheckCancel').onclick` и не назначал обработчики вкладок и Blockcheck. Модалка перенесена внутрь `#workspace-zapret`. Тесты не менялись (106) | `addons/zapret/ui/index.html`, `CHANGELOG.md`, `AGENTS.md` | `node --check addons/zapret/ui/panel.js`, `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` (106); переключение всех вкладок, модалка Blockcheck и запрос подтверждения тестов проверены в WebView2, полный прогон тестов с UAC не запускался |
| 2026-12-22 | 2.0.0 | Инструменты Zapret: `find_tool_processes` ищет запущенные процессы по имени exe из папки сборки (а не только по папке), поэтому `TgWsProxy_windows.exe` из другой папки (например, загрузок) виден как активный; «Остановить» завершает все PID инструмента. Добавлены настройки TgWsProxy (`get_tgws_config`, `save_tgws_config`, `restart_tgws`, модалка «Настройки» в `tab-tools`): чтение и запись `%APPDATA%\TgWsProxy\config.json` с сохранением неизвестных полей, валидация host/port/secret (32 hex)/доменов, генерация secret, перезапуск запущенного прокси из его папки. Тесты `tgws_tests` (+4, всего 110) | `addons/zapret/src/lib.rs`, `addons/zapret/src/dispatch.rs`, `addons/zapret/ui/index.html`, `addons/zapret/ui/panel.js`, `CHANGELOG.md`, `README.md`, `AGENTS.md` | `node --check`, `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` (110) |
| 2026-12-22 | 2.0.0 | Avalon Atlas: значки в быстрой сводке поверх игры выглядели пиксельными. Причина: `load_icon` заранее сжимал 52×51 в 64×64, а `StretchDIBits` рисовал 64→20 без сглаживания (режим GDI по умолчанию). Теперь `load_icon` хранит исходник, `render_icon` готовит Lanczos3-битмап точно под размер (24 px × DPI), `draw_stat_icon` кэширует его по размеру, а `draw_icon` выводит 1:1 через `SetDIBitsToDevice`; тест `icon_assets_render_sharp_to_target_size` | `addons/avalon/src/hud.rs`, `CHANGELOG.md`, `AGENTS.md` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test -p avalon-addon --lib` (19) |
| 2026-12-22 | 2.0.0 | Avalon Atlas: автокопирование в буфер после OCR стало ситуативным — `should_copy_result(auto_copy, results)` копирует карту только при `auto_copy = true` и ровно одном найденном результате; при нескольких совпадениях буфер не меняется. В настройках переключатель «Копировать карту в буфер, если найдена одна карта» (ru/zh/en) и подсказка; тест `copies_only_single_match_when_auto_copy_enabled` (+1, всего в Avalon 20) | `addons/avalon/src/lib.rs`, `addons/avalon/ui/index.html`, `addons/avalon/ui/panel.js`, `CHANGELOG.md`, `AGENTS.md` | `node --check`, `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test -p avalon-addon --lib` (20) |
| 2026-12-22 | 2.0.0 | Лицензии платных аддонов: сервер Cloudflare Workers (D1/KV/R2), хаб (ввод/активация/проверка ключа, блокировка платных аддонов), манифест `paid`, CLI `license-status/activate/check`, документация `cloudflare/license-worker/README.md` | `src-tauri/src/licenses.rs`, `src-tauri/src/addons.rs`, `src/hub.js`, `src/index.html`, `cloudflare/license-worker/*` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib`, `node --check`, `node --test cloudflare/license-worker/test/worker.test.mjs` |
| 2026-12-22 | 2.0.0 | Лицензии платных аддонов: исправлено состояние при установке/включении платного аддона без лицензии (ставится выключенным, при отказе включения конфиг не меняется, UI обновляет список и не пишет «не удалось установить»); бесплатные аддоны стартуют сразу, платные — после `startup_check`; при неудачной проверке/активации/удалении ключа запущенные платные аддоны без лицензии останавливаются; перевод `device_not_found`; убраны отладочные `console.log` из тестов Worker; `hub.js` возвращены LF и ровные отступы; тест `paid_addon_installs_disabled_without_license` | `src-tauri/src/addons.rs`, `src-tauri/src/lib.rs`, `src-tauri/src/licenses.rs`, `src/hub.js`, `cloudflare/license-worker/test/worker.test.mjs`, `CHANGELOG.md`, `AGENTS.md` | `node --check`, `node --test cloudflare/license-worker/test/worker.test.mjs` (5), `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` (12 в хабе) |
| 2026-12-22 | 2.0.0 | Лицензии: `addon-install` из CLI теперь ставит через `AddonManager::install`, поэтому платный аддон без подходящей лицензии ставится выключенным (раньше CLI включал его в обход проверки). Проверено end-to-end с локальным Worker и платным пакетом `switcher`: без лицензии/с ключом от другого аддона `enabled=false`, с подходящим ключом `enabled=true` | `src-tauri/src/addons.rs`, `CHANGELOG.md`, `AGENTS.md` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` |

| 2026-12-23 | 2.0.0 | Платный аддон: хаб скачивает пакет с сервера лицензий по токену и отпечатку устройства (`/download`) и ставит существующим установщиком; кнопка «Скачать <id>» в блоке лицензии; платный аддон без лицензии ставится выключенным без ошибки установки. Исходники аддонов вынесены в отдельные репозитории: Avalon — закрытый `Zapret-tools-Avalon` (`paid: true`), Zapret и Switcher — открытые `Zapret-tools-Zapret` / `Zapret-tools-Switcher`; из публичного хаба `addons/` удалён, workspace/CI/release/redeploy обновлены | `src-tauri/src/licenses.rs`, `src-tauri/src/addons.rs`, `src-tauri/src/lib.rs`, `src/hub.js`, `src/index.html`, `Cargo.toml`, `.github/workflows/*`, `scripts/redeploy.ps1`, `README.md`, `cloudflare/license-worker/README.md`, `CHANGELOG.md` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` (13), `node --check`, `node --test cloudflare/license-worker/test/worker.test.mjs` (5) |
| 2026-12-23 | 2.0.0 | Деплой сервера лицензий: Cloudflare Worker задеплоен на https://zapret-license.degor300807.workers.dev (D1 `zapret-license`, KV `TOKENS`, схема применена, секрет `ADMIN_TOKEN` задан); адрес прописан в `DEFAULT_LICENSE_API`. R2 заменён на KV (нужна карта): пакеты режутся на части по 20 МБ (`scripts/upload-package.mjs`, ключи `addon:<addon>:<file>:meta` и `:chunk:<i>`), Worker отдаёт их потоком. Свежий пакет `avalon` собран из закрытого репозитория и загружен в KV; проверено end-to-end: ключ → активация → проверка → `/download` (49 680 613 байт, SHA-256 совпал), отказ чужому устройству (409), чужому аддону (403), после отзыва ключа (403) | `cloudflare/license-worker/*`, `src-tauri/src/licenses.rs`, `README.md`, `CHANGELOG.md`, `AGENTS.md` | `node --check`, `node --test cloudflare/license-worker/test/worker.test.mjs` (5), e2e против задеплоенного Worker |
| 2026-12-23 | 2.0.1 | Ключ лицензии скрыт в интерфейсе и выводе `license-status`: `mask_key` в `status_from` отдаёт `••••-••••-••••-XXXX`, `hub.js` не подставляет ключ в поле ввода (placeholder «Ключ скрыт: …»); добавлена инструкция пользователя `GUIDE.md` (установка хаба, активация ключа, Avalon Atlas, офлайн, ошибки); версия 2.0.1 | `src-tauri/src/licenses.rs`, `src/hub.js`, `GUIDE.md`, `README.md`, `CHANGELOG.md`, `package.json`, `src-tauri/Cargo.toml`, `Cargo.lock`, `AGENTS.md` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` (14), `node --check src/hub.js`, e2e против задеплоенного Worker |
| 2026-12-23 | 2.0.1 | Релизы аддонов: в репозиториях `Zapret-tools-Avalon`, `Zapret-tools-Zapret`, `Zapret-tools-Switcher` добавлен workflow `release.yml` (тег `v*` → тесты, `package-addons.py`, GitHub Release с zip), исправлен UTF-8 stdout в `package-addons.py` для раннера Windows; в README хаба и `GUIDE.md` — прямые ссылки на Releases. Опубликованы релизы `v1.0.0` с `avalon-addon-1.0.0.zip`, `zapret-addon-1.0.0.zip`, `switcher-addon-1.0.0.zip` | `README.md`, `GUIDE.md`, репозитории аддонов (`.github/workflows/release.yml`, `scripts/package-addons.py`, `README.md`, `.gitignore`) | workflow Release в трёх репозиториях (success), zip проверены `unzip -t` и манифестами |
| 2026-12-25 | 2.0.7 | NSIS-хук `src-tauri/windows/hooks.nsh` возвращён (подключён через `installerHooks`): при обычной установке спрашивает, добавить ли в исключения Windows Defender папку установки и папку аддонов `%APPDATA%\com.zapret.tools`, и через UAC-`powershell` выполняет `Add-MpPreference -ExclusionPath` и `-ExclusionProcess` для `zapret-tools.exe` и `zapret-addon.exe`. Текст вопроса спокойнее, тихая установка и автообновление вопрос не показывают. Версия 2.0.7 | `src-tauri/windows/hooks.nsh`, `src-tauri/tauri.conf.json`, `README.md`, `GUIDE.md`, `package.json`, `src-tauri/Cargo.toml`, `Cargo.lock`, `AGENTS.md` | `JSON.parse(tauri.conf.json)`, сборка NSIS в релизном workflow; интерактивная установка не запускалась |
| 2026-12-25 | 2.0.8 | Установщик объясняет простыми словами, что Defender ругается только на аддоны (хаб безопасен), и просит согласие на добавление папки установки и папки аддонов в исключения; при отказе показывает предупреждение, что Defender может удалить аддоны и ими нельзя будет пользоваться | `src-tauri/windows/hooks.nsh`, `README.md`, `package.json`, `src-tauri/Cargo.toml`, `Cargo.lock`, `AGENTS.md` | `JSON.parse(tauri.conf.json)`, сборка NSIS в релизном workflow; интерактивная установка не запускалась |
| 2026-12-25 | 2.0.8 | Проверка хаба на баги: (1) переустановка/обновление выключенного бесплатного аддона больше не включает его обратно (`AddonManager::install`); (2) аддон с пропавшим файлом бэкенда (например, удалён антивирусом) остаётся в списке менеджера, а не исчезает (`scan_addons`); (3) завершившийся процесс аддона больше не считается запущенным (`is_running` проверяет `try_wait`), поэтому следующий вызов перезапускает его; (4) `install_free_addon` не принимает платный `avalon` (в `addon_repo` только `zapret` и `switcher`); (5) истёкшая сессия лицензии (`unknown_token`) автоматически переактивируется сохранённым ключом; (6) после активации ключа установленный платный аддон включается сам; (7) `hub.js`: периодическая проверка лицензии раз в 6 часов, обновление списка аддонов после проверки (закрывает вкладку отключённого платного аддона), откат тумблера автообновлений при ошибке, нет ложного тоста «Лицензия действительна» при ошибке связи; README: 18 тестов. Тесты: 18 (+3) | `src-tauri/src/addons.rs`, `src-tauri/src/licenses.rs`, `src/hub.js`, `README.md`, `AGENTS.md` | `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace --lib` (18), `node --check src/hub.js src/hub-api.js`, `node --test cloudflare/license-worker/test/worker.test.mjs` (5); живой UI и переактивация лицензии на сервере не проверены |
| 2026-12-25 | 2.0.9 | Выпуск 2.0.9 с исправлениями хаба из записи выше: версия в `package.json`, `src-tauri/Cargo.toml`, `Cargo.lock`, README; запись в `CHANGELOG.md` | `package.json`, `src-tauri/Cargo.toml`, `Cargo.lock`, `README.md`, `CHANGELOG.md`, `AGENTS.md` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` (18), `node --check src/hub.js`, релизный workflow на теге `Zapret-Tools-V2.0.9` |
| 2026-12-25 | 2.0.9 | Проверка хаба и улучшения: (1) брошенные папки `addons/.staging-*` старше часа удаляются при старте (`cleanup_stale_staging`), а `install_from_dir` убирает staging и при ошибке `finish_install`; (2) временный zip после установки/обновления удаляется при любом исходе, включая сбой задачи; (3) пакет с GitHub Releases читается кусками с пределом 200 МБ; (4) лог `%TEMP%\zapret-tools-hub.log` ротируется в `.1` при 2 МБ; (5) `check_config` сохраняет `last_error` и `checked_at` при сбое связи, льготный период `valid_until` не сбрасывается; (6) `hub.js`: в статусе лицензии имя аддона вместо id, обновление статуса после списка аддонов. Тесты: 19 (+1) | `src-tauri/src/addons.rs`, `src-tauri/src/licenses.rs`, `src/hub.js`, `README.md`, `AGENTS.md` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` (19), `node --check src/hub.js`; живой UI на 2.0.9 не пересобирался |
| 2026-12-25 | 2.0.9 | Второй проход по хабу: (1) при ошибке связи `activate_config` сохраняет `last_error` и `checked_at`; (2) офлайн-льгота `valid_until` сбрасывается только при явном отказе лицензии (`is_license_denial`: отзыв, срок, чужое устройство), а не на любой 4xx (429/408/404 больше не отнимают лицензию); (3) замена папки аддона идёт через `.backup-*` с возвратом старой версии при ошибке, брошенные `.backup-*` тоже чистятся; (4) процесс аддона убивается, если не удалось забрать его каналы; (5) UAC-запуск службы из трея скрывает окно cmd (`-WindowStyle Hidden`); (6) `hub.js`: блокировка кнопок карточки (`addonBusy`) от двойного клика, общий `withTimeout` из `hub-api.js`; (7) сервер лицензий сравнивает админ-токен без раннего выхода; (8) README: тесты 20 и артефакты 2.0.9, AGENTS: версия в разделе 6. Тесты: 20 (+1) | `src-tauri/src/licenses.rs`, `src-tauri/src/addons.rs`, `src-tauri/src/lib.rs`, `src/hub.js`, `cloudflare/license-worker/src/index.js`, `README.md`, `AGENTS.md` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` (20), `node --check src/hub.js`, `node --test cloudflare/license-worker/test/worker.test.mjs` (5); живой UI не проверен |
| 2026-12-25 | 2.0.9 | Документы и CI: CI гоняет clippy по workspace и тесты сервера лицензий, `GUIDE.md` — установщик 2.0.9 и название аддона в статусе; `loadAddon` убирает стиль и разметку при ошибке загрузки; `CHANGELOG.md` — раздел «Не выпущено» | `.github/workflows/ci.yml`, `GUIDE.md`, `src/hub.js`, `CHANGELOG.md`, `AGENTS.md` | `node --check src/hub.js`, `node --test cloudflare/license-worker/test/worker.test.mjs` (5), `cargo fmt --all -- --check` |
| 2026-12-25 | 2.0.9 | Отпечаток устройства кэшируется на процесс (`device_identity_cached`, `OnceLock`) — проверка лицензии и скачивание больше не запускают PowerShell каждый раз; брошенная резервная копия `.backup-<id>-<stamp>` без основной папки аддона восстанавливается при старте вместо удаления | `src-tauri/src/licenses.rs`, `src-tauri/src/addons.rs`, `CHANGELOG.md`, `AGENTS.md` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` (20) |
| 2026-12-25 | 2.0.9 | В лог ошибок сети теперь пишется вся цепочка причин (`describe_request_error` в `post_json` и `download_package`): раньше было только «error sending request for url». Проверка на живом хабе: пересобран и установлен (`npm run redeploy`), на старте лицензия проверилась успешно (`checked_at` обновлён, `last_error` пуст), аддоны запущены; раньше в логе на каждом старте было «Сервер лицензий недоступен», консольный `license-check` при этом работал | `src-tauri/src/licenses.rs`, `AGENTS.md` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` (20), `npm run redeploy`, `license-check`, лог `zapret-tools-hub.log` |
| 2026-12-24 | 2.0.9 | Переустановка хаба требует подтверждения в redeploy.ps1. Агентам запрещено запускать установку, перезапуск, коммит и push без явного разрешения пользователя. |
| 2026-12-26 | 2.0.9 | Загрузка платного аддона с сервера лицензий читается кусками с пределом 200 МБ: `Content-Length` и сумма кусков проверяются до накопления тела в памяти (раньше `response.bytes()` скачивал ответ целиком, а предел проверялся после). Как у бесплатных аддонов с GitHub | `src-tauri/src/licenses.rs`, `CHANGELOG.md`, `AGENTS.md` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` (20) |
| 2026-12-27 | 2.0.10 | Выпуск 2.0.10: загрузка платного аддона с сервера лицензий читается кусками с пределом 200 МБ, `redeploy.ps1` спрашивает подтверждение (`-Yes` — после явного разрешения), версии в `package.json`, `src-tauri/Cargo.toml`, `Cargo.lock`, README, GUIDE | `src-tauri/src/licenses.rs`, `scripts/redeploy.ps1`, `package.json`, `src-tauri/Cargo.toml`, `Cargo.lock`, `README.md`, `GUIDE.md`, `CHANGELOG.md`, `AGENTS.md` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --lib` (20), `node --check src/hub-api.js`, `node --check src/hub.js`, релизный workflow на теге `Zapret-Tools-V2.0.10` |

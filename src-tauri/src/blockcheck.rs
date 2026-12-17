//! Blockcheck: проверка .bat-стратегий и папки blockcheck, диагностика окружения.
//!
//! Вынесено из `lib.rs` без изменения поведения.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use sysinfo::{ProcessesToUpdate, System};

use crate::win_cmd::{ps_quote, run_elevated_script};
use crate::{
    create_locked_temp_file, hide_console, hosts_file_path, is_running_as_admin, is_winws_exe,
    read_game_filter_config, unique_temp_path,
};

// ---------- Blockcheck ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockcheckReport {
    pub log: String,
    pub strategies: Vec<String>,
    pub log_path: String,
    pub source: String,
}

/// Задание для привилегированного воркера (-blockcheck-worker).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BlockcheckJob {
    version_path: String,
    domains: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct BlockcheckWorkerResult {
    report: Option<BlockcheckReport>,
    error: Option<String>,
}

/// .bat-стратегии в корне сборки. `service.bat` — служебный, его не тестируем.
fn list_strategy_bats(version_path: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(version_path) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            if !path.is_file() {
                return false;
            }
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            name.ends_with(".bat") && !name.starts_with("service")
        })
        .collect();
    files.sort();
    // Больше 30 стратегий за один прогон — это уже часы ожидания.
    files.truncate(30);
    files
}

/// Значения `%GameFilterTCP%` / `%GameFilterUDP%` как их выставляет service.bat.
fn strategy_game_filter_ports(version_path: &str) -> (String, String) {
    let (enabled, mode, tcp, udp) = read_game_filter_config(version_path);
    if !enabled {
        return ("12".to_string(), "12".to_string());
    }
    match mode.to_ascii_lowercase().as_str() {
        "all" => (tcp, udp),
        "tcp" => (tcp, "12".to_string()),
        "udp" => ("12".to_string(), udp),
        _ => ("12".to_string(), "12".to_string()),
    }
}

fn bat_root_prefix(root: &Path) -> String {
    let text = root.to_string_lossy().replace('/', "\\");
    format!("{}\\", text.trim_end_matches('\\'))
}

/// Склеивает строки .bat, разорванные символом `^`.
fn logical_bat_lines(text: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = String::new();
    for raw in text.lines() {
        let trimmed = raw.trim_end();
        if let Some(head) = trimmed.strip_suffix('^') {
            current.push_str(head);
            current.push(' ');
        } else {
            current.push_str(trimmed);
            result.push(std::mem::take(&mut current));
        }
    }
    if !current.trim().is_empty() {
        result.push(current);
    }
    result
}

/// Переменные из строк `set "NAME=value"` с раскрытым `%~dp0`.
fn collect_set_variables(lines: &[String], root: &Path) -> HashMap<String, String> {
    let prefix = bat_root_prefix(root);
    let mut vars: HashMap<String, String> = HashMap::new();
    for line in lines {
        let trimmed = line.trim();
        if !trimmed
            .get(..4)
            .map(|head| head.eq_ignore_ascii_case("set "))
            .unwrap_or(false)
        {
            continue;
        }
        let rest = trimmed[4..].trim().trim_matches('"');
        let Some((name, value)) = rest.split_once('=') else {
            continue;
        };
        let value = value.trim_matches('"').replace("%~dp0", &prefix);
        vars.insert(name.trim().to_ascii_lowercase(), value);
    }
    vars
}

/// Переменные из `set "..."` самого .bat плюс порты Game Filter.
fn bat_variables(
    lines: &[String],
    root: &Path,
    game_tcp: &str,
    game_udp: &str,
) -> HashMap<String, String> {
    let prefix = bat_root_prefix(root);
    let mut vars = collect_set_variables(lines, root);

    vars.entry("bin".to_string())
        .or_insert_with(|| format!("{prefix}bin\\"));
    vars.entry("lists".to_string())
        .or_insert_with(|| format!("{prefix}lists\\"));
    vars.insert("gamefiltertcp".to_string(), game_tcp.to_string());
    vars.insert("gamefilterudp".to_string(), game_udp.to_string());
    vars.insert("gamefilter".to_string(), game_tcp.to_string());
    vars
}

/// Переменные из `service.bat`: в Zapret 2.x часть аргументов (`%YoutubeWSProfile%`,
/// `%YoutubeWSOptions%`) задаётся там, а не в .bat стратегии. Значения с чужими
/// подстановками (`%YoutubeWSActions%`, `!line!`) статически не раскрыть — такие
/// переменные очищаются, чтобы winws2 не получил мусорный аргумент.
fn service_bat_variables(root: &Path) -> HashMap<String, String> {
    let Ok(bytes) = fs::read(root.join("service.bat")) else {
        return HashMap::new();
    };
    let text = String::from_utf8_lossy(&bytes)
        .trim_start_matches('\u{feff}')
        .to_string();
    let lines = logical_bat_lines(&text);
    let mut vars = collect_set_variables(&lines, root);
    for value in vars.values_mut() {
        if value.contains('%') || value.contains('!') {
            value.clear();
        }
    }
    vars
}

fn expand_bat_variables(text: &str, vars: &HashMap<String, String>) -> String {
    static VAR_RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = VAR_RE
        .get_or_init(|| regex::Regex::new(r"%([A-Za-z_][A-Za-z0-9_]*)%").expect("variable regex"));
    re.replace_all(text, |caps: &regex::Captures| {
        let key = caps[1].to_ascii_lowercase();
        vars.get(&key)
            .cloned()
            .unwrap_or_else(|| caps[0].to_string())
    })
    .to_string()
}

/// Разбивает командную строку Windows на аргументы, сохраняя пробелы в кавычках.
fn split_windows_command_line(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for ch in input.chars() {
        match ch {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Ищет в строке вызов `winws.exe` / `winws2.exe` и отделяет путь к exe от аргументов.
fn extract_winws_invocation(line: &str) -> Option<(String, Vec<String>)> {
    let lowered = line.to_ascii_lowercase();
    // 2.x запускает winws2.exe: подходят оба имени, берём встретившееся раньше.
    let index = ["winws.exe", "winws2.exe"]
        .iter()
        .filter_map(|needle| lowered.find(needle))
        .min()?;
    let prefix = &line[..index];
    let start = match prefix.rfind('"') {
        // Кавычка — открывающая для пути к exe: сразу после неё идёт путь.
        // Пробелы ВНУТРИ пути допустимы (C:\Program Files\...), поэтому
        // проверяем только первый символ, а не весь остаток.
        Some(quote)
            if prefix[quote + 1..]
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace()) =>
        {
            quote
        }
        _ => prefix
            .rfind(char::is_whitespace)
            .map(|space| space + 1)
            .unwrap_or(0),
    };
    let tokens = split_windows_command_line(line[start..].trim());
    let exe = tokens.first()?.clone();
    if !is_winws_exe(Path::new(&exe)) {
        return None;
    }
    Some((exe, tokens[1..].to_vec()))
}

fn quote_cmd_argument(value: &str) -> String {
    if value.is_empty() {
        return "\"\"".to_string();
    }
    if value
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '&' | '|' | '<' | '>' | '^' | '%'))
    {
        format!("\"{value}\"")
    } else {
        value.to_string()
    }
}

fn winws_command_line(exe: &str, args: &[String]) -> String {
    let mut line = format!("\"{exe}\"");
    for arg in args {
        line.push(' ');
        line.push_str(&quote_cmd_argument(arg));
    }
    line
}

/// Ставит IPv4 перед IPv6, сохраняя порядок внутри семейства.
///
/// `getaddrinfo` на Windows часто отдаёт IPv6 первым, а при «чёрной дыре»
/// IPv6 первый connect съедает весь таймаут запроса. IPv6 остаётся в списке:
/// если IPv4 не отвечает, соединение всё равно попробует его.
fn ipv4_first(mut addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    addrs.sort_by_key(|addr| u8::from(addr.is_ipv6()));
    addrs
}

async fn probe_strategy(client: &reqwest::Client, domains: &[String]) -> (bool, String) {
    // Раньше домены опрашивались по очереди и таймауты складывались.
    // Сейчас все запросы идут одновременно: время прогона — самый медленный
    // домен, а не их сумма. Побочного эффекта на winws нет: он один на стратегию.
    let mut tasks = tokio::task::JoinSet::new();
    for domain in domains.iter().cloned() {
        let client = client.clone();
        tasks.spawn(async move {
            let url = format!("https://{domain}/");
            let outcome = match client.get(&url).send().await {
                Ok(response) => Ok(response.status().as_u16()),
                Err(err) => Err(err.to_string()),
            };
            (domain, outcome)
        });
    }

    let mut failure = String::new();
    while let Some(joined) = tasks.join_next().await {
        let Ok((domain, outcome)) = joined else {
            continue;
        };
        match outcome {
            // Любой HTTP-ответ означает, что соединение прошло. DPI-блок
            // обычно рвёт TLS, а не отдаёт страницу.
            Ok(code) if code < 500 => return (true, format!("{domain} — HTTP {code}")),
            Ok(code) => {
                if failure.is_empty() {
                    failure = format!("{domain} — HTTP {code}");
                }
            }
            Err(err) => {
                if failure.is_empty() {
                    failure = format!("{domain} — {err}");
                }
            }
        }
    }
    if failure.is_empty() {
        // Все задачи упали с паникой (JoinError) — без текста отказ выглядел
        // как пустая строка `[FAIL]` в отчёте.
        failure = "нет ответа ни от одного домена".to_string();
    }
    (false, failure)
}

/// Окружение в духе `service.bat` — всё собирается в одном блокирующем вызове,
/// чтобы не гонять по одному процессу на каждую проверку.
#[derive(Debug, Default)]
struct EnvironmentChecks {
    running_winws: Option<String>,
    service_state: Option<String>,
    bfe_running: Option<bool>,
    windivert_service: Option<String>,
    conflicts: Vec<String>,
    windivert_driver: bool,
    cyrillic_path: bool,
    one_drive: bool,
    hosts_blocked: bool,
}

/// Разбирает состояние службы из вывода `sc query`.
///
/// Строка состояния локализована («STATE» / «СОСТОЯНИЕ» / «STATUS»), поэтому
/// опираемся не на подпись, а на само значение: `: 4  RUNNING`.
fn parse_sc_state(text: &str) -> Option<String> {
    const STATES: [&str; 7] = [
        "RUNNING",
        "STOPPED",
        "START_PENDING",
        "STOP_PENDING",
        "PAUSE_PENDING",
        "CONTINUE_PENDING",
        "PAUSED",
    ];
    for line in text.lines() {
        let Some((_, value)) = line.trim().split_once(':') else {
            continue;
        };
        let Some(token) = value.split_whitespace().last() else {
            continue;
        };
        if let Some(state) = STATES
            .iter()
            .find(|state| token.eq_ignore_ascii_case(state))
        {
            return Some((*state).to_string());
        }
    }
    None
}

/// Состояние службы через `sc query`. `None` — службы нет или `sc` не ответил.
fn sc_service_state(name: &str) -> Option<String> {
    let mut command = Command::new("sc");
    hide_console(&mut command);
    let output = command.args(["query", name]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    // `sc` пишет в OEM-кодировке, как и PowerShell при перенаправлении.
    parse_sc_state(&crate::win_cmd::decode_console_output(&output.stdout))
}

fn sc_service_exists(name: &str) -> bool {
    let mut command = Command::new("sc");
    hide_console(&mut command);
    command
        .args(["query", name])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// `hosts` именно блокирует YouTube (0.0.0.0/127.0.0.1), а не просто упоминает
/// домен: записи авто-обновления Flowseal — обычные IP и блокировкой не являются.
fn hosts_blocks_youtube(text: &str) -> bool {
    text.lines().any(|line| {
        let content = line.split('#').next().unwrap_or("").trim();
        let mut parts = content.split_whitespace();
        let Some(address) = parts.next() else {
            return false;
        };
        if !matches!(address, "0.0.0.0" | "127.0.0.1" | "::1") {
            return false;
        }
        parts.any(|host| {
            let host = host.to_ascii_lowercase();
            host == "youtube.com"
                || host.ends_with(".youtube.com")
                || host == "youtu.be"
                || host.ends_with(".youtu.be")
        })
    })
}

fn collect_environment_checks(version_path: &str) -> EnvironmentChecks {
    let mut out = EnvironmentChecks::default();
    let mut sys = System::new_all();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    for process in sys.processes().values() {
        let name = process.name().to_string_lossy().to_ascii_lowercase();
        if name.contains("winws") {
            // Путь чужого (служебного) процесса без прав может быть недоступен,
            // но сам факт запуска виден всегда — иначе предупреждение
            // «уже запущен winws» пропадало.
            let path = process
                .exe()
                .map(|path| path.to_string_lossy().to_string())
                .filter(|path| !path.is_empty())
                .unwrap_or_else(|| format!("{name} (PID {})", process.pid()));
            out.running_winws = Some(path);
        }
        if matches!(
            name.as_str(),
            "adguardsvc.exe" | "goodbyedpi.exe" | "winws1.exe" | "winws2.exe"
        ) {
            out.conflicts.push(name);
        }
    }

    out.service_state = sc_service_state("zapret");
    // Base Filtering Engine нужен winws: без него фильтрация не заработает,
    // и все стратегии выглядели бы «нерабочими» без объяснения причины.
    out.bfe_running = sc_service_state("BFE").map(|state| state.eq_ignore_ascii_case("RUNNING"));
    out.windivert_service = sc_service_state("WinDivert");
    // Только службы из списка service.bat. Поиск по всему выводу `sc query`
    // ловил системные службы вроде «Network Connectivity Assistant».
    for name in ["GoodbyeDPI", "discordfix_zapret", "winws1", "winws2"] {
        if sc_service_exists(name) {
            // Служба `winws1` и процесс `winws1.exe` — один и тот же конфликт:
            // запись о службе информативнее, поэтому процесс не дублируем.
            let process = format!("{name}.exe");
            out.conflicts
                .retain(|item| !item.eq_ignore_ascii_case(&process));
            out.conflicts.push(format!("{name} (служба)"));
        }
    }
    out.conflicts.sort();
    out.conflicts.dedup();

    let root = Path::new(version_path);
    out.windivert_driver = fs::read_dir(root.join("bin"))
        .map(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .path()
                    .extension()
                    .map(|ext| ext.eq_ignore_ascii_case("sys"))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    out.cyrillic_path = version_path
        .chars()
        .any(|c| ('\u{0400}'..='\u{052f}').contains(&c));
    if let Ok(one_drive) = std::env::var("OneDrive") {
        out.one_drive = !one_drive.is_empty()
            && version_path
                .to_ascii_lowercase()
                .starts_with(&one_drive.to_ascii_lowercase());
    }
    if let Ok(text) = fs::read_to_string(hosts_file_path()) {
        out.hosts_blocked = hosts_blocks_youtube(&text);
    }
    out
}

fn format_environment_diagnostics(checks: &EnvironmentChecks) -> String {
    let state = checks.service_state.as_deref().unwrap_or("не найдена");
    let winws = checks.running_winws.as_deref().unwrap_or("не запущен");
    let conflicts = if checks.conflicts.is_empty() {
        "нет".to_string()
    } else {
        checks.conflicts.join(", ")
    };
    let mut lines = format!(
        "[DIAG] Окружение (аналог service.bat, проверки параллельно):\r\n\
[DIAG] Служба zapret: {state}\r\n\
[DIAG] winws: {winws}\r\n\
[DIAG] Конфликтующие процессы/службы: {conflicts}\r\n"
    );
    lines.push_str(match checks.bfe_running {
        Some(true) => "[DIAG][OK] Base Filtering Engine работает\r\n",
        Some(false) => {
            "[DIAG][WARN] Base Filtering Engine остановлен — winws не сможет фильтровать трафик\r\n"
        }
        None => "[DIAG] Base Filtering Engine: проверить не удалось\r\n",
    });
    if let Some(state) = checks.windivert_service.as_deref() {
        if state.eq_ignore_ascii_case("RUNNING") && checks.running_winws.is_none() {
            lines.push_str(
                "[DIAG][WARN] Служба WinDivert активна, а winws не запущен — возможно, остался старый драйвер\r\n",
            );
        }
    }
    lines.push_str(if checks.windivert_driver {
        "[DIAG][OK] Драйвер WinDivert в bin\\ найден\r\n"
    } else {
        "[DIAG][WARN] Драйвер WinDivert в bin\\ не найден\r\n"
    });
    lines.push_str(if checks.cyrillic_path {
        "[DIAG][WARN] Кириллица в пути установки\r\n"
    } else {
        "[DIAG][OK] Кириллицы в пути нет\r\n"
    });
    lines.push_str(if checks.one_drive {
        "[DIAG][WARN] Папка Zapret лежит в OneDrive\r\n"
    } else {
        "[DIAG][OK] OneDrive не мешает\r\n"
    });
    lines.push_str(if checks.hosts_blocked {
        "[DIAG][WARN] YouTube заблокирован в hosts (0.0.0.0/127.0.0.1) — проверка будет неточной\r\n"
    } else {
        "[DIAG][OK] hosts не блокирует YouTube\r\n"
    });
    lines
}

/// Проверяет .bat-стратегии из корня сборки: запускает winws, ждёт готовности
/// (первая проба через 1,2 с, до 2,5 с), запрашивает домены с таймаутом 3 с
/// и гасит процесс.
async fn run_strategy_blockcheck(
    version_path: &str,
    domains: &[String],
) -> Result<BlockcheckReport, String> {
    let bats = list_strategy_bats(version_path);
    if bats.is_empty() {
        return Err(
            "Для работы авто-подбора скачайте папку blockcheck с GitHub bol-van и положите её в папку с Zapret (или добавьте .bat-стратегии в корень сборки)."
                .to_string(),
        );
    }

    let root = Path::new(version_path);
    let (game_tcp, game_udp) = strategy_game_filter_ports(version_path);
    // На машинах с «чёрной дырой» IPv6 первый connect съедал весь таймаут,
    // и рабочая стратегия ошибочно считалась нерабочей. Резолвим домены сами
    // и ставим IPv4 первым: IPv6 остаётся в списке как резерв.
    let resolved: Vec<(String, Vec<SocketAddr>)> = {
        let domains = domains.to_vec();
        tokio::task::spawn_blocking(move || {
            domains
                .into_iter()
                .filter_map(|domain| {
                    let addrs: Vec<SocketAddr> =
                        (domain.as_str(), 443u16).to_socket_addrs().ok()?.collect();
                    (!addrs.is_empty()).then(|| (domain, ipv4_first(addrs)))
                })
                .collect()
        })
        .await
        .unwrap_or_default()
    };
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .connect_timeout(Duration::from_secs(3))
        // Иначе соединение, открытое удачной стратегией, переиспользуется
        // следующей: она «проходит» без своего обхода, и результат врёт.
        .pool_max_idle_per_host(0)
        .user_agent("ZapretTools/1.0");
    for (domain, addrs) in &resolved {
        builder = builder.resolve_to_addrs(domain, addrs);
    }
    let client = builder.build().map_err(|e| e.to_string())?;

    let mut log = String::from(
        "[INFO] blockcheck.cmd не найден — проверяются .bat-стратегии из корня сборки.\r\n",
    );
    // Окружение (аналог service.bat) и базовый доступ к доменам меряем
    // одновременно: сканирование процессов и `sc query` не складываются
    // с сетевыми таймаутами.
    let vp = version_path.to_string();
    let (checks, baseline) = tokio::join!(
        tokio::task::spawn_blocking(move || collect_environment_checks(&vp)),
        probe_strategy(&client, domains)
    );
    let checks = checks.unwrap_or_default();
    log.push_str(&format_environment_diagnostics(&checks));
    if !is_running_as_admin() {
        log.push_str("[WARN] Нет прав администратора: winws может не примениться.\r\n");
    }
    if checks.running_winws.is_some() {
        log.push_str("[WARN] Уже запущен winws. Остановите службу Zapret, иначе проверка будет неточной.\r\n");
    }
    let (baseline_ok, baseline_detail) = baseline;
    if baseline_ok {
        log.push_str(&format!(
            "[WARN] Домены доступны без стратегии ({baseline_detail}) — возможны ложноположительные результаты.\r\n"
        ));
    }

    let total = bats.len();
    let mut working: Vec<String> = Vec::new();
    // В Zapret 2.x часть аргументов собирается в service.bat, а не в .bat стратегии.
    let service_vars = service_bat_variables(root);
    if service_vars
        .get("youtubewsprofile")
        .is_some_and(|value| value.is_empty())
    {
        log.push_str(
            "[INFO] Youtube WS в тестах не применяется: его аргументы собираются в service.bat.\r\n",
        );
    }

    for (index, bat) in bats.iter().enumerate() {
        let name = bat
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        log.push_str(&format!("\r\n[TEST {}/{}] {name}\r\n", index + 1, total));

        let text = match fs::read(bat) {
            Ok(bytes) => String::from_utf8_lossy(&bytes)
                .trim_start_matches('\u{feff}')
                .to_string(),
            Err(err) => {
                log.push_str(&format!("[SKIP] не удалось прочитать: {err}\r\n"));
                continue;
            }
        };

        let lines = logical_bat_lines(&text);
        let mut vars = service_vars.clone();
        vars.extend(bat_variables(&lines, root, &game_tcp, &game_udp));
        let mut invocation = None;
        for line in &lines {
            let expanded = expand_bat_variables(line, &vars);
            if let Some(found) = extract_winws_invocation(&expanded) {
                invocation = Some(found);
                break;
            }
        }

        let Some((exe, args)) = invocation else {
            log.push_str("[SKIP] в файле нет команды winws.exe/winws2.exe\r\n");
            continue;
        };
        if exe.contains('%') {
            log.push_str("[SKIP] не удалось подставить переменные в команду winws\r\n");
            continue;
        }
        let exe_path = if Path::new(&exe).is_absolute() {
            PathBuf::from(&exe)
        } else {
            root.join(&exe)
        };
        if !exe_path.is_file() {
            log.push_str(&format!("[SKIP] не найден {}\r\n", exe_path.display()));
            continue;
        }

        let mut command = Command::new(&exe_path);
        hide_console(&mut command);
        // Как в .bat: рабочий каталог bin, чтобы относительные пути к .bin
        // и спискам совпадали с обычным запуском стратегии.
        let work_dir = if root.join("bin").is_dir() {
            root.join("bin")
        } else {
            root.to_path_buf()
        };
        command
            .current_dir(work_dir)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                log.push_str(&format!("[SKIP] не удалось запустить winws: {err}\r\n"));
                continue;
            }
        };

        // Фиксированная пауза 2,5 с на каждую стратегию замедляла прогон:
        // рабочую стратегию видно уже через ~1,2 с. Ждём адаптивно — первая
        // проба через 1,2 с, повторы до 2,5 с. Нерабочая стратегия всё равно
        // получает полное окно, поэтому точность не страдает.
        let deadline = Instant::now() + Duration::from_millis(2500);
        let mut ready_at = Instant::now() + Duration::from_millis(1200);
        let outcome = loop {
            // Упавший winws (неверные аргументы) видно за 300 мс, а не за 2,5 с.
            if let Ok(Some(status)) = child.try_wait() {
                break Err(format!(
                    "winws завершился с кодом {}",
                    status.code().unwrap_or(-1)
                ));
            }
            let now = Instant::now();
            if now < ready_at {
                tokio::time::sleep((ready_at - now).min(Duration::from_millis(300))).await;
                continue;
            }
            let (ok, detail) = probe_strategy(&client, domains).await;
            if ok {
                break Ok(detail);
            }
            let now = Instant::now();
            if now >= deadline {
                break Err(detail);
            }
            ready_at = now + Duration::from_millis(600);
        };
        let _ = child.kill();
        let _ = child.wait();

        match outcome {
            Ok(detail) => {
                log.push_str(&format!("[OK] {detail}\r\n"));
                working.push(winws_command_line(&exe_path.to_string_lossy(), &args));
            }
            Err(detail) => log.push_str(&format!("[FAIL] {detail}\r\n")),
        }
    }

    log.push_str(&format!(
        "\r\nSUMMARY: проверено стратегий: {total}, рабочих: {}\r\n",
        working.len()
    ));

    let log_path = root.join("blockcheck.log");
    fs::write(&log_path, &log).map_err(|e| format!("{}: {e}", log_path.display()))?;

    Ok(BlockcheckReport {
        log,
        strategies: working,
        log_path: log_path.display().to_string(),
        source: "bat-strategies".to_string(),
    })
}

fn sanitize_domain(raw: &str) -> String {
    raw.trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
        .collect()
}

fn find_blockcheck_cmd(version_path: &str) -> Option<PathBuf> {
    let root = Path::new(version_path);
    let dir = root.join("blockcheck");
    for name in ["blockcheck.cmd", "blockcheck.bat"] {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Ok(entries) = fs::read_dir(&dir) {
        let mut found: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .map(|ext| ext.to_string_lossy().eq_ignore_ascii_case("cmd"))
                        .unwrap_or(false)
            })
            .collect();
        found.sort();
        if let Some(path) = found.into_iter().next() {
            return Some(path);
        }
    }
    for name in ["blockcheck.cmd", "blockcheck.bat"] {
        let candidate = root.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn extract_blockcheck_strategies(log: &str) -> Vec<String> {
    let mut strategies: Vec<String> = Vec::new();
    for line in log.lines().map(str::trim) {
        if line.is_empty() || line.starts_with("::") {
            continue;
        }
        let lowered = line.to_lowercase();
        if lowered.starts_with("rem ") || !lowered.contains("winws") {
            continue;
        }
        let command = line.trim_start_matches('>').trim().to_string();
        if command.is_empty() || strategies.iter().any(|item| item == &command) {
            continue;
        }
        strategies.push(command);
        if strategies.len() >= 50 {
            break;
        }
    }
    strategies
}

fn run_blockcheck_process(
    dir: &Path,
    cmd_name: &str,
    domains: &[String],
) -> Result<String, String> {
    // Одна строка для cmd: иначе кавычки вокруг имени файла ломаются при
    // передаче через CreateProcess.
    let mut line = format!("chcp 65001 >nul & \"{cmd_name}\"");
    for domain in domains {
        line.push(' ');
        line.push_str(domain);
    }

    let mut command = Command::new("cmd");
    hide_console(&mut command);
    command
        .current_dir(dir)
        .arg("/c")
        .arg(line)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    if !domains.is_empty() {
        let joined = domains.join(",");
        command.env("DOMAINS", &joined);
        command.env("DOMAINS_DEFAULT", &joined);
    }

    let child = command
        .spawn()
        .map_err(|e| format!("не удалось запустить {cmd_name}: {e}"))?;
    let output = child
        .wait_with_output()
        .map_err(|e| format!("ошибка ожидания {cmd_name}: {e}"))?;

    let mut text = crate::win_cmd::decode_console_output(&output.stdout);
    let stderr = crate::win_cmd::decode_console_output(&output.stderr);
    if !stderr.trim().is_empty() {
        if !text.is_empty() {
            text.push_str("\r\n");
        }
        text.push_str(&stderr);
    }
    Ok(text)
}

#[tauri::command]
pub(crate) async fn run_blockcheck(
    version_path: String,
    domains: Vec<String>,
) -> Result<BlockcheckReport, String> {
    static RUNNING: AtomicBool = AtomicBool::new(false);

    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            RUNNING.store(false, Ordering::SeqCst);
        }
    }

    if !Path::new(&version_path).is_dir() {
        return Err("Папка версии не найдена".into());
    }
    if domains.is_empty() {
        return Err("Укажите хотя бы один домен для проверки".into());
    }
    if RUNNING.swap(true, Ordering::SeqCst) {
        return Err("Blockcheck уже выполняется".into());
    }
    let _guard = Guard;

    let domains: Vec<String> = domains
        .iter()
        .map(|domain| sanitize_domain(domain))
        .filter(|domain| !domain.is_empty())
        .collect();
    if domains.is_empty() {
        return Err("Укажите корректные домены для проверки".into());
    }

    // winws требует повышения. Вместо десятков [SKIP] (os error 740)
    // один раз показываем UAC и запускаем тот же код в привилегированном
    // воркере — логика проверки не дублируется.
    if !is_running_as_admin() {
        return run_blockcheck_elevated(&version_path, &domains).await;
    }
    run_blockcheck_inner(&version_path, &domains).await
}

async fn run_blockcheck_inner(
    version_path: &str,
    domains: &[String],
) -> Result<BlockcheckReport, String> {
    let Some(cmd_path) = find_blockcheck_cmd(version_path) else {
        return run_strategy_blockcheck(version_path, domains).await;
    };

    let dir = cmd_path
        .parent()
        .map(|path| path.to_path_buf())
        .ok_or("Не удалось определить папку blockcheck")?;
    let cmd_name = cmd_path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .ok_or("Некорректное имя blockcheck.cmd")?;
    let log_path = dir.join("blockcheck.log");

    let dir_for_task = dir.clone();
    let domains_for_task = domains.to_vec();
    let cmd_for_task = cmd_name.clone();

    let log = tokio::task::spawn_blocking(move || {
        run_blockcheck_process(&dir_for_task, &cmd_for_task, &domains_for_task)
    })
    .await
    .map_err(|e| e.to_string())??;

    fs::write(&log_path, &log).map_err(|e| format!("{}: {e}", log_path.display()))?;

    Ok(BlockcheckReport {
        strategies: extract_blockcheck_strategies(&log),
        log,
        log_path: log_path.display().to_string(),
        source: cmd_path.display().to_string(),
    })
}

async fn run_blockcheck_elevated(
    version_path: &str,
    domains: &[String],
) -> Result<BlockcheckReport, String> {
    let job = BlockcheckJob {
        version_path: version_path.to_string(),
        domains: domains.to_vec(),
    };
    let payload = serde_json::to_vec(&job).map_err(|e| e.to_string())?;
    let job_path = unique_temp_path("zapret-blockcheck-job", "json");
    let result_path = unique_temp_path("zapret-blockcheck-result", "json");
    let _ = fs::remove_file(&result_path);
    // Дескриптор живёт до конца работы воркера: подменить задание по пути
    // между записью и чтением привилегированный процесс не даст.
    let guard = create_locked_temp_file(&job_path, &payload)
        .map_err(|e| format!("{}: {e}", job_path.display()))?;

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // Start-Process не заключает элементы -ArgumentList в кавычки сам:
    // путь с пробелами (%TEMP% другого пользователя) иначе развалится
    // на два аргумента.
    let args_line = format!(
        "--blockcheck-worker \"{}\" \"{}\"",
        job_path.display(),
        result_path.display()
    );
    let body = format!(
        "$p = Start-Process -FilePath {exe} -ArgumentList {args} -Wait -PassThru -WindowStyle Hidden\r\n\
if ($p.ExitCode -ne 0) {{ throw ('Blockcheck worker завершился с кодом ' + $p.ExitCode) }}\r\n",
        exe = ps_quote(&exe.to_string_lossy()),
        args = ps_quote(&args_line)
    );

    let joined = tokio::task::spawn_blocking(move || run_elevated_script(&body)).await;
    // Воркер не может удалить задание сам: наш дескриптор не разрешает delete.
    // Чистка идёт до разбора результата: `?` на панике блокирующей задачи
    // раньше выходил отсюда и оставлял файл с доменами в %TEMP%.
    drop(guard);
    let _ = fs::remove_file(&job_path);
    let elevated = match joined {
        Ok(result) => result,
        Err(err) => {
            let _ = fs::remove_file(&result_path);
            return Err(err.to_string());
        }
    };
    if let Err(err) = elevated {
        // Воркер мог успеть создать файл результата даже при ненулевом коде.
        let _ = fs::remove_file(&result_path);
        return Err(err);
    }

    let text = match fs::read_to_string(&result_path) {
        Ok(text) => text,
        Err(err) => {
            let _ = fs::remove_file(&result_path);
            return Err(format!(
                "Привилегированный воркер не вернул результат: {err}"
            ));
        }
    };
    let result: BlockcheckWorkerResult = match serde_json::from_str(&text) {
        Ok(result) => result,
        Err(err) => {
            let _ = fs::remove_file(&result_path);
            return Err(format!("Некорректный результат воркера: {err}"));
        }
    };
    let _ = fs::remove_file(&result_path);
    match result.report {
        Some(report) => Ok(report),
        None => Err(result
            .error
            .unwrap_or_else(|| "Воркер не вернул отчёт".to_string())),
    }
}

/// Точка входа привилегированного процесса (вызывается из `main.rs`).
pub fn run_blockcheck_worker(job_path: PathBuf, result_path: PathBuf) {
    let result = (|| -> Result<BlockcheckReport, String> {
        let bytes = fs::read(&job_path).map_err(|e| format!("Задание: {e}"))?;
        let job: BlockcheckJob =
            serde_json::from_slice(&bytes).map_err(|e| format!("Задание: {e}"))?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        runtime.block_on(run_blockcheck_inner(&job.version_path, &job.domains))
    })();
    let payload = BlockcheckWorkerResult {
        report: result.as_ref().ok().cloned(),
        error: result.as_ref().err().cloned(),
    };
    if let Ok(text) = serde_json::to_string(&payload) {
        // create_new: привилегированный процесс не перезапишет файл, который
        // кто-то успел подставить по этому пути (симлинк/джункшн).
        let _ = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&result_path)
            .and_then(|mut file| file.write_all(text.as_bytes()));
    }
    let _ = fs::remove_file(&job_path);
}

#[tauri::command]
pub(crate) fn save_blockcheck_strategy(
    version_path: String,
    name: String,
    command: String,
) -> Result<String, String> {
    if !command.to_lowercase().contains("winws") {
        return Err("Команда не содержит winws.exe".into());
    }
    let mut stem: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if stem.is_empty() {
        stem = "blockcheck-strategy".to_string();
    }
    let path = Path::new(&version_path).join(format!("{stem}.bat"));
    let content = format!("@echo off\r\nchcp 65001 >nul\r\n{command}\r\npause\r\n");
    fs::write(&path, content).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path.display().to_string())
}

#[cfg(test)]
mod blockcheck_parser_tests {
    use super::*;

    #[test]
    fn joins_caret_continuation() {
        let lines = logical_bat_lines("@echo off\r\nstart \"x\" winws.exe --a ^\r\n--b=1\r\n");
        assert!(
            lines
                .iter()
                .any(|line| line.contains("winws.exe --a  --b=1")),
            "{lines:?}"
        );
    }

    #[test]
    fn extracts_winws_from_quoted_start_line() {
        let (exe, args) = extract_winws_invocation(
            r#"start "zapret: general" /min "C:\z\bin\winws.exe" --wf-tcp=80,443 --hostlist="C:\z\lists\list.txt""#,
        )
        .expect("winws command");
        assert_eq!(exe, r"C:\z\bin\winws.exe");
        assert_eq!(
            args,
            vec!["--wf-tcp=80,443", r"--hostlist=C:\z\lists\list.txt"]
        );
    }

    #[test]
    fn extracts_winws_from_path_with_spaces() {
        let (exe, args) = extract_winws_invocation(
            r#"start "zapret: general" /min "C:\Program Files\zapret\bin\winws.exe" --wf-tcp=80,443"#,
        )
        .expect("winws command");
        assert_eq!(exe, r"C:\Program Files\zapret\bin\winws.exe");
        assert_eq!(args, vec!["--wf-tcp=80,443"]);
    }

    #[test]
    fn recognizes_both_core_names() {
        assert!(is_winws_exe(Path::new(r"C:\z\bin\winws.exe")));
        assert!(is_winws_exe(Path::new(r"C:\z\bin\winws2.exe")));
        assert!(!is_winws_exe(Path::new(r"C:\z\bin\windivert.exe")));
    }

    #[test]
    fn extracts_winws2_with_lua_arguments() {
        let (exe, args) = extract_winws_invocation(
            r#"start "zapret: general" /min "C:\z\bin\winws2.exe" --wf-tcp-out=80,443 --lua-init=@"C:\z\lua\zapret-lib.lua" --new"#,
        )
        .expect("winws2 command");
        assert_eq!(exe, r"C:\z\bin\winws2.exe");
        assert!(args.iter().any(|arg| arg == "--wf-tcp-out=80,443"));
        assert!(args.iter().any(|arg| arg.contains("zapret-lib.lua")));
        assert_eq!(args.last().map(String::as_str), Some("--new"));
    }

    #[test]
    fn parses_zapret2_strategy_with_service_variables() {
        let dir = std::env::temp_dir().join("zapret-strategy-v2");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        fs::write(
            dir.join("service.bat"),
            "set \"LUA=%~dp0lua\\\"\r\nset \"YoutubeWSProfile=--name=GooglevideoWS %YoutubeWSActions% --new\"\r\n",
        )
        .expect("service.bat");
        let line = "start \"zapret: general\" /min \"%BIN%winws2.exe\" --lua-init=@\"%LUA%zapret-lib.lua\" %YoutubeWSProfile% --new";
        let lines = logical_bat_lines(&format!(
            "set \"BIN=%~dp0bin\\\"\r\nset \"LUA=%~dp0lua\\\"\r\n{line}\r\n"
        ));
        let mut vars = service_bat_variables(&dir);
        vars.extend(bat_variables(&lines, &dir, "12", "12"));
        let expanded = expand_bat_variables(line, &vars);
        assert!(!expanded.contains('%'), "{expanded}");
        let (exe, args) = extract_winws_invocation(&expanded).expect("winws2 command");
        assert!(exe.to_ascii_lowercase().ends_with("winws2.exe"), "{exe}");
        assert!(args.iter().any(|arg| arg.contains("zapret-lib.lua")));
        assert_eq!(args.last().map(String::as_str), Some("--new"));
    }

    #[test]
    fn service_bat_variables_drop_unresolvable_values() {
        let dir = std::env::temp_dir().join("zapret-service-vars");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        fs::write(
            dir.join("service.bat"),
            "set \"LUA=%~dp0lua\\\"\r\nset \"YoutubeWSProfile=--name=GooglevideoWS %YoutubeWSActions% --new\"\r\nset \"YoutubeWSOptions=\"\r\n",
        )
        .expect("write service.bat");
        let vars = service_bat_variables(&dir);
        assert!(vars["lua"].ends_with("lua\\"), "{:?}", vars.get("lua"));
        assert_eq!(vars.get("youtubewsprofile").map(String::as_str), Some(""));
        assert_eq!(vars.get("youtubewsoptions").map(String::as_str), Some(""));
    }

    #[test]
    fn expands_bat_variables() {
        let lines = logical_bat_lines(
            "set \"BIN=%~dp0bin\\\"\r\nstart winws.exe --bin=\"%BIN%\" --port=%GameFilterTCP%\r\n",
        );
        let vars = bat_variables(&lines, Path::new(r"C:\zapret"), "1024-65535", "12");
        let expanded = expand_bat_variables(
            "start winws.exe --bin=\"%BIN%\" --port=%GameFilterTCP%",
            &vars,
        );
        assert!(expanded.contains(r#"--bin="C:\zapret\bin\""#), "{expanded}");
        assert!(expanded.contains("--port=1024-65535"), "{expanded}");
    }

    #[test]
    fn splits_quoted_arguments() {
        let args = split_windows_command_line(r#"--hostlist="C:\my lists\list.txt" --new"#);
        assert_eq!(args, vec![r"--hostlist=C:\my lists\list.txt", "--new"]);
    }

    #[test]
    fn blockcheck_job_json_roundtrip() {
        let job = BlockcheckJob {
            version_path: r"C:\zapret".to_string(),
            domains: vec!["youtube.com".to_string(), "discord.com".to_string()],
        };
        let json = serde_json::to_string(&job).expect("serialize");
        let restored: BlockcheckJob = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(restored.version_path, job.version_path);
        assert_eq!(restored.domains, job.domains);
    }

    #[test]
    fn environment_diagnostics_cover_service_and_hosts() {
        let checks = EnvironmentChecks {
            running_winws: Some(r"C:\z\winws.exe".to_string()),
            service_state: Some("RUNNING".to_string()),
            bfe_running: Some(false),
            windivert_service: None,
            conflicts: vec!["GoodbyeDPI (служба)".to_string()],
            windivert_driver: false,
            cyrillic_path: true,
            one_drive: false,
            hosts_blocked: true,
        };
        let text = format_environment_diagnostics(&checks);
        assert!(text.contains("Служба zapret: RUNNING"));
        assert!(text.contains("GoodbyeDPI"));
        assert!(text.contains("Base Filtering Engine остановлен"));
        assert!(text.contains("Кириллица"));
        assert!(text.contains("YouTube заблокирован в hosts"));
    }

    #[test]
    fn parses_sc_state_in_any_locale() {
        let english = "SERVICE_NAME: zapret\r\n        TYPE               : 10  WIN32_OWN_PROCESS\r\n        STATE              : 4  RUNNING\r\n";
        assert_eq!(parse_sc_state(english).as_deref(), Some("RUNNING"));
        let russian = "ИМЯ_СЛУЖБЫ: zapret\r\n        ТИП                : 10  WIN32_OWN_PROCESS\r\n        СОСТОЯНИЕ          : 1  STOPPED\r\n";
        assert_eq!(parse_sc_state(russian).as_deref(), Some("STOPPED"));
        assert_eq!(parse_sc_state("FAILED 1060: service does not exist"), None);
    }

    #[test]
    fn ipv4_addresses_are_tried_first() {
        let v6: SocketAddr = "[::1]:443".parse().expect("ipv6");
        let v4: SocketAddr = "127.0.0.1:443".parse().expect("ipv4");
        assert_eq!(ipv4_first(vec![v6, v4]), vec![v4, v6]);
        // Если IPv6 единственный (IPv6-only сеть), он остаётся.
        assert_eq!(ipv4_first(vec![v6]), vec![v6]);
    }

    #[test]
    fn hosts_blocking_requires_a_blocking_address() {
        assert!(hosts_blocks_youtube("0.0.0.0 youtube.com\r\n"));
        assert!(hosts_blocks_youtube(
            "127.0.0.1 www.youtube.com # comment\r\n"
        ));
        assert!(hosts_blocks_youtube("::1 youtu.be\r\n"));
        // Записи авто-обновления Flowseal — обычные IP, это не блокировка.
        assert!(!hosts_blocks_youtube(
            "142.250.74.46 youtube.com\r\n# 0.0.0.0 youtube.com\r\n"
        ));
        assert!(!hosts_blocks_youtube("0.0.0.0 example.com\r\n"));
    }
}

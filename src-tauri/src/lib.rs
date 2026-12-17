use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use sysinfo::{ProcessesToUpdate, System};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{Manager, WindowEvent};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TrashItem {
    pub id: String,
    pub original_name: String,
    pub time: u64,
    pub deleted_lines: Vec<String>,
}

/// Отклонённое предложение словаря.
///
/// Хранит не только набранное слово, но и пару перевода: иначе случайный
/// отказ нельзя отменить и вернуть предложение в список.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct DeclinedWord {
    pub original: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub translated: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_russian: Option<bool>,
}

impl DeclinedWord {
    fn matches(&self, normalized: &str) -> bool {
        normalize_for_lookup(&self.original) == normalized
            || self
                .translated
                .as_deref()
                .is_some_and(|word| normalize_for_lookup(word) == normalized)
    }
}

/// Старые конфиги хранят отклонённые слова простыми строками.
/// Читаем оба формата, чтобы обновление не теряло список.
fn deserialize_declined_words<'de, D>(deserializer: D) -> Result<Vec<DeclinedWord>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawDeclined {
        Pair {
            original: String,
            #[serde(default)]
            translated: Option<String>,
            #[serde(default)]
            to_russian: Option<bool>,
        },
        Word(String),
    }

    Ok(Vec::<RawDeclined>::deserialize(deserializer)?
        .into_iter()
        .map(|raw| match raw {
            RawDeclined::Word(original) => DeclinedWord {
                original,
                translated: None,
                to_russian: None,
            },
            RawDeclined::Pair {
                original,
                translated,
                to_russian,
            } => DeclinedWord {
                original,
                translated,
                to_russian,
            },
        })
        .collect())
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Config {
    #[serde(default)]
    pub root_path: Option<String>,
    #[serde(default)]
    pub active_version: Option<String>,
    /// Настройки свитчера переживают перезапуск приложения.
    #[serde(default)]
    pub switcher_enabled: bool,
    #[serde(default)]
    pub switcher_exclusions: Vec<String>,
    /// Слова, которые свитчер не должен исправлять автоматически.
    #[serde(default)]
    pub switcher_word_exclusions: Vec<String>,
    /// Пользовательский словарь: слова, которые свитчер считает «своими».
    #[serde(default)]
    pub switcher_custom_dict_ru: Vec<String>,
    #[serde(default)]
    pub switcher_custom_dict_en: Vec<String>,
    /// Слова, добавление которых пользователь отклонил: больше не предлагаем.
    #[serde(default, deserialize_with = "deserialize_declined_words")]
    pub switcher_declined_words: Vec<DeclinedWord>,
    /// Автопроверка обновлений самой программы при старте.
    /// У старых конфигов поля нет — тогда считаем, что проверка включена.
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
}

fn default_true() -> bool {
    true
}

// `Default` руками: вывод `#[derive(Default)]` дал бы auto_check_updates = false,
// а по умолчанию автопроверка должна быть включена.
impl Default for Config {
    fn default() -> Self {
        Self {
            root_path: None,
            active_version: None,
            switcher_enabled: false,
            switcher_exclusions: Vec::new(),
            switcher_word_exclusions: Vec::new(),
            switcher_custom_dict_ru: Vec::new(),
            switcher_custom_dict_en: Vec::new(),
            switcher_declined_words: Vec::new(),
            auto_check_updates: true,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct DeadDomainReport {
    pub checked: usize,
    pub dead: Vec<String>,
}

fn merge_dirs(src: &Path, dst: &Path) -> std::io::Result<()> {
    if !dst.exists() {
        fs::create_dir_all(dst)?;
    }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if path.is_file() {
            if path.extension().and_then(|s| s.to_str()) == Some("txt") {
                let old_text = fs::read_to_string(&path).unwrap_or_default();
                let new_text = if dst_path.exists() {
                    fs::read_to_string(&dst_path).unwrap_or_default()
                } else {
                    String::new()
                };
                fs::write(&dst_path, merge_text(&old_text, &new_text))?;
            } else if !dst_path.exists() {
                fs::copy(&path, &dst_path)?;
            }
        } else if path.is_dir() {
            merge_dirs(&path, &dst_path)?;
        }
    }
    Ok(())
}

// --- КОМАНДЫ ---
/// Читает config.json с диска. Отсутствующий или битый файл — значения по умолчанию.
fn read_config(app: &tauri::AppHandle) -> Config {
    let Ok(dir) = app.path().app_data_dir() else {
        return Config::default();
    };
    let Ok(text) = fs::read_to_string(dir.join("config.json")) else {
        return Config::default();
    };
    // Старые конфиги читаются благодаря #[serde(default)] на новых полях.
    serde_json::from_str(&text).unwrap_or_default()
}

#[tauri::command]
fn get_config(app: tauri::AppHandle) -> Result<Config, String> {
    Ok(read_config(&app))
}

#[tauri::command]
fn save_config(
    app: tauri::AppHandle,
    state: tauri::State<Arc<Mutex<SwitcherState>>>,
    config: Config,
) -> Result<(), String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let text = serde_json::to_string_pretty(&config).map_err(|e| e.to_string())?;
    fs::write(dir.join("config.json"), text).map_err(|e| e.to_string())?;

    // Держим состояние хука в синхроне с файлом, чтобы порядок вызовов
    // update_switcher_config / save_config не влиял на результат.
    {
        let mut s = lock_switcher(&state);
        s.enabled = config.switcher_enabled;
        s.exclusions = config.switcher_exclusions.clone();
        s.word_exclusions = config.switcher_word_exclusions.clone();
        s.custom_dict_ru = config.switcher_custom_dict_ru.clone();
        s.custom_dict_en = config.switcher_custom_dict_en.clone();
        s.declined_words = config.switcher_declined_words.clone();
    }
    Ok(())
}

// --- ГРАНИЦЫ ПУТЕЙ ---
// Пути приходят из webview, поэтому проверяем их до файловых операций:
// ошибка в интерфейсе не должна выводить запись или удаление за папку Zapret.

/// Имя файла без каталогов и переходов вверх.
fn is_plain_file_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.len() <= 255
        && !name.contains(['\\', '/', ':', '\0'])
}

pub(crate) fn require_plain_file_name(name: &str) -> Result<(), String> {
    if is_plain_file_name(name) {
        Ok(())
    } else {
        Err(format!("Недопустимое имя файла: {name}"))
    }
}

/// Путь существует и после канонизации лежит внутри `root` (не совпадая с ним).
fn is_inside_root(root: &Path, path: &Path) -> bool {
    match (root.canonicalize(), path.canonicalize()) {
        (Ok(root), Ok(path)) => path != root && path.starts_with(&root),
        _ => false,
    }
}

pub(crate) fn require_inside_root(root: &Path, path: &Path) -> Result<(), String> {
    if is_inside_root(root, path) {
        Ok(())
    } else {
        Err(format!(
            "Путь вне выбранной папки Zapret: {}",
            path.display()
        ))
    }
}

/// Папка версии — прямой потомок корня: `scan_versions` показывает только такие.
fn is_version_child(root: &Path, path: &Path) -> bool {
    match (root.canonicalize(), path.canonicalize()) {
        (Ok(root), Ok(path)) => path.is_dir() && path.parent() == Some(root.as_path()),
        _ => false,
    }
}

/// Тег версии попадает в имя папки, поэтому разрешаем только безопасные символы.
fn is_safe_version_tag(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// Уникальное имя во временной папке: предсказуемый файл проще подменить.
pub(crate) fn unique_temp_path(prefix: &str, extension: &str) -> PathBuf {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default(),
    );
    std::env::temp_dir().join(format!(
        "{prefix}-{}-{:016x}.{extension}",
        std::process::id(),
        hasher.finish()
    ))
}

/// Создаёт файл, который нельзя перезаписать или удалить, пока открыт наш дескриптор.
/// Данные читает привилегированный скрипт после UAC, поэтому между записью и чтением
/// процесс без прав администратора не должен успеть подменить содержимое.
pub(crate) fn create_locked_temp_file(path: &Path, content: &[u8]) -> std::io::Result<fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x1;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)?;
        file.write_all(content)?;
        file.flush()?;
        Ok(file)
    }
    #[cfg(not(windows))]
    {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        file.write_all(content)?;
        file.flush()?;
        Ok(file)
    }
}

/// PowerShell-код чтения временного файла, удерживаемого `create_locked_temp_file`.
/// `[IO.File]::ReadAllText` открывает файл с `FileShare.Read` и падает с «файл
/// используется другим процессом»: наш дескриптор держит запись. Поэтому читаем
/// через FileStream, явно разрешая совместный доступ на запись.
pub(crate) fn ps_read_locked_temp(path: &Path) -> String {
    format!(
        "$stream = [IO.File]::Open({temp}, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)\r\n\
$content = (New-Object System.IO.StreamReader($stream, [Text.Encoding]::UTF8)).ReadToEnd()\r\n\
$stream.Dispose()\r\n",
        temp = ps_quote(&path.to_string_lossy())
    )
}

/// Ссылки на скачивание списков ограничены GitHub по HTTPS.
fn is_allowed_github_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("https://raw.githubusercontent.com/")
        || lower.starts_with("https://github.com/")
}

#[tauri::command]
async fn find_running_winws() -> Option<String> {
    tokio::task::spawn_blocking(move || {
        let mut sys = System::new_all();
        sys.refresh_processes(ProcessesToUpdate::All, true);
        for process in sys.processes().values() {
            let name = process.name().to_string_lossy().to_lowercase();
            if name.contains("winws") {
                if let Some(exe_path) = process.exe() {
                    if !exe_path.to_string_lossy().is_empty() {
                        return Some(exe_path.to_string_lossy().to_string());
                    }
                }
            }
        }
        let mut reg = Command::new("reg");
        hide_console(&mut reg);
        let output = reg
            .args([
                "query",
                "HKLM\\System\\CurrentControlSet\\Services\\zapret",
                "/v",
                "ImagePath",
            ])
            .output();
        if let Ok(out) = output {
            if out.status.success() {
                let stdout = String::from_utf8_lossy(&out.stdout);
                for line in stdout.lines() {
                    if line.contains("ImagePath") {
                        if let Some(start_quote) = line.find('"') {
                            let rest = &line[start_quote + 1..];
                            if let Some(end_quote) = rest.find('"') {
                                let path = &rest[..end_quote];
                                if is_winws_exe(Path::new(path)) {
                                    return Some(path.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        None
    })
    .await
    .unwrap_or(None)
}

#[tauri::command]
fn open_folder(path: String) -> Result<(), String> {
    // explorer с несуществующим путём молча открывает «Документы»:
    // лучше вернуть ошибку, чем показать пользователю чужую папку.
    if !Path::new(&path).is_dir() {
        return Err(format!("Папка не найдена: {path}"));
    }
    Command::new("explorer")
        .arg(path)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn run_as_admin(bat_path: String) -> Result<(), String> {
    // UAC-запрос должен быть видимым, а консоль самого PowerShell — нет.
    let mut command = Command::new("powershell");
    hide_console(&mut command);
    command
        .args([
            "-Command",
            &format!(
                "Start-Process '{}' -Verb RunAs",
                bat_path.replace("'", "''")
            ),
        ])
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Команда PowerShell для действия со службой. Одинарные кавычки в пути
/// (например, `C:\Users\O'Brien\...`) удваиваются: иначе строка `-Command`
/// обрывается и UAC-запрос не запускается.
fn build_manage_service_command(action: &str, bat_str: &str) -> Result<String, String> {
    let cmd = match action {
        "start" => "sc start zapret".to_string(),
        "stop" => "sc stop zapret".to_string(),
        "remove" => "sc stop zapret & sc delete zapret".to_string(),
        "install" => format!("\"\"{}\"\" admin", bat_str),
        _ => return Err("Неизвестное действие".into()),
    };
    Ok(format!(
        "Start-Process cmd -ArgumentList '/c {}' -Verb RunAs",
        cmd.replace('\'', "''")
    ))
}

#[tauri::command]
fn manage_service(version_path: String, action: String) -> Result<(), String> {
    let bat_path = Path::new(&version_path).join("service.bat");
    if !bat_path.exists() {
        return Err("service.bat не найден".into());
    }
    let bat_str = bat_path.to_string_lossy().to_string();
    let ps_command = build_manage_service_command(&action, &bat_str)?;
    let mut command = Command::new("powershell");
    hide_console(&mut command);
    command
        .args(["-NoProfile", "-Command", &ps_command])
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

// --- КОМАНДЫ КОРЗИНЫ ---
#[tauri::command]
fn get_trash_files(root_path: String) -> Result<Vec<TrashItem>, String> {
    let trash_dir = Path::new(&root_path).join("zapret_trash");
    let mut files = Vec::new();
    if trash_dir.exists() {
        if let Ok(entries) = fs::read_dir(trash_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) == Some("json") {
                    if let Ok(content) = fs::read_to_string(&path) {
                        if let Ok(item) = serde_json::from_str::<TrashItem>(&content) {
                            files.push(item);
                        }
                    }
                }
            }
        }
    }
    files.sort_by_key(|item| std::cmp::Reverse(item.time));
    Ok(files)
}

#[tauri::command]
fn restore_trash_file(
    root_path: String,
    version_path: String,
    trash_id: String,
    original_name: String,
    deleted_lines: Vec<String>,
) -> Result<String, String> {
    require_inside_root(Path::new(&root_path), Path::new(&version_path))?;
    if !is_plain_file_name(&trash_id)
        || !trash_id.starts_with("trash_")
        || !trash_id.ends_with(".json")
    {
        return Err("Недопустимый идентификатор корзины".into());
    }
    require_plain_file_name(&original_name)?;
    let trash_file = Path::new(&root_path).join("zapret_trash").join(&trash_id);
    let target = list_file_path(&version_path, &original_name);

    if let Some(parent) = target.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }

    let mut current_content = fs::read_to_string(&target).unwrap_or_default();
    if !current_content.ends_with('\n') && !current_content.is_empty() {
        current_content.push('\n');
    }

    let mut existing: std::collections::HashSet<String> = std::collections::HashSet::new();
    for line in current_content.lines() {
        let s = line.trim();
        if !s.is_empty() {
            existing.insert(s.to_lowercase());
        }
    }

    let mut restored = 0usize;
    let mut skipped = 0usize;
    for line in deleted_lines {
        let s = line.trim();
        if s.is_empty() {
            continue;
        }
        if existing.insert(s.to_lowercase()) {
            current_content.push_str(s);
            current_content.push('\n');
            restored += 1;
        } else {
            skipped += 1;
        }
    }

    fs::write(&target, current_content).map_err(|e| e.to_string())?;
    let _ = fs::remove_file(trash_file);
    Ok(format!(
        "Восстановлено строк: {}. Пропущено дубликатов: {}.",
        restored, skipped
    ))
}

#[tauri::command]
fn empty_trash(root_path: String) -> Result<(), String> {
    let trash_dir = Path::new(&root_path).join("zapret_trash");
    if trash_dir.exists() {
        fs::remove_dir_all(&trash_dir).map_err(|e| e.to_string())?;
    }
    Ok(())
}

// --- ОСТАЛЬНЫЕ КОМАНДЫ ---
#[tauri::command]
fn read_external_file(path: String) -> Result<String, String> {
    const MAX_IMPORT_BYTES: u64 = 8 * 1024 * 1024;
    let target = Path::new(&path);
    let metadata = fs::metadata(target).map_err(|e| e.to_string())?;
    if !metadata.is_file() {
        return Err("Импортировать можно только файл".into());
    }
    if metadata.len() > MAX_IMPORT_BYTES {
        return Err("Файл больше 8 МБ — импорт списка такого размера не поддерживается".into());
    }
    fs::read_to_string(target).map_err(|e| e.to_string())
}

#[tauri::command]
fn merge_folders(src: String, dst: String) -> Result<String, String> {
    let src_path = Path::new(&src);
    let dst_path = Path::new(&dst);
    if !src_path.is_dir() || !dst_path.is_dir() {
        return Err("Обе папки для объединения должны существовать".into());
    }
    // Совпадающие или вложенные папки заставляют merge_dirs читать только
    // что созданную папку и уходить в бесконечную рекурсию.
    let (src_real, dst_real) = (
        src_path.canonicalize().map_err(|e| e.to_string())?,
        dst_path.canonicalize().map_err(|e| e.to_string())?,
    );
    if src_real == dst_real || dst_real.starts_with(&src_real) || src_real.starts_with(&dst_real) {
        return Err("Папки не должны совпадать или вкладываться друг в друга".into());
    }
    merge_dirs(src_path, dst_path).map_err(|e| e.to_string())?;
    Ok("Merged successfully".into())
}

#[tauri::command]
async fn sync_github(
    version_path: String,
    file_name: String,
    url: String,
) -> Result<String, String> {
    if !is_allowed_github_url(&url) {
        return Err("Разрешены только HTTPS-ссылки GitHub".into());
    }
    require_plain_file_name(&file_name)?;
    let res = reqwest::get(&url).await.map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err("Download failed".into());
    }
    let downloaded_text = res.text().await.map_err(|e| e.to_string())?;
    let target = list_file_path(&version_path, &file_name);
    let existing_text = if target.exists() {
        fs::read_to_string(&target).unwrap_or_default()
    } else {
        String::new()
    };
    let merged = merge_text(&existing_text, &downloaded_text);
    if let Some(parent) = target.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    fs::write(target, merged).map_err(|e| e.to_string())?;
    Ok(file_name)
}

async fn probe_domain(client: &reqwest::Client, domain: &str) -> Option<String> {
    let https = format!("https://{}/", domain);
    if client.head(&https).send().await.is_ok() {
        return None;
    }
    let http = format!("http://{}/", domain);
    if client.head(&http).send().await.is_ok() {
        return None;
    }
    Some(domain.to_string())
}

// Проверяет домены из содержимого файла HEAD-запросами (таймаут 3 c, 32 параллельно).
#[tauri::command]
async fn check_dead_domains(content: String) -> Result<DeadDomainReport, String> {
    let mut seen = std::collections::HashSet::new();
    let mut targets: Vec<String> = Vec::new();

    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (_, body, _) = split_zapret_line(line);
        let body = body.trim().trim_end_matches('.').to_lowercase();
        if body.is_empty() || !body.contains('.') {
            continue;
        }
        if body.contains('/') || std::net::IpAddr::from_str(&body).is_ok() {
            continue;
        }
        if !body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        {
            continue;
        }
        if seen.insert(body.clone()) {
            targets.push(body);
        }
    }

    let checked = targets.len();
    if checked == 0 {
        return Ok(DeadDomainReport {
            checked,
            dead: Vec::new(),
        });
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .connect_timeout(std::time::Duration::from_secs(2))
        .redirect(reqwest::redirect::Policy::limited(5))
        .user_agent("ZapretTools/1.0")
        .build()
        .map_err(|e| e.to_string())?;

    const CONCURRENCY: usize = 32;
    let mut iter = targets.into_iter();
    let mut set = tokio::task::JoinSet::new();
    let mut dead: Vec<String> = Vec::new();

    for _ in 0..CONCURRENCY {
        match iter.next() {
            Some(domain) => {
                let client = client.clone();
                set.spawn(async move { probe_domain(&client, &domain).await });
            }
            None => break,
        }
    }

    while let Some(result) = set.join_next().await {
        if let Ok(Some(domain)) = result {
            dead.push(domain);
        }
        if let Some(domain) = iter.next() {
            let client = client.clone();
            set.spawn(async move { probe_domain(&client, &domain).await });
        }
    }

    dead.sort();
    Ok(DeadDomainReport { checked, dead })
}

#[tauri::command]
async fn check_zapret_version(version_path: String) -> Result<(String, String), String> {
    let bat_path = Path::new(&version_path).join("service.bat");
    let mut local_version = String::from("Unknown");
    if let Ok(content) = fs::read_to_string(bat_path) {
        static LOCAL_VERSION_RE: OnceLock<regex::Regex> = OnceLock::new();
        let re = LOCAL_VERSION_RE.get_or_init(|| {
            regex::Regex::new(r#"LOCAL_VERSION=([\d\.]+)"#)
                // Шаблон — константа, компилируется всегда.
                .expect("regex версии должен компилироваться")
        });
        if let Some(caps) = re.captures(&content) {
            local_version = caps[1].to_string();
        }
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let res = client
        .get("https://raw.githubusercontent.com/Flowseal/zapret-discord-youtube/main/.service/version.txt")
        .send()
        .await
        .map_err(|e| format!("Сервер не отвечает: {e}"))?;
    if !res.status().is_success() {
        return Err("Не удалось проверить версию на GitHub".into());
    }
    let remote_version = res
        .text()
        .await
        .map_err(|e| e.to_string())?
        .trim()
        .to_string();
    Ok((local_version, remote_version))
}

/// Скачивает, устанавливает и применяет обновление самого приложения.
#[tauri::command]
async fn install_app_update(app: tauri::AppHandle) -> Result<(), String> {
    use tauri_plugin_updater::UpdaterExt;

    let updater = app.updater().map_err(|e| e.to_string())?;
    let update = updater
        .check()
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "Обновлений нет".to_string())?;
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(|e| e.to_string())?;
    // NSIS-инсталлятор уже запущен; без перезапуска в памяти останется старая версия.
    app.restart();
}

#[tauri::command]
async fn download_zapret(
    root_path: String,
    active_name: String,
    new_version: String,
) -> Result<String, String> {
    if !is_safe_version_tag(&new_version) {
        return Err("Некорректная версия Zapret".into());
    }
    require_plain_file_name(&active_name)?;
    let root = Path::new(&root_path);
    let old_dir = root.join(&active_name);
    require_inside_root(root, &old_dir)?;
    let new_dir_name = format!("zapret-discord-youtube-{}", new_version);
    let new_dir = root.join(&new_dir_name);
    let zip_path = root.join("update.zip");
    let extract_dir = root.join("temp_extracted");

    // Новая версия публикуется тегом: его содержимое совпадает с version.txt.
    // Фолбэк на main — если тега ещё нет (сборка из ветки).
    let tag_url = format!(
        "https://github.com/Flowseal/zapret-discord-youtube/archive/refs/tags/{new_version}.zip"
    );
    let main_url = "https://github.com/Flowseal/zapret-discord-youtube/archive/refs/heads/main.zip";
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        // Архив небольшой, но на медленном канале 5 секунд из проверки версии мало.
        .timeout(Duration::from_secs(900))
        .build()
        .map_err(|e| e.to_string())?;
    let mut res = client
        .get(&tag_url)
        .send()
        .await
        .map_err(|e| format!("Сервер не отвечает: {e}"))?;
    if !res.status().is_success() {
        res = client
            .get(main_url)
            .send()
            .await
            .map_err(|e| format!("Сервер не отвечает: {e}"))?;
    }
    let res = res
        .error_for_status()
        .map_err(|e| format!("Не удалось скачать архив: {e}"))?;
    let bytes = res.bytes().await.map_err(|e| e.to_string())?;
    fs::write(&zip_path, bytes).map_err(|e| e.to_string())?;

    if extract_dir.exists() {
        let _ = fs::remove_dir_all(&extract_dir);
    }
    fs::create_dir_all(&extract_dir).map_err(|e| e.to_string())?;
    let ps_cmd = format!(
        "Expand-Archive -Path {} -DestinationPath {} -Force",
        ps_quote(&zip_path.to_string_lossy()),
        ps_quote(&extract_dir.to_string_lossy())
    );
    let mut extract = Command::new("powershell");
    hide_console(&mut extract);
    let status = extract.args(["-NoProfile", "-Command", &ps_cmd]).status();
    match status {
        Ok(status) if status.success() => {}
        Ok(status) => {
            return Err(format!(
                "Не удалось распаковать архив (код {})",
                status.code().unwrap_or(-1)
            ))
        }
        Err(err) => return Err(format!("Не удалось запустить PowerShell: {err}")),
    }

    // Имя корневой папки в архиве зависит от источника (`...-main` или `...-2.0.0`),
    // поэтому берём единственную папку внутри распакованного архива.
    let result = apply_zapret_archive(&extract_dir, &new_dir, &new_dir_name, &old_dir);

    // Временные файлы убираются при любом исходе, а не только при успехе.
    let _ = fs::remove_file(&zip_path);
    let _ = fs::remove_dir_all(&extract_dir);
    result
}

/// Распакованный архив -> папка версии. Существующая папка этой версии не блокирует
/// обновление: она отодвигается рядом с суффиксом `.backup-<время>`.
fn apply_zapret_archive(
    extract_dir: &Path,
    new_dir: &Path,
    new_dir_name: &str,
    old_dir: &Path,
) -> Result<String, String> {
    let extracted_content = first_extracted_dir(extract_dir)?;

    let mut backup: Option<PathBuf> = None;
    if new_dir.exists() {
        let path = new_dir.with_file_name(format!("{new_dir_name}.backup-{}", now_ms()));
        fs::rename(new_dir, &path).map_err(|e| {
            format!("Папка '{new_dir_name}' уже есть, и отодвинуть её не удалось: {e}")
        })?;
        backup = Some(path);
    }
    if let Err(err) = fs::rename(&extracted_content, new_dir) {
        // Новая версия не встала — возвращаем прежнюю папку на место.
        if let Some(path) = &backup {
            let _ = fs::rename(path, new_dir);
        }
        return Err(err.to_string());
    }

    let old_lists = old_dir.join("lists");
    let new_lists = new_dir.join("lists");
    if old_lists.exists() {
        let _ = merge_dirs(&old_lists, &new_lists);
    }
    let old_utils = old_dir.join("utils");
    let new_utils = new_dir.join("utils");
    if old_utils.exists() {
        let _ = merge_dirs(&old_utils, &new_utils);
        sync_utils_flags(&old_utils, &new_utils);
    }

    // merge_dirs склеил бы отключённый IPSet с новым списком и молча включил фильтр.
    let old_ipset = old_lists.join("ipset-all.txt");
    if old_ipset.is_file() {
        let new_ipset = new_lists.join("ipset-all.txt");
        match ipset_state_of(&old_ipset).as_str() {
            "any" => {
                let _ = fs::write(&new_ipset, "");
            }
            "none" => {
                let _ = fs::write(&new_ipset, format!("{IPSET_NONE_STUB}\n"));
            }
            _ => {}
        }
    }

    Ok(new_dir_name.to_string())
}

/// Переносит пользовательские флаги `utils` на новую версию: включённый флаг
/// копируется как есть, а отсутствующий в старой версии удаляется из новой,
/// даже если архив принёс его включённым по умолчанию.
fn sync_utils_flags(old_utils: &Path, new_utils: &Path) {
    for flag in [
        "check_updates.enabled",
        "game_filter.enabled",
        "youtube_ws.enabled",
    ] {
        let src = old_utils.join(flag);
        let dst = new_utils.join(flag);
        if src.is_file() {
            let _ = fs::copy(&src, &dst);
        } else if dst.exists() {
            let _ = fs::remove_file(&dst);
        }
    }
}

/// Единственная папка внутри распакованного архива.
fn first_extracted_dir(dir: &Path) -> Result<PathBuf, String> {
    let entries =
        fs::read_dir(dir).map_err(|e| format!("Не удалось прочитать распакованный архив: {e}"))?;
    let mut dirs = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir());
    dirs.next()
        .ok_or_else(|| "В архиве Zapret нет папки со сборкой.".to_string())
}

#[tauri::command]
fn delete_version(root_path: String, version_path: String) -> Result<(), String> {
    let path = Path::new(&version_path);
    if !is_version_child(Path::new(&root_path), path) {
        return Err("Удалять можно только папку версии внутри выбранной папки Zapret".into());
    }
    fs::remove_dir_all(path).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn create_start_menu_shortcut() -> Result<(), String> {
    let exe_path = std::env::current_exe().map_err(|e| e.to_string())?;
    let ps_script = format!(
        r#"$WshShell = New-Object -ComObject WScript.Shell; $Shortcut = $WshShell.CreateShortcut([Environment]::GetFolderPath('StartMenu') + '\Programs\Zapret Tools.lnk'); $Shortcut.TargetPath = {}; $Shortcut.Save()"#,
        ps_quote(&exe_path.to_string_lossy())
    );
    let mut command = Command::new("powershell");
    hide_console(&mut command);
    let status = command
        .args(["-NoProfile", "-Command", &ps_script])
        .status()
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!(
            "Не удалось создать ярлык (код {})",
            status.code().unwrap_or(-1)
        ));
    }
    Ok(())
}

/// Порты Game Filter по умолчанию — те же, что в service.bat сборки Flowseal.
const GAME_FILTER_DEFAULT_PORTS: &str = "1024-65535";

fn game_filter_defaults() -> (String, String, String) {
    (
        "all".to_string(),
        GAME_FILTER_DEFAULT_PORTS.to_string(),
        GAME_FILTER_DEFAULT_PORTS.to_string(),
    )
}

/// Проверяет диапазон портов в формате service.bat:
/// `1024-65535`, `443`, `80,443,1000-2000`.
///
/// Пустая строка и мусор не принимаются: service.bat читает этот файл
/// без проверок, и опечатка в портах ломает запуск службы.
fn validate_port_range(value: &str) -> Result<(), String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("Диапазон портов не может быть пустым.".to_string());
    }

    for part in trimmed.split(',') {
        let token = part.trim();
        if token.is_empty() {
            return Err(format!("Пустой элемент в списке портов: «{trimmed}»"));
        }
        let (start, end) = match token.split_once('-') {
            Some((a, b)) => (a.trim(), b.trim()),
            None => (token, token),
        };
        let start_port = parse_port(start, trimmed)?;
        let end_port = parse_port(end, trimmed)?;
        if start_port > end_port {
            return Err(format!("Начало диапазона больше конца: «{token}»"));
        }
    }
    Ok(())
}

fn parse_port(value: &str, context: &str) -> Result<u16, String> {
    // u16 сам отсекает всё больше 65535.
    let port: u16 = value
        .parse()
        .map_err(|_| format!("Некорректный порт «{value}» в «{context}»"))?;
    if port == 0 {
        return Err(format!("Порт 0 недопустим в «{context}»"));
    }
    Ok(port)
}

/// Читает `utils/game_filter.enabled` в формате service.bat:
/// ```text
/// mode=all
/// tcp=1024-65535
/// udp=1024-65535
/// ```
/// Возвращает (включён, режим, tcp, udp). Файла нет — фильтр выключен,
/// а в UI подставляются значения по умолчанию.
fn read_game_filter_config(version_path: &str) -> (bool, String, String, String) {
    let flag_file = Path::new(version_path)
        .join("utils")
        .join("game_filter.enabled");
    let (default_mode, default_tcp, default_udp) = game_filter_defaults();

    let Ok(content) = fs::read_to_string(&flag_file) else {
        return (false, default_mode, default_tcp, default_udp);
    };

    let mut mode = default_mode;
    let mut tcp = default_tcp;
    let mut udp = default_udp;

    for line in content.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key.trim().to_ascii_lowercase().as_str() {
            "mode" => mode = value.to_string(),
            "tcp" => tcp = value.to_string(),
            "udp" => udp = value.to_string(),
            _ => {}
        }
    }

    // Старая заглушка ("ENABLED") ключей не содержит: остаются значения
    // по умолчанию, но фильтр при этом считается включённым.
    (true, mode, tcp, udp)
}

#[tauri::command]
fn toggle_game_filter(
    version_path: String,
    enabled: bool,
    mode: Option<String>,
    tcp_range: Option<String>,
    udp_range: Option<String>,
) -> Result<(), String> {
    let utils_dir = Path::new(&version_path).join("utils");
    let flag_file = utils_dir.join("game_filter.enabled");

    // Выключение = удалить файл: без него service.bat фильтр не применяет.
    if !enabled {
        if flag_file.exists() {
            fs::remove_file(&flag_file).map_err(|e| e.to_string())?;
        }
        return Ok(());
    }

    // Аргументы не передали (старый вызов) — берём то, что уже в файле.
    let (_, file_mode, file_tcp, file_udp) = read_game_filter_config(&version_path);
    let mode = mode.unwrap_or(file_mode).trim().to_ascii_lowercase();
    let mode = match mode.as_str() {
        "all" | "tcp" | "udp" => mode,
        other => {
            return Err(format!(
                "Неизвестный режим фильтра: «{other}». Допустимо: all, tcp, udp."
            ))
        }
    };
    let tcp_range = tcp_range.unwrap_or(file_tcp);
    let udp_range = udp_range.unwrap_or(file_udp);

    validate_port_range(&tcp_range)?;
    validate_port_range(&udp_range)?;

    fs::create_dir_all(&utils_dir).map_err(|e| e.to_string())?;

    // Ровно тот текст, который разбирает service.bat.
    let content = format!(
        "mode={}\ntcp={}\nudp={}\n",
        mode,
        tcp_range.trim(),
        udp_range.trim()
    );
    fs::write(&flag_file, content).map_err(|e| e.to_string())
}

#[tauri::command]
fn get_game_filter_status(version_path: String) -> bool {
    read_game_filter_config(&version_path).0
}

#[tauri::command]
fn get_game_filter_config(version_path: String) -> (bool, String, String, String) {
    read_game_filter_config(&version_path)
}

/// Режимы YouTube WS из `:youtube_ws_status` сборки 2.x.
const YOUTUBE_WS_MODES: [&str; 4] = ["disabled", "ws-fake", "ws-disorder", "ws-disorder2"];

/// Режим по умолчанию: service.bat создаёт файл именно с ним, если его нет.
const YOUTUBE_WS_DEFAULT_MODE: &str = "ws-disorder";

/// Читает `utils/youtube_ws.enabled` (`mode=ws-disorder`).
///
/// Файла нет — YouTube WS включён с режимом по умолчанию: `:youtube_ws_status`
/// сам сохраняет его при первом запуске, поэтому «нет файла» не значит «выключено».
fn read_youtube_ws_mode(version_path: &str) -> String {
    let flag_file = Path::new(version_path)
        .join("utils")
        .join("youtube_ws.enabled");
    let Ok(content) = fs::read_to_string(&flag_file) else {
        return YOUTUBE_WS_DEFAULT_MODE.to_string();
    };

    for line in content.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("mode") {
            continue;
        }
        let value = value.trim().to_ascii_lowercase();
        if YOUTUBE_WS_MODES.contains(&value.as_str()) {
            return value;
        }
    }

    YOUTUBE_WS_DEFAULT_MODE.to_string()
}

#[tauri::command]
fn get_youtube_ws_mode(version_path: String) -> String {
    read_youtube_ws_mode(&version_path)
}

/// Пишет режим в формате service.bat: `mode=<режим>`.
/// Мусор не принимается — service.bat подставляет значение в аргументы winws2
/// без проверок, и опечатка ломает запуск службы.
#[tauri::command]
fn set_youtube_ws_mode(version_path: String, mode: String) -> Result<(), String> {
    let mode = mode.trim().to_ascii_lowercase();
    if !YOUTUBE_WS_MODES.contains(&mode.as_str()) {
        return Err(format!(
            "Неизвестный режим YouTube WS: «{mode}». Допустимо: {}.",
            YOUTUBE_WS_MODES.join(", ")
        ));
    }

    let utils_dir = Path::new(&version_path).join("utils");
    fs::create_dir_all(&utils_dir).map_err(|e| e.to_string())?;
    fs::write(
        utils_dir.join("youtube_ws.enabled"),
        format!("mode={mode}\n"),
    )
    .map_err(|e| e.to_string())
}

/// Заглушка «выключенного» IPSet из service.bat.
const IPSET_NONE_STUB: &str = "203.0.113.113/32";

/// Пути списка IP и его бэкапа. Бэкап нужен, чтобы вернуться из `none`/`any`
/// к рабочему списку: service.bat сам ничего не сохраняет.
fn ipset_paths(version_path: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let lists_dir = Path::new(version_path).join("lists");
    (
        lists_dir.join("ipset-all.txt"),
        lists_dir.join("ipset-all.txt.backup"),
    )
}

/// Состояние IPSet по содержимому `lists/ipset-all.txt`:
/// * `loaded` — нормальный список IP;
/// * `none` — только заглушка `203.0.113.113/32`;
/// * `any` — файл пустой (0 байт), service.bat не фильтрует ничего.
#[tauri::command]
fn get_ipset_state(version_path: String) -> String {
    let (list_file, _) = ipset_paths(&version_path);
    ipset_state_of(&list_file)
}

/// Состояние IPSet по файлу списка — та же логика, что у команды.
fn ipset_state_of(list_file: &Path) -> String {
    let Ok(content) = fs::read_to_string(list_file) else {
        // Файла нет — фильтровать нечего.
        return "none".to_string();
    };

    let trimmed = content.trim();
    if trimmed.is_empty() {
        return "any".to_string();
    }

    let mut lines = trimmed.lines().filter(|line| !line.trim().is_empty());
    let first = lines.next().unwrap_or("").trim();
    if first == IPSET_NONE_STUB && lines.next().is_none() {
        return "none".to_string();
    }

    "loaded".to_string()
}

#[tauri::command]
fn set_ipset_state(version_path: String, state: String) -> Result<(), String> {
    let lists_dir = Path::new(&version_path).join("lists");
    let (list_file, backup_file) = ipset_paths(&version_path);
    fs::create_dir_all(&lists_dir).map_err(|e| e.to_string())?;

    let current = get_ipset_state(version_path);
    let state = state.trim().to_ascii_lowercase();

    // Бэкап делаем один раз — при первом уходе из «загружен».
    // Перезаписывать его нельзя: иначе Any → None затрёт рабочий список
    // пустым файлом и вернуться к списку будет нечем.
    let save_backup = || -> Result<(), String> {
        if current == "loaded" && !backup_file.exists() && list_file.exists() {
            fs::copy(&list_file, &backup_file).map_err(|e| e.to_string())?;
        }
        Ok(())
    };

    match state.as_str() {
        "loaded" => {
            // Восстанавливаем только если список сейчас не в рабочем виде,
            // чтобы не затереть правки пользователя из бэкапа.
            if current != "loaded" && backup_file.exists() {
                if list_file.exists() {
                    let _ = fs::remove_file(&list_file);
                }
                fs::rename(&backup_file, &list_file).map_err(|e| e.to_string())?;
            }
        }
        "none" => {
            save_backup()?;
            fs::write(&list_file, format!("{IPSET_NONE_STUB}\n")).map_err(|e| e.to_string())?;
        }
        "any" => {
            save_backup()?;
            // Именно 0 байт: service.bat считает пустой список «все IP».
            fs::write(&list_file, "").map_err(|e| e.to_string())?;
        }
        other => {
            return Err(format!(
                "Неизвестное состояние IPSet: «{other}». Допустимо: loaded, none, any."
            ))
        }
    }

    Ok(())
}

/// Флаг `utils/check_updates.enabled` — проверка обновлений скриптов Zapret
/// в service.bat. Скрипт смотрит только на существование файла.
#[tauri::command]
fn toggle_zapret_update_check(version_path: String, enabled: bool) -> Result<(), String> {
    let utils_dir = Path::new(&version_path).join("utils");
    let flag_file = utils_dir.join("check_updates.enabled");

    if enabled {
        fs::create_dir_all(&utils_dir).map_err(|e| e.to_string())?;
        // Значение не читается, но непустой файл видно в проводнике.
        fs::write(&flag_file, "1\n").map_err(|e| e.to_string())
    } else {
        if flag_file.exists() {
            fs::remove_file(&flag_file).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

#[tauri::command]
fn get_zapret_update_check_status(version_path: String) -> bool {
    Path::new(&version_path)
        .join("utils")
        .join("check_updates.enabled")
        .exists()
}

#[tauri::command]
fn list_strategies(version_path: String) -> Result<Vec<String>, String> {
    let mut bats = Vec::new();
    if let Ok(entries) = fs::read_dir(version_path) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".bat") && !name.starts_with("service") {
                bats.push(name);
            }
        }
    }
    bats.sort();
    Ok(bats)
}

/// Путь к ветке службы zapret в реестре. `service.bat` пишет сюда имя
/// выбранной стратегии, чтобы после обновления можно было восстановить её.
const ZAPRET_SERVICE_KEY: &str = r"HKLM:\System\CurrentControlSet\Services\zapret";

/// Скрипт читает имя установленной стратегии из реестра. Значение может
/// содержать пробелы и скобки (`general (ALT11)`), поэтому берём его целиком,
/// а не разбираем вывод `reg query` по словам.
const INSTALLED_STRATEGY_SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'
$key = __KEY__
$value = $null
if (Test-Path -LiteralPath $key) {
  $item = Get-ItemProperty -LiteralPath $key -ErrorAction SilentlyContinue
  if ($null -ne $item) { $value = $item.'zapret-discord-youtube' }
}
if ($null -ne $value) { [Console]::Out.Write([string]$value) }
"#;

/// Готовит неинтерактивную копию `service.bat` и запускает установку службы.
///
/// Интерактивное меню `service.bat` нельзя кормить через stdin: его же
/// вспомогательные функции (`findstr` при отсутствующем файле) вычитывают
/// перенаправленный поток, после чего `set /p` получает EOF и меню зацикливается.
/// Поэтому делаем временную копию рядом с оригиналом (`%~dp0` должен совпадать),
/// подменяем приглашение выбора стратегии на значение из переменной окружения и
/// убираем `pause`, чтобы процесс гарантированно завершился.
const SERVICE_INSTALL_BODY: &str = r#"$dir = __DIR__
$strategy = __STRATEGY__
$serviceBat = Join-Path -Path $dir -ChildPath 'service.bat'
$autoBat = Join-Path -Path $dir -ChildPath 'service_auto.bat'
if (-not (Test-Path -LiteralPath $serviceBat)) { throw 'service.bat не найден в выбранной версии' }
$strategyName = $strategy
if ($strategyName -like '*.bat') { $strategyName = $strategyName.Substring(0, $strategyName.Length - 4) }
$bats = @(Get-ChildItem -LiteralPath $dir -Filter '*.bat' | Where-Object { $_.Name -notlike 'service*' } | Sort-Object { [Regex]::Replace($_.Name, '(\d+)', { $args[0].Value.PadLeft(8, '0') }) } | ForEach-Object { $_.Name })
$index = 0
for ($i = 0; $i -lt $bats.Count; $i++) {
  $base = [IO.Path]::GetFileNameWithoutExtension($bats[$i])
  if ([string]::Equals($base, $strategyName, [StringComparison]::OrdinalIgnoreCase)) { $index = $i + 1; break }
}
if ($index -le 0) { throw ('Стратегия «' + $strategy + '» не найдена в обновлённой версии. Установка отменена, чтобы не подменить стратегию.') }
try {
  $text = [IO.File]::ReadAllText($serviceBat)
  $nl = if ($text.Contains("`r`n")) { "`r`n" } else { "`n" }
  $firstNl = $text.IndexOf("`n")
  if ($firstNl -lt 0) { throw 'service.bat повреждён' }
  $inject = 'if /i "%~1"=="zt_autoinstall" (' + $nl + 'setlocal EnableDelayedExpansion' + $nl + 'call :game_switch_status' + $nl + 'goto service_install' + $nl + ')'
  $text = $text.Substring(0, $firstNl + 1) + $inject + $nl + $text.Substring($firstNl + 1)
  $lines = $text -split "`r?`n"
  for ($i = 0; $i -lt $lines.Count; $i++) {
    $line = $lines[$i]
    if ($line -match '^\s*set /p "choice=') { $lines[$i] = 'set "choice=%ZT_STRATEGY_INDEX%"' }
    elseif ($line -match '^\s*pause\s*$') { $lines[$i] = 'exit /b 0' }
  }
  $text = $lines -join $nl
  [IO.File]::WriteAllText($autoBat, $text, [Text.Encoding]::Default)
  $env:ZT_STRATEGY_INDEX = [string]$index
  $p = Start-Process -FilePath 'cmd.exe' -ArgumentList @('/c', ('"' + $autoBat + '" zt_autoinstall')) -WindowStyle Hidden -PassThru -Wait
  if ($null -eq $p) { throw 'Не удалось запустить установку службы zapret' }
  if ($p.ExitCode -ne 0) { throw ('service.bat завершился с кодом ' + $p.ExitCode) }
} finally {
  Remove-Item -LiteralPath $autoBat -Force -ErrorAction SilentlyContinue
}
"#;

/// Запускает встроенные тесты Zapret уже в том же повышенном процессе, чтобы
/// переустановка службы и проверка обхода уложились в один запрос UAC.
const SERVICE_TEST_BODY: &str = r#"$testScript = Join-Path -Path $dir -ChildPath 'utils\test zapret.ps1'
if (-not (Test-Path -LiteralPath $testScript)) { throw 'Не найден скрипт тестов Zapret' }
$testArgs = '-NoProfile -ExecutionPolicy Bypass -File "' + $testScript + '"'
$testProc = Start-Process -FilePath 'powershell.exe' -ArgumentList $testArgs -RedirectStandardInput __IN__ -RedirectStandardOutput __OUT__ -RedirectStandardError __ERR__ -WindowStyle Hidden -PassThru -Wait
if ($null -eq $testProc) { throw 'Не удалось запустить тесты Zapret' }
Set-Content -LiteralPath __CODE__ -Value $testProc.ExitCode -Encoding ASCII
"#;

/// Останавливает winws/winws2 — они держат драйвер WinDivert и мешают
/// переустановке службы.
const SERVICE_KILL_WINWS: &str = r#"Get-Process -Name 'winws', 'winws2' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
"#;

/// `test zapret.ps1` отказывается работать, пока существует служба `zapret`.
/// Поэтому перед тестами служба и драйверы WinDivert удаляются, а после тестов
/// (в `finally`) служба ставится заново на ту же стратегию.
const SERVICE_REMOVE_FOR_TESTS: &str = r#"$ErrorActionPreference = 'Continue'
for ($attempt = 0; $attempt -lt 10; $attempt++) {
  if (-not (Get-Service -Name 'zapret' -ErrorAction SilentlyContinue)) { break }
  & sc.exe stop zapret *> $null
  & sc.exe delete zapret *> $null
  Start-Sleep -Milliseconds 500
}
& $killWinws
foreach ($drv in @('WinDivert', 'WinDivert14')) {
  & sc.exe stop $drv *> $null
  & sc.exe delete $drv *> $null
}
Start-Sleep -Milliseconds 500
"#;

fn with_crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

fn build_service_install_body(version_path: &str, strategy_name: &str) -> String {
    with_crlf(
        &SERVICE_INSTALL_BODY
            .replace("__DIR__", &ps_quote(version_path))
            .replace("__STRATEGY__", &ps_quote(strategy_name)),
    )
}

fn build_service_test_body(input: &Path, stdout: &Path, stderr: &Path, code: &Path) -> String {
    with_crlf(
        &SERVICE_TEST_BODY
            .replace("__IN__", &ps_quote(&input.to_string_lossy()))
            .replace("__OUT__", &ps_quote(&stdout.to_string_lossy()))
            .replace("__ERR__", &ps_quote(&stderr.to_string_lossy()))
            .replace("__CODE__", &ps_quote(&code.to_string_lossy())),
    )
}

/// Тело повышенного скрипта для «Переустановить службу и проверить»:
/// установка службы → снятие службы для тестов → тесты → возврат службы.
fn build_service_reinstall_test_body(
    version_path: &str,
    strategy_name: &str,
    input: &Path,
    stdout: &Path,
    stderr: &Path,
    code: &Path,
) -> String {
    let install = build_service_install_body(version_path, strategy_name);
    let test = build_service_test_body(input, stdout, stderr, code);
    with_crlf(&format!(
        "$dir = {dir}\n\
$runInstall = {{\n{install}\n}}\n\
$killWinws = {{\n{kill}\n}}\n\
& $runInstall\n\
{remove}\n\
try {{\n{test}\n}} finally {{\n& $killWinws\n& $runInstall\n}}\n",
        dir = ps_quote(version_path),
        install = install,
        kill = with_crlf(SERVICE_KILL_WINWS),
        remove = with_crlf(SERVICE_REMOVE_FOR_TESTS),
        test = test,
    ))
}

fn read_installed_strategy_blocking() -> Result<Option<String>, String> {
    let script =
        with_crlf(&INSTALLED_STRATEGY_SCRIPT.replace("__KEY__", &ps_quote(ZAPRET_SERVICE_KEY)));
    let output = crate::win_cmd::run_powershell(&script)?;
    let value = output.trim();
    Ok(if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    })
}

/// Имя стратегии, с которой сейчас установлена служба zapret (из реестра).
#[tauri::command]
async fn get_installed_strategy() -> Result<Option<String>, String> {
    tokio::task::spawn_blocking(read_installed_strategy_blocking)
        .await
        .map_err(|e| e.to_string())?
}

fn run_service_autoinstall_blocking(
    version_path: &str,
    strategy_name: &str,
    with_tests: bool,
) -> Result<Option<String>, String> {
    let service_bat = Path::new(version_path).join("service.bat");
    if !service_bat.is_file() {
        return Err(format!("service.bat не найден: {}", service_bat.display()));
    }
    let strategy = strategy_name.trim();
    if strategy.is_empty() {
        return Err("Не выбрана стратегия для установки".into());
    }

    let test_paths = if with_tests {
        Some(zapret_tests_paths()?)
    } else {
        None
    };
    let body = if let Some((input, stdout, stderr, code)) = &test_paths {
        build_service_reinstall_test_body(version_path, strategy, input, stdout, stderr, code)
    } else {
        build_service_install_body(version_path, strategy)
    };

    let result = (|| {
        run_elevated_script(&body)?;
        let Some((_input, stdout, stderr, code)) = &test_paths else {
            return Ok(None);
        };
        let mut log = read_text_lossy(stdout.as_path());
        let err_text = read_text_lossy(stderr.as_path());
        if !err_text.trim().is_empty() {
            log.push_str("\r\n");
            log.push_str(&err_text);
        }
        let code_text = read_text_lossy(code.as_path()).trim().to_string();
        if !code_text.is_empty() && code_text != "0" {
            if log.trim().is_empty() {
                return Err(format!("Тесты завершились с кодом {code_text} без вывода"));
            }
            log = format!("[код выхода {code_text}]\r\n{log}");
        }
        Ok(Some(log))
    })();

    if let Some((input, stdout, stderr, code)) = &test_paths {
        cleanup_files(&[
            input.as_path(),
            stdout.as_path(),
            stderr.as_path(),
            code.as_path(),
        ]);
    }
    result
}

#[tauri::command]
async fn install_strategy(version_path: String, strategy_name: String) -> Result<(), String> {
    let task = tokio::task::spawn_blocking(move || {
        run_service_autoinstall_blocking(&version_path, &strategy_name, false).map(|_| ())
    });
    match tokio::time::timeout(Duration::from_secs(10 * 60), task).await {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(
            "Установка службы не завершилась за 10 минут. Проверьте окно UAC и повторите.".into(),
        ),
    }
}

/// Переустанавливает службу на стратегии из реестра и сразу проверяет обход.
/// Возвращает лог встроенных тестов Zapret.
#[tauri::command]
async fn reinstall_and_test(version_path: String, strategy_name: String) -> Result<String, String> {
    let task = tokio::task::spawn_blocking(move || {
        run_service_autoinstall_blocking(&version_path, &strategy_name, true)
            .map(|log| log.unwrap_or_default())
    });
    match tokio::time::timeout(Duration::from_secs(30 * 60), task).await {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(
            "Переустановка и тесты не завершились за 30 минут. Проверьте окно UAC и повторите."
                .into(),
        ),
    }
}

// Модули, вынесенные из этого файла. network открыт для generate_handler!,
// потому что команды регистрируются по полному пути.
// cli открыт наружу: из него `main.rs` запускает консольный режим.
pub(crate) mod blockcheck;
pub mod cli;
pub(crate) mod hosts;
pub use blockcheck::run_blockcheck_worker;
mod logs;
pub(crate) mod network;
pub(crate) mod switcher;
pub(crate) mod versions;
pub(crate) use hosts::hosts_file_path;
pub use switcher::SwitcherState;
pub(crate) use switcher::{
    load_dictionaries, lock_switcher, normalize_for_lookup, now_ms, start_switcher_thread,
    DICTIONARIES,
};
mod win_cmd;
pub(crate) use versions::{
    is_winws_exe, list_file_path, merge_text, read_list_file, read_list_files, scan_versions,
    split_zapret_line, write_list_file,
};

pub(crate) use logs::{install_panic_hook, switcher_log};
pub(crate) use win_cmd::{hide_console, ps_quote, run_elevated_script};

#[cfg(windows)]
mod clipboard;

#[cfg(windows)]
pub(crate) fn is_running_as_admin() -> bool {
    use windows::Win32::UI::Shell::IsUserAnAdmin;
    // SAFETY: IsUserAnAdmin читает токен текущего процесса, побочных
    // эффектов и указателей нет.
    unsafe { IsUserAnAdmin().as_bool() }
}

#[cfg(not(windows))]
pub(crate) fn is_running_as_admin() -> bool {
    true
}

// --- СЕТЬ, HOSTS И ИНСТРУМЕНТЫ ---

// ---------- Встроенные тесты Zapret ----------

/// Ввод для интерактивного меню `test zapret.ps1`: [1] Standard tests,
/// [1] All configs. Дальше скрипт вопросов не задаёт.
const ZAPRET_TESTS_INPUT: &str = "1\r\n1\r\n";

fn zapret_tests_paths() -> Result<(PathBuf, PathBuf, PathBuf, PathBuf), String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join("zapret-tools");
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let base = format!("zapret-tests-{}-{seq}", std::process::id());
    let input = dir.join(format!("{base}.in"));
    let stdout = dir.join(format!("{base}.out"));
    let stderr = dir.join(format!("{base}.err"));
    fs::write(&input, ZAPRET_TESTS_INPUT).map_err(|e| format!("{}: {e}", input.display()))?;
    let _ = fs::remove_file(&stdout);
    let _ = fs::remove_file(&stderr);
    Ok((input, stdout, stderr, dir.join(format!("{base}.code"))))
}

fn read_text_lossy(path: &Path) -> String {
    fs::read(path)
        .map(|bytes| crate::win_cmd::decode_console_output(&bytes))
        .unwrap_or_default()
}

fn cleanup_files(paths: &[&Path]) {
    for path in paths {
        let _ = fs::remove_file(path);
    }
}

/// Запускает `test zapret.ps1` без прав администратора (вывод собирается
/// через перенаправление stdin/stdout/stderr).
#[cfg(windows)]
fn run_tests_plain(script: &Path) -> Result<String, String> {
    let (input, stdout, stderr, code_path) = zapret_tests_paths()?;

    let result = (|| {
        let stdin = fs::File::open(&input).map_err(|e| format!("{}: {e}", input.display()))?;
        let out = fs::File::create(&stdout).map_err(|e| format!("{}: {e}", stdout.display()))?;
        let err = fs::File::create(&stderr).map_err(|e| format!("{}: {e}", stderr.display()))?;

        let mut command = Command::new("powershell");
        hide_console(&mut command);
        let script_arg = script.to_string_lossy().to_string();
        let status = command
            .args([
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                &script_arg,
            ])
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .status()
            .map_err(|e| format!("не удалось запустить PowerShell: {e}"))?;

        let mut log = read_text_lossy(&stdout);
        let err_text = read_text_lossy(&stderr);
        if !err_text.trim().is_empty() {
            log.push_str("\r\n");
            log.push_str(&err_text);
        }
        if !status.success() {
            let code = status.code().unwrap_or(-1);
            if log.trim().is_empty() {
                return Err(format!("Тесты завершились с кодом {code} без вывода"));
            }
            log = format!("[код выхода {code}]\r\n{log}");
        }
        Ok(log)
    })();

    cleanup_files(&[&input, &stdout, &stderr, &code_path]);
    result
}

#[cfg(not(windows))]
fn run_tests_plain(_script: &Path) -> Result<String, String> {
    Err("Тесты Zapret доступны только в Windows".into())
}

/// Запускает тесты через UAC: повышенный PowerShell стартует обычный процесс
/// с перенаправлением потоков в файлы. Консоль остаётся скрытой.
#[cfg(windows)]
fn run_tests_elevated(script: &Path) -> Result<String, String> {
    let (input, stdout, stderr, code_path) = zapret_tests_paths()?;

    let arg_list = ps_quote(&format!(
        "-NoProfile -ExecutionPolicy Bypass -File \"{}\"",
        script.display()
    ));
    let body = format!(
        "$argList = {arg_list}\r\n\
$p = Start-Process -FilePath 'powershell.exe' -ArgumentList $argList \
-RedirectStandardInput {input} -RedirectStandardOutput {stdout} \
-RedirectStandardError {stderr} -WindowStyle Hidden -PassThru -Wait\r\n\
if ($null -eq $p) {{ throw 'Не удалось запустить тесты Zapret' }}\r\n\
Set-Content -LiteralPath {code} -Value $p.ExitCode -Encoding ASCII\r\n",
        arg_list = arg_list,
        input = ps_quote(&input.to_string_lossy()),
        stdout = ps_quote(&stdout.to_string_lossy()),
        stderr = ps_quote(&stderr.to_string_lossy()),
        code = ps_quote(&code_path.to_string_lossy())
    );

    let result = (|| {
        run_elevated_script(&body)?;

        let mut log = read_text_lossy(&stdout);
        let err_text = read_text_lossy(&stderr);
        if !err_text.trim().is_empty() {
            log.push_str("\r\n");
            log.push_str(&err_text);
        }
        let code = read_text_lossy(&code_path).trim().to_string();
        if !code.is_empty() && code != "0" {
            if log.trim().is_empty() {
                return Err(format!("Тесты завершились с кодом {code} без вывода"));
            }
            log = format!("[код выхода {code}]\r\n{log}");
        }
        Ok(log)
    })();

    cleanup_files(&[&input, &stdout, &stderr, &code_path]);
    result
}

#[cfg(not(windows))]
fn run_tests_elevated(_script: &Path) -> Result<String, String> {
    Err("Тесты Zapret доступны только в Windows".into())
}

fn run_zapret_tests_blocking(script: &Path) -> Result<String, String> {
    let log = if is_running_as_admin() {
        run_tests_plain(script)?
    } else {
        run_tests_elevated(script)?
    };

    let log = log.trim();
    if log.is_empty() {
        return Ok("Тесты завершены, но не вывели результатов.".into());
    }
    // Не отдаём в UI мегабайты: последние 200 000 символов достаточно.
    let total = log.chars().count();
    if total > 200_000 {
        let tail: String = log.chars().skip(total - 200_000).collect();
        return Ok(format!("…[начало вывода обрезано]\r\n{tail}"));
    }
    Ok(log.to_string())
}

#[tauri::command]
async fn run_zapret_tests(version_path: String) -> Result<String, String> {
    let script = Path::new(&version_path)
        .join("utils")
        .join("test zapret.ps1");
    if !script.is_file() {
        return Err(format!("Не найден скрипт тестов: {}", script.display()));
    }

    // Скрипт взаимодействует с ipset и запускает стратегии, поэтому даём
    // до 30 минут. Сам UI ждёт асинхронно и остаётся отзывчивым.
    let task = tokio::task::spawn_blocking(move || run_zapret_tests_blocking(&script));
    match tokio::time::timeout(Duration::from_secs(30 * 60), task).await {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => {
            Err("Тесты не завершились за 30 минут. Проверьте окно UAC и повторите.".to_string())
        }
    }
}

// ---------- Инструменты (.exe в папке версии) ----------

#[derive(Debug, Serialize)]
pub struct RunningTool {
    pub pid: u32,
    pub name: String,
}

fn normalized_path(path: &Path) -> String {
    path.to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_lowercase()
}

#[tauri::command]
fn list_tools(version_path: String) -> Vec<String> {
    let mut tools = Vec::new();
    if let Ok(entries) = fs::read_dir(&version_path) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let is_exe = path
                .extension()
                .map(|ext| ext.to_string_lossy().eq_ignore_ascii_case("exe"))
                .unwrap_or(false);
            if !is_exe {
                continue;
            }
            // Ядро Zapret (winws.exe / winws2.exe) запускается стратегиями,
            // отдельная кнопка ему не нужна.
            if is_winws_exe(&path) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            tools.push(name);
        }
    }
    tools.sort_by_key(|name| name.to_lowercase());
    tools
}

#[tauri::command]
fn start_tool(version_path: String, exe_name: String) -> Result<u32, String> {
    if exe_name.contains('\\')
        || exe_name.contains('/')
        || exe_name.contains("..")
        || exe_name.trim().is_empty()
    {
        return Err("Некорректное имя файла".into());
    }
    let exe = Path::new(&version_path).join(&exe_name);
    if !exe.is_file() {
        return Err(format!("Файл не найден: {}", exe.display()));
    }
    let child = Command::new(&exe)
        .current_dir(&version_path)
        .spawn()
        .map_err(|e| format!("Не удалось запустить {exe_name}: {e}"))?;
    Ok(child.id())
}

#[tauri::command]
fn stop_tool(pid: u32) -> Result<(), String> {
    let mut sys = System::new_all();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    let pid = sysinfo::Pid::from_u32(pid);
    match sys.process(pid) {
        Some(process) => {
            if process.kill() {
                Ok(())
            } else {
                Err("Не удалось завершить процесс".into())
            }
        }
        None => Err("Процесс уже завершён".into()),
    }
}

#[tauri::command]
async fn find_tool_processes(version_path: String) -> Vec<RunningTool> {
    tokio::task::spawn_blocking(move || {
        let base = normalized_path(Path::new(&version_path));
        let mut sys = System::new_all();
        sys.refresh_processes(ProcessesToUpdate::All, true);
        let mut result = Vec::new();
        for (pid, process) in sys.processes() {
            let Some(exe) = process.exe() else { continue };
            // Ядро Zapret — не инструмент: его останавливают через службу.
            if is_winws_exe(exe) {
                continue;
            }
            let Some(parent) = exe.parent() else { continue };
            if normalized_path(parent) != base {
                continue;
            }
            let name = exe
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default();
            result.push(RunningTool {
                pid: pid.as_u32(),
                name,
            });
        }
        result.sort_by_key(|item| item.name.to_lowercase());
        result
    })
    .await
    .unwrap_or_default()
}

pub(crate) fn exclusion_matches(active: &str, exclusion: &str) -> bool {
    let active = active.trim().to_lowercase();
    let mut ex = exclusion.trim().trim_matches('"').trim().to_lowercase();
    if ex.is_empty() {
        return false;
    }
    // Разрешаем указывать процесс без расширения: «cs2» == «cs2.exe».
    if !ex.contains('.') {
        ex.push_str(".exe");
    }
    active == ex
}

// Имя активного процесса (.exe) окна на переднем плане.
#[cfg(windows)]
pub(crate) fn get_active_process_name() -> Option<String> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, FALSE};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

    // SAFETY: хэндл процесса открыт с PROCESS_QUERY_LIMITED_INFORMATION
    // и закрывается ниже; буфер для имени — на стеке, его размер передаётся API.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return None;
        }

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }

        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid).ok()?;
        let mut buffer = [0u16; 1024];
        let mut size = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut size,
        );
        let _ = CloseHandle(handle);
        result.ok()?;

        let full_path = String::from_utf16_lossy(&buffer[..(size as usize).min(buffer.len())]);
        let full_path = full_path.trim_end_matches('\0');
        let name = full_path.rsplit(['\\', '/']).next().unwrap_or(full_path);
        if name.is_empty() {
            None
        } else {
            Some(name.to_string())
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn get_active_process_name() -> Option<String> {
    None
}

#[cfg(windows)]
pub(crate) fn simulate_layout_switch() {
    use enigo::{Direction, Enigo, Key, Keyboard, Settings};

    // Эмулируем Alt + Shift — системное переключение раскладки Windows.
    let Ok(mut enigo) = Enigo::new(&Settings::default()) else {
        return;
    };
    let _ = enigo.key(Key::Alt, Direction::Press);
    let _ = enigo.key(Key::Shift, Direction::Press);
    std::thread::sleep(std::time::Duration::from_millis(30));
    let _ = enigo.key(Key::Shift, Direction::Release);
    let _ = enigo.key(Key::Alt, Direction::Release);
    // Если что-то не отправилось, Drop у Enigo отпустит оставшиеся клавиши.
}

#[cfg(not(windows))]
pub(crate) fn simulate_layout_switch() {}

pub fn run() {
    tauri::Builder::default()
        // Single instance обязан идти первым: плагин перехватывает запуск
        // второй копии до инициализации остальных плагинов и до создания окна.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            // Второй процесс сразу завершается, а уже открытое окно
            // поднимаем на передний план — в том числе из трея/свёрнутого вида.
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec!["--minimized"])))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            // Паника в фоновом потоке (хук, правка слова, восстановление буфера)
            // раньше терялась целиком: stderr у GUI-сборки никуда не виден.
            install_panic_hook(app.handle());
            let args: Vec<String> = std::env::args().collect();
            if args.contains(&"--minimized".to_string()) {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.hide();
                }
            }

            // Свитчер раскладки: общее состояние + фоновый хук клавиатуры.
            // Настройки берём из config.json, чтобы они переживали перезапуск.
            let admin = is_running_as_admin();
            let saved = read_config(app.handle());
            let switcher_state = Arc::new(Mutex::new(SwitcherState {
                enabled: saved.switcher_enabled,
                exclusions: saved.switcher_exclusions,
                word_exclusions: saved.switcher_word_exclusions,
                custom_dict_ru: saved.switcher_custom_dict_ru,
                custom_dict_en: saved.switcher_custom_dict_en,
                declined_words: saved.switcher_declined_words,
                admin,
            }));
            app.manage(Arc::clone(&switcher_state));

            // Словари грузим в фоне: старт приложения не должен ждать диск/сеть.
            let dict_app = app.handle().clone();
            std::thread::spawn(move || {
                use tauri::Emitter;
                match load_dictionaries() {
                    Ok(dicts) => {
                        let _ = DICTIONARIES.set(Some(dicts));
                        let _ = dict_app.emit("switcher-dictionaries-ready", ());
                    }
                    Err(err) => {
                        let _ = DICTIONARIES.set(None);
                        let _ = dict_app.emit(
                            "switcher-error",
                            format!("Не удалось загрузить словари свитчера: {err}"),
                        );
                    }
                }
            });

            start_switcher_thread(Arc::clone(&switcher_state), app.handle().clone());

            if !admin {
                let warn_app = app.handle().clone();
                // Даём фронтенду время подписаться на событие.
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(2500));
                    use tauri::Emitter;
                    let _ = warn_app.emit(
                        "switcher-warning",
                        "Свитчер запущен без прав администратора: в окнах, запущенных от имени администратора, перехват клавиатуры может не работать.".to_string(),
                    );
                });
            }

            let show = MenuItem::with_id(app, "show", "Открыть", true, None::<&str>)?;
            let start = MenuItem::with_id(app, "start", "Старт", true, None::<&str>)?;
            let stop = MenuItem::with_id(app, "stop", "Стоп", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Выход", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &start, &stop, &quit])?;

            // Отсутствие иконки не должно обрывать setup: раньше `unwrap()`
            // здесь давал панику и пустое окно на старте.
            let tray_builder = match app.default_window_icon() {
                Some(icon) => TrayIconBuilder::new().icon(icon.clone()),
                None => {
                    switcher_log("tray: у приложения нет иконки по умолчанию");
                    TrayIconBuilder::new()
                }
            };
            let _tray = tray_builder
                .menu(&menu)
                .show_menu_on_left_click(true)
                .on_menu_event(|app, event| {
                    match event.id.as_ref() {
                        "show" => {
                            if let Some(window) = app.get_webview_window("main") {
                                let _ = window.show();
                                let _ = window.set_focus();
                            }
                        }
                        "start" => {
                            let mut command = Command::new("powershell");
                            hide_console(&mut command);
                            let _ = command
                                .args(["-NoProfile", "-Command", "Start-Process sc -ArgumentList 'start zapret' -Verb RunAs"])
                                .spawn();
                        }
                        "stop" => {
                            let mut command = Command::new("powershell");
                            hide_console(&mut command);
                            let _ = command
                                .args(["-NoProfile", "-Command", "Start-Process sc -ArgumentList 'stop zapret' -Verb RunAs"])
                                .spawn();
                        }
                        "quit" => { app.exit(0); }
                        _ => {}
                    }
                })
                .build(app);
            if let Err(err) = &_tray {
                // Трей — необязательная часть: приложение продолжает работать.
                switcher_log(format!("tray: не удалось создать иконку в трее: {err}"));
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                // Окно уже могло быть уничтожено (выход из трея) — падать нельзя.
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_config, save_config, versions::scan_versions, find_running_winws,
            open_folder, run_as_admin, manage_service, versions::read_list_files,
            versions::read_list_file, versions::write_list_file, merge_folders, sync_github,
            versions::validate_list,
            check_zapret_version, download_zapret, install_app_update, delete_version,
            create_start_menu_shortcut,
            read_external_file, toggle_game_filter, get_game_filter_status,
            get_game_filter_config, get_youtube_ws_mode, set_youtube_ws_mode,
            set_ipset_state, get_ipset_state,
            toggle_zapret_update_check, get_zapret_update_check_status, list_strategies, install_strategy,
            get_installed_strategy, reinstall_and_test,
            versions::smart_parse_domains, versions::clean_and_validate,
            versions::consolidate_subdomains, check_dead_domains,
            get_trash_files, restore_trash_file, empty_trash,
            switcher::update_switcher_config, switcher::get_switcher_config,
            switcher::start_switcher_listener,
            switcher::add_switcher_word_exclusion, switcher::remove_switcher_word_exclusion,
            switcher::get_custom_words, switcher::add_custom_word,
            switcher::remove_custom_word,
            switcher::decline_custom_word, switcher::remove_declined_word,
            switcher::clear_declined_words,
            switcher::get_running_processes,
            blockcheck::run_blockcheck, blockcheck::save_blockcheck_strategy,
            network::list_network_interfaces, network::get_dns_state,
            network::set_dns, network::reset_dns,
            network::toggle_quic_block, network::get_quic_block_state,
            logs::get_log_tail, logs::open_switcher_log,
            hosts::read_hosts, hosts::update_hosts, hosts::auto_update_hosts, run_zapret_tests,
            list_tools, start_tool, stop_tool, find_tool_processes
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod game_filter_tests {
    use super::*;

    /// Временная папка вида `%TEMP%\zapret-game-filter-<n>`.
    fn temp_version_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("zapret-game-filter-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("utils")).expect("temp dir");
        dir
    }

    #[test]
    fn accepts_valid_port_ranges() {
        for value in ["1024-65535", "443", "80,443,1000-2000", " 1024 - 65535 "] {
            assert!(
                validate_port_range(value).is_ok(),
                "должен принять «{value}»"
            );
        }
    }

    #[test]
    fn rejects_invalid_port_ranges() {
        for value in [
            "",
            "  ",
            "abc",
            "0",
            "65536",
            "2000-1000",
            "80,",
            "-",
            "80-",
        ] {
            assert!(
                validate_port_range(value).is_err(),
                "должен отклонить «{value}»"
            );
        }
    }

    #[test]
    fn youtube_ws_defaults_to_ws_disorder_without_file() {
        let dir = temp_version_dir("ytws-missing");
        let path = dir.to_string_lossy().to_string();
        // service.bat создаёт файл с этим режимом, поэтому «нет файла» = включено.
        assert_eq!(read_youtube_ws_mode(&path), "ws-disorder");
    }

    #[test]
    fn youtube_ws_roundtrip_and_validation() {
        let dir = temp_version_dir("ytws-roundtrip");
        let path = dir.to_string_lossy().to_string();
        let flag_file = dir.join("utils").join("youtube_ws.enabled");

        set_youtube_ws_mode(path.clone(), "ws-fake".to_string()).expect("set mode");
        assert_eq!(fs::read_to_string(&flag_file).unwrap(), "mode=ws-fake\n");
        assert_eq!(read_youtube_ws_mode(&path), "ws-fake");

        // Мусор из чужих подстановок не должен уехать в аргументы winws2.
        fs::write(&flag_file, "mode=%YoutubeWSActions%\n").unwrap();
        assert_eq!(read_youtube_ws_mode(&path), "ws-disorder");

        assert!(set_youtube_ws_mode(path.clone(), "off".to_string()).is_err());
        assert_eq!(read_youtube_ws_mode(&path), "ws-disorder");
    }

    #[test]
    fn writes_and_reads_service_bat_format() {
        let dir = temp_version_dir("roundtrip");
        let path = dir.to_string_lossy().to_string();

        // Файла нет — фильтр выключен, значения по умолчанию.
        let (enabled, mode, tcp, udp) = read_game_filter_config(&path);
        assert!(!enabled);
        assert_eq!(mode, "all");
        assert_eq!(tcp, "1024-65535");
        assert_eq!(udp, "1024-65535");

        toggle_game_filter(
            path.clone(),
            true,
            Some("tcp".to_string()),
            Some("443".to_string()),
            Some("1024-65535".to_string()),
        )
        .expect("toggle on");

        let flag_file = dir.join("utils").join("game_filter.enabled");
        assert_eq!(
            fs::read_to_string(&flag_file).unwrap(),
            "mode=tcp\ntcp=443\nudp=1024-65535\n"
        );

        let (enabled, mode, tcp, udp) = read_game_filter_config(&path);
        assert!(enabled);
        assert_eq!(mode, "tcp");
        assert_eq!(tcp, "443");
        assert_eq!(udp, "1024-65535");

        // Выключение убирает файл.
        toggle_game_filter(path.clone(), false, None, None, None).expect("toggle off");
        assert!(!flag_file.exists());
        assert!(!read_game_filter_config(&path).0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeps_old_stub_file_as_enabled() {
        let dir = temp_version_dir("legacy");
        let path = dir.to_string_lossy().to_string();
        fs::write(dir.join("utils").join("game_filter.enabled"), "ENABLED").unwrap();

        let (enabled, mode, tcp, udp) = read_game_filter_config(&path);
        assert!(enabled);
        // Ключей в старой заглушке нет — остаются значения по умолчанию.
        assert_eq!(mode, "all");
        assert_eq!(tcp, "1024-65535");
        assert_eq!(udp, "1024-65535");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_unknown_mode() {
        let dir = temp_version_dir("mode");
        let path = dir.to_string_lossy().to_string();
        let err = toggle_game_filter(path, true, Some("icmp".to_string()), None, None)
            .expect_err("icmp не поддерживается service.bat");
        assert!(err.contains("icmp"));
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod service_flags_tests {
    use super::*;

    fn temp_version_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("zapret-flags-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("lists")).expect("lists");
        fs::create_dir_all(dir.join("utils")).expect("utils");
        dir
    }

    const REAL_LIST: &str = "1.1.1.1/32\n2.2.2.2/32\n";

    #[test]
    fn ipset_reports_three_states() {
        let dir = temp_version_dir("states");
        let path = dir.to_string_lossy().to_string();

        // Файла нет — фильтровать нечего.
        assert_eq!(get_ipset_state(path.clone()), "none");

        let list_file = dir.join("lists").join("ipset-all.txt");
        fs::write(&list_file, REAL_LIST).unwrap();
        assert_eq!(get_ipset_state(path.clone()), "loaded");

        fs::write(&list_file, "203.0.113.113/32\n").unwrap();
        assert_eq!(get_ipset_state(path.clone()), "none");

        fs::write(&list_file, "").unwrap();
        assert_eq!(get_ipset_state(path.clone()), "any");

        // Пробелы и переводы строк пустым файл не делают.
        fs::write(&list_file, "  \r\n\n").unwrap();
        assert_eq!(get_ipset_state(path), "any");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ipset_keeps_backup_across_none_and_any() {
        let dir = temp_version_dir("backup");
        let path = dir.to_string_lossy().to_string();
        let list_file = dir.join("lists").join("ipset-all.txt");
        let backup_file = dir.join("lists").join("ipset-all.txt.backup");
        fs::write(&list_file, REAL_LIST).unwrap();

        set_ipset_state(path.clone(), "none".into()).expect("none");
        assert_eq!(
            fs::read_to_string(&list_file).unwrap(),
            "203.0.113.113/32\n"
        );
        assert_eq!(fs::read_to_string(&backup_file).unwrap(), REAL_LIST);

        // Переход none → any не должен затереть бэкап пустым файлом.
        set_ipset_state(path.clone(), "any".into()).expect("any");
        assert_eq!(fs::read_to_string(&list_file).unwrap(), "");
        assert_eq!(fs::read_to_string(&backup_file).unwrap(), REAL_LIST);
        assert_eq!(get_ipset_state(path.clone()), "any");

        // Возврат к рабочему списку восстанавливает исходное содержимое.
        set_ipset_state(path.clone(), "loaded".into()).expect("loaded");
        assert_eq!(fs::read_to_string(&list_file).unwrap(), REAL_LIST);
        assert!(!backup_file.exists());
        assert_eq!(get_ipset_state(path), "loaded");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ipset_allows_loaded_to_any() {
        let dir = temp_version_dir("loaded-any");
        let path = dir.to_string_lossy().to_string();
        let list_file = dir.join("lists").join("ipset-all.txt");
        let backup_file = dir.join("lists").join("ipset-all.txt.backup");
        fs::write(&list_file, REAL_LIST).unwrap();

        set_ipset_state(path.clone(), "any".into()).expect("any");
        assert_eq!(fs::read_to_string(&list_file).unwrap(), "");
        assert_eq!(fs::read_to_string(&backup_file).unwrap(), REAL_LIST);

        set_ipset_state(path, "loaded".into()).expect("loaded");
        assert_eq!(fs::read_to_string(&list_file).unwrap(), REAL_LIST);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ipset_rejects_unknown_state() {
        let dir = temp_version_dir("bad-state");
        let path = dir.to_string_lossy().to_string();
        let err = set_ipset_state(path, "everything".into()).expect_err("неизвестное состояние");
        assert!(err.contains("everything"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zapret_update_flag_toggles_file() {
        let dir = temp_version_dir("updates");
        let path = dir.to_string_lossy().to_string();
        let flag = dir.join("utils").join("check_updates.enabled");

        assert!(!get_zapret_update_check_status(path.clone()));

        toggle_zapret_update_check(path.clone(), true).expect("on");
        assert!(flag.exists());
        assert!(get_zapret_update_check_status(path.clone()));

        toggle_zapret_update_check(path.clone(), false).expect("off");
        assert!(!flag.exists());
        assert!(!get_zapret_update_check_status(path));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_defaults_to_enabled_autocheck() {
        // Новый конфиг и старый файл без поля — автопроверка включена.
        assert!(Config::default().auto_check_updates);
        let old: Config = serde_json::from_str(r#"{"root_path":null}"#).expect("old config");
        assert!(old.auto_check_updates);

        // Явное false переживает сериализацию.
        let config = Config {
            auto_check_updates: false,
            ..Default::default()
        };
        let json = serde_json::to_string(&config).unwrap();
        let parsed: Config = serde_json::from_str(&json).unwrap();
        assert!(!parsed.auto_check_updates);
    }
}

#[cfg(test)]
mod security_helpers_tests {
    use super::*;
    use crate::switcher::word_for_log;

    #[test]
    fn word_log_redacts_text_when_disabled() {
        assert_eq!(word_for_log("секрет", false), "<6 симв.>");
        assert_eq!(word_for_log("секрет", true), "'секрет'");
    }

    #[test]
    fn plain_file_names_reject_traversal() {
        for name in ["", ".", "..", "a/b", "a\\b", "C:evil", "a\0b"] {
            assert!(!is_plain_file_name(name), "должно быть отклонено: {name:?}");
        }
        for name in ["domains.txt", "list-user.txt", "hosts", "a.b.c"] {
            assert!(is_plain_file_name(name), "должно быть принято: {name:?}");
        }
    }

    #[test]
    fn version_tag_is_restricted() {
        for tag in ["1.9.2", "v1.9.2", "1_9-2"] {
            assert!(is_safe_version_tag(tag), "должно быть принято: {tag}");
        }
        for tag in ["", "../1.9", "1.9/2", "1.9 2", "1.9\\2", "1.9:2"] {
            assert!(!is_safe_version_tag(tag), "должно быть отклонено: {tag:?}");
        }
    }

    #[test]
    fn version_folder_must_be_direct_child() {
        let root = std::env::temp_dir().join(format!("zapret-root-{}", std::process::id()));
        let outside = std::env::temp_dir().join(format!("zapret-outside-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(root.join("zapret-1.9")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        assert!(is_version_child(&root, &root.join("zapret-1.9")));
        assert!(!is_version_child(&root, &root));
        assert!(!is_version_child(&root, &outside));
        assert!(is_inside_root(&root, &root.join("zapret-1.9")));
        assert!(!is_inside_root(&root, &outside));

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }
}

#[cfg(all(test, windows))]
mod hosts_temp_file_tests {
    use super::*;
    use std::io::Read as _;
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn locked_temp_file_rejects_writes_and_allows_reads() {
        let path = unique_temp_path("zapret-lock-test", "txt");
        let guard = create_locked_temp_file(&path, b"payload").expect("create");
        assert!(
            fs::OpenOptions::new().write(true).open(&path).is_err(),
            "второй дескриптор не должен получить запись"
        );
        assert!(
            fs::remove_file(&path).is_err(),
            "открытый дескриптор не должен разрешать удаление"
        );
        assert_eq!(fs::read(&path).unwrap(), b"payload".to_vec());
        drop(guard);
        let _ = fs::remove_file(&path);
    }

    /// Привилегированный скрипт читает файл через FileStream с `FileShare.ReadWrite`.
    /// С `[IO.File]::ReadAllText` (FileShare.Read) он падал с «файл используется
    /// другим процессом» — это ломало авто-обновление hosts.
    #[test]
    fn locked_temp_file_opens_for_powershell_style_read() {
        let path = unique_temp_path("zapret-read-share-test", "txt");
        let guard = create_locked_temp_file(&path, b"payload").expect("create");
        let mut reader = fs::OpenOptions::new()
            .read(true)
            // FILE_SHARE_READ | FILE_SHARE_WRITE, как [IO.FileShare]::ReadWrite.
            .share_mode(0x3)
            .open(&path)
            .expect("чтение с общим доступом должно открываться");
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"payload".to_vec());
        drop(reader);
        drop(guard);
        let _ = fs::remove_file(&path);
    }

    /// Сквозная проверка: тот же PowerShell, что и в UAC-скрипте, читает
    /// залоченный файл, а UTF-8 кириллица декодируется в 6 символов.
    #[test]
    fn powershell_reads_locked_temp_file() {
        let path = unique_temp_path("zapret-ps-read-test", "txt");
        let guard = create_locked_temp_file(&path, "привет".as_bytes()).expect("create");
        let script = format!("{}$content.Length", ps_read_locked_temp(&path));
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .expect("запуск powershell");
        assert!(
            output.status.success(),
            "powershell: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "6");
        drop(guard);
        let _ = fs::remove_file(&path);
    }
}

#[cfg(test)]
mod update_tests {
    use super::*;

    #[test]
    fn update_replaces_existing_version_and_keeps_settings() {
        let root = std::env::temp_dir().join("zapret-update-apply");
        let _ = fs::remove_dir_all(&root);

        // Распакованный архив: одна папка со сборкой.
        let extract_root = root.join("temp_extracted");
        let extract = extract_root.join("zapret-discord-youtube-2.0.0");
        fs::create_dir_all(extract.join("lists")).expect("lists");
        fs::create_dir_all(extract.join("utils")).expect("utils");
        fs::write(
            extract.join("service.bat"),
            "set \"LOCAL_VERSION=2.0.0\"\r\n",
        )
        .expect("bat");
        fs::write(extract.join("lists").join("ipset-all.txt"), "5.5.5.5/32\n").expect("ipset");
        fs::write(
            extract.join("utils").join("check_updates.enabled"),
            "enabled",
        )
        .expect("flag");

        // Папка этой версии уже лежит с прошлой попытки обновления.
        let new_dir = root.join("zapret-discord-youtube-2.0.0");
        fs::create_dir_all(&new_dir).expect("new dir");
        fs::write(new_dir.join("stale.txt"), "old").expect("stale");

        // Пользовательская сборка: IPSet выключен (0 байт), флаг обновлений снят.
        let old_dir = root.join("zapret-discord-youtube-1.10.4");
        fs::create_dir_all(old_dir.join("lists")).expect("old lists");
        fs::create_dir_all(old_dir.join("utils")).expect("old utils");
        fs::write(old_dir.join("lists").join("ipset-all.txt"), "").expect("old ipset");
        fs::write(
            old_dir.join("utils").join("check_updates.enabled"),
            "disabled",
        )
        .expect("old flag");

        let name = apply_zapret_archive(
            &extract_root,
            &new_dir,
            "zapret-discord-youtube-2.0.0",
            &old_dir,
        )
        .expect("apply archive");

        assert_eq!(name, "zapret-discord-youtube-2.0.0");
        assert!(new_dir.join("service.bat").is_file());
        assert!(!new_dir.join("stale.txt").exists());
        assert_eq!(
            fs::read_to_string(new_dir.join("lists").join("ipset-all.txt")).expect("ipset"),
            ""
        );
        assert_eq!(
            fs::read_to_string(new_dir.join("utils").join("check_updates.enabled")).expect("flag"),
            "disabled"
        );
        let backups = fs::read_dir(&root)
            .expect("root")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".backup-"))
            .count();
        assert_eq!(backups, 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn update_removes_flags_disabled_in_old_version() {
        let root = std::env::temp_dir().join(format!("zapret-update-flags-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let old_utils = root.join("old").join("utils");
        let new_utils = root.join("new").join("utils");
        fs::create_dir_all(&old_utils).unwrap();
        fs::create_dir_all(&new_utils).unwrap();
        fs::write(old_utils.join("game_filter.enabled"), "mode=all\n").unwrap();
        fs::write(new_utils.join("game_filter.enabled"), "mode=tcp\n").unwrap();
        fs::write(new_utils.join("check_updates.enabled"), "enabled").unwrap();

        sync_utils_flags(&old_utils, &new_utils);

        assert_eq!(
            fs::read_to_string(new_utils.join("game_filter.enabled")).unwrap(),
            "mode=all\n"
        );
        assert!(!new_utils.join("check_updates.enabled").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn update_requires_single_directory_in_archive() {
        let dir = std::env::temp_dir().join("zapret-update-empty");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        assert!(first_extracted_dir(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod service_install_tests {
    use super::*;

    #[test]
    fn install_body_targets_strategy_without_stdin() {
        let body = build_service_install_body(r"C:\Zapret Test", "general (ALT11)");
        assert!(body.contains("zt_autoinstall"));
        assert!(body.contains("set \"choice=%ZT_STRATEGY_INDEX%\""));
        assert!(body.contains("'general (ALT11)'"));
        assert!(body.contains("PadLeft(8, '0')"));
        // Меню не должно получать ввод через stdin: только патч и env-переменная.
        assert!(body.contains("if ($line -match '^\\s*set /p \"choice=')"));
        // Game Filter подставляется в аргументы ровно этими переменными, а выставляет их
        // только :game_switch_status. Без вызова порты выйдут пустыми и служба упадёт.
        assert!(body.contains("call :game_switch_status"));
    }

    #[test]
    fn reinstall_test_body_removes_service_before_tests_and_restores_it_after() {
        let body = build_service_reinstall_test_body(
            r"C:\Zapret Test",
            "general (ALT11)",
            Path::new(r"C:\Temp\in"),
            Path::new(r"C:\Temp\out"),
            Path::new(r"C:\Temp\err"),
            Path::new(r"C:\Temp\code"),
        );
        let install_at = body.find("zt_autoinstall").expect("install");
        let remove_at = body.find("& sc.exe delete zapret").expect("remove");
        let test_at = body.find("test zapret.ps1").expect("test");
        let finally_at = body[test_at..]
            .find("} finally {")
            .map(|i| i + test_at)
            .expect("finally");
        let restore_at = body[finally_at..]
            .find("& $runInstall")
            .map(|i| i + finally_at)
            .expect("restore");
        assert!(install_at < remove_at);
        assert!(remove_at < test_at);
        assert!(test_at < finally_at);
        assert!(finally_at < restore_at);
        assert!(body.contains("$dir = 'C:\\Zapret Test'"));
        // Установка должна вызываться дважды: до тестов и в finally.
        assert_eq!(body.matches("& $runInstall").count(), 2);
    }

    #[test]
    fn crlf_normalization_is_stable() {
        assert_eq!(with_crlf("a\nb"), "a\r\nb");
        assert_eq!(with_crlf("a\r\nb"), "a\r\nb");
        assert_eq!(with_crlf("a\r\nb\nc"), "a\r\nb\r\nc");
    }
}

#[cfg(test)]
mod tools_tests {
    use super::*;

    #[test]
    fn list_tools_skips_zapret_core() {
        let dir = std::env::temp_dir().join(format!(
            "zapret-tools-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for name in ["winws.exe", "winws2.exe", "byedpi.exe", "readme.txt"] {
            fs::write(dir.join(name), b"").unwrap();
        }

        let tools = list_tools(dir.to_string_lossy().to_string());
        assert_eq!(tools, vec!["byedpi.exe".to_string()]);

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod service_command_tests {
    use super::*;

    #[test]
    fn manage_service_escapes_apostrophe_in_path() {
        let command =
            build_manage_service_command("install", r"C:\Users\O'Brien\zapret\service.bat")
                .expect("command");
        assert!(command.contains("O''Brien"));
        assert!(!command.contains("O'Brien"));
        assert!(build_manage_service_command("unknown", "x").is_err());
    }

    #[test]
    fn ps_quote_doubles_apostrophes() {
        assert_eq!(ps_quote(r"C:\Users\O'Brien"), r"'C:\Users\O''Brien'");
    }
}

#[cfg(test)]
mod merge_folders_tests {
    use super::*;

    #[test]
    fn merge_folders_rejects_same_or_nested_dirs() {
        let base = std::env::temp_dir().join(format!("zapret-merge-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let outer = base.join("outer");
        let inner = outer.join("inner");
        let other = base.join("other");
        fs::create_dir_all(&inner).unwrap();
        fs::create_dir_all(&other).unwrap();

        let arg = |path: &Path| path.to_string_lossy().to_string();
        assert!(merge_folders(arg(&outer), arg(&outer)).is_err());
        assert!(merge_folders(arg(&outer), arg(&inner)).is_err());
        assert!(merge_folders(arg(&inner), arg(&outer)).is_err());

        fs::write(outer.join("a.txt"), "one\n").unwrap();
        fs::write(other.join("b.txt"), "two\n").unwrap();
        assert!(merge_folders(arg(&outer), arg(&other)).is_ok());
        let merged = fs::read_to_string(other.join("a.txt")).unwrap();
        assert_eq!(merged, "one\n");

        let _ = fs::remove_dir_all(&base);
    }
}

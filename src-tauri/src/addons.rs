//! Менеджер аддонов хаба.
//!
//! Аддон — отдельный zip-пакет: `manifest.json`, интерфейс (HTML/JS/CSS/иконка)
//! и собственный exe-бэкенд. Хаб ставит пакеты в
//! `%APPDATA%\com.zapret.tools\addons\<id>`, запускает включённые аддоны
//! отдельными процессами и общается с ними строками JSON по stdin/stdout.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

/// Ограничения распаковки: аддон — код и интерфейс, а не образ диска.
const MAX_ARCHIVE_FILES: usize = 500;
const MAX_TOTAL_BYTES: u64 = 200 * 1024 * 1024;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_ID_LEN: usize = 40;
const CALL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Столько живёт недоделанная установка, прежде чем её папку уберут при старте.
const STAGING_MAX_AGE: Duration = Duration::from_secs(60 * 60);
/// Предел размера пакета, который хаб скачивает с GitHub Releases.
const MAX_DOWNLOAD_BYTES: u64 = 200 * 1024 * 1024;
/// Лог хаба растёт вечно; при 2 МБ файл уходит в `.1`.
const HUB_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// Конфиг хаба: какие аддоны отключены и автопроверка обновлений хаба.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct HubConfig {
    #[serde(default)]
    pub disabled_addons: Vec<String>,
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
}

fn default_true() -> bool {
    true
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            disabled_addons: Vec::new(),
            auto_check_updates: true,
        }
    }
}

/// Описание аддона из manifest.json.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AddonManifest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub version: String,
    #[serde(default)]
    pub icon: Option<String>,
    /// HTML-фрагмент интерфейса аддона.
    pub ui: String,
    /// JS-скрипт аддона (выполняется в окне хаба).
    pub script: String,
    #[serde(default)]
    pub style: Option<String>,
    /// exe-бэкенд аддона внутри пакета.
    pub backend: String,
    #[serde(default)]
    pub min_hub_version: Option<String>,
    /// Платный аддон: запускается только с активной лицензией.
    #[serde(default)]
    pub paid: bool,
}

/// Аддон для интерфейса хаба.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AddonInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub icon: Option<String>,
    pub ui: String,
    pub script: String,
    pub style: Option<String>,
    pub backend: String,
    pub enabled: bool,
    pub running: bool,
    /// Платный аддон: запускается только с активной лицензией.
    pub paid: bool,
}

/// Папка данных хаба (`%APPDATA%\com.zapret.tools`).
pub fn default_data_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("com.zapret.tools")
}

pub fn addons_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("addons")
}

fn config_path(data_dir: &Path) -> PathBuf {
    data_dir.join("config.json")
}

pub fn read_hub_config(data_dir: &Path) -> HubConfig {
    let Ok(text) = fs::read_to_string(config_path(data_dir)) else {
        return HubConfig::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn write_hub_config(data_dir: &Path, config: &HubConfig) -> Result<(), String> {
    fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let text = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    fs::write(config_path(data_dir), text).map_err(|e| e.to_string())
}

/// Переносит настройки старого общего config.json в конфиги аддонов.
///
/// Старый Zapret Tools хранил всё в одном файле. После разделения на аддоны
/// настройки Zapret и свитчера должны оказаться в папках своих аддонов, иначе
/// пользователь потеряет выбранную папку Zapret и исключения свитчера.
pub fn migrate_legacy_config(data_dir: &Path) -> Result<(), String> {
    let path = config_path(data_dir);
    let Ok(raw) = fs::read_to_string(&path) else {
        return Ok(());
    };
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) else {
        return Ok(());
    };

    let zapret_dir = addons_dir(data_dir).join("zapret");
    let zapret_config = zapret_dir.join("config.json");
    if !zapret_config.exists()
        && (obj.contains_key("root_path") || obj.contains_key("active_version"))
    {
        fs::create_dir_all(&zapret_dir).map_err(|e| e.to_string())?;
        let cfg = json!({
            "root_path": obj.get("root_path").cloned().unwrap_or(Value::Null),
            "active_version": obj.get("active_version").cloned().unwrap_or(Value::Null),
        });
        fs::write(
            &zapret_config,
            serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
    }

    let switcher_keys = [
        "switcher_enabled",
        "switcher_exclusions",
        "switcher_word_exclusions",
        "switcher_custom_dict_ru",
        "switcher_custom_dict_en",
        "switcher_declined_words",
    ];
    let switcher_dir = addons_dir(data_dir).join("switcher");
    let switcher_config = switcher_dir.join("config.json");
    if !switcher_config.exists() && switcher_keys.iter().any(|key| obj.contains_key(*key)) {
        fs::create_dir_all(&switcher_dir).map_err(|e| e.to_string())?;
        let mut cfg = Map::new();
        for key in switcher_keys {
            if let Some(value) = obj.get(key) {
                cfg.insert(key.to_string(), value.clone());
            }
        }
        fs::write(
            &switcher_config,
            serde_json::to_string_pretty(&Value::Object(cfg)).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
    }

    let hub = HubConfig {
        disabled_addons: obj
            .get("disabled_addons")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default(),
        auto_check_updates: obj
            .get("auto_check_updates")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    };
    write_hub_config(data_dir, &hub)?;
    Ok(())
}

fn is_valid_addon_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Относительный путь без `..`, абсолютных корней и дисков.
fn is_safe_relative(path: &str) -> bool {
    if path.is_empty() || path.contains('\\') || path.contains(':') || path.contains('\0') {
        return false;
    }
    let parsed = Path::new(path);
    !parsed.is_absolute()
        && parsed
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

fn validate_manifest(manifest: &AddonManifest) -> Result<(), String> {
    if !is_valid_addon_id(&manifest.id) {
        return Err(format!(
            "Недопустимый id аддона «{}»: разрешены a-z, 0-9, «-» и «_»",
            manifest.id
        ));
    }
    if manifest.name.trim().is_empty() || manifest.name.chars().count() > 80 {
        return Err("У аддона должно быть имя (до 80 символов)".into());
    }
    if manifest.version.trim().is_empty() || manifest.version.chars().count() > 40 {
        return Err("У аддона должна быть версия (до 40 символов)".into());
    }
    if manifest.description.chars().count() > 600 {
        return Err("Описание аддона длиннее 600 символов".into());
    }
    for (field, value) in [
        ("ui", Some(manifest.ui.as_str())),
        ("script", Some(manifest.script.as_str())),
        ("style", manifest.style.as_deref()),
        ("icon", manifest.icon.as_deref()),
        ("backend", Some(manifest.backend.as_str())),
    ] {
        if let Some(value) = value {
            if !is_safe_relative(value) {
                return Err(format!(
                    "Поле «{field}» в manifest.json должно быть относительным путём внутри пакета"
                ));
            }
        }
    }
    Ok(())
}

fn read_manifest(path: &Path) -> Result<AddonManifest, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let manifest: AddonManifest =
        serde_json::from_str(&text).map_err(|e| format!("manifest.json: {e}"))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

fn manifest_file(path: &Path, file: &str) -> Result<(), String> {
    let full = path.join(file);
    if full.is_file() {
        Ok(())
    } else {
        Err(format!("В пакете аддона нет файла «{file}»"))
    }
}

fn check_package_files(dir: &Path, manifest: &AddonManifest) -> Result<(), String> {
    manifest_file(dir, &manifest.ui)?;
    manifest_file(dir, &manifest.script)?;
    manifest_file(dir, &manifest.backend)?;
    if let Some(style) = &manifest.style {
        manifest_file(dir, style)?;
    }
    if let Some(icon) = &manifest.icon {
        manifest_file(dir, icon)?;
    }
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path, files: &mut usize, total: &mut u64) -> Result<(), String> {
    let entries = fs::read_dir(src).map_err(|e| format!("{}: {e}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let name = entry.file_name();
        let target = dst.join(&name);
        let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() {
            return Err("Пакет аддона не должен содержать символические ссылки".into());
        }
        if meta.is_dir() {
            fs::create_dir_all(&target).map_err(|e| e.to_string())?;
            copy_tree(&path, &target, files, total)?;
        } else if meta.is_file() {
            *files += 1;
            if *files > MAX_ARCHIVE_FILES {
                return Err(format!("В пакете больше {MAX_ARCHIVE_FILES} файлов"));
            }
            *total += meta.len();
            if *total > MAX_TOTAL_BYTES {
                return Err("Пакет аддона больше 200 МБ".into());
            }
            fs::copy(&path, &target).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn unique_staging_dir(addons: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    addons.join(format!(".staging-{}-{seq}", std::process::id()))
}

/// Удаляет брошенные папки `.staging-*` старше `max_age`. Они остаются после
/// аварийного закрытия хаба во время установки аддона и могут занимать до 200 МБ.
fn cleanup_stale_staging(addons: &Path, max_age: Duration) {
    let Ok(entries) = fs::read_dir(addons) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !name.starts_with(".staging-") && !name.starts_with(".backup-") {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let old_enough = fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= max_age);
        if !old_enough {
            continue;
        }
        // Если основной папки аддона нет, а резервная есть — возвращаем
        // резервную на место (так бывает после сбоя замены файлов).
        if let Some(rest) = name.strip_prefix(".backup-") {
            if let Some((id, stamp)) = rest.rsplit_once('-') {
                let restore = is_valid_addon_id(id)
                    && !stamp.is_empty()
                    && stamp.chars().all(|c| c.is_ascii_digit())
                    && !addons.join(id).exists();
                if restore && fs::rename(&path, addons.join(id)).is_ok() {
                    continue;
                }
            }
        }
        let _ = fs::remove_dir_all(&path);
    }
}

fn install_from_dir(src: &Path, addons: &Path) -> Result<AddonManifest, String> {
    let manifest = read_manifest(&src.join("manifest.json"))?;
    check_package_files(src, &manifest)?;
    fs::create_dir_all(addons).map_err(|e| e.to_string())?;
    let staging = unique_staging_dir(addons);
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let mut files = 0usize;
    let mut total = 0u64;
    let copied = copy_tree(src, &staging, &mut files, &mut total);
    if let Err(err) = copied {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }
    if let Err(err) = finish_install(&staging, addons, &manifest) {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }
    Ok(manifest)
}

fn read_zip_manifest(archive: &mut zip::ZipArchive<fs::File>) -> Result<AddonManifest, String> {
    let mut entry = archive
        .by_name("manifest.json")
        .map_err(|_| "В архиве нет manifest.json в корне".to_string())?;
    if entry.size() > MAX_MANIFEST_BYTES {
        return Err("manifest.json слишком большой".into());
    }
    let mut text = String::new();
    entry
        .read_to_string(&mut text)
        .map_err(|e| format!("manifest.json: {e}"))?;
    let manifest: AddonManifest =
        serde_json::from_str(&text).map_err(|e| format!("manifest.json: {e}"))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

fn install_from_zip(zip_path: &Path, addons: &Path) -> Result<AddonManifest, String> {
    let file = fs::File::open(zip_path).map_err(|e| format!("{}: {e}", zip_path.display()))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("Не удалось открыть архив: {e}"))?;
    let manifest = read_zip_manifest(&mut archive)?;
    if archive.len() > MAX_ARCHIVE_FILES {
        return Err(format!("В архиве больше {MAX_ARCHIVE_FILES} файлов"));
    }
    fs::create_dir_all(addons).map_err(|e| e.to_string())?;
    let staging = unique_staging_dir(addons);
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;

    let mut total = 0u64;
    let extracted = (|| -> Result<(), String> {
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).map_err(|e| e.to_string())?;
            if entry.is_dir() {
                continue;
            }
            if entry.size() > MAX_TOTAL_BYTES {
                return Err("Файл в архиве больше 200 МБ".into());
            }
            let Some(enclosed) = entry.enclosed_name() else {
                return Err("Архив содержит недопустимый путь".into());
            };
            if let Some(mode) = entry.unix_mode() {
                if mode & 0o170000 == 0o120000 {
                    return Err("Архив аддона не должен содержать символические ссылки".into());
                }
            }
            let relative = enclosed.to_path_buf();
            if relative.components().next().is_none()
                || !relative
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
            {
                return Err("Архив содержит недопустимый путь".into());
            }
            total += entry.size();
            if total > MAX_TOTAL_BYTES {
                return Err("Пакет аддона больше 200 МБ".into());
            }
            let target = staging.join(&relative);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let mut out = fs::File::create(&target).map_err(|e| e.to_string())?;
            std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
        }
        Ok(())
    })();
    if let Err(err) = extracted {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }
    if let Err(err) = check_package_files(&staging, &manifest) {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }
    if let Err(err) = finish_install(&staging, addons, &manifest) {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }
    Ok(manifest)
}

/// Переносит распакованный пакет в `addons/<id>`, сохраняя config.json аддона.
///
/// Старая папка сначала уходит в `.backup-*`, а не удаляется: если перенос
/// новой версии не удался (файл занят, нет прав), старая возвращается на место.
fn finish_install(staging: &Path, addons: &Path, manifest: &AddonManifest) -> Result<(), String> {
    let target = addons.join(&manifest.id);
    let old_config = target.join("config.json");
    let saved_config = fs::read(&old_config).ok();
    if let Some(saved) = saved_config {
        fs::write(staging.join("config.json"), saved).map_err(|e| e.to_string())?;
    }
    let backup = if target.exists() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let backup = addons.join(format!(".backup-{}-{stamp}", manifest.id));
        let _ = fs::remove_dir_all(&backup);
        fs::rename(&target, &backup)
            .map_err(|e| format!("Не удалось заменить старую версию аддона: {e}"))?;
        Some(backup)
    } else {
        None
    };
    if let Err(err) = fs::rename(staging, &target) {
        if let Some(backup) = &backup {
            let _ = fs::rename(backup, &target);
        }
        return Err(err.to_string());
    }
    if let Some(backup) = backup {
        let _ = fs::remove_dir_all(&backup);
    }
    Ok(())
}

/// Читает manifest.json пакета до установки (из папки или zip).
pub fn peek_manifest(source: &Path) -> Result<AddonManifest, String> {
    if source.is_dir() {
        read_manifest(&source.join("manifest.json"))
    } else if source.is_file() {
        let file = fs::File::open(source).map_err(|e| format!("{}: {e}", source.display()))?;
        let mut archive =
            zip::ZipArchive::new(file).map_err(|e| format!("Не удалось открыть архив: {e}"))?;
        read_zip_manifest(&mut archive)
    } else {
        Err(format!("Файл или папка не найдены: {}", source.display()))
    }
}

/// Устанавливает аддон из zip-файла или папки.
pub fn install_addon_package(source: &Path, addons: &Path) -> Result<AddonManifest, String> {
    if source.is_dir() {
        install_from_dir(source, addons)
    } else if source.is_file() {
        install_from_zip(source, addons)
    } else {
        Err(format!("Файл или папка не найдены: {}", source.display()))
    }
}

/// Список установленных аддонов (папки с корректным manifest.json).
pub fn scan_addons(addons: &Path, disabled: &[String]) -> Vec<AddonInfo> {
    let Ok(entries) = fs::read_dir(addons) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let Ok(manifest) = read_manifest(&path.join("manifest.json")) else {
            continue;
        };
        // Файл бэкенда может пропасть (например, антивирус удалил exe).
        // Аддон всё равно показываем в списке, чтобы его можно было
        // переустановить или обновить из интерфейса.
        let enabled = !disabled.iter().any(|id| id == &manifest.id);
        result.push(AddonInfo {
            id: manifest.id.clone(),
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            description: manifest.description.clone(),
            icon: manifest.icon.clone(),
            ui: manifest.ui.clone(),
            script: manifest.script.clone(),
            style: manifest.style.clone(),
            backend: manifest.backend.clone(),
            enabled,
            running: false,
            paid: manifest.paid,
        });
    }
    result.sort_by_key(|a| a.name.to_lowercase());
    result
}

type PendingMap = Arc<Mutex<HashMap<u64, tokio::sync::oneshot::Sender<Result<Value, String>>>>>;

struct RunningAddon {
    stdin: Arc<Mutex<ChildStdin>>,
    pending: PendingMap,
    child: Arc<Mutex<Child>>,
}

/// Процессы аддонов и операции установки/запуска.
pub struct AddonManager {
    data_dir: PathBuf,
    addons_dir: PathBuf,
    processes: Mutex<HashMap<String, RunningAddon>>,
    next_request: AtomicU64,
}

impl AddonManager {
    pub fn new(data_dir: PathBuf) -> Self {
        let addons_dir = addons_dir(&data_dir);
        cleanup_stale_staging(&addons_dir, STAGING_MAX_AGE);
        Self {
            data_dir,
            addons_dir,
            processes: Mutex::new(HashMap::new()),
            next_request: AtomicU64::new(1),
        }
    }

    pub fn addons_dir(&self) -> &Path {
        &self.addons_dir
    }

    fn lock_processes(&self) -> std::sync::MutexGuard<'_, HashMap<String, RunningAddon>> {
        self.processes.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn is_enabled(&self, id: &str) -> bool {
        let config = read_hub_config(&self.data_dir);
        !config.disabled_addons.iter().any(|item| item == id)
    }

    /// Установлен ли аддон и включён ли он в конфиге хаба.
    pub fn is_enabled_addon(&self, id: &str) -> bool {
        self.addons_dir.join(id).join("manifest.json").is_file() && self.is_enabled(id)
    }

    pub fn is_running(&self, id: &str) -> bool {
        let mut processes = self.lock_processes();
        let exited = match processes.get(id) {
            None => return false,
            Some(running) => running
                .child
                .lock()
                .map(|mut child| matches!(child.try_wait(), Ok(Some(_))))
                .unwrap_or(false),
        };
        if exited {
            // Процесс завершился сам (ошибка, убит извне): не считаем его
            // запущенным, чтобы следующий вызов запустил его заново.
            processes.remove(id);
            return false;
        }
        true
    }

    fn info_for(&self, manifest: &AddonManifest) -> AddonInfo {
        AddonInfo {
            id: manifest.id.clone(),
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            description: manifest.description.clone(),
            icon: manifest.icon.clone(),
            ui: manifest.ui.clone(),
            script: manifest.script.clone(),
            style: manifest.style.clone(),
            backend: manifest.backend.clone(),
            enabled: self.is_enabled(&manifest.id),
            running: self.is_running(&manifest.id),
            paid: manifest.paid,
        }
    }

    pub fn list(&self) -> Vec<AddonInfo> {
        let config = read_hub_config(&self.data_dir);
        let mut addons = scan_addons(&self.addons_dir, &config.disabled_addons);
        for addon in &mut addons {
            addon.running = self.is_running(&addon.id);
        }
        addons
    }

    pub fn info(&self, id: &str) -> Result<AddonInfo, String> {
        let manifest = read_manifest(&self.addons_dir.join(id).join("manifest.json"))?;
        Ok(self.info_for(&manifest))
    }

    /// Запускает включённые бесплатные аддоны (не требуют лицензии).
    pub fn start_all_free_enabled(&self, app: &AppHandle) {
        self.start_enabled_addons(app, Some(false));
    }

    /// Запускает включённые платные аддоны (вызывается после проверки лицензии).
    pub fn start_all_paid_enabled(&self, app: &AppHandle) {
        self.start_enabled_addons(app, Some(true));
    }

    fn start_enabled_addons(&self, app: &AppHandle, paid: Option<bool>) {
        let config = read_hub_config(&self.data_dir);
        for addon in scan_addons(&self.addons_dir, &config.disabled_addons) {
            if !addon.enabled || paid.is_some_and(|want| addon.paid != want) {
                continue;
            }
            if let Err(err) = self.start_addon(app, &addon.id) {
                hub_log(&format!("аддон {} не запущен: {err}", addon.id));
            }
        }
    }

    /// Останавливает запущенные платные аддоны без действующей лицензии.
    pub fn stop_disallowed_paid_addons(&self) {
        let config = read_hub_config(&self.data_dir);
        for addon in scan_addons(&self.addons_dir, &config.disabled_addons) {
            if addon.paid
                && self.is_running(&addon.id)
                && crate::licenses::ensure_addon_allowed(&self.data_dir, &addon.id, true).is_err()
            {
                self.stop_process(&addon.id);
                hub_log(&format!(
                    "аддон {} остановлен: нет активной лицензии",
                    addon.id
                ));
            }
        }
    }

    fn set_enabled_in_config(&self, id: &str, enabled: bool) -> Result<(), String> {
        let mut config = read_hub_config(&self.data_dir);
        config.disabled_addons.retain(|item| item != id);
        if !enabled {
            config.disabled_addons.push(id.to_string());
        }
        write_hub_config(&self.data_dir, &config)
    }

    /// Устанавливает пакет и запускает аддон, если он включён. Платный аддон
    /// без лицензии ставится выключенным: это не ошибка установки.
    pub fn install_and_start(&self, app: &AppHandle, source: &Path) -> Result<AddonInfo, String> {
        let manifest = self.install(source)?;
        if self.info(&manifest.id)?.enabled {
            self.start_addon(app, &manifest.id)?;
        }
        self.info(&manifest.id)
    }

    pub fn install(&self, source: &Path) -> Result<AddonManifest, String> {
        // Id известен из manifest.json пакета: останавливаем старую версию до
        // замены файлов, иначе Windows не даст перезаписать работающий exe.
        let peeked = peek_manifest(source)?;
        let id = peeked.id.clone();
        self.stop_process(&id);
        // Переустановка выключенного бесплатного аддона не должна включать его
        // обратно. Платный без лицензии выключен принудительно, и после
        // активации ключа переустановка снова его включает.
        let was_disabled =
            !peeked.paid && self.addons_dir.join(&id).is_dir() && !self.is_enabled(&id);
        let manifest = install_addon_package(source, &self.addons_dir)?;
        // Платный аддон без активной лицензии устанавливаем выключенным:
        // включить его можно будет после активации ключа.
        let allowed =
            crate::licenses::ensure_addon_allowed(&self.data_dir, &manifest.id, manifest.paid)
                .is_ok();
        self.set_enabled_in_config(&manifest.id, allowed && !was_disabled)?;
        Ok(manifest)
    }

    pub fn uninstall(&self, id: &str) -> Result<(), String> {
        if !is_valid_addon_id(id) {
            return Err("Недопустимый id аддона".into());
        }
        self.stop_process(id);
        let dir = self.addons_dir.join(id);
        if dir.exists() {
            // Конфиг аддона оставляем: после переустановки настройки вернутся.
            if dir.join("config.json").is_file() {
                if let Ok(entries) = fs::read_dir(&dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.file_name().and_then(|name| name.to_str()) == Some("config.json") {
                            continue;
                        }
                        if path.is_dir() {
                            let _ = fs::remove_dir_all(&path);
                        } else {
                            let _ = fs::remove_file(&path);
                        }
                    }
                }
            } else {
                fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
            }
        }
        let mut config = read_hub_config(&self.data_dir);
        config.disabled_addons.retain(|item| item != id);
        write_hub_config(&self.data_dir, &config)
    }

    pub fn set_enabled(&self, app: &AppHandle, id: &str, enabled: bool) -> Result<(), String> {
        if !is_valid_addon_id(id) {
            return Err("Недопустимый id аддона".into());
        }
        if !enabled {
            self.set_enabled_in_config(id, false)?;
            self.stop_process(id);
            return Ok(());
        }
        // Сначала проверяем, что аддон можно запустить (для платного — лицензию),
        // и только потом включаем в конфиге, чтобы при отказе состояние не расходилось.
        let manifest = read_manifest(&self.addons_dir.join(id).join("manifest.json"))?;
        crate::licenses::ensure_addon_allowed(&self.data_dir, &manifest.id, manifest.paid)?;
        self.set_enabled_in_config(id, true)?;
        if let Err(err) = self.start_addon(app, id) {
            let _ = self.set_enabled_in_config(id, false);
            return Err(err);
        }
        Ok(())
    }

    pub fn restart(&self, app: &AppHandle, id: &str) -> Result<(), String> {
        if !is_valid_addon_id(id) {
            return Err("Недопустимый id аддона".into());
        }
        self.stop_process(id);
        self.start_addon(app, id)
    }

    fn start_addon(&self, app: &AppHandle, id: &str) -> Result<(), String> {
        if !is_valid_addon_id(id) {
            return Err("Недопустимый id аддона".into());
        }
        if !self.is_enabled(id) {
            return Err("Аддон отключён".into());
        }
        if self.is_running(id) {
            return Ok(());
        }
        let dir = self.addons_dir.join(id);
        let manifest = read_manifest(&dir.join("manifest.json"))?;
        crate::licenses::ensure_addon_allowed(&self.data_dir, &manifest.id, manifest.paid)?;
        let exe = dir.join(&manifest.backend);
        if !exe.is_file() {
            return Err(format!("Не найден бэкенд аддона: {}", exe.display()));
        }

        let mut command = Command::new(&exe);
        command
            .arg("--data-dir")
            .arg(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("Не удалось запустить аддон «{id}»: {e}"))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("Не удалось получить каналы аддона «{id}»"));
        };

        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));

        let reader_pending = Arc::clone(&pending);
        let reader_app = app.clone();
        let reader_id = id.to_string();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if let Some(request_id) = value.get("id").and_then(Value::as_u64) {
                    let sender = reader_pending
                        .lock()
                        .ok()
                        .and_then(|mut map| map.remove(&request_id));
                    if let Some(sender) = sender {
                        let outcome = if value.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                            Ok(value.get("result").cloned().unwrap_or(Value::Null))
                        } else {
                            Err(value
                                .get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("Ошибка аддона")
                                .to_string())
                        };
                        let _ = sender.send(outcome);
                    }
                } else if let Some(event) = value.get("event").and_then(Value::as_str) {
                    let payload = value.get("payload").cloned().unwrap_or(Value::Null);
                    let _ = reader_app.emit(
                        "addon-event",
                        json!({ "addon": reader_id, "event": event, "payload": payload }),
                    );
                }
            }
            if let Ok(mut map) = reader_pending.lock() {
                for (_, sender) in map.drain() {
                    let _ = sender.send(Err(format!("Аддон «{reader_id}» остановлен")));
                }
            }
        });

        let stderr_id = id.to_string();
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                hub_log(&format!("[{stderr_id}] {line}"));
            }
        });

        self.lock_processes().insert(
            id.to_string(),
            RunningAddon {
                stdin: Arc::new(Mutex::new(stdin)),
                pending,
                child: Arc::new(Mutex::new(child)),
            },
        );
        Ok(())
    }

    fn stop_process(&self, id: &str) {
        let running = self.lock_processes().remove(id);
        if let Some(running) = running {
            // Закрываем stdin: сервер аддона завершает цикл и выходит сам.
            drop(running.stdin);
            if let Ok(mut child) = running.child.lock() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    /// Останавливает все процессы аддонов (выход из хаба).
    pub fn stop_all(&self) {
        let ids: Vec<String> = self.lock_processes().keys().cloned().collect();
        for id in ids {
            self.stop_process(&id);
        }
    }

    /// Вызывает команду аддона; при необходимости запускает процесс.
    pub async fn call(
        &self,
        app: &AppHandle,
        id: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        if !is_valid_addon_id(id) {
            return Err("Недопустимый id аддона".into());
        }
        if self.is_running(id) {
            // Процесс мог упасть между вызовами — запись в stdin ниже вернёт ошибку.
        } else {
            self.start_addon(app, id)?;
        }
        let (stdin, pending) = {
            let processes = self.lock_processes();
            let Some(running) = processes.get(id) else {
                return Err(format!("Аддон «{id}» не запущен"));
            };
            (Arc::clone(&running.stdin), Arc::clone(&running.pending))
        };
        let request_id = self.next_request.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        pending
            .lock()
            .map_err(|_| "Очередь запросов аддона недоступна".to_string())?
            .insert(request_id, sender);
        let line = serde_json::to_string(&json!({
            "id": request_id,
            "method": method,
            "params": params,
        }))
        .map_err(|e| e.to_string())?;
        let write_result = {
            let mut guard = stdin
                .lock()
                .map_err(|_| "Канал аддона недоступен".to_string())?;
            writeln!(guard, "{line}")
                .and_then(|_| guard.flush())
                .map_err(|e| e.to_string())
        };
        if let Err(err) = write_result {
            if let Ok(mut map) = pending.lock() {
                map.remove(&request_id);
            }
            self.stop_process(id);
            return Err(format!("Аддон «{id}» не отвечает: {err}"));
        }
        match tokio::time::timeout(CALL_TIMEOUT, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(format!("Аддон «{id}» закрыл соединение")),
            Err(_) => {
                if let Ok(mut map) = pending.lock() {
                    map.remove(&request_id);
                }
                Err(format!("Аддон «{id}» не ответил вовремя"))
            }
        }
    }
}

/// Установка аддона из консоли (без GUI): печатает JSON с описанием аддона.
pub fn cli_addon_install(source: &str) -> Result<AddonInfo, String> {
    let data_dir = default_data_dir();
    migrate_legacy_config(&data_dir)?;
    let manager = AddonManager::new(data_dir);
    let manifest = manager.install(Path::new(source))?;
    let info = manager.info(&manifest.id)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&info).map_err(|e| e.to_string())?
    );
    Ok(info)
}

/// Удаление аддона из консоли.
pub fn cli_addon_uninstall(id: &str) -> Result<(), String> {
    let data_dir = default_data_dir();
    migrate_legacy_config(&data_dir)?;
    let manager = AddonManager::new(data_dir);
    manager.uninstall(id)
}

/// Список аддонов из консоли.
pub fn cli_addon_list() -> Result<String, String> {
    let data_dir = default_data_dir();
    migrate_legacy_config(&data_dir)?;
    let manager = AddonManager::new(data_dir);
    serde_json::to_string_pretty(&manager.list()).map_err(|e| e.to_string())
}

/// Строка лога хаба: stderr аддонов и служебные сообщения.
pub fn hub_log(message: &str) {
    let path = std::env::temp_dir().join("zapret-tools-hub.log");
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > HUB_LOG_MAX_BYTES {
            let rotated = std::env::temp_dir().join("zapret-tools-hub.log.1");
            let _ = fs::remove_file(&rotated);
            let _ = fs::rename(&path, &rotated);
        }
    }
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{message}");
    }
    eprintln!("hub: {message}");
}

fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("bmp") => "image/bmp",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("ico") => "image/x-icon",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

pub(crate) fn protocol_response(
    status: u16,
    mime: &str,
    body: Vec<u8>,
) -> tauri::http::Response<Vec<u8>> {
    let mut response = tauri::http::Response::new(body);
    *response.status_mut() =
        tauri::http::StatusCode::from_u16(status).unwrap_or(tauri::http::StatusCode::OK);
    if let Ok(value) = tauri::http::HeaderValue::from_str(mime) {
        response
            .headers_mut()
            .insert(tauri::http::header::CONTENT_TYPE, value);
    }
    response.headers_mut().insert(
        tauri::http::header::ACCESS_CONTROL_ALLOW_ORIGIN,
        tauri::http::HeaderValue::from_static("*"),
    );
    response
}

/// Отдаёт файл интерфейса аддона по пути `/addon/<id>/<файл>`.
///
/// Доступ ограничен папкой `addons/<id>`: выход за её пределы запрещён.
pub fn serve_addon_asset(addons: &Path, request_path: &str) -> (u16, &'static str, Vec<u8>) {
    let not_found = (404, "text/plain; charset=utf-8", b"Not found".to_vec());
    let trimmed = request_path.trim_start_matches('/');
    let Some((id, rest)) = trimmed.split_once('/') else {
        return not_found;
    };
    if !is_valid_addon_id(id) || !is_safe_relative(rest) {
        return not_found;
    }
    let base = addons.join(id);
    let candidate = base.join(rest);
    let (Ok(base_real), Ok(candidate_real)) = (base.canonicalize(), candidate.canonicalize())
    else {
        return not_found;
    };
    if !candidate_real.starts_with(&base_real) || !candidate_real.is_file() {
        return not_found;
    }
    let Ok(metadata) = fs::metadata(&candidate_real) else {
        return not_found;
    };
    if metadata.len() > 32 * 1024 * 1024 {
        return not_found;
    }
    match fs::read(&candidate_real) {
        Ok(bytes) => (200, mime_for(&candidate_real), bytes),
        Err(_) => not_found,
    }
}

#[tauri::command]
pub fn get_hub_config(app: AppHandle) -> Result<HubConfig, String> {
    Ok(read_hub_config(&default_data_dir_from_app(&app)))
}

fn default_data_dir_from_app(app: &AppHandle) -> PathBuf {
    app.path()
        .app_data_dir()
        .unwrap_or_else(|_| default_data_dir())
}

#[tauri::command]
pub fn set_auto_check_updates(app: AppHandle, enabled: bool) -> Result<(), String> {
    let data_dir = default_data_dir_from_app(&app);
    let mut config = read_hub_config(&data_dir);
    config.auto_check_updates = enabled;
    write_hub_config(&data_dir, &config)
}

#[tauri::command]
pub fn get_addons_dir(manager: tauri::State<'_, Arc<AddonManager>>) -> String {
    manager.addons_dir().display().to_string()
}

#[tauri::command]
pub fn list_addons(manager: tauri::State<'_, Arc<AddonManager>>) -> Vec<AddonInfo> {
    manager.list()
}

#[tauri::command]
pub async fn install_addon(
    app: AppHandle,
    manager: tauri::State<'_, Arc<AddonManager>>,
    path: String,
) -> Result<AddonInfo, String> {
    let install_manager = Arc::clone(&manager);
    let source = PathBuf::from(path);
    tokio::task::spawn_blocking(move || install_manager.install_and_start(&app, &source))
        .await
        .map_err(|e| e.to_string())?
}

/// Скачивает платный аддон с сервера лицензий и ставит его существующим
/// установщиком. Временный zip удаляется после установки.
#[tauri::command]
pub async fn download_paid_addon(
    app: AppHandle,
    manager: tauri::State<'_, Arc<AddonManager>>,
    addon: String,
) -> Result<AddonInfo, String> {
    let data_dir = default_data_dir_from_app(&app);
    let package = crate::licenses::download_package(&data_dir, &addon).await?;
    let install_manager = Arc::clone(&manager);
    let source = package.clone();
    let result =
        tokio::task::spawn_blocking(move || install_manager.install_and_start(&app, &source))
            .await
            .map_err(|e| e.to_string())
            .and_then(|installed| installed);
    let _ = fs::remove_file(&package);
    result
}

#[tauri::command]
pub async fn uninstall_addon(
    manager: tauri::State<'_, Arc<AddonManager>>,
    id: String,
) -> Result<(), String> {
    let manager = Arc::clone(&manager);
    tokio::task::spawn_blocking(move || manager.uninstall(&id))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn set_addon_enabled(
    app: AppHandle,
    manager: tauri::State<'_, Arc<AddonManager>>,
    id: String,
    enabled: bool,
) -> Result<AddonInfo, String> {
    let manager = Arc::clone(&manager);
    tokio::task::spawn_blocking(move || {
        manager.set_enabled(&app, &id, enabled)?;
        manager.info(&id)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn restart_addon(
    app: AppHandle,
    manager: tauri::State<'_, Arc<AddonManager>>,
    id: String,
) -> Result<AddonInfo, String> {
    let manager = Arc::clone(&manager);
    tokio::task::spawn_blocking(move || {
        manager.restart(&app, &id)?;
        manager.info(&id)
    })
    .await
    .map_err(|e| e.to_string())?
}

fn addon_repo(id: &str) -> Option<(&'static str, &'static str)> {
    // Только бесплатные базовые аддоны: платный Avalon ставится с сервера
    // лицензий, а не с публичного GitHub.
    match id {
        "zapret" => Some(("CurnMen", "Zapret-tools-Zapret")),
        "switcher" => Some(("CurnMen", "Zapret-tools-Switcher")),
        _ => None,
    }
}

/// Находит ссылку на zip-пакет аддона в HTML страницы ассетов релиза
/// GitHub (`/releases/expanded_assets/<tag>`). API GitHub не используется,
/// потому что без токена он быстро упирается в лимит 60 запросов в час (403).
fn find_release_zip_href(
    html: &str,
    owner: &str,
    repo: &str,
    tag: &str,
    id: &str,
) -> Option<String> {
    let marker = format!("/{owner}/{repo}/releases/download/{tag}/");
    let mut zips: Vec<&str> = Vec::new();
    for chunk in html.split("href=\"") {
        let Some(end) = chunk.find('"') else {
            continue;
        };
        let href = &chunk[..end];
        if !href.starts_with(&marker) {
            continue;
        }
        let name = &href[marker.len()..];
        if name.to_ascii_lowercase().ends_with(".zip") {
            zips.push(href);
        }
    }
    zips.iter()
        .find(|href| {
            href.rsplit('/')
                .next()
                .map(|name| name.contains(id))
                .unwrap_or(false)
        })
        .or_else(|| zips.first())
        .map(|href| (*href).to_string())
}

async fn download_latest_addon_zip(id: &str) -> Result<PathBuf, String> {
    let (owner, repo) = addon_repo(id).ok_or_else(|| "Неизвестный аддон".to_string())?;
    let client = reqwest::Client::builder()
        .user_agent("zapret-tools-hub")
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(|e| e.to_string())?;
    let latest_url = format!("https://github.com/{owner}/{repo}/releases/latest");
    let response = client
        .get(&latest_url)
        .send()
        .await
        .map_err(|e| format!("Сервер GitHub недоступен: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Не удалось получить релиз {repo}: HTTP {}",
            response.status()
        ));
    }
    let final_url = response.url().to_string();
    let tag = final_url
        .split("/releases/tag/")
        .nth(1)
        .map(|part| part.split(['?', '#']).next().unwrap_or(part))
        .filter(|tag| !tag.is_empty())
        .ok_or_else(|| format!("В репозитории {repo} нет релизов"))?;
    let assets_url = format!("https://github.com/{owner}/{repo}/releases/expanded_assets/{tag}");
    let assets_response = client
        .get(&assets_url)
        .send()
        .await
        .map_err(|e| format!("Сервер GitHub недоступен: {e}"))?;
    if !assets_response.status().is_success() {
        return Err(format!(
            "Не удалось получить файлы релиза {repo}: HTTP {}",
            assets_response.status()
        ));
    }
    let html = assets_response
        .text()
        .await
        .map_err(|e| format!("Не удалось прочитать список файлов релиза: {e}"))?;
    let href = find_release_zip_href(&html, owner, repo, tag, id)
        .ok_or_else(|| format!("В релизе {repo} нет zip-пакета аддона"))?;
    let download_url = format!("https://github.com{href}");
    let mut package = client
        .get(&download_url)
        .send()
        .await
        .map_err(|e| format!("Не удалось скачать пакет: {e}"))?;
    if !package.status().is_success() {
        return Err(format!(
            "Не удалось скачать пакет {repo}: HTTP {}",
            package.status()
        ));
    }
    let mut bytes: Vec<u8> = Vec::new();
    let mut total: u64 = 0;
    while let Some(chunk) = package
        .chunk()
        .await
        .map_err(|e| format!("Не удалось прочитать пакет: {e}"))?
    {
        total += chunk.len() as u64;
        if total > MAX_DOWNLOAD_BYTES {
            return Err("Пакет аддона больше 200 МБ".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let temp = std::env::temp_dir().join(format!("{id}-update-{stamp}.zip"));
    fs::write(&temp, &bytes).map_err(|e| e.to_string())?;
    Ok(temp)
}

/// Устанавливает базовый бесплатный аддон (zapret, switcher): скачивает
/// актуальный пакет с GitHub Releases и ставит его существующим установщиком.
#[tauri::command]
pub async fn install_free_addon(
    app: AppHandle,
    manager: tauri::State<'_, Arc<AddonManager>>,
    id: String,
) -> Result<AddonInfo, String> {
    if !is_valid_addon_id(&id) {
        return Err("Недопустимый id аддона".into());
    }
    if addon_repo(&id).is_none() {
        return Err("Этот аддон не является базовым бесплатным".into());
    }
    let data_dir = default_data_dir_from_app(&app);
    let manifest_path = addons_dir(&data_dir).join(&id).join("manifest.json");
    if manifest_path.is_file() {
        return manager.info(&id);
    }
    let package = download_latest_addon_zip(&id).await?;
    let install_manager = Arc::clone(&manager);
    let source = package.clone();
    let app_for_install = app.clone();
    let result = tokio::task::spawn_blocking(move || {
        install_manager.install_and_start(&app_for_install, &source)
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|installed| installed);
    let _ = fs::remove_file(&package);
    result?;
    manager.info(&id)
}

/// Обновляет аддон: скачивает актуальный пакет (из GitHub Releases для
/// бесплатных или с сервера лицензий для платных) и ставит его существующим
/// установщиком.
#[tauri::command]
pub async fn update_addon(
    app: AppHandle,
    manager: tauri::State<'_, Arc<AddonManager>>,
    id: String,
) -> Result<AddonInfo, String> {
    if !is_valid_addon_id(&id) {
        return Err("Недопустимый id аддона".into());
    }
    let data_dir = default_data_dir_from_app(&app);
    let manifest_path = addons_dir(&data_dir).join(&id).join("manifest.json");
    let paid = read_manifest(&manifest_path)
        .map(|m| m.paid)
        .unwrap_or(false);
    let package = if paid {
        crate::licenses::download_package(&data_dir, &id).await?
    } else {
        download_latest_addon_zip(&id).await?
    };
    let install_manager = Arc::clone(&manager);
    let source = package.clone();
    let app_for_install = app.clone();
    let result = tokio::task::spawn_blocking(move || {
        install_manager.install_and_start(&app_for_install, &source)
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|installed| installed);
    let _ = fs::remove_file(&package);
    result?;
    manager.info(&id)
}

#[tauri::command]
pub async fn addon_call(
    app: AppHandle,
    manager: tauri::State<'_, Arc<AddonManager>>,
    addon: String,
    command: String,
    params: Option<Value>,
) -> Result<Value, String> {
    let manager = Arc::clone(&manager);
    let params = params.unwrap_or_else(|| Value::Object(Map::new()));
    manager.call(&app, &addon, &command, params).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zapret-hub-addons-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn valid_manifest(id: &str) -> AddonManifest {
        AddonManifest {
            id: id.into(),
            name: "Тест".into(),
            description: String::new(),
            version: "1.0.0".into(),
            icon: None,
            ui: "ui/index.html".into(),
            script: "ui/panel.js".into(),
            style: None,
            backend: "backend/test.exe".into(),
            min_hub_version: None,
            paid: false,
        }
    }

    #[test]
    fn addon_id_and_paths_are_validated() {
        assert!(is_valid_addon_id("zapret"));
        assert!(is_valid_addon_id("my-addon_2"));
        for bad in ["", "Zapret", "../x", "a b", "a/b", "аддон"] {
            assert!(!is_valid_addon_id(bad), "должно быть отклонено: {bad:?}");
        }
        assert!(is_safe_relative("ui/index.html"));
        for bad in ["", "/abs", "../x", "a/../../b", "C:/x", "a\\b"] {
            assert!(!is_safe_relative(bad), "должно быть отклонено: {bad:?}");
        }
    }

    #[test]
    fn manifest_validation_rejects_bad_packages() {
        let mut manifest = valid_manifest("zapret");
        assert!(validate_manifest(&manifest).is_ok());
        manifest.id = "../evil".into();
        assert!(validate_manifest(&manifest).is_err());
        let mut manifest = valid_manifest("zapret");
        manifest.backend = "../outside.exe".into();
        assert!(validate_manifest(&manifest).is_err());
        let mut manifest = valid_manifest("zapret");
        manifest.version = " ".into();
        assert!(validate_manifest(&manifest).is_err());
    }

    #[test]
    fn addon_from_folder_installs_and_preserves_config() {
        let root = temp_dir("folder");
        let addons = root.join("addons");
        let src = root.join("pkg");
        fs::create_dir_all(src.join("ui")).expect("ui");
        fs::create_dir_all(src.join("backend")).expect("backend");
        fs::write(src.join("ui/index.html"), "<div>ok</div>").expect("html");
        fs::write(src.join("ui/panel.js"), "console.log(1)").expect("js");
        fs::write(src.join("backend/test.exe"), b"MZ").expect("exe");
        fs::write(
            src.join("manifest.json"),
            serde_json::to_string(&valid_manifest("zapret")).expect("manifest"),
        )
        .expect("manifest file");

        let manifest = install_addon_package(&src, &addons).expect("install");
        assert_eq!(manifest.id, "zapret");
        assert!(addons.join("zapret/ui/index.html").is_file());
        fs::write(
            addons.join("zapret/config.json"),
            r#"{"root_path":"E:\\zapret"}"#,
        )
        .expect("config");

        // Повторная установка сохраняет настройки аддона.
        install_addon_package(&src, &addons).expect("reinstall");
        let saved = fs::read_to_string(addons.join("zapret/config.json")).expect("config kept");
        assert!(saved.contains("E:\\\\zapret"));

        let list = scan_addons(&addons, &[]);
        assert_eq!(list.len(), 1);
        assert!(list[0].enabled);
        let disabled = scan_addons(&addons, &["zapret".to_string()]);
        assert!(!disabled[0].enabled);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reinstall_keeps_disabled_addon_disabled() {
        let root = temp_dir("disabled");
        let src = root.join("pkg");
        fs::create_dir_all(src.join("ui")).expect("ui");
        fs::create_dir_all(src.join("backend")).expect("backend");
        fs::write(src.join("ui/index.html"), "<div>ok</div>").expect("html");
        fs::write(src.join("ui/panel.js"), "1").expect("js");
        fs::write(src.join("backend/test.exe"), b"MZ").expect("exe");
        fs::write(
            src.join("manifest.json"),
            serde_json::to_string(&valid_manifest("zapret")).expect("manifest"),
        )
        .expect("manifest file");

        let manager = AddonManager::new(root.clone());
        manager.install(&src).expect("install");
        assert!(manager.info("zapret").expect("info").enabled);
        manager
            .set_enabled_in_config("zapret", false)
            .expect("disable");
        manager.install(&src).expect("reinstall");
        assert!(!manager.info("zapret").expect("info").enabled);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn addon_with_missing_backend_stays_in_list() {
        let root = temp_dir("missing-backend");
        let addons = root.join("addons");
        let dir = addons.join("zapret");
        fs::create_dir_all(dir.join("ui")).expect("ui");
        fs::write(dir.join("ui/index.html"), "<div>ok</div>").expect("html");
        fs::write(dir.join("ui/panel.js"), "1").expect("js");
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string(&valid_manifest("zapret")).expect("manifest"),
        )
        .expect("manifest file");

        let list = scan_addons(&addons, &[]);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "zapret");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_staging_dirs_are_removed() {
        let root = temp_dir("staging");
        let addons = root.join("addons");
        fs::create_dir_all(addons.join(".staging-1-0/sub")).expect("staging");
        fs::write(addons.join(".staging-1-0/file.bin"), b"x").expect("file");
        fs::create_dir_all(addons.join(".backup-zapret-1")).expect("backup");
        fs::create_dir_all(addons.join("zapret")).expect("addon");
        // Резервная копия без живой папки аддона возвращается на место.
        fs::create_dir_all(addons.join(".backup-switcher-2")).expect("backup lost");
        fs::write(addons.join(".backup-switcher-2/manifest.json"), "{}").expect("file");
        cleanup_stale_staging(&addons, Duration::ZERO);
        assert!(!addons.join(".staging-1-0").exists());
        assert!(!addons.join(".backup-zapret-1").exists());
        assert!(addons.join("zapret").exists());
        assert!(addons.join("switcher/manifest.json").is_file());
        assert!(!addons.join(".backup-switcher-2").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn free_addon_repo_excludes_paid_avalon() {
        assert!(addon_repo("zapret").is_some());
        assert!(addon_repo("switcher").is_some());
        assert!(addon_repo("avalon").is_none());
    }

    #[test]
    fn paid_addon_installs_disabled_without_license() {
        let root = temp_dir("paid");
        let src = root.join("pkg");
        fs::create_dir_all(src.join("ui")).expect("ui");
        fs::create_dir_all(src.join("backend")).expect("backend");
        fs::write(src.join("ui/index.html"), "<div>ok</div>").expect("html");
        fs::write(src.join("ui/panel.js"), "console.log(1)").expect("js");
        fs::write(src.join("backend/test.exe"), b"MZ").expect("exe");
        let mut manifest = valid_manifest("avalon");
        manifest.paid = true;
        fs::write(
            src.join("manifest.json"),
            serde_json::to_string(&manifest).expect("manifest"),
        )
        .expect("manifest file");

        let manager = AddonManager::new(root.clone());
        manager.install(&src).expect("install");
        assert!(!manager.info("avalon").expect("info").enabled);

        let license = crate::licenses::LicenseConfig {
            token: "tok".into(),
            addon: "avalon".into(),
            valid_until: u64::MAX,
            ..Default::default()
        };
        crate::licenses::write_license_config(&root, &license).expect("license");
        manager.install(&src).expect("reinstall");
        assert!(manager.info("avalon").expect("info").enabled);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn zip_install_rejects_path_traversal() {
        let root = temp_dir("zip");
        let addons = root.join("addons");
        let zip_path = root.join("evil.zip");
        {
            let file = fs::File::create(&zip_path).expect("zip file");
            let mut writer = zip::ZipWriter::new(file);
            let options: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
            writer
                .start_file("manifest.json", options)
                .expect("start manifest");
            writer
                .write_all(
                    serde_json::to_string(&valid_manifest("evil"))
                        .expect("json")
                        .as_bytes(),
                )
                .expect("write manifest");
            writer
                .start_file("../escape.txt", options)
                .expect("start evil");
            writer.write_all(b"bad").expect("write evil");
            writer.finish().expect("finish");
        }
        let err = install_addon_package(&zip_path, &addons).expect_err("must reject");
        assert!(err.contains("недопустимый путь") || err.contains("manifest"));
        assert!(!root.join("escape.txt").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_config_moves_to_addon_folders() {
        let root = temp_dir("legacy");
        fs::write(
            root.join("config.json"),
            r#"{
                "root_path": "E:\\zapret",
                "active_version": "zapret-discord-youtube-1.9.2",
                "switcher_enabled": true,
                "switcher_exclusions": ["cs2.exe"],
                "auto_check_updates": false
            }"#,
        )
        .expect("config");
        migrate_legacy_config(&root).expect("migrate");
        let zapret: Value = serde_json::from_str(
            &fs::read_to_string(root.join("addons/zapret/config.json")).expect("zapret cfg"),
        )
        .expect("json");
        assert_eq!(zapret["root_path"], "E:\\zapret");
        let switcher: Value = serde_json::from_str(
            &fs::read_to_string(root.join("addons/switcher/config.json")).expect("switcher cfg"),
        )
        .expect("json");
        assert_eq!(switcher["switcher_enabled"], true);
        assert!(switcher.get("root_path").is_none());
        let hub = read_hub_config(&root);
        assert!(!hub.auto_check_updates);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn release_zip_href_prefers_matching_addon_asset() {
        let html = r#"<a href="/CurnMen/Zapret-tools-Zapret/archive/refs/tags/v1.0.1.zip">src</a>
<a href="/CurnMen/Zapret-tools-Zapret/releases/download/v1.0.1/zapret-addon-1.0.1.zip">pkg</a>"#;
        assert_eq!(
            find_release_zip_href(html, "CurnMen", "Zapret-tools-Zapret", "v1.0.1", "zapret")
                .as_deref(),
            Some("/CurnMen/Zapret-tools-Zapret/releases/download/v1.0.1/zapret-addon-1.0.1.zip")
        );
        assert!(
            find_release_zip_href(html, "CurnMen", "Zapret-tools-Zapret", "v1.0.1", "other")
                .is_some()
        );
    }

    #[test]
    fn addon_assets_stay_inside_addon_folder() {
        let root = temp_dir("assets");
        let addons = root.join("addons");
        let dir = addons.join("zapret").join("ui");
        fs::create_dir_all(&dir).expect("ui dir");
        fs::write(dir.join("panel.js"), "ok").expect("file");
        fs::write(root.join("secret.txt"), "secret").expect("secret");

        let (status, mime, body) = serve_addon_asset(&addons, "/zapret/ui/panel.js");
        assert_eq!(status, 200);
        assert!(mime.starts_with("text/javascript"));
        assert_eq!(body, b"ok");
        fs::write(dir.join("map.webp"), "img").expect("webp");
        let (status, mime, _) = serve_addon_asset(&addons, "/zapret/ui/map.webp");
        assert_eq!(status, 200);
        assert_eq!(mime, "image/webp");
        for path in [
            "/zapret/../secret.txt",
            "/../secret.txt",
            "/zapret/ui/../../secret.txt",
            "/zapret/C:/Windows/win.ini",
        ] {
            let (status, _, _) = serve_addon_asset(&addons, path);
            assert_eq!(status, 404, "должен быть запрещён путь {path}");
        }
        let _ = fs::remove_dir_all(&root);
    }
}

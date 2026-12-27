//! Лицензии платных аддонов.
//!
//! Хаб активирует ключ на сервере лицензий (Cloudflare Worker, папка
//! `cloudflare/license-worker`), хранит токен в
//! `%APPDATA%\com.zapret.tools\licenses.json` и не запускает аддоны с
//! `"paid": true` в manifest.json без активной лицензии.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager};

/// Адрес сервера лицензий (Cloudflare Worker, папка `cloudflare/license-worker`).
pub const DEFAULT_LICENSE_API: &str = "https://zapret-license.degor300807.workers.dev";
/// Льготный период работы без связи с сервером после удачной проверки.
pub const OFFLINE_GRACE_SECONDS: u64 = 3 * 24 * 60 * 60;
const REQUEST_TIMEOUT_SECS: u64 = 15;
const DOWNLOAD_TIMEOUT_SECS: u64 = 300;
const MAX_PACKAGE_BYTES: usize = 200 * 1024 * 1024;
const LICENSE_FILE: &str = "licenses.json";

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct LicenseConfig {
    #[serde(default)]
    pub api_url: Option<String>,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub addon: String,
    #[serde(default)]
    pub expires_at: u64,
    #[serde(default)]
    pub checked_at: u64,
    #[serde(default)]
    pub valid_until: u64,
    #[serde(default)]
    pub last_error: String,
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct LicenseStatus {
    pub configured: bool,
    pub api_url: String,
    pub key: String,
    pub addon: String,
    pub active: bool,
    pub expires_at: u64,
    pub checked_at: u64,
    pub valid_until: u64,
    pub last_error: String,
}

fn license_path(data_dir: &Path) -> PathBuf {
    data_dir.join(LICENSE_FILE)
}

pub fn read_license_config(data_dir: &Path) -> LicenseConfig {
    let path = license_path(data_dir);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return LicenseConfig::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn write_license_config(data_dir: &Path, config: &LicenseConfig) -> Result<(), String> {
    std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let text = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    std::fs::write(license_path(data_dir), text).map_err(|e| e.to_string())
}

pub fn api_url(config: &LicenseConfig) -> String {
    if let Some(url) = &config.api_url {
        if !url.trim().is_empty() {
            return url.trim().to_string();
        }
    }
    if let Ok(url) = std::env::var("ZAPRET_LICENSES_API") {
        if !url.trim().is_empty() {
            return url.trim().to_string();
        }
    }
    DEFAULT_LICENSE_API.to_string()
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn is_active(config: &LicenseConfig, now: u64) -> bool {
    !config.token.trim().is_empty() && config.valid_until > now
}

pub fn allows(config: &LicenseConfig, addon: &str, paid: bool, now: u64) -> Result<(), String> {
    if !paid {
        return Ok(());
    }
    if config.token.trim().is_empty() {
        return Err(format!(
            "Аддон «{addon}» платный: введите ключ лицензии на вкладке «Аддоны»"
        ));
    }
    if !config.addon.trim().is_empty() && config.addon.trim() != addon {
        return Err(format!("Ключ лицензии не подходит к аддону «{addon}»"));
    }
    if config.valid_until <= now {
        if config.last_error.trim().is_empty() {
            return Err(format!("Лицензия аддона «{addon}» не активна"));
        }
        return Err(config.last_error.clone());
    }
    Ok(())
}

/// Ключ для показа в интерфейсе и консоли: видны только последние 4 символа.
pub fn mask_key(key: &str) -> String {
    let key = key.trim();
    if key.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = key.chars().collect();
    if chars.len() >= 4 {
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("••••-••••-••••-{tail}")
    } else {
        "••••-••••-••••-••••".to_string()
    }
}

pub fn status_from(config: &LicenseConfig, now: u64) -> LicenseStatus {
    LicenseStatus {
        configured: !config.token.trim().is_empty(),
        api_url: api_url(config),
        key: mask_key(&config.key),
        addon: config.addon.clone(),
        active: is_active(config, now),
        expires_at: config.expires_at,
        checked_at: config.checked_at,
        valid_until: config.valid_until,
        last_error: config.last_error.clone(),
    }
}

pub fn ensure_addon_allowed(data_dir: &Path, addon: &str, paid: bool) -> Result<(), String> {
    let config = read_license_config(data_dir);
    allows(&config, addon, paid, now_unix())
}

#[derive(Serialize, Clone, Debug)]
struct DeviceIdentity {
    components: Vec<String>,
    name: String,
}

fn sha256_hex(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn component_hash(kind: &str, value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let lower = value.to_ascii_lowercase();
    // Пустые идентификаторы (нулевой UUID и т. п.) не дают пользы.
    if lower.chars().all(|c| c == '0' || c == 'f' || c == '-') {
        return None;
    }
    Some(sha256_hex(&format!("zapret-license-device:{kind}:{value}")))
}

#[cfg(windows)]
fn run_fingerprint_script() -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let script = r#"$ErrorActionPreference = 'SilentlyContinue'; $guid = (Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Cryptography' -Name MachineGuid).MachineGuid; $vol = (Get-CimInstance Win32_LogicalDisk -Filter "DeviceID='$env:SystemDrive'").VolumeSerialNumber; $uuid = (Get-CimInstance Win32_ComputerSystemProduct).UUID; [pscustomobject]@{ guid = [string]$guid; vol = [string]$vol; uuid = [string]$uuid } | ConvertTo-Json -Compress"#;
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Не удалось запустить PowerShell: {e}"))?;
    if !output.status.success() {
        return Err("Не удалось прочитать идентификаторы компьютера".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(not(windows))]
fn run_fingerprint_script() -> Result<String, String> {
    Err("Лицензии поддерживаются только в Windows".into())
}

fn device_identity() -> Result<DeviceIdentity, String> {
    let raw = run_fingerprint_script()?;
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|_| "Не удалось разобрать ответ PowerShell".to_string())?;
    let mut components = Vec::new();
    if let Some(hash) = parsed
        .get("guid")
        .and_then(Value::as_str)
        .and_then(|v| component_hash("guid", v))
    {
        components.push(hash);
    }
    if let Some(hash) = parsed
        .get("vol")
        .and_then(Value::as_str)
        .and_then(|v| component_hash("vol", v))
    {
        components.push(hash);
    }
    if let Some(hash) = parsed
        .get("uuid")
        .and_then(Value::as_str)
        .and_then(|v| component_hash("uuid", v))
    {
        components.push(hash);
    }
    if components.len() < 2 {
        return Err("Не удалось определить идентификатор компьютера".into());
    }
    let name = std::env::var("COMPUTERNAME").unwrap_or_default();
    Ok(DeviceIdentity { components, name })
}

/// Отпечаток компьютера не меняется за время работы программы, а его сборка
/// запускает PowerShell и CIM-запросы. Кэшируем удачный результат на процесс.
fn device_identity_cached() -> Result<DeviceIdentity, String> {
    static CACHE: std::sync::OnceLock<DeviceIdentity> = std::sync::OnceLock::new();
    if let Some(identity) = CACHE.get() {
        return Ok(identity.clone());
    }
    let identity = device_identity()?;
    let _ = CACHE.set(identity.clone());
    Ok(identity)
}

async fn device_identity_async() -> Result<DeviceIdentity, String> {
    tokio::task::spawn_blocking(device_identity_cached)
        .await
        .map_err(|e| format!("Не удалось собрать отпечаток устройства: {e}"))?
}

fn http_client() -> Result<reqwest::Client, String> {
    http_client_with_timeout(REQUEST_TIMEOUT_SECS)
}

fn http_client_with_timeout(secs: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(secs))
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|e| format!("Не удалось создать HTTP-клиент: {e}"))
}

/// Текст ошибки reqwest вместе с причинами: без них в лог попадает только
/// общее «error sending request for url», и причину (DNS, TLS, соединение)
/// не видно.
fn describe_request_error(err: &reqwest::Error) -> String {
    let mut text = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        text.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    text
}

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    bearer: Option<&str>,
    body: &Value,
) -> Result<(u16, Value), String> {
    let mut request = client.post(url).json(body);
    if let Some(token) = bearer {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .await
        .map_err(|e| format!("Сервер лицензий недоступен: {}", describe_request_error(&e)))?;
    let code = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    let value = serde_json::from_str(&text).unwrap_or(Value::Null);
    Ok((code, value))
}

fn server_error_text(code: &str, status: u16, message: Option<&str>) -> String {
    match code {
        "unknown_key" => "Ключ не найден. Проверьте написание.".to_string(),
        "key_revoked" => "Ключ отозван.".to_string(),
        "key_expired" => "Срок действия ключа истёк.".to_string(),
        "device_limit" => {
            "Ключ уже используется на другом компьютере (лимит устройств).".to_string()
        }
        "wrong_device" => "Ключ привязан к другому компьютеру.".to_string(),
        "device_not_found" => "Устройство лицензии не найдено. Введите ключ заново.".to_string(),
        "unknown_token" => "Сессия лицензии устарела. Введите ключ заново.".to_string(),
        "license_expired" => "Срок действия лицензии истёк.".to_string(),
        "not_allowed" => "Ключ не подходит к этому аддону.".to_string(),
        "bad_device" => "Не удалось прочитать идентификатор компьютера.".to_string(),
        "missing_token" => "Нет токена лицензии.".to_string(),
        "forbidden" => "Нет доступа к серверу лицензий.".to_string(),
        "not_found" => "Ресурс на сервере лицензий не найден.".to_string(),
        "method_not_allowed" => "Неверный метод запроса.".to_string(),
        _ => {
            if let Some(msg) = message {
                if !msg.trim().is_empty() {
                    return msg.to_string();
                }
            }
            format!("Ошибка сервера лицензий (код {status})")
        }
    }
}

fn offline_valid_until(now: u64, expires_at: u64) -> u64 {
    let grace = now.saturating_add(OFFLINE_GRACE_SECONDS);
    if expires_at == 0 {
        grace
    } else {
        grace.min(expires_at)
    }
}

async fn activate_config(data_dir: &Path, key: &str) -> Result<LicenseConfig, String> {
    let key = key.trim().to_uppercase();
    if key.is_empty() {
        return Err("Введите ключ лицензии".into());
    }
    let mut config = read_license_config(data_dir);
    let api = api_url(&config);
    let device = device_identity_async().await?;
    let client = http_client()?;
    let url = format!("{}/activate", api.trim_end_matches('/'));
    let (code, body) = match post_json(
        &client,
        &url,
        None,
        &json!({ "key": key, "device": device }),
    )
    .await
    {
        Ok(pair) => pair,
        Err(err) => {
            config.checked_at = now_unix();
            config.last_error = err.clone();
            let _ = write_license_config(data_dir, &config);
            return Err(err);
        }
    };
    if !(200..300).contains(&code) {
        let text = server_error_text(
            body.get("error").and_then(Value::as_str).unwrap_or(""),
            code,
            body.get("message").and_then(Value::as_str),
        );
        config.last_error = text.clone();
        let _ = write_license_config(data_dir, &config);
        return Err(text);
    }
    let now = now_unix();
    let token = body
        .get("token")
        .and_then(Value::as_str)
        .ok_or_else(|| "Сервер лицензий вернул неполный ответ".to_string())?
        .to_string();
    config.key = key;
    config.token = token;
    config.addon = body
        .get("addon")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    config.expires_at = body.get("expires_at").and_then(Value::as_u64).unwrap_or(0);
    config.checked_at = body
        .get("checked_at")
        .and_then(Value::as_u64)
        .unwrap_or(now);
    config.valid_until = offline_valid_until(now, config.expires_at);
    config.last_error.clear();
    write_license_config(data_dir, &config)?;
    Ok(config)
}

async fn check_config(data_dir: &Path) -> Result<(), String> {
    let mut config = read_license_config(data_dir);
    if config.token.trim().is_empty() {
        return Err("Лицензия не активирована".into());
    }
    let api = api_url(&config);
    let device = device_identity_async().await?;
    let client = http_client()?;
    let url = format!("{}/check", api.trim_end_matches('/'));
    let now = now_unix();
    let (code, body) = match post_json(
        &client,
        &url,
        Some(config.token.trim()),
        &json!({ "device": device }),
    )
    .await
    {
        Ok(pair) => pair,
        Err(err) => {
            // Связь с сервером пропала: льготный период (valid_until) не
            // трогаем, но причину сохраняем, чтобы её было видно в интерфейсе.
            config.checked_at = now;
            config.last_error = err.clone();
            let _ = write_license_config(data_dir, &config);
            return Err(err);
        }
    };
    if (200..300).contains(&code) {
        config.addon = body
            .get("addon")
            .and_then(Value::as_str)
            .unwrap_or(&config.addon)
            .to_string();
        config.expires_at = body
            .get("expires_at")
            .and_then(Value::as_u64)
            .unwrap_or(config.expires_at);
        config.checked_at = body
            .get("checked_at")
            .and_then(Value::as_u64)
            .unwrap_or(now);
        config.valid_until = offline_valid_until(now, config.expires_at);
        config.last_error.clear();
        write_license_config(data_dir, &config)?;
        return Ok(());
    }
    let error_code = body.get("error").and_then(Value::as_str).unwrap_or("");
    let text = server_error_text(
        error_code,
        code,
        body.get("message").and_then(Value::as_str),
    );
    // Сессия живёт неделю; если приложение давно не открывали, она истекла.
    // Ключ сохранён в конфиге — активируем заново без участия пользователя.
    if error_code == "unknown_token" && !config.key.trim().is_empty() {
        return activate_config(data_dir, &config.key).await.map(|_| ());
    }
    // Явный отказ сервера: лицензия не действует на этом компьютере.
    // Прочие ответы (429, 408, 404 и т. п.) не должны отнимать льготный
    // период: это может быть временная ошибка сети или шлюза.
    if is_license_denial(error_code) {
        config.valid_until = 0;
    }
    config.checked_at = now;
    config.last_error = text.clone();
    let _ = write_license_config(data_dir, &config);
    Err(text)
}

/// Коды ошибок сервера, при которых лицензия точно не действует (отзыв,
/// истечение срока, чужое устройство). По остальным ошибкам офлайн-льгота
/// `valid_until` сохраняется.
fn is_license_denial(error_code: &str) -> bool {
    matches!(
        error_code,
        "unknown_token"
            | "device_not_found"
            | "wrong_device"
            | "license_expired"
            | "license_not_found"
            | "key_revoked"
            | "key_expired"
            | "key_deactivated"
            | "not_allowed"
    )
}

fn is_valid_addon_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Скачивает zip-пакет платного аддона с сервера лицензий по токену и
/// отпечатку устройства. Возвращает путь к временному файлу пакета.
pub async fn download_package(data_dir: &Path, addon: &str) -> Result<PathBuf, String> {
    let addon = addon.trim();
    if !is_valid_addon_id(addon) {
        return Err("Недопустимый id аддона".into());
    }
    let config = read_license_config(data_dir);
    let now = now_unix();
    allows(&config, addon, true, now)?;
    let api = api_url(&config);
    let device = device_identity_async().await?;
    let client = http_client_with_timeout(DOWNLOAD_TIMEOUT_SECS)?;
    let url = format!("{}/download", api.trim_end_matches('/'));
    let mut response = client
        .post(&url)
        .bearer_auth(config.token.trim())
        .json(&json!({ "addon": addon, "device": device }))
        .send()
        .await
        .map_err(|e| format!("Сервер лицензий недоступен: {}", describe_request_error(&e)))?;
    let code = response.status().as_u16();
    if !(200..300).contains(&code) {
        let text = response.text().await.unwrap_or_default();
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let error_code = body.get("error").and_then(Value::as_str).unwrap_or("");
        let text = server_error_text(
            error_code,
            code,
            body.get("message").and_then(Value::as_str),
        );
        // Отказ по токену, устройству или сроку: лицензия больше не действует.
        if is_license_denial(error_code) {
            let mut broken = config;
            broken.valid_until = 0;
            broken.checked_at = now;
            broken.last_error = text.clone();
            let _ = write_license_config(data_dir, &broken);
        }
        return Err(text);
    }
    // Предел размера проверяем по ходу чтения, а не после загрузки всего
    // тела в память: иначе большой ответ сервера успел бы занять её целиком.
    if response.content_length().unwrap_or(0) > MAX_PACKAGE_BYTES as u64 {
        return Err("Пакет аддона больше 200 МБ".into());
    }
    let mut bytes: Vec<u8> = Vec::new();
    let mut total: u64 = 0;
    while let Some(chunk) = response.chunk().await.map_err(|e| {
        format!(
            "Не удалось скачать пакет аддона: {}",
            describe_request_error(&e)
        )
    })? {
        total += chunk.len() as u64;
        if total > MAX_PACKAGE_BYTES as u64 {
            return Err("Пакет аддона больше 200 МБ".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        return Err("Сервер лицензий вернул пустой пакет".into());
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!(
        "zapret-tools-{addon}-{}-{nanos}.zip",
        std::process::id()
    ));
    std::fs::write(&path, &bytes).map_err(|e| format!("Не удалось сохранить пакет аддона: {e}"))?;
    Ok(path)
}

pub async fn startup_check(data_dir: &Path) -> Result<(), String> {
    let config = read_license_config(data_dir);
    if config.token.trim().is_empty() {
        return Ok(());
    }
    check_config(data_dir).await
}

// ---------- Команды Tauri ----------

fn stop_disallowed_paid_addons(app: &AppHandle) {
    if let Some(manager) = app.try_state::<std::sync::Arc<crate::addons::AddonManager>>() {
        manager.stop_disallowed_paid_addons();
    }
}

#[tauri::command]
pub fn get_license_status(app: AppHandle) -> Result<LicenseStatus, String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| crate::addons::default_data_dir());
    Ok(status_from(&read_license_config(&data_dir), now_unix()))
}

#[tauri::command]
pub async fn activate_license(app: AppHandle, key: String) -> Result<LicenseStatus, String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| crate::addons::default_data_dir());
    activate_config(&data_dir, &key).await?;
    stop_disallowed_paid_addons(&app);
    let status = status_from(&read_license_config(&data_dir), now_unix());
    // Установленный платный аддон, выключенный из-за отсутствия лицензии,
    // включается сразу после активации ключа.
    if status.active && !status.addon.is_empty() {
        if let Some(manager) = app.try_state::<std::sync::Arc<crate::addons::AddonManager>>() {
            if !manager.is_enabled_addon(&status.addon) {
                let _ = manager.set_enabled(&app, &status.addon, true);
            }
        }
    }
    Ok(status)
}

#[tauri::command]
pub async fn check_license(app: AppHandle) -> Result<LicenseStatus, String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| crate::addons::default_data_dir());
    let result = check_config(&data_dir).await;
    stop_disallowed_paid_addons(&app);
    result?;
    Ok(status_from(&read_license_config(&data_dir), now_unix()))
}

#[tauri::command]
pub fn clear_license(app: AppHandle) -> Result<LicenseStatus, String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| crate::addons::default_data_dir());
    let api_url = read_license_config(&data_dir).api_url;
    let config = LicenseConfig {
        api_url,
        ..LicenseConfig::default()
    };
    write_license_config(&data_dir, &config)?;
    stop_disallowed_paid_addons(&app);
    Ok(status_from(&config, now_unix()))
}

// ---------- CLI ----------

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(future)
}

pub fn cli_license_status() -> Result<String, String> {
    let data_dir = crate::addons::default_data_dir();
    let _ = crate::addons::migrate_legacy_config(&data_dir);
    let status = status_from(&read_license_config(&data_dir), now_unix());
    serde_json::to_string_pretty(&status).map_err(|e| e.to_string())
}

pub fn cli_license_activate(key: &str) -> Result<String, String> {
    let data_dir = crate::addons::default_data_dir();
    let _ = crate::addons::migrate_legacy_config(&data_dir);
    block_on(activate_config(&data_dir, key))?;
    let status = status_from(&read_license_config(&data_dir), now_unix());
    serde_json::to_string_pretty(&status).map_err(|e| e.to_string())
}

pub fn cli_license_check() -> Result<String, String> {
    let data_dir = crate::addons::default_data_dir();
    let _ = crate::addons::migrate_legacy_config(&data_dir);
    let _ = block_on(check_config(&data_dir));
    let status = status_from(&read_license_config(&data_dir), now_unix());
    serde_json::to_string_pretty(&status).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zapret-license-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn free_addons_do_not_need_license() {
        let config = LicenseConfig::default();
        assert!(allows(&config, "zapret", false, 1000).is_ok());
    }

    #[test]
    fn paid_addon_needs_active_matching_license() {
        let now = 1000u64;
        let mut config = LicenseConfig::default();
        assert!(allows(&config, "avalon", true, now).is_err());

        config.token = "tok".into();
        config.addon = "avalon".into();
        config.valid_until = 2000;
        assert!(allows(&config, "avalon", true, now).is_ok());

        // Истёкший срок.
        config.valid_until = 500;
        assert!(allows(&config, "avalon", true, now).is_err());

        // Ключ от другого аддона.
        config.valid_until = 2000;
        config.addon = "zapret".into();
        assert!(allows(&config, "avalon", true, now).is_err());
    }

    #[test]
    fn license_config_roundtrips() {
        let dir = temp_dir("cfg");
        let config = LicenseConfig {
            key: "ABCD-EFGH-JKLM-NPQR".into(),
            token: "secret-token".into(),
            addon: "avalon".into(),
            valid_until: 42,
            ..LicenseConfig::default()
        };
        write_license_config(&dir, &config).expect("write");
        let loaded = read_license_config(&dir);
        assert_eq!(loaded.key, config.key);
        assert_eq!(loaded.token, config.token);
        assert_eq!(loaded.addon, config.addon);
        assert_eq!(loaded.valid_until, 42);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_is_inactive_after_valid_until() {
        let config = LicenseConfig {
            token: "tok".into(),
            valid_until: 100,
            ..LicenseConfig::default()
        };
        let status = status_from(&config, 200);
        assert!(!status.active);
        assert!(status.configured);
    }

    #[test]
    fn status_masks_license_key() {
        let config = LicenseConfig {
            key: "ABCD-EFGH-JKLM-NPQR".into(),
            token: "tok".into(),
            addon: "avalon".into(),
            expires_at: 0,
            valid_until: 100,
            ..LicenseConfig::default()
        };
        let status = status_from(&config, 50);
        assert_eq!(status.key, "••••-••••-••••-NPQR");
        assert!(!status.key.contains("EFGH"));
        assert!(status.active);
        assert!(status.configured);
    }

    #[tokio::test]
    async fn download_requires_active_license_and_valid_id() {
        let dir = temp_dir("download");
        let err = download_package(&dir, "../evil")
            .await
            .expect_err("bad id must fail");
        assert!(err.contains("id"));
        let err = download_package(&dir, "avalon")
            .await
            .expect_err("no license must fail");
        assert!(err.contains("платный"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_explicit_denials_drop_offline_grace() {
        for code in [
            "key_revoked",
            "key_expired",
            "license_expired",
            "wrong_device",
            "device_not_found",
            "license_not_found",
            "not_allowed",
        ] {
            assert!(is_license_denial(code), "отказ: {code}");
        }
        for code in ["server_error", "forbidden", "bad_request", "bad_device", ""] {
            assert!(!is_license_denial(code), "временная ошибка: {code}");
        }
    }

    #[test]
    fn server_errors_are_translated() {
        assert_eq!(
            server_error_text("unknown_key", 404, None),
            "Ключ не найден. Проверьте написание."
        );
        assert_eq!(
            server_error_text("device_not_found", 403, None),
            "Устройство лицензии не найдено. Введите ключ заново."
        );
        assert_eq!(server_error_text("nope", 500, Some("boom")), "boom");
        assert!(server_error_text("nope", 500, None).contains("500"));
    }
}

//! Файл hosts Windows: ручной блок Zapret Tools и авто-обновление из Flowseal.
//!
//! Вынесено из `lib.rs` без изменения поведения.

use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::win_cmd::{ps_quote, run_elevated_script};
use crate::{create_locked_temp_file, ps_read_locked_temp, unique_temp_path};

// ---------- hosts ----------

pub(crate) const HOSTS_BEGIN: &str = "# >>> Zapret Tools";
pub(crate) const HOSTS_END: &str = "# <<< Zapret Tools";

#[derive(Debug, Serialize)]
pub struct HostsState {
    pub path: String,
    pub entries: Vec<String>,
    pub content: String,
}

pub(crate) fn hosts_file_path() -> PathBuf {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    Path::new(&root)
        .join("System32")
        .join("drivers")
        .join("etc")
        .join("hosts")
}

/// Делит hosts на «всё остальное» и управляемый блок Zapret Tools.
pub(crate) fn split_hosts_entries(content: &str) -> (String, Vec<String>) {
    let mut base = Vec::new();
    let mut entries = Vec::new();
    let mut inside = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case(HOSTS_BEGIN) {
            inside = true;
            continue;
        }
        if trimmed.eq_ignore_ascii_case(HOSTS_END) {
            inside = false;
            continue;
        }
        if inside {
            if !trimmed.is_empty() {
                entries.push(trimmed.to_string());
            }
            continue;
        }
        // Подчищаем и старый формат: строки, помеченные комментарием.
        if trimmed.to_lowercase().contains("# zapret tools") {
            continue;
        }
        base.push(line.to_string());
    }

    (base.join("\n"), entries)
}

pub(crate) fn validate_hosts_entry(entry: &str) -> Result<(), String> {
    if entry.contains('\r') || entry.contains('\n') {
        return Err("Запись не должна содержать перевод строки".into());
    }
    let trimmed = entry.trim();
    if trimmed.starts_with('#') {
        return Ok(());
    }
    let mut parts = trimmed.split_whitespace();
    let ip = parts.next().ok_or("Пустая запись")?;
    let ip_ok = ip.contains('.') || ip.contains(':');
    let ip_chars_ok = ip
        .chars()
        .all(|c| c.is_ascii_hexdigit() || c == '.' || c == ':' || c == '%');
    if !ip_ok || !ip_chars_ok {
        return Err(format!("Некорректный IP-адрес: {ip}"));
    }
    if parts.next().is_none() {
        return Err(format!("После IP нужен хотя бы один домен: {trimmed}"));
    }
    Ok(())
}

#[tauri::command]
pub(crate) fn read_hosts() -> Result<HostsState, String> {
    let path = hosts_file_path();
    let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let content = String::from_utf8_lossy(&bytes).to_string();
    let (_, entries) = split_hosts_entries(&content);
    Ok(HostsState {
        path: path.display().to_string(),
        entries,
        content,
    })
}

#[tauri::command]
pub(crate) async fn update_hosts(entries: Vec<String>) -> Result<(), String> {
    const HOSTS_TIMEOUT: Duration = Duration::from_secs(30);

    let normalized: Vec<String> = entries
        .iter()
        .map(|entry| entry.trim().to_string())
        .filter(|entry| !entry.is_empty())
        .collect();
    for entry in &normalized {
        validate_hosts_entry(entry)?;
    }

    let path = hosts_file_path();
    let current = fs::read(&path)
        .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
        .unwrap_or_default();
    let (base, _) = split_hosts_entries(&current);

    let mut lines: Vec<String> = base
        .lines()
        .map(|line| line.trim_end().to_string())
        .collect();
    while lines
        .last()
        .map(|line| line.trim().is_empty())
        .unwrap_or(false)
    {
        lines.pop();
    }

    let mut text = lines.join("\r\n");
    if !normalized.is_empty() {
        text.push_str("\r\n\r\n");
        text.push_str(HOSTS_BEGIN);
        text.push_str("\r\n");
        for entry in &normalized {
            text.push_str(entry);
            text.push_str("\r\n");
        }
        text.push_str(HOSTS_END);
        text.push_str("\r\n");
    } else if !text.is_empty() {
        text.push_str("\r\n");
    }

    let temp = unique_temp_path("zapret-tools-hosts", "txt");
    // Дескриптор живёт до конца чтения привилегированным процессом.
    let guard = create_locked_temp_file(&temp, text.as_bytes())
        .map_err(|e| format!("{}: {e}", temp.display()))?;

    let script = format!(
        "{read}\
$enc = New-Object System.Text.UTF8Encoding -ArgumentList $false\r\n\
[IO.File]::WriteAllText({hosts}, $content, $enc)\r\n\
ipconfig /flushdns | Out-Null\r\n",
        read = ps_read_locked_temp(&temp),
        hosts = ps_quote(&path.to_string_lossy())
    );

    // UAC + запись выполняются в блокирующем потоке, но UI ждёт ответ
    // асинхронно. Таймаут не даёт кнопке «Применить» зависнуть навсегда.
    let temp_for_task = temp.clone();
    let task = tokio::task::spawn_blocking(move || {
        let result = run_elevated_script(&script);
        drop(guard);
        let _ = fs::remove_file(&temp_for_task);
        result
    });

    match tokio::time::timeout(HOSTS_TIMEOUT, task).await {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => {
            Err("PowerShell не ответил за 30 секунд. Проверьте запрос UAC и повторите.".to_string())
        }
    }
}

// ---------- Авто-обновление hosts из Zapret ----------

pub(crate) const AUTO_HOSTS_BEGIN: &str = "# >>> Zapret Tools Auto-Hosts >>>";
pub(crate) const AUTO_HOSTS_END: &str = "# <<< Zapret Tools Auto-Hosts <<<";
pub(crate) const AUTO_HOSTS_URL: &str =
    "https://raw.githubusercontent.com/Flowseal/zapret-discord-youtube/refs/heads/main/.service/hosts";

/// Приводит скачанный hosts к строкам без CR и без наших маркеров.
pub(crate) fn sanitize_auto_hosts(downloaded: &str) -> Vec<String> {
    let mut lines: Vec<String> = downloaded
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .lines()
        .map(|line| line.trim_end().to_string())
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.eq_ignore_ascii_case(AUTO_HOSTS_BEGIN)
                && !trimmed.eq_ignore_ascii_case(AUTO_HOSTS_END)
        })
        .collect();

    while lines
        .first()
        .map(|line| line.trim().is_empty())
        .unwrap_or(false)
    {
        lines.remove(0);
    }
    while lines
        .last()
        .map(|line| line.trim().is_empty())
        .unwrap_or(false)
    {
        lines.pop();
    }
    lines
}

/// Вставляет автоматический блок hosts, заменяя старый между маркерами.
/// Остальные строки файла остаются нетронутыми.
pub(crate) fn apply_auto_hosts_block(current: &str, downloaded: &str) -> String {
    let body = sanitize_auto_hosts(downloaded);

    let mut block = Vec::with_capacity(body.len() + 2);
    block.push(AUTO_HOSTS_BEGIN.to_string());
    block.extend(body);
    block.push(AUTO_HOSTS_END.to_string());

    let normalized = current.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<String> = normalized.lines().map(|line| line.to_string()).collect();

    let begin = lines
        .iter()
        .position(|line| line.trim().eq_ignore_ascii_case(AUTO_HOSTS_BEGIN));

    let mut result: Vec<String> = Vec::with_capacity(lines.len() + block.len());
    if let Some(start) = begin {
        result.extend(lines[..start].iter().cloned());
        let end = lines
            .iter()
            .enumerate()
            .skip(start + 1)
            .find(|(_, line)| line.trim().eq_ignore_ascii_case(AUTO_HOSTS_END))
            .map(|(index, _)| index);
        let rest = end.map(|index| index + 1).unwrap_or(lines.len());
        result.extend(block);
        result.extend(lines[rest..].iter().cloned());
    } else {
        result.extend(lines);
        while result
            .last()
            .map(|line| line.trim().is_empty())
            .unwrap_or(false)
        {
            result.pop();
        }
        if !result.is_empty() {
            result.push(String::new());
        }
        result.extend(block);
    }

    while result
        .last()
        .map(|line| line.trim().is_empty())
        .unwrap_or(false)
    {
        result.pop();
    }
    let mut text = result.join("\r\n");
    text.push_str("\r\n");
    text
}

#[tauri::command]
pub(crate) async fn auto_update_hosts() -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent("zapret-tools")
        .build()
        .map_err(|e| format!("Не удалось создать HTTP-клиент: {e}"))?;

    let response = client
        .get(AUTO_HOSTS_URL)
        .send()
        .await
        .map_err(|e| format!("Не удалось скачать hosts: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("Сервер вернул код {}", response.status()));
    }

    let downloaded = response
        .text()
        .await
        .map_err(|e| format!("Не удалось прочитать ответ сервера: {e}"))?;
    if downloaded.len() > 2 * 1024 * 1024 {
        return Err("Скачанный файл hosts слишком большой".into());
    }
    let body = sanitize_auto_hosts(&downloaded);
    if body.is_empty() {
        return Err("Сервер вернул пустой файл hosts".into());
    }
    if downloaded.to_lowercase().contains("<html") {
        return Err("Сервер вернул HTML вместо файла hosts".into());
    }

    let path = hosts_file_path();
    let current = fs::read(&path)
        .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
        .unwrap_or_default();
    let updated = apply_auto_hosts_block(&current, &downloaded);
    let added = body.iter().filter(|line| !line.trim().is_empty()).count();

    let temp = unique_temp_path("zapret-tools-auto-hosts", "txt");
    // Дескриптор живёт до конца чтения привилегированным процессом.
    let guard = create_locked_temp_file(&temp, updated.as_bytes())
        .map_err(|e| format!("{}: {e}", temp.display()))?;

    let script = format!(
        "{read}\
$enc = New-Object System.Text.UTF8Encoding -ArgumentList $false\r\n\
[IO.File]::WriteAllText({hosts}, $content, $enc)\r\n\
ipconfig /flushdns | Out-Null\r\n",
        read = ps_read_locked_temp(&temp),
        hosts = ps_quote(&path.to_string_lossy())
    );

    let temp_for_task = temp.clone();
    let task = tokio::task::spawn_blocking(move || {
        let result = run_elevated_script(&script);
        drop(guard);
        let _ = fs::remove_file(&temp_for_task);
        result
    });

    match tokio::time::timeout(Duration::from_secs(30), task).await {
        Ok(Ok(Ok(()))) => Ok(format!("Hosts обновлён: {added} записей")),
        Ok(Ok(Err(err))) => Err(err),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => {
            Err("PowerShell не ответил за 30 секунд. Проверьте запрос UAC и повторите.".to_string())
        }
    }
}

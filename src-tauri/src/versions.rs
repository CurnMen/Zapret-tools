//! Сканирование версий Zapret и работа со списками доменов.
//!
//! Вынесено из `lib.rs` без изменения поведения: поиск папок версий,
//! чтение и запись файлов `lists`, проверка и чистка доменов.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::str::FromStr;
use std::sync::OnceLock;

use crate::{require_inside_root, require_plain_file_name, TrashItem};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct VersionInfo {
    pub name: String,
    pub path: String,
    pub has_service: bool,
    pub has_winws: bool,
    pub has_lists: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FileInfo {
    pub name: String,
    pub lines: usize,
}

// --- ЛОГИКА СЛИЯНИЯ ---
pub(crate) fn merge_text(old_t: &str, new_t: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let add = |t: &str, out: &mut Vec<String>, seen: &mut std::collections::HashSet<String>| {
        for line in t.lines() {
            let s = line.trim();
            if !s.is_empty() && seen.insert(s.to_string()) {
                out.push(s.to_string());
            }
        }
    };
    add(old_t, &mut out, &mut seen);
    add(new_t, &mut out, &mut seen);
    out.join("\n") + "\n"
}

// Разбивает строку Zapret на (префикс, тело-домена, суффикс).
// Примеры:
//   "full:example.com"    -> ("full:", "example.com", "")
//   "^example.com@cn"     -> ("^", "example.com", "@cn")
//   "@cn.example.com"     -> ("@cn.", "example.com", "")
//   "example.com"         -> ("", "example.com", "")
pub(crate) fn split_zapret_line(line: &str) -> (String, String, String) {
    let mut prefix = String::new();
    let mut rest = line;

    while let Some(s) = rest.strip_prefix('^') {
        prefix.push('^');
        rest = s;
    }

    if let Some(pos) = rest.find(':') {
        prefix.push_str(&rest[..=pos]);
        rest = &rest[pos + 1..];
    }

    if let Some(stripped) = rest.strip_prefix('@') {
        if let Some(dot) = stripped.find('.') {
            let tag = &stripped[..dot];
            if !tag.is_empty() && tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                prefix.push('@');
                prefix.push_str(tag);
                prefix.push('.');
                rest = &stripped[dot + 1..];
            }
        }
    }

    let mut suffix = String::new();
    if let Some(pos) = rest.rfind('@') {
        suffix = rest[pos..].to_string();
        rest = &rest[..pos];
    }

    (prefix, rest.to_string(), suffix)
}

pub(crate) fn is_valid_domain_body(body: &str, domain_regex: &regex::Regex) -> bool {
    domain_regex.is_match(body.trim())
}

/// Ядро Zapret: 1.x — `winws.exe`, 2.x — `winws2.exe`.
pub(crate) fn is_winws_exe(path: &Path) -> bool {
    path.file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .is_some_and(|name| name == "winws.exe" || name == "winws2.exe")
}

pub(crate) fn has_winws_exe(bin_dir: &Path) -> bool {
    ["winws.exe", "winws2.exe"]
        .iter()
        .any(|name| bin_dir.join(name).exists())
}

#[tauri::command]
pub(crate) fn scan_versions(base_path: String) -> Result<Vec<VersionInfo>, String> {
    let path = Path::new(&base_path);
    if !path.exists() {
        return Err("Path not found".into());
    }
    let mut versions = Vec::new();
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                // Папки, отодвинутые обновлением (`*.backup-*`), — не версии.
                if name.starts_with('.') || name == "zapret-data" || name.contains(".backup-") {
                    continue;
                }
                let has_service = p.join("service.bat").exists();
                let has_winws = has_winws_exe(&p.join("bin"));
                let has_lists =
                    p.join("lists").exists() || p.join("zapret-data").join("lists").exists();
                if has_service || has_winws || has_lists {
                    versions.push(VersionInfo {
                        name,
                        path: p.to_string_lossy().to_string(),
                        has_service,
                        has_winws,
                        has_lists,
                    });
                }
            }
        }
    }
    Ok(versions)
}

#[tauri::command]
pub(crate) async fn read_list_files(version_path: String) -> Result<Vec<FileInfo>, String> {
    tokio::task::spawn_blocking(move || {
        let mut files = Vec::new();
        let p1 = Path::new(&version_path).join("lists");
        let p2 = Path::new(&version_path).join("zapret-data").join("lists");
        let target = if p1.exists() { p1 } else { p2 };
        if target.exists() {
            if let Ok(entries) = fs::read_dir(target) {
                for entry in entries.flatten() {
                    if entry.path().extension().and_then(|s| s.to_str()) == Some("txt") {
                        let name = entry.file_name().to_string_lossy().to_string();
                        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                        // Файлы больше 2 МБ не читаем: подсчёт строк по ним слишком долгий.
                        // 999999 — маркер «огромный файл» для фронтенда.
                        if size > 2 * 1024 * 1024 {
                            files.push(FileInfo {
                                name,
                                lines: 999999,
                            });
                            continue;
                        }
                        let mut lines = 0;
                        if let Ok(file) = fs::File::open(entry.path()) {
                            let reader = BufReader::new(file);
                            lines = reader.lines().filter(|l| l.is_ok()).count();
                        }
                        files.push(FileInfo { name, lines });
                    }
                }
            }
        }
        files.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(files)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Путь файла списка: `lists/` или `zapret-data/lists/`.
///
/// Существующий файл остаётся там, где лежит. Новый файл создаётся в той
/// папке, которая уже есть у версии (раньше новый файл всегда уходил в
/// `zapret-data/lists/`, даже если сборка использует `lists/`).
pub(crate) fn list_file_path(version_path: &str, file_name: &str) -> std::path::PathBuf {
    let root = Path::new(version_path);
    let lists = root.join("lists");
    let data_lists = root.join("zapret-data").join("lists");
    let in_lists = lists.join(file_name);
    if in_lists.exists() {
        return in_lists;
    }
    let in_data = data_lists.join(file_name);
    if in_data.exists() {
        return in_data;
    }
    if lists.exists() || !data_lists.exists() {
        in_lists
    } else {
        in_data
    }
}

#[tauri::command]
pub(crate) fn read_list_file(version_path: String, file_name: String) -> Result<String, String> {
    require_plain_file_name(&file_name)?;
    let target = list_file_path(&version_path, &file_name);
    fs::read_to_string(target).map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn write_list_file(
    root_path: String,
    version_path: String,
    file_name: String,
    content: String,
) -> Result<String, String> {
    require_plain_file_name(&file_name)?;
    require_inside_root(Path::new(&root_path), Path::new(&version_path))?;
    let target = list_file_path(&version_path, &file_name);

    if !target.exists() {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }

    let old_text = fs::read_to_string(&target).unwrap_or_default();

    let mut seen = std::collections::HashSet::new();
    let mut cleaned_lines = Vec::new();
    let mut removed_count = 0;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_lowercase();
        if seen.contains(&lower) {
            removed_count += 1;
        } else {
            seen.insert(lower);
            cleaned_lines.push(trimmed.to_string());
        }
    }

    let mut new_lines_set = std::collections::HashSet::new();
    for line in &cleaned_lines {
        new_lines_set.insert(line.to_lowercase());
    }

    let mut deleted_lines = Vec::new();
    for old_line in old_text.lines() {
        let s = old_line.trim();
        if !s.is_empty() && !new_lines_set.contains(&s.to_lowercase()) {
            deleted_lines.push(s.to_string());
        }
    }

    if !deleted_lines.is_empty() {
        let trash_dir = Path::new(&root_path).join("zapret_trash");
        if !trash_dir.exists() {
            let _ = fs::create_dir_all(&trash_dir);
        }

        // Часы могут быть сбиты (дата до 1970 года) — имя файла не повод падать.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let timestamp = now.as_secs();
        let trash_id = format!("trash_{}_{:09}.json", timestamp, now.subsec_nanos());
        let trash_data = TrashItem {
            id: trash_id.clone(),
            original_name: file_name.clone(),
            time: timestamp,
            deleted_lines: deleted_lines.clone(),
        };

        if let Ok(json_str) = serde_json::to_string_pretty(&trash_data) {
            let _ = fs::write(trash_dir.join(trash_id), json_str);
        }
    }

    let final_content = cleaned_lines.join("\n") + "\n";
    fs::write(target, final_content).map_err(|e| e.to_string())?;

    Ok(format!(
        "Сохранено. Удалено дубликатов: {}. В корзину отправлено строк: {}",
        removed_count,
        deleted_lines.len()
    ))
}

/// Шаблон домена общий для `validate_list` и `smart_parse_domains`.
///
/// Раньше `Regex::new` вызывался на каждую проверку списка, то есть собирал
/// автомат заново на каждый клик. Теперь шаблон компилируется один раз.
static DOMAIN_RE: OnceLock<regex::Regex> = OnceLock::new();

pub(crate) fn domain_regex() -> &'static regex::Regex {
    DOMAIN_RE.get_or_init(|| {
        regex::Regex::new(
            r"^[a-zA-Z0-9]([a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?(\.[a-zA-Z0-9]([a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?)+$",
        )
        // Шаблон — константа: сломаться может только при правке кода.
        .expect("доменный regex должен компилироваться")
    })
}

#[tauri::command]
pub(crate) fn validate_list(content: String, is_ip_list: bool) -> Result<Vec<String>, String> {
    let mut errors = Vec::new();
    let domain_regex = domain_regex();

    for (index, line) in content.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if is_ip_list {
            let ip_part = if line.contains('/') {
                line.split('/').next().unwrap_or("")
            } else {
                line
            };
            if std::net::IpAddr::from_str(ip_part).is_err() {
                errors.push(format!("Строка {}: '{}' — неверный IP", index + 1, line));
            }
        } else {
            let (_, body, _) = split_zapret_line(line);
            if body.is_empty() || !is_valid_domain_body(&body, domain_regex) {
                errors.push(format!("Строка {}: '{}' — неверный домен", index + 1, line));
            }
        }
    }
    Ok(errors)
}

#[tauri::command]
pub(crate) fn smart_parse_domains(
    input: String,
) -> Result<(Vec<String>, Vec<String>, usize), String> {
    let mut valid = Vec::new();
    let mut invalid = Vec::new();
    let mut converted = 0;

    let tokens = input.split(|c: char| c.is_whitespace() || c == ',' || c == ';');
    let domain_regex = domain_regex();

    for token in tokens {
        let t = token.trim();
        if t.is_empty() {
            continue;
        }

        let (prefix, body, suffix) = split_zapret_line(t);
        if body.is_empty() {
            invalid.push(t.to_string());
            continue;
        }

        let mut body_out = body;
        if !body_out.is_ascii() {
            match idna::domain_to_ascii(&body_out) {
                Ok(puny) => {
                    body_out = puny;
                    converted += 1;
                }
                Err(_) => {
                    invalid.push(t.to_string());
                    continue;
                }
            }
        }

        if is_valid_domain_body(&body_out, domain_regex) {
            valid.push(format!("{}{}{}", prefix, body_out, suffix));
        } else {
            invalid.push(t.to_string());
        }
    }
    Ok((valid, invalid, converted))
}

#[tauri::command]
pub(crate) fn clean_and_validate(
    content: String,
    is_ip_list: bool,
) -> Result<(String, Vec<String>, usize), String> {
    let mut seen = std::collections::HashSet::new();
    let mut cleaned_lines = Vec::new();
    let mut removed_count = 0;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            removed_count += 1;
            continue;
        }

        let processed = if is_ip_list {
            trimmed.to_string()
        } else {
            let (prefix, body, suffix) = split_zapret_line(trimmed);
            if body.is_empty() {
                removed_count += 1;
                continue;
            }

            let mut body_out = body;
            if !body_out.is_ascii() {
                if let Ok(puny) = idna::domain_to_ascii(&body_out) {
                    body_out = puny;
                }
            }
            format!("{}{}{}", prefix, body_out, suffix)
        };

        let lower = processed.to_lowercase();
        if seen.insert(lower) {
            cleaned_lines.push(processed);
        } else {
            removed_count += 1;
        }
    }

    cleaned_lines.sort();

    let final_text = cleaned_lines.join("\n") + if cleaned_lines.is_empty() { "" } else { "\n" };
    let errors = validate_list(final_text.clone(), is_ip_list)?;

    Ok((final_text, errors, removed_count))
}

// Оставляет от каждого домена только регистрируемый корень (psl) и убирает дубли.
#[tauri::command]
pub(crate) fn consolidate_subdomains(content: String) -> Result<(String, usize), String> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    let mut input_count = 0usize;

    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        input_count += 1;

        if line.starts_with('#') {
            if seen.insert(line.to_lowercase()) {
                out.push(line.to_string());
            }
            continue;
        }

        let (prefix, body, suffix) = split_zapret_line(line);
        // '^' — строгий якорь: только этот домен, без поддоменов.
        // Сжатие ^dns.nextdns.io до ^nextdns.io сломало бы правило, поэтому не трогаем.
        if prefix.contains('^') {
            if seen.insert(line.to_lowercase()) {
                out.push(line.to_string());
            }
            continue;
        }
        let body_lower = body.trim().to_lowercase();
        let is_ip = body_lower.contains('/') || std::net::IpAddr::from_str(&body_lower).is_ok();
        // Не трогаем всё, что не похоже на обычный домен (wildcard, порт, мусор).
        let is_plain_domain = body_lower.contains('.')
            && body_lower
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');

        let consolidated = if is_ip || !is_plain_domain {
            line.to_string()
        } else {
            match psl::domain_str(&body_lower) {
                Some(root) => format!("{}{}{}", prefix, root, suffix),
                None => line.to_string(),
            }
        };

        if seen.insert(consolidated.to_lowercase()) {
            out.push(consolidated);
        }
    }

    let removed = input_count.saturating_sub(out.len());
    let text = if out.is_empty() {
        String::new()
    } else {
        out.join("\n") + "\n"
    };
    Ok((text, removed))
}

#[cfg(test)]
mod list_path_tests {
    use super::*;

    #[test]
    fn list_file_path_uses_existing_or_present_lists_dir() {
        let base = std::env::temp_dir().join(format!("zapret-lists-path-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        let v1 = base.join("v1");
        fs::create_dir_all(v1.join("lists")).unwrap();
        let classic = v1.to_string_lossy().to_string();
        assert_eq!(
            list_file_path(&classic, "new.txt"),
            v1.join("lists").join("new.txt")
        );

        let v2 = base.join("v2");
        fs::create_dir_all(v2.join("zapret-data").join("lists")).unwrap();
        let data = v2.to_string_lossy().to_string();
        assert_eq!(
            list_file_path(&data, "new.txt"),
            v2.join("zapret-data").join("lists").join("new.txt")
        );
        let old = v2.join("zapret-data").join("lists").join("old.txt");
        fs::write(&old, "x").unwrap();
        fs::create_dir_all(v2.join("lists")).unwrap();
        assert_eq!(list_file_path(&data, "old.txt"), old);

        let _ = fs::remove_dir_all(&base);
    }
}

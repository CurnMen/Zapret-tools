//! Свитчер раскладки: хук клавиатуры, автоправка слов, словари и буфер обмена.
//!
//! Вынесено из `lib.rs` без изменения поведения.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::DeclinedWord;
use crate::{exclusion_matches, get_active_process_name, simulate_layout_switch, switcher_log};

#[cfg(windows)]
use crate::clipboard as win_clipboard;

// --- СВИТЧЕР РАСКЛАДКИ ---

#[derive(Clone)]
pub struct SwitcherState {
    pub enabled: bool,
    /// Процессы, в которых свитчер не работает.
    pub exclusions: Vec<String>,
    /// Слова, которые не исправляются автоматически.
    pub word_exclusions: Vec<String>,
    /// Пользовательские словари RU/EN: пополняются из UI и тоста.
    pub custom_dict_ru: Vec<String>,
    pub custom_dict_en: Vec<String>,
    /// Слова, добавление которых пользователь отклонил.
    pub declined_words: Vec<DeclinedWord>,
    pub admin: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SwitcherConfig {
    pub enabled: bool,
    pub exclusions: Vec<String>,
    pub word_exclusions: Vec<String>,
    pub admin: bool,
    pub dictionaries_ready: bool,
}

/// Словари для проверки набранных слов.
pub struct Dictionaries {
    pub english: HashSet<String>,
    pub russian: HashSet<String>,
    /// Отсортированные списки для быстрой проверки «начало слова».
    english_sorted: Vec<String>,
    russian_sorted: Vec<String>,
}

impl Dictionaries {
    fn from_sets(english: HashSet<String>, russian: HashSet<String>) -> Self {
        let mut english_sorted: Vec<String> = english.iter().cloned().collect();
        english_sorted.sort();
        let mut russian_sorted: Vec<String> = russian.iter().cloned().collect();
        russian_sorted.sort();
        Self {
            english,
            russian,
            english_sorted,
            russian_sorted,
        }
    }

    /// Есть ли в словаре слово, которое начинается с `prefix`.
    fn has_prefix(&self, russian: bool, prefix: &str) -> bool {
        let sorted = if russian {
            &self.russian_sorted
        } else {
            &self.english_sorted
        };
        let index = sorted.partition_point(|word| word.as_str() < prefix);
        sorted
            .get(index)
            .is_some_and(|word| word.starts_with(prefix))
    }
}

/// Словари вшиты в бинарник на этапе компиляции: внешние файлы и сеть не нужны.
const ENGLISH_DICT_TEXT: &str = include_str!("../../google-10000-english.txt");
const RUSSIAN_DICT_TEXT: &str = include_str!("../../100_000_russian_wordlist.txt");

// Словари загружаются один раз при старте. None — загрузить не удалось.
pub(crate) static DICTIONARIES: OnceLock<Option<Dictionaries>> = OnceLock::new();

// Защита от повторного запуска фонового потока rdev::listen.
static SWITCHER_STARTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn lock_switcher(
    state: &Arc<Mutex<SwitcherState>>,
) -> std::sync::MutexGuard<'_, SwitcherState> {
    match state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn dictionaries_ready() -> bool {
    matches!(DICTIONARIES.get(), Some(Some(_)))
}

#[tauri::command]
pub(crate) fn update_switcher_config(
    state: tauri::State<Arc<Mutex<SwitcherState>>>,
    enabled: bool,
    exclusions: Vec<String>,
) {
    let mut s = lock_switcher(&state);
    s.enabled = enabled;
    s.exclusions = exclusions;
}

/// Добавляет слово в список «не исправлять». Возвращает обновлённый список.
#[tauri::command]
pub(crate) fn add_switcher_word_exclusion(
    state: tauri::State<Arc<Mutex<SwitcherState>>>,
    word: String,
) -> Vec<String> {
    let word = word.trim().to_string();
    let mut s = lock_switcher(&state);
    if !word.is_empty() {
        let normalized = normalize_for_lookup(&word);
        let exists = s
            .word_exclusions
            .iter()
            .any(|w| normalize_for_lookup(w) == normalized);
        if !exists {
            s.word_exclusions.push(word);
        }
    }
    s.word_exclusions.clone()
}

/// Удаляет слово из списка «не исправлять». Возвращает обновлённый список.
#[tauri::command]
pub(crate) fn remove_switcher_word_exclusion(
    state: tauri::State<Arc<Mutex<SwitcherState>>>,
    word: String,
) -> Vec<String> {
    let normalized = normalize_for_lookup(&word);
    let mut s = lock_switcher(&state);
    s.word_exclusions
        .retain(|w| normalize_for_lookup(w) != normalized);
    s.word_exclusions.clone()
}

/// Пользовательский словарь и список отклонённых предложений для UI.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct CustomWordsState {
    pub ru: Vec<String>,
    pub en: Vec<String>,
    pub declined: Vec<DeclinedWord>,
}

const CUSTOM_WORD_LIMIT: usize = 500;

/// Сравнение без учёта регистра и «ё»/«е» — как в словарях.
fn list_contains_normalized(list: &[String], normalized: &str) -> bool {
    list.iter()
        .any(|item| normalize_for_lookup(item) == normalized)
}

fn snapshot_custom_words(s: &SwitcherState) -> CustomWordsState {
    CustomWordsState {
        ru: s.custom_dict_ru.clone(),
        en: s.custom_dict_en.clone(),
        declined: s.declined_words.clone(),
    }
}

#[tauri::command]
pub(crate) fn get_custom_words(state: tauri::State<Arc<Mutex<SwitcherState>>>) -> CustomWordsState {
    snapshot_custom_words(&lock_switcher(&state))
}

/// Добавляет слово в пользовательский словарь `ru` или `en`.
#[tauri::command]
pub(crate) fn add_custom_word(
    state: tauri::State<Arc<Mutex<SwitcherState>>>,
    word: String,
    language: String,
) -> Result<CustomWordsState, String> {
    let word = word.trim().to_string();
    if word.is_empty() {
        return Err("Слово не может быть пустым".into());
    }
    if word.chars().count() > 64 {
        return Err("Слово длиннее 64 символов".into());
    }
    let normalized = normalize_for_lookup(&word);
    let lang = language.trim().to_lowercase();
    let mut s = lock_switcher(&state);
    let list = match lang.as_str() {
        "ru" => &mut s.custom_dict_ru,
        "en" => &mut s.custom_dict_en,
        _ => return Err(format!("Неизвестный язык словаря: {language}")),
    };
    if !list_contains_normalized(list, &normalized) {
        list.push(word);
        if list.len() > CUSTOM_WORD_LIMIT {
            let extra = list.len() - CUSTOM_WORD_LIMIT;
            list.drain(0..extra);
        }
    }
    // Если слово когда-то отклоняли, ручное добавление отменяет отказ.
    s.declined_words.retain(|w| !w.matches(&normalized));
    Ok(snapshot_custom_words(&s))
}

#[tauri::command]
pub(crate) fn remove_custom_word(
    state: tauri::State<Arc<Mutex<SwitcherState>>>,
    word: String,
    language: String,
) -> Result<CustomWordsState, String> {
    let normalized = normalize_for_lookup(&word);
    let lang = language.trim().to_lowercase();
    let mut s = lock_switcher(&state);
    let list = match lang.as_str() {
        "ru" => &mut s.custom_dict_ru,
        "en" => &mut s.custom_dict_en,
        _ => return Err(format!("Неизвестный язык словаря: {language}")),
    };
    list.retain(|w| normalize_for_lookup(w) != normalized);
    Ok(snapshot_custom_words(&s))
}

/// Запоминает отказ: слово больше не предлагается для словаря.
#[tauri::command]
pub(crate) fn decline_custom_word(
    state: tauri::State<Arc<Mutex<SwitcherState>>>,
    word: String,
    translated: Option<String>,
    to_russian: Option<bool>,
) -> Vec<DeclinedWord> {
    let word = word.trim().to_string();
    if word.is_empty() {
        return lock_switcher(&state).declined_words.clone();
    }
    let normalized = normalize_for_lookup(&word);
    let mut s = lock_switcher(&state);
    if !s.declined_words.iter().any(|w| w.matches(&normalized)) {
        // Пустой перевод не сохраняем: вернуть такое предложение не получится.
        let translated = translated
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        s.declined_words.push(DeclinedWord {
            original: word,
            translated,
            to_russian,
        });
        if s.declined_words.len() > CUSTOM_WORD_LIMIT {
            let extra = s.declined_words.len() - CUSTOM_WORD_LIMIT;
            s.declined_words.drain(0..extra);
        }
    }
    s.declined_words.clone()
}

#[tauri::command]
pub(crate) fn clear_declined_words(
    state: tauri::State<Arc<Mutex<SwitcherState>>>,
) -> Vec<DeclinedWord> {
    let mut s = lock_switcher(&state);
    s.declined_words.clear();
    Vec::new()
}

/// Результат снятия отказа: обновлённый список и снятая запись,
/// чтобы интерфейс мог сразу вернуть предложение в очередь.
#[derive(Debug, Serialize)]
pub struct DeclinedUpdate {
    pub declined: Vec<DeclinedWord>,
    pub removed: Option<DeclinedWord>,
}

#[tauri::command]
pub(crate) fn remove_declined_word(
    state: tauri::State<Arc<Mutex<SwitcherState>>>,
    word: String,
) -> DeclinedUpdate {
    let normalized = normalize_for_lookup(&word);
    let mut s = lock_switcher(&state);
    let removed = s
        .declined_words
        .iter()
        .position(|w| w.matches(&normalized))
        .map(|index| s.declined_words.remove(index));
    DeclinedUpdate {
        declined: s.declined_words.clone(),
        removed,
    }
}

#[tauri::command]
pub(crate) fn get_switcher_config(
    state: tauri::State<Arc<Mutex<SwitcherState>>>,
) -> SwitcherConfig {
    let (enabled, exclusions, word_exclusions, admin) = {
        let s = lock_switcher(&state);
        (
            s.enabled,
            s.exclusions.clone(),
            s.word_exclusions.clone(),
            s.admin,
        )
    };
    SwitcherConfig {
        enabled,
        exclusions,
        word_exclusions,
        admin,
        dictionaries_ready: dictionaries_ready(),
    }
}

#[tauri::command]
pub(crate) fn start_switcher_listener(
    state: tauri::State<Arc<Mutex<SwitcherState>>>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    start_switcher_thread(Arc::clone(&state), app);
    Ok(())
}

/// Список .exe для выбора исключений в UI: только приложения, у которых есть
/// видимое окно с заголовком. Фоновые службы (svchost.exe, conhost.exe и т.п.)
/// отсеиваются, поэтому список совпадает с тем, что видно на панели задач.
#[tauri::command]
pub(crate) async fn get_running_processes() -> Vec<String> {
    // EnumWindows обходит все окна сессии — не блокируем поток UI.
    match tokio::task::spawn_blocking(running_window_processes).await {
        Ok(names) => names,
        Err(err) => {
            // Паника в задаче не должна молча превращаться в пустой список.
            switcher_log(format!("не удалось перечислить процессы: {err}"));
            Vec::new()
        }
    }
}

#[cfg(windows)]
fn running_window_processes() -> Vec<String> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, MAX_PATH};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible,
    };

    /// Состояние обхода, которое передаётся колбэку через LPARAM.
    struct Collector {
        seen: HashSet<String>,
        names: Vec<String>,
    }

    unsafe extern "system" fn collect_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam — указатель на Collector, живущий до конца EnumWindows.
        let collector = unsafe { &mut *(lparam.0 as *mut Collector) };

        // SAFETY: hwnd приходит из EnumWindows и валиден на время колбэка.
        unsafe {
            // Скрытые окна и окна без заголовка — служебные.
            if !IsWindowVisible(hwnd).as_bool() || GetWindowTextLengthW(hwnd) <= 0 {
                return BOOL(1);
            }

            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 {
                return BOOL(1);
            }

            // Процессы других пользователей/системные могут не открыться —
            // это нормально, просто пропускаем такое окно.
            let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return BOOL(1);
            };

            let mut buffer = [0u16; MAX_PATH as usize];
            let mut size = buffer.len() as u32;
            let resolved = QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                PWSTR(buffer.as_mut_ptr()),
                &mut size,
            )
            .is_ok();
            let _ = CloseHandle(process);

            if !resolved || size == 0 {
                return BOOL(1);
            }

            // Длину, названную WinAPI, зажимаем в размер буфера: защита от
            // рассинхронизации in/out-параметра стоит одного сравнения.
            let capacity = (size as usize).min(buffer.len());
            let path = String::from_utf16_lossy(&buffer[..capacity]);
            let Some(name) = Path::new(&path).file_name().and_then(|n| n.to_str()) else {
                return BOOL(1);
            };
            let lower = name.to_lowercase();
            if lower.ends_with(".exe") && collector.seen.insert(lower) {
                collector.names.push(name.to_string());
            }
        }

        // Продолжаем обход.
        BOOL(1)
    }

    let mut collector = Collector {
        seen: HashSet::new(),
        names: Vec::new(),
    };
    // SAFETY: колбэк и Collector живут до возврата EnumWindows.
    unsafe {
        let _ = EnumWindows(
            Some(collect_window),
            LPARAM(&mut collector as *mut Collector as isize),
        );
    }

    collector.names.sort_by_key(|name| name.to_lowercase());
    collector.names
}

#[cfg(not(windows))]
fn running_window_processes() -> Vec<String> {
    let mut system = System::new();
    system.refresh_processes(ProcessesToUpdate::All, true);

    let mut seen: HashSet<String> = HashSet::new();
    let mut result = Vec::new();
    for process in system.processes().values() {
        let name = process.name().to_string_lossy();
        let lower = name.to_lowercase();
        if !lower.ends_with(".exe") {
            continue;
        }
        if !seen.insert(lower) {
            continue;
        }
        result.push(name.to_string());
    }

    result.sort_by_key(|name| name.to_lowercase());
    result
}

pub(crate) fn start_switcher_thread(shared: Arc<Mutex<SwitcherState>>, app: tauri::AppHandle) {
    if SWITCHER_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    // rdev::listen блокирует поток, поэтому выносим хук в отдельный thread.
    std::thread::spawn(move || {
        // Флаг снимается при любом выходе из потока — и по ошибке listen,
        // и по панике. Без этого после сбоя перехвата кнопка «Старт»
        // молча ничего не делала до перезапуска приложения.
        let _started = SwitcherStartedGuard;
        run_switcher_listener(shared, app);
    });
}

/// Снимает `SWITCHER_STARTED` при разрушении: выход из потока хука.
struct SwitcherStartedGuard;

impl Drop for SwitcherStartedGuard {
    fn drop(&mut self) {
        SWITCHER_STARTED.store(false, Ordering::SeqCst);
    }
}

/// Начальное состояние CapsLock: если он был включён до запуска свитчера,
/// иначе регистр записанных слов и Double Shift считались бы неверно.
#[cfg(windows)]
fn initial_caps_lock() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CAPITAL};

    // SAFETY: GetKeyState только читает состояние клавиши.
    unsafe { (GetKeyState(VK_CAPITAL.0 as i32) & 1) != 0 }
}

#[cfg(not(windows))]
fn initial_caps_lock() -> bool {
    false
}

fn run_switcher_listener(shared: Arc<Mutex<SwitcherState>>, app: tauri::AppHandle) {
    use rdev::{EventType, Key};

    let suppress_until = Arc::new(AtomicU64::new(0));

    // Буфер слова и состояние модификаторов живут прямо в замыкании:
    // rdev::listen принимает FnMut, поэтому мьютекс здесь не нужен.
    let mut word = String::new();
    let mut word_russian = false;
    let mut shift_down = false;
    let mut ctrl_down = false;
    let mut alt_down = false;
    let mut meta_down = false;
    // CapsLock учитывается только при выборе регистра буквы, но не как
    // триггер перевода: свитчер реагирует на слова и Double Shift.
    let mut caps_lock = initial_caps_lock();

    // Последнее завершённое слово (после пробела) — для Double Shift.
    let mut last_word: Option<String> = None;
    let mut last_word_russian = false;
    let mut last_word_followed_by_space = false;

    // Double Shift: два нажатия Shift подряд (до 400 мс) без других клавиш.
    let mut last_shift_press_ms: u64 = 0;
    let mut shift_break = false;

    // Двойной Backspace после автозамены — сигнал «исправлено неверно».
    let mut backspace_down = false;
    let mut last_backspace_ms: u64 = 0;

    let suppress_cb = Arc::clone(&suppress_until);
    let shared_cb = Arc::clone(&shared);
    // Клон для замыкания: сам `app` нужен после rdev::listen для события об ошибке.
    let app_cb = app.clone();

    let result = rdev::listen(move |event| {
        let suppressed = now_ms() < suppress_cb.load(Ordering::SeqCst);

        match event.event_type {
            EventType::KeyPress(key) => {
                // Модификаторы обновляем даже во время подавления, иначе после
                // инжекции клавиш состояние может «залипнуть».
                match key {
                    Key::ShiftLeft | Key::ShiftRight => {
                        // Автоповтор зажатого Shift не должен считаться вторым нажатием.
                        let repeat = shift_down;
                        shift_down = true;
                        if !repeat {
                            let broke_sequence = shift_break;
                            shift_break = false;
                            if !suppressed {
                                let now = now_ms();
                                let is_double = is_double_shift(
                                    last_shift_press_ms,
                                    now,
                                    broke_sequence,
                                    ctrl_down,
                                    alt_down,
                                    meta_down,
                                );
                                if is_double {
                                    last_shift_press_ms = 0;
                                    trigger_double_shift(
                                        &mut word,
                                        word_russian,
                                        &mut last_word,
                                        &mut last_word_russian,
                                        &mut last_word_followed_by_space,
                                        &shared_cb,
                                        &suppress_cb,
                                        &app_cb,
                                    );
                                } else {
                                    last_shift_press_ms = now;
                                }
                            }
                        }
                        return;
                    }
                    Key::ControlLeft | Key::ControlRight => {
                        ctrl_down = true;
                        if !suppressed {
                            last_word = None;
                            last_word_followed_by_space = false;
                        }
                        return;
                    }
                    Key::Alt | Key::AltGr => {
                        alt_down = true;
                        if !suppressed {
                            last_word = None;
                            last_word_followed_by_space = false;
                        }
                        return;
                    }
                    Key::MetaLeft | Key::MetaRight => {
                        meta_down = true;
                        if !suppressed {
                            last_word = None;
                            last_word_followed_by_space = false;
                        }
                        return;
                    }
                    Key::CapsLock => {
                        caps_lock = !caps_lock;
                        return;
                    }
                    _ => {
                        // Любая другая клавиша разрывает последовательность Double Shift.
                        shift_break = true;
                        // Инжектированные свитчером клавиши не должны сбрасывать
                        // ожидающее предложение об исключении.
                        if !suppressed && key != Key::Backspace {
                            last_backspace_ms = 0;
                            clear_correction();
                        }
                    }
                }

                // Наша инъекция не нажимает пробел, Enter и Tab: во время
                // подавления это пользовательские клавиши. Обрабатываем их,
                // иначе буфер слова рассинхронизируется с экраном.
                if suppressed
                    && key != Key::Space
                    && key != Key::Return
                    && key != Key::KpReturn
                    && key != Key::Tab
                {
                    return;
                }

                // С зажатыми Ctrl/Alt/Meta текст не набирается — сбрасываем буфер.
                if ctrl_down || alt_down || meta_down {
                    word.clear();
                    last_backspace_ms = 0;
                    return;
                }

                if key == Key::Backspace {
                    let repeat = backspace_down;
                    backspace_down = true;

                    // Два Backspace подряд сразу после автозамены — пользователь
                    // отменяет правку. Предлагаем запомнить слово.
                    if !repeat {
                        let now = now_ms();
                        let double =
                            last_backspace_ms != 0 && now.saturating_sub(last_backspace_ms) <= 600;
                        if double {
                            last_backspace_ms = 0;
                            suggest_word_exclusion(&app_cb);
                        } else {
                            last_backspace_ms = now;
                        }
                    }

                    if word.pop().is_none() {
                        // Буфер пуст: Backspace удаляет пробел или само
                        // последнее слово — поддерживаем last_word в актуальном виде.
                        if last_word_followed_by_space {
                            last_word_followed_by_space = false;
                        } else if let Some(text) = last_word.as_mut() {
                            text.pop();
                            if text.is_empty() {
                                last_word = None;
                            }
                        }
                    }
                    return;
                }

                if key == Key::Space {
                    if !word.is_empty() {
                        let typed = std::mem::take(&mut word);
                        let typed_russian = word_russian;
                        let corrected = handle_finished_word(
                            &typed,
                            typed_russian,
                            &shared_cb,
                            &suppress_cb,
                            &app_cb,
                        );
                        let final_text = corrected.clone().unwrap_or(typed);
                        last_word = Some(final_text);
                        last_word_russian = if corrected.is_some() {
                            !typed_russian
                        } else {
                            typed_russian
                        };
                        last_word_followed_by_space = true;
                    } else {
                        // Пустой буфер: курсор уже не вплотную к последнему слову.
                        last_word = None;
                        last_word_followed_by_space = false;
                    }
                    return;
                }

                if key == Key::Return || key == Key::KpReturn {
                    // Enter не исправляем: он уже мог отправить сообщение
                    // (чат, поиск), и «перепечатывать» слово после него опасно.
                    word.clear();
                    last_word = None;
                    last_word_followed_by_space = false;
                    return;
                }

                if key == Key::Tab {
                    word.clear();
                    last_word = None;
                    last_word_followed_by_space = false;
                    return;
                }

                let russian = active_layout_is_russian();
                match key_to_char(key, shift_down, caps_lock, russian) {
                    Some(ch) => {
                        if word.is_empty() {
                            word_russian = russian;
                            // Началось новое слово — предыдущее уже не под курсором.
                            last_word = None;
                            last_word_followed_by_space = false;
                        }
                        if word.chars().count() < 64 {
                            word.push(ch);
                            if try_live_layout_fix(
                                &mut word,
                                &mut word_russian,
                                &shared_cb,
                                &suppress_cb,
                                &app_cb,
                            ) {
                                last_word = None;
                                last_word_followed_by_space = false;
                            }
                        }
                    }
                    None => {
                        // Цифры, пунктуация и стрелки разрывают слово.
                        word.clear();
                        last_word = None;
                        last_word_followed_by_space = false;
                    }
                }
            }
            EventType::ButtonPress(_) => {
                // Клик меняет позицию курсора и снимает выделение:
                // текущее слово и Double Shift больше не актуальны.
                shift_break = true;
                word.clear();
                last_word = None;
                last_word_followed_by_space = false;
                last_shift_press_ms = 0;
                last_backspace_ms = 0;
                clear_correction();
            }
            EventType::Wheel { .. } => {
                // Колесо между двумя Shift отменяет Double Shift.
                shift_break = true;
            }
            EventType::KeyRelease(key) => match key {
                Key::ShiftLeft | Key::ShiftRight => shift_down = false,
                Key::ControlLeft | Key::ControlRight => ctrl_down = false,
                Key::Alt | Key::AltGr => alt_down = false,
                Key::MetaLeft | Key::MetaRight => meta_down = false,
                Key::Backspace => backspace_down = false,
                _ => {}
            },
            _ => {}
        }
    });

    if let Err(err) = result {
        use tauri::Emitter;
        switcher_log(format!("не удалось запустить rdev::listen: {err:?}"));
        let _ = app.emit(
            "switcher-error",
            "Не удалось запустить глобальный перехват клавиатуры. Свитчер не будет работать."
                .to_string(),
        );
    }
}

/// Проверяет завершённое слово и запускает исправление.
/// Возвращает текст, который окажется в документе после исправления
/// (нужен для отслеживания последнего слова / Double Shift).
fn handle_finished_word(
    word: &str,
    word_russian: bool,
    shared: &Arc<Mutex<SwitcherState>>,
    suppress_until: &Arc<AtomicU64>,
    app: &tauri::AppHandle,
) -> Option<String> {
    let (enabled, exclusions, word_exclusions, custom_ru, custom_en) = {
        let s = lock_switcher(shared);
        (
            s.enabled,
            s.exclusions.clone(),
            s.word_exclusions.clone(),
            s.custom_dict_ru.clone(),
            s.custom_dict_en.clone(),
        )
    };
    if !enabled {
        return None;
    }

    // Исключения: не вмешиваемся в работу выбранных программ.
    let active_process = get_active_process_name();
    if let Some(active) = active_process.as_deref() {
        if exclusions.iter().any(|ex| exclusion_matches(active, ex)) {
            return None;
        }
    }

    // Слова из пользовательского списка не исправляем автоматически.
    let normalized_word = normalize_for_lookup(word);
    if word_exclusions
        .iter()
        .any(|w| normalize_for_lookup(w) == normalized_word)
    {
        return None;
    }

    let dicts = DICTIONARIES.get().and_then(|d| d.as_ref())?;
    let fix = detect_layout_mistake(word, word_russian, dicts, &custom_ru, &custom_en)?;

    // Исключением может быть как набранное слово, так и результат замены:
    // пользователь видит в документе именно исправленное слово.
    let corrected_normalized = normalize_for_lookup(&fix.corrected);
    if word_exclusions
        .iter()
        .any(|w| normalize_for_lookup(w) == corrected_normalized)
    {
        return None;
    }

    // Замена должна менять раскладку. Если целевая раскладка уже включена,
    // значит при наборе раскладка была определена неверно (типично для
    // WebView2: раскладка host-потока расходится с потоком ввода) и
    // перепечатывание вернуло бы на экран тот же самый текст — «мигание».
    if fix.to_russian == active_layout_is_russian() {
        switcher_log(format!(
            "skip no-op: word={} word_russian={} corrected={} to_russian={} process='{}' | {}",
            word_for_log(word, cfg!(debug_assertions)),
            word_russian,
            word_for_log(&fix.corrected, cfg!(debug_assertions)),
            fix.to_russian,
            active_process.as_deref().unwrap_or("?"),
            layout_diagnostics()
        ));
        return None;
    }

    switcher_log(format!(
        "fix: word={} -> {} word_russian={} to_russian={} process='{}' | {}",
        word_for_log(word, cfg!(debug_assertions)),
        word_for_log(&fix.corrected, cfg!(debug_assertions)),
        word_russian,
        fix.to_russian,
        active_process.as_deref().unwrap_or("?"),
        layout_diagnostics()
    ));

    // Сразу подавляем собственные инжектированные клавиши, чтобы хук
    // не принял их за ввод пользователя и не испортил буфер.
    // 400 мс хватает на Backspace'ы и Ctrl+V; больше — и Double Shift,
    // нажатый сразу после исправления, начал бы «заедать».
    let my_suppress = suppress_for(suppress_until, 400);
    let suppress_worker = Arc::clone(suppress_until);
    let paste = format!("{} ", fix.corrected);
    let typed_len = fix.typed_len;
    let to_russian = fix.to_russian;
    let corrected = fix.corrected.clone();
    let typed_word = word.to_string();
    let app_worker = app.clone();
    std::thread::spawn(move || {
        let applied = replace_word(typed_len, &paste, true, to_russian);
        if applied {
            // Запоминаем исходное слово: по двойному Backspace предложим
            // добавить его в исключения.
            remember_correction(typed_word);
        } else {
            notify_clipboard_failure(&app_worker);
        }
        // Короткий хвост, чтобы поглотить последние события SendInput.
        // Если вставка не удалась, инжекции не было — снимаем блокировку сразу.
        end_suppression(&suppress_worker, my_suppress, if applied { 150 } else { 0 });
    });
    Some(corrected)
}

/// Пытается исправить слово, пока пользователь ещё печатает. Если слово
/// заменено, буфер и язык слова обновляются, чтобы следующие буквы
/// дописывались уже в новом языке.
fn try_live_layout_fix(
    word: &mut String,
    word_russian: &mut bool,
    shared: &Arc<Mutex<SwitcherState>>,
    suppress_until: &Arc<AtomicU64>,
    app: &tauri::AppHandle,
) -> bool {
    let (enabled, exclusions, word_exclusions, custom_ru, custom_en) = {
        let s = lock_switcher(shared);
        (
            s.enabled,
            s.exclusions.clone(),
            s.word_exclusions.clone(),
            s.custom_dict_ru.clone(),
            s.custom_dict_en.clone(),
        )
    };
    if !enabled {
        return false;
    }
    let active_process = get_active_process_name();
    if let Some(active) = active_process.as_deref() {
        if exclusions.iter().any(|ex| exclusion_matches(active, ex)) {
            return false;
        }
    }
    let Some(dicts) = DICTIONARIES.get().and_then(|d| d.as_ref()) else {
        return false;
    };
    let Some(fix) = detect_live_layout_mistake(
        word,
        *word_russian,
        dicts,
        &custom_ru,
        &custom_en,
        &word_exclusions,
    ) else {
        return false;
    };

    // Та же защита от «мигания», что и при правке готового слова.
    if fix.to_russian == active_layout_is_russian() {
        switcher_log(format!(
            "skip live no-op: word={} corrected={} to_russian={} process='{}' | {}",
            word_for_log(word, cfg!(debug_assertions)),
            word_for_log(&fix.corrected, cfg!(debug_assertions)),
            fix.to_russian,
            active_process.as_deref().unwrap_or("?"),
            layout_diagnostics()
        ));
        return false;
    }

    switcher_log(format!(
        "live fix: word={} -> {} word_russian={} to_russian={} process='{}' | {}",
        word_for_log(word, cfg!(debug_assertions)),
        word_for_log(&fix.corrected, cfg!(debug_assertions)),
        *word_russian,
        fix.to_russian,
        active_process.as_deref().unwrap_or("?"),
        layout_diagnostics()
    ));

    let my_suppress = suppress_for(suppress_until, 400);
    let suppress_worker = Arc::clone(suppress_until);
    let paste = fix.corrected.clone();
    let typed_len = fix.typed_len;
    let to_russian = fix.to_russian;
    let corrected = fix.corrected.clone();
    let typed_word = word.clone();
    let app_worker = app.clone();
    std::thread::spawn(move || {
        let applied = replace_word_live(typed_len, &paste, to_russian);
        if applied {
            remember_correction(typed_word);
        } else {
            notify_clipboard_failure(&app_worker);
        }
        end_suppression(&suppress_worker, my_suppress, if applied { 120 } else { 0 });
    });

    *word = corrected;
    *word_russian = to_russian;
    true
}

/// Слово для журнала: в релизе содержимое не пишем, только длину.
pub(crate) fn word_for_log(word: &str, include_text: bool) -> String {
    if include_text {
        format!("'{word}'")
    } else {
        format!("<{} симв.>", word.chars().count())
    }
}

/// Предложение добавить пару слов в пользовательский словарь.
/// Возвращает (исходное, переведённое, перевод_на_русский).
fn custom_word_suggestion(
    original: &str,
    translated: &str,
    source_russian: bool,
    dicts: &Dictionaries,
    state: &SwitcherState,
) -> Option<(String, String, bool)> {
    let original = original.trim();
    let translated = translated.trim();
    if original.chars().count() < 3 || translated.chars().count() < 4 {
        return None;
    }

    let original_norm = normalize_for_lookup(original);
    let translated_norm = normalize_for_lookup(translated);
    let (source_base, target_base, source_custom, target_custom) = if source_russian {
        (
            &dicts.russian,
            &dicts.english,
            &state.custom_dict_ru,
            &state.custom_dict_en,
        )
    } else {
        (
            &dicts.english,
            &dicts.russian,
            &state.custom_dict_en,
            &state.custom_dict_ru,
        )
    };

    // Обычное слово исходного языка пользователь мог перевести намеренно.
    if source_base.contains(&original_norm)
        || list_contains_normalized(source_custom, &original_norm)
    {
        return None;
    }
    if target_base.contains(&translated_norm)
        || list_contains_normalized(target_custom, &translated_norm)
    {
        return None;
    }
    if state
        .declined_words
        .iter()
        .any(|word| word.matches(&original_norm) || word.matches(&translated_norm))
    {
        return None;
    }

    Some((
        original.to_string(),
        translated.to_string(),
        !source_russian,
    ))
}

/// Окно между нажатиями Shift для Double Shift.
const DOUBLE_SHIFT_WINDOW_MS: u64 = 400;

/// Считается ли текущее нажатие Shift вторым в Double Shift.
///
/// Условия отдельной функцией: их легко случайно сломать при правке хука,
/// а проверяются они таблицей тестов.
fn is_double_shift(
    last_press_ms: u64,
    now_ms: u64,
    broke_sequence: bool,
    ctrl_down: bool,
    alt_down: bool,
    meta_down: bool,
) -> bool {
    last_press_ms != 0
        && now_ms.saturating_sub(last_press_ms) <= DOUBLE_SHIFT_WINDOW_MS
        && !broke_sequence
        && !ctrl_down
        && !alt_down
        && !meta_down
}

/// Double Shift: конвертирует последнее набранное слово в другую раскладку.
#[allow(clippy::too_many_arguments)] // состояние хука передаётся целиком, разбиение ухудшит читаемость
fn trigger_double_shift(
    word: &mut String,
    word_russian: bool,
    last_word: &mut Option<String>,
    last_word_russian: &mut bool,
    last_word_followed_by_space: &mut bool,
    shared: &Arc<Mutex<SwitcherState>>,
    suppress_until: &Arc<AtomicU64>,
    app: &tauri::AppHandle,
) {
    let (enabled, exclusions) = {
        let s = lock_switcher(shared);
        (s.enabled, s.exclusions.clone())
    };
    if !enabled {
        return;
    }
    let active_process = get_active_process_name();
    if let Some(active) = active_process.as_deref() {
        if exclusions.iter().any(|ex| exclusion_matches(active, ex)) {
            return;
        }
    }

    let (text, source_russian, has_space) = if !word.is_empty() {
        (std::mem::take(word), word_russian, false)
    } else if let Some(text) = last_word.as_ref() {
        (
            text.clone(),
            *last_word_russian,
            *last_word_followed_by_space,
        )
    } else {
        // Буфера нет (например, после Enter) — пробуем преобразовать выделение.
        // В терминалах Ctrl+C без выделения прерывает команду, поэтому туда не лезем.
        if active_process.as_deref().is_some_and(is_terminal_process) {
            switcher_log("selection: терминал пропущен, Ctrl+C может прервать команду");
            return;
        }
        convert_selected_text(suppress_until);
        return;
    };

    // Минимальной длины здесь нет: Double Shift — ручной триггер,
    // пользователь сам решил перевести даже одиночный символ (`b` -> `и`).
    if text.is_empty() {
        return;
    }

    let converted = convert_layout(&text, !source_russian);
    if converted == text {
        return;
    }

    // Если переведённого слова нет в словарях, предложим запомнить пару.
    // Отклонённые слова сюда уже не попадут (проверка внутри helper'а).
    let suggestion = DICTIONARIES
        .get()
        .and_then(|d| d.as_ref())
        .and_then(|dicts| {
            let s = lock_switcher(shared);
            custom_word_suggestion(&text, &converted, source_russian, dicts, &s)
        });

    let paste_text = if has_space {
        format!("{converted} ")
    } else {
        converted.clone()
    };
    let typed_len = text.chars().count();
    let to_russian = !source_russian;

    // Запоминаем результат: повторный Double Shift вернёт исходный вариант.
    *last_word = Some(converted);
    *last_word_russian = to_russian;
    *last_word_followed_by_space = has_space;

    let my_suppress = suppress_for(suppress_until, 400);
    let suppress_worker = Arc::clone(suppress_until);
    let app_worker = app.clone();
    std::thread::spawn(move || {
        let applied = replace_word(typed_len, &paste_text, has_space, to_russian);
        if !applied {
            notify_clipboard_failure(&app_worker);
        } else if let Some((original, translated, to_russian)) = suggestion {
            use tauri::Emitter;
            let _ = app_worker.emit(
                "switcher-suggest-custom-word",
                serde_json::json!({
                    "original": original,
                    "translated": translated,
                    "to_russian": to_russian,
                }),
            );
        }
        end_suppression(&suppress_worker, my_suppress, if applied { 150 } else { 0 });
    });
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Продлевает окно подавления и возвращает собственный дедлайн.
///
/// `suppress_until` читается из хука, а пишется из нескольких фоновых потоков.
/// Прямой `store` мог укоротить окно, выставленное более длинной операцией
/// (конвертация выделения держит 1,5 с): хук успевал принять нашу же
/// инъекцию за ввод пользователя и портил буфер слова.
fn suppress_for(until: &AtomicU64, ms: u64) -> u64 {
    let deadline = now_ms().saturating_add(ms);
    until.fetch_max(deadline, Ordering::SeqCst);
    deadline
}

/// Завершает «своё» окно подавления: `tail_ms` от текущего момента, 0 — снять.
///
/// Запись выполняется, только если дедлайн всё ещё наш: иначе его уже продлила
/// более новая операция, и обнуление открыло бы хук для её инъекций.
fn end_suppression(until: &AtomicU64, mine: u64, tail_ms: u64) {
    let target = if tail_ms == 0 {
        0
    } else {
        now_ms().saturating_add(tail_ms)
    };
    let _ = until.compare_exchange(mine, target, Ordering::SeqCst, Ordering::SeqCst);
}

/// Слово, которое только что было автоматически исправлено.
/// Хранится недолго: если пользователь сразу отменил правку двойным
/// Backspace, ему предлагается добавить слово в исключения.
struct PendingCorrection {
    typed: String,
    at_ms: u64,
}

static LAST_CORRECTION: OnceLock<Mutex<Option<PendingCorrection>>> = OnceLock::new();

fn last_correction() -> std::sync::MutexGuard<'static, Option<PendingCorrection>> {
    let slot = LAST_CORRECTION.get_or_init(|| Mutex::new(None));
    match slot.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn remember_correction(typed: String) {
    *last_correction() = Some(PendingCorrection {
        typed,
        at_ms: now_ms(),
    });
}

fn clear_correction() {
    *last_correction() = None;
}

/// Забирает недавнее исправление (не старше 2,5 с). Повторно не отдаётся.
fn take_recent_correction() -> Option<String> {
    let mut slot = last_correction();
    match slot.as_ref() {
        Some(pending) if now_ms().saturating_sub(pending.at_ms) <= 2_500 => {
            slot.take().map(|pending| pending.typed)
        }
        Some(_) => {
            *slot = None;
            None
        }
        None => None,
    }
}

/// Предлагает пользователю добавить неверно исправленное слово в исключения.
fn suggest_word_exclusion(app: &tauri::AppHandle) {
    use tauri::Emitter;

    if let Some(word) = take_recent_correction() {
        let _ = app.emit("switcher-suggest-exclusion", word);
    }
}

/// Сообщает пользователю, что слово не удалось исправить.
/// Не чаще одного раза в минуту, чтобы не спамить тостами.
fn notify_clipboard_failure(app: &tauri::AppHandle) {
    use tauri::Emitter;

    static LAST_WARNING_MS: AtomicU64 = AtomicU64::new(0);

    let now = now_ms();
    if now.saturating_sub(LAST_WARNING_MS.load(Ordering::SeqCst)) < 60_000 {
        return;
    }
    LAST_WARNING_MS.store(now, Ordering::SeqCst);

    let _ = app.emit(
        "switcher-error",
        "Не удалось получить доступ к буферу обмена — исправление слова пропущено.".to_string(),
    );
}

/// Найденное исправление раскладки.
struct Correction {
    typed_len: usize,
    corrected: String,
    to_russian: bool,
}

pub(crate) fn normalize_for_lookup(word: &str) -> String {
    // «ё» и «е» считаем одной буквой при проверке по словарю.
    word.trim().to_lowercase().replace('ё', "е")
}

fn is_cyrillic_word(word: &str) -> bool {
    !word.is_empty()
        && word
            .chars()
            .all(|c| matches!(c, 'а'..='я' | 'ё' | 'А'..='Я' | 'Ё'))
}

/// Знаки, которые в английской раскладке могут оказаться частью слова:
/// в ЙЦУКЕН на тех же клавишах стоят буквы или другие знаки
/// (`.` → `ю`, `,` → `б`, `&` → `?`, `@` → `"` и т.д.).
/// Пока такой символ не встретился, буфер слова не очищается, поэтому
/// `.,rf` и `ghbdtn&` доживают до автозамены или Double Shift.
const LATIN_KEYBOARD_PUNCTUATION: [char; 27] = [
    '[', ']', ';', '\'', ',', '.', '`', '/', '&', '?', '@', '#', '$', '^', '*', '(', ')', '_', '+',
    '{', '}', '|', '<', '>', '~', ':', '"',
];

fn is_latin_word(word: &str) -> bool {
    !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphabetic() || LATIN_KEYBOARD_PUNCTUATION.contains(&c))
}

/// Слово набрано не в той раскладке, если его нет в словаре текущего языка,
/// но его «перевод» по клавишам есть в словаре противоположного языка.
fn detect_layout_mistake(
    word: &str,
    current_is_russian: bool,
    dicts: &Dictionaries,
    custom_ru: &[String],
    custom_en: &[String],
) -> Option<Correction> {
    let word = word.trim();
    if word.is_empty() {
        return None;
    }

    if current_is_russian {
        if !is_cyrillic_word(word) {
            return None;
        }
    } else if !is_latin_word(word) {
        return None;
    }

    let normalized = normalize_for_lookup(word);
    let (current, opposite, custom_current, custom_opposite) = if current_is_russian {
        (&dicts.russian, &dicts.english, custom_ru, custom_en)
    } else {
        (&dicts.english, &dicts.russian, custom_en, custom_ru)
    };

    // Слово есть в текущем словаре (базовом или пользовательском) — не трогаем.
    // Исключение — короткие латинские слова (1–2 буквы): в английском списке
    // это мусорные токены вроде «f» и «ns», из-за которых «а ты кто» в чужой
    // раскладке превращалось в «f ns кто». Для них решает русский словарь.
    let known_in_current =
        current.contains(&normalized) || list_contains_normalized(custom_current, &normalized);
    let latin_short = !current_is_russian
        && word.chars().count() <= 2
        && !list_contains_normalized(custom_current, &normalized)
        && !is_real_english_short_word(&normalized);
    if known_in_current && !latin_short {
        return None;
    }

    let corrected = convert_layout(word, !current_is_russian);
    if corrected == word {
        return None;
    }
    let corrected_normalized = normalize_for_lookup(&corrected);
    // В начале или конце слова могут остаться знаки, которые в целевой
    // раскладке так и остались знаками («ghbdtn&» → «привет?»). Словарь
    // проверяем без них, иначе такое слово никогда не исправляется.
    let corrected_lookup = corrected_normalized
        .trim_matches(|c: char| !c.is_alphabetic())
        .to_string();
    let known_in_opposite = !corrected_lookup.is_empty()
        && (opposite.contains(&corrected_lookup)
            || list_contains_normalized(custom_opposite, &corrected_lookup));
    if !known_in_opposite {
        return None;
    }

    // Короткое русское слово, которого нет в русском словаре, — обычно
    // недописанное слово или обрывок после удаления буквы. Английский список
    // содержит мусорные токены («tu», «u», «t»), из-за которых «ег»
    // превращалось в «tu» и раскладка уходила в английскую. Поэтому
    // короткие слова RU→EN меняем только на настоящие английские слова.
    if current_is_russian && word.chars().count() <= 2 {
        let real_two_letter_english = word.chars().count() == 2
            && (REAL_ENGLISH_SHORT_WORDS.contains(&corrected_normalized.as_str())
                || list_contains_normalized(custom_opposite, &corrected_normalized));
        if !real_two_letter_english {
            return None;
        }
    }

    Some(Correction {
        typed_len: word.chars().count(),
        corrected,
        to_russian: !current_is_russian,
    })
}

/// Настоящие короткие английские слова. Английский список (google-10000)
/// содержит много мусорных токенов из одной-двух букв («f», «ns», «tu», «u»),
/// поэтому короткие слова проверяются по этому списку: настоящие английские
/// слова не ломаются при EN→RU, а RU→EN-автозамена коротких слов разрешена
/// только для них.
const REAL_ENGLISH_SHORT_WORDS: &[&str] = &[
    "a", "i", "am", "an", "as", "at", "be", "by", "do", "go", "ha", "he", "hi", "if", "in", "is",
    "it", "me", "my", "no", "of", "oh", "ok", "on", "or", "so", "to", "up", "us", "we", "ye", "yo",
    "vs", "er",
];

/// Настоящие короткие английские слова, которые случайно совпадают с русскими
/// при переводе по клавишам («vs» → «мы», «er» → «ук», «ye» → «ну»).
/// Их автозамена не трогает: иначе обычный английский текст ломается.
fn is_real_english_short_word(word: &str) -> bool {
    REAL_ENGLISH_SHORT_WORDS.contains(&word)
}

/// Минимальная длина слова для предсказания раскладки по ходу ввода.
const LIVE_MIN_CHARS: usize = 3;

/// Предсказание раскладки по ходу ввода (как в Caramba): набранное слово
/// ещё не закончено, но уже не является началом ни одного слова текущего
/// языка, а его перевод по клавишам — начало слова другого языка.
/// Например, `ghbd` → `прив`.
fn detect_live_layout_mistake(
    word: &str,
    current_is_russian: bool,
    dicts: &Dictionaries,
    custom_ru: &[String],
    custom_en: &[String],
    word_exclusions: &[String],
) -> Option<Correction> {
    let word = word.trim();
    let typed_len = word.chars().count();
    if typed_len < LIVE_MIN_CHARS {
        return None;
    }
    // Предсказание работает только по буквам: знаки пунктуации в буфере
    // могут быть буквами другой раскладки, и здесь это только мешает.
    let letters_only = if current_is_russian {
        is_cyrillic_word(word)
    } else {
        is_latin_word(word) && word.chars().all(|c| c.is_ascii_alphabetic())
    };
    if !letters_only {
        return None;
    }

    let normalized = normalize_for_lookup(word);
    let opposite_is_russian = !current_is_russian;
    let (custom_current, custom_opposite) = if current_is_russian {
        (custom_ru, custom_en)
    } else {
        (custom_en, custom_ru)
    };
    let is_prefix_of = |list: &[String], prefix: &str| {
        list.iter()
            .any(|item| normalize_for_lookup(item).starts_with(prefix))
    };

    // Набранное — начало слова текущего языка, пользовательского словаря
    // или слова-исключения: не вмешиваемся.
    if dicts.has_prefix(current_is_russian, &normalized)
        || is_prefix_of(custom_current, &normalized)
        || is_prefix_of(word_exclusions, &normalized)
    {
        return None;
    }

    let corrected = convert_layout(word, opposite_is_russian);
    if corrected == word {
        return None;
    }
    let corrected_normalized = normalize_for_lookup(&corrected);
    if corrected_normalized.is_empty() {
        return None;
    }
    // Перевод должен быть началом слова другого языка.
    let known_in_opposite = dicts.has_prefix(opposite_is_russian, &corrected_normalized)
        || is_prefix_of(custom_opposite, &corrected_normalized);
    if !known_in_opposite {
        return None;
    }

    Some(Correction {
        typed_len,
        corrected,
        to_russian: opposite_is_russian,
    })
}

/// Перевод слова по позициям клавиш: `ghbdtn` -> `привет` и обратно.
fn convert_layout(word: &str, to_russian: bool) -> String {
    if to_russian {
        word.chars()
            .map(|c| en_char_to_ru(c).unwrap_or(c))
            .collect()
    } else {
        word.chars()
            .map(|c| ru_char_to_en(c).unwrap_or(c))
            .collect()
    }
}

fn en_char_to_ru(c: char) -> Option<char> {
    // Буквы и знаки, которые не меняются от Shift: регистр сохраняем.
    let lower = c.to_ascii_lowercase();
    let letter = match lower {
        'q' => 'й',
        'w' => 'ц',
        'e' => 'у',
        'r' => 'к',
        't' => 'е',
        'y' => 'н',
        'u' => 'г',
        'i' => 'ш',
        'o' => 'щ',
        'p' => 'з',
        '[' => 'х',
        ']' => 'ъ',
        'a' => 'ф',
        's' => 'ы',
        'd' => 'в',
        'f' => 'а',
        'g' => 'п',
        'h' => 'р',
        'j' => 'о',
        'k' => 'л',
        'l' => 'д',
        ';' => 'ж',
        '\'' => 'э',
        'z' => 'я',
        'x' => 'ч',
        'c' => 'с',
        'v' => 'м',
        'b' => 'и',
        'n' => 'т',
        'm' => 'ь',
        ',' => 'б',
        '.' => 'ю',
        '`' => 'ё',
        _ => ' ',
    };
    if letter != ' ' {
        return Some(if c.is_ascii_uppercase() {
            letter.to_uppercase().next().unwrap_or(letter)
        } else {
            letter
        });
    }

    // Shift-варианты тех же клавиш: в ЙЦУКЕН они дают другие буквы или знаки.
    let mapped = match c {
        '{' => 'Х',
        '}' => 'Ъ',
        ':' => 'Ж',
        '"' => 'Э',
        '<' => 'Б',
        '>' => 'Ю',
        '~' => 'Ё',
        '@' => '"',
        '#' => '№',
        '$' => ';',
        '^' => ':',
        '&' => '?',
        '/' => '.',
        '?' => ',',
        '|' => '/',
        _ => return None,
    };
    Some(mapped)
}

fn ru_char_to_en(c: char) -> Option<char> {
    let lower = c.to_lowercase().next().unwrap_or(c);
    let letter = match lower {
        'й' => 'q',
        'ц' => 'w',
        'у' => 'e',
        'к' => 'r',
        'е' => 't',
        'н' => 'y',
        'г' => 'u',
        'ш' => 'i',
        'щ' => 'o',
        'з' => 'p',
        'х' => '[',
        'ъ' => ']',
        'ф' => 'a',
        'ы' => 's',
        'в' => 'd',
        'а' => 'f',
        'п' => 'g',
        'р' => 'h',
        'о' => 'j',
        'л' => 'k',
        'д' => 'l',
        'ж' => ';',
        'э' => '\'',
        'я' => 'z',
        'ч' => 'x',
        'с' => 'c',
        'м' => 'v',
        'и' => 'b',
        'т' => 'n',
        'ь' => 'm',
        'б' => ',',
        'ю' => '.',
        'ё' => '`',
        _ => ' ',
    };
    if letter != ' ' {
        if c.is_uppercase() {
            // Shift для этих букв даёт знак, а не заглавную: Х → `{`, Б → `<`.
            return Some(match lower {
                'х' => '{',
                'ъ' => '}',
                'ж' => ':',
                'э' => '"',
                'б' => '<',
                'ю' => '>',
                'ё' => '~',
                _ => letter.to_ascii_uppercase(),
            });
        }
        return Some(letter);
    }

    // Знаки, которые в ЙЦУКЕН стоят на Shift-клавишах.
    let mapped = match c {
        '№' => '#',
        ';' => '$',
        ':' => '^',
        '?' => '&',
        '"' => '@',
        '/' => '|',
        '.' => '/',
        ',' => '?',
        _ => return None,
    };
    Some(mapped)
}

/// Физическая клавиша rdev -> символ с учётом активной раскладки.
/// Возвращает None для цифр без Shift, клавиш без текста и служебных клавиш.
fn key_to_char(key: rdev::Key, shift: bool, caps_lock: bool, russian: bool) -> Option<char> {
    use rdev::Key;

    // Буквы: физическая клавиша -> строчная латинская.
    let letter = match key {
        Key::KeyQ => Some('q'),
        Key::KeyW => Some('w'),
        Key::KeyE => Some('e'),
        Key::KeyR => Some('r'),
        Key::KeyT => Some('t'),
        Key::KeyY => Some('y'),
        Key::KeyU => Some('u'),
        Key::KeyI => Some('i'),
        Key::KeyO => Some('o'),
        Key::KeyP => Some('p'),
        Key::KeyA => Some('a'),
        Key::KeyS => Some('s'),
        Key::KeyD => Some('d'),
        Key::KeyF => Some('f'),
        Key::KeyG => Some('g'),
        Key::KeyH => Some('h'),
        Key::KeyJ => Some('j'),
        Key::KeyK => Some('k'),
        Key::KeyL => Some('l'),
        Key::KeyZ => Some('z'),
        Key::KeyX => Some('x'),
        Key::KeyC => Some('c'),
        Key::KeyV => Some('v'),
        Key::KeyB => Some('b'),
        Key::KeyN => Some('n'),
        Key::KeyM => Some('m'),
        _ => None,
    };

    // US QWERTY: (без Shift, со Shift). None — клавиша не даёт символа слова.
    let en = if let Some(lower) = letter {
        // CapsLock влияет только на буквы.
        if shift ^ caps_lock {
            lower.to_ascii_uppercase()
        } else {
            lower
        }
    } else {
        let (plain, shifted) = match key {
            Key::LeftBracket => (Some('['), Some('{')),
            Key::RightBracket => (Some(']'), Some('}')),
            Key::SemiColon => (Some(';'), Some(':')),
            Key::Quote => (Some('\''), Some('"')),
            Key::Comma => (Some(','), Some('<')),
            Key::Dot => (Some('.'), Some('>')),
            Key::BackQuote => (Some('`'), Some('~')),
            Key::Slash => (Some('/'), Some('?')),
            Key::BackSlash => (None, Some('|')),
            // Цифры слово разрывают, но их Shift-варианты — реальные символы.
            Key::Num2 => (None, Some('@')),
            Key::Num3 => (None, Some('#')),
            Key::Num4 => (None, Some('$')),
            Key::Num6 => (None, Some('^')),
            Key::Num7 => (None, Some('&')),
            Key::Num8 => (None, Some('*')),
            Key::Num9 => (None, Some('(')),
            Key::Num0 => (None, Some(')')),
            Key::Minus => (None, Some('_')),
            Key::Equal => (None, Some('+')),
            _ => (None, None),
        };
        (if shift { shifted } else { plain })?
    };

    // Переводим по физической позиции клавиши в текущую раскладку.
    let ch = if russian {
        en_char_to_ru(en).unwrap_or(en)
    } else {
        en
    };

    // Буквы всегда часть слова. В английской раскладке к ним добавляются
    // знаки, которые в ЙЦУКЕН стоят на тех же клавишах (`.,rf` → `юбка`,
    // `ghbdtn&` → `привет?`). В русской раскладке знак — настоящий
    // разделитель, поэтому его в слово не пускаем.
    let keep = ch.is_alphabetic() || (!russian && LATIN_KEYBOARD_PUNCTUATION.contains(&ch));
    if keep {
        Some(ch)
    } else {
        None
    }
}

/// Поток foreground-окна и поток, чья раскладка определяет вводимые символы.
///
/// В обычных Win32-приложениях это один и тот же поток. В WebView2/Electron/CEF
/// (Ollama, Tauri, VS Code и т.п.) текст набирается в отдельном процессе
/// браузерного движка: у окна приложения раскладка может быть «своя», а
/// клавиатурный фокус принадлежит другому потоку. Раскладку нужно спрашивать
/// у потока, который владеет окном с фокусом, — именно он превращает нажатия
/// в символы.
#[cfg(windows)]
fn foreground_layout_threads() -> Option<(u32, u32)> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId, GUITHREADINFO,
    };

    // SAFETY: GetForegroundWindow/GetGUIThreadInfo только читают состояние
    // рабочего стола; `info` инициализирован cbSize и живёт на стеке.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return None;
        }
        let host_tid = GetWindowThreadProcessId(hwnd, None);
        if host_tid == 0 {
            return None;
        }

        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(host_tid, &mut info).is_ok() && !info.hwndFocus.is_invalid() {
            let focus_tid = GetWindowThreadProcessId(info.hwndFocus, None);
            if focus_tid != 0 {
                return Some((host_tid, focus_tid));
            }
        }

        Some((host_tid, host_tid))
    }
}

#[cfg(windows)]
fn layout_is_russian(thread_id: u32) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayout;

    // SAFETY: GetKeyboardLayout — чистый геттер по идентификатору потока,
    // указателей не принимает и владения ресурсом не требует.
    unsafe {
        let hkl = GetKeyboardLayout(thread_id);
        // Младшее слово HKL — идентификатор языка; 0x0419 — ru-RU.
        ((hkl.0 as usize) & 0xFFFF) == 0x0419
    }
}

#[cfg(windows)]
fn active_layout_is_russian() -> bool {
    foreground_layout_threads().is_some_and(|(_, input_tid)| layout_is_russian(input_tid))
}

#[cfg(not(windows))]
fn active_layout_is_russian() -> bool {
    false
}

/// Раскладки потоков для лога: видно, расходятся ли «раскладка окна»
/// и «раскладка потока ввода» (типично для WebView2-приложений).
#[cfg(windows)]
fn layout_diagnostics() -> String {
    match foreground_layout_threads() {
        Some((host_tid, input_tid)) => format!(
            "host_tid={host_tid} host_ru={} input_tid={input_tid} input_ru={}",
            layout_is_russian(host_tid),
            layout_is_russian(input_tid)
        ),
        None => "foreground=<none>".to_string(),
    }
}

#[cfg(not(windows))]
fn layout_diagnostics() -> String {
    String::new()
}

/// Переключает раскладку активного окна без «слепого» тумблера.
#[cfg(windows)]
fn ensure_keyboard_layout(to_russian: bool) {
    use windows::core::w;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::{LoadKeyboardLayoutW, KLF_ACTIVATE};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, PostMessageW, WM_INPUTLANGCHANGEREQUEST,
    };

    if active_layout_is_russian() == to_russian {
        return;
    }

    let layout_id = if to_russian {
        w!("00000419")
    } else {
        w!("00000409")
    };
    // SAFETY: `layout_id` — статическая строка нужной длины; HKL принадлежит
    // системе (освобождать его нельзя), PostMessageW не блокирует поток.
    unsafe {
        if let Ok(hkl) = LoadKeyboardLayoutW(layout_id, KLF_ACTIVATE) {
            let hwnd = GetForegroundWindow();
            if !hwnd.is_invalid()
                && PostMessageW(
                    hwnd,
                    WM_INPUTLANGCHANGEREQUEST,
                    WPARAM(0),
                    LPARAM(hkl.0 as isize),
                )
                .is_ok()
            {
                std::thread::sleep(Duration::from_millis(60));
                if active_layout_is_russian() == to_russian {
                    return;
                }
            }
        }
    }

    // Фолбэк — системное сочетание Alt + Shift.
    simulate_layout_switch();
}

#[cfg(not(windows))]
fn ensure_keyboard_layout(_to_russian: bool) {}

/// Содержимое буфера обмена до подмены (нужно, чтобы вернуть его обратно).
#[cfg(windows)]
#[derive(Clone)]
struct SavedClipboard {
    /// Прежнее содержимое буфера; `Unavailable` — прочитать не удалось.
    previous: win_clipboard::ReadOutcome,
    /// Поколение буфера на момент, когда мы забрали его под себя.
    generation: u64,
    /// Наш текст, который мы положили в буфер; `None` — ещё не положили.
    ours: Option<String>,
}

/// Номер последней записи в буфер обмена.
///
/// При быстрой печати правки идут вплотную: поток предыдущей правки просыпается
/// через 250 мс и возвращает старый текст, затирая содержимое следующей правки.
/// Поколение позволяет восстановлению понять, что буфер уже принадлежит более
/// новой операции, и не трогать его.
#[cfg(windows)]
static CLIPBOARD_GENERATION: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
impl SavedClipboard {
    /// Забирает буфер под себя и запоминает поколение.
    fn claim(previous: win_clipboard::ReadOutcome) -> Self {
        Self {
            previous,
            generation: CLIPBOARD_GENERATION.fetch_add(1, Ordering::SeqCst) + 1,
            ours: None,
        }
    }
}

/// Кладёт текст в буфер обмена и возвращает прежнее содержимое.
/// `None` — буфер занят другим приложением или недоступен.
#[cfg(windows)]
fn clipboard_put(text: &str) -> Option<SavedClipboard> {
    let previous = win_clipboard::read_text();
    if !win_clipboard::set_text(text) {
        switcher_log("clipboard: не удалось положить исправленный текст");
        return None;
    }
    let mut saved = SavedClipboard::claim(previous);
    saved.ours = Some(text.to_string());
    Some(saved)
}

/// Что делать с буфером после вставки исправленного слова.
#[cfg(windows)]
#[derive(Debug, PartialEq, Eq)]
enum RestoreAction {
    /// Вернуть прежний текст.
    Put(String),
    /// Буфер был доказанно пуст — очистить, чтобы наше слово не осталось в нём.
    Clear,
    /// Содержимое неизвестно или это не текст: не трогать, иначе потеряем данные.
    Leave,
}

/// Таблица решений восстановления буфера, отдельно от WinAPI.
#[cfg(windows)]
fn restore_action(previous: &win_clipboard::ReadOutcome) -> RestoreAction {
    match previous {
        // Обычный путь: возвращаем то, что прочитали до подмены.
        win_clipboard::ReadOutcome::Text(text) => RestoreAction::Put(text.clone()),
        // Буфер был точно пуст (ни одного формата или пустой текст) — возвращаем
        // его в пустое состояние, иначе наше слово останется в нём навсегда.
        win_clipboard::ReadOutcome::Empty => RestoreAction::Clear,
        // Содержимое неизвестно или это не текст: буфер был занят, в нём лежала
        // картинка/файлы либо GlobalSize вернул 0 (транзитное состояние
        // Windows). Стирать неизвестное нельзя: восстановить его мы не сможем.
        win_clipboard::ReadOutcome::Unavailable => RestoreAction::Leave,
    }
}

/// Восстановление допустимо, только если буфер с тех пор никто не занимал.
#[cfg(windows)]
fn restore_is_current(saved_generation: u64, current_generation: u64) -> bool {
    saved_generation == current_generation
}

/// В буфере всё ещё наш текст — только тогда можно вернуть прежнее содержимое.
/// Если буфер заняло другое приложение, там лежит его копия: её нельзя стирать.
#[cfg(windows)]
fn restore_keeps_ours(ours: Option<&str>, current: &win_clipboard::ReadOutcome) -> bool {
    match (ours, current) {
        (None, _) => true,
        (Some(expected), win_clipboard::ReadOutcome::Text(text)) => text == expected,
        (Some(_), _) => false,
    }
}

/// В буфере лежит ровно `expected`.
#[cfg(windows)]
fn clipboard_still_holds(expected: &str) -> bool {
    restore_keeps_ours(Some(expected), &win_clipboard::read_text())
}

/// Возвращает прежнее содержимое буфера с задержкой: приложению нужно
/// успеть прочитать вставленный текст.
#[cfg(windows)]
fn restore_clipboard(saved: SavedClipboard) {
    std::thread::spawn(move || {
        // Задержка должна покрывать медленное приложение: если вернуть прежний
        // текст раньше, чем оно прочитает буфер, Shift+Insert вставит старую
        // копию — посторонний текст вместо исправленного слова.
        std::thread::sleep(Duration::from_millis(800));
        // Пока шла задержка, буфер мог занять более новый поток правки:
        // возврат старого текста испортил бы его вставку.
        if !restore_is_current(
            saved.generation,
            CLIPBOARD_GENERATION.load(Ordering::SeqCst),
        ) {
            return;
        }
        if !restore_keeps_ours(saved.ours.as_deref(), &win_clipboard::read_text()) {
            switcher_log(
                "clipboard: буфер перехвачен другим приложением, прежний текст не возвращаем",
            );
            return;
        }
        match restore_action(&saved.previous) {
            RestoreAction::Put(text) => {
                if !win_clipboard::set_text(&text) {
                    switcher_log("clipboard: не удалось восстановить прежний текст");
                }
            }
            RestoreAction::Clear => {
                if !win_clipboard::clear() {
                    switcher_log("clipboard: не удалось очистить буфер");
                }
            }
            RestoreAction::Leave => {
                switcher_log("clipboard: прежнее содержимое не прочитано, буфер не трогаем");
            }
        }
    });
}

/// Модификатор для работы с буфером обмена через Insert.
#[cfg(windows)]
#[derive(Clone, Copy)]
enum HotkeyModifier {
    /// Ctrl+Insert — копирование выделения.
    Control,
    /// Shift+Insert — вставка.
    Shift,
}

#[cfg(windows)]
const VK_SHIFT_KEY: i32 = 0x10;
#[cfg(windows)]
const VK_CONTROL_KEY: i32 = 0x11;
/// VK_INSERT — общая клавиша для копирования и вставки.
#[cfg(windows)]
const VK_INSERT: u32 = 0x2D;
/// VK_C — только запасной вариант копирования.
#[cfg(windows)]
const VK_COPY_FALLBACK: u32 = 0x43;

/// Клавиша зажата прямо сейчас.
///
/// `GetAsyncKeyState` видит и физическое удержание, и нашу инжекцию.
/// Различать нужно из-за Double Shift: второй Shift остаётся в руках
/// пользователя, пока работает поток конвертации, и лишний `Release`
/// сломал бы регистр последующего ввода.
#[cfg(windows)]
fn key_is_held(vk: i32) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

    // SAFETY: GetAsyncKeyState только читает состояние клавиатуры.
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

/// Отправляет Ctrl+Insert или Shift+Insert.
///
/// Insert выбран вместо C/V из-за Double Shift: он срабатывает, пока второй
/// Shift ещё физически зажат, а программный keyup удерживаемой клавиши
/// Windows может проигнорировать. С Ctrl это давало Ctrl+Shift+C — в браузерах
/// DevTools. Ctrl+Insert от лишнего Shift в опасное сочетание не превращается,
/// а Shift+Insert зажатый Shift только помогает.
///
/// Модификатор, который уже зажат физически, не пережимается и не отпускается.
#[cfg(windows)]
fn send_hotkey(enigo: &mut enigo::Enigo, modifier: HotkeyModifier, vk: u32, label: &str) -> bool {
    use enigo::{Direction, Key, Keyboard};

    // Alt и Win с Insert дают посторонние команды (Alt+Insert, Win+Insert).
    // Отпускаем только реально зажатые: лишний keyup без keydown — мусорное
    // событие, которое может сбить состояние модификаторов в приложении.
    for (key, vk) in [(Key::Alt, 0x12), (Key::Meta, 0x5B)] {
        if key_is_held(vk) {
            let _ = enigo.key(key, Direction::Release);
        }
    }

    // Второй модификатор только мешает: Ctrl+Shift+Insert — уже не копирование.
    let (modifier_key, modifier_vk, opposite_key, opposite_vk) = match modifier {
        HotkeyModifier::Control => (Key::Control, VK_CONTROL_KEY, Key::Shift, VK_SHIFT_KEY),
        HotkeyModifier::Shift => (Key::Shift, VK_SHIFT_KEY, Key::Control, VK_CONTROL_KEY),
    };
    if key_is_held(opposite_vk) {
        // Для Ctrl+Insert это попытка снять физически зажатый Shift.
        // Windows может её проигнорировать (клавиша реально удерживается),
        // но Ctrl+Shift+Insert безобиден — DevTools он не открывает.
        let _ = enigo.key(opposite_key, Direction::Release);
        std::thread::sleep(Duration::from_millis(20));
    }

    let press_modifier = !key_is_held(modifier_vk);
    let mut ok = true;

    if press_modifier {
        if let Err(err) = enigo.key(modifier_key, Direction::Press) {
            switcher_log(format!("{label}: модификатор не нажался: {err}"));
            ok = false;
        } else {
            // Даём приложению зафиксировать модификатор.
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    if ok {
        if let Err(err) = enigo.key(Key::Other(vk), Direction::Click) {
            switcher_log(format!("{label}: клавиша {vk:#04X} не нажалась: {err}"));
            ok = false;
        }
    }

    if press_modifier {
        // Отпускаем в любом случае, даже если Insert не отправился.
        if let Err(err) = enigo.key(modifier_key, Direction::Release) {
            switcher_log(format!("{label}: модификатор не отпустился: {err}"));
            ok = false;
        }
    }

    ok
}

/// Ждёт, пока приложение положит в буфер скопированный текст (до 700 мс).
///
/// Текст принимается, только если номер буфера изменился после `sequence_before`.
/// Приложение, которое не поняло Ctrl+Insert, оставляет прежнее содержимое,
/// и раньше именно оно уходило в «исправление» — посторонний текст на экране.
#[cfg(windows)]
fn read_clipboard_text(sequence_before: u32) -> Option<String> {
    for _ in 0..35 {
        std::thread::sleep(Duration::from_millis(20));
        if win_clipboard::sequence_number() == sequence_before {
            continue;
        }
        if let Some(text) = win_clipboard::get_text() {
            if !text.trim().is_empty() {
                return Some(text);
            }
        }
    }
    None
}

/// Вставляет через Shift+Insert.
///
/// Shift+Insert понимают Блокнот, браузеры, Проводник, Office, Windows Terminal,
/// cmd/pwsh и VS Code, и он не ломается, если Shift уже зажат (Double Shift).
#[cfg(windows)]
fn paste_clipboard(enigo: &mut enigo::Enigo) -> bool {
    send_hotkey(enigo, HotkeyModifier::Shift, VK_INSERT, "paste")
}

/// Определяет язык выделенного текста: `Some(true)` — русский,
/// `Some(false)` — латиница, `None` — смешанный/без букв.
fn detect_text_language(text: &str) -> Option<bool> {
    let mut has_cyrillic = false;
    let mut has_latin = false;
    let mut letters = 0usize;

    for c in text.chars().filter(|c| c.is_alphabetic()) {
        letters += 1;
        if matches!(c, 'а'..='я' | 'ё' | 'А'..='Я' | 'Ё') {
            has_cyrillic = true;
        } else if c.is_ascii_alphabetic() {
            has_latin = true;
        } else {
            return None;
        }
        if has_cyrillic && has_latin {
            return None;
        }
    }

    if letters == 0 {
        None
    } else {
        Some(has_cyrillic)
    }
}

/// Терминалы, в которых Ctrl+C без выделения прерывает команду:
/// конвертацию выделения там не запускаем.
fn is_terminal_process(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "windowsterminal.exe"
            | "openconsole.exe"
            | "conhost.exe"
            | "cmd.exe"
            | "powershell.exe"
            | "pwsh.exe"
            | "mintty.exe"
            | "alacritty.exe"
            | "wezterm-gui.exe"
            | "tabby.exe"
            | "hyper.exe"
    )
}

/// Конвертирует выделенный текст: Ctrl+C -> чтение буфера -> Ctrl+V.
///
/// Выделение при вставке заменяется само, поэтому Backspace'ы не нужны.
/// Прежнее содержимое буфера восстанавливается после вставки.
#[cfg(windows)]
fn convert_selection_blocking() -> bool {
    use enigo::{Enigo, Settings};

    // 1. Запоминаем буфер и очищаем его: Ctrl+C должен дать именно выделение,
    //    а не то, что лежало в буфере раньше.
    let original = win_clipboard::read_text();
    if !win_clipboard::clear() {
        switcher_log("selection: не удалось очистить буфер обмена");
        return false;
    }

    let saved = SavedClipboard::claim(original);
    // Номер после очистки: наша вставка или чужое копирование его увеличит.
    // Если номер не изменился, приложение выделение не скопировало.
    let sequence_before = win_clipboard::sequence_number();
    let restore = |saved: &SavedClipboard| restore_clipboard(saved.clone());

    let Ok(mut enigo) = Enigo::new(&Settings::default()) else {
        switcher_log("selection: не удалось создать Enigo");
        restore(&saved);
        return false;
    };

    // 2. Копируем выделение. Сначала Ctrl+Insert: он не превращается
    //    в Ctrl+Shift+C, даже если второй Shift после Double Shift всё ещё
    //    физически зажат — именно это открывало DevTools в браузерах.
    let mut copied = None;
    if send_hotkey(&mut enigo, HotkeyModifier::Control, VK_INSERT, "copy") {
        copied = read_clipboard_text(sequence_before);
    }

    // Запасной вариант для приложений, где Ctrl+Insert не назначен.
    // Ctrl+C безопасен только при отпущенном Shift: иначе снова Ctrl+Shift+C,
    // поэтому при зажатом Shift запасной путь не пробуем.
    if copied.is_none() && !key_is_held(VK_SHIFT_KEY) {
        switcher_log("copy: Ctrl+Insert ничего не скопировал, пробуем Ctrl+C");
        if send_hotkey(
            &mut enigo,
            HotkeyModifier::Control,
            VK_COPY_FALLBACK,
            "copy",
        ) {
            copied = read_clipboard_text(sequence_before);
        }
    }

    let Some(selected) = copied else {
        // Выделения не было — ничего не делаем.
        drop(enigo);
        restore(&saved);
        return false;
    };

    let Some(source_russian) = detect_text_language(&selected) else {
        switcher_log("selection: текст смешанный или без букв, пропускаем");
        drop(enigo);
        restore(&saved);
        return false;
    };

    let converted = convert_layout(&selected, !source_russian);
    if converted == selected {
        drop(enigo);
        restore(&saved);
        return false;
    }

    if !win_clipboard::set_text(&converted) {
        switcher_log("selection: не удалось положить текст в буфер");
        drop(enigo);
        restore(&saved);
        return false;
    }
    // Дальше в буфере лежит преобразованный текст: возврат прежнего
    // содержимого разрешён, только пока в буфере он.
    let tail_saved = SavedClipboard {
        ours: Some(converted.clone()),
        ..saved.clone()
    };

    // 3. Перед вставкой проверяем, что в буфере наш текст: менеджер буфера
    //    мог его заменить, и Shift+Insert вставил бы чужую копию.
    if !clipboard_still_holds(&converted) {
        switcher_log("selection: буфер перехвачен, вставка отменена");
        drop(enigo);
        restore(&tail_saved);
        return false;
    }

    // 4. Вставка поверх выделения заменяет его.
    let pasted = paste_clipboard(&mut enigo);
    drop(enigo);
    restore(&tail_saved);
    pasted
}

#[cfg(not(windows))]
fn convert_selection_blocking() -> bool {
    false
}

/// Запускает конвертацию выделения в фоне, чтобы не блокировать хук.
fn convert_selected_text(suppress_until: &Arc<AtomicU64>) {
    // Копирование и вставка занимают заметно больше времени, чем замена слова,
    // поэтому подавляем события хука с запасом. Внутри есть свои sleep'ы.
    let my_suppress = suppress_for(suppress_until, 1_500);
    let suppress_worker = Arc::clone(suppress_until);
    std::thread::spawn(move || {
        let converted = convert_selection_blocking();
        if !converted {
            switcher_log("selection: выделение не преобразовано");
        }
        // Не оставляем подавление «висеть»: пользователь может печатать сразу.
        end_suppression(
            &suppress_worker,
            my_suppress,
            if converted { 150 } else { 0 },
        );
    });
}

/// Стирает N символов (и, при необходимости, пробел), переключает раскладку
/// и вставляет новый текст через буфер обмена.
///
/// Возвращает `false`, если исправление не применено: буфер обмена занят
/// и текст остался как набран. Ничего не удаляется, пока буфер не готов,
/// чтобы не потерять слово.
#[cfg(windows)]
fn replace_word(
    char_count: usize,
    text: &str,
    delete_trailing_space: bool,
    to_russian: bool,
) -> bool {
    replace_word_inner(char_count, text, delete_trailing_space, to_russian, false)
}

/// Замена слова при предсказании раскладки по ходу ввода: раскладка
/// переключается до Backspace'ов, а паузы короче — пользователь печатает дальше.
#[cfg(windows)]
fn replace_word_live(char_count: usize, text: &str, to_russian: bool) -> bool {
    replace_word_inner(char_count, text, false, to_russian, true)
}

#[cfg(windows)]
fn replace_word_inner(
    char_count: usize,
    text: &str,
    delete_trailing_space: bool,
    to_russian: bool,
    switch_layout_first: bool,
) -> bool {
    use enigo::{Direction, Enigo, Key, Keyboard, Settings};

    // 1. Готовим буфер ДО удаления: если он занят — просто пропускаем правку.
    let Some(saved) = clipboard_put(text) else {
        return false;
    };

    let Ok(mut enigo) = Enigo::new(&Settings::default()) else {
        switcher_log("paste: не удалось создать Enigo");
        restore_clipboard(saved);
        return false;
    };

    if switch_layout_first {
        ensure_keyboard_layout(to_russian);
        std::thread::sleep(Duration::from_millis(10));
    }

    // 2. Удаляем набранное слово (и пробел, который его завершил).
    let deletions = char_count + usize::from(delete_trailing_space);
    for _ in 0..deletions {
        if enigo.key(Key::Backspace, Direction::Click).is_err() {
            switcher_log("paste: Backspace не отправился");
            break;
        }
    }

    if !switch_layout_first {
        ensure_keyboard_layout(to_russian);
        std::thread::sleep(Duration::from_millis(30));
    }

    // 3. Перед вставкой проверяем, что в буфере всё ещё наш текст. Пока шли
    //    Backspace'ы, буфер мог занять другой процесс (менеджер буфера, история
    //    буфера, копирование пользователя) — Shift+Insert вставил бы чужое.
    let ours = clipboard_still_holds(text);
    if !ours {
        switcher_log("paste: буфер перехвачен, вставляем текст напрямую");
    }
    let mut applied = ours && paste_clipboard(&mut enigo);

    // 4. Горячая клавиша не отправилась — вводим текст одним SendInput через
    //    Unicode (enigo 0.3 собирает все события в один батч, это не
    //    посимвольные лаги).
    if !applied {
        switcher_log("paste: Shift+Insert не сработал, вводим текст через enigo.text()");
        match enigo.text(text) {
            Ok(()) => applied = true,
            Err(err) => switcher_log(format!("paste: enigo.text тоже не удался: {err}")),
        }
    }

    drop(enigo);
    restore_clipboard(saved);
    applied
}

#[cfg(not(windows))]
fn replace_word(
    _char_count: usize,
    _text: &str,
    _delete_trailing_space: bool,
    _to_russian: bool,
) -> bool {
    false
}

#[cfg(not(windows))]
fn replace_word_live(_char_count: usize, _text: &str, _to_russian: bool) -> bool {
    false
}

fn parse_english_dictionary(content: &str) -> HashSet<String> {
    content
        .lines()
        .map(|line| line.trim().to_lowercase())
        .filter(|word| !word.is_empty() && word.chars().all(|c| c.is_ascii_alphabetic()))
        .collect()
}

fn parse_russian_dictionary(content: &str) -> HashSet<String> {
    let mut words = HashSet::new();
    for line in content.lines() {
        // Первая строка файла может начинаться с BOM.
        let line = line.trim_start_matches('\u{feff}');
        // Формат файла — «слово частота», поэтому берём только первый токен.
        let Some(raw) = line.split_whitespace().next() else {
            continue;
        };
        let word = raw.to_lowercase().replace('ё', "е");
        if word.is_empty() {
            continue;
        }
        if word.chars().all(|c| matches!(c, 'а'..='я' | 'ё' | '-')) {
            words.insert(word);
        }
    }
    words
}

pub(crate) fn load_dictionaries() -> Result<Dictionaries, String> {
    let english = parse_english_dictionary(ENGLISH_DICT_TEXT);
    let russian = parse_russian_dictionary(RUSSIAN_DICT_TEXT);

    if english.len() < 100 {
        return Err(format!("английский словарь пуст ({} слов)", english.len()));
    }
    if russian.len() < 100 {
        return Err(format!("русский словарь пуст ({} слов)", russian.len()));
    }

    Ok(Dictionaries::from_sets(english, russian))
}

#[cfg(test)]
mod switcher_tests {
    use super::*;
    use crate::hosts::{apply_auto_hosts_block, AUTO_HOSTS_BEGIN, AUTO_HOSTS_END};
    use crate::Config;

    #[test]
    fn converts_english_layout_to_russian() {
        assert_eq!(convert_layout("ghbdtn", true), "привет");
        assert_eq!(convert_layout("rjhjdf", true), "корова");
        assert_eq!(convert_layout("Ghbdtn", true), "Привет");
        // Знаки препинания на буквенных клавишах: `.,rf` → `юбка`.
        assert_eq!(convert_layout(".,rf", true), "юбка");
        assert_eq!(convert_layout("юбка", false), ".,rf");
    }

    #[test]
    fn keeps_punctuation_keys_in_word_buffer() {
        use rdev::Key;

        // Английская раскладка: это пунктуация, но она может быть буквами ЙЦУКЕН.
        assert_eq!(key_to_char(Key::Dot, false, false, false), Some('.'));
        assert_eq!(key_to_char(Key::Comma, false, false, false), Some(','));
        assert_eq!(key_to_char(Key::SemiColon, false, false, false), Some(';'));
        // Русская раскладка: те же клавиши уже дают буквы.
        assert_eq!(key_to_char(Key::Dot, false, false, true), Some('ю'));
        assert_eq!(key_to_char(Key::Comma, false, false, true), Some('б'));
        // Shift-варианты цифровых клавиш — настоящие символы слова.
        assert_eq!(key_to_char(Key::Num2, true, false, false), Some('@'));
        assert_eq!(key_to_char(Key::Num7, true, false, false), Some('&'));
        // В русской раскладке это уже настоящие знаки-разделители.
        assert_eq!(key_to_char(Key::Num2, true, false, true), None);
        assert_eq!(key_to_char(Key::Num7, true, false, true), None);
        // Shift на знаковых клавишах.
        assert_eq!(key_to_char(Key::LeftBracket, true, false, false), Some('{'));
        assert_eq!(key_to_char(Key::LeftBracket, true, false, true), Some('Х'));
        assert_eq!(key_to_char(Key::Slash, true, false, false), Some('?'));
        // Цифры без Shift и прочие служебные клавиши слово разрывают.
        assert_eq!(key_to_char(Key::Num1, false, false, false), None);
        assert_eq!(key_to_char(Key::Num5, false, false, true), None);
        assert_eq!(key_to_char(Key::BackSlash, false, false, false), None);
    }

    #[test]
    fn converts_special_characters() {
        // Пары из карты соответствия QWERTY <-> ЙЦУКЕН.
        assert_eq!(convert_layout("ghbdtn&", true), "привет?");
        assert_eq!(convert_layout("ghbdtn@", true), "привет\"");
        assert_eq!(convert_layout("привет\"", false), "ghbdtn@");
        assert_eq!(convert_layout("привет?", false), "ghbdtn&");

        for (en, ru) in [
            ("#", "№"),
            ("$", ";"),
            ("^", ":"),
            (":", "Ж"),
            ("<", "Б"),
            (">", "Ю"),
            ("~", "Ё"),
            ("{", "Х"),
            ("}", "Ъ"),
            ("|", "/"),
            // Клавиша Slash: `.` в ЙЦУКЕН, `/` — без Shift в QWERTY.
            ("/", "."),
            ("?", ","),
        ] {
            assert_eq!(convert_layout(en, true), ru, "EN->RU: {en}");
            assert_eq!(convert_layout(ru, false), en, "RU->EN: {ru}");
        }
        // Повторный Double Shift возвращает исходный текст.
        assert_eq!(
            convert_layout(&convert_layout("ghbdtn&", true), false),
            "ghbdtn&"
        );
        assert_eq!(
            convert_layout(&convert_layout("ghbdtn/", true), false),
            "ghbdtn/"
        );
    }

    #[test]
    fn detects_word_with_target_punctuation() {
        let dicts = load_dictionaries().expect("embedded dictionaries");

        // «привет?» в английской раскладке: Shift+7 даёт `&`.
        let fix =
            detect_layout_mistake("ghbdtn&", false, &dicts, &[], &[]).expect("ghbdtn& -> привет?");
        assert_eq!(fix.corrected, "привет?");
        assert!(fix.to_russian);
        assert_eq!(fix.typed_len, 7);

        // «привет,» в английской раскладке: Shift+/ (клавиша «.») даёт `?`.
        let fix =
            detect_layout_mistake("ghbdtn?", false, &dicts, &[], &[]).expect("ghbdtn? -> привет,");
        assert_eq!(fix.corrected, "привет,");
        assert!(fix.to_russian);

        // Знак без букв словарём не считается.
        assert!(detect_layout_mistake("&", false, &dicts, &[], &[]).is_none());
    }

    #[test]
    fn predicts_layout_while_typing() {
        let dicts = load_dictionaries().expect("embedded dictionaries");

        // «ghbd» в английской раскладке — начало «прив…» («привет»).
        let fix =
            detect_live_layout_mistake("ghbd", false, &dicts, &[], &[], &[]).expect("ghbd -> прив");
        assert_eq!(fix.corrected, "прив");
        assert!(fix.to_russian);
        assert_eq!(fix.typed_len, 4);

        // «rfr» в английской раскладке — «как».
        let fix =
            detect_live_layout_mistake("rfr", false, &dicts, &[], &[], &[]).expect("rfr -> как");
        assert_eq!(fix.corrected, "как");

        // Регистр сохраняется.
        let fix =
            detect_live_layout_mistake("Ghbd", false, &dicts, &[], &[], &[]).expect("Ghbd -> Прив");
        assert_eq!(fix.corrected, "Прив");

        // Слишком короткие обрывки не трогаем.
        assert!(detect_live_layout_mistake("gh", false, &dicts, &[], &[], &[]).is_none());
        // Начало английского слова и готовое слово — не трогаем.
        assert!(detect_live_layout_mistake("hel", false, &dicts, &[], &[], &[]).is_none());
        assert!(detect_live_layout_mistake("hello", false, &dicts, &[], &[], &[]).is_none());
        // Мусор без слова в другом языке — не трогаем.
        assert!(detect_live_layout_mistake("qwe", false, &dicts, &[], &[], &[]).is_none());

        // Русские слова и их начала не трогаем.
        assert!(detect_live_layout_mistake("прив", true, &dicts, &[], &[], &[]).is_none());
        assert!(detect_live_layout_mistake("как", true, &dicts, &[], &[], &[]).is_none());

        // Английское слово, набранное в русской раскладке: «руддщ» → «hello».
        let fix = detect_live_layout_mistake("руддщ", true, &dicts, &[], &[], &[])
            .expect("руддщ -> hello");
        assert_eq!(fix.corrected, "hello");
        assert!(!fix.to_russian);

        // Слово-исключение защищает свои начала.
        let exclusions = vec!["ghbdtn".to_string()];
        assert!(detect_live_layout_mistake("ghbd", false, &dicts, &[], &[], &exclusions).is_none());

        // Пользовательский словарь работает так же, как базовый.
        let small = Dictionaries::from_sets(
            parse_english_dictionary("hello\n"),
            parse_russian_dictionary(""),
        );
        let custom_ru = vec!["привет".to_string()];
        let fix = detect_live_layout_mistake("ghbd", false, &small, &custom_ru, &[], &[])
            .expect("custom привет must allow ghbd");
        assert_eq!(fix.corrected, "прив");
    }

    #[test]
    fn detects_word_with_punctuation_keys() {
        let dicts = Dictionaries::from_sets(
            parse_english_dictionary("hello\nworld\n"),
            parse_russian_dictionary("привет 100\nюбка 50\n"),
        );

        let fix = detect_layout_mistake(".,rf", false, &dicts, &[], &[]).expect("must detect");
        assert_eq!(fix.corrected, "юбка");
        assert!(fix.to_russian);
        assert_eq!(fix.typed_len, 4);
    }

    #[test]
    fn detects_single_character_word() {
        // Односимвольные слова («а», «в», «у», «я») тоже исправляются:
        // длину больше не проверяем, решает словарь противоположного языка.
        let dicts = Dictionaries::from_sets(
            parse_english_dictionary("a\nb\nz\n"),
            parse_russian_dictionary("а 100\nв 90\n"),
        );

        let fix = detect_layout_mistake("f", false, &dicts, &[], &[]).expect("must detect");
        assert_eq!(fix.corrected, "а");
        assert!(fix.to_russian);
        assert_eq!(fix.typed_len, 1);

        // Символ, которого нет в словаре противоположного языка, не трогаем.
        assert!(detect_layout_mistake("q", false, &dicts, &[], &[]).is_none());

        // Слово есть в словаре текущего языка — не трогаем.
        assert!(detect_layout_mistake("а", true, &dicts, &[], &[]).is_none());

        // RU -> EN: односимвольные обрывки не автозаменяем — «я» не должна
        // превращаться в «z» (в английском списке полно мусорных букв).
        assert!(detect_layout_mistake("я", true, &dicts, &[], &[]).is_none());
    }

    #[test]
    fn does_not_fix_short_russian_fragments_to_english_junk() {
        // «его» → удалили «о» → «ег»; в английском списке есть мусорный токен
        // «tu», из-за которого обрывок слова уводил раскладку в английскую.
        let dicts = load_dictionaries().expect("embedded dictionaries");
        for fragment in ["ег", "г", "е", "ш", "ф", "т"] {
            assert!(
                detect_layout_mistake(fragment, true, &dicts, &[], &[]).is_none(),
                "обрывок «{fragment}» не должен автозаменяться"
            );
        }
        // Настоящие английские слова из двух букв, набранные в русской
        // раскладке, по-прежнему исправляются.
        for (typed, expected) in [("ру", "he"), ("шт", "in"), ("фт", "an"), ("тщ", "no")] {
            let fix = detect_layout_mistake(typed, true, &dicts, &[], &[])
                .unwrap_or_else(|| panic!("{typed} -> {expected}"));
            assert_eq!(fix.corrected, expected);
            assert!(!fix.to_russian);
        }
        // Пользовательский словарь важнее: добавленный «tu» разрешает замену.
        let custom_en = vec!["tu".to_string()];
        let fix = detect_layout_mistake("ег", true, &dicts, &[], &custom_en)
            .expect("custom tu must allow ег -> tu");
        assert_eq!(fix.corrected, "tu");
    }

    #[test]
    fn keeps_russian_short_words_with_embedded_dictionaries() {
        // Русские «в», «и», «а», «он» — настоящие слова русского словаря,
        // поэтому при вводе в русской раскладке их не трогаем.
        let dicts = load_dictionaries().expect("embedded dictionaries");
        for word in ["в", "и", "а", "он", "В", "И", "А", "Он"] {
            assert!(
                detect_layout_mistake(word, true, &dicts, &[], &[]).is_none(),
                "русское «{word}» не должно исправляться"
            );
        }

        // Контроль: те же слова, набранные латиницей в EN-раскладке, исправляются.
        let fix = detect_layout_mistake("jy", false, &dicts, &[], &[]).expect("jy -> он");
        assert_eq!(fix.corrected, "он");
        assert!(fix.to_russian);
        assert_eq!(convert_layout("в", false), "d");
        assert_eq!(convert_layout("и", false), "b");
        assert_eq!(convert_layout("а", false), "f");
    }

    #[test]
    fn fixes_short_latin_words_with_embedded_dictionaries() {
        // «а ты кто» в английской раскладке: «f ns rnj» -> «а ты кто».
        // «f» и «ns» есть в английском списке как мусорные токены, но это
        // не причина оставлять фразу наполовину непереведённой.
        let dicts = load_dictionaries().expect("embedded dictionaries");
        let fix = detect_layout_mistake("f", false, &dicts, &[], &[]).expect("f -> а");
        assert_eq!(fix.corrected, "а");
        assert!(fix.to_russian);
        let fix = detect_layout_mistake("ns", false, &dicts, &[], &[]).expect("ns -> ты");
        assert_eq!(fix.corrected, "ты");
        assert!(fix.to_russian);
        let fix = detect_layout_mistake("rnj", false, &dicts, &[], &[]).expect("rnj -> кто");
        assert_eq!(fix.corrected, "кто");

        // Настоящие английские слова и обычные латинские пары не трогаем.
        for word in ["vs", "er", "ye", "is", "on", "it"] {
            assert!(
                detect_layout_mistake(word, false, &dicts, &[], &[]).is_none(),
                "английское «{word}» не должно исправляться"
            );
        }
        // Русские короткие слова в русской раскладке остаются как введены.
        for word in ["а", "ты", "кто", "он"] {
            assert!(detect_layout_mistake(word, true, &dicts, &[], &[]).is_none());
        }
        // Пользовательский словарь важнее: добавленное «f» не трогаем.
        assert!(detect_layout_mistake("f", false, &dicts, &[], &["f".to_string()]).is_none());
    }

    #[test]
    fn converts_russian_layout_to_english() {
        assert_eq!(convert_layout("привет", false), "ghbdtn");
        assert_eq!(convert_layout("Привет", false), "Ghbdtn");
        assert_eq!(convert_layout("ёлка", false), "`krf");
    }

    #[test]
    fn converts_single_character() {
        // Double Shift — ручной триггер, одиночный символ тоже переводим.
        assert_eq!(convert_layout("b", true), "и");
        assert_eq!(convert_layout("и", false), "b");
        assert_eq!(convert_layout("B", true), "И");
    }

    #[test]
    fn parses_russian_dictionary_with_frequencies() {
        let words =
            parse_russian_dictionary("и 999999\r\nпривет 123\r\nёлка 10\r\nnot-latin 1\r\n");
        assert!(words.contains("и"));
        assert!(words.contains("привет"));
        // «ё» нормализуется в «е» для проверки.
        assert!(words.contains("елка"));
        assert!(!words.contains("not-latin"));
    }

    #[test]
    fn embedded_dictionaries_load() {
        // include_str!-словари должны реально парситься, а не быть пустыми.
        let dicts = load_dictionaries().expect("embedded dictionaries");
        assert!(
            dicts.english.len() > 5_000,
            "english: {}",
            dicts.english.len()
        );
        assert!(
            dicts.russian.len() > 50_000,
            "russian: {}",
            dicts.russian.len()
        );
    }

    #[test]
    fn detects_wrong_layout_word() {
        let dicts = Dictionaries::from_sets(
            parse_english_dictionary("hello\nworld\n"),
            parse_russian_dictionary("привет 100\nмир 50\n"),
        );

        let fix = detect_layout_mistake("ghbdtn", false, &dicts, &[], &[]).expect("must detect");
        assert_eq!(fix.corrected, "привет");
        assert!(fix.to_russian);
        assert_eq!(fix.typed_len, 6);

        // Слово есть в текущем словаре — не трогаем.
        assert!(detect_layout_mistake("hello", false, &dicts, &[], &[]).is_none());
        // Нет ни в одном словаре — тоже не трогаем.
        assert!(detect_layout_mistake("zzzzzz", false, &dicts, &[], &[]).is_none());
    }

    #[test]
    fn custom_dictionary_is_used_for_detection_and_suggestion() {
        let dicts = Dictionaries::from_sets(
            parse_english_dictionary("hello\n"),
            parse_russian_dictionary("привет 100\n"),
        );

        // Пара, которой нет в базовых словарях.
        let typed = "rdflhjlbswbkzwbz";
        let translated = convert_layout(typed, true);

        // Если переведённое слово есть в пользовательском словаре RU,
        // набор в EN-раскладке исправляется автоматически.
        let custom_ru = vec![translated.clone()];
        let fix = detect_layout_mistake(typed, false, &dicts, &custom_ru, &[])
            .expect("custom word must be detected");
        assert_eq!(fix.corrected, translated);
        assert!(fix.to_russian);

        // Слово из пользовательского словаря текущего языка не трогаем.
        let custom_en = vec!["zzzzzz".to_string()];
        assert!(detect_layout_mistake("zzzzzz", false, &dicts, &[], &custom_en).is_none());

        let mut state = SwitcherState {
            enabled: true,
            exclusions: Vec::new(),
            word_exclusions: Vec::new(),
            custom_dict_ru: Vec::new(),
            custom_dict_en: Vec::new(),
            declined_words: Vec::new(),
            admin: true,
        };

        let pair_typed = "qwertyuiopasdf";
        let pair_translated = convert_layout(pair_typed, true);
        let suggestion =
            custom_word_suggestion(pair_typed, &pair_translated, false, &dicts, &state)
                .expect("unknown pair should be suggested");
        assert_eq!(suggestion.0, pair_typed);
        assert_eq!(suggestion.1, pair_translated);
        assert!(suggestion.2);

        // После отказа предложение больше не отправляется.
        state.declined_words.push(DeclinedWord {
            original: pair_typed.to_string(),
            translated: Some(pair_translated.clone()),
            to_russian: Some(true),
        });
        assert!(
            custom_word_suggestion(pair_typed, &pair_translated, false, &dicts, &state).is_none()
        );

        // Настоящее слово исходного языка не предлагаем.
        assert!(custom_word_suggestion(
            "hello",
            &convert_layout("hello", true),
            false,
            &dicts,
            &state
        )
        .is_none());
    }

    #[test]
    fn auto_hosts_block_appends_and_replaces() {
        let first = apply_auto_hosts_block(
            "127.0.0.1 localhost\r\n",
            "1.2.3.4 example.com\n5.6.7.8 discord.com\n",
        );
        assert!(first.contains("127.0.0.1 localhost"));
        assert!(first.contains(AUTO_HOSTS_BEGIN));
        assert!(first.contains(AUTO_HOSTS_END));
        assert!(first.contains("1.2.3.4 example.com"));
        assert_eq!(first.matches(AUTO_HOSTS_BEGIN).count(), 1);

        let second = apply_auto_hosts_block(&first, "9.9.9.9 youtube.com\n");
        assert_eq!(second.matches(AUTO_HOSTS_BEGIN).count(), 1);
        assert_eq!(second.matches(AUTO_HOSTS_END).count(), 1);
        assert!(!second.contains("1.2.3.4 example.com"));
        assert!(second.contains("9.9.9.9 youtube.com"));
        assert!(second.contains("127.0.0.1 localhost"));
        // Файл hosts в Windows должен остаться с CRLF.
        assert!(!second.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn auto_hosts_strips_its_own_markers_from_download() {
        let downloaded = format!(
            "{begin}\n1.1.1.1 one.example\n{end}\n2.2.2.2 two.example\n",
            begin = AUTO_HOSTS_BEGIN,
            end = AUTO_HOSTS_END
        );
        let result = apply_auto_hosts_block("", &downloaded);
        assert_eq!(result.matches(AUTO_HOSTS_BEGIN).count(), 1);
        assert_eq!(result.matches(AUTO_HOSTS_END).count(), 1);
        assert!(result.contains("1.1.1.1 one.example"));
        assert!(result.contains("2.2.2.2 two.example"));
    }

    #[test]
    fn reads_old_config_without_switcher_fields() {
        // Конфиг, записанный до появления настроек свитчера.
        let parsed: Config =
            serde_json::from_str(r#"{"root_path":"C:\\zapret","active_version":"v1"}"#)
                .expect("old config must parse");
        assert!(!parsed.switcher_enabled);
        assert!(parsed.switcher_exclusions.is_empty());
        assert!(parsed.switcher_word_exclusions.is_empty());
        assert!(parsed.switcher_custom_dict_ru.is_empty());
        assert!(parsed.switcher_custom_dict_en.is_empty());
        assert!(parsed.switcher_declined_words.is_empty());
    }

    #[test]
    fn detects_selected_text_language() {
        assert_eq!(detect_text_language("ghbdtn"), Some(false));
        assert_eq!(detect_text_language("привет"), Some(true));
        assert_eq!(detect_text_language("Привет, мир!"), Some(true));
        assert_eq!(detect_text_language("hello, world!"), Some(false));
        // Смешанный текст и текст без букв не конвертируем.
        assert_eq!(detect_text_language("привет world"), None);
        assert_eq!(detect_text_language("123 !?"), None);
    }
}

#[cfg(all(test, windows))]
mod clipboard_restore_tests {
    use super::*;
    use crate::clipboard::ReadOutcome;

    #[test]
    fn previous_text_is_restored_verbatim() {
        let previous = ReadOutcome::Text("привет, мир".to_string());
        assert_eq!(
            restore_action(&previous),
            RestoreAction::Put("привет, мир".to_string())
        );
    }

    #[test]
    fn empty_string_is_text_not_cleared_buffer() {
        // Пустая строка — валидный текст: её возвращаем текстом, а не очисткой.
        assert_eq!(
            restore_action(&ReadOutcome::Text(String::new())),
            RestoreAction::Put(String::new())
        );
    }

    #[test]
    fn proven_empty_buffer_is_cleared() {
        // Только доказанная пустота (нет ни одного формата) даёт право чистить.
        assert_eq!(restore_action(&ReadOutcome::Empty), RestoreAction::Clear);
    }

    #[test]
    fn unknown_or_non_text_content_is_never_wiped() {
        // Картинка/файлы/GlobalSize = 0: неизвестное не стираем.
        assert_eq!(
            restore_action(&ReadOutcome::Unavailable),
            RestoreAction::Leave
        );
    }

    #[test]
    fn restore_skips_when_buffer_was_taken_over() {
        // Наше слово на месте — прежний текст возвращаем.
        assert!(restore_keeps_ours(
            Some("привет"),
            &ReadOutcome::Text("привет".to_string())
        ));
        // Другое приложение записало своё — чужое не трогаем.
        assert!(!restore_keeps_ours(
            Some("привет"),
            &ReadOutcome::Text("чужое".to_string())
        ));
        assert!(!restore_keeps_ours(
            Some("привет"),
            &ReadOutcome::Unavailable
        ));
        // Мы ничего не клали — ведём себя как раньше.
        assert!(restore_keeps_ours(
            None,
            &ReadOutcome::Text("чужое".to_string())
        ));
    }

    #[test]
    fn stale_generation_stops_restore() {
        assert!(restore_is_current(7, 7));
        assert!(!restore_is_current(7, 8));
        assert!(!restore_is_current(7, 0));
    }
}

#[cfg(test)]
mod double_shift_tests {
    use super::*;

    #[test]
    fn accepts_second_press_within_window() {
        assert!(is_double_shift(1_000, 1_000, false, false, false, false));
        assert!(is_double_shift(1_000, 1_400, false, false, false, false));
    }

    #[test]
    fn rejects_slow_second_press_and_first_press() {
        assert!(!is_double_shift(1_000, 1_401, false, false, false, false));
        // Ноль — нажатий ещё не было: первое нажатие двойным не считается.
        assert!(!is_double_shift(0, 1_000, false, false, false, false));
    }

    #[test]
    fn rejects_when_sequence_was_broken_or_modifier_held() {
        // Другая клавиша или колесо между нажатиями.
        assert!(!is_double_shift(1_000, 1_100, true, false, false, false));
        assert!(!is_double_shift(1_000, 1_100, false, true, false, false));
        assert!(!is_double_shift(1_000, 1_100, false, false, true, false));
        assert!(!is_double_shift(1_000, 1_100, false, false, false, true));
    }
}

#[cfg(test)]
mod declined_word_tests {
    use super::*;
    use crate::Config;

    #[test]
    fn legacy_declined_words_deserialize_as_plain_words() {
        // Конфиг прежних версий: массив строк без перевода.
        let config: Config = serde_json::from_str(r#"{"switcher_declined_words":["мщщм"]}"#)
            .expect("старый конфиг должен читаться");
        assert_eq!(config.switcher_declined_words.len(), 1);
        assert_eq!(config.switcher_declined_words[0].original, "мщщм");
        assert!(config.switcher_declined_words[0].translated.is_none());
    }

    #[test]
    fn declined_pair_survives_save_and_load() {
        let config = Config {
            switcher_declined_words: vec![DeclinedWord {
                original: "мщщм".into(),
                translated: Some("vjjk".into()),
                to_russian: Some(true),
            }],
            ..Default::default()
        };
        let text = serde_json::to_string(&config).expect("сериализация");
        let parsed: Config = serde_json::from_str(&text).expect("десериализация");
        assert_eq!(
            parsed.switcher_declined_words,
            config.switcher_declined_words
        );
    }
}

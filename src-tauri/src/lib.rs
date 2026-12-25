//! Zapret Tools — хаб с аддонами.
//!
//! Оболочка: окно, трей, автозапуск, обновления хаба и менеджер аддонов.
//! Аддоны (Zapret, Свитчер и другие) распространяются отдельными zip-пакетами:
//! пользователь устанавливает пакет в разделе «Аддоны», хаб запускает его exe
//! и показывает интерфейс.

mod addons;
mod licenses;

use addons::AddonManager;
pub use addons::{cli_addon_install, cli_addon_list, cli_addon_uninstall};
pub use licenses::{cli_license_activate, cli_license_check, cli_license_status};
use std::process::Command;
use std::sync::Arc;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{Manager, WindowEvent};

fn hide_console(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = command;
}

fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Создаёт ярлык хаба в меню «Пуск».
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

/// Скачивает, устанавливает и применяет обновление хаба.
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

/// Запуск/остановка службы `zapret` из трея.
///
/// Сначала пробуем `sc` без повышения прав (на новых службах с выданным
/// правом остановки это работает тихо), а при отказе в доступе — через
/// UAC, как в старом трее.
fn tray_zapret_service(action: &str) {
    let mut command = std::process::Command::new("sc");
    hide_console(&mut command);
    let code = match command.args([action, "zapret"]).output() {
        Ok(output) => output.status.code().unwrap_or(-1),
        Err(_) => -1,
    };
    // 0 — сделано; 1056/1062 — уже в нужном состоянии; 1060 — службы нет.
    if code == 0 || code == 1056 || code == 1062 || code == 1060 {
        return;
    }
    let sc_cmd = match action {
        "start" => "sc start zapret",
        "stop" => "sc stop zapret",
        _ => return,
    };
    let ps_command = format!(
        "Start-Process cmd -ArgumentList '/c {}' -Verb RunAs -WindowStyle Hidden",
        sc_cmd
    );
    let mut command = std::process::Command::new("powershell");
    hide_console(&mut command);
    let _ = command
        .args(["-NoProfile", "-Command", &ps_command])
        .spawn();
}

pub fn run() {
    let data_dir = addons::default_data_dir();
    let protocol_addons_dir = addons::addons_dir(&data_dir);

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
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .plugin(tauri_plugin_updater::Builder::new().build())
        // Файлы интерфейса аддонов отдаются по http://addon.localhost/<id>/<файл>.
        .register_uri_scheme_protocol("addon", move |_ctx, request| {
            let (status, mime, body) =
                addons::serve_addon_asset(&protocol_addons_dir, request.uri().path());
            addons::protocol_response(status, mime, body)
        })
        .setup(move |app| {
            let data_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| addons::default_data_dir());
            if let Err(err) = addons::migrate_legacy_config(&data_dir) {
                addons::hub_log(&format!("перенос старого config.json не удался: {err}"));
            }
            let manager = Arc::new(AddonManager::new(data_dir.clone()));
            app.manage(Arc::clone(&manager));
            // Бесплатные аддоны не зависят от лицензии — запускаем сразу.
            manager.start_all_free_enabled(app.handle());

            // Платные запускаем только после проверки лицензии на сервере:
            // если ключ отозван, аддон не должен успеть стартовать.
            let license_dir = data_dir.clone();
            let license_manager = Arc::clone(&manager);
            let license_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                if let Err(err) = licenses::startup_check(&license_dir).await {
                    addons::hub_log(&format!("проверка лицензии: {err}"));
                }
                license_manager.stop_disallowed_paid_addons();
                license_manager.start_all_paid_enabled(&license_app);
            });

            let args: Vec<String> = std::env::args().collect();
            if args.contains(&"--minimized".to_string()) {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.hide();
                }
            }

            let show = MenuItem::with_id(app, "show", "Открыть", true, None::<&str>)?;
            let zapret_start =
                MenuItem::with_id(app, "zapret-start", "Запустить Zapret", true, None::<&str>)?;
            let zapret_stop =
                MenuItem::with_id(app, "zapret-stop", "Остановить Zapret", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Выход", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &zapret_start, &zapret_stop, &quit])?;

            // Отсутствие иконки не должно обрывать setup: иначе пустое окно на старте.
            let tray_builder = match app.default_window_icon() {
                Some(icon) => TrayIconBuilder::new().icon(icon.clone()),
                None => {
                    addons::hub_log("tray: у приложения нет иконки по умолчанию");
                    TrayIconBuilder::new()
                }
            };
            let _tray = tray_builder
                .menu(&menu)
                .show_menu_on_left_click(true)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                    }
                    "zapret-start" => tray_zapret_service("start"),
                    "zapret-stop" => tray_zapret_service("stop"),
                    "quit" => {
                        if let Some(manager) = app.try_state::<Arc<AddonManager>>() {
                            manager.stop_all();
                        }
                        app.exit(0);
                    }
                    _ => {}
                })
                .build(app);
            if let Err(err) = &_tray {
                addons::hub_log(&format!("tray: не удалось создать иконку в трее: {err}"));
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
            create_start_menu_shortcut,
            install_app_update,
            addons::get_hub_config,
            addons::set_auto_check_updates,
            licenses::get_license_status,
            licenses::activate_license,
            licenses::check_license,
            licenses::clear_license,
            addons::get_addons_dir,
            addons::list_addons,
            addons::install_addon,
            addons::install_free_addon,
            addons::download_paid_addon,
            addons::uninstall_addon,
            addons::set_addon_enabled,
            addons::restart_addon,
            addons::update_addon,
            addons::addon_call,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

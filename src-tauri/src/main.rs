#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // Служебные консольные режимы для установки аддонов без окна:
    // `zapret-tools.exe addon-install <zip|папка>`, `addon-list`, `addon-uninstall <id>`.
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("addon-install") => {
            let Some(source) = args.get(2) else {
                eprintln!("addon-install требует путь к zip-файлу или папке аддона");
                std::process::exit(2);
            };
            match zapret_tools_lib::cli_addon_install(source) {
                Ok(_) => return,
                Err(err) => {
                    eprintln!("{err}");
                    std::process::exit(1);
                }
            }
        }
        Some("addon-uninstall") => {
            let Some(id) = args.get(2) else {
                eprintln!("addon-uninstall требует id аддона");
                std::process::exit(2);
            };
            match zapret_tools_lib::cli_addon_uninstall(id) {
                Ok(()) => return,
                Err(err) => {
                    eprintln!("{err}");
                    std::process::exit(1);
                }
            }
        }
        Some("addon-list") => match zapret_tools_lib::cli_addon_list() {
            Ok(text) => {
                println!("{text}");
                return;
            }
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
        },
        Some("license-status") => match zapret_tools_lib::cli_license_status() {
            Ok(text) => {
                println!("{text}");
                return;
            }
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
        },
        Some("license-activate") => {
            let Some(key) = args.get(2) else {
                eprintln!("license-activate требует ключ");
                std::process::exit(2);
            };
            match zapret_tools_lib::cli_license_activate(key) {
                Ok(text) => {
                    println!("{text}");
                    return;
                }
                Err(err) => {
                    eprintln!("{err}");
                    std::process::exit(1);
                }
            }
        }
        Some("license-check") => match zapret_tools_lib::cli_license_check() {
            Ok(text) => {
                println!("{text}");
                return;
            }
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
        },
        _ => {}
    }

    zapret_tools_lib::run()
}

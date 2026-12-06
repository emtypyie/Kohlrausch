mod board;
pub mod cli;
mod commands;
mod config;
mod device;
mod device_config;
mod flash;

use commands::{AppState, StartupRoute};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager};

fn show_main(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        let _ = window.emit("kohlrausch://visibility", true);
    }
}

fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "Open Kohlrausch Konfig", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit (stops website/app keys)", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &quit])?;
    let mut tray = TrayIconBuilder::with_id("kohlrausch-tray")
        .tooltip("Kohlrausch Konfig · website and app keys active")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run(options: cli::LaunchOptions) {
    board::validate_definition(board::BOARD_JSON).expect("embedded board definition must be valid");

    let device_service = std::sync::Arc::new(device::DeviceService::default());

    tauri::Builder::default()
        // A second launch focuses the running (possibly tray-only) instance
        // instead of competing for the macropad's serial port.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_main(app)))
        .plugin(tauri_plugin_shell::init())
        .manage(AppState::default())
        .manage(device_service.clone())
        .setup(move |app| {
            device_service.clone().spawn_listener(app.handle().clone());
            build_tray(app)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the main window keeps Kohlrausch Konfig running in the
            // tray so website and application keys keep working.
            if window.label() == "main" {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                    let _ = window.emit("kohlrausch://visibility", false);
                }
            }
        })
        .manage(StartupRoute {
            section: if options.open_config {
                Some("Config Studio".to_owned())
            } else {
                None
            },
            started_at: std::time::Instant::now(),
        })
        .invoke_handler(tauri::generate_handler![
            commands::bootstrap,
            commands::get_workspace,
            commands::scan_ports,
            commands::sync_profile,
            commands::flash_firmware,
            commands::create_profile,
            commands::switch_profile,
            commands::archive_profile,
            commands::save_assignment,
            commands::config_files,
            commands::save_config,
            commands::import_config,
            commands::save_macro,
            commands::delete_macro,
            commands::open_license,
            commands::finish_startup
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

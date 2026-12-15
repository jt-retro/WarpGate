mod audio_mixer;
mod audio_stream;
mod server;
mod state;
mod tls_cert;
mod win_controls;

use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::Arc;

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager, State, WindowEvent};

use state::AppState;

const CREATE_NO_WINDOW: u32 = 0x08000000;

struct TauriState {
    app_state: Arc<AppState>,
}

#[tauri::command]
fn get_server_status(state: State<'_, TauriState>) -> bool {
    state.app_state.data.lock().unwrap().server_running
}

#[tauri::command]
async fn toggle_server(
    app: tauri::AppHandle,
    state: State<'_, TauriState>,
) -> Result<bool, String> {
    let currently_running = state.app_state.data.lock().unwrap().server_running;
    if currently_running {
        server::stop_servers(&state.app_state);
        let _ = app.emit("server-status", false);
        Ok(false)
    } else {
        server::start_servers(state.app_state.clone()).await?;
        let _ = app.emit("server-status", true);
        Ok(true)
    }
}

#[tauri::command]
fn open_drop_folder(state: State<'_, TauriState>) -> bool {
    win_controls::reveal_in_explorer(&state.app_state.drop_dir)
}

#[tauri::command]
fn allow_firewall() -> Result<bool, String> {
    // Requests UAC once to add local-subnet-only Windows Firewall rules for TCP 8765 & 8764
    let ps_cmd = "netsh advfirewall firewall delete rule name='WarpGate Phone Portal (TCP 8765)' 2>$null; \
                  netsh advfirewall firewall delete rule name='WarpGate Secure Portal (TCP 8764)' 2>$null; \
                  netsh advfirewall firewall add rule name='WarpGate Phone Portal (TCP 8765)' dir=in action=allow protocol=TCP localport=8765 remoteip=localsubnet profile=any; \
                  netsh advfirewall firewall add rule name='WarpGate Secure Portal (TCP 8764)' dir=in action=allow protocol=TCP localport=8764 remoteip=localsubnet profile=any";
    Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            &format!("Start-Process powershell -Verb RunAs -ArgumentList '-NoProfile -Command \"{ps_cmd}\"'"),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(true)
}

pub fn run() {
    let app_state = AppState::new();
    let setup_state = app_state.clone();

    tauri::Builder::default()
        .manage(TauriState {
            app_state: app_state.clone(),
        })
        .invoke_handler(tauri::generate_handler![
            get_server_status,
            toggle_server,
            open_drop_folder,
            allow_firewall
        ])
        .setup(move |app| {
            // Start background watchers + internal HTTP/HTTPS server automatically
            let st_boot = setup_state.clone();
            let ah_boot = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                server::spawn_background_watchers(st_boot.clone());
                if server::start_servers(st_boot).await.is_ok() {
                    let _ = ah_boot.emit("server-status", true);
                }
            });

            // Build Windows System Tray menu
            let item_open = MenuItem::with_id(app, "open", "Open WarpGate", true, None::<&str>)?;
            let item_toggle = MenuItem::with_id(app, "toggle", "Toggle Server On / Off", true, None::<&str>)?;
            let item_folder = MenuItem::with_id(app, "folder", "Open WarpDrop Folder", true, None::<&str>)?;
            let item_quit = MenuItem::with_id(app, "quit", "Quit WarpGate", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&item_open, &item_toggle, &item_folder, &item_quit])?;

            let tray_state = setup_state.clone();
            let _tray = TrayIconBuilder::new()
                .icon(app.default_window_icon().unwrap().clone())
                .tooltip("WarpGate")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app_handle, event| match event.id.as_ref() {
                    "open" => {
                        if let Some(win) = app_handle.get_webview_window("main") {
                            let _ = win.show();
                            let _ = win.unminimize();
                            let _ = win.set_focus();
                        }
                    }
                    "toggle" => {
                        let st = tray_state.clone();
                        let ah = app_handle.clone();
                        tauri::async_runtime::spawn(async move {
                            let running = st.data.lock().unwrap().server_running;
                            if running {
                                server::stop_servers(&st);
                                let _ = ah.emit("server-status", false);
                            } else {
                                if server::start_servers(st).await.is_ok() {
                                    let _ = ah.emit("server-status", true);
                                }
                            }
                        });
                    }
                    "folder" => {
                        win_controls::reveal_in_explorer(&tray_state.drop_dir);
                    }
                    "quit" => {
                        server::stop_servers(&tray_state);
                        app_handle.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app_handle = tray.app_handle();
                        if let Some(win) = app_handle.get_webview_window("main") {
                            let _ = win.show();
                            let _ = win.unminimize();
                            let _ = win.set_focus();
                        }
                    }
                })
                .build(app)?;

            Ok(())
        })
        .on_window_event(|window, event| {
            // Minimize cleanly to System Tray on close so phone stays linked without taskbar clutter
            if let WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running WarpGate");
}

mod audio_mixer;
mod audio_stream;
mod server;
mod state;
mod tls_cert;
mod win_controls;
mod zip_pack;

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use image::RgbaImage;
use serde_json::json;
use tauri::image::Image as TauriImage;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, DragDropEvent, Emitter, Manager, State, WindowEvent};

use state::{safe_filename, AppState, PhoneInfo};

const CREATE_NO_WINDOW: u32 = 0x08000000;
const BASE_ICON_32_PNG: &[u8] = include_bytes!("../icons/32x32.png");

struct TauriState {
    app_state: Arc<AppState>,
}

// Crisp 5x7 pixel font for taskbar/tray phone-count badges ('1'..'9' and '+')
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b01110, 0b10001, 0b00001, 0b00110, 0b00001, 0b10001, 0b01110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        '+' => [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        _ => [0; 7],
    }
}

fn draw_circle(
    img: &mut RgbaImage,
    cx: f32,
    cy: f32,
    radius: f32,
    fill: [u8; 4],
    border: [u8; 4],
    border_w: f32,
) {
    let (w, h) = img.dimensions();
    let r_out = radius + border_w;
    for y in 0..h {
        for x in 0..w {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= radius {
                img.put_pixel(x, y, image::Rgba(fill));
            } else if dist <= r_out {
                img.put_pixel(x, y, image::Rgba(border));
            }
        }
    }
}

fn draw_glyph(img: &mut RgbaImage, ch: char, x0: i32, y0: i32, scale: i32, color: [u8; 4]) {
    let rows = glyph_5x7(ch);
    let (w, h) = img.dimensions();
    for (ry, row) in rows.iter().enumerate() {
        for rx in 0..5 {
            if (row >> (4 - rx)) & 1 == 1 {
                for sy in 0..scale {
                    for sx in 0..scale {
                        let px = x0 + (rx as i32) * scale + sx;
                        let py = y0 + (ry as i32) * scale + sy;
                        if px >= 0 && py >= 0 && (px as u32) < w && (py as u32) < h {
                            img.put_pixel(px as u32, py as u32, image::Rgba(color));
                        }
                    }
                }
            }
        }
    }
}

fn load_base_rgba(server_on: bool) -> RgbaImage {
    let mut img = image::load_from_memory(BASE_ICON_32_PNG)
        .map(|i| i.to_rgba8())
        .unwrap_or_else(|_| RgbaImage::new(32, 32));
    if !server_on {
        // Softly desaturate and dim icon so Server Off is obvious even without reading text
        for px in img.pixels_mut() {
            if px[3] > 0 {
                let gray = ((px[0] as u32 * 30 + px[1] as u32 * 59 + px[2] as u32 * 11) / 100) as u8;
                px[0] = (((px[0] as u16 + gray as u16 * 3) / 4).saturating_mul(75) / 100) as u8;
                px[1] = (((px[1] as u16 + gray as u16 * 3) / 4).saturating_mul(75) / 100) as u8;
                px[2] = (((px[2] as u16 + gray as u16 * 3) / 4).saturating_mul(75) / 100) as u8;
            }
        }
    }
    img
}

fn build_tray_icon(server_on: bool, phone_count: usize) -> TauriImage<'static> {
    let mut img = load_base_rgba(server_on);
    let dark_ring = [24, 25, 28, 255];
    if !server_on {
        draw_circle(&mut img, 24.5, 24.5, 6.2, [218, 55, 60, 255], dark_ring, 1.8);
    } else if phone_count == 0 {
        draw_circle(&mut img, 24.5, 24.5, 6.2, [35, 165, 90, 255], dark_ring, 1.8);
    } else {
        draw_circle(&mut img, 23.0, 23.0, 8.2, [35, 165, 90, 255], dark_ring, 1.6);
        let ch = if phone_count <= 9 {
            char::from_digit(phone_count as u32, 10).unwrap_or('+')
        } else {
            '+'
        };
        draw_glyph(&mut img, ch, 20, 19, 1, [255, 255, 255, 255]);
    }
    let (w, h) = img.dimensions();
    TauriImage::new_owned(img.into_raw(), w, h)
}

fn build_taskbar_window_icon(server_on: bool) -> TauriImage<'static> {
    let img = load_base_rgba(server_on);
    let (w, h) = img.dimensions();
    TauriImage::new_owned(img.into_raw(), w, h)
}

fn build_taskbar_overlay_icon(server_on: bool, phone_count: usize) -> TauriImage<'static> {
    let mut img = RgbaImage::from_pixel(32, 32, image::Rgba([0, 0, 0, 0]));
    let dark_ring = [24, 25, 28, 255];
    if !server_on {
        draw_circle(&mut img, 16.0, 16.0, 13.0, [218, 55, 60, 255], dark_ring, 2.2);
        draw_glyph(&mut img, '-', 11, 9, 2, [255, 255, 255, 255]);
    } else if phone_count == 0 {
        draw_circle(&mut img, 16.0, 16.0, 12.5, [35, 165, 90, 255], dark_ring, 2.2);
    } else {
        draw_circle(&mut img, 16.0, 16.0, 13.5, [35, 165, 90, 255], dark_ring, 2.0);
        let ch = if phone_count <= 9 {
            char::from_digit(phone_count as u32, 10).unwrap_or('+')
        } else {
            '+'
        };
        draw_glyph(&mut img, ch, 11, 9, 2, [255, 255, 255, 255]);
    }
    TauriImage::new_owned(img.into_raw(), 32, 32)
}

fn build_tray_menu(
    app: &AppHandle,
    server_on: bool,
    phones: &[PhoneInfo],
) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = Menu::new(app)?;

    let status_text = if !server_on {
        "Server Off".to_string()
    } else if phones.is_empty() {
        "Server On — No phones connected".to_string()
    } else if phones.len() == 1 {
        "Server On — 1 phone connected".to_string()
    } else {
        format!("Server On — {} phones connected", phones.len())
    };
    let status_item = MenuItem::with_id(app, "status_hdr", &status_text, false, None::<&str>)?;
    menu.append(&status_item)?;

    if server_on && !phones.is_empty() {
        for (idx, p) in phones.iter().enumerate() {
            let cam_tag = if p.camera_active { " [Cam]" } else { "" };
            let label = format!("   {} ({}){}", p.name, p.ip, cam_tag);
            let dev_item = MenuItem::with_id(
                app,
                format!("dev_{idx}"),
                &label,
                false,
                None::<&str>,
            )?;
            menu.append(&dev_item)?;
        }
    }

    let sep1 = PredefinedMenuItem::separator(app)?;
    let item_open = MenuItem::with_id(app, "open", "Open WarpGate", true, None::<&str>)?;
    let toggle_label = if server_on { "Stop Server" } else { "Start Server" };
    let item_toggle = MenuItem::with_id(app, "toggle", toggle_label, true, None::<&str>)?;
    let item_folder = MenuItem::with_id(app, "folder", "Open WarpDrop Folder", true, None::<&str>)?;
    let item_change_folder = MenuItem::with_id(
        app,
        "change_folder",
        "Change WarpDrop Folder...",
        true,
        None::<&str>,
    )?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let item_quit = MenuItem::with_id(app, "quit", "Quit WarpGate", true, None::<&str>)?;

    menu.append(&sep1)?;
    menu.append(&item_open)?;
    menu.append(&item_toggle)?;
    menu.append(&item_folder)?;
    menu.append(&item_change_folder)?;
    menu.append(&sep2)?;
    menu.append(&item_quit)?;

    Ok(menu)
}

fn format_tooltip(server_on: bool, phones: &[PhoneInfo]) -> String {
    if !server_on {
        return "WarpGate — Server Off".to_string();
    }
    if phones.is_empty() {
        return "WarpGate — Server On\nNo phones connected".to_string();
    }
    let mut lines = vec![format!(
        "WarpGate — Server On ({} {})",
        phones.len(),
        if phones.len() == 1 { "phone" } else { "phones" }
    )];
    for p in phones.iter().take(4) {
        let cam = if p.camera_active { " [Cam]" } else { "" };
        lines.push(format!("• {} ({}){}", p.name, p.ip, cam));
    }
    if phones.len() > 4 {
        lines.push(format!("• +{} more", phones.len() - 4));
    }
    let full = lines.join("\n");
    // Windows Shell_NotifyIcon tooltip limit is 127 chars
    full.chars().take(124).collect()
}

fn format_window_title(server_on: bool, phones: &[PhoneInfo]) -> String {
    if !server_on {
        return "WarpGate — Server Off".to_string();
    }
    if phones.is_empty() {
        return "WarpGate — On (No phones)".to_string();
    }
    if phones.len() == 1 {
        let p = &phones[0];
        let cam = if p.camera_active { " [Cam]" } else { "" };
        return format!("WarpGate — On • {}{}", p.name, cam);
    }
    let names: Vec<&str> = phones.iter().take(2).map(|p| p.name.as_str()).collect();
    let extra = if phones.len() > 2 {
        format!(", +{}", phones.len() - 2)
    } else {
        String::new()
    };
    format!("WarpGate — On • {} phones ({}{})", phones.len(), names.join(", "), extra)
}

fn refresh_shell_indicators(app: &AppHandle, tray: &TrayIcon, state: &AppState) {
    let (server_on, phones) = {
        let d = state.data.lock().unwrap();
        (d.server_running, AppState::connected_phones_locked(&d))
    };

    let tray_icon = build_tray_icon(server_on, phones.len());
    let _ = tray.set_icon(Some(tray_icon));
    let _ = tray.set_tooltip(Some(format_tooltip(server_on, &phones)));
    if let Ok(menu) = build_tray_menu(app, server_on, &phones) {
        let _ = tray.set_menu(Some(menu));
    }

    if let Some(win) = app.get_webview_window("main") {
        let _ = win.set_title(&format_window_title(server_on, &phones));
        let _ = win.set_icon(build_taskbar_window_icon(server_on));
        let _ = win.set_overlay_icon(Some(build_taskbar_overlay_icon(server_on, phones.len())));
    }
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
    let dir = state.app_state.drop_dir();
    win_controls::reveal_in_explorer(&dir)
}

#[tauri::command]
fn get_drop_dir(state: State<'_, TauriState>) -> String {
    state.app_state.drop_dir().to_string_lossy().to_string()
}

#[tauri::command]
async fn pick_drop_folder(
    app: tauri::AppHandle,
    state: State<'_, TauriState>,
) -> Result<Option<String>, String> {
    let current = state.app_state.drop_dir();
    let chosen = tokio::task::spawn_blocking(move || win_controls::pick_folder_dialog(Some(&current)))
        .await
        .map_err(|e| e.to_string())?;
    let Some(new_path) = chosen else {
        return Ok(None);
    };
    let saved = state.app_state.set_drop_dir(new_path)?;
    let s = saved.to_string_lossy().to_string();
    let _ = app.emit("drop-dir-updated", s.clone());
    Ok(Some(s))
}

#[tauri::command]
fn reset_drop_folder(
    app: tauri::AppHandle,
    state: State<'_, TauriState>,
) -> Result<String, String> {
    let saved = state.app_state.reset_drop_dir()?;
    let s = saved.to_string_lossy().to_string();
    let _ = app.emit("drop-dir-updated", s.clone());
    Ok(s)
}

fn encode_ps_utf16_b64(script: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for u in script.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    let mut out = String::with_capacity(((bytes.len() + 2) / 3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn ingest_native_paths(app: AppHandle, state: Arc<AppState>, paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let app_c = app.clone();
        let state_c = state.clone();
        let res = tokio::task::spawn_blocking(move || {
            let drop_dir = state_c.drop_dir();
            let drop_canon = std::fs::canonicalize(&drop_dir).unwrap_or_else(|_| drop_dir.clone());
            let mut added: Vec<String> = Vec::new();
            let mut errors: Vec<String> = Vec::new();
            let total_items = paths.len();

            for (idx, path) in paths.into_iter().enumerate() {
                if path.is_dir() {
                    let folder_name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Folder");
                    let raw_zip = format!("{}.zip", safe_filename(folder_name));
                    let final_name = state_c.unique_drop_name(&raw_zip);
                    let dest = drop_dir.join(&final_name);

                    let label = format!("Packing {final_name} ({}/{total_items})", idx + 1);
                    let _ = app_c.emit("native-drop-progress", json!({"label": label, "pct": 0}));
                    let mut last_emit = Instant::now();
                    let pack_res = zip_pack::pack_folder_to_zip(&path, &dest, |done, tot| {
                        if last_emit.elapsed() >= Duration::from_millis(80) || done >= tot {
                            let pct = ((done as f64 / tot.max(1) as f64) * 100.0).round() as u32;
                            let _ = app_c.emit("native-drop-progress", json!({"label": label, "pct": pct.min(100)}));
                            last_emit = Instant::now();
                        }
                    });
                    match pack_res {
                        Ok(_) => {
                            {
                                let mut d = state_c.data.lock().unwrap();
                                d.file_origins.insert(final_name.clone(), "pc".to_string());
                            }
                            let files = state_c.list_drop_files();
                            state_c.broadcast_all(&json!({
                                "type": "files_updated",
                                "files": files,
                                "uploaded": final_name,
                                "origin": "pc"
                            }));
                            added.push(final_name);
                        }
                        Err(e) => {
                            let _ = std::fs::remove_file(&dest);
                            errors.push(format!("{folder_name}: {e}"));
                        }
                    }
                } else if path.is_file() {
                    // Skip if file is already directly inside WarpDrop folder
                    if let Some(parent) = path.parent() {
                        if let Ok(p_canon) = std::fs::canonicalize(parent) {
                            if p_canon == drop_canon {
                                if let Some(n) = path.file_name().and_then(|s| s.to_str()) {
                                    added.push(n.to_string());
                                }
                                continue;
                            }
                        }
                    }
                    let orig_name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("file.bin");
                    let final_name = state_c.unique_drop_name(&safe_filename(orig_name));
                    let dest = drop_dir.join(&final_name);

                    let label = format!("Adding {final_name} ({}/{total_items})", idx + 1);
                    let _ = app_c.emit("native-drop-progress", json!({"label": label, "pct": 0}));
                    let mut last_emit = Instant::now();
                    let copy_res = zip_pack::copy_file_with_progress(&path, &dest, |done, tot| {
                        if last_emit.elapsed() >= Duration::from_millis(80) || done >= tot {
                            let pct = ((done as f64 / tot.max(1) as f64) * 100.0).round() as u32;
                            let _ = app_c.emit("native-drop-progress", json!({"label": label, "pct": pct.min(100)}));
                            last_emit = Instant::now();
                        }
                    });
                    match copy_res {
                        Ok(_) => {
                            {
                                let mut d = state_c.data.lock().unwrap();
                                d.file_origins.insert(final_name.clone(), "pc".to_string());
                            }
                            let files = state_c.list_drop_files();
                            state_c.broadcast_all(&json!({
                                "type": "files_updated",
                                "files": files,
                                "uploaded": final_name,
                                "origin": "pc"
                            }));
                            added.push(final_name);
                        }
                        Err(e) => {
                            let _ = std::fs::remove_file(&dest);
                            errors.push(format!("{orig_name}: {e}"));
                        }
                    }
                }
            }
            (added, errors)
        })
        .await;

        if let Ok((added, errors)) = res {
            let _ = app.emit("native-drop-done", json!({"added": added, "errors": errors}));
        } else {
            let _ = app.emit("native-drop-done", json!({"added": [], "errors": ["Transfer failed"]}));
        }
    });
}

#[tauri::command]
async fn send_folder(app: tauri::AppHandle, state: State<'_, TauriState>) -> Result<bool, String> {
    let chosen = tokio::task::spawn_blocking(|| {
        win_controls::pick_folder_dialog_titled("Select Folder to Send (Auto-Zipped)", None)
    })
    .await
    .map_err(|e| e.to_string())?;
    if let Some(folder) = chosen {
        ingest_native_paths(app, state.app_state.clone(), vec![folder]);
        Ok(true)
    } else {
        Ok(false)
    }
}

#[tauri::command]
async fn allow_firewall() -> Result<bool, String> {
    tokio::task::spawn_blocking(|| {
        let exe_path = std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(|s| s.replace('\'', "''")))
            .unwrap_or_default();

        let scope = "localsubnet,192.168.0.0/16,10.0.0.0/8,172.16.0.0/12";
        let mut script = String::new();
        if !exe_path.is_empty() {
            script.push_str(&format!(
                "netsh advfirewall firewall delete rule name=all program='{exe_path}' 2>$null | Out-Null\n\
                 netsh advfirewall firewall add rule name='WarpGate App (LAN)' dir=in action=allow program='{exe_path}' remoteip={scope} profile=any | Out-Null\n"
            ));
        }
        script.push_str(&format!(
            "netsh advfirewall firewall delete rule name='WarpGate Phone Portal (TCP 8765)' 2>$null | Out-Null\n\
             netsh advfirewall firewall delete rule name='WarpGate Secure Portal (TCP 8764)' 2>$null | Out-Null\n\
             netsh advfirewall firewall add rule name='WarpGate Phone Portal (TCP 8765)' dir=in action=allow protocol=TCP localport=8765 remoteip={scope} profile=any | Out-Null\n\
             netsh advfirewall firewall add rule name='WarpGate Secure Portal (TCP 8764)' dir=in action=allow protocol=TCP localport=8764 remoteip={scope} profile=any | Out-Null\n\
             exit 0\n"
        ));

        let encoded = encode_ps_utf16_b64(&script);
        let launcher = format!(
            "$p = Start-Process powershell -Verb RunAs -WindowStyle Hidden -Wait -PassThru -ArgumentList '-NoProfile','-NonInteractive','-EncodedCommand','{encoded}'; exit $p.ExitCode"
        );

        let status = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &launcher])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|e| format!("Could not launch firewall prompt: {e}"))?;

        if status.success() {
            Ok(true)
        } else {
            Err("Firewall permission was cancelled or denied".to_string())
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

pub fn run() {
    let Some(_single_instance) = win_controls::acquire_single_instance() else {
        return;
    };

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
            get_drop_dir,
            pick_drop_folder,
            reset_drop_folder,
            send_folder,
            allow_firewall
        ])
        .setup(move |app| {
            let init_menu = build_tray_menu(app.handle(), false, &[])?;
            let tray_state = setup_state.clone();
            let tray = TrayIconBuilder::new()
                .icon(build_tray_icon(false, 0))
                .tooltip("WarpGate — Starting...")
                .menu(&init_menu)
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
                            } else if server::start_servers(st).await.is_ok() {
                                let _ = ah.emit("server-status", true);
                            }
                        });
                    }
                    "folder" => {
                        let dir = tray_state.drop_dir();
                        win_controls::reveal_in_explorer(&dir);
                    }
                    "change_folder" => {
                        let st = tray_state.clone();
                        let ah = app_handle.clone();
                        tauri::async_runtime::spawn(async move {
                            let cur = st.drop_dir();
                            if let Ok(Some(chosen)) = tokio::task::spawn_blocking(move || {
                                win_controls::pick_folder_dialog(Some(&cur))
                            })
                            .await
                            {
                                if let Ok(saved) = st.set_drop_dir(chosen) {
                                    let _ = ah.emit(
                                        "drop-dir-updated",
                                        saved.to_string_lossy().to_string(),
                                    );
                                }
                            }
                        });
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

            // Subscribe to live state changes to keep Taskbar Icon, Overlay Badge, Window Title, Tray Icon, Tooltip & Menu always synced
            let sync_state = setup_state.clone();
            let sync_app = app.handle().clone();
            let mut sync_rx = setup_state.shell_sync_tx.subscribe();
            tauri::async_runtime::spawn(async move {
                // Keep TrayIcon alive for the lifetime of the app
                refresh_shell_indicators(&sync_app, &tray, &sync_state);
                loop {
                    match sync_rx.recv().await {
                        Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            refresh_shell_indicators(&sync_app, &tray, &sync_state);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });

            // Start background watchers + internal HTTP/HTTPS server automatically
            let st_boot = setup_state.clone();
            let ah_boot = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                server::spawn_background_watchers(st_boot.clone());
                if server::start_servers(st_boot).await.is_ok() {
                    let _ = ah_boot.emit("server-status", true);
                }
            });

            Ok(())
        })
        .on_window_event(|window, event| match event {
            // Minimize cleanly to System Tray on close so phone stays linked without taskbar clutter
            WindowEvent::CloseRequested { api, .. } => {
                let _ = window.hide();
                api.prevent_close();
            }
            // Native OS drag-and-drop for both files and folders (auto-zipped at full disk speed)
            WindowEvent::DragDrop(ev) => match ev {
                DragDropEvent::Enter { .. } => {
                    let _ = window.emit("native-drag-hover", true);
                }
                DragDropEvent::Leave => {
                    let _ = window.emit("native-drag-hover", false);
                }
                DragDropEvent::Drop { paths, .. } => {
                    let _ = window.emit("native-drag-hover", false);
                    let app = window.app_handle().clone();
                    let st = app.state::<TauriState>().app_state.clone();
                    ingest_native_paths(app, st, paths.clone());
                }
                _ => {}
            },
            _ => {}
        })
        .run(tauri::generate_context!())
        .expect("error while running WarpGate");
}

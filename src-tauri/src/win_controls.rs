use std::ffi::OsStr;
use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use image::{imageops, DynamicImage, ImageFormat, RgbImage};
use serde::Serialize;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, GlobalFree, BOOL, ERROR_ALREADY_EXISTS, HANDLE, HGLOBAL, HWND,
    LPARAM, RECT,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject,
    EnumDisplayMonitors, GetDC, GetDIBits, GetMonitorInfoW, ReleaseDC, SelectObject,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HMONITOR,
    MONITORINFOEXW, SRCCOPY,
};
use windows::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST,
    GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Power::SetSuspendState;
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName,
    FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextW, SetCursorPos, SetForegroundWindow, ShowWindow,
    MONITORINFOF_PRIMARY, SW_RESTORE, SW_SHOW,
};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[derive(Debug, Clone, Serialize)]
pub struct LanInterface {
    pub name: String,
    pub ip: String,
    pub score: i32,
    pub recommended: bool,
    #[serde(skip)]
    pub prefix_len: u8,
}

#[derive(Debug, Clone, Serialize)]
pub struct MonitorInfo {
    pub index: usize,
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    pub is_primary: bool,
    pub label: String,
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

// ==================== KEYBOARD & MOUSE ====================
fn vk_from_name(name: &str) -> Option<u16> {
    let low = name.trim().to_lowercase();
    match low.as_str() {
        "play_pause" => Some(0xB3),
        "next" => Some(0xB0),
        "prev" => Some(0xB1),
        "stop" => Some(0xB2),
        "vol_up" => Some(0xAF),
        "vol_down" => Some(0xAE),
        "mute" => Some(0xAD),
        "space" => Some(0x20),
        "enter" | "return" => Some(0x0D),
        "backspace" => Some(0x08),
        "escape" | "esc" => Some(0x1B),
        "tab" => Some(0x09),
        "left" => Some(0x25),
        "up" => Some(0x26),
        "right" => Some(0x27),
        "down" => Some(0x28),
        "delete" | "del" => Some(0x2E),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" => Some(0x21),
        "pagedown" => Some(0x22),
        "prtsc" | "printscreen" => Some(0x2C),
        "fullscreen" => Some(0x46),
        "win" | "meta" => Some(0x5B),
        "alt" => Some(0x12),
        "ctrl" => Some(0x11),
        "shift" => Some(0x10),
        _ => {
            if low.len() == 1 {
                let b = low.as_bytes()[0];
                if b.is_ascii_lowercase() {
                    return Some((b - 32) as u16);
                }
                if b.is_ascii_digit() {
                    return Some(b as u16);
                }
            }
            if let Some(num_str) = low.strip_prefix('f') {
                if let Ok(n) = num_str.parse::<u16>() {
                    if (1..=12).contains(&n) {
                        return Some(0x6F + n);
                    }
                }
            }
            None
        }
    }
}

fn send_inputs(inputs: &[INPUT]) {
    if inputs.is_empty() {
        return;
    }
    unsafe {
        SendInput(inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

fn kb_input(vk: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

pub fn press_vk(vk: u16) {
    send_inputs(&[kb_input(vk, false), kb_input(vk, true)]);
}

pub fn press_combo(vks: &[u16]) {
    let mut seq = Vec::with_capacity(vks.len() * 2);
    for &vk in vks {
        seq.push(kb_input(vk, false));
    }
    for &vk in vks.iter().rev() {
        seq.push(kb_input(vk, true));
    }
    send_inputs(&seq);
}

pub fn press_hotkey_string(combo: &str) -> Result<(), String> {
    let mut vks = Vec::new();
    for part in combo.split('+') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let vk = vk_from_name(p).ok_or_else(|| format!("Unknown key: {p}"))?;
        vks.push(vk);
    }
    if vks.is_empty() {
        return Err("Empty hotkey".to_string());
    }
    press_combo(&vks);
    Ok(())
}

pub fn execute_remote_action(action: &str) -> Result<(), String> {
    match action {
        "lock_pc" => {
            unsafe {
                let _ = LockWorkStation();
            }
            Ok(())
        }
        "show_desktop" => {
            press_combo(&[0x5B, 0x44]);
            Ok(())
        }
        "alt_tab" => {
            press_combo(&[0x12, 0x09]);
            Ok(())
        }
        "close_tab" => {
            press_combo(&[0x11, 0x57]);
            Ok(())
        }
        "seek_back" => {
            press_vk(0x25);
            Ok(())
        }
        "seek_fwd" => {
            press_vk(0x27);
            Ok(())
        }
        other => {
            if let Some(vk) = vk_from_name(other) {
                press_vk(vk);
                Ok(())
            } else {
                Err(format!("Unknown action: {other}"))
            }
        }
    }
}

pub fn execute_power_action(mode: &str) -> Result<(), String> {
    match mode.to_lowercase().as_str() {
        "lock" => {
            unsafe {
                let _ = LockWorkStation();
            }
            Ok(())
        }
        "sleep" => {
            unsafe {
                SetSuspendState(false, false, false);
            }
            Ok(())
        }
        "shutdown" => {
            Command::new("shutdown")
                .args(["/s", "/t", "0"])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|e| e.to_string())?;
            Ok(())
        }
        other => Err(format!("Unknown power mode: {other}")),
    }
}

pub fn move_mouse_relative(dx: i32, dy: i32) {
    let inp = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    send_inputs(&[inp]);
}

pub fn move_mouse_absolute(nx: f64, ny: f64, monitor_idx: usize) {
    let mons = list_monitors();
    if mons.is_empty() {
        return;
    }
    let mon = &mons[monitor_idx.min(mons.len() - 1)];
    let x = mon.left + (nx.clamp(0.0, 1.0) * (mon.width - 1) as f64) as i32;
    let y = mon.top + (ny.clamp(0.0, 1.0) * (mon.height - 1) as f64) as i32;
    unsafe {
        let _ = SetCursorPos(x, y);
    }
}

pub fn mouse_down(button: &str) {
    let flag = match button {
        "right" => MOUSEEVENTF_RIGHTDOWN,
        "middle" => MOUSEEVENTF_MIDDLEDOWN,
        _ => MOUSEEVENTF_LEFTDOWN,
    };
    let inp = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: flag, time: 0, dwExtraInfo: 0 },
        },
    };
    send_inputs(&[inp]);
}

pub fn mouse_up(button: &str) {
    let flag = match button {
        "right" => MOUSEEVENTF_RIGHTUP,
        "middle" => MOUSEEVENTF_MIDDLEUP,
        _ => MOUSEEVENTF_LEFTUP,
    };
    let inp = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: flag, time: 0, dwExtraInfo: 0 },
        },
    };
    send_inputs(&[inp]);
}

pub fn mouse_click(button: &str, double: bool) {
    mouse_down(button);
    mouse_up(button);
    if double {
        thread::sleep(Duration::from_millis(45));
        mouse_down(button);
        mouse_up(button);
    }
}

pub fn mouse_scroll(delta: i32) {
    let inp = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: delta as u32,
                dwFlags: MOUSEEVENTF_WHEEL,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    send_inputs(&[inp]);
}

pub fn type_unicode_text(text: &str) {
    if text.is_empty() {
        return;
    }
    let mut inputs = Vec::new();
    for ch in text.chars() {
        if ch == '\n' {
            inputs.push(kb_input(0x0D, false));
            inputs.push(kb_input(0x0D, true));
            continue;
        }
        let mut buf = [0u16; 2];
        for &mut unit in ch.encode_utf16(&mut buf) {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
    }
    for chunk in inputs.chunks(64) {
        send_inputs(chunk);
        thread::sleep(Duration::from_millis(4));
    }
}

// ==================== CLIPBOARD (TEXT + IMAGE) ====================
pub fn get_clipboard_text() -> Option<String> {
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
            return None;
        }
        for _ in 0..5 {
            if OpenClipboard(HWND(std::ptr::null_mut())).is_ok() {
                let result = (|| {
                    let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
                    let hglobal = HGLOBAL(handle.0);
                    let ptr = GlobalLock(hglobal) as *const u16;
                    if ptr.is_null() {
                        return None;
                    }
                    let mut len = 0usize;
                    while *ptr.add(len) != 0 {
                        len += 1;
                        if len > 200_000 {
                            break;
                        }
                    }
                    let slice = std::slice::from_raw_parts(ptr, len);
                    let text = String::from_utf16_lossy(slice);
                    let _ = GlobalUnlock(hglobal);
                    Some(text)
                })();
                let _ = CloseClipboard();
                return result;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    None
}

pub fn set_clipboard_text(text: &str) -> bool {
    let wide = to_wide_null(text);
    let byte_len = wide.len() * 2;
    unsafe {
        for _ in 0..5 {
            if OpenClipboard(HWND(std::ptr::null_mut())).is_ok() {
                let _ = EmptyClipboard();
                let ok = if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) {
                    let ptr = GlobalLock(hmem) as *mut u16;
                    if !ptr.is_null() {
                        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
                        let _ = GlobalUnlock(hmem);
                        if SetClipboardData(CF_UNICODETEXT, HANDLE(hmem.0)).is_ok() {
                            true
                        } else {
                            let _ = GlobalFree(hmem);
                            false
                        }
                    } else {
                        let _ = GlobalFree(hmem);
                        false
                    }
                } else {
                    false
                };
                let _ = CloseClipboard();
                return ok;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    false
}

pub fn set_clipboard_image_bytes(image_bytes: &[u8]) -> bool {
    let Ok(img) = image::load_from_memory(image_bytes) else {
        return false;
    };
    let mut bmp_buf = Cursor::new(Vec::new());
    if img.to_rgb8().write_to(&mut bmp_buf, ImageFormat::Bmp).is_err() {
        return false;
    }
    let full_bmp = bmp_buf.into_inner();
    if full_bmp.len() <= 14 {
        return false;
    }
    let dib = &full_bmp[14..];
    unsafe {
        for _ in 0..5 {
            if OpenClipboard(HWND(std::ptr::null_mut())).is_ok() {
                let _ = EmptyClipboard();
                let ok = if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, dib.len()) {
                    let ptr = GlobalLock(hmem) as *mut u8;
                    if !ptr.is_null() {
                        std::ptr::copy_nonoverlapping(dib.as_ptr(), ptr, dib.len());
                        let _ = GlobalUnlock(hmem);
                        if SetClipboardData(CF_DIB, HANDLE(hmem.0)).is_ok() {
                            true
                        } else {
                            let _ = GlobalFree(hmem);
                            false
                        }
                    } else {
                        let _ = GlobalFree(hmem);
                        false
                    }
                } else {
                    false
                };
                let _ = CloseClipboard();
                return ok;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    false
}

// ==================== MULTI-MONITOR & SCREEN CAPTURE ====================
unsafe extern "system" fn enum_mon_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list = &mut *(lparam.0 as *mut Vec<MonitorInfo>);
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(hmon, &mut mi.monitorInfo).as_bool() {
        let r = mi.monitorInfo.rcMonitor;
        let is_primary = (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
        list.push(MonitorInfo {
            index: 0,
            left: r.left,
            top: r.top,
            width: r.right - r.left,
            height: r.bottom - r.top,
            is_primary,
            label: String::new(),
        });
    }
    BOOL(1)
}

pub fn list_monitors() -> Vec<MonitorInfo> {
    let mut list: Vec<MonitorInfo> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            HDC(std::ptr::null_mut()),
            None,
            Some(enum_mon_proc),
            LPARAM(&mut list as *mut Vec<MonitorInfo> as isize),
        );
    }
    list.sort_by(|a, b| b.is_primary.cmp(&a.is_primary).then(a.left.cmp(&b.left)));
    for (i, m) in list.iter_mut().enumerate() {
        m.index = i;
        let tag = if m.is_primary {
            "Primary".to_string()
        } else {
            format!("Display {}", i + 1)
        };
        m.label = format!("{tag} ({}x{})", m.width, m.height);
    }
    list
}

pub fn capture_monitor_jpeg(
    monitor_idx: usize,
    max_width: u32,
    quality: u8,
) -> Result<(Vec<u8>, MonitorInfo), String> {
    let mons = list_monitors();
    if mons.is_empty() {
        return Err("No monitor found".to_string());
    }
    let mon = mons[monitor_idx.min(mons.len() - 1)].clone();
    let w = mon.width;
    let h = mon.height;

    let bgra = unsafe {
        let hdc_screen = GetDC(HWND(std::ptr::null_mut()));
        let hdc_mem = CreateCompatibleDC(hdc_screen);
        let hbm: HBITMAP = CreateCompatibleBitmap(hdc_screen, w, h);
        let old = SelectObject(hdc_mem, hbm);
        let _ = BitBlt(hdc_mem, 0, 0, w, h, hdc_screen, mon.left, mon.top, SRCCOPY);

        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h; // Top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB.0;

        let mut buf = vec![0u8; (w * h * 4) as usize];
        GetDIBits(
            hdc_mem,
            hbm,
            0,
            h as u32,
            Some(buf.as_mut_ptr() as *mut _),
            &mut bmi,
            DIB_RGB_COLORS,
        );

        SelectObject(hdc_mem, old);
        let _ = DeleteObject(hbm);
        let _ = DeleteDC(hdc_mem);
        ReleaseDC(HWND(std::ptr::null_mut()), hdc_screen);
        buf
    };

    // Convert BGRA -> RGB
    let mut rgb = vec![0u8; (w * h * 3) as usize];
    for (src, dst) in bgra.chunks_exact(4).zip(rgb.chunks_exact_mut(3)) {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
    }

    let img_rgb = RgbImage::from_raw(w as u32, h as u32, rgb).ok_or("Failed to construct image")?;
    let mut dyn_img = DynamicImage::ImageRgb8(img_rgb);
    if dyn_img.width() > max_width {
        let new_h = ((dyn_img.height() as f64) * (max_width as f64 / dyn_img.width() as f64)).max(1.0) as u32;
        dyn_img = dyn_img.resize_exact(max_width, new_h, imageops::FilterType::Triangle);
    }

    let mut out = Cursor::new(Vec::new());
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    enc.encode_image(&dyn_img).map_err(|e| e.to_string())?;
    Ok((out.into_inner(), mon))
}

// ==================== DOCUMENT SCAN ENHANCEMENT ====================
pub fn enhance_document_image(raw: &[u8], mode: &str) -> Result<Vec<u8>, String> {
    let mut img = image::load_from_memory(raw).map_err(|e| e.to_string())?;
    if img.width().max(img.height()) > 2200 {
        img = img.thumbnail(2200, 2200);
    }

    let processed = match mode {
        "bw" => {
            let g = img.grayscale().adjust_contrast(32.0).brighten(10);
            DynamicImage::ImageRgb8(g.to_rgb8())
        }
        "scan" => img.adjust_contrast(18.0).brighten(8).unsharpen(1.1, 4),
        _ => img,
    };

    let mut out = Cursor::new(Vec::new());
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 88);
    enc.encode_image(&processed.to_rgb8()).map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

// ==================== SHELL / EXPLORER / URL ====================
pub fn reveal_in_explorer(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    let norm = path.to_string_lossy().to_string();
    if path.is_dir() {
        Command::new("explorer").arg(&norm).spawn().is_ok()
    } else {
        Command::new("explorer").arg(format!("/select,{norm}")).spawn().is_ok()
    }
}

pub fn open_url_on_pc(url: &str) -> Result<String, String> {
    let clean = url.trim();
    if clean.is_empty() {
        return Err("Empty URL".to_string());
    }
    let final_url = if clean.starts_with("http://") || clean.starts_with("https://") {
        clean.to_string()
    } else {
        format!("https://{clean}")
    };
    Command::new("cmd")
        .args(["/C", "start", "", &final_url])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(final_url)
}

pub fn launch_app_on_pc(target: &str) -> Result<(), String> {
    let clean = target.trim();
    if clean.is_empty() {
        return Err("Empty target".to_string());
    }
    Command::new("cmd")
        .args(["/C", "start", "", clean])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

// ==================== LAN INTERFACE DETECTION ====================
fn interface_priority(name: &str, ip: Ipv4Addr, has_gateway: bool) -> i32 {
    if ip.is_loopback() || ip.is_link_local() {
        return -1000;
    }
    let low = name.to_lowercase();
    let mut score = 0;
    let oct = ip.octets();
    if oct[0] == 192 && oct[1] == 168 {
        score += 100;
    } else if oct[0] == 10 {
        score += 80;
    } else if ip.is_private() {
        score += 60;
    } else {
        score += 10;
    }

    if has_gateway {
        score += 50;
    }

    if ["wi-fi", "wifi", "wlan", "wireless"].iter().any(|k| low.contains(k)) {
        score += 40;
    } else if low.contains("ethernet")
        && !["vethernet", "virtual", "radmin", "vpn", "hyper-v", "wsl"]
            .iter()
            .any(|k| low.contains(k))
    {
        score += 35;
    }

    if [
        "radmin", "hamachi", "zerotier", "tailscale", "vpn", "vethernet", "wsl", "docker",
        "vmware", "virtualbox", "virtual", "loopback", "tap-", "tun", "nordlynx", "wireguard",
        "proton", "openvpn", "cloudflare", "warp", "bluetooth", "hyper-v",
    ]
    .iter()
    .any(|k| low.contains(k))
    {
        score -= 120;
    }
    score
}

pub fn get_lan_interfaces() -> Vec<LanInterface> {
    let mut results = Vec::new();
    let flags = GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER
        | GAA_FLAG_INCLUDE_GATEWAYS;
    let mut buf_len: u32 = 16384;
    let mut buf = vec![0u8; buf_len as usize];

    unsafe {
        let mut ret = GetAdaptersAddresses(
            AF_INET.0 as u32,
            flags,
            None,
            Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
            &mut buf_len,
        );
        if ret == 111 {
            // ERROR_BUFFER_OVERFLOW
            buf.resize(buf_len as usize, 0);
            ret = GetAdaptersAddresses(
                AF_INET.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut buf_len,
            );
        }
        if ret == 0 {
            let mut ptr = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
            while !ptr.is_null() {
                let adapter = &*ptr;
                // OperStatus == 1 (IfOperStatusUp)
                if adapter.OperStatus.0 == 1 {
                    let friendly = if !adapter.FriendlyName.is_null() {
                        pwstr_to_string(adapter.FriendlyName)
                    } else {
                        "Adapter".to_string()
                    };
                    let has_gateway = !adapter.FirstGatewayAddress.is_null();
                    let mut ua = adapter.FirstUnicastAddress;
                    while !ua.is_null() {
                        let addr_ref = &*ua;
                        let sa = addr_ref.Address.lpSockaddr;
                        if !sa.is_null() && (*sa).sa_family == AF_INET {
                            let sin = &*(sa as *const SOCKADDR_IN);
                            let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr));
                            if !ip.is_loopback() && !ip.is_link_local() {
                                let score = interface_priority(&friendly, ip, has_gateway);
                                let prefix_len = if addr_ref.OnLinkPrefixLength > 0 && addr_ref.OnLinkPrefixLength <= 32 {
                                    addr_ref.OnLinkPrefixLength
                                } else {
                                    24
                                };
                                results.push(LanInterface {
                                    name: friendly.clone(),
                                    ip: ip.to_string(),
                                    score,
                                    recommended: false,
                                    prefix_len,
                                });
                            }
                        }
                        ua = addr_ref.Next;
                    }
                }
                ptr = adapter.Next;
            }
        }
    }

    results.sort_by(|a, b| b.score.cmp(&a.score));
    if let Some(first) = results.first_mut() {
        first.recommended = true;
    } else {
        results.push(LanInterface {
            name: "Localhost".to_string(),
            ip: "127.0.0.1".to_string(),
            score: 0,
            recommended: true,
            prefix_len: 8,
        });
    }
    results
}

pub fn get_safe_lan_interfaces() -> Vec<LanInterface> {
    let safe: Vec<LanInterface> = get_lan_interfaces()
        .into_iter()
        .filter(|i| i.score >= 50)
        .collect();
    if safe.is_empty() {
        vec![LanInterface {
            name: "Localhost".to_string(),
            ip: "127.0.0.1".to_string(),
            score: 0,
            recommended: true,
            prefix_len: 8,
        }]
    } else {
        safe
    }
}

pub fn is_allowed_lan_ip(ip_str: &str) -> bool {
    if ip_str == "127.0.0.1" || ip_str == "::1" || ip_str == "localhost" {
        return true;
    }
    let Ok(IpAddr::V4(addr)) = ip_str.parse::<IpAddr>() else {
        return false;
    };
    if addr.is_loopback() {
        return true;
    }
    let client_u32 = u32::from(addr);
    for ifc in get_safe_lan_interfaces() {
        if let Ok(IpAddr::V4(ifc_ip)) = ifc.ip.parse::<IpAddr>() {
            if !ifc_ip.is_loopback() {
                let prefix = ifc.prefix_len.clamp(8, 30);
                let mask = !0u32 << (32 - prefix);
                if (client_u32 & mask) == (u32::from(ifc_ip) & mask) {
                    return true;
                }
            }
        }
    }
    false
}

unsafe fn pwstr_to_string(pw: PWSTR) -> String {
    if pw.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *pw.0.add(len) != 0 {
        len += 1;
        if len > 260 {
            break;
        }
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(pw.0, len))
}

pub fn pick_folder_dialog(initial_dir: Option<&Path>) -> Option<PathBuf> {
    pick_folder_dialog_titled("Select WarpDrop Folder", initial_dir)
}

pub fn pick_folder_dialog_titled(title: &str, initial_dir: Option<&Path>) -> Option<PathBuf> {
    let init_owned = initial_dir.map(|p| p.to_path_buf());
    let title_owned = title.to_string();
    thread::spawn(move || unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let need_uninit = hr.is_ok();
        let chosen = (|| -> Option<PathBuf> {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let opts = dialog.GetOptions().unwrap_or_default();
            let _ = dialog.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST);
            let title_w = to_wide_null(&title_owned);
            let _ = dialog.SetTitle(PCWSTR(title_w.as_ptr()));
            if let Some(ref init_path) = init_owned {
                if init_path.is_dir() {
                    let path_w = to_wide_null(&init_path.to_string_lossy());
                    if let Ok(folder_item) =
                        SHCreateItemFromParsingName::<PCWSTR, _, IShellItem>(PCWSTR(path_w.as_ptr()), None)
                    {
                        let _ = dialog.SetFolder(&folder_item);
                    }
                }
            }
            if dialog.Show(HWND(std::ptr::null_mut())).is_err() {
                return None;
            }
            let result = dialog.GetResult().ok()?;
            let pw = result.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let s = pwstr_to_string(pw);
            CoTaskMemFree(Some(pw.0 as *const _));
            if s.is_empty() {
                None
            } else {
                Some(PathBuf::from(s))
            }
        })();
        if need_uninit {
            CoUninitialize();
        }
        chosen
    })
    .join()
    .ok()
    .flatten()
}

pub struct SingleInstanceGuard(HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

unsafe extern "system" fn focus_existing_cb(hwnd: HWND, _lparam: LPARAM) -> BOOL {
    let mut buf = [0u16; 128];
    let len = GetWindowTextW(hwnd, &mut buf);
    if len > 0 {
        let title = String::from_utf16_lossy(&buf[..len as usize]);
        if title == "WarpGate" || title.starts_with("WarpGate —") {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
            return BOOL(0);
        }
    }
    BOOL(1)
}

/// Ensures only one WarpGate instance runs at a time; if already running,
/// brings the existing window (even if hidden in System Tray) to the foreground.
pub fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(
            attrs: *const std::ffi::c_void,
            initial_owner: i32,
            name: *const u16,
        ) -> *mut std::ffi::c_void;
    }
    let name = to_wide_null("Local\\WarpGate_Desktop_SingleInstance_v1");
    unsafe {
        let raw = CreateMutexW(std::ptr::null(), 1, name.as_ptr());
        if raw.is_null() {
            return None;
        }
        let handle = HANDLE(raw);
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            let _ = EnumWindows(Some(focus_existing_cb), LPARAM(0));
            return None;
        }
        Some(SingleInstanceGuard(handle))
    }
}

#[allow(dead_code)]
fn _pcwstr_unused(_: PCWSTR) {}

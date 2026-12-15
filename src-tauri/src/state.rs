use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::Local;
use rand::Rng;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Notify};
use tokio_util::sync::CancellationToken;

use crate::audio_stream::LoopbackAudioStreamer;
use crate::win_controls;

pub const HTTP_PORT: u16 = 8765;
pub const HTTPS_PORT: u16 = 8764;
pub const MAX_PIN_FAILS: usize = 5;
pub const LOCKOUT_SECONDS: u64 = 300;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MacroButton {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub value: String,
    pub color: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipItem {
    pub id: String,
    pub text: String,
    pub source: String,
    pub device: String,
    pub is_url: bool,
    pub time: String,
    pub ts: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DropFileItem {
    pub name: String,
    pub size: u64,
    pub mtime: f64,
    pub time: String,
    pub kind: String,
    pub origin: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PhoneInfo {
    pub id: String,
    pub ip: String,
    pub name: String,
    pub os: String,
    pub connected_at: String,
    pub camera_active: bool,
    pub tabs: usize,
}

#[derive(Debug, Clone)]
pub struct RawPhoneConn {
    #[allow(dead_code)]
    pub conn_id: String,
    pub ip: String,
    pub name: String,
    pub os: String,
    pub connected_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingDeviceView {
    pub ip: String,
    pub name: String,
    pub os: String,
    pub time: String,
}

pub struct PendingApproval {
    pub ip: String,
    pub name: String,
    pub os: String,
    pub time: String,
    pub notify: Arc<Notify>,
    pub decision: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimerStatus {
    pub active: bool,
    pub remaining: u64,
    pub mode: String,
}

pub struct RuntimeData {
    pub pin: String,
    pub auto_sync_pc_clip: bool,
    pub auto_copy_from_phone: bool,
    pub last_pc_clip: String,
    pub clips: VecDeque<ClipItem>,
    pub file_origins: HashMap<String, String>,
    pub macros: Vec<MacroButton>,
    pub device_names: HashMap<String, String>,
    pub trusted_ips: HashSet<String>,
    pub denied_ips: HashSet<String>,
    pub pending_approvals: HashMap<String, PendingApproval>,
    pub pin_failures: HashMap<String, Vec<f64>>,
    pub pin_lockouts: HashMap<String, f64>,
    pub phone_conns: HashMap<String, RawPhoneConn>,
    pub cam_live: bool,
    pub cam_owner_ip: String,
    pub cam_owner_name: String,
    pub last_cam_frame: Vec<u8>,
    pub timer_end: f64,
    pub timer_mode: String,
    pub https_ready: bool,
    pub ca_cert_path: Option<PathBuf>,
    pub server_running: bool,
    pub server_cancel: Option<CancellationToken>,
    pub drop_dir: PathBuf,
    pub pending_zips: HashMap<String, (PathBuf, String, f64)>,
}

pub struct AppState {
    pub config_dir: PathBuf,
    pub default_drop_dir: PathBuf,
    pub hostname: String,
    pub data: Mutex<RuntimeData>,
    pub desktop_tx: broadcast::Sender<String>,
    pub phone_tx: broadcast::Sender<String>,
    pub cam_tx: broadcast::Sender<Vec<u8>>,
    pub kick_tx: broadcast::Sender<String>,
    pub shell_sync_tx: broadcast::Sender<()>,
    pub audio_streamer: Arc<LoopbackAudioStreamer>,
}

pub fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn now_clock_str() -> String {
    Local::now().format("%-I:%M %p").to_string()
}

pub fn gen_pin(len: usize) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
        .collect()
}

pub fn gen_id() -> String {
    let mut rng = rand::thread_rng();
    format!("{:08x}", rng.gen::<u32>())
}

fn default_macros() -> Vec<MacroButton> {
    let entries = [
        ("m_play", "Play / Pause", "action", "play_pause", "#5865f2"),
        ("m_mute", "Mute PC", "action", "mute", "#4e5058"),
        ("m_shot", "Screenshot", "action", "screenshot_save", "#23a55a"),
        ("m_dmute", "Discord Mute", "hotkey", "ctrl+shift+m", "#5865f2"),
        ("m_ddeaf", "Discord Deaf", "hotkey", "ctrl+shift+d", "#4e5058"),
        ("m_yt", "YouTube", "url", "https://www.youtube.com", "#da373c"),
        ("m_task", "Task Mgr", "hotkey", "ctrl+shift+esc", "#4e5058"),
        ("m_paint", "Paint", "app", "mspaint.exe", "#d97706"),
        ("m_calc", "Calculator", "app", "calc.exe", "#4e5058"),
        ("m_desk", "Desktop", "action", "show_desktop", "#4e5058"),
        ("m_alt", "Switch App", "action", "alt_tab", "#4e5058"),
        ("m_lock", "Lock PC", "action", "lock_pc", "#da373c"),
    ];
    entries
        .iter()
        .map(|(id, label, kind, value, color)| MacroButton {
            id: id.to_string(),
            label: label.to_string(),
            kind: kind.to_string(),
            value: value.to_string(),
            color: color.to_string(),
        })
        .collect()
}

pub fn prettify_model(raw: &str) -> String {
    let clean = raw.trim().trim_matches('"');
    if clean.is_empty() || clean.eq_ignore_ascii_case("K") {
        return String::new();
    }
    let up = clean.to_uppercase();
    let map = [
        ("SM-S938", "Galaxy S25 Ultra"),
        ("SM-S936", "Galaxy S25+"),
        ("SM-S931", "Galaxy S25"),
        ("SM-S928", "Galaxy S24 Ultra"),
        ("SM-S926", "Galaxy S24+"),
        ("SM-S921", "Galaxy S24"),
        ("SM-S918", "Galaxy S23 Ultra"),
        ("SM-S916", "Galaxy S23+"),
        ("SM-S911", "Galaxy S23"),
        ("SM-S908", "Galaxy S22 Ultra"),
        ("SM-S906", "Galaxy S22+"),
        ("SM-S901", "Galaxy S22"),
        ("SM-G998", "Galaxy S21 Ultra"),
        ("SM-G991", "Galaxy S21"),
        ("SM-S711", "Galaxy S23 FE"),
        ("SM-S721", "Galaxy S24 FE"),
        ("SM-A556", "Galaxy A55"),
        ("SM-A546", "Galaxy A54"),
        ("SM-A536", "Galaxy A53"),
        ("SM-A356", "Galaxy A35"),
        ("SM-A346", "Galaxy A34"),
        ("SM-A155", "Galaxy A15"),
        ("SM-A156", "Galaxy A15 5G"),
        ("SM-F956", "Galaxy Z Fold6"),
        ("SM-F946", "Galaxy Z Fold5"),
        ("SM-F741", "Galaxy Z Flip6"),
        ("SM-F731", "Galaxy Z Flip5"),
    ];
    for (prefix, friendly) in map {
        if up.starts_with(prefix) {
            return friendly.to_string();
        }
    }
    clean.chars().take(30).collect()
}

pub fn parse_device_os(ua: &str, ch_platform: &str) -> String {
    let u = ua.to_lowercase();
    let p = ch_platform.trim().trim_matches('"').to_lowercase();
    if u.contains("iphone") || u.contains("ipad") || u.contains("macintosh") || p == "ios" || p == "macos" {
        "apple".to_string()
    } else if u.contains("android") || p == "android" {
        "android".to_string()
    } else if u.contains("windows") || p == "windows" {
        "windows".to_string()
    } else {
        "other".to_string()
    }
}

pub fn parse_device_name(ua: &str, ch_model: &str) -> String {
    let hint = prettify_model(ch_model);
    if !hint.is_empty() {
        return hint;
    }
    let u = ua.to_lowercase();
    if u.contains("iphone") {
        return "iPhone".to_string();
    }
    if u.contains("ipad") {
        return "iPad".to_string();
    }
    if u.contains("android") {
        // Parse "; MODEL Build/" or "; MODEL)"
        if let Some(idx) = u.find("android") {
            let tail = &ua[idx..];
            if let Some(close) = tail.find(')') {
                let inner = &tail[..close];
                if let Some(last_semi) = inner.rfind(';') {
                    let candidate = inner[last_semi + 1..].split("Build").next().unwrap_or("").trim();
                    let pretty = prettify_model(candidate);
                    if !pretty.is_empty() {
                        return pretty;
                    }
                }
            }
        }
        return "Android Phone".to_string();
    }
    if u.contains("macintosh") {
        return "Mac".to_string();
    }
    if u.contains("windows") {
        return "Windows PC".to_string();
    }
    "Phone".to_string()
}

pub fn safe_filename(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("upload.bin")
        .trim();
    let cleaned: String = base
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 32 {
                '_'
            } else {
                c
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        format!("file_{}.bin", now_unix() as u64)
    } else {
        cleaned
    }
}

pub fn file_kind(filename: &str) -> String {
    let ext = Path::new(filename)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "jfif" | "gif" | "webp" | "avif" | "bmp" | "svg" | "heic" => "image",
        "mp4" | "mov" | "webm" | "mkv" | "avi" => "video",
        "mp3" | "wav" | "ogg" | "m4a" | "aac" | "flac" => "audio",
        "pdf" => "pdf",
        "zip" | "rar" | "7z" | "tar" | "gz" => "archive",
        "py" | "rs" | "js" | "ts" | "json" | "html" | "css" | "md" | "txt" | "csv" | "log" | "docx" | "xlsx" => "doc",
        _ => "file",
    }
    .to_string()
}

impl AppState {
    pub fn new() -> Arc<Self> {
        let config_dir = dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("WarpGate");
        let default_drop_dir = dirs::download_dir()
            .unwrap_or_else(|| config_dir.clone())
            .join("WarpDrop");
        let _ = fs::create_dir_all(&config_dir);

        let saved_drop_dir = fs::read_to_string(config_dir.join("config.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v.get("drop_dir").and_then(|x| x.as_str()).map(PathBuf::from))
            .filter(|p| !p.as_os_str().is_empty());

        let drop_dir = match saved_drop_dir {
            Some(p) if fs::create_dir_all(&p).is_ok() => p,
            _ => {
                let _ = fs::create_dir_all(&default_drop_dir);
                default_drop_dir.clone()
            }
        };

        let macros_path = config_dir.join("macros.json");
        let macros: Vec<MacroButton> = fs::read_to_string(&macros_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .filter(|v: &Vec<MacroButton>| !v.is_empty())
            .unwrap_or_else(|| {
                let d = default_macros();
                if let Ok(j) = serde_json::to_string_pretty(&d) {
                    let _ = fs::write(&macros_path, j);
                }
                d
            });

        let device_names: HashMap<String, String> = fs::read_to_string(config_dir.join("devices.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        let trusted_ips: HashSet<String> = fs::read_to_string(config_dir.join("trusted_devices.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
            .map(|v| v.into_iter().collect())
            .unwrap_or_default();

        let hostname = sysinfo::System::host_name().unwrap_or_else(|| "Windows PC".to_string());
        let (desktop_tx, _) = broadcast::channel(64);
        let (phone_tx, _) = broadcast::channel(64);
        let (cam_tx, _) = broadcast::channel(8);
        let (kick_tx, _) = broadcast::channel(16);
        let (shell_sync_tx, _) = broadcast::channel(32);

        Arc::new(Self {
            config_dir,
            default_drop_dir,
            hostname,
            data: Mutex::new(RuntimeData {
                pin: gen_pin(6),
                auto_sync_pc_clip: true,
                auto_copy_from_phone: true,
                last_pc_clip: String::new(),
                clips: VecDeque::with_capacity(64),
                file_origins: HashMap::new(),
                macros,
                device_names,
                trusted_ips,
                denied_ips: HashSet::new(),
                pending_approvals: HashMap::new(),
                pin_failures: HashMap::new(),
                pin_lockouts: HashMap::new(),
                phone_conns: HashMap::new(),
                cam_live: false,
                cam_owner_ip: String::new(),
                cam_owner_name: String::new(),
                last_cam_frame: Vec::new(),
                timer_end: 0.0,
                timer_mode: String::new(),
                https_ready: false,
                ca_cert_path: None,
                server_running: false,
                server_cancel: None,
                drop_dir,
                pending_zips: HashMap::new(),
            }),
            desktop_tx,
            phone_tx,
            cam_tx,
            kick_tx,
            shell_sync_tx,
            audio_streamer: Arc::new(LoopbackAudioStreamer::new()),
        })
    }

    pub fn notify_shell_sync(&self) {
        let _ = self.shell_sync_tx.send(());
    }

    pub fn drop_dir(&self) -> PathBuf {
        self.data.lock().unwrap().drop_dir.clone()
    }

    pub fn set_drop_dir(&self, new_dir: PathBuf) -> Result<PathBuf, String> {
        if new_dir.as_os_str().is_empty() {
            return Err("Folder path is empty".to_string());
        }
        fs::create_dir_all(&new_dir).map_err(|e| format!("Cannot access folder: {e}"))?;
        if !new_dir.is_dir() {
            return Err("Selected path is not a folder".to_string());
        }
        {
            let mut d = self.data.lock().unwrap();
            d.drop_dir = new_dir.clone();
            d.file_origins.clear();
        }
        let cfg = serde_json::json!({ "drop_dir": new_dir.to_string_lossy() });
        if let Ok(j) = serde_json::to_string_pretty(&cfg) {
            let _ = fs::write(self.config_dir.join("config.json"), j);
        }
        let files = self.list_drop_files();
        let dir_str = new_dir.to_string_lossy().to_string();
        self.broadcast_all(&serde_json::json!({
            "type": "files_updated",
            "files": files,
            "drop_dir": dir_str
        }));
        self.broadcast_desktop(&serde_json::json!({
            "type": "drop_dir_updated",
            "drop_dir": dir_str
        }));
        self.notify_shell_sync();
        Ok(new_dir)
    }

    pub fn reset_drop_dir(&self) -> Result<PathBuf, String> {
        self.set_drop_dir(self.default_drop_dir.clone())
    }

    pub fn save_macros(&self, macros: &[MacroButton]) {
        if let Ok(j) = serde_json::to_string_pretty(macros) {
            let _ = fs::write(self.config_dir.join("macros.json"), j);
        }
    }

    pub fn save_device_names(&self, map: &HashMap<String, String>) {
        if let Ok(j) = serde_json::to_string_pretty(map) {
            let _ = fs::write(self.config_dir.join("devices.json"), j);
        }
    }

    pub fn save_trusted_ips(&self, ips: &HashSet<String>) {
        let mut sorted: Vec<String> = ips.iter().cloned().collect();
        sorted.sort();
        if let Ok(j) = serde_json::to_string_pretty(&sorted) {
            let _ = fs::write(self.config_dir.join("trusted_devices.json"), j);
        }
    }

    pub fn unique_drop_name(&self, raw_safe: &str) -> String {
        let p = Path::new(raw_safe);
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
        let ext = p.extension().and_then(|s| s.to_str()).map(|e| format!(".{e}")).unwrap_or_default();
        let mut candidate = raw_safe.to_string();
        let mut counter = 1u32;
        let dir = self.drop_dir();
        while dir.join(&candidate).exists() {
            candidate = format!("{stem} ({counter}){ext}");
            counter += 1;
        }
        candidate
    }

    pub fn list_drop_files(&self) -> Vec<DropFileItem> {
        let (dir, origins) = {
            let d = self.data.lock().unwrap();
            (d.drop_dir.clone(), d.file_origins.clone())
        };
        let mut items = Vec::new();
        if let Ok(rd) = fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let Ok(meta) = entry.metadata() else { continue };
                if !meta.is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                let mtime_sys = meta.modified().unwrap_or(UNIX_EPOCH);
                let mtime = mtime_sys
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                let dt: chrono::DateTime<Local> = mtime_sys.into();
                items.push(DropFileItem {
                    kind: file_kind(&name),
                    origin: origins.get(&name).cloned().unwrap_or_else(|| "pc".to_string()),
                    name,
                    size: meta.len(),
                    mtime,
                    time: dt.format("%-I:%M %p").to_string(),
                });
            }
        }
        items.sort_by(|a, b| b.mtime.partial_cmp(&a.mtime).unwrap_or(std::cmp::Ordering::Equal));
        items
    }

    pub fn connected_phones_locked(d: &RuntimeData) -> Vec<PhoneInfo> {
        let mut merged: HashMap<String, PhoneInfo> = HashMap::new();
        for conn in d.phone_conns.values() {
            let saved = d.device_names.get(&conn.ip).cloned().unwrap_or_default();
            if let Some(existing) = merged.get_mut(&conn.ip) {
                existing.tabs += 1;
                if saved.is_empty()
                    && matches!(existing.name.as_str(), "Android Phone" | "Phone" | "iPhone")
                    && !matches!(conn.name.as_str(), "Android Phone" | "Phone")
                {
                    existing.name = conn.name.clone();
                }
                if existing.os == "other" && conn.os != "other" {
                    existing.os = conn.os.clone();
                }
            } else {
                merged.insert(
                    conn.ip.clone(),
                    PhoneInfo {
                        id: conn.ip.clone(),
                        ip: conn.ip.clone(),
                        name: if saved.is_empty() { conn.name.clone() } else { saved },
                        os: conn.os.clone(),
                        connected_at: conn.connected_at.clone(),
                        camera_active: d.cam_live && d.cam_owner_ip == conn.ip,
                        tabs: 1,
                    },
                );
            }
        }
        merged.into_values().collect()
    }

    pub fn timer_status_locked(d: &RuntimeData) -> TimerStatus {
        if d.timer_end <= 0.0 {
            return TimerStatus { active: false, remaining: 0, mode: String::new() };
        }
        let rem = (d.timer_end - now_unix()).round();
        if rem <= 0.0 {
            TimerStatus { active: false, remaining: 0, mode: String::new() }
        } else {
            TimerStatus { active: true, remaining: rem as u64, mode: d.timer_mode.clone() }
        }
    }

    pub fn pending_list_locked(d: &RuntimeData) -> Vec<PendingDeviceView> {
        d.pending_approvals
            .values()
            .map(|p| PendingDeviceView {
                ip: p.ip.clone(),
                name: p.name.clone(),
                os: p.os.clone(),
                time: p.time.clone(),
            })
            .collect()
    }

    pub fn is_locked_out_locked(d: &mut RuntimeData, ip: &str) -> u64 {
        if let Some(&until) = d.pin_lockouts.get(ip) {
            let rem = until - now_unix();
            if rem > 0.0 {
                return rem.ceil() as u64;
            }
            d.pin_lockouts.remove(ip);
        }
        0
    }

    pub fn record_pin_fail_locked(d: &mut RuntimeData, ip: &str) -> u64 {
        let now = now_unix();
        let entry = d.pin_failures.entry(ip.to_string()).or_default();
        entry.retain(|&t| now - t < LOCKOUT_SECONDS as f64);
        entry.push(now);
        if entry.len() >= MAX_PIN_FAILS {
            d.pin_lockouts.insert(ip.to_string(), now + LOCKOUT_SECONDS as f64);
            entry.clear();
            return LOCKOUT_SECONDS;
        }
        0
    }

    pub fn clear_pin_fails_locked(d: &mut RuntimeData, ip: &str) {
        d.pin_failures.remove(ip);
        d.pin_lockouts.remove(ip);
    }

    pub fn is_trusted_locked(d: &RuntimeData, ip: &str) -> bool {
        ip == "127.0.0.1" || ip == "::1" || ip == "localhost" || d.trusted_ips.contains(ip)
    }

    pub fn add_clip(&self, text: &str, source: &str, device: &str) -> ClipItem {
        let clean = text.trim().to_string();
        let mut d = self.data.lock().unwrap();
        if let Some(front) = d.clips.front() {
            if front.text == clean {
                return front.clone();
            }
        }
        let low = clean.to_lowercase();
        let is_url = (low.starts_with("http://") || low.starts_with("https://")) && !clean.contains(char::is_whitespace);
        let item = ClipItem {
            id: gen_id(),
            text: clean,
            source: source.to_string(),
            device: if device.is_empty() {
                if source == "pc" { self.hostname.clone() } else { "Phone".to_string() }
            } else {
                device.to_string()
            },
            is_url,
            time: now_clock_str(),
            ts: now_unix(),
        };
        d.clips.push_front(item.clone());
        while d.clips.len() > 60 {
            d.clips.pop_back();
        }
        item
    }

    pub fn summary_json(&self) -> serde_json::Value {
        let files = self.list_drop_files();
        let ifaces = win_controls::get_safe_lan_interfaces();
        let mons = win_controls::list_monitors();
        let d = self.data.lock().unwrap();
        serde_json::json!({
            "hostname": self.hostname,
            "port": HTTP_PORT,
            "https_port": if d.https_ready { HTTPS_PORT } else { 0 },
            "pin": d.pin,
            "server_running": d.server_running,
            "interfaces": ifaces,
            "monitors": mons,
            "drop_dir": d.drop_dir.to_string_lossy(),
            "auto_sync_pc_clip": d.auto_sync_pc_clip,
            "auto_copy_from_phone": d.auto_copy_from_phone,
            "phones": Self::connected_phones_locked(&d),
            "pending": Self::pending_list_locked(&d),
            "files": files,
            "clips": d.clips,
            "macros": d.macros,
            "timer": Self::timer_status_locked(&d),
            "cam_live": d.cam_live,
            "cam_owner_name": d.cam_owner_name,
            "cam_owner_ip": d.cam_owner_ip,
        })
    }

    pub fn broadcast_all(&self, val: &serde_json::Value) {
        let s = val.to_string();
        let _ = self.desktop_tx.send(s.clone());
        let _ = self.phone_tx.send(s);
    }

    pub fn broadcast_desktop(&self, val: &serde_json::Value) {
        let _ = self.desktop_tx.send(val.to_string());
    }

    pub fn broadcast_phone(&self, val: &serde_json::Value) {
        let _ = self.phone_tx.send(val.to_string());
    }
}

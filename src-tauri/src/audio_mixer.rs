use std::collections::HashMap;
use std::path::Path;

use serde::Serialize;
use windows::core::{Interface, GUID, PWSTR};
use windows::Win32::Foundation::{CloseHandle, S_OK};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioSessionControl2, IAudioSessionManager2, IMMDevice,
    IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};

#[derive(Debug, Clone, Serialize)]
pub struct MixerSession {
    pub id: String,
    pub name: String,
    pub process: String,
    pub volume: i32,
    pub muted: bool,
    pub is_master: bool,
}

fn friendly_audio_name(proc_name: &str) -> String {
    match proc_name.to_lowercase().as_str() {
        "chrome.exe" => "Google Chrome".to_string(),
        "msedge.exe" => "Microsoft Edge".to_string(),
        "firefox.exe" => "Firefox".to_string(),
        "opera.exe" => "Opera".to_string(),
        "brave.exe" => "Brave".to_string(),
        "discord.exe" => "Discord".to_string(),
        "spotify.exe" => "Spotify".to_string(),
        "steam.exe" | "steamwebhelper.exe" => "Steam".to_string(),
        "vlc.exe" => "VLC Media Player".to_string(),
        "robloxplayerbeta.exe" => "Roblox".to_string(),
        "nvcontainer.exe" => "NVIDIA".to_string(),
        "obs64.exe" => "OBS Studio".to_string(),
        "teams.exe" | "ms-teams.exe" => "Microsoft Teams".to_string(),
        "zoom.exe" => "Zoom".to_string(),
        "whatsapp.exe" => "WhatsApp".to_string(),
        "telegram.exe" => "Telegram".to_string(),
        "code.exe" => "VS Code".to_string(),
        "valorant-win64-shipping.exe" => "VALORANT".to_string(),
        "cs2.exe" => "Counter-Strike 2".to_string(),
        "league of legends.exe" => "League of Legends".to_string(),
        _ => {
            let stem = Path::new(proc_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(proc_name);
            let mut chars = stem.chars();
            match chars.next() {
                Some(first) if stem.chars().all(|c| !c.is_uppercase()) => {
                    first.to_uppercase().collect::<String>() + chars.as_str()
                }
                _ => stem.to_string(),
            }
        }
    }
}

fn process_name_from_pid(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 520];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if ok && size > 0 {
            let full = String::from_utf16_lossy(&buf[..size as usize]);
            let file_name = Path::new(&full)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&full)
                .to_string();
            if !file_name.is_empty() {
                return Some(file_name);
            }
        }
    }
    None
}

struct ComGuard;
impl ComGuard {
    fn new() -> Self {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        ComGuard
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

unsafe fn collect_active_render_devices(enumerator: &IMMDeviceEnumerator) -> Vec<IMMDevice> {
    let mut devices = Vec::new();
    let mut default_id = String::new();
    if let Ok(def) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
        if let Ok(pw) = def.GetId() {
            default_id = pw.to_string().unwrap_or_default();
        }
        devices.push(def);
    }
    if let Ok(col) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) {
        let n = col.GetCount().unwrap_or(0);
        for i in 0..n {
            if let Ok(dev) = col.Item(i) {
                let id = dev.GetId().ok().and_then(|p| p.to_string().ok()).unwrap_or_default();
                if id.is_empty() || id != default_id {
                    devices.push(dev);
                }
            }
        }
    }
    devices
}

pub fn get_mixer_sessions() -> Vec<MixerSession> {
    let _com = ComGuard::new();
    let mut items = Vec::new();

    unsafe {
        let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return items;
        };

        let devices = collect_active_render_devices(&enumerator);
        if devices.is_empty() {
            return items;
        }

        // 1. Master Volume (default playback endpoint)
        if let Ok(master) = devices[0].Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
            let vol = master.GetMasterVolumeLevelScalar().unwrap_or(1.0);
            let muted = master.GetMute().map(|b| b.as_bool()).unwrap_or(false);
            items.push(MixerSession {
                id: "__master__".to_string(),
                name: "Master Volume".to_string(),
                process: "master".to_string(),
                volume: (vol * 100.0).round() as i32,
                muted,
                is_master: true,
            });
        }

        // 2. Per-App Audio Sessions across all active playback endpoints (supports Voicemeeter / multi-output)
        let mut grouped: HashMap<String, MixerSession> = HashMap::new();
        for device in &devices {
            let Ok(mgr) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            let Ok(sess_enum) = mgr.GetSessionEnumerator() else {
                continue;
            };
            let count = sess_enum.GetCount().unwrap_or(0);
            for idx in 0..count {
                let Ok(ctrl) = sess_enum.GetSession(idx) else { continue };
                let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else { continue };
                let Ok(simple_vol) = ctrl.cast::<ISimpleAudioVolume>() else { continue };

                // IsSystemSoundsSession returns S_OK (0) ONLY for System Sounds, and S_FALSE (1) for apps!
                let is_sys = ctrl2.IsSystemSoundsSession() == S_OK;
                let pid = ctrl2.GetProcessId().unwrap_or(0);
                let (key, raw, display) = if is_sys || pid == 0 {
                    (
                        "__system__".to_string(),
                        "System Sounds".to_string(),
                        "System Sounds".to_string(),
                    )
                } else if let Some(pname) = process_name_from_pid(pid) {
                    let k = pname.to_lowercase();
                    let d = friendly_audio_name(&pname);
                    (k, pname, d)
                } else {
                    continue;
                };

                let vol = (simple_vol.GetMasterVolume().unwrap_or(1.0) * 100.0).round() as i32;
                let muted = simple_vol.GetMute().map(|b| b.as_bool()).unwrap_or(false);

                grouped.entry(key.clone()).or_insert(MixerSession {
                    id: key,
                    name: display,
                    process: raw,
                    volume: vol,
                    muted,
                    is_master: false,
                });
            }
        }

        let mut app_list: Vec<MixerSession> = grouped.into_values().collect();
        app_list.sort_by(|a, b| {
            (a.id == "__system__")
                .cmp(&(b.id == "__system__"))
                .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        items.extend(app_list);
    }

    items
}

pub fn set_session_volume(session_id: &str, volume: Option<i32>, muted: Option<bool>) -> bool {
    let _com = ComGuard::new();
    let ctx_guid = GUID::zeroed();

    unsafe {
        let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return false;
        };
        let devices = collect_active_render_devices(&enumerator);
        if devices.is_empty() {
            return false;
        }

        if session_id == "__master__" {
            let Ok(master) = devices[0].Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) else {
                return false;
            };
            if let Some(v) = volume {
                let scalar = (v as f32 / 100.0).clamp(0.0, 1.0);
                let _ = master.SetMasterVolumeLevelScalar(scalar, &ctx_guid);
            }
            if let Some(m) = muted {
                let _ = master.SetMute(m, &ctx_guid);
            }
            return true;
        }

        let mut updated = false;
        for device in &devices {
            let Ok(mgr) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            let Ok(sess_enum) = mgr.GetSessionEnumerator() else {
                continue;
            };
            let count = sess_enum.GetCount().unwrap_or(0);

            for idx in 0..count {
                let Ok(ctrl) = sess_enum.GetSession(idx) else { continue };
                let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else { continue };
                let Ok(simple_vol) = ctrl.cast::<ISimpleAudioVolume>() else { continue };

                let is_sys = ctrl2.IsSystemSoundsSession() == S_OK;
                let pid = ctrl2.GetProcessId().unwrap_or(0);
                let key = if is_sys || pid == 0 {
                    "__system__".to_string()
                } else if let Some(pname) = process_name_from_pid(pid) {
                    pname.to_lowercase()
                } else {
                    continue;
                };

                if key != session_id {
                    continue;
                }
                if let Some(v) = volume {
                    let scalar = (v as f32 / 100.0).clamp(0.0, 1.0);
                    let _ = simple_vol.SetMasterVolume(scalar, &ctx_guid);
                }
                if let Some(m) = muted {
                    let _ = simple_vol.SetMute(m, &ctx_guid);
                }
                updated = true;
            }
        }
        updated
    }
}

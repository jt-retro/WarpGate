use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use tokio::sync::broadcast;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
// KSDATAFORMAT_SUBTYPE_IEEE_FLOAT = {00000003-0000-0010-8000-00AA00389B71}
const SUBTYPE_IEEE_FLOAT_DATA1: u32 = 0x00000003;

pub struct LoopbackAudioStreamer {
    tx: broadcast::Sender<Vec<u8>>,
    subscribers: Arc<AtomicUsize>,
    stop_flag: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    pub sample_rate: Arc<AtomicU32>,
    pub channels: Arc<AtomicU16>,
    pub last_error: Arc<Mutex<String>>,
}

impl LoopbackAudioStreamer {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(32);
        Self {
            tx,
            subscribers: Arc::new(AtomicUsize::new(0)),
            stop_flag: Arc::new(AtomicBool::new(false)),
            running: Arc::new(AtomicBool::new(false)),
            sample_rate: Arc::new(AtomicU32::new(48000)),
            channels: Arc::new(AtomicU16::new(2)),
            last_error: Arc::new(Mutex::new(String::new())),
        }
    }

    pub fn subscribe(&self) -> AudioSubscription {
        let rx = self.tx.subscribe();
        let prev = self.subscribers.fetch_add(1, Ordering::SeqCst);
        if prev == 0 || !self.running.load(Ordering::SeqCst) {
            self.stop_flag.store(false, Ordering::SeqCst);
            if !self.running.swap(true, Ordering::SeqCst) {
                let tx = self.tx.clone();
                let stop_flag = self.stop_flag.clone();
                let running = self.running.clone();
                let rate_out = self.sample_rate.clone();
                let ch_out = self.channels.clone();
                let err_out = self.last_error.clone();
                thread::spawn(move || {
                    capture_thread(tx, stop_flag, running, rate_out, ch_out, err_out);
                });
            }
        }
        AudioSubscription {
            rx,
            subscribers: self.subscribers.clone(),
            stop_flag: self.stop_flag.clone(),
        }
    }
}

pub struct AudioSubscription {
    pub rx: broadcast::Receiver<Vec<u8>>,
    subscribers: Arc<AtomicUsize>,
    stop_flag: Arc<AtomicBool>,
}

impl Drop for AudioSubscription {
    fn drop(&mut self) {
        let prev = self.subscribers.fetch_sub(1, Ordering::SeqCst);
        if prev <= 1 {
            self.stop_flag.store(true, Ordering::SeqCst);
        }
    }
}

fn capture_thread(
    tx: broadcast::Sender<Vec<u8>>,
    stop_flag: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    rate_out: Arc<AtomicU32>,
    ch_out: Arc<AtomicU16>,
    err_out: Arc<Mutex<String>>,
) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    let res: Result<(), String> = (|| unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.to_string())?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| e.to_string())?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| e.to_string())?;

        let mix_ptr = client.GetMixFormat().map_err(|e| e.to_string())?;
        let wf = &*mix_ptr;
        let sample_rate = wf.nSamplesPerSec;
        let src_channels = wf.nChannels as usize;
        let out_channels = src_channels.min(2).max(1);
        let bits = wf.wBitsPerSample;
        let is_float = if wf.wFormatTag == WAVE_FORMAT_IEEE_FLOAT {
            true
        } else if wf.wFormatTag == WAVE_FORMAT_EXTENSIBLE {
            let ext = &*(mix_ptr as *const WAVEFORMATEXTENSIBLE);
            ext.SubFormat.data1 == SUBTYPE_IEEE_FLOAT_DATA1
        } else {
            false
        };

        rate_out.store(sample_rate, Ordering::SeqCst);
        ch_out.store(out_channels as u16, Ordering::SeqCst);

        // 40ms buffer duration in 100-ns units
        let hns_duration = 400_000i64;
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                hns_duration,
                0,
                mix_ptr as *const WAVEFORMATEX,
                None,
            )
            .map_err(|e| {
                CoTaskMemFree(Some(mix_ptr as *const _));
                e.to_string()
            })?;
        CoTaskMemFree(Some(mix_ptr as *const _));

        let capture: IAudioCaptureClient = client.GetService().map_err(|e| e.to_string())?;
        client.Start().map_err(|e| e.to_string())?;

        if let Ok(mut e) = err_out.lock() {
            e.clear();
        }

        let mut accum: Vec<u8> = Vec::with_capacity((sample_rate as usize / 25) * out_channels * 2);
        let target_bytes = (sample_rate as usize / 25) * out_channels * 2; // ~40ms chunks

        while !stop_flag.load(Ordering::SeqCst) {
            let mut pkt_len = capture.GetNextPacketSize().unwrap_or(0);
            if pkt_len == 0 {
                thread::sleep(Duration::from_millis(8));
                continue;
            }
            while pkt_len > 0 && !stop_flag.load(Ordering::SeqCst) {
                let mut data_ptr = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;
                if capture
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                    .is_err()
                {
                    break;
                }
                let frames = num_frames as usize;
                let silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;

                if silent || data_ptr.is_null() {
                    accum.resize(accum.len() + frames * out_channels * 2, 0);
                } else if is_float && bits == 32 {
                    let floats = std::slice::from_raw_parts(
                        data_ptr as *const f32,
                        frames * src_channels,
                    );
                    for f in 0..frames {
                        for c in 0..out_channels {
                            let s = floats[f * src_channels + c].clamp(-1.0, 1.0);
                            let i16_val = (s * 32767.0) as i16;
                            accum.extend_from_slice(&i16_val.to_le_bytes());
                        }
                    }
                } else if wf.wFormatTag == WAVE_FORMAT_PCM && bits == 16 {
                    let samples = std::slice::from_raw_parts(
                        data_ptr as *const i16,
                        frames * src_channels,
                    );
                    for f in 0..frames {
                        for c in 0..out_channels {
                            let i16_val = samples[f * src_channels + c];
                            accum.extend_from_slice(&i16_val.to_le_bytes());
                        }
                    }
                }

                let _ = capture.ReleaseBuffer(num_frames);

                if accum.len() >= target_bytes {
                    let chunk = std::mem::take(&mut accum);
                    let _ = tx.send(chunk);
                }

                pkt_len = capture.GetNextPacketSize().unwrap_or(0);
            }
        }

        let _ = client.Stop();
        Ok(())
    })();

    if let Err(err) = res {
        if let Ok(mut e) = err_out.lock() {
            *e = err;
        }
    }
    running.store(false, Ordering::SeqCst);
    unsafe {
        CoUninitialize();
    }
}

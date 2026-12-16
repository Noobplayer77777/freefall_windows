//! WASAPI microphone capture and voice playback (24 kHz mono PCM16, 40 ms chunks).
//!
//! Uses Windows Audio Session API (`IMMDeviceEnumerator` / `IAudioClient`) with
//! `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY`
//! so Windows handles sample-rate conversion and channel mixing directly to
//! 24 kHz mono 16-bit signed PCM.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
    eCapture, eConsole, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};

pub const SAMPLE_RATE: u32 = 24_000;
pub const CHANNELS: u16 = 1;
pub const BITS_PER_SAMPLE: u16 = 16;
/// 40 ms at 24 kHz mono 16-bit = 1920 bytes.
pub const CHUNK_BYTES: usize = (SAMPLE_RATE as usize * 40 / 1000) * 2;

const WAVE_FORMAT_PCM_TAG: u16 = 1;

fn pcm24k_format() -> WAVEFORMATEX {
    let block_align = CHANNELS * (BITS_PER_SAMPLE / 8);
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM_TAG,
        nChannels: CHANNELS,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * block_align as u32,
        nBlockAlign: block_align,
        wBitsPerSample: BITS_PER_SAMPLE,
        cbSize: 0,
    }
}

fn err(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |e| format!("audio: {what}: {e}")
}

/// Captures microphone audio into 40 ms 24 kHz mono PCM16 chunks.
pub struct MicCapture {
    stop: Arc<AtomicBool>,
    chunks: Arc<Mutex<VecDeque<Vec<u8>>>>,
    thread: Option<JoinHandle<()>>,
}

impl MicCapture {
    pub fn start() -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let chunks = Arc::new(Mutex::new(VecDeque::new()));
        let stop_bg = stop.clone();
        let chunks_bg = chunks.clone();
        let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();

        let thread = thread::spawn(move || {
            let res = capture_loop(stop_bg, chunks_bg, tx);
            if let Err(e) = res {
                eprintln!("{e}");
            }
        });

        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(MicCapture {
                stop,
                chunks,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                stop.store(true, Ordering::Relaxed);
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                let _ = thread.join();
                Err("audio: mic capture startup timed out".into())
            }
        }
    }

    pub fn drain(&self) -> Vec<Vec<u8>> {
        let mut guard = self.chunks.lock().unwrap();
        guard.drain(..).collect()
    }

    pub fn stop(mut self) -> Vec<Vec<u8>> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.drain()
    }
}

impl Drop for MicCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn capture_loop(
    stop: Arc<AtomicBool>,
    chunks: Arc<Mutex<VecDeque<Vec<u8>>>>,
    ready: std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    // SAFETY: COM MTA initialized on capture worker thread.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator = match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
            Ok(v) => v,
            Err(e) => {
                let msg = err("IMMDeviceEnumerator")(e);
                let _ = ready.send(Err(msg.clone()));
                return Err(msg);
            }
        };
        let device = match enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) {
            Ok(d) => d,
            Err(e) => {
                let msg = err("default mic")(e);
                let _ = ready.send(Err(msg.clone()));
                return Err(msg);
            }
        };
        let client: IAudioClient = match device.Activate(CLSCTX_ALL, None) {
            Ok(c) => c,
            Err(e) => {
                let msg = err("IAudioClient")(e);
                let _ = ready.send(Err(msg.clone()));
                return Err(msg);
            }
        };
        let fmt = pcm24k_format();
        let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        // 200 ms buffer (2_000_000 in 100-ns units).
        if let Err(e) = client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &fmt, None) {
            let msg = err("IAudioClient::Initialize")(e);
            let _ = ready.send(Err(msg.clone()));
            return Err(msg);
        }
        let capture: IAudioCaptureClient = match client.GetService() {
            Ok(c) => c,
            Err(e) => {
                let msg = err("IAudioCaptureClient")(e);
                let _ = ready.send(Err(msg.clone()));
                return Err(msg);
            }
        };
        if let Err(e) = client.Start() {
            let msg = err("IAudioClient::Start")(e);
            let _ = ready.send(Err(msg.clone()));
            return Err(msg);
        }
        let _ = ready.send(Ok(()));

        let mut pending: Vec<u8> = Vec::with_capacity(CHUNK_BYTES * 2);
        while !stop.load(Ordering::Relaxed) {
            while let Ok(packet_frames) = capture.GetNextPacketSize() {
                if packet_frames == 0 {
                    break;
                }
                let mut data_ptr = std::ptr::null_mut();
                let mut frames_read = 0u32;
                let mut buf_flags = 0u32;
                if capture
                    .GetBuffer(&mut data_ptr, &mut frames_read, &mut buf_flags, None, None)
                    .is_err()
                {
                    break;
                }
                let byte_len = frames_read as usize * 2;
                if !data_ptr.is_null() && byte_len > 0 {
                    // AUDCLNT_BUFFERFLAGS_SILENT = 0x2
                    if (buf_flags & 0x2) != 0 {
                        pending.resize(pending.len() + byte_len, 0);
                    } else {
                        let slice = std::slice::from_raw_parts(data_ptr, byte_len);
                        pending.extend_from_slice(slice);
                    }
                }
                let _ = capture.ReleaseBuffer(frames_read);
                while pending.len() >= CHUNK_BYTES {
                    let chunk: Vec<u8> = pending.drain(..CHUNK_BYTES).collect();
                    chunks.lock().unwrap().push_back(chunk);
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        if !pending.is_empty() {
            chunks.lock().unwrap().push_back(pending);
        }
        let _ = client.Stop();
    }
    Ok(())
}

/// Plays 24 kHz mono PCM16 voice output via WASAPI.
pub struct VoicePlayer {
    stop: Arc<AtomicBool>,
    queue: Arc<Mutex<VecDeque<u8>>>,
    thread: Option<JoinHandle<()>>,
}

impl VoicePlayer {
    pub fn start() -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let stop_bg = stop.clone();
        let queue_bg = queue.clone();
        let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();

        let thread = thread::spawn(move || {
            let _ = render_loop(stop_bg, queue_bg, tx);
        });

        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(VoicePlayer {
                stop,
                queue,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                stop.store(true, Ordering::Relaxed);
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                let _ = thread.join();
                Err("audio: voice player startup timed out".into())
            }
        }
    }

    pub fn push(&self, pcm24k: &[u8]) {
        self.queue.lock().unwrap().extend(pcm24k.iter().copied());
    }

    pub fn clear(&self) {
        self.queue.lock().unwrap().clear();
    }
}

impl Drop for VoicePlayer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn render_loop(
    stop: Arc<AtomicBool>,
    queue: Arc<Mutex<VecDeque<u8>>>,
    ready: std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    // SAFETY: COM MTA initialized on render worker thread.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator = match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
            Ok(v) => v,
            Err(e) => {
                let msg = err("IMMDeviceEnumerator")(e);
                let _ = ready.send(Err(msg.clone()));
                return Err(msg);
            }
        };
        let device = match enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
            Ok(d) => d,
            Err(e) => {
                let msg = err("default speaker")(e);
                let _ = ready.send(Err(msg.clone()));
                return Err(msg);
            }
        };
        let client: IAudioClient = match device.Activate(CLSCTX_ALL, None) {
            Ok(c) => c,
            Err(e) => {
                let msg = err("IAudioClient")(e);
                let _ = ready.send(Err(msg.clone()));
                return Err(msg);
            }
        };
        let fmt = pcm24k_format();
        let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if let Err(e) = client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &fmt, None) {
            let msg = err("IAudioClient::Initialize")(e);
            let _ = ready.send(Err(msg.clone()));
            return Err(msg);
        }
        let buf_frames = client.GetBufferSize().map_err(err("GetBufferSize"))?;
        let render: IAudioRenderClient = match client.GetService() {
            Ok(r) => r,
            Err(e) => {
                let msg = err("IAudioRenderClient")(e);
                let _ = ready.send(Err(msg.clone()));
                return Err(msg);
            }
        };
        if let Err(e) = client.Start() {
            let msg = err("IAudioClient::Start")(e);
            let _ = ready.send(Err(msg.clone()));
            return Err(msg);
        }
        let _ = ready.send(Ok(()));

        while !stop.load(Ordering::Relaxed) {
            let padding = client.GetCurrentPadding().unwrap_or(buf_frames);
            let avail = buf_frames.saturating_sub(padding);
            if avail > 0 {
                let mut guard = queue.lock().unwrap();
                let avail_bytes = (avail as usize) * 2;
                let to_write = guard.len().min(avail_bytes) & !1;
                if to_write > 0 {
                    let frames = (to_write / 2) as u32;
                    if let Ok(ptr) = render.GetBuffer(frames) {
                        let out = std::slice::from_raw_parts_mut(ptr, to_write);
                        for slot in out.iter_mut() {
                            *slot = guard.pop_front().unwrap_or(0);
                        }
                        let _ = render.ReleaseBuffer(frames, 0);
                    }
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = client.Stop();
    }
    Ok(())
}

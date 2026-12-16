//! Windows 11 System Tray app, brain lifecycle manager, and desktop session loop.
//!
//! Launches when `freefall-windows` is started with `--ui` or no CLI arguments
//! (e.g. from the Start menu):
//! - Ensures a local brain (`ws://127.0.0.1:8765/v1/session`) is running,
//!   passing API keys from Windows Credential Manager via environment only.
//! - Creates a system tray icon (`Shell_NotifyIconW`) with mode switching
//!   (Dry-run, Background, Drive with explicit consent, Guide), API key
//!   configuration, and prompt input.
//! - Registers a push-to-talk hotkey (`Ctrl+Space`) using WASAPI `MicCapture`
//!   and plays incoming `voice_out` audio via WASAPI `VoicePlayer`.
//! - Drives the click-through Direct2D `Overlay` for Companion status,
//!   Confirmation Pill (`Enter` / `Esc`), and `ink.draw` annotations.

use std::net::TcpStream;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use freefall_client_core::privacy::CaptureScope;
use freefall_client_core::protocol::{BrainEvent, DEFAULT_BRAIN_URL, Mode};
use freefall_client_core::safety::ConfirmPolicy;
use freefall_client_core::transport::WsTransport;
use freefall_client_core::{Client, ClientConfig};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_ESCAPE, VK_RETURN, VK_SPACE,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW,
    GetCursorPos, IDI_APPLICATION, IDYES, LoadIconW, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_YESNO, MF_CHECKED,
    MF_SEPARATOR, MF_STRING, MessageBoxW, PM_REMOVE, PeekMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TrackPopupMenu, TranslateMessage, WM_APP, WM_COMMAND, WM_DESTROY, WM_LBUTTONUP,
    WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};
use windows::core::{PCWSTR, w};

use super::audio::{MicCapture, VoicePlayer};
use super::credman;
use super::ollama::{self, OllamaChild};
use super::overlay::Overlay;
use super::picker;

const WM_TRAY: u32 = WM_APP + 1;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const ID_ASK: usize = 1001;
const ID_SWITCH_AI: usize = 1002;
const ID_MODE_DRY: usize = 1010;
const ID_MODE_BG: usize = 1011;
const ID_MODE_DRIVE: usize = 1012;
const ID_MODE_GUIDE: usize = 1013;
const ID_KEY_OPENAI: usize = 1020;
const ID_KEY_OPENROUTER: usize = 1021;
const ID_KEY_ANTHROPIC: usize = 1022;
const ID_KEY_GEMINI: usize = 1023;
const ID_QUIT: usize = 1099;

struct BrainChild(Option<Child>);

impl Drop for BrainChild {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            drop(c.stdin.take());
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn find_python_for_brain() -> Option<(PathBuf, Vec<String>)> {
    if let Ok(explicit) = std::env::var("FREEFALL_PYTHON") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some((p, vec!["-u".into()]));
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(bin_dir) = exe.parent()
    {
        // Installed MSI layout: <install>\bin\freefall-windows.exe + <install>\brain\python\python.exe
        if let Some(root) = bin_dir.parent() {
            let bundled = root.join("brain").join("python").join("python.exe");
            if bundled.is_file() {
                return Some((bundled, vec!["-I".into(), "-B".into(), "-u".into()]));
            }
            let venv = root.join(".venv").join("Scripts").join("python.exe");
            if venv.is_file() {
                return Some((venv, vec!["-u".into()]));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        for dir in cwd.ancestors() {
            let venv = dir.join(".venv").join("Scripts").join("python.exe");
            if venv.is_file() {
                return Some((venv, vec!["-u".into()]));
            }
        }
    }
    // Dev build fallback when launched from an external CARGO_TARGET_DIR (e.g. C:\ft\release).
    let dev_venv = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join(".venv")
        .join("Scripts")
        .join("python.exe");
    if dev_venv.is_file() {
        return Some((dev_venv, vec!["-u".into()]));
    }
    None
}

fn detect_local_stt(py: &PathBuf) -> Option<String> {
    let out = Command::new(py)
        .args(["-m", "freefall.cli", "speech-model", "status"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for spec in ["parakeet:v3", "canary:180m-flash", "whisper:small", "whisper:turbo"] {
        if text.lines().any(|line| line.trim() == format!("{spec} ready")) {
            return Some(spec.to_string());
        }
    }
    None
}

fn brain_listening() -> bool {
    TcpStream::connect_timeout(&"127.0.0.1:8765".parse().unwrap(), Duration::from_millis(250)).is_ok()
}

fn ensure_brain(provider_spec: &str, decider_spec: &str) -> Result<BrainChild, String> {
    if brain_listening() {
        return Ok(BrainChild(None));
    }
    let Some((py, mut flags)) = find_python_for_brain() else {
        return Err("No bundled Python brain found on 127.0.0.1:8765".into());
    };
    flags.extend([
        "-m".into(),
        "freefall.cli".into(),
        "serve".into(),
        "--provider".into(),
        provider_spec.into(),
        "--decider".into(),
        decider_spec.into(),
    ]);
    if TcpStream::connect_timeout(&"127.0.0.1:8178".parse().unwrap(), Duration::from_millis(120)).is_ok() {
        flags.extend(["--stt".into(), "whisper-local".into()]);
    } else if let Some(local_stt) = detect_local_stt(&py) {
        flags.extend(["--stt".into(), local_stt]);
    }
    let log_file = std::env::var_os("LOCALAPPDATA").and_then(|p| {
        let dir = PathBuf::from(p).join("Freefall").join("Logs");
        let _ = std::fs::create_dir_all(&dir);
        std::fs::File::create(dir.join("brain.log")).ok()
    });
    let mut cmd = Command::new(&py);
    cmd.args(&flags)
        .creation_flags(CREATE_NO_WINDOW)
        .env("FREEFALL_EXIT_WITH_APP", "1")
        .env("PYTHONUNBUFFERED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    if let Some(f) = log_file {
        cmd.stderr(Stdio::from(f));
    } else {
        cmd.stderr(Stdio::null());
    }
    for (k, v) in credman::collect_brain_env() {
        cmd.env(k, v);
    }
    let child = cmd.spawn().map_err(|e| format!("start brain: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        if brain_listening() {
            return Ok(BrainChild(Some(child)));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(BrainChild(Some(child)))
}

fn msgbox(title: &str, text: &str, flags: windows::Win32::UI::WindowsAndMessaging::MESSAGEBOX_STYLE) -> i32 {
    let t: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let b: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: valid null-terminated UTF-16 strings.
    unsafe { MessageBoxW(None, PCWSTR(b.as_ptr()), PCWSTR(t.as_ptr()), flags).0 }
}

pub fn run_ui() -> Result<(), String> {
    super::init()?;
    // 1. Ask which AI provider to use (Ollama local, OpenRouter, OpenAI, etc.).
    let Some(mut ai_choice) = picker::show_picker() else {
        return Ok(());
    };

    // 2. Disclosure before any screen frame is shared.
    let share_target = if ai_choice.is_ollama {
        format!("local Ollama ({})", ai_choice.model)
    } else {
        ai_choice.provider_spec.clone()
    };
    let choice = msgbox(
        "Freefall for Windows",
        &format!(
            "Freefall shares your screen and voice (when push-to-talk is held) with {share_target}.\n\n\
             Default mode: Background (acts via UI Automation without moving your cursor).\n\
             Press Esc twice at any time to stop everything.\n\n\
             Start Freefall?"
        ),
        MB_YESNO | MB_ICONINFORMATION,
    );
    if choice != IDYES.0 {
        return Ok(());
    }

    // 3. If Ollama was chosen, ensure `ollama serve` is running in the background.
    let mut _ollama: Option<OllamaChild> = if ai_choice.is_ollama {
        Some(ollama::ensure_running()?)
    } else {
        None
    };

    let mut _brain = Some(ensure_brain(&ai_choice.provider_spec, &ai_choice.decider_spec)?);
    let mut overlay = Overlay::create()?;
    let voice_player = VoicePlayer::start().ok();

    let mut cfg = ClientConfig::new(crate::CLIENT_NAME);
    cfg.mode = Mode::Background;
    cfg.scope = CaptureScope::FullScreen { display: 1 };
    cfg.confirm = ConfirmPolicy::Ask;
    cfg.extra_capabilities = vec!["voice.out".into(), "draw".into()];

    let b = super::backends(None, true)?;
    let t = WsTransport::connect(DEFAULT_BRAIN_URL, Duration::from_secs(5))?;
    let mut client = Client::new(cfg.clone(), t, b);
    client.start(Duration::from_secs(10))?;
    overlay.update(|st| st.status = format!("Ready ({})", ai_choice.vendor));

    // SAFETY: Win32 message-only/hidden window for Tray + Hotkey.
    unsafe {
        let hinst = GetModuleHandleW(None).map_err(|e| format!("tray hinst: {e}"))?;
        let cls = w!("FreefallTrayWindow");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wndproc),
            hInstance: hinst.into(),
            lpszClassName: cls,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            Default::default(),
            cls,
            w!("Freefall Tray"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .map_err(|e| format!("tray window: {e}"))?;

        let mut nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
            ..Default::default()
        };
        let tip: Vec<u16> = "Freefall (Ctrl+Space to talk)".encode_utf16().collect();
        let copy_len = tip.len().min(nid.szTip.len() - 1);
        nid.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);

        let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
        let mut mic: Option<MicCapture> = None;
        let mut last_frame = Instant::now();
        let mut was_ptt_down = false;
        let mut active_task = false;
        let mut running = true;

        while running {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == windows::Win32::UI::WindowsAndMessaging::WM_QUIT {
                    running = false;
                    break;
                }
                if msg.message == WM_COMMAND {
                    match msg.wParam.0 & 0xFFFF {
                        ID_QUIT => running = false,
                        ID_MODE_DRY => {
                            client.cfg.mode = Mode::DryRun;
                            overlay.update(|st| st.mode = "dry-run".into());
                        }
                        ID_MODE_BG => {
                            client.cfg.mode = Mode::Background;
                            overlay.update(|st| st.mode = "background".into());
                        }
                        ID_MODE_DRIVE => {
                            let ok = msgbox(
                                "Allow Drive Mode?",
                                "Drive mode moves your real mouse and keyboard. Moving the mouse or pressing Esc twice stops it.",
                                MB_YESNO | MB_ICONWARNING,
                            );
                            if ok == IDYES.0 {
                                client.cfg.mode = Mode::Drive;
                                client.cfg.drive_consent = true;
                                overlay.update(|st| st.mode = "drive".into());
                            }
                        }
                        ID_MODE_GUIDE => {
                            client.cfg.mode = Mode::Guide;
                            overlay.update(|st| st.mode = "guide".into());
                        }
                        ID_ASK => {
                            if let Some(prompt) = picker::show_prompt_dialog() {
                                active_task = true;
                                overlay.update(|st| st.status = "Thinking".into());
                                let _ = client.capture_once();
                                let _ = client.send_text(&prompt);
                                last_frame = Instant::now();
                            }
                        }
                        ID_SWITCH_AI => {
                            if let Some(next_ai) = picker::show_picker() {
                                if next_ai.is_ollama {
                                    if _ollama.is_none() {
                                        match ollama::ensure_running() {
                                            Ok(oc) => _ollama = Some(oc),
                                            Err(e) => {
                                                let _ = msgbox("Ollama Error", &e, MB_OK | MB_ICONWARNING);
                                                continue;
                                            }
                                        }
                                    }
                                } else {
                                    _ollama = None;
                                }
                                ai_choice = next_ai;
                                _brain = None;
                                std::thread::sleep(Duration::from_millis(200));
                                match ensure_brain(&ai_choice.provider_spec, &ai_choice.decider_spec) {
                                    Ok(nb) => {
                                        _brain = Some(nb);
                                        if let (Ok(nb_backends), Ok(nt)) = (
                                            super::backends(None, client.cfg.mode == Mode::Background),
                                            WsTransport::connect(DEFAULT_BRAIN_URL, Duration::from_secs(5)),
                                        ) {
                                            let mut nc = Client::new(client.cfg.clone(), nt, nb_backends);
                                            if nc.start(Duration::from_secs(10)).is_ok() {
                                                client = nc;
                                                overlay.update(|st| st.status = format!("Ready ({})", ai_choice.vendor));
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        let _ = msgbox("Brain Restart Error", &e, MB_OK | MB_ICONWARNING);
                                    }
                                }
                            }
                        }
                        ID_KEY_OPENAI | ID_KEY_OPENROUTER | ID_KEY_ANTHROPIC | ID_KEY_GEMINI => {
                            let env_name = match msg.wParam.0 & 0xFFFF {
                                ID_KEY_OPENAI => "OPENAI_API_KEY",
                                ID_KEY_OPENROUTER => "OPENROUTER_API_KEY",
                                ID_KEY_ANTHROPIC => "ANTHROPIC_API_KEY",
                                _ => "GEMINI_API_KEY",
                            };
                            let status = if credman::has_key(env_name) { "saved" } else { "not set" };
                            let _ = msgbox(
                                "Windows Credential Manager",
                                &format!("{env_name}: {status} in Windows Credential Manager (Freefall:{env_name})."),
                                MB_OK | MB_ICONINFORMATION,
                            );
                        }
                        _ => {}
                    }
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let ptt_down = (GetAsyncKeyState(VK_CONTROL.0 as i32) < 0) && (GetAsyncKeyState(VK_SPACE.0 as i32) < 0);
            if ptt_down && !was_ptt_down {
                if let Some(active_mic) = mic.take() {
                    active_task = true;
                    overlay.update(|st| st.status = "Thinking".into());
                    let _ = client.capture_once();
                    last_frame = Instant::now();
                    for chunk in active_mic.stop() {
                        let _ = client.send_audio(&chunk);
                    }
                    let _ = client.end_audio();
                } else {
                    match MicCapture::start() {
                        Ok(new_mic) => {
                            if let Some(vp) = &voice_player {
                                vp.clear();
                            }
                            mic = Some(new_mic);
                            overlay.update(|st| st.status = "Listening".into());
                        }
                        Err(e) => {
                            let clipped: String = e.chars().take(48).collect();
                            overlay.update(|st| st.status = format!("Error: {clipped}"));
                        }
                    }
                }
            }
            was_ptt_down = ptt_down;

            if let Some(active_mic) = &mic {
                for chunk in active_mic.drain() {
                    let _ = client.send_audio(&chunk);
                }
            }

            if active_task && last_frame.elapsed() >= Duration::from_secs(2) {
                let _ = client.capture_once();
                last_frame = Instant::now();
            }

            while let Ok(Some(ev)) = client.pump(Duration::from_millis(10)) {
                match ev {
                    BrainEvent::Label(l) => {
                        if matches!(l.label.as_str(), "Done" | "Paused" | "Listening" | "Idle") {
                            active_task = false;
                        }
                        overlay.update(|st| st.status = l.label);
                    }
                    BrainEvent::Say(s) => overlay.update(|st| st.speech = Some(s.text)),
                    BrainEvent::ConfirmRequest(r) => {
                        overlay.update(|st| st.confirm_summary = Some(r.summary));
                    }
                    BrainEvent::Error(e) => {
                        active_task = false;
                        let short = e.message.lines().next().unwrap_or(&e.message);
                        let clipped: String = short.chars().take(48).collect();
                        overlay.update(|st| st.status = format!("Error: {clipped}"));
                        if e.code == "audio" {
                            let _ = msgbox(
                                "Voice Input Needs Speech-to-Text",
                                &format!(
                                    "{}\n\nTip: Left-click the Freefall tray icon to type commands right now with {}.",
                                    e.message, ai_choice.provider_spec
                                ),
                                MB_OK | MB_ICONWARNING,
                            );
                            overlay.update(|st| st.status = format!("Ready ({})", ai_choice.vendor));
                        }
                    }
                    _ => {}
                }
            }

            while let Some(pcm) = client.voice_out.pop_front() {
                if let Some(vp) = &voice_player {
                    vp.push(&pcm);
                }
            }
            while let Some(ink) = client.ink_events.pop_front() {
                let clear = ink.get("data").and_then(|d| d.get("clear")).and_then(|v| v.as_bool()).unwrap_or(false);
                if clear {
                    overlay.clear_ink();
                } else if let Some(shapes) = ink.get("data").and_then(|d| d.get("shapes")).and_then(|v| v.as_array()) {
                    overlay.update(|st| st.shapes.extend(shapes.iter().cloned()));
                }
            }

            if let Some(req) = client.pending_confirm.clone() {
                if GetAsyncKeyState(VK_RETURN.0 as i32) < 0 {
                    let _ = client.reply_confirm(&req.confirm_id, true);
                    overlay.update(|st| st.confirm_summary = None);
                } else if GetAsyncKeyState(VK_ESCAPE.0 as i32) < 0 {
                    let _ = client.reply_confirm(&req.confirm_id, false);
                    overlay.update(|st| st.confirm_summary = None);
                }
            }

            std::thread::sleep(Duration::from_millis(15));
        }

        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        let _ = DestroyWindow(hwnd);
    }
    Ok(())
}

unsafe extern "system" fn tray_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_TRAY && (lparam.0 as u32) == WM_LBUTTONUP {
        // SAFETY: forwards left-click on tray icon to ID_ASK prompt dialog.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                Some(hwnd),
                WM_COMMAND,
                WPARAM(ID_ASK),
                LPARAM(0),
            );
        }
        return LRESULT(0);
    }
    if msg == WM_TRAY && (lparam.0 as u32) == WM_RBUTTONUP {
        // SAFETY: builds and tracks a Win32 popup menu on the UI thread.
        unsafe {
            if let Ok(menu) = CreatePopupMenu() {
                let _ = AppendMenuW(menu, MF_STRING, ID_ASK, w!("Ask Freefall (Ctrl+Space)"));
                let _ = AppendMenuW(menu, MF_STRING, ID_SWITCH_AI, w!("Switch AI Provider..."));
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                let _ = AppendMenuW(menu, MF_STRING, ID_MODE_DRY, w!("Mode: Dry-run"));
                let _ = AppendMenuW(menu, MF_STRING | MF_CHECKED, ID_MODE_BG, w!("Mode: Background"));
                let _ = AppendMenuW(menu, MF_STRING, ID_MODE_DRIVE, w!("Mode: Drive (real mouse/keys)"));
                let _ = AppendMenuW(menu, MF_STRING, ID_MODE_GUIDE, w!("Mode: Guide (draw only)"));
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                let _ = AppendMenuW(menu, MF_STRING, ID_KEY_OPENAI, w!("Key: OPENAI_API_KEY"));
                let _ = AppendMenuW(menu, MF_STRING, ID_KEY_OPENROUTER, w!("Key: OPENROUTER_API_KEY"));
                let _ = AppendMenuW(menu, MF_STRING, ID_KEY_ANTHROPIC, w!("Key: ANTHROPIC_API_KEY"));
                let _ = AppendMenuW(menu, MF_STRING, ID_KEY_GEMINI, w!("Key: GEMINI_API_KEY"));
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, w!("Quit Freefall"));
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let _ = SetForegroundWindow(hwnd);
                let _ = TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, None, hwnd, None);
                let _ = DestroyMenu(menu);
            }
        }
        return LRESULT(0);
    }
    if msg == WM_DESTROY {
        unsafe { PostQuitMessage(0) };
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

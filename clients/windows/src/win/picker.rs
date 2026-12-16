//! Startup AI Provider Picker dialog for Windows.
//!
//! Asks the user which AI provider to use on launch (`Ollama (Local)`,
//! `OpenRouter`, `OpenAI`, `Anthropic`, `Gemini`, or `Demo (Offline)`),
//! remembers the last selection in `%LOCALAPPDATA%\Freefall\client.json`,
//! and saves any entered API key into Windows Credential Manager.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use freefall_client_core::serde_json::{self, Value};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_BTNFACE, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    BM_CLICK, BS_DEFPUSHBUTTON, CBN_SELCHANGE, CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CBS_DROPDOWNLIST,
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, ES_AUTOHSCROLL, ES_PASSWORD, GetMessageW,
    GetWindowTextLengthW, GetWindowTextW, IDC_ARROW, LoadCursorW, MSG, PostQuitMessage, RegisterClassW, SW_SHOW,
    SendMessageW, SetForegroundWindow, SetWindowTextW, ShowWindow, TranslateMessage, WM_COMMAND, WM_DESTROY,
    WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

use super::credman;
use super::ollama;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderChoice {
    pub vendor: String,
    pub model: String,
    pub provider_spec: String,
    pub decider_spec: String,
    pub is_ollama: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct VendorOption {
    pub id: &'static str,
    pub label: &'static str,
    pub default_model: &'static str,
    pub key_env: Option<&'static str>,
}

pub const VENDORS: &[VendorOption] = &[
    VendorOption {
        id: "ollama",
        label: "Ollama (Local - Free, runs in background)",
        default_model: "qwen2.5vl:7b",
        key_env: None,
    },
    VendorOption {
        id: "openrouter",
        label: "OpenRouter",
        default_model: "anthropic/claude-haiku-5.5",
        key_env: Some("OPENROUTER_API_KEY"),
    },
    VendorOption {
        id: "openai",
        label: "OpenAI",
        default_model: "gpt-5.4",
        key_env: Some("OPENAI_API_KEY"),
    },
    VendorOption {
        id: "anthropic",
        label: "Anthropic",
        default_model: "claude-haiku-4-5",
        key_env: Some("ANTHROPIC_API_KEY"),
    },
    VendorOption {
        id: "gemini",
        label: "Google Gemini",
        default_model: "gemini-3.1-flash-lite",
        key_env: Some("GEMINI_API_KEY"),
    },
    VendorOption {
        id: "fake",
        label: "Demo (Offline scripted, no key)",
        default_model: "demo",
        key_env: None,
    },
];

pub fn build_choice(vendor_idx: usize, model_input: &str) -> ProviderChoice {
    let opt = VENDORS.get(vendor_idx).copied().unwrap_or(VENDORS[0]);
    let model = if model_input.trim().is_empty() {
        opt.default_model.to_string()
    } else {
        model_input.trim().to_string()
    };
    let provider_spec = format!("{}:{model}", opt.id);
    let decider_spec = if opt.id == "openai" {
        "openai:gpt-6-luna".to_string()
    } else {
        "local".to_string()
    };
    ProviderChoice {
        vendor: opt.id.to_string(),
        model,
        provider_spec,
        decider_spec,
        is_ollama: opt.id == "ollama",
    }
}

fn prefs_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("Freefall").join("client.json"))
}

pub fn load_saved_vendor_and_model() -> (usize, String) {
    let Some(path) = prefs_path() else {
        return (0, VENDORS[0].default_model.to_string());
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return (0, VENDORS[0].default_model.to_string());
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return (0, VENDORS[0].default_model.to_string());
    };
    let vendor = val.get("vendor").and_then(|v| v.as_str()).unwrap_or("ollama");
    let idx = VENDORS.iter().position(|v| v.id == vendor).unwrap_or(0);
    let model = val
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(VENDORS[idx].default_model)
        .to_string();
    (idx, model)
}

fn save_choice(choice: &ProviderChoice) {
    let Some(path) = prefs_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let body = serde_json::json!({
        "vendor": choice.vendor,
        "model": choice.model,
    });
    let _ = std::fs::write(path, body.to_string());
}

const ID_COMBO: usize = 201;
const ID_MODEL: usize = 202;
const ID_KEY: usize = 203;
const ID_START: usize = 204;
const ID_CANCEL: usize = 205;

struct PickerHandles {
    combo: HWND,
    model: HWND,
    key: HWND,
    key_label: HWND,
    result: Arc<Mutex<Option<ProviderChoice>>>,
}

fn get_hwnd_text(hwnd: HWND) -> String {
    // SAFETY: valid control HWND.
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let copied = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..copied as usize])
    }
}

fn set_hwnd_text(hwnd: HWND, text: &str) {
    let w: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: valid control HWND and null-terminated UTF-16 buffer.
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(w.as_ptr()));
    }
}

fn pick_best_ollama_model(installed: Vec<String>, fallback: &str) -> String {
    for pat in ["gemma4", "vl", "vision", "llava"] {
        if let Some(m) = installed.iter().find(|m| m.to_lowercase().contains(pat)) {
            return m.clone();
        }
    }
    installed.into_iter().next().unwrap_or_else(|| fallback.to_string())
}

fn update_fields_for_vendor(h: &PickerHandles, idx: usize, override_model: Option<&str>) {
    let opt = VENDORS.get(idx).copied().unwrap_or(VENDORS[0]);
    let default_m = if opt.id == "ollama" {
        pick_best_ollama_model(ollama::list_installed_models(), opt.default_model)
    } else {
        opt.default_model.to_string()
    };
    set_hwnd_text(h.model, override_model.unwrap_or(&default_m));
    // SAFETY: valid child control HWNDs.
    unsafe {
        if let Some(env_name) = opt.key_env {
            let saved = credman::has_key(env_name) || std::env::var(env_name).is_ok_and(|v| !v.trim().is_empty());
            let label = if saved {
                format!("API Key ({env_name} already saved — leave blank to keep):")
            } else {
                format!("API Key ({env_name}, saved to Credential Manager):")
            };
            set_hwnd_text(h.key_label, &label);
            let _ = EnableWindow(h.key, true);
        } else {
            set_hwnd_text(h.key_label, "API Key (not needed for local / demo):");
            set_hwnd_text(h.key, "");
            let _ = EnableWindow(h.key, false);
        }
    }
}

/// Shows the startup AI provider picker modal window. Returns `None` if cancelled.
pub fn show_picker() -> Option<ProviderChoice> {
    let (saved_idx, saved_model) = load_saved_vendor_and_model();
    let result = Arc::new(Mutex::new(None));

    // SAFETY: standard Win32 dialog window creation and modal message loop on UI thread.
    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        let cls = w!("FreefallProviderPicker");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(picker_wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as *mut _),
            lpszClassName: cls,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            Default::default(),
            cls,
            w!("Freefall — Choose AI Provider"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            260,
            180,
            480,
            290,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?;

        let _ = CreateWindowExW(
            Default::default(),
            w!("STATIC"),
            w!("Which AI should Freefall use?"),
            WS_CHILD | WS_VISIBLE,
            20,
            16,
            420,
            20,
            Some(hwnd),
            None,
            Some(hinst.into()),
            None,
        );
        let combo = CreateWindowExW(
            Default::default(),
            w!("COMBOBOX"),
            w!(""),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
            20,
            40,
            425,
            180,
            Some(hwnd),
            Some(windows::Win32::UI::WindowsAndMessaging::HMENU(ID_COMBO as *mut _)),
            Some(hinst.into()),
            None,
        )
        .ok()?;
        for opt in VENDORS {
            let wlabel: Vec<u16> = opt.label.encode_utf16().chain(std::iter::once(0)).collect();
            SendMessageW(combo, CB_ADDSTRING, Some(WPARAM(0)), Some(LPARAM(wlabel.as_ptr() as isize)));
        }
        SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(saved_idx)), Some(LPARAM(0)));

        let _ = CreateWindowExW(
            Default::default(),
            w!("STATIC"),
            w!("Model ID:"),
            WS_CHILD | WS_VISIBLE,
            20,
            78,
            420,
            20,
            Some(hwnd),
            None,
            Some(hinst.into()),
            None,
        );
        let model = CreateWindowExW(
            Default::default(),
            w!("EDIT"),
            w!(""),
            WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            20,
            100,
            425,
            26,
            Some(hwnd),
            Some(windows::Win32::UI::WindowsAndMessaging::HMENU(ID_MODEL as *mut _)),
            Some(hinst.into()),
            None,
        )
        .ok()?;

        let key_label = CreateWindowExW(
            Default::default(),
            w!("STATIC"),
            w!("API Key:"),
            WS_CHILD | WS_VISIBLE,
            20,
            138,
            425,
            20,
            Some(hwnd),
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?;
        let key = CreateWindowExW(
            Default::default(),
            w!("EDIT"),
            w!(""),
            WS_CHILD
                | WS_VISIBLE
                | WS_BORDER
                | WS_TABSTOP
                | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE((ES_AUTOHSCROLL | ES_PASSWORD) as u32),
            20,
            160,
            425,
            26,
            Some(hwnd),
            Some(windows::Win32::UI::WindowsAndMessaging::HMENU(ID_KEY as *mut _)),
            Some(hinst.into()),
            None,
        )
        .ok()?;

        let _start_btn = CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            w!("Start Freefall"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
            235,
            205,
            115,
            32,
            Some(hwnd),
            Some(windows::Win32::UI::WindowsAndMessaging::HMENU(ID_START as *mut _)),
            Some(hinst.into()),
            None,
        )
        .ok()?;
        let _cancel_btn = CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            w!("Cancel"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP,
            360,
            205,
            85,
            32,
            Some(hwnd),
            Some(windows::Win32::UI::WindowsAndMessaging::HMENU(ID_CANCEL as *mut _)),
            Some(hinst.into()),
            None,
        )
        .ok()?;

        let handles = Box::new(PickerHandles {
            combo,
            model,
            key,
            key_label,
            result: result.clone(),
        });
        update_fields_for_vendor(&handles, saved_idx, Some(&saved_model));
        windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            Box::into_raw(handles) as isize,
        );

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = BM_CLICK;
    }

    let out = result.lock().unwrap().take();
    if let Some(ref c) = out {
        save_choice(c);
    }
    out
}

/// Shows a compact text input dialog so the user can type a command for Freefall.
pub fn show_prompt_dialog() -> Option<String> {
    struct PromptHandles {
        edit: HWND,
        out: Arc<Mutex<Option<String>>>,
    }
    unsafe extern "system" fn prompt_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        unsafe {
            let ptr = windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            ) as *mut PromptHandles;
            match msg {
                WM_COMMAND => {
                    let id = wparam.0 & 0xFFFF;
                    if !ptr.is_null() {
                        let h = &*ptr;
                        if id == ID_START {
                            let txt = get_hwnd_text(h.edit);
                            if !txt.trim().is_empty() {
                                *h.out.lock().unwrap() = Some(txt.trim().to_string());
                            }
                            let _ = DestroyWindow(hwnd);
                        } else if id == ID_CANCEL {
                            let _ = DestroyWindow(hwnd);
                        }
                    }
                    LRESULT(0)
                }
                WM_DESTROY => {
                    if !ptr.is_null() {
                        drop(Box::from_raw(ptr));
                        windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
                            hwnd,
                            windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                            0,
                        );
                    }
                    PostQuitMessage(0);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
    }

    let out = Arc::new(Mutex::new(None));
    // SAFETY: standard Win32 modal prompt dialog on UI thread.
    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        let cls = w!("FreefallAskPrompt");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(prompt_wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as *mut _),
            lpszClassName: cls,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            Default::default(),
            cls,
            w!("Ask Freefall"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            300,
            240,
            460,
            155,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?;
        let _ = CreateWindowExW(
            Default::default(),
            w!("STATIC"),
            w!("Type a command (or press Ctrl+Space anytime to speak):"),
            WS_CHILD | WS_VISIBLE,
            16,
            14,
            415,
            20,
            Some(hwnd),
            None,
            Some(hinst.into()),
            None,
        );
        let edit = CreateWindowExW(
            Default::default(),
            w!("EDIT"),
            w!(""),
            WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            16,
            38,
            415,
            26,
            Some(hwnd),
            Some(windows::Win32::UI::WindowsAndMessaging::HMENU(ID_MODEL as *mut _)),
            Some(hinst.into()),
            None,
        )
        .ok()?;
        let _ = CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            w!("Send"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
            245,
            76,
            90,
            30,
            Some(hwnd),
            Some(windows::Win32::UI::WindowsAndMessaging::HMENU(ID_START as *mut _)),
            Some(hinst.into()),
            None,
        );
        let _ = CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            w!("Cancel"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP,
            345,
            76,
            86,
            30,
            Some(hwnd),
            Some(windows::Win32::UI::WindowsAndMessaging::HMENU(ID_CANCEL as *mut _)),
            Some(hinst.into()),
            None,
        );
        let handles = Box::new(PromptHandles {
            edit,
            out: out.clone(),
        });
        windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            Box::into_raw(handles) as isize,
        );
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    out.lock().unwrap().take()
}

unsafe extern "system" fn picker_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: GWLP_USERDATA holds our boxed `PickerHandles` until WM_DESTROY.
    unsafe {
        let ptr = windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
        ) as *mut PickerHandles;
        match msg {
            WM_COMMAND => {
                let id = wparam.0 & 0xFFFF;
                let code = (wparam.0 >> 16) & 0xFFFF;
                if !ptr.is_null() {
                    let h = &*ptr;
                    if id == ID_COMBO && code == CBN_SELCHANGE as usize {
                        let idx = SendMessageW(h.combo, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0 as usize;
                        update_fields_for_vendor(h, idx, None);
                    } else if id == ID_START {
                        let idx = SendMessageW(h.combo, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0 as usize;
                        let model = get_hwnd_text(h.model);
                        let key = get_hwnd_text(h.key);
                        if let Some(opt) = VENDORS.get(idx)
                            && let Some(env_name) = opt.key_env
                            && !key.trim().is_empty()
                        {
                            let _ = credman::write_key(env_name, key.trim());
                        }
                        *h.result.lock().unwrap() = Some(build_choice(idx, &model));
                        let _ = DestroyWindow(hwnd);
                    } else if id == ID_CANCEL {
                        let _ = DestroyWindow(hwnd);
                    }
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                if !ptr.is_null() {
                    drop(Box::from_raw(ptr));
                    windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
                        hwnd,
                        windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                        0,
                    );
                }
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_ollama_and_cloud_specs_with_defaults() {
        let o = build_choice(0, "");
        assert_eq!(o.provider_spec, "ollama:qwen2.5vl:7b");
        assert_eq!(o.decider_spec, "local");
        assert!(o.is_ollama);

        let custom = build_choice(0, "  llama3.2-vision ");
        assert_eq!(custom.provider_spec, "ollama:llama3.2-vision");

        let oa = build_choice(2, "");
        assert_eq!(oa.provider_spec, "openai:gpt-5.4");
        assert_eq!(oa.decider_spec, "openai:gpt-6-luna");
        assert!(!oa.is_ollama);
    }
}

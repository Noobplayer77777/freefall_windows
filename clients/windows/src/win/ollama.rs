//! Automatic background Ollama lifecycle manager for Windows.
//!
//! When the user selects Ollama in the startup picker (or switches to it from
//! the tray), `ensure_running()` probes `127.0.0.1:11434`. If Ollama is not
//! already listening, it locates `ollama.exe` and starts `ollama serve`
//! silently (`CREATE_NO_WINDOW`) in the background, tearing it down on exit
//! only if Freefall started it.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use freefall_client_core::serde_json::Value;

pub const OLLAMA_ADDR: &str = "127.0.0.1:11434";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Owns a background `ollama serve` child process only if Freefall spawned it.
pub struct OllamaChild(Option<Child>);

impl Drop for OllamaChild {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

pub fn is_listening() -> bool {
    TcpStream::connect_timeout(&OLLAMA_ADDR.parse().unwrap(), Duration::from_millis(250)).is_ok()
}

pub fn find_ollama_exe() -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("ollama.exe");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let mut candidates = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local).join("Programs").join("Ollama").join("ollama.exe"));
    }
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        candidates.push(PathBuf::from(pf).join("Ollama").join("ollama.exe"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Ensures `ollama serve` is listening on `127.0.0.1:11434`.
pub fn ensure_running() -> Result<OllamaChild, String> {
    if is_listening() {
        return Ok(OllamaChild(None));
    }
    let exe = find_ollama_exe().ok_or_else(|| {
        "Ollama was not found on this PC. Install it from https://ollama.com/download/windows and try again.".to_string()
    })?;
    let mut cmd = Command::new(&exe);
    cmd.arg("serve")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| format!("failed to start ollama serve: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        if is_listening() {
            return Ok(OllamaChild(Some(child)));
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("ollama serve exited early with {status}"));
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    Ok(OllamaChild(Some(child)))
}

/// Queries `GET /api/tags` on `127.0.0.1:11434` and returns installed model names.
pub fn list_installed_models() -> Vec<String> {
    let Ok(mut stream) = TcpStream::connect_timeout(&OLLAMA_ADDR.parse().unwrap(), Duration::from_millis(500)) else {
        return Vec::new();
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let req = b"GET /api/tags HTTP/1.1\r\nHost: 127.0.0.1:11434\r\nConnection: close\r\n\r\n";
    if stream.write_all(req).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if stream.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let Some((_, body)) = text.split_once("\r\n\r\n") else {
        return Vec::new();
    };
    parse_tags_json(body)
}

pub fn parse_tags_json(body: &str) -> Vec<String> {
    let Ok(val) = freefall_client_core::serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let Some(arr) = val.get("models").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|m| m.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ollama_api_tags_models() {
        let json = r#"{"models":[{"name":"qwen2.5vl:7b","size":123},{"name":"llama3.2-vision:latest"}]}"#;
        assert_eq!(parse_tags_json(json), vec!["qwen2.5vl:7b", "llama3.2-vision:latest"]);
        assert!(parse_tags_json("not json").is_empty());
    }
}

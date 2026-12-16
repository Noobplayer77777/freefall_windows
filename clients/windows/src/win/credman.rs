//! Windows Credential Manager storage for Freefall API keys.
//!
//! Stores each key as a `CRED_TYPE_GENERIC` entry named `Freefall:<ENV_VAR>`,
//! matching the macOS Keychain model (`ai.freefall.app`): keys are never
//! written to config files or logs, and are only passed to the child brain's
//! environment.

use windows::Win32::Foundation::FILETIME;
use windows::Win32::Security::Credentials::{
    CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
};
use windows::core::{PCWSTR, PWSTR};

const PREFIX: &str = "Freefall:";

pub const KNOWN_KEY_ENVS: &[&str] = &[
    "OPENROUTER_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "DEEPSEEK_API_KEY",
    "GROQ_API_KEY",
    "VERCEL_AI_GATEWAY_KEY",
];

fn target_wide(env_name: &str) -> Vec<u16> {
    format!("{PREFIX}{env_name}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

pub fn write_key(env_name: &str, secret: &str) -> Result<(), String> {
    let mut target = target_wide(env_name);
    let mut user: Vec<u16> = env_name.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = secret.as_bytes();
    let cred = CREDENTIALW {
        Flags: windows::Win32::Security::Credentials::CRED_FLAGS(0),
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target.as_mut_ptr()),
        Comment: PWSTR::null(),
        LastWritten: FILETIME::default(),
        CredentialBlobSize: bytes.len() as u32,
        CredentialBlob: bytes.as_ptr() as *mut u8,
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        AttributeCount: 0,
        Attributes: std::ptr::null_mut(),
        TargetAlias: PWSTR::null(),
        UserName: PWSTR(user.as_mut_ptr()),
    };
    // SAFETY: `cred` and its buffers stay valid across CredWriteW.
    unsafe { CredWriteW(&cred, 0) }.map_err(|e| format!("credman write {env_name}: {e}"))
}

pub fn read_key(env_name: &str) -> Option<String> {
    let target = target_wide(env_name);
    let mut cred_ptr: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: `cred_ptr` is freed via `CredFree` before returning.
    unsafe {
        if CredReadW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, Some(0), &mut cred_ptr).is_err() || cred_ptr.is_null() {
            return None;
        }
        let cred = &*cred_ptr;
        let out = if !cred.CredentialBlob.is_null() && cred.CredentialBlobSize > 0 {
            let slice = std::slice::from_raw_parts(cred.CredentialBlob, cred.CredentialBlobSize as usize);
            std::str::from_utf8(slice).ok().map(str::to_string)
        } else {
            None
        };
        CredFree(cred_ptr as *const _);
        out
    }
}

pub fn has_key(env_name: &str) -> bool {
    read_key(env_name).is_some_and(|v| !v.trim().is_empty())
}

pub fn delete_key(env_name: &str) -> Result<(), String> {
    let target = target_wide(env_name);
    // SAFETY: valid null-terminated UTF-16 target name.
    unsafe { CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, Some(0)) }
        .map_err(|e| format!("credman delete {env_name}: {e}"))
}

pub fn collect_brain_env() -> Vec<(String, String)> {
    KNOWN_KEY_ENVS
        .iter()
        .filter_map(|&name| read_key(name).filter(|v| !v.trim().is_empty()).map(|v| (name.into(), v)))
        .collect()
}

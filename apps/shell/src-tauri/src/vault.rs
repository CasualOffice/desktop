// Copyright (c) 2026 Casual Office
// SPDX-License-Identifier: Apache-2.0

//! Native encrypted-at-rest identity/credential vault for the PDF editor.
//!
//! The certified-signing identity (an RSA-2048 key + X.509 cert packaged as a
//! base64 PKCS#12) and AI/MCP credentials live in the OS keychain via the
//! `keyring` crate (macOS Keychain, Windows Credential Manager, Linux Secret
//! Service) — encrypted at rest by the OS, and never in the webview's
//! `localStorage`. This replaces the browser-`localStorage` identity the web
//! build uses (see `packages/pdf-sdk/src/sign.ts`) whenever the PDF window runs
//! inside the desktop shell.
//!
//! Windows Credential Manager caps a single credential blob at 2560 bytes; a
//! base64 RSA-2048 p12 (~3.5–4.7 KB) exceeds it. So a secret is stored CHUNKED
//! across several keychain entries (each well under the cap) plus a `:count`
//! entry, and reassembled on read. This is portable: on macOS/Linux, where the
//! per-item limit is far higher, the chunking is simply harmless. It also
//! sidesteps any platform-specific DPAPI code — the same path works everywhere.
//!
//! Mirrors the `fonts.rs` Tauri-command bridge triad: a `#[tauri::command]` here
//! → registered in `lib.rs` `generate_handler![]` → invoked from the webview's
//! `desk-bridge-bootstrap.ts`.

use keyring::{Entry, Error};

/// Keychain service (all Casual PDF secrets share this namespace).
const SERVICE: &str = "com.casualoffice.pdf";
/// Max chars per chunk — keeps each Windows Credential Manager blob under the
/// 2560-byte cap with headroom (base64 is ASCII, ~1 byte/char).
const CHUNK: usize = 2000;

fn entry(account: &str) -> Result<Entry, String> {
    Entry::new(SERVICE, account).map_err(|e| format!("keyring entry {account:?}: {e}"))
}

/// Read a chunked secret stored under `<prefix>`. `Ok(None)` when absent.
fn get_chunked(prefix: &str) -> Result<Option<String>, String> {
    let count: usize = match entry(&format!("{prefix}:count"))?.get_password() {
        Ok(s) => s.parse().map_err(|_| "corrupt chunk count".to_string())?,
        Err(Error::NoEntry) => return Ok(None),
        Err(e) => return Err(format!("keyring get count: {e}")),
    };
    let mut out = String::new();
    for i in 0..count {
        let part = entry(&format!("{prefix}:{i}"))?
            .get_password()
            .map_err(|e| format!("keyring get chunk {i}: {e}"))?;
        out.push_str(&part);
    }
    Ok(Some(out))
}

/// Delete every chunk (and the count marker) under `<prefix>`, if present.
fn clear_chunked(prefix: &str) -> Result<(), String> {
    if let Ok(s) = entry(&format!("{prefix}:count"))?.get_password() {
        if let Ok(count) = s.parse::<usize>() {
            for i in 0..count {
                if let Ok(e) = entry(&format!("{prefix}:{i}")) {
                    let _ = e.delete_credential();
                }
            }
        }
        if let Ok(e) = entry(&format!("{prefix}:count")) {
            let _ = e.delete_credential();
        }
    }
    Ok(())
}

/// Write `value` chunked under `<prefix>`, replacing any prior value.
fn set_chunked(prefix: &str, value: &str) -> Result<(), String> {
    // Clear stale chunks first — a previous, longer value may have left
    // higher-index entries that would otherwise be reassembled on read.
    clear_chunked(prefix)?;
    // base64/ASCII → byte chunks are always valid UTF-8 on char boundaries.
    let chunks: Vec<&str> = if value.is_empty() {
        vec![""]
    } else {
        value
            .as_bytes()
            .chunks(CHUNK)
            .map(|b| std::str::from_utf8(b).expect("ASCII secret"))
            .collect()
    };
    for (i, part) in chunks.iter().enumerate() {
        entry(&format!("{prefix}:{i}"))?
            .set_password(part)
            .map_err(|e| format!("keyring set chunk {i}: {e}"))?;
    }
    entry(&format!("{prefix}:count"))?
        .set_password(&chunks.len().to_string())
        .map_err(|e| format!("keyring set count: {e}"))
}

// ── Tauri command surface ────────────────────────────────────────────────────

/// Fetch the base64 PKCS#12 signing identity for `name`, or `None` if unset.
#[tauri::command]
pub fn identity_get(name: String) -> Result<Option<String>, String> {
    get_chunked(&format!("identity:{name}"))
}

/// Store the base64 PKCS#12 signing identity for `name` (chunked, at rest).
#[tauri::command]
pub fn identity_set(name: String, p12_base64: String) -> Result<(), String> {
    set_chunked(&format!("identity:{name}"), &p12_base64)
}

/// Fetch a small AI/MCP credential by `name`, or `None` if unset.
#[tauri::command]
pub fn token_get(name: String) -> Result<Option<String>, String> {
    match entry(&format!("token:{name}"))?.get_password() {
        Ok(s) => Ok(Some(s)),
        Err(Error::NoEntry) => Ok(None),
        Err(e) => Err(format!("keyring get token: {e}")),
    }
}

/// Store a small AI/MCP credential by `name`.
#[tauri::command]
pub fn token_set(name: String, value: String) -> Result<(), String> {
    entry(&format!("token:{name}"))?
        .set_password(&value)
        .map_err(|e| format!("keyring set token: {e}"))
}

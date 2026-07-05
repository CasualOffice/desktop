// Copyright 2026 Casual Office
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Offline AI — process manager, system detection, and Tauri command surface.
//!
//! Inference runs in a separate `ai-worker` OS process (see `src/bin/ai_worker.rs`).
//! This module starts/stops that process, forwards requests to it, and streams
//! tokens back to the frontend via Tauri events.
//!
//! Process isolation means:
//!   - An llama.cpp crash or OOM in the worker never affects the main app.
//!   - The OS can kill an overloaded worker; the editor keeps working.
//!   - The worker can be restarted without reloading any open document.
//!
//! Streaming: each token is emitted as `ai:stream-token { id, text }` immediately
//! as the worker sends it.  The final `docops_llm_call` return value is the
//! complete assembled response in Anthropic format — backward-compatible with
//! the existing `DesktopTransport`.
//!
//! GPU: on macOS, when this crate is compiled with `features = ["metal"]`
//! (automatic via the `[target.'cfg(target_os = "macos")'.dependencies]` entry in
//! `Cargo.toml`), `ai-worker` is also compiled with Metal and llama.cpp uses the
//! GPU automatically.  Apple Silicon's unified memory means no upload overhead.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write as IoWrite};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use serde::Serialize;
use sysinfo::System;
use tauri::{AppHandle, Emitter, Manager};

// ── System detection ────────────────────────────────────────────────────────

/// True when the ai-worker binary was compiled with Metal support (macOS only).
/// Determined at compile time via the crate feature — no runtime probe needed.
const HAS_METAL: bool = cfg!(feature = "metal");

/// True when compiled with CUDA support.
const HAS_CUDA: bool = cfg!(feature = "cuda");

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemInfo {
    pub total_ram_bytes: u64,
    pub available_ram_bytes: u64,
    pub has_metal: bool,
    pub has_cuda: bool,
    /// Human-readable acceleration note shown in the UI.
    pub acceleration: String,
}

fn detect_system() -> SystemInfo {
    let mut sys = System::new();
    sys.refresh_memory();
    let total = sys.total_memory();
    let available = sys.available_memory();

    let acceleration = if HAS_METAL {
        "Apple GPU (Metal) — fast".to_string()
    } else if HAS_CUDA {
        "NVIDIA GPU (CUDA) — fast".to_string()
    } else {
        "CPU only — responses may be slow on large models".to_string()
    };

    SystemInfo {
        total_ram_bytes: total,
        available_ram_bytes: available,
        has_metal: HAS_METAL,
        has_cuda: HAS_CUDA,
        acceleration,
    }
}

// ── Model catalog ────────────────────────────────────────────────────────────

struct CatalogEntry {
    id: &'static str,
    name: &'static str,
    description: &'static str,
    size_bytes: u64,
    /// Minimum system RAM needed on CPU.  On Metal/CUDA the GPU handles
    /// memory separately so this threshold is not enforced.
    min_ram_bytes: u64,
    filename: &'static str,
    url: &'static str,
}

const CATALOG: &[CatalogEntry] = &[
    CatalogEntry {
        id: "qwen2.5-0.5b-q4",
        name: "Qwen 2.5 Mini (0.5B)",
        description: "Fastest. Good for simple queries and low-RAM devices.",
        size_bytes: 397_000_000,
        min_ram_bytes: 2 * 1024 * 1024 * 1024,  // 2 GB
        filename: "Qwen2.5-0.5B-Instruct-Q4_K_M.gguf",
        url: "https://huggingface.co/bartowski/Qwen2.5-0.5B-Instruct-GGUF/resolve/main/Qwen2.5-0.5B-Instruct-Q4_K_M.gguf",
    },
    CatalogEntry {
        id: "qwen2.5-1.5b-q4",
        name: "Qwen 2.5 Small (1.5B)",
        description: "Good quality for most document and sheet tasks. Low RAM.",
        size_bytes: 986_000_000,
        min_ram_bytes: 4 * 1024 * 1024 * 1024,  // 4 GB
        filename: "Qwen2.5-1.5B-Instruct-Q4_K_M.gguf",
        url: "https://huggingface.co/bartowski/Qwen2.5-1.5B-Instruct-GGUF/resolve/main/Qwen2.5-1.5B-Instruct-Q4_K_M.gguf",
    },
    CatalogEntry {
        id: "qwen2.5-3b-q4",
        name: "Qwen 2.5 Medium (3B)",
        description: "Higher quality. Better at multi-step tasks. Needs ~6 GB RAM.",
        size_bytes: 1_930_000_000,
        min_ram_bytes: 6 * 1024 * 1024 * 1024,  // 6 GB
        filename: "Qwen2.5-3B-Instruct-Q4_K_M.gguf",
        url: "https://huggingface.co/bartowski/Qwen2.5-3B-Instruct-GGUF/resolve/main/Qwen2.5-3B-Instruct-Q4_K_M.gguf",
    },
    CatalogEntry {
        id: "qwen2.5-7b-q4",
        name: "Qwen 2.5 Large (7B)",
        description: "Best quality + strongest at agentic multi-step tasks. Needs ~10 GB RAM or a GPU.",
        size_bytes: 4_680_000_000,
        min_ram_bytes: 10 * 1024 * 1024 * 1024,  // 10 GB
        filename: "Qwen2.5-7B-Instruct-Q4_K_M.gguf",
        url: "https://huggingface.co/bartowski/Qwen2.5-7B-Instruct-GGUF/resolve/main/Qwen2.5-7B-Instruct-Q4_K_M.gguf",
    },
    CatalogEntry {
        id: "llama-3.1-8b-q4",
        name: "Llama 3.1 (8B)",
        description: "Top quality alternative. Strong reasoning + writing. Needs ~11 GB RAM or a GPU.",
        size_bytes: 4_920_000_000,
        min_ram_bytes: 11 * 1024 * 1024 * 1024,  // 11 GB
        filename: "Meta-Llama-3.1-8B-Instruct-Q4_K_M.gguf",
        url: "https://huggingface.co/bartowski/Meta-Llama-3.1-8B-Instruct-GGUF/resolve/main/Meta-Llama-3.1-8B-Instruct-Q4_K_M.gguf",
    },
];

// ── Path helpers ─────────────────────────────────────────────────────────────

fn models_dir(app: &AppHandle) -> PathBuf {
    app.path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("ai_models")
}

/// Locate the `ai-worker` sidecar binary.
///
/// In development (`cargo tauri dev`): next to the main executable in
/// `target/debug/`.  In a production app bundle: Tauri places external
/// binaries in the same directory as the main executable.
fn worker_bin_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let dir = exe.parent().ok_or("executable has no parent directory")?;

    let name = if cfg!(windows) { "ai-worker.exe" } else { "ai-worker" };

    // Primary: same directory as the app binary (works for dev + bundle)
    let candidate = dir.join(name);
    if candidate.exists() {
        return Ok(candidate);
    }

    // macOS app bundle: binary is in Contents/MacOS/, also check Contents/Resources/
    #[cfg(target_os = "macos")]
    if let Some(resources) = dir.parent().map(|p| p.join("Resources").join(name)) {
        if resources.exists() {
            return Ok(resources);
        }
    }

    Err(format!(
        "ai-worker not found in {} — run `cargo build` first",
        dir.display()
    ))
}

// ── Worker process state ──────────────────────────────────────────────────────

/// A line parsed from the worker's stdout.
enum WorkerLine {
    Token { id: String, text: String },
    Done { id: String },
    Error { id: String, message: String },
}

/// Handle to the long-lived worker process.
///
/// The worker stays alive between inference requests (model loaded once).
/// One request runs at a time — the caller holds the `AiLocalState` mutex
/// for the duration of each inference so requests queue naturally.
pub struct AiWorkerHandle {
    pub model_id: String,
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    /// Background thread sends parsed lines from worker stdout.
    line_rx: mpsc::Receiver<WorkerLine>,
    /// Kept to ensure the thread lives as long as the handle.
    _reader: thread::JoinHandle<()>,
}

pub struct AiLocalState {
    pub worker: Arc<Mutex<Option<AiWorkerHandle>>>,
    /// True once a local model has been loaded (and until it is explicitly
    /// unloaded). Stays true even if the worker process later dies, so the
    /// caller knows the user intended local-only inference and must NOT be
    /// silently redirected to a remote cloud provider. See docops_llm_call.
    pub local_active: Arc<AtomicBool>,
}

impl AiLocalState {
    pub fn new() -> Self {
        Self {
            worker: Arc::new(Mutex::new(None)),
            local_active: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Spawn the worker process and start the background stdout reader.
fn start_worker(model_path: &PathBuf) -> Result<AiWorkerHandle, String> {
    let bin = worker_bin_path()?;
    if !bin.exists() {
        return Err(format!("ai-worker binary not found at {}", bin.display()));
    }

    let mut child = std::process::Command::new(&bin)
        .arg(model_path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit()) // worker logs go to main process stderr
        .spawn()
        .map_err(|e| format!("spawn ai-worker: {e}"))?;

    let stdin = child.stdin.take().ok_or("no stdin")?;
    let stdout = child.stdout.take().ok_or("no stdout")?;

    let (tx, rx) = mpsc::channel::<WorkerLine>();
    let reader = thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let line = match line {
                Ok(l) if !l.trim().is_empty() => l,
                Ok(_) => continue,
                Err(_) => break,
            };
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                let id = v["id"].as_str().unwrap_or("").to_string();
                match v["t"].as_str() {
                    Some("tok") => {
                        let text = v["v"].as_str().unwrap_or("").to_string();
                        if tx.send(WorkerLine::Token { id, text }).is_err() {
                            break;
                        }
                    }
                    Some("done") => {
                        if tx.send(WorkerLine::Done { id }).is_err() {
                            break;
                        }
                    }
                    Some("err") => {
                        let message = v["v"].as_str().unwrap_or("unknown error").to_string();
                        if tx.send(WorkerLine::Error { id, message }).is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        // Sending to a closed receiver is fine; the reader exits silently.
    });

    // Give the worker a moment to load the model before declaring ready.
    // The caller (`ai_load_model`) waits for the "ready" signal by trying
    // a no-op inference.  For now we just let it proceed — the model load
    // time is absorbed into the first real request.

    Ok(AiWorkerHandle {
        model_id: String::new(), // filled by caller
        child,
        stdin,
        line_rx: rx,
        _reader: reader,
    })
}

// ── Download progress event payload ──────────────────────────────────────────

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadProgress {
    model_id: String,
    downloaded_bytes: u64,
    total_bytes: u64,
}

// ── Serialisable types returned to the frontend ───────────────────────────────

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub size_bytes: u64,
    pub downloaded: bool,
    pub active: bool,
    /// False when the system lacks the RAM to run this model without a GPU.
    pub compatible: bool,
    /// Human-readable note when `compatible` is false, or a performance tip.
    pub compatibility_note: Option<String>,
    /// True for the single largest model this machine's RAM can comfortably run
    /// — the UI highlights it as the default choice.
    pub recommended: bool,
}

// ── Tauri commands ────────────────────────────────────────────────────────────

#[tauri::command]
pub fn ai_system_info() -> SystemInfo {
    detect_system()
}

#[tauri::command]
pub async fn ai_list_models(
    app: AppHandle,
    state: tauri::State<'_, AiLocalState>,
) -> Result<Vec<ModelInfo>, String> {
    let dir = models_dir(&app);
    let sys = detect_system();
    let active_id = state
        .worker
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|w| w.model_id.clone());

    let has_gpu = sys.has_metal || sys.has_cuda;

    // Recommend the largest model this machine's RAM can comfortably hold. Gate
    // on RAM even with a GPU: Apple Silicon's unified memory means the GPU shares
    // system RAM, so an 8 GB Mac should not be steered to an 8B model. Falls back
    // to the smallest model on very low-RAM devices.
    let recommended_id = CATALOG
        .iter()
        .filter(|e| sys.total_ram_bytes >= e.min_ram_bytes)
        .max_by_key(|e| e.size_bytes)
        .map(|e| e.id)
        .unwrap_or(CATALOG[0].id);

    Ok(CATALOG
        .iter()
        .map(|e| {
            let compatible = has_gpu || sys.total_ram_bytes >= e.min_ram_bytes;
            let compatibility_note = if !compatible {
                Some(format!(
                    "Needs {} RAM on CPU (you have {})",
                    fmt_bytes(e.min_ram_bytes),
                    fmt_bytes(sys.total_ram_bytes)
                ))
            } else if !has_gpu {
                Some("CPU only — responses will be slow".to_string())
            } else {
                None
            };

            ModelInfo {
                id: e.id.to_string(),
                name: e.name.to_string(),
                description: e.description.to_string(),
                size_bytes: e.size_bytes,
                downloaded: dir.join(e.filename).exists(),
                active: active_id.as_deref() == Some(e.id),
                compatible,
                compatibility_note,
                recommended: e.id == recommended_id,
            }
        })
        .collect())
}

/// Model ids with a download in flight. A second `ai_download_model` for the
/// same id would `File::create` the SAME deterministic `.part` path and
/// interleave writes into a corrupt file, so we refuse concurrent downloads.
static DOWNLOADS_IN_PROGRESS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// RAII marker: clears the in-progress entry on every exit path (return, `?`,
/// or panic), so a failed download never leaves the id stuck as "downloading".
struct DownloadGuard(String);
impl Drop for DownloadGuard {
    fn drop(&mut self) {
        DOWNLOADS_IN_PROGRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

#[tauri::command]
pub async fn ai_download_model(app: AppHandle, model_id: String) -> Result<(), String> {
    let entry = CATALOG
        .iter()
        .find(|e| e.id == model_id)
        .ok_or_else(|| format!("unknown model id: {model_id}"))?;

    // Claim the download slot for this id, or bail if one is already running.
    {
        let mut set = DOWNLOADS_IN_PROGRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !set.insert(model_id.clone()) {
            return Err(format!("already downloading {model_id}"));
        }
    }
    let _download_guard = DownloadGuard(model_id.clone());

    let dir = models_dir(&app);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir: {e}"))?;

    let dest = dir.join(entry.filename);
    let tmp = dir.join(format!("{}.part", entry.filename));

    // Resume a prior partial download if a `.part` is present — for the same
    // URL the bytes are deterministic, so an existing prefix is valid.
    let resume_from = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);

    let mut request = reqwest::Client::new().get(entry.url);
    if resume_from > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={resume_from}-"));
    }
    let resp = request.send().await.map_err(|e| format!("request: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("server returned {}", resp.status()));
    }

    // 206 = the server honored our Range (body is the remaining bytes, appended
    // to the existing prefix). Anything else (200) = it sent the whole file, so
    // truncate and start over.
    let is_partial = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    let start = if is_partial { resume_from } else { 0 };
    // For 206 content_length is the REMAINING size; add the prefix for the total.
    let body_len = resp.content_length().unwrap_or(0);
    let total_bytes = if is_partial {
        start + body_len
    } else if body_len > 0 {
        body_len
    } else {
        entry.size_bytes
    };

    let mut file = if is_partial {
        std::fs::OpenOptions::new()
            .append(true)
            .open(&tmp)
            .map_err(|e| format!("open .part: {e}"))?
    } else {
        std::fs::File::create(&tmp).map_err(|e| format!("create: {e}"))?
    };
    let mut downloaded_bytes: u64 = start;
    let mut stream = resp.bytes_stream();

    // A stream error (dropped connection) returns early via `?` and leaves the
    // `.part` on disk, so the next call resumes from where this one stopped.
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| format!("stream: {e}"))?;
        file.write_all(&bytes).map_err(|e| format!("write: {e}"))?;
        downloaded_bytes += bytes.len() as u64;
        let _ = app.emit(
            "ai:download-progress",
            DownloadProgress {
                model_id: model_id.clone(),
                downloaded_bytes,
                total_bytes,
            },
        );
    }

    drop(file);
    // Guard against a truncated download: a stream that ends short would, if
    // promoted, load into llama.cpp as a corrupt model. Require the full
    // expected byte count before renaming. The `.part` is KEPT so a re-trigger
    // resumes rather than restarting from zero.
    if total_bytes > 0 && downloaded_bytes != total_bytes {
        return Err(format!(
            "download incomplete: got {downloaded_bytes} of {total_bytes} bytes (will resume on retry)"
        ));
    }
    std::fs::rename(&tmp, &dest).map_err(|e| format!("rename: {e}"))?;
    let _ = app.emit("ai:download-complete", &model_id);
    Ok(())
}

#[tauri::command]
pub async fn ai_delete_model(
    app: AppHandle,
    model_id: String,
    state: tauri::State<'_, AiLocalState>,
) -> Result<(), String> {
    // Unload first if this model is active.
    kill_worker_if_id(&state.worker, &model_id);

    let entry = CATALOG
        .iter()
        .find(|e| e.id == model_id)
        .ok_or_else(|| format!("unknown model id: {model_id}"))?;

    let path = models_dir(&app).join(entry.filename);
    if path.exists() {
        std::fs::remove_file(&path).map_err(|e| format!("delete: {e}"))?;
    }
    Ok(())
}

#[tauri::command]
pub async fn ai_load_model(
    app: AppHandle,
    model_id: String,
    state: tauri::State<'_, AiLocalState>,
) -> Result<(), String> {
    let entry = CATALOG
        .iter()
        .find(|e| e.id == model_id)
        .ok_or_else(|| format!("unknown model id: {model_id}"))?;

    let path = models_dir(&app).join(entry.filename);
    if !path.exists() {
        return Err(format!("model not downloaded: {}", entry.filename));
    }

    // Kill any currently running worker before loading a new one.
    kill_worker_any(&state.worker);

    let mut handle = tauri::async_runtime::spawn_blocking(move || start_worker(&path))
        .await
        .map_err(|e| format!("spawn: {e}"))??;

    handle.model_id = model_id.clone();

    *state.worker.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
    state.local_active.store(true, Ordering::Relaxed);
    // Remember this as the model to auto-load on the next launch — the worker is
    // a child process that dies with the app, so without this the user would
    // have to re-load a model every time they reopen the app.
    let _ = std::fs::write(models_dir(&app).join(".active_model"), &model_id);
    let _ = app.emit("ai:model-changed", serde_json::json!({ "modelId": model_id }));
    Ok(())
}

/// Load — in the background — the model the user last used (or, failing that,
/// any downloaded catalog model) so local AI works right after launch without a
/// manual "load" step. Called once from the Tauri setup hook. No-op when no
/// model is downloaded.
pub fn auto_load_downloaded_model(
    app: AppHandle,
    worker: Arc<Mutex<Option<AiWorkerHandle>>>,
    local_active: Arc<AtomicBool>,
) {
    tauri::async_runtime::spawn_blocking(move || {
        let dir = models_dir(&app);
        let last = std::fs::read_to_string(dir.join(".active_model"))
            .ok()
            .map(|s| s.trim().to_string());
        // Prefer the last-loaded model; otherwise the first downloaded entry.
        let chosen = CATALOG
            .iter()
            .find(|e| last.as_deref() == Some(e.id) && dir.join(e.filename).exists())
            .or_else(|| CATALOG.iter().find(|e| dir.join(e.filename).exists()));
        let Some(entry) = chosen else {
            eprintln!("[ai] auto-load: no downloaded model found");
            return;
        };
        let path = dir.join(entry.filename);
        match start_worker(&path) {
            Ok(mut handle) => {
                handle.model_id = entry.id.to_string();
                *worker.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
                local_active.store(true, Ordering::Relaxed);
                let _ = app.emit("ai:model-changed", serde_json::json!({ "modelId": entry.id }));
                eprintln!("[ai] auto-loaded model {}", entry.id);
            }
            Err(e) => eprintln!("[ai] auto-load failed for {}: {e}", entry.id),
        }
    });
}

#[tauri::command]
pub fn ai_unload_model(app: AppHandle, state: tauri::State<'_, AiLocalState>) {
    kill_worker_any(&state.worker);
    state.local_active.store(false, Ordering::Relaxed);
    let _ = app.emit("ai:model-changed", serde_json::json!({ "modelId": null }));
}

#[tauri::command]
pub fn ai_get_active_model(state: tauri::State<'_, AiLocalState>) -> Option<String> {
    state
        .worker
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|w| w.model_id.clone())
}

#[tauri::command]
pub async fn ai_local_infer(
    app: AppHandle,
    messages: serde_json::Value,
    tools: serde_json::Value,
    system: String,
    max_tokens: u32,
    state: tauri::State<'_, AiLocalState>,
) -> Result<serde_json::Value, String> {
    run_local_infer(state.worker.clone(), app, messages, tools, system, max_tokens).await
}

// ── Core inference (also called from docops_llm_call in lib.rs) ───────────────

pub async fn run_local_infer(
    worker_arc: Arc<Mutex<Option<AiWorkerHandle>>>,
    app: AppHandle,
    messages: serde_json::Value,
    tools: serde_json::Value,
    system: String,
    max_tokens: u32,
) -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut guard = worker_arc.lock().unwrap_or_else(|e| e.into_inner());
        let handle = guard.as_mut().ok_or("no local model loaded")?;

        let req_id = format!("r{:08x}", monotonic_ns());
        let prompt = build_qwen_prompt(&system, &messages, &tools)?;
        // Constrain tool-call JSON to the catalog when tools are offered.
        let grammar = build_tool_grammar(&tools);

        // Write the request to the worker's stdin.
        let req_json = serde_json::json!({
            "id": req_id,
            "prompt": prompt,
            "maxTokens": max_tokens,
            "grammar": grammar,
        });
        writeln!(handle.stdin, "{}", req_json).map_err(|e| format!("write request: {e}"))?;

        // Per-token timeout: if no new output arrives within this window the
        // worker is considered hung and is killed.
        let token_timeout = Duration::from_secs(60);
        let mut assembled = String::new();
        let mut tool_call_buf = String::new();

        loop {
            match handle.line_rx.recv_timeout(token_timeout) {
                Ok(WorkerLine::Token { id, text }) if id == req_id => {
                    assembled.push_str(&text);
                    tool_call_buf.push_str(&text);
                    // Emit streaming event so the frontend can render tokens live.
                    let _ = app.emit(
                        "ai:stream-token",
                        serde_json::json!({"id": req_id, "text": text}),
                    );
                }
                Ok(WorkerLine::Done { id }) if id == req_id => {
                    break;
                }
                Ok(WorkerLine::Error { id, message }) if id == req_id => {
                    return Err(message);
                }
                Ok(_) => {
                    // Event from a previous/stale request — discard.
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // Worker hasn't produced a token in 60 s — kill it.
                    handle.child.kill().ok();
                    *guard = None;
                    let _ = app.emit(
                        "ai:stream-error",
                        serde_json::json!({"id": req_id, "message": "inference timed out"}),
                    );
                    return Err("inference timed out (60 s per token)".to_string());
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    // Worker process exited unexpectedly.
                    *guard = None;
                    let _ = app.emit(
                        "ai:stream-error",
                        serde_json::json!({"id": req_id, "message": "worker process exited"}),
                    );
                    return Err("worker process exited unexpectedly".to_string());
                }
            }
        }

        let _ = app.emit("ai:stream-done", serde_json::json!({"id": req_id}));

        // Clean up stop sequences from the assembled output.
        let text = assembled
            .find("<|im_end|>")
            .map(|p| &assembled[..p])
            .unwrap_or(&assembled)
            .trim()
            .to_string();

        parse_to_anthropic_response(&text)
    })
    .await
    .map_err(|e| format!("spawn: {e}"))?
}

// ── Worker lifecycle helpers ──────────────────────────────────────────────────

fn kill_worker_if_id(arc: &Arc<Mutex<Option<AiWorkerHandle>>>, id: &str) {
    let mut guard = arc.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().map(|w| w.model_id.as_str()) == Some(id) {
        if let Some(ref mut w) = *guard {
            w.child.kill().ok();
        }
        *guard = None;
    }
}

fn kill_worker_any(arc: &Arc<Mutex<Option<AiWorkerHandle>>>) {
    let mut guard = arc.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref mut w) = *guard {
        w.child.kill().ok();
    }
    *guard = None;
}

// ── Grammar building ──────────────────────────────────────────────────────────

/// Build a GBNF grammar constraining the JSON that follows a `<tool_call>` tag
/// to `{"name": <one of the catalog tool names>, "arguments": <json object>}`
/// followed by `</tool_call>`. Returns `None` when there are no tools (plain
/// text calls run unconstrained).
///
/// The grammar is applied lazily (triggered by `<tool_call>`) in the worker, so
/// the model can still emit a free-text answer; only tool calls are forced
/// well-formed. No regex `pattern` rules are used (llama.cpp rejects those).
pub fn build_tool_grammar(tools: &serde_json::Value) -> Option<String> {
    let arr = tools.as_array()?;
    let names: Vec<String> = arr
        .iter()
        .filter_map(|t| t.get("name").and_then(|n| n.as_str()))
        .map(|n| format!("\"\\\"{n}\\\"\""))
        .collect();
    if names.is_empty() {
        return None;
    }
    let name_alts = names.join(" | ");
    // Standard JSON sub-grammar for `arguments`, plus the tool_call wrapper.
    let template = r##"
root ::= ws "{" ws "\"name\"" ws ":" ws name ws "," ws "\"arguments\"" ws ":" ws object ws "}" ws "</tool_call>"
name ::= __NAMES__
object ::= "{" ws ( pair ( ws "," ws pair )* )? ws "}"
pair ::= string ws ":" ws value
value ::= object | array | string | number | "true" | "false" | "null"
array ::= "[" ws ( value ( ws "," ws value )* )? ws "]"
string ::= "\"" strchar* "\""
strchar ::= [^"\\] | "\\" escape
escape ::= ["\\/bfnrt] | "u" hex hex hex hex
hex ::= [0-9a-fA-F]
number ::= "-"? ("0" | [1-9] [0-9]*) ("." [0-9]+)? ([eE] [-+]? [0-9]+)?
ws ::= [ \t\n]*
"##;
    Some(template.replace("__NAMES__", &name_alts))
}

// ── Prompt building ───────────────────────────────────────────────────────────

/// Converts Anthropic-format messages + tools to a Qwen2.5 chatml prompt string.
pub fn build_qwen_prompt(
    system: &str,
    messages: &serde_json::Value,
    tools: &serde_json::Value,
) -> Result<String, String> {
    let mut p = String::with_capacity(4096);

    p.push_str("<|im_start|>system\n");
    p.push_str(system);

    if let Some(arr) = tools.as_array() {
        if !arr.is_empty() {
            p.push_str(
                "\n\n# Tools\n\n\
                 You may call one or more functions to assist with the user query.\n\n\
                 You are provided with function signatures within <tools></tools> XML tags:\n\
                 <tools>\n",
            );
            for tool in arr {
                // Anthropic uses `input_schema`; Qwen2.5 expects `parameters`.
                let func = serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": tool.get("name"),
                        "description": tool.get("description"),
                        "parameters": tool.get("input_schema"),
                    }
                });
                p.push_str(&serde_json::to_string(&func).unwrap_or_default());
                p.push('\n');
            }
            p.push_str(
                "</tools>\n\n\
                 For each function call return a JSON object within <tool_call></tool_call> tags:\n\
                 <tool_call>\n\
                 {\"name\": <function-name>, \"arguments\": <args-json>}\n\
                 </tool_call>",
            );
        }
    }
    p.push_str("\n<|im_end|>\n");

    let msgs = messages.as_array().ok_or("messages must be an array")?;
    for msg in msgs {
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("user");
        match role {
            "user" => match msg.get("content") {
                Some(serde_json::Value::String(s)) => {
                    p.push_str("<|im_start|>user\n");
                    p.push_str(s);
                    p.push_str("\n<|im_end|>\n");
                }
                Some(serde_json::Value::Array(blocks)) => {
                    let mut tool_results: Vec<&str> = vec![];
                    let mut texts: Vec<&str> = vec![];
                    for b in blocks {
                        match b.get("type").and_then(|t| t.as_str()) {
                            Some("tool_result") => {
                                if let Some(c) = b.get("content").and_then(|c| c.as_str()) {
                                    tool_results.push(c);
                                }
                            }
                            Some("text") => {
                                if let Some(t) = b.get("text").and_then(|t| t.as_str()) {
                                    texts.push(t);
                                }
                            }
                            _ => {}
                        }
                    }
                    for tr in tool_results {
                        p.push_str("<|im_start|>tool\n");
                        p.push_str(tr);
                        p.push_str("\n<|im_end|>\n");
                    }
                    if !texts.is_empty() {
                        p.push_str("<|im_start|>user\n");
                        p.push_str(&texts.join("\n"));
                        p.push_str("\n<|im_end|>\n");
                    }
                }
                _ => {}
            },
            "assistant" => {
                p.push_str("<|im_start|>assistant\n");
                match msg.get("content") {
                    Some(serde_json::Value::String(s)) => p.push_str(s),
                    Some(serde_json::Value::Array(blocks)) => {
                        for b in blocks {
                            match b.get("type").and_then(|t| t.as_str()) {
                                Some("text") => {
                                    if let Some(t) = b.get("text").and_then(|t| t.as_str()) {
                                        p.push_str(t);
                                    }
                                }
                                Some("tool_use") => {
                                    let name = b
                                        .get("name")
                                        .and_then(|n| n.as_str())
                                        .unwrap_or("unknown");
                                    let input = b
                                        .get("input")
                                        .cloned()
                                        .unwrap_or(serde_json::json!({}));
                                    p.push_str("\n<tool_call>\n");
                                    p.push_str(&format!(
                                        "{{\"name\": \"{name}\", \"arguments\": {}}}",
                                        serde_json::to_string(&input).unwrap_or_default()
                                    ));
                                    p.push_str("\n</tool_call>");
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                p.push_str("\n<|im_end|>\n");
            }
            _ => {}
        }
    }

    p.push_str("<|im_start|>assistant\n");
    Ok(p)
}

// ── Response parsing ──────────────────────────────────────────────────────────

fn parse_to_anthropic_response(text: &str) -> Result<serde_json::Value, String> {
    if let Some((call, pre)) = extract_tool_call(text) {
        let name = call.get("name").and_then(|n| n.as_str()).unwrap_or("unknown");
        let arguments = call
            .get("arguments")
            .cloned()
            .unwrap_or(serde_json::json!({}));
        let mut content: Vec<serde_json::Value> = vec![];
        if !pre.trim().is_empty() {
            content.push(serde_json::json!({"type": "text", "text": pre.trim()}));
        }
        content.push(serde_json::json!({
            "type": "tool_use",
            "id": format!("tu_{:08x}", monotonic_ns()),
            "name": name,
            "input": arguments,
        }));
        return Ok(serde_json::json!({
            "content": content,
            "stop_reason": "tool_use",
        }));
    }

    Ok(serde_json::json!({
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
    }))
}

/// Extract a `{ "name", "arguments" }` tool call from a small-model response,
/// tolerating format drift. Returns `(call_json, leading_text_before_the_call)`.
///
/// Handled shapes (in priority order):
///   1. `<tool_call> ... </tool_call>` — canonical Qwen/Hermes tags.
///   2. `<tool_call>` with no closing tag (model stopped early / dropped `</tool_call>`).
///   3. A ```json … ``` (or bare ```) fenced block containing the JSON.
///   4. Untagged: the first balanced `{...}` object that parses and has a `name` field.
fn extract_tool_call(text: &str) -> Option<(serde_json::Value, String)> {
    // 1 & 2 — opening <tool_call> tag present.
    if let Some(open) = text.find("<tool_call>") {
        let after = open + "<tool_call>".len();
        let inner = match text[after..].find("</tool_call>") {
            Some(close) => &text[after..after + close],
            None => &text[after..], // dropped closing tag — take the rest
        };
        if let Some(call) = parse_tool_call_json(inner) {
            return Some((call, text[..open].to_string()));
        }
    }

    // 3 — markdown-fenced JSON: ```json { ... } ``` or ``` { ... } ```
    if let Some(fence_start) = text.find("```") {
        let rest = &text[fence_start + 3..];
        // skip an optional language tag up to the first newline
        let body_start = rest.find('\n').map(|n| n + 1).unwrap_or(0);
        let body = &rest[body_start..];
        let body = body.split("```").next().unwrap_or(body);
        if let Some(call) = parse_tool_call_json(body) {
            return Some((call, text[..fence_start].to_string()));
        }
    }

    // 4 — untagged bare JSON object that looks like a tool call.
    if let Some(obj_start) = text.find('{') {
        if let Some(call) = parse_tool_call_json(&text[obj_start..]) {
            if call.get("name").and_then(|n| n.as_str()).is_some() {
                return Some((call, text[..obj_start].to_string()));
            }
        }
    }

    None
}

/// Parse a `{ "name", "arguments" }` object out of a slice, tolerating trailing
/// prose after the closing brace by scanning for the first balanced object.
fn parse_tool_call_json(s: &str) -> Option<serde_json::Value> {
    let s = s.trim();
    // Fast path: the whole slice is valid JSON.
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(s) {
        if v.is_object() {
            return Some(v);
        }
    }
    // Slow path: find the first balanced { ... } (ignoring braces inside strings).
    let bytes = s.as_bytes();
    let start = bytes.iter().position(|&b| b == b'{')?;
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    let candidate = &s[start..=i];
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(candidate) {
                        if v.is_object() {
                            return Some(v);
                        }
                    }
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

// ── Utilities ─────────────────────────────────────────────────────────────────

fn monotonic_ns() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos()
}

fn fmt_bytes(n: u64) -> String {
    if n >= 1 << 30 {
        format!("{:.1} GB", n as f64 / (1u64 << 30) as f64)
    } else if n >= 1 << 20 {
        format!("{} MB", n >> 20)
    } else {
        format!("{} KB", n >> 10)
    }
}

#[cfg(test)]
mod parse_tests {
    use super::parse_to_anthropic_response;

    fn is_tool_use(v: &serde_json::Value, name: &str) -> bool {
        v["stop_reason"] == "tool_use"
            && v["content"]
                .as_array()
                .map(|c| c.iter().any(|b| b["type"] == "tool_use" && b["name"] == name))
                .unwrap_or(false)
    }

    #[test]
    fn canonical_tags() {
        let t = "<tool_call>\n{\"name\": \"get_doc_stats\", \"arguments\": {}}\n</tool_call>";
        assert!(is_tool_use(&parse_to_anthropic_response(t).unwrap(), "get_doc_stats"));
    }

    #[test]
    fn tags_on_same_line() {
        let t = "<tool_call>{\"name\":\"get_outline\",\"arguments\":{}}</tool_call>";
        assert!(is_tool_use(&parse_to_anthropic_response(t).unwrap(), "get_outline"));
    }

    #[test]
    fn missing_closing_tag() {
        let t = "<tool_call>\n{\"name\": \"get_doc_stats\", \"arguments\": {}}";
        assert!(is_tool_use(&parse_to_anthropic_response(t).unwrap(), "get_doc_stats"));
    }

    #[test]
    fn markdown_json_fence() {
        let t = "```json\n{\"name\": \"find_text\", \"arguments\": {\"query\": \"foo\"}}\n```";
        assert!(is_tool_use(&parse_to_anthropic_response(t).unwrap(), "find_text"));
    }

    #[test]
    fn bare_json_no_tags() {
        let t = "{\"name\": \"get_doc_stats\", \"arguments\": {}}";
        assert!(is_tool_use(&parse_to_anthropic_response(t).unwrap(), "get_doc_stats"));
    }

    #[test]
    fn trailing_prose_after_json() {
        let t = "<tool_call>\n{\"name\": \"get_doc_stats\", \"arguments\": {}}\n</tool_call>\nLet me check.";
        assert!(is_tool_use(&parse_to_anthropic_response(t).unwrap(), "get_doc_stats"));
    }

    #[test]
    fn plain_text_is_end_turn() {
        let t = "Here is a summary of your document.";
        let v = parse_to_anthropic_response(t).unwrap();
        assert_eq!(v["stop_reason"], "end_turn");
        assert_eq!(v["content"][0]["text"], "Here is a summary of your document.");
    }

    #[test]
    fn prose_with_braces_not_a_tool_call() {
        // A JSON object without a "name" field must not be treated as a tool call.
        let t = "The config was {\"port\": 8080}.";
        assert_eq!(parse_to_anthropic_response(t).unwrap()["stop_reason"], "end_turn");
    }
}

#[cfg(test)]
mod grammar_tests {
    use super::build_tool_grammar;

    #[test]
    fn none_when_no_tools() {
        assert!(build_tool_grammar(&serde_json::json!([])).is_none());
        assert!(build_tool_grammar(&serde_json::json!(null)).is_none());
    }

    #[test]
    fn enumerates_catalog_tool_names() {
        let tools = serde_json::json!([
            { "name": "get_doc_stats", "input_schema": {} },
            { "name": "rewrite_selection", "input_schema": {} },
        ]);
        let g = build_tool_grammar(&tools).expect("grammar");
        // Each tool name appears as a quoted GBNF string-literal alternative.
        assert!(g.contains(r#""\"get_doc_stats\"""#));
        assert!(g.contains(r#""\"rewrite_selection\"""#));
        assert!(g.contains(" | "));
        // The wrapper forces the tool_call shape and closing tag.
        assert!(g.contains(r#""\"name\"""#));
        assert!(g.contains(r#""\"arguments\"""#));
        assert!(g.contains("</tool_call>"));
        // No regex `pattern` rules (llama.cpp rejects those).
        assert!(!g.contains("pattern"));
    }
}

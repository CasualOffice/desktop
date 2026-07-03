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

//! Offline AI: download, manage, and run local GGUF models via llama-cpp-2.
//!
//! One model is loaded at a time.  Inference runs on a blocking thread so it
//! never stalls the Tauri async runtime.  `docops_llm_call` in lib.rs checks
//! `AiLocalState` first; if a model is loaded it calls `run_local_infer`
//! instead of the remote HTTP path.
//!
//! All models are Qwen2.5-Instruct GGUF (Q4_K_M) from bartowski on HuggingFace.
//! Prompt format and tool-call syntax follow the Qwen2.5 chatml convention
//! so the existing Anthropic-format DocOps transport works unchanged.

use std::io::Write as IoWrite;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use llama_cpp_2::{
    context::params::LlamaContextParams,
    llama_backend::LlamaBackend,
    llama_batch::LlamaBatch,
    model::{params::LlamaModelParams, AddBos, LlamaModel},
    sampling::LlamaSampler,
};

// ── Backend singleton ──────────────────────────────────────────────────────

static LLAMA_BACKEND: OnceLock<LlamaBackend> = OnceLock::new();

fn llama_backend() -> Result<&'static LlamaBackend, String> {
    if let Some(b) = LLAMA_BACKEND.get() {
        return Ok(b);
    }
    let backend = LlamaBackend::init().map_err(|e| format!("llama backend init: {e}"))?;
    // Ignore the error if another thread won the race — get() below returns Some.
    let _ = LLAMA_BACKEND.set(backend);
    LLAMA_BACKEND
        .get()
        .ok_or_else(|| "backend not initialized".to_string())
}

// ── Loaded model state (Tauri managed state) ───────────────────────────────

pub struct LoadedModel {
    pub id: String,
    model: LlamaModel,
}

// LlamaModel wraps a C pointer to a read-only llama_model that llama.cpp
// guarantees is thread-safe for concurrent inference after loading.
unsafe impl Send for LoadedModel {}
unsafe impl Sync for LoadedModel {}

pub struct AiLocalState {
    pub loaded: Arc<Mutex<Option<LoadedModel>>>,
}

impl AiLocalState {
    pub fn new() -> Self {
        Self {
            loaded: Arc::new(Mutex::new(None)),
        }
    }
}

// ── Model catalog ──────────────────────────────────────────────────────────

struct CatalogEntry {
    id: &'static str,
    name: &'static str,
    description: &'static str,
    size_bytes: u64,
    filename: &'static str,
    url: &'static str,
}

const CATALOG: &[CatalogEntry] = &[
    CatalogEntry {
        id: "qwen2.5-0.5b-q4",
        name: "Qwen 2.5 Mini (0.5B)",
        description: "Fastest. Works on any hardware. Good for simple queries.",
        size_bytes: 397_000_000,
        filename: "Qwen2.5-0.5B-Instruct-Q4_K_M.gguf",
        url: "https://huggingface.co/bartowski/Qwen2.5-0.5B-Instruct-GGUF/resolve/main/Qwen2.5-0.5B-Instruct-Q4_K_M.gguf",
    },
    CatalogEntry {
        id: "qwen2.5-1.5b-q4",
        name: "Qwen 2.5 Small (1.5B)",
        description: "Recommended. Good balance of speed and quality.",
        size_bytes: 986_000_000,
        filename: "Qwen2.5-1.5B-Instruct-Q4_K_M.gguf",
        url: "https://huggingface.co/bartowski/Qwen2.5-1.5B-Instruct-GGUF/resolve/main/Qwen2.5-1.5B-Instruct-Q4_K_M.gguf",
    },
    CatalogEntry {
        id: "qwen2.5-3b-q4",
        name: "Qwen 2.5 Medium (3B)",
        description: "Higher quality. Needs ~4 GB RAM. Better at complex tasks.",
        size_bytes: 1_930_000_000,
        filename: "Qwen2.5-3B-Instruct-Q4_K_M.gguf",
        url: "https://huggingface.co/bartowski/Qwen2.5-3B-Instruct-GGUF/resolve/main/Qwen2.5-3B-Instruct-Q4_K_M.gguf",
    },
];

// ── Path helpers ───────────────────────────────────────────────────────────

fn models_dir(app: &AppHandle) -> PathBuf {
    app.path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("ai_models")
}

// ── Serialisable types returned to the frontend ───────────────────────────

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub size_bytes: u64,
    pub downloaded: bool,
    pub active: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadProgress {
    model_id: String,
    downloaded_bytes: u64,
    total_bytes: u64,
}

// ── Tauri commands ─────────────────────────────────────────────────────────

#[tauri::command]
pub async fn ai_list_models(
    app: AppHandle,
    state: tauri::State<'_, AiLocalState>,
) -> Result<Vec<ModelInfo>, String> {
    let dir = models_dir(&app);
    let active_id = state
        .loaded
        .lock()
        .unwrap()
        .as_ref()
        .map(|m| m.id.clone());

    Ok(CATALOG
        .iter()
        .map(|e| ModelInfo {
            id: e.id.to_string(),
            name: e.name.to_string(),
            description: e.description.to_string(),
            size_bytes: e.size_bytes,
            downloaded: dir.join(e.filename).exists(),
            active: active_id.as_deref() == Some(e.id),
        })
        .collect())
}

#[tauri::command]
pub async fn ai_download_model(app: AppHandle, model_id: String) -> Result<(), String> {
    let entry = CATALOG
        .iter()
        .find(|e| e.id == model_id)
        .ok_or_else(|| format!("unknown model id: {model_id}"))?;

    let dir = models_dir(&app);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir: {e}"))?;

    let dest = dir.join(entry.filename);
    let tmp = dir.join(format!("{}.part", entry.filename));

    let resp = reqwest::Client::new()
        .get(entry.url)
        .send()
        .await
        .map_err(|e| format!("download request: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("server returned {}", resp.status()));
    }

    let total_bytes = resp.content_length().unwrap_or(entry.size_bytes);
    let mut downloaded_bytes: u64 = 0;

    let mut file = std::fs::File::create(&tmp).map_err(|e| format!("create file: {e}"))?;
    let mut stream = resp.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| format!("stream error: {e}"))?;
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
    {
        let mut guard = state.loaded.lock().unwrap();
        if guard.as_ref().map(|m| m.id.as_str()) == Some(&*model_id) {
            *guard = None;
        }
    }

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

    let state_arc = state.loaded.clone();
    let mid = model_id.clone();

    tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        let backend = llama_backend()?;
        let params = LlamaModelParams::default();
        let model = LlamaModel::load_from_file(backend, &path, &params)
            .map_err(|e| format!("load model: {e}"))?;
        let mut guard = state_arc.lock().unwrap();
        *guard = Some(LoadedModel { id: mid, model });
        Ok(())
    })
    .await
    .map_err(|e| format!("spawn: {e}"))??;

    Ok(())
}

#[tauri::command]
pub fn ai_unload_model(state: tauri::State<'_, AiLocalState>) {
    *state.loaded.lock().unwrap() = None;
}

#[tauri::command]
pub fn ai_get_active_model(state: tauri::State<'_, AiLocalState>) -> Option<String> {
    state.loaded.lock().unwrap().as_ref().map(|m| m.id.clone())
}

#[tauri::command]
pub async fn ai_local_infer(
    messages: serde_json::Value,
    tools: serde_json::Value,
    system: String,
    max_tokens: u32,
    state: tauri::State<'_, AiLocalState>,
) -> Result<serde_json::Value, String> {
    run_local_infer(state.loaded.clone(), messages, tools, system, max_tokens).await
}

// ── Core inference (also called from docops_llm_call in lib.rs) ───────────

pub async fn run_local_infer(
    state_arc: Arc<Mutex<Option<LoadedModel>>>,
    messages: serde_json::Value,
    tools: serde_json::Value,
    system: String,
    max_tokens: u32,
) -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let guard = state_arc.lock().unwrap();
        let loaded = guard.as_ref().ok_or("no local model loaded")?;
        let prompt = build_qwen_prompt(&system, &messages, &tools)?;
        let raw = run_inference_blocking(&loaded.model, &prompt, max_tokens)?;
        parse_to_anthropic_response(&raw)
    })
    .await
    .map_err(|e| format!("spawn: {e}"))?
}

// ── Prompt building ────────────────────────────────────────────────────────

/// Converts Anthropic-format messages + tools to a Qwen2.5 chatml prompt.
fn build_qwen_prompt(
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
                // Anthropic uses `input_schema`; remap to `parameters` for Qwen2.5.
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
        let content = msg.get("content");

        match role {
            "user" => match content {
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
                match content {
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
                                    let input =
                                        b.get("input").cloned().unwrap_or(serde_json::json!({}));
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

// ── Inference loop ─────────────────────────────────────────────────────────

fn run_inference_blocking(
    model: &LlamaModel,
    prompt: &str,
    max_new_tokens: u32,
) -> Result<String, String> {
    let backend = llama_backend()?;

    let ctx_params = LlamaContextParams::default().with_n_ctx(NonZeroU32::new(4096));
    let mut ctx = model
        .new_context(backend, ctx_params)
        .map_err(|e| format!("context: {e}"))?;

    let tokens = model
        .str_to_token(prompt, AddBos::Always)
        .map_err(|e| format!("tokenize: {e}"))?;

    if tokens.is_empty() {
        return Ok(String::new());
    }

    let n_prompt = tokens.len();
    let mut batch = LlamaBatch::new(n_prompt.max(512), 1);
    for (i, &tok) in tokens.iter().enumerate() {
        batch
            .add(tok, i as i32, &[0], i == n_prompt - 1)
            .map_err(|e| format!("batch add: {e}"))?;
    }
    ctx.decode(&mut batch)
        .map_err(|e| format!("prefill: {e}"))?;

    // Near-greedy sampling — temp≈0 produces deterministic JSON tool calls.
    let mut sampler =
        LlamaSampler::chain([LlamaSampler::temp(0.05), LlamaSampler::greedy()], false);

    let mut output = String::with_capacity(512);
    let mut n_cur = n_prompt;

    for _ in 0..max_new_tokens {
        let tok = sampler.sample(&ctx, batch.n_tokens() as i32 - 1);
        sampler.accept(tok);

        if model.is_eog_token(tok) {
            break;
        }

        let bytes = model
            .token_to_piece_bytes(tok, 8, false, None)
            .map_err(|e| format!("token_to_piece: {e}"))?;
        output.push_str(&String::from_utf8_lossy(&bytes));

        if output.contains("</tool_call>") {
            break;
        }
        if let Some(pos) = output.find("<|im_end|>") {
            output.truncate(pos);
            break;
        }

        batch.clear();
        batch
            .add(tok, n_cur as i32, &[0], true)
            .map_err(|e| format!("batch add loop: {e}"))?;
        n_cur += 1;
        ctx.decode(&mut batch)
            .map_err(|e| format!("decode: {e}"))?;
    }

    Ok(output.trim().to_string())
}

// ── Response parsing ───────────────────────────────────────────────────────

fn parse_to_anthropic_response(text: &str) -> Result<serde_json::Value, String> {
    if let (Some(start), Some(end)) = (text.find("<tool_call>"), text.find("</tool_call>")) {
        let json_str = text[start + "<tool_call>".len()..end].trim();
        if let Ok(call) = serde_json::from_str::<serde_json::Value>(json_str) {
            let name = call.get("name").and_then(|n| n.as_str()).unwrap_or("unknown");
            let arguments = call.get("arguments").cloned().unwrap_or(serde_json::json!({}));
            let pre = text[..start].trim();
            let mut content: Vec<serde_json::Value> = vec![];
            if !pre.is_empty() {
                content.push(serde_json::json!({"type": "text", "text": pre}));
            }
            content.push(serde_json::json!({
                "type": "tool_use",
                "id": format!("tu_{}", monotonic_id()),
                "name": name,
                "input": arguments,
            }));
            return Ok(serde_json::json!({
                "content": content,
                "stop_reason": "tool_use",
            }));
        }
    }

    Ok(serde_json::json!({
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
    }))
}

fn monotonic_id() -> String {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    format!("{ns:08x}")
}

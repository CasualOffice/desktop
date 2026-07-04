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

//! AI inference worker — runs as a separate process for isolation.
//!
//! The parent process spawns this binary with the model path as argv[1].
//! Communication is over stdin/stdout using newline-delimited JSON.
//!
//! stdin  → {"id":"<req-id>","prompt":"<qwen-chatml>","maxTokens":N}\n
//! stdout ← {"t":"tok","id":"<req-id>","v":"<text-piece>"}\n  (per token)
//! stdout ← {"t":"done","id":"<req-id>"}\n
//! stdout ← {"t":"err","id":"<req-id>","v":"<message>"}\n
//!
//! The process stays alive between requests (model is loaded once).
//! It exits cleanly when stdin is closed (parent died or unloaded the model).
//!
//! On macOS (when compiled with the `metal` feature) llama.cpp automatically
//! routes all tensor operations through Metal — no runtime config needed.
//! On Apple Silicon, unified memory means the model is not "uploaded" to a
//! separate VRAM pool; it just lives in system RAM and is accessed by the GPU.

use std::io::{BufRead, BufReader, Write};
use std::num::NonZeroU32;

use llama_cpp_2::{
    context::params::LlamaContextParams,
    llama_backend::LlamaBackend,
    llama_batch::LlamaBatch,
    model::{params::LlamaModelParams, AddBos, LlamaModel},
    sampling::LlamaSampler,
};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InferRequest {
    id: String,
    prompt: String,
    max_tokens: u32,
}

fn emit(out: &mut impl Write, id: &str, kind: &str, value: Option<&str>) {
    let json = match value {
        Some(v) => format!(
            "{{\"t\":{},\"id\":{},\"v\":{}}}\n",
            serde_json::to_string(kind).unwrap(),
            serde_json::to_string(id).unwrap(),
            serde_json::to_string(v).unwrap(),
        ),
        None => format!(
            "{{\"t\":{},\"id\":{}}}\n",
            serde_json::to_string(kind).unwrap(),
            serde_json::to_string(id).unwrap(),
        ),
    };
    let _ = out.write_all(json.as_bytes());
    let _ = out.flush();
}

fn main() {
    let model_path = std::env::args()
        .nth(1)
        .expect("usage: ai-worker <model-path>");

    // stderr goes to the parent process log; stdout is the protocol channel.
    eprintln!("[ai-worker] initialising backend");
    let backend = match LlamaBackend::init() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[ai-worker] backend init failed: {e}");
            std::process::exit(1);
        }
    };

    eprintln!("[ai-worker] loading {model_path}");
    let params = LlamaModelParams::default();
    let model = match LlamaModel::load_from_file(&backend, &model_path, &params) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[ai-worker] load failed: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("[ai-worker] ready");

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();

    for line in BufReader::new(stdin.lock()).lines() {
        let line = match line {
            Ok(l) if !l.trim().is_empty() => l,
            Ok(_) => continue,
            Err(_) => break, // stdin closed → parent exited
        };

        let req: InferRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                emit(&mut stdout, "?", "err", Some(&format!("bad request: {e}")));
                continue;
            }
        };

        let id = req.id.clone();
        if let Err(e) = run_request(&backend, &model, &req, &mut stdout) {
            emit(&mut stdout, &id, "err", Some(&e));
        }
    }

    eprintln!("[ai-worker] stdin closed, exiting");
}

fn run_request(
    backend: &LlamaBackend,
    model: &LlamaModel,
    req: &InferRequest,
    out: &mut impl Write,
) -> Result<(), String> {
    // n_batch must be >= the prompt length we decode in one llama_decode call,
    // or llama.cpp aborts with `n_tokens_all <= cparams.n_batch`. The DocOps
    // prompt (long system prompt + 17-tool catalog + tool results with document
    // text) easily exceeds the 512 default, so raise n_batch to the context
    // size. n_ctx is 8192 to leave room for that prompt PLUS generation; the
    // physical ubatch is unchanged, so the compute buffer stays small.
    let ctx_params = LlamaContextParams::default()
        .with_n_ctx(NonZeroU32::new(8192))
        .with_n_batch(8192);
    let mut ctx = model
        .new_context(backend, ctx_params)
        .map_err(|e| format!("context: {e}"))?;

    let tokens = model
        .str_to_token(&req.prompt, AddBos::Always)
        .map_err(|e| format!("tokenize: {e}"))?;

    if tokens.is_empty() {
        emit(out, &req.id, "done", None);
        return Ok(());
    }

    let n_prompt = tokens.len();
    let mut batch = LlamaBatch::new(n_prompt.max(512), 1);
    for (i, &tok) in tokens.iter().enumerate() {
        batch
            .add(tok, i as i32, &[0], i == n_prompt - 1)
            .map_err(|e| format!("batch add: {e}"))?;
    }
    ctx.decode(&mut batch).map_err(|e| format!("prefill: {e}"))?;

    // Near-greedy sampling (temp≈0) — deterministic for tool-call JSON.
    let mut sampler =
        LlamaSampler::chain([LlamaSampler::temp(0.05), LlamaSampler::greedy()], false);

    let mut n_cur = n_prompt;
    let mut seen = String::new(); // for stop-sequence detection

    for _ in 0..req.max_tokens {
        let tok = sampler.sample(&ctx, batch.n_tokens() as i32 - 1);
        sampler.accept(tok);

        if model.is_eog_token(tok) {
            break;
        }

        // Buffer must be large enough to hold the token's text piece, or
        // llama.cpp returns InsufficientBufferSpace. 8 bytes overflowed on any
        // multi-character / multibyte token (most words), aborting generation
        // after a couple of tokens. 256 covers any realistic single-token piece;
        // bytes + from_utf8_lossy keeps multibyte chars split across tokens intact.
        let bytes = model
            .token_to_piece_bytes(tok, 256, false, None)
            .map_err(|e| format!("piece: {e}"))?;
        let piece = String::from_utf8_lossy(&bytes);

        // Emit token immediately so the parent can stream it to the UI.
        emit(out, &req.id, "tok", Some(&piece));

        seen.push_str(&piece);
        if seen.contains("</tool_call>") || seen.contains("<|im_end|>") {
            break;
        }

        batch.clear();
        batch
            .add(tok, n_cur as i32, &[0], true)
            .map_err(|e| format!("loop add: {e}"))?;
        n_cur += 1;
        ctx.decode(&mut batch).map_err(|e| format!("decode: {e}"))?;
    }

    emit(out, &req.id, "done", None);
    Ok(())
}

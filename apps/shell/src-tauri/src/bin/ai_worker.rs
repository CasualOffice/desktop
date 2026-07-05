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
    /// Optional GBNF grammar. When present it is attached as a *lazy* grammar
    /// triggered by `<tool_call>`, so free-form prose is allowed but any
    /// tool-call the model emits is forced to valid JSON with a catalog tool
    /// name. Absent for plain-text (rewrite/summarize) calls.
    #[serde(default)]
    grammar: Option<String>,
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
    const N_CTX: u32 = 8192;
    let ctx_params = LlamaContextParams::default()
        .with_n_ctx(NonZeroU32::new(N_CTX))
        .with_n_batch(N_CTX);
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

    // Budget check BEFORE prefill: if the prompt fills (or nearly fills) the
    // context there is no room to generate. Previously this overflowed the KV
    // cache and aborted the whole worker process (SIGABRT) — sometimes after
    // already streaming tokens. Fail cleanly instead so the session survives.
    if n_prompt as u32 >= N_CTX {
        return Err(format!(
            "TOO_LARGE: the request is {n_prompt} tokens but the model context is {N_CTX}. \
             Select less text or ask about a smaller part of the document."
        ));
    }
    // Never ask for more new tokens than the remaining context can hold.
    let max_new = req.max_tokens.min(N_CTX - n_prompt as u32);
    let mut batch = LlamaBatch::new(n_prompt.max(512), 1);
    for (i, &tok) in tokens.iter().enumerate() {
        batch
            .add(tok, i as i32, &[0], i == n_prompt - 1)
            .map_err(|e| format!("batch add: {e}"))?;
    }
    ctx.decode(&mut batch).map_err(|e| format!("prefill: {e}"))?;

    // Near-greedy sampling (temp≈0) — deterministic for tool-call JSON.
    //
    // Grammar-constrained tool calls are plumbed through (`req.grammar` +
    // build_tool_grammar on the parent) but DISABLED by default: on-device
    // testing showed `LlamaSampler::grammar_lazy` aborts the whole worker
    // process in this llama-cpp-sys build — a C++ exception crosses the FFI
    // boundary ("Rust cannot catch foreign exceptions, aborting"), even for a
    // trivially-valid grammar, so the Ok/Err match cannot catch it. A crashing
    // worker is strictly worse than an unconstrained one, and the loaded models
    // already emit valid <tool_call> JSON for the common cases; tool-name safety
    // is enforced parser-side against the catalog. Opt in with AI_WORKER_GRAMMAR=1
    // only when investigating a fixed grammar_lazy.
    let mut samplers: Vec<LlamaSampler> = Vec::new();
    if std::env::var("AI_WORKER_GRAMMAR").is_ok() {
        if let Some(grammar) = req.grammar.as_deref() {
            let no_trigger_tokens: &[llama_cpp_2::token::LlamaToken] = &[];
            match LlamaSampler::grammar_lazy(
                model,
                grammar,
                "root",
                ["<tool_call>"],
                no_trigger_tokens,
            ) {
                Ok(g) => samplers.push(g),
                Err(e) => eprintln!("[ai-worker] grammar init failed, unconstrained: {e}"),
            }
        }
    }
    samplers.push(LlamaSampler::temp(0.05));
    samplers.push(LlamaSampler::greedy());
    let mut sampler = LlamaSampler::chain(samplers, false);

    let mut n_cur = n_prompt;
    let mut seen = String::new(); // for stop-sequence detection
    // Carries the trailing bytes of a multibyte character that a single token
    // ended in the middle of. Qwen's byte-level BPE routinely splits a CJK char
    // or emoji across two tokens; decoding each token in isolation would emit
    // U+FFFD replacement chars. We buffer and only emit complete UTF-8.
    let mut byte_buf: Vec<u8> = Vec::new();

    for _ in 0..max_new {
        let tok = sampler.sample(&ctx, batch.n_tokens() as i32 - 1);
        sampler.accept(tok);

        if model.is_eog_token(tok) {
            break;
        }

        // 256 covers any realistic single-token piece (8 overflowed on multibyte
        // tokens, returning InsufficientBufferSpace). Some tokens have a vocab
        // type this build can't render to a piece ("Unknown Token Type"); skip
        // those (emit nothing) but keep decoding, so one odd token can't abort
        // the whole generation.
        let bytes = match model.token_to_piece_bytes(tok, 256, false, None) {
            Ok(b) => b,
            Err(_) => Vec::new(),
        };
        byte_buf.extend_from_slice(&bytes);

        // Emit only the complete-UTF-8 prefix; keep any dangling multibyte tail
        // in the buffer to be completed by the next token.
        let piece: String = match std::str::from_utf8(&byte_buf) {
            Ok(s) => {
                let owned = s.to_string();
                byte_buf.clear();
                owned
            }
            Err(e) => {
                let valid = e.valid_up_to();
                if valid == 0 {
                    String::new()
                } else {
                    let owned =
                        String::from_utf8_lossy(&byte_buf[..valid]).into_owned();
                    byte_buf.drain(..valid);
                    owned
                }
            }
        };

        if !piece.is_empty() {
            // Emit token immediately so the parent can stream it to the UI.
            emit(out, &req.id, "tok", Some(&piece));

            seen.push_str(&piece);
            if seen.contains("</tool_call>") || seen.contains("<|im_end|>") {
                break;
            }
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

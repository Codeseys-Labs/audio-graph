use crate::common::inventory;
use llama_cpp_2::{
    context::params::LlamaContextParams,
    llama_backend::LlamaBackend,
    llama_batch::LlamaBatch,
    model::{AddBos, LlamaModel, params::LlamaModelParams},
    sampling::LlamaSampler,
};
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Instant;

// The app's extraction prompt, compiled straight from product source (not copied).
#[path = "../../../../src-tauri/src/ontology.rs"]
#[allow(dead_code)]
mod ontology;

/// LFM2-350M-Extract Q4_K_M, CPU only, greedy, fixed prompt, two repeats.
pub fn run(work: &Path) {
    println!("LLAMA_BEGIN");
    let t0 = Instant::now();
    let backend = LlamaBackend::init().unwrap();
    inventory();
    let model = LlamaModel::load_from_file(
        &backend,
        work.join("lfm.gguf"),
        &LlamaModelParams::default()
            .with_n_gpu_layers(0)
            .with_devices(&[])
            .unwrap(),
    )
    .unwrap();
    let mut ctx = model
        .new_context(
            &backend,
            LlamaContextParams::default()
                .with_n_ctx(NonZeroU32::new(2048))
                .with_n_threads(2)
                .with_n_threads_batch(2)
                .with_offload_kqv(false),
        )
        .unwrap();
    println!("LLAMA_LOAD_MS={}", t0.elapsed().as_millis());
    let prompt = format!(
        "<|im_start|>system\n{}<|im_end|>\n<|im_start|>user\nSpeaker 1: Alice met Bob at Acme Corp in Paris.<|im_end|>\n<|im_start|>assistant\n",
        ontology::extraction_system_prompt()
    );
    let tokens = model.str_to_token(&prompt, AddBos::Always).unwrap();
    for repeat in 0..2 {
        let t1 = Instant::now();
        ctx.clear_kv_cache();
        let mut batch = LlamaBatch::new(2048, 1);
        for (i, token) in tokens.iter().enumerate() {
            batch
                .add(*token, i as i32, &[0], i == tokens.len() - 1)
                .unwrap();
        }
        ctx.decode(&mut batch).unwrap();
        let mut sampler = LlamaSampler::chain_simple([
            LlamaSampler::penalties(256, 1.3, 0.0, 0.0),
            LlamaSampler::greedy(),
        ]);
        let mut out = Vec::new();
        let mut ids = Vec::new();
        let mut eog = false;
        for pos in tokens.len()..tokens.len() + 512 {
            let tok = sampler.sample(&ctx, batch.n_tokens() - 1);
            sampler.accept(tok);
            if model.is_eog_token(tok) {
                eog = true;
                break;
            }
            ids.push(tok.0);
            out.extend(model.token_to_piece_bytes(tok, 256, false, None).unwrap());
            batch.clear();
            batch.add(tok, pos as i32, &[0], true).unwrap();
            ctx.decode(&mut batch).unwrap();
        }
        assert!(!ids.is_empty());
        println!("LLAMA_REPEAT={repeat} EOG={eog} IDS={ids:?}");
        println!("LLAMA_TEXT={:?}", String::from_utf8(out).unwrap());
        println!("LLAMA_INFER_MS={repeat}:{}", t1.elapsed().as_millis());
    }
    println!("LLAMA_END");
}

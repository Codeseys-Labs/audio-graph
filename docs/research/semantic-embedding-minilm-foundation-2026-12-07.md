# Pinned CPU semantic embedding foundation (#700 part 2)

Date: 2026-12-07. Base `7d163174b205136fb5c87745081bdc1e8bd75e07`.

## Choice and reference sources

Choose [sentence-transformers/all-MiniLM-L6-v2](https://huggingface.co/sentence-transformers/all-MiniLM-L6-v2/tree/1110a243fdf4706b3f48f1d95db1a4f5529b4d41), Apache-2.0, revision `1110a243fdf4706b3f48f1d95db1a4f5529b4d41`. Its model card describes an English sentence/short-paragraph semantic similarity model, 384 dimensions, 256 wordpiece truncation, mean pooling and normalization. It is symmetric (no query/document instruction prefixes). This is a reasonable first desktop conversational-text baseline, not a claim of multilingual or domain-specific retrieval quality; quality calibration belongs to the downstream product issue.

| Alternative | Decision |
|---|---|
| [E5-small-v2](https://huggingface.co/intfloat/e5-small-v2) (MIT) | Small, asymmetric `query: ` / `passage: ` instructions; retrieval-specific choice. Defer until comparative retrieval evaluation. |
| [BGE-small-en-v1.5](https://huggingface.co/BAAI/bge-small-en-v1.5) (MIT) | Small, retrieval query instruction and CLS pooling. Defer until comparative retrieval evaluation. |
| [Nomic Embed v1.5](https://huggingface.co/nomic-ai/nomic-embed-text-v1.5) (Apache-2.0) | Larger FP32 weights, task-specific instructions, custom architecture; not the simplest <=150 MB first route. |

Use the published unquantized ONNX export instead of a quantized variant: no quantization-induced reference drift, 90.4 MB weights, and identical vector-space semantics to the model's reference. The tokenizer is the published standalone JSON. No model binary belongs in Git.

| File in revision | Bytes | SHA-256 |
|---|---:|---|
| `onnx/model.onnx` | 90,405,214 | `6fd5d72fe4589f189f8ebc006442dbb529bb7ce38f8082112682524616046452` |
| `tokenizer.json` | 466,247 | `be50c3628f2bf5bb5e3a7f17b1f74611b2561a3a27eeab05e5aa30f411572037` |
| `model.safetensors` (reference only) | 90,868,376 | `53aa51172d142c89d9012cce15ae4d6cc0ca6895895114379cacb4fab128d9db` |

The weight and reference digests matched the model repository's API LFS metadata; the tokenizer digest is of the downloaded bytes at the pinned commit. Read the pinned `sentence_bert_config.json`, `tokenizer_config.json`, `modules.json`, and `1_Pooling/config.json`. They specify 256 tokens, BERT uncased WordPiece with Unicode normalization, mean pooling, then Normalize. The tokenizer JSON provides the vocab, post-processor, and normalizer; nothing else is needed at runtime.

The workspace already locks `tokenizers` 0.22.2. Its [manifest and source](https://docs.rs/crate/tokenizers/0.22.2/source/) document `default-features = false`, `fancy-regex`, `Tokenizer::from_bytes`, `with_truncation` and `with_padding`. No `http`, `hf-hub`, `rustls-tls`, `onig`, or `esaxx_fast` enabled. `esaxx-rs` is present but its C++ feature is not enabled; the new tokenizer path adds no C/C++ build dependency. `ort` [2.0.0-rc.12 source](https://docs.rs/crate/ort/2.0.0-rc.12/source/) documents `Session::builder`, `with_no_environment_execution_providers`, `commit_from_memory`, `Tensor::from_array`, `Session::run` and `try_extract_tensor`. Follow the existing Laya consumer (`crates/decision-engine/src/laya/mod.rs`, `provider_builder`, `Model::load`) and ADR-0058; no second native runtime or download.

## Foundation, before adapter integration

Machine: Windows x64, Ryzen 7 7700X, two ORT intra-op threads, dev build. Set absolute `ORT_DYLIB_PATH` to the verified sherpa 1.13.4 ORT 1.27.0 DLL (not PATH). A temporary Rust probe initialized `LocalComputeRuntime::onnx()` then loaded `model.onnx` on CPU and tokenized four fixture texts. The model and tokenizer were downloaded into scratch outside the repository, with the hashes above checked before inference.

The independent reference ran `sentence-transformers==5.1.2`, `transformers==4.57.6`, `tokenizers==0.22.2`, `torch==2.15.0+cpu`, on the pinned *safetensors* weights and configuration, offline on CPU. This is the reference model, not ONNX output reused as expected values. Reproduce with the revision's tokenizer/model/config files in a local directory and:

```python
from sentence_transformers import SentenceTransformer
import json
import torch

m = SentenceTransformer(local_model_directory, local_files_only=True, device="cpu")
torch.set_num_threads(2)
texts = ["Can we move tomorrow’s meeting?", "Café déjà vu – 東京 😊", "hello world " * 300, ""]
items = [dict(text=t, ids=m.tokenize([t])["input_ids"][0].tolist(),
              vector=m.encode([t])[0].tolist()) for t in texts]
with open("reference.json", "w", encoding="utf-8") as f:
    json.dump(items, f)
```

Commit `crates/local-compute/src/embed/reference.json` records the full independent token IDs and 384 values for each synthetic fixture. Comparison: exact IDs, maximum absolute component error < 1e-4, unit norm within 1e-4. The foundation probe passed all four (token counts 10, 10, 256, 2, max absolute errors 1.98e-7, 1.14e-7, 1.57e-7, 2.31e-7 respectively). Session construction 121.6 ms, individual tokenization plus native inference and pooling 3.30, 2.53, 48.59, 1.65 ms respectively. These are single-run measurements, not latency SLAs. The actual verified-byte adapter's initial four-input padded batch measured 2.92 s load (including SHA-256 in unoptimized Rust), 170.8 ms batch, approximately 42.7 ms/input, sampled peak process working set 252.9 MiB. The tests include the mixed-length batch so the attention mask and padding behavior are checked against independent single-input vectors.

## Resource and policy design

Reuse the existing scheduler's CPU-only resident lease with `WorkloadKind::Embeddings` as the intended workload category (scheduler requests use priority and thread partition rather than workload discriminant). `P5PostSession` avoids competing with pinned VAD/live speech; reserve host RAM before reading verified bytes, and ORT threads on the shared partition. No GPU allocation. The actor owns the session and lease until teardown, never runs on an async executor worker, and has a bounded one-job inbox. The request cap is 32 inputs and native batch cap eight, with cancellation between batches (including after the final batch); 256-token truncation is model behavior, while >64 KiB UTF-8 per input is typed rejection to bound tokenizer work. The model pin digest is the verified weights SHA-256; `EmbeddingIndexKey` needs no change.

No product caller, UI enablement, automatic download, or network fallback. No biometric embedding behavior changes. The only User World route is native `LocalInProcess`. Readiness or model open errors carry fixed typed categories; neither raw native messages nor paths, text, or vectors are exposed. The adapter installs a no-op session logger and returns contract-validated vectors and content-free local receipts.

## Mutation controls

Ran one mutation at a time in a scratch copy of the same local-compute and contract crates, with the original locked dependency versions, then restored the source and reran the 5 model-free and 2 real-model tests. Each control failed at its intended assertion (exit 101), not merely compilation. The byte-limit control was retried after a transient linker sharing failure and failed at the intended assertion. Route controls used the actual route source in a small scratch harness with the actual registry, contract and copied `contract_privacy_mode` mapping; the three route tests passed after restoration. Registry controls used the actual registry crate (26 tests passed restored).

| Removed behaviour | Observed failing assertion |
|---|---|
| Shared runtime failure propagation | `Ok(())` vs `Err(RuntimeUnavailable)` |
| Missing-file classification | `Err(UnreadableFile)` vs `Err(MissingFile)` |
| SHA-256 comparison | Wrong same-size bytes were accepted instead of `Err(DigestMismatch)` |
| Input-byte cap | `unwrap_err()` on `Ok(())` |
| Between-batch cancellation check | Second batch reached callback: length 1 vs expected 8 |
| 256-token truncation (changed to 512) | Reference token IDs mismatch on long fixture |
| Attention-mask pooling | Reference max component error 0.70937794 (tolerance 0.0001) |
| L2 normalization | Unit-norm assertion failed |
| Scheduler host charge | Expected `Err(OpenError::Resource(_))` under one-byte budget |
| User World boundary gate | Native plus both loopback routes admitted instead of native alone |
| Registry deferred flag | `!descriptor.ui_selectable` failed |

The full 32-input request (each long enough to truncate to 256 tokens, four native batches of eight) passed, with a sampled peak process working set of 259.9 MiB on the restored scratch build. A 512 MiB scheduler host reservation covers these tested loads and scratch, with conservative headroom. This is a measured CPU/Windows baseline, not a measured RAM upper bound for all platforms or concurrent deployment.

The managed-file SHA control separately extracted the actual `verify_bare_model`/digest/size code and the new test into a scratch harness: removing the digest predicate produced `assertion failed: !verify_bare_model(&path, def)`; restored code passed. The direct Windows DLL file and product version both report 1.27.0. No platform path is included in the adapter's public diagnostics.

Additional restored controls/tests: removing the adapter's route/provider/egress/transport binding admitted a cloud dispatch proof (`unwrap_err()` on `Ok(())`); the restored native check rejected it. The final scratch run passed 6 model-free tests and 3 provisioned-runtime/model tests, including actual public open failures for absent and same-size corrupted weights and release of the scheduler lease on failure. Root focused Windows tests passed: embeddings filter 16, registry 12, models 23. The TypeScript generated-registry, helpers and palette manifest tests passed 39, plus typecheck and registry freshness.

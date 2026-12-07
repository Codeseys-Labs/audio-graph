//! CPU-only semantic text embeddings. The actor owns its model and lease;
//! the async caller never holds a session lock or runs native inference.
use crate::{
    GpuPolicy, LocalComputeRuntime, LocalResourceScheduler, MIB, Priority, Request, ThreadPartition,
};
use async_trait::async_trait;
use audio_graph_provider_contract::{embeddings::*, *};
use ort::{session::Session, value::Tensor};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
};
use tokenizers::{Tokenizer, TruncationParams};
use tokio::sync::{mpsc, oneshot};

pub const MODEL_ID: &str = "sentence-transformers/all-MiniLM-L6-v2";
pub const WEIGHTS_FILE: &str = "all-minilm-l6-v2.onnx";
pub const TOKENIZER_FILE: &str = "all-minilm-l6-v2-tokenizer.json";
pub const WEIGHTS_SHA256: &str = "6fd5d72fe4589f189f8ebc006442dbb529bb7ce38f8082112682524616046452";
pub const TOKENIZER_SHA256: &str =
    "be50c3628f2bf5bb5e3a7f17b1f74611b2561a3a27eeab05e5aa30f411572037";
pub const WEIGHTS_SIZE: u64 = 90_405_214;
pub const TOKENIZER_SIZE: u64 = 466_247;
pub const ROUTE_ID: RouteId = RouteId("route.embedding.local_onnx");
pub const PROVIDER_ID: ProviderId = ProviderId("embedding.local_onnx");
const DIM: usize = 384;
const MAX_TOKENS: usize = 256;
const MAX_INPUT_BYTES: usize = 64 * 1024;
const MAX_REQUEST: usize = 32;
const BATCH: usize = 8;
// FP32 graph, verified byte buffer at load, optimized graph and batch scratch.
const HOST_BYTES: u64 = 512 * MIB;

/// Fixed vocabulary: never retains a path, tokenizer/ORT error, or input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenError {
    RuntimeUnavailable,
    MissingFile,
    DigestMismatch,
    UnreadableFile,
    InvalidModel,
    Resource(RuntimeErrorCode),
    WorkerUnavailable,
}
impl OpenError {
    pub fn diagnostic(self) -> RuntimeDiagnostic {
        diagnostic(
            match self {
                Self::RuntimeUnavailable => RuntimeErrorCode::ProviderUnavailable,
                Self::MissingFile
                | Self::DigestMismatch
                | Self::UnreadableFile
                | Self::InvalidModel => RuntimeErrorCode::InvalidConfiguration,
                Self::Resource(code) => code,
                Self::WorkerUnavailable => RuntimeErrorCode::Internal,
            },
            RuntimeTransport::Native,
        )
    }
}

fn verified_bytes(path: &Path, size: u64, sha: &str) -> Result<Vec<u8>, OpenError> {
    let file = std::fs::File::open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            OpenError::MissingFile
        } else {
            OpenError::UnreadableFile
        }
    })?;
    // Bound bad files and load exactly the bytes we hash (no check/use race).
    let mut bytes = Vec::new();
    file.take(size + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| OpenError::UnreadableFile)?;
    if bytes.len() as u64 != size || format!("{:x}", Sha256::digest(&bytes)) != sha {
        return Err(OpenError::DigestMismatch);
    }
    Ok(bytes)
}

fn check_runtime() -> Result<(), OpenError> {
    LocalComputeRuntime::onnx()
        .map(|_| ())
        .map_err(|_| OpenError::RuntimeUnavailable)
}

fn model_spec() -> EmbeddingModelSpec {
    EmbeddingModelSpec {
        model_id: MODEL_ID.into(),
        model_pin_digest: Some(WEIGHTS_SHA256.into()),
        dimensions: DIM,
        max_input_tokens: MAX_TOKENS as u32,
        max_batch_size: MAX_REQUEST,
        metric: DistanceMetric::Cosine,
        l2_normalized: true,
        supported_matryoshka_dims: None,
    }
}

struct Model {
    session: Session,
    tokenizer: Tokenizer,
}
impl Model {
    fn load(dir: &Path, threads: u16) -> Result<Self, OpenError> {
        check_runtime()?;
        let weights = verified_bytes(&dir.join(WEIGHTS_FILE), WEIGHTS_SIZE, WEIGHTS_SHA256)?;
        let tokenizer =
            verified_bytes(&dir.join(TOKENIZER_FILE), TOKENIZER_SIZE, TOKENIZER_SHA256)?;
        let mut tokenizer =
            Tokenizer::from_bytes(tokenizer).map_err(|_| OpenError::InvalidModel)?;
        tokenizer
            .with_padding(None)
            .with_truncation(Some(TruncationParams {
                max_length: MAX_TOKENS,
                ..Default::default()
            }))
            .map_err(|_| OpenError::InvalidModel)?;
        let session = (|| {
            Session::builder()?
                .with_no_environment_execution_providers()?
                .with_intra_threads(usize::from(threads))?
                .with_log_level(ort::logging::LogLevel::Fatal)?
                // Do not let native log prose or source locations reach logs.
                .with_logger(std::sync::Arc::new(|_, _, _, _, _| {}))?
                .commit_from_memory(&weights)
        })()
        .map_err(|_| OpenError::InvalidModel)?;
        Ok(Self { session, tokenizer })
    }

    fn encode(&self, input: &EmbeddingInput) -> Result<tokenizers::Encoding, RuntimeErrorCode> {
        // MiniLM is symmetric: all four semantic purposes use an empty prefix.
        let text = match input.purpose {
            EmbeddingPurpose::Document
            | EmbeddingPurpose::Query
            | EmbeddingPurpose::GraphEntity
            | EmbeddingPurpose::NoteSection => input.text.trim(),
        };
        self.tokenizer
            .encode(text, true)
            .map_err(|_| RuntimeErrorCode::RequestRejected)
    }

    fn batch(
        &mut self,
        inputs: &[EmbeddingInput],
    ) -> Result<(Vec<Vec<f32>>, u64), RuntimeErrorCode> {
        let encodings = inputs
            .iter()
            .map(|input| self.encode(input))
            .collect::<Result<Vec<_>, _>>()?;
        let n = encodings.len();
        let width = encodings
            .iter()
            .map(|e| e.len())
            .max()
            .ok_or(RuntimeErrorCode::RequestRejected)?;
        let mut ids = vec![0_i64; n * width];
        let mut mask = vec![0_i64; n * width];
        let mut types = vec![0_i64; n * width];
        let mut tokens = 0;
        for (row, enc) in encodings.iter().enumerate() {
            let start = row * width;
            let end = start + enc.len();
            for (dst, src) in ids[start..end].iter_mut().zip(enc.get_ids()) {
                *dst = i64::from(*src);
            }
            for (dst, src) in mask[start..end].iter_mut().zip(enc.get_attention_mask()) {
                *dst = i64::from(*src);
            }
            for (dst, src) in types[start..end].iter_mut().zip(enc.get_type_ids()) {
                *dst = i64::from(*src);
            }
            tokens += enc.len() as u64;
        }
        let internal = |_| RuntimeErrorCode::Internal;
        let outputs = self.session.run(ort::inputs![
            "input_ids" => Tensor::from_array(([n, width], ids)).map_err(internal)?,
            "attention_mask" => Tensor::from_array(([n, width], mask.clone())).map_err(internal)?,
            "token_type_ids" => Tensor::from_array(([n, width], types)).map_err(internal)?,
        ]).map_err(internal)?;
        let (shape, values) = outputs
            .get("last_hidden_state")
            .ok_or(RuntimeErrorCode::InvalidResponse)?
            .try_extract_tensor::<f32>()
            .map_err(|_| RuntimeErrorCode::InvalidResponse)?;
        if shape.as_ref() != [n as i64, width as i64, DIM as i64] {
            return Err(RuntimeErrorCode::InvalidResponse);
        }
        let mut vectors = Vec::with_capacity(n);
        for (row, values) in values.chunks_exact(width * DIM).enumerate() {
            let mut pooled = vec![0_f32; DIM];
            let mut count = 0_f32;
            for (token, active) in values
                .chunks_exact(DIM)
                .zip(&mask[row * width..(row + 1) * width])
            {
                if *active == 1 {
                    for (p, x) in pooled.iter_mut().zip(token) {
                        *p += x;
                    }
                    count += 1.0;
                }
            }
            for p in &mut pooled {
                *p /= count;
            }
            let norm = pooled.iter().map(|x| x * x).sum::<f32>().sqrt();
            if !norm.is_finite() || norm <= 0.0 {
                return Err(RuntimeErrorCode::InvalidResponse);
            }
            for p in &mut pooled {
                *p /= norm;
            }
            vectors.push(pooled);
        }
        Ok((vectors, tokens))
    }
}

fn run_batches(
    inputs: &[EmbeddingInput],
    cancelled: impl Fn() -> bool,
    mut batch: impl FnMut(&[EmbeddingInput]) -> Result<(Vec<Vec<f32>>, u64), RuntimeErrorCode>,
) -> Result<(Vec<Vec<f32>>, u64), RuntimeErrorCode> {
    let mut vectors = Vec::with_capacity(inputs.len());
    let mut tokens = 0;
    for chunk in inputs.chunks(BATCH) {
        if cancelled() {
            return Err(RuntimeErrorCode::Cancelled);
        }
        let (mut output, count) = batch(chunk)?;
        vectors.append(&mut output);
        tokens += count;
    }
    if cancelled() {
        return Err(RuntimeErrorCode::Cancelled);
    }
    Ok((vectors, tokens))
}

struct Job {
    request: EmbeddingRequest,
    cancel: CancellationToken,
    answer: oneshot::Sender<Result<EmbeddingResponse, EmbeddingCallError>>,
}

/// The model is opened explicitly, never downloaded here. One dedicated native
/// worker serializes requests; the bounded mailbox provides backpressure.
pub struct LocalEmbeddingProvider {
    spec: EmbeddingModelSpec,
    jobs: mpsc::Sender<Job>,
}
impl LocalEmbeddingProvider {
    pub async fn open(
        directory: PathBuf,
        scheduler: LocalResourceScheduler,
        threads: u16,
    ) -> Result<Self, OpenError> {
        let (jobs, mut receiver) = mpsc::channel::<Job>(1);
        let (ready, loaded) = oneshot::channel();
        std::thread::Builder::new()
            .name("local-embeddings".into())
            .spawn(move || {
                let mut lease = match scheduler.admit(Request {
                    priority: Priority::P5PostSession,
                    gpu: GpuPolicy::CpuOnly,
                    host_bytes: HOST_BYTES,
                    gpu_overhead: 0,
                    layers: 0,
                    bytes_per_layer: 0,
                    host_includes_weights: true,
                    threads: ThreadPartition {
                        ort: threads,
                        ..Default::default()
                    },
                }) {
                    Ok(lease) => lease,
                    Err(code) => {
                        let _ = ready.send(Err(OpenError::Resource(code)));
                        return;
                    }
                };
                let mut model = match Model::load(&directory, threads) {
                    Ok(model) => model,
                    Err(error) => {
                        drop(lease);
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                lease.mark_loaded();
                if ready.send(Ok(())).is_err() {
                    return;
                }
                let spec = model_spec();
                while let Some(Job {
                    request,
                    cancel,
                    answer,
                }) = receiver.blocking_recv()
                {
                    // Whether the model was handed any of the content. A request
                    // that stops before its first batch processed nothing.
                    let mut processed = false;
                    let result = run_batches(
                        &request.inputs,
                        || abandoned(&cancel, &answer),
                        |inputs| {
                            processed = true;
                            model.batch(inputs)
                        },
                    );
                    let response = match result {
                        Ok((vectors, tokens)) => EmbeddingResponse::try_new(
                            &request,
                            &spec,
                            vectors,
                            receipt(&request, Some(tokens), None, processed),
                        )
                        .map_err(|invalid| {
                            error(
                                &request,
                                failure(RuntimeErrorCode::InvalidResponse),
                                Some(invalid),
                                processed,
                            )
                        }),
                        Err(code) => Err(error(&request, failure(code), None, processed)),
                    };
                    let _ = answer.send(response);
                }
                // Model drops before its lease, so accounting covers native teardown.
            })
            .map_err(|_| OpenError::WorkerUnavailable)?;
        loaded.await.map_err(|_| OpenError::WorkerUnavailable)??;
        Ok(Self {
            spec: model_spec(),
            jobs,
        })
    }
}
fn failure(code: RuntimeErrorCode) -> RuntimeDiagnostic {
    diagnostic(code, RuntimeTransport::Native)
}
/// Whether a request should stop between batches: it was cancelled, or its
/// caller dropped the future and nobody is waiting for the answer.
fn abandoned<T>(cancel: &CancellationToken, answer: &oneshot::Sender<T>) -> bool {
    cancel.is_cancelled() || answer.is_closed()
}
/// The same endpoint class the in-process LLM route records.
const ENDPOINT_CLASS: &str = "in_process";
/// The receipt of one request. `processed` says whether the model was handed
/// any of the content: then the receipt names the request's data classes, as
/// the in-process LLM route and the HTTP routes do. A receipt with no data
/// classes reads as a lifecycle event that touched no content (ADR-0034), so
/// only a request refused or stopped before its first batch has none.
fn receipt(
    req: &EmbeddingRequest,
    tokens: Option<u64>,
    terminal_diagnostic: Option<RuntimeDiagnostic>,
    processed: bool,
) -> DataMovementReceipt {
    DataMovementReceipt {
        route_id: ROUTE_ID.0.into(),
        provider_id: PROVIDER_ID.0.into(),
        endpoint_class: ENDPOINT_CLASS.into(),
        egress: EgressBoundary::LocalInProcess,
        requested_model: Some(MODEL_ID.into()),
        served_model: tokens.map(|_| MODEL_ID.into()),
        model_identity_source: if tokens.is_some() {
            ModelIdentitySource::Served
        } else {
            ModelIdentitySource::Requested
        },
        model_placement: ModelPlacement::Local,
        data_classes: if processed {
            req.source_data_classes.clone()
        } else {
            Vec::new()
        },
        usage: UsageReport {
            input_tokens: tokens,
            embedding_inputs: tokens.map(|_| req.inputs.len() as u64),
            ..Default::default()
        },
        terminal_diagnostic,
    }
}
fn error(
    req: &EmbeddingRequest,
    d: RuntimeDiagnostic,
    invalid_response: Option<EmbeddingResponseError>,
    processed: bool,
) -> EmbeddingCallError {
    EmbeddingCallError {
        receipt: Box::new(receipt(req, None, Some(d), processed)),
        invalid_response,
    }
}
fn admit(
    req: &EmbeddingRequest,
    spec: &EmbeddingModelSpec,
    cancel: &CancellationToken,
) -> Result<(), RuntimeDiagnostic> {
    if req.auth.route_id() != ROUTE_ID
        || req.auth.provider_id() != PROVIDER_ID
        || req.auth.egress() != EgressBoundary::LocalInProcess
        || req.auth.transport() != RuntimeTransport::Native
    {
        return Err(failure(RuntimeErrorCode::PolicyBlocked));
    }
    req.validate(spec)?;
    // Token truncation is intended model behavior. This independent byte cap
    // bounds tokenization allocations even for inputs with very few tokens.
    if req.inputs.iter().any(|i| i.text.len() > MAX_INPUT_BYTES) {
        return Err(failure(RuntimeErrorCode::RequestRejected));
    }
    if cancel.is_cancelled() {
        return Err(failure(RuntimeErrorCode::Cancelled));
    }
    Ok(())
}
#[async_trait]
impl EmbeddingProvider for LocalEmbeddingProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            provider_id: PROVIDER_ID.0.into(),
            egress: EgressBoundary::LocalInProcess,
            supports_streaming: false,
            supports_cancellation: true,
            supports_health_probe: false,
        }
    }
    fn spec(&self) -> &EmbeddingModelSpec {
        &self.spec
    }
    async fn embed(
        &self,
        request: EmbeddingRequest,
        cancel: CancellationToken,
    ) -> Result<EmbeddingResponse, EmbeddingCallError> {
        // Neither a refused request nor one the worker never took was handed
        // to the model.
        admit(&request, &self.spec, &cancel).map_err(|d| error(&request, d, None, false))?;
        let (answer, result) = oneshot::channel();
        let unavailable = error(
            &request,
            failure(RuntimeErrorCode::ProviderUnavailable),
            None,
            false,
        );
        self.jobs
            .send(Job {
                request,
                cancel,
                answer,
            })
            .await
            .map_err(|_| unavailable.clone())?;
        result.await.map_err(|_| unavailable)?
    }
}

#[cfg(test)]
mod tests;

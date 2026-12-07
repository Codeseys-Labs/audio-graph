use super::*;
use std::cell::Cell;

fn request(texts: impl IntoIterator<Item = String>) -> EmbeddingRequest {
    EmbeddingRequest {
        auth: authorize_dispatch(DispatchAdmission {
            route_id: ROUTE_ID,
            provider_id: PROVIDER_ID,
            egress: EgressBoundary::LocalInProcess,
            route_enabled: true,
            privacy_mode: PrivacyMode::LocalOnly,
            egress_policy: ProviderContentEgressPolicy::allow("local_only"),
            operation: RuntimeOperation::EmbeddingGeneration,
            transport: RuntimeTransport::Native,
            data_classes: vec![DataClass::Prompts],
        })
        .unwrap(),
        inputs: texts
            .into_iter()
            .map(|text| EmbeddingInput {
                text,
                purpose: EmbeddingPurpose::Query,
            })
            .collect(),
        dimensions: None,
        source_data_classes: vec![DataClass::Prompts],
    }
}
fn code(d: RuntimeDiagnostic) -> RuntimeErrorCode {
    let RuntimeDiagnostic::Runtime(d) = d else {
        panic!("expected runtime diagnostic")
    };
    d.code
}
#[test]
fn missing_shared_runtime_is_typed() {
    if std::env::var_os("AG_EMBED_MISSING_ORT").is_none() {
        let executable = std::env::current_exe().unwrap();
        let absent = executable.with_extension("absent-embedding-runtime");
        let output = std::process::Command::new(executable)
            .args(["--exact", "embed::tests::missing_shared_runtime_is_typed"])
            .env("AG_EMBED_MISSING_ORT", "1")
            .env("ORT_DYLIB_PATH", absent)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }
    assert_eq!(check_runtime(), Err(OpenError::RuntimeUnavailable));
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let scheduler = LocalResourceScheduler::new(Cpu, 1024 * MIB, 4);
    let opened = rt.block_on(LocalEmbeddingProvider::open(
        PathBuf::new(),
        scheduler.clone(),
        2,
    ));
    assert!(matches!(opened, Err(OpenError::RuntimeUnavailable)));
    assert_eq!(scheduler.try_snapshot().unwrap().reserved_ram_bytes, 0);
    assert_eq!(
        code(OpenError::RuntimeUnavailable.diagnostic()),
        RuntimeErrorCode::ProviderUnavailable
    );
}
#[test]
fn missing_and_corrupt_files_are_distinct() {
    let missing = std::env::current_exe()
        .unwrap()
        .with_extension("embedding-file-not-present");
    assert_eq!(
        verified_bytes(&missing, 1, WEIGHTS_SHA256),
        Err(OpenError::MissingFile)
    );
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let size = std::fs::metadata(&file).unwrap().len();
    assert_eq!(
        verified_bytes(&file, size, WEIGHTS_SHA256),
        Err(OpenError::DigestMismatch)
    );
    for e in [OpenError::MissingFile, OpenError::DigestMismatch] {
        assert_eq!(code(e.diagnostic()), RuntimeErrorCode::InvalidConfiguration);
    }
}
#[test]
fn rejects_over_byte_limit_without_echo() {
    let req = request(["secret".repeat(MAX_INPUT_BYTES / 6 + 1)]);
    let d = admit(&req, &model_spec(), &CancellationToken::new()).unwrap_err();
    assert_eq!(code(d.clone()), RuntimeErrorCode::RequestRejected);
    assert!(!format!("{:?}", error(&req, d, None, false)).contains("secret"));
}

#[test]
fn dispatch_requires_native_route_identity() {
    let mut req = request(["fixture".into()]);
    req.auth = authorize_dispatch(DispatchAdmission {
        route_id: RouteId("route.embedding.openai_compatible"),
        provider_id: ProviderId("embedding.openai_compatible"),
        egress: EgressBoundary::Cloud,
        route_enabled: true,
        privacy_mode: PrivacyMode::ByokCloud,
        egress_policy: ProviderContentEgressPolicy::allow("byok_cloud"),
        operation: RuntimeOperation::EmbeddingGeneration,
        transport: RuntimeTransport::Http,
        data_classes: vec![DataClass::Prompts],
    })
    .unwrap();
    let diagnostic = admit(&req, &model_spec(), &CancellationToken::new()).unwrap_err();
    assert_eq!(code(diagnostic), RuntimeErrorCode::PolicyBlocked);
}
#[test]
fn cancelling_after_first_batch_stops_before_second() {
    let req = request((0..BATCH + 1).map(|_| String::from("fixture")));
    let cancel = CancellationToken::new();
    let calls = Cell::new(0);
    let result = run_batches(
        &req.inputs,
        || cancel.is_cancelled(),
        |inputs| {
            calls.set(calls.get() + 1);
            assert_eq!(inputs.len(), BATCH);
            cancel.cancel();
            Ok((vec![vec![0.0; DIM]; inputs.len()], 1))
        },
    );
    assert_eq!(result, Err(RuntimeErrorCode::Cancelled));
    assert_eq!(calls.get(), 1);
    assert_eq!(
        code(failure(RuntimeErrorCode::Cancelled)),
        RuntimeErrorCode::Cancelled
    );
}
#[test]
fn a_dropped_caller_stops_before_the_second_batch() {
    let req = request((0..BATCH + 1).map(|_| String::from("fixture")));
    let cancel = CancellationToken::new();
    let (answer, waiting) = oneshot::channel::<()>();
    let waiting = Cell::new(Some(waiting));
    let calls = Cell::new(0);
    let result = run_batches(
        &req.inputs,
        || abandoned(&cancel, &answer),
        |inputs| {
            calls.set(calls.get() + 1);
            // The caller drops its future while the first batch runs.
            drop(waiting.take());
            Ok((vec![vec![0.0; DIM]; inputs.len()], 1))
        },
    );
    assert_eq!(result, Err(RuntimeErrorCode::Cancelled));
    assert_eq!(calls.get(), 1);
    assert!(!cancel.is_cancelled());
}
#[test]
fn a_receipt_names_the_content_only_when_the_model_was_given_it() {
    let req = request([String::from("fixture")]);
    let served = receipt(&req, Some(3), None, true);
    assert_eq!(served.endpoint_class, "in_process");
    assert_eq!(served.data_classes, vec![DataClass::Prompts]);
    // Refused at admission: the model saw nothing.
    let refused = error(&req, failure(RuntimeErrorCode::PolicyBlocked), None, false);
    assert_eq!(refused.receipt.endpoint_class, "in_process");
    assert!(refused.receipt.data_classes.is_empty());
    // Failed or cancelled after a batch ran: the content was processed.
    let failed = error(&req, failure(RuntimeErrorCode::Cancelled), None, true);
    assert_eq!(failed.receipt.data_classes, vec![DataClass::Prompts]);
}
#[derive(serde::Deserialize)]
struct Fixture {
    text: String,
    ids: Vec<u32>,
    vector: Vec<f32>,
}
fn fixtures() -> Vec<Fixture> {
    serde_json::from_str(include_str!("reference.json")).unwrap()
}
fn directory() -> PathBuf {
    std::env::var_os("AG_EMBED_MODEL_DIR")
        .expect("verified pinned model directory required")
        .into()
}
#[test]
#[ignore = "requires the pinned MiniLM ONNX weights and tokenizer (AG_EMBED_MODEL_DIR) and ORT 1.27"]
fn tokenizer_and_vectors_match_independent_reference() {
    let start = std::time::Instant::now();
    let mut model = Model::load(&directory(), 2).unwrap();
    println!("Verified model load: {:?}", start.elapsed());
    let fixtures = fixtures();
    let req = request(fixtures.iter().map(|f| f.text.clone()));
    for (item, fixture) in req.inputs.iter().zip(&fixtures) {
        assert_eq!(model.encode(item).unwrap().get_ids(), fixture.ids);
    }
    let start = std::time::Instant::now();
    let (vectors, tokens) = model.batch(&req.inputs).unwrap();
    println!("Batch inference: {:?}", start.elapsed());
    assert_eq!(
        tokens,
        fixtures.iter().map(|f| f.ids.len() as u64).sum::<u64>()
    );
    assert_eq!(vectors.len(), fixtures.len());
    for (vector, fixture) in vectors.iter().zip(fixtures) {
        assert_eq!(vector.len(), DIM);
        assert!(vector.iter().all(|v| v.is_finite()));
        assert!((vector.iter().map(|v| v * v).sum::<f32>() - 1.0).abs() < 0.0001);
        let max_error = vector
            .iter()
            .zip(fixture.vector)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        assert!(max_error < 0.0001, "reference component error {max_error}");
    }
}
struct Cpu;
impl crate::VramProbe for Cpu {
    fn sample(&self) -> Option<crate::VramBudget> {
        None
    }
}
#[test]
#[ignore = "requires the pinned MiniLM ONNX weights and tokenizer (AG_EMBED_MODEL_DIR) and ORT 1.27"]
fn provider_uses_scheduler_and_returns_local_receipt() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(async {
        let scheduler = LocalResourceScheduler::new(Cpu, 2 * 1024 * MIB, 4);
        let provider = LocalEmbeddingProvider::open(directory(), scheduler.clone(), 2)
            .await
            .unwrap();
        assert_eq!(
            scheduler.try_snapshot().unwrap().reserved_ram_bytes,
            HOST_BYTES
        );
        let response = provider
            .embed(
                request(["hello".into(), "".into()]),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(response.vectors().len(), 2);
        assert_eq!(response.dimensions(), DIM);
        assert_eq!(response.receipt().egress, EgressBoundary::LocalInProcess);
        assert_eq!(response.receipt().endpoint_class, "in_process");
        assert_eq!(response.receipt().data_classes, vec![DataClass::Prompts]);
        assert_eq!(response.usage().embedding_inputs, Some(2));
        assert_eq!(
            provider.spec().model_pin_digest.as_deref(),
            Some(WEIGHTS_SHA256)
        );
        // Exercise the full bounded request across all four native batches.
        let response = provider
            .embed(
                request((0..MAX_REQUEST).map(|_| "hello world ".repeat(300))),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(response.vectors().len(), MAX_REQUEST);
        assert_eq!(
            response.usage().input_tokens,
            Some((MAX_REQUEST * MAX_TOKENS) as u64)
        );
        assert!(response.vectors().windows(2).all(|pair| {
            pair[0]
                .iter()
                .zip(&pair[1])
                .all(|(a, b)| (a - b).abs() < 0.0001)
        }));
    });
}
#[test]
fn scheduler_refuses_before_loading() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let scheduler = LocalResourceScheduler::new(Cpu, 1, 4);
    let result = rt.block_on(LocalEmbeddingProvider::open(
        PathBuf::new(),
        scheduler.clone(),
        2,
    ));
    assert!(matches!(result, Err(OpenError::Resource(_))));
    assert_eq!(scheduler.try_snapshot().unwrap().reserved_ram_bytes, 0);
}

#[test]
#[ignore = "requires provisioned shared ORT 1.27 to reach model-file validation"]
fn open_errors_release_lease() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let scheduler = LocalResourceScheduler::new(Cpu, 1024 * MIB, 4);
    let scratch = std::env::temp_dir().join(format!("ag-embed-invalid-{}", std::process::id()));
    std::fs::create_dir(&scratch).unwrap();
    let missing = rt.block_on(LocalEmbeddingProvider::open(
        scratch.clone(),
        scheduler.clone(),
        2,
    ));
    assert!(matches!(missing, Err(OpenError::MissingFile)));
    assert_eq!(scheduler.try_snapshot().unwrap().reserved_ram_bytes, 0);

    // Same-size wrong content, not merely a truncated download.
    let weights = scratch.join(WEIGHTS_FILE);
    std::fs::File::create(&weights)
        .unwrap()
        .set_len(WEIGHTS_SIZE)
        .unwrap();
    let corrupt = rt.block_on(LocalEmbeddingProvider::open(
        scratch.clone(),
        scheduler.clone(),
        2,
    ));
    std::fs::remove_file(weights).unwrap();
    std::fs::remove_dir(scratch).unwrap();
    assert!(matches!(corrupt, Err(OpenError::DigestMismatch)));
    assert_eq!(scheduler.try_snapshot().unwrap().reserved_ram_bytes, 0);
}

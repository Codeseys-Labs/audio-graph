use audio_graph_provider_contract::*;
use serde_json::json;

const CLASSES: &[DataClass] = &[
    DataClass::ProcessedPcm,
    DataClass::AudioStream,
    DataClass::TranscriptText,
    DataClass::SpeakerLabels,
    DataClass::Notes,
    DataClass::GraphContext,
    DataClass::Embeddings,
    DataClass::Prompts,
    DataClass::ToolCalls,
    DataClass::LiveAudioOutput,
    DataClass::ProviderDiagnostics,
    DataClass::UsageMetadata,
    DataClass::CredentialMetadata,
];

fn assert_blocked(result: Result<(), RuntimeDiagnostic>, transport: RuntimeTransport) {
    assert_eq!(
        result,
        Err(RuntimeErrorDiagnostic::new(
            RuntimeErrorCode::PolicyBlocked,
            false,
            RuntimeSafeRecoveryAction::ReviewPolicy,
            RuntimeDiagnosticContext::new(RuntimeOperation::DecisionInference)
                .with_transport(transport),
        )
        .into())
    );
}

#[test]
fn policy_requires_explicit_allow_for_every_class_and_transport() {
    for transport in [
        RuntimeTransport::Native,
        RuntimeTransport::Http,
        RuntimeTransport::Websocket,
        RuntimeTransport::Sdk,
    ] {
        for &class in CLASSES {
            for policy in [
                ProviderContentEgressPolicy::default(),
                ProviderContentEgressPolicy::block("local_only"),
            ] {
                assert_blocked(
                    policy.check(RuntimeOperation::DecisionInference, transport, class),
                    transport,
                );
            }
            assert_eq!(
                ProviderContentEgressPolicy::allow("byok_cloud").check(
                    RuntimeOperation::DecisionInference,
                    transport,
                    class,
                ),
                Ok(())
            );
        }
    }
}

fn cloud_admission() -> DispatchAdmission {
    DispatchAdmission {
        route_id: RouteId("route.decision.cloud"),
        provider_id: ProviderId("decision.cloud"),
        egress: EgressBoundary::Cloud,
        route_enabled: true,
        privacy_mode: PrivacyMode::ByokCloud,
        egress_policy: ProviderContentEgressPolicy::allow("byok_cloud"),
        operation: RuntimeOperation::DecisionInference,
        transport: RuntimeTransport::Http,
        data_classes: vec![DataClass::Prompts, DataClass::GraphContext],
    }
}

#[test]
fn dispatch_requires_enabled_route_privacy_policy_and_content_classification() {
    let request = cloud_admission();
    for rejected in [
        DispatchAdmission {
            route_enabled: false,
            ..request.clone()
        },
        DispatchAdmission {
            egress_policy: ProviderContentEgressPolicy::default(),
            ..request.clone()
        },
        DispatchAdmission {
            privacy_mode: PrivacyMode::LocalOnly,
            ..request.clone()
        },
        DispatchAdmission {
            privacy_mode: PrivacyMode::CloudDisabledReadinessOnly,
            ..request.clone()
        },
        DispatchAdmission {
            privacy_mode: PrivacyMode::OrgSync,
            ..request.clone()
        },
        DispatchAdmission {
            data_classes: vec![],
            ..request.clone()
        },
    ] {
        assert_blocked(
            authorize_dispatch(rejected).map(|_| ()),
            RuntimeTransport::Http,
        );
    }
    let proof = authorize_dispatch(request.clone()).unwrap();
    assert_eq!(proof.route_id(), request.route_id);
    assert_eq!(proof.provider_id(), request.provider_id);
    assert_eq!(proof.egress(), request.egress);
    assert_eq!(proof.egress_policy(), request.egress_policy);
    assert_eq!(proof.operation(), request.operation);
    assert_eq!(proof.transport(), request.transport);
    assert_eq!(proof.data_classes(), request.data_classes);
    assert_eq!(proof.check(DataClass::Prompts), Ok(()));
    assert_blocked(proof.check(DataClass::AudioStream), RuntimeTransport::Http);
}

#[test]
fn local_routes_still_require_admission_but_not_cloud_privacy() {
    for (egress, transport) in [
        (EgressBoundary::LocalInProcess, RuntimeTransport::Native),
        (EgressBoundary::LoopbackEndpoint, RuntimeTransport::Http),
    ] {
        let request = DispatchAdmission {
            egress,
            transport,
            privacy_mode: PrivacyMode::LocalOnly,
            egress_policy: ProviderContentEgressPolicy::allow("local_only"),
            ..cloud_admission()
        };
        assert_blocked(
            authorize_dispatch(DispatchAdmission {
                egress_policy: ProviderContentEgressPolicy::default(),
                ..request.clone()
            })
            .map(|_| ()),
            transport,
        );
        assert_eq!(
            authorize_dispatch(request)
                .unwrap()
                .check(DataClass::Prompts),
            Ok(())
        );
    }
}

#[test]
fn dispatch_rejects_transport_boundary_mismatches() {
    for egress in [
        EgressBoundary::LocalInProcess,
        EgressBoundary::LoopbackEndpoint,
        EgressBoundary::Cloud,
    ] {
        for transport in [
            RuntimeTransport::Native,
            RuntimeTransport::Http,
            RuntimeTransport::Websocket,
            RuntimeTransport::Sdk,
        ] {
            let result = authorize_dispatch(DispatchAdmission {
                egress,
                transport,
                ..cloud_admission()
            });
            if (egress == EgressBoundary::LocalInProcess) == (transport == RuntimeTransport::Native)
            {
                assert_eq!(result.unwrap().check(DataClass::Prompts), Ok(()));
            } else {
                assert_blocked(result.map(|_| ()), transport);
            }
        }
    }
}

#[test]
fn usage_distinguishes_reported_zero_from_unknown_and_preserves_cache_counts() {
    let usage = UsageReport {
        input_tokens: Some(100),
        output_tokens: Some(0),
        total_tokens: Some(100),
        cache_read_tokens: Some(80),
        cache_write_tokens: Some(20),
        audio_ms: Some(1500),
        text_chars: Some(400),
        embedding_inputs: None,
    };
    let value = serde_json::to_value(&usage).unwrap();
    assert_eq!(
        value,
        json!({
            "input_tokens": 100, "output_tokens": 0, "total_tokens": 100,
            "cache_read_tokens": 80, "cache_write_tokens": 20, "audio_ms": 1500,
            "text_chars": 400, "embedding_inputs": null
        })
    );
    assert_eq!(serde_json::from_value::<UsageReport>(value).unwrap(), usage);
    assert_eq!(
        serde_json::from_value::<UsageReport>(json!({})).unwrap(),
        UsageReport::default()
    );
}

#[test]
fn receipt_round_trips_structural_provenance_usage_and_closed_diagnostic() {
    let receipt = DataMovementReceipt {
        route_id: "route.embedding.cloud".into(),
        provider_id: "embedding.cloud".into(),
        endpoint_class: "embeddings".into(),
        egress: EgressBoundary::Cloud,
        requested_model: Some("embedding-model".into()),
        served_model: None,
        model_identity_source: ModelIdentitySource::Requested,
        model_placement: ModelPlacement::Remote,
        data_classes: vec![DataClass::Notes, DataClass::Embeddings],
        usage: UsageReport {
            embedding_inputs: Some(2),
            ..UsageReport::default()
        },
        terminal_diagnostic: Some(
            ProviderContentEgressPolicy::block("not public diagnostic text")
                .check(
                    RuntimeOperation::EmbeddingGeneration,
                    RuntimeTransport::Http,
                    DataClass::Notes,
                )
                .unwrap_err(),
        ),
    };
    let value = serde_json::to_value(&receipt).unwrap();
    assert_eq!(value["data_classes"], json!(["notes", "embeddings"]));
    assert_eq!(value["egress"], "cloud");
    assert_eq!(value["model_identity_source"], "requested");
    assert_eq!(value["model_placement"], "remote");
    assert_eq!(value["usage"]["embedding_inputs"], 2);
    assert_eq!(
        value["terminal_diagnostic"],
        json!({
            "kind": "runtime", "detail": {
                "code": "policy_blocked", "retryable": false, "recovery_action": "review_policy",
                "context": { "operation": "embedding_generation", "transport": "http" }
            }
        })
    );
    assert_eq!(
        serde_json::from_value::<DataMovementReceipt>(value).unwrap(),
        receipt
    );
}

#[test]
fn cancellation_is_shared_across_provider_calls() {
    let token = CancellationToken::new();
    let child = token.child_token();
    token.cancel();
    assert!(child.is_cancelled());
}

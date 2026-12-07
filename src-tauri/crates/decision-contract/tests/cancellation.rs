use audio_graph_decision_contract::{
    DecisionEngine, DecisionError, DecisionRequest, DecisionResponse, DecisionState, Egress,
    EngineLimits, OrderedMap, async_trait,
};
use audio_graph_provider_contract::{
    CancellationToken, RuntimeDiagnostic, RuntimeErrorCode as Code, RuntimeOperation,
};
use std::task::{Context, Poll, Waker};

struct NoDispatch;

#[async_trait]
impl DecisionEngine for NoDispatch {
    fn id(&self) -> &str {
        "fixture"
    }
    fn egress(&self) -> Egress {
        Egress::Local
    }
    fn limits(&self) -> EngineLimits {
        unreachable!()
    }
    async fn system_one(&self, _: &DecisionRequest) -> Result<DecisionResponse, DecisionError> {
        panic!("pre-cancelled request must not dispatch")
    }
}

#[test]
fn default_cancellable_short_circuits_before_engine_call() {
    let req = DecisionRequest {
        state: DecisionState::Text(String::new()),
        questions: OrderedMap::new(),
    };
    let token = CancellationToken::new();
    token.cancel();
    let mut future = NoDispatch.system_one_cancellable(&req, token);
    assert!(matches!(
        future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(Err(DecisionError::Cancelled))
    ));
}

#[test]
fn decision_diagnostics_are_closed_and_content_free() {
    for (error, expected) in [
        (DecisionError::UnsupportedQuestion, Code::Unsupported),
        (
            DecisionError::CardinalityLimit {
                question: "private-canary".into(),
                limit: 121,
            },
            Code::RequestRejected,
        ),
        (DecisionError::StateTooLong, Code::RequestRejected),
        (DecisionError::PolicyBlocked, Code::PolicyBlocked),
        (
            DecisionError::Transport("private-canary".into()),
            Code::ProviderUnavailable,
        ),
        (DecisionError::Credential, Code::CredentialRejected),
        (
            DecisionError::EngineUnavailable {
                feature: "private-canary",
            },
            Code::Unsupported,
        ),
        (DecisionError::Internal, Code::Internal),
        (DecisionError::Cancelled, Code::Cancelled),
    ] {
        let diagnostic: RuntimeDiagnostic = error.into();
        assert!(
            !serde_json::to_string(&diagnostic)
                .unwrap()
                .contains("private-canary")
        );
        let RuntimeDiagnostic::Runtime(diagnostic) = diagnostic else {
            panic!("expected runtime diagnostic")
        };
        assert_eq!(
            diagnostic.context.operation,
            RuntimeOperation::DecisionInference
        );
        assert_eq!(diagnostic.code, expected);
    }
}

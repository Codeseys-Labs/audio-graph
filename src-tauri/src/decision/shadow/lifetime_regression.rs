use super::*;
use crate::persistence::{
    DataClass, DataMovementEventType, DestinationBoundary, LocalMemoryRepository,
};
use audio_graph_decision_contract::{
    DecisionEngine, DecisionError, DecisionResponse, Egress, EngineLimits,
};
use std::{sync::mpsc, time::Duration};
use tokio::sync::Notify;

const SESSION: &str = "shadow-at-admission";
const BOUND: Duration = Duration::from_secs(10);

struct GatedEngine {
    admitting: Notify,
    admit: Mutex<mpsc::Receiver<()>>,
    called: Notify,
    respond: Notify,
}

#[audio_graph_decision_contract::async_trait]
impl DecisionEngine for GatedEngine {
    fn id(&self) -> &str {
        DisagreeingEngine.id()
    }
    fn egress(&self) -> Egress {
        Egress::Local
    }
    fn limits(&self) -> EngineLimits {
        self.admitting.notify_one();
        self.admit.lock().unwrap().recv_timeout(BOUND).unwrap();
        DisagreeingEngine.limits()
    }
    async fn system_one(
        &self,
        request: &DecisionRequest,
    ) -> Result<DecisionResponse, DecisionError> {
        // A DNS lookup would also need the runtime's only blocking thread.
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        self.called.notify_one();
        self.respond.notified().await;
        DisagreeingEngine.system_one(request).await
    }
}

fn fixture() -> (
    tokio::runtime::Runtime,
    ShadowWork,
    Arc<GatedEngine>,
    mpsc::Sender<()>,
) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (release, admit) = mpsc::channel();
    let engine = Arc::new(GatedEngine {
        admitting: Notify::new(),
        admit: Mutex::new(admit),
        called: Notify::new(),
        respond: Notify::new(),
    });
    let work = ShadowWork {
        settings: DecisionRouteSettings {
            shadow_enabled: true,
            live_assist_route_id: Some("route.decision.d3_edge".into()),
            ..Default::default()
        },
        models_dir: crate::user_data::data_root().unwrap(),
        local_compute: Default::default(),
        privacy: PrivacyMode::LocalOnly,
        runtime: Arc::new(ShadowRuntime::with_scheduler(
            SESSION,
            crate::settings::compute::scheduler(),
        )),
    };
    work.runtime.set_fixture_engine(engine.clone());
    (rt, work, engine, release)
}

fn abandon_admission(wait_for_handoff: bool) {
    crate::user_data::in_private_test_process(|| {
        let (rt, work, engine, release) = fixture();
        rt.block_on(async {
            let mut call = Box::pin(work.evaluate(
                SESSION,
                "a note",
                0.9,
                None,
                events::SignalGrade::Strong,
                &[],
            ));
            assert!(futures_util::poll!(&mut call).is_pending());
            tokio::time::timeout(BOUND, engine.admitting.notified())
                .await
                .unwrap();
            if wait_for_handoff {
                release.send(()).unwrap();
                // Admission has sent its result, but the caller has not polled again.
                tokio::task::spawn_blocking(|| ()).await.unwrap();
            }
            drop(call);
            if !wait_for_handoff {
                release.send(()).unwrap();
            }
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            engine.respond.notify_one();
            assert!(crate::worker_group::process_workers().drain(BOUND).await);
            assert!(futures_util::poll!(Box::pin(engine.called.notified())).is_pending());
        });
        let rows = FileMemoryRepository::user_data()
            .load_data_movement_events(SESSION)
            .unwrap();
        assert!(
            rows.iter().all(
                |row| row.event_type != DataMovementEventType::ProviderCallStarted
                    && row.data_classes.is_empty()
            ),
            "abandoned admission claimed a provider transfer: {rows:?}"
        );
    });
}

#[test]
fn cancelled_during_blocking_admission() {
    abandon_admission(false);
}

#[test]
fn cancelled_after_admission_before_receive() {
    abandon_admission(true);
}

#[test]
fn caller_cancelled_while_provider_pending_pairs_original_receipts() {
    crate::user_data::in_private_test_process(|| {
        let (rt, work, engine, admit) = fixture();
        let runtime = work.runtime.clone();
        admit.send(()).unwrap();
        rt.block_on(async {
            let caller = tokio::spawn(async move {
                work.evaluate(
                    SESSION,
                    "a note",
                    0.9,
                    None,
                    events::SignalGrade::Strong,
                    &[],
                )
                .await
            });
            tokio::time::timeout(BOUND, engine.called.notified())
                .await
                .unwrap();
            runtime.reset("next-session");
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
            engine.respond.notify_one();
            assert!(crate::worker_group::process_workers().drain(BOUND).await);
        });
        let repo = FileMemoryRepository::user_data();
        let rows = repo.load_data_movement_events(SESSION).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.event_type).collect::<Vec<_>>(),
            [
                DataMovementEventType::ProviderCallStarted,
                DataMovementEventType::ProviderCallSucceeded
            ]
        );
        assert_eq!(rows[0].source, rows[1].source);
        assert!(rows[0].source.as_ref().unwrap().source_id.is_some());
        assert_eq!(rows[0].policy, rows[1].policy);
        for row in &rows {
            assert_eq!(
                row.policy.privacy_mode,
                crate::persistence::PrivacyMode::LocalOnly
            );
            assert_eq!(row.destination.boundary, DestinationBoundary::Local);
            assert_eq!(
                row.data_classes,
                [DataClass::TranscriptText, DataClass::UsageMetadata]
            );
        }
        assert!(
            repo.load_data_movement_events("next-session")
                .unwrap()
                .is_empty()
        );
    });
}

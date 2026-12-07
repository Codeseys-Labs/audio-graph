#![forbid(unsafe_code)]

use super::domain::{
    AuthorityJournal, CredentialStoreFailure, StoredSecretBundle, content_free_error,
};
use super::service::{
    AccountedChange, CredentialChangeEvent, CredentialResolution, CredentialService,
    CredentialTokenSource, CredentialUseRequest, DeleteCredentialSet, PrepareCredentialActivation,
    PreparedCredentialActivation, RefusalReach, ReplaceCredentialSet, ScopedRefusal,
    StoreOwnershipRepair, UntrackedRecordRepair,
};
use crate::crash_handler::{RedactedPanicOp, catch_redacted_panic};
use audio_graph_ipc_contract::credential_contract::{
    AuthMethodId, BuiltInCredentialSetId, CredentialBackendAvailability, CredentialBackendKind,
    CredentialError, CredentialErrorCode, CredentialIdempotencyToken, CredentialMigrationState,
    CredentialMutationReceipt, CredentialOperationId, CredentialRevision,
    CredentialSafeRecoveryAction, CredentialServiceStatus, CredentialSetId,
    CredentialSetRecordState, CredentialWorkerState, CredentialWorkerStatus,
};
#[cfg(test)]
use std::sync::Condvar;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::Duration;
use tokio::sync::oneshot;
use uuid::Uuid;
use zeroize::Zeroizing;

const CREDENTIAL_RUNTIME_THREAD_NAME: &str = "credential-v2-runtime";
const CREDENTIAL_RUNTIME_CHANNEL_CAPACITY: usize = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CredentialRuntimeLifecycle {
    Dormant,
    Opening,
    Uninitialized,
    Ready,
    RecoveryRequired,
    Unavailable,
    Stalled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CredentialRuntimeStatus {
    pub(crate) lifecycle: CredentialRuntimeLifecycle,
    pub(crate) service: CredentialServiceStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CredentialEventSinkFailure;

/// What the runtime tells consumers in this process, in epoch order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CredentialRuntimeEvent {
    /// This process committed a change; the receipt and invalidations say
    /// which set changed and which uses to drop.
    Committed(CredentialChangeEvent),
    /// Another process committed every epoch through `through_epoch`. This
    /// process has no receipt for those commits and cannot tell which sets
    /// they changed, so every consumer takes a fresh status snapshot and
    /// drops whatever it resolved before.
    ExternallyCommitted { through_epoch: u64 },
}

pub(crate) trait CredentialRuntimeEventSink: Send + Sync + 'static {
    fn emit(&self, event: CredentialRuntimeEvent) -> Result<(), CredentialEventSinkFailure>;
}

pub(crate) enum CredentialRuntimeOpen {
    Uninitialized,
    Ready(Box<CredentialService>),
    RecoveryRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CredentialRuntimeRecovery {
    Ready,
    RecoveryRequired,
}

/// What an explicit store repair did. Content-free: closed outcomes only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CredentialStoreRepair {
    pub(crate) ownership: StoreOwnershipRepair,
    pub(crate) sets: Vec<UntrackedRecordRepair>,
}

/// Construction-time backend port. Concrete native factories remain in the
/// adapter assembly lane; this module never names a prompt policy or locator.
pub(crate) trait CredentialRuntimeBackend: Send + 'static {
    fn open(
        &mut self,
        token_source: Arc<dyn CredentialTokenSource>,
    ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure>;

    fn initialize(
        &mut self,
        token_source: Arc<dyn CredentialTokenSource>,
    ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure>;

    fn diagnose_or_unlock(&mut self) -> Result<CredentialRuntimeRecovery, CredentialStoreFailure>;

    /// Explicit repair only: takes ownership of authority state that another
    /// principal owns, which hardening therefore refused, where the platform
    /// allows it. It performs no native credential I/O and never prompts.
    fn repair_ownership(&mut self) -> Result<StoreOwnershipRepair, CredentialStoreFailure>;
}

enum CredentialSecretDraft {
    ApiKey(Zeroizing<String>),
    AwsStatic {
        access_key_id: Zeroizing<String>,
        secret_access_key: Zeroizing<String>,
        session_token: Option<Zeroizing<String>>,
    },
}

#[derive(Clone, Copy)]
enum CredentialSecretKind {
    ApiKey,
    AwsStatic,
}

fn credential_secret_shape_is_valid(
    set_id: &CredentialSetId,
    auth_method_id: AuthMethodId,
    kind: CredentialSecretKind,
) -> bool {
    match (set_id, auth_method_id, kind) {
        (
            CredentialSetId::BuiltIn(built_in),
            AuthMethodId::ApiKey,
            CredentialSecretKind::ApiKey,
        ) => *built_in != BuiltInCredentialSetId::Aws,
        (
            CredentialSetId::BuiltIn(BuiltInCredentialSetId::Aws),
            AuthMethodId::AwsStatic,
            CredentialSecretKind::AwsStatic,
        ) => true,
        _ => false,
    }
}

fn validate_activation_shape(request: &PrepareCredentialActivation) -> Result<(), CredentialError> {
    let kind = match &request.material {
        StoredSecretBundle::ApiKey { .. } => CredentialSecretKind::ApiKey,
        StoredSecretBundle::AwsStatic { .. } => CredentialSecretKind::AwsStatic,
    };
    if credential_secret_shape_is_valid(&request.set_id, request.auth_method_id, kind) {
        return Ok(());
    }
    Err(content_free_error(
        CredentialErrorCode::InvalidCredentialSet,
        CredentialSafeRecoveryAction::ReenterCredential,
        Some(request.set_id.clone()),
    ))
}

/// Backend-only secret-bearing input. It intentionally implements neither
/// `Debug`, `Clone`, nor serialization; conversion consumes its allocation
/// into the domain's zeroizing value before channel admission.
pub(crate) struct CredentialReplaceDraft {
    set_id: CredentialSetId,
    auth_method_id: AuthMethodId,
    material: CredentialSecretDraft,
    expected_revision: Option<CredentialRevision>,
    idempotency_token: CredentialIdempotencyToken,
}

impl CredentialReplaceDraft {
    pub(crate) fn api_key(
        set_id: CredentialSetId,
        auth_method_id: AuthMethodId,
        api_key: String,
        expected_revision: Option<CredentialRevision>,
        idempotency_token: CredentialIdempotencyToken,
    ) -> Self {
        Self {
            set_id,
            auth_method_id,
            material: CredentialSecretDraft::ApiKey(Zeroizing::new(api_key)),
            expected_revision,
            idempotency_token,
        }
    }

    pub(crate) fn aws_static(
        set_id: CredentialSetId,
        auth_method_id: AuthMethodId,
        access_key_id: String,
        secret_access_key: String,
        session_token: Option<String>,
        expected_revision: Option<CredentialRevision>,
        idempotency_token: CredentialIdempotencyToken,
    ) -> Self {
        Self {
            set_id,
            auth_method_id,
            material: CredentialSecretDraft::AwsStatic {
                access_key_id: Zeroizing::new(access_key_id),
                secret_access_key: Zeroizing::new(secret_access_key),
                session_token: session_token.map(Zeroizing::new),
            },
            expected_revision,
            idempotency_token,
        }
    }

    fn into_service_request(self) -> Result<ReplaceCredentialSet, CredentialError> {
        let Self {
            set_id,
            auth_method_id,
            material,
            expected_revision,
            idempotency_token,
        } = self;
        let kind = match &material {
            CredentialSecretDraft::ApiKey(_) => CredentialSecretKind::ApiKey,
            CredentialSecretDraft::AwsStatic { .. } => CredentialSecretKind::AwsStatic,
        };
        if !credential_secret_shape_is_valid(&set_id, auth_method_id, kind) {
            return Err(content_free_error(
                CredentialErrorCode::InvalidCredentialSet,
                CredentialSafeRecoveryAction::ReenterCredential,
                Some(set_id),
            ));
        }
        let material = match material {
            CredentialSecretDraft::ApiKey(mut api_key) => {
                StoredSecretBundle::api_key(std::mem::take(&mut *api_key))?
            }
            CredentialSecretDraft::AwsStatic {
                mut access_key_id,
                mut secret_access_key,
                mut session_token,
            } => StoredSecretBundle::aws_static(
                std::mem::take(&mut *access_key_id),
                std::mem::take(&mut *secret_access_key),
                session_token
                    .as_mut()
                    .map(|token| std::mem::take(&mut **token)),
            )?,
        };
        Ok(ReplaceCredentialSet {
            set_id,
            auth_method_id,
            material,
            expected_revision,
            idempotency_token,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum AdmissionState {
    Idle = 0,
    Busy = 1,
    TimedOut = 2,
    TerminalStalled = 3,
}

impl AdmissionState {
    fn load(value: u8) -> Self {
        match value {
            0 => Self::Idle,
            1 => Self::Busy,
            2 => Self::TimedOut,
            _ => Self::TerminalStalled,
        }
    }
}

#[cfg(test)]
struct RuntimeReleaseBarrier {
    entered: Mutex<bool>,
    entered_cv: Condvar,
    timeout_attempted: Mutex<bool>,
    timeout_attempted_cv: Condvar,
    released: Mutex<bool>,
    released_cv: Condvar,
}

#[cfg(test)]
impl RuntimeReleaseBarrier {
    fn new() -> Self {
        Self {
            entered: Mutex::new(false),
            entered_cv: Condvar::new(),
            timeout_attempted: Mutex::new(false),
            timeout_attempted_cv: Condvar::new(),
            released: Mutex::new(false),
            released_cv: Condvar::new(),
        }
    }

    fn wait_until_entered(&self, timeout: Duration) -> bool {
        let entered = self
            .entered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (entered, _) = self
            .entered_cv
            .wait_timeout_while(entered, timeout, |entered| !*entered)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *entered
    }

    fn release(&self) {
        *self
            .released
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        self.released_cv.notify_all();
    }

    fn mark_timeout_attempted(&self) {
        *self
            .timeout_attempted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        self.timeout_attempted_cv.notify_all();
    }

    fn wait_until_timeout_attempted(&self, timeout: Duration) -> bool {
        let attempted = self
            .timeout_attempted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (attempted, _) = self
            .timeout_attempted_cv
            .wait_timeout_while(attempted, timeout, |attempted| !*attempted)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *attempted
    }

    fn enter_and_wait(&self) {
        *self
            .entered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        self.entered_cv.notify_all();
        let released = self
            .released
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        drop(
            self.released_cv
                .wait_while(released, |released| !*released)
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
    }
}

struct RuntimeShared {
    admission: AtomicU8,
    status: Mutex<CredentialRuntimeStatus>,
    closed_error: Mutex<Option<CredentialError>>,
    sender: Mutex<Option<mpsc::SyncSender<RuntimeRequest>>>,
    #[cfg(test)]
    release_barrier: Mutex<Option<Arc<RuntimeReleaseBarrier>>>,
    #[cfg(test)]
    timeout_barrier: Mutex<Option<Arc<RuntimeReleaseBarrier>>>,
}

impl RuntimeShared {
    fn admission(&self) -> AdmissionState {
        AdmissionState::load(self.admission.load(Ordering::Acquire))
    }

    fn claim(&self, set_id: Option<&CredentialSetId>) -> Result<(), CredentialError> {
        let mut cached = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match self.admission.compare_exchange(
            AdmissionState::Idle as u8,
            AdmissionState::Busy as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                cached.service.worker = CredentialWorkerStatus {
                    state: CredentialWorkerState::Busy,
                    operation_id: None,
                    set_id: set_id.cloned(),
                };
                Ok(())
            }
            Err(state) if AdmissionState::load(state) == AdmissionState::TerminalStalled => {
                Err(runtime_stalled_error(None))
            }
            Err(_) => Err(operation_in_progress_error(set_id.cloned())),
        }
    }

    fn cached_closed_error(
        &self,
        set_id: Option<&CredentialSetId>,
        allow_uninitialized: bool,
    ) -> Option<CredentialError> {
        let cached = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(mut error) = self
            .closed_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            error.set_id = set_id.cloned();
            return Some(error);
        }
        let set_id = || set_id.cloned();
        match cached.lifecycle {
            CredentialRuntimeLifecycle::Uninitialized if !allow_uninitialized => {
                Some(content_free_error(
                    CredentialErrorCode::MigrationRequired,
                    CredentialSafeRecoveryAction::InitializeStore,
                    set_id(),
                ))
            }
            CredentialRuntimeLifecycle::RecoveryRequired => Some(content_free_error(
                CredentialErrorCode::RecoveryRequired,
                CredentialSafeRecoveryAction::Reconcile,
                set_id(),
            )),
            CredentialRuntimeLifecycle::Unavailable => Some(
                match cached.service.backend.availability {
                    CredentialBackendAvailability::Locked => CredentialStoreFailure::Locked,
                    CredentialBackendAvailability::AccessDenied => {
                        CredentialStoreFailure::AccessDenied
                    }
                    CredentialBackendAvailability::Unsupported => {
                        CredentialStoreFailure::Unsupported
                    }
                    CredentialBackendAvailability::RecoveryRequired => {
                        return Some(content_free_error(
                            CredentialErrorCode::RecoveryRequired,
                            CredentialSafeRecoveryAction::Reconcile,
                            set_id(),
                        ));
                    }
                    CredentialBackendAvailability::Unknown
                    | CredentialBackendAvailability::Available
                    | CredentialBackendAvailability::Unavailable => {
                        CredentialStoreFailure::Unavailable
                    }
                }
                .into_public(set_id()),
            ),
            CredentialRuntimeLifecycle::Stalled => Some(runtime_stalled_error(None)),
            CredentialRuntimeLifecycle::Dormant
            | CredentialRuntimeLifecycle::Opening
            | CredentialRuntimeLifecycle::Uninitialized
            | CredentialRuntimeLifecycle::Ready => None,
        }
    }

    fn mark_opening(&self, set_id: Option<&CredentialSetId>) {
        let mut cached = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cached.lifecycle = CredentialRuntimeLifecycle::Opening;
        cached.service.backend.availability = CredentialBackendAvailability::Unknown;
        cached.service.worker = CredentialWorkerStatus {
            state: CredentialWorkerState::Busy,
            operation_id: None,
            set_id: set_id.cloned(),
        };
    }

    fn status_snapshot(&self) -> CredentialRuntimeStatus {
        self.status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Puts back the status an open attempt started from. The closed error
    /// of a closed runtime is untouched, since marking an open never clears
    /// it.
    fn restore_status(&self, before: CredentialRuntimeStatus) {
        *self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = before;
    }

    fn mark_timed_out_if_busy(&self, set_id: Option<&CredentialSetId>) {
        #[cfg(test)]
        if let Some(barrier) = self
            .timeout_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            barrier.mark_timeout_attempted();
        }
        let mut cached = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self
            .admission
            .compare_exchange(
                AdmissionState::Busy as u8,
                AdmissionState::TimedOut as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }
        cached.lifecycle = CredentialRuntimeLifecycle::Stalled;
        cached.service.worker = CredentialWorkerStatus {
            state: CredentialWorkerState::Stalled,
            operation_id: None,
            set_id: set_id.cloned(),
        };
    }

    fn cache_service_while_admitted(&self, mut service: CredentialServiceStatus) {
        let mut cached = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let timed_out = self.admission() == AdmissionState::TimedOut;
        *self
            .closed_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        service.worker = CredentialWorkerStatus {
            state: if timed_out {
                CredentialWorkerState::Stalled
            } else {
                CredentialWorkerState::Busy
            },
            operation_id: None,
            set_id: service.worker.set_id,
        };
        *cached = CredentialRuntimeStatus {
            lifecycle: if timed_out {
                CredentialRuntimeLifecycle::Stalled
            } else {
                CredentialRuntimeLifecycle::Ready
            },
            service,
        };
    }

    fn cache_open_state(
        &self,
        lifecycle: CredentialRuntimeLifecycle,
        availability: CredentialBackendAvailability,
        set_id: Option<&CredentialSetId>,
    ) {
        let mut cached = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *self
            .closed_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        let backend_kind = cached.service.backend.kind;
        let mut service = pre_authority_service_status(backend_kind);
        if lifecycle == CredentialRuntimeLifecycle::Uninitialized {
            for set in &mut service.sets {
                set.record_state = CredentialSetRecordState::Missing;
            }
        }
        service.backend.availability = availability;
        service.migration_state = if lifecycle == CredentialRuntimeLifecycle::RecoveryRequired {
            CredentialMigrationState::RecoveryRequired
        } else {
            CredentialMigrationState::Uninitialized
        };
        service.worker = CredentialWorkerStatus {
            state: CredentialWorkerState::Busy,
            operation_id: None,
            set_id: set_id.cloned(),
        };
        *cached = CredentialRuntimeStatus { lifecycle, service };
    }

    fn release(&self, service: Option<&CredentialService>) {
        let mut cached = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        #[cfg(test)]
        if let Some(barrier) = self
            .release_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            barrier.enter_and_wait();
        }
        if let Some(service) = service {
            let mut projection = service.snapshot_status();
            projection.worker = idle_worker();
            *self
                .closed_error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            *cached = CredentialRuntimeStatus {
                lifecycle: CredentialRuntimeLifecycle::Ready,
                service: projection,
            };
        } else {
            cached.service.worker = idle_worker();
        }
        self.admission
            .store(AdmissionState::Idle as u8, Ordering::Release);
    }

    fn close_ready_service(&self, mut service: CredentialServiceStatus, error: &CredentialError) {
        let (lifecycle, availability) = closed_service_projection(error.code)
            .expect("closed service error has a lifecycle projection");
        let mut cached = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        service.backend.availability = availability;
        if lifecycle == CredentialRuntimeLifecycle::RecoveryRequired {
            service.migration_state = CredentialMigrationState::RecoveryRequired;
        }
        service.worker = idle_worker();
        *self
            .closed_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error.clone());
        *cached = CredentialRuntimeStatus { lifecycle, service };
        self.admission
            .store(AdmissionState::Idle as u8, Ordering::Release);
    }

    fn remember_closed_error(&self, error: CredentialError) {
        let _status_guard = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *self
            .closed_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error);
    }

    fn terminal_stall(&self, set_id: Option<&CredentialSetId>) {
        self.admission
            .store(AdmissionState::TerminalStalled as u8, Ordering::Release);
        let mut cached = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cached.lifecycle = CredentialRuntimeLifecycle::Stalled;
        cached.service.worker = CredentialWorkerStatus {
            state: CredentialWorkerState::Stalled,
            operation_id: None,
            set_id: set_id.cloned(),
        };
    }
}

pub(crate) struct CredentialRuntime {
    shared: Arc<RuntimeShared>,
    token_source: Arc<dyn CredentialTokenSource>,
}

impl CredentialRuntime {
    pub(crate) fn dormant(backend_kind: CredentialBackendKind) -> Self {
        Self::dormant_with_token_source(backend_kind, Arc::new(SecureUuidCredentialTokenSource))
    }

    fn dormant_with_token_source(
        backend_kind: CredentialBackendKind,
        token_source: Arc<dyn CredentialTokenSource>,
    ) -> Self {
        Self {
            shared: Arc::new(RuntimeShared {
                admission: AtomicU8::new(AdmissionState::Idle as u8),
                status: Mutex::new(CredentialRuntimeStatus {
                    lifecycle: CredentialRuntimeLifecycle::Dormant,
                    service: pre_authority_service_status(backend_kind),
                }),
                closed_error: Mutex::new(None),
                sender: Mutex::new(None),
                #[cfg(test)]
                release_barrier: Mutex::new(None),
                #[cfg(test)]
                timeout_barrier: Mutex::new(None),
            }),
            token_source,
        }
    }

    /// Installs the backend and event sink without opening either one. The
    /// named worker blocks on the bounded channel until an admitted operation.
    pub(crate) fn configure(
        &self,
        backend: Box<dyn CredentialRuntimeBackend>,
        event_sink: Arc<dyn CredentialRuntimeEventSink>,
    ) -> Result<(), CredentialError> {
        let mut configured = self
            .shared
            .sender
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if configured.is_some() {
            return Err(content_free_error(
                CredentialErrorCode::Conflict,
                CredentialSafeRecoveryAction::Retry,
                None,
            ));
        }
        let (sender, receiver) = mpsc::sync_channel(CREDENTIAL_RUNTIME_CHANNEL_CAPACITY);
        let shared = Arc::downgrade(&self.shared);
        let token_source = Arc::clone(&self.token_source);
        let owner = shared.clone();
        crate::worker_group::process_workers()
            .spawn_service(
                CREDENTIAL_RUNTIME_THREAD_NAME,
                move || runtime_worker_loop(receiver, shared, backend, event_sink, token_source),
                move || {
                    if let Some(owner) = owner.upgrade() {
                        owner
                            .sender
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .take();
                    }
                },
            )
            .map_err(|_| internal_runtime_error(None))?;
        *configured = Some(sender);
        Ok(())
    }

    pub(crate) fn status(&self) -> CredentialRuntimeStatus {
        self.shared
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    #[cfg(test)]
    fn block_next_release(&self, barrier: Arc<RuntimeReleaseBarrier>) {
        *self
            .shared
            .release_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&barrier));
        *self
            .shared
            .timeout_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(barrier);
    }

    async fn dispatch<T>(
        &self,
        set_id: Option<CredentialSetId>,
        deadline: Duration,
        request: impl FnOnce(oneshot::Sender<Result<T, CredentialError>>) -> RuntimeRequest,
    ) -> Result<T, CredentialError> {
        self.shared.claim(set_id.as_ref())?;
        let sender = self
            .shared
            .sender
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(sender) = sender else {
            self.shared.release(None);
            return Err(content_free_error(
                CredentialErrorCode::StoreUnavailable,
                CredentialSafeRecoveryAction::Retry,
                set_id,
            ));
        };
        let (reply, response) = oneshot::channel();
        if sender.try_send(request(reply)).is_err() {
            self.shared.terminal_stall(None);
            return Err(runtime_stalled_error(None));
        }
        match tokio::time::timeout(deadline, response).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                self.shared.terminal_stall(None);
                Err(runtime_stalled_error(None))
            }
            Err(_) => {
                self.shared.mark_timed_out_if_busy(set_id.as_ref());
                Err(operation_in_progress_error(set_id))
            }
        }
    }

    pub(crate) async fn initialize(
        &self,
        deadline: Duration,
    ) -> Result<CredentialRuntimeStatus, CredentialError> {
        self.dispatch(None, deadline, |reply| RuntimeRequest::Initialize { reply })
            .await
    }

    pub(crate) async fn diagnose_or_unlock(
        &self,
        deadline: Duration,
    ) -> Result<CredentialRuntimeStatus, CredentialError> {
        self.dispatch(None, deadline, |reply| RuntimeRequest::DiagnoseOrUnlock {
            reply,
        })
        .await
    }

    pub(crate) async fn replace_set(
        &self,
        draft: CredentialReplaceDraft,
        deadline: Duration,
    ) -> Result<CredentialMutationReceipt, CredentialError> {
        let request = draft.into_service_request()?;
        let set_id = request.set_id.clone();
        self.dispatch(Some(set_id), deadline, |reply| RuntimeRequest::Replace {
            request,
            reply,
        })
        .await
    }

    pub(crate) async fn delete_set(
        &self,
        request: DeleteCredentialSet,
        deadline: Duration,
    ) -> Result<CredentialMutationReceipt, CredentialError> {
        let set_id = request.set_id.clone();
        self.dispatch(Some(set_id), deadline, |reply| RuntimeRequest::Delete {
            request,
            reply,
        })
        .await
    }

    pub(crate) async fn resolve_for_use(
        &self,
        request: CredentialUseRequest,
        deadline: Duration,
    ) -> Result<CredentialResolution, CredentialError> {
        let set_id = request.set_id.clone();
        self.dispatch(Some(set_id), deadline, |reply| RuntimeRequest::Resolve {
            request,
            reply,
        })
        .await
    }

    pub(crate) async fn prepare_settings_activation(
        &self,
        request: PrepareCredentialActivation,
        deadline: Duration,
    ) -> Result<PreparedCredentialActivation, CredentialError> {
        validate_activation_shape(&request)?;
        let set_id = request.set_id.clone();
        self.dispatch(Some(set_id), deadline, |reply| {
            RuntimeRequest::PrepareActivation { request, reply }
        })
        .await
    }

    pub(crate) async fn commit_settings_activation(
        &self,
        prepared: PreparedCredentialActivation,
        deadline: Duration,
    ) -> Result<CredentialMutationReceipt, CredentialError> {
        self.dispatch(None, deadline, |reply| RuntimeRequest::CommitActivation {
            prepared,
            reply,
        })
        .await
    }

    pub(crate) async fn recover_settings_activation(
        &self,
        operation_id: CredentialOperationId,
        deadline: Duration,
    ) -> Result<CredentialMutationReceipt, CredentialError> {
        self.dispatch(None, deadline, |reply| RuntimeRequest::RecoverActivation {
            operation_id,
            reply,
        })
        .await
    }

    /// The one explicit, user-invoked store repair; no ordinary operation
    /// runs any part of it. It first takes ownership of authority state that
    /// hardening refused because another principal owns it, where the
    /// platform allows that, and reopens without prompting if it changed an
    /// owner. Then, on a ready store, it removes native records the authority
    /// journal does not track. A runtime closed for any other reason stays
    /// closed: explicit diagnosis is still the only route back.
    pub(crate) async fn repair_store(
        &self,
        deadline: Duration,
    ) -> Result<CredentialStoreRepair, CredentialError> {
        self.dispatch(None, deadline, |reply| RuntimeRequest::Repair { reply })
            .await
    }
}

struct SecureUuidCredentialTokenSource;

impl CredentialTokenSource for SecureUuidCredentialTokenSource {
    fn next_operation_id(&self) -> CredentialOperationId {
        CredentialOperationId::parse(Uuid::new_v4().to_string())
            .expect("UUID v4 is a canonical credential operation id")
    }

    fn next_revision(&self) -> CredentialRevision {
        CredentialRevision::parse(Uuid::new_v4().to_string())
            .expect("UUID v4 is a canonical credential revision")
    }
}

enum RuntimeRequest {
    Initialize {
        reply: oneshot::Sender<Result<CredentialRuntimeStatus, CredentialError>>,
    },
    DiagnoseOrUnlock {
        reply: oneshot::Sender<Result<CredentialRuntimeStatus, CredentialError>>,
    },
    Replace {
        request: ReplaceCredentialSet,
        reply: oneshot::Sender<Result<CredentialMutationReceipt, CredentialError>>,
    },
    Delete {
        request: DeleteCredentialSet,
        reply: oneshot::Sender<Result<CredentialMutationReceipt, CredentialError>>,
    },
    Resolve {
        request: CredentialUseRequest,
        reply: oneshot::Sender<Result<CredentialResolution, CredentialError>>,
    },
    PrepareActivation {
        request: PrepareCredentialActivation,
        reply: oneshot::Sender<Result<PreparedCredentialActivation, CredentialError>>,
    },
    CommitActivation {
        prepared: PreparedCredentialActivation,
        reply: oneshot::Sender<Result<CredentialMutationReceipt, CredentialError>>,
    },
    RecoverActivation {
        operation_id: CredentialOperationId,
        reply: oneshot::Sender<Result<CredentialMutationReceipt, CredentialError>>,
    },
    Repair {
        reply: oneshot::Sender<Result<CredentialStoreRepair, CredentialError>>,
    },
}

struct RuntimeWorker {
    backend: Box<dyn CredentialRuntimeBackend>,
    event_sink: Arc<dyn CredentialRuntimeEventSink>,
    token_source: Arc<dyn CredentialTokenSource>,
    service: Option<CredentialService>,
    event_cursor: u64,
    floor: Option<AuthorityFloor>,
}

/// What a runtime has adopted: the authority its first service was bound to
/// and the highest journal epoch it has observed. A later service for
/// another authority, or over an older journal, is refused, whichever route
/// reopened it; only a restart starts without a floor.
struct AuthorityFloor {
    authority: String,
    epoch: u64,
}

impl RuntimeWorker {
    fn handle(&mut self, request: RuntimeRequest, shared: &RuntimeShared) {
        match request {
            RuntimeRequest::Initialize { reply } => {
                let result = self.initialize_service(shared);
                let response = self.finalize(shared, None, result).map(|()| {
                    shared
                        .status
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone()
                });
                let _ = reply.send(response);
            }
            RuntimeRequest::DiagnoseOrUnlock { reply } => {
                let result = self.run_diagnosis(shared);
                let response = self.finalize(shared, None, result).map(|()| {
                    shared
                        .status
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone()
                });
                let _ = reply.send(response);
            }
            RuntimeRequest::Replace { request, reply } => {
                let set_id = request.set_id.clone();
                let result = self.run_service_operation(shared, Some(&set_id), |service| {
                    service.replace_set_scoped(request)
                });
                let _ = reply.send(result);
            }
            RuntimeRequest::Delete { request, reply } => {
                let set_id = request.set_id.clone();
                let result = self.run_service_operation(shared, Some(&set_id), |service| {
                    service.delete_set_scoped(request)
                });
                let _ = reply.send(result);
            }
            RuntimeRequest::Resolve { request, reply } => {
                let set_id = request.set_id.clone();
                let result = self.run_service_operation(shared, Some(&set_id), |service| {
                    service.resolve_for_use_scoped(request)
                });
                let _ = reply.send(result);
            }
            RuntimeRequest::PrepareActivation { request, reply } => {
                let set_id = request.set_id.clone();
                let result = self.run_service_operation(shared, Some(&set_id), |service| {
                    service.prepare_settings_activation_scoped(request)
                });
                let _ = reply.send(result);
            }
            RuntimeRequest::CommitActivation { prepared, reply } => {
                let result = self.run_service_operation(shared, None, |service| {
                    service.commit_settings_activation_scoped(prepared)
                });
                let _ = reply.send(result);
            }
            RuntimeRequest::RecoverActivation {
                operation_id,
                reply,
            } => {
                let result = self.run_service_operation(shared, None, |service| {
                    service.recover_settings_activation_scoped(&operation_id)
                });
                let _ = reply.send(result);
            }
            RuntimeRequest::Repair { reply } => {
                let result = self.run_repair(shared);
                let response = self.finalize(shared, None, result);
                let _ = reply.send(response);
            }
        }
    }

    fn run_service_operation<T>(
        &mut self,
        shared: &RuntimeShared,
        set_id: Option<&CredentialSetId>,
        operation: impl FnOnce(&CredentialService) -> Result<T, ScopedRefusal>,
    ) -> Result<T, CredentialError> {
        let result = match self.ensure_ready(shared, set_id) {
            Ok(()) => operation(
                self.service
                    .as_ref()
                    .expect("ready runtime owns credential service"),
            ),
            Err(error) => Err(error.into()),
        };
        self.finalize_scoped(shared, set_id, result)
    }

    /// Finalizes a request whose failures are all store-scoped.
    fn finalize<T>(
        &mut self,
        shared: &RuntimeShared,
        set_id: Option<&CredentialSetId>,
        result: Result<T, CredentialError>,
    ) -> Result<T, CredentialError> {
        self.finalize_scoped(shared, set_id, result.map_err(ScopedRefusal::from))
    }

    /// Reconciles events, then decides admission by how far the refusal
    /// reaches ([`ScopedRefusal::reach`]). A terminal one stalls the
    /// runtime and a store-wide one closes it. A set-scoped one of the
    /// recovery class concerns only its set: the runtime stays ready for
    /// every other set, and the next request for that set reads the
    /// authoritative journal and record under the lock again, so it sees
    /// another process's recovery without a reopen. A failed
    /// reconciliation (an event lost, or one the sink refused) stalls the
    /// runtime; a request that failed too keeps the wider of the two (see
    /// [`ScopedRefusal::wider`]), so an unknown outcome stays
    /// `CommitUnknown`.
    fn finalize_scoped<T>(
        &mut self,
        shared: &RuntimeShared,
        set_id: Option<&CredentialSetId>,
        mut result: Result<T, ScopedRefusal>,
    ) -> Result<T, CredentialError> {
        if self.service.is_some()
            && let Err(reconcile) = self.reconcile_service(shared)
        {
            let stalled = ScopedRefusal::from(reconcile);
            result = Err(match result {
                Err(refusal) => refusal.wider(Some(stalled)),
                Ok(_) => stalled,
            });
        }
        match &result {
            Err(refusal) if refusal.reach() == RefusalReach::Terminal => {
                shared.terminal_stall(set_id);
            }
            Err(refusal) if refusal.reach() == RefusalReach::Store && self.service.is_some() => {
                let service = self
                    .service
                    .take()
                    .expect("closed ready runtime owns credential service");
                shared.close_ready_service(service.snapshot_status(), &refusal.error);
            }
            _ => shared.release(self.service.as_ref()),
        }
        result.map_err(|refusal| refusal.error)
    }

    fn run_diagnosis(&mut self, shared: &RuntimeShared) -> Result<(), CredentialError> {
        let before = shared.status_snapshot();
        shared.mark_opening(None);
        match self.backend.diagnose_or_unlock() {
            Ok(CredentialRuntimeRecovery::Ready) => self.reopen(shared, before),
            Ok(CredentialRuntimeRecovery::RecoveryRequired) => {
                self.service = None;
                shared.cache_open_state(
                    CredentialRuntimeLifecycle::RecoveryRequired,
                    CredentialBackendAvailability::RecoveryRequired,
                    None,
                );
                Ok(())
            }
            Err(failure) => Err(open_failure(shared, before, failure, None)),
        }
    }

    /// The noninteractive reopen that follows a successful recovery. An
    /// uninitialized or recovery-required authority is a projected state,
    /// not a failure of the recovery that preceded it. A contended open
    /// keeps the service and status the runtime had before the attempt.
    fn reopen(
        &mut self,
        shared: &RuntimeShared,
        before: CredentialRuntimeStatus,
    ) -> Result<(), CredentialError> {
        let previous = self.service.take();
        match self.backend.open(Arc::clone(&self.token_source)) {
            Ok(CredentialRuntimeOpen::Ready(service)) => self.adopt_service(shared, *service, None),
            Ok(CredentialRuntimeOpen::Uninitialized) => {
                shared.cache_open_state(
                    CredentialRuntimeLifecycle::Uninitialized,
                    CredentialBackendAvailability::Available,
                    None,
                );
                Ok(())
            }
            Ok(CredentialRuntimeOpen::RecoveryRequired) => {
                shared.cache_open_state(
                    CredentialRuntimeLifecycle::RecoveryRequired,
                    CredentialBackendAvailability::RecoveryRequired,
                    None,
                );
                Ok(())
            }
            Err(CredentialStoreFailure::OperationInProgress) => {
                self.service = previous;
                Err(open_failure(
                    shared,
                    before,
                    CredentialStoreFailure::OperationInProgress,
                    None,
                ))
            }
            Err(failure) => Err(open_failure(shared, before, failure, None)),
        }
    }

    /// Reopens without prompting before the repair only when it changed an
    /// owner. Any other closure is store-scoped and left for explicit
    /// diagnosis; an untracked record that blocks staging is set-scoped and
    /// never closes the runtime, so the repair finds it ready.
    fn run_repair(
        &mut self,
        shared: &RuntimeShared,
    ) -> Result<CredentialStoreRepair, CredentialError> {
        let ownership = self
            .backend
            .repair_ownership()
            .map_err(|failure| failure.into_public(None))?;
        if ownership == StoreOwnershipRepair::Repaired {
            let before = shared.status_snapshot();
            shared.mark_opening(None);
            self.reopen(shared, before)?;
        }
        self.ensure_ready(shared, None)?;
        let sets = self
            .service
            .as_ref()
            .expect("ready runtime owns credential service")
            .repair_untracked_records()?;
        Ok(CredentialStoreRepair { ownership, sets })
    }

    fn initialize_service(&mut self, shared: &RuntimeShared) -> Result<(), CredentialError> {
        if self.service.is_some() {
            return Ok(());
        }
        if let Some(error) = shared.cached_closed_error(None, true) {
            return Err(error);
        }
        let before = shared.status_snapshot();
        shared.mark_opening(None);
        let opened = self.backend.open(Arc::clone(&self.token_source));
        match opened {
            Ok(CredentialRuntimeOpen::Ready(service)) => self.adopt_service(shared, *service, None),
            Ok(CredentialRuntimeOpen::Uninitialized) => {
                match self.backend.initialize(Arc::clone(&self.token_source)) {
                    Ok(CredentialRuntimeOpen::Ready(service)) => {
                        self.adopt_service(shared, *service, None)
                    }
                    Ok(CredentialRuntimeOpen::Uninitialized) => {
                        shared.cache_open_state(
                            CredentialRuntimeLifecycle::Uninitialized,
                            CredentialBackendAvailability::Available,
                            None,
                        );
                        Err(content_free_error(
                            CredentialErrorCode::MigrationRequired,
                            CredentialSafeRecoveryAction::InitializeStore,
                            None,
                        ))
                    }
                    Ok(CredentialRuntimeOpen::RecoveryRequired) => {
                        shared.cache_open_state(
                            CredentialRuntimeLifecycle::RecoveryRequired,
                            CredentialBackendAvailability::RecoveryRequired,
                            None,
                        );
                        Err(content_free_error(
                            CredentialErrorCode::RecoveryRequired,
                            CredentialSafeRecoveryAction::Reconcile,
                            None,
                        ))
                    }
                    Err(failure) => Err(open_failure(shared, before, failure, None)),
                }
            }
            Ok(CredentialRuntimeOpen::RecoveryRequired) => {
                shared.cache_open_state(
                    CredentialRuntimeLifecycle::RecoveryRequired,
                    CredentialBackendAvailability::RecoveryRequired,
                    None,
                );
                Err(content_free_error(
                    CredentialErrorCode::RecoveryRequired,
                    CredentialSafeRecoveryAction::Reconcile,
                    None,
                ))
            }
            Err(failure) => Err(open_failure(shared, before, failure, None)),
        }
    }

    /// Adopts `service` unless it is bound to another authority than the
    /// one this runtime first adopted, or decides on a journal older than
    /// the highest epoch the runtime observed. Either refusal is store-wide
    /// and recovery-required, leaves the runtime closed, and is reached the
    /// same way through every reopen: ordinary, diagnosis or repair. A
    /// reopen past the event cursor emits one `ExternallyCommitted` for the
    /// commits other processes made while the runtime was closed.
    fn adopt_service(
        &mut self,
        shared: &RuntimeShared,
        service: CredentialService,
        set_id: Option<&CredentialSetId>,
    ) -> Result<(), CredentialError> {
        let snapshot = service.snapshot_status();
        if let Some(floor) = &self.floor
            && (service.authority_instance() != floor.authority
                || snapshot.global_epoch < floor.epoch)
        {
            let error = content_free_error(
                CredentialErrorCode::RecoveryRequired,
                CredentialSafeRecoveryAction::Reconcile,
                set_id.cloned(),
            );
            shared.cache_open_state(
                CredentialRuntimeLifecycle::RecoveryRequired,
                CredentialBackendAvailability::RecoveryRequired,
                set_id,
            );
            shared.remember_closed_error(error.clone());
            return Err(error);
        }
        let epoch = snapshot.global_epoch;
        let reopened_past_cursor = self.floor.is_some() && epoch > self.event_cursor;
        self.floor = Some(AuthorityFloor {
            authority: service.authority_instance().to_owned(),
            epoch,
        });
        self.event_cursor = epoch;
        shared.cache_service_while_admitted(snapshot);
        self.service = Some(service);
        if reopened_past_cursor {
            self.event_sink
                .emit(CredentialRuntimeEvent::ExternallyCommitted {
                    through_epoch: epoch,
                })
                .map_err(|_| runtime_stalled_error(None))?;
        }
        Ok(())
    }

    fn ensure_ready(
        &mut self,
        shared: &RuntimeShared,
        set_id: Option<&CredentialSetId>,
    ) -> Result<(), CredentialError> {
        if self.service.is_some() {
            return Ok(());
        }
        if let Some(error) = shared.cached_closed_error(set_id, false) {
            return Err(error);
        }
        let before = shared.status_snapshot();
        shared.mark_opening(set_id);
        match self.backend.open(Arc::clone(&self.token_source)) {
            Ok(CredentialRuntimeOpen::Ready(service)) => {
                self.adopt_service(shared, *service, set_id)
            }
            Ok(CredentialRuntimeOpen::Uninitialized) => {
                shared.cache_open_state(
                    CredentialRuntimeLifecycle::Uninitialized,
                    CredentialBackendAvailability::Available,
                    set_id,
                );
                Err(content_free_error(
                    CredentialErrorCode::MigrationRequired,
                    CredentialSafeRecoveryAction::InitializeStore,
                    set_id.cloned(),
                ))
            }
            Ok(CredentialRuntimeOpen::RecoveryRequired) => {
                shared.cache_open_state(
                    CredentialRuntimeLifecycle::RecoveryRequired,
                    CredentialBackendAvailability::RecoveryRequired,
                    set_id,
                );
                Err(content_free_error(
                    CredentialErrorCode::RecoveryRequired,
                    CredentialSafeRecoveryAction::Reconcile,
                    set_id.cloned(),
                ))
            }
            Err(failure) => Err(open_failure(shared, before, failure, set_id)),
        }
    }

    fn reconcile_service(&mut self, shared: &RuntimeShared) -> Result<(), CredentialError> {
        let service = self
            .service
            .as_ref()
            .expect("reconciliation requires ready credential service");
        let snapshot = service.snapshot_status();
        if let Some(floor) = &mut self.floor {
            floor.epoch = floor.epoch.max(snapshot.global_epoch);
        }
        // Every epoch since the cursor must be this service's own event, in
        // order, or a commit by another process that the service observed in
        // the authority journal. Anything else is a lost event.
        let Some((latest_epoch, changes)) = service.accounted_changes_since(self.event_cursor)
        else {
            return Err(runtime_stalled_error(None));
        };
        if latest_epoch != snapshot.global_epoch {
            return Err(runtime_stalled_error(None));
        }
        shared.cache_service_while_admitted(snapshot);
        for change in changes {
            let event = match change {
                AccountedChange::Local(event) => CredentialRuntimeEvent::Committed(event),
                AccountedChange::Observed { through_epoch } => {
                    CredentialRuntimeEvent::ExternallyCommitted { through_epoch }
                }
            };
            self.event_sink
                .emit(event)
                .map_err(|_| runtime_stalled_error(None))?;
        }
        self.event_cursor = latest_epoch;
        Ok(())
    }
}

fn runtime_worker_loop(
    receiver: mpsc::Receiver<RuntimeRequest>,
    shared: Weak<RuntimeShared>,
    backend: Box<dyn CredentialRuntimeBackend>,
    event_sink: Arc<dyn CredentialRuntimeEventSink>,
    token_source: Arc<dyn CredentialTokenSource>,
) {
    let mut worker = RuntimeWorker {
        backend,
        event_sink,
        token_source,
        service: None,
        event_cursor: 0,
        floor: None,
    };
    while let Ok(request) = receiver.recv() {
        let Some(shared) = shared.upgrade() else {
            break;
        };
        // The payload, and any panic from its destructor, is disposed of inside
        // the redaction scope, so the worker survives and keeps serving.
        let panicked = catch_redacted_panic(RedactedPanicOp::CredentialBoundary, || {
            worker.handle(request, &shared)
        })
        .is_err();
        if panicked {
            shared.terminal_stall(None);
        }
    }
}

fn pre_authority_service_status(backend_kind: CredentialBackendKind) -> CredentialServiceStatus {
    let mut status = AuthorityJournal::new(backend_kind).snapshot(idle_worker());
    for set in &mut status.sets {
        set.record_state = CredentialSetRecordState::Unknown;
    }
    status
}

fn idle_worker() -> CredentialWorkerStatus {
    CredentialWorkerStatus {
        state: CredentialWorkerState::Idle,
        operation_id: None,
        set_id: None,
    }
}

fn operation_in_progress_error(set_id: Option<CredentialSetId>) -> CredentialError {
    content_free_error(
        CredentialErrorCode::OperationInProgress,
        CredentialSafeRecoveryAction::Retry,
        set_id,
    )
}

fn runtime_stalled_error(set_id: Option<CredentialSetId>) -> CredentialError {
    content_free_error(
        CredentialErrorCode::StalledWorker,
        CredentialSafeRecoveryAction::RestartApplication,
        set_id,
    )
}

fn internal_runtime_error(set_id: Option<CredentialSetId>) -> CredentialError {
    content_free_error(
        CredentialErrorCode::Internal,
        CredentialSafeRecoveryAction::Retry,
        set_id,
    )
}

fn closed_service_projection(
    code: CredentialErrorCode,
) -> Option<(CredentialRuntimeLifecycle, CredentialBackendAvailability)> {
    match code {
        CredentialErrorCode::Locked => Some((
            CredentialRuntimeLifecycle::Unavailable,
            CredentialBackendAvailability::Locked,
        )),
        CredentialErrorCode::AccessDenied | CredentialErrorCode::PermissionHardeningFailed => {
            Some((
                CredentialRuntimeLifecycle::Unavailable,
                CredentialBackendAvailability::AccessDenied,
            ))
        }
        CredentialErrorCode::StoreUnavailable => Some((
            CredentialRuntimeLifecycle::Unavailable,
            CredentialBackendAvailability::Unavailable,
        )),
        CredentialErrorCode::StoreUnsupported => Some((
            CredentialRuntimeLifecycle::Unavailable,
            CredentialBackendAvailability::Unsupported,
        )),
        CredentialErrorCode::RecoveryRequired
        | CredentialErrorCode::CorruptRecord
        | CredentialErrorCode::UnsupportedSchema
        | CredentialErrorCode::AmbiguousMatch => Some((
            CredentialRuntimeLifecycle::RecoveryRequired,
            CredentialBackendAvailability::RecoveryRequired,
        )),
        _ => None,
    }
}

/// The public error of a failed open, and the state it leaves. Contention
/// refuses an open before any effect (another program holding the journal
/// without sharing it, another process holding the lock) and changes
/// nothing, so the runtime keeps the status it had before the attempt,
/// closed or not, and the refusal is a retryable `operation_in_progress` for
/// this request alone. Every other failure closes the runtime.
fn open_failure(
    shared: &RuntimeShared,
    before: CredentialRuntimeStatus,
    failure: CredentialStoreFailure,
    set_id: Option<&CredentialSetId>,
) -> CredentialError {
    if failure == CredentialStoreFailure::OperationInProgress {
        shared.restore_status(before);
    } else {
        cache_open_failure(shared, failure, set_id);
    }
    failure.into_public(set_id.cloned())
}

fn cache_open_failure(
    shared: &RuntimeShared,
    failure: CredentialStoreFailure,
    set_id: Option<&CredentialSetId>,
) {
    let public_error = failure.into_public(set_id.cloned());
    let (lifecycle, availability) = match failure {
        CredentialStoreFailure::Locked => (
            CredentialRuntimeLifecycle::Unavailable,
            CredentialBackendAvailability::Locked,
        ),
        CredentialStoreFailure::AccessDenied => (
            CredentialRuntimeLifecycle::Unavailable,
            CredentialBackendAvailability::AccessDenied,
        ),
        CredentialStoreFailure::Unsupported => (
            CredentialRuntimeLifecycle::Unavailable,
            CredentialBackendAvailability::Unsupported,
        ),
        CredentialStoreFailure::StalledWorker | CredentialStoreFailure::CommitUnknown => (
            CredentialRuntimeLifecycle::Stalled,
            CredentialBackendAvailability::RecoveryRequired,
        ),
        CredentialStoreFailure::CorruptRecord
        | CredentialStoreFailure::UnsupportedSchema
        | CredentialStoreFailure::AmbiguousMatch => (
            CredentialRuntimeLifecycle::RecoveryRequired,
            CredentialBackendAvailability::RecoveryRequired,
        ),
        _ => (
            CredentialRuntimeLifecycle::Unavailable,
            CredentialBackendAvailability::Unavailable,
        ),
    };
    shared.cache_open_state(lifecycle, availability, set_id);
    shared.remember_closed_error(public_error);
}

#[cfg(test)]
mod tests {
    use super::{
        AdmissionState, CredentialEventSinkFailure, CredentialReplaceDraft, CredentialRuntime,
        CredentialRuntimeBackend, CredentialRuntimeEvent, CredentialRuntimeEventSink,
        CredentialRuntimeLifecycle, CredentialRuntimeOpen, CredentialRuntimeRecovery,
        RuntimeReleaseBarrier, SecureUuidCredentialTokenSource,
    };
    use crate::credentials::domain::{
        AuthorityJournal, CredentialMutationKind, CredentialStoreFailure, EncodedCredentialRecord,
        PendingCredentialIntent, StoredSecretBundle,
    };
    use crate::credentials::fake::{
        FAKE_AUTHORITY, FakeCredentialStore, FakeSettingsActivationPort, FakeSettingsCall,
        FakeStoreCall,
    };
    use crate::credentials::service::{
        AuthoritativeActiveRead, CredentialChangeEvent, CredentialEntryStore,
        CredentialMutationSession, CredentialResolution, CredentialService, CredentialTokenSource,
        CredentialUseRequest, DeleteCredentialSet, ObservedActivation, PrepareCredentialActivation,
        StoreOwnershipRepair, UntrackedRecordOutcome, UntrackedRecordRepair,
    };
    use crate::credentials::test_support::DeterministicTokenSource;
    use audio_graph_ipc_contract::credential_contract::{
        AuthMethodId, BuiltInCredentialSetId, CredentialAudience, CredentialBackendAvailability,
        CredentialBackendKind, CredentialError, CredentialErrorCode, CredentialIdempotencyToken,
        CredentialOperationId, CredentialPurpose, CredentialRevision, CredentialSetId,
        CredentialSetRecordState, CredentialSetRecoveryState, CredentialWorkerState,
        SecureTransportScheme,
    };
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
    use std::time::Duration;
    use uuid::Uuid;
    use zeroize::Zeroizing;

    /// How a scripted commit panics.
    enum CommitPanic {
        Message(String),
        /// An opaque payload whose destructor panics with the canary.
        DestructorPayload(String),
    }

    struct DestructorPanic(String);

    impl Drop for DestructorPanic {
        fn drop(&mut self) {
            panic!("{}", self.0)
        }
    }

    struct DelayedCommitControl {
        panic_on_commit: Option<CommitPanic>,
        block_next_commit: AtomicBool,
        entered: Mutex<bool>,
        entered_cv: Condvar,
        released: Mutex<bool>,
        released_cv: Condvar,
    }

    impl DelayedCommitControl {
        fn new() -> Self {
            Self {
                panic_on_commit: None,
                block_next_commit: AtomicBool::new(true),
                entered: Mutex::new(false),
                entered_cv: Condvar::new(),
                released: Mutex::new(false),
                released_cv: Condvar::new(),
            }
        }

        fn wait_until_entered(&self, timeout: Duration) -> bool {
            let entered = self
                .entered
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let (entered, _) = self
                .entered_cv
                .wait_timeout_while(entered, timeout, |entered| !*entered)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *entered
        }

        fn release(&self) {
            *self
                .released
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
            self.released_cv.notify_all();
        }

        fn block_commit_if_requested(&self) {
            match &self.panic_on_commit {
                Some(CommitPanic::Message(canary)) => panic!("{canary}"),
                Some(CommitPanic::DestructorPayload(canary)) => {
                    std::panic::panic_any(DestructorPanic(canary.clone()))
                }
                None => {}
            }
            if !self.block_next_commit.swap(false, Ordering::AcqRel) {
                return;
            }
            *self
                .entered
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
            self.entered_cv.notify_all();
            let released = self
                .released
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            drop(
                self.released_cv
                    .wait_while(released, |released| !*released)
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
        }
    }

    struct DelayedCredentialStore {
        state: Mutex<DelayedCredentialState>,
        control: Arc<DelayedCommitControl>,
        begin_mutations: AtomicUsize,
    }

    struct DelayedCredentialState {
        journal: AuthorityJournal,
        active: Vec<(CredentialSetId, Zeroizing<Vec<u8>>)>,
        staging: Vec<(CredentialOperationId, CredentialSetId, Zeroizing<Vec<u8>>)>,
    }

    impl DelayedCredentialStore {
        fn new(journal: AuthorityJournal, control: Arc<DelayedCommitControl>) -> Self {
            Self {
                state: Mutex::new(DelayedCredentialState {
                    journal,
                    active: Vec::new(),
                    staging: Vec::new(),
                }),
                control,
                begin_mutations: AtomicUsize::new(0),
            }
        }

        fn begin_mutation_count(&self) -> usize {
            self.begin_mutations.load(Ordering::SeqCst)
        }
    }

    impl CredentialEntryStore for DelayedCredentialStore {
        fn read_active(
            &self,
            set_id: &CredentialSetId,
            may_read: &dyn Fn(&AuthorityJournal) -> bool,
        ) -> Result<AuthoritativeActiveRead, CredentialStoreFailure> {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let journal = state.journal.clone();
            let record = if may_read(&journal) {
                state
                    .active
                    .iter()
                    .find(|(candidate, _)| candidate == set_id)
                    .map(|(_, bytes)| {
                        EncodedCredentialRecord::from_boundary_bytes(bytes.as_slice().to_vec())
                    })
            } else {
                None
            };
            Ok(AuthoritativeActiveRead { journal, record })
        }

        fn begin_mutation(
            &self,
            _operation_id: &CredentialOperationId,
            _set_id: &CredentialSetId,
        ) -> Result<Box<dyn CredentialMutationSession + '_>, CredentialStoreFailure> {
            self.begin_mutations.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(DelayedMutationSession {
                state: self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
                control: Arc::clone(&self.control),
            }))
        }

        fn repair_untracked_records(
            &self,
            _observed: &[ObservedActivation],
            _admit: &dyn Fn(&AuthorityJournal) -> bool,
        ) -> Result<Option<Vec<UntrackedRecordRepair>>, CredentialStoreFailure> {
            unreachable!("no runtime test repairs through the delayed store")
        }

        fn authority_instance(&self) -> &str {
            FAKE_AUTHORITY
        }
    }

    struct DelayedMutationSession<'a> {
        state: MutexGuard<'a, DelayedCredentialState>,
        control: Arc<DelayedCommitControl>,
    }

    impl CredentialMutationSession for DelayedMutationSession<'_> {
        fn load_journal(&mut self) -> Result<AuthorityJournal, CredentialStoreFailure> {
            Ok(self.state.journal.clone())
        }

        fn read_active(
            &mut self,
            set_id: &CredentialSetId,
        ) -> Result<Option<EncodedCredentialRecord>, CredentialStoreFailure> {
            Ok(self
                .state
                .active
                .iter()
                .find(|(candidate, _)| candidate == set_id)
                .map(|(_, bytes)| {
                    EncodedCredentialRecord::from_boundary_bytes(bytes.as_slice().to_vec())
                }))
        }

        fn persist_intent(
            &mut self,
            journal: &AuthorityJournal,
        ) -> Result<(), CredentialStoreFailure> {
            self.state.journal = journal.clone();
            Ok(())
        }

        fn replace_active(
            &mut self,
            set_id: &CredentialSetId,
            record: EncodedCredentialRecord,
        ) -> Result<(), CredentialStoreFailure> {
            if let Some((_, bytes)) = self
                .state
                .active
                .iter_mut()
                .find(|(candidate, _)| candidate == set_id)
            {
                *bytes = Zeroizing::new(record.as_bytes().to_vec());
            } else {
                self.state
                    .active
                    .push((set_id.clone(), Zeroizing::new(record.as_bytes().to_vec())));
            }
            Ok(())
        }

        fn readback_active(
            &mut self,
            set_id: &CredentialSetId,
        ) -> Result<Option<EncodedCredentialRecord>, CredentialStoreFailure> {
            self.read_active(set_id)
        }

        fn write_staging(
            &mut self,
            operation_id: &CredentialOperationId,
            set_id: &CredentialSetId,
            record: EncodedCredentialRecord,
        ) -> Result<(), CredentialStoreFailure> {
            self.state.staging.push((
                operation_id.clone(),
                set_id.clone(),
                Zeroizing::new(record.as_bytes().to_vec()),
            ));
            Ok(())
        }

        fn read_staging(
            &mut self,
            operation_id: &CredentialOperationId,
            set_id: &CredentialSetId,
        ) -> Result<Option<EncodedCredentialRecord>, CredentialStoreFailure> {
            Ok(self
                .state
                .staging
                .iter()
                .find(|(operation, candidate, _)| operation == operation_id && candidate == set_id)
                .map(|(_, _, bytes)| {
                    EncodedCredentialRecord::from_boundary_bytes(bytes.as_slice().to_vec())
                }))
        }

        fn delete_staging(
            &mut self,
            operation_id: &CredentialOperationId,
            set_id: &CredentialSetId,
        ) -> Result<(), CredentialStoreFailure> {
            self.state.staging.retain(|(operation, candidate, _)| {
                operation != operation_id || candidate != set_id
            });
            Ok(())
        }

        fn commit_journal(
            &mut self,
            journal: &AuthorityJournal,
        ) -> Result<(), CredentialStoreFailure> {
            self.control.block_commit_if_requested();
            self.state.journal = journal.clone();
            Ok(())
        }
    }

    struct ReadyBackend {
        store: Arc<DelayedCredentialStore>,
        initial_journal: AuthorityJournal,
        open_calls: Arc<AtomicUsize>,
    }

    impl CredentialRuntimeBackend for ReadyBackend {
        fn open(
            &mut self,
            token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            self.open_calls.fetch_add(1, Ordering::SeqCst);
            Ok(CredentialRuntimeOpen::Ready(Box::new(
                CredentialService::new(
                    self.store.clone(),
                    self.initial_journal.clone(),
                    token_source,
                ),
            )))
        }

        fn initialize(
            &mut self,
            _token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            Err(CredentialStoreFailure::RevisionConflict)
        }

        fn diagnose_or_unlock(
            &mut self,
        ) -> Result<CredentialRuntimeRecovery, CredentialStoreFailure> {
            Ok(CredentialRuntimeRecovery::RecoveryRequired)
        }

        fn repair_ownership(&mut self) -> Result<StoreOwnershipRepair, CredentialStoreFailure> {
            Ok(StoreOwnershipRepair::Unchanged)
        }
    }

    struct OpeningControl {
        entered: Mutex<bool>,
        entered_cv: Condvar,
        released: Mutex<bool>,
        released_cv: Condvar,
    }

    impl OpeningControl {
        fn new() -> Self {
            Self {
                entered: Mutex::new(false),
                entered_cv: Condvar::new(),
                released: Mutex::new(false),
                released_cv: Condvar::new(),
            }
        }

        fn enter_and_wait(&self) {
            *self
                .entered
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
            self.entered_cv.notify_all();
            let released = self
                .released
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            drop(
                self.released_cv
                    .wait_while(released, |released| !*released)
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
        }

        fn wait_until_entered(&self, timeout: Duration) -> bool {
            let entered = self
                .entered
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let (entered, _) = self
                .entered_cv
                .wait_timeout_while(entered, timeout, |entered| !*entered)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *entered
        }

        fn release(&self) {
            *self
                .released
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
            self.released_cv.notify_all();
        }
    }

    struct InitiallyUninitializedBackend {
        control: Arc<OpeningControl>,
        journal: AuthorityJournal,
        store: Arc<FakeCredentialStore>,
        open_calls: Arc<AtomicUsize>,
        initialize_calls: Arc<AtomicUsize>,
        worker_names: Arc<Mutex<Vec<String>>>,
    }

    impl InitiallyUninitializedBackend {
        fn record_worker_name(&self) {
            self.worker_names
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(
                    std::thread::current()
                        .name()
                        .unwrap_or("unnamed")
                        .to_owned(),
                );
        }
    }

    impl CredentialRuntimeBackend for InitiallyUninitializedBackend {
        fn open(
            &mut self,
            _token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            self.record_worker_name();
            self.open_calls.fetch_add(1, Ordering::SeqCst);
            self.control.enter_and_wait();
            Ok(CredentialRuntimeOpen::Uninitialized)
        }

        fn initialize(
            &mut self,
            token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            self.record_worker_name();
            self.initialize_calls.fetch_add(1, Ordering::SeqCst);
            Ok(CredentialRuntimeOpen::Ready(Box::new(
                CredentialService::new(self.store.clone(), self.journal.clone(), token_source),
            )))
        }

        fn diagnose_or_unlock(
            &mut self,
        ) -> Result<CredentialRuntimeRecovery, CredentialStoreFailure> {
            Ok(CredentialRuntimeRecovery::RecoveryRequired)
        }

        fn repair_ownership(&mut self) -> Result<StoreOwnershipRepair, CredentialStoreFailure> {
            Ok(StoreOwnershipRepair::Unchanged)
        }
    }

    struct LockedThenRecoveredBackend {
        journal: AuthorityJournal,
        store: Arc<FakeCredentialStore>,
        open_calls: Arc<AtomicUsize>,
        recovery_calls: Arc<AtomicUsize>,
    }

    impl CredentialRuntimeBackend for LockedThenRecoveredBackend {
        fn open(
            &mut self,
            token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            let call = self.open_calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                return Err(CredentialStoreFailure::Locked);
            }
            Ok(CredentialRuntimeOpen::Ready(Box::new(
                CredentialService::new(self.store.clone(), self.journal.clone(), token_source),
            )))
        }

        fn initialize(
            &mut self,
            _token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            Err(CredentialStoreFailure::RevisionConflict)
        }

        fn diagnose_or_unlock(
            &mut self,
        ) -> Result<CredentialRuntimeRecovery, CredentialStoreFailure> {
            self.recovery_calls.fetch_add(1, Ordering::SeqCst);
            Ok(CredentialRuntimeRecovery::Ready)
        }

        fn repair_ownership(&mut self) -> Result<StoreOwnershipRepair, CredentialStoreFailure> {
            Ok(StoreOwnershipRepair::Unchanged)
        }
    }

    struct AlwaysReadyBackend {
        journal: AuthorityJournal,
        store: Arc<FakeCredentialStore>,
    }

    impl CredentialRuntimeBackend for AlwaysReadyBackend {
        fn open(
            &mut self,
            token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            Ok(CredentialRuntimeOpen::Ready(Box::new(
                CredentialService::new(self.store.clone(), self.journal.clone(), token_source),
            )))
        }

        fn initialize(
            &mut self,
            _token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            Err(CredentialStoreFailure::RevisionConflict)
        }

        fn diagnose_or_unlock(
            &mut self,
        ) -> Result<CredentialRuntimeRecovery, CredentialStoreFailure> {
            Ok(CredentialRuntimeRecovery::Ready)
        }

        fn repair_ownership(&mut self) -> Result<StoreOwnershipRepair, CredentialStoreFailure> {
            Ok(StoreOwnershipRepair::Unchanged)
        }
    }

    struct CountingReadyBackend {
        journal: AuthorityJournal,
        store: Arc<FakeCredentialStore>,
        open_calls: Arc<AtomicUsize>,
        recovery_calls: Arc<AtomicUsize>,
    }

    impl CredentialRuntimeBackend for CountingReadyBackend {
        fn open(
            &mut self,
            token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            self.open_calls.fetch_add(1, Ordering::SeqCst);
            Ok(CredentialRuntimeOpen::Ready(Box::new(
                CredentialService::new(self.store.clone(), self.journal.clone(), token_source),
            )))
        }

        fn initialize(
            &mut self,
            _token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            Err(CredentialStoreFailure::RevisionConflict)
        }

        fn diagnose_or_unlock(
            &mut self,
        ) -> Result<CredentialRuntimeRecovery, CredentialStoreFailure> {
            self.recovery_calls.fetch_add(1, Ordering::SeqCst);
            Ok(CredentialRuntimeRecovery::Ready)
        }

        fn repair_ownership(&mut self) -> Result<StoreOwnershipRepair, CredentialStoreFailure> {
            Ok(StoreOwnershipRepair::Unchanged)
        }
    }

    struct RecordingEventSink {
        sender: Mutex<mpsc::Sender<CredentialRuntimeEvent>>,
        emitted: AtomicUsize,
    }

    impl CredentialRuntimeEventSink for RecordingEventSink {
        fn emit(&self, event: CredentialRuntimeEvent) -> Result<(), CredentialEventSinkFailure> {
            self.emitted.fetch_add(1, Ordering::SeqCst);
            self.sender
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .send(event)
                .map_err(|_| CredentialEventSinkFailure)
        }
    }

    /// The change event of a local commit.
    fn committed(event: CredentialRuntimeEvent) -> CredentialChangeEvent {
        match event {
            CredentialRuntimeEvent::Committed(event) => event,
            other => panic!("expected a local commit event, got {other:?}"),
        }
    }

    struct RejectingEventSink {
        emitted: Arc<AtomicUsize>,
    }

    impl CredentialRuntimeEventSink for RejectingEventSink {
        fn emit(&self, _event: CredentialRuntimeEvent) -> Result<(), CredentialEventSinkFailure> {
            self.emitted.fetch_add(1, Ordering::SeqCst);
            Err(CredentialEventSinkFailure)
        }
    }

    #[derive(Clone, Copy)]
    enum FixedOpenOutcome {
        Uninitialized,
        RecoveryRequired,
        Failure(CredentialStoreFailure),
    }

    struct FixedOpenBackend {
        outcome: FixedOpenOutcome,
    }

    impl CredentialRuntimeBackend for FixedOpenBackend {
        fn open(
            &mut self,
            _token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            match self.outcome {
                FixedOpenOutcome::Uninitialized => Ok(CredentialRuntimeOpen::Uninitialized),
                FixedOpenOutcome::RecoveryRequired => Ok(CredentialRuntimeOpen::RecoveryRequired),
                FixedOpenOutcome::Failure(failure) => Err(failure),
            }
        }

        fn initialize(
            &mut self,
            _token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            Ok(CredentialRuntimeOpen::Uninitialized)
        }

        fn diagnose_or_unlock(
            &mut self,
        ) -> Result<CredentialRuntimeRecovery, CredentialStoreFailure> {
            Ok(CredentialRuntimeRecovery::RecoveryRequired)
        }

        fn repair_ownership(&mut self) -> Result<StoreOwnershipRepair, CredentialStoreFailure> {
            Ok(StoreOwnershipRepair::Unchanged)
        }
    }

    fn idempotency(value: &str) -> CredentialIdempotencyToken {
        CredentialIdempotencyToken::parse(value).expect("canonical idempotency token")
    }

    fn api_key_draft(
        token: &str,
        expected_revision: Option<CredentialRevision>,
    ) -> CredentialReplaceDraft {
        CredentialReplaceDraft::api_key(
            CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
            AuthMethodId::ApiKey,
            "runtime-secret-canary".to_owned(),
            expected_revision,
            idempotency(token),
        )
    }

    fn deepgram_use_request() -> CredentialUseRequest {
        CredentialUseRequest {
            set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
            consumer_id: "asr.deepgram",
            auth_method_id: AuthMethodId::ApiKey,
            purpose: CredentialPurpose::Asr,
            audience: CredentialAudience::SecureNetworkOrigin {
                scheme: SecureTransportScheme::Wss,
                canonical_host: "api.deepgram.com".to_owned(),
                effective_port: 443,
            },
        }
    }

    const PANIC_CANARY_ENV: &str = "AUDIOGRAPH_TEST_RUNTIME_PANIC_CANARY";
    const PANIC_KIND_ENV: &str = "AUDIOGRAPH_TEST_RUNTIME_PANIC_KIND";
    const REDACTED_BOUNDARY_REPORT: &str =
        "AudioGraph crash report\n\nPayload:\n[redacted panic payload: credential.boundary]\n";

    #[tokio::test]
    #[ignore = "invoked in isolation by the store panic hook-time tests"]
    async fn store_panic_child() {
        let Ok(canary) = std::env::var(PANIC_CANARY_ENV) else {
            return;
        };
        let panic = match std::env::var(PANIC_KIND_ENV).as_deref() {
            Ok("destructor") => CommitPanic::DestructorPayload(canary),
            _ => CommitPanic::Message(canary),
        };
        crate::crash_handler::install();
        let initial_journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(DelayedCredentialStore::new(
            initial_journal.clone(),
            Arc::new(DelayedCommitControl {
                panic_on_commit: Some(panic),
                ..DelayedCommitControl::new()
            }),
        ));
        let worker_held_store = Arc::clone(&store);
        let (event_tx, event_rx) = mpsc::channel();
        let runtime = CredentialRuntime::dormant(CredentialBackendKind::InMemory);
        runtime
            .configure(
                Box::new(ReadyBackend {
                    store,
                    initial_journal,
                    open_calls: Arc::new(AtomicUsize::new(0)),
                }),
                Arc::new(RecordingEventSink {
                    sender: Mutex::new(event_tx),
                    emitted: AtomicUsize::new(0),
                }),
            )
            .unwrap();
        let error = runtime
            .replace_set(
                api_key_draft("00000000-0000-0000-0000-000000000199", None),
                Duration::from_secs(2),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, CredentialErrorCode::StalledWorker);
        assert_eq!(
            runtime.status().lifecycle,
            CredentialRuntimeLifecycle::Stalled
        );
        assert!(event_rx.try_recv().is_err());
        // The worker thread owns the backend, which holds the store. Had a
        // panic escaped the dispatch catch, that thread would have unwound
        // and released them.
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            Arc::strong_count(&worker_held_store) > 1,
            "credential worker thread ended"
        );
    }

    /// Runs `store_panic_child` with the real crash hook and returns its
    /// sorted crash reports.
    fn store_panic_reports(kind: &str) -> Vec<String> {
        let nonce = Uuid::new_v4();
        let root = crate::storage_roots::test_root::process_root()
            .join(format!("audiograph-runtime-panic-{nonce}"));
        let canary = format!("private store payload {nonce}");
        let output = crate::storage_roots::test_root::child_command(&root)
            .args([
                "--exact",
                "credentials::runtime::tests::store_panic_child",
                "--ignored",
                "--nocapture",
            ])
            .env(crate::user_data::DATA_DIR_ENV, &root)
            .env(PANIC_CANARY_ENV, &canary)
            .env(PANIC_KIND_ENV, kind)
            .env("RUST_BACKTRACE", "0")
            .output()
            .unwrap();
        let mut reports: Vec<_> = std::fs::read_dir(root.join("crashes"))
            .unwrap()
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect();
        std::fs::remove_dir_all(root).unwrap();
        reports.sort();

        assert!(output.status.success(), "child status {}", output.status);
        assert!(!String::from_utf8_lossy(&output.stdout).contains(&canary));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(&canary));
        reports
    }

    #[test]
    fn store_panic_is_redacted_at_hook_time() {
        assert_eq!(store_panic_reports("message"), [REDACTED_BOUNDARY_REPORT]);
    }

    /// The destructor of the caught payload panics again. Both panics are
    /// reported as the closed marker, and the worker thread survives.
    #[test]
    fn panicking_payload_destructor_is_redacted_and_the_worker_survives() {
        assert_eq!(
            store_panic_reports("destructor"),
            [REDACTED_BOUNDARY_REPORT, REDACTED_BOUNDARY_REPORT]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn timed_out_replace_remains_admitted_until_late_commit_and_emits_once() {
        let initial_journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let control = Arc::new(DelayedCommitControl::new());
        let store = Arc::new(DelayedCredentialStore::new(
            initial_journal.clone(),
            Arc::clone(&control),
        ));
        let open_calls = Arc::new(AtomicUsize::new(0));
        let (event_tx, event_rx) = mpsc::channel();
        let event_sink = Arc::new(RecordingEventSink {
            sender: Mutex::new(event_tx),
            emitted: AtomicUsize::new(0),
        });
        let runtime = Arc::new(CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        ));
        runtime
            .configure(
                Box::new(ReadyBackend {
                    store: Arc::clone(&store),
                    initial_journal,
                    open_calls: Arc::clone(&open_calls),
                }),
                event_sink.clone(),
            )
            .expect("configure zero-I/O runtime");

        let first_runtime = Arc::clone(&runtime);
        let first = tokio::spawn(async move {
            first_runtime
                .replace_set(
                    api_key_draft("00000000-0000-0000-0000-000000000101", None),
                    Duration::from_millis(100),
                )
                .await
        });
        let entered_control = Arc::clone(&control);
        let entered = tokio::task::spawn_blocking(move || {
            entered_control.wait_until_entered(Duration::from_secs(2))
        })
        .await
        .expect("join commit-entry waiter");
        assert!(entered, "first replace reaches the delayed native commit");

        let timed_out = first
            .await
            .expect("join first replace")
            .expect_err("caller deadline expires while native commit stays live");
        assert_eq!(timed_out.code, CredentialErrorCode::OperationInProgress);
        let stalled = runtime.status();
        assert_eq!(stalled.lifecycle, CredentialRuntimeLifecycle::Stalled);
        assert_eq!(stalled.service.worker.state, CredentialWorkerState::Stalled);

        let begin_count = store.begin_mutation_count();
        let overtaking = runtime
            .replace_set(
                api_key_draft("00000000-0000-0000-0000-000000000102", None),
                Duration::from_secs(1),
            )
            .await
            .expect_err("second replace cannot overtake the live timed-out call");
        assert_eq!(overtaking.code, CredentialErrorCode::OperationInProgress);
        assert_eq!(store.begin_mutation_count(), begin_count);

        control.release();
        let late_event = committed(
            event_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("late committed change is emitted"),
        );
        assert_eq!(late_event.global_epoch, 1);
        assert!(!format!("{late_event:?}").contains("runtime-secret-canary"));
        assert_eq!(
            late_event.receipt.idempotency_token,
            idempotency("00000000-0000-0000-0000-000000000101")
        );
        assert_eq!(event_sink.emitted.load(Ordering::SeqCst), 1);
        assert!(
            event_rx.try_recv().is_err(),
            "late commit emits exactly once"
        );

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let status = runtime.status();
                if status.lifecycle == CredentialRuntimeLifecycle::Ready
                    && status.service.global_epoch == 1
                    && status.service.worker.state == CredentialWorkerState::Idle
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("late finalizer advances the cache and releases admission");

        let third = runtime
            .replace_set(
                api_key_draft(
                    "00000000-0000-0000-0000-000000000103",
                    late_event.receipt.new_revision,
                ),
                Duration::from_secs(2),
            )
            .await
            .expect("new replace is admitted only after late finalization");
        assert_eq!(
            third.idempotency_token,
            idempotency("00000000-0000-0000-0000-000000000103")
        );
        let third_event = committed(
            event_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("third committed change event"),
        );
        assert_eq!(third_event.global_epoch, 2);
        assert_eq!(event_sink.emitted.load(Ordering::SeqCst), 2);
        assert_eq!(open_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn timeout_losing_the_release_mutex_race_cannot_publish_a_stale_stall() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let (event_tx, event_rx) = mpsc::channel();
        let runtime = Arc::new(CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        ));
        runtime
            .configure(
                Box::new(AlwaysReadyBackend { journal, store }),
                Arc::new(RecordingEventSink {
                    sender: Mutex::new(event_tx),
                    emitted: AtomicUsize::new(0),
                }),
            )
            .expect("configure runtime");
        let release_barrier = Arc::new(RuntimeReleaseBarrier::new());
        runtime.block_next_release(Arc::clone(&release_barrier));

        let replacing_runtime = Arc::clone(&runtime);
        let replacing = tokio::spawn(async move {
            replacing_runtime
                .replace_set(
                    api_key_draft("00000000-0000-0000-0000-000000000151", None),
                    Duration::from_millis(100),
                )
                .await
        });
        let entered_barrier = Arc::clone(&release_barrier);
        assert!(
            tokio::task::spawn_blocking(move || {
                entered_barrier.wait_until_entered(Duration::from_secs(2))
            })
            .await
            .expect("join release-barrier waiter"),
            "worker reaches release while holding the status mutex"
        );
        let timeout_barrier = Arc::clone(&release_barrier);
        let timeout_attempted = tokio::task::spawn_blocking(move || {
            timeout_barrier.wait_until_timeout_attempted(Duration::from_secs(2))
        })
        .await
        .expect("join timeout-attempt waiter");
        if !timeout_attempted {
            release_barrier.release();
        }
        assert!(
            timeout_attempted,
            "caller deadline reaches the serialized timeout transition"
        );

        release_barrier.release();
        let timeout = replacing
            .await
            .expect("join raced replace")
            .expect_err("caller deadline expires at release boundary");
        assert_eq!(timeout.code, CredentialErrorCode::OperationInProgress);
        let late_event = committed(
            event_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("committed replace event precedes release"),
        );

        let coherent = runtime.status();
        assert_eq!(coherent.lifecycle, CredentialRuntimeLifecycle::Ready);
        assert_eq!(coherent.service.worker.state, CredentialWorkerState::Idle);
        assert_eq!(runtime.shared.admission(), AdmissionState::Idle);

        runtime
            .replace_set(
                api_key_draft(
                    "00000000-0000-0000-0000-000000000152",
                    late_event.receipt.new_revision,
                ),
                Duration::from_secs(1),
            )
            .await
            .expect("next request is admitted after coherent late release");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn initialize_opens_uninitialized_backend_on_named_worker_without_status_io() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let control = Arc::new(OpeningControl::new());
        let open_calls = Arc::new(AtomicUsize::new(0));
        let initialize_calls = Arc::new(AtomicUsize::new(0));
        let worker_names = Arc::new(Mutex::new(Vec::new()));
        let (event_tx, event_rx) = mpsc::channel();
        let event_sink = Arc::new(RecordingEventSink {
            sender: Mutex::new(event_tx),
            emitted: AtomicUsize::new(0),
        });
        let runtime = Arc::new(CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        ));
        runtime
            .configure(
                Box::new(InitiallyUninitializedBackend {
                    control: Arc::clone(&control),
                    journal,
                    store,
                    open_calls: Arc::clone(&open_calls),
                    initialize_calls: Arc::clone(&initialize_calls),
                    worker_names: Arc::clone(&worker_names),
                }),
                event_sink,
            )
            .expect("configure dormant runtime");

        for _ in 0..32 {
            let status = runtime.status();
            assert_eq!(status.lifecycle, CredentialRuntimeLifecycle::Dormant);
            assert_eq!(status.service.worker.state, CredentialWorkerState::Idle);
            assert!(
                status
                    .service
                    .sets
                    .iter()
                    .all(|set| set.record_state == CredentialSetRecordState::Unknown)
            );
        }
        assert_eq!(open_calls.load(Ordering::SeqCst), 0);
        assert_eq!(initialize_calls.load(Ordering::SeqCst), 0);

        let initializing_runtime = Arc::clone(&runtime);
        let initializing = tokio::spawn(async move {
            initializing_runtime
                .initialize(Duration::from_secs(2))
                .await
        });
        let entered_control = Arc::clone(&control);
        assert!(
            tokio::task::spawn_blocking(move || {
                entered_control.wait_until_entered(Duration::from_secs(2))
            })
            .await
            .expect("join opening waiter")
        );
        let opening = runtime.status();
        assert_eq!(opening.lifecycle, CredentialRuntimeLifecycle::Opening);
        assert_eq!(opening.service.worker.state, CredentialWorkerState::Busy);
        control.release();

        let ready = initializing
            .await
            .expect("join initialize")
            .expect("initialize ready credential service");
        assert_eq!(ready.lifecycle, CredentialRuntimeLifecycle::Ready);
        assert_eq!(ready.service.worker.state, CredentialWorkerState::Idle);
        assert_eq!(open_calls.load(Ordering::SeqCst), 1);
        assert_eq!(initialize_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            worker_names
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_slice(),
            ["credential-v2-runtime", "credential-v2-runtime"]
        );
        assert!(event_rx.try_recv().is_err(), "initialize is eventless");
    }

    /// A store-scoped closure (here a locked backend) is left only through
    /// explicit diagnosis: ordinary requests never reopen it, and diagnosis
    /// reopens without an event.
    #[tokio::test]
    async fn explicit_diagnosis_is_the_only_route_back_from_a_store_scoped_closure() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let open_calls = Arc::new(AtomicUsize::new(0));
        let recovery_calls = Arc::new(AtomicUsize::new(0));
        let (event_tx, event_rx) = mpsc::channel();
        let runtime = CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        );
        runtime
            .configure(
                Box::new(LockedThenRecoveredBackend {
                    journal,
                    store,
                    open_calls: Arc::clone(&open_calls),
                    recovery_calls: Arc::clone(&recovery_calls),
                }),
                Arc::new(RecordingEventSink {
                    sender: Mutex::new(event_tx),
                    emitted: AtomicUsize::new(0),
                }),
            )
            .expect("configure runtime");

        let locked = runtime
            .replace_set(
                api_key_draft("00000000-0000-0000-0000-000000000201", None),
                Duration::from_secs(1),
            )
            .await
            .expect_err("ordinary operation cannot unlock a locked backend");
        assert_eq!(locked.code, CredentialErrorCode::Locked);
        let unavailable = runtime.status();
        assert_eq!(
            unavailable.lifecycle,
            CredentialRuntimeLifecycle::Unavailable
        );
        assert_eq!(
            unavailable.service.backend.availability,
            CredentialBackendAvailability::Locked
        );
        assert_eq!(open_calls.load(Ordering::SeqCst), 1);
        assert_eq!(recovery_calls.load(Ordering::SeqCst), 0);

        for _ in 0..16 {
            let _ = runtime.status();
        }
        assert_eq!(open_calls.load(Ordering::SeqCst), 1);
        assert_eq!(recovery_calls.load(Ordering::SeqCst), 0);

        let still_locked = runtime
            .replace_set(
                api_key_draft("00000000-0000-0000-0000-000000000202", None),
                Duration::from_secs(1),
            )
            .await
            .expect_err("ordinary operations cannot reopen a recovery-gated backend");
        assert_eq!(still_locked.code, CredentialErrorCode::Locked);
        assert_eq!(open_calls.load(Ordering::SeqCst), 1);
        assert_eq!(recovery_calls.load(Ordering::SeqCst), 0);

        let ready = runtime
            .diagnose_or_unlock(Duration::from_secs(1))
            .await
            .expect("explicit payload-free recovery reopens the service");
        assert_eq!(ready.lifecycle, CredentialRuntimeLifecycle::Ready);
        assert_eq!(ready.service.worker.state, CredentialWorkerState::Idle);
        assert_eq!(open_calls.load(Ordering::SeqCst), 2);
        assert_eq!(recovery_calls.load(Ordering::SeqCst), 1);
        assert!(event_rx.try_recv().is_err(), "diagnosis is eventless");
    }

    /// Every store-scoped failure closes a ready runtime: the next ordinary
    /// request is refused from the cached closure without touching the
    /// store, and only explicit diagnosis reopens it. That includes a
    /// recovery-required authority: here a journal restored to an epoch
    /// older than the one the runtime observed, which diagnosis cannot
    /// reopen either, since no reopen goes below the runtime's floor.
    #[tokio::test]
    async fn store_scoped_closures_require_diagnosis_without_further_ordinary_io() {
        let cases = [
            (
                "locked",
                Some(CredentialStoreFailure::Locked),
                CredentialErrorCode::Locked,
                CredentialRuntimeLifecycle::Unavailable,
                CredentialBackendAvailability::Locked,
            ),
            (
                "access_denied",
                Some(CredentialStoreFailure::AccessDenied),
                CredentialErrorCode::AccessDenied,
                CredentialRuntimeLifecycle::Unavailable,
                CredentialBackendAvailability::AccessDenied,
            ),
            (
                "store_unavailable",
                Some(CredentialStoreFailure::Unavailable),
                CredentialErrorCode::StoreUnavailable,
                CredentialRuntimeLifecycle::Unavailable,
                CredentialBackendAvailability::Unavailable,
            ),
            (
                "rolled_back_journal",
                None,
                CredentialErrorCode::RecoveryRequired,
                CredentialRuntimeLifecycle::RecoveryRequired,
                CredentialBackendAvailability::RecoveryRequired,
            ),
            (
                "corrupt_record",
                Some(CredentialStoreFailure::CorruptRecord),
                CredentialErrorCode::CorruptRecord,
                CredentialRuntimeLifecycle::RecoveryRequired,
                CredentialBackendAvailability::RecoveryRequired,
            ),
            (
                "unsupported_schema",
                Some(CredentialStoreFailure::UnsupportedSchema),
                CredentialErrorCode::UnsupportedSchema,
                CredentialRuntimeLifecycle::RecoveryRequired,
                CredentialBackendAvailability::RecoveryRequired,
            ),
            (
                "ambiguous_match",
                Some(CredentialStoreFailure::AmbiguousMatch),
                CredentialErrorCode::AmbiguousMatch,
                CredentialRuntimeLifecycle::RecoveryRequired,
                CredentialBackendAvailability::RecoveryRequired,
            ),
        ];
        let mut observed = Vec::new();
        let mut expected_rows = Vec::new();

        for (name, store_failure, expected_code, expected_lifecycle, expected_availability) in cases
        {
            let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
            let store = Arc::new(FakeCredentialStore::new(journal.clone()));
            let open_calls = Arc::new(AtomicUsize::new(0));
            let recovery_calls = Arc::new(AtomicUsize::new(0));
            let (event_tx, event_rx) = mpsc::channel();
            let runtime = CredentialRuntime::dormant_with_token_source(
                CredentialBackendKind::InMemory,
                Arc::new(DeterministicTokenSource::default()),
            );
            runtime
                .configure(
                    Box::new(CountingReadyBackend {
                        journal: journal.clone(),
                        store: Arc::clone(&store),
                        open_calls: Arc::clone(&open_calls),
                        recovery_calls: Arc::clone(&recovery_calls),
                    }),
                    Arc::new(RecordingEventSink {
                        sender: Mutex::new(event_tx),
                        emitted: AtomicUsize::new(0),
                    }),
                )
                .expect("configure counting runtime");
            runtime
                .initialize(Duration::from_secs(1))
                .await
                .expect("open genuinely ready runtime");
            assert_eq!(open_calls.load(Ordering::SeqCst), 1);

            match store_failure {
                Some(failure) => store.fail_next(FakeStoreCall::ReadActive, failure),
                None => {
                    runtime
                        .replace_set(
                            api_key_draft("00000000-0000-0000-0000-000000000301", None),
                            Duration::from_secs(1),
                        )
                        .await
                        .expect("commit an epoch the restored journal lacks");
                    committed(
                        event_rx
                            .recv_timeout(Duration::from_secs(1))
                            .expect("the commit's event"),
                    );
                    store.restore_journal(journal);
                }
            }
            let first = match runtime
                .resolve_for_use(deepgram_use_request(), Duration::from_secs(1))
                .await
            {
                Err(error) => error,
                Ok(_) => panic!("live ready service must report a closed backend failure"),
            };
            let closed = runtime.status();
            let calls_after_first = store.calls();
            let second = match runtime
                .resolve_for_use(deepgram_use_request(), Duration::from_secs(1))
                .await
            {
                Err(error) => error,
                Ok(_) => panic!("ordinary operation must remain behind the cached closed gate"),
            };
            observed.push((
                name,
                first.code,
                closed.lifecycle,
                closed.service.backend.availability,
                closed.service.worker.state,
                second.code,
                store.calls() == calls_after_first,
                open_calls.load(Ordering::SeqCst),
                recovery_calls.load(Ordering::SeqCst),
            ));

            let reopened = runtime.diagnose_or_unlock(Duration::from_secs(1)).await;
            if store_failure.is_some() {
                let reopened =
                    reopened.expect("explicit payload-free diagnosis reopens the service");
                assert_eq!(reopened.lifecycle, CredentialRuntimeLifecycle::Ready);
            } else {
                assert_eq!(
                    reopened
                        .expect_err("the restored journal is below the floor")
                        .code,
                    CredentialErrorCode::RecoveryRequired
                );
                assert_eq!(
                    runtime.status().lifecycle,
                    CredentialRuntimeLifecycle::RecoveryRequired
                );
            }
            assert_eq!(open_calls.load(Ordering::SeqCst), 2);
            assert_eq!(recovery_calls.load(Ordering::SeqCst), 1);
            assert!(
                event_rx.try_recv().is_err(),
                "closed failures are eventless"
            );

            expected_rows.push((
                name,
                expected_code,
                expected_lifecycle,
                expected_availability,
                CredentialWorkerState::Idle,
                expected_code,
                true,
                1,
                0,
            ));
        }
        assert_eq!(observed, expected_rows);
    }

    /// A refusal decided from one set's own state, here an intent another
    /// process persisted for that set before it stopped, is set-scoped: the
    /// runtime stays ready, every retry reads the store again, and another
    /// set stays usable. Once that process recovers, an ordinary retry reads
    /// the recovered journal under the lock and resolves the set, with no
    /// reopen and no diagnosis, and consumers are told that another process
    /// committed.
    #[tokio::test]
    async fn a_set_scoped_refusal_keeps_the_runtime_ready_until_another_process_recovers() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let open_calls = Arc::new(AtomicUsize::new(0));
        let recovery_calls = Arc::new(AtomicUsize::new(0));
        let (event_tx, event_rx) = mpsc::channel();
        let runtime = CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        );
        runtime
            .configure(
                Box::new(CountingReadyBackend {
                    journal,
                    store: Arc::clone(&store),
                    open_calls: Arc::clone(&open_calls),
                    recovery_calls: Arc::clone(&recovery_calls),
                }),
                Arc::new(RecordingEventSink {
                    sender: Mutex::new(event_tx),
                    emitted: AtomicUsize::new(0),
                }),
            )
            .expect("configure runtime");
        let deadline = Duration::from_secs(1);
        let deepgram = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
        let created = runtime
            .replace_set(
                api_key_draft("00000000-0000-0000-0000-000000000601", None),
                deadline,
            )
            .await
            .expect("create the set");
        assert_eq!(
            committed(event_rx.recv_timeout(deadline).expect("create event")).global_epoch,
            1
        );

        let mut interrupted = store.journal_snapshot();
        interrupted.pending_intents.push(PendingCredentialIntent {
            operation_id: CredentialOperationId::parse("60606060-6060-4060-8060-606060606060")
                .expect("canonical operation id"),
            idempotency_token: idempotency("61616161-6161-4161-8161-616161616161"),
            set_id: deepgram.clone(),
            mutation_kind: CredentialMutationKind::Replace,
            expected_revision: created.new_revision.clone(),
            proposed_revision: CredentialRevision::parse("62626262-6262-4262-8262-626262626262")
                .expect("canonical revision"),
            recovery_state: CredentialSetRecoveryState::PendingIntent,
        });
        interrupted
            .set_state_mut(&deepgram)
            .expect("built-in set")
            .recovery_state = CredentialSetRecoveryState::PendingIntent;
        store.restore_journal(interrupted);

        for _ in 0..2 {
            let calls_before = store.calls().len();
            let refused = runtime
                .resolve_for_use(deepgram_use_request(), deadline)
                .await
                .expect_err("the set has another process's pending intent");
            assert_eq!(refused.code, CredentialErrorCode::RecoveryRequired);
            assert!(
                store.calls().len() > calls_before,
                "the retry read the store"
            );
            assert_eq!(
                runtime.status().lifecycle,
                CredentialRuntimeLifecycle::Ready
            );
        }
        let other = runtime
            .replace_set(
                CredentialReplaceDraft::api_key(
                    CredentialSetId::BuiltIn(BuiltInCredentialSetId::Openai),
                    AuthMethodId::ApiKey,
                    "runtime-secret-canary".to_owned(),
                    None,
                    idempotency("00000000-0000-0000-0000-000000000602"),
                ),
                deadline,
            )
            .await
            .expect("another set stays usable");
        assert_eq!(
            committed(event_rx.recv_timeout(deadline).expect("other set's event")).receipt,
            other
        );

        let mut recovered = store.journal_snapshot();
        recovered.pending_intents.clear();
        recovered
            .set_state_mut(&deepgram)
            .expect("built-in set")
            .recovery_state = CredentialSetRecoveryState::None;
        recovered.global_epoch += 1;
        let recovered_epoch = recovered.global_epoch;
        store.restore_journal(recovered);

        match runtime
            .resolve_for_use(deepgram_use_request(), deadline)
            .await
        {
            Ok(CredentialResolution::Stored(lease)) => {
                assert_eq!(Some(lease.revision.clone()), created.new_revision);
            }
            _ => panic!("the retry sees the other process's recovery"),
        }
        assert_eq!(
            event_rx
                .recv_timeout(deadline)
                .expect("the signal of the recovery's commit"),
            CredentialRuntimeEvent::ExternallyCommitted {
                through_epoch: recovered_epoch
            }
        );
        assert!(event_rx.try_recv().is_err());
        assert_eq!(open_calls.load(Ordering::SeqCst), 1);
        assert_eq!(recovery_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn secret_schema_failures_are_pre_admission_and_all_artifacts_are_content_free() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let control = Arc::new(DelayedCommitControl::new());
        let store = Arc::new(DelayedCredentialStore::new(
            journal.clone(),
            Arc::clone(&control),
        ));
        let open_calls = Arc::new(AtomicUsize::new(0));
        let (event_tx, event_rx) = mpsc::channel();
        let runtime = CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        );
        runtime
            .configure(
                Box::new(ReadyBackend {
                    store: Arc::clone(&store),
                    initial_journal: journal,
                    open_calls: Arc::clone(&open_calls),
                }),
                Arc::new(RecordingEventSink {
                    sender: Mutex::new(event_tx),
                    emitted: AtomicUsize::new(0),
                }),
            )
            .expect("configure runtime");

        let wrong_shape = CredentialReplaceDraft::aws_static(
            CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
            AuthMethodId::AwsStatic,
            "access-runtime-secret-canary".to_owned(),
            "secret-runtime-secret-canary".to_owned(),
            Some("session-runtime-secret-canary".to_owned()),
            None,
            idempotency("00000000-0000-0000-0000-000000000301"),
        );
        let wrong_shape_error = runtime
            .replace_set(wrong_shape, Duration::from_secs(1))
            .await
            .expect_err("AWS material cannot enter a non-AWS credential set");
        assert_eq!(
            wrong_shape_error.code,
            CredentialErrorCode::InvalidCredentialSet
        );

        let empty_error = runtime
            .replace_set(
                CredentialReplaceDraft::api_key(
                    CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                    AuthMethodId::ApiKey,
                    "   ".to_owned(),
                    None,
                    idempotency("00000000-0000-0000-0000-000000000302"),
                ),
                Duration::from_secs(1),
            )
            .await
            .expect_err("blank secret fails schema validation");
        assert_eq!(empty_error.code, CredentialErrorCode::InvalidCredentialSet);

        assert_eq!(open_calls.load(Ordering::SeqCst), 0);
        assert_eq!(store.begin_mutation_count(), 0);
        let cached = runtime.status();
        assert_eq!(cached.lifecycle, CredentialRuntimeLifecycle::Dormant);
        assert_eq!(cached.service.worker.state, CredentialWorkerState::Idle);
        for artifact in [
            format!("{wrong_shape_error:?}"),
            format!("{empty_error:?}"),
            format!("{cached:?}"),
            "credential-v2-runtime".to_owned(),
        ] {
            assert!(!artifact.contains("runtime-secret-canary"));
        }
        assert!(event_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn invalid_opaque_activation_shape_is_rejected_before_admission_or_open() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let open_calls = Arc::new(AtomicUsize::new(0));
        let recovery_calls = Arc::new(AtomicUsize::new(0));
        let (event_tx, event_rx) = mpsc::channel();
        let runtime = CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        );
        runtime
            .configure(
                Box::new(CountingReadyBackend {
                    journal,
                    store: Arc::clone(&store),
                    open_calls: Arc::clone(&open_calls),
                    recovery_calls: Arc::clone(&recovery_calls),
                }),
                Arc::new(RecordingEventSink {
                    sender: Mutex::new(event_tx),
                    emitted: AtomicUsize::new(0),
                }),
            )
            .expect("configure dormant runtime");

        let invalid = PrepareCredentialActivation {
            set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
            auth_method_id: AuthMethodId::AwsStatic,
            material: StoredSecretBundle::aws_static(
                "activation-access-runtime-secret-canary",
                "activation-secret-runtime-secret-canary",
                Some("activation-session-runtime-secret-canary"),
            )
            .expect("valid AWS material shape"),
            expected_revision: None,
            expected_settings_revision: 4,
            proposed_settings_revision: 5,
            idempotency_token: idempotency("00000000-0000-0000-0000-000000000351"),
        };
        let error = runtime
            .prepare_settings_activation(invalid, Duration::from_secs(1))
            .await
            .expect_err("AWS material cannot activate the Deepgram set");
        let status = runtime.status();

        assert_eq!(
            (
                error.code,
                status.lifecycle,
                status.service.worker.state,
                open_calls.load(Ordering::SeqCst),
                recovery_calls.load(Ordering::SeqCst),
                store.calls(),
            ),
            (
                CredentialErrorCode::InvalidCredentialSet,
                CredentialRuntimeLifecycle::Dormant,
                CredentialWorkerState::Idle,
                0,
                0,
                Vec::new(),
            )
        );
        for artifact in [format!("{error:?}"), format!("{status:?}")] {
            assert!(!artifact.contains("runtime-secret-canary"));
        }
        assert!(
            event_rx.try_recv().is_err(),
            "preflight failure is eventless"
        );
    }

    #[tokio::test]
    async fn replace_then_delete_forwards_epoch_ordered_events_and_cache_once() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let (event_tx, event_rx) = mpsc::channel();
        let event_sink = Arc::new(RecordingEventSink {
            sender: Mutex::new(event_tx),
            emitted: AtomicUsize::new(0),
        });
        let runtime = CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        );
        runtime
            .configure(
                Box::new(AlwaysReadyBackend { journal, store }),
                event_sink.clone(),
            )
            .expect("configure runtime");

        let replaced = runtime
            .replace_set(
                api_key_draft("00000000-0000-0000-0000-000000000401", None),
                Duration::from_secs(1),
            )
            .await
            .expect("replace through serialized runtime");
        let deleted = runtime
            .delete_set(
                DeleteCredentialSet {
                    set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                    expected_revision: replaced.new_revision,
                    idempotency_token: idempotency("00000000-0000-0000-0000-000000000402"),
                },
                Duration::from_secs(1),
            )
            .await
            .expect("delete through same serialized runtime");
        assert_eq!(
            deleted.idempotency_token,
            idempotency("00000000-0000-0000-0000-000000000402")
        );

        let first = committed(
            event_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("replace event"),
        );
        let second = committed(
            event_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("delete event"),
        );
        assert_eq!((first.global_epoch, second.global_epoch), (1, 2));
        assert!(event_rx.try_recv().is_err());
        assert_eq!(event_sink.emitted.load(Ordering::SeqCst), 2);
        let cached = runtime.status();
        assert_eq!(cached.lifecycle, CredentialRuntimeLifecycle::Ready);
        assert_eq!(cached.service.global_epoch, 2);
        assert_eq!(cached.service.worker.state, CredentialWorkerState::Idle);
    }

    /// Another process's commit reaches this runtime only through the
    /// authority journal, with no local event. A request that adopts that
    /// epoch, including one that then loses with `RevisionConflict`, leaves
    /// the runtime admitted at the new epoch: its next read and a replace on
    /// the new revision succeed. Consumers in this process are told once
    /// that another process committed, with no receipt or set, and then get
    /// the event of this runtime's own commit.
    #[tokio::test]
    async fn a_runtime_that_observes_another_runtimes_commit_stays_admitted() {
        let deepgram = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
        let deadline = Duration::from_secs(1);
        for first in ["replace", "delete", "prepare", "resolve"] {
            let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
            let store = Arc::new(FakeCredentialStore::new(journal.clone()));
            let winner = CredentialRuntime::dormant_with_token_source(
                CredentialBackendKind::InMemory,
                Arc::new(SecureUuidCredentialTokenSource),
            );
            let (winner_tx, _winner_rx) = mpsc::channel();
            winner
                .configure(
                    Box::new(AlwaysReadyBackend {
                        journal: journal.clone(),
                        store: Arc::clone(&store),
                    }),
                    Arc::new(RecordingEventSink {
                        sender: Mutex::new(winner_tx),
                        emitted: AtomicUsize::new(0),
                    }),
                )
                .expect("configure the winning runtime");
            let loser = CredentialRuntime::dormant_with_token_source(
                CredentialBackendKind::InMemory,
                Arc::new(DeterministicTokenSource::default()),
            );
            let (loser_tx, loser_rx) = mpsc::channel();
            loser
                .configure(
                    Box::new(AlwaysReadyBackend { journal, store }),
                    Arc::new(RecordingEventSink {
                        sender: Mutex::new(loser_tx),
                        emitted: AtomicUsize::new(0),
                    }),
                )
                .expect("configure the losing runtime");
            loser
                .initialize(deadline)
                .await
                .expect("the losing runtime opens at epoch 0");

            let won = winner
                .replace_set(
                    api_key_draft("00000000-0000-0000-0000-000000000501", None),
                    deadline,
                )
                .await
                .expect("the winning runtime commits epoch 1");

            match first {
                "replace" => {
                    let conflict = loser
                        .replace_set(
                            api_key_draft("00000000-0000-0000-0000-000000000502", None),
                            deadline,
                        )
                        .await
                        .expect_err("a replace on the old revision loses");
                    assert_eq!(conflict.code, CredentialErrorCode::RevisionConflict);
                }
                "delete" => {
                    let conflict = loser
                        .delete_set(
                            DeleteCredentialSet {
                                set_id: deepgram.clone(),
                                expected_revision: None,
                                idempotency_token: idempotency(
                                    "00000000-0000-0000-0000-000000000503",
                                ),
                            },
                            deadline,
                        )
                        .await
                        .expect_err("a delete on the old revision loses");
                    assert_eq!(conflict.code, CredentialErrorCode::RevisionConflict);
                }
                "prepare" => {
                    let conflict = loser
                        .prepare_settings_activation(
                            PrepareCredentialActivation {
                                set_id: deepgram.clone(),
                                auth_method_id: AuthMethodId::ApiKey,
                                material: StoredSecretBundle::api_key("stale-activation")
                                    .expect("API key"),
                                expected_revision: None,
                                expected_settings_revision: 1,
                                proposed_settings_revision: 2,
                                idempotency_token: idempotency(
                                    "00000000-0000-0000-0000-000000000504",
                                ),
                            },
                            deadline,
                        )
                        .await
                        .expect_err("an activation on the old revision loses");
                    assert_eq!(conflict.code, CredentialErrorCode::RevisionConflict);
                }
                _ => assert!(matches!(
                    loser
                        .resolve_for_use(deepgram_use_request(), deadline)
                        .await,
                    Ok(CredentialResolution::Stored(_))
                )),
            }
            let status = loser.status();
            assert_eq!(
                (
                    status.lifecycle,
                    status.service.global_epoch,
                    status.service.worker.state
                ),
                (
                    CredentialRuntimeLifecycle::Ready,
                    1,
                    CredentialWorkerState::Idle
                ),
                "{first}"
            );
            assert_eq!(
                loser_rx
                    .recv_timeout(deadline)
                    .expect("the signal of another process's commit"),
                CredentialRuntimeEvent::ExternallyCommitted { through_epoch: 1 },
                "{first}"
            );
            assert!(loser_rx.try_recv().is_err(), "{first}");

            match loser
                .resolve_for_use(deepgram_use_request(), deadline)
                .await
            {
                Ok(CredentialResolution::Stored(lease)) => {
                    assert_eq!(Some(lease.revision.clone()), won.new_revision, "{first}");
                }
                _ => panic!("{first}: the losing runtime reads the winner's revision"),
            }
            let replaced = loser
                .replace_set(
                    api_key_draft(
                        "00000000-0000-0000-0000-000000000505",
                        won.new_revision.clone(),
                    ),
                    deadline,
                )
                .await
                .expect("a replace on the new revision");
            assert_eq!(replaced.previous_revision, won.new_revision, "{first}");
            let event = committed(
                loser_rx
                    .recv_timeout(deadline)
                    .expect("the event of the losing runtime's own commit"),
            );
            assert_eq!(event.global_epoch, 2, "{first}");
            assert!(loser_rx.try_recv().is_err(), "{first}");
        }
    }

    #[tokio::test]
    async fn resolve_for_use_stays_on_the_worker_and_returns_an_opaque_lease() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let (event_tx, event_rx) = mpsc::channel();
        let runtime = CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        );
        runtime
            .configure(
                Box::new(AlwaysReadyBackend { journal, store }),
                Arc::new(RecordingEventSink {
                    sender: Mutex::new(event_tx),
                    emitted: AtomicUsize::new(0),
                }),
            )
            .expect("configure runtime");

        let replaced = runtime
            .replace_set(
                api_key_draft("00000000-0000-0000-0000-000000000451", None),
                Duration::from_secs(1),
            )
            .await
            .expect("replace through serialized runtime");
        committed(
            event_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("replace event"),
        );

        let resolution = runtime
            .resolve_for_use(
                CredentialUseRequest {
                    set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                    consumer_id: "asr.deepgram",
                    auth_method_id: AuthMethodId::ApiKey,
                    purpose: CredentialPurpose::Asr,
                    audience: CredentialAudience::SecureNetworkOrigin {
                        scheme: SecureTransportScheme::Wss,
                        canonical_host: "api.deepgram.com".to_owned(),
                        effective_port: 443,
                    },
                },
                Duration::from_secs(1),
            )
            .await
            .expect("resolve credential through serialized runtime");

        let CredentialResolution::Stored(lease) = resolution else {
            panic!("Deepgram API key resolves to a stored lease");
        };
        assert_eq!(lease.set_id, replaced.set_id);
        assert_eq!(Some(lease.revision.clone()), replaced.new_revision);
        assert_eq!(
            lease.expose_api_key(str::to_owned),
            Some("runtime-secret-canary".to_owned())
        );
        assert!(event_rx.try_recv().is_err(), "resolve is eventless");
        assert_eq!(
            runtime.status().service.worker.state,
            CredentialWorkerState::Idle
        );
    }

    #[test]
    fn production_tokens_are_distinct_canonical_lowercase_rfc4122_v4() {
        let source = SecureUuidCredentialTokenSource;
        let mut seen = HashSet::new();
        for _ in 0..256 {
            for token in [
                source.next_operation_id().as_str().to_owned(),
                source.next_revision().as_str().to_owned(),
            ] {
                let parsed = Uuid::parse_str(&token).expect("UUID token parses");
                assert_eq!(parsed.get_version_num(), 4);
                assert_eq!(parsed.get_variant(), uuid::Variant::RFC4122);
                assert_eq!(token, parsed.hyphenated().to_string());
                assert!(
                    seen.insert(token),
                    "operation and revision ids are distinct"
                );
            }
        }
    }

    #[tokio::test]
    async fn closed_open_outcomes_have_exact_uninitialized_recovery_and_unavailable_projections() {
        let cases = [
            (
                FixedOpenOutcome::Uninitialized,
                CredentialErrorCode::MigrationRequired,
                CredentialRuntimeLifecycle::Uninitialized,
                CredentialBackendAvailability::Available,
            ),
            (
                FixedOpenOutcome::RecoveryRequired,
                CredentialErrorCode::RecoveryRequired,
                CredentialRuntimeLifecycle::RecoveryRequired,
                CredentialBackendAvailability::RecoveryRequired,
            ),
            (
                FixedOpenOutcome::Failure(CredentialStoreFailure::Unavailable),
                CredentialErrorCode::StoreUnavailable,
                CredentialRuntimeLifecycle::Unavailable,
                CredentialBackendAvailability::Unavailable,
            ),
        ];
        for (index, (outcome, error_code, lifecycle, availability)) in cases.into_iter().enumerate()
        {
            let runtime = CredentialRuntime::dormant_with_token_source(
                CredentialBackendKind::InMemory,
                Arc::new(DeterministicTokenSource::default()),
            );
            let (event_tx, _event_rx) = mpsc::channel();
            runtime
                .configure(
                    Box::new(FixedOpenBackend { outcome }),
                    Arc::new(RecordingEventSink {
                        sender: Mutex::new(event_tx),
                        emitted: AtomicUsize::new(0),
                    }),
                )
                .expect("configure fixed backend");
            let token = format!("00000000-0000-0000-0000-0000000005{index:02}");
            let error = runtime
                .replace_set(api_key_draft(&token, None), Duration::from_secs(1))
                .await
                .expect_err("closed open outcome prevents mutation");
            assert_eq!(error.code, error_code);
            let status = runtime.status();
            assert_eq!(status.lifecycle, lifecycle);
            assert_eq!(status.service.backend.availability, availability);
            assert_eq!(status.service.worker.state, CredentialWorkerState::Idle);
        }
    }

    #[tokio::test]
    async fn commit_unknown_is_terminal_before_retry_recovery_or_event() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        store.fail_next(
            FakeStoreCall::CommitJournal,
            CredentialStoreFailure::CommitUnknown,
        );
        let (event_tx, event_rx) = mpsc::channel();
        let runtime = CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        );
        runtime
            .configure(
                Box::new(AlwaysReadyBackend {
                    journal,
                    store: Arc::clone(&store),
                }),
                Arc::new(RecordingEventSink {
                    sender: Mutex::new(event_tx),
                    emitted: AtomicUsize::new(0),
                }),
            )
            .expect("configure runtime");

        let unknown = runtime
            .replace_set(
                api_key_draft("00000000-0000-0000-0000-000000000601", None),
                Duration::from_secs(1),
            )
            .await
            .expect_err("uncertain commit fails closed");
        assert_eq!(unknown.code, CredentialErrorCode::CommitUnknown);
        let calls_after_unknown = store.calls();
        assert!(event_rx.try_recv().is_err());
        let status = runtime.status();
        assert_eq!(status.lifecycle, CredentialRuntimeLifecycle::Stalled);
        assert_eq!(status.service.worker.state, CredentialWorkerState::Stalled);

        let retry = runtime
            .replace_set(
                api_key_draft("00000000-0000-0000-0000-000000000602", None),
                Duration::from_secs(1),
            )
            .await
            .expect_err("terminal runtime rejects retry");
        assert_eq!(retry.code, CredentialErrorCode::StalledWorker);
        let diagnosis = runtime
            .diagnose_or_unlock(Duration::from_secs(1))
            .await
            .expect_err("terminal native uncertainty requires restart");
        assert_eq!(diagnosis.code, CredentialErrorCode::StalledWorker);
        assert_eq!(store.calls(), calls_after_unknown);
    }

    #[tokio::test]
    async fn event_sink_failure_is_terminal_and_never_retries_the_committed_event() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let emitted = Arc::new(AtomicUsize::new(0));
        let runtime = CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        );
        runtime
            .configure(
                Box::new(AlwaysReadyBackend { journal, store }),
                Arc::new(RejectingEventSink {
                    emitted: Arc::clone(&emitted),
                }),
            )
            .expect("configure runtime");

        let failure = runtime
            .replace_set(
                api_key_draft("00000000-0000-0000-0000-000000000701", None),
                Duration::from_secs(1),
            )
            .await
            .expect_err("failed event publication stalls runtime");
        assert_eq!(failure.code, CredentialErrorCode::StalledWorker);
        assert_eq!(emitted.load(Ordering::SeqCst), 1);
        assert_eq!(
            runtime.status().lifecycle,
            CredentialRuntimeLifecycle::Stalled
        );
        let rejected = runtime
            .replace_set(
                api_key_draft("00000000-0000-0000-0000-000000000702", None),
                Duration::from_secs(1),
            )
            .await
            .expect_err("terminal event failure rejects later requests");
        assert_eq!(rejected.code, CredentialErrorCode::StalledWorker);
        assert_eq!(emitted.load(Ordering::SeqCst), 1);
    }

    /// A request whose publication outcome is unknown keeps `CommitUnknown`
    /// when the sink also refuses the signal of another process's commit
    /// that the request observed: the runtime stalls either way, and only
    /// the unknown outcome says that a publication needs reconciling.
    #[tokio::test]
    async fn an_unknown_outcome_survives_a_refused_event() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let mut external = journal.clone();
        external.global_epoch = 1;
        store.restore_journal(external);
        store.fail_next(
            FakeStoreCall::CommitJournal,
            CredentialStoreFailure::CommitUnknown,
        );
        let emitted = Arc::new(AtomicUsize::new(0));
        let runtime = CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        );
        runtime
            .configure(
                Box::new(AlwaysReadyBackend { journal, store }),
                Arc::new(RejectingEventSink {
                    emitted: Arc::clone(&emitted),
                }),
            )
            .expect("configure runtime");

        let failure = runtime
            .replace_set(
                api_key_draft("00000000-0000-0000-0000-000000000901", None),
                Duration::from_secs(1),
            )
            .await
            .expect_err("the publication's outcome is unknown");

        assert_eq!(failure.code, CredentialErrorCode::CommitUnknown);
        assert_eq!(emitted.load(Ordering::SeqCst), 1);
        assert_eq!(
            runtime.status().lifecycle,
            CredentialRuntimeLifecycle::Stalled
        );
    }

    #[tokio::test]
    async fn disconnected_channel_is_terminal_and_has_no_locator_or_secret_artifact() {
        let runtime = CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        );
        let (sender, receiver) = mpsc::sync_channel(1);
        drop(receiver);
        *runtime
            .shared
            .sender
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sender);

        let error = runtime
            .replace_set(
                api_key_draft("00000000-0000-0000-0000-000000000801", None),
                Duration::from_secs(1),
            )
            .await
            .expect_err("disconnected worker channel fails closed");

        assert_eq!(error.code, CredentialErrorCode::StalledWorker);
        assert_eq!(error.set_id, None);
        assert!(!format!("{error:?}").contains("runtime-secret-canary"));
        let cached = runtime.status();
        assert_eq!(cached.lifecycle, CredentialRuntimeLifecycle::Stalled);
        assert_eq!(cached.service.worker.state, CredentialWorkerState::Stalled);
        assert_eq!(cached.service.worker.set_id, None);
    }

    /// Refuses to open, as hardening refuses a root another principal owns,
    /// until an explicit ownership repair takes ownership; then opens ready.
    struct ForeignOwnedBackend {
        journal: AuthorityJournal,
        store: Arc<FakeCredentialStore>,
        owned: bool,
        open_calls: Arc<AtomicUsize>,
        ownership_repairs: Arc<AtomicUsize>,
    }

    impl CredentialRuntimeBackend for ForeignOwnedBackend {
        fn open(
            &mut self,
            token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            self.open_calls.fetch_add(1, Ordering::SeqCst);
            if !self.owned {
                return Err(CredentialStoreFailure::PermissionHardeningFailed);
            }
            Ok(CredentialRuntimeOpen::Ready(Box::new(
                CredentialService::new(self.store.clone(), self.journal.clone(), token_source),
            )))
        }

        fn initialize(
            &mut self,
            _token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            Err(CredentialStoreFailure::RevisionConflict)
        }

        fn diagnose_or_unlock(
            &mut self,
        ) -> Result<CredentialRuntimeRecovery, CredentialStoreFailure> {
            Ok(CredentialRuntimeRecovery::Ready)
        }

        fn repair_ownership(&mut self) -> Result<StoreOwnershipRepair, CredentialStoreFailure> {
            self.ownership_repairs.fetch_add(1, Ordering::SeqCst);
            Ok(if std::mem::replace(&mut self.owned, true) {
                StoreOwnershipRepair::Unchanged
            } else {
                StoreOwnershipRepair::Repaired
            })
        }
    }

    /// Opens recovery-required every time and counts the opens.
    struct RecoveryRequiredBackend {
        open_calls: Arc<AtomicUsize>,
    }

    impl CredentialRuntimeBackend for RecoveryRequiredBackend {
        fn open(
            &mut self,
            _token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            self.open_calls.fetch_add(1, Ordering::SeqCst);
            Ok(CredentialRuntimeOpen::RecoveryRequired)
        }

        fn initialize(
            &mut self,
            _token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            Err(CredentialStoreFailure::RevisionConflict)
        }

        fn diagnose_or_unlock(
            &mut self,
        ) -> Result<CredentialRuntimeRecovery, CredentialStoreFailure> {
            Ok(CredentialRuntimeRecovery::RecoveryRequired)
        }

        fn repair_ownership(&mut self) -> Result<StoreOwnershipRepair, CredentialStoreFailure> {
            Ok(StoreOwnershipRepair::Unchanged)
        }
    }

    fn silent_sink() -> Arc<RecordingEventSink> {
        let (sender, _receiver) = mpsc::channel();
        Arc::new(RecordingEventSink {
            sender: Mutex::new(sender),
            emitted: AtomicUsize::new(0),
        })
    }

    fn repair_activation(
        set_id: BuiltInCredentialSetId,
        token: &str,
    ) -> PrepareCredentialActivation {
        PrepareCredentialActivation {
            set_id: set_id.into(),
            auth_method_id: AuthMethodId::ApiKey,
            material: StoredSecretBundle::api_key("runtime-repair-canary").expect("API key"),
            expected_revision: None,
            expected_settings_revision: 1,
            proposed_settings_revision: 2,
            idempotency_token: idempotency(token),
        }
    }

    /// An open that hardening refused stays refused for ordinary requests,
    /// which never repair anything. The explicit repair takes ownership,
    /// reopens without prompting, and reports closed outcomes only; a second
    /// repair has nothing to change and does not reopen.
    #[tokio::test]
    async fn explicit_repair_takes_ownership_reopens_and_never_runs_for_ordinary_requests() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let open_calls = Arc::new(AtomicUsize::new(0));
        let ownership_repairs = Arc::new(AtomicUsize::new(0));
        let runtime = CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        );
        let sink = silent_sink();
        runtime
            .configure(
                Box::new(ForeignOwnedBackend {
                    journal,
                    store: Arc::clone(&store),
                    owned: false,
                    open_calls: Arc::clone(&open_calls),
                    ownership_repairs: Arc::clone(&ownership_repairs),
                }),
                sink.clone(),
            )
            .expect("configure runtime");

        for _ in 0..2 {
            let refused = runtime
                .resolve_for_use(deepgram_use_request(), Duration::from_secs(1))
                .await
                .expect_err("a refused root stays refused for ordinary requests");
            assert_eq!(refused.code, CredentialErrorCode::PermissionHardeningFailed);
        }
        assert_eq!(open_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ownership_repairs.load(Ordering::SeqCst), 0);
        assert_eq!(
            runtime.status().lifecycle,
            CredentialRuntimeLifecycle::Unavailable
        );

        let repaired = runtime
            .repair_store(Duration::from_secs(1))
            .await
            .expect("explicit repair");
        assert_eq!(repaired.ownership, StoreOwnershipRepair::Repaired);
        assert!(
            repaired
                .sets
                .iter()
                .all(|set| set.outcome == UntrackedRecordOutcome::Clean)
        );
        assert_eq!(open_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            runtime.status().lifecycle,
            CredentialRuntimeLifecycle::Ready
        );
        assert!(!format!("{repaired:?}").contains("runtime-repair-canary"));

        let again = runtime
            .repair_store(Duration::from_secs(1))
            .await
            .expect("a second repair");
        assert_eq!(again.ownership, StoreOwnershipRepair::Unchanged);
        assert_eq!(open_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            store
                .calls()
                .iter()
                .filter(|call| **call == FakeStoreCall::RepairUntracked)
                .count(),
            2
        );
        assert_eq!(sink.emitted.load(Ordering::SeqCst), 0);
    }

    /// A staging record the journal no longer tracks, from an activation
    /// another process prepared and whose publication was lost, refuses
    /// staging for its set with `CorruptRecord`. That refusal is
    /// set-scoped, so the runtime stays ready and the next request reads the
    /// store again. The explicit repair then removes the untracked record
    /// without a reopen and keeps the staging a pending activation owns.
    #[tokio::test]
    async fn explicit_repair_removes_an_untracked_record_while_the_runtime_stays_ready() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let open_calls = Arc::new(AtomicUsize::new(0));
        let recovery_calls = Arc::new(AtomicUsize::new(0));
        let runtime = CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        );
        runtime
            .configure(
                Box::new(CountingReadyBackend {
                    journal,
                    store: Arc::clone(&store),
                    open_calls: Arc::clone(&open_calls),
                    recovery_calls: Arc::clone(&recovery_calls),
                }),
                silent_sink(),
            )
            .expect("configure runtime");
        store.plant_staging(
            CredentialOperationId::parse("00000000-0000-4000-8000-000000000901")
                .expect("canonical operation id"),
            BuiltInCredentialSetId::Deepgram.into(),
        );
        store.fail_next(
            FakeStoreCall::WriteStaging,
            CredentialStoreFailure::CorruptRecord,
        );
        let blocked = runtime
            .prepare_settings_activation(
                repair_activation(
                    BuiltInCredentialSetId::Openai,
                    "00000000-0000-4000-8000-000000000902",
                ),
                Duration::from_secs(1),
            )
            .await
            .expect_err("an untracked record blocks staging");
        assert_eq!(blocked.code, CredentialErrorCode::CorruptRecord);
        assert_eq!(
            runtime.status().lifecycle,
            CredentialRuntimeLifecycle::Ready
        );
        let calls_before_retry = store.calls().len();
        let missing = runtime
            .resolve_for_use(deepgram_use_request(), Duration::from_secs(1))
            .await
            .expect_err("the set has no active record");
        assert_eq!(missing.code, CredentialErrorCode::Missing);
        assert!(store.calls().len() > calls_before_retry);
        assert_eq!(store.staging_count(), 1);

        let repaired = runtime
            .repair_store(Duration::from_secs(1))
            .await
            .expect("explicit repair on the ready runtime");

        assert_eq!(repaired.ownership, StoreOwnershipRepair::Unchanged);
        let outcome = |set_id: BuiltInCredentialSetId| {
            repaired
                .sets
                .iter()
                .find(|set| set.set_id == CredentialSetId::from(set_id))
                .expect("every built-in set is reported")
                .outcome
        };
        assert_eq!(
            outcome(BuiltInCredentialSetId::Deepgram),
            UntrackedRecordOutcome::Removed
        );
        assert_eq!(
            outcome(BuiltInCredentialSetId::Openai),
            UntrackedRecordOutcome::Tracked
        );
        assert_eq!(store.staging_count(), 0);
        assert_eq!(open_calls.load(Ordering::SeqCst), 1);
        assert_eq!(recovery_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            runtime.status().lifecycle,
            CredentialRuntimeLifecycle::Ready
        );
    }

    /// A recovery-required authority is left to explicit diagnosis: the
    /// repair does not reopen it and reports the same closure.
    #[tokio::test]
    async fn explicit_repair_leaves_a_recovery_required_authority_to_diagnosis() {
        let open_calls = Arc::new(AtomicUsize::new(0));
        let runtime = CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        );
        runtime
            .configure(
                Box::new(RecoveryRequiredBackend {
                    open_calls: Arc::clone(&open_calls),
                }),
                silent_sink(),
            )
            .expect("configure runtime");
        let closed = runtime
            .resolve_for_use(deepgram_use_request(), Duration::from_secs(1))
            .await
            .expect_err("the authority needs recovery");
        assert_eq!(closed.code, CredentialErrorCode::RecoveryRequired);

        let refused = runtime
            .repair_store(Duration::from_secs(1))
            .await
            .expect_err("the repair does not reopen a recovery-required authority");

        assert_eq!(refused.code, CredentialErrorCode::RecoveryRequired);
        assert_eq!(open_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            runtime.status().lifecycle,
            CredentialRuntimeLifecycle::RecoveryRequired
        );
    }

    /// Opens a service over the current journal of `store`, as a real open
    /// reads the authority. Each explicit ownership repair reports a changed
    /// owner and, once, switches later opens to `rebound`, as a path that
    /// now reaches another authority pair would.
    struct ReopeningBackend {
        store: Arc<FakeCredentialStore>,
        rebound: Option<Arc<FakeCredentialStore>>,
    }

    impl CredentialRuntimeBackend for ReopeningBackend {
        fn open(
            &mut self,
            token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            Ok(CredentialRuntimeOpen::Ready(Box::new(
                CredentialService::new(
                    self.store.clone(),
                    self.store.journal_snapshot(),
                    token_source,
                ),
            )))
        }

        fn initialize(
            &mut self,
            _token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            Err(CredentialStoreFailure::RevisionConflict)
        }

        fn diagnose_or_unlock(
            &mut self,
        ) -> Result<CredentialRuntimeRecovery, CredentialStoreFailure> {
            Ok(CredentialRuntimeRecovery::Ready)
        }

        fn repair_ownership(&mut self) -> Result<StoreOwnershipRepair, CredentialStoreFailure> {
            if let Some(rebound) = self.rebound.take() {
                self.store = rebound;
            }
            Ok(StoreOwnershipRepair::Repaired)
        }
    }

    /// Once a runtime observed an epoch, no reopen adopts an older journal
    /// of its authority or a service bound to another authority: the reopen
    /// the explicit repair starts is refused as recovery-required before
    /// the repair reaches any record, and explicit diagnosis refuses the
    /// same service. The runtime stays closed.
    #[tokio::test]
    async fn a_reopen_never_adopts_an_older_journal_or_another_authority() {
        for rebind in [false, true] {
            let store = Arc::new(FakeCredentialStore::new(AuthorityJournal::new(
                CredentialBackendKind::InMemory,
            )));
            let mut ahead = AuthorityJournal::new(CredentialBackendKind::InMemory);
            ahead.global_epoch = 5;
            let other = Arc::new(FakeCredentialStore::bound_to(ahead, "other-authority"));
            let runtime = CredentialRuntime::dormant_with_token_source(
                CredentialBackendKind::InMemory,
                Arc::new(DeterministicTokenSource::default()),
            );
            let (sender, _events) = mpsc::channel();
            runtime
                .configure(
                    Box::new(ReopeningBackend {
                        store: Arc::clone(&store),
                        rebound: rebind.then(|| Arc::clone(&other)),
                    }),
                    Arc::new(RecordingEventSink {
                        sender: Mutex::new(sender),
                        emitted: AtomicUsize::new(0),
                    }),
                )
                .expect("configure runtime");
            runtime
                .replace_set(
                    api_key_draft("00000000-0000-4000-8000-000000000911", None),
                    Duration::from_secs(1),
                )
                .await
                .expect("commit epoch 1");
            store.fail_next(
                FakeStoreCall::ReadActive,
                CredentialStoreFailure::PermissionHardeningFailed,
            );
            let closed = runtime
                .resolve_for_use(deepgram_use_request(), Duration::from_secs(1))
                .await
                .expect_err("hardening refuses a record");
            assert_eq!(closed.code, CredentialErrorCode::PermissionHardeningFailed);
            if !rebind {
                store.restore_journal(AuthorityJournal::new(CredentialBackendKind::InMemory));
            }

            let refused = runtime
                .repair_store(Duration::from_secs(1))
                .await
                .expect_err("the reopened service is below the runtime's floor");
            assert_eq!(
                refused.code,
                CredentialErrorCode::RecoveryRequired,
                "{rebind}"
            );
            assert_eq!(
                runtime.status().lifecycle,
                CredentialRuntimeLifecycle::RecoveryRequired
            );
            for reached in [&store, &other] {
                assert!(!reached.calls().contains(&FakeStoreCall::RepairUntracked));
            }
            let diagnosed = runtime
                .diagnose_or_unlock(Duration::from_secs(1))
                .await
                .expect_err("diagnosis refuses the same service");
            assert_eq!(diagnosed.code, CredentialErrorCode::RecoveryRequired);
            assert_eq!(
                runtime.status().lifecycle,
                CredentialRuntimeLifecycle::RecoveryRequired
            );
        }
    }

    /// Commits another process made while the runtime was closed are not
    /// lost across the reopen: the reopen past the event cursor emits one
    /// `ExternallyCommitted` through the reopened epoch, with no receipt and
    /// no set, after the runtime's own commit event.
    #[tokio::test]
    async fn a_reopen_past_the_cursor_signals_the_commits_it_skipped() {
        let store = Arc::new(FakeCredentialStore::new(AuthorityJournal::new(
            CredentialBackendKind::InMemory,
        )));
        let runtime = CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        );
        let (sender, events) = mpsc::channel();
        runtime
            .configure(
                Box::new(ReopeningBackend {
                    store: Arc::clone(&store),
                    rebound: None,
                }),
                Arc::new(RecordingEventSink {
                    sender: Mutex::new(sender),
                    emitted: AtomicUsize::new(0),
                }),
            )
            .expect("configure runtime");
        runtime
            .replace_set(
                api_key_draft("00000000-0000-4000-8000-000000000921", None),
                Duration::from_secs(1),
            )
            .await
            .expect("commit epoch 1");
        assert_eq!(
            committed(events.try_recv().expect("the local commit event")).global_epoch,
            1
        );
        store.fail_next(
            FakeStoreCall::ReadActive,
            CredentialStoreFailure::PermissionHardeningFailed,
        );
        runtime
            .resolve_for_use(deepgram_use_request(), Duration::from_secs(1))
            .await
            .expect_err("hardening refuses a record");
        let mut advanced = store.journal_snapshot();
        advanced.global_epoch = 3;
        store.restore_journal(advanced);

        runtime
            .repair_store(Duration::from_secs(1))
            .await
            .expect("the repair reopens past the cursor");

        assert_eq!(
            events
                .try_recv()
                .expect("the skipped commits are signalled"),
            CredentialRuntimeEvent::ExternallyCommitted { through_epoch: 3 }
        );
        assert!(events.try_recv().is_err());
        assert_eq!(
            runtime.status().lifecycle,
            CredentialRuntimeLifecycle::Ready
        );
    }

    /// A journal older than the runtime observed, met by a request for one
    /// set, carries that set's id, yet it is a refusal about the authority:
    /// it closes the runtime, and a request for another set is refused from
    /// that closure without reaching the store.
    #[tokio::test]
    async fn a_floor_refusal_for_one_set_closes_the_runtime_for_every_set() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let runtime = CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        );
        let (event_tx, _events) = mpsc::channel();
        runtime
            .configure(
                Box::new(CountingReadyBackend {
                    journal: journal.clone(),
                    store: Arc::clone(&store),
                    open_calls: Arc::new(AtomicUsize::new(0)),
                    recovery_calls: Arc::new(AtomicUsize::new(0)),
                }),
                Arc::new(RecordingEventSink {
                    sender: Mutex::new(event_tx),
                    emitted: AtomicUsize::new(0),
                }),
            )
            .expect("configure runtime");
        runtime
            .initialize(Duration::from_secs(1))
            .await
            .expect("open the runtime");
        runtime
            .replace_set(
                api_key_draft("00000000-0000-4000-8000-000000000931", None),
                Duration::from_secs(1),
            )
            .await
            .expect("commit epoch 1");
        store.restore_journal(journal);

        let refused = runtime
            .resolve_for_use(deepgram_use_request(), Duration::from_secs(1))
            .await
            .expect_err("the journal went back an epoch");
        assert_eq!(refused.code, CredentialErrorCode::RecoveryRequired);
        assert_eq!(
            refused.set_id,
            Some(CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram))
        );
        assert_eq!(
            runtime.status().lifecycle,
            CredentialRuntimeLifecycle::RecoveryRequired
        );

        let calls = store.calls();
        let other_set = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Openai);
        let other = runtime
            .replace_set(
                CredentialReplaceDraft::api_key(
                    other_set.clone(),
                    AuthMethodId::ApiKey,
                    "other-set-canary".to_owned(),
                    None,
                    idempotency("00000000-0000-4000-8000-000000000932"),
                ),
                Duration::from_secs(1),
            )
            .await
            .expect_err("every set is behind the closure");
        assert_eq!(other.code, CredentialErrorCode::RecoveryRequired);
        assert_eq!(other.set_id, Some(other_set));
        assert_eq!(store.calls(), calls);
    }

    /// Opens a ready service over `store`'s current journal, except while
    /// `contended` counts down: each of those opens is refused as another
    /// program holding the journal without sharing it refuses it.
    struct ContendedOpenBackend {
        store: Arc<FakeCredentialStore>,
        contended: Arc<AtomicUsize>,
        open_calls: Arc<AtomicUsize>,
    }

    impl CredentialRuntimeBackend for ContendedOpenBackend {
        fn open(
            &mut self,
            token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            self.open_calls.fetch_add(1, Ordering::SeqCst);
            if self
                .contended
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
            {
                return Err(CredentialStoreFailure::OperationInProgress);
            }
            Ok(CredentialRuntimeOpen::Ready(Box::new(
                CredentialService::new(
                    self.store.clone(),
                    self.store.journal_snapshot(),
                    token_source,
                ),
            )))
        }

        fn initialize(
            &mut self,
            _token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            Err(CredentialStoreFailure::RevisionConflict)
        }

        fn diagnose_or_unlock(
            &mut self,
        ) -> Result<CredentialRuntimeRecovery, CredentialStoreFailure> {
            Ok(CredentialRuntimeRecovery::Ready)
        }

        fn repair_ownership(&mut self) -> Result<StoreOwnershipRepair, CredentialStoreFailure> {
            Ok(StoreOwnershipRepair::Unchanged)
        }
    }

    /// Contention refuses an open before any effect, so it changes nothing.
    /// A first open, an ordinary request's open, and the reopen of a
    /// diagnosis each return a retryable `operation_in_progress` for that
    /// request; the runtime keeps the state it had before the attempt, a
    /// closed runtime stays closed behind its cached refusal, and the next
    /// attempt opens.
    #[tokio::test]
    async fn a_contended_open_changes_nothing_and_the_next_attempt_opens() {
        let store = Arc::new(FakeCredentialStore::new(AuthorityJournal::new(
            CredentialBackendKind::InMemory,
        )));
        let contended = Arc::new(AtomicUsize::new(0));
        let open_calls = Arc::new(AtomicUsize::new(0));
        let runtime = CredentialRuntime::dormant_with_token_source(
            CredentialBackendKind::InMemory,
            Arc::new(DeterministicTokenSource::default()),
        );
        let (event_tx, _events) = mpsc::channel();
        runtime
            .configure(
                Box::new(ContendedOpenBackend {
                    store: Arc::clone(&store),
                    contended: Arc::clone(&contended),
                    open_calls: Arc::clone(&open_calls),
                }),
                Arc::new(RecordingEventSink {
                    sender: Mutex::new(event_tx),
                    emitted: AtomicUsize::new(0),
                }),
            )
            .expect("configure runtime");
        let contend = || contended.store(1, Ordering::SeqCst);
        let contention = |refused: &CredentialError| {
            assert_eq!(refused.code, CredentialErrorCode::OperationInProgress);
            assert!(refused.retryable);
        };

        contend();
        contention(
            &runtime
                .initialize(Duration::from_secs(1))
                .await
                .expect_err("a contended first open"),
        );
        assert_eq!(
            runtime.status().lifecycle,
            CredentialRuntimeLifecycle::Dormant
        );

        contend();
        let draft = || api_key_draft("00000000-0000-4000-8000-000000000941", None);
        let refused = runtime
            .replace_set(draft(), Duration::from_secs(1))
            .await
            .expect_err("a contended ordinary open");
        contention(&refused);
        assert_eq!(
            refused.set_id,
            Some(CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram))
        );
        assert_eq!(
            runtime.status().lifecycle,
            CredentialRuntimeLifecycle::Dormant
        );
        runtime
            .replace_set(draft(), Duration::from_secs(1))
            .await
            .expect("the same request opens and commits");

        contend();
        contention(
            &runtime
                .diagnose_or_unlock(Duration::from_secs(1))
                .await
                .expect_err("a contended reopen"),
        );
        assert_eq!(
            runtime.status().lifecycle,
            CredentialRuntimeLifecycle::Ready
        );
        let opens = open_calls.load(Ordering::SeqCst);
        runtime
            .resolve_for_use(deepgram_use_request(), Duration::from_secs(1))
            .await
            .expect("the service the runtime had still serves");
        assert_eq!(open_calls.load(Ordering::SeqCst), opens);

        store.fail_next(FakeStoreCall::ReadActive, CredentialStoreFailure::Locked);
        runtime
            .resolve_for_use(deepgram_use_request(), Duration::from_secs(1))
            .await
            .expect_err("a locked store closes the runtime");
        contend();
        contention(
            &runtime
                .diagnose_or_unlock(Duration::from_secs(1))
                .await
                .expect_err("a contended reopen of a closed runtime"),
        );
        assert_eq!(
            runtime.status().lifecycle,
            CredentialRuntimeLifecycle::Unavailable
        );
        let calls = store.calls();
        assert_eq!(
            runtime
                .resolve_for_use(deepgram_use_request(), Duration::from_secs(1))
                .await
                .expect_err("still closed")
                .code,
            CredentialErrorCode::Locked
        );
        assert_eq!(store.calls(), calls);
        runtime
            .diagnose_or_unlock(Duration::from_secs(1))
            .await
            .expect("the next diagnosis reopens");
        assert_eq!(
            runtime.status().lifecycle,
            CredentialRuntimeLifecycle::Ready
        );
    }

    /// A runtime serving at one epoch that reopens, by explicit diagnosis
    /// or after an ownership repair, onto an epoch another process committed
    /// signals that advance once, through the adopted epoch.
    #[tokio::test]
    async fn every_reopen_route_signals_an_advance_it_adopts() {
        for route in ["diagnosis", "ownership repair"] {
            let store = Arc::new(FakeCredentialStore::new(AuthorityJournal::new(
                CredentialBackendKind::InMemory,
            )));
            let runtime = CredentialRuntime::dormant_with_token_source(
                CredentialBackendKind::InMemory,
                Arc::new(DeterministicTokenSource::default()),
            );
            let (sender, events) = mpsc::channel();
            runtime
                .configure(
                    Box::new(ReopeningBackend {
                        store: Arc::clone(&store),
                        rebound: None,
                    }),
                    Arc::new(RecordingEventSink {
                        sender: Mutex::new(sender),
                        emitted: AtomicUsize::new(0),
                    }),
                )
                .expect("configure runtime");
            runtime
                .replace_set(
                    api_key_draft("00000000-0000-4000-8000-000000000951", None),
                    Duration::from_secs(1),
                )
                .await
                .expect("commit epoch 1");
            committed(events.try_recv().expect("the local commit event"));
            let mut advanced = store.journal_snapshot();
            advanced.global_epoch = 2;
            store.restore_journal(advanced);

            match route {
                "diagnosis" => runtime
                    .diagnose_or_unlock(Duration::from_secs(1))
                    .await
                    .map(drop),
                _ => runtime.repair_store(Duration::from_secs(1)).await.map(drop),
            }
            .expect("reopen onto the advanced epoch");

            assert_eq!(
                events.try_recv().expect("the advance is signalled"),
                CredentialRuntimeEvent::ExternallyCommitted { through_epoch: 2 },
                "{route}"
            );
            assert!(events.try_recv().is_err(), "{route}");
            assert_eq!(
                runtime.status().lifecycle,
                CredentialRuntimeLifecycle::Ready,
                "{route}"
            );
        }
    }

    /// Opens a ready service over `store`'s current journal with a settings
    /// port, so activations run end to end.
    struct ActivationBackend {
        store: Arc<FakeCredentialStore>,
        settings: Arc<FakeSettingsActivationPort>,
    }

    impl CredentialRuntimeBackend for ActivationBackend {
        fn open(
            &mut self,
            token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            Ok(CredentialRuntimeOpen::Ready(Box::new(
                CredentialService::with_settings_activation_port(
                    self.store.clone(),
                    self.store.journal_snapshot(),
                    token_source,
                    self.settings.clone(),
                ),
            )))
        }

        fn initialize(
            &mut self,
            _token_source: Arc<dyn CredentialTokenSource>,
        ) -> Result<CredentialRuntimeOpen, CredentialStoreFailure> {
            Err(CredentialStoreFailure::RevisionConflict)
        }

        fn diagnose_or_unlock(
            &mut self,
        ) -> Result<CredentialRuntimeRecovery, CredentialStoreFailure> {
            Ok(CredentialRuntimeRecovery::Ready)
        }

        fn repair_ownership(&mut self) -> Result<StoreOwnershipRepair, CredentialStoreFailure> {
            Ok(StoreOwnershipRepair::Unchanged)
        }
    }

    /// What settling or compensating an activation meets is never narrowed
    /// to its set. An unknown outcome at the final journal write of a
    /// recovery stalls the runtime. A store-wide failure there, a locked
    /// store while that recovery removes its staging, and a rolled-back
    /// journal found by the abort of a failed commit each leave the
    /// activation for recovery with a store-scoped refusal, which closes the
    /// runtime until explicit diagnosis.
    #[tokio::test]
    async fn an_activation_never_narrows_a_store_wide_or_unknown_failure_to_its_set() {
        let cases = [
            (
                "final journal write of a recovery, unknown outcome",
                Some((
                    FakeStoreCall::CommitJournal,
                    CredentialStoreFailure::CommitUnknown,
                )),
                CredentialErrorCode::CommitUnknown,
                CredentialRuntimeLifecycle::Stalled,
            ),
            (
                "final journal write of a recovery, store unavailable",
                Some((
                    FakeStoreCall::CommitJournal,
                    CredentialStoreFailure::Unavailable,
                )),
                CredentialErrorCode::RecoveryRequired,
                CredentialRuntimeLifecycle::RecoveryRequired,
            ),
            (
                "staging removal of a recovery, store locked",
                Some((FakeStoreCall::DeleteStaging, CredentialStoreFailure::Locked)),
                CredentialErrorCode::RecoveryRequired,
                CredentialRuntimeLifecycle::RecoveryRequired,
            ),
            (
                "rollback found by the abort of a failed commit",
                None,
                CredentialErrorCode::RecoveryRequired,
                CredentialRuntimeLifecycle::RecoveryRequired,
            ),
        ];
        for (index, (case, recovery_fault, expected_code, expected_lifecycle)) in
            cases.into_iter().enumerate()
        {
            let store = Arc::new(FakeCredentialStore::new(AuthorityJournal::new(
                CredentialBackendKind::InMemory,
            )));
            let settings = Arc::new(FakeSettingsActivationPort::new(1));
            let (sender, _events) = mpsc::channel();
            let runtime = CredentialRuntime::dormant_with_token_source(
                CredentialBackendKind::InMemory,
                Arc::new(DeterministicTokenSource::default()),
            );
            runtime
                .configure(
                    Box::new(ActivationBackend {
                        store: Arc::clone(&store),
                        settings: Arc::clone(&settings),
                    }),
                    Arc::new(RecordingEventSink {
                        sender: Mutex::new(sender),
                        emitted: AtomicUsize::new(0),
                    }),
                )
                .expect("configure runtime");
            runtime
                .initialize(Duration::from_secs(1))
                .await
                .expect("open the runtime");
            let older = store.journal_snapshot();
            runtime
                .replace_set(
                    CredentialReplaceDraft::api_key(
                        CredentialSetId::BuiltIn(BuiltInCredentialSetId::Openai),
                        AuthMethodId::ApiKey,
                        "other-set-canary".to_owned(),
                        None,
                        idempotency(&format!("00000000-0000-4000-8000-00000000096{index}")),
                    ),
                    Duration::from_secs(1),
                )
                .await
                .expect("commit epoch 1 on another set");
            let prepared = runtime
                .prepare_settings_activation(
                    repair_activation(
                        BuiltInCredentialSetId::Deepgram,
                        &format!("00000000-0000-4000-8000-00000000097{index}"),
                    ),
                    Duration::from_secs(1),
                )
                .await
                .expect("prepare the activation");

            let refused = if let Some((call, failure)) = recovery_fault {
                settings.fail_next(
                    FakeSettingsCall::VerifyCommitted,
                    CredentialStoreFailure::RevisionConflict,
                );
                let cleanup = runtime
                    .commit_settings_activation(prepared, Duration::from_secs(1))
                    .await
                    .expect_err("the cleanup's settings check refuses");
                assert_eq!(
                    cleanup.code,
                    CredentialErrorCode::RecoveryRequired,
                    "{case}"
                );
                assert_eq!(
                    runtime.status().lifecycle,
                    CredentialRuntimeLifecycle::Ready,
                    "a settings conflict concerns its set: {case}"
                );
                let operation_id = runtime
                    .status()
                    .service
                    .pending_activation
                    .expect("the activation waits for its cleanup")
                    .operation_id;
                store.fail_next(call, failure);
                runtime
                    .recover_settings_activation(operation_id, Duration::from_secs(1))
                    .await
                    .expect_err(case)
            } else {
                // The commit loads the journal to check its target and
                // stage settings, and then to abort.
                store.restore_journal_before_load(1, older);
                settings.fail_next(
                    FakeSettingsCall::VerifyPending,
                    CredentialStoreFailure::RevisionConflict,
                );
                runtime
                    .commit_settings_activation(prepared, Duration::from_secs(1))
                    .await
                    .expect_err(case)
            };

            assert_eq!(refused.code, expected_code, "{case}");
            assert_eq!(runtime.status().lifecycle, expected_lifecycle, "{case}");
        }
    }
}

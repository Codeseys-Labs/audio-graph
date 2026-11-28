use super::domain::{
    AuthorityJournal, CredentialMutationKind, CredentialRecordEnvelope, CredentialRecordPayload,
    CredentialStoreFailure, EncodedCredentialRecord, IdempotencyJournalEntry,
    PendingCredentialIntent, PendingSettingsActivation, StoredSecretBundle, content_free_error,
};
use audio_graph_ipc_contract::credential_contract::{
    AuthMethodId, CREDENTIAL_USE_POLICIES, CredentialActivationStage, CredentialActiveUseAction,
    CredentialAudience, CredentialBackendAvailability, CredentialError, CredentialErrorCode,
    CredentialIdempotencyToken, CredentialMutationReceipt, CredentialMutationResultCode,
    CredentialOperationId, CredentialPurpose, CredentialRevision, CredentialSafeRecoveryAction,
    CredentialServiceStatus, CredentialSetId, CredentialSetRecordState, CredentialSetRecoveryState,
    CredentialSetSource, CredentialUsePolicyDecisionDefinition, CredentialWorkerState,
    CredentialWorkerStatus, credential_use_policy_allows_audience,
};
use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

#[cfg(test)]
use std::sync::mpsc::{Receiver, Sender};

const DEFAULT_EVENT_HISTORY_CAPACITY: usize = 64;

pub(crate) trait CredentialMutationSession {
    fn load_journal(&mut self) -> Result<AuthorityJournal, CredentialStoreFailure>;
    fn read_active(
        &mut self,
        set_id: &CredentialSetId,
    ) -> Result<Option<EncodedCredentialRecord>, CredentialStoreFailure>;
    fn persist_intent(&mut self, journal: &AuthorityJournal) -> Result<(), CredentialStoreFailure>;
    fn replace_active(
        &mut self,
        set_id: &CredentialSetId,
        record: EncodedCredentialRecord,
    ) -> Result<(), CredentialStoreFailure>;
    fn readback_active(
        &mut self,
        set_id: &CredentialSetId,
    ) -> Result<Option<EncodedCredentialRecord>, CredentialStoreFailure>;
    fn write_staging(
        &mut self,
        operation_id: &CredentialOperationId,
        set_id: &CredentialSetId,
        record: EncodedCredentialRecord,
    ) -> Result<(), CredentialStoreFailure>;
    fn read_staging(
        &mut self,
        operation_id: &CredentialOperationId,
        set_id: &CredentialSetId,
    ) -> Result<Option<EncodedCredentialRecord>, CredentialStoreFailure>;
    fn delete_staging(
        &mut self,
        operation_id: &CredentialOperationId,
        set_id: &CredentialSetId,
    ) -> Result<(), CredentialStoreFailure>;
    fn commit_journal(&mut self, journal: &AuthorityJournal) -> Result<(), CredentialStoreFailure>;
}

/// A read for use, taken under one cooperating-process lock: the authority's
/// journal at that moment and the active record it governs. Deciding on this
/// pair, rather than on a journal cached earlier, keeps another process's
/// persisted intent or a restored older journal from being missed.
pub(crate) struct AuthoritativeActiveRead {
    pub(crate) journal: AuthorityJournal,
    /// `None` when the record is absent or the journal refused the read.
    pub(crate) record: Option<EncodedCredentialRecord>,
}

/// What an explicit repair did about one built-in set's native records that
/// the authority journal does not track. It names no operation, revision or
/// record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UntrackedRecordOutcome {
    /// Nothing the journal does not track was found.
    Clean,
    /// Untracked staging records, the set's staging guard, or both were
    /// removed.
    Removed,
    /// Nothing untracked was found, and a pending activation of this set
    /// keeps its own staging record, and a guard in the pre-fix format if
    /// there is one, since that guard may stand for it: the journal's, or
    /// the one this service last observed while its staging record exists.
    /// Repair again once that activation completes or is recovered.
    Tracked,
    /// A guard in the pre-fix format was removed, with every staging record
    /// the journal history names for the set. That guard never named its
    /// operation and staging records cannot be listed, so a staging record
    /// of an operation the history does not record cannot be found and may
    /// remain.
    LegacyGuardRemoved,
    /// The set's staging guard holds bytes no AudioGraph version writes. It
    /// was left in place, and so was every staging record of the set.
    Unrecognized,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UntrackedRecordRepair {
    pub(crate) set_id: CredentialSetId,
    pub(crate) outcome: UntrackedRecordOutcome,
}

/// An epoch-advancing publication whose outcome this service does not know.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UncertainCommit {
    operation_id: CredentialOperationId,
    global_epoch: u64,
}

/// What a stage step of a settings activation found.
#[derive(Debug)]
enum StageAdvance {
    /// The journal records the new stage.
    Done,
    /// Leaving `Staged`, the journal records `SettingsPending`, and this is
    /// the settings store's fencing generation read in that session, which
    /// the commit's settings write is conditional on.
    Begun(u64),
    /// Leaving `Staged`, the set's active record or the staging record is
    /// not the one prepared: the set-level refusal, with nothing changed.
    Mismatch(ScopedRefusal),
    /// The journal no longer holds the activation at the stage the step
    /// leaves; nothing changed.
    Moved,
}

/// What one decision of a settings activation recovery reached.
enum RecoveryStep {
    Settled(CredentialMutationReceipt),
    /// A stage step or mark found the activation moved on; the recovery
    /// decides again on a fresh read.
    Moved(CredentialSetId),
}

/// How many times one recovery decides again after finding the activation
/// moved on. Each such move is a stage another writer entered, and an
/// activation has five stages, each entered at most once.
const RECOVERY_DECISIONS: usize = 5;

/// A pending activation a service observed and has not seen settled. A
/// journal restored at the same epoch can omit an activation that is still
/// live, so an explicit repair keeps the staging of each of these as well as
/// the journal's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedActivation {
    pub(crate) set_id: CredentialSetId,
    pub(crate) operation_id: CredentialOperationId,
}

impl ObservedActivation {
    fn of(pending: &PendingSettingsActivation) -> Self {
        Self {
            set_id: pending.set_id.clone(),
            operation_id: pending.operation_id.clone(),
        }
    }
}

/// What an explicit ownership repair of a store's authority state changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoreOwnershipRepair {
    /// Every owner was already trusted, or the platform cannot change one.
    Unchanged,
    /// This user took ownership of state another principal owned.
    Repaired,
}

/// Entry reads, mutation-session creation and explicit repair are the only
/// core-visible store operations. Every ordinary write lives on the opaque
/// session, so a concrete adapter must retain its cooperating-process lock
/// until that session is dropped.
pub(crate) trait CredentialEntryStore: Send + Sync {
    /// Reads the authoritative journal and, only if `may_read` admits that
    /// journal, `set_id`'s active record, both under one lock. A read the
    /// journal refuses requests no record bytes.
    fn read_active(
        &self,
        set_id: &CredentialSetId,
        may_read: &dyn Fn(&AuthorityJournal) -> bool,
    ) -> Result<AuthoritativeActiveRead, CredentialStoreFailure>;

    fn begin_mutation(
        &self,
        operation_id: &CredentialOperationId,
        set_id: &CredentialSetId,
    ) -> Result<Box<dyn CredentialMutationSession + '_>, CredentialStoreFailure>;

    /// Explicit repair only; no ordinary operation calls it. Reads the
    /// authoritative journal and, only if `admit` adopts that journal,
    /// removes the native records it does not track, both under one lock.
    /// The staging of every activation in `observed`, and a guard naming
    /// one, is kept too. `None` when `admit` refused the journal and nothing
    /// was touched.
    fn repair_untracked_records(
        &self,
        observed: &[ObservedActivation],
        admit: &dyn Fn(&AuthorityJournal) -> bool,
    ) -> Result<Option<Vec<UntrackedRecordRepair>>, CredentialStoreFailure>;

    /// The authority this store is bound to: it reads and writes only that
    /// authority's journal and records. Internal; never shown or logged.
    fn authority_instance(&self) -> &str;
}

fn verify_exact_store_readback(
    expected: &EncodedCredentialRecord,
    actual: Option<&EncodedCredentialRecord>,
) -> Result<(), CredentialStoreFailure> {
    if actual.map(EncodedCredentialRecord::as_bytes) == Some(expected.as_bytes()) {
        Ok(())
    } else {
        Err(CredentialStoreFailure::CommitUnknown)
    }
}

pub(crate) trait CredentialTokenSource: Send + Sync {
    fn next_operation_id(&self) -> CredentialOperationId;
    fn next_revision(&self) -> CredentialRevision;
}

/// The settings side of a settings activation. The settings store shares no
/// lock with the authority journal, so every call is atomic in the settings
/// store and every write there is conditional on the settings state the
/// caller's decision was based on. A definite failure changes nothing.
///
/// The store keeps a fencing generation, a counter that only
/// [`Self::restore_settings_backup`] advances. The commit reads it inside
/// the journal session that records its settings step, and its settings
/// write is conditional on it. Every restore runs inside a journal session
/// too, so the journal lock orders that read before or after any restore: a
/// restore that comes after it, by another service's abort or `NoChange`
/// recovery, makes the commit's later settings write refuse.
pub(crate) trait CredentialSettingsActivationPort: Send + Sync {
    /// The current fencing generation. Changes nothing.
    fn settings_generation(&self) -> Result<u64, CredentialStoreFailure>;

    /// Writes the proposed settings at `proposed_revision`, with a pending
    /// marker naming `operation_id` and the settings at `expected_revision`
    /// as its backup, only if the settings are at `expected_revision`, no
    /// marker is pending, and the fencing generation is still `generation`.
    /// Otherwise it refuses (`RevisionConflict`, or `OperationInProgress`
    /// while another marker is pending) and changes nothing.
    fn persist_pending_settings(
        &self,
        operation_id: &CredentialOperationId,
        set_id: &CredentialSetId,
        expected_revision: u64,
        proposed_revision: u64,
        generation: u64,
    ) -> Result<(), CredentialStoreFailure>;

    /// Checks that `operation_id`'s marker is pending and the settings are
    /// at its proposed revision, `expected_revision`. Changes nothing.
    fn verify_pending_settings(
        &self,
        operation_id: &CredentialOperationId,
        expected_revision: u64,
    ) -> Result<(), CredentialStoreFailure>;

    /// Checks that the settings are at `expected_revision` and that no
    /// other operation's marker is pending. Changes nothing.
    fn verify_committed_settings(
        &self,
        operation_id: &CredentialOperationId,
        expected_revision: u64,
    ) -> Result<(), CredentialStoreFailure>;

    /// Advances the fencing generation, and restores the backup if
    /// `operation_id`'s marker is pending with `expected_revision` as the
    /// backup, removing the marker; with no marker pending, only the
    /// generation advances. Refuses, with nothing changed, when another
    /// operation's marker is pending or this one's backup is another
    /// revision. Every path that releases an activation's reservation
    /// without completing it (an abort, a recovery that settles it as
    /// `NoChange`) calls this first, in its journal session, so a commit of
    /// that activation that has not written its settings yet never writes
    /// them afterwards.
    fn restore_settings_backup(
        &self,
        operation_id: &CredentialOperationId,
        expected_revision: u64,
    ) -> Result<(), CredentialStoreFailure>;

    /// Removes `operation_id`'s marker once the settings are at its proposed
    /// revision, `committed_revision`; succeeds with no change when the
    /// marker is already gone and the settings are there.
    fn clear_pending_settings(
        &self,
        operation_id: &CredentialOperationId,
        committed_revision: u64,
    ) -> Result<(), CredentialStoreFailure>;
}

struct UnsupportedSettingsActivationPort;

impl CredentialSettingsActivationPort for UnsupportedSettingsActivationPort {
    fn settings_generation(&self) -> Result<u64, CredentialStoreFailure> {
        Err(CredentialStoreFailure::Unsupported)
    }

    fn persist_pending_settings(
        &self,
        _operation_id: &CredentialOperationId,
        _set_id: &CredentialSetId,
        _expected_revision: u64,
        _proposed_revision: u64,
        _generation: u64,
    ) -> Result<(), CredentialStoreFailure> {
        Err(CredentialStoreFailure::Unsupported)
    }

    fn verify_pending_settings(
        &self,
        _operation_id: &CredentialOperationId,
        _expected_revision: u64,
    ) -> Result<(), CredentialStoreFailure> {
        Err(CredentialStoreFailure::Unsupported)
    }

    fn verify_committed_settings(
        &self,
        _operation_id: &CredentialOperationId,
        _expected_revision: u64,
    ) -> Result<(), CredentialStoreFailure> {
        Err(CredentialStoreFailure::Unsupported)
    }

    fn restore_settings_backup(
        &self,
        _operation_id: &CredentialOperationId,
        _expected_revision: u64,
    ) -> Result<(), CredentialStoreFailure> {
        Err(CredentialStoreFailure::Unsupported)
    }

    fn clear_pending_settings(
        &self,
        _operation_id: &CredentialOperationId,
        _committed_revision: u64,
    ) -> Result<(), CredentialStoreFailure> {
        Err(CredentialStoreFailure::Unsupported)
    }
}

pub(crate) struct ReplaceCredentialSet {
    pub(crate) set_id: CredentialSetId,
    pub(crate) auth_method_id: AuthMethodId,
    pub(crate) material: StoredSecretBundle,
    pub(crate) expected_revision: Option<CredentialRevision>,
    pub(crate) idempotency_token: CredentialIdempotencyToken,
}

pub(crate) struct DeleteCredentialSet {
    pub(crate) set_id: CredentialSetId,
    pub(crate) expected_revision: Option<CredentialRevision>,
    pub(crate) idempotency_token: CredentialIdempotencyToken,
}

pub(crate) struct PrepareCredentialActivation {
    pub(crate) set_id: CredentialSetId,
    pub(crate) auth_method_id: AuthMethodId,
    pub(crate) material: StoredSecretBundle,
    pub(crate) expected_revision: Option<CredentialRevision>,
    pub(crate) expected_settings_revision: u64,
    pub(crate) proposed_settings_revision: u64,
    pub(crate) idempotency_token: CredentialIdempotencyToken,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparedCredentialActivation {
    operation_id: CredentialOperationId,
    idempotency_token: CredentialIdempotencyToken,
    set_id: CredentialSetId,
    auth_method_id: AuthMethodId,
    expected_revision: Option<CredentialRevision>,
    proposed_revision: CredentialRevision,
    expected_settings_revision: u64,
    proposed_settings_revision: u64,
    expected_global_epoch: u64,
    proposed_global_epoch: u64,
}

pub(crate) struct CredentialUseRequest {
    pub(crate) set_id: CredentialSetId,
    pub(crate) consumer_id: &'static str,
    pub(crate) auth_method_id: AuthMethodId,
    pub(crate) purpose: CredentialPurpose,
    pub(crate) audience: CredentialAudience,
}

pub(crate) struct CredentialLease {
    pub(crate) set_id: CredentialSetId,
    pub(crate) revision: CredentialRevision,
    material: StoredSecretBundle,
}

impl CredentialLease {
    pub(crate) fn expose_api_key<R>(&self, use_secret: impl FnOnce(&str) -> R) -> Option<R> {
        self.material.expose_api_key(use_secret)
    }

    pub(crate) fn expose_aws_static<R>(
        &self,
        use_secret: impl FnOnce(&str, &str, Option<&str>) -> R,
    ) -> Option<R> {
        self.material.expose_aws_static(use_secret)
    }
}

impl fmt::Debug for CredentialLease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CredentialLease")
            .field("set_id", &self.set_id)
            .field("revision", &self.revision)
            .field("material", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NonStoreAuthority {
    pub(crate) set_id: CredentialSetId,
    pub(crate) auth_method_id: AuthMethodId,
    pub(crate) purpose: CredentialPurpose,
    pub(crate) active_use_action: CredentialActiveUseAction,
}

pub(crate) enum CredentialResolution {
    Stored(CredentialLease),
    NonStore(NonStoreAuthority),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CredentialUseInvalidation {
    pub(crate) consumer_id: &'static str,
    pub(crate) purpose: CredentialPurpose,
    pub(crate) action: CredentialActiveUseAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CredentialChangeEvent {
    pub(crate) global_epoch: u64,
    pub(crate) receipt: CredentialMutationReceipt,
    pub(crate) invalidations: Vec<CredentialUseInvalidation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CredentialEventBatch {
    pub(crate) latest_epoch: u64,
    pub(crate) gap_detected: bool,
    pub(crate) events: Vec<CredentialChangeEvent>,
}

/// One accounted step of the epochs after a runtime's cursor, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AccountedChange {
    /// A commit with its receipt: one this service made, or one whose
    /// outcome this service did not know and later found in the journal.
    /// The latter is followed by `Observed` for the same epoch, since
    /// another process may have made it.
    Local(CredentialChangeEvent),
    /// Epochs through `through_epoch` that another process committed, or
    /// may have, and this service only observed in the authority journal.
    /// Nothing here says which sets they changed.
    Observed { through_epoch: u64 },
}

/// How far a refusal reaches, decided where the service produces it. The
/// runtime acts on it only for the recovery class (`RecoveryRequired`,
/// `CorruptRecord`, `UnsupportedSchema`, `AmbiguousMatch`): a store-scoped
/// refusal closes the runtime until explicit diagnosis, while a set-scoped
/// one leaves it open, because the next request for that set reads the
/// authoritative journal and record under the lock again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefusalScope {
    /// Decided from one set's own journal state or records, on a journal
    /// read and adopted from the authority under the lock.
    Set,
    /// About the authority itself, or not attributable to one set.
    Store,
}

/// A service refusal with its scope. A bare `CredentialError` converts to
/// store scope, so a refusal is set-scoped only where the service says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopedRefusal {
    pub(crate) error: CredentialError,
    pub(crate) scope: RefusalScope,
}

impl ScopedRefusal {
    fn set(error: CredentialError) -> Self {
        Self {
            error,
            scope: RefusalScope::Set,
        }
    }

    /// How much of the runtime this refusal reaches, which decides its
    /// admission: an unknown outcome or a stalled worker stalls the runtime;
    /// a store-level refusal, or a store-scoped one of the recovery class,
    /// closes it; anything else concerns one request or one set.
    pub(crate) fn reach(&self) -> RefusalReach {
        match self.error.code {
            CredentialErrorCode::CommitUnknown | CredentialErrorCode::StalledWorker => {
                RefusalReach::Terminal
            }
            CredentialErrorCode::Locked
            | CredentialErrorCode::AccessDenied
            | CredentialErrorCode::PermissionHardeningFailed
            | CredentialErrorCode::StoreUnavailable
            | CredentialErrorCode::StoreUnsupported => RefusalReach::Store,
            CredentialErrorCode::RecoveryRequired
            | CredentialErrorCode::CorruptRecord
            | CredentialErrorCode::UnsupportedSchema
            | CredentialErrorCode::AmbiguousMatch
                if self.scope == RefusalScope::Store =>
            {
                RefusalReach::Store
            }
            _ => RefusalReach::Request,
        }
    }

    /// Whichever of `self` and `other` comes later in [`Self::precedence`].
    /// The order is total, so two refusals combine to the same one in
    /// either order. Every path that meets more than one failure, while it
    /// settles or compensates an activation or while the runtime reconciles
    /// its events after a request, combines them through this, so none of
    /// them downgrades a store-wide or terminal failure or hides an unknown
    /// outcome.
    pub(crate) fn wider(self, other: Option<Self>) -> Self {
        match other {
            Some(other) if other.precedence() > self.precedence() => other,
            _ => self,
        }
    }

    /// Reach first. Within a reach, an unknown outcome comes before a
    /// stalled worker, since it also says a publication needs reconciling,
    /// and a refusal of the recovery class before the rest, since it says
    /// the state needs recovery. Code declaration order and then store over
    /// set scope only make the order total: two refusals equal in all of
    /// these say the same thing.
    fn precedence(&self) -> (RefusalReach, u8, usize, bool) {
        let class = match self.error.code {
            CredentialErrorCode::CommitUnknown => 2,
            CredentialErrorCode::RecoveryRequired
            | CredentialErrorCode::CorruptRecord
            | CredentialErrorCode::UnsupportedSchema
            | CredentialErrorCode::AmbiguousMatch => 1,
            _ => 0,
        };
        (
            self.reach(),
            class,
            self.error.code as usize,
            self.scope == RefusalScope::Store,
        )
    }
}

/// How much of the runtime a refusal reaches (see [`ScopedRefusal::reach`]),
/// ordered from least to most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RefusalReach {
    /// One request, or one set's state or records.
    Request,
    /// The store: the runtime closes until explicit diagnosis.
    Store,
    /// An unknown outcome or a stalled worker: the runtime stalls.
    Terminal,
}

impl From<CredentialError> for ScopedRefusal {
    fn from(error: CredentialError) -> Self {
        Self {
            error,
            scope: RefusalScope::Store,
        }
    }
}

struct CredentialEventLog {
    capacity: usize,
    service_start_epoch: u64,
    events: VecDeque<CredentialChangeEvent>,
    /// Epoch ranges `(after, through]` this service adopted from the
    /// authority journal without knowing it committed them: another
    /// process's commits, and the epoch of each publication of this service
    /// whose outcome it did not know, which also has a local event.
    observed: VecDeque<(u64, u64)>,
}

impl CredentialEventLog {
    fn new(capacity: usize, service_start_epoch: u64) -> Self {
        Self {
            capacity: capacity.max(1),
            service_start_epoch,
            events: VecDeque::new(),
            observed: VecDeque::new(),
        }
    }

    fn publish(&mut self, event: CredentialChangeEvent) {
        self.events.push_back(event);
        while self.events.len() > self.capacity {
            self.events.pop_front();
        }
    }

    fn observe(&mut self, after_epoch: u64, through_epoch: u64) {
        self.observed.push_back((after_epoch, through_epoch));
        while self.observed.len() > self.capacity {
            self.observed.pop_front();
        }
    }

    /// What accounts for each epoch in `(after_epoch, latest_epoch]`, in
    /// epoch order, or `None` when an epoch there has neither a retained
    /// local event nor a retained observation of another process's commit:
    /// a local event was lost or has left retention. An epoch with both is
    /// accounted by both, the receipt first.
    fn accounted_since(&self, after_epoch: u64, latest_epoch: u64) -> Option<Vec<AccountedChange>> {
        if after_epoch < self.service_start_epoch || latest_epoch < after_epoch {
            return None;
        }
        let mut accounted = after_epoch;
        let mut changes = Vec::new();
        while accounted < latest_epoch {
            let next = accounted + 1;
            let observed = self
                .observed
                .iter()
                .find(|&&(after, through)| after <= accounted && accounted < through);
            if let Some(event) = self.events.iter().find(|event| event.global_epoch == next) {
                changes.push(AccountedChange::Local(event.clone()));
                if observed.is_some() {
                    changes.push(AccountedChange::Observed {
                        through_epoch: next,
                    });
                }
                accounted = next;
            } else if let Some(&(_, through)) = observed {
                accounted = through.min(latest_epoch);
                changes.push(AccountedChange::Observed {
                    through_epoch: accounted,
                });
            } else {
                return None;
            }
        }
        Some(changes)
    }

    fn since(&self, after_epoch: u64, latest_epoch: u64) -> CredentialEventBatch {
        let first_retained_epoch = self.events.front().map(|event| event.global_epoch);
        let last_retained_epoch = self
            .events
            .back()
            .map_or(self.service_start_epoch, |event| event.global_epoch);
        let gap_detected = after_epoch < self.service_start_epoch
            || first_retained_epoch.is_some_and(|first_retained| {
                after_epoch
                    .checked_add(1)
                    .is_some_and(|next_epoch| next_epoch < first_retained)
            })
            || (after_epoch < latest_epoch && last_retained_epoch < latest_epoch);
        CredentialEventBatch {
            latest_epoch,
            gap_detected,
            events: if gap_detected {
                Vec::new()
            } else {
                self.events
                    .iter()
                    .filter(|event| {
                        event.global_epoch > after_epoch && event.global_epoch <= latest_epoch
                    })
                    .cloned()
                    .collect()
            },
        }
    }
}

impl fmt::Debug for CredentialResolution {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stored(lease) => formatter.debug_tuple("Stored").field(lease).finish(),
            Self::NonStore(authority) => {
                formatter.debug_tuple("NonStore").field(authority).finish()
            }
        }
    }
}

/// Where a journal about to be cached came from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum JournalOrigin {
    /// Read from the authority under a session's lock. Epochs past the
    /// cache were committed by another process.
    Authority,
    /// Persisted or committed by this service, which publishes any event.
    ThisService,
}

struct WorkerAdmission {
    serial: Mutex<()>,
    status: Mutex<CredentialWorkerStatus>,
}

impl WorkerAdmission {
    fn new() -> Self {
        Self {
            serial: Mutex::new(()),
            status: Mutex::new(CredentialWorkerStatus {
                state: CredentialWorkerState::Idle,
                operation_id: None,
                set_id: None,
            }),
        }
    }

    fn status(&self) -> CredentialWorkerStatus {
        self.status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn admit(
        &self,
        operation_id: &CredentialOperationId,
        set_id: &CredentialSetId,
    ) -> Result<WorkerPermit<'_>, CredentialError> {
        self.admit_for(operation_id, Some(set_id))
    }

    /// Admits an operation on `set_id`, or on the whole store for `None`.
    fn admit_for(
        &self,
        operation_id: &CredentialOperationId,
        set_id: Option<&CredentialSetId>,
    ) -> Result<WorkerPermit<'_>, CredentialError> {
        if self.status().state == CredentialWorkerState::Stalled {
            return Err(CredentialStoreFailure::StalledWorker.into_public(set_id.cloned()));
        }
        let serial = self
            .serial
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if status.state == CredentialWorkerState::Stalled {
            return Err(CredentialStoreFailure::StalledWorker.into_public(set_id.cloned()));
        }
        *status = CredentialWorkerStatus {
            state: CredentialWorkerState::Busy,
            operation_id: Some(operation_id.clone()),
            set_id: set_id.cloned(),
        };
        drop(status);
        Ok(WorkerPermit {
            admission: self,
            _serial: serial,
        })
    }

    fn mark_stalled(&self) {
        self.status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .state = CredentialWorkerState::Stalled;
    }

    fn complete_stalled_operation(&self, operation_id: &CredentialOperationId) -> bool {
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if status.state == CredentialWorkerState::Stalled
            && status.operation_id.as_ref() == Some(operation_id)
        {
            *status = CredentialWorkerStatus {
                state: CredentialWorkerState::Idle,
                operation_id: None,
                set_id: None,
            };
            return true;
        }
        false
    }
}

struct WorkerPermit<'a> {
    admission: &'a WorkerAdmission,
    _serial: MutexGuard<'a, ()>,
}

impl Drop for WorkerPermit<'_> {
    fn drop(&mut self) {
        let mut status = self
            .admission
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if status.state != CredentialWorkerState::Stalled {
            *status = CredentialWorkerStatus {
                state: CredentialWorkerState::Idle,
                operation_id: None,
                set_id: None,
            };
        }
    }
}

pub(crate) struct CredentialService {
    store: Arc<dyn CredentialEntryStore>,
    journal: Mutex<AuthorityJournal>,
    token_source: Arc<dyn CredentialTokenSource>,
    worker: WorkerAdmission,
    events: Mutex<CredentialEventLog>,
    settings_activation: Arc<dyn CredentialSettingsActivationPort>,
    /// Every pending activation this service saw in a journal it adopted
    /// and has not seen settled. An entry goes only when a journal this
    /// service adopts records that activation's receipt (its completion, or
    /// a recovery that settled it), or when this service aborts it; a
    /// journal that merely lacks it, such as one restored at the same epoch,
    /// settles nothing. A journal holds at most one pending activation, and
    /// a cooperating process admits a new one only once the previous one has
    /// left the journal, so the set grows by at most one entry per
    /// activation this service observed. An entry another process settled
    /// without a receipt (its abort) stays until this service ends, but
    /// spares nothing once that activation's staging is gone.
    observed_activations: Mutex<Vec<ObservedActivation>>,
    /// Epoch-advancing publications this service attempted whose outcome it
    /// does not know, until a journal it adopts at or past their epoch
    /// settles them. A journal whose history records the operation is
    /// accounted at that epoch twice, by the receipt and as another
    /// process's commit, since another process's recovery of the same
    /// operation would record the same; any other journal makes the epoch
    /// another process's only. This service suppresses the signal of
    /// another process's commit only for a publication it saw succeed.
    uncertain_commits: Mutex<Vec<UncertainCommit>>,
    #[cfg(test)]
    event_snapshot_test_hook: Mutex<Option<TestPause>>,
    #[cfg(test)]
    recovery_release_test_hook: Mutex<Option<TestPause>>,
}

/// A test-only stop: signals `reached`, then waits for `resume`.
#[cfg(test)]
struct TestPause {
    reached: Sender<()>,
    resume: Receiver<()>,
}

#[cfg(test)]
impl TestPause {
    fn run(slot: &Mutex<Option<Self>>) {
        let pause = slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(pause) = pause {
            pause
                .reached
                .send(())
                .expect("test pause receiver remains connected");
            pause
                .resume
                .recv()
                .expect("test pause sender resumes the paused caller");
        }
    }
}

impl CredentialService {
    pub(crate) fn new(
        store: Arc<dyn CredentialEntryStore>,
        journal: AuthorityJournal,
        token_source: Arc<dyn CredentialTokenSource>,
    ) -> Self {
        Self::with_event_capacity(store, journal, token_source, DEFAULT_EVENT_HISTORY_CAPACITY)
    }

    fn with_event_capacity(
        store: Arc<dyn CredentialEntryStore>,
        journal: AuthorityJournal,
        token_source: Arc<dyn CredentialTokenSource>,
        event_capacity: usize,
    ) -> Self {
        Self::with_ports(
            store,
            journal,
            token_source,
            Arc::new(UnsupportedSettingsActivationPort),
            event_capacity,
        )
    }

    pub(crate) fn with_settings_activation_port(
        store: Arc<dyn CredentialEntryStore>,
        journal: AuthorityJournal,
        token_source: Arc<dyn CredentialTokenSource>,
        settings_activation: Arc<dyn CredentialSettingsActivationPort>,
    ) -> Self {
        Self::with_ports(
            store,
            journal,
            token_source,
            settings_activation,
            DEFAULT_EVENT_HISTORY_CAPACITY,
        )
    }

    fn with_ports(
        store: Arc<dyn CredentialEntryStore>,
        journal: AuthorityJournal,
        token_source: Arc<dyn CredentialTokenSource>,
        settings_activation: Arc<dyn CredentialSettingsActivationPort>,
        event_capacity: usize,
    ) -> Self {
        let service_start_epoch = journal.global_epoch;
        let observed_activations = journal
            .pending_activation
            .iter()
            .map(ObservedActivation::of)
            .collect();
        Self {
            store,
            journal: Mutex::new(journal),
            token_source,
            worker: WorkerAdmission::new(),
            events: Mutex::new(CredentialEventLog::new(event_capacity, service_start_epoch)),
            settings_activation,
            observed_activations: Mutex::new(observed_activations),
            uncertain_commits: Mutex::new(Vec::new()),
            #[cfg(test)]
            event_snapshot_test_hook: Mutex::new(None),
            #[cfg(test)]
            recovery_release_test_hook: Mutex::new(None),
        }
    }

    /// Returns only the committed, non-secret in-memory journal projection.
    /// This method has no path to [`CredentialEntryStore`].
    pub(crate) fn snapshot_status(&self) -> CredentialServiceStatus {
        self.journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .snapshot(self.worker.status())
    }

    pub(crate) fn events_since(&self, after_epoch: u64) -> CredentialEventBatch {
        let latest_epoch = self
            .journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .global_epoch;
        #[cfg(test)]
        self.run_event_snapshot_test_hook();
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .since(after_epoch, latest_epoch)
    }

    /// For the runtime, which forwards this service's changes in order: the
    /// latest epoch and what accounts for each epoch after `after_epoch`, or
    /// `None` when an epoch in between is unaccounted for. An epoch that
    /// another process committed, and this service only observed in the
    /// authority journal, is accounted for without a receipt.
    pub(crate) fn accounted_changes_since(
        &self,
        after_epoch: u64,
    ) -> Option<(u64, Vec<AccountedChange>)> {
        let latest_epoch = self
            .journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .global_epoch;
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .accounted_since(after_epoch, latest_epoch)
            .map(|changes| (latest_epoch, changes))
    }

    #[cfg(test)]
    fn pause_next_event_snapshot(&self, reached: Sender<()>, resume: Receiver<()>) {
        *self
            .event_snapshot_test_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(TestPause { reached, resume });
    }

    #[cfg(test)]
    fn run_event_snapshot_test_hook(&self) {
        TestPause::run(&self.event_snapshot_test_hook);
    }

    /// Pauses the next settings-activation recovery right after it has
    /// released its worker permit.
    #[cfg(test)]
    fn pause_after_next_recovery_release(&self, reached: Sender<()>, resume: Receiver<()>) {
        *self
            .recovery_release_test_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(TestPause { reached, resume });
    }

    fn publish_committed_change(&self, receipt: CredentialMutationReceipt, global_epoch: u64) {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .publish(Self::committed_change(receipt, global_epoch));
    }

    fn committed_change(
        receipt: CredentialMutationReceipt,
        global_epoch: u64,
    ) -> CredentialChangeEvent {
        let invalidations = match &receipt.set_id {
            CredentialSetId::BuiltIn(set_id) => CREDENTIAL_USE_POLICIES
                .iter()
                .filter(|policy| {
                    policy.set_id == *set_id
                        && matches!(
                            policy.decision,
                            CredentialUsePolicyDecisionDefinition::Authorized { .. }
                        )
                })
                .map(|policy| CredentialUseInvalidation {
                    consumer_id: policy.consumer_id,
                    purpose: policy.purpose,
                    action: policy.active_use_action,
                })
                .collect(),
            CredentialSetId::Custom(_) => Vec::new(),
        };
        CredentialChangeEvent {
            global_epoch,
            receipt,
            invalidations,
        }
    }

    /// Remembers that the publication of `receipt` at `global_epoch` may
    /// have taken effect: its outcome is unknown. A definite failure, which
    /// took no effect, is never remembered, so a later journal that records
    /// the same operation, through another process's recovery, is never
    /// taken for this service's commit.
    fn remember_uncertain_commit(&self, receipt: &CredentialMutationReceipt, global_epoch: u64) {
        self.uncertain_commits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(UncertainCommit {
                operation_id: receipt.operation_id.clone(),
                global_epoch,
            });
    }

    /// Settles every uncertain commit `journal` reaches. The ones it records
    /// in `(after_epoch, journal.global_epoch]`, by its history's receipt for
    /// their operation, are returned in epoch order as the events they would
    /// have published. Each may be this service's commit or another
    /// process's recovery of the same operation, which this service cannot
    /// tell apart.
    fn settle_uncertain_commits(
        &self,
        journal: &AuthorityJournal,
        after_epoch: u64,
    ) -> Vec<CredentialChangeEvent> {
        let mut found = Vec::new();
        self.uncertain_commits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|attempt| {
                if attempt.global_epoch > journal.global_epoch {
                    return true;
                }
                if attempt.global_epoch > after_epoch
                    && let Some(entry) = journal
                        .idempotency_history
                        .iter()
                        .find(|entry| entry.receipt.operation_id == attempt.operation_id)
                {
                    found.push(Self::committed_change(
                        entry.receipt.clone(),
                        attempt.global_epoch,
                    ));
                }
                false
            });
        found.sort_by_key(|event| event.global_epoch);
        found
    }

    fn map_store_failure(
        &self,
        failure: CredentialStoreFailure,
        set_id: &CredentialSetId,
    ) -> CredentialError {
        if failure == CredentialStoreFailure::StalledWorker {
            self.worker.mark_stalled();
        }
        failure.into_public(Some(set_id.clone()))
    }

    /// A failure of a session call on `set_id`'s own records, made after the
    /// authority's journal was loaded and adopted: set-scoped.
    fn map_set_failure(
        &self,
        failure: CredentialStoreFailure,
        set_id: &CredentialSetId,
    ) -> ScopedRefusal {
        ScopedRefusal::set(self.map_store_failure(failure, set_id))
    }

    fn require_core_managed_set(set_id: &CredentialSetId) -> Result<(), CredentialError> {
        if matches!(set_id, CredentialSetId::BuiltIn(_)) {
            return Ok(());
        }
        Err(content_free_error(
            CredentialErrorCode::InvalidCredentialSet,
            CredentialSafeRecoveryAction::ReenterCredential,
            Some(set_id.clone()),
        ))
    }

    fn ensure_target_has_no_pending_mutation(
        journal: &AuthorityJournal,
        set_id: &CredentialSetId,
    ) -> Result<(), ScopedRefusal> {
        if journal.pending_activation.is_some()
            || journal
                .pending_intents
                .iter()
                .any(|intent| &intent.set_id == set_id)
        {
            return Err(CredentialStoreFailure::OperationInProgress
                .into_public(Some(set_id.clone()))
                .into());
        }
        if journal
            .set_state(set_id)
            .is_some_and(|set| set.recovery_state != CredentialSetRecoveryState::None)
        {
            return Err(Self::set_recovery_required(set_id));
        }
        Ok(())
    }

    fn next_committed_epoch(
        journal: &AuthorityJournal,
        set_id: &CredentialSetId,
    ) -> Result<u64, CredentialError> {
        journal.global_epoch.checked_add(1).ok_or_else(|| {
            content_free_error(
                CredentialErrorCode::RecoveryRequired,
                CredentialSafeRecoveryAction::Reconcile,
                Some(set_id.clone()),
            )
        })
    }

    /// The one place the cached journal is written, always under the worker
    /// permit of the operation that read or wrote `journal`. The observed
    /// epoch never moves backwards: a journal older than the cache is not
    /// cached, and `false` is returned. When a journal read from the
    /// authority is newer than the cache, the epochs in between were
    /// committed by another process and are recorded as observed, so the
    /// runtime can tell them from a lost local event. An epoch that
    /// records the operation of one of this service's uncertain
    /// publications also gets that receipt's local event.
    fn cache_journal(&self, journal: AuthorityJournal, origin: JournalOrigin) -> bool {
        let mut cached = self
            .journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if journal.global_epoch < cached.global_epoch {
            return false;
        }
        if origin == JournalOrigin::Authority && journal.global_epoch > cached.global_epoch {
            let found = self.settle_uncertain_commits(&journal, cached.global_epoch);
            let mut events = self
                .events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut after = cached.global_epoch;
            for event in found {
                let epoch = event.global_epoch;
                if epoch - 1 > after {
                    events.observe(after, epoch - 1);
                }
                events.observe(epoch - 1, epoch);
                events.publish(event);
                after = epoch;
            }
            if journal.global_epoch > after {
                events.observe(after, journal.global_epoch);
            }
        }
        self.observe_activation(&journal);
        *cached = journal;
        true
    }

    /// Remembers the pending activation `journal` records, and forgets every
    /// remembered one whose receipt `journal` records.
    fn observe_activation(&self, journal: &AuthorityJournal) {
        let mut observed = self
            .observed_activations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        observed.retain(|observed| {
            !journal.idempotency_history.iter().any(|entry| {
                entry.mutation_kind == CredentialMutationKind::Activate
                    && entry.receipt.operation_id == observed.operation_id
            })
        });
        if let Some(pending) = &journal.pending_activation
            && !observed
                .iter()
                .any(|observed| observed.operation_id == pending.operation_id)
        {
            observed.push(ObservedActivation::of(pending));
        }
    }

    fn reconcile_authoritative_journal(
        &self,
        authoritative: &AuthorityJournal,
        set_id: &CredentialSetId,
    ) -> Result<(), CredentialError> {
        if self.cache_journal(authoritative.clone(), JournalOrigin::Authority) {
            Ok(())
        } else {
            Err(Self::recovery_required(set_id))
        }
    }

    /// Loads the journal under the session's lock and, before the caller
    /// takes any effect, refuses one older than this service has already
    /// observed: an older epoch of the same authority is a rollback, and a
    /// mutation built on it would commit over the history it lost, even when
    /// the target's revisions still match. A journal at or past the observed
    /// epoch is adopted. Every mutation path loads its journal through here.
    fn load_observed_journal<'session>(
        &self,
        session: &mut (dyn CredentialMutationSession + 'session),
        set_id: &CredentialSetId,
    ) -> Result<AuthorityJournal, CredentialError> {
        let journal = session
            .load_journal()
            .map_err(|failure| self.map_store_failure(failure, set_id))?;
        self.reconcile_authoritative_journal(&journal, set_id)?;
        Ok(journal)
    }

    fn active_readback_is_commit_unknown(
        &self,
        failure: CredentialStoreFailure,
        set_id: &CredentialSetId,
    ) -> CredentialError {
        if failure == CredentialStoreFailure::StalledWorker {
            self.worker.mark_stalled();
        }
        CredentialStoreFailure::CommitUnknown.into_public(Some(set_id.clone()))
    }

    fn proposed_activation_record_matches(
        record: &CredentialRecordEnvelope,
        prepared: &PreparedCredentialActivation,
    ) -> bool {
        record.set_id == prepared.set_id
            && record.revision == prepared.proposed_revision
            && record.operation_id == prepared.operation_id
            && matches!(
                &record.payload,
                CredentialRecordPayload::Present { auth_method_id, .. }
                    if *auth_method_id == prepared.auth_method_id
            )
    }

    fn pending_activation_matches_prepared(
        pending: &PendingSettingsActivation,
        prepared: &PreparedCredentialActivation,
    ) -> bool {
        pending.operation_id == prepared.operation_id
            && pending.idempotency_token == prepared.idempotency_token
            && pending.set_id == prepared.set_id
            && pending.auth_method_id == prepared.auth_method_id
            && pending.expected_revision == prepared.expected_revision
            && pending.proposed_revision == prepared.proposed_revision
            && pending.expected_settings_revision == prepared.expected_settings_revision
            && pending.proposed_settings_revision == prepared.proposed_settings_revision
            && pending.expected_global_epoch == prepared.expected_global_epoch
            && pending.proposed_global_epoch == prepared.proposed_global_epoch
    }

    fn prepared_activation_epoch_is_authoritative(
        journal: &AuthorityJournal,
        prepared: &PreparedCredentialActivation,
    ) -> bool {
        journal.global_epoch == prepared.expected_global_epoch
            && prepared.expected_global_epoch.checked_add(1) == Some(prepared.proposed_global_epoch)
            && journal
                .pending_activation
                .as_ref()
                .is_some_and(|pending| Self::pending_activation_matches_prepared(pending, prepared))
    }

    fn require_authoritative_prepared_activation(
        journal: &AuthorityJournal,
        prepared: &PreparedCredentialActivation,
    ) -> Result<(), ScopedRefusal> {
        if Self::prepared_activation_epoch_is_authoritative(journal, prepared) {
            return Ok(());
        }
        Err(Self::set_recovery_required(&prepared.set_id))
    }

    /// Whether an activation at `stage` may still be aborted: its
    /// credential has not taken effect as far as the journal records. Once
    /// the journal records the credential written (`CleanupPending`) or the
    /// activation left for recovery (`RecoveryRequired`), only recovery may
    /// settle it.
    fn activation_is_abortable(stage: CredentialActivationStage) -> bool {
        matches!(
            stage,
            CredentialActivationStage::Staged
                | CredentialActivationStage::SettingsPending
                | CredentialActivationStage::CredentialPending
        )
    }

    /// Adapter completion signal for an OS call that previously crossed its
    /// deadline. A timeout alone never clears the stalled admission gate.
    pub(crate) fn complete_stalled_operation(&self, operation_id: &CredentialOperationId) -> bool {
        self.worker.complete_stalled_operation(operation_id)
    }

    fn recovery_required(set_id: &CredentialSetId) -> CredentialError {
        content_free_error(
            CredentialErrorCode::RecoveryRequired,
            CredentialSafeRecoveryAction::Reconcile,
            Some(set_id.clone()),
        )
    }

    /// `set_id` needs reconciling, decided from its own state in a journal
    /// adopted from the authority; the rest of the store is unaffected.
    fn set_recovery_required(set_id: &CredentialSetId) -> ScopedRefusal {
        ScopedRefusal::set(Self::recovery_required(set_id))
    }

    /// A set's own record that does not decode: set-scoped.
    fn decode_set_record(
        encoded: &EncodedCredentialRecord,
    ) -> Result<CredentialRecordEnvelope, ScopedRefusal> {
        CredentialRecordEnvelope::decode(encoded).map_err(ScopedRefusal::set)
    }

    /// A set's own record that names another set or auth method: set-scoped.
    fn corrupt_set_record(set_id: &CredentialSetId) -> ScopedRefusal {
        ScopedRefusal::set(content_free_error(
            CredentialErrorCode::CorruptRecord,
            CredentialSafeRecoveryAction::Reconcile,
            Some(set_id.clone()),
        ))
    }

    /// Whether `journal` lets `set_id`'s active record be read for use: the
    /// set is known and no mutation of it is in flight, except a staged
    /// settings activation, whose expected record stays usable until it
    /// commits.
    fn journal_allows_entry_read(journal: &AuthorityJournal, set_id: &CredentialSetId) -> bool {
        let Some(set) = journal.set_state(set_id) else {
            return false;
        };
        let pending = journal.pending_activation.as_ref();
        match set.recovery_state {
            CredentialSetRecoveryState::None => {
                pending.is_none_or(|pending| pending.set_id != *set_id)
            }
            CredentialSetRecoveryState::PendingIntent => pending.is_some_and(|pending| {
                pending.set_id == *set_id && pending.stage == CredentialActivationStage::Staged
            }),
            CredentialSetRecoveryState::RecordJournalMismatch
            | CredentialSetRecoveryState::CommitUnknown => false,
        }
    }

    /// Whether `journal`'s state for `set_id` is what its active `record`
    /// holds: no revision for no record, and otherwise the record's revision
    /// and kind, a configured set for a present record and a tombstoned one
    /// for a tombstone. Every read of a set's active record and every write
    /// over it decides on this, so a record a read refuses is never written
    /// over either.
    fn journal_matches_record(
        journal: &AuthorityJournal,
        set_id: &CredentialSetId,
        record: Option<&CredentialRecordEnvelope>,
    ) -> bool {
        let set = journal.set_state(set_id);
        match (set, record) {
            (set, None) => set.and_then(|set| set.revision.as_ref()).is_none(),
            (Some(set), Some(record)) => {
                set.revision.as_ref() == Some(&record.revision)
                    && matches!(
                        (set.record_state, record.is_tombstone()),
                        (CredentialSetRecordState::Configured, false)
                            | (CredentialSetRecordState::Tombstoned, true)
                    )
            }
            (None, Some(_)) => false,
        }
    }

    /// Reads `set_id`'s active record in `session` and returns its revision
    /// once the record names `set_id` and agrees with `journal` (see
    /// [`Self::journal_matches_record`]); one that disagrees refuses the
    /// set, before any write.
    fn read_agreed_revision(
        &self,
        session: &mut (dyn CredentialMutationSession + '_),
        journal: &AuthorityJournal,
        set_id: &CredentialSetId,
    ) -> Result<Option<CredentialRevision>, ScopedRefusal> {
        let active = session
            .read_active(set_id)
            .map_err(|failure| self.map_set_failure(failure, set_id))?;
        let record = active.as_ref().map(Self::decode_set_record).transpose()?;
        if record
            .as_ref()
            .is_some_and(|record| record.set_id != *set_id)
        {
            return Err(Self::corrupt_set_record(set_id));
        }
        if !Self::journal_matches_record(journal, set_id, record.as_ref()) {
            return Err(Self::set_recovery_required(set_id));
        }
        Ok(record.map(|record| record.revision))
    }

    /// Whether `record` is the one `journal` commits for `set_id` and may be
    /// handed out.
    fn journal_allows_resolution(
        journal: &AuthorityJournal,
        set_id: &CredentialSetId,
        record: &CredentialRecordEnvelope,
    ) -> bool {
        let Some(set) = journal.set_state(set_id) else {
            return false;
        };
        let state_matches = Self::journal_matches_record(journal, set_id, Some(record));
        let pending = journal.pending_activation.as_ref();
        let recovery_allows = match set.recovery_state {
            CredentialSetRecoveryState::None => {
                pending.is_none_or(|pending| pending.set_id != *set_id)
            }
            CredentialSetRecoveryState::PendingIntent => pending.is_some_and(|pending| {
                pending.set_id == *set_id
                    && pending.expected_revision.as_ref() == Some(&record.revision)
                    && pending.stage == CredentialActivationStage::Staged
            }),
            CredentialSetRecoveryState::RecordJournalMismatch
            | CredentialSetRecoveryState::CommitUnknown => false,
        };
        state_matches && recovery_allows
    }

    /// Explicit, user-invoked repair of native records the authority journal
    /// does not track: an orphaned staging record and its guard, a guard in
    /// the format written before guards named their operation, or staging
    /// that survived a lost journal publication. No ordinary operation calls
    /// it. It is decided on the journal the store reads under its lock,
    /// which this service adopts before any record is touched, so a later
    /// failure cannot leave it deciding on an older journal than one it
    /// acted on; a journal older than the one this service observed is
    /// refused instead, since it can omit staging that is still in use. The
    /// staging of every activation this service observed and has not seen
    /// settled is kept as well. It changes no journal, so it emits no event.
    pub(crate) fn repair_untracked_records(
        &self,
    ) -> Result<Vec<UntrackedRecordRepair>, CredentialError> {
        let operation_id = self.token_source.next_operation_id();
        let _permit = self.worker.admit_for(&operation_id, None)?;
        let observed = self
            .observed_activations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        self.store
            .repair_untracked_records(&observed, &|journal| {
                self.cache_journal(journal.clone(), JournalOrigin::Authority)
            })
            .map_err(|failure| {
                if failure == CredentialStoreFailure::StalledWorker {
                    self.worker.mark_stalled();
                }
                failure.into_public(None)
            })?
            .ok_or_else(|| {
                content_free_error(
                    CredentialErrorCode::RecoveryRequired,
                    CredentialSafeRecoveryAction::Reconcile,
                    None,
                )
            })
    }

    /// The authority the store under this service is bound to. Internal;
    /// never shown or logged.
    pub(crate) fn authority_instance(&self) -> &str {
        self.store.authority_instance()
    }

    pub(crate) fn resolve_for_use(
        &self,
        request: CredentialUseRequest,
    ) -> Result<CredentialResolution, CredentialError> {
        self.resolve_for_use_scoped(request)
            .map_err(|refusal| refusal.error)
    }

    /// [`Self::resolve_for_use`] with the scope of a refusal: a refusal
    /// decided from the set's state in the journal read under the lock, or
    /// from its record, is set-scoped.
    pub(crate) fn resolve_for_use_scoped(
        &self,
        request: CredentialUseRequest,
    ) -> Result<CredentialResolution, ScopedRefusal> {
        let CredentialSetId::BuiltIn(built_in_set_id) = &request.set_id else {
            return Err(content_free_error(
                CredentialErrorCode::AudienceNotAllowed,
                CredentialSafeRecoveryAction::None,
                Some(request.set_id),
            )
            .into());
        };
        let policy = CREDENTIAL_USE_POLICIES.iter().find(|policy| {
            policy.set_id == *built_in_set_id
                && policy.consumer_id == request.consumer_id
                && policy.auth_method_id == request.auth_method_id
                && policy.purpose == request.purpose
                && matches!(
                    policy.decision,
                    CredentialUsePolicyDecisionDefinition::Authorized { .. }
                )
                && credential_use_policy_allows_audience(policy, &request.audience)
        });
        let Some(policy) = policy else {
            return Err(content_free_error(
                CredentialErrorCode::AudienceNotAllowed,
                CredentialSafeRecoveryAction::None,
                Some(request.set_id),
            )
            .into());
        };

        if matches!(
            request.auth_method_id,
            AuthMethodId::GoogleServiceAccountFile
                | AuthMethodId::AwsProfile
                | AuthMethodId::AwsDefaultChain
        ) {
            return Ok(CredentialResolution::NonStore(NonStoreAuthority {
                set_id: request.set_id,
                auth_method_id: request.auth_method_id,
                purpose: request.purpose,
                active_use_action: policy.active_use_action,
            }));
        }

        if !matches!(
            request.auth_method_id,
            AuthMethodId::ApiKey | AuthMethodId::AwsStatic
        ) {
            return Err(content_free_error(
                CredentialErrorCode::AudienceNotAllowed,
                CredentialSafeRecoveryAction::None,
                Some(request.set_id),
            )
            .into());
        }

        let operation_id = self.token_source.next_operation_id();
        let _permit = self.worker.admit(&operation_id, &request.set_id)?;
        // The decision is made on the journal read under the same lock as the
        // record, never on the cache alone: the cache may predate another
        // process's persisted intent, or still hold pending state that
        // process has since recovered from. A journal that refuses the read,
        // or is older than the one this service observed, is decided before
        // the record is requested.
        let read = self
            .store
            .read_active(&request.set_id, &|journal| {
                journal.global_epoch
                    >= self
                        .journal
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .global_epoch
                    && Self::journal_allows_entry_read(journal, &request.set_id)
            })
            .map_err(|failure| self.map_store_failure(failure, &request.set_id))?;
        let journal = read.journal;
        self.reconcile_authoritative_journal(&journal, &request.set_id)?;
        if !Self::journal_allows_entry_read(&journal, &request.set_id) {
            return Err(Self::set_recovery_required(&request.set_id));
        }
        let encoded = read.record.ok_or_else(|| {
            content_free_error(
                CredentialErrorCode::Missing,
                CredentialSafeRecoveryAction::ReenterCredential,
                Some(request.set_id.clone()),
            )
        })?;
        let record = Self::decode_set_record(&encoded)?;
        if record.set_id != request.set_id {
            return Err(Self::corrupt_set_record(&request.set_id));
        }
        if !Self::journal_allows_resolution(&journal, &request.set_id, &record) {
            return Err(Self::set_recovery_required(&request.set_id));
        }
        if record.is_tombstone() {
            return Err(content_free_error(
                CredentialErrorCode::Missing,
                CredentialSafeRecoveryAction::ReenterCredential,
                Some(request.set_id),
            )
            .into());
        }
        let revision = record.revision.clone();
        let Some((auth_method_id, material)) = record.into_present() else {
            unreachable!("tombstone returned above")
        };
        if auth_method_id != request.auth_method_id {
            return Err(Self::corrupt_set_record(&request.set_id));
        }
        Ok(CredentialResolution::Stored(CredentialLease {
            set_id: request.set_id,
            revision,
            material,
        }))
    }

    pub(crate) fn replace_set(
        &self,
        request: ReplaceCredentialSet,
    ) -> Result<CredentialMutationReceipt, CredentialError> {
        self.replace_set_scoped(request)
            .map_err(|refusal| refusal.error)
    }

    /// [`Self::replace_set`] with the scope of a refusal.
    pub(crate) fn replace_set_scoped(
        &self,
        request: ReplaceCredentialSet,
    ) -> Result<CredentialMutationReceipt, ScopedRefusal> {
        Self::require_core_managed_set(&request.set_id)?;
        let operation_id = self.token_source.next_operation_id();
        let new_revision = self.token_source.next_revision();
        let record = CredentialRecordEnvelope::present(
            request.set_id.clone(),
            request.auth_method_id,
            new_revision.clone(),
            operation_id.clone(),
            request.material,
        )?;
        let encoded = record.encode()?;
        let expected_readback = encoded.copy_for_boundary();
        let _permit = self.worker.admit(&operation_id, &request.set_id)?;

        let (committed_journal, receipt) = {
            let mut session = self
                .store
                .begin_mutation(&operation_id, &request.set_id)
                .map_err(|failure| self.map_store_failure(failure, &request.set_id))?;
            let mut journal = self.load_observed_journal(session.as_mut(), &request.set_id)?;

            if let Some(previous) = journal.idempotency_entry(&request.idempotency_token) {
                if previous.set_id == request.set_id
                    && previous.mutation_kind == CredentialMutationKind::Replace
                    && previous.expected_revision == request.expected_revision
                {
                    return Ok(previous.receipt.clone());
                }
                Self::ensure_target_has_no_pending_mutation(&journal, &request.set_id)?;
                return Err(content_free_error(
                    CredentialErrorCode::Conflict,
                    CredentialSafeRecoveryAction::Retry,
                    Some(request.set_id),
                )
                .into());
            }
            Self::ensure_target_has_no_pending_mutation(&journal, &request.set_id)?;
            let committed_epoch = Self::next_committed_epoch(&journal, &request.set_id)?;

            let current_revision =
                self.read_agreed_revision(session.as_mut(), &journal, &request.set_id)?;
            if request.expected_revision != current_revision {
                return Err(CredentialStoreFailure::RevisionConflict
                    .into_public(Some(request.set_id))
                    .into());
            }

            journal.pending_intents.push(PendingCredentialIntent {
                operation_id: operation_id.clone(),
                idempotency_token: request.idempotency_token.clone(),
                set_id: request.set_id.clone(),
                mutation_kind: CredentialMutationKind::Replace,
                expected_revision: current_revision.clone(),
                proposed_revision: new_revision.clone(),
                recovery_state: CredentialSetRecoveryState::PendingIntent,
            });
            if let Some(set) = journal.set_state_mut(&request.set_id) {
                set.recovery_state = CredentialSetRecoveryState::PendingIntent;
            }
            session
                .persist_intent(&journal)
                .map_err(|failure| self.map_store_failure(failure, &request.set_id))?;
            self.cache_journal(journal.clone(), JournalOrigin::ThisService);
            session
                .replace_active(&request.set_id, encoded)
                .map_err(|failure| self.map_store_failure(failure, &request.set_id))?;
            let readback = session
                .readback_active(&request.set_id)
                .map_err(|failure| {
                    self.active_readback_is_commit_unknown(failure, &request.set_id)
                })?;
            verify_exact_store_readback(&expected_readback, readback.as_ref())
                .map_err(|failure| failure.into_public(Some(request.set_id.clone())))?;

            let result_code = if current_revision.is_some() {
                CredentialMutationResultCode::Replaced
            } else {
                CredentialMutationResultCode::Created
            };
            let receipt = CredentialMutationReceipt {
                operation_id: operation_id.clone(),
                idempotency_token: request.idempotency_token.clone(),
                set_id: request.set_id.clone(),
                previous_revision: current_revision.clone(),
                new_revision: Some(new_revision.clone()),
                result_code,
                recovery_action: CredentialSafeRecoveryAction::None,
            };
            journal
                .pending_intents
                .retain(|intent| intent.operation_id != operation_id);
            journal.backend.availability = CredentialBackendAvailability::Available;
            let Some(set) = journal.set_state_mut(&request.set_id) else {
                return Err(content_free_error(
                    CredentialErrorCode::InvalidCredentialSet,
                    CredentialSafeRecoveryAction::ReenterCredential,
                    Some(request.set_id),
                )
                .into());
            };
            set.record_state = CredentialSetRecordState::Configured;
            set.source = CredentialSetSource::NativeV2;
            set.revision = Some(new_revision);
            set.recovery_state = CredentialSetRecoveryState::None;
            set.pending_activation = false;
            journal.record_idempotency(IdempotencyJournalEntry {
                idempotency_token: request.idempotency_token,
                set_id: request.set_id,
                mutation_kind: CredentialMutationKind::Replace,
                expected_revision: current_revision,
                receipt: receipt.clone(),
            });
            journal.global_epoch = committed_epoch;
            session.commit_journal(&journal).map_err(|failure| {
                if failure == CredentialStoreFailure::CommitUnknown {
                    self.remember_uncertain_commit(&receipt, committed_epoch);
                }
                CredentialStoreFailure::CommitUnknown.into_public(Some(receipt.set_id.clone()))
            })?;
            (journal, receipt)
        };

        let global_epoch = committed_journal.global_epoch;
        self.cache_journal(committed_journal, JournalOrigin::ThisService);
        self.publish_committed_change(receipt.clone(), global_epoch);
        Ok(receipt)
    }

    pub(crate) fn delete_set(
        &self,
        request: DeleteCredentialSet,
    ) -> Result<CredentialMutationReceipt, CredentialError> {
        self.delete_set_scoped(request)
            .map_err(|refusal| refusal.error)
    }

    /// [`Self::delete_set`] with the scope of a refusal.
    pub(crate) fn delete_set_scoped(
        &self,
        request: DeleteCredentialSet,
    ) -> Result<CredentialMutationReceipt, ScopedRefusal> {
        Self::require_core_managed_set(&request.set_id)?;
        let operation_id = self.token_source.next_operation_id();
        let new_revision = self.token_source.next_revision();
        let encoded = CredentialRecordEnvelope::tombstone(
            request.set_id.clone(),
            new_revision.clone(),
            operation_id.clone(),
        )
        .encode()?;
        let expected_readback = encoded.copy_for_boundary();
        let _permit = self.worker.admit(&operation_id, &request.set_id)?;

        let (committed_journal, receipt) = {
            let mut session = self
                .store
                .begin_mutation(&operation_id, &request.set_id)
                .map_err(|failure| self.map_store_failure(failure, &request.set_id))?;
            let mut journal = self.load_observed_journal(session.as_mut(), &request.set_id)?;

            if let Some(previous) = journal.idempotency_entry(&request.idempotency_token) {
                if previous.set_id == request.set_id
                    && previous.mutation_kind == CredentialMutationKind::Delete
                    && previous.expected_revision == request.expected_revision
                {
                    return Ok(previous.receipt.clone());
                }
                Self::ensure_target_has_no_pending_mutation(&journal, &request.set_id)?;
                return Err(content_free_error(
                    CredentialErrorCode::Conflict,
                    CredentialSafeRecoveryAction::Retry,
                    Some(request.set_id),
                )
                .into());
            }
            Self::ensure_target_has_no_pending_mutation(&journal, &request.set_id)?;
            let committed_epoch = Self::next_committed_epoch(&journal, &request.set_id)?;

            let current_revision =
                self.read_agreed_revision(session.as_mut(), &journal, &request.set_id)?;
            if request.expected_revision != current_revision {
                return Err(CredentialStoreFailure::RevisionConflict
                    .into_public(Some(request.set_id))
                    .into());
            }
            if current_revision.is_none() {
                return Err(CredentialStoreFailure::Missing
                    .into_public(Some(request.set_id))
                    .into());
            }

            journal.pending_intents.push(PendingCredentialIntent {
                operation_id: operation_id.clone(),
                idempotency_token: request.idempotency_token.clone(),
                set_id: request.set_id.clone(),
                mutation_kind: CredentialMutationKind::Delete,
                expected_revision: current_revision.clone(),
                proposed_revision: new_revision.clone(),
                recovery_state: CredentialSetRecoveryState::PendingIntent,
            });
            if let Some(set) = journal.set_state_mut(&request.set_id) {
                set.recovery_state = CredentialSetRecoveryState::PendingIntent;
            }
            session
                .persist_intent(&journal)
                .map_err(|failure| self.map_store_failure(failure, &request.set_id))?;
            self.cache_journal(journal.clone(), JournalOrigin::ThisService);
            session
                .replace_active(&request.set_id, encoded)
                .map_err(|failure| self.map_store_failure(failure, &request.set_id))?;
            let readback = session
                .readback_active(&request.set_id)
                .map_err(|failure| {
                    self.active_readback_is_commit_unknown(failure, &request.set_id)
                })?;
            verify_exact_store_readback(&expected_readback, readback.as_ref())
                .map_err(|failure| failure.into_public(Some(request.set_id.clone())))?;

            let receipt = CredentialMutationReceipt {
                operation_id: operation_id.clone(),
                idempotency_token: request.idempotency_token.clone(),
                set_id: request.set_id.clone(),
                previous_revision: current_revision.clone(),
                new_revision: Some(new_revision.clone()),
                result_code: CredentialMutationResultCode::Tombstoned,
                recovery_action: CredentialSafeRecoveryAction::None,
            };
            journal
                .pending_intents
                .retain(|intent| intent.operation_id != operation_id);
            journal.global_epoch = committed_epoch;
            journal.backend.availability = CredentialBackendAvailability::Available;
            let Some(set) = journal.set_state_mut(&request.set_id) else {
                return Err(content_free_error(
                    CredentialErrorCode::InvalidCredentialSet,
                    CredentialSafeRecoveryAction::ReenterCredential,
                    Some(request.set_id),
                )
                .into());
            };
            set.record_state = CredentialSetRecordState::Tombstoned;
            set.source = CredentialSetSource::NativeV2;
            set.revision = Some(new_revision);
            set.recovery_state = CredentialSetRecoveryState::None;
            set.pending_activation = false;
            journal.record_idempotency(IdempotencyJournalEntry {
                idempotency_token: request.idempotency_token,
                set_id: request.set_id,
                mutation_kind: CredentialMutationKind::Delete,
                expected_revision: current_revision,
                receipt: receipt.clone(),
            });
            session.commit_journal(&journal).map_err(|failure| {
                if failure == CredentialStoreFailure::CommitUnknown {
                    self.remember_uncertain_commit(&receipt, committed_epoch);
                }
                CredentialStoreFailure::CommitUnknown.into_public(Some(receipt.set_id.clone()))
            })?;
            (journal, receipt)
        };

        let global_epoch = committed_journal.global_epoch;
        self.cache_journal(committed_journal, JournalOrigin::ThisService);
        self.publish_committed_change(receipt.clone(), global_epoch);
        Ok(receipt)
    }

    pub(crate) fn prepare_settings_activation(
        &self,
        request: PrepareCredentialActivation,
    ) -> Result<PreparedCredentialActivation, CredentialError> {
        self.prepare_settings_activation_scoped(request)
            .map_err(|refusal| refusal.error)
    }

    /// [`Self::prepare_settings_activation`] with the scope of a refusal. A
    /// staging record the journal does not track refuses staging for its
    /// set only (`CorruptRecord`, set-scoped).
    pub(crate) fn prepare_settings_activation_scoped(
        &self,
        request: PrepareCredentialActivation,
    ) -> Result<PreparedCredentialActivation, ScopedRefusal> {
        Self::require_core_managed_set(&request.set_id)?;
        if request.proposed_settings_revision <= request.expected_settings_revision {
            return Err(content_free_error(
                CredentialErrorCode::Conflict,
                CredentialSafeRecoveryAction::Retry,
                Some(request.set_id),
            )
            .into());
        }
        let operation_id = self.token_source.next_operation_id();
        let proposed_revision = self.token_source.next_revision();
        let encoded = CredentialRecordEnvelope::present(
            request.set_id.clone(),
            request.auth_method_id,
            proposed_revision.clone(),
            operation_id.clone(),
            request.material,
        )?
        .encode()?;
        let expected_staging = encoded.copy_for_boundary();
        let _permit = self.worker.admit(&operation_id, &request.set_id)?;

        let (committed_journal, expected_global_epoch, proposed_global_epoch) = {
            let mut session = self
                .store
                .begin_mutation(&operation_id, &request.set_id)
                .map_err(|failure| self.map_store_failure(failure, &request.set_id))?;
            let mut journal = self.load_observed_journal(session.as_mut(), &request.set_id)?;
            if journal.pending_activation.is_some() || !journal.pending_intents.is_empty() {
                return Err(CredentialStoreFailure::OperationInProgress
                    .into_public(Some(request.set_id))
                    .into());
            }
            Self::ensure_target_has_no_pending_mutation(&journal, &request.set_id)?;
            let expected_global_epoch = journal.global_epoch;
            let proposed_global_epoch = Self::next_committed_epoch(&journal, &request.set_id)?;

            let current_revision =
                self.read_agreed_revision(session.as_mut(), &journal, &request.set_id)?;
            if request.expected_revision != current_revision {
                return Err(CredentialStoreFailure::RevisionConflict
                    .into_public(Some(request.set_id))
                    .into());
            }

            journal.pending_intents.push(PendingCredentialIntent {
                operation_id: operation_id.clone(),
                idempotency_token: request.idempotency_token.clone(),
                set_id: request.set_id.clone(),
                mutation_kind: CredentialMutationKind::Activate,
                expected_revision: current_revision,
                proposed_revision: proposed_revision.clone(),
                recovery_state: CredentialSetRecoveryState::PendingIntent,
            });
            journal.pending_activation = Some(PendingSettingsActivation {
                operation_id: operation_id.clone(),
                idempotency_token: request.idempotency_token.clone(),
                set_id: request.set_id.clone(),
                auth_method_id: request.auth_method_id,
                expected_revision: request.expected_revision.clone(),
                proposed_revision: proposed_revision.clone(),
                expected_settings_revision: request.expected_settings_revision,
                proposed_settings_revision: request.proposed_settings_revision,
                expected_global_epoch,
                proposed_global_epoch,
                stage: CredentialActivationStage::Staged,
            });
            if let Some(set) = journal.set_state_mut(&request.set_id) {
                set.pending_activation = true;
                set.recovery_state = CredentialSetRecoveryState::PendingIntent;
            }
            session
                .persist_intent(&journal)
                .map_err(|failure| self.map_store_failure(failure, &request.set_id))?;
            self.cache_journal(journal.clone(), JournalOrigin::ThisService);
            session
                .write_staging(&operation_id, &request.set_id, encoded)
                .map_err(|failure| self.map_set_failure(failure, &request.set_id))?;
            let readback = session
                .read_staging(&operation_id, &request.set_id)
                .map_err(|_| {
                    CredentialStoreFailure::CommitUnknown.into_public(Some(request.set_id.clone()))
                })?;
            verify_exact_store_readback(&expected_staging, readback.as_ref())
                .map_err(|failure| failure.into_public(Some(request.set_id.clone())))?;
            session
                .commit_journal(&journal)
                .map_err(|failure| self.map_store_failure(failure, &request.set_id))?;
            (journal, expected_global_epoch, proposed_global_epoch)
        };

        self.cache_journal(committed_journal, JournalOrigin::ThisService);
        Ok(PreparedCredentialActivation {
            operation_id,
            idempotency_token: request.idempotency_token,
            set_id: request.set_id,
            auth_method_id: request.auth_method_id,
            expected_revision: request.expected_revision,
            proposed_revision,
            expected_settings_revision: request.expected_settings_revision,
            proposed_settings_revision: request.proposed_settings_revision,
            expected_global_epoch,
            proposed_global_epoch,
        })
    }

    pub(crate) fn commit_settings_activation(
        &self,
        prepared: PreparedCredentialActivation,
    ) -> Result<CredentialMutationReceipt, CredentialError> {
        self.commit_settings_activation_scoped(prepared)
            .map_err(|refusal| refusal.error)
    }

    /// [`Self::commit_settings_activation`] with the scope of a refusal. An
    /// activation that needs reconciling is set-scoped: it is about this
    /// activation of this set. The flow runs only from `Staged`: a retry of
    /// an activation that already took a step is refused, with nothing
    /// changed, and left for [`Self::recover_settings_activation`], which
    /// can tell what took effect. A step that finds the activation moved
    /// on, by another service's recovery or abort, stops the flow with
    /// nothing changed: that service decides it now.
    pub(crate) fn commit_settings_activation_scoped(
        &self,
        prepared: PreparedCredentialActivation,
    ) -> Result<CredentialMutationReceipt, ScopedRefusal> {
        let generation = match self.advance_activation_stage(
            &prepared,
            CredentialActivationStage::Staged,
            CredentialActivationStage::SettingsPending,
        )? {
            StageAdvance::Begun(generation) => generation,
            StageAdvance::Done => unreachable!("leaving `Staged` reads the settings generation"),
            StageAdvance::Mismatch(mismatch) => {
                return Err(
                    match self
                        .abort_settings_activation(&prepared, CredentialActivationStage::Staged)
                    {
                        Ok(()) => mismatch,
                        Err(aborted) => {
                            Self::left_for_recovery(mismatch.wider(Some(aborted)), &prepared.set_id)
                        }
                    },
                );
            }
            StageAdvance::Moved => return Err(Self::set_recovery_required(&prepared.set_id)),
        };
        if let Err(failure) = self.settings_activation.persist_pending_settings(
            &prepared.operation_id,
            &prepared.set_id,
            prepared.expected_settings_revision,
            prepared.proposed_settings_revision,
            generation,
        ) {
            let refusal = ScopedRefusal::from(self.map_store_failure(failure, &prepared.set_id));
            if refusal.reach() == RefusalReach::Terminal {
                return Err(refusal.wider(
                    self.mark_activation_recovery_required(
                        &prepared,
                        CredentialActivationStage::SettingsPending,
                    )
                    .err(),
                ));
            }
            return Err(self.compensate(
                &prepared,
                refusal,
                CredentialActivationStage::SettingsPending,
            ));
        }
        if let Err(failure) = self
            .settings_activation
            .verify_pending_settings(&prepared.operation_id, prepared.proposed_settings_revision)
        {
            let refusal = ScopedRefusal::from(self.map_store_failure(failure, &prepared.set_id));
            return Err(self.compensate(
                &prepared,
                refusal,
                CredentialActivationStage::SettingsPending,
            ));
        }
        match self.advance_activation_stage(
            &prepared,
            CredentialActivationStage::SettingsPending,
            CredentialActivationStage::CredentialPending,
        ) {
            Ok(StageAdvance::Done | StageAdvance::Begun(_)) => {}
            Ok(StageAdvance::Moved | StageAdvance::Mismatch(_)) => {
                return Err(Self::set_recovery_required(&prepared.set_id));
            }
            Err(refusal) => {
                return Err(self.compensate(
                    &prepared,
                    refusal,
                    CredentialActivationStage::SettingsPending,
                ));
            }
        }

        match self.commit_active_activation(&prepared) {
            Ok(receipt) => self.complete_activation_cleanup(&prepared, receipt),
            Err(refusal) if refusal.reach() == RefusalReach::Terminal => Err(refusal.wider(
                self.mark_activation_recovery_required(
                    &prepared,
                    CredentialActivationStage::CredentialPending,
                )
                .err(),
            )),
            Err(refusal) => Err(self.compensate(
                &prepared,
                refusal,
                CredentialActivationStage::CredentialPending,
            )),
        }
    }

    /// Aborts an activation that `refusal` stopped at `stage`, before its
    /// credential took effect; the abort restores the settings backup and
    /// advances the settings fencing generation in its session (see
    /// [`Self::abort_settings_activation`]). Returns `refusal`. When the
    /// abort fails too, or finds the activation moved on, the activation is
    /// marked for recovery from `stage` and left for recovery as far as the
    /// widest failure met reaches (see [`Self::left_for_recovery`]).
    fn compensate(
        &self,
        prepared: &PreparedCredentialActivation,
        refusal: ScopedRefusal,
        stage: CredentialActivationStage,
    ) -> ScopedRefusal {
        match self.abort_settings_activation(prepared, stage) {
            Ok(()) => refusal,
            Err(aborted) => Self::left_for_recovery(
                aborted
                    .wider(
                        self.mark_activation_recovery_required(prepared, stage)
                            .err(),
                    )
                    .wider(Some(refusal)),
                &prepared.set_id,
            ),
        }
    }

    /// The refusal for an activation left for recovery after `met`, which
    /// combines every failure met on the way (see [`ScopedRefusal::wider`]).
    /// An unknown outcome or a stalled worker stays as it is, terminal;
    /// anything else is `RecoveryRequired`, store-scoped when `met` reaches
    /// the store and set-scoped otherwise. Every path that leaves an
    /// activation for recovery after a failure builds its refusal here, so
    /// none narrows what it met or hides that the activation needs recovery.
    fn left_for_recovery(met: ScopedRefusal, set_id: &CredentialSetId) -> ScopedRefusal {
        match met.reach() {
            RefusalReach::Terminal => met,
            RefusalReach::Store => Self::recovery_required(set_id).into(),
            RefusalReach::Request => Self::set_recovery_required(set_id),
        }
    }

    /// A store or settings failure while an activation is settled: the
    /// activation is left for recovery (see [`Self::left_for_recovery`]).
    /// `scope` is the failure's own: one set's records, or the authority's
    /// journal or the settings, which no one set owns.
    fn settle_failure(
        &self,
        failure: CredentialStoreFailure,
        set_id: &CredentialSetId,
        scope: RefusalScope,
    ) -> ScopedRefusal {
        let met = ScopedRefusal {
            error: self.map_store_failure(failure, set_id),
            scope,
        };
        Self::left_for_recovery(met, set_id)
    }

    /// Moves `prepared`'s activation from stage `from` to `to` in one
    /// session, a compare-and-set: when the journal no longer holds this
    /// activation, or holds it at another stage, nothing changes and the
    /// step reports [`StageAdvance::Moved`], so a stage this activation, or
    /// another service's recovery of it, has left is never entered again.
    /// Leaving `Staged`, before anything of the activation takes effect,
    /// the session first checks the set's active record and the staging
    /// record (see [`Self::check_staged_activation`]), so nothing is
    /// persisted before what it depends on is validated; a set-level
    /// mismatch there is [`StageAdvance::Mismatch`], with nothing changed.
    /// That session also reads the settings store's fencing generation,
    /// under the journal lock every restore runs under too (see
    /// [`CredentialSettingsActivationPort`]).
    fn advance_activation_stage(
        &self,
        prepared: &PreparedCredentialActivation,
        from: CredentialActivationStage,
        to: CredentialActivationStage,
    ) -> Result<StageAdvance, ScopedRefusal> {
        let _permit = self
            .worker
            .admit(&prepared.operation_id, &prepared.set_id)?;
        let (committed_journal, generation) = {
            let mut session = self
                .store
                .begin_mutation(&prepared.operation_id, &prepared.set_id)
                .map_err(|failure| self.map_store_failure(failure, &prepared.set_id))?;
            let mut journal = self.load_observed_journal(session.as_mut(), &prepared.set_id)?;
            if !Self::holds_activation_at(&journal, prepared, from) {
                return Ok(StageAdvance::Moved);
            }
            let generation = if from == CredentialActivationStage::Staged {
                match self.check_staged_activation(session.as_mut(), &journal, prepared) {
                    Ok(()) => {}
                    Err(refusal) if refusal.reach() == RefusalReach::Request => {
                        return Ok(StageAdvance::Mismatch(refusal));
                    }
                    Err(refusal) => return Err(refusal),
                }
                Some(
                    self.settings_activation
                        .settings_generation()
                        .map_err(|failure| {
                            ScopedRefusal::from(self.map_store_failure(failure, &prepared.set_id))
                        })?,
                )
            } else {
                None
            };
            let Some(pending) = journal.pending_activation.as_mut() else {
                unreachable!("the authoritative activation is pending")
            };
            pending.stage = to;
            if let Some(set) = journal.set_state_mut(&prepared.set_id) {
                set.pending_activation = true;
                set.recovery_state = CredentialSetRecoveryState::PendingIntent;
            }
            session
                .commit_journal(&journal)
                .map_err(|failure| self.map_store_failure(failure, &prepared.set_id))?;
            (journal, generation)
        };
        self.cache_journal(committed_journal, JournalOrigin::ThisService);
        Ok(generation.map_or(StageAdvance::Done, StageAdvance::Begun))
    }

    /// Whether `journal` holds `prepared`'s activation, at `stage`.
    fn holds_activation_at(
        journal: &AuthorityJournal,
        prepared: &PreparedCredentialActivation,
        stage: CredentialActivationStage,
    ) -> bool {
        Self::prepared_activation_epoch_is_authoritative(journal, prepared)
            && Self::activation_stage(journal) == Some(stage)
    }

    fn activation_stage(journal: &AuthorityJournal) -> Option<CredentialActivationStage> {
        journal
            .pending_activation
            .as_ref()
            .map(|pending| pending.stage)
    }

    /// Whether the set's active record is still the one `prepared` was
    /// prepared over and the staging record is the one it staged, read in
    /// `session`: the active record must name the set, agree with the
    /// journal in kind and revision, and be at the expected revision; the
    /// staging record must be this operation's proposed record for the set.
    fn check_staged_activation(
        &self,
        session: &mut (dyn CredentialMutationSession + '_),
        journal: &AuthorityJournal,
        prepared: &PreparedCredentialActivation,
    ) -> Result<(), ScopedRefusal> {
        if self.read_agreed_revision(session, journal, &prepared.set_id)?
            != prepared.expected_revision
        {
            return Err(CredentialStoreFailure::RevisionConflict
                .into_public(Some(prepared.set_id.clone()))
                .into());
        }
        let staged = session
            .read_staging(&prepared.operation_id, &prepared.set_id)
            .map_err(|failure| self.map_set_failure(failure, &prepared.set_id))?
            .ok_or_else(|| {
                CredentialStoreFailure::Missing.into_public(Some(prepared.set_id.clone()))
            })?;
        if !Self::proposed_activation_record_matches(&Self::decode_set_record(&staged)?, prepared) {
            return Err(Self::corrupt_set_record(&prepared.set_id));
        }
        Ok(())
    }

    fn commit_active_activation(
        &self,
        prepared: &PreparedCredentialActivation,
    ) -> Result<CredentialMutationReceipt, ScopedRefusal> {
        let _permit = self
            .worker
            .admit(&prepared.operation_id, &prepared.set_id)?;
        let (committed_journal, receipt) = {
            let mut session = self
                .store
                .begin_mutation(&prepared.operation_id, &prepared.set_id)
                .map_err(|failure| self.map_store_failure(failure, &prepared.set_id))?;
            let mut journal = self.load_observed_journal(session.as_mut(), &prepared.set_id)?;
            Self::require_authoritative_prepared_activation(&journal, prepared)?;
            if journal.pending_activation.as_ref().is_none_or(|pending| {
                pending.operation_id != prepared.operation_id
                    || pending.stage != CredentialActivationStage::CredentialPending
            }) {
                return Err(content_free_error(
                    CredentialErrorCode::Conflict,
                    CredentialSafeRecoveryAction::Reconcile,
                    Some(prepared.set_id.clone()),
                )
                .into());
            }
            let active_revision =
                self.read_agreed_revision(session.as_mut(), &journal, &prepared.set_id)?;
            if active_revision != prepared.expected_revision {
                return Err(CredentialStoreFailure::RevisionConflict
                    .into_public(Some(prepared.set_id.clone()))
                    .into());
            }
            let staged = session
                .read_staging(&prepared.operation_id, &prepared.set_id)
                .map_err(|failure| self.map_set_failure(failure, &prepared.set_id))?
                .ok_or_else(|| {
                    CredentialStoreFailure::Missing.into_public(Some(prepared.set_id.clone()))
                })?;
            let staged_record = Self::decode_set_record(&staged)?;
            if !Self::proposed_activation_record_matches(&staged_record, prepared) {
                return Err(Self::corrupt_set_record(&prepared.set_id));
            }
            let expected_readback = staged.copy_for_boundary();
            session
                .replace_active(&prepared.set_id, staged)
                .map_err(|failure| self.map_store_failure(failure, &prepared.set_id))?;
            let readback = session
                .readback_active(&prepared.set_id)
                .map_err(|failure| {
                    self.active_readback_is_commit_unknown(failure, &prepared.set_id)
                })?;
            verify_exact_store_readback(&expected_readback, readback.as_ref())
                .map_err(|failure| failure.into_public(Some(prepared.set_id.clone())))?;
            let receipt = CredentialMutationReceipt {
                operation_id: prepared.operation_id.clone(),
                idempotency_token: prepared.idempotency_token.clone(),
                set_id: prepared.set_id.clone(),
                previous_revision: active_revision.clone(),
                new_revision: Some(prepared.proposed_revision.clone()),
                result_code: if active_revision.is_some() {
                    CredentialMutationResultCode::Replaced
                } else {
                    CredentialMutationResultCode::Created
                },
                recovery_action: CredentialSafeRecoveryAction::None,
            };
            let Some(pending) = journal.pending_activation.as_mut() else {
                unreachable!("pending checked above")
            };
            pending.stage = CredentialActivationStage::CleanupPending;
            journal.backend.availability = CredentialBackendAvailability::Available;
            let Some(set) = journal.set_state_mut(&prepared.set_id) else {
                return Err(content_free_error(
                    CredentialErrorCode::InvalidCredentialSet,
                    CredentialSafeRecoveryAction::ReenterCredential,
                    Some(prepared.set_id.clone()),
                )
                .into());
            };
            set.record_state = CredentialSetRecordState::Configured;
            set.source = CredentialSetSource::NativeV2;
            set.revision = Some(prepared.proposed_revision.clone());
            set.recovery_state = CredentialSetRecoveryState::PendingIntent;
            set.pending_activation = true;
            session.commit_journal(&journal).map_err(|_| {
                CredentialStoreFailure::CommitUnknown.into_public(Some(prepared.set_id.clone()))
            })?;
            (journal, receipt)
        };
        self.cache_journal(committed_journal, JournalOrigin::ThisService);
        Ok(receipt)
    }

    fn complete_activation_cleanup(
        &self,
        prepared: &PreparedCredentialActivation,
        receipt: CredentialMutationReceipt,
    ) -> Result<CredentialMutationReceipt, ScopedRefusal> {
        let _permit = self
            .worker
            .admit(&prepared.operation_id, &prepared.set_id)?;
        let committed_journal = {
            let mut session = self
                .store
                .begin_mutation(&prepared.operation_id, &prepared.set_id)
                .map_err(|failure| self.map_store_failure(failure, &prepared.set_id))?;
            let mut journal = self.load_observed_journal(session.as_mut(), &prepared.set_id)?;
            Self::require_authoritative_prepared_activation(&journal, prepared)?;
            if journal.pending_activation.as_ref().is_none_or(|pending| {
                pending.operation_id != prepared.operation_id
                    || pending.stage != CredentialActivationStage::CleanupPending
            }) {
                return Err(Self::set_recovery_required(&prepared.set_id));
            }
            let active = session
                .read_active(&prepared.set_id)
                .map_err(|failure| self.map_set_failure(failure, &prepared.set_id))?
                .ok_or_else(|| Self::set_recovery_required(&prepared.set_id))?;
            let active_record = Self::decode_set_record(&active)?;
            if !Self::proposed_activation_record_matches(&active_record, prepared) {
                return Err(Self::set_recovery_required(&prepared.set_id));
            }
            if let Err(failure) = self.settings_activation.verify_committed_settings(
                &prepared.operation_id,
                prepared.proposed_settings_revision,
            ) {
                return Err(self.settle_failure(failure, &prepared.set_id, RefusalScope::Store));
            }
            if let Err(failure) = self
                .settings_activation
                .clear_pending_settings(&prepared.operation_id, prepared.proposed_settings_revision)
            {
                return Err(self.settle_failure(failure, &prepared.set_id, RefusalScope::Store));
            }
            session
                .delete_staging(&prepared.operation_id, &prepared.set_id)
                .map_err(|failure| {
                    self.settle_failure(failure, &prepared.set_id, RefusalScope::Set)
                })?;
            journal.pending_activation = None;
            journal
                .pending_intents
                .retain(|intent| intent.operation_id != prepared.operation_id);
            if let Some(set) = journal.set_state_mut(&prepared.set_id) {
                set.recovery_state = CredentialSetRecoveryState::None;
                set.pending_activation = false;
            }
            journal.record_idempotency(IdempotencyJournalEntry {
                idempotency_token: prepared.idempotency_token.clone(),
                set_id: prepared.set_id.clone(),
                mutation_kind: CredentialMutationKind::Activate,
                expected_revision: prepared.expected_revision.clone(),
                receipt: receipt.clone(),
            });
            journal.global_epoch = prepared.proposed_global_epoch;
            session.commit_journal(&journal).map_err(|failure| {
                if failure == CredentialStoreFailure::CommitUnknown {
                    self.remember_uncertain_commit(&receipt, prepared.proposed_global_epoch);
                }
                self.settle_failure(failure, &prepared.set_id, RefusalScope::Store)
            })?;
            journal
        };
        let global_epoch = committed_journal.global_epoch;
        self.cache_journal(committed_journal, JournalOrigin::ThisService);
        self.publish_committed_change(receipt.clone(), global_epoch);
        Ok(receipt)
    }

    /// Marks `prepared`'s activation for recovery, a compare-and-set from
    /// `from`, the stage the caller's decision was based on. `Ok(false)`,
    /// with nothing changed, when the journal no longer holds this
    /// activation at `from`: another service moved it on, and a stale mark
    /// never overwrites what it wrote.
    fn mark_activation_recovery_required(
        &self,
        prepared: &PreparedCredentialActivation,
        from: CredentialActivationStage,
    ) -> Result<bool, ScopedRefusal> {
        let _permit = self
            .worker
            .admit(&prepared.operation_id, &prepared.set_id)?;
        let recovery_journal = {
            let mut session = self
                .store
                .begin_mutation(&prepared.operation_id, &prepared.set_id)
                .map_err(|failure| self.map_store_failure(failure, &prepared.set_id))?;
            let mut journal = self.load_observed_journal(session.as_mut(), &prepared.set_id)?;
            if !Self::holds_activation_at(&journal, prepared, from) {
                return Ok(false);
            }
            let Some(pending) = journal.pending_activation.as_mut() else {
                unreachable!("the authoritative activation is pending")
            };
            pending.stage = CredentialActivationStage::RecoveryRequired;
            if let Some(set) = journal.set_state_mut(&prepared.set_id) {
                set.recovery_state = CredentialSetRecoveryState::CommitUnknown;
                set.pending_activation = true;
            }
            session
                .commit_journal(&journal)
                .map_err(|failure| self.map_store_failure(failure, &prepared.set_id))?;
            journal
        };
        self.cache_journal(recovery_journal, JournalOrigin::ThisService);
        Ok(true)
    }

    pub(crate) fn recover_settings_activation(
        &self,
        operation_id: &CredentialOperationId,
    ) -> Result<CredentialMutationReceipt, CredentialError> {
        self.recover_settings_activation_scoped(operation_id)
            .map_err(|refusal| refusal.error)
    }

    /// [`Self::recover_settings_activation`] with the scope of a refusal. An
    /// activation this recovery cannot settle is set-scoped. A stage step or
    /// mark that finds the activation moved on, by the original commit or
    /// another recovery, reads the journal again and decides again, at most
    /// [`RECOVERY_DECISIONS`] times, unless the recovery met a failure that
    /// reaches past this request: that one is returned, never decided over.
    pub(crate) fn recover_settings_activation_scoped(
        &self,
        operation_id: &CredentialOperationId,
    ) -> Result<CredentialMutationReceipt, ScopedRefusal> {
        let mut decisions = 0;
        loop {
            match self.recover_settings_activation_once(operation_id)? {
                RecoveryStep::Settled(receipt) => return Ok(receipt),
                RecoveryStep::Moved(set_id) => {
                    decisions += 1;
                    if decisions == RECOVERY_DECISIONS {
                        return Err(Self::set_recovery_required(&set_id));
                    }
                }
            }
        }
    }

    /// One decision of a recovery, on the journal read now.
    fn recover_settings_activation_once(
        &self,
        operation_id: &CredentialOperationId,
    ) -> Result<RecoveryStep, ScopedRefusal> {
        let set_id_hint = {
            let journal = self
                .journal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(completed) = journal.idempotency_history.iter().find(|entry| {
                entry.mutation_kind == CredentialMutationKind::Activate
                    && entry.receipt.operation_id == *operation_id
            }) {
                return Ok(RecoveryStep::Settled(completed.receipt.clone()));
            }
            journal
                .pending_activation
                .as_ref()
                .map(|pending| pending.set_id.clone())
                .ok_or_else(|| {
                    content_free_error(
                        CredentialErrorCode::Missing,
                        CredentialSafeRecoveryAction::Reconcile,
                        None,
                    )
                })?
        };

        let (authoritative_journal, completed_receipt) = {
            let _permit = self.worker.admit(operation_id, &set_id_hint)?;
            let mut session = self
                .store
                .begin_mutation(operation_id, &set_id_hint)
                .map_err(|failure| self.map_store_failure(failure, &set_id_hint))?;
            let journal = self.load_observed_journal(session.as_mut(), &set_id_hint)?;
            let completed = journal
                .idempotency_history
                .iter()
                .find(|entry| {
                    entry.mutation_kind == CredentialMutationKind::Activate
                        && entry.receipt.operation_id == *operation_id
                })
                .map(|entry| (entry.set_id.clone(), entry.receipt.clone()));
            if completed.as_ref().is_some_and(|(set_id, receipt)| {
                *set_id != set_id_hint || receipt.set_id != set_id_hint
            }) {
                return Err(Self::set_recovery_required(&set_id_hint));
            }
            (journal, completed.map(|(_, receipt)| receipt))
        };
        if let Some(receipt) = completed_receipt {
            return Ok(RecoveryStep::Settled(receipt));
        }

        let pending = authoritative_journal
            .pending_activation
            .clone()
            .ok_or_else(|| {
                content_free_error(
                    CredentialErrorCode::Missing,
                    CredentialSafeRecoveryAction::Reconcile,
                    None,
                )
            })?;
        if pending.operation_id != *operation_id {
            return Err(content_free_error(
                CredentialErrorCode::Conflict,
                CredentialSafeRecoveryAction::Reconcile,
                Some(pending.set_id),
            )
            .into());
        }
        let pending_stage = pending.stage;
        let prepared = PreparedCredentialActivation {
            operation_id: pending.operation_id,
            idempotency_token: pending.idempotency_token,
            set_id: pending.set_id,
            auth_method_id: pending.auth_method_id,
            expected_revision: pending.expected_revision,
            proposed_revision: pending.proposed_revision,
            expected_settings_revision: pending.expected_settings_revision,
            proposed_settings_revision: pending.proposed_settings_revision,
            expected_global_epoch: pending.expected_global_epoch,
            proposed_global_epoch: pending.proposed_global_epoch,
        };
        {
            let journal = self
                .journal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Self::require_authoritative_prepared_activation(&journal, &prepared)?;
        }

        if pending_stage == CredentialActivationStage::SettingsPending {
            if let Err(failure) = self.settings_activation.verify_pending_settings(
                &prepared.operation_id,
                prepared.proposed_settings_revision,
            ) {
                let met = ScopedRefusal::from(self.map_store_failure(failure, &prepared.set_id));
                return match self.mark_activation_recovery_required(
                    &prepared,
                    CredentialActivationStage::SettingsPending,
                ) {
                    Ok(true) => Err(Self::left_for_recovery(met, &prepared.set_id)),
                    // The stage moved on while the check failed: deciding
                    // again is safe only when what the check met concerns
                    // this request alone. A store-wide failure or an
                    // unknown outcome is returned as far as it reaches, so
                    // a later decision never hides it.
                    Ok(false) if met.reach() == RefusalReach::Request => {
                        Ok(RecoveryStep::Moved(prepared.set_id))
                    }
                    Ok(false) => Err(Self::left_for_recovery(met, &prepared.set_id)),
                    Err(marked) => Err(Self::left_for_recovery(
                        met.wider(Some(marked)),
                        &prepared.set_id,
                    )),
                };
            }
            match self.advance_activation_stage(
                &prepared,
                CredentialActivationStage::SettingsPending,
                CredentialActivationStage::CredentialPending,
            )? {
                StageAdvance::Done | StageAdvance::Begun(_) => {}
                StageAdvance::Moved | StageAdvance::Mismatch(_) => {
                    return Ok(RecoveryStep::Moved(prepared.set_id));
                }
            }
        }
        if pending_stage == CredentialActivationStage::CleanupPending {
            let receipt = CredentialMutationReceipt {
                operation_id: prepared.operation_id.clone(),
                idempotency_token: prepared.idempotency_token.clone(),
                set_id: prepared.set_id.clone(),
                previous_revision: prepared.expected_revision.clone(),
                new_revision: Some(prepared.proposed_revision.clone()),
                result_code: CredentialMutationResultCode::Recovered,
                recovery_action: CredentialSafeRecoveryAction::None,
            };
            return self
                .complete_activation_cleanup(&prepared, receipt)
                .map(RecoveryStep::Settled);
        }

        let recovery = {
            let _permit = self
                .worker
                .admit(&prepared.operation_id, &prepared.set_id)?;
            let mut session = self
                .store
                .begin_mutation(&prepared.operation_id, &prepared.set_id)
                .map_err(|failure| self.map_store_failure(failure, &prepared.set_id))?;
            let mut journal = self.load_observed_journal(session.as_mut(), &prepared.set_id)?;
            Self::require_authoritative_prepared_activation(&journal, &prepared)?;
            if journal
                .pending_activation
                .as_ref()
                .is_none_or(|candidate| candidate.operation_id != prepared.operation_id)
            {
                return Err(content_free_error(
                    CredentialErrorCode::Conflict,
                    CredentialSafeRecoveryAction::Reconcile,
                    Some(prepared.set_id.clone()),
                )
                .into());
            }
            let active = session
                .read_active(&prepared.set_id)
                .map_err(|failure| self.map_set_failure(failure, &prepared.set_id))?;
            let active_record = active.as_ref().map(Self::decode_set_record).transpose()?;
            let proposed_active_is_authoritative = active_record
                .as_ref()
                .is_some_and(|record| Self::proposed_activation_record_matches(record, &prepared));
            let expected_active_is_authoritative = match (
                active_record.as_ref(),
                prepared.expected_revision.as_ref(),
                journal.set_state(&prepared.set_id),
            ) {
                (None, None, Some(set)) => {
                    set.revision.is_none() && set.record_state == CredentialSetRecordState::Missing
                }
                (Some(record), Some(expected_revision), Some(set)) => {
                    record.set_id == prepared.set_id
                        && &record.revision == expected_revision
                        && set.revision.as_ref() == Some(expected_revision)
                        && matches!(
                            (set.record_state, &record.payload),
                            (
                                CredentialSetRecordState::Configured,
                                CredentialRecordPayload::Present { .. }
                            ) | (
                                CredentialSetRecordState::Tombstoned,
                                CredentialRecordPayload::Tombstone
                            )
                        )
                }
                _ => false,
            };

            if proposed_active_is_authoritative {
                self.settings_activation
                    .verify_pending_settings(
                        &prepared.operation_id,
                        prepared.proposed_settings_revision,
                    )
                    .map_err(|failure| self.map_store_failure(failure, &prepared.set_id))?;
                let receipt = CredentialMutationReceipt {
                    operation_id: prepared.operation_id.clone(),
                    idempotency_token: prepared.idempotency_token.clone(),
                    set_id: prepared.set_id.clone(),
                    previous_revision: prepared.expected_revision.clone(),
                    new_revision: Some(prepared.proposed_revision.clone()),
                    result_code: CredentialMutationResultCode::Recovered,
                    recovery_action: CredentialSafeRecoveryAction::None,
                };
                journal.backend.availability = CredentialBackendAvailability::Available;
                let Some(pending) = journal.pending_activation.as_mut() else {
                    unreachable!("pending checked above")
                };
                pending.stage = CredentialActivationStage::CleanupPending;
                let Some(set) = journal.set_state_mut(&prepared.set_id) else {
                    return Err(content_free_error(
                        CredentialErrorCode::InvalidCredentialSet,
                        CredentialSafeRecoveryAction::ReenterCredential,
                        Some(prepared.set_id),
                    )
                    .into());
                };
                set.record_state = CredentialSetRecordState::Configured;
                set.source = CredentialSetSource::NativeV2;
                set.revision = Some(prepared.proposed_revision.clone());
                set.recovery_state = CredentialSetRecoveryState::PendingIntent;
                set.pending_activation = true;
                session
                    .commit_journal(&journal)
                    .map_err(|failure| self.map_store_failure(failure, &prepared.set_id))?;
                self.cache_journal(journal, JournalOrigin::ThisService);
                Ok((receipt, true))
            } else if expected_active_is_authoritative {
                self.settings_activation
                    .restore_settings_backup(
                        &prepared.operation_id,
                        prepared.expected_settings_revision,
                    )
                    .map_err(|failure| self.map_store_failure(failure, &prepared.set_id))?;
                let receipt = CredentialMutationReceipt {
                    operation_id: prepared.operation_id.clone(),
                    idempotency_token: prepared.idempotency_token.clone(),
                    set_id: prepared.set_id.clone(),
                    previous_revision: prepared.expected_revision.clone(),
                    new_revision: prepared.expected_revision.clone(),
                    result_code: CredentialMutationResultCode::NoChange,
                    recovery_action: CredentialSafeRecoveryAction::None,
                };
                journal.pending_activation = None;
                journal
                    .pending_intents
                    .retain(|intent| intent.operation_id != prepared.operation_id);
                if let Some(set) = journal.set_state_mut(&prepared.set_id) {
                    set.pending_activation = false;
                    set.recovery_state = CredentialSetRecoveryState::None;
                }
                journal.record_idempotency(IdempotencyJournalEntry {
                    idempotency_token: prepared.idempotency_token.clone(),
                    set_id: prepared.set_id.clone(),
                    mutation_kind: CredentialMutationKind::Activate,
                    expected_revision: prepared.expected_revision.clone(),
                    receipt: receipt.clone(),
                });
                session
                    .delete_staging(&prepared.operation_id, &prepared.set_id)
                    .map_err(|failure| self.map_store_failure(failure, &prepared.set_id))?;
                session
                    .commit_journal(&journal)
                    .map_err(|failure| self.map_store_failure(failure, &prepared.set_id))?;
                self.cache_journal(journal, JournalOrigin::ThisService);
                Ok((receipt, false))
            } else {
                Err(Self::set_recovery_required(&prepared.set_id))
            }
        }?;
        // The cache was updated above, under the permit: written after the
        // permit's release, it could replace a journal another caller
        // committed in between.
        #[cfg(test)]
        TestPause::run(&self.recovery_release_test_hook);
        let (receipt, publish) = recovery;
        if publish {
            return self
                .complete_activation_cleanup(&prepared, receipt)
                .map(RecoveryStep::Settled);
        }
        Ok(RecoveryStep::Settled(receipt))
    }

    /// Aborts `prepared`'s activation in one session, a compare-and-set from
    /// `from`, the stage the caller's decision was based on, which must be
    /// one that can be aborted (see [`Self::activation_is_abortable`]), and
    /// only while the set's active record is not the activation's proposed
    /// record: `CredentialPending` is reached before the credential is
    /// written, and a write whose journal step was lost leaves the stage
    /// there with the credential in place, which only recovery may settle.
    /// Before the reservation is released, the settings backup is restored,
    /// which also advances the settings fencing generation (see
    /// [`CredentialSettingsActivationPort`]): a commit of this activation
    /// that has not written its settings yet can never write them
    /// afterwards. Then the staging record goes and the journal releases the
    /// reservation.
    fn abort_settings_activation(
        &self,
        prepared: &PreparedCredentialActivation,
        from: CredentialActivationStage,
    ) -> Result<(), ScopedRefusal> {
        let _permit = self
            .worker
            .admit(&prepared.operation_id, &prepared.set_id)?;
        let committed_journal = {
            let mut session = self
                .store
                .begin_mutation(&prepared.operation_id, &prepared.set_id)
                .map_err(|failure| self.map_store_failure(failure, &prepared.set_id))?;
            let mut journal = self.load_observed_journal(session.as_mut(), &prepared.set_id)?;
            if !Self::activation_is_abortable(from)
                || !Self::holds_activation_at(&journal, prepared, from)
            {
                return Err(Self::set_recovery_required(&prepared.set_id));
            }
            let credential_written = session
                .read_active(&prepared.set_id)
                .map_err(|failure| self.map_set_failure(failure, &prepared.set_id))?
                .and_then(|active| CredentialRecordEnvelope::decode(&active).ok())
                .is_some_and(|record| Self::proposed_activation_record_matches(&record, prepared));
            if credential_written {
                return Err(Self::set_recovery_required(&prepared.set_id));
            }
            self.settings_activation
                .restore_settings_backup(
                    &prepared.operation_id,
                    prepared.expected_settings_revision,
                )
                .map_err(|failure| {
                    ScopedRefusal::from(self.map_store_failure(failure, &prepared.set_id))
                })?;
            session
                .delete_staging(&prepared.operation_id, &prepared.set_id)
                .map_err(|failure| self.map_store_failure(failure, &prepared.set_id))?;
            journal.pending_activation = None;
            journal
                .pending_intents
                .retain(|intent| intent.operation_id != prepared.operation_id);
            if let Some(set) = journal.set_state_mut(&prepared.set_id) {
                set.pending_activation = false;
                set.recovery_state = CredentialSetRecoveryState::None;
            }
            session
                .commit_journal(&journal)
                .map_err(|failure| self.map_store_failure(failure, &prepared.set_id))?;
            journal
        };
        self.cache_journal(committed_journal, JournalOrigin::ThisService);
        self.observed_activations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|observed| observed.operation_id != prepared.operation_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AccountedChange, AuthoritativeActiveRead, CredentialEntryStore, CredentialMutationSession,
        CredentialResolution, CredentialService, CredentialSettingsActivationPort,
        CredentialUseRequest, DeleteCredentialSet, ObservedActivation, PrepareCredentialActivation,
        PreparedCredentialActivation, RefusalReach, RefusalScope, ReplaceCredentialSet,
        ScopedRefusal, UntrackedRecordOutcome, UntrackedRecordRepair, verify_exact_store_readback,
    };
    use crate::credentials::domain::{
        AuthorityJournal, CredentialRecordEnvelope, CredentialStoreFailure,
        EncodedCredentialRecord, StoredSecretBundle, content_free_error,
    };
    use crate::credentials::fake::{
        FakeCredentialStore, FakeSettingsActivationPort, FakeSettingsCall, FakeStoreCall,
        FaultPlan, FaultPoint, PlannedFault, TracedCall,
    };
    use crate::credentials::test_support::DeterministicTokenSource;
    use audio_graph_ipc_contract::credential_contract::{
        AuthMethodId, AwsPartition, AwsSdkService, BUILT_IN_CREDENTIAL_SET_IDS,
        BuiltInCredentialSetId, CREDENTIAL_USE_POLICIES, CredentialActivationStage,
        CredentialAudience, CredentialAudiencePolicyDefinition, CredentialBackendKind,
        CredentialErrorCode, CredentialIdempotencyToken, CredentialMutationReceipt,
        CredentialMutationResultCode, CredentialOperationId, CredentialPurpose, CredentialRevision,
        CredentialSafeRecoveryAction, CredentialSetId, CredentialSetRecordState,
        CredentialSetRecoveryState, CredentialUsePolicyDecisionDefinition, CredentialWorkerState,
        CustomCredentialSetId, ERROR_CODES, PORTABLE_ENCODED_RECORD_MAX_BYTES,
        SecureTransportScheme,
    };
    use std::sync::{Arc, Barrier, Mutex, mpsc};
    use std::time::Duration;

    fn idempotency(value: &str) -> CredentialIdempotencyToken {
        CredentialIdempotencyToken::parse(value).expect("canonical idempotency token")
    }

    struct AfterEffectCommitUnknownStore {
        inner: FakeCredentialStore,
        successful_commits_before_failure: Mutex<Option<usize>>,
    }

    impl AfterEffectCommitUnknownStore {
        fn new(journal: AuthorityJournal) -> Self {
            Self {
                inner: FakeCredentialStore::new(journal),
                successful_commits_before_failure: Mutex::new(None),
            }
        }

        fn fail_commit_after_effect_after(&self, successful_commits: usize) {
            *self
                .successful_commits_before_failure
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(successful_commits);
        }

        fn journal_snapshot(&self) -> AuthorityJournal {
            self.inner.journal_snapshot()
        }

        fn active_write_count(&self) -> usize {
            self.inner.active_write_count()
        }

        fn staging_count(&self) -> usize {
            self.inner.staging_count()
        }

        fn calls(&self) -> Vec<FakeStoreCall> {
            self.inner.calls()
        }
    }

    impl CredentialEntryStore for AfterEffectCommitUnknownStore {
        fn read_active(
            &self,
            set_id: &CredentialSetId,
            may_read: &dyn Fn(&AuthorityJournal) -> bool,
        ) -> Result<AuthoritativeActiveRead, CredentialStoreFailure> {
            self.inner.read_active(set_id, may_read)
        }

        fn begin_mutation(
            &self,
            operation_id: &CredentialOperationId,
            set_id: &CredentialSetId,
        ) -> Result<Box<dyn CredentialMutationSession + '_>, CredentialStoreFailure> {
            Ok(Box::new(AfterEffectCommitUnknownSession {
                inner: self.inner.begin_mutation(operation_id, set_id)?,
                successful_commits_before_failure: &self.successful_commits_before_failure,
            }))
        }

        fn repair_untracked_records(
            &self,
            observed: &[ObservedActivation],
            admit: &dyn Fn(&AuthorityJournal) -> bool,
        ) -> Result<Option<Vec<UntrackedRecordRepair>>, CredentialStoreFailure> {
            self.inner.repair_untracked_records(observed, admit)
        }

        fn authority_instance(&self) -> &str {
            self.inner.authority_instance()
        }
    }

    struct AfterEffectCommitUnknownSession<'a> {
        inner: Box<dyn CredentialMutationSession + 'a>,
        successful_commits_before_failure: &'a Mutex<Option<usize>>,
    }

    impl CredentialMutationSession for AfterEffectCommitUnknownSession<'_> {
        fn load_journal(&mut self) -> Result<AuthorityJournal, CredentialStoreFailure> {
            self.inner.load_journal()
        }

        fn read_active(
            &mut self,
            set_id: &CredentialSetId,
        ) -> Result<Option<EncodedCredentialRecord>, CredentialStoreFailure> {
            self.inner.read_active(set_id)
        }

        fn persist_intent(
            &mut self,
            journal: &AuthorityJournal,
        ) -> Result<(), CredentialStoreFailure> {
            self.inner.persist_intent(journal)
        }

        fn replace_active(
            &mut self,
            set_id: &CredentialSetId,
            record: EncodedCredentialRecord,
        ) -> Result<(), CredentialStoreFailure> {
            self.inner.replace_active(set_id, record)
        }

        fn readback_active(
            &mut self,
            set_id: &CredentialSetId,
        ) -> Result<Option<EncodedCredentialRecord>, CredentialStoreFailure> {
            self.inner.readback_active(set_id)
        }

        fn write_staging(
            &mut self,
            operation_id: &CredentialOperationId,
            set_id: &CredentialSetId,
            record: EncodedCredentialRecord,
        ) -> Result<(), CredentialStoreFailure> {
            self.inner.write_staging(operation_id, set_id, record)
        }

        fn read_staging(
            &mut self,
            operation_id: &CredentialOperationId,
            set_id: &CredentialSetId,
        ) -> Result<Option<EncodedCredentialRecord>, CredentialStoreFailure> {
            self.inner.read_staging(operation_id, set_id)
        }

        fn delete_staging(
            &mut self,
            operation_id: &CredentialOperationId,
            set_id: &CredentialSetId,
        ) -> Result<(), CredentialStoreFailure> {
            self.inner.delete_staging(operation_id, set_id)
        }

        fn commit_journal(
            &mut self,
            journal: &AuthorityJournal,
        ) -> Result<(), CredentialStoreFailure> {
            self.inner.commit_journal(journal)?;
            let mut remaining = self
                .successful_commits_before_failure
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(successful_commits) = remaining.as_mut() else {
                return Ok(());
            };
            if *successful_commits == 0 {
                *remaining = None;
                return Err(CredentialStoreFailure::CommitUnknown);
            }
            *successful_commits -= 1;
            Ok(())
        }
    }

    /// A publication of this service whose outcome was unknown, found in
    /// the journal after `after_epoch`, is accounted at its epoch both by
    /// its receipt and as another process's commit: another process's
    /// recovery of the same operation would leave the same journal.
    fn assert_recovered_both_ways(
        service: &CredentialService,
        after_epoch: u64,
        receipt: &CredentialMutationReceipt,
    ) {
        let recovered = service.events_since(after_epoch);
        assert!(!recovered.gap_detected);
        assert_eq!(recovered.events.len(), 1);
        assert_eq!(recovered.events[0].global_epoch, after_epoch + 1);
        assert_eq!(&recovered.events[0].receipt, receipt);
        assert_eq!(
            service.accounted_changes_since(after_epoch),
            Some((
                after_epoch + 1,
                vec![
                    AccountedChange::Local(recovered.events[0].clone()),
                    AccountedChange::Observed {
                        through_epoch: after_epoch + 1
                    },
                ]
            ))
        );
    }

    fn deepgram_use_request() -> CredentialUseRequest {
        CredentialUseRequest {
            set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
            consumer_id: "asr.deepgram",
            auth_method_id: AuthMethodId::ApiKey,
            purpose: CredentialPurpose::Asr,
            audience: CredentialAudience::SecureNetworkOrigin {
                scheme: SecureTransportScheme::Wss,
                canonical_host: "api.deepgram.com".to_string(),
                effective_port: 443,
            },
        }
    }

    #[test]
    fn passive_status_is_a_stable_zero_io_journal_projection() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );

        let first = service.snapshot_status();
        let second = service.snapshot_status();

        assert_eq!(first, second);
        assert_eq!(first.global_epoch, 0);
        assert_eq!(first.backend.kind, CredentialBackendKind::InMemory);
        assert_eq!(first.worker.state, CredentialWorkerState::Idle);
        assert_eq!(store.entry_read_count(), 0);
    }

    #[test]
    fn rejected_audience_never_reaches_the_entry_store() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );

        let result = service.resolve_for_use(CredentialUseRequest {
            set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
            consumer_id: "asr.deepgram",
            auth_method_id: AuthMethodId::ApiKey,
            purpose: CredentialPurpose::Asr,
            audience: CredentialAudience::SecureNetworkOrigin {
                scheme: SecureTransportScheme::Wss,
                canonical_host: "attacker.example".to_string(),
                effective_port: 443,
            },
        });

        assert_eq!(
            result.expect_err("untrusted audience must fail").code,
            CredentialErrorCode::AudienceNotAllowed
        );
        assert_eq!(store.entry_read_count(), 0);
    }

    #[test]
    fn non_store_auth_method_returns_explicit_authority_without_an_entry_read() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );

        let resolution = service
            .resolve_for_use(CredentialUseRequest {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Aws),
                consumer_id: "llm.aws_bedrock",
                auth_method_id: AuthMethodId::AwsDefaultChain,
                purpose: CredentialPurpose::Llm,
                audience: CredentialAudience::AwsSdk {
                    partition: AwsPartition::Aws,
                    service: AwsSdkService::BedrockRuntime,
                    region: "us-west-2".to_string(),
                },
            })
            .expect("ambient AWS chain is explicit non-store authority");

        assert!(matches!(resolution, CredentialResolution::NonStore(_)));
        assert_eq!(store.entry_read_count(), 0);
    }

    #[test]
    fn every_declared_use_policy_is_decided_before_entry_bytes_are_requested() {
        for policy in CREDENTIAL_USE_POLICIES {
            let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
            let store = Arc::new(FakeCredentialStore::new(journal.clone()));
            let service = CredentialService::new(
                store.clone(),
                journal,
                Arc::new(DeterministicTokenSource::default()),
            );
            let audience = match policy.decision {
                CredentialUsePolicyDecisionDefinition::Authorized { audience } => match audience {
                    CredentialAudiencePolicyDefinition::ExactSecureOrigin { origin } => {
                        let (scheme, authority) =
                            if let Some(authority) = origin.strip_prefix("https://") {
                                (SecureTransportScheme::Https, authority)
                            } else if let Some(authority) = origin.strip_prefix("wss://") {
                                (SecureTransportScheme::Wss, authority)
                            } else {
                                panic!("contract origin must be secure: {origin}")
                            };
                        let (canonical_host, effective_port) = authority
                            .rsplit_once(':')
                            .and_then(|(host, port)| {
                                port.parse::<u16>().ok().map(|port| (host, port))
                            })
                            .map_or_else(
                                || (authority.to_string(), 443),
                                |(host, port)| (host.to_string(), port),
                            );
                        CredentialAudience::SecureNetworkOrigin {
                            scheme,
                            canonical_host,
                            effective_port,
                        }
                    }
                    CredentialAudiencePolicyDefinition::BackendDerivedVertexOrigin {
                        scheme,
                        host_suffix,
                        effective_port,
                    } => CredentialAudience::SecureNetworkOrigin {
                        scheme,
                        canonical_host: format!("unit-test-{host_suffix}"),
                        effective_port,
                    },
                    CredentialAudiencePolicyDefinition::AwsSdk { partition, service } => {
                        CredentialAudience::AwsSdk {
                            partition,
                            service,
                            region: "us-west-2".to_string(),
                        }
                    }
                },
                CredentialUsePolicyDecisionDefinition::Disabled { .. } => {
                    CredentialAudience::SecureNetworkOrigin {
                        scheme: SecureTransportScheme::Https,
                        canonical_host: "disabled.invalid".to_string(),
                        effective_port: 443,
                    }
                }
            };

            let result = service.resolve_for_use(CredentialUseRequest {
                set_id: CredentialSetId::BuiltIn(policy.set_id),
                consumer_id: policy.consumer_id,
                auth_method_id: policy.auth_method_id,
                purpose: policy.purpose,
                audience,
            });
            match policy.decision {
                CredentialUsePolicyDecisionDefinition::Disabled { .. } => {
                    assert_eq!(
                        result.expect_err("disabled policy").code,
                        CredentialErrorCode::AudienceNotAllowed
                    );
                    assert_eq!(store.entry_read_count(), 0);
                }
                CredentialUsePolicyDecisionDefinition::Authorized { .. }
                    if matches!(
                        policy.auth_method_id,
                        AuthMethodId::GoogleServiceAccountFile
                            | AuthMethodId::AwsProfile
                            | AuthMethodId::AwsDefaultChain
                    ) =>
                {
                    assert!(matches!(result, Ok(CredentialResolution::NonStore(_))));
                    assert_eq!(store.entry_read_count(), 0);
                }
                CredentialUsePolicyDecisionDefinition::Authorized { .. } => {
                    assert_eq!(
                        result.expect_err("authorized empty store").code,
                        CredentialErrorCode::Missing
                    );
                    assert_eq!(store.entry_read_count(), 1);
                }
            }
        }
    }

    #[test]
    fn oversized_material_is_rejected_before_store_or_worker_entry() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );

        let error = service
            .replace_set(ReplaceCredentialSet {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key(
                    "x".repeat(PORTABLE_ENCODED_RECORD_MAX_BYTES + 1),
                )
                .expect("non-empty API key"),
                expected_revision: None,
                idempotency_token: idempotency("12121212-3434-5656-7878-909090909090"),
            })
            .expect_err("portable record ceiling");

        assert_eq!(error.code, CredentialErrorCode::PayloadTooLarge);
        assert!(store.calls().is_empty());
        assert_eq!(
            service.snapshot_status().worker.state,
            CredentialWorkerState::Idle
        );
    }

    #[test]
    fn custom_set_mutations_are_rejected_without_store_or_worker_entry() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );
        let custom = CredentialSetId::Custom(
            CustomCredentialSetId::parse("custom.11111111-2222-3333-4444-555555555555")
                .expect("canonical backend-issued custom id"),
        );

        let replace_error = service
            .replace_set(ReplaceCredentialSet {
                set_id: custom.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("custom-replace").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("23232323-4545-6767-8989-101010101010"),
            })
            .expect_err("custom replace belongs to the custom-origin workstream");
        let delete_error = service
            .delete_set(DeleteCredentialSet {
                set_id: custom.clone(),
                expected_revision: None,
                idempotency_token: idempotency("34343434-5656-7878-9090-121212121212"),
            })
            .expect_err("custom delete belongs to the custom-origin workstream");
        let activation_error = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: custom,
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("custom-activation").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 1,
                proposed_settings_revision: 2,
                idempotency_token: idempotency("45454545-6767-8989-1010-232323232323"),
            })
            .expect_err("custom activation belongs to the custom-origin workstream");

        assert_eq!(
            replace_error.code,
            CredentialErrorCode::InvalidCredentialSet
        );
        assert_eq!(delete_error.code, CredentialErrorCode::InvalidCredentialSet);
        assert_eq!(
            activation_error.code,
            CredentialErrorCode::InvalidCredentialSet
        );
        assert!(store.calls().is_empty());
        assert_eq!(store.active_write_count(), 0);
        assert_eq!(store.staging_count(), 0);
        assert_eq!(
            service.snapshot_status().worker.state,
            CredentialWorkerState::Idle
        );
    }

    #[test]
    fn replace_creates_one_committed_revision_and_advances_status_epoch() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = CredentialService::new(
            store,
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );
        let set_id = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);

        let receipt = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("new-generation").expect("API key"),
                expected_revision: None,
                idempotency_token: CredentialIdempotencyToken::parse(
                    "99999999-9999-9999-9999-999999999999",
                )
                .expect("canonical idempotency token"),
            })
            .expect("create succeeds");
        let status = service.snapshot_status();
        let set_status = status
            .sets
            .iter()
            .find(|set| set.set_id == set_id)
            .expect("Deepgram status");

        assert_eq!(receipt.result_code, CredentialMutationResultCode::Created);
        assert_eq!(receipt.previous_revision, None);
        assert_eq!(receipt.new_revision, set_status.revision);
        assert_eq!(
            set_status.record_state,
            CredentialSetRecordState::Configured
        );
        assert_eq!(status.global_epoch, 1);
    }

    #[test]
    fn matching_idempotency_replay_returns_original_receipt_without_second_write() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );
        let set_id = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
        let token = CredentialIdempotencyToken::parse("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa")
            .expect("canonical idempotency token");

        let first = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("same-operation").expect("API key"),
                expected_revision: None,
                idempotency_token: token.clone(),
            })
            .expect("first write");
        let replay = service
            .replace_set(ReplaceCredentialSet {
                set_id,
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("ignored-on-safe-replay").expect("API key"),
                expected_revision: None,
                idempotency_token: token,
            })
            .expect("safe replay");

        assert_eq!(replay, first);
        assert_eq!(store.active_write_count(), 1);
        assert_eq!(service.snapshot_status().global_epoch, 1);
    }

    #[test]
    fn delete_commits_a_retained_tombstone_revision() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );
        let set_id = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
        let created = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("delete-me").expect("API key"),
                expected_revision: None,
                idempotency_token: CredentialIdempotencyToken::parse(
                    "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
                )
                .expect("token"),
            })
            .expect("create");

        let deleted = service
            .delete_set(DeleteCredentialSet {
                set_id: set_id.clone(),
                expected_revision: created.new_revision,
                idempotency_token: CredentialIdempotencyToken::parse(
                    "cccccccc-cccc-cccc-cccc-cccccccccccc",
                )
                .expect("token"),
            })
            .expect("delete");
        let status = service.snapshot_status();
        let set_status = status
            .sets
            .iter()
            .find(|set| set.set_id == set_id)
            .expect("Deepgram status");

        assert_eq!(
            deleted.result_code,
            CredentialMutationResultCode::Tombstoned
        );
        assert_eq!(deleted.new_revision, set_status.revision);
        assert_eq!(
            set_status.record_state,
            CredentialSetRecordState::Tombstoned
        );
        assert!(store.active_record_is_tombstone(&set_id));
    }

    #[test]
    fn mutation_session_spans_intent_write_through_journal_commit() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );

        service
            .replace_set(ReplaceCredentialSet {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("lock-order-canary").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("dddddddd-dddd-dddd-dddd-dddddddddddd"),
            })
            .expect("mutation");

        assert_eq!(
            store.calls(),
            vec![
                FakeStoreCall::BeginMutation,
                FakeStoreCall::LoadJournal,
                FakeStoreCall::ReadActiveInSession,
                FakeStoreCall::PersistIntent,
                FakeStoreCall::ReplaceActive,
                FakeStoreCall::ReadbackActive,
                FakeStoreCall::CommitJournal,
                FakeStoreCall::EndMutation,
            ]
        );
    }

    #[test]
    fn activation_intent_is_durable_before_staging_and_restart_clears_failed_cuts() {
        let cuts = [
            (
                FakeStoreCall::WriteStaging,
                CredentialStoreFailure::AccessDenied,
                CredentialErrorCode::AccessDenied,
                0,
            ),
            (
                FakeStoreCall::ReadStaging,
                CredentialStoreFailure::Unavailable,
                CredentialErrorCode::CommitUnknown,
                1,
            ),
            (
                FakeStoreCall::CommitJournal,
                CredentialStoreFailure::Unavailable,
                CredentialErrorCode::StoreUnavailable,
                1,
            ),
        ];

        for (index, (cut, failure, expected_code, expected_staging)) in cuts.into_iter().enumerate()
        {
            let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
            let store = Arc::new(FakeCredentialStore::new(journal.clone()));
            let settings = Arc::new(FakeSettingsActivationPort::new(60));
            let service = CredentialService::with_settings_activation_port(
                store.clone(),
                journal,
                Arc::new(DeterministicTokenSource::default()),
                settings.clone(),
            );
            store.fail_next(cut, failure);

            let error = service
                .prepare_settings_activation(PrepareCredentialActivation {
                    set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                    auth_method_id: AuthMethodId::ApiKey,
                    material: StoredSecretBundle::api_key(format!("staging-cut-{index}"))
                        .expect("API key"),
                    expected_revision: None,
                    expected_settings_revision: 60,
                    proposed_settings_revision: 61,
                    idempotency_token: idempotency(
                        [
                            "31313131-4242-5353-6464-757575757571",
                            "31313131-4242-5353-6464-757575757572",
                            "31313131-4242-5353-6464-757575757573",
                        ][index],
                    ),
                })
                .expect_err("injected staging cut");

            assert_eq!(error.code, expected_code);
            assert_eq!(store.staging_count(), expected_staging);
            let persisted = store.journal_snapshot();
            let pending = persisted
                .pending_activation
                .clone()
                .expect("durable operation identifies staged bytes after every cut");
            assert_eq!(pending.stage, CredentialActivationStage::Staged);
            assert_eq!(persisted.pending_intents.len(), 1);
            assert_eq!(
                service
                    .snapshot_status()
                    .pending_activation
                    .expect("live status exposes the recovery operation")
                    .operation_id,
                pending.operation_id
            );
            let calls = store.calls();
            assert!(
                calls
                    .iter()
                    .position(|call| *call == FakeStoreCall::PersistIntent)
                    < calls
                        .iter()
                        .position(|call| *call == FakeStoreCall::WriteStaging)
            );

            let restarted = CredentialService::with_settings_activation_port(
                store.clone(),
                persisted,
                Arc::new(DeterministicTokenSource::default()),
                settings,
            );
            let receipt = restarted
                .recover_settings_activation(&pending.operation_id)
                .expect("restart rolls back a non-authoritative staging cut");
            assert_eq!(receipt.result_code, CredentialMutationResultCode::NoChange);
            assert!(restarted.snapshot_status().pending_activation.is_none());
            assert_eq!(store.staging_count(), 0);
            assert!(restarted.events_since(0).events.is_empty());
        }
    }

    #[test]
    fn failed_activation_intent_persistence_never_writes_secret_staging() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        store.fail_next(
            FakeStoreCall::PersistIntent,
            CredentialStoreFailure::Unavailable,
        );
        let service = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );

        let error = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("never-staged").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 70,
                proposed_settings_revision: 71,
                idempotency_token: idempotency("41414141-5252-6363-7474-858585858585"),
            })
            .expect_err("intent persistence is the first durable write");

        assert_eq!(error.code, CredentialErrorCode::StoreUnavailable);
        assert_eq!(store.staging_count(), 0);
        assert!(store.journal_snapshot().pending_activation.is_none());
        assert!(service.snapshot_status().pending_activation.is_none());
        assert!(!store.calls().contains(&FakeStoreCall::WriteStaging));
    }

    #[test]
    fn target_set_pending_intent_gates_followup_after_every_post_intent_cut() {
        let cuts = [
            (
                FakeStoreCall::ReplaceActive,
                CredentialStoreFailure::AccessDenied,
                CredentialErrorCode::AccessDenied,
                0,
            ),
            (
                FakeStoreCall::ReadbackActive,
                CredentialStoreFailure::Unavailable,
                CredentialErrorCode::CommitUnknown,
                1,
            ),
            (
                FakeStoreCall::CommitJournal,
                CredentialStoreFailure::Unavailable,
                CredentialErrorCode::CommitUnknown,
                1,
            ),
        ];

        for (index, (cut, failure, expected_code, expected_writes)) in cuts.into_iter().enumerate()
        {
            let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
            let store = Arc::new(FakeCredentialStore::new(journal.clone()));
            let service = CredentialService::new(
                store.clone(),
                journal,
                Arc::new(DeterministicTokenSource::default()),
            );
            let set_id = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
            store.fail_next(cut, failure);

            let first = service
                .replace_set(ReplaceCredentialSet {
                    set_id: set_id.clone(),
                    auth_method_id: AuthMethodId::ApiKey,
                    material: StoredSecretBundle::api_key(format!("post-intent-cut-{index}"))
                        .expect("API key"),
                    expected_revision: None,
                    idempotency_token: idempotency(
                        [
                            "51515151-6262-7373-8484-959595959591",
                            "51515151-6262-7373-8484-959595959592",
                            "51515151-6262-7373-8484-959595959593",
                        ][index],
                    ),
                })
                .expect_err("injected post-intent cut");
            assert_eq!(first.code, expected_code);
            assert_eq!(store.active_write_count(), expected_writes);
            let persisted = store.journal_snapshot();
            assert_eq!(persisted.pending_intents.len(), 1);
            assert_eq!(persisted.pending_intents[0].set_id, set_id);
            assert_eq!(
                service
                    .snapshot_status()
                    .sets
                    .iter()
                    .find(|set| set.set_id == set_id)
                    .expect("target status")
                    .recovery_state,
                CredentialSetRecoveryState::PendingIntent
            );

            let followup = service
                .replace_set(ReplaceCredentialSet {
                    set_id,
                    auth_method_id: AuthMethodId::ApiKey,
                    material: StoredSecretBundle::api_key("must-not-write").expect("API key"),
                    expected_revision: None,
                    idempotency_token: idempotency(
                        [
                            "61616161-7272-8383-9494-a5a5a5a5a5a1",
                            "61616161-7272-8383-9494-a5a5a5a5a5a2",
                            "61616161-7272-8383-9494-a5a5a5a5a5a3",
                        ][index],
                    ),
                })
                .expect_err("target-set pending intent gates a second CAS");
            assert_eq!(followup.code, CredentialErrorCode::OperationInProgress);
            assert_eq!(store.active_write_count(), expected_writes);
            assert_eq!(store.journal_snapshot().pending_intents.len(), 1);
        }
    }

    #[test]
    fn committed_events_are_epoch_ordered_and_a_retention_gap_requires_resnapshot() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = CredentialService::with_event_capacity(
            store,
            journal,
            Arc::new(DeterministicTokenSource::default()),
            2,
        );
        let set_id = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);

        let first = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("generation-one").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("eeeeeeee-eeee-eeee-eeee-eeeeeeeeeeee"),
            })
            .expect("first");
        let second = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("generation-two").expect("API key"),
                expected_revision: first.new_revision,
                idempotency_token: idempotency("ffffffff-ffff-ffff-ffff-ffffffffffff"),
            })
            .expect("second");
        service
            .delete_set(DeleteCredentialSet {
                set_id,
                expected_revision: second.new_revision,
                idempotency_token: idempotency("11111111-aaaa-bbbb-cccc-222222222222"),
            })
            .expect("third");

        let gap = service.events_since(0);
        assert!(gap.gap_detected);
        assert!(gap.events.is_empty());
        assert_eq!(gap.latest_epoch, 3);

        let retained = service.events_since(1);
        assert!(!retained.gap_detected);
        assert_eq!(
            retained
                .events
                .iter()
                .map(|event| event.global_epoch)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert!(retained.events.iter().all(|event| {
            event.receipt.set_id == CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram)
                && !event.invalidations.is_empty()
        }));
    }

    #[test]
    fn terminal_epoch_rejects_replace_before_any_write_or_publication() {
        let mut journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        journal.global_epoch = u64::MAX;
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = CredentialService::new(
            store.clone(),
            journal.clone(),
            Arc::new(DeterministicTokenSource::default()),
        );
        let set_id = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
        let before = service.snapshot_status();

        let error = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("must-not-commit-past-max").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("d1d1d1d1-e2e2-f3f3-a4a4-b5b5b5b5b5b5"),
            })
            .expect_err("terminal epoch cannot publish another committed change");

        assert_eq!(error.code, CredentialErrorCode::RecoveryRequired);
        assert_eq!(
            error.recovery_action,
            CredentialSafeRecoveryAction::Reconcile
        );
        assert!(!error.retryable);
        assert_eq!(error.set_id, Some(set_id));
        assert_eq!(service.snapshot_status(), before);
        assert_eq!(store.journal_snapshot(), journal);
        assert_eq!(store.active_write_count(), 0);
        assert_eq!(store.staging_count(), 0);
        assert!(store.calls().iter().all(|call| !matches!(
            call,
            FakeStoreCall::PersistIntent
                | FakeStoreCall::ReplaceActive
                | FakeStoreCall::WriteStaging
                | FakeStoreCall::DeleteStaging
                | FakeStoreCall::CommitJournal
        )));
        let at_max = service.events_since(u64::MAX);
        assert_eq!(at_max.latest_epoch, u64::MAX);
        assert!(!at_max.gap_detected);
        assert!(at_max.events.is_empty());
    }

    #[test]
    fn max_minus_one_allows_one_final_commit_then_delete_is_write_free() {
        let mut journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        journal.global_epoch = u64::MAX - 1;
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );
        let set_id = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);

        let final_commit = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("final-epoch-generation").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("e2e2e2e2-f3f3-a4a4-b5b5-c6c6c6c6c6c6"),
            })
            .expect("MAX minus one can publish the final epoch");
        assert_eq!(service.snapshot_status().global_epoch, u64::MAX);
        let final_batch = service.events_since(u64::MAX - 1);
        assert!(!final_batch.gap_detected);
        assert_eq!(final_batch.events.len(), 1);
        assert_eq!(final_batch.events[0].global_epoch, u64::MAX);
        let max_cursor = service.events_since(u64::MAX);
        assert!(!max_cursor.gap_detected);
        assert!(max_cursor.events.is_empty());

        let before_status = service.snapshot_status();
        let before_journal = store.journal_snapshot();
        let before_calls = store.calls().len();
        let before_active_writes = store.active_write_count();
        let error = service
            .delete_set(DeleteCredentialSet {
                set_id: set_id.clone(),
                expected_revision: final_commit.new_revision,
                idempotency_token: idempotency("f3f3f3f3-a4a4-b5b5-c6c6-d7d7d7d7d7d7"),
            })
            .expect_err("no committed event exists past MAX");

        assert_eq!(error.code, CredentialErrorCode::RecoveryRequired);
        assert_eq!(
            error.recovery_action,
            CredentialSafeRecoveryAction::Reconcile
        );
        assert_eq!(service.snapshot_status(), before_status);
        assert_eq!(store.journal_snapshot(), before_journal);
        assert_eq!(store.active_write_count(), before_active_writes);
        assert!(store.calls()[before_calls..].iter().all(|call| !matches!(
            call,
            FakeStoreCall::PersistIntent
                | FakeStoreCall::ReplaceActive
                | FakeStoreCall::WriteStaging
                | FakeStoreCall::DeleteStaging
                | FakeStoreCall::CommitJournal
        )));
        assert!(service.events_since(u64::MAX).events.is_empty());
    }

    #[test]
    fn ambiguous_final_replace_commit_replay_reconciles_terminal_authority_without_writes() {
        let mut journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        journal.global_epoch = u64::MAX - 1;
        let store = Arc::new(AfterEffectCommitUnknownStore::new(journal.clone()));
        let service = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );
        let set_id = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
        let token = idempotency("f4f4f4f4-a5a5-b6b6-c7c7-d8d8d8d8d8d8");
        store.fail_commit_after_effect_after(0);

        let error = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("ambiguous-final-replace").expect("API key"),
                expected_revision: None,
                idempotency_token: token.clone(),
            })
            .expect_err("final journal readback is ambiguous");

        assert_eq!(error.code, CredentialErrorCode::CommitUnknown);
        assert_eq!(service.snapshot_status().global_epoch, u64::MAX - 1);
        let authoritative = store.journal_snapshot();
        assert_eq!(authoritative.global_epoch, u64::MAX);
        let persisted_receipt = authoritative
            .idempotency_entry(&token)
            .expect("committed replace history")
            .receipt
            .clone();
        let calls_before_replay = store.calls().len();
        let writes_before_replay = store.active_write_count();

        let replay = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("ignored-replay-material").expect("API key"),
                expected_revision: None,
                idempotency_token: token,
            })
            .expect("exact replay reconciles authoritative completion");

        assert_eq!(replay, persisted_receipt);
        assert_eq!(service.snapshot_status().global_epoch, u64::MAX);
        assert_eq!(store.active_write_count(), writes_before_replay);
        assert!(
            store.calls()[calls_before_replay..]
                .iter()
                .all(|call| !matches!(
                    call,
                    FakeStoreCall::PersistIntent
                        | FakeStoreCall::ReplaceActive
                        | FakeStoreCall::WriteStaging
                        | FakeStoreCall::DeleteStaging
                        | FakeStoreCall::CommitJournal
                ))
        );
        assert_recovered_both_ways(&service, u64::MAX - 1, &persisted_receipt);
        let terminal = service.events_since(u64::MAX);
        assert_eq!(terminal.latest_epoch, u64::MAX);
        assert!(!terminal.gap_detected);
        assert!(terminal.events.is_empty());
    }

    #[test]
    fn ambiguous_final_delete_commit_replay_reconciles_terminal_authority_without_writes() {
        let mut journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        journal.global_epoch = u64::MAX - 2;
        let store = Arc::new(AfterEffectCommitUnknownStore::new(journal.clone()));
        let service = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );
        let set_id = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
        let created = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("delete-before-terminal").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("a5a5a5a5-b6b6-c7c7-d8d8-e9e9e9e9e9e9"),
            })
            .expect("seed MAX minus one authority");
        let expected_revision = created.new_revision.clone();
        let token = idempotency("b6b6b6b6-c7c7-d8d8-e9e9-f0f0f0f0f0f0");
        store.fail_commit_after_effect_after(0);

        let error = service
            .delete_set(DeleteCredentialSet {
                set_id: set_id.clone(),
                expected_revision: expected_revision.clone(),
                idempotency_token: token.clone(),
            })
            .expect_err("final delete journal readback is ambiguous");

        assert_eq!(error.code, CredentialErrorCode::CommitUnknown);
        assert_eq!(service.snapshot_status().global_epoch, u64::MAX - 1);
        let authoritative = store.journal_snapshot();
        assert_eq!(authoritative.global_epoch, u64::MAX);
        let persisted_receipt = authoritative
            .idempotency_entry(&token)
            .expect("committed delete history")
            .receipt
            .clone();
        let calls_before_replay = store.calls().len();
        let writes_before_replay = store.active_write_count();

        let replay = service
            .delete_set(DeleteCredentialSet {
                set_id,
                expected_revision,
                idempotency_token: token,
            })
            .expect("exact delete replay reconciles authoritative completion");

        assert_eq!(replay, persisted_receipt);
        assert_eq!(service.snapshot_status().global_epoch, u64::MAX);
        assert_eq!(store.active_write_count(), writes_before_replay);
        assert!(
            store.calls()[calls_before_replay..]
                .iter()
                .all(|call| !matches!(
                    call,
                    FakeStoreCall::PersistIntent
                        | FakeStoreCall::ReplaceActive
                        | FakeStoreCall::WriteStaging
                        | FakeStoreCall::DeleteStaging
                        | FakeStoreCall::CommitJournal
                ))
        );
        assert_recovered_both_ways(&service, u64::MAX - 1, &persisted_receipt);
        assert!(service.events_since(u64::MAX).events.is_empty());
    }

    #[test]
    fn terminal_epoch_rejects_activation_prepare_before_intent_or_staging() {
        let mut journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        journal.global_epoch = u64::MAX;
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(23));
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal.clone(),
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let set_id = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
        let before = service.snapshot_status();

        let error = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("must-not-stage-past-max").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 23,
                proposed_settings_revision: 24,
                idempotency_token: idempotency("a4a4a4a4-b5b5-c6c6-d7d7-e8e8e8e8e8e8"),
            })
            .expect_err("terminal epoch cannot reserve an activation event");

        assert_eq!(error.code, CredentialErrorCode::RecoveryRequired);
        assert_eq!(
            error.recovery_action,
            CredentialSafeRecoveryAction::Reconcile
        );
        assert_eq!(service.snapshot_status(), before);
        assert_eq!(store.journal_snapshot(), journal);
        assert_eq!(store.active_write_count(), 0);
        assert_eq!(store.staging_count(), 0);
        assert!(settings.calls().is_empty());
        assert!(store.calls().iter().all(|call| !matches!(
            call,
            FakeStoreCall::PersistIntent
                | FakeStoreCall::ReplaceActive
                | FakeStoreCall::WriteStaging
                | FakeStoreCall::DeleteStaging
                | FakeStoreCall::CommitJournal
        )));
    }

    #[test]
    fn event_cursor_detects_a_committed_epoch_missing_from_the_published_tail() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = CredentialService::new(
            store,
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );
        service
            .replace_set(ReplaceCredentialSet {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("published-generation").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("c2c2c2c2-d3d3-e4e4-f5f5-a6a6a6a6a6a6"),
            })
            .expect("first committed event");

        // Deterministically model the observable interval after journal epoch
        // installation and before the matching event-log insertion.
        service
            .journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .global_epoch = 2;

        let batch = service.events_since(1);
        assert_eq!(batch.latest_epoch, 2);
        assert!(batch.gap_detected);
        assert!(batch.events.is_empty());
    }

    #[test]
    fn event_snapshot_reports_gap_when_retention_overtakes_a_captured_latest_epoch() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = Arc::new(CredentialService::with_event_capacity(
            store,
            journal,
            Arc::new(DeterministicTokenSource::default()),
            1,
        ));
        let set_id = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
        let initial = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("snapshot-generation-one").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("73737373-8484-9595-a6a6-b7b7b7b7b7b7"),
            })
            .expect("initial event");
        let reader_cursor = service.snapshot_status().global_epoch;
        assert_eq!(reader_cursor, 1);

        let (snapshot_captured_tx, snapshot_captured_rx) = mpsc::channel();
        let (resume_reader_tx, resume_reader_rx) = mpsc::channel();
        service.pause_next_event_snapshot(snapshot_captured_tx, resume_reader_rx);
        let reader_service = Arc::clone(&service);
        let reader = std::thread::spawn(move || reader_service.events_since(reader_cursor));
        snapshot_captured_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reader captures journal epoch before later commits");

        let second = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("snapshot-generation-two").expect("API key"),
                expected_revision: initial.new_revision,
                idempotency_token: idempotency("84848484-9595-a6a6-b7b7-c8c8c8c8c8c8"),
            })
            .expect("epoch N publishes");
        service
            .replace_set(ReplaceCredentialSet {
                set_id,
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("snapshot-generation-three")
                    .expect("API key"),
                expected_revision: second.new_revision,
                idempotency_token: idempotency("95959595-a6a6-b7b7-c8c8-d9d9d9d9d9d9"),
            })
            .expect("epoch N plus one publishes and evicts N");
        resume_reader_tx.send(()).expect("resume event reader");

        let batch = reader.join().expect("event reader completes");
        assert_eq!(batch.latest_epoch, reader_cursor);
        assert!(batch.gap_detected);
        assert!(batch.events.is_empty());
        assert_eq!(service.snapshot_status().global_epoch, reader_cursor + 2);
    }

    #[test]
    fn event_snapshot_never_returns_events_newer_than_its_advertised_latest_epoch() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = Arc::new(CredentialService::with_event_capacity(
            store,
            journal,
            Arc::new(DeterministicTokenSource::default()),
            2,
        ));
        let set_id = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
        let initial = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("bounded-generation-one").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("a7a7a7a7-b8b8-c9c9-dada-ebebebebebeb"),
            })
            .expect("initial event");
        let reader_cursor = service.snapshot_status().global_epoch;
        assert_eq!(reader_cursor, 1);

        let (snapshot_captured_tx, snapshot_captured_rx) = mpsc::channel();
        let (resume_reader_tx, resume_reader_rx) = mpsc::channel();
        service.pause_next_event_snapshot(snapshot_captured_tx, resume_reader_rx);
        let reader_service = Arc::clone(&service);
        let reader = std::thread::spawn(move || reader_service.events_since(reader_cursor));
        snapshot_captured_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reader captures journal epoch before later commits");

        let second = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("bounded-generation-two").expect("API key"),
                expected_revision: initial.new_revision,
                idempotency_token: idempotency("b8b8b8b8-c9c9-dada-ebeb-fcfcfcfcfcfc"),
            })
            .expect("first future event publishes");
        service
            .replace_set(ReplaceCredentialSet {
                set_id,
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("bounded-generation-three").expect("API key"),
                expected_revision: second.new_revision,
                idempotency_token: idempotency("c9c9c9c9-dada-ebeb-fcfc-adadadadadad"),
            })
            .expect("second future event publishes");
        resume_reader_tx.send(()).expect("resume event reader");

        let batch = reader.join().expect("event reader completes");
        assert_eq!(batch.latest_epoch, reader_cursor);
        assert!(!batch.gap_detected);
        assert!(batch.events.is_empty());
        assert_eq!(service.snapshot_status().global_epoch, reader_cursor + 2);
    }

    #[test]
    fn failed_exact_readback_never_publishes_a_success_event() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        store.corrupt_next_readback();
        let service = CredentialService::new(
            store,
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );

        let error = service
            .replace_set(ReplaceCredentialSet {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("unverified").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("22222222-aaaa-bbbb-cccc-333333333333"),
            })
            .expect_err("exact readback mismatch");

        assert_eq!(error.code, CredentialErrorCode::CommitUnknown);
        assert!(service.events_since(0).events.is_empty());
        assert_eq!(service.snapshot_status().global_epoch, 0);
    }

    #[test]
    fn shared_active_and_staging_verifier_maps_absent_or_mismatched_readback_to_commit_unknown() {
        let expected = EncodedCredentialRecord::from_boundary_bytes(b"expected-record".to_vec());
        let exact = EncodedCredentialRecord::from_boundary_bytes(b"expected-record".to_vec());
        let mismatch = EncodedCredentialRecord::from_boundary_bytes(b"mismatched-record".to_vec());

        assert_eq!(verify_exact_store_readback(&expected, Some(&exact)), Ok(()));
        assert_eq!(
            verify_exact_store_readback(&expected, None),
            Err(CredentialStoreFailure::CommitUnknown)
        );
        assert_eq!(
            verify_exact_store_readback(&expected, Some(&mismatch)),
            Err(CredentialStoreFailure::CommitUnknown)
        );
    }

    #[test]
    fn concurrent_writers_with_one_expected_revision_have_one_cas_winner() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let services = [
            Arc::new(CredentialService::new(
                store.clone(),
                journal.clone(),
                Arc::new(DeterministicTokenSource::default()),
            )),
            Arc::new(CredentialService::new(
                store.clone(),
                journal,
                Arc::new(DeterministicTokenSource::default()),
            )),
        ];
        let barrier = Arc::new(Barrier::new(3));
        let mut workers = Vec::new();
        for (service, (secret, token)) in services.iter().cloned().zip([
            ("race-one", "33333333-aaaa-bbbb-cccc-444444444444"),
            ("race-two", "44444444-aaaa-bbbb-cccc-555555555555"),
        ]) {
            let barrier = barrier.clone();
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                service.replace_set(ReplaceCredentialSet {
                    set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                    auth_method_id: AuthMethodId::ApiKey,
                    material: StoredSecretBundle::api_key(secret).expect("API key"),
                    expected_revision: None,
                    idempotency_token: idempotency(token),
                })
            }));
        }
        barrier.wait();
        let results = workers
            .into_iter()
            .map(|worker| worker.join().expect("worker does not panic"))
            .collect::<Vec<_>>();

        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter_map(|result| result.as_ref().err())
                .filter(|error| error.code == CredentialErrorCode::RevisionConflict)
                .count(),
            1
        );
        assert_eq!(store.active_write_count(), 1);
        // The loser loaded the winner's committed journal before refusing,
        // so both services have observed the one commit.
        assert!(
            services
                .iter()
                .all(|service| service.snapshot_status().global_epoch == 1)
        );
    }

    #[test]
    fn native_failure_kinds_remain_distinct_content_free_public_errors() {
        let cases = [
            (
                CredentialStoreFailure::Missing,
                CredentialErrorCode::Missing,
            ),
            (CredentialStoreFailure::Locked, CredentialErrorCode::Locked),
            (
                CredentialStoreFailure::AccessDenied,
                CredentialErrorCode::AccessDenied,
            ),
            (
                CredentialStoreFailure::Cancelled,
                CredentialErrorCode::Cancelled,
            ),
            (
                CredentialStoreFailure::Unavailable,
                CredentialErrorCode::StoreUnavailable,
            ),
            (
                CredentialStoreFailure::PermissionHardeningFailed,
                CredentialErrorCode::PermissionHardeningFailed,
            ),
            (
                CredentialStoreFailure::Unsupported,
                CredentialErrorCode::StoreUnsupported,
            ),
            (
                CredentialStoreFailure::CorruptRecord,
                CredentialErrorCode::CorruptRecord,
            ),
            (
                CredentialStoreFailure::UnsupportedSchema,
                CredentialErrorCode::UnsupportedSchema,
            ),
            (
                CredentialStoreFailure::PayloadTooLarge,
                CredentialErrorCode::PayloadTooLarge,
            ),
            (
                CredentialStoreFailure::AmbiguousMatch,
                CredentialErrorCode::AmbiguousMatch,
            ),
            (
                CredentialStoreFailure::OperationInProgress,
                CredentialErrorCode::OperationInProgress,
            ),
            (
                CredentialStoreFailure::CommitUnknown,
                CredentialErrorCode::CommitUnknown,
            ),
            (
                CredentialStoreFailure::Internal,
                CredentialErrorCode::Internal,
            ),
        ];

        for (failure, expected_code) in cases {
            let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
            let store = Arc::new(FakeCredentialStore::new(journal.clone()));
            store.fail_next(FakeStoreCall::ReadActive, failure);
            let service = CredentialService::new(
                store.clone(),
                journal,
                Arc::new(DeterministicTokenSource::default()),
            );

            let error = service
                .resolve_for_use(CredentialUseRequest {
                    set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                    consumer_id: "asr.deepgram",
                    auth_method_id: AuthMethodId::ApiKey,
                    purpose: CredentialPurpose::Asr,
                    audience: CredentialAudience::SecureNetworkOrigin {
                        scheme: SecureTransportScheme::Wss,
                        canonical_host: "api.deepgram.com".to_string(),
                        effective_port: 443,
                    },
                })
                .expect_err("scripted store failure");

            assert_eq!(error.code, expected_code, "failure {failure:?}");
            assert_eq!(store.entry_read_count(), 1);
            assert_eq!(store.active_write_count(), 0);
        }
    }

    #[test]
    fn a_stalled_worker_blocks_retry_until_the_adapter_reports_completion() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        store.fail_next(
            FakeStoreCall::BeginMutation,
            CredentialStoreFailure::StalledWorker,
        );
        let service = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );
        let set_id = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);

        let stalled = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("first-attempt").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("55555555-aaaa-bbbb-cccc-666666666666"),
            })
            .expect_err("deadline crosses into stalled state");
        assert_eq!(stalled.code, CredentialErrorCode::StalledWorker);
        let first_stalled_operation = service
            .snapshot_status()
            .worker
            .operation_id
            .expect("stalled operation identity");

        let rejected = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("must-not-run").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("66666666-aaaa-bbbb-cccc-777777777777"),
            })
            .expect_err("competing mutation rejected");
        assert_eq!(rejected.code, CredentialErrorCode::StalledWorker);
        assert_eq!(
            store
                .calls()
                .iter()
                .filter(|call| **call == FakeStoreCall::BeginMutation)
                .count(),
            1
        );

        let stale_operation = CredentialOperationId::parse("ffffffff-eeee-dddd-cccc-bbbbbbbbbbbb")
            .expect("canonical stale operation");
        assert!(!service.complete_stalled_operation(&stale_operation));
        assert_eq!(
            service.snapshot_status().worker.state,
            CredentialWorkerState::Stalled
        );
        assert!(service.complete_stalled_operation(&first_stalled_operation));
        assert!(!service.complete_stalled_operation(&first_stalled_operation));

        store.fail_next(
            FakeStoreCall::BeginMutation,
            CredentialStoreFailure::StalledWorker,
        );
        let second_stalled = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("second-stall").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("67676767-7878-8989-9090-a1a1a1a1a1a1"),
            })
            .expect_err("a later operation stalls independently");
        assert_eq!(second_stalled.code, CredentialErrorCode::StalledWorker);
        let second_stalled_operation = service
            .snapshot_status()
            .worker
            .operation_id
            .expect("second stalled operation identity");
        assert_ne!(second_stalled_operation, first_stalled_operation);
        assert!(!service.complete_stalled_operation(&first_stalled_operation));
        assert_eq!(
            service.snapshot_status().worker.state,
            CredentialWorkerState::Stalled
        );
        assert!(service.complete_stalled_operation(&second_stalled_operation));
        assert!(!service.complete_stalled_operation(&second_stalled_operation));

        service
            .replace_set(ReplaceCredentialSet {
                set_id,
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("after-return").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("77777777-aaaa-bbbb-cccc-888888888888"),
            })
            .expect("explicit completion permits a new mutation");
        assert_eq!(
            service.snapshot_status().worker.state,
            CredentialWorkerState::Idle
        );
    }

    #[test]
    fn staged_activation_is_invisible_until_settings_and_active_record_commit() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(7));
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let set_id = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
        let initial = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("old-generation").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("88888888-aaaa-bbbb-cccc-999999999999"),
            })
            .expect("initial active generation");

        let prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("staged-generation").expect("API key"),
                expected_revision: initial.new_revision.clone(),
                expected_settings_revision: 7,
                proposed_settings_revision: 8,
                idempotency_token: idempotency("99999999-aaaa-bbbb-cccc-aaaaaaaaaaaa"),
            })
            .expect("prepare");

        let prepared_status = service.snapshot_status();
        assert_eq!(prepared_status.global_epoch, 1);
        assert!(prepared_status.pending_activation.is_some());
        assert_eq!(store.staging_count(), 1);
        assert!(service.events_since(1).events.is_empty());
        let before_commit = service
            .resolve_for_use(CredentialUseRequest {
                set_id: set_id.clone(),
                consumer_id: "asr.deepgram",
                auth_method_id: AuthMethodId::ApiKey,
                purpose: CredentialPurpose::Asr,
                audience: CredentialAudience::SecureNetworkOrigin {
                    scheme: SecureTransportScheme::Wss,
                    canonical_host: "api.deepgram.com".to_string(),
                    effective_port: 443,
                },
            })
            .expect("old active remains resolvable");
        assert_eq!(
            match before_commit {
                CredentialResolution::Stored(lease) => {
                    lease.expose_api_key(str::to_owned)
                }
                CredentialResolution::NonStore(_) => None,
            },
            Some("old-generation".to_string())
        );
        let reserved = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("must-not-overtake").expect("API key"),
                expected_revision: initial.new_revision,
                idempotency_token: idempotency("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"),
            })
            .expect_err("pending activation reserves its set");
        assert_eq!(reserved.code, CredentialErrorCode::OperationInProgress);

        let activated = service
            .commit_settings_activation(prepared)
            .expect("commit staged credential and settings");
        let status = service.snapshot_status();
        assert_eq!(status.global_epoch, 2);
        assert!(status.pending_activation.is_none());
        assert_eq!(
            activated.new_revision,
            status
                .sets
                .iter()
                .find(|set| { set.set_id == set_id })
                .and_then(|set| set.revision.clone())
        );
        assert_eq!(store.staging_count(), 0);
        assert_eq!(settings.current_revision(), 8);
        assert!(!settings.has_pending_marker());
        assert_eq!(
            settings.calls(),
            vec![
                FakeSettingsCall::ReadGeneration,
                FakeSettingsCall::PersistPending,
                FakeSettingsCall::VerifyPending,
                FakeSettingsCall::VerifyCommitted,
                FakeSettingsCall::ClearPending,
            ]
        );
        let event_batch = service.events_since(1);
        assert!(!event_batch.gap_detected);
        assert_eq!(event_batch.events.len(), 1);
        assert_eq!(event_batch.events[0].receipt, activated);
    }

    #[test]
    fn pending_activation_reserves_only_its_target_set_for_resolution() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(5));
        let service = CredentialService::with_settings_activation_port(
            store,
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings,
        );
        service
            .replace_set(ReplaceCredentialSet {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Openai),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("unrelated-openai").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("56565656-7878-9090-1212-343434343434"),
            })
            .expect("unrelated committed set");
        service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("deepgram-staging").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 5,
                proposed_settings_revision: 6,
                idempotency_token: idempotency("67676767-8989-1010-2323-454545454545"),
            })
            .expect("prepare Deepgram");

        let resolution = service
            .resolve_for_use(CredentialUseRequest {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Openai),
                consumer_id: "asr.api",
                auth_method_id: AuthMethodId::ApiKey,
                purpose: CredentialPurpose::Asr,
                audience: CredentialAudience::SecureNetworkOrigin {
                    scheme: SecureTransportScheme::Https,
                    canonical_host: "api.openai.com".to_string(),
                    effective_port: 443,
                },
            })
            .expect("unrelated committed authority remains resolvable");
        let CredentialResolution::Stored(lease) = resolution else {
            panic!("stored lease expected")
        };
        assert_eq!(
            lease.expose_api_key(str::to_owned),
            Some("unrelated-openai".to_string())
        );
    }

    #[test]
    fn pending_activation_reserves_its_global_successor_against_interleaving_commits() {
        let mut journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        journal.global_epoch = u64::MAX - 1;
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(31));
        let tokens = Arc::new(DeterministicTokenSource::default());
        let activation_service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            tokens.clone(),
            settings.clone(),
        );
        let prepared = activation_service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("reserved-final-generation")
                    .expect("API key"),
                expected_revision: None,
                expected_settings_revision: 31,
                proposed_settings_revision: 32,
                idempotency_token: idempotency("b5b5b5b5-c6c6-d7d7-e8e8-f9f9f9f9f9f9"),
            })
            .expect("prepare reserves MAX as its successor");

        let interleaver = CredentialService::new(store.clone(), store.journal_snapshot(), tokens);
        let before_status = activation_service.snapshot_status();
        let before_journal = store.journal_snapshot();
        let before_calls = store.calls().len();
        let before_active_writes = store.active_write_count();
        let before_staging = store.staging_count();
        let error = interleaver
            .replace_set(ReplaceCredentialSet {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Openai),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("interleaving-final-epoch").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("c6c6c6c6-d7d7-e8e8-f9f9-a0a0a0a0a0a0"),
            })
            .expect_err("pending activation globally reserves the next epoch");

        assert_eq!(error.code, CredentialErrorCode::OperationInProgress);
        assert_eq!(activation_service.snapshot_status(), before_status);
        assert_eq!(store.journal_snapshot(), before_journal);
        assert_eq!(store.active_write_count(), before_active_writes);
        assert_eq!(store.staging_count(), before_staging);
        assert!(settings.calls().is_empty());
        assert!(store.calls()[before_calls..].iter().all(|call| !matches!(
            call,
            FakeStoreCall::PersistIntent
                | FakeStoreCall::ReplaceActive
                | FakeStoreCall::WriteStaging
                | FakeStoreCall::DeleteStaging
                | FakeStoreCall::CommitJournal
        )));

        let receipt = activation_service
            .commit_settings_activation(prepared)
            .expect("reserved activation publishes the final epoch");
        assert_eq!(receipt.result_code, CredentialMutationResultCode::Created);
        assert_eq!(activation_service.snapshot_status().global_epoch, u64::MAX);
        assert_eq!(store.journal_snapshot().global_epoch, u64::MAX);
        assert_eq!(store.staging_count(), 0);
        let final_batch = activation_service.events_since(u64::MAX - 1);
        assert!(!final_batch.gap_detected);
        assert_eq!(final_batch.events.len(), 1);
        assert_eq!(final_batch.events[0].global_epoch, u64::MAX);
        assert!(activation_service.events_since(u64::MAX).events.is_empty());
    }

    #[test]
    fn completed_replace_and_delete_replay_while_activation_holds_global_reservation() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(61));
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let replay_set = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Openai);
        let replace_token = idempotency("f9f9f9f9-a0a0-b1b1-c2c2-d3d3d3d3d3d3");
        let replace = service
            .replace_set(ReplaceCredentialSet {
                set_id: replay_set.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("completed-replace").expect("API key"),
                expected_revision: None,
                idempotency_token: replace_token.clone(),
            })
            .expect("replace commits");
        let delete_token = idempotency("a0a0a0a0-b1b1-c2c2-d3d3-e4e4e4e4e4e4");
        let delete = service
            .delete_set(DeleteCredentialSet {
                set_id: replay_set.clone(),
                expected_revision: replace.new_revision.clone(),
                idempotency_token: delete_token.clone(),
            })
            .expect("delete commits");
        service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("reserved-activation").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 61,
                proposed_settings_revision: 62,
                idempotency_token: idempotency("b1b1b1b1-c2c2-d3d3-e4e4-f5f5f5f5f5f5"),
            })
            .expect("activation reserves epoch three");

        let before_status = service.snapshot_status();
        let before_journal = store.journal_snapshot();
        let before_calls = store.calls().len();
        let before_active_writes = store.active_write_count();
        let before_staging = store.staging_count();
        let replayed_replace = service
            .replace_set(ReplaceCredentialSet {
                set_id: replay_set.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("completed-replace").expect("API key"),
                expected_revision: None,
                idempotency_token: replace_token,
            })
            .expect("completed replace replays without claiming the reservation");
        let replayed_delete = service
            .delete_set(DeleteCredentialSet {
                set_id: replay_set,
                expected_revision: replace.new_revision.clone(),
                idempotency_token: delete_token,
            })
            .expect("completed delete replays without claiming the reservation");

        assert_eq!(replayed_replace, replace);
        assert_eq!(replayed_delete, delete);
        assert_eq!(service.snapshot_status(), before_status);
        assert_eq!(store.journal_snapshot(), before_journal);
        assert_eq!(store.active_write_count(), before_active_writes);
        assert_eq!(store.staging_count(), before_staging);
        assert!(settings.calls().is_empty());
        assert!(store.calls()[before_calls..].iter().all(|call| !matches!(
            call,
            FakeStoreCall::PersistIntent
                | FakeStoreCall::ReplaceActive
                | FakeStoreCall::WriteStaging
                | FakeStoreCall::DeleteStaging
                | FakeStoreCall::CommitJournal
        )));
        let no_new_event = service.events_since(before_status.global_epoch);
        assert!(!no_new_event.gap_detected);
        assert!(no_new_event.events.is_empty());
    }

    #[test]
    fn unresolved_pending_intent_blocks_activation_reservation_without_writes() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        store.fail_next(
            FakeStoreCall::ReplaceActive,
            CredentialStoreFailure::Unavailable,
        );
        let settings = Arc::new(FakeSettingsActivationPort::new(41));
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        service
            .replace_set(ReplaceCredentialSet {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("unresolved-intent").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("d7d7d7d7-e8e8-f9f9-a0a0-b1b1b1b1b1b1"),
            })
            .expect_err("scripted active write leaves a pending intent");
        assert_eq!(store.journal_snapshot().pending_intents.len(), 1);

        let before_status = service.snapshot_status();
        let before_journal = store.journal_snapshot();
        let before_calls = store.calls().len();
        let before_active_writes = store.active_write_count();
        let error = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Openai),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("must-not-reserve").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 41,
                proposed_settings_revision: 42,
                idempotency_token: idempotency("e8e8e8e8-f9f9-a0a0-b1b1-c2c2c2c2c2c2"),
            })
            .expect_err("unresolved intent must settle before activation reserves an epoch");

        assert_eq!(error.code, CredentialErrorCode::OperationInProgress);
        assert_eq!(service.snapshot_status(), before_status);
        assert_eq!(store.journal_snapshot(), before_journal);
        assert_eq!(store.active_write_count(), before_active_writes);
        assert_eq!(store.staging_count(), 0);
        assert!(settings.calls().is_empty());
        assert!(store.calls()[before_calls..].iter().all(|call| !matches!(
            call,
            FakeStoreCall::PersistIntent
                | FakeStoreCall::ReplaceActive
                | FakeStoreCall::WriteStaging
                | FakeStoreCall::DeleteStaging
                | FakeStoreCall::CommitJournal
        )));
    }

    #[test]
    fn prepared_activation_with_tampered_successor_is_rejected_write_free() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(71));
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let mut prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("exact-successor").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 71,
                proposed_settings_revision: 72,
                idempotency_token: idempotency("c2c2c2c2-d3d3-e4e4-f5f5-a6a6a6a6a6a6"),
            })
            .expect("prepare exact successor");
        prepared.proposed_global_epoch = 2;

        let before_status = service.snapshot_status();
        let before_journal = store.journal_snapshot();
        let before_calls = store.calls().len();
        let before_active_writes = store.active_write_count();
        let before_staging = store.staging_count();
        let error = service
            .commit_settings_activation(prepared)
            .expect_err("tampered prepared successor cannot continue");

        assert_eq!(error.code, CredentialErrorCode::RecoveryRequired);
        assert_eq!(
            error.recovery_action,
            CredentialSafeRecoveryAction::Reconcile
        );
        assert_eq!(service.snapshot_status(), before_status);
        assert_eq!(store.journal_snapshot(), before_journal);
        assert_eq!(store.active_write_count(), before_active_writes);
        assert_eq!(store.staging_count(), before_staging);
        assert!(settings.calls().is_empty());
        assert!(store.calls()[before_calls..].iter().all(|call| !matches!(
            call,
            FakeStoreCall::PersistIntent
                | FakeStoreCall::ReplaceActive
                | FakeStoreCall::WriteStaging
                | FakeStoreCall::DeleteStaging
                | FakeStoreCall::CommitJournal
        )));
    }

    #[test]
    fn settings_failure_discards_staging_without_epoch_or_event() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(12));
        settings.fail_next(
            FakeSettingsCall::PersistPending,
            CredentialStoreFailure::Unavailable,
        );
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );

        let prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("never-active").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 12,
                proposed_settings_revision: 13,
                idempotency_token: idempotency("bbbbbbbb-cccc-dddd-eeee-ffffffffffff"),
            })
            .expect("prepare");
        assert_eq!(store.staging_count(), 1);

        let error = service
            .commit_settings_activation(prepared)
            .expect_err("settings persistence fails");

        assert_eq!(error.code, CredentialErrorCode::StoreUnavailable);
        assert_eq!(service.snapshot_status().global_epoch, 0);
        assert!(service.snapshot_status().pending_activation.is_none());
        assert_eq!(store.staging_count(), 0);
        assert_eq!(store.active_write_count(), 0);
        assert_eq!(settings.current_revision(), 12);
        assert!(!settings.has_pending_marker());
        assert!(service.events_since(0).events.is_empty());
    }

    #[test]
    fn every_active_readback_error_after_a_write_is_commit_unknown() {
        let failures = [
            CredentialStoreFailure::Missing,
            CredentialStoreFailure::Locked,
            CredentialStoreFailure::AccessDenied,
            CredentialStoreFailure::Cancelled,
            CredentialStoreFailure::Unavailable,
            CredentialStoreFailure::PermissionHardeningFailed,
            CredentialStoreFailure::Unsupported,
            CredentialStoreFailure::CorruptRecord,
            CredentialStoreFailure::UnsupportedSchema,
            CredentialStoreFailure::PayloadTooLarge,
            CredentialStoreFailure::AmbiguousMatch,
            CredentialStoreFailure::RevisionConflict,
            CredentialStoreFailure::OperationInProgress,
            CredentialStoreFailure::StalledWorker,
            CredentialStoreFailure::CommitUnknown,
            CredentialStoreFailure::Internal,
        ];

        for (index, failure) in failures.into_iter().enumerate() {
            let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
            let store = Arc::new(FakeCredentialStore::new(journal.clone()));
            let service = CredentialService::new(
                store.clone(),
                journal,
                Arc::new(DeterministicTokenSource::default()),
            );
            store.fail_next(FakeStoreCall::ReadbackActive, failure);

            let error = service
                .replace_set(ReplaceCredentialSet {
                    set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                    auth_method_id: AuthMethodId::ApiKey,
                    material: StoredSecretBundle::api_key(format!("readback-cut-{index}"))
                        .expect("API key"),
                    expected_revision: None,
                    idempotency_token: idempotency(&format!(
                        "a2a2a2a2-b3b3-c4c4-d5d5-{suffix:012x}",
                        suffix = index + 1
                    )),
                })
                .expect_err("post-write readback failure is ambiguous");

            assert_eq!(error.code, CredentialErrorCode::CommitUnknown);
            assert_eq!(store.active_write_count(), 1);
            assert_eq!(store.journal_snapshot().pending_intents.len(), 1);
            assert_eq!(service.snapshot_status().global_epoch, 0);
            assert!(service.events_since(0).events.is_empty());
        }
    }

    #[test]
    fn uncertain_settings_write_retains_recovery_gate_and_staging_until_reconciled() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(14));
        settings.fail_after_effect_next(
            FakeSettingsCall::PersistPending,
            CredentialStoreFailure::CommitUnknown,
        );
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("uncertain-settings").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 14,
                proposed_settings_revision: 15,
                idempotency_token: idempotency("71717171-8282-9393-a4a4-b5b5b5b5b5b5"),
            })
            .expect("prepare");
        let operation_id = prepared.operation_id.clone();

        let error = service
            .commit_settings_activation(prepared)
            .expect_err("settings write outcome is uncertain");

        assert_eq!(error.code, CredentialErrorCode::CommitUnknown);
        assert_eq!(settings.current_revision(), 15);
        assert!(settings.has_pending_marker());
        assert_eq!(store.staging_count(), 1);
        assert_eq!(
            service
                .snapshot_status()
                .pending_activation
                .expect("uncertain settings remain gated")
                .stage,
            CredentialActivationStage::RecoveryRequired
        );
        assert_eq!(
            service
                .resolve_for_use(deepgram_use_request())
                .expect_err("uncertain settings cannot activate a credential")
                .code,
            CredentialErrorCode::RecoveryRequired
        );
        assert!(service.events_since(0).events.is_empty());

        let receipt = service
            .recover_settings_activation(&operation_id)
            .expect("recovery rolls back the revision-fenced settings marker");
        assert_eq!(receipt.result_code, CredentialMutationResultCode::NoChange);
        assert_eq!(settings.current_revision(), 14);
        assert!(!settings.has_pending_marker());
        assert_eq!(store.staging_count(), 0);
        assert!(service.snapshot_status().pending_activation.is_none());
    }

    #[test]
    fn definite_active_write_failure_restores_settings_and_discards_activation() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(20));
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("definite-failure").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 20,
                proposed_settings_revision: 21,
                idempotency_token: idempotency("cccccccc-dddd-eeee-ffff-000000000001"),
            })
            .expect("prepare");
        store.fail_next(
            FakeStoreCall::ReplaceActive,
            CredentialStoreFailure::AccessDenied,
        );

        let error = service
            .commit_settings_activation(prepared)
            .expect_err("definite active write failure");

        assert_eq!(error.code, CredentialErrorCode::AccessDenied);
        assert_eq!(settings.current_revision(), 20);
        assert!(!settings.has_pending_marker());
        assert_eq!(store.staging_count(), 0);
        assert_eq!(store.active_write_count(), 0);
        assert_eq!(service.snapshot_status().global_epoch, 0);
        assert!(service.snapshot_status().pending_activation.is_none());
        assert!(service.events_since(0).events.is_empty());
        assert_eq!(
            settings.calls(),
            vec![
                FakeSettingsCall::ReadGeneration,
                FakeSettingsCall::PersistPending,
                FakeSettingsCall::VerifyPending,
                FakeSettingsCall::RestoreBackup,
            ]
        );
    }

    #[test]
    fn failed_revision_fenced_rollback_preserves_recovery_and_staging() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(24));
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("rollback-required").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 24,
                proposed_settings_revision: 25,
                idempotency_token: idempotency("81818181-9292-a3a3-b4b4-c5c5c5c5c5c5"),
            })
            .expect("prepare");
        let operation_id = prepared.operation_id.clone();
        store.fail_next(
            FakeStoreCall::ReplaceActive,
            CredentialStoreFailure::AccessDenied,
        );
        settings.fail_next(
            FakeSettingsCall::RestoreBackup,
            CredentialStoreFailure::Unavailable,
        );

        let error = service
            .commit_settings_activation(prepared)
            .expect_err("failed rollback cannot be reported as a definite abort");

        assert_eq!(error.code, CredentialErrorCode::RecoveryRequired);
        assert_eq!(settings.current_revision(), 25);
        assert!(settings.has_pending_marker());
        assert_eq!(store.staging_count(), 1);
        assert_eq!(store.active_write_count(), 0);
        assert_eq!(
            service
                .snapshot_status()
                .pending_activation
                .expect("rollback failure remains durable")
                .stage,
            CredentialActivationStage::RecoveryRequired
        );
        assert!(service.events_since(0).events.is_empty());

        let receipt = service
            .recover_settings_activation(&operation_id)
            .expect("retry can complete the rollback");
        assert_eq!(receipt.result_code, CredentialMutationResultCode::NoChange);
        assert_eq!(settings.current_revision(), 24);
        assert!(!settings.has_pending_marker());
        assert_eq!(store.staging_count(), 0);
        assert!(service.snapshot_status().pending_activation.is_none());
    }

    #[test]
    fn uncertain_activation_commit_gates_then_recovers_idempotently() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(30));
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("recover-generation").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 30,
                proposed_settings_revision: 31,
                idempotency_token: idempotency("ffffffff-0000-1111-2222-000000000004"),
            })
            .expect("prepare");
        let operation_id = prepared.operation_id.clone();
        store.fail_after(
            FakeStoreCall::CommitJournal,
            2,
            CredentialStoreFailure::Unavailable,
        );

        let uncertain = service
            .commit_settings_activation(prepared)
            .expect_err("final journal commit is uncertain");
        assert_eq!(uncertain.code, CredentialErrorCode::CommitUnknown);
        assert_eq!(service.snapshot_status().global_epoch, 0);
        assert_eq!(
            service
                .snapshot_status()
                .pending_activation
                .expect("recovery gate")
                .stage,
            CredentialActivationStage::RecoveryRequired
        );
        assert!(settings.has_pending_marker());
        assert!(service.events_since(0).events.is_empty());
        assert_eq!(
            service
                .resolve_for_use(deepgram_use_request())
                .expect_err("uncommitted active generation stays gated")
                .code,
            CredentialErrorCode::RecoveryRequired
        );

        let recovered = service
            .recover_settings_activation(&operation_id)
            .expect("active operation identity establishes commit");
        assert_eq!(
            recovered.result_code,
            CredentialMutationResultCode::Recovered
        );
        assert_eq!(service.snapshot_status().global_epoch, 1);
        assert!(service.snapshot_status().pending_activation.is_none());
        assert!(!settings.has_pending_marker());
        assert_eq!(service.events_since(0).events.len(), 1);

        let replay = service
            .recover_settings_activation(&operation_id)
            .expect("completed recovery replay");
        assert_eq!(replay, recovered);
        assert_eq!(service.snapshot_status().global_epoch, 1);
        assert_eq!(service.events_since(0).events.len(), 1);
    }

    #[test]
    fn activation_readback_error_is_commit_unknown_and_retains_recovery() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(32));
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("readback-unknown").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 32,
                proposed_settings_revision: 33,
                idempotency_token: idempotency("b2b2b2b2-c3c3-d4d4-e5e5-f6f6f6f6f6f6"),
            })
            .expect("prepare");
        let operation_id = prepared.operation_id.clone();
        store.fail_next(
            FakeStoreCall::ReadbackActive,
            CredentialStoreFailure::Unavailable,
        );

        let error = service
            .commit_settings_activation(prepared)
            .expect_err("active readback cannot establish the write");

        assert_eq!(error.code, CredentialErrorCode::CommitUnknown);
        assert_eq!(store.active_write_count(), 1);
        assert_eq!(store.staging_count(), 1);
        assert!(settings.has_pending_marker());
        assert_eq!(service.snapshot_status().global_epoch, 0);
        assert_eq!(
            service
                .snapshot_status()
                .pending_activation
                .expect("ambiguous active write remains recoverable")
                .stage,
            CredentialActivationStage::RecoveryRequired
        );
        assert!(service.events_since(0).events.is_empty());

        let receipt = service
            .recover_settings_activation(&operation_id)
            .expect("readback recovery verifies the active operation identity");
        assert_eq!(receipt.result_code, CredentialMutationResultCode::Recovered);
        assert_eq!(service.snapshot_status().global_epoch, 1);
        assert!(!settings.has_pending_marker());
        assert_eq!(store.staging_count(), 0);
        assert_eq!(service.events_since(0).events.len(), 1);
    }

    #[test]
    fn recovery_rejects_a_wrong_set_proposed_record_even_when_tokens_match() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(35));
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("proposed-generation").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 35,
                proposed_settings_revision: 36,
                idempotency_token: idempotency("01010101-2323-4545-6767-898989898989"),
            })
            .expect("prepare");
        store.fail_after(
            FakeStoreCall::CommitJournal,
            2,
            CredentialStoreFailure::Unavailable,
        );
        let error = service
            .commit_settings_activation(prepared.clone())
            .expect_err("active commit remains uncertain");
        assert_eq!(error.code, CredentialErrorCode::CommitUnknown);

        let wrong_set_record = CredentialRecordEnvelope::present(
            CredentialSetId::BuiltIn(BuiltInCredentialSetId::Openai),
            AuthMethodId::ApiKey,
            prepared.proposed_revision.clone(),
            prepared.operation_id.clone(),
            StoredSecretBundle::api_key("wrong-set-generation").expect("API key"),
        )
        .expect("valid record for the wrong set")
        .encode()
        .expect("encode");
        {
            let mut session = store
                .begin_mutation(&prepared.operation_id, &prepared.set_id)
                .expect("tamper session");
            session
                .replace_active(&prepared.set_id, wrong_set_record)
                .expect("inject wrong-set envelope under target key");
        }

        let recovery = service
            .recover_settings_activation(&prepared.operation_id)
            .expect_err("matching random tokens are not structural authority");

        assert_eq!(recovery.code, CredentialErrorCode::RecoveryRequired);
        assert_eq!(service.snapshot_status().global_epoch, 0);
        assert!(service.snapshot_status().pending_activation.is_some());
        assert!(settings.has_pending_marker());
        assert!(service.events_since(0).events.is_empty());
    }

    #[test]
    fn recovery_rejects_a_wrong_state_expected_record_before_rollback() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(37));
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let initial = service
            .replace_set(ReplaceCredentialSet {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("expected-generation").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("12121212-3434-5656-7878-909090909090"),
            })
            .expect("initial generation");
        let expected_revision = initial.new_revision.clone().expect("active revision");
        let prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("next-generation").expect("API key"),
                expected_revision: Some(expected_revision.clone()),
                expected_settings_revision: 37,
                proposed_settings_revision: 38,
                idempotency_token: idempotency("23232323-4545-6767-8989-010101010101"),
            })
            .expect("prepare");
        store.fail_next(
            FakeStoreCall::ReplaceActive,
            CredentialStoreFailure::CommitUnknown,
        );
        let error = service
            .commit_settings_activation(prepared.clone())
            .expect_err("active replacement remains uncertain");
        assert_eq!(error.code, CredentialErrorCode::CommitUnknown);

        let wrong_state_record = CredentialRecordEnvelope::tombstone(
            prepared.set_id.clone(),
            expected_revision,
            prepared.operation_id.clone(),
        )
        .encode()
        .expect("encode");
        {
            let mut session = store
                .begin_mutation(&prepared.operation_id, &prepared.set_id)
                .expect("tamper session");
            session
                .replace_active(&prepared.set_id, wrong_state_record)
                .expect("inject a tombstone where configured state is expected");
        }

        let recovery = service
            .recover_settings_activation(&prepared.operation_id)
            .expect_err("record state must agree with journal authority before rollback");

        assert_eq!(recovery.code, CredentialErrorCode::RecoveryRequired);
        assert_eq!(service.snapshot_status().global_epoch, 1);
        assert!(service.snapshot_status().pending_activation.is_some());
        assert!(settings.has_pending_marker());
        assert!(service.events_since(1).events.is_empty());
    }

    #[test]
    fn ambiguous_final_activation_cleanup_recovers_terminal_authority_without_writes() {
        let mut journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        journal.global_epoch = u64::MAX - 1;
        let store = Arc::new(AfterEffectCommitUnknownStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(39));
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let token = idempotency("c7c7c7c7-d8d8-e9e9-f0f0-a1a1a1a1a1a1");
        let prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("ambiguous-terminal-activation")
                    .expect("API key"),
                expected_revision: None,
                expected_settings_revision: 39,
                proposed_settings_revision: 40,
                idempotency_token: token.clone(),
            })
            .expect("prepare terminal activation reservation");
        let operation_id = prepared.operation_id.clone();
        store.fail_commit_after_effect_after(3);

        let error = service
            .commit_settings_activation(prepared)
            .expect_err("final cleanup journal readback is ambiguous");

        assert_eq!(error.code, CredentialErrorCode::CommitUnknown);
        assert_eq!(service.snapshot_status().global_epoch, u64::MAX - 1);
        assert_eq!(
            service
                .snapshot_status()
                .pending_activation
                .expect("cached cleanup gate")
                .stage,
            CredentialActivationStage::CleanupPending
        );
        let authoritative = store.journal_snapshot();
        assert_eq!(authoritative.global_epoch, u64::MAX);
        assert!(authoritative.pending_activation.is_none());
        let persisted_receipt = authoritative
            .idempotency_entry(&token)
            .expect("committed activation history")
            .receipt
            .clone();
        let calls_before_recovery = store.calls().len();
        let writes_before_recovery = store.active_write_count();
        let staging_before_recovery = store.staging_count();
        let settings_calls_before_recovery = settings.calls();

        let recovered = service
            .recover_settings_activation(&operation_id)
            .expect("authoritative completion is recovered in-process");

        assert_eq!(recovered, persisted_receipt);
        assert_eq!(service.snapshot_status().global_epoch, u64::MAX);
        assert!(service.snapshot_status().pending_activation.is_none());
        assert_eq!(store.active_write_count(), writes_before_recovery);
        assert_eq!(store.staging_count(), staging_before_recovery);
        assert_eq!(settings.calls(), settings_calls_before_recovery);
        assert!(
            store.calls()[calls_before_recovery..]
                .iter()
                .all(|call| !matches!(
                    call,
                    FakeStoreCall::PersistIntent
                        | FakeStoreCall::ReplaceActive
                        | FakeStoreCall::WriteStaging
                        | FakeStoreCall::DeleteStaging
                        | FakeStoreCall::CommitJournal
                ))
        );
        assert_recovered_both_ways(&service, u64::MAX - 1, &persisted_receipt);
        let terminal = service.events_since(u64::MAX);
        assert_eq!(terminal.latest_epoch, u64::MAX);
        assert!(!terminal.gap_detected);
        assert!(terminal.events.is_empty());
    }

    #[test]
    fn cleanup_marker_failure_persists_a_restart_safe_gate_without_success_event() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(40));
        settings.fail_next(
            FakeSettingsCall::ClearPending,
            CredentialStoreFailure::Unavailable,
        );
        let service = CredentialService::with_settings_activation_port(
            store,
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("cleanup-marker").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 40,
                proposed_settings_revision: 41,
                idempotency_token: idempotency("abababab-cdcd-efef-0101-000000000005"),
            })
            .expect("prepare");
        let operation_id = prepared.operation_id.clone();

        let error = service
            .commit_settings_activation(prepared)
            .expect_err("cleanup marker failure is not success");
        assert_eq!(error.code, CredentialErrorCode::RecoveryRequired);
        let status = service.snapshot_status();
        assert_eq!(status.global_epoch, 0);
        let cleanup_snapshot_epoch = status.global_epoch;
        assert_eq!(
            status.pending_activation.expect("cleanup gate").stage,
            CredentialActivationStage::CleanupPending
        );
        assert!(settings.has_pending_marker());
        assert!(service.events_since(0).events.is_empty());
        assert_eq!(
            service
                .resolve_for_use(deepgram_use_request())
                .expect_err("cleanup gate blocks new lease")
                .code,
            CredentialErrorCode::RecoveryRequired
        );

        let recovered = service
            .recover_settings_activation(&operation_id)
            .expect("cleanup retry");
        assert_eq!(
            recovered.result_code,
            CredentialMutationResultCode::Recovered
        );
        assert!(!settings.has_pending_marker());
        assert!(service.snapshot_status().pending_activation.is_none());
        assert_eq!(service.snapshot_status().global_epoch, 1);
        let committed = service.events_since(cleanup_snapshot_epoch);
        assert!(!committed.gap_detected);
        assert_eq!(committed.events.len(), 1);
        assert_eq!(committed.events[0].global_epoch, cleanup_snapshot_epoch + 1);
    }

    #[test]
    fn cleanup_pending_revalidates_the_active_pair_before_event_publication() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(44));
        settings.fail_next(
            FakeSettingsCall::ClearPending,
            CredentialStoreFailure::Unavailable,
        );
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("cleanup-authority").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 44,
                proposed_settings_revision: 45,
                idempotency_token: idempotency("91919191-a2a2-b3b3-c4c4-d5d5d5d5d5d5"),
            })
            .expect("prepare");
        let error = service
            .commit_settings_activation(prepared.clone())
            .expect_err("cleanup marker failure leaves CleanupPending");
        assert_eq!(error.code, CredentialErrorCode::RecoveryRequired);

        let wrong_set = CredentialRecordEnvelope::present(
            CredentialSetId::BuiltIn(BuiltInCredentialSetId::Openai),
            AuthMethodId::ApiKey,
            prepared.proposed_revision.clone(),
            prepared.operation_id.clone(),
            StoredSecretBundle::api_key("wrong-cleanup-set").expect("API key"),
        )
        .expect("wrong-set envelope is structurally valid for its declared set")
        .encode()
        .expect("encode");
        {
            let mut session = store
                .begin_mutation(&prepared.operation_id, &prepared.set_id)
                .expect("external-editor simulation");
            session
                .replace_active(&prepared.set_id, wrong_set)
                .expect("replace target bytes outside service authority");
        }

        let recovery = service
            .recover_settings_activation(&prepared.operation_id)
            .expect_err("cleanup cannot bless a mismatched active envelope");

        assert_eq!(recovery.code, CredentialErrorCode::RecoveryRequired);
        assert_eq!(service.snapshot_status().global_epoch, 0);
        assert_eq!(
            service
                .snapshot_status()
                .pending_activation
                .expect("cleanup gate remains")
                .stage,
            CredentialActivationStage::CleanupPending
        );
        assert!(settings.has_pending_marker());
        assert!(service.events_since(0).events.is_empty());
    }

    #[test]
    fn cleanup_pending_rejects_a_rolled_back_settings_revision() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(46));
        settings.fail_next(
            FakeSettingsCall::ClearPending,
            CredentialStoreFailure::Unavailable,
        );
        let service = CredentialService::with_settings_activation_port(
            store,
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("settings-fence").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 46,
                proposed_settings_revision: 47,
                idempotency_token: idempotency("a1a1a1a1-b2b2-c3c3-d4d4-e5e5e5e5e5e5"),
            })
            .expect("prepare");
        service
            .commit_settings_activation(prepared.clone())
            .expect_err("cleanup marker failure leaves CleanupPending");
        settings
            .restore_settings_backup(&prepared.operation_id, 46)
            .expect("simulate settings rollback outside credential cleanup");

        let recovery = service
            .recover_settings_activation(&prepared.operation_id)
            .expect_err("cleanup requires the proposed settings revision");

        assert_eq!(recovery.code, CredentialErrorCode::RecoveryRequired);
        assert_eq!(service.snapshot_status().global_epoch, 0);
        assert!(service.snapshot_status().pending_activation.is_some());
        assert!(service.events_since(0).events.is_empty());
    }

    #[test]
    fn staging_cleanup_failure_is_recoverable_after_settings_marker_clears() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let settings = Arc::new(FakeSettingsActivationPort::new(50));
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("cleanup-staging").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 50,
                proposed_settings_revision: 51,
                idempotency_token: idempotency("bcbcbcbc-dede-fafa-0202-000000000006"),
            })
            .expect("prepare");
        let operation_id = prepared.operation_id.clone();
        store.fail_next(
            FakeStoreCall::DeleteStaging,
            CredentialStoreFailure::Unavailable,
        );

        let error = service
            .commit_settings_activation(prepared)
            .expect_err("staging cleanup remains gated");
        assert_eq!(error.code, CredentialErrorCode::RecoveryRequired);
        assert!(!settings.has_pending_marker());
        assert_eq!(store.staging_count(), 1);
        assert!(service.events_since(0).events.is_empty());
        let status = service.snapshot_status();
        assert_eq!(status.global_epoch, 0);
        let cleanup_snapshot_epoch = status.global_epoch;
        assert_eq!(
            status.pending_activation.expect("cleanup gate").stage,
            CredentialActivationStage::CleanupPending
        );

        let recovered = service
            .recover_settings_activation(&operation_id)
            .expect("idempotent settings clear plus staging retry");
        assert_eq!(
            recovered.result_code,
            CredentialMutationResultCode::Recovered
        );
        assert_eq!(store.staging_count(), 0);
        let committed = service.events_since(cleanup_snapshot_epoch);
        assert!(!committed.gap_detected);
        assert_eq!(committed.events.len(), 1);
        assert_eq!(committed.events[0].global_epoch, cleanup_snapshot_epoch + 1);
    }

    #[test]
    fn journal_commit_failure_is_commit_unknown_and_never_publishes() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        store.fail_next(
            FakeStoreCall::CommitJournal,
            CredentialStoreFailure::Unavailable,
        );
        let service = CredentialService::new(
            store,
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );

        let error = service
            .replace_set(ReplaceCredentialSet {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("indeterminate-commit").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("dddddddd-eeee-ffff-0000-000000000002"),
            })
            .expect_err("journal commit cannot be established");

        assert_eq!(error.code, CredentialErrorCode::CommitUnknown);
        assert_eq!(service.snapshot_status().global_epoch, 0);
        assert!(service.events_since(0).events.is_empty());
        assert_eq!(
            service
                .resolve_for_use(deepgram_use_request())
                .expect_err("active record without journal authority is gated")
                .code,
            CredentialErrorCode::RecoveryRequired
        );
    }

    #[test]
    fn deterministic_mutation_trace_preserves_cas_epoch_and_idempotency_properties() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );
        let set_id = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
        let mut current_revision = None;

        for step in 0_u64..140 {
            let expected_revision = current_revision.clone();
            let token = idempotency(&format!(
                "10000000-2000-3000-4000-{value:012x}",
                value = step + 1
            ));
            let receipt = if step % 2 == 0 {
                service
                    .replace_set(ReplaceCredentialSet {
                        set_id: set_id.clone(),
                        auth_method_id: AuthMethodId::ApiKey,
                        material: StoredSecretBundle::api_key(format!("trace-{step}"))
                            .expect("API key"),
                        expected_revision: expected_revision.clone(),
                        idempotency_token: token.clone(),
                    })
                    .expect("model replace")
            } else {
                service
                    .delete_set(DeleteCredentialSet {
                        set_id: set_id.clone(),
                        expected_revision: expected_revision.clone(),
                        idempotency_token: token.clone(),
                    })
                    .expect("model delete")
            };
            current_revision = receipt.new_revision.clone();
            let status = service.snapshot_status();
            assert_eq!(status.global_epoch, step + 1);
            let set = status
                .sets
                .iter()
                .find(|candidate| candidate.set_id == set_id)
                .expect("set status");
            assert_eq!(set.revision, current_revision);
            assert_eq!(
                set.record_state,
                if step % 2 == 0 {
                    CredentialSetRecordState::Configured
                } else {
                    CredentialSetRecordState::Tombstoned
                }
            );

            let replay = if step % 2 == 0 {
                service
                    .replace_set(ReplaceCredentialSet {
                        set_id: set_id.clone(),
                        auth_method_id: AuthMethodId::ApiKey,
                        material: StoredSecretBundle::api_key("ignored-replay").expect("API key"),
                        expected_revision: expected_revision.clone(),
                        idempotency_token: token,
                    })
                    .expect("replace replay")
            } else {
                service
                    .delete_set(DeleteCredentialSet {
                        set_id: set_id.clone(),
                        expected_revision: expected_revision.clone(),
                        idempotency_token: token,
                    })
                    .expect("delete replay")
            };
            assert_eq!(replay, receipt);
            assert_eq!(service.snapshot_status().global_epoch, step + 1);

            if step % 7 == 0 {
                let stale = service
                    .replace_set(ReplaceCredentialSet {
                        set_id: set_id.clone(),
                        auth_method_id: AuthMethodId::ApiKey,
                        material: StoredSecretBundle::api_key("stale-cas").expect("API key"),
                        expected_revision: None,
                        idempotency_token: idempotency(&format!(
                            "50000000-6000-7000-8000-{value:012x}",
                            value = step + 1
                        )),
                    })
                    .expect_err("stale expected revision");
                assert_eq!(stale.code, CredentialErrorCode::RevisionConflict);
                assert_eq!(service.snapshot_status().global_epoch, step + 1);
            }
        }

        assert_eq!(store.active_write_count(), 140);
        assert_eq!(service.snapshot_status().global_epoch, 140);
        assert_eq!(
            service
                .journal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .idempotency_history
                .len(),
            128
        );
        let gap = service.events_since(0);
        assert!(gap.gap_detected);
        assert_eq!(gap.latest_epoch, 140);
    }

    #[test]
    fn secret_canary_never_appears_in_safe_service_artifacts() {
        let canary = "A6BF_SERVICE_SECRET_CANARY";
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );
        let set_id = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
        let receipt = service
            .replace_set(ReplaceCredentialSet {
                set_id: set_id.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key(canary).expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("eeeeeeee-ffff-0000-1111-000000000003"),
            })
            .expect("save canary");
        let resolution = service
            .resolve_for_use(CredentialUseRequest {
                set_id,
                consumer_id: "asr.deepgram",
                auth_method_id: AuthMethodId::ApiKey,
                purpose: CredentialPurpose::Asr,
                audience: CredentialAudience::SecureNetworkOrigin {
                    scheme: SecureTransportScheme::Wss,
                    canonical_host: "api.deepgram.com".to_string(),
                    effective_port: 443,
                },
            })
            .expect("resolve");
        let CredentialResolution::Stored(lease) = resolution else {
            panic!("stored lease expected")
        };
        assert_eq!(
            lease.expose_api_key(str::to_owned),
            Some(canary.to_string())
        );

        let status_json = serde_json::to_string(&service.snapshot_status()).expect("status JSON");
        let receipt_json = serde_json::to_string(&receipt).expect("receipt JSON");
        let journal_json = serde_json::to_string(
            &*service
                .journal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
        .expect("journal JSON");
        let artifacts = [
            status_json,
            receipt_json,
            journal_json,
            format!("{lease:?}"),
            format!("{:?}", service.events_since(0)),
            format!("{:?}", store.calls()),
        ];
        for artifact in artifacts {
            assert!(!artifact.contains(canary));
            assert!(!artifact.contains("secret_length"));
            assert!(!artifact.contains("fingerprint"));
        }
    }

    fn configure_deepgram(
        service: &CredentialService,
        token: &str,
        expected: Option<CredentialRevision>,
    ) -> CredentialMutationReceipt {
        service
            .replace_set(ReplaceCredentialSet {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("lease-generation").expect("API key"),
                expected_revision: expected,
                idempotency_token: idempotency(token),
            })
            .expect("replace succeeds")
    }

    /// Process B persists a replacement intent and dies before it replaces
    /// the native record. Process A still caches the clean journal, and the
    /// old record still matches that cache, but the authority now says the
    /// set is mid-mutation: A must not hand out a lease.
    #[test]
    fn a_stale_service_refuses_a_lease_while_another_services_intent_is_pending() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let stale = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );
        let created = configure_deepgram(&stale, "51515151-5151-4151-8151-515151515151", None);
        let interrupted = CredentialService::new(
            store.clone(),
            store.journal_snapshot(),
            Arc::new(DeterministicTokenSource::default()),
        );
        store.fail_next(
            FakeStoreCall::ReplaceActive,
            CredentialStoreFailure::Unavailable,
        );
        interrupted
            .replace_set(ReplaceCredentialSet {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("interrupted-generation").expect("API key"),
                expected_revision: created.new_revision.clone(),
                idempotency_token: idempotency("52525252-5252-4252-8252-525252525252"),
            })
            .expect_err("the interrupted writer stops after persisting its intent");
        assert_eq!(store.journal_snapshot().pending_intents.len(), 1);

        let error = stale
            .resolve_for_use(deepgram_use_request())
            .expect_err("a pending intent forbids a lease");

        assert_eq!(error.code, CredentialErrorCode::RecoveryRequired);
        assert_eq!(
            stale
                .snapshot_status()
                .sets
                .iter()
                .find(|set| set.set_id
                    == CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram))
                .expect("Deepgram status")
                .recovery_state,
            CredentialSetRecoveryState::PendingIntent,
            "the stale service adopts the authoritative journal it read"
        );
    }

    /// A refusal based on pending state the service cached is re-evaluated
    /// against the journal: once the authority no longer holds the intent,
    /// the service that saw it leases again instead of refusing forever.
    #[test]
    fn a_cached_pending_refusal_is_lifted_once_the_authority_recovers() {
        let deepgram = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let stale = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );
        let created = configure_deepgram(&stale, "5b5b5b5b-5b5b-4b5b-8b5b-5b5b5b5b5b5b", None);
        let interrupted = CredentialService::new(
            store.clone(),
            store.journal_snapshot(),
            Arc::new(DeterministicTokenSource::default()),
        );
        store.fail_next(
            FakeStoreCall::ReplaceActive,
            CredentialStoreFailure::Unavailable,
        );
        interrupted
            .replace_set(ReplaceCredentialSet {
                set_id: deepgram.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("interrupted-generation").expect("API key"),
                expected_revision: created.new_revision.clone(),
                idempotency_token: idempotency("5c5c5c5c-5c5c-4c5c-8c5c-5c5c5c5c5c5c"),
            })
            .expect_err("the interrupted writer stops after persisting its intent");
        assert_eq!(
            stale
                .resolve_for_use(deepgram_use_request())
                .expect_err("a pending intent forbids a lease")
                .code,
            CredentialErrorCode::RecoveryRequired
        );

        let mut recovered = store.journal_snapshot();
        recovered.pending_intents.clear();
        recovered
            .set_state_mut(&deepgram)
            .expect("Deepgram state")
            .recovery_state = CredentialSetRecoveryState::None;
        recovered.global_epoch += 1;
        store.restore_journal(recovered);

        match stale.resolve_for_use(deepgram_use_request()) {
            Ok(CredentialResolution::Stored(lease)) => {
                assert_eq!(Some(lease.revision), created.new_revision);
            }
            _ => panic!("expected a lease once the authority recovered"),
        }
    }

    /// The persisted journal is rolled back to an older copy of the same
    /// authority while the native record and the service cache are newer:
    /// identity alone matches, so the epoch must refuse it.
    #[test]
    fn a_same_authority_journal_rollback_is_refused_before_a_lease() {
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = CredentialService::new(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
        );
        let created = configure_deepgram(&service, "53535353-5353-4353-8353-535353535353", None);
        let older = store.journal_snapshot();
        configure_deepgram(
            &service,
            "54545454-5454-4454-8454-545454545454",
            created.new_revision,
        );
        store.restore_journal(older);

        let error = service
            .resolve_for_use(deepgram_use_request())
            .expect_err("an older journal forbids a lease");

        assert_eq!(error.code, CredentialErrorCode::RecoveryRequired);
    }

    /// The service has observed a later epoch than the journal now holds,
    /// but the target set did not change in between, so its native record
    /// and the caller's expected revision still match the older journal.
    /// Only the epoch reveals the rollback, and every mutation kind refuses
    /// it before any effect.
    #[test]
    fn an_epoch_only_rollback_is_refused_before_any_mutation_effect() {
        let deepgram = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
        let openai = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Openai);
        for mutation in ["replace", "delete", "activate"] {
            let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
            let store = Arc::new(FakeCredentialStore::new(journal.clone()));
            let service = CredentialService::with_settings_activation_port(
                store.clone(),
                journal,
                Arc::new(DeterministicTokenSource::default()),
                Arc::new(FakeSettingsActivationPort::new(60)),
            );
            let created =
                configure_deepgram(&service, "55555555-5555-4555-8555-555555555555", None);
            let older = store.journal_snapshot();
            let first = service
                .replace_set(ReplaceCredentialSet {
                    set_id: openai.clone(),
                    auth_method_id: AuthMethodId::ApiKey,
                    material: StoredSecretBundle::api_key("unrelated-1").expect("API key"),
                    expected_revision: None,
                    idempotency_token: idempotency("56565656-5656-4656-8656-565656565656"),
                })
                .expect("unrelated replace");
            service
                .replace_set(ReplaceCredentialSet {
                    set_id: openai.clone(),
                    auth_method_id: AuthMethodId::ApiKey,
                    material: StoredSecretBundle::api_key("unrelated-2").expect("API key"),
                    expected_revision: first.new_revision,
                    idempotency_token: idempotency("57575757-5757-4757-8757-575757575757"),
                })
                .expect("unrelated replace");
            assert!(store.journal_snapshot().global_epoch > older.global_epoch);
            store.restore_journal(older.clone());
            let active_writes = store.active_write_count();

            let error = match mutation {
                "replace" => service
                    .replace_set(ReplaceCredentialSet {
                        set_id: deepgram.clone(),
                        auth_method_id: AuthMethodId::ApiKey,
                        material: StoredSecretBundle::api_key("over-a-rollback").expect("API key"),
                        expected_revision: created.new_revision.clone(),
                        idempotency_token: idempotency("58585858-5858-4858-8858-585858585858"),
                    })
                    .expect_err("a replace over a rollback"),
                "delete" => service
                    .delete_set(DeleteCredentialSet {
                        set_id: deepgram.clone(),
                        expected_revision: created.new_revision.clone(),
                        idempotency_token: idempotency("59595959-5959-4959-8959-595959595959"),
                    })
                    .expect_err("a delete over a rollback"),
                _ => service
                    .prepare_settings_activation(PrepareCredentialActivation {
                        set_id: deepgram.clone(),
                        auth_method_id: AuthMethodId::ApiKey,
                        material: StoredSecretBundle::api_key("over-a-rollback").expect("API key"),
                        expected_revision: created.new_revision.clone(),
                        expected_settings_revision: 60,
                        proposed_settings_revision: 61,
                        idempotency_token: idempotency("5a5a5a5a-5a5a-4a5a-8a5a-5a5a5a5a5a5a"),
                    })
                    .expect_err("an activation over a rollback"),
            };

            assert_eq!(
                error.code,
                CredentialErrorCode::RecoveryRequired,
                "{mutation}"
            );
            assert_eq!(store.journal_snapshot(), older, "{mutation}");
            assert_eq!(store.active_write_count(), active_writes, "{mutation}");
            assert_eq!(store.staging_count(), 0, "{mutation}");
        }
    }

    /// A recovery and a replace on one service, called directly and
    /// concurrently. The recovery clears its activation at epoch N; once its
    /// worker permit is released, the replace commits N+1. Whatever order
    /// the two then finish in, the observed epoch must stay at N+1, so a
    /// later restoration of the journal to N is still refused as a rollback.
    #[test]
    fn a_recovery_racing_a_commit_never_moves_the_observed_epoch_backwards() {
        let deepgram = CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram);
        let journal = AuthorityJournal::new(CredentialBackendKind::InMemory);
        let store = Arc::new(FakeCredentialStore::new(journal.clone()));
        let service = Arc::new(CredentialService::with_settings_activation_port(
            store.clone(),
            journal,
            Arc::new(DeterministicTokenSource::default()),
            Arc::new(FakeSettingsActivationPort::new(60)),
        ));
        let prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                set_id: deepgram.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("racing-activation").expect("API key"),
                expected_revision: None,
                expected_settings_revision: 60,
                proposed_settings_revision: 61,
                idempotency_token: idempotency("5d5d5d5d-5d5d-4d5d-8d5d-5d5d5d5d5d5d"),
            })
            .expect("stage an activation");
        let (reached_tx, reached_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        service.pause_after_next_recovery_release(reached_tx, resume_rx);
        let recovering = Arc::clone(&service);
        let operation_id = prepared.operation_id.clone();
        let recovery =
            std::thread::spawn(move || recovering.recover_settings_activation(&operation_id));
        reached_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the recovery released its permit");
        let cleared = store.journal_snapshot();
        assert!(cleared.pending_activation.is_none());

        service
            .replace_set(ReplaceCredentialSet {
                set_id: CredentialSetId::BuiltIn(BuiltInCredentialSetId::Openai),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("racing-commit").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("5e5e5e5e-5e5e-4e5e-8e5e-5e5e5e5e5e5e"),
            })
            .expect("the other caller commits the next epoch");
        resume_tx.send(()).expect("resume the recovery");
        assert_eq!(
            recovery
                .join()
                .expect("recovery thread does not panic")
                .expect("the recovery rolls the activation back")
                .result_code,
            CredentialMutationResultCode::NoChange
        );

        assert_eq!(
            service.snapshot_status().global_epoch,
            cleared.global_epoch + 1
        );
        store.restore_journal(cleared);
        assert_eq!(
            service
                .replace_set(ReplaceCredentialSet {
                    set_id: deepgram,
                    auth_method_id: AuthMethodId::ApiKey,
                    material: StoredSecretBundle::api_key("over-a-rollback").expect("API key"),
                    expected_revision: None,
                    idempotency_token: idempotency("5f5f5f5f-5f5f-4f5f-8f5f-5f5f5f5f5f5f"),
                })
                .expect_err("the restored journal is older than the observed epoch")
                .code,
            CredentialErrorCode::RecoveryRequired
        );
    }

    fn activation_request(
        set_id: BuiltInCredentialSetId,
        token: &str,
    ) -> PrepareCredentialActivation {
        PrepareCredentialActivation {
            set_id: set_id.into(),
            auth_method_id: AuthMethodId::ApiKey,
            material: StoredSecretBundle::api_key("repair-activation").expect("API key"),
            expected_revision: None,
            expected_settings_revision: 1,
            proposed_settings_revision: 2,
            idempotency_token: idempotency(token),
        }
    }

    fn outcome_of(
        sets: &[super::UntrackedRecordRepair],
        set_id: BuiltInCredentialSetId,
    ) -> UntrackedRecordOutcome {
        sets.iter()
            .find(|repaired| repaired.set_id == CredentialSetId::from(set_id))
            .expect("every built-in set is reported")
            .outcome
    }

    /// A staging record whose recording journal publication was lost, from
    /// an activation this service never observed, is removed by the explicit
    /// repair, while the staging record a pending activation still owns is
    /// kept. Neither ordinary operations nor the repair emit an event, and
    /// the repair itself is a single store call.
    #[test]
    fn explicit_repair_removes_staging_the_journal_lost_and_keeps_tracked_staging() {
        let store = Arc::new(FakeCredentialStore::new(AuthorityJournal::new(
            CredentialBackendKind::Native,
        )));
        let service = CredentialService::new(
            store.clone(),
            AuthorityJournal::new(CredentialBackendKind::Native),
            Arc::new(DeterministicTokenSource::default()),
        );
        store.plant_staging(
            CredentialOperationId::parse("60606060-6060-4060-8060-606060606060")
                .expect("canonical operation id"),
            BuiltInCredentialSetId::Deepgram.into(),
        );
        service
            .prepare_settings_activation(activation_request(
                BuiltInCredentialSetId::Openai,
                "61616161-6161-4161-8161-616161616161",
            ))
            .expect("prepare a tracked activation");
        assert_eq!(store.staging_count(), 2);
        assert!(!store.calls().contains(&FakeStoreCall::RepairUntracked));

        let sets = service
            .repair_untracked_records()
            .expect("repair untracked records");

        assert_eq!(
            outcome_of(&sets, BuiltInCredentialSetId::Deepgram),
            UntrackedRecordOutcome::Removed
        );
        assert_eq!(
            outcome_of(&sets, BuiltInCredentialSetId::Openai),
            UntrackedRecordOutcome::Tracked
        );
        assert_eq!(store.staging_count(), 1);
        assert_eq!(
            store
                .calls()
                .iter()
                .filter(|call| **call == FakeStoreCall::RepairUntracked)
                .count(),
            1
        );
        assert!(service.events_since(0).events.is_empty());
    }

    /// A journal older than the one this service observed can omit staging
    /// that is still in use, so the repair is refused on it before any
    /// record is touched, and runs once the authoritative journal is back.
    /// The orphan here was staged by another process whose journal
    /// publication was lost, so this service never observed it.
    #[test]
    fn explicit_repair_is_refused_on_a_rolled_back_journal_before_any_record_is_touched() {
        let store = Arc::new(FakeCredentialStore::new(AuthorityJournal::new(
            CredentialBackendKind::Native,
        )));
        let service = CredentialService::new(
            store.clone(),
            AuthorityJournal::new(CredentialBackendKind::Native),
            Arc::new(DeterministicTokenSource::default()),
        );
        let unrecorded = store.journal_snapshot();
        store.plant_staging(
            CredentialOperationId::parse("62626262-6262-4262-8262-626262626262")
                .expect("canonical operation id"),
            BuiltInCredentialSetId::Deepgram.into(),
        );
        service
            .replace_set(ReplaceCredentialSet {
                set_id: BuiltInCredentialSetId::Openai.into(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("advance-epoch").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("63636363-6363-4363-8363-636363636363"),
            })
            .expect("commit the next epoch");
        let authoritative = store.journal_snapshot();
        store.restore_journal(unrecorded);

        let refused = service
            .repair_untracked_records()
            .expect_err("a rolled-back journal is refused");
        assert_eq!(refused.code, CredentialErrorCode::RecoveryRequired);
        assert_eq!(refused.set_id, None);
        assert_eq!(store.staging_count(), 1);

        store.restore_journal(authoritative);
        let sets = service
            .repair_untracked_records()
            .expect("repair on the authoritative journal");
        assert_eq!(
            outcome_of(&sets, BuiltInCredentialSetId::Deepgram),
            UntrackedRecordOutcome::Removed
        );
        assert_eq!(store.staging_count(), 0);
    }

    /// A set whose journal state and active record disagree in kind at the
    /// same revision is refused by every write as it is by a resolution:
    /// here the journal says configured at R while the record is a valid
    /// tombstone at R. Delete, replace and activation prepare each refuse
    /// the set before any write reaches its record.
    #[test]
    fn every_write_refuses_a_record_whose_kind_disagrees_with_the_journal() {
        let store = Arc::new(FakeCredentialStore::new(AuthorityJournal::new(
            CredentialBackendKind::Native,
        )));
        let service = CredentialService::new(
            store.clone(),
            AuthorityJournal::new(CredentialBackendKind::Native),
            Arc::new(DeterministicTokenSource::default()),
        );
        let deepgram = CredentialSetId::from(BuiltInCredentialSetId::Deepgram);
        let replace = |expected_revision, token| ReplaceCredentialSet {
            set_id: deepgram.clone(),
            auth_method_id: AuthMethodId::ApiKey,
            material: StoredSecretBundle::api_key("kind-canary").expect("API key"),
            expected_revision,
            idempotency_token: idempotency(token),
        };
        let created = service
            .replace_set(replace(None, "73737373-7373-4373-8373-737373737373"))
            .expect("create the set");
        let tombstone = service
            .delete_set(DeleteCredentialSet {
                set_id: deepgram.clone(),
                expected_revision: created.new_revision,
                idempotency_token: idempotency("74747474-7474-4474-8474-747474747474"),
            })
            .expect("delete the set")
            .new_revision;
        let mut configured = store.journal_snapshot();
        configured
            .set_state_mut(&deepgram)
            .expect("built-in set")
            .record_state = CredentialSetRecordState::Configured;
        store.restore_journal(configured);
        let writes = store.active_write_count();
        let scope_of = |refusal: super::ScopedRefusal| (refusal.error.code, refusal.scope);
        let refused = (
            CredentialErrorCode::RecoveryRequired,
            super::RefusalScope::Set,
        );

        assert_eq!(
            scope_of(
                service
                    .resolve_for_use_scoped(deepgram_use_request())
                    .expect_err("the read refuses the set")
            ),
            refused
        );
        assert_eq!(
            scope_of(
                service
                    .delete_set_scoped(DeleteCredentialSet {
                        set_id: deepgram.clone(),
                        expected_revision: tombstone.clone(),
                        idempotency_token: idempotency("75757575-7575-4575-8575-757575757575"),
                    })
                    .expect_err("a delete refuses the set")
            ),
            refused
        );
        assert_eq!(
            scope_of(
                service
                    .replace_set_scoped(replace(
                        tombstone.clone(),
                        "76767676-7676-4676-8676-767676767676"
                    ))
                    .expect_err("a replace refuses the set")
            ),
            refused
        );
        assert_eq!(
            scope_of(
                service
                    .prepare_settings_activation_scoped(PrepareCredentialActivation {
                        expected_revision: tombstone,
                        ..activation_request(
                            BuiltInCredentialSetId::Deepgram,
                            "77777777-7777-4777-8777-777777777777",
                        )
                    })
                    .expect_err("an activation prepare refuses the set")
            ),
            refused
        );
        assert_eq!(store.active_write_count(), writes);
    }

    /// An activation whose set's active record is replaced, after the
    /// prepare, by a valid tombstone of the same set at the expected
    /// revision is refused at commit before any setting or record changes:
    /// the record's kind disagrees with the journal. The activation is
    /// aborted and its staging removed; the settings are never touched.
    #[test]
    fn an_activation_commit_refuses_a_changed_record_before_any_setting_changes() {
        let store = Arc::new(FakeCredentialStore::new(AuthorityJournal::new(
            CredentialBackendKind::InMemory,
        )));
        let settings = Arc::new(FakeSettingsActivationPort::new(1));
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            AuthorityJournal::new(CredentialBackendKind::InMemory),
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let deepgram = CredentialSetId::from(BuiltInCredentialSetId::Deepgram);
        let revision = service
            .replace_set(ReplaceCredentialSet {
                set_id: deepgram.clone(),
                auth_method_id: AuthMethodId::ApiKey,
                material: StoredSecretBundle::api_key("commit-target-canary").expect("API key"),
                expected_revision: None,
                idempotency_token: idempotency("78787878-7878-4878-8878-787878787878"),
            })
            .expect("create the set")
            .new_revision
            .expect("a created set has a revision");
        let prepared = service
            .prepare_settings_activation(PrepareCredentialActivation {
                expected_revision: Some(revision.clone()),
                ..activation_request(
                    BuiltInCredentialSetId::Deepgram,
                    "79797979-7979-4979-8979-797979797979",
                )
            })
            .expect("prepare the activation");
        let tombstone = CredentialRecordEnvelope::tombstone(
            deepgram.clone(),
            revision,
            CredentialOperationId::parse("7a7a7a7a-7a7a-4a7a-8a7a-7a7a7a7a7a7a")
                .expect("canonical operation id"),
        )
        .encode()
        .expect("encode the tombstone");
        store.substitute_active(&deepgram, &tombstone);
        let writes = store.active_write_count();

        let refused = service
            .commit_settings_activation_scoped(prepared)
            .expect_err("the record's kind changed under the activation");

        assert_eq!(
            (refused.error.code, refused.scope),
            (
                CredentialErrorCode::RecoveryRequired,
                super::RefusalScope::Set
            )
        );
        assert!(!settings.calls().contains(&FakeSettingsCall::PersistPending));
        assert_eq!(settings.current_revision(), 1);
        assert_eq!(store.active_write_count(), writes);
        assert_eq!(store.staging_count(), 0);
        assert!(service.snapshot_status().pending_activation.is_none());
    }

    /// Where a second failure follows a first while an activation is
    /// compensated, what is returned reaches at least as far as either: a
    /// terminal settings verification followed by a failed restore of the
    /// settings backup stays terminal, and so does an unknown outcome of the
    /// journal publication that aborts the activation.
    #[test]
    fn a_compensation_returns_at_least_what_it_met() {
        for (index, case) in [
            "terminal verification, then a failed restore",
            "unknown outcome of the abort's publication",
        ]
        .into_iter()
        .enumerate()
        {
            let store = Arc::new(FakeCredentialStore::new(AuthorityJournal::new(
                CredentialBackendKind::InMemory,
            )));
            let settings = Arc::new(FakeSettingsActivationPort::new(1));
            let service = CredentialService::with_settings_activation_port(
                store.clone(),
                AuthorityJournal::new(CredentialBackendKind::InMemory),
                Arc::new(DeterministicTokenSource::default()),
                settings.clone(),
            );
            let prepared = service
                .prepare_settings_activation(activation_request(
                    BuiltInCredentialSetId::Deepgram,
                    &format!("7b7b7b7b-7b7b-4b7b-8b7b-7b7b7b7b7b7{index}"),
                ))
                .expect("prepare the activation");
            if index == 0 {
                settings.fail_next(
                    FakeSettingsCall::VerifyPending,
                    CredentialStoreFailure::CommitUnknown,
                );
                settings.fail_next(
                    FakeSettingsCall::RestoreBackup,
                    CredentialStoreFailure::Unavailable,
                );
            } else {
                settings.fail_next(
                    FakeSettingsCall::VerifyPending,
                    CredentialStoreFailure::RevisionConflict,
                );
                // The stage transition publishes first; the abort second.
                store.fail_after(
                    FakeStoreCall::CommitJournal,
                    1,
                    CredentialStoreFailure::CommitUnknown,
                );
            }

            let refused = service
                .commit_settings_activation_scoped(prepared)
                .expect_err(case);

            assert_eq!(
                (refused.error.code, refused.reach()),
                (CredentialErrorCode::CommitUnknown, RefusalReach::Terminal),
                "{case}"
            );
        }
    }

    /// Any two refusals combine to the same one in either order, the result
    /// reaches as far as the further of the two, and an unknown outcome is
    /// never combined away: not by a stalled worker, nor by anything else.
    #[test]
    fn refusals_combine_in_one_order_that_keeps_an_unknown_outcome() {
        let set_id = CredentialSetId::from(BuiltInCredentialSetId::Deepgram);
        let refusals: Vec<ScopedRefusal> = ERROR_CODES
            .iter()
            .flat_map(|code| {
                [RefusalScope::Set, RefusalScope::Store].map(|scope| ScopedRefusal {
                    error: content_free_error(
                        *code,
                        CredentialSafeRecoveryAction::None,
                        Some(set_id.clone()),
                    ),
                    scope,
                })
            })
            .collect();
        for first in &refusals {
            for second in &refusals {
                let combined = first.clone().wider(Some(second.clone()));
                let pair = format!("{first:?} and {second:?}");
                assert_eq!(
                    combined,
                    second.clone().wider(Some(first.clone())),
                    "{pair}"
                );
                assert_eq!(
                    combined.reach(),
                    first.reach().max(second.reach()),
                    "{pair}"
                );
                if first.error.code == CredentialErrorCode::CommitUnknown
                    || second.error.code == CredentialErrorCode::CommitUnknown
                {
                    assert_eq!(
                        combined.error.code,
                        CredentialErrorCode::CommitUnknown,
                        "{pair}"
                    );
                }
            }
        }
    }

    /// A prepared Deepgram activation over a fresh fake store and settings
    /// port at settings revision 1, by a service drawing on `tokens`.
    fn activation_fixture(
        token: &str,
        tokens: &Arc<DeterministicTokenSource>,
    ) -> (
        Arc<FakeCredentialStore>,
        Arc<FakeSettingsActivationPort>,
        CredentialService,
        PreparedCredentialActivation,
    ) {
        let store = Arc::new(FakeCredentialStore::new(AuthorityJournal::new(
            CredentialBackendKind::InMemory,
        )));
        let settings = Arc::new(FakeSettingsActivationPort::new(1));
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            AuthorityJournal::new(CredentialBackendKind::InMemory),
            tokens.clone(),
            settings.clone(),
        );
        let prepared = service
            .prepare_settings_activation(activation_request(
                BuiltInCredentialSetId::Deepgram,
                token,
            ))
            .expect("prepare the activation");
        (store, settings, service, prepared)
    }

    const fn planned(
        point: FaultPoint,
        skip: usize,
        failure: CredentialStoreFailure,
        after_effect: bool,
    ) -> PlannedFault {
        PlannedFault {
            point,
            skip,
            failure,
            after_effect,
        }
    }

    /// The faults a call can return: each of `definite` before its effect,
    /// and an unknown outcome before it and, where the call changed state,
    /// after.
    fn call_faults(
        (point, skip, changes_state): (FaultPoint, usize, bool),
        definite: &[CredentialStoreFailure],
    ) -> Vec<PlannedFault> {
        let mut faults: Vec<PlannedFault> = definite
            .iter()
            .copied()
            .chain([CredentialStoreFailure::CommitUnknown])
            .map(|failure| planned(point, skip, failure, false))
            .collect();
        if changes_state {
            faults.push(planned(
                point,
                skip,
                CredentialStoreFailure::CommitUnknown,
                true,
            ));
        }
        faults
    }

    /// Each call of `calls` as a point a fault can be planned at: its
    /// point, how many calls at the same point come before it in `calls`,
    /// and whether it changed state.
    fn fault_points(calls: &[TracedCall]) -> Vec<(FaultPoint, usize, bool)> {
        calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                let earlier = calls[..index]
                    .iter()
                    .filter(|earlier| earlier.point == call.point)
                    .count();
                (call.point, earlier, call.took_effect)
            })
            .collect()
    }

    /// A refusal after `fired` reaches at least as far as the widest of
    /// them and is `CommitUnknown` when one of them was.
    fn assert_refusal_keeps_what_it_met<T: std::fmt::Debug>(
        result: &Result<T, ScopedRefusal>,
        fired: &[PlannedFault],
        set_id: &CredentialSetId,
        context: &str,
    ) {
        let Some(widest) = fired
            .iter()
            .map(|fault| {
                ScopedRefusal::from(fault.failure.into_public(Some(set_id.clone()))).reach()
            })
            .max()
        else {
            return;
        };
        let refusal = result.as_ref().expect_err(context);
        assert!(
            refusal.reach() >= widest,
            "{refusal:?} narrows {fired:?}: {context}"
        );
        if fired
            .iter()
            .any(|fault| fault.failure == CredentialStoreFailure::CommitUnknown)
        {
            assert_eq!(
                refusal.error.code,
                CredentialErrorCode::CommitUnknown,
                "{context}"
            );
        }
    }

    /// What a commit wrote came in the order each write depends on: the
    /// settings only after the journal recorded the settings step; the
    /// credential only after the settings and the step to it; the marker's
    /// removal only after the credential; a staging removal after the
    /// credential only after the marker's; and no settings restore once
    /// the credential was written.
    fn assert_writes_in_order(calls: &[TracedCall], context: &str) {
        let (mut journal, mut settings, mut credential, mut cleared) = (0, false, false, false);
        for call in calls.iter().filter(|call| call.took_effect) {
            match call.point {
                FaultPoint::Store(FakeStoreCall::CommitJournal) => journal += 1,
                FaultPoint::Settings(FakeSettingsCall::PersistPending) => {
                    assert!(journal >= 1, "settings before the settings step: {context}");
                    settings = true;
                }
                FaultPoint::Store(FakeStoreCall::ReplaceActive) => {
                    assert!(
                        settings && journal >= 2,
                        "the credential before its settings and step: {context}"
                    );
                    credential = true;
                }
                FaultPoint::Settings(FakeSettingsCall::ClearPending) => {
                    assert!(
                        credential,
                        "the marker cleared before the credential: {context}"
                    );
                    cleared = true;
                }
                FaultPoint::Store(FakeStoreCall::DeleteStaging) => assert!(
                    !credential || cleared,
                    "staging removed before the marker: {context}"
                ),
                FaultPoint::Settings(FakeSettingsCall::RestoreBackup) => assert!(
                    !credential,
                    "the settings restored over a written credential: {context}"
                ),
                _ => {}
            }
        }
    }

    /// The journal's stage, the settings marker, the settings revision, the
    /// active record and the staging record agree, while the activation is
    /// reserved and once it is not; an activation the journal no longer
    /// reserves is settled one way: completed, with the proposed settings,
    /// revision and epoch, or cleared without effect, with the expected
    /// ones. Returns whether the activation is still reserved.
    fn assert_activation_state_agrees(
        store: &FakeCredentialStore,
        settings: &FakeSettingsActivationPort,
        prepared: &PreparedCredentialActivation,
        context: &str,
    ) -> bool {
        let journal = store.journal_snapshot();
        let stage = journal
            .pending_activation
            .as_ref()
            .filter(|pending| pending.operation_id == prepared.operation_id)
            .map(|pending| pending.stage);
        let marker = settings.pending_operation();
        let revision = settings.current_revision();
        let active = store.active_revision(&prepared.set_id);
        let written = active.as_ref() == Some(&prepared.proposed_revision);
        assert!(
            marker
                .as_ref()
                .is_none_or(|marker| *marker == prepared.operation_id),
            "another operation's marker: {context}"
        );
        assert!(
            [
                prepared.expected_settings_revision,
                prepared.proposed_settings_revision
            ]
            .contains(&revision),
            "{context}"
        );
        assert!(
            marker.is_none() || revision == prepared.proposed_settings_revision,
            "a marker without its settings: {context}"
        );
        assert!(
            !written || revision == prepared.proposed_settings_revision,
            "the credential written without its settings: {context}"
        );
        assert!(
            marker.is_some() || revision == prepared.expected_settings_revision || written,
            "the settings changed with no marker and no credential: {context}"
        );
        match stage {
            Some(CredentialActivationStage::Staged) => assert!(
                marker.is_none() && revision == prepared.expected_settings_revision && !written,
                "a staged activation took effect: {context}"
            ),
            Some(CredentialActivationStage::SettingsPending) => {
                assert!(!written, "the credential before its step: {context}");
            }
            Some(CredentialActivationStage::CleanupPending) => {
                assert!(written, "cleanup without the credential: {context}");
            }
            Some(_) => {}
            None => {
                assert!(
                    marker.is_none(),
                    "a marker outlived its reservation: {context}"
                );
                assert_eq!(
                    store.staging_count(),
                    0,
                    "a staging record outlived its reservation: {context}"
                );
                let settled = journal
                    .idempotency_history
                    .iter()
                    .find(|entry| entry.receipt.operation_id == prepared.operation_id)
                    .map(|entry| entry.receipt.result_code);
                let journal_revision = journal
                    .set_state(&prepared.set_id)
                    .and_then(|set| set.revision.clone());
                if matches!(settled, None | Some(CredentialMutationResultCode::NoChange)) {
                    assert_eq!(
                        (journal.global_epoch, revision, active, journal_revision),
                        (
                            prepared.expected_global_epoch,
                            prepared.expected_settings_revision,
                            prepared.expected_revision.clone(),
                            prepared.expected_revision.clone()
                        ),
                        "an activation cleared without its receipt took effect: {context}"
                    );
                } else {
                    assert_eq!(
                        (journal.global_epoch, revision, active, journal_revision),
                        (
                            prepared.proposed_global_epoch,
                            prepared.proposed_settings_revision,
                            Some(prepared.proposed_revision.clone()),
                            Some(prepared.proposed_revision.clone())
                        ),
                        "{context}"
                    );
                }
            }
        }
        stage.is_some()
    }

    /// One cell: an activation commit with `faults` planned, each of which
    /// must fire in the commit, then a retry of the same prepared
    /// activation, then recovery without faults until it settles, by a
    /// restarted service when this one stays stalled: a stall a settings
    /// call raised outside any operation's admission names no operation, so
    /// no completion signal clears it. Returns the commit's calls and the
    /// index there of each fault.
    fn run_activation_commit_cell(faults: &[PlannedFault]) -> (Vec<TracedCall>, Vec<usize>) {
        let (store, settings, service, prepared) = activation_fixture(
            "7d7d7d7d-7d7d-4d7d-8d7d-7d7d7d7d7d7d",
            &Arc::new(DeterministicTokenSource::default()),
        );
        let plan = FaultPlan::new(faults.iter().copied());
        store.set_fault_plan(plan.clone());
        settings.set_fault_plan(plan.clone());
        let cell = format!("{faults:?}");

        let committed = service.commit_settings_activation_scoped(prepared.clone());
        let (calls, fired) = plan.take_trace();
        assert_eq!(
            fired.len(),
            faults.len(),
            "every planned fault fires in the commit: {cell}"
        );
        let met: Vec<PlannedFault> = fired.iter().map(|(fault, _)| *fault).collect();
        let context = format!("commit {cell}");
        assert_refusal_keeps_what_it_met(&committed, &met, &prepared.set_id, &context);
        assert_writes_in_order(&calls, &context);
        assert_activation_state_agrees(&store, &settings, &prepared, &context);

        service.complete_stalled_operation(&prepared.operation_id);
        let _ = service.commit_settings_activation_scoped(prepared.clone());
        assert_activation_state_agrees(&store, &settings, &prepared, &format!("retry {cell}"));
        service.complete_stalled_operation(&prepared.operation_id);

        let restarted;
        let recovering = if service.snapshot_status().worker.state == CredentialWorkerState::Stalled
        {
            restarted = CredentialService::with_settings_activation_port(
                store.clone(),
                store.journal_snapshot(),
                Arc::new(DeterministicTokenSource::default()),
                settings.clone(),
            );
            &restarted
        } else {
            &service
        };
        let mut reserved = true;
        for attempt in 0..3 {
            if !reserved {
                break;
            }
            let _ = recovering.recover_settings_activation_scoped(&prepared.operation_id);
            reserved = assert_activation_state_agrees(
                &store,
                &settings,
                &prepared,
                &format!("recovery {attempt} {cell}"),
            );
        }
        assert!(!reserved, "recovery leaves the activation reserved: {cell}");
        (calls, fired.into_iter().map(|(_, index)| index).collect())
    }

    /// Every failure sequence of an activation commit, built from the calls
    /// the commit actually makes, so every cell fires every fault planned
    /// for it: each call of a fault-free commit failing in each way it can
    /// (a lock, an unavailable store, a stalled worker, a conflict, and an
    /// unknown outcome before and, where it changes state, after); then
    /// each later state change, session admission or journal load of that
    /// failing commit failing too, in the compensation or recovery mark it
    /// runs; then each later journal publication after that, the recovery
    /// mark's. Each cell then retries the same prepared activation and
    /// recovers. Every refusal reaches at least as far as the widest
    /// failure it met and is `CommitUnknown` when one was; every write
    /// comes after what it depends on; stage, marker, settings, credential
    /// and staging agree after every call; and recovery settles every cell.
    #[test]
    fn every_failure_sequence_of_an_activation_commit_keeps_what_it_met() {
        use CredentialStoreFailure::{Locked, RevisionConflict, StalledWorker, Unavailable};
        let (clean, _) = run_activation_commit_cell(&[]);
        let mut cells = [1, 0, 0, 0];
        for first_point in fault_points(&clean) {
            for first in call_faults(
                first_point,
                &[Locked, Unavailable, StalledWorker, RevisionConflict],
            ) {
                let (after_first, fired) = run_activation_commit_cell(&[first]);
                cells[1] += 1;
                let later = &after_first[fired[0] + 1..];
                for second_point in fault_points(later)
                    .into_iter()
                    .filter(|(point, _, changes)| {
                        *changes
                            || matches!(
                                point,
                                FaultPoint::Store(
                                    FakeStoreCall::BeginMutation | FakeStoreCall::LoadJournal
                                )
                            )
                    })
                {
                    for second in call_faults(second_point, &[Unavailable, StalledWorker]) {
                        let (after_second, fired) = run_activation_commit_cell(&[first, second]);
                        cells[2] += 1;
                        let later = &after_second[fired[1] + 1..];
                        for third_point in fault_points(later).into_iter().filter(|(point, ..)| {
                            *point == FaultPoint::Store(FakeStoreCall::CommitJournal)
                        }) {
                            for third in call_faults(third_point, &[Unavailable, StalledWorker]) {
                                run_activation_commit_cell(&[first, second, third]);
                                cells[3] += 1;
                            }
                        }
                    }
                }
            }
        }
        println!(
            "activation commit cells with no, one, two and three faults, each firing all of \
             them: {cells:?}"
        );
    }

    thread_local! {
        /// Where this thread stops in a two-service schedule.
        static SCHEDULED_PAUSE: std::cell::RefCell<Option<ScheduledPause>> =
            const { std::cell::RefCell::new(None) };
    }

    struct ScheduledPause {
        /// Free points to pass first.
        remaining: usize,
        reached: mpsc::Sender<()>,
        resume: mpsc::Receiver<()>,
    }

    /// The free-point hook of a two-service schedule: a thread with a pause
    /// scheduled stops at it until the schedule resumes it.
    fn pause_at_scheduled_free_point() {
        let pause = SCHEDULED_PAUSE.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.as_ref().is_some_and(|pause| pause.remaining == 0) {
                return slot.take();
            }
            if let Some(pause) = slot.as_mut() {
                pause.remaining -= 1;
            }
            None
        });
        if let Some(pause) = pause {
            pause
                .reached
                .send(())
                .expect("the schedule waits for the pause");
            pause.resume.recv().expect("the schedule resumes the pause");
        }
    }

    /// One service's part of a two-service schedule, running on its own
    /// thread.
    struct Actor<T> {
        thread: std::thread::JoinHandle<T>,
        paused: bool,
        resume: mpsc::Sender<()>,
        /// Disconnects when the script ends, returned or panicked.
        done: mpsc::Receiver<()>,
    }

    /// How long a schedule waits for an actor to stop or finish before it
    /// fails the schedule as deadlocked, instead of hanging the run.
    const ACTOR_DEADLINE: Duration = Duration::from_secs(10);

    /// Starts `script` on its own thread, to stop at its free point number
    /// `pause`, and returns once it stopped there or finished.
    fn start_actor<T: Send + 'static>(
        pause: usize,
        script: impl FnOnce() -> T + Send + 'static,
    ) -> Actor<T> {
        let (reached, reached_rx) = mpsc::channel();
        let (resume, resume_rx) = mpsc::channel();
        let (done_tx, done) = mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let _done = done_tx;
            SCHEDULED_PAUSE.with(|slot| {
                *slot.borrow_mut() = Some(ScheduledPause {
                    remaining: pause,
                    reached,
                    resume: resume_rx,
                });
            });
            let result = script();
            SCHEDULED_PAUSE.with(|slot| slot.borrow_mut().take());
            result
        });
        let paused = match reached_rx.recv_timeout(ACTOR_DEADLINE) {
            Ok(()) => true,
            Err(mpsc::RecvTimeoutError::Disconnected) => false,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!("an actor neither stopped at free point {pause} nor finished")
            }
        };
        Actor {
            thread,
            paused,
            resume,
            done,
        }
    }

    impl<T> Actor<T> {
        fn finish(self) -> T {
            if self.paused {
                self.resume.send(()).expect("the paused actor waits");
            }
            if let Err(mpsc::RecvTimeoutError::Timeout) = self.done.recv_timeout(ACTOR_DEADLINE) {
                panic!("a resumed actor did not finish");
            }
            self.thread.join().expect("the actor's script completes")
        }
    }

    /// What the first service of a two-service schedule runs.
    #[derive(Debug, Clone, Copy)]
    enum FirstScript {
        /// The commit of its prepared activation, meeting these faults.
        Commit(&'static [PlannedFault]),
        /// A recovery of it, meeting the second faults, after a commit that
        /// met the first left it reserved. With no first faults there is no
        /// commit, and the recovery starts from `Staged`.
        Recover(&'static [PlannedFault], &'static [PlannedFault]),
    }

    /// Leaves the activation at `CleanupPending`: the cleanup's staging
    /// removal is refused.
    const CLEANUP_PENDING: &[PlannedFault] = &[planned(
        FaultPoint::Store(FakeStoreCall::DeleteStaging),
        0,
        CredentialStoreFailure::Locked,
        false,
    )];

    /// Leaves the activation marked for recovery with its settings marker:
    /// the settings write's outcome is unknown after it took effect.
    const RECOVERY_REQUIRED_WITH_MARKER: &[PlannedFault] = &[planned(
        FaultPoint::Settings(FakeSettingsCall::PersistPending),
        0,
        CredentialStoreFailure::CommitUnknown,
        true,
    )];

    /// Leaves the activation marked for recovery with its credential
    /// written: the active step's publication fails before its effect.
    const RECOVERY_REQUIRED_WITH_CREDENTIAL: &[PlannedFault] = &[planned(
        FaultPoint::Store(FakeStoreCall::CommitJournal),
        2,
        CredentialStoreFailure::CommitUnknown,
        false,
    )];

    /// Leaves the activation at `SettingsPending` without its marker: the
    /// settings write is refused, and the abort's staging removal and the
    /// recovery mark after it fail too.
    const SETTINGS_PENDING_WITHOUT_MARKER: &[PlannedFault] = &[
        planned(
            FaultPoint::Settings(FakeSettingsCall::PersistPending),
            0,
            CredentialStoreFailure::Locked,
            false,
        ),
        planned(
            FaultPoint::Store(FakeStoreCall::DeleteStaging),
            0,
            CredentialStoreFailure::Locked,
            false,
        ),
        planned(
            FaultPoint::Store(FakeStoreCall::CommitJournal),
            0,
            CredentialStoreFailure::Locked,
            false,
        ),
    ];

    /// Leaves the activation at `SettingsPending` with its marker: the
    /// settings check fails, and the abort, before its restore, and the
    /// recovery mark after it fail too.
    const SETTINGS_PENDING_WITH_MARKER: &[PlannedFault] = &[
        planned(
            FaultPoint::Settings(FakeSettingsCall::VerifyPending),
            0,
            CredentialStoreFailure::Locked,
            false,
        ),
        planned(
            FaultPoint::Store(FakeStoreCall::ReadActiveInSession),
            0,
            CredentialStoreFailure::Locked,
            false,
        ),
        planned(
            FaultPoint::Store(FakeStoreCall::CommitJournal),
            0,
            CredentialStoreFailure::Locked,
            false,
        ),
    ];

    /// Leaves the activation at `CredentialPending` with its marker: the
    /// active step's staging read fails before the credential is written,
    /// and the abort, before its restore, and the recovery mark fail too.
    const CREDENTIAL_PENDING_WITH_MARKER: &[PlannedFault] = &[
        planned(
            FaultPoint::Store(FakeStoreCall::ReadStaging),
            1,
            CredentialStoreFailure::Locked,
            false,
        ),
        planned(
            FaultPoint::Store(FakeStoreCall::ReadActiveInSession),
            0,
            CredentialStoreFailure::Locked,
            false,
        ),
        planned(
            FaultPoint::Store(FakeStoreCall::CommitJournal),
            0,
            CredentialStoreFailure::Locked,
            false,
        ),
    ];

    /// A recovery's settings check failing in one way.
    const VERIFY_COMMIT_UNKNOWN: &[PlannedFault] = &[planned(
        FaultPoint::Settings(FakeSettingsCall::VerifyPending),
        0,
        CredentialStoreFailure::CommitUnknown,
        false,
    )];
    const VERIFY_UNAVAILABLE: &[PlannedFault] = &[planned(
        FaultPoint::Settings(FakeSettingsCall::VerifyPending),
        0,
        CredentialStoreFailure::Unavailable,
        false,
    )];
    const VERIFY_LOCKED: &[PlannedFault] = &[planned(
        FaultPoint::Settings(FakeSettingsCall::VerifyPending),
        0,
        CredentialStoreFailure::Locked,
        false,
    )];

    const FIRST_SCRIPTS: &[FirstScript] = &[
        FirstScript::Commit(&[]),
        FirstScript::Commit(&[planned(
            FaultPoint::Settings(FakeSettingsCall::VerifyPending),
            0,
            CredentialStoreFailure::RevisionConflict,
            false,
        )]),
        FirstScript::Commit(&[planned(
            FaultPoint::Store(FakeStoreCall::CommitJournal),
            1,
            CredentialStoreFailure::Locked,
            false,
        )]),
        FirstScript::Commit(RECOVERY_REQUIRED_WITH_CREDENTIAL),
        FirstScript::Commit(RECOVERY_REQUIRED_WITH_MARKER),
        FirstScript::Commit(CLEANUP_PENDING),
        // A compensation at `CredentialPending`.
        FirstScript::Commit(&[planned(
            FaultPoint::Store(FakeStoreCall::ReadStaging),
            1,
            CredentialStoreFailure::Locked,
            false,
        )]),
        FirstScript::Recover(&[], &[]),
        FirstScript::Recover(CLEANUP_PENDING, &[]),
        FirstScript::Recover(RECOVERY_REQUIRED_WITH_MARKER, &[]),
        FirstScript::Recover(RECOVERY_REQUIRED_WITH_CREDENTIAL, &[]),
        FirstScript::Recover(SETTINGS_PENDING_WITHOUT_MARKER, &[]),
        FirstScript::Recover(SETTINGS_PENDING_WITHOUT_MARKER, VERIFY_COMMIT_UNKNOWN),
        FirstScript::Recover(SETTINGS_PENDING_WITHOUT_MARKER, VERIFY_UNAVAILABLE),
        FirstScript::Recover(SETTINGS_PENDING_WITHOUT_MARKER, VERIFY_LOCKED),
        FirstScript::Recover(SETTINGS_PENDING_WITH_MARKER, &[]),
        FirstScript::Recover(SETTINGS_PENDING_WITH_MARKER, VERIFY_COMMIT_UNKNOWN),
        FirstScript::Recover(SETTINGS_PENDING_WITH_MARKER, VERIFY_UNAVAILABLE),
        FirstScript::Recover(SETTINGS_PENDING_WITH_MARKER, VERIFY_LOCKED),
        FirstScript::Recover(CREDENTIAL_PENDING_WITH_MARKER, &[]),
    ];

    /// What the second service of a two-service schedule does.
    #[derive(Debug, Clone, Copy)]
    enum SecondAction {
        RecoverOnce,
        RecoverTwice,
        Abort,
        Replace,
        Delete,
        Prepare,
    }

    const SECOND_ACTIONS: &[SecondAction] = &[
        SecondAction::RecoverOnce,
        SecondAction::RecoverTwice,
        SecondAction::Abort,
        SecondAction::Replace,
        SecondAction::Delete,
        SecondAction::Prepare,
    ];

    struct ScheduleOutcome {
        first_paused: bool,
        second_paused: bool,
        first_refusal: Option<ScopedRefusal>,
        /// What the second's last recovery returned, for a recovery action.
        second_recovery: Option<Result<CredentialMutationReceipt, ScopedRefusal>>,
        settled: Option<CredentialMutationResultCode>,
        settings_revision: u64,
    }

    /// Runs one two-service schedule over one fake store and one settings
    /// port: the first service runs `script` up to its free point number
    /// `first_pause`; the second does `action` up to its free point number
    /// `second_pause`; the first finishes; the second finishes. Then a fresh
    /// service recovers whatever is still reserved. Asserts that the first
    /// keeps what its faults met, that recovery terminates, that no marker
    /// or staging record remains, that the settled receipt matches what the
    /// settings hold, and that the journal and the record agree.
    fn run_two_service_schedule(
        script: FirstScript,
        first_pause: usize,
        action: SecondAction,
        second_pause: usize,
    ) -> ScheduleOutcome {
        let deepgram = CredentialSetId::from(BuiltInCredentialSetId::Deepgram);
        // One token source for every service here, so no two operations
        // share an id.
        let tokens = Arc::new(DeterministicTokenSource::default());
        let (store, settings, first, prepared) =
            activation_fixture("81818181-8181-4181-8181-818181818181", &tokens);
        let first = Arc::new(first);
        let (faults, recovery_faults): (&[PlannedFault], &[PlannedFault]) = match script {
            FirstScript::Commit(faults) => (faults, &[]),
            FirstScript::Recover(setup, faults) => (setup, faults),
        };
        let plan = FaultPlan::new(faults.iter().copied());
        store.set_fault_plan(plan.clone());
        settings.set_fault_plan(plan.clone());
        if let FirstScript::Recover(setup, _) = script {
            if !setup.is_empty() {
                let _ = first.commit_settings_activation_scoped(prepared.clone());
                first.complete_stalled_operation(&prepared.operation_id);
            }
            assert_eq!(plan.unfired(), 0, "the setup's faults fire: {script:?}");
            assert!(
                assert_activation_state_agrees(&store, &settings, &prepared, "setup"),
                "the setup leaves the activation reserved: {script:?}"
            );
            plan.take_trace();
            plan.add_faults(recovery_faults.iter().copied());
        }
        let second = Arc::new(CredentialService::with_settings_activation_port(
            store.clone(),
            store.journal_snapshot(),
            tokens.clone(),
            settings.clone(),
        ));
        plan.on_free_point(Arc::new(pause_at_scheduled_free_point));
        let context = format!("{script:?} at {first_pause}, {action:?} at {second_pause}");

        let first_actor = {
            let (first, prepared, plan) = (first.clone(), prepared.clone(), plan.clone());
            start_actor(first_pause, move || {
                plan.restrict_to_current_thread();
                match script {
                    FirstScript::Commit(_) => first
                        .commit_settings_activation_scoped(prepared)
                        .map(|_| ()),
                    FirstScript::Recover(..) => first
                        .recover_settings_activation_scoped(&prepared.operation_id)
                        .map(|_| ()),
                }
            })
        };
        let second_actor = {
            let (store, settings, prepared, deepgram) = (
                store.clone(),
                settings.clone(),
                prepared.clone(),
                deepgram.clone(),
            );
            start_actor(second_pause, move || {
                let current = store
                    .journal_snapshot()
                    .set_state(&deepgram)
                    .and_then(|set| set.revision.clone());
                match action {
                    SecondAction::RecoverOnce => {
                        return Some(
                            second.recover_settings_activation_scoped(&prepared.operation_id),
                        );
                    }
                    SecondAction::RecoverTwice => {
                        let _ = second.recover_settings_activation_scoped(&prepared.operation_id);
                        return Some(
                            second.recover_settings_activation_scoped(&prepared.operation_id),
                        );
                    }
                    SecondAction::Abort => {
                        let stage = store
                            .journal_snapshot()
                            .pending_activation
                            .filter(|pending| pending.operation_id == prepared.operation_id)
                            .map(|pending| pending.stage);
                        if let Some(stage) =
                            stage.filter(|stage| CredentialService::activation_is_abortable(*stage))
                        {
                            let _ = second.abort_settings_activation(&prepared, stage);
                        }
                    }
                    SecondAction::Replace => {
                        let _ = second.replace_set_scoped(ReplaceCredentialSet {
                            set_id: deepgram,
                            auth_method_id: AuthMethodId::ApiKey,
                            material: StoredSecretBundle::api_key("second-service-canary")
                                .expect("API key"),
                            expected_revision: current,
                            idempotency_token: idempotency("82828282-8282-4282-8282-828282828282"),
                        });
                    }
                    SecondAction::Delete => {
                        let _ = second.delete_set_scoped(DeleteCredentialSet {
                            set_id: deepgram,
                            expected_revision: current,
                            idempotency_token: idempotency("83838383-8383-4383-8383-838383838383"),
                        });
                    }
                    SecondAction::Prepare => {
                        let revision = settings.current_revision();
                        let _ = second.prepare_settings_activation_scoped(
                            PrepareCredentialActivation {
                                expected_revision: current,
                                expected_settings_revision: revision,
                                proposed_settings_revision: revision + 1,
                                ..activation_request(
                                    BuiltInCredentialSetId::Deepgram,
                                    "84848484-8484-4484-8484-848484848484",
                                )
                            },
                        );
                    }
                }
                None
            })
        };
        let (first_paused, second_paused) = (first_actor.paused, second_actor.paused);
        let first_result = first_actor.finish();
        let second_recovery = second_actor.finish();
        plan.disarm();
        let (_, fired) = plan.take_trace();
        let met: Vec<PlannedFault> = fired.iter().map(|(fault, _)| *fault).collect();
        assert_refusal_keeps_what_it_met(&first_result, &met, &prepared.set_id, &context);

        let settler = CredentialService::with_settings_activation_port(
            store.clone(),
            store.journal_snapshot(),
            tokens,
            settings.clone(),
        );
        for _ in 0..4 {
            let Some(pending) = store.journal_snapshot().pending_activation else {
                break;
            };
            let _ = settler.recover_settings_activation_scoped(&pending.operation_id);
        }
        let journal = store.journal_snapshot();
        assert!(
            journal.pending_activation.is_none(),
            "recovery leaves an activation reserved: {context}"
        );
        assert_eq!(settings.pending_operation(), None, "{context}");
        assert_eq!(store.staging_count(), 0, "{context}");
        let settled = journal
            .idempotency_history
            .iter()
            .find(|entry| entry.receipt.operation_id == prepared.operation_id)
            .map(|entry| entry.receipt.result_code);
        let settings_revision = settings.current_revision();
        let expected_settings =
            if matches!(settled, None | Some(CredentialMutationResultCode::NoChange)) {
                prepared.expected_settings_revision
            } else {
                prepared.proposed_settings_revision
            };
        assert_eq!(
            settings_revision, expected_settings,
            "the settled receipt {settled:?} disagrees with the settings: {context}"
        );
        let set = journal.set_state(&deepgram);
        assert_eq!(
            (
                set.and_then(|set| set.revision.clone()),
                set.is_some_and(|set| set.record_state == CredentialSetRecordState::Tombstoned),
            ),
            (
                store.active_revision(&deepgram),
                store.active_record_is_tombstone(&deepgram),
            ),
            "the journal and the active record disagree: {context}"
        );
        match settler.resolve_for_use_scoped(deepgram_use_request()) {
            Ok(CredentialResolution::Stored(_)) => {}
            Err(refusal) if refusal.error.code == CredentialErrorCode::Missing => {}
            other => panic!("the journal and the record disagree: {other:?}: {context}"),
        }
        ScheduleOutcome {
            first_paused,
            second_paused,
            first_refusal: first_result.err(),
            second_recovery,
            settled,
            settings_revision,
        }
    }

    /// Two services over one store and one settings port. At every free
    /// point of the first (no session open, a session or settings call
    /// about to start) in its commit, the cleanup and compensation within
    /// it, and its recovery, the second recovers once, recovers twice,
    /// aborts, replaces, deletes or prepares, itself stopped at each of its
    /// own free points while the first runs on. Every schedule ends with
    /// the activation settled one way, its receipt matching the settings,
    /// no marker or staging left, and the first's refusal keeping what its
    /// faults met.
    #[test]
    fn every_interleaving_of_two_services_settles_an_activation_one_way() {
        // Schedules where both services stopped where scheduled, where only
        // the first did (the second ran to its end inside the first's
        // pause), and where the first finished before its pause (the second
        // ran after it).
        let (mut interleaved, mut nested, mut sequential) = (0, 0, 0);
        for &script in FIRST_SCRIPTS {
            for first_pause in 0.. {
                let mut first_paused = false;
                for &action in SECOND_ACTIONS {
                    for second_pause in 0.. {
                        let outcome =
                            run_two_service_schedule(script, first_pause, action, second_pause);
                        first_paused = outcome.first_paused;
                        match (outcome.first_paused, outcome.second_paused) {
                            (true, true) => interleaved += 1,
                            (true, false) => nested += 1,
                            (false, _) => sequential += 1,
                        }
                        if !outcome.second_paused {
                            break;
                        }
                    }
                }
                if !first_paused {
                    break;
                }
            }
        }
        assert!(interleaved > 0 && nested > 0);
        println!(
            "two-service schedules: {interleaved} with both paused, {nested} with the second \
             running inside the first's pause, {sequential} with the second after the first"
        );
    }

    /// The interleavings found in review. A commit stopped before its
    /// settings write while another service recovers twice, settling the
    /// activation as `NoChange`, never writes its settings afterwards: the
    /// recovery's restore advanced the settings fencing generation the
    /// commit read. A recovery whose settings check failed at
    /// `SettingsPending`, stopped before its mark while the commit reaches
    /// `CleanupPending`, never overwrites that stage, and decides again: it
    /// completes the cleanup the commit could not. A recovery whose
    /// settings check met a locked store, stopped before its mark while the
    /// other service settles the activation, returns that failure as far as
    /// it reaches, never the other's receipt.
    #[test]
    fn the_two_service_interleavings_found_in_review_settle_one_way() {
        let fenced = run_two_service_schedule(
            FirstScript::Commit(&[]),
            1,
            SecondAction::RecoverTwice,
            usize::MAX,
        );
        assert!(fenced.first_paused);
        assert_eq!(
            fenced.first_refusal.map(|refusal| refusal.error.code),
            Some(CredentialErrorCode::RecoveryRequired)
        );
        assert_eq!(fenced.settled, Some(CredentialMutationResultCode::NoChange));
        assert_eq!(fenced.settings_revision, 1);

        let stale_mark = run_two_service_schedule(
            FirstScript::Commit(CLEANUP_PENDING),
            1,
            SecondAction::RecoverOnce,
            2,
        );
        assert!(stale_mark.first_paused && stale_mark.second_paused);
        assert!(
            matches!(
                &stale_mark.second_recovery,
                Some(Ok(receipt))
                    if receipt.result_code == CredentialMutationResultCode::Recovered
            ),
            "the recovery decided again and completed the cleanup"
        );
        assert_eq!(
            stale_mark.settled,
            Some(CredentialMutationResultCode::Recovered)
        );
        assert_eq!(stale_mark.settings_revision, 2);

        let locked_check = run_two_service_schedule(
            FirstScript::Recover(SETTINGS_PENDING_WITH_MARKER, VERIFY_LOCKED),
            2,
            SecondAction::RecoverOnce,
            usize::MAX,
        );
        assert!(locked_check.first_paused);
        assert_eq!(
            locked_check
                .first_refusal
                .map(|refusal| (refusal.error.code, refusal.reach())),
            Some((CredentialErrorCode::RecoveryRequired, RefusalReach::Store)),
            "the locked store the check met is not decided over"
        );
        assert_eq!(
            locked_check.settled,
            Some(CredentialMutationResultCode::NoChange)
        );
    }

    /// A record of another operation in the prepared activation's staging
    /// slot is refused in the session that first records the commit's
    /// progress, before any setting changes.
    #[test]
    fn an_activation_commit_refuses_another_operations_staging_before_any_setting_changes() {
        let store = Arc::new(FakeCredentialStore::new(AuthorityJournal::new(
            CredentialBackendKind::InMemory,
        )));
        let settings = Arc::new(FakeSettingsActivationPort::new(1));
        let service = CredentialService::with_settings_activation_port(
            store.clone(),
            AuthorityJournal::new(CredentialBackendKind::InMemory),
            Arc::new(DeterministicTokenSource::default()),
            settings.clone(),
        );
        let prepared = service
            .prepare_settings_activation(activation_request(
                BuiltInCredentialSetId::Deepgram,
                "7e7e7e7e-7e7e-4e7e-8e7e-7e7e7e7e7e7e",
            ))
            .expect("prepare the activation");
        let foreign = CredentialRecordEnvelope::present(
            prepared.set_id.clone(),
            AuthMethodId::ApiKey,
            prepared.proposed_revision.clone(),
            CredentialOperationId::parse("7f7f7f7f-7f7f-4f7f-8f7f-7f7f7f7f7f7f")
                .expect("canonical operation id"),
            StoredSecretBundle::api_key("foreign-staging-canary").expect("API key"),
        )
        .expect("build the foreign record")
        .encode()
        .expect("encode the foreign record");
        store.substitute_staging(&prepared.operation_id, &prepared.set_id, &foreign);

        let refused = service
            .commit_settings_activation_scoped(prepared)
            .expect_err("another operation's staging record");

        assert_eq!(
            (refused.error.code, refused.scope),
            (CredentialErrorCode::CorruptRecord, RefusalScope::Set)
        );
        assert!(!settings.calls().contains(&FakeSettingsCall::PersistPending));
        assert_eq!(settings.current_revision(), 1);
        assert_eq!(store.active_write_count(), 0);
        assert!(service.snapshot_status().pending_activation.is_none());
    }

    /// A final publication that failed before taking effect is never taken
    /// for this service's commit: when another service recovers the same
    /// activation and publishes its epoch, this one accounts that epoch as
    /// another process's commit only. One whose outcome was unknown is
    /// accounted both by its receipt and as another process's commit, since
    /// this service cannot tell the two apart.
    #[test]
    fn another_services_recovery_is_never_taken_for_this_services_commit() {
        for failure in [
            CredentialStoreFailure::Unavailable,
            CredentialStoreFailure::CommitUnknown,
        ] {
            let store = Arc::new(FakeCredentialStore::new(AuthorityJournal::new(
                CredentialBackendKind::InMemory,
            )));
            let settings = Arc::new(FakeSettingsActivationPort::new(1));
            let service = CredentialService::with_settings_activation_port(
                store.clone(),
                AuthorityJournal::new(CredentialBackendKind::InMemory),
                Arc::new(DeterministicTokenSource::default()),
                settings.clone(),
            );
            let prepared = service
                .prepare_settings_activation(activation_request(
                    BuiltInCredentialSetId::Deepgram,
                    "80808080-8080-4080-8080-808080808080",
                ))
                .expect("prepare the activation");
            // The final publication is the flow's fourth journal commit.
            store.fail_after(FakeStoreCall::CommitJournal, 3, failure);
            service
                .commit_settings_activation_scoped(prepared.clone())
                .expect_err("the final publication fails before taking effect");
            let other = CredentialService::with_settings_activation_port(
                store.clone(),
                store.journal_snapshot(),
                Arc::new(DeterministicTokenSource::default()),
                settings.clone(),
            );
            let recovered = other
                .recover_settings_activation(&prepared.operation_id)
                .expect("the other service recovers the activation");

            assert!(matches!(
                service.resolve_for_use(deepgram_use_request()),
                Ok(CredentialResolution::Stored(_))
            ));

            let epoch = prepared.proposed_global_epoch;
            let external = AccountedChange::Observed {
                through_epoch: epoch,
            };
            let expected = if failure == CredentialStoreFailure::CommitUnknown {
                let receipt = CredentialService::committed_change(recovered, epoch);
                vec![AccountedChange::Local(receipt), external]
            } else {
                vec![external]
            };
            assert_eq!(
                service.accounted_changes_since(prepared.expected_global_epoch),
                Some((epoch, expected)),
                "{failure:?}"
            );
        }
    }

    /// A recovery-class refusal decided from one set's own journal state or
    /// records is set-scoped; one about the authority, or a failed authority
    /// read, is store-scoped. The unscoped methods return the same error.
    #[test]
    fn recovery_class_refusals_carry_the_scope_of_what_decided_them() {
        let store = Arc::new(FakeCredentialStore::new(AuthorityJournal::new(
            CredentialBackendKind::Native,
        )));
        let service = CredentialService::new(
            store.clone(),
            AuthorityJournal::new(CredentialBackendKind::Native),
            Arc::new(DeterministicTokenSource::default()),
        );
        let deepgram = CredentialSetId::from(BuiltInCredentialSetId::Deepgram);
        let replace = |expected_revision, token| ReplaceCredentialSet {
            set_id: deepgram.clone(),
            auth_method_id: AuthMethodId::ApiKey,
            material: StoredSecretBundle::api_key("scope-canary").expect("API key"),
            expected_revision,
            idempotency_token: idempotency(token),
        };
        let created = service
            .replace_set(replace(None, "70707070-7070-4070-8070-707070707070"))
            .expect("create the set");
        let scope_of = |refusal: super::ScopedRefusal| (refusal.error.code, refusal.scope);

        let mut pending = store.journal_snapshot();
        pending
            .set_state_mut(&deepgram)
            .expect("built-in set")
            .recovery_state = CredentialSetRecoveryState::RecordJournalMismatch;
        store.restore_journal(pending);
        assert_eq!(
            scope_of(
                service
                    .resolve_for_use_scoped(deepgram_use_request())
                    .expect_err("the set needs reconciling")
            ),
            (
                CredentialErrorCode::RecoveryRequired,
                super::RefusalScope::Set
            )
        );
        assert_eq!(
            service
                .resolve_for_use(deepgram_use_request())
                .expect_err("the set needs reconciling")
                .code,
            CredentialErrorCode::RecoveryRequired
        );

        let mut mismatched = store.journal_snapshot();
        let set = mismatched.set_state_mut(&deepgram).expect("built-in set");
        set.recovery_state = CredentialSetRecoveryState::None;
        set.revision = None;
        store.restore_journal(mismatched);
        assert_eq!(
            scope_of(
                service
                    .replace_set_scoped(replace(None, "71717171-7171-4171-8171-717171717171"))
                    .expect_err("the journal and the record disagree for the set")
            ),
            (
                CredentialErrorCode::RecoveryRequired,
                super::RefusalScope::Set
            )
        );

        let mut healthy = store.journal_snapshot();
        healthy
            .set_state_mut(&deepgram)
            .expect("built-in set")
            .revision = created.new_revision.clone();
        store.restore_journal(healthy);
        store.fail_next(
            FakeStoreCall::WriteStaging,
            CredentialStoreFailure::CorruptRecord,
        );
        assert_eq!(
            scope_of(
                service
                    .prepare_settings_activation_scoped(activation_request(
                        BuiltInCredentialSetId::Openai,
                        "72727272-7272-4272-8272-727272727272",
                    ))
                    .expect_err("an untracked record refuses staging")
            ),
            (CredentialErrorCode::CorruptRecord, super::RefusalScope::Set)
        );

        store.fail_next(
            FakeStoreCall::ReadActive,
            CredentialStoreFailure::CorruptRecord,
        );
        assert_eq!(
            scope_of(
                service
                    .resolve_for_use_scoped(deepgram_use_request())
                    .expect_err("the authority read failed")
            ),
            (
                CredentialErrorCode::CorruptRecord,
                super::RefusalScope::Store
            )
        );

        store.restore_journal(AuthorityJournal::new(CredentialBackendKind::Native));
        let rolled_back = service
            .resolve_for_use_scoped(deepgram_use_request())
            .expect_err("the journal went back an epoch");
        assert_eq!(
            rolled_back.error.set_id,
            Some(deepgram.clone()),
            "the floor refusal names the requesting set"
        );
        assert_eq!(
            scope_of(rolled_back),
            (
                CredentialErrorCode::RecoveryRequired,
                super::RefusalScope::Store
            )
        );
    }

    /// The repair adopts the journal it was admitted on before it removes
    /// anything. A repair that removes an orphan from its first set and then
    /// fails, after another process's commit raised the epoch, therefore
    /// still leaves this service refusing a journal older than the one it
    /// acted on.
    #[test]
    fn a_repair_that_fails_partway_still_refuses_an_older_journal_afterwards() {
        let store = Arc::new(FakeCredentialStore::new(AuthorityJournal::new(
            CredentialBackendKind::Native,
        )));
        let service = CredentialService::new(
            store.clone(),
            AuthorityJournal::new(CredentialBackendKind::Native),
            Arc::new(DeterministicTokenSource::default()),
        );
        let older = store.journal_snapshot();
        let mut newer = older.clone();
        newer.global_epoch = 1;
        store.restore_journal(newer);
        let first_set = CredentialSetId::from(BUILT_IN_CREDENTIAL_SET_IDS[0]);
        store.plant_staging(
            CredentialOperationId::parse("64646464-6464-4464-8464-646464646464")
                .expect("canonical operation id"),
            first_set,
        );
        store.fail_after(
            FakeStoreCall::RepairSet,
            1,
            CredentialStoreFailure::Unavailable,
        );

        let failed = service
            .repair_untracked_records()
            .expect_err("the repair fails after its first set");
        assert_eq!(failed.code, CredentialErrorCode::StoreUnavailable);
        assert_eq!(
            store.staging_count(),
            0,
            "the first set's orphan was removed"
        );
        assert_eq!(service.snapshot_status().global_epoch, 1);

        store.restore_journal(older);
        let refused = service
            .repair_untracked_records()
            .expect_err("the older journal is refused");
        assert_eq!(refused.code, CredentialErrorCode::RecoveryRequired);
        assert_eq!(refused.set_id, None);
    }
}

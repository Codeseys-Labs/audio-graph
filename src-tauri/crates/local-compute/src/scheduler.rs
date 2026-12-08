use crate::{MemoryKind, PlatformVramProbe, VramBudget, VramProbe, budget::GIB};
use audio_graph_ipc_contract::runtime_diagnostic::RuntimeErrorCode as Error;
use std::{
    any::Any,
    collections::{HashMap, VecDeque},
    marker::PhantomData,
    sync::{Arc, Mutex},
};

/// Lower discriminants have precedence; only strictly lower-priority idle
/// residents may be displaced, except P5 deferred workloads which may also
/// evict idle P3/P4 leases. Active inference is never preempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    P0PinnedVad,
    P1LiveStt,
    P2LiveDiarization,
    P3SystemOne,
    P4Elastic,
    P5PostSession,
}

impl Priority {
    fn can_evict_idle(self, resident: Self) -> bool {
        self < resident
            || (self == Self::P5PostSession
                && matches!(resident, Self::P3SystemOne | Self::P4Elastic))
    }
}

/// Scheduler worker slots. Each llama actor reserves one slot. The configured
/// CPU-thread limit and physical core count size its native inference pool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThreadPartition {
    pub whisper: u16,
    pub llama: u16,
    pub ort: u16,
    pub scoped_rayon: u16,
}

impl ThreadPartition {
    pub fn total(self) -> usize {
        [self.whisper, self.llama, self.ort, self.scoped_rayon]
            .into_iter()
            .map(usize::from)
            .sum()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuPolicy {
    CpuOnly,
    PreferGpu,
    RequireFullOffload,
}

#[derive(Clone, Copy, Debug)]
pub struct Request {
    pub priority: Priority,
    pub gpu: GpuPolicy,
    /// Always-resident host memory (including scratch space).
    pub host_bytes: u64,
    /// GPU context, KV cache and other fixed cost when any layer is offloaded.
    pub gpu_overhead: u64,
    /// Include all offloadable layers, including the output layer when applicable.
    /// Use one layer for a backend that requires all-or-nothing offload.
    pub layers: u32,
    /// Conservative upper bound per layer; non-offloaded layers consume host RAM.
    pub bytes_per_layer: u64,
    /// When the host keeps the checkpoint even on GPU, its weights are already
    /// included in host_bytes and spilling a layer needs no additional RAM.
    pub host_includes_weights: bool,
    /// P0 runs on the reserved capture/VAD core and uses an empty partition.
    pub threads: ThreadPartition,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Allocation {
    pub n_gpu_layers: u32,
    pub vram: u64,
    pub ram: u64,
    pub threads: ThreadPartition,
}

#[derive(Clone, Copy, Default)]
struct Usage {
    ram: u64,
    vram: u64,
    pending: u64,
    threads: usize,
    vad: bool,
}

#[derive(Clone, Copy)]
struct Resident {
    adapter_id: Option<u128>,
    allocation: Allocation,
    priority: Priority,
    pending: bool,
    unified: bool,
}

impl Resident {
    fn host_charge(self) -> u64 {
        self.allocation.ram
            + if self.unified {
                self.allocation.vram
            } else {
                0
            }
    }
}

impl Usage {
    fn add(&mut self, r: Resident, adapter: Option<u128>) {
        self.ram += r.host_charge();
        if adapter.is_none() || adapter == r.adapter_id {
            self.vram += r.allocation.vram;
            if r.pending {
                self.pending += r.allocation.vram;
            }
        }
        self.threads += r.allocation.threads.total();
        self.vad |= r.priority == Priority::P0PinnedVad;
    }

    fn without_idle(mut self, r: Resident, same_adapter: bool) -> Self {
        // Parked residents are fully loaded; P0 is never an eviction candidate.
        self.ram -= r.host_charge();
        if same_adapter {
            self.vram -= r.allocation.vram;
        }
        self.threads -= r.allocation.threads.total();
        self
    }
}

#[derive(Default)]
struct State {
    next_id: u64,
    residents: HashMap<u64, Resident>,
    // Oldest at the front. Taking the payload claims exclusive ownership of
    // unload/resume. Charges stay in residents until teardown finishes.
    idle: VecDeque<(u64, Box<dyn Any + Send>)>,
}

impl State {
    fn usage(&self, adapter: Option<u128>) -> Usage {
        self.residents
            .values()
            .fold(Usage::default(), |mut usage, &resident| {
                usage.add(resident, adapter);
                usage
            })
    }
}

/// Charges held by the scheduler, including parked models and loads in flight.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct ResourceLedgerSnapshot {
    pub reserved_vram_bytes: u64,
    /// Subset of reserved VRAM that may not yet appear in driver telemetry.
    pub pending_vram_bytes: u64,
    pub reserved_ram_bytes: u64,
    pub reserved_threads: usize,
    /// Non-parked reservations, including pending loads and teardown in progress.
    pub active_residents: usize,
    pub idle_residents: usize,
}

struct Scheduler {
    state: Mutex<State>,
    probe: Box<dyn VramProbe>,
    ram_limit: u64,
    workers: usize,
    shared_vad_core: bool,
}

impl Scheduler {
    fn plan(
        &self,
        r: Request,
        usage: Usage,
        gpu: Option<VramBudget>,
        limit: u64,
    ) -> Result<Allocation, Error> {
        let vad = r.priority == Priority::P0PinnedVad;
        let workers = usage.threads
            + r.threads.total()
            + usize::from(self.shared_vad_core && (vad || usage.vad));
        if workers > self.workers || (vad && usage.vad) {
            return Err(Error::LocalResourceBusy);
        }
        let free = gpu.map_or(0, |b| {
            b.available_with_limit(usage.vram, usage.pending, limit)
        });
        let remaining = self.ram_limit.saturating_sub(usage.ram);
        // On shared memory moving weights between CPU and GPU saves no RAM.
        // If only the additional GPU context would exceed the host limit, a
        // CPU placement can still run the entire model.
        let unified = gpu.is_some_and(|b| b.kind == MemoryKind::Unified);
        let spill_bytes_per_layer = if r.host_includes_weights {
            0
        } else {
            r.bytes_per_layer
        };
        let cpu_bytes =
            u128::from(r.host_bytes) + u128::from(r.layers) * u128::from(spill_bytes_per_layer);
        let spill_context = unified
            && r.gpu == GpuPolicy::PreferGpu
            && cpu_bytes + u128::from(r.gpu_overhead) > u128::from(remaining);
        let headroom = if r.priority == Priority::P2LiveDiarization {
            GIB
        } else {
            0
        };
        let layers = if vad || r.gpu == GpuPolicy::CpuOnly || spill_context {
            0
        } else {
            let mut available = free.saturating_sub(headroom);
            if unified && r.host_includes_weights {
                // Offloaded layers still need a second copy in shared memory.
                available = available.min(remaining.saturating_sub(r.host_bytes));
            }
            available
                .saturating_sub(r.gpu_overhead)
                .checked_div(r.bytes_per_layer)
                .unwrap_or(0)
                .min(u64::from(r.layers)) as u32
        };
        if r.gpu == GpuPolicy::RequireFullOffload && layers != r.layers {
            return Err(Error::LocalVramExhausted);
        }
        let vram = if layers == 0 {
            0
        } else {
            r.gpu_overhead + u64::from(layers) * r.bytes_per_layer
        };
        let ram = u64::from(r.layers - layers)
            .checked_mul(spill_bytes_per_layer)
            .and_then(|spill| r.host_bytes.checked_add(spill))
            .ok_or(Error::LocalResourceBusy)?;
        if ram > remaining || (unified && vram > remaining - ram) {
            return Err(Error::LocalResourceBusy);
        }
        Ok(Allocation {
            n_gpu_layers: layers,
            vram,
            ram,
            threads: r.threads,
        })
    }

    /// Project reclaim only to choose a victim. Admission samples the driver
    /// again after the destructor completes, even if it just freed enough space.
    fn eviction_candidate(
        &self,
        state: &State,
        request: Request,
        mut usage: Usage,
        mut budget: Option<VramBudget>,
        limit: u64,
        current: Option<Allocation>,
    ) -> Option<usize> {
        let current_layers = current.map(|allocation| allocation.n_gpu_layers);
        let desired = if request.gpu == GpuPolicy::CpuOnly {
            0
        } else {
            request.layers
        };
        if current_layers == Some(desired) {
            return None;
        }
        let mut oldest = None;
        let sampled = budget.map(|b| b.adapter_id);
        // Reclaim from the selected adapter first. Other adapters can relieve
        // shared RAM or thread pressure, but cannot improve its GPU budget.
        let candidates = state.idle.iter().enumerate();
        let local = |id: &u64| sampled.is_none() || state.residents[id].adapter_id == sampled;
        for (index, (id, _)) in candidates
            .clone()
            .filter(|(_, (id, _))| local(id))
            .chain(candidates.filter(|(_, (id, _))| !local(id)))
        {
            let resident = state.residents[id];
            if !request.priority.can_evict_idle(resident.priority) {
                continue;
            }
            oldest.get_or_insert(index);
            let same_adapter = resident.adapter_id == sampled;
            usage = usage.without_idle(resident, same_adapter);
            if same_adapter && let Some(b) = &mut budget {
                b.free = b.free.saturating_add(resident.allocation.vram).min(b.total);
            }
            if let Ok(projected) = self.plan(request, usage, budget, limit)
                && Some(projected.n_gpu_layers) > current_layers
            {
                return oldest;
            }
        }
        None
    }
}

/// Share a single instance (or its clones) between all local loaders for an adapter.
#[derive(Clone)]
pub struct LocalResourceScheduler(Arc<Scheduler>);

impl LocalResourceScheduler {
    pub fn new(probe: impl VramProbe + 'static, ram_limit: u64, physical_cores: usize) -> Self {
        Self(Arc::new(Scheduler {
            state: Mutex::default(),
            probe: Box::new(probe),
            ram_limit,
            workers: physical_cores.saturating_sub(2).max(1),
            shared_vad_core: physical_cores < 2,
        }))
    }

    pub fn for_adapter(adapter_index: u32, ram_limit: u64) -> Self {
        Self::new(
            PlatformVramProbe::new(adapter_index),
            ram_limit,
            num_cpus::get_physical(),
        )
    }

    pub fn try_snapshot(&self) -> Option<ResourceLedgerSnapshot> {
        let state = self.0.state.try_lock().ok()?;
        let usage = state.usage(None);
        Some(ResourceLedgerSnapshot {
            reserved_vram_bytes: usage.vram,
            pending_vram_bytes: usage.pending,
            reserved_ram_bytes: usage.ram,
            reserved_threads: usage.threads,
            active_residents: state.residents.len() - state.idle.len(),
            idle_residents: state.idle.len(),
        })
    }

    /// Reserve before allocating. Failed loads release their reservation on drop.
    pub fn admit(&self, request: Request) -> Result<ResidentLease, Error> {
        let settings = crate::LocalComputeSettings {
            max_vram_fraction: 1.0,
            ..Default::default()
        };
        self.admit_with_limits(request, self.0.probe.as_ref(), &settings)
    }

    /// Apply the current user's limits and sample the selected adapter on every
    /// admission without replacing the shared ledger or invalidating older leases.
    pub fn admit_with_limits(
        &self,
        request: Request,
        probe: &dyn VramProbe,
        settings: &crate::LocalComputeSettings,
    ) -> Result<ResidentLease, Error> {
        let vad = request.priority == Priority::P0PinnedVad;
        if (vad && (request.gpu != GpuPolicy::CpuOnly || request.threads.total() != 0))
            || (!vad && request.threads.total() == 0)
            || (request.layers > 0 && request.bytes_per_layer == 0)
            || (request.layers == 0 && request.gpu == GpuPolicy::RequireFullOffload)
        {
            return Err(Error::InvalidConfiguration);
        }
        loop {
            let mut state = self.0.state.lock().unwrap();
            let budget = if request.gpu == GpuPolicy::CpuOnly || request.layers == 0 {
                None
            } else {
                probe.sample()
            };
            let adapter = budget.map(|b| b.adapter_id);
            let usage = state.usage(adapter);
            let limit = budget.map_or(0, |b| {
                let fraction = settings.max_vram_fraction;
                if !(0.0..=1.0).contains(&fraction) {
                    return 0;
                }
                ((b.total as f64 * f64::from(fraction)) as u64).min(
                    settings
                        .vram_budget_mib
                        .map_or(u64::MAX, |mib| mib.saturating_mul(crate::MIB)),
                )
            });
            let plan = self.0.plan(request, usage, budget, limit);
            if let Some(index) =
                self.0
                    .eviction_candidate(&state, request, usage, budget, limit, plan.ok())
            {
                let (id, payload) = state.idle.remove(index).unwrap();
                drop(state);
                self.unload(id, payload);
                continue;
            }
            let allocation = plan?;
            let id = state.next_id;
            state.next_id = id.checked_add(1).ok_or(Error::LocalResourceBusy)?;
            state.residents.insert(
                id,
                Resident {
                    adapter_id: adapter.filter(|_| allocation.vram > 0),
                    allocation,
                    priority: request.priority,
                    pending: true,
                    unified: budget.is_some_and(|b| b.kind == MemoryKind::Unified),
                },
            );
            return Ok(ResidentLease {
                scheduler: self.clone(),
                id: Some(id),
                allocation,
            });
        }
    }

    fn unload(&self, id: u64, payload: Box<dyn Any + Send>) {
        // Destructors can call back into the scheduler. Keep the reservation
        // charged while they run, without holding the scheduler mutex.
        drop(payload);
        self.0.state.lock().unwrap().residents.remove(&id);
    }
}

#[must_use = "keep the lease alive until the model and its pools are dropped"]
pub struct ResidentLease {
    scheduler: LocalResourceScheduler,
    id: Option<u64>,
    allocation: Allocation,
}

impl ResidentLease {
    pub fn allocation(&self) -> Allocation {
        self.allocation
    }

    /// Call only after all reserved GPU bytes are reflected in live telemetry.
    /// Without this signal admission conservatively continues to count pending bytes.
    pub fn mark_loaded(&mut self) {
        self.scheduler
            .0
            .state
            .lock()
            .unwrap()
            .residents
            .get_mut(&self.id.unwrap())
            .unwrap()
            .pending = false;
    }

    /// Transfer the fully loaded model (including its scoped pools) into the
    /// scheduler so eviction actually unloads it. Parking refreshes LRU order.
    pub fn park<T: Send + 'static>(mut self, model: T) -> IdleResident<T> {
        self.mark_loaded();
        let id = self.id.take().unwrap();
        self.scheduler
            .0
            .state
            .lock()
            .unwrap()
            .idle
            .push_back((id, Box::new(model)));
        IdleResident {
            scheduler: self.scheduler.clone(),
            id,
            model: PhantomData,
        }
    }
}

impl Drop for ResidentLease {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.scheduler.0.state.lock().unwrap().residents.remove(&id);
        }
    }
}

#[must_use = "dropping an idle resident unloads its model"]
pub struct IdleResident<T> {
    scheduler: LocalResourceScheduler,
    id: u64,
    model: PhantomData<T>,
}

impl<T> IdleResident<T> {
    /// Drop this resident before releasing its reservation. Another thread may
    /// already own teardown; its reservation stays charged until drop finishes.
    pub fn unload(&self) -> Result<bool, Error> {
        let mut state = self.scheduler.0.state.lock().unwrap();
        if let Some(index) = state.idle.iter().position(|(id, _)| *id == self.id) {
            let (id, model) = state.idle.remove(index).unwrap();
            drop(state);
            self.scheduler.unload(id, model);
            Ok(true)
        } else if state.residents.contains_key(&self.id) {
            Err(Error::LocalResourceBusy)
        } else {
            Ok(false)
        }
    }
}

impl<T: Send + 'static> IdleResident<T> {
    /// Returns None if a higher-priority admission has claimed the model for eviction.
    pub fn resume(self) -> Option<(T, ResidentLease)> {
        self.resume_or_return().ok()
    }

    /// On concurrent eviction return the original handle so the cache can
    /// distinguish teardown in progress from a released reservation.
    pub fn resume_or_return(self) -> Result<(T, ResidentLease), Self> {
        let mut state = self.scheduler.0.state.lock().unwrap();
        let Some(index) = state.idle.iter().position(|(id, _)| *id == self.id) else {
            drop(state);
            return Err(self);
        };
        let (_, payload) = state.idle.remove(index).unwrap();
        let allocation = state.residents[&self.id].allocation;
        Ok((
            *payload.downcast::<T>().expect("parked type"),
            ResidentLease {
                scheduler: self.scheduler.clone(),
                id: Some(self.id),
                allocation,
            },
        ))
    }
}

impl<T> Drop for IdleResident<T> {
    fn drop(&mut self) {
        let _ = self.unload();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_is_unknown_while_admission_holds_the_lock() {
        struct NoGpu;
        impl VramProbe for NoGpu {
            fn sample(&self) -> Option<VramBudget> {
                None
            }
        }
        let scheduler = LocalResourceScheduler::new(NoGpu, 1024, 4);
        let guard = scheduler.0.state.lock().unwrap();
        assert_eq!(scheduler.try_snapshot(), None);
        drop(guard);
        assert_eq!(scheduler.try_snapshot().unwrap().reserved_threads, 0);
    }
}

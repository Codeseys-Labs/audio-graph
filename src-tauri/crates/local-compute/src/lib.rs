//! Local inference memory and CPU admission.

mod budget;
mod probe;
mod scheduler;

pub use budget::{MIB, MemoryKind, VramBudget, VramProbe};
pub use probe::PlatformVramProbe;
pub use scheduler::{
    Allocation, GpuPolicy, IdleResident, LocalResourceScheduler, Priority, Request, ResidentLease,
    ThreadPartition,
};

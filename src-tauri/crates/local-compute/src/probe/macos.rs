use crate::{MemoryKind, VramBudget};

pub(super) struct Device(metal::Device);

impl Device {
    pub fn open(index: u32) -> Option<Self> {
        metal::Device::all()
            .into_iter()
            .nth(index as usize)
            .map(Self)
    }

    pub fn sample(&self) -> Option<VramBudget> {
        let working_set = self.0.recommended_max_working_set_size();
        let (kind, total) = if self.0.has_unified_memory() {
            let mut bytes = 0u64;
            let mut len = size_of_val(&bytes);
            // SAFETY: hw.memsize writes one u64; both out parameters are valid.
            let result = unsafe {
                libc::sysctlbyname(
                    c"hw.memsize".as_ptr(),
                    (&raw mut bytes).cast(),
                    &mut len,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if result != 0 || len != size_of_val(&bytes) {
                return None;
            }
            (MemoryKind::Unified, bytes)
        } else {
            (MemoryKind::Discrete, working_set)
        };
        Some(VramBudget {
            kind,
            total,
            free: working_set.saturating_sub(self.0.current_allocated_size()),
        })
    }
}

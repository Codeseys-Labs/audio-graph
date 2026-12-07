use crate::{MemoryKind, VramBudget};

unsafe extern "C" {
    static vm_kernel_page_size: libc::vm_size_t;
    fn mach_port_deallocate(
        task: libc::mach_port_t,
        name: libc::mach_port_t,
    ) -> libc::kern_return_t;
}

pub(super) struct Device {
    metal: metal::Device,
    host_port: libc::mach_port_t,
    page_size: u64,
}

impl Device {
    pub fn open(index: u32, id: Option<&str>) -> Option<Self> {
        let metal = metal::Device::all().into_iter().nth(index as usize)?;
        if id.is_some_and(|id| id != format!("{:016x}", metal.registry_id())) {
            return None;
        }
        // SAFETY: vm_kernel_page_size is initialized by libSystem before main and matches
        // the kernel page unit used by host_statistics64 even under Rosetta translation.
        let page_size = u64::try_from(unsafe { vm_kernel_page_size }).ok()?;
        if page_size == 0 {
            return None;
        }
        // SAFETY: mach_host_self returns an owned send right to the host port; released in Drop.
        #[allow(deprecated)]
        let host_port = unsafe { libc::mach_host_self() };
        if host_port == 0 {
            return None;
        }
        Some(Self {
            metal,
            host_port,
            page_size,
        })
    }

    pub fn sample(&self) -> Option<VramBudget> {
        let working_set = self.metal.recommended_max_working_set_size();
        let metal_free = working_set.saturating_sub(self.metal.current_allocated_size());
        if self.metal.has_unified_memory() {
            let mut total = 0u64;
            let mut len = size_of_val(&total);
            // SAFETY: hw.memsize writes one u64; both out parameters are valid.
            let result = unsafe {
                libc::sysctlbyname(
                    c"hw.memsize".as_ptr(),
                    (&raw mut total).cast(),
                    &mut len,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if result != 0 || len != size_of_val(&total) {
                return None;
            }
            let system_free = self.unified_system_free(total)?;
            Some(VramBudget {
                adapter_id: self.metal.registry_id().into(),
                kind: MemoryKind::Unified,
                total,
                free: system_free.min(metal_free),
            })
        } else {
            Some(VramBudget {
                adapter_id: self.metal.registry_id().into(),
                kind: MemoryKind::Discrete,
                total: working_set,
                free: metal_free,
            })
        }
    }

    /// Free + reclaimable unified memory, excluding app anonymous memory
    /// (internal minus purgeable), wired kernel/GPU pages, and compressor pages.
    fn unified_system_free(&self, total: u64) -> Option<u64> {
        let mut count = libc::HOST_VM_INFO64_COUNT;
        // SAFETY: vm_statistics64 is a plain C integer struct; zeroing initializes all fields.
        let mut stat: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
        // SAFETY: stat has HOST_VM_INFO64_COUNT integer_t slots; host_port is valid for &self.
        let kr = unsafe {
            libc::host_statistics64(
                self.host_port,
                libc::HOST_VM_INFO64,
                (&raw mut stat).cast(),
                &mut count,
            )
        };
        if kr != libc::KERN_SUCCESS {
            return None;
        }
        let used_pages = u64::from(stat.internal_page_count)
            .saturating_sub(u64::from(stat.purgeable_count))
            .saturating_add(u64::from(stat.wire_count))
            .saturating_add(u64::from(stat.compressor_page_count));
        let used_bytes = used_pages.saturating_mul(self.page_size);
        Some(total.saturating_sub(used_bytes))
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: host_port is an owned non-null send right from mach_host_self().
        #[allow(deprecated)]
        unsafe {
            let _ = mach_port_deallocate(libc::mach_task_self(), self.host_port);
        }
    }
}

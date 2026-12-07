use super::{GpuAdapterInfo, HardwareInventory};
use std::ffi::CStr;

fn sysctl(name: &CStr, bytes: &mut [u8]) -> Option<usize> {
    let mut len = bytes.len();
    // Read-only query into the supplied bounded buffer. Use the returned length
    // since sysctl values may be integers or NUL-terminated build identifiers.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && len <= bytes.len()).then_some(len)
}

fn integer(name: &CStr) -> Option<u32> {
    let mut bytes = [0; 4];
    (sysctl(name, &mut bytes)? == bytes.len()).then(|| u32::from_ne_bytes(bytes))
}

pub(super) fn scan() -> (String, Vec<GpuAdapterInfo>) {
    let mut bytes = [0; 256];
    let build = sysctl(c"kern.osversion", &mut bytes)
        .and_then(|n| CStr::from_bytes_until_nul(&bytes[..n]).ok()?.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let adapters = metal::Device::all()
        .iter()
        .enumerate()
        .map(|(i, d)| GpuAdapterInfo {
            id: format!("{:016x}", d.registry_id()),
            name: d.name().into(),
            platform_index: i as u32,
            recommended_working_set_bytes: Some(d.recommended_max_working_set_size()),
            unified_memory: Some(d.has_unified_memory()),
            // Metal drivers ship with the OS.
            driver_version: Some(build.clone()),
            ..Default::default()
        })
        .collect();
    (build, adapters)
}

pub(super) fn inspect(mut inventory: HardwareInventory) -> HardwareInventory {
    inventory.cpu.performance_cores = integer(c"hw.perflevel0.physicalcpu");
    inventory.cpu.efficiency_cores = integer(c"hw.perflevel1.physicalcpu");
    inventory.drivers.metal_available = !inventory.adapters.is_empty();
    inventory.drivers.coreml_ane_available = integer(c"hw.optional.arm64") == Some(1)
        && inventory
            .adapters
            .iter()
            .any(|d| d.unified_memory == Some(true));
    inventory
}

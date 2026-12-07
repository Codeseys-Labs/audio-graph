use super::{GpuAdapterInfo, HardwareInventory, pc};
use windows::{
    Wdk::System::SystemServices::RtlGetVersion,
    Win32::{Graphics::Dxgi::*, System::SystemInformation::OSVERSIONINFOW},
    core::Interface,
};

pub(crate) fn luid(desc: &DXGI_ADAPTER_DESC1) -> String {
    format!(
        "{:08x}{:08x}",
        desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart
    )
}

pub(super) fn scan() -> (String, Vec<GpuAdapterInfo>) {
    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // All COM interfaces are scoped to this call; never retain a stale DXGI factory.
    unsafe {
        let build = if RtlGetVersion(&mut version).is_ok() {
            version.dwBuildNumber.to_string()
        } else {
            String::new()
        };
        let mut adapters = Vec::new();
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            for index in 0.. {
                let Ok(adapter) = factory.EnumAdapters1(index) else {
                    break;
                };
                let Ok(desc) = adapter.GetDesc1() else {
                    continue;
                };
                if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                    continue;
                }
                let name_len = desc
                    .Description
                    .iter()
                    .position(|&ch| ch == 0)
                    .unwrap_or(desc.Description.len());
                adapters.push(GpuAdapterInfo {
                    id: luid(&desc),
                    platform_index: index,
                    name: String::from_utf16_lossy(&desc.Description[..name_len]),
                    vendor_id: Some(desc.VendorId),
                    device_id: Some(desc.DeviceId),
                    dedicated_vram_bytes: Some(desc.DedicatedVideoMemory as u64),
                    shared_memory_bytes: Some(desc.SharedSystemMemory as u64),
                    driver_version: adapter.CheckInterfaceSupport(&IDXGIDevice::IID).ok().map(
                        |v| {
                            format!(
                                "{}.{}.{}.{}",
                                (v >> 48) as u16,
                                (v >> 32) as u16,
                                (v >> 16) as u16,
                                v as u16
                            )
                        },
                    ),
                    ..Default::default()
                });
            }
        }
        (build, adapters)
    }
}

pub(super) fn inspect(mut inventory: HardwareInventory) -> HardwareInventory {
    pc::inspect(&mut inventory);
    let has_dml = pc::directml_present();
    // Revalidate the LUID if devices changed between identity scan and inspect.
    unsafe {
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            for gpu in &mut inventory.adapters {
                let Ok(adapter) = factory.EnumAdapters1(gpu.platform_index) else {
                    continue;
                };
                if adapter.GetDesc1().is_ok_and(|d| luid(&d) == gpu.id) {
                    gpu.unified_memory = crate::probe::windows::unified_memory(&adapter);
                    gpu.directml_available = has_dml && gpu.unified_memory.is_some();
                }
            }
        }
    }
    inventory.drivers.directml_available = inventory.adapters.iter().any(|a| a.directml_available);
    inventory.drivers.winml_available = inventory
        .cache_key
        .os_build
        .parse::<u32>()
        .is_ok_and(|n| n >= 26100);
    inventory
}

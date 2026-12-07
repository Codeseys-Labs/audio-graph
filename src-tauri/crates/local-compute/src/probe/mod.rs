use crate::{VramBudget, VramProbe};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
use windows as platform;

/// Binds once to a specific adapter. Its budget is sampled anew for each GPU
/// admission. An unsupported adapter, driver or platform permits CPU spill.
pub struct PlatformVramProbe {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    device: Option<platform::Device>,
}

impl PlatformVramProbe {
    /// Adapter ordinal in DXGI / Vulkan / Metal device enumeration order.
    /// Select the same physical device in the inference backend.
    pub fn new(adapter_index: u32) -> Self {
        Self::open(adapter_index, None)
    }

    /// Verify physical identity before attributing a live reading to an inventory adapter.
    pub fn for_inventory_adapter(adapter: &crate::GpuAdapterInfo) -> Self {
        Self::open(adapter.platform_index, Some(&adapter.id))
    }

    fn open(adapter_index: u32, id: Option<&str>) -> Self {
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        let _ = (adapter_index, id);
        Self {
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            device: platform::Device::open(adapter_index, id),
        }
    }
}

impl Default for PlatformVramProbe {
    fn default() -> Self {
        Self::new(0)
    }
}

impl VramProbe for PlatformVramProbe {
    fn sample(&self) -> Option<VramBudget> {
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        return self.device.as_ref()?.sample();
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        None
    }
}

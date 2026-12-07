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
mod windows;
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
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        let _ = adapter_index;
        Self {
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            device: platform::Device::open(adapter_index),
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

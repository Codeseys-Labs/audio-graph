use crate::{MemoryKind, VramBudget};
use windows::Win32::Graphics::{Direct3D::D3D_FEATURE_LEVEL_11_0, Direct3D12::*, Dxgi::*};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::core::Interface;

pub(super) struct Device {
    adapter: IDXGIAdapter3,
    id: u64,
    kind: MemoryKind,
    total: u64,
}

pub(crate) fn unified_memory(adapter: &IDXGIAdapter1) -> Option<bool> {
    // The architecture query describes node zero of this specific D3D12 device.
    unsafe {
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_11_0, &mut device).ok()?;
        let mut arch = D3D12_FEATURE_DATA_ARCHITECTURE::default();
        device?
            .CheckFeatureSupport(
                D3D12_FEATURE_ARCHITECTURE,
                (&raw mut arch).cast(),
                size_of_val(&arch) as u32,
            )
            .ok()?;
        Some(arch.UMA.as_bool())
    }
}

impl Device {
    pub fn open(index: u32, id: Option<&str>) -> Option<Self> {
        // SAFETY: COM wrappers own the returned interfaces. All output buffers
        // live across the call; CheckFeatureSupport takes the exact struct size.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
            let adapter = factory.EnumAdapters1(index).ok()?;
            let desc = adapter.GetDesc1().ok()?;
            if id.is_some_and(|id| id != crate::hardware::luid(&desc)) {
                return None;
            }
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                return None;
            }
            let (kind, total) = if unified_memory(&adapter)? {
                let mut memory = MEMORYSTATUSEX {
                    dwLength: size_of::<MEMORYSTATUSEX>() as u32,
                    ..Default::default()
                };
                GlobalMemoryStatusEx(&mut memory).ok()?;
                (MemoryKind::Unified, memory.ullTotalPhys)
            } else {
                (MemoryKind::Discrete, desc.DedicatedVideoMemory as u64)
            };
            Some(Self {
                adapter: adapter.cast().ok()?,
                id: (u64::from(desc.AdapterLuid.HighPart as u32) << 32)
                    | u64::from(desc.AdapterLuid.LowPart),
                kind,
                total,
            })
        }
    }

    pub fn sample(&self) -> Option<VramBudget> {
        let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: node zero and the local segment select the adapter we bound.
        unsafe {
            self.adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info)
        }
        .ok()?;
        Some(VramBudget {
            adapter_id: self.id.into(),
            kind: self.kind,
            total: self.total,
            free: info.Budget.saturating_sub(info.CurrentUsage),
        })
    }
}

use super::{GpuAdapterInfo, HardwareInventory, pc};
use std::{fs, path::Path};

fn read(path: impl AsRef<Path>) -> Option<String> {
    Some(fs::read_to_string(path).ok()?.trim().to_owned())
}

fn hex(path: &Path) -> Option<u32> {
    u32::from_str_radix(read(path)?.trim_start_matches("0x"), 16).ok()
}

fn scan_cards(root: &Path) -> Vec<GpuAdapterInfo> {
    let mut adapters = Vec::new();
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let file_name = entry.file_name();
        let Some(index) = file_name
            .to_str()
            .and_then(|s| s.strip_prefix("card")?.parse::<u32>().ok())
        else {
            continue;
        };
        let device = entry.path().join("device");
        if hex(&device.join("class")).is_some_and(|c| c >> 16 != 3) {
            continue;
        }
        let (Some(vendor), Some(chip)) = (hex(&device.join("vendor")), hex(&device.join("device")))
        else {
            continue;
        };
        let Ok(canonical) = fs::canonicalize(&device) else {
            continue;
        };
        let Some(id) = canonical.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let driver = fs::read_link(device.join("driver"))
            .ok()
            .and_then(|p| p.file_name()?.to_str().map(str::to_owned));
        let version = read(device.join("driver/module/version"))
            .or_else(|| read(device.join("driver/module/srcversion")));
        adapters.push(GpuAdapterInfo {
            id: id.to_owned(),
            name: format!(
                "{} {vendor:04x}:{chip:04x}",
                driver.as_deref().unwrap_or("GPU")
            ),
            platform_index: index,
            vendor_id: Some(vendor),
            device_id: Some(chip),
            dedicated_vram_bytes: read(device.join("mem_info_vram_total"))
                .and_then(|v| v.parse().ok()),
            used_vram_bytes: read(device.join("mem_info_vram_used")).and_then(|v| v.parse().ok()),
            driver_version: driver.map(|d| {
                format!("{d} {}", version.unwrap_or_default())
                    .trim_end()
                    .to_owned()
            }),
            ..Default::default()
        });
    }
    adapters.sort_by_key(|a| a.platform_index);
    adapters
}

pub(super) fn scan() -> (String, Vec<GpuAdapterInfo>) {
    (
        read("/proc/sys/kernel/osrelease").unwrap_or_default(),
        scan_cards(Path::new("/sys/class/drm")),
    )
}

pub(super) fn inspect(mut inventory: HardwareInventory) -> HardwareInventory {
    pc::inspect(&mut inventory);
    inventory
}

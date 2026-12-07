use super::{GpuAdapterInfo, HardwareInventory};
use ash::{Entry, vk};
use libloading::Library;
use std::ffi::{CStr, c_char};

#[cfg(windows)]
fn library(name: &str) -> Option<Library> {
    use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library as WinLibrary};
    // Driver DLLs are system components. Never search the working directory.
    unsafe {
        WinLibrary::load_with_flags(name, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .ok()
            .map(Into::into)
    }
}

#[cfg(target_os = "linux")]
fn library(name: &str) -> Option<Library> {
    // Fixed system SONAME, resolved by the dynamic loader.
    unsafe { Library::new(name).ok() }
}

#[cfg(windows)]
pub(super) fn directml_present() -> bool {
    library("DirectML.dll").is_some_and(|lib| unsafe {
        lib.get::<unsafe extern "system" fn()>(b"DMLCreateDevice\0")
            .is_ok()
    })
}

#[cfg(windows)]
fn nvml() -> Option<Library> {
    use libloading::os::windows::{
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, Library as WinLibrary,
    };
    library("nvml.dll").or_else(|| {
        // Standard (non-DCH) NVIDIA installations put NVML under Program Files.
        let root = windows_registry::LOCAL_MACHINE
            .open(r"SOFTWARE\Microsoft\Windows\CurrentVersion")
            .ok()?
            .get_string("ProgramFilesDir")
            .ok()?;
        let path = std::path::Path::new(&root).join(r"NVIDIA Corporation\NVSMI\nvml.dll");
        unsafe {
            WinLibrary::load_with_flags(
                path,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
            .ok()
            .map(Into::into)
        }
    })
}

fn nvidia_driver() -> Option<String> {
    #[cfg(windows)]
    let lib = nvml()?;
    #[cfg(target_os = "linux")]
    let lib = library("libnvidia-ml.so.1")?;
    // Resolve all symbols before init. Every successful init has one shutdown
    // while its library is still alive, including when the query fails.
    unsafe {
        let init = lib
            .get::<unsafe extern "C" fn() -> i32>(b"nvmlInit_v2\0")
            .ok()?;
        let version = lib
            .get::<unsafe extern "C" fn(*mut c_char, u32) -> i32>(b"nvmlSystemGetDriverVersion\0")
            .ok()?;
        let shutdown = lib
            .get::<unsafe extern "C" fn() -> i32>(b"nvmlShutdown\0")
            .ok()?;
        if init() != 0 {
            return None;
        }
        let mut buffer = [0u8; 96];
        let result = version(buffer.as_mut_ptr().cast(), buffer.len() as u32);
        shutdown();
        (result == 0).then_some(())?;
        Some(
            CStr::from_bytes_until_nul(&buffer)
                .ok()?
                .to_str()
                .ok()?
                .to_owned(),
        )
    }
}

pub(super) fn inspect(inventory: &mut HardwareInventory) {
    mark_vulkan(&mut inventory.adapters);
    inventory.drivers.vulkan_available = inventory.adapters.iter().any(|a| a.vulkan_available);
    if inventory
        .adapters
        .iter()
        .any(|a| a.vendor_id == Some(0x10de))
    {
        inventory.drivers.cuda_driver_version = nvidia_driver();
        inventory.drivers.cuda_runtime_eligible =
            super::cuda_eligible(inventory.drivers.cuda_driver_version.as_deref());
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn pci_id(instance: &ash::Instance, device: vk::PhysicalDevice) -> Option<String> {
    // device belongs to this live instance; query PCI properties only if supported.
    unsafe {
        if !instance
            .enumerate_device_extension_properties(device)
            .ok()?
            .iter()
            .any(|e| CStr::from_ptr(e.extension_name.as_ptr()) == ash::ext::pci_bus_info::NAME)
        {
            return None;
        }
        let mut pci = vk::PhysicalDevicePCIBusInfoPropertiesEXT::default();
        let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut pci);
        instance.get_physical_device_properties2(device, &mut props);
        Some(format!(
            "{:04x}:{:02x}:{:02x}.{:x}",
            pci.pci_domain, pci.pci_bus, pci.pci_device, pci.pci_function
        ))
    }
}

fn mark_vulkan(adapters: &mut [GpuAdapterInfo]) -> Option<()> {
    if adapters.is_empty() {
        return None;
    }
    let lib = library(if cfg!(windows) {
        "vulkan-1.dll"
    } else {
        "libvulkan.so.1"
    })?;
    // No logical device or inference context is created. The loader, instance
    // and all linked output structs live through physical-device enumeration.
    unsafe {
        let get = lib
            .get::<vk::PFN_vkGetInstanceProcAddr>(b"vkGetInstanceProcAddr\0")
            .ok()?;
        let entry = Entry::from_static_fn(ash::StaticFn {
            get_instance_proc_addr: *get,
        });
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
        let instance = entry
            .create_instance(
                &vk::InstanceCreateInfo::default().application_info(&app),
                None,
            )
            .ok()?;
        for device in instance.enumerate_physical_devices().unwrap_or_default() {
            let mut id = vk::PhysicalDeviceIDProperties::default();
            let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
            instance.get_physical_device_properties2(device, &mut props);
            let p = props.properties;
            if !matches!(
                p.device_type,
                vk::PhysicalDeviceType::INTEGRATED_GPU | vk::PhysicalDeviceType::DISCRETE_GPU
            ) {
                continue;
            }
            #[cfg(windows)]
            let stable_id = (id.device_luid_valid == vk::TRUE)
                .then(|| format!("{:016x}", u64::from_le_bytes(id.device_luid)));
            #[cfg(target_os = "linux")]
            let stable_id = pci_id(&instance, device);
            let mut matching = adapters.iter_mut().filter(|a| {
                a.vendor_id == Some(p.vendor_id)
                    && a.device_id == Some(p.device_id)
                    && stable_id.as_ref().is_none_or(|id| id == &a.id)
            });
            if let Some(adapter) = matching.next()
                && matching.next().is_none()
            {
                adapter.vulkan_available = true;
            }
        }
        instance.destroy_instance(None);
    }
    Some(())
}

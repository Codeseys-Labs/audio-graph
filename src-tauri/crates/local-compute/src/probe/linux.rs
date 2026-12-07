use crate::{MemoryKind, VramBudget};
use ash::{Entry, Instance, vk};
use std::ffi::CStr;

pub(super) struct Device {
    // Keep the Vulkan loader alive through instance destruction.
    _loader: Entry,
    instance: Instance,
    adapter: vk::PhysicalDevice,
}

impl Device {
    pub fn open(index: u32, id: Option<&str>) -> Option<Self> {
        // SAFETY: the loader outlives all handles and we request Vulkan 1.1
        // for get_physical_device_memory_properties2. No logical device is needed.
        unsafe {
            let loader = Entry::load().ok()?;
            let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
            let instance = loader
                .create_instance(
                    &vk::InstanceCreateInfo::default().application_info(&app),
                    None,
                )
                .ok()?;
            let mut device = Self {
                _loader: loader,
                instance,
                adapter: vk::PhysicalDevice::null(),
            };
            let devices = device.instance.enumerate_physical_devices().ok()?;
            device.adapter = match id {
                Some(id) => devices.into_iter().find(|&d| {
                    crate::hardware::pci_id(&device.instance, d).as_deref() == Some(id)
                })?,
                None => *devices.get(index as usize)?,
            };
            let extensions = device
                .instance
                .enumerate_device_extension_properties(device.adapter)
                .ok()?;
            extensions
                .iter()
                .any(|ext| {
                    CStr::from_ptr(ext.extension_name.as_ptr()) == ash::ext::memory_budget::NAME
                })
                .then_some(device)
        }
    }

    pub fn sample(&self) -> Option<VramBudget> {
        // SAFETY: the selected adapter belongs to our live instance and
        // advertises VK_EXT_memory_budget. The output chain lives across the call.
        unsafe {
            let mut id = vk::PhysicalDeviceIDProperties::default();
            let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
            self.instance
                .get_physical_device_properties2(self.adapter, &mut properties);
            let props = properties.properties;
            let kind = match props.device_type {
                vk::PhysicalDeviceType::INTEGRATED_GPU => MemoryKind::Unified,
                vk::PhysicalDeviceType::DISCRETE_GPU => MemoryKind::Discrete,
                _ => return None,
            };
            let mut budget = vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
            let mut memory = vk::PhysicalDeviceMemoryProperties2::default().push_next(&mut budget);
            self.instance
                .get_physical_device_memory_properties2(self.adapter, &mut memory);
            // Do not aggregate distinct heaps into a fictitious contiguous budget.
            let (i, heap) = memory
                .memory_properties
                .memory_heaps_as_slice()
                .iter()
                .enumerate()
                .filter(|(_, h)| h.flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL))
                .max_by_key(|(_, h)| h.size)?;
            Some(VramBudget {
                adapter_id: u128::from_be_bytes(id.device_uuid),
                kind,
                total: heap.size,
                free: budget.heap_budget[i].saturating_sub(budget.heap_usage[i]),
            })
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: we own the instance, and created no child devices.
        unsafe { self.instance.destroy_instance(None) }
    }
}

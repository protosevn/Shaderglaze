//! Instance, device and queue.

use std::ffi::{CStr, CString, c_void};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, anyhow, bail};
use ash::{ext, khr, vk};

#[derive(Debug, Clone, Default)]
pub struct ContextOptions {
    /// Part of the name of the GPU to use; the system's first choice if empty or absent.
    pub gpu: Option<String>,
    /// Turn on the Khronos validation layer.
    pub validation: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuInfo {
    pub name: String,
}

struct DebugMessenger {
    functions: ext::debug_utils::Instance,
    messenger: vk::DebugUtilsMessengerEXT,
}

/// What it takes to show frames in a window of our own.
pub(crate) struct PresentFunctions {
    pub surface: khr::surface::Instance,
    pub xcb: Option<khr::xcb_surface::Instance>,
    pub wayland: Option<khr::wayland_surface::Instance>,
    pub swapchain: khr::swapchain::Device,
}

pub struct Context {
    pub(crate) device: ash::Device,
    pub(crate) limits: vk::PhysicalDeviceLimits,
    pub(crate) memory_fd: Option<khr::external_memory_fd::Device>,
    pub(crate) drm_modifier: Option<ext::image_drm_format_modifier::Device>,
    /// Absent if the driver cannot show frames in windows at all.
    pub(crate) present: Option<PresentFunctions>,
    pub(crate) family: u32,
    pub(crate) physical: vk::PhysicalDevice,
    pub(crate) instance: ash::Instance,
    memory: vk::PhysicalDeviceMemoryProperties,
    queue: Mutex<vk::Queue>,
    info: GpuInfo,
    debug: Option<DebugMessenger>,
    validation_errors: Box<AtomicUsize>,
    // Must outlive every handle above.
    _entry: ash::Entry,
}

const VALIDATION_LAYER: &CStr = c"VK_LAYER_KHRONOS_validation";

/// All of these are needed to share images with other processes. Without them
/// the renderer still works, but frames are copied through system memory.
const SHARING_EXTENSIONS: [&CStr; 4] = [
    khr::external_memory_fd::NAME,
    ext::external_memory_dma_buf::NAME,
    ext::image_drm_format_modifier::NAME,
    ext::queue_family_foreign::NAME,
];

/// What helps to draw to a window directly, next to [`khr::swapchain`]. The
/// first one is needed for any of the others.
const SURFACE_EXTENSIONS: [&CStr; 4] = [
    khr::surface::NAME,
    khr::xcb_surface::NAME,
    khr::wayland_surface::NAME,
    // For pictures brighter than white.
    ext::swapchain_colorspace::NAME,
];

fn has_all(available: &[vk::ExtensionProperties], wanted: &[&CStr]) -> bool {
    wanted.iter().all(|wanted| {
        available
            .iter()
            .any(|e| e.extension_name_as_c_str() == Ok(*wanted))
    })
}

impl Context {
    pub fn new(options: &ContextOptions) -> Result<Arc<Self>> {
        // SAFETY: loading the system Vulkan loader has no preconditions beyond
        // it being a genuine loader.
        let entry = unsafe { ash::Entry::load() }.context("Vulkan is not installed")?;
        let validation = options.validation && has_validation_layer(&entry);
        if options.validation && !validation {
            tracing::warn!("the Vulkan validation layer is not installed");
        }

        let app = vk::ApplicationInfo::default()
            .application_name(c"Shaderglaze")
            .api_version(vk::API_VERSION_1_3);
        let layers: Vec<_> = validation
            .then_some(VALIDATION_LAYER.as_ptr())
            .into_iter()
            .collect();
        // SAFETY: no preconditions.
        let available = unsafe { entry.enumerate_instance_extension_properties(None) }?;
        let surfaces: Vec<_> = SURFACE_EXTENSIONS
            .into_iter()
            .filter(|name| has_all(&available, &[SURFACE_EXTENSIONS[0], name]))
            .collect();
        let extensions: Vec<_> = validation
            .then_some(ext::debug_utils::NAME)
            .into_iter()
            .chain(surfaces.iter().copied())
            .map(CStr::as_ptr)
            .collect();
        let info = vk::InstanceCreateInfo::default()
            .application_info(&app)
            .enabled_layer_names(&layers)
            .enabled_extension_names(&extensions);
        // SAFETY: every pointer in `info` outlives the call.
        let instance = unsafe { entry.create_instance(&info, None) }
            .context("could not create a Vulkan instance")?;

        match Self::with_instance(entry, instance.clone(), options, validation, &surfaces) {
            Ok(context) => Ok(Arc::new(context)),
            Err(error) => {
                // SAFETY: nothing created from the instance survived the failure.
                unsafe { instance.destroy_instance(None) };
                Err(error)
            }
        }
    }

    fn with_instance(
        entry: ash::Entry,
        instance: ash::Instance,
        options: &ContextOptions,
        validation: bool,
        surfaces: &[&CStr],
    ) -> Result<Self> {
        let (physical, info) = pick_gpu(&instance, options.gpu.as_deref())?;
        // SAFETY: `physical` belongs to `instance` throughout this function.
        let (properties, memory, families, available) = unsafe {
            (
                instance.get_physical_device_properties(physical),
                instance.get_physical_device_memory_properties(physical),
                instance.get_physical_device_queue_family_properties(physical),
                instance.enumerate_device_extension_properties(physical)?,
            )
        };
        let family = families
            .iter()
            .position(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .ok_or_else(|| anyhow!("{} has no graphics queue", info.name))?
            as u32;

        let can_share = has_all(&available, &SHARING_EXTENSIONS);
        let can_present = !surfaces.is_empty() && has_all(&available, &[khr::swapchain::NAME]);
        let extensions: Vec<_> = SHARING_EXTENSIONS
            .into_iter()
            .filter(|_| can_share)
            .chain(can_present.then_some(khr::swapchain::NAME))
            .map(CStr::as_ptr)
            .collect();

        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&[1.0])];
        let mut features = vk::PhysicalDeviceVulkan13Features::default()
            .dynamic_rendering(true)
            .synchronization2(true);
        let device_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_extension_names(&extensions)
            .push_next(&mut features);
        // SAFETY: the features were checked by `pick_gpu`, the extensions above.
        let device = unsafe { instance.create_device(physical, &device_info, None) }
            .with_context(|| format!("could not open {}", info.name))?;
        // SAFETY: one queue of this family was requested.
        let queue = unsafe { device.get_device_queue(family, 0) };

        let validation_errors = Box::new(AtomicUsize::new(0));
        let debug = validation
            .then(|| DebugMessenger::new(&entry, &instance, &validation_errors))
            .transpose()?;

        tracing::info!(gpu = info.name, can_share, "Vulkan ready");
        Ok(Self {
            memory_fd: can_share.then(|| khr::external_memory_fd::Device::new(&instance, &device)),
            drm_modifier: can_share
                .then(|| ext::image_drm_format_modifier::Device::new(&instance, &device)),
            present: can_present.then(|| PresentFunctions {
                surface: khr::surface::Instance::new(&entry, &instance),
                xcb: surfaces
                    .contains(&khr::xcb_surface::NAME)
                    .then(|| khr::xcb_surface::Instance::new(&entry, &instance)),
                wayland: surfaces
                    .contains(&khr::wayland_surface::NAME)
                    .then(|| khr::wayland_surface::Instance::new(&entry, &instance)),
                swapchain: khr::swapchain::Device::new(&instance, &device),
            }),
            device,
            limits: properties.limits,
            family,
            physical,
            memory,
            queue: Mutex::new(queue),
            info,
            debug,
            validation_errors,
            instance,
            _entry: entry,
        })
    }

    /// Names of all usable GPUs, the default first.
    pub fn available_gpus() -> Result<Vec<GpuInfo>> {
        // SAFETY: as in `new`.
        let entry = unsafe { ash::Entry::load() }.context("Vulkan is not installed")?;
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let info = vk::InstanceCreateInfo::default().application_info(&app);
        // SAFETY: `info` is valid, and the instance is destroyed right after its
        // only use.
        unsafe {
            let instance = entry.create_instance(&info, None)?;
            let gpus = usable_gpus(&instance);
            instance.destroy_instance(None);
            Ok(gpus?.into_iter().map(|(_, info)| info).collect())
        }
    }

    pub fn gpu(&self) -> &GpuInfo {
        &self.info
    }

    /// Whether images can be passed to and from other processes as dmabufs.
    pub fn can_share_images(&self) -> bool {
        self.memory_fd.is_some()
    }

    pub fn max_image_size(&self) -> u32 {
        self.limits.max_image_dimension2_d
    }

    /// Errors reported by the validation layer so far.
    pub fn validation_errors(&self) -> usize {
        self.validation_errors.load(Ordering::Relaxed)
    }

    pub(crate) fn memory_type(&self, bits: u32, flags: vk::MemoryPropertyFlags) -> Option<u32> {
        self.memory
            .memory_types_as_slice()
            .iter()
            .enumerate()
            .find(|(i, t)| bits & (1 << i) != 0 && t.property_flags.contains(flags))
            .map(|(i, _)| i as u32)
    }

    /// `between` is a semaphore to wait for and one to signal.
    pub(crate) fn submit(
        &self,
        commands: vk::CommandBuffer,
        between: Option<(vk::Semaphore, vk::Semaphore)>,
        fence: vk::Fence,
    ) -> Result<()> {
        let buffers = [vk::CommandBufferSubmitInfo::default().command_buffer(commands)];
        let info = |semaphore| {
            vk::SemaphoreSubmitInfo::default()
                .semaphore(semaphore)
                .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
        };
        let wait: Vec<_> = between.iter().map(|&(wait, _)| info(wait)).collect();
        let signal: Vec<_> = between.iter().map(|&(_, signal)| info(signal)).collect();
        let submit = [vk::SubmitInfo2::default()
            .command_buffer_infos(&buffers)
            .wait_semaphore_infos(&wait)
            .signal_semaphore_infos(&signal)];
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the queue is externally synchronised by the lock.
        unsafe { self.device.queue_submit2(*queue, &submit, fence) }
            .context("GPU submission failed")
    }

    /// Shows a swapchain image once `drawn` is signalled. Returns whether the
    /// swapchain should be replaced.
    pub(crate) fn present(
        &self,
        swapchain: vk::SwapchainKHR,
        index: u32,
        drawn: vk::Semaphore,
    ) -> Result<bool, vk::Result> {
        let Some(present) = &self.present else {
            return Err(vk::Result::ERROR_EXTENSION_NOT_PRESENT);
        };
        let (swapchains, indices, wait) = ([swapchain], [index], [drawn]);
        let info = vk::PresentInfoKHR::default()
            .swapchains(&swapchains)
            .image_indices(&indices)
            .wait_semaphores(&wait);
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the queue is externally synchronised by the lock.
        unsafe { present.swapchain.queue_present(*queue, &info) }
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: every object made from the device holds an `Arc<Context>`, so
        // none are left by now.
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
            if let Some(debug) = &self.debug {
                debug
                    .functions
                    .destroy_debug_utils_messenger(debug.messenger, None);
            }
            self.instance.destroy_instance(None);
        }
    }
}

fn has_validation_layer(entry: &ash::Entry) -> bool {
    // SAFETY: no preconditions.
    unsafe { entry.enumerate_instance_layer_properties() }.is_ok_and(|layers| {
        layers
            .iter()
            .any(|l| l.layer_name_as_c_str() == Ok(VALIDATION_LAYER))
    })
}

fn usable_gpus(instance: &ash::Instance) -> Result<Vec<(vk::PhysicalDevice, GpuInfo)>> {
    // SAFETY: the instance is alive for the duration of the call.
    let devices = unsafe { instance.enumerate_physical_devices() }?;
    let mut gpus = Vec::new();
    for device in devices {
        let mut v13 = vk::PhysicalDeviceVulkan13Features::default();
        let mut features = vk::PhysicalDeviceFeatures2::default().push_next(&mut v13);
        // SAFETY: `device` came from this instance.
        let properties = unsafe { instance.get_physical_device_properties(device) };
        if properties.api_version < vk::API_VERSION_1_3 {
            continue;
        }
        // SAFETY: the 1.3 structure may be chained because the device is 1.3.
        unsafe { instance.get_physical_device_features2(device, &mut features) };
        if v13.dynamic_rendering == vk::FALSE || v13.synchronization2 == vk::FALSE {
            continue;
        }
        let name = properties
            .device_name_as_c_str()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        gpus.push((device, GpuInfo { name }));
    }
    Ok(gpus)
}

fn pick_gpu(
    instance: &ash::Instance,
    wanted: Option<&str>,
) -> Result<(vk::PhysicalDevice, GpuInfo)> {
    let mut gpus = usable_gpus(instance)?;
    if gpus.is_empty() {
        bail!("no GPU here supports Vulkan 1.3");
    }
    let index = wanted
        .filter(|w| !w.is_empty())
        .and_then(|wanted| {
            let wanted = wanted.to_lowercase();
            let found = gpus
                .iter()
                .position(|(_, info)| info.name.to_lowercase().contains(&wanted));
            if found.is_none() {
                tracing::warn!("GPU {wanted:?} not found, using the default");
            }
            found
        })
        .unwrap_or(0);
    Ok(gpus.swap_remove(index))
}

impl DebugMessenger {
    fn new(entry: &ash::Entry, instance: &ash::Instance, errors: &AtomicUsize) -> Result<Self> {
        let functions = ext::debug_utils::Instance::new(entry, instance);
        let info = vk::DebugUtilsMessengerCreateInfoEXT::default()
            .message_severity(
                vk::DebugUtilsMessageSeverityFlagsEXT::ERROR
                    | vk::DebugUtilsMessageSeverityFlagsEXT::WARNING,
            )
            .message_type(
                vk::DebugUtilsMessageTypeFlagsEXT::VALIDATION
                    | vk::DebugUtilsMessageTypeFlagsEXT::GENERAL,
            )
            .pfn_user_callback(Some(on_message))
            .user_data(std::ptr::from_ref(errors).cast_mut().cast());
        // SAFETY: the counter is boxed in the context, which destroys the
        // messenger before freeing it.
        let messenger = unsafe { functions.create_debug_utils_messenger(&info, None) }?;
        Ok(Self {
            functions,
            messenger,
        })
    }
}

unsafe extern "system" fn on_message(
    severity: vk::DebugUtilsMessageSeverityFlagsEXT,
    _kind: vk::DebugUtilsMessageTypeFlagsEXT,
    data: *const vk::DebugUtilsMessengerCallbackDataEXT<'_>,
    user: *mut c_void,
) -> vk::Bool32 {
    // SAFETY: the layer passes valid callback data, and `user` is the counter
    // registered in `DebugMessenger::new`.
    let (message, errors) = unsafe {
        let message = (*data)
            .message_as_c_str()
            .map(CString::from)
            .unwrap_or_default();
        (message, &*user.cast::<AtomicUsize>())
    };
    let message = message.to_string_lossy();
    if severity.contains(vk::DebugUtilsMessageSeverityFlagsEXT::ERROR) {
        errors.fetch_add(1, Ordering::Relaxed);
        tracing::error!("{message}");
    } else {
        tracing::warn!("{message}");
    }
    vk::FALSE
}

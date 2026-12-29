//! Images that leave the renderer, shared as dmabufs when possible.

use std::ops::Deref;
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result, anyhow, bail};
use ash::vk;

use crate::context::Context;
use crate::geometry::Size;
use crate::resource::{Image, image_info};

pub(crate) const OUTPUT_FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;
/// For pictures brighter than white, whose steps would be visible with less.
pub(crate) const HDR_FORMAT: vk::Format = vk::Format::A2B10G10R10_UNORM_PACK32;

const USAGE: vk::ImageUsageFlags = vk::ImageUsageFlags::from_raw(
    vk::ImageUsageFlags::COLOR_ATTACHMENT.as_raw() | vk::ImageUsageFlags::TRANSFER_SRC.as_raw(),
);

/// One on screen, one queued, one being drawn and one spare.
const POOL_SIZE: usize = 4;

const PLANE_ASPECTS: [vk::ImageAspectFlags; 4] = [
    vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
    vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
    vk::ImageAspectFlags::MEMORY_PLANE_2_EXT,
    vk::ImageAspectFlags::MEMORY_PLANE_3_EXT,
];

/// A DRM pixel format together with a memory layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FormatModifier {
    pub fourcc: u32,
    pub modifier: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmabufPlane {
    pub offset: u32,
    pub stride: u32,
}

/// Everything another process or library needs to open an image. All planes
/// are in the same buffer.
#[derive(Debug)]
pub struct ExportedImage {
    pub size: Size,
    pub format: FormatModifier,
    pub fd: OwnedFd,
    pub planes: Vec<DmabufPlane>,
}

struct Slot {
    exported: ExportedImage,
    busy: AtomicBool,
}

/// A finished frame. The renderer will not touch the image again until this is
/// dropped.
pub struct OutputFrame {
    slot: Arc<Slot>,
}

impl Deref for OutputFrame {
    type Target = ExportedImage;

    fn deref(&self) -> &ExportedImage {
        &self.slot.exported
    }
}

impl Drop for OutputFrame {
    fn drop(&mut self) {
        self.slot.busy.store(false, Ordering::Release);
    }
}

struct Entry {
    image: Image,
    /// `None` when frames are read back instead of shared.
    slot: Option<Arc<Slot>>,
}

impl Entry {
    fn is_free(&self) -> bool {
        self.slot
            .as_ref()
            .is_none_or(|s| !s.busy.load(Ordering::Acquire))
    }
}

pub(crate) struct OutputPool {
    entries: Vec<Entry>,
    /// Layouts both sides can handle; empty if frames cannot be shared.
    modifiers: Vec<u64>,
    fourcc: u32,
    format: vk::Format,
    context: Arc<Context>,
}

impl OutputPool {
    /// Images that stay here.
    pub fn private(context: &Arc<Context>, format: vk::Format) -> Self {
        Self {
            entries: Vec::new(),
            modifiers: Vec::new(),
            fourcc: 0,
            format,
            context: context.clone(),
        }
    }

    pub fn new(context: &Arc<Context>, accepted: &[FormatModifier]) -> Self {
        let ours = modifiers_for(
            context,
            OUTPUT_FORMAT,
            USAGE,
            vk::ExternalMemoryFeatureFlags::EXPORTABLE,
        );
        // Prefer telling the toolkit there is no alpha, so it can skip blending.
        let (fourcc, modifiers) = [*b"XR24", *b"AR24"]
            .map(u32::from_le_bytes)
            .into_iter()
            .map(|fourcc| {
                let shared: Vec<_> = ours
                    .iter()
                    .filter(|&&(modifier, _)| {
                        accepted.contains(&FormatModifier { fourcc, modifier })
                    })
                    .collect();
                // GTK's Vulkan renderer cannot import these, which are the
                // compressed layouts on recent Intel GPUs. It still lists them,
                // because its GL code can, and then copies every frame through
                // memory.
                let simple: Vec<u64> = shared
                    .iter()
                    .filter(|(_, f)| !f.contains(vk::ExternalMemoryFeatureFlags::DEDICATED_ONLY))
                    .map(|(modifier, _)| *modifier)
                    .collect();
                let any = || shared.iter().map(|(modifier, _)| *modifier).collect();
                (fourcc, if simple.is_empty() { any() } else { simple })
            })
            .find(|(_, shared)| !shared.is_empty())
            .unwrap_or_default();
        Self {
            entries: Vec::new(),
            modifiers,
            fourcc,
            format: OUTPUT_FORMAT,
            context: context.clone(),
        }
    }

    pub fn can_export(&self) -> bool {
        !self.modifiers.is_empty()
    }

    /// Finds or creates an image nobody is looking at. `None` means they are
    /// all in use, and the caller should try again later.
    pub fn acquire(&mut self, size: Size) -> Result<Option<usize>> {
        // Consumers of older frames keep the memory alive through their fd.
        self.entries.retain(|e| e.image.size == size);
        if let Some(index) = self.entries.iter().position(Entry::is_free) {
            return Ok(Some(index));
        }
        if self.entries.len() >= POOL_SIZE {
            return Ok(None);
        }
        let entry = if self.can_export() {
            let (image, exported) = self.create_shared(size)?;
            let busy = AtomicBool::new(false);
            Entry {
                image,
                slot: Some(Arc::new(Slot { exported, busy })),
            }
        } else {
            Entry {
                image: Image::new(&self.context, size, self.format, 1, USAGE)?,
                slot: None,
            }
        };
        self.entries.push(entry);
        Ok(Some(self.entries.len() - 1))
    }

    pub fn image(&self, index: usize) -> &Image {
        &self.entries[index].image
    }

    /// Marks the image as in use and hands it out.
    pub fn share(&self, index: usize) -> Option<OutputFrame> {
        let slot = self.entries[index].slot.clone()?;
        slot.busy.store(true, Ordering::Release);
        Some(OutputFrame { slot })
    }

    fn create_shared(&self, size: Size) -> Result<(Image, ExportedImage)> {
        let context = &self.context;
        let device = &context.device;
        let (Some(memory_fd), Some(drm)) = (&context.memory_fd, &context.drm_modifier) else {
            bail!("this GPU cannot share images");
        };

        let mut modifiers = vk::ImageDrmFormatModifierListCreateInfoEXT::default()
            .drm_format_modifiers(&self.modifiers);
        let mut external = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = image_info(size, OUTPUT_FORMAT, USAGE)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .push_next(&mut modifiers)
            .push_next(&mut external);
        // SAFETY: every modifier in the list was checked for this usage.
        let raw = unsafe { device.create_image(&info, None) }?;

        // SAFETY: `raw` is alive.
        let needs = unsafe { device.get_image_memory_requirements(raw) };
        let memory = context
            .memory_type(
                needs.memory_type_bits,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )
            .ok_or_else(|| anyhow!("no memory type fits a shared image"))
            .and_then(|memory_type| {
                let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(raw);
                let mut export = vk::ExportMemoryAllocateInfo::default()
                    .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
                let info = vk::MemoryAllocateInfo::default()
                    .allocation_size(needs.size)
                    .memory_type_index(memory_type)
                    .push_next(&mut dedicated)
                    .push_next(&mut export);
                // SAFETY: the type index comes from this device.
                unsafe { device.allocate_memory(&info, None) }.context("out of GPU memory")
            });
        let memory = match memory {
            Ok(memory) => memory,
            Err(error) => {
                // SAFETY: the image is unused.
                unsafe { device.destroy_image(raw, None) };
                return Err(error);
            }
        };
        let image = Image::from_parts(context, raw, memory, size, OUTPUT_FORMAT, 1)?;

        let info = vk::MemoryGetFdInfoKHR::default()
            .memory(memory)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut chosen = vk::ImageDrmFormatModifierPropertiesEXT::default();
        // SAFETY: the memory was allocated for export, and the returned
        // descriptor is ours.
        let fd = unsafe {
            drm.get_image_drm_format_modifier_properties(raw, &mut chosen)?;
            OwnedFd::from_raw_fd(memory_fd.get_memory_fd(&info)?)
        };
        let modifier = chosen.drm_format_modifier;
        let plane_count = modifier_properties(context, OUTPUT_FORMAT)
            .iter()
            .find(|p| p.drm_format_modifier == modifier)
            .map_or(1, |p| p.drm_format_modifier_plane_count as usize);
        let planes = PLANE_ASPECTS
            .iter()
            .take(plane_count)
            .map(|&aspect_mask| {
                let subresource = vk::ImageSubresource {
                    aspect_mask,
                    ..Default::default()
                };
                // SAFETY: the aspect exists, because the modifier has this many
                // planes.
                let layout = unsafe { device.get_image_subresource_layout(raw, subresource) };
                DmabufPlane {
                    offset: layout.offset as u32,
                    stride: layout.row_pitch as u32,
                }
            })
            .collect();
        let exported = ExportedImage {
            size,
            format: FormatModifier {
                fourcc: self.fourcc,
                modifier,
            },
            fd,
            planes,
        };
        Ok((image, exported))
    }
}

fn modifier_properties(
    context: &Context,
    format: vk::Format,
) -> Vec<vk::DrmFormatModifierPropertiesEXT> {
    let query = |list: &mut vk::DrmFormatModifierPropertiesListEXT<'_>| {
        let mut properties = vk::FormatProperties2::default().push_next(list);
        // SAFETY: callers check that the extension is enabled.
        unsafe {
            context.instance.get_physical_device_format_properties2(
                context.physical,
                format,
                &mut properties,
            );
        }
    };
    let mut count = vk::DrmFormatModifierPropertiesListEXT::default();
    query(&mut count);
    let mut found = vec![Default::default(); count.drm_format_modifier_count as usize];
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
        .drm_format_modifier_properties(&mut found);
    query(&mut list);
    found
}

/// Memory layouts that work for the given usage and can cross a process
/// boundary in the given direction, with everything else they support.
pub(crate) fn modifiers_for(
    context: &Context,
    format: vk::Format,
    usage: vk::ImageUsageFlags,
    direction: vk::ExternalMemoryFeatureFlags,
) -> Vec<(u64, vk::ExternalMemoryFeatureFlags)> {
    if !context.can_share_images() {
        return Vec::new();
    }
    modifier_properties(context, format)
        .iter()
        .filter(|p| p.drm_format_modifier_plane_count as usize <= PLANE_ASPECTS.len())
        .map(|p| p.drm_format_modifier)
        .filter_map(|modifier| {
            let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let mut drm = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
                .drm_format_modifier(modifier)
                .sharing_mode(vk::SharingMode::EXCLUSIVE);
            let info = vk::PhysicalDeviceImageFormatInfo2::default()
                .format(format)
                .ty(vk::ImageType::TYPE_2D)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(usage)
                .push_next(&mut external)
                .push_next(&mut drm);
            let mut support = vk::ExternalImageFormatProperties::default();
            let mut properties = vk::ImageFormatProperties2::default().push_next(&mut support);
            // SAFETY: the needed extensions are enabled.
            let result = unsafe {
                context
                    .instance
                    .get_physical_device_image_format_properties2(
                        context.physical,
                        &info,
                        &mut properties,
                    )
            };
            let features = support.external_memory_properties.external_memory_features;
            (result.is_ok() && features.contains(direction)).then_some((modifier, features))
        })
        .collect()
}

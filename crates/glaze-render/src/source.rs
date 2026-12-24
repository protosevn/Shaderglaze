//! Getting captured frames onto the GPU.

use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd};
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use ash::vk;

use crate::context::Context;
use crate::geometry::{Rect, Size};
use crate::output::{FormatModifier, modifiers_for};
use crate::resource::{Buffer, FIRST_LEVEL, Image, extent, image_info};

/// How long to wait for another process to finish drawing a frame it sent.
const PRODUCER_TIMEOUT_MS: i32 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Blue first in memory; the fourth byte is ignored.
    Bgrx,
    /// Red first in memory; the fourth byte is ignored.
    Rgbx,
}

impl PixelFormat {
    fn vulkan(self) -> vk::Format {
        match self {
            Self::Bgrx => vk::Format::B8G8R8A8_UNORM,
            Self::Rgbx => vk::Format::R8G8B8A8_UNORM,
        }
    }

    /// The matching DRM code. Those are named from the high byte down.
    pub fn fourcc(self) -> u32 {
        u32::from_le_bytes(match self {
            Self::Bgrx => *b"XR24",
            Self::Rgbx => *b"XB24",
        })
    }
}

/// A frame in ordinary memory.
#[derive(Clone)]
pub struct PixelFrame {
    pub size: Size,
    pub format: PixelFormat,
    /// Bytes from one row to the next.
    pub stride: usize,
    pub data: Vec<u8>,
}

#[derive(Debug)]
pub struct DmabufInputPlane {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
}

/// A frame in GPU memory that belongs to another process.
pub struct DmabufFrame {
    pub size: Size,
    pub format: PixelFormat,
    pub modifier: u64,
    pub planes: Vec<DmabufInputPlane>,
    /// The part that holds the picture. Window captures can be padded.
    pub content: Rect,
    /// Dropped once the frame has been copied, to give the buffer back.
    pub guard: Box<dyn Send>,
}

pub enum SourceFrame {
    Pixels(PixelFrame),
    Dmabuf(DmabufFrame),
}

/// The renderer's own copy of the latest frame. Animated shaders keep reading
/// it long after the producer wants its buffer back.
pub(crate) struct SourceImage {
    pub image: Image,
}

impl SourceImage {
    pub fn new(context: &Arc<Context>, size: Size, format: PixelFormat) -> Result<Self> {
        if size.is_empty() || size != size.clamped(context.max_image_size()) {
            bail!("cannot use a {}×{} image", size.width, size.height);
        }
        let image = Image::new(
            context,
            size,
            format.vulkan(),
            1,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
        )?;
        Ok(Self { image })
    }

    pub fn fits(&self, size: Size, format: PixelFormat) -> bool {
        self.image.size == size && self.image.format == format.vulkan()
    }

    pub fn copy_from_buffer(&self, context: &Context, commands: vk::CommandBuffer, from: &Buffer) {
        self.image
            .discard(commands, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        let region = vk::BufferImageCopy::default()
            .image_subresource(FIRST_LEVEL)
            .image_extent(extent(self.image.size));
        // SAFETY: `pack` filled the buffer with one tightly packed image.
        unsafe {
            context.device.cmd_copy_buffer_to_image(
                commands,
                from.raw,
                self.image.raw,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[region],
            );
        }
        self.image
            .transition(commands, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
    }

    pub fn copy_from_dmabuf(
        &self,
        context: &Context,
        commands: vk::CommandBuffer,
        from: &Image,
        content: Rect,
    ) {
        from.acquire_from_foreign(commands, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
        self.image
            .discard(commands, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        let region = vk::ImageCopy::default()
            .src_subresource(FIRST_LEVEL)
            .src_offset(vk::Offset3D {
                x: content.x,
                y: content.y,
                z: 0,
            })
            .dst_subresource(FIRST_LEVEL)
            .extent(extent(content.size));
        // SAFETY: `check_content` made sure the region lies inside both images.
        unsafe {
            context.device.cmd_copy_image(
                commands,
                from.raw,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                self.image.raw,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[region],
            );
        }
        from.release_to_foreign(commands);
        self.image
            .transition(commands, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
    }
}

impl PixelFrame {
    fn row_bytes(&self) -> usize {
        self.size.width as usize * 4
    }

    pub fn packed_len(&self) -> usize {
        self.row_bytes() * self.size.height as usize
    }

    /// Copies the rows without the padding between them.
    pub(crate) fn pack(&self, target: &mut [u8]) -> Result<()> {
        let row = self.row_bytes();
        let needed = match self.size.height as usize {
            0 => 0,
            rows => self.stride * (rows - 1) + row,
        };
        if self.stride < row || self.data.len() < needed {
            bail!("the captured frame is smaller than it claims to be");
        }
        if self.stride == row {
            target[..needed].copy_from_slice(&self.data[..needed]);
        } else {
            let rows = self.data.chunks(self.stride);
            for (to, from) in target.chunks_exact_mut(row).zip(rows) {
                to.copy_from_slice(&from[..row]);
            }
        }
        Ok(())
    }
}

impl DmabufFrame {
    pub(crate) fn check_content(&self) -> Result<()> {
        let inside = |start: i32, length: u32, max: u32| {
            start >= 0 && u64::from(start as u32) + u64::from(length) <= u64::from(max)
        };
        let Rect { x, y, size } = self.content;
        if size.is_empty()
            || !inside(x, size.width, self.size.width)
            || !inside(y, size.height, self.size.height)
        {
            bail!("the captured frame describes a region outside itself");
        }
        Ok(())
    }

    /// Waits until the producer has finished drawing.
    pub(crate) fn wait_until_ready(&self) {
        for plane in &self.planes {
            let mut poll = libc::pollfd {
                fd: plane.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `poll` points at one valid entry. A timeout or error only
            // means the frame may tear.
            unsafe { libc::poll(&mut poll, 1, PRODUCER_TIMEOUT_MS) };
        }
    }

    /// Opens the other process' memory as a Vulkan image.
    pub(crate) fn import(&self, context: &Arc<Context>) -> Result<Image> {
        let memory_fd = context
            .memory_fd
            .as_ref()
            .ok_or_else(|| anyhow!("this GPU cannot import images"))?;
        let first = self
            .planes
            .first()
            .ok_or_else(|| anyhow!("the captured frame has no memory"))?;
        // Separate allocations per plane would need disjoint images. No
        // compositor sends RGB that way.
        let duplicate =
            |p: &DmabufInputPlane| p.fd.try_clone().context("could not duplicate a dmabuf");

        let layouts: Vec<_> = self
            .planes
            .iter()
            .map(|p| vk::SubresourceLayout {
                offset: p.offset.into(),
                row_pitch: p.stride.into(),
                ..Default::default()
            })
            .collect();
        let mut modifier = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(self.modifier)
            .plane_layouts(&layouts);
        let mut external = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = image_info(
            self.size,
            self.format.vulkan(),
            vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::SAMPLED,
        )
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .push_next(&mut modifier)
        .push_next(&mut external);
        let device = &context.device;
        // SAFETY: the modifier is one we offered, so the format supports it.
        let raw = unsafe { device.create_image(&info, None) }
            .context("could not open the captured frame")?;

        let memory = (|| {
            let mut properties = vk::MemoryFdPropertiesKHR::default();
            // SAFETY: the descriptor is a dmabuf and stays open for the call.
            let needs = unsafe {
                memory_fd.get_memory_fd_properties(
                    vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                    first.fd.as_raw_fd(),
                    &mut properties,
                )?;
                device.get_image_memory_requirements(raw)
            };
            let bits = needs.memory_type_bits & properties.memory_type_bits;
            let memory_type = context
                .memory_type(bits, vk::MemoryPropertyFlags::empty())
                .ok_or_else(|| anyhow!("the captured frame is in memory this GPU cannot reach"))?;
            let fd = duplicate(first)?.into_raw_fd();
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(raw);
            let mut import = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                .fd(fd);
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(memory_type)
                .push_next(&mut dedicated)
                .push_next(&mut import);
            // SAFETY: on success Vulkan owns `fd`; on failure we still do.
            unsafe { device.allocate_memory(&info, None) }
                .inspect_err(|_| unsafe {
                    libc::close(fd);
                })
                .context("could not import the captured frame")
        })();
        match memory {
            Ok(memory) => {
                Image::from_parts(context, raw, memory, self.size, self.format.vulkan(), 1)
            }
            Err(error) => {
                // SAFETY: the image is unused.
                unsafe { device.destroy_image(raw, None) };
                Err(error)
            }
        }
    }
}

/// `DRM_FORMAT_MOD_LINEAR` from `drm_fourcc.h`.
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

impl Context {
    /// Layouts in which this GPU can read another process' images.
    pub fn importable_modifiers(&self, format: PixelFormat) -> Vec<FormatModifier> {
        let mut modifiers = modifiers_for(
            self,
            format.vulkan(),
            vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::SAMPLED,
            vk::ExternalMemoryFeatureFlags::IMPORTABLE,
        );
        // Linear images are slow to draw to, so they come last.
        modifiers.sort_by_key(|&(modifier, _)| modifier == DRM_FORMAT_MOD_LINEAR);
        modifiers
            .into_iter()
            .map(|(modifier, _)| FormatModifier {
                fourcc: format.fourcc(),
                modifier,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(stride: usize, data: Vec<u8>) -> PixelFrame {
        PixelFrame {
            size: Size::new(1, 2),
            format: PixelFormat::Bgrx,
            stride,
            data,
        }
    }

    #[test]
    fn packing_drops_row_padding() {
        let mut out = [0; 8];
        // The last row need not be padded.
        frame(6, vec![1, 2, 3, 4, 0, 0, 5, 6, 7, 8])
            .pack(&mut out)
            .unwrap();
        assert_eq!(out, [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn short_frames_are_rejected() {
        let mut out = [0; 8];
        assert!(frame(4, vec![0; 7]).pack(&mut out).is_err());
        assert!(frame(2, vec![0; 100]).pack(&mut out).is_err());
    }

    #[test]
    fn content_must_lie_inside_the_frame() {
        let with = |x, width| DmabufFrame {
            size: Size::new(100, 100),
            format: PixelFormat::Bgrx,
            modifier: 0,
            planes: vec![],
            content: Rect {
                x,
                y: 0,
                size: Size::new(width, 100),
            },
            guard: Box::new(()),
        };
        assert!(with(0, 100).check_content().is_ok());
        assert!(with(1, 100).check_content().is_err());
        assert!(with(-1, 50).check_content().is_err());
        assert!(with(0, 0).check_content().is_err());
        assert!(with(1, u32::MAX).check_content().is_err());
    }

    #[test]
    fn fourcc_codes() {
        assert_eq!(PixelFormat::Bgrx.fourcc(), 0x3432_5258);
    }
}

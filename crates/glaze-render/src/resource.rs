//! Owned Vulkan objects that clean up after themselves.

use std::cell::Cell;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use ash::vk;

use crate::context::Context;
use crate::geometry::Size;

/// Longest a single submission may take before it counts as a hang.
const GPU_TIMEOUT_NS: u64 = 10_000_000_000;

pub(crate) struct Image {
    pub raw: vk::Image,
    /// Covers all mip levels, for sampling.
    pub view: vk::ImageView,
    /// Covers only the first level, for rendering.
    pub target: vk::ImageView,
    pub format: vk::Format,
    pub size: Size,
    pub mips: u32,
    layout: Cell<vk::ImageLayout>,
    memory: vk::DeviceMemory,
    context: Arc<Context>,
}

pub(crate) const COLOR: vk::ImageSubresourceRange = vk::ImageSubresourceRange {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    base_mip_level: 0,
    level_count: vk::REMAINING_MIP_LEVELS,
    base_array_layer: 0,
    layer_count: vk::REMAINING_ARRAY_LAYERS,
};

pub(crate) const FIRST_LEVEL: vk::ImageSubresourceLayers = vk::ImageSubresourceLayers {
    aspect_mask: vk::ImageAspectFlags::COLOR,
    mip_level: 0,
    base_array_layer: 0,
    layer_count: 1,
};

pub(crate) fn mip_levels(size: Size) -> u32 {
    size.width.max(size.height).max(1).ilog2() + 1
}

impl Image {
    pub fn new(
        context: &Arc<Context>,
        size: Size,
        format: vk::Format,
        mips: u32,
        usage: vk::ImageUsageFlags,
    ) -> Result<Self> {
        let info = image_info(size, format, usage).mip_levels(mips);
        // SAFETY: `info` is complete and the device is alive.
        let raw = unsafe { context.device.create_image(&info, None) }?;
        // SAFETY: `raw` was just created.
        let needs = unsafe { context.device.get_image_memory_requirements(raw) };
        let memory = context
            .memory_type(
                needs.memory_type_bits,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )
            .or_else(|| {
                context.memory_type(needs.memory_type_bits, vk::MemoryPropertyFlags::empty())
            })
            .ok_or_else(|| anyhow!("no memory type fits a {format:?} image"))
            .and_then(|memory_type| {
                let info = vk::MemoryAllocateInfo::default()
                    .allocation_size(needs.size)
                    .memory_type_index(memory_type);
                // SAFETY: the type index comes from this device.
                unsafe { context.device.allocate_memory(&info, None) }.with_context(|| {
                    format!(
                        "out of GPU memory for a {}×{} image",
                        size.width, size.height
                    )
                })
            });
        let memory = match memory {
            Ok(memory) => memory,
            Err(error) => {
                // SAFETY: nothing else refers to the image yet.
                unsafe { context.device.destroy_image(raw, None) };
                return Err(error);
            }
        };
        Self::from_parts(context, raw, memory, size, format, mips)
    }

    /// Binds `memory` to `raw` and takes ownership of both, even on failure.
    pub fn from_parts(
        context: &Arc<Context>,
        raw: vk::Image,
        memory: vk::DeviceMemory,
        size: Size,
        format: vk::Format,
        mips: u32,
    ) -> Result<Self> {
        let mut image = Self {
            raw,
            view: vk::ImageView::null(),
            target: vk::ImageView::null(),
            format,
            size,
            mips,
            layout: Cell::new(vk::ImageLayout::UNDEFINED),
            memory,
            context: context.clone(),
        };
        let view = |levels| {
            let info = vk::ImageViewCreateInfo::default()
                .image(raw)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(format)
                .subresource_range(COLOR.level_count(levels));
            // SAFETY: memory is bound before this runs.
            unsafe { context.device.create_image_view(&info, None) }
        };
        // SAFETY: the memory was allocated for this image. On an early return
        // `image` is dropped, and destroying null views is allowed.
        unsafe { context.device.bind_image_memory(raw, memory, 0) }?;
        image.view = view(vk::REMAINING_MIP_LEVELS)?;
        image.target = view(1)?;
        Ok(image)
    }

    /// Whether nothing has been written to the image yet.
    pub fn is_new(&self) -> bool {
        self.layout.get() == vk::ImageLayout::UNDEFINED
    }

    /// Moves the image to `layout`, waiting for earlier work on it.
    pub fn transition(&self, commands: vk::CommandBuffer, layout: vk::ImageLayout) {
        self.barrier(commands, self.layout.get(), layout);
    }

    /// Like `transition`, but the current contents may be thrown away.
    pub fn discard(&self, commands: vk::CommandBuffer, layout: vk::ImageLayout) {
        self.barrier(commands, vk::ImageLayout::UNDEFINED, layout);
    }

    fn barrier(&self, commands: vk::CommandBuffer, from: vk::ImageLayout, to: vk::ImageLayout) {
        let (_, src_access) = usage_of(self.layout.get());
        let (dst_stage, dst_access) = usage_of(to);
        let barrier = vk::ImageMemoryBarrier2::default()
            // Sampling happens in stages the previous layout can't tell us, so
            // wait for everything that came before.
            .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
            .src_access_mask(src_access)
            .dst_stage_mask(dst_stage)
            .dst_access_mask(dst_access)
            .old_layout(from)
            .new_layout(to)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(self.raw)
            .subresource_range(COLOR);
        self.context.pipeline_barrier(commands, &[barrier]);
        self.layout.set(to);
    }

    /// Hands the image to whoever holds its dmabuf.
    pub fn release_to_foreign(&self, commands: vk::CommandBuffer) {
        let (stage, access) = usage_of(self.layout.get());
        let barrier = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(stage)
            .src_access_mask(access)
            .old_layout(self.layout.get())
            .new_layout(vk::ImageLayout::GENERAL)
            .src_queue_family_index(self.context.family)
            .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
            .image(self.raw)
            .subresource_range(COLOR);
        self.context.pipeline_barrier(commands, &[barrier]);
        self.layout.set(vk::ImageLayout::GENERAL);
    }

    /// Takes over an image another process has written.
    pub fn acquire_from_foreign(&self, commands: vk::CommandBuffer, layout: vk::ImageLayout) {
        let (stage, access) = usage_of(layout);
        let barrier = vk::ImageMemoryBarrier2::default()
            .dst_stage_mask(stage)
            .dst_access_mask(access)
            .old_layout(vk::ImageLayout::GENERAL)
            .new_layout(layout)
            .src_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
            .dst_queue_family_index(self.context.family)
            .image(self.raw)
            .subresource_range(COLOR);
        self.context.pipeline_barrier(commands, &[barrier]);
        self.layout.set(layout);
    }

    pub fn clear(&self, commands: vk::CommandBuffer) {
        self.discard(commands, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        // SAFETY: the image is in the layout named and allows transfers.
        unsafe {
            self.context.device.cmd_clear_color_image(
                commands,
                self.raw,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &vk::ClearColorValue::default(),
                &[COLOR],
            );
        }
        self.transition(commands, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
    }

    /// Fills the smaller levels from the first and leaves the image ready for
    /// sampling.
    pub fn finish(&self, commands: vk::CommandBuffer) {
        if self.mips <= 1 {
            self.transition(commands, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
            return;
        }
        // One layout for the whole image keeps the per-level barriers simple.
        self.transition(commands, vk::ImageLayout::GENERAL);
        let corner = |level: u32| vk::Offset3D {
            x: (self.size.width >> level).max(1) as i32,
            y: (self.size.height >> level).max(1) as i32,
            z: 1,
        };
        for level in 1..self.mips {
            let blit = vk::ImageBlit2::default()
                .src_subresource(FIRST_LEVEL.mip_level(level - 1))
                .src_offsets([vk::Offset3D::default(), corner(level - 1)])
                .dst_subresource(FIRST_LEVEL.mip_level(level))
                .dst_offsets([vk::Offset3D::default(), corner(level)]);
            let info = vk::BlitImageInfo2::default()
                .src_image(self.raw)
                .src_image_layout(vk::ImageLayout::GENERAL)
                .dst_image(self.raw)
                .dst_image_layout(vk::ImageLayout::GENERAL)
                .filter(vk::Filter::LINEAR)
                .regions(std::slice::from_ref(&blit));
            // SAFETY: source and destination levels never overlap.
            unsafe { self.context.device.cmd_blit_image2(commands, &info) };
            self.transition(commands, vk::ImageLayout::GENERAL);
        }
        self.transition(commands, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        let device = &self.context.device;
        // SAFETY: callers wait for the GPU before dropping images they used.
        unsafe {
            device.destroy_image_view(self.view, None);
            device.destroy_image_view(self.target, None);
            device.destroy_image(self.raw, None);
            device.free_memory(self.memory, None);
        }
    }
}

pub(crate) fn image_info(
    size: Size,
    format: vk::Format,
    usage: vk::ImageUsageFlags,
) -> vk::ImageCreateInfo<'static> {
    vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(extent(size))
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
}

pub(crate) fn extent(size: Size) -> vk::Extent3D {
    vk::Extent3D {
        width: size.width,
        height: size.height,
        depth: 1,
    }
}

/// The stages and accesses that go with being in a layout.
fn usage_of(layout: vk::ImageLayout) -> (vk::PipelineStageFlags2, vk::AccessFlags2) {
    use vk::{AccessFlags2 as A, PipelineStageFlags2 as S};
    match layout {
        vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL => (
            S::COLOR_ATTACHMENT_OUTPUT,
            A::COLOR_ATTACHMENT_WRITE | A::COLOR_ATTACHMENT_READ,
        ),
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL => (
            S::VERTEX_SHADER | S::FRAGMENT_SHADER,
            A::SHADER_SAMPLED_READ,
        ),
        vk::ImageLayout::TRANSFER_SRC_OPTIMAL => (S::ALL_TRANSFER, A::TRANSFER_READ),
        vk::ImageLayout::TRANSFER_DST_OPTIMAL => (S::ALL_TRANSFER, A::TRANSFER_WRITE),
        vk::ImageLayout::GENERAL => (S::ALL_COMMANDS, A::MEMORY_READ | A::MEMORY_WRITE),
        _ => (S::ALL_COMMANDS, A::NONE),
    }
}

impl Context {
    pub(crate) fn pipeline_barrier(
        &self,
        commands: vk::CommandBuffer,
        barriers: &[vk::ImageMemoryBarrier2<'_>],
    ) {
        let info = vk::DependencyInfo::default().image_memory_barriers(barriers);
        // SAFETY: `commands` is recording, outside of any render pass.
        unsafe { self.device.cmd_pipeline_barrier2(commands, &info) };
    }
}

/// Host-visible memory that stays mapped.
pub(crate) struct Buffer {
    pub raw: vk::Buffer,
    pub size: usize,
    mapped: *mut u8,
    memory: vk::DeviceMemory,
    context: Arc<Context>,
}

// SAFETY: the mapping belongs to this buffer alone and is only written through
// `&mut self`.
unsafe impl Send for Buffer {}

impl Buffer {
    pub fn new(context: &Arc<Context>, size: usize, usage: vk::BufferUsageFlags) -> Result<Self> {
        let size = size.max(16);
        let device = &context.device;
        let info = vk::BufferCreateInfo::default()
            .size(size as u64)
            .usage(usage);
        // SAFETY: standard creation; each failure path below frees what exists,
        // because `buffer` is built before anything else can fail.
        unsafe {
            let raw = device.create_buffer(&info, None)?;
            let mut buffer = Self {
                raw,
                size,
                mapped: std::ptr::null_mut(),
                memory: vk::DeviceMemory::null(),
                context: context.clone(),
            };
            let needs = device.get_buffer_memory_requirements(raw);
            use vk::MemoryPropertyFlags as F;
            let base = F::HOST_VISIBLE | F::HOST_COHERENT;
            // Reading uncached memory back is painfully slow.
            let cached = usage.contains(vk::BufferUsageFlags::TRANSFER_DST);
            let memory_type = cached
                .then(|| context.memory_type(needs.memory_type_bits, base | F::HOST_CACHED))
                .flatten()
                .or_else(|| context.memory_type(needs.memory_type_bits, base))
                .ok_or_else(|| anyhow!("the GPU has no host-visible memory"))?;
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(memory_type);
            buffer.memory = device.allocate_memory(&info, None)?;
            device.bind_buffer_memory(raw, buffer.memory, 0)?;
            buffer.mapped = device
                .map_memory(
                    buffer.memory,
                    0,
                    vk::WHOLE_SIZE,
                    vk::MemoryMapFlags::empty(),
                )?
                .cast();
            Ok(buffer)
        }
    }

    pub fn bytes(&self) -> &[u8] {
        // SAFETY: the whole buffer is mapped for as long as `self` lives.
        unsafe { std::slice::from_raw_parts(self.mapped, self.size) }
    }

    pub fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above, and `&mut self` makes the access exclusive.
        unsafe { std::slice::from_raw_parts_mut(self.mapped, self.size) }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: freeing memory unmaps it; null handles are ignored.
        unsafe {
            self.context.device.destroy_buffer(self.raw, None);
            self.context.device.free_memory(self.memory, None);
        }
    }
}

/// A command buffer that is recorded, submitted and waited for in one go.
pub(crate) struct Commands {
    pool: vk::CommandPool,
    buffer: vk::CommandBuffer,
    fence: vk::Fence,
    context: Arc<Context>,
}

impl Commands {
    pub fn new(context: &Arc<Context>) -> Result<Self> {
        let device = &context.device;
        let mut commands = Self {
            pool: vk::CommandPool::null(),
            buffer: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            context: context.clone(),
        };
        // SAFETY: standard creation; `commands` cleans up on early return.
        unsafe {
            commands.pool = device.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(context.family),
                None,
            )?;
            commands.fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
            let info = vk::CommandBufferAllocateInfo::default()
                .command_pool(commands.pool)
                .command_buffer_count(1);
            commands.buffer = device.allocate_command_buffers(&info)?[0];
        }
        Ok(commands)
    }

    /// Records commands, submits them and waits until they are done.
    pub fn run<T>(&mut self, record: impl FnOnce(vk::CommandBuffer) -> Result<T>) -> Result<T> {
        self.run_between(None, record)
    }

    /// Like `run`, but first the GPU waits for one semaphore, and it signals
    /// another when it is done.
    pub fn run_between<T>(
        &mut self,
        between: Option<(vk::Semaphore, vk::Semaphore)>,
        record: impl FnOnce(vk::CommandBuffer) -> Result<T>,
    ) -> Result<T> {
        let device = &self.context.device;
        // SAFETY: the previous run waited for its fence, so the pool is idle.
        unsafe {
            device.reset_command_pool(self.pool, vk::CommandPoolResetFlags::empty())?;
            device.begin_command_buffer(
                self.buffer,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
        }
        let value = record(self.buffer)?;
        // SAFETY: recording has begun, and the fence is unsignalled.
        unsafe {
            device.end_command_buffer(self.buffer)?;
            self.context.submit(self.buffer, between, self.fence)?;
            match device.wait_for_fences(&[self.fence], true, GPU_TIMEOUT_NS) {
                Ok(()) => {}
                Err(vk::Result::TIMEOUT) => {
                    // Nothing may be freed while the GPU could still use it.
                    let _ = device.device_wait_idle();
                    device.reset_fences(&[self.fence])?;
                    bail!("the GPU took too long to finish a frame");
                }
                Err(error) => return Err(error).context("lost the GPU"),
            }
            device.reset_fences(&[self.fence])?;
        }
        Ok(value)
    }
}

impl Drop for Commands {
    fn drop(&mut self) {
        // SAFETY: `run` never returns with work in flight.
        unsafe {
            self.context.device.destroy_fence(self.fence, None);
            self.context.device.destroy_command_pool(self.pool, None);
        }
    }
}

pub(crate) struct Sampler {
    pub raw: vk::Sampler,
    context: Arc<Context>,
}

impl Sampler {
    pub fn new(
        context: &Arc<Context>,
        linear: bool,
        mipmap: bool,
        address: vk::SamplerAddressMode,
    ) -> Result<Self> {
        let filter = if linear {
            vk::Filter::LINEAR
        } else {
            vk::Filter::NEAREST
        };
        let info = vk::SamplerCreateInfo::default()
            .mag_filter(filter)
            .min_filter(filter)
            .mipmap_mode(if linear {
                vk::SamplerMipmapMode::LINEAR
            } else {
                vk::SamplerMipmapMode::NEAREST
            })
            .address_mode_u(address)
            .address_mode_v(address)
            .address_mode_w(address)
            .max_lod(if mipmap { vk::LOD_CLAMP_NONE } else { 0.0 })
            .border_color(vk::BorderColor::FLOAT_TRANSPARENT_BLACK);
        // SAFETY: `info` is complete.
        let raw = unsafe { context.device.create_sampler(&info, None) }?;
        Ok(Self {
            raw,
            context: context.clone(),
        })
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        // SAFETY: callers wait for the GPU first.
        unsafe { self.context.device.destroy_sampler(self.raw, None) };
    }
}

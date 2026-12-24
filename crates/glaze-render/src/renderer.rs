//! Ties the stages together into "give me the next frame".

use std::sync::Arc;

use anyhow::Result;
use ash::vk;

use crate::chain::{FilterChain, PreparedPreset};
use crate::context::Context;
use crate::geometry::{DisplayOptions, Geometry, Rect, Size};
use crate::output::{FormatModifier, OUTPUT_FORMAT, OutputFrame, OutputPool};
use crate::present::Presenter;
use crate::resource::{Buffer, Commands, FIRST_LEVEL, Image, extent};
use crate::source::{PixelFormat, SourceFrame, SourceImage};
use crate::stages::Stages;

/// What to do with a rendered frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// Share it as a dmabuf.
    Export,
    /// Copy it to ordinary memory.
    Read,
    /// Both, for taking a snapshot of what is on screen.
    ExportAndRead,
}

/// A rendered frame in memory, as tightly packed BGRA.
#[derive(Clone)]
pub struct Pixels {
    pub size: Size,
    pub data: Vec<u8>,
}

impl Pixels {
    /// The visible part of `area`, as RGBA.
    pub fn to_rgba(&self, area: Rect) -> image::RgbaImage {
        let clip = |start: i32, length: u32, max: u32| {
            let from = start.clamp(0, max as i32) as u32;
            let to = start.saturating_add(length as i32).clamp(0, max as i32) as u32;
            (from, to.saturating_sub(from))
        };
        let (x, width) = clip(area.x, area.size.width, self.size.width);
        let (y, height) = clip(area.y, area.size.height, self.size.height);
        image::RgbaImage::from_fn(width, height, |column, row| {
            let at = ((y + row) * self.size.width + x + column) as usize * 4;
            image::Rgba([self.data[at + 2], self.data[at + 1], self.data[at], 255])
        })
    }
}

pub struct Rendered {
    pub geometry: Geometry,
    pub frame: Option<OutputFrame>,
    pub pixels: Option<Pixels>,
}

pub struct Renderer {
    chain: FilterChain,
    stages: Stages,
    source: Option<SourceImage>,
    staging: Option<Buffer>,
    readback: Option<Buffer>,
    outputs: OutputPool,
    commands: Commands,
    context: Arc<Context>,
}

impl Renderer {
    /// `accepted` lists the dmabuf formats the consumer of the frames can show.
    pub fn new(context: &Arc<Context>, accepted: &[FormatModifier]) -> Result<Self> {
        Ok(Self {
            chain: FilterChain::build(context, &PreparedPreset::none())?,
            stages: Stages::new(context, OUTPUT_FORMAT)?,
            source: None,
            staging: None,
            readback: None,
            outputs: OutputPool::new(context, accepted),
            commands: Commands::new(context)?,
            context: context.clone(),
        })
    }

    pub fn can_export(&self) -> bool {
        self.outputs.can_export()
    }

    pub fn chain(&self) -> &FilterChain {
        &self.chain
    }

    pub fn chain_mut(&mut self) -> &mut FilterChain {
        &mut self.chain
    }

    /// Replaces the shader. Returns the old one, which may be slow to drop.
    pub fn set_chain(&mut self, chain: FilterChain) -> FilterChain {
        std::mem::replace(&mut self.chain, chain)
    }

    pub fn source_size(&self) -> Option<Size> {
        self.source.as_ref().map(|s| s.image.size)
    }

    pub fn clear_source(&mut self) {
        self.source = None;
    }

    /// Takes a new captured frame.
    pub fn load(&mut self, frame: SourceFrame) -> Result<()> {
        match frame {
            SourceFrame::Pixels(frame) => {
                self.prepare_source(frame.size, frame.format)?;
                let length = frame.packed_len();
                if self.staging.as_ref().is_none_or(|b| b.size < length) {
                    let usage = vk::BufferUsageFlags::TRANSFER_SRC;
                    self.staging = Some(Buffer::new(&self.context, length, usage)?);
                }
                let (Some(staging), Some(source)) = (&mut self.staging, &self.source) else {
                    return Ok(());
                };
                frame.pack(staging.bytes_mut())?;
                self.commands.run(|commands| {
                    source.copy_from_buffer(&self.context, commands, staging);
                    Ok(())
                })
            }
            SourceFrame::Dmabuf(frame) => {
                frame.check_content()?;
                let image = frame.import(&self.context)?;
                self.prepare_source(frame.content.size, frame.format)?;
                let Some(source) = &self.source else {
                    return Ok(());
                };
                frame.wait_until_ready();
                self.commands.run(|commands| {
                    source.copy_from_dmabuf(&self.context, commands, &image, frame.content);
                    Ok(())
                })
            }
        }
    }

    fn prepare_source(&mut self, size: Size, format: PixelFormat) -> Result<()> {
        if self.source.as_ref().is_none_or(|s| !s.fits(size, format)) {
            self.source = Some(SourceImage::new(&self.context, size, format)?);
        }
        Ok(())
    }

    /// Draws one frame and waits for it.
    ///
    /// Returns `None` when there is nothing to draw yet, or when every output
    /// image is still being shown.
    pub fn render(
        &mut self,
        window: Size,
        options: &DisplayOptions,
        frame_count: u32,
        target: Target,
    ) -> Result<Option<Rendered>> {
        let Some(source) = &self.source else {
            return Ok(None);
        };
        let max = self.context.max_image_size();
        if window.is_empty() || window != window.clamped(max) {
            return Ok(None);
        }
        let geometry = Geometry::compute(source.image.size, window, options, max);
        self.chain
            .resize(geometry.original, geometry.chain_viewport)?;
        let Some(slot) = self.outputs.acquire(window)? else {
            return Ok(None);
        };

        let read = target != Target::Export;
        let length = window.width as usize * window.height as usize * 4;
        if read && self.readback.as_ref().is_none_or(|b| b.size < length) {
            let usage = vk::BufferUsageFlags::TRANSFER_DST;
            self.readback = Some(Buffer::new(&self.context, length, usage)?);
        }

        let output = self.outputs.image(slot);
        let (stages, chain, readback) = (&self.stages, &mut self.chain, &self.readback);
        let (context, can_export) = (&self.context, self.outputs.can_export());
        self.commands.run(|commands| {
            let frame = (&source.image, output, &geometry, frame_count);
            draw(commands, stages, chain, frame, options)?;
            if let Some(buffer) = readback.as_ref().filter(|_| read) {
                copy_to_buffer(context, commands, output, buffer);
            }
            if can_export {
                output.release_to_foreign(commands);
            }
            Ok(())
        })?;

        Ok(Some(Rendered {
            geometry,
            frame: (target != Target::Read)
                .then(|| self.outputs.share(slot))
                .flatten(),
            pixels: self.readback.as_ref().filter(|_| read).map(|b| Pixels {
                size: window,
                data: b.bytes()[..length].to_vec(),
            }),
        }))
    }

    /// Draws one frame straight to a window. Returns whether it is on its way
    /// to the screen. If not, there is nothing to draw yet or the window has
    /// no room for another frame.
    pub fn present(
        &mut self,
        presenter: &mut Presenter,
        options: &DisplayOptions,
        frame_count: u32,
    ) -> Result<bool> {
        let window = presenter.size();
        let Some(source) = &self.source else {
            return Ok(false);
        };
        let max = self.context.max_image_size();
        if window.is_empty() || window != window.clamped(max) {
            return Ok(false);
        }
        let geometry = Geometry::compute(source.image.size, window, options, max);
        self.chain
            .resize(geometry.original, geometry.chain_viewport)?;
        let Some(slot) = self.outputs.acquire(window)? else {
            return Ok(false);
        };
        let output = self.outputs.image(slot);
        let (stages, chain) = (&self.stages, &mut self.chain);
        crate::present::run(presenter, &mut self.commands, |commands| {
            let frame = (&source.image, output, &geometry, frame_count);
            draw(commands, stages, chain, frame, options)?;
            Ok(output)
        })
    }
}

/// Records a whole frame, from the captured image to the finished output.
fn draw(
    commands: vk::CommandBuffer,
    stages: &Stages,
    chain: &mut FilterChain,
    (source, output, geometry, frame_count): (&Image, &Image, &Geometry, u32),
    options: &DisplayOptions,
) -> Result<()> {
    let original = chain.advance(commands)?;
    stages.draw_input(commands, source, original, geometry, options);
    chain.run(commands, frame_count)?;
    let filter = !chain.is_empty();
    stages.draw_composite(
        commands,
        chain.picture()?,
        output,
        geometry,
        options.rotated,
        filter,
    );
    Ok(())
}

fn copy_to_buffer(context: &Context, commands: vk::CommandBuffer, image: &Image, buffer: &Buffer) {
    image.transition(commands, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
    let region = vk::BufferImageCopy::default()
        .image_subresource(FIRST_LEVEL)
        .image_extent(extent(image.size));
    let barrier = [vk::BufferMemoryBarrier2::default()
        .src_stage_mask(vk::PipelineStageFlags2::ALL_TRANSFER)
        .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
        .dst_stage_mask(vk::PipelineStageFlags2::HOST)
        .dst_access_mask(vk::AccessFlags2::HOST_READ)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .buffer(buffer.raw)
        .size(vk::WHOLE_SIZE)];
    // SAFETY: the buffer was sized for the whole image.
    unsafe {
        context.device.cmd_copy_image_to_buffer(
            commands,
            image.raw,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            buffer.raw,
            &[region],
        );
        context.device.cmd_pipeline_barrier2(
            commands,
            &vk::DependencyInfo::default().buffer_memory_barriers(&barrier),
        );
    }
}

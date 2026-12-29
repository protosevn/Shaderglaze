//! Ties the stages together into "give me the next frame".

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use ash::vk;

use crate::chain::{FilterChain, Light, Moment, PreparedPreset};
use crate::context::Context;
use crate::geometry::{DisplayOptions, Geometry, Rect, Size};
use crate::measure::{Changes, Lattice, Side};
use crate::output::{FormatModifier, HDR_FORMAT, OutputFrame, OutputPool};
use crate::present::Presenter;
use crate::resource::{Buffer, Commands, FIRST_LEVEL, Image, extent};
use crate::source::{PixelFormat, SourceFrame, SourceImage};
use crate::stages::{CHANGES_FORMAT, Finish, Stages};

/// What to do with a rendered frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// Share it as a dmabuf.
    Export,
    /// Copy it to ordinary memory.
    Read,
    /// Both, for taking a snapshot of what is on screen.
    ExportAndRead,
    /// Copy what an HDR screen would get to ordinary memory.
    ReadHdr,
}

/// A rendered frame in memory, as tightly packed BGRA. For HDR screens, a pixel
/// is a number with ten bits each for red, the lowest, green and blue.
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

/// How many captured frames can wait to be shown.
pub const MOST_WAITING: usize = 3;

pub struct Renderer {
    chain: FilterChain,
    stages: Stages,
    source: Option<SourceImage>,
    /// Captured frames that were not shown yet, oldest first.
    waiting: VecDeque<SourceImage>,
    /// Images that were used for others.
    spare: Vec<SourceImage>,
    /// The emulated pixels in it, as far as known.
    found: Option<Lattice>,
    changes: Option<(Image, Buffer)>,
    staging: Option<Buffer>,
    readback: Option<Buffer>,
    outputs: OutputPool,
    /// For HDR screens.
    hdr_outputs: OutputPool,
    /// Which of them went to a window last, and whether that shows HDR.
    presented: Option<(bool, usize)>,
    commands: Commands,
    context: Arc<Context>,
}

impl Renderer {
    /// `accepted` lists the dmabuf formats the consumer of the frames can show.
    pub fn new(context: &Arc<Context>, accepted: &[FormatModifier]) -> Result<Self> {
        Ok(Self {
            chain: FilterChain::build(context, &PreparedPreset::none())?,
            stages: Stages::new(context)?,
            source: None,
            waiting: VecDeque::new(),
            spare: Vec::new(),
            found: None,
            changes: None,
            staging: None,
            readback: None,
            outputs: OutputPool::new(context, accepted),
            hdr_outputs: OutputPool::private(context, HDR_FORMAT),
            presented: None,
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
        self.waiting.clear();
        self.spare.clear();
        self.found = None;
    }

    /// Tells what [`DisplayOptions::automatic`] should go by.
    pub fn set_found(&mut self, found: Option<Lattice>) {
        self.found = found;
    }

    /// Counts the changes along both sides of the captured image, for finding
    /// out how large its pixels are.
    pub fn measure(&mut self, options: &DisplayOptions) -> Result<Option<Changes>> {
        let Some(source) = &self.source else {
            return Ok(None);
        };
        let content = options.content(source.image.size);
        let Size { width, height } = content.size;
        let size = Size::new(width.max(height), 2);
        if self.changes.as_ref().is_none_or(|(i, _)| i.size != size) {
            let usage = vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC;
            let image = Image::new(&self.context, size, CHANGES_FORMAT, 1, usage)?;
            let length = size.width as usize * 2;
            let usage = vk::BufferUsageFlags::TRANSFER_DST;
            self.changes = Some((image, Buffer::new(&self.context, length, usage)?));
        }
        let Some((image, buffer)) = &self.changes else {
            return Ok(None);
        };
        let (context, stages) = (&self.context, &self.stages);
        self.commands.run(|commands| {
            stages.draw_changes(commands, &source.image, content, image);
            copy_to_buffer(context, commands, image, buffer);
            Ok(())
        })?;
        let (columns, rows) = buffer.bytes().split_at(size.width as usize);
        Ok(Some(Changes {
            columns: Side {
                start: content.x as u32,
                counts: columns[..width as usize].to_vec(),
            },
            rows: Side {
                start: content.y as u32,
                counts: rows[..height as usize].to_vec(),
            },
        }))
    }

    /// Takes a new captured frame, instead of any that wait.
    pub fn load(&mut self, frame: SourceFrame) -> Result<()> {
        self.waiting.clear();
        self.spare.clear();
        self.copy_in(frame)
    }

    /// Takes a new captured frame for [`Self::next_source`]. If there are
    /// [`MOST_WAITING`], the oldest is dropped.
    pub fn queue(&mut self, frame: SourceFrame) -> Result<()> {
        if self.waiting.len() >= MOST_WAITING {
            self.spare.extend(self.waiting.pop_front());
        }
        let shown = self.source.take();
        self.source = self.spare.pop();
        let result = self.copy_in(frame);
        let new = std::mem::replace(&mut self.source, shown);
        result?;
        self.waiting.extend(new);
        Ok(())
    }

    /// Goes on by this many of the frames that wait.
    pub fn next_source(&mut self, count: usize) {
        for _ in 0..count {
            if let Some(next) = self.waiting.pop_front() {
                self.spare.extend(self.source.replace(next));
            }
        }
        self.spare.truncate(2);
    }

    fn copy_in(&mut self, frame: SourceFrame) -> Result<()> {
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
        moment: Moment,
        target: Target,
    ) -> Result<Option<Rendered>> {
        let Some(source) = &self.source else {
            return Ok(None);
        };
        let max = self.context.max_image_size();
        if window.is_empty() || window != window.clamped(max) {
            return Ok(None);
        }
        let geometry = Geometry::compute(source.image.size, window, options, self.found, max);
        self.chain
            .resize(geometry.original, geometry.chain_viewport)?;
        let light = Light {
            hdr: target == Target::ReadHdr,
            white: options.white,
        };
        let outputs = if light.hdr {
            &mut self.hdr_outputs
        } else {
            &mut self.outputs
        };
        let Some(slot) = outputs.acquire(window)? else {
            return Ok(None);
        };
        let (output, can_export) = (outputs.image(slot), outputs.can_export());

        let read = target != Target::Export;
        let length = window.width as usize * window.height as usize * 4;
        if read && self.readback.as_ref().is_none_or(|b| b.size < length) {
            let usage = vk::BufferUsageFlags::TRANSFER_DST;
            self.readback = Some(Buffer::new(&self.context, length, usage)?);
        }

        let (stages, chain, readback) = (&self.stages, &mut self.chain, &self.readback);
        let context = &self.context;
        self.commands.run(|commands| {
            let frame = (&source.image, output, &geometry, moment);
            draw(commands, stages, chain, frame, options, light)?;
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
            frame: matches!(target, Target::Export | Target::ExportAndRead)
                .then(|| self.outputs.share(slot))
                .flatten(),
            pixels: self.readback.as_ref().filter(|_| read).map(|b| Pixels {
                size: window,
                data: b.bytes()[..length].to_vec(),
            }),
        }))
    }

    /// Draws one frame straight to a window. Returns how long that took, once
    /// it is on its way to the screen. If it is not, there is nothing to draw
    /// yet or the window has no room for another frame.
    pub fn present(
        &mut self,
        presenter: &mut Presenter,
        options: &DisplayOptions,
        moment: Moment,
    ) -> Result<Option<Duration>> {
        let window = presenter.size();
        self.presented = None;
        let Some(source) = &self.source else {
            return Ok(None);
        };
        let max = self.context.max_image_size();
        if window.is_empty() || window != window.clamped(max) {
            return Ok(None);
        }
        let geometry = Geometry::compute(source.image.size, window, options, self.found, max);
        self.chain
            .resize(geometry.original, geometry.chain_viewport)?;
        let light = Light {
            hdr: presenter.is_hdr(),
            white: options.white,
        };
        let outputs = if light.hdr {
            &mut self.hdr_outputs
        } else {
            &mut self.outputs
        };
        let Some(slot) = outputs.acquire(window)? else {
            return Ok(None);
        };
        let output = outputs.image(slot);
        let (stages, chain) = (&self.stages, &mut self.chain);
        let shown = crate::present::run(presenter, &mut self.commands, |commands| {
            let frame = (&source.image, output, &geometry, moment);
            draw(commands, stages, chain, frame, options, light)?;
            Ok(output)
        })?;
        self.presented = shown.map(|_| (light.hdr, slot));
        Ok(shown)
    }

    /// Sends the last frame to the window once more, without drawing it again.
    pub fn present_again(&mut self, presenter: &mut Presenter) -> Result<Option<Duration>> {
        let Some((hdr, slot)) = self.presented.filter(|(hdr, _)| *hdr == presenter.is_hdr()) else {
            return Ok(None);
        };
        let outputs = if hdr {
            &self.hdr_outputs
        } else {
            &self.outputs
        };
        let output = outputs.image(slot);
        if output.size != presenter.size() {
            return Ok(None);
        }
        crate::present::run(presenter, &mut self.commands, |_| Ok(output))
    }
}

/// Records a whole frame, from the captured image to the finished output.
fn draw(
    commands: vk::CommandBuffer,
    stages: &Stages,
    chain: &mut FilterChain,
    (source, output, geometry, moment): (&Image, &Image, &Geometry, Moment),
    options: &DisplayOptions,
    light: Light,
) -> Result<()> {
    let original = chain.advance(commands, moment)?;
    stages.draw_input(commands, source, original, geometry, options);
    chain.run(commands, moment, light)?;
    let finish = Finish {
        rotated: options.rotated,
        filter: !chain.is_empty(),
        encoding: chain.encoding(light.hdr),
        light,
    };
    stages.draw_composite(commands, chain.picture()?, output, geometry, finish);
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

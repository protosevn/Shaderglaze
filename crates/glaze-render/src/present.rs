//! Shows frames in an X11 window without the help of a toolkit.

use std::ffi::c_void;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use ash::vk;

use crate::context::Context;
use crate::geometry::Size;
use crate::output::OUTPUT_FORMAT;
use crate::resource::{COLOR, Commands, FIRST_LEVEL, Image};

/// How long to wait for a free image. The desktop keeps all of them while it
/// shows something else, and the render thread has more to do than this.
const ACQUIRE_TIMEOUT_NS: u64 = 50_000_000;

/// Some systems say after every frame that the images are not ideal, even if
/// new ones are no better.
const IMPROVE_EVERY: Duration = Duration::from_secs(2);

/// The images of a window, and what is needed to take turns with the desktop.
pub struct Presenter {
    surface: vk::SurfaceKHR,
    swapchain: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    size: Size,
    built: Instant,
    /// Signalled once an image may be drawn to.
    acquired: vk::Semaphore,
    /// Signalled once it was, one for each image: only getting an image back
    /// tells that the desktop is done with its semaphore.
    drawn: Vec<vk::Semaphore>,
    context: Arc<Context>,
}

/// An image that is ours until it is presented.
pub(crate) struct Turn {
    index: u32,
    image: vk::Image,
    pub acquired: vk::Semaphore,
    pub drawn: vk::Semaphore,
}

impl Presenter {
    /// # Safety
    ///
    /// `connection` must be a valid `xcb_connection_t` with a window `window`,
    /// and both must exist for as long as the presenter.
    pub unsafe fn new(
        context: &Arc<Context>,
        connection: *mut c_void,
        window: u32,
    ) -> Result<Self> {
        let Some(present) = &context.present else {
            bail!("this Vulkan driver cannot show pictures in X11 windows");
        };
        let info = vk::XcbSurfaceCreateInfoKHR::default()
            .connection(connection.cast())
            .window(window);
        // SAFETY: promised by the caller.
        let surface = unsafe { present.xcb.create_xcb_surface(&info, None) }?;
        // From here on, dropping it cleans up.
        let mut presenter = Self {
            surface,
            swapchain: vk::SwapchainKHR::null(),
            images: Vec::new(),
            size: Size::default(),
            built: Instant::now(),
            acquired: vk::Semaphore::null(),
            drawn: Vec::new(),
            context: context.clone(),
        };
        // SAFETY: both handles belong to the context.
        let supported = unsafe {
            present.surface.get_physical_device_surface_support(
                context.physical,
                context.family,
                surface,
            )
        }?;
        if !supported {
            bail!(
                "{} cannot show pictures on this display",
                context.gpu().name
            );
        }
        presenter.acquired = presenter.semaphore()?;
        presenter.rebuild()?;
        Ok(presenter)
    }

    pub fn size(&self) -> Size {
        self.size
    }

    fn semaphore(&self) -> Result<vk::Semaphore> {
        let info = vk::SemaphoreCreateInfo::default();
        // SAFETY: the device is alive.
        Ok(unsafe { self.context.device.create_semaphore(&info, None) }?)
    }

    /// Makes images that fit the window as it is now.
    fn rebuild(&mut self) -> Result<()> {
        let context = self.context.clone();
        let present = context.present.as_ref().context("checked in `new`")?;
        let (gpu, surface) = (context.physical, self.surface);
        // SAFETY: the surface belongs to this GPU's instance.
        let (limits, formats, modes) = unsafe {
            let functions = &present.surface;
            (
                functions.get_physical_device_surface_capabilities(gpu, surface)?,
                functions.get_physical_device_surface_formats(gpu, surface)?,
                functions.get_physical_device_surface_present_modes(gpu, surface)?,
            )
        };
        let usage = vk::ImageUsageFlags::TRANSFER_DST;
        if !limits.supported_usage_flags.contains(usage) {
            bail!("the window's images cannot be copied to");
        }
        // The values in the images are already what the screen should get.
        let format = formats
            .iter()
            .find(|f| f.format == OUTPUT_FORMAT)
            .or_else(|| {
                formats
                    .iter()
                    .find(|f| f.format == vk::Format::R8G8B8A8_UNORM)
            })
            .ok_or_else(|| anyhow!("the window has no usable pixel format"))?;
        // Neither tears. The first shows the newest frame instead of queueing,
        // so what is on screen is less old.
        let mode = [vk::PresentModeKHR::MAILBOX, vk::PresentModeKHR::FIFO]
            .into_iter()
            .find(|mode| modes.contains(mode))
            .unwrap_or(vk::PresentModeKHR::FIFO);
        let most = match limits.max_image_count {
            0 => u32::MAX,
            count => count,
        };
        let info = vk::SwapchainCreateInfoKHR::default()
            .surface(surface)
            .min_image_count((limits.min_image_count + 1).min(most))
            .image_format(format.format)
            .image_color_space(format.color_space)
            .image_extent(limits.current_extent)
            .image_array_layers(1)
            .image_usage(usage)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(limits.current_transform)
            .composite_alpha(
                if limits
                    .supported_composite_alpha
                    .contains(vk::CompositeAlphaFlagsKHR::OPAQUE)
                {
                    vk::CompositeAlphaFlagsKHR::OPAQUE
                } else {
                    vk::CompositeAlphaFlagsKHR::INHERIT
                },
            )
            .present_mode(mode)
            .clipped(true)
            .old_swapchain(self.swapchain);
        // SAFETY: `info` is built from what the surface supports. Nothing uses
        // the old images, because every frame is waited for.
        let (swapchain, images) = unsafe {
            let new = present.swapchain.create_swapchain(&info, None)?;
            self.release_images();
            self.swapchain = new;
            (new, present.swapchain.get_swapchain_images(new)?)
        };
        debug_assert_eq!(swapchain, self.swapchain);
        for _ in &images {
            let drawn = self.semaphore()?;
            self.drawn.push(drawn);
        }
        self.images = images;
        self.built = Instant::now();
        self.size = Size::new(limits.current_extent.width, limits.current_extent.height);
        tracing::debug!(size = ?self.size, ?mode, images = self.images.len(), "made a swapchain");
        Ok(())
    }

    /// # Safety
    ///
    /// Nothing may be drawing to the images.
    unsafe fn release_images(&mut self) {
        let device = &self.context.device;
        // SAFETY: presenting may still use the semaphores, so wait for it; the
        // rest is promised by the caller.
        unsafe {
            let _ = device.device_wait_idle();
            for semaphore in self.drawn.drain(..) {
                device.destroy_semaphore(semaphore, None);
            }
            if let Some(present) = &self.context.present {
                present.swapchain.destroy_swapchain(self.swapchain, None);
            }
        }
        self.swapchain = vk::SwapchainKHR::null();
        self.images.clear();
    }

    /// Asks for an image to draw to. `None` means to try again later.
    pub(crate) fn acquire(&mut self) -> Result<Option<Turn>> {
        for _ in 0..2 {
            let present = self.context.present.as_ref().context("checked in `new`")?;
            // SAFETY: the semaphore is unsignalled, because every successful
            // call is followed by a submission that waits for it.
            let result = unsafe {
                present.swapchain.acquire_next_image(
                    self.swapchain,
                    ACQUIRE_TIMEOUT_NS,
                    self.acquired,
                    vk::Fence::null(),
                )
            };
            match result {
                // A swapchain that no longer fits perfectly still works, and
                // presenting it will say so again.
                Ok((index, _)) => {
                    return Ok(Some(Turn {
                        index,
                        image: self.images[index as usize],
                        acquired: self.acquired,
                        drawn: self.drawn[index as usize],
                    }));
                }
                Err(vk::Result::TIMEOUT | vk::Result::NOT_READY) => return Ok(None),
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => self.rebuild()?,
                Err(error) => return Err(error).context("lost the window"),
            }
        }
        Ok(None)
    }

    /// Records copying `picture`, which has the window's size.
    pub(crate) fn copy(&self, commands: vk::CommandBuffer, picture: &Image, turn: &Turn) {
        let context = &self.context;
        picture.transition(commands, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
        let barrier = |from, to, stages: [_; 2], accesses: [_; 2]| {
            vk::ImageMemoryBarrier2::default()
                .src_stage_mask(stages[0])
                .src_access_mask(accesses[0])
                .dst_stage_mask(stages[1])
                .dst_access_mask(accesses[1])
                .old_layout(from)
                .new_layout(to)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(turn.image)
                .subresource_range(COLOR)
        };
        let transfer = vk::PipelineStageFlags2::ALL_TRANSFER;
        let writable = vk::ImageLayout::TRANSFER_DST_OPTIMAL;
        context.pipeline_barrier(
            commands,
            &[barrier(
                vk::ImageLayout::UNDEFINED,
                writable,
                [transfer, transfer],
                [vk::AccessFlags2::NONE, vk::AccessFlags2::TRANSFER_WRITE],
            )],
        );
        let corners = |size: Size| {
            [
                vk::Offset3D::default(),
                vk::Offset3D {
                    x: size.width as i32,
                    y: size.height as i32,
                    z: 1,
                },
            ]
        };
        // A blit, unlike a copy, also reorders the colour channels if needed.
        let region = [vk::ImageBlit::default()
            .src_subresource(FIRST_LEVEL)
            .src_offsets(corners(picture.size))
            .dst_subresource(FIRST_LEVEL)
            .dst_offsets(corners(self.size))];
        // SAFETY: both images are in the layouts given here.
        unsafe {
            context.device.cmd_blit_image(
                commands,
                picture.raw,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                turn.image,
                writable,
                &region,
                vk::Filter::NEAREST,
            );
        }
        context.pipeline_barrier(
            commands,
            &[barrier(
                writable,
                vk::ImageLayout::PRESENT_SRC_KHR,
                [transfer, vk::PipelineStageFlags2::ALL_COMMANDS],
                [vk::AccessFlags2::TRANSFER_WRITE, vk::AccessFlags2::NONE],
            )],
        );
    }

    /// Shows an image that was drawn to.
    pub(crate) fn show(&mut self, turn: &Turn) -> Result<()> {
        match self.context.present(self.swapchain, turn.index, turn.drawn) {
            Ok(true) if self.built.elapsed() > IMPROVE_EVERY => self.rebuild(),
            Ok(_) => Ok(()),
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => self.rebuild(),
            Err(error) => Err(error).context("lost the window"),
        }
    }

    /// Gives an image back after a failure, so the next frame starts fresh.
    pub(crate) fn give_up(&mut self) -> Result<()> {
        // The semaphore is still signalled and nothing will wait for it.
        let fresh = self.semaphore()?;
        // SAFETY: after waiting, nothing uses the old one.
        unsafe {
            let _ = self.context.device.device_wait_idle();
            self.context.device.destroy_semaphore(self.acquired, None);
        }
        self.acquired = fresh;
        self.rebuild()
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        // SAFETY: every frame was waited for, and null handles are ignored.
        unsafe {
            self.release_images();
            self.context.device.destroy_semaphore(self.acquired, None);
            if let Some(present) = &self.context.present {
                present.surface.destroy_surface(self.surface, None);
            }
        }
    }
}

/// Draws and shows one frame. `draw` returns the finished picture.
pub(crate) fn run<'a>(
    presenter: &mut Presenter,
    commands: &mut Commands,
    draw: impl FnOnce(vk::CommandBuffer) -> Result<&'a Image>,
) -> Result<bool> {
    let Some(turn) = presenter.acquire()? else {
        return Ok(false);
    };
    let result = commands.run_between(Some((turn.acquired, turn.drawn)), |buffer| {
        let picture = draw(buffer)?;
        presenter.copy(buffer, picture, &turn);
        Ok(())
    });
    match result {
        Ok(()) => presenter.show(&turn).map(|()| true),
        Err(error) => {
            presenter.give_up()?;
            Err(error)
        }
    }
}

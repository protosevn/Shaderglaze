//! The widget that shows rendered frames, and asks for new ones at the pace of
//! the screen it is on.

use std::cell::{Cell, RefCell};

use glaze_render::{FormatModifier, OutputFrame, Pixels, Size};
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, gsk};

use crate::engine::Refresh;

type DrawRequest = Box<dyn Fn(Size, Refresh)>;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Viewport {
        pub texture: RefCell<Option<gdk::Texture>>,
        pub request: RefCell<Option<DrawRequest>>,
        pub tick: RefCell<Option<gtk::TickCallbackId>>,
        /// A request was made and not answered yet.
        pub waiting: Cell<bool>,
        pub divisor: Cell<u32>,
        /// Refreshes of the screen since the start, and when the last one is
        /// expected, in microseconds.
        pub refreshes: Cell<u64>,
        pub expected: Cell<i64>,
        pub scale_watch: RefCell<Option<(gdk::Surface, glib::SignalHandlerId)>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Viewport {
        const NAME: &'static str = "GlazeViewport";
        type Type = super::Viewport;
        type ParentType = gtk::Widget;

        fn class_init(class: &mut Self::Class) {
            class.set_accessible_role(gtk::AccessibleRole::Img);
        }
    }

    impl ObjectImpl for Viewport {
        fn constructed(&self) {
            self.parent_constructed();
            self.divisor.set(1);
            let widget = self.obj();
            widget.set_hexpand(true);
            widget.set_vexpand(true);
        }
    }

    impl WidgetImpl for Viewport {
        fn realize(&self) {
            self.parent_realize();
            let widget = self.obj();
            if let Some(surface) = widget.native().and_then(|n| n.surface()) {
                let handler = surface.connect_scale_notify(glib::clone!(
                    #[weak]
                    widget,
                    move |_| widget.start()
                ));
                self.scale_watch.replace(Some((surface, handler)));
            }
        }

        fn unrealize(&self) {
            if let Some((surface, handler)) = self.scale_watch.take() {
                surface.disconnect(handler);
            }
            self.parent_unrealize();
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            self.obj().start();
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let Some(texture) = &*self.texture.borrow() else {
                return;
            };
            let scale = self.obj().device_scale();
            let area = graphene::Rect::new(
                0.0,
                0.0,
                (f64::from(texture.width()) / scale) as f32,
                (f64::from(texture.height()) / scale) as f32,
            );
            if scale.fract() == 0.0 {
                // The kind of node that can go to the compositor directly.
                snapshot.append_texture(texture, &area);
            } else {
                // The widget may start between two pixels of the screen. The
                // nearest filter still shows every rendered pixel once, where a
                // linear one would blur scanlines and masks.
                snapshot.append_scaled_texture(texture, gsk::ScalingFilter::Nearest, &area);
            }
        }
    }
}

glib::wrapper! {
    pub struct Viewport(ObjectSubclass<imp::Viewport>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Default for Viewport {
    fn default() -> Self {
        glib::Object::new()
    }
}

impl Viewport {
    /// `request` is called when a frame is wanted. It must be answered with
    /// one of the `show` functions or [`Self::unchanged`].
    pub fn connect_request(&self, request: impl Fn(Size, Refresh) + 'static) {
        self.imp().request.replace(Some(Box::new(request)));
    }

    /// Draws on every n-th refresh only.
    pub fn set_divisor(&self, divisor: u32) {
        self.imp().divisor.set(divisor.max(1));
    }

    fn device_scale(&self) -> f64 {
        self.native()
            .and_then(|n| n.surface())
            .map_or(1.0, |s| s.scale())
    }

    /// The widget's size in pixels of the screen.
    pub fn device_size(&self) -> Size {
        let scale = self.device_scale();
        let pixels = |length: i32| (f64::from(length) * scale).round().max(0.0) as u32;
        Size::new(pixels(self.width()), pixels(self.height()))
    }

    /// Starts asking for frames.
    pub fn start(&self) {
        let imp = self.imp();
        if imp.tick.borrow().is_some() {
            return;
        }
        let tick = self.add_tick_callback(|widget, clock| {
            let imp = widget.imp();
            let (interval, expected) = clock.refresh_info(clock.frame_time());
            let interval = interval.max(1);
            // Some may have passed without a call.
            let passed = (expected - imp.expected.replace(expected) + interval / 2) / interval;
            let refreshes = imp.refreshes.get() + passed.max(1) as u64;
            imp.refreshes.set(refreshes);
            let divisor = imp.divisor.get();
            if refreshes.is_multiple_of(divisor.into()) && !imp.waiting.get() {
                let size = widget.device_size();
                if !size.is_empty()
                    && let Some(request) = &*imp.request.borrow()
                {
                    imp.waiting.set(true);
                    let refresh = Refresh {
                        count: refreshes / u64::from(divisor),
                        rate: 1e6 / interval as f64 / f64::from(divisor),
                    };
                    request(size, refresh);
                }
            }
            glib::ControlFlow::Continue
        });
        imp.tick.replace(Some(tick));
    }

    /// The last frame is still right.
    pub fn unchanged(&self, sleep: bool) {
        let imp = self.imp();
        imp.waiting.set(false);
        if sleep && let Some(tick) = imp.tick.take() {
            tick.remove();
        }
    }

    pub fn clear(&self) {
        self.imp().texture.replace(None);
        self.queue_draw();
    }

    fn show(&self, texture: gdk::Texture) {
        let imp = self.imp();
        imp.waiting.set(false);
        imp.texture.replace(Some(texture));
        self.queue_draw();
    }

    pub fn show_pixels(&self, pixels: Pixels) {
        let stride = pixels.size.width as usize * 4;
        let texture = gdk::MemoryTexture::new(
            pixels.size.width as i32,
            pixels.size.height as i32,
            gdk::MemoryFormat::B8g8r8x8,
            &glib::Bytes::from_owned(pixels.data),
            stride,
        );
        self.show(texture.upcast());
    }

    /// Shows a frame without copying it. Fails if the toolkit cannot import it.
    pub fn show_shared(&self, frame: OutputFrame) -> Result<(), glib::Error> {
        use std::os::fd::AsRawFd;
        let mut builder = gdk::DmabufTextureBuilder::new()
            .set_display(&self.display())
            .set_width(frame.size.width)
            .set_height(frame.size.height)
            .set_fourcc(frame.format.fourcc)
            .set_modifier(frame.format.modifier)
            .set_n_planes(frame.planes.len() as u32);
        for (index, plane) in frame.planes.iter().enumerate() {
            let index = index as u32;
            builder = builder
                .set_offset(index, plane.offset)
                .set_stride(index, plane.stride);
            // SAFETY: the release function below owns the frame, which keeps
            // the descriptor open for as long as the texture exists.
            builder = unsafe { builder.set_fd(index, frame.fd.as_raw_fd()) };
        }
        // SAFETY: as above.
        let built = unsafe { builder.build_with_release_func(move || drop(frame)) };
        match built {
            Ok(texture) => {
                self.show(texture);
                Ok(())
            }
            Err(error) => {
                self.unchanged(false);
                Err(error)
            }
        }
    }
}

/// The dmabuf formats that can be shown on a display.
pub fn accepted_formats(display: &gdk::Display) -> Vec<FormatModifier> {
    let formats = display.dmabuf_formats();
    (0..formats.n_formats())
        .map(|i| {
            let (fourcc, modifier) = formats.format(i);
            FormatModifier { fourcc, modifier }
        })
        .collect()
}

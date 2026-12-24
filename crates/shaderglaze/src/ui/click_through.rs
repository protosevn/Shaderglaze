//! Lets clicks through the window, to whatever is behind it.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{cairo, gdk, glib};

/// Frames between changing the window and making the desktop notice. By then
/// the change has reached it.
const NUDGE_AT: u32 = 3;
const NUDGE_END: u32 = 7;

pub struct ClickThrough {
    window: adw::ApplicationWindow,
    on: Cell<bool>,
    used: Cell<bool>,
    /// What the window's surface was last told.
    applied: Cell<bool>,
    popup: gtk::Popover,
    nudging: Cell<bool>,
}

impl ClickThrough {
    /// `anchor` is a widget in the window that is always visible.
    pub fn new(window: &adw::ApplicationWindow, anchor: &impl IsA<gtk::Widget>) -> Rc<Self> {
        let popup = gtk::Popover::builder()
            .autohide(false)
            .has_arrow(false)
            .can_target(false)
            .can_focus(false)
            .opacity(0.0)
            .pointing_to(&gdk::Rectangle::new(0, 0, 1, 1))
            .build();
        popup.set_parent(anchor);
        anchor.as_ref().connect_destroy(glib::clone!(
            #[weak]
            popup,
            move |_| popup.unparent()
        ));
        let this = Rc::new(Self {
            window: window.clone(),
            on: Cell::new(false),
            used: Cell::new(false),
            applied: Cell::new(false),
            popup,
            nudging: Cell::new(false),
        });
        window.connect_realize(glib::clone!(
            #[weak]
            this,
            move |window| {
                // GTK sets its own region whenever it lays the window out.
                // This runs right after it, before anything is sent.
                if let Some(surface) = window.surface() {
                    let this = Rc::downgrade(&this);
                    surface.connect_layout(move |surface, _, _| {
                        if this.upgrade().is_some_and(|this| this.is_through()) {
                            surface.set_input_region(Some(&cairo::Region::create()));
                        }
                    });
                }
            }
        ));
        // A dialog inside the window has to be clickable.
        window.connect_visible_dialog_notify(glib::clone!(
            #[weak]
            this,
            move |_| this.apply()
        ));
        this
    }

    pub fn is_on(&self) -> bool {
        self.on.get()
    }

    /// Whether it was ever on.
    pub fn was_used(&self) -> bool {
        self.used.get()
    }

    pub fn set(self: &Rc<Self>, on: bool) {
        self.on.set(on);
        if on {
            self.used.set(true);
        }
        self.apply();
    }

    /// The pointer was seen over the window. If clicks should go through, the
    /// desktop has not noticed yet.
    pub fn pointer_seen(self: &Rc<Self>) {
        if self.is_through() {
            self.nudge();
        }
    }

    fn is_through(&self) -> bool {
        self.on.get() && self.window.visible_dialog().is_none()
    }

    fn apply(self: &Rc<Self>) {
        let through = self.is_through();
        if self.applied.replace(through) == through {
            return;
        }
        let Some(surface) = self.window.surface() else {
            return;
        };
        let nothing = cairo::Region::create();
        surface.set_input_region(through.then_some(&nothing));
        // Sends the change, and lets GTK set its own region again.
        self.window.queue_resize();
        self.nudge();
    }

    /// GNOME only looks for the window under the pointer again when the pointer
    /// leaves the one it is in, or when windows come and go. In fullscreen the
    /// pointer cannot leave, so an invisible popup comes and goes instead.
    fn nudge(self: &Rc<Self>) {
        if self.nudging.replace(true) {
            return;
        }
        let this = Rc::downgrade(self);
        let frames = Cell::new(0);
        self.window.add_tick_callback(move |_, _| {
            let Some(this) = this.upgrade() else {
                return glib::ControlFlow::Break;
            };
            frames.set(frames.get() + 1);
            match frames.get() {
                NUDGE_AT => this.popup.popup(),
                NUDGE_END => {
                    this.popup.popdown();
                    this.nudging.set(false);
                    return glib::ControlFlow::Break;
                }
                _ => {}
            }
            glib::ControlFlow::Continue
        });
    }
}

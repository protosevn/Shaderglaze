//! The user interface.

mod click_through;
mod display;
mod launch;
mod library;
mod parameters;
mod preferences;
mod viewport;
mod window;

use std::process::ExitCode;

use adw::prelude::*;
use gtk::{gdk, gio, glib};

use crate::cli::WindowArgs;
use crate::settings::Settings;
use crate::{APP_ID, builtin};

const STYLE: &str = "
.glaze-view { background: black; }
.glaze-view statuspage { color: white; }
";

pub fn run(args: WindowArgs, settings: Settings) -> ExitCode {
    glib::set_application_name("Shaderglaze");
    let app = adw::Application::builder()
        .application_id(APP_ID)
        // Several windows can show different sources, each on its own.
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_startup(|_| {
        gtk::Window::set_default_icon_name(APP_ID);
        if let Some(display) = gdk::Display::default() {
            let provider = gtk::CssProvider::new();
            provider.load_from_string(STYLE);
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            match builtin::install_icon() {
                Ok(folder) => gtk::IconTheme::for_display(&display).add_search_path(folder),
                Err(error) => tracing::warn!("the icon is not available: {error:#}"),
            }
        }
    });
    let start = std::cell::RefCell::new(Some((args, settings)));
    app.connect_activate(move |app| match start.take() {
        Some((args, settings)) => window::open(app, args, settings),
        None => {
            if let Some(window) = app.active_window() {
                window.present();
            }
        }
    });
    // The arguments were handled already.
    app.run_with_args::<&str>(&[]).into()
}

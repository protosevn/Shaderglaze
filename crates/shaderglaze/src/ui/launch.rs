//! The dialog to pick a game to start.

use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use super::window::Window;
use crate::game::{self, Game};

pub fn show(window: &Rc<Window>) {
    let page = adw::PreferencesPage::builder()
        .description(
            "The game starts with the shader over it, and gets the mouse and \
             keyboard. Return here with Alt+Tab.\n\n\
             The first time, your desktop asks what to share: pick the game.",
        )
        .build();
    let dialog = adw::Dialog::builder()
        .title("Launch a Game")
        .content_width(460)
        .content_height(560)
        .build();

    let installed = game::installed();
    let recent = window.settings.borrow().recent_games.clone();
    if !recent.is_empty() {
        let group = adw::PreferencesGroup::builder().title("Recent").build();
        for game in recent {
            let icon = installed.iter().find(|(g, _)| *g == game);
            let icon = icon.and_then(|(_, icon)| icon.clone());
            group.add(&row(window, &dialog, game, icon));
        }
        page.add(&group);
    }

    let other = adw::PreferencesGroup::new();
    let choose = adw::ButtonRow::builder()
        .title("Choose a Program…")
        .start_icon_name("document-open-symbolic")
        .build();
    choose.connect_activated(glib::clone!(
        #[weak]
        window,
        #[weak]
        dialog,
        move |_| {
            dialog.close();
            window.choose_program();
        }
    ));
    other.add(&choose);
    page.add(&other);

    if !installed.is_empty() {
        let group = adw::PreferencesGroup::builder().title("Installed").build();
        for (game, icon) in installed {
            group.add(&row(window, &dialog, game, icon));
        }
        page.add(&group);
    }

    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&page));
    dialog.set_child(Some(&view));
    dialog.present(Some(&window.window));
}

fn row(
    window: &Rc<Window>,
    dialog: &adw::Dialog,
    game: Game,
    icon: Option<gio::Icon>,
) -> adw::ActionRow {
    let row = adw::ActionRow::builder().activatable(true).build();
    // Separately, because the builder sets the title before this takes effect.
    row.set_use_markup(false);
    row.set_title(&game.name);
    let icon = icon.unwrap_or_else(|| gio::ThemedIcon::new("applications-games-symbolic").into());
    let image = gtk::Image::from_gicon(&icon);
    image.set_pixel_size(32);
    row.add_prefix(&image);
    row.connect_activated(glib::clone!(
        #[weak]
        window,
        #[weak]
        dialog,
        move |_| {
            dialog.close();
            window.launch(game.clone());
        }
    ));
    row
}

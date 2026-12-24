//! The preferences dialog.

use std::path::Path;
use std::rc::Rc;

use adw::prelude::*;
use glaze_render::Context;
use gtk::{gio, glib};

use super::window::Window;

pub fn show(window: &Rc<Window>) {
    let page = adw::PreferencesPage::new();
    page.add(&general(window));
    page.add(&folders(window));
    let dialog = adw::PreferencesDialog::new();
    dialog.add(&page);
    dialog.present(Some(&window.window));
}

fn general(window: &Rc<Window>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::new();
    group.add(&gpu_row(window));

    let awake = adw::SwitchRow::builder()
        .title("Keep the screen on")
        .subtitle("While a screen, window or camera is shown")
        .active(window.settings.borrow().keep_awake)
        .build();
    awake.connect_active_notify(glib::clone!(
        #[weak]
        window,
        move |row| {
            window.settings.borrow_mut().keep_awake = row.is_active();
            window.save_settings();
            window.update_inhibitor();
        }
    ));
    group.add(&awake);

    let global = adw::SwitchRow::builder()
        .title("Global shortcuts")
        .subtitle("Control Shaderglaze while using another application")
        .active(window.settings.borrow().global_shortcuts)
        .build();
    global.connect_active_notify(glib::clone!(
        #[weak]
        window,
        move |row| {
            window.settings.borrow_mut().global_shortcuts = row.is_active();
            window.save_settings();
            window.set_global_shortcuts(row.is_active());
        }
    ));
    group.add(&global);

    let has_default = window.settings.borrow().default_profile.is_some();
    let start = adw::ActionRow::builder()
        .title("At startup")
        .subtitle(startup_text(has_default))
        .build();
    let forget = gtk::Button::builder()
        .label("Reset")
        .valign(gtk::Align::Center)
        .sensitive(has_default)
        .tooltip_text("Continue where I left off instead")
        .build();
    forget.connect_clicked(glib::clone!(
        #[weak]
        window,
        #[weak]
        start,
        move |button| {
            window.settings.borrow_mut().default_profile = None;
            window.save_settings();
            start.set_subtitle(startup_text(false));
            button.set_sensitive(false);
        }
    ));
    start.add_suffix(&forget);
    group.add(&start);
    group
}

fn startup_text(has_default: bool) -> &'static str {
    if has_default {
        "Use the saved startup settings"
    } else {
        "Continue where I left off"
    }
}

fn gpu_row(window: &Rc<Window>) -> adw::ComboRow {
    let names: Vec<String> = Context::available_gpus()
        .unwrap_or_default()
        .into_iter()
        .map(|gpu| gpu.name)
        .collect();
    let list = gtk::StringList::new(&["Automatic"]);
    for name in &names {
        list.append(name);
    }
    let current = &window.settings.borrow().gpu;
    let selected = names
        .iter()
        .position(|name| !current.is_empty() && name.contains(current.as_str()));
    let row = adw::ComboRow::builder()
        .title("Graphics card")
        .subtitle("Takes effect after a restart")
        .model(&list)
        .selected(selected.map_or(0, |i| i as u32 + 1))
        .build();
    row.connect_selected_notify(glib::clone!(
        #[weak]
        window,
        move |row| {
            let index = (row.selected() as usize).checked_sub(1);
            let name = index.and_then(|i| names.get(i)).cloned();
            window.settings.borrow_mut().gpu = name.unwrap_or_default();
            window.save_settings();
        }
    ));
    row
}

fn folders(window: &Rc<Window>) -> adw::PreferencesGroup {
    let add = gtk::Button::builder()
        .icon_name("list-add-symbolic")
        .tooltip_text("Add a folder")
        .css_classes(["flat"])
        .build();
    let group = adw::PreferencesGroup::builder()
        .title("Shader folders")
        .description("Searched in addition to RetroArch's folders and installed packages.")
        .header_suffix(&add)
        .build();
    let list = window.settings.borrow().shader_folders.clone();
    for folder in &list {
        group.add(&folder_row(window, &group, folder));
    }
    add.connect_clicked(glib::clone!(
        #[weak]
        window,
        #[weak]
        group,
        move |_| {
            let dialog = gtk::FileDialog::builder()
                .title("Add Shader Folder")
                .build();
            let parent = window.window.clone();
            glib::spawn_future_local(async move {
                let Ok(file) = dialog.select_folder_future(Some(&parent)).await else {
                    return;
                };
                let Some(path) = file.path() else {
                    return;
                };
                if window.settings.borrow().shader_folders.contains(&path) {
                    return;
                }
                group.add(&folder_row(&window, &group, &path));
                window.settings.borrow_mut().shader_folders.push(path);
                window.save_settings();
                window.rescan_library();
            });
        }
    ));
    group
}

fn folder_row(window: &Rc<Window>, group: &adw::PreferencesGroup, folder: &Path) -> adw::ActionRow {
    let shown = gio::File::for_path(folder).parse_name();
    let row = adw::ActionRow::builder()
        .title(glib::markup_escape_text(&shown))
        .build();
    let remove = gtk::Button::builder()
        .icon_name("list-remove-symbolic")
        .tooltip_text("Stop using this folder")
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    let folder = folder.to_owned();
    remove.connect_clicked(glib::clone!(
        #[weak]
        window,
        #[weak]
        group,
        #[weak]
        row,
        move |_| {
            window
                .settings
                .borrow_mut()
                .shader_folders
                .retain(|f| *f != folder);
            window.save_settings();
            window.rescan_library();
            group.remove(&row);
        }
    ));
    row.add_suffix(&remove);
    row
}

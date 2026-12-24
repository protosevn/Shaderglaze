//! The list of shaders, with search and favourites.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use glaze_shader::{Library, LibraryEntry};
use gtk::glib::BoxedAnyObject;
use gtk::{gio, glib, pango};

struct Item {
    entry: LibraryEntry,
    favorite: Cell<bool>,
}

pub fn id_of(entry: &LibraryEntry) -> String {
    format!("{}/{}", entry.category, entry.name)
}

fn item(object: &glib::Object) -> std::cell::Ref<'_, Item> {
    object
        .downcast_ref::<BoxedAnyObject>()
        .expect("the list only holds these")
        .borrow()
}

/// What the page tells the window about.
pub struct Callbacks {
    pub selected: Box<dyn Fn(PathBuf)>,
    /// Flips a favourite and returns its new state.
    pub favorite: Box<dyn Fn(&str) -> bool>,
}

pub struct LibraryPage {
    pub root: gtk::Box,
    /// Filled by the window with the offer to download more shaders.
    pub footer: gtk::Box,
    search: gtk::SearchEntry,
    store: gio::ListStore,
    selection: gtk::SingleSelection,
    list: gtk::ListView,
    /// Set while the selection is changed by the program and not the user.
    quiet: Rc<Cell<bool>>,
}

impl LibraryPage {
    pub fn new(callbacks: Callbacks) -> Self {
        let callbacks = Rc::new(callbacks);
        let search = gtk::SearchEntry::builder()
            .placeholder_text("Search shaders")
            .hexpand(true)
            .build();
        let favorites = gtk::ToggleButton::builder()
            .icon_name("starred-symbolic")
            .tooltip_text("Show favourites only")
            .css_classes(["flat"])
            .build();
        let bar = gtk::Box::builder()
            .spacing(6)
            .margin_start(12)
            .margin_end(12)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        bar.append(&search);
        bar.append(&favorites);

        let query = Rc::new(RefCell::new(String::new()));
        let filter = gtk::CustomFilter::new({
            let (query, favorites) = (query.clone(), favorites.clone());
            move |object| {
                let item = item(object);
                (!favorites.is_active() || item.favorite.get())
                    && item.entry.matches(&query.borrow())
            }
        });
        let store = gio::ListStore::new::<BoxedAnyObject>();
        let filtered = gtk::FilterListModel::new(Some(store.clone()), Some(filter.clone()));
        // The library is sorted already; this only marks where categories end.
        let sections = gtk::CustomSorter::new(|a, b| {
            let (a, b) = (item(a), item(b));
            let key = |i: &Item| i.entry.category.to_lowercase();
            key(&a).cmp(&key(&b)).into()
        });
        let grouped = gtk::SortListModel::builder()
            .model(&filtered)
            .section_sorter(&sections)
            .build();
        let selection = gtk::SingleSelection::builder()
            .model(&grouped)
            .autoselect(false)
            .can_unselect(true)
            .build();
        let list = gtk::ListView::builder()
            .model(&selection)
            .factory(&row_factory(callbacks.clone()))
            .header_factory(&header_factory())
            .css_classes(["navigation-sidebar"])
            .tab_behavior(gtk::ListTabBehavior::Item)
            .build();

        let empty = adw::StatusPage::builder()
            .icon_name("edit-find-symbolic")
            .title("No Shaders Found")
            .css_classes(["compact"])
            .build();
        let stack = gtk::Stack::builder().vexpand(true).build();
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&list)
            .build();
        stack.add_child(&scroller);
        stack.add_child(&empty);
        selection.connect_items_changed(glib::clone!(
            #[weak]
            stack,
            #[weak]
            scroller,
            #[weak]
            empty,
            move |model, _, _, _| {
                if model.n_items() == 0 {
                    stack.set_visible_child(&empty);
                } else {
                    stack.set_visible_child(&scroller);
                }
            }
        ));

        search.connect_search_changed(glib::clone!(
            #[strong]
            filter,
            #[weak]
            list,
            move |entry| {
                query.replace(entry.text().into());
                filter.changed(gtk::FilterChange::Different);
                // The best place to continue is the first result.
                if list.model().is_some_and(|m| m.n_items() > 0) {
                    list.scroll_to(0, gtk::ListScrollFlags::NONE, None);
                }
            }
        ));
        favorites.connect_toggled(move |_| filter.changed(gtk::FilterChange::Different));

        let quiet = Rc::new(Cell::new(false));
        selection.connect_selected_item_notify({
            let quiet = quiet.clone();
            move |selection| {
                if !quiet.get()
                    && let Some(object) = selection.selected_item()
                {
                    let path = item(&object).entry.path.clone();
                    (callbacks.selected)(path);
                }
            }
        });

        let footer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&bar);
        root.append(&stack);
        root.append(&footer);
        Self {
            root,
            footer,
            search,
            store,
            selection,
            list,
            quiet,
        }
    }

    fn quietly(&self, change: impl FnOnce()) {
        self.quiet.set(true);
        change();
        self.quiet.set(false);
    }

    pub fn set_library(&self, library: &Library, favorites: &[String]) {
        let items: Vec<_> = library
            .entries
            .iter()
            .map(|entry| {
                BoxedAnyObject::new(Item {
                    favorite: Cell::new(favorites.contains(&id_of(entry))),
                    entry: entry.clone(),
                })
            })
            .collect();
        self.quietly(|| self.store.splice(0, self.store.n_items(), &items));
    }

    /// Marks the shader in use, without loading it.
    pub fn select(&self, path: Option<&Path>) {
        let position = path.and_then(|path| {
            (0..self.selection.n_items()).find(|&i| {
                self.selection
                    .item(i)
                    .is_some_and(|object| item(&object).entry.path == path)
            })
        });
        self.quietly(|| match position {
            Some(position) if self.selection.selected() != position => {
                self.list
                    .scroll_to(position, gtk::ListScrollFlags::SELECT, None);
            }
            Some(_) => {}
            None => self.selection.set_selected(gtk::INVALID_LIST_POSITION),
        });
    }

    /// Loads a neighbour of the current shader in the visible list.
    pub fn step(&self, forward: bool) {
        let count = self.selection.n_items();
        if count == 0 {
            return;
        }
        let next = match self.selection.selected() {
            gtk::INVALID_LIST_POSITION if forward => 0,
            gtk::INVALID_LIST_POSITION => count - 1,
            current if forward => (current + 1) % count,
            current => (current + count - 1) % count,
        };
        self.list
            .scroll_to(next, gtk::ListScrollFlags::SELECT, None);
    }

    pub fn random(&self) {
        let count = self.selection.n_items();
        if count > 0 {
            let next = glib::random_int_range(0, count as i32) as u32;
            self.list
                .scroll_to(next, gtk::ListScrollFlags::SELECT, None);
        }
    }

    pub fn focus_search(&self) {
        self.search.grab_focus();
    }
}

fn header_factory() -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, object| {
        let header = object.downcast_ref::<gtk::ListHeader>().expect("a header");
        let label = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::Middle)
            .margin_start(6)
            .css_classes(["heading", "dim-label"])
            .build();
        header.set_child(Some(&label));
    });
    factory.connect_bind(|_, object| {
        let header = object.downcast_ref::<gtk::ListHeader>().expect("a header");
        if let (Some(label), Some(object)) =
            (header.child().and_downcast::<gtk::Label>(), header.item())
        {
            label.set_label(&item(&object).entry.category.replace('/', " › "));
        }
    });
    factory
}

fn row_factory(callbacks: Rc<Callbacks>) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, object| {
        let list_item = object.downcast_ref::<gtk::ListItem>().expect("a list item");
        let label = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        let star = gtk::Button::builder()
            .css_classes(["flat", "circular"])
            .valign(gtk::Align::Center)
            .focusable(false)
            .build();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.append(&label);
        row.append(&star);
        list_item.set_child(Some(&row));
        star.connect_clicked(glib::clone!(
            #[weak]
            list_item,
            #[strong]
            callbacks,
            move |star| {
                if let Some(object) = list_item.item() {
                    let item = item(&object);
                    item.favorite.set((callbacks.favorite)(&id_of(&item.entry)));
                    show_star(star, item.favorite.get());
                }
            }
        ));
    });
    factory.connect_bind(|_, object| {
        let list_item = object.downcast_ref::<gtk::ListItem>().expect("a list item");
        let (Some(row), Some(object)) = (list_item.child(), list_item.item()) else {
            return;
        };
        let item = item(&object);
        if let Some(label) = row.first_child().and_downcast::<gtk::Label>() {
            label.set_label(&item.entry.name);
            label.set_tooltip_text(Some(&item.entry.name));
        }
        if let Some(star) = row.last_child().and_downcast::<gtk::Button>() {
            show_star(&star, item.favorite.get());
        }
    });
    factory
}

fn show_star(button: &gtk::Button, favorite: bool) {
    let (icon, tooltip) = if favorite {
        ("starred-symbolic", "Remove from favourites")
    } else {
        ("non-starred-symbolic", "Add to favourites")
    };
    button.set_icon_name(icon);
    button.set_tooltip_text(Some(tooltip));
}

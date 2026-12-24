//! Sliders for a shader's parameters. Some shaders have hundreds, so rows are
//! recycled by a list view.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use glaze_shader::Parameter;
use gtk::glib::BoxedAnyObject;
use gtk::subclass::prelude::*;
use gtk::{gio, glib, pango};

use crate::engine::ShaderParameter;

struct Item {
    info: Parameter,
    value: gtk::Adjustment,
}

fn item(object: &glib::Object) -> std::cell::Ref<'_, Item> {
    object
        .downcast_ref::<BoxedAnyObject>()
        .expect("the list only holds these")
        .borrow()
}

/// Decimals needed to show multiples of `step`.
fn digits(step: f32) -> u32 {
    let step = f64::from(step.abs());
    (0..5)
        .find(|&digits| {
            let scaled = step * 10f64.powi(digits);
            scaled > 0.5 && (scaled - scaled.round()).abs() < 1e-3
        })
        .unwrap_or(3) as u32
}

/// Headings are often decorated for lists that can only show plain text.
fn heading(description: &str) -> &str {
    description.trim_matches(|c: char| c.is_whitespace() || "[]-=_*#~:<>.|/+".contains(c))
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct ParameterRow {
        pub label: gtk::Label,
        pub reset: gtk::Button,
        pub spin: gtk::SpinButton,
        pub scale: gtk::Scale,
        pub bound: RefCell<Option<(gtk::Adjustment, glib::SignalHandlerId, f64)>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ParameterRow {
        const NAME: &'static str = "GlazeParameterRow";
        type Type = super::ParameterRow;
        type ParentType = gtk::Box;
    }

    impl ObjectImpl for ParameterRow {
        fn constructed(&self) {
            self.parent_constructed();
            let row = self.obj();
            row.set_orientation(gtk::Orientation::Vertical);
            row.set_margin_top(4);
            row.set_margin_bottom(4);

            self.label.set_xalign(0.0);
            self.label.set_hexpand(true);
            self.label.set_ellipsize(pango::EllipsizeMode::End);
            self.reset.set_icon_name("edit-undo-symbolic");
            self.reset.set_tooltip_text(Some("Reset to default"));
            self.reset.add_css_class("flat");
            self.spin.set_width_chars(5);
            self.spin.set_valign(gtk::Align::Center);
            self.spin.set_numeric(true);
            self.scale.set_hexpand(true);
            for widget in [
                self.spin.upcast_ref::<gtk::Widget>(),
                self.scale.upcast_ref(),
            ] {
                ignore_scrolling(widget);
            }

            let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            top.append(&self.label);
            top.append(&self.reset);
            let bottom = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            bottom.append(&self.scale);
            bottom.append(&self.spin);
            row.append(&top);
            row.append(&bottom);

            self.reset.connect_clicked(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    let bound = this.bound.borrow();
                    let target = bound.as_ref().map(|(a, _, default)| (a.clone(), *default));
                    // Changing the value calls back into this row.
                    drop(bound);
                    if let Some((adjustment, default)) = target {
                        adjustment.set_value(default);
                    }
                }
            ));
        }
    }

    impl WidgetImpl for ParameterRow {}
    impl BoxImpl for ParameterRow {}
}

/// Scrolling the list must not change whatever passes under the pointer.
fn ignore_scrolling(widget: &gtk::Widget) {
    let controllers = widget.observe_controllers();
    for controller in controllers.iter::<glib::Object>().flatten() {
        if let Ok(scroll) = controller.downcast::<gtk::EventControllerScroll>() {
            scroll.set_propagation_phase(gtk::PropagationPhase::None);
        }
    }
}

glib::wrapper! {
    pub struct ParameterRow(ObjectSubclass<imp::ParameterRow>)
        @extends gtk::Box, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Orientable;
}

impl ParameterRow {
    fn bind(&self, item: &Item) {
        let imp = self.imp();
        let info = &item.info;
        let is_heading = info.is_heading();
        let text = if is_heading {
            heading(&info.description)
        } else {
            info.description.trim()
        };
        imp.label.set_label(text);
        imp.label.set_tooltip_text(
            (!is_heading)
                .then(|| format!("{text}\n{}", info.name))
                .as_deref(),
        );
        for control in [
            imp.reset.upcast_ref::<gtk::Widget>(),
            imp.spin.upcast_ref(),
            imp.scale.upcast_ref(),
        ] {
            control.set_visible(!is_heading);
        }
        if is_heading {
            imp.label.add_css_class("heading");
            return;
        }
        imp.label.remove_css_class("heading");

        let decimals = digits(info.step);
        imp.spin.set_adjustment(&item.value);
        imp.spin.set_digits(decimals);
        imp.scale.set_adjustment(&item.value);
        imp.scale.set_round_digits(decimals as i32);
        imp.spin
            .update_property(&[gtk::accessible::Property::Label(text)]);
        imp.scale
            .update_property(&[gtk::accessible::Property::Label(text)]);

        let default = f64::from(info.default);
        let reset = &imp.reset;
        let show = move |reset: &gtk::Button, value: f64| {
            let changed = (value - default).abs() > 1e-6;
            reset.set_opacity(if changed { 1.0 } else { 0.0 });
            reset.set_sensitive(changed);
        };
        show(reset, item.value.value());
        let handler = item.value.connect_value_changed(glib::clone!(
            #[weak]
            reset,
            move |adjustment| show(&reset, adjustment.value())
        ));
        imp.bound
            .replace(Some((item.value.clone(), handler, default)));
    }

    fn unbind(&self) {
        if let Some((adjustment, handler, _)) = self.imp().bound.take() {
            adjustment.disconnect(handler);
        }
    }
}

/// Told the name and new value of a parameter.
type OnChange = Rc<dyn Fn(&str, f32)>;

pub struct ParametersPage {
    pub root: gtk::Stack,
    store: gio::ListStore,
    list: gtk::Widget,
    empty: adw::StatusPage,
    changed: OnChange,
}

impl ParametersPage {
    pub fn new(changed: impl Fn(&str, f32) + 'static) -> Self {
        let search = gtk::SearchEntry::builder()
            .placeholder_text("Search parameters")
            .hexpand(true)
            .build();
        let defaults = gtk::Button::builder()
            .label("Defaults")
            .tooltip_text("Reset all parameters")
            .build();
        let bar = gtk::Box::builder()
            .spacing(6)
            .margin_start(12)
            .margin_end(12)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        bar.append(&search);
        bar.append(&defaults);

        let query = Rc::new(RefCell::new(String::new()));
        let filter = gtk::CustomFilter::new({
            let query = query.clone();
            move |object| {
                let query = query.borrow();
                let info = &item(object).info;
                query.is_empty()
                    || (!info.is_heading()
                        && (info.description.to_lowercase().contains(&*query)
                            || info.name.to_lowercase().contains(&*query)))
            }
        });
        search.connect_search_changed(glib::clone!(
            #[strong]
            filter,
            move |entry| {
                query.replace(entry.text().to_lowercase());
                filter.changed(gtk::FilterChange::Different);
            }
        ));

        let store = gio::ListStore::new::<BoxedAnyObject>();
        defaults.connect_clicked(glib::clone!(
            #[weak]
            store,
            move |_| {
                for object in store.iter::<glib::Object>().flatten() {
                    // Clones let go of the item before its value changes.
                    let (adjustment, default) = {
                        let item = item(&object);
                        (item.value.clone(), item.info.default)
                    };
                    adjustment.set_value(default.into());
                }
            }
        ));

        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, object| {
            let list_item = object.downcast_ref::<gtk::ListItem>().expect("a list item");
            list_item.set_child(Some(&glib::Object::new::<ParameterRow>()));
            list_item.set_activatable(false);
            list_item.set_focusable(false);
        });
        let row_of = |object: &glib::Object| {
            let list_item = object.downcast_ref::<gtk::ListItem>()?;
            Some((
                list_item.child().and_downcast::<ParameterRow>()?,
                list_item.item()?,
            ))
        };
        factory.connect_bind(move |_, object| {
            if let Some((row, object)) = row_of(object) {
                row.bind(&item(&object));
            }
        });
        factory.connect_unbind(move |_, object| {
            if let Some((row, _)) = row_of(object) {
                row.unbind();
            }
        });
        let filtered = gtk::FilterListModel::new(Some(store.clone()), Some(filter));
        let list = gtk::ListView::builder()
            .model(&gtk::NoSelection::new(Some(filtered)))
            .factory(&factory)
            .css_classes(["navigation-sidebar"])
            .build();
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&list)
            .build();
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&bar);
        content.append(&scroller);

        let empty = adw::StatusPage::builder()
            .icon_name("preferences-other-symbolic")
            .title("No Parameters")
            .css_classes(["compact"])
            .build();
        let root = gtk::Stack::new();
        root.add_child(&empty);
        root.add_child(&content);
        let page = Self {
            root,
            store,
            list: content.upcast(),
            empty,
            changed: Rc::new(changed),
        };
        page.set(&[]);
        page
    }

    pub fn set(&self, parameters: &[ShaderParameter]) {
        let items: Vec<_> = parameters
            .iter()
            .map(|parameter| {
                let info = parameter.info.clone();
                let step = if info.step > 0.0 { info.step } else { 0.01 };
                let value = gtk::Adjustment::new(
                    parameter.value.into(),
                    // Presets may go beyond the range the author gave.
                    info.min.min(parameter.value).into(),
                    info.max.max(parameter.value).into(),
                    step.into(),
                    f64::from(step) * 10.0,
                    0.0,
                );
                let (changed, name) = (self.changed.clone(), info.name.clone());
                value.connect_value_changed(move |a| changed(&name, a.value() as f32));
                BoxedAnyObject::new(Item { info, value })
            })
            .collect();
        self.store.splice(0, self.store.n_items(), &items);
        if parameters.is_empty() {
            self.empty
                .set_description(Some("This shader has nothing to adjust."));
            self.root.set_visible_child(&self.empty);
        } else {
            self.root.set_visible_child(&self.list);
        }
    }

    /// The parameters that differ from their defaults.
    pub fn overrides(&self) -> Vec<(String, f32)> {
        self.store
            .iter::<glib::Object>()
            .flatten()
            .filter_map(|object| {
                let item = item(&object);
                let value = item.value.value() as f32;
                let changed = !item.info.is_heading() && (value - item.info.default).abs() > 1e-6;
                changed.then(|| (item.info.name.clone(), value))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_follow_the_step() {
        for (step, expected) in [
            (1.0, 0),
            (5.0, 0),
            (0.5, 1),
            (0.05, 2),
            (0.025, 3),
            (0.001, 3),
        ] {
            assert_eq!(digits(step), expected, "{step}");
        }
        assert_eq!(digits(0.0), 3);
    }

    #[test]
    fn headings_lose_their_decoration() {
        assert_eq!(heading("[ --- Beam & Mask --- ]:"), "Beam & Mask");
        assert_eq!(heading("  "), "");
    }
}

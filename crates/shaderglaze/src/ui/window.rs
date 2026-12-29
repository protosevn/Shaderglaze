//! The main window: connects the pages, the render thread and the actions.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gdk_wayland::WaylandToplevel;
use glaze_capture::{Camera, CaptureRequest};
use glaze_render::{DisplayOptions, PartUse, Size};
use glaze_shader::Library;
use gtk::{gdk, gio, glib};

use super::click_through::ClickThrough;
use super::display::DisplayPage;
use super::launch;
use super::library::{self, LibraryPage};
use super::parameters::ParametersPage;
use super::preferences;
use super::viewport::{Viewport, accepted_formats};
use crate::above;
use crate::between::Named;
use crate::cli::{FileKind, WindowArgs, kind_of};
use crate::engine::{Closed, Command, Engine, Event, Frame};
use crate::game::{Game, Running};
use crate::hdr::Hdr;
use crate::hotkeys::{self, Hotkeys};
use crate::overlay::{HdrTarget, OverlayTarget};
use crate::parts::{Parts, Verdict};
use crate::profile::{self, Profile, ShaderRef};
use crate::settings::Settings;
use crate::{APP_ID, builtin, download};

/// A shader that was turned off, with the parameters it had.
type ParkedShader = (PathBuf, Vec<(String, f32)>);

/// How long the pointer and the header bar stay visible in fullscreen.
const HIDE_AFTER: Duration = Duration::from_millis(2000);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    None,
    Screen,
    /// A game that was started here, by its name.
    Game(String),
    Camera(Camera),
    Image(PathBuf),
    TestPattern,
}

impl Source {
    fn is_live(&self) -> bool {
        matches!(self, Self::Screen | Self::Game(_) | Self::Camera(_))
    }
}

/// How the mouse and keyboard get to the game while its picture is in front.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Through {
    /// They do not.
    Off,
    /// The render thread was asked for an overlay.
    Opening,
    /// The picture is on the overlay. Once the window has stepped `aside`,
    /// coming back to it ends this.
    Overlay { aside: bool },
    /// There can be no overlay here, so this window lets clicks through.
    Window,
}

/// How far a game is that was started here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Launch {
    /// Its gamescope is watched for a first picture.
    Starting,
    /// The desktop was asked to capture its window.
    Asking,
    /// The capture that stays is about to show something.
    Opening,
    Shown,
}

pub struct Window {
    pub window: adw::ApplicationWindow,
    app: adw::Application,
    engine: Engine,
    pub settings: RefCell<Settings>,
    library: RefCell<Library>,

    toasts: adw::ToastOverlay,
    toolbar: adw::ToolbarView,
    split: adw::OverlaySplitView,
    header: adw::HeaderBar,
    title: adw::WindowTitle,
    content: gtk::Stack,
    welcome: adw::StatusPage,
    viewport: Viewport,
    pages: adw::ViewStack,
    library_page: LibraryPage,
    parameters_page: ParametersPage,
    display_page: DisplayPage,
    cameras_menu: gio::Menu,
    recent_menu: gio::Menu,

    source: RefCell<Source>,
    source_size: Cell<Option<Size>>,
    /// The shader that is running, and the one being loaded.
    shader: RefCell<Option<PathBuf>>,
    wanted_shader: RefCell<Option<PathBuf>>,
    /// Brought back when the shader is turned on again.
    parked_shader: RefCell<Option<ParkedShader>>,
    profile_path: RefCell<Option<PathBuf>>,
    cursor: Cell<bool>,
    frames: Cell<u32>,
    inhibitor: Cell<u32>,
    /// Lets the desktop put its dialogs in front of this window.
    handle: Rc<RefCell<Option<String>>>,
    hotkeys: RefCell<Option<Hotkeys>>,
    sidebar_before_fullscreen: Cell<bool>,
    through: Cell<Through>,
    click_through: Rc<ClickThrough>,
    /// Click-through brought the window to fullscreen, and ends it as well.
    borrowed_fullscreen: Cell<bool>,
    /// Click-through ended because its source did, so the next one gets it.
    resume_click_through: Cell<bool>,
    /// The game that was started here, by the process ID of its gamescope.
    game: Cell<Option<(u32, Launch)>>,
    /// Its window, if other windows can be put on top of that.
    game_window: RefCell<Option<Named>>,
    /// The game from the command line. This window closes along with it.
    companion: Cell<Option<u32>>,
    hide_timer: RefCell<Option<glib::SourceId>>,
    downloading: Cell<bool>,
    /// The last message that is replaced instead of waited for.
    /// These are gone as soon as they no longer show.
    brief_toast: glib::WeakRef<adw::Toast>,
    click_hint: glib::WeakRef<adw::Toast>,
}

pub fn open(app: &adw::Application, args: WindowArgs, settings: Settings) {
    let display = gdk::Display::default().expect("GTK is running, so there is a display");
    let gpu = args
        .gpu
        .clone()
        .or_else(|| (!settings.gpu.is_empty()).then(|| settings.gpu.clone()));
    let (engine, events) = Engine::start(gpu, accepted_formats(&display));
    let library = crate::scan_library(&settings.shader_folders);
    let this = Window::new(app, engine, settings, library);
    this.add_actions();
    this.add_shortcuts();
    this.watch_window();
    this.show_library();
    this.update_recent_menu();
    this.update_state();
    glib::spawn_future_local(glib::clone!(
        #[weak]
        this,
        async move {
            while let Ok(event) = events.recv().await {
                this.on_event(event);
            }
        }
    ));
    glib::timeout_add_local(
        Duration::from_secs(1),
        glib::clone!(
            #[weak]
            this,
            #[upgrade_or]
            glib::ControlFlow::Break,
            move || {
                this.update_title();
                this.frames.set(0);
                glib::ControlFlow::Continue
            }
        ),
    );
    if this.settings.borrow().global_shortcuts {
        this.set_global_shortcuts(true);
    }
    this.start(args);
    this.window.present();
    // Dropping the last reference ends the render thread, so the window's
    // closing decides how long everything lives.
    this.window.connect_destroy({
        let keep = RefCell::new(Some(this.clone()));
        move |_| drop(keep.take())
    });
}

fn menu(items: &[(&str, &str)]) -> gio::Menu {
    let menu = gio::Menu::new();
    for (label, action) in items {
        menu.append(Some(label), Some(action));
    }
    menu
}

fn icon_button(icon: &str, tooltip: &str, action: &str) -> gtk::Button {
    gtk::Button::builder()
        .icon_name(icon)
        .tooltip_text(tooltip)
        .action_name(action)
        .build()
}

fn display_name(path: &Path) -> String {
    path.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

impl Window {
    fn new(
        app: &adw::Application,
        engine: Engine,
        settings: Settings,
        library: Library,
    ) -> Rc<Self> {
        Rc::new_cyclic(|weak: &std::rc::Weak<Self>| {
            let library_page = LibraryPage::new(library::Callbacks {
                selected: Box::new({
                    let weak = weak.clone();
                    move |path| {
                        if let Some(this) = weak.upgrade() {
                            this.load_shader(Some(path), Vec::new());
                        }
                    }
                }),
                favorite: Box::new({
                    let weak = weak.clone();
                    move |id| {
                        weak.upgrade().is_some_and(|this| {
                            let on = this.settings.borrow_mut().toggle_favorite(id);
                            this.save_settings();
                            on
                        })
                    }
                }),
            });
            let parameters_page = ParametersPage::new({
                let weak = weak.clone();
                move |name, value| {
                    if let Some(this) = weak.upgrade() {
                        this.engine
                            .send(Command::SetParameter(name.to_owned(), value));
                    }
                }
            });
            let display_page = DisplayPage::new({
                let weak = weak.clone();
                move || {
                    if let Some(this) = weak.upgrade() {
                        this.apply_display();
                    }
                }
            });

            let viewport = Viewport::default();
            viewport.connect_request({
                let weak = weak.clone();
                move |window, refresh| {
                    if let Some(this) = weak.upgrade() {
                        this.engine.send(Command::Draw { window, refresh });
                    }
                }
            });
            let offload = gtk::GraphicsOffload::builder()
                .child(&viewport)
                .black_background(true)
                .build();

            let welcome = welcome_page();
            let content = gtk::Stack::builder()
                .css_classes(["glaze-view"])
                .hhomogeneous(false)
                .vhomogeneous(false)
                .build();
            content.add_child(&welcome);
            content.add_child(&offload);

            let pages = adw::ViewStack::new();
            pages.add_titled_with_icon(
                &library_page.root,
                Some("shaders"),
                "Shaders",
                "applications-graphics-symbolic",
            );
            pages.add_titled_with_icon(
                &parameters_page.root,
                Some("parameters"),
                "Parameters",
                "preferences-other-symbolic",
            );
            pages.add_titled_with_icon(
                &display_page.root,
                Some("display"),
                "Display",
                "video-display-symbolic",
            );
            let switcher = adw::ViewSwitcher::builder()
                .stack(&pages)
                .policy(adw::ViewSwitcherPolicy::Narrow)
                .margin_start(6)
                .margin_end(6)
                .margin_top(6)
                .build();
            let sidebar = adw::ToolbarView::builder().content(&pages).build();
            sidebar.add_top_bar(&switcher);

            let split = adw::OverlaySplitView::builder()
                .content(&content)
                .sidebar(&sidebar)
                .sidebar_position(gtk::PackType::End)
                .show_sidebar(settings.show_sidebar)
                .min_sidebar_width(300.0)
                .max_sidebar_width(400.0)
                .sidebar_width_fraction(0.3)
                .build();

            let cameras_menu = gio::Menu::new();
            let recent_menu = gio::Menu::new();
            let title = adw::WindowTitle::new("Shaderglaze", "");
            let header = adw::HeaderBar::builder().title_widget(&title).build();
            let optional = fill_header(&header, &cameras_menu, &recent_menu);

            let toasts = adw::ToastOverlay::new();
            toasts.set_child(Some(&split));
            let toolbar = adw::ToolbarView::builder().content(&toasts).build();
            toolbar.add_top_bar(&header);
            let window = adw::ApplicationWindow::builder()
                .application(app)
                .title("Shaderglaze")
                .default_width(settings.window_width)
                .default_height(settings.window_height)
                .width_request(360)
                .height_request(294)
                .content(&toolbar)
                .build();
            // On a narrow window the sidebar goes over the picture.
            let narrow = adw::Breakpoint::new(
                adw::BreakpointCondition::parse("max-width: 700sp").expect("a valid condition"),
            );
            narrow.add_setter(&split, "collapsed", Some(&true.to_value()));
            window.add_breakpoint(narrow);
            // Even narrower, only the buttons that open something fit. Just
            // one breakpoint applies at a time, so this repeats the other.
            let tiny = adw::Breakpoint::new(
                adw::BreakpointCondition::parse("max-width: 520sp").expect("a valid condition"),
            );
            tiny.add_setter(&split, "collapsed", Some(&true.to_value()));
            for button in &optional {
                tiny.add_setter(button, "visible", Some(&false.to_value()));
            }
            window.add_breakpoint(tiny);
            let click_through = ClickThrough::new(&window, &toolbar);

            Self {
                window,
                app: app.clone(),
                engine,
                settings: RefCell::new(settings),
                library: RefCell::new(library),
                toasts,
                toolbar,
                split,
                header,
                title,
                content,
                welcome,
                viewport,
                pages,
                library_page,
                parameters_page,
                display_page,
                cameras_menu,
                recent_menu,
                source: RefCell::new(Source::None),
                source_size: Cell::new(None),
                shader: RefCell::new(None),
                wanted_shader: RefCell::new(None),
                parked_shader: RefCell::new(None),
                profile_path: RefCell::new(None),
                cursor: Cell::new(true),
                frames: Cell::new(0),
                inhibitor: Cell::new(0),
                handle: Rc::default(),
                hotkeys: RefCell::new(None),
                sidebar_before_fullscreen: Cell::new(true),
                through: Cell::new(Through::Off),
                click_through,
                borrowed_fullscreen: Cell::new(false),
                resume_click_through: Cell::new(false),
                game: Cell::new(None),
                game_window: RefCell::new(None),
                companion: Cell::new(None),
                hide_timer: RefCell::new(None),
                downloading: Cell::new(false),
                brief_toast: glib::WeakRef::new(),
                click_hint: glib::WeakRef::new(),
            }
        })
    }

    /// Applies the command line, or else what was in use last time.
    fn start(self: &Rc<Self>, args: WindowArgs) {
        let of_kind = |kind| args.files.iter().find(|f| kind_of(f) == kind).cloned();
        let default = self.settings.borrow().default_profile.clone();
        let saved = if args.safe {
            None
        } else {
            default.or_else(session_file).filter(|p| p.is_file())
        };
        let profile = of_kind(FileKind::Profile);
        match (&profile, saved) {
            (Some(path), _) => self.open_profile(path),
            (None, Some(path)) => match Profile::load(&path) {
                Ok(profile) => self.apply_profile(profile),
                Err(error) => {
                    tracing::warn!("{error:#}");
                    self.apply_profile(first_profile());
                }
            },
            (None, None) => self.apply_profile(first_profile()),
        }
        if let Some(path) = of_kind(FileKind::Shader) {
            self.load_shader(Some(path), Vec::new());
        }
        if args.paused {
            self.window.change_action_state("pause", &true.to_variant());
        }
        if args.fullscreen {
            self.window.fullscreen();
        }
        if let Some(path) = of_kind(FileKind::Image) {
            self.open_image(path);
        } else if let Some(name) = args.camera {
            self.open_camera_named(name);
        } else if args.capture {
            self.capture_screen();
        } else if !args.launch.is_empty() {
            self.launch_when_placed(Game::from_command(args.launch));
        }
    }

    /// Waits until it is known which screen the window is on.
    fn launch_when_placed(self: &Rc<Self>, game: Game) {
        let game = Rc::new(Cell::new(Some(game)));
        self.window.connect_realize(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |window| {
                let surface = window.surface().expect("it is realized");
                surface.connect_enter_monitor(glib::clone!(
                    #[weak]
                    this,
                    #[strong]
                    game,
                    move |_, _| {
                        if let Some(game) = game.take()
                            && let Some(running) = this.launch(game)
                        {
                            this.close_along_with(running);
                        }
                    }
                ));
            }
        ));
    }

    pub fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    fn report(&self, title: &str, details: &str) {
        tracing::warn!("{title}: {details}");
        let dialog = adw::AlertDialog::new(Some(title), Some(details));
        dialog.add_response("close", "_Close");
        dialog.present(Some(&self.window));
    }

    pub fn save_settings(&self) {
        if let Err(error) = self.settings.borrow().save() {
            tracing::warn!("could not save the settings: {error:#}");
        }
    }

    // ---- The render thread -------------------------------------------------

    fn on_event(self: &Rc<Self>, event: Event) {
        match event {
            Event::Ready { gpu } => tracing::info!("rendering on {}", gpu.name),
            Event::Broken(error) => {
                self.welcome.set_title("Vulkan Is Not Available");
                self.welcome
                    .set_description(Some(&glib::markup_escape_text(&error)));
                self.welcome.set_child(None::<&gtk::Widget>);
                self.close_view();
            }
            Event::Frame(frame) => {
                self.frames.set(self.frames.get() + 1);
                match frame {
                    Frame::Copied(pixels) => self.viewport.show_pixels(pixels),
                    Frame::Shared(shared) => {
                        if let Err(error) = self.viewport.show_shared(shared) {
                            tracing::warn!("could not show a frame directly: {error}");
                            self.engine.send(Command::StopExporting);
                        }
                    }
                }
            }
            Event::Unchanged { sleep } => self.viewport.unchanged(sleep),
            Event::Wake => self.viewport.start(),
            Event::ShaderLoaded {
                path,
                parameters,
                missing,
                part_use,
            } => {
                if part_use == PartUse::Needs && self.display_page.parts() == Parts::Automatic {
                    let rate = refresh_rate(self.game_monitor().as_ref());
                    if Parts::Automatic.count(part_use, rate) < 2 {
                        self.toast("This shader only has an effect on screens with 120 Hz or more");
                    }
                }
                if !missing.is_empty() {
                    self.toast(&format!(
                        "The shader lacks a texture: {}",
                        missing.join(", ")
                    ));
                }
                self.parameters_page.set(&parameters);
                self.library_page.select(path.as_deref());
                self.shader.replace(path);
                self.update_state();
            }
            Event::ShaderFailed { path, error } => {
                let running = self.shader.borrow().clone();
                self.library_page.select(running.as_deref());
                self.wanted_shader.replace(running);
                self.report(&format!("“{}” Does Not Work", display_name(&path)), &error);
            }
            Event::SourceOpened {
                size,
                restore_token,
            } => {
                match &*self.source.borrow() {
                    Source::Screen => {
                        self.settings.borrow_mut().restore_token = restore_token;
                        self.save_settings();
                    }
                    Source::Game(name) => {
                        if let Some((process, Launch::Asking)) = self.game.get() {
                            self.game.set(Some((process, Launch::Opening)));
                            self.remember_game_window(name, restore_token);
                        }
                    }
                    _ => {}
                }
                if let Some(size) = size {
                    self.set_source_size(size);
                }
                self.content
                    .set_visible_child(&self.viewport.parent().expect("it is in the window"));
                self.viewport.start();
                self.update_state();
            }
            Event::SourceResized(size) => {
                self.set_source_size(size);
                match self.game.get() {
                    Some((process, Launch::Starting)) => self.capture_game(process),
                    Some((process, Launch::Opening)) => {
                        self.game.set(Some((process, Launch::Shown)));
                        self.set_click_through(true);
                    }
                    _ => {}
                }
            }
            Event::PartsChanged { count, trouble } => {
                self.display_page.set_parts_in_use(count);
                let reason = match trouble {
                    None => return,
                    Some(Verdict::SlowScreen) => "The desktop shows too few pictures",
                    Some(_) => "The shader is too slow for this screen",
                };
                self.toast(&match count {
                    0 | 1 => format!("{reason}, so in-between frames are off"),
                    count => format!("{reason}, so there are only {count} in-between frames"),
                });
            }
            Event::Measured(found) => self.display_page.set_found(found),
            Event::SourceClosed(reason) => {
                let game = self.game.get();
                if let Some((process, Launch::Asking)) = game {
                    // Slower, but better than nothing.
                    tracing::warn!("using gamescope's own picture: {reason:?}");
                    self.game.set(Some((process, Launch::Opening)));
                    let request = CaptureRequest::Game { process };
                    self.engine.send(Command::Capture(request));
                    return;
                }
                let too_early = matches!(game, Some((_, Launch::Starting)));
                if too_early {
                    // Whoever started it should be able to read why.
                    self.companion.set(None);
                }
                self.close_view();
                match reason {
                    Closed::ByUser => {}
                    Closed::Ended if too_early => self.report(
                        "The Game Closed Right Away",
                        "It did not show a picture. This also happens with programs \
                         that only tell another one, which is already running, to \
                         start the game.",
                    ),
                    Closed::Ended => self.toast("The source was closed"),
                    Closed::Failed(error) => self.report("Could Not Open the Source", &error),
                }
            }
            Event::Snapshot(result) => self.save_snapshot(result),
            Event::OverlayOpened(result) => self.overlay_opened(result),
            Event::HdrChanged(on) => self.display_page.set_hdr_in_use(on),
            Event::OverlayLost => {
                self.set_click_through(false);
                self.toast("Click-through stopped, because the picture could not be shown");
            }
        }
    }

    fn set_source_size(&self, size: Size) {
        self.source_size.set(Some(size));
        self.display_page.set_input(size);
        self.update_title();
    }

    fn close_view(&self) {
        // It is about a picture that is gone.
        if let Some(hint) = self.brief_toast.upgrade() {
            hint.dismiss();
        }
        let source = self.source.replace(Source::None);
        self.source_size.set(None);
        self.viewport.clear();
        self.content.set_visible_child(&self.welcome);
        self.update_state();
        self.game.set(None);
        self.game_window.replace(None);
        if matches!(source, Source::Game(_)) {
            // It was on because of the game, and not because someone chose it.
            self.resume_click_through.set(false);
        }
    }

    /// Updates everything that depends on what is running.
    fn update_state(&self) {
        let has_source = *self.source.borrow() != Source::None;
        for name in ["pause", "snapshot", "close-source"] {
            self.enable(name, has_source);
        }
        let shows_screen = self.shows_screen();
        self.enable("click-through", shows_screen);
        if shows_screen {
            if self.resume_click_through.take() {
                self.set_click_through(true);
            }
        } else if self.through.get() != Through::Off {
            // Without a picture there is nothing to click on, and the buttons
            // of the window are needed again.
            self.resume_click_through.set(true);
            self.set_click_through(false);
            self.window.present();
        }
        self.enable("reload-shader", self.shader.borrow().is_some());
        let shader_on = self.shader.borrow().is_some();
        if let Some(action) = self.action("shader") {
            action.set_state(&shader_on.to_variant());
        }
        self.update_title();
        self.update_inhibitor();
    }

    /// A screen or window is being captured, and not just asked for.
    fn shows_screen(&self) -> bool {
        matches!(*self.source.borrow(), Source::Screen | Source::Game(_))
            && self.content.visible_child().as_ref() != Some(self.welcome.upcast_ref())
    }

    fn action(&self, name: &str) -> Option<gio::SimpleAction> {
        self.window.lookup_action(name).and_downcast()
    }

    fn enable(&self, name: &str, enabled: bool) {
        if let Some(action) = self.action(name) {
            action.set_enabled(enabled);
        }
    }

    fn is_paused(&self) -> bool {
        self.action("pause")
            .and_then(|a| a.state())
            .and_then(|s| s.get())
            .unwrap_or(false)
    }

    fn update_title(&self) {
        let shader = self
            .shader
            .borrow()
            .as_deref()
            .map_or_else(|| "No Shader".to_owned(), display_name);
        let mut details = Vec::new();
        match &*self.source.borrow() {
            Source::None => {}
            Source::Screen => details.push("Screen".to_owned()),
            Source::Game(name) => details.push(name.clone()),
            Source::Camera(camera) => details.push(camera.name.clone()),
            Source::Image(path) => details.push(display_name(path)),
            Source::TestPattern => details.push("Test pattern".to_owned()),
        }
        if !details.is_empty() {
            if let Some(size) = self.source_size.get() {
                details.push(format!("{}×{}", size.width, size.height));
            }
            if self.is_paused() {
                details.push("Paused".to_owned());
            } else if self.frames.get() > 0 {
                details.push(format!("{} fps", self.frames.get()));
            }
        }
        self.title.set_title(&shader);
        self.title.set_subtitle(&details.join(" · "));
        self.window
            .set_title(Some(&format!("{shader} – Shaderglaze")));
    }

    /// Keeps the screen from turning off while something is being watched.
    pub fn update_inhibitor(&self) {
        let wanted = self.settings.borrow().keep_awake
            && self.source.borrow().is_live()
            && !self.is_paused();
        let current = self.inhibitor.get();
        if wanted && current == 0 {
            self.inhibitor.set(self.app.inhibit(
                Some(&self.window),
                gtk::ApplicationInhibitFlags::IDLE,
                Some("Showing captured video"),
            ));
        } else if !wanted && current != 0 {
            self.app.uninhibit(current);
            self.inhibitor.set(0);
        }
    }

    // ---- Sources -----------------------------------------------------------

    fn open_source(&self, source: Source, command: Command) {
        if source != Source::Screen {
            self.resume_click_through.set(false);
        }
        self.game.set(None);
        self.viewport.clear();
        self.source_size.set(None);
        self.source.replace(source);
        self.engine.send(command);
        self.update_state();
    }

    /// GNOME lists a dialog that belongs to a window among the windows to choose
    /// from, which is confusing. But without that, it opens behind a window
    /// that is always on top, as it should be for click-through.
    fn capture_parent(&self) -> Option<String> {
        let on_top = self.click_through.was_used();
        self.handle.borrow().clone().filter(|_| on_top)
    }

    fn capture_screen(&self) {
        let request = CaptureRequest::Screen {
            cursor: self.display_page.cursor(),
            only_windows: false,
            restore_token: None,
            parent: self.capture_parent(),
        };
        self.open_source(Source::Screen, Command::Capture(request));
    }

    /// Captures what was chosen last time, if the desktop still allows it.
    fn capture_again(&self) {
        let request = CaptureRequest::Screen {
            cursor: self.display_page.cursor(),
            only_windows: false,
            restore_token: self.settings.borrow().restore_token.clone(),
            parent: self.capture_parent(),
        };
        self.open_source(Source::Screen, Command::Capture(request));
    }

    /// Starts a game and shows it as soon as it has a picture.
    pub fn launch(self: &Rc<Self>, game: Game) -> Option<Running> {
        let monitor = self.monitor();
        let size = monitor
            .as_ref()
            .map_or(Size::new(1920, 1080), size_in_pixels);
        let refresh = refresh_rate(monitor.as_ref()).round() as u32;
        // Some extra effort, which would be for nothing otherwise.
        let handles = self.display_page.hdr() != Hdr::Off
            && WidgetExt::display(&self.window)
                .monitors()
                .iter::<gdk::Monitor>()
                .flatten()
                .any(|m| is_hdr(&m));
        self.game_window.replace(None);
        let running = match game.launch(size, refresh, handles) {
            Ok(running) => running,
            Err(error) => {
                self.report("Could Not Start the Game", &format!("{error:#}"));
                return None;
            }
        };
        let process = running.process;
        let windows = running.windows.clone();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = this)]
            self,
            async move {
                while let Ok(window) = windows.recv().await {
                    if this.game.get().is_some_and(|(id, _)| id == process) {
                        this.game_window.replace(Some(window));
                    }
                }
            }
        ));
        self.brief_toast(
            &format!("Starting {}…", glib::markup_escape_text(&game.name)),
            4,
        );
        let request = CaptureRequest::Game { process };
        self.open_source(Source::Game(game.name.clone()), Command::Capture(request));
        self.game.set(Some((process, Launch::Starting)));
        self.settings.borrow_mut().add_recent_game(game);
        self.save_settings();
        Some(running)
    }

    /// Closes the window when the game does, unless it is needed for something
    /// else by then.
    fn close_along_with(self: &Rc<Self>, game: Running) {
        self.companion.set(Some(game.process));
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = this)]
            self,
            async move {
                if game.closed.recv().await.is_err() || this.companion.take().is_none() {
                    return;
                }
                let needed = match this.game.get() {
                    // There is about to be an explanation.
                    Some((process, stage)) if process == game.process => stage == Launch::Starting,
                    _ => *this.source.borrow() != Source::None,
                };
                if !needed {
                    // Asking it to close would only close a dialog that is open.
                    this.remember_session();
                    this.window.destroy();
                }
            }
        ));
    }

    /// Asks the desktop for the game's window, now that there is one.
    fn capture_game(&self, process: u32) {
        let Source::Game(name) = &*self.source.borrow() else {
            return;
        };
        let restore_token = self.settings.borrow().game_tokens.get(name).cloned();
        self.game.set(Some((process, Launch::Asking)));
        self.engine.send(Command::Capture(CaptureRequest::Screen {
            // The real one is above the picture.
            cursor: false,
            only_windows: true,
            restore_token,
            parent: None,
        }));
    }

    fn remember_game_window(&self, name: &str, restore_token: Option<String>) {
        let mut settings = self.settings.borrow_mut();
        match restore_token {
            Some(token) => settings.game_tokens.insert(name.to_owned(), token),
            None => settings.game_tokens.remove(name),
        };
        drop(settings);
        self.save_settings();
    }

    pub fn choose_program(self: &Rc<Self>) {
        // Programs come in too many forms to filter for them.
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("All Files"));
        filter.add_pattern("*");
        self.choose_file("Launch a Game", filter, |this, path| {
            this.launch(Game::from_file(&path));
        });
    }

    fn open_image(&self, path: PathBuf) {
        self.open_source(Source::Image(path.clone()), Command::OpenImage(path));
    }

    fn open_camera(&self, camera: Camera) {
        let request = CaptureRequest::Camera {
            serial: camera.serial.clone(),
        };
        self.open_source(Source::Camera(camera), Command::Capture(request));
    }

    fn open_camera_named(self: &Rc<Self>, name: String) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            let cameras = find_cameras().await;
            match cameras.into_iter().find(|c| c.name.contains(&name)) {
                Some(camera) => this.open_camera(camera),
                None => this.toast(&format!("There is no camera called “{name}”")),
            }
        });
    }

    fn refresh_cameras(self: &Rc<Self>) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            let cameras = find_cameras().await;
            this.cameras_menu.remove_all();
            for camera in cameras {
                let item = gio::MenuItem::new(Some(&camera.name), None);
                let target = (camera.name, camera.serial).to_variant();
                item.set_action_and_target_value(Some("win.open-camera"), Some(&target));
                this.cameras_menu.append_item(&item);
            }
            if this.cameras_menu.n_items() == 0 {
                // An action that does not exist shows as disabled.
                this.cameras_menu
                    .append(Some("No cameras found"), Some("win.no-camera"));
            }
        });
    }

    /// Opens a file of any supported kind.
    fn open_file(self: &Rc<Self>, path: PathBuf) {
        match kind_of(&path) {
            FileKind::Profile => self.open_profile(&path),
            FileKind::Shader => self.load_shader(Some(path), Vec::new()),
            FileKind::Image => self.open_image(path),
        }
    }

    // ---- Shaders -----------------------------------------------------------

    fn load_shader(&self, path: Option<PathBuf>, parameters: Vec<(String, f32)>) {
        if path.is_some() {
            self.parked_shader.replace(None);
        }
        self.wanted_shader.replace(path.clone());
        self.engine.send(Command::LoadShader { path, parameters });
    }

    fn toggle_shader(&self) {
        let running = self.shader.borrow().clone();
        match running {
            Some(path) => {
                let overrides = self.parameters_page.overrides();
                self.load_shader(None, Vec::new());
                self.parked_shader.replace(Some((path, overrides)));
            }
            None => match self.parked_shader.take() {
                Some((path, overrides)) => self.load_shader(Some(path), overrides),
                None => self.library_page.step(true),
            },
        }
    }

    pub fn rescan_library(self: &Rc<Self>) {
        let folders = self.settings.borrow().shader_folders.clone();
        let this = self.clone();
        glib::spawn_future_local(async move {
            let scan = gio::spawn_blocking(move || crate::scan_library(&folders));
            if let Ok(library) = scan.await {
                this.library.replace(library);
                this.show_library();
            }
        });
    }

    fn show_library(self: &Rc<Self>) {
        self.library_page
            .set_library(&self.library.borrow(), &self.settings.borrow().favorites);
        self.library_page.select(self.shader.borrow().as_deref());
        self.show_download_offer();
    }

    /// Offers the big collection as long as only a few shaders are there.
    fn show_download_offer(self: &Rc<Self>) {
        let footer = &self.library_page.footer;
        while let Some(child) = footer.first_child() {
            footer.remove(&child);
        }
        if self.library.borrow().entries.len() > 100 {
            return;
        }
        let row = adw::ActionRow::builder()
            .title("Get more shaders")
            .subtitle("Over 2,000 presets by the libretro community")
            .build();
        let button = gtk::Button::builder()
            .label("Download")
            .valign(gtk::Align::Center)
            .action_name("win.download-shaders")
            .build();
        row.add_suffix(&button);
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .margin_start(12)
            .margin_end(12)
            .margin_top(6)
            .margin_bottom(12)
            .build();
        list.append(&row);
        footer.append(&list);
    }

    fn download_shaders(self: &Rc<Self>) {
        if self.downloading.replace(true) {
            return;
        }
        self.enable("download-shaders", false);
        let toast = adw::Toast::builder()
            .title("Downloading shaders…")
            .timeout(0)
            .build();
        self.toasts.add_toast(toast.clone());

        let (progress, received) = async_channel::unbounded();
        let work = gio::spawn_blocking(move || {
            let mut shown = 0;
            download::collection(|bytes| {
                let megabytes = bytes >> 20;
                if megabytes != shown {
                    shown = megabytes;
                    let _ = progress.send_blocking(megabytes);
                }
            })
        });
        glib::spawn_future_local(glib::clone!(
            #[strong]
            toast,
            async move {
                while let Ok(megabytes) = received.recv().await {
                    toast.set_title(&format!("Downloading shaders… {megabytes} MB"));
                }
            }
        ));
        let this = self.clone();
        glib::spawn_future_local(async move {
            let result = work.await;
            toast.dismiss();
            this.downloading.set(false);
            this.enable("download-shaders", true);
            match result {
                Ok(Ok(())) => {
                    this.toast("The shader collection is ready");
                    this.rescan_library();
                }
                Ok(Err(error)) => {
                    this.report("Could Not Download the Shaders", &format!("{error:#}"));
                }
                Err(_) => this.toast("The download stopped unexpectedly"),
            }
        });
    }

    // ---- Profiles ----------------------------------------------------------

    fn apply_display(&self) {
        self.display_page.describe_pixel_size();
        self.engine
            .send(Command::SetDisplay(self.display_page.options()));
        self.engine
            .send(Command::SetParts(self.display_page.parts()));
        self.engine.send(Command::SetHdr(self.display_page.hdr()));
        self.viewport.set_divisor(self.display_page.frame_divisor());
        let cursor = self.display_page.cursor();
        if self.cursor.replace(cursor) != cursor && *self.source.borrow() == Source::Screen {
            // The desktop draws the pointer, so it has to be asked again.
            self.capture_again();
        }
    }

    fn apply_profile(&self, profile: Profile) {
        self.display_page.set(&profile);
        self.apply_display();
        let path = match profile.shader {
            None => None,
            Some(ShaderRef::File(path)) => Some(path),
            Some(ShaderRef::Library { category, name }) => {
                let found = self
                    .library
                    .borrow()
                    .find(&category, &name)
                    .map(|e| e.path.clone());
                if found.is_none() {
                    self.toast(&format!("The shader “{name}” is not installed"));
                    return;
                }
                found
            }
        };
        self.load_shader(path, profile.parameters);
    }

    fn current_profile(&self) -> Profile {
        let library = self.library.borrow();
        let shader = self.shader.borrow().as_deref().map(|path| {
            let entry = library.entries.iter().find(|e| e.path == path);
            entry.map_or_else(
                || ShaderRef::File(path.to_owned()),
                |e| ShaderRef::Library {
                    category: e.category.clone(),
                    name: e.name.clone(),
                },
            )
        });
        Profile {
            shader,
            display: self.display_page.options(),
            frame_divisor: self.display_page.frame_divisor(),
            parts: self.display_page.parts(),
            hdr: self.display_page.hdr(),
            cursor: self.display_page.cursor(),
            parameters: self.parameters_page.overrides(),
        }
    }

    fn open_profile(&self, path: &Path) {
        match Profile::load(path) {
            Ok(profile) => {
                self.apply_profile(profile);
                self.remember_profile(path);
            }
            Err(error) => {
                self.settings
                    .borrow_mut()
                    .recent_profiles
                    .retain(|p| p != path);
                self.update_recent_menu();
                self.report("Could Not Open the Profile", &format!("{error:#}"));
            }
        }
    }

    fn save_profile(&self, path: &Path) {
        match self.current_profile().save(path) {
            Ok(()) => {
                self.remember_profile(path);
                self.toast("Profile saved");
            }
            Err(error) => self.report("Could Not Save the Profile", &format!("{error:#}")),
        }
    }

    fn remember_profile(&self, path: &Path) {
        // Recent files are opened from other folders later.
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        self.settings.borrow_mut().add_recent(&path);
        self.profile_path.replace(Some(path));
        self.save_settings();
        self.update_recent_menu();
    }

    fn update_recent_menu(&self) {
        self.recent_menu.remove_all();
        for path in &self.settings.borrow().recent_profiles {
            let item = gio::MenuItem::new(Some(&display_name(path)), None);
            let target = path.to_string_lossy().to_variant();
            item.set_action_and_target_value(Some("win.open-recent"), Some(&target));
            self.recent_menu.append_item(&item);
        }
    }

    fn set_default_profile(&self) {
        let Some(path) = default_profile_file() else {
            return;
        };
        let folder = path.parent().map_or(Ok(()), std::fs::create_dir_all);
        let saved = folder
            .map_err(Into::into)
            .and_then(|()| self.current_profile().save(&path));
        match saved {
            Ok(()) => {
                self.settings.borrow_mut().default_profile = Some(path);
                self.save_settings();
                self.toast("Shaderglaze will start with these settings");
            }
            Err(error) => self.report("Could Not Save the Profile", &format!("{error:#}")),
        }
    }

    // ---- Files -------------------------------------------------------------

    fn choose_file(
        self: &Rc<Self>,
        title: &str,
        filter: gtk::FileFilter,
        chosen: impl Fn(&Rc<Self>, PathBuf) + 'static,
    ) {
        let dialog = gtk::FileDialog::builder()
            .title(title)
            .default_filter(&filter)
            .build();
        let this = self.clone();
        glib::spawn_future_local(async move {
            // Closing the dialog is an error as well, and not worth a message.
            if let Ok(file) = dialog.open_future(Some(&this.window)).await
                && let Some(path) = file.path()
            {
                chosen(&this, path);
            }
        });
    }

    fn choose_profile_to_save(self: &Rc<Self>) {
        let name = self.shader.borrow().as_deref().map(display_name);
        let name = name.unwrap_or_else(|| "Profile".into());
        let dialog = gtk::FileDialog::builder()
            .title("Save Profile")
            .default_filter(&profile_filter())
            .initial_name(format!("{name}.{}", profile::EXTENSION))
            .build();
        let this = self.clone();
        glib::spawn_future_local(async move {
            if let Ok(file) = dialog.save_future(Some(&this.window)).await
                && let Some(path) = file.path()
            {
                this.save_profile(&path);
            }
        });
    }

    fn save_snapshot(self: &Rc<Self>, result: Result<image::RgbaImage, String>) {
        let picture = match result {
            Ok(picture) => picture,
            Err(error) => return self.toast(&format!("Could not take a snapshot: {error}")),
        };
        let this = self.clone();
        glib::spawn_future_local(async move {
            let saving = gio::spawn_blocking(move || write_snapshot(&picture));
            match saving.await {
                Ok(Ok(path)) => {
                    let toast = adw::Toast::builder()
                        .title("Snapshot saved")
                        .button_label("Show")
                        .build();
                    let window = this.window.downgrade();
                    toast.connect_button_clicked(move |_| {
                        let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(&path)));
                        let window = window.upgrade();
                        launcher.open_containing_folder(
                            window.as_ref(),
                            gio::Cancellable::NONE,
                            |_| {},
                        );
                    });
                    this.toasts.add_toast(toast);
                }
                Ok(Err(error)) => {
                    this.report("Could Not Save the Snapshot", &format!("{error:#}"));
                }
                Err(_) => this.toast("Could not save the snapshot"),
            }
        });
    }

    // ---- Actions -----------------------------------------------------------

    fn add_actions(self: &Rc<Self>) {
        let add = |name: &str, run: fn(&Rc<Self>)| {
            let action = gio::SimpleAction::new(name, None);
            action.connect_activate(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_, _| run(&this)
            ));
            self.window.add_action(&action);
        };
        add("capture-screen", |this| this.capture_screen());
        add("launch-game", launch::show);
        add("open-image", |this| {
            this.choose_file("Open Image", image_filter(), |this, path| {
                this.open_image(path);
            });
        });
        add("test-pattern", |this| {
            this.open_source(Source::TestPattern, Command::OpenTestPattern);
        });
        add("close-source", |this| {
            this.game.set(None);
            this.engine.send(Command::CloseSource)
        });
        add("next-shader", |this| this.library_page.step(true));
        add("previous-shader", |this| this.library_page.step(false));
        add("random-shader", |this| this.library_page.random());
        add("reload-shader", |this| {
            let running = this.shader.borrow().clone();
            this.load_shader(running, this.parameters_page.overrides());
        });
        add("import-shader", |this| {
            this.choose_file("Open Shader", shader_filter(), |this, path| {
                this.load_shader(Some(path), Vec::new());
            });
        });
        add("download-shaders", Self::download_shaders);
        add("search-shaders", |this| {
            this.split.set_show_sidebar(true);
            this.pages.set_visible_child_name("shaders");
            this.library_page.focus_search();
        });
        add("larger-pixels", |this| this.step_pixel_size(true));
        add("smaller-pixels", |this| this.step_pixel_size(false));
        add("toggle-cursor", |this| {
            this.display_page.set_cursor(!this.display_page.cursor());
        });
        add("snapshot", |this| this.engine.send(Command::Snapshot));
        add("open-profile", |this| {
            this.choose_file("Open Profile", profile_filter(), |this, path| {
                this.open_profile(&path);
            });
        });
        add("save-profile", |this| {
            let known = this.profile_path.borrow().clone();
            match known {
                Some(path) => this.save_profile(&path),
                None => this.choose_profile_to_save(),
            }
        });
        add("save-profile-as", Self::choose_profile_to_save);
        add("set-default-profile", |this| this.set_default_profile());
        add("preferences", preferences::show);
        add("shortcuts", |this| shortcuts_window(&this.window).present());
        add("about", |this| about_dialog().present(Some(&this.window)));
        add("leave-fullscreen", |this| this.window.unfullscreen());

        let shader = gio::SimpleAction::new_stateful("shader", None, &false.to_variant());
        shader.connect_change_state(glib::clone!(
            #[weak(rename_to = this)]
            self,
            // The state follows once the shader is loaded or removed.
            move |_, _| this.toggle_shader()
        ));
        self.window.add_action(&shader);

        let pause = gio::SimpleAction::new_stateful("pause", None, &false.to_variant());
        pause.connect_change_state(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |action, state| {
                let Some(paused) = state.and_then(|s| s.get::<bool>()) else {
                    return;
                };
                action.set_state(&paused.to_variant());
                this.engine.send(Command::SetPaused(paused));
                this.update_state();
            }
        ));
        self.window.add_action(&pause);

        let fullscreen = gio::SimpleAction::new_stateful("fullscreen", None, &false.to_variant());
        fullscreen.connect_change_state(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, _| this.window.set_fullscreened(!this.window.is_fullscreen())
        ));
        self.window.add_action(&fullscreen);

        let click_through =
            gio::SimpleAction::new_stateful("click-through", None, &false.to_variant());
        click_through.connect_change_state(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, _| this.toggle_click_through()
        ));
        self.window.add_action(&click_through);
        self.window.add_action(&gio::PropertyAction::new(
            "sidebar",
            &self.split,
            "show-sidebar",
        ));

        let camera_type = <(String, String)>::static_variant_type();
        let camera = gio::SimpleAction::new("open-camera", Some(&camera_type));
        camera.connect_activate(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, target| {
                if let Some((name, serial)) = target.and_then(|t| t.get()) {
                    this.open_camera(Camera { name, serial });
                }
            }
        ));
        self.window.add_action(&camera);

        let recent = gio::SimpleAction::new("open-recent", Some(glib::VariantTy::STRING));
        recent.connect_activate(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, target| {
                if let Some(path) = target.and_then(|t| t.get::<String>()) {
                    this.open_profile(Path::new(&path));
                }
            }
        ));
        self.window.add_action(&recent);

        let quit = gio::SimpleAction::new("quit", None);
        quit.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self.window,
            move |_, _| window.close()
        ));
        self.app.add_action(&quit);
    }

    fn step_pixel_size(&self, larger: bool) {
        let size = self.display_page.step_pixel_size(larger);
        self.brief_toast(&format!("Pixel size {size}×"), 1);
    }

    /// Shows a message that replaces the last one of its kind, instead of
    /// queueing up behind it.
    fn brief_toast(&self, text: &str, seconds: u32) {
        self.show_briefly(adw::Toast::new(text), seconds);
    }

    fn show_briefly(&self, toast: adw::Toast, seconds: u32) {
        // Toasts stay for as long as they have the focus or the pointer. In
        // front of a game that could be forever.
        toast.set_timeout(0);
        glib::timeout_add_seconds_local_once(
            seconds,
            glib::clone!(
                #[weak]
                toast,
                move || toast.dismiss()
            ),
        );
        if let Some(old) = self.brief_toast.upgrade() {
            old.dismiss();
        }
        self.brief_toast.set(Some(&toast));
        self.toasts.add_toast(toast);
    }

    // ---- Click-through -----------------------------------------------------

    /// In fullscreen it looks like the game is right there, and gamepads often
    /// reach it. Nothing else would tell why the mouse does not.
    fn explain_lost_click(&self) {
        if !self.window.is_fullscreen()
            || !self.shows_screen()
            || self.through.get() != Through::Off
        {
            return;
        }
        // More clicks should not make it start over.
        if self.click_hint.upgrade().is_some() {
            return;
        }
        let hint = adw::Toast::builder()
            .title("Shaderglaze got this click, not the game")
            .button_label("Click Through")
            .action_name("win.click-through")
            .build();
        self.click_hint.set(Some(&hint));
        self.show_briefly(hint, 6);
    }

    fn toggle_click_through(self: &Rc<Self>) {
        if self.through.get() != Through::Off {
            self.set_click_through(false);
            self.brief_toast("Click-through is off", 2);
        } else if self.settings.borrow().overlay_explained || !self.window.is_active() {
            // From inside the game nobody would see an explanation.
            self.set_click_through(true);
        } else if self.window.visible_dialog().is_none() {
            self.explain_click_through();
        }
    }

    /// Turns click-through on once the user knows how to turn it off.
    fn explain_click_through(self: &Rc<Self>) {
        let dialog = adw::AlertDialog::new(
            Some("Click Through to the Game?"),
            Some(
                "The picture will fill the screen, in front of everything else, and \
                 this window will step aside. The mouse and keyboard go to the game \
                 behind the picture.\n\n\
                 To stop, return to Shaderglaze with Alt+Tab. With global shortcuts, \
                 which are in the preferences, Ctrl+Super+X does it from inside the \
                 game.\n\n\
                 If you see two mouse pointers, press C here to hide one.",
            ),
        );
        dialog.add_responses(&[("cancel", "_Cancel"), ("on", "_Turn On")]);
        dialog.set_response_appearance("on", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("on"));
        dialog.set_close_response("cancel");
        let this = self.clone();
        glib::spawn_future_local(async move {
            if dialog.choose_future(Some(&this.window)).await != "on" {
                return;
            }
            this.settings.borrow_mut().overlay_explained = true;
            this.save_settings();
            // The source may have been closed in the meantime.
            if this.shows_screen() {
                this.set_click_through(true);
            }
        });
    }

    fn set_click_through(&self, on: bool) {
        let before = self.through.get();
        if (before != Through::Off) == on {
            return;
        }
        if let Some(action) = self.action("click-through") {
            action.set_state(&on.to_variant());
        }
        if on {
            self.through.set(Through::Opening);
            self.engine
                .send(Command::OpenOverlay(self.overlay_target()));
        } else {
            self.through.set(Through::Off);
            if before == Through::Window {
                self.let_clicks_through(false);
            } else {
                self.engine.send(Command::CloseOverlay);
                self.click_through.set(false);
            }
        }
    }

    /// The screen this window is on.
    fn monitor(&self) -> Option<gdk::Monitor> {
        let surface = self.window.surface()?;
        surface.display().monitor_at_surface(&surface)
    }

    /// The screen with the game. The desktop decides where a game that was
    /// started here opens, and only the size of its picture tells.
    fn game_monitor(&self) -> Option<gdk::Monitor> {
        let own = self.monitor();
        if self.game.get().is_none() {
            return own;
        }
        let fits = |m: &gdk::Monitor| Some(size_in_pixels(m)) == self.source_size.get();
        if own.as_ref().is_some_and(fits) {
            return own;
        }
        let monitors = WidgetExt::display(&self.window).monitors();
        let other = monitors.iter::<gdk::Monitor>().flatten().find(fits);
        other.or(own)
    }

    fn overlay_target(&self) -> OverlayTarget {
        let monitor = self.game_monitor();
        let place = monitor.as_ref().map(gdk::Monitor::geometry);
        let window = self.game_window.borrow().clone();
        let hdr = window.zip(monitor.as_ref().filter(|m| is_hdr(m)));
        OverlayTarget {
            hdr: hdr.map(|(window, monitor)| HdrTarget {
                window,
                size: size_in_pixels(monitor),
            }),
            refresh_rate: refresh_rate(monitor.as_ref()),
            divisor: self.display_page.frame_divisor(),
            connector: monitor.and_then(|m| m.connector()).map(Into::into),
            position: place.map_or((0, 0), |p| (p.x(), p.y())),
        }
    }

    fn overlay_opened(self: &Rc<Self>, result: Result<(), String>) {
        // It may have been turned off again in the meantime.
        if self.through.get() != Through::Opening {
            return;
        }
        if let Err(error) = result {
            tracing::warn!("clicks go through the window, without an overlay: {error}");
            self.through.set(Through::Window);
            self.let_clicks_through(true);
            return;
        }
        let aside = !self.window.is_active();
        self.through.set(Through::Overlay { aside });
        if aside {
            return;
        }
        // This window is between the overlay and the game. The desktop will
        // give the focus to the window that had it before.
        self.window.minimize();
        glib::timeout_add_local_once(
            Duration::from_secs(1),
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move || {
                    // Some desktops do not minimise windows.
                    if this.through.get() == (Through::Overlay { aside: false }) {
                        this.click_through.set(true);
                    }
                }
            ),
        );
    }

    fn active_changed(&self) {
        let active = self.window.is_active();
        match self.through.get() {
            Through::Overlay { aside: false } if !active => {
                self.through.set(Through::Overlay { aside: true });
            }
            Through::Overlay { aside: true } if active => {
                self.set_click_through(false);
                self.brief_toast("Click-through is off. Press X to go back to the game", 4);
            }
            _ => {}
        }
    }

    /// The way without an overlay, which needs the user's help to stay in front.
    fn let_clicks_through(&self, on: bool) {
        self.click_through.set(on);
        if on {
            // Clicks only land where they should if the picture is as large
            // as the screen, like the game.
            self.borrowed_fullscreen.set(!self.window.is_fullscreen());
            self.window.fullscreen();
            self.toolbar.set_reveal_top_bars(false);
            if self.window.is_fullscreen() {
                self.hide_sidebar();
            }
            self.brief_toast(
                "To stay in front, press Alt+Space and choose Always on Top",
                8,
            );
        } else {
            if let Some(hint) = self.brief_toast.upgrade() {
                hint.dismiss();
            }
            if self.borrowed_fullscreen.take() {
                self.window.unfullscreen();
            }
        }
    }

    fn add_shortcuts(&self) {
        for (keys, action) in ACCELERATORS {
            self.app.set_accels_for_action(action, keys);
        }
        // Plain letters must not get in the way of typing, so these only see
        // keys that no text field wanted.
        let controller = gtk::ShortcutController::new();
        controller.set_propagation_phase(gtk::PropagationPhase::Bubble);
        for (key, action) in LETTERS {
            controller.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(key),
                Some(gtk::NamedAction::new(action)),
            ));
        }
        self.window.add_controller(controller);
    }

    /// Turns shortcuts that work in other applications on or off.
    pub fn set_global_shortcuts(self: &Rc<Self>, on: bool) {
        self.hotkeys.replace(None);
        if !on {
            return;
        }
        let (hotkeys, pressed) = hotkeys::register(self.handle.borrow().clone());
        self.hotkeys.replace(Some(hotkeys));
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = this)]
            self,
            async move {
                while let Ok(event) = pressed.recv().await {
                    match event {
                        Ok(action) => {
                            ActionGroupExt::activate_action(&this.window, action, None);
                        }
                        Err(error) => {
                            tracing::warn!("global shortcuts: {error}");
                            this.toast("Global shortcuts are not available");
                        }
                    }
                }
            }
        ));
    }

    // ---- The window itself -------------------------------------------------

    fn watch_window(self: &Rc<Self>) {
        self.window.connect_fullscreened_notify(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_| this.fullscreen_changed()
        ));
        let handle = self.handle.clone();
        self.window.connect_map(move |window| {
            let handle = handle.clone();
            if let Some(toplevel) = window.surface().and_downcast::<WaylandToplevel>() {
                toplevel.export_handle(move |_, exported| {
                    handle.replace(exported.ok().map(str::to_owned));
                });
            }
        });
        self.window.connect_close_request(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_| {
                this.remember_session();
                glib::Propagation::Proceed
            }
        ));

        self.window.connect_is_active_notify(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_| this.active_changed()
        ));

        let motion = gtk::EventControllerMotion::new();
        motion.connect_motion(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, _, y| this.pointer_moved(y)
        ));
        self.window.add_controller(motion);

        let clicks = gtk::GestureClick::new();
        clicks.connect_pressed(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, count, _, _| {
                if count == 2 {
                    this.window.set_fullscreened(!this.window.is_fullscreen());
                } else {
                    this.explain_lost_click();
                }
            }
        ));
        self.viewport.add_controller(clicks);

        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        drop.connect_drop(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[upgrade_or]
            false,
            move |_, value, _, _| {
                let files = value.get::<gdk::FileList>().map(|l| l.files());
                let paths = files
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|f| f.path());
                let mut any = false;
                for path in paths {
                    this.open_file(path);
                    any = true;
                }
                any
            }
        ));
        self.window.add_controller(drop);

        // The list of cameras is only looked up when somebody wants to see it.
        if let Some(button) = source_button(&self.header) {
            button.connect_active_notify(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |button| {
                    if button.is_active() {
                        this.refresh_cameras();
                    }
                }
            ));
        }
    }

    fn fullscreen_changed(self: &Rc<Self>) {
        let on = self.window.is_fullscreen();
        if let Some(action) = self.action("fullscreen") {
            action.set_state(&on.to_variant());
        }
        self.toolbar.set_extend_content_to_top_edge(on);
        self.toolbar.set_reveal_top_bars(!on);
        // Over the picture, the header needs a background to be readable.
        self.toolbar.set_top_bar_style(if on {
            adw::ToolbarStyle::Raised
        } else {
            adw::ToolbarStyle::Flat
        });
        if on {
            self.sidebar_before_fullscreen
                .set(self.split.shows_sidebar());
            self.hide_sidebar();
            self.hide_later();
        } else {
            self.split
                .set_show_sidebar(self.sidebar_before_fullscreen.get());
            self.show_pointer(true);
            if let Some(hint) = self.click_hint.upgrade() {
                hint.dismiss();
            }
            // Next to the header and the sidebar, the picture is not where
            // the game is.
            self.borrowed_fullscreen.set(false);
            if self.through.get() == Through::Window {
                self.set_click_through(false);
            }
        }
    }

    fn hide_sidebar(&self) {
        // Otherwise the focus moves on to a message, which then takes the
        // Escape key and stays for as long as it has the focus.
        GtkWindowExt::set_focus(&self.window, None::<&gtk::Widget>);
        self.split.set_show_sidebar(false);
    }

    fn pointer_moved(self: &Rc<Self>, y: f64) {
        if self.click_through.is_on() {
            self.click_through.pointer_seen();
            return;
        }
        if !self.window.is_fullscreen() {
            return;
        }
        let bar = f64::from(self.header.height().max(40));
        if self.toolbar.reveals_top_bars() {
            if y > bar * 1.5 {
                self.toolbar.set_reveal_top_bars(false);
            }
        } else if y < 3.0 {
            self.toolbar.set_reveal_top_bars(true);
        }
        self.show_pointer(true);
        self.hide_later();
    }

    fn show_pointer(&self, visible: bool) {
        let name = if visible { None } else { Some("none") };
        self.viewport.set_cursor_from_name(name);
        if let Some(timer) = self.hide_timer.take() {
            timer.remove();
        }
    }

    fn hide_later(self: &Rc<Self>) {
        let timer = glib::timeout_add_local_once(
            HIDE_AFTER,
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move || {
                    this.hide_timer.take();
                    if this.window.is_fullscreen() {
                        this.show_pointer(false);
                    }
                }
            ),
        );
        if let Some(old) = self.hide_timer.replace(Some(timer)) {
            old.remove();
        }
    }

    fn remember_session(&self) {
        {
            let mut settings = self.settings.borrow_mut();
            if !self.window.is_fullscreen() {
                (settings.window_width, settings.window_height) = self.window.default_size();
                settings.show_sidebar = self.split.shows_sidebar();
            }
        }
        self.save_settings();
        if let Some(path) = session_file()
            && let Err(error) = self.current_profile().save(&path)
        {
            tracing::warn!("{error:#}");
        }
    }
}

const ACCELERATORS: [(&[&str], &str); 17] = [
    (&["<Control><Shift>c"], "win.capture-screen"),
    (&["<Control>i"], "win.open-image"),
    (&["<Control>w"], "win.close-source"),
    (&["<Control>o"], "win.open-profile"),
    (&["<Control>s"], "win.save-profile"),
    (&["<Control><Shift>s"], "win.save-profile-as"),
    (&["<Control>l"], "win.import-shader"),
    (&["<Control>f"], "win.search-shaders"),
    (&["<Control>n"], "win.next-shader"),
    (&["<Control><Shift>n"], "win.previous-shader"),
    (&["F5"], "win.reload-shader"),
    (&["F9"], "win.sidebar"),
    (&["F11"], "win.fullscreen"),
    (&["Print", "<Control>p"], "win.snapshot"),
    (&["<Control>comma"], "win.preferences"),
    (&["<Control>question"], "win.shortcuts"),
    (&["<Control>q"], "app.quit"),
];

const LETTERS: [(&str, &str); 12] = [
    ("a", "win.shader"),
    ("n", "win.next-shader"),
    ("r", "win.random-shader"),
    ("p", "win.larger-pixels"),
    ("o", "win.smaller-pixels"),
    ("t", "win.pause"),
    ("s", "win.snapshot"),
    ("c", "win.toggle-cursor"),
    ("x", "win.click-through"),
    ("g", "win.fullscreen"),
    ("m", "win.sidebar"),
    ("Escape", "win.leave-fullscreen"),
];

fn welcome_page() -> adw::StatusPage {
    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .halign(gtk::Align::Center)
        .build();
    for (label, action, suggested) in [
        ("Capture Screen or Window", "win.capture-screen", true),
        ("Launch a Game…", "win.launch-game", false),
        ("Open Image…", "win.open-image", false),
        ("Show Test Pattern", "win.test-pattern", false),
    ] {
        let button = gtk::Button::builder()
            .label(label)
            .action_name(action)
            .css_classes(["pill"])
            .build();
        if suggested {
            button.add_css_class("suggested-action");
        }
        buttons.append(&button);
    }
    adw::StatusPage::builder()
        .icon_name(APP_ID)
        .title("Pick Something to Glaze")
        .description("Shaders are applied live to whatever you choose.")
        .child(&buttons)
        .build()
}

/// Returns the buttons that may be hidden when there is little room.
fn fill_header(
    header: &adw::HeaderBar,
    cameras: &gio::Menu,
    recent: &gio::Menu,
) -> [gtk::Widget; 3] {
    let sources = gio::Menu::new();
    sources.append_section(
        None,
        &menu(&[
            ("Screen or Window…", "win.capture-screen"),
            ("Launch a Game…", "win.launch-game"),
            ("Image…", "win.open-image"),
            ("Test Pattern", "win.test-pattern"),
        ]),
    );
    sources.append_section(Some("Cameras"), cameras);
    sources.append_section(
        None,
        &menu(&[
            ("Click Through", "win.click-through"),
            ("Close Source", "win.close-source"),
        ]),
    );
    let source = gtk::MenuButton::builder()
        .label("Source")
        .always_show_arrow(true)
        .menu_model(&sources)
        .build();
    let pause = gtk::ToggleButton::builder()
        .icon_name("media-playback-pause-symbolic")
        .tooltip_text("Pause (T)")
        .action_name("win.pause")
        .build();
    let shader = gtk::ToggleButton::builder()
        .icon_name("applications-graphics-symbolic")
        .tooltip_text("Use the shader (A)")
        .action_name("win.shader")
        .build();
    header.pack_start(&source);
    header.pack_start(&pause);
    header.pack_start(&shader);

    let main = gio::Menu::new();
    let profiles = menu(&[
        ("Open Profile…", "win.open-profile"),
        ("Save Profile", "win.save-profile"),
        ("Save Profile As…", "win.save-profile-as"),
        ("Start With These Settings", "win.set-default-profile"),
    ]);
    profiles.prepend_submenu(Some("Recent Profiles"), recent);
    main.append_section(None, &profiles);
    main.append_section(
        None,
        &menu(&[
            ("Open Shader File…", "win.import-shader"),
            ("Reload Shader", "win.reload-shader"),
            ("Random Shader", "win.random-shader"),
            ("Download Shader Collection", "win.download-shaders"),
        ]),
    );
    main.append_section(
        None,
        &menu(&[
            ("Preferences", "win.preferences"),
            ("Keyboard Shortcuts", "win.shortcuts"),
            ("About Shaderglaze", "win.about"),
        ]),
    );
    let main = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .tooltip_text("Main menu")
        .primary(true)
        .menu_model(&main)
        .build();
    let sidebar = gtk::ToggleButton::builder()
        .icon_name("sidebar-show-right-symbolic")
        .tooltip_text("Show the sidebar (F9)")
        .action_name("win.sidebar")
        .build();
    header.pack_end(&main);
    header.pack_end(&sidebar);
    let fullscreen = icon_button(
        "view-fullscreen-symbolic",
        "Fullscreen (F11)",
        "win.fullscreen",
    );
    let snapshot = icon_button(
        "camera-photo-symbolic",
        "Save a snapshot (S)",
        "win.snapshot",
    );
    header.pack_end(&fullscreen);
    header.pack_end(&snapshot);
    [shader.upcast(), fullscreen.upcast(), snapshot.upcast()]
}

/// Finds the button made above; the header bar wraps its children.
fn source_button(header: &adw::HeaderBar) -> Option<gtk::MenuButton> {
    fn search(widget: &gtk::Widget) -> Option<gtk::MenuButton> {
        if let Some(button) = widget.downcast_ref::<gtk::MenuButton>()
            && button.label().as_deref() == Some("Source")
        {
            return Some(button.clone());
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(found) = search(&widget) {
                return Some(found);
            }
            child = widget.next_sibling();
        }
        None
    }
    search(header.upcast_ref())
}

/// Whether the screen is in HDR mode.
fn is_hdr(monitor: &gdk::Monitor) -> bool {
    let Some(connector) = monitor.connector() else {
        return false;
    };
    let light = above::screen_light(&connector);
    tracing::debug!("{connector}: {light:?}");
    light.is_ok_and(|light| light.hdr)
}

fn size_in_pixels(monitor: &gdk::Monitor) -> Size {
    let place = monitor.geometry();
    let pixels = |length: i32| (f64::from(length) * monitor.scale()).round() as u32;
    Size::new(pixels(place.width()), pixels(place.height()))
}

/// In thousandths of a hertz.
/// Refreshes per second.
fn refresh_rate(monitor: Option<&gdk::Monitor>) -> f64 {
    let rate = monitor.map(gdk::Monitor::refresh_rate);
    f64::from(rate.filter(|rate| *rate > 0).unwrap_or(60_000)) / 1000.0
}

async fn find_cameras() -> Vec<Camera> {
    let list = gio::spawn_blocking(glaze_capture::list_cameras).await;
    list.unwrap_or_else(|_| Ok(Vec::new()))
        .unwrap_or_else(|error| {
            tracing::warn!("could not list cameras: {error:#}");
            Vec::new()
        })
}

fn first_profile() -> Profile {
    Profile {
        shader: Some(ShaderRef::Library {
            category: builtin::CATEGORY.into(),
            name: builtin::DEFAULT.into(),
        }),
        display: DisplayOptions {
            automatic: true,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn session_file() -> Option<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "shaderglaze")?;
    Some(dirs.config_dir().join("last-session.sgp"))
}

fn default_profile_file() -> Option<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "shaderglaze")?;
    Some(dirs.config_dir().join("default.sgp"))
}

fn write_snapshot(picture: &image::RgbaImage) -> anyhow::Result<PathBuf> {
    let pictures = glib::user_special_dir(glib::UserDirectory::Pictures)
        .unwrap_or_else(glib::home_dir)
        .join("Shaderglaze");
    std::fs::create_dir_all(&pictures)?;
    let time = glib::DateTime::now_local()?.format("%Y-%m-%d %H-%M-%S")?;
    // Several snapshots can fall into the same second.
    let path = (1..)
        .map(|n| match n {
            1 => pictures.join(format!("{time}.png")),
            n => pictures.join(format!("{time} ({n}).png")),
        })
        .find(|p| !p.exists())
        .expect("the numbers do not run out");
    picture.save(&path)?;
    Ok(path)
}

fn filter(name: &str, suffixes: &[&str]) -> gtk::FileFilter {
    let filter = gtk::FileFilter::new();
    filter.set_name(Some(name));
    for suffix in suffixes {
        filter.add_suffix(suffix);
    }
    filter
}

fn image_filter() -> gtk::FileFilter {
    filter(
        "Images",
        &["png", "jpg", "jpeg", "webp", "bmp", "gif", "tga"],
    )
}

fn shader_filter() -> gtk::FileFilter {
    filter("Shaders", &["slangp", "slang"])
}

fn profile_filter() -> gtk::FileFilter {
    filter("Profiles", &[profile::EXTENSION])
}

fn shortcuts_window(parent: &adw::ApplicationWindow) -> gtk::ShortcutsWindow {
    const GROUPS: [(&str, &[(&str, &str)]); 4] = [
        (
            "Source",
            &[
                ("<Control><Shift>c", "Capture a screen or window"),
                ("<Control>i", "Open an image"),
                ("<Control>w", "Close the source"),
                ("t", "Pause"),
                ("c", "Show or hide the mouse pointer"),
                ("x", "Click through to what is behind"),
            ],
        ),
        (
            "Shader",
            &[
                ("a", "Turn on or off"),
                ("n", "Next"),
                ("<Control><Shift>n", "Previous"),
                ("r", "Random"),
                ("F5", "Reload"),
                ("<Control>f", "Search"),
                ("<Control>l", "Open a file"),
            ],
        ),
        (
            "View",
            &[
                ("p", "Larger pixels"),
                ("o", "Smaller pixels"),
                ("g F11", "Fullscreen"),
                ("m F9", "Sidebar"),
                ("s Print", "Save a snapshot"),
            ],
        ),
        (
            "Application",
            &[
                ("<Control>o", "Open a profile"),
                ("<Control>s", "Save the profile"),
                ("<Control>comma", "Preferences"),
                ("<Control>q", "Quit"),
            ],
        ),
    ];
    let section = gtk::ShortcutsSection::builder()
        .section_name("main")
        .max_height(12)
        .build();
    for (title, shortcuts) in GROUPS {
        let group = gtk::ShortcutsGroup::builder().title(title).build();
        for (keys, title) in shortcuts {
            group.add_shortcut(
                &gtk::ShortcutsShortcut::builder()
                    .accelerator(*keys)
                    .title(*title)
                    .build(),
            );
        }
        section.add_group(&group);
    }
    let window = gtk::ShortcutsWindow::builder()
        .transient_for(parent)
        .modal(true)
        .build();
    window.add_section(&section);
    window
}

fn about_dialog() -> adw::AboutDialog {
    let dialog = adw::AboutDialog::builder()
        .application_name("Shaderglaze")
        .application_icon(APP_ID)
        .version(env!("CARGO_PKG_VERSION"))
        .comments("Real-time shader effects for screens, windows, cameras and images.")
        .license_type(gtk::License::Gpl30Only)
        .build();
    dialog.add_credit_section(
        Some("Based on"),
        &["ShaderGlass https://github.com/mausimus/ShaderGlass"],
    );
    dialog.add_credit_section(
        Some("Shader format and collection"),
        &[&format!("The libretro project {}", download::HOME_PAGE)],
    );
    dialog
}

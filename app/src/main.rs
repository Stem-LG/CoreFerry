//! CoreFerry's window (GTK 4 and libadwaita): start or shut down macOS, in its own window or with
//! none for apps alone; open or close Mac apps as Linux windows (ferry-proto); stats; settings.

mod backend;
mod cli;
mod settings;
mod setup;
mod wizard;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gio, glib};

use backend::{GuestStats, VmConfig, VmStatus};
use settings::Settings;

const APP_ID: &str = "app.corethic.CoreFerry";
const POLL: Duration = Duration::from_millis(1500);
const CPU_HISTORY: usize = 60;

fn main() -> glib::ExitCode {
    // `coreferry install`, `coreferry setup …`: no window.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = cli::main(&args) {
        return glib::ExitCode::from(code as u8);
    }
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    app.connect_activate(|app| {
        if let Some(w) = app.active_window() {
            w.present();
            return;
        }
        build(app);
    });
    // `coreferry [--start-desktop | --start-apps | --shut-down | --open APP | --close APP]`, in
    // this instance or forwarded to the one running.
    app.connect_command_line(|app, cmd| {
        app.activate();
        let args: Vec<String> = cmd.arguments().iter().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--start-desktop" => app.activate_action("start-desktop", None),
                "--start-apps" => app.activate_action("start-apps", None),
                "--shut-down" => app.activate_action("shut-down", None),
                "--open" | "--close" => {
                    if let Some(name) = it.next() {
                        let action = if a == "--open" { "open-app" } else { "close-app" };
                        app.activate_action(action, Some(&name.to_variant()));
                    }
                }
                other => {
                    eprint!("{}", format!(
                        "unknown option {other}\nusage: coreferry [--start-desktop | --start-apps | --shut-down | --open APP | --close APP]\n"
                    ));
                    return 2.into();
                }
            }
        }
        0.into()
    });
    app.run()
}

/// A stats row: its value label, and a level bar where it has one.
struct Stat {
    value: gtk::Label,
    level: Option<gtk::LevelBar>,
}

struct Ui {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    // The macOS page.
    status: adw::StatusPage,
    spinner: adw::Spinner,
    set_up: gtk::Button,
    start_desktop: gtk::Button,
    start_apps: gtk::Button,
    stop: gtk::Button,
    force: gtk::Button,
    // The apps page.
    banner: adw::Banner,
    no_apps: adw::StatusPage,
    apps_scroll: gtk::ScrolledWindow,
    list: gtk::ListBox,
    rows: RefCell<HashMap<String, (adw::ActionRow, gtk::Button, gtk::Image)>>,
    // The stats page.
    stats: HashMap<&'static str, Stat>,
    cpu_graph: gtk::DrawingArea,
}

struct App {
    ui: Ui,
    settings: RefCell<Settings>,
    vm: RefCell<VmStatus>,
    config: RefCell<Option<VmConfig>>,
    sessions: RefCell<Vec<String>>,
    /// What runs now (starting or stopping macOS), shown instead of the state.
    busy: RefCell<Option<String>>,
    /// Apps to open once macOS has booted, and those opening.
    pending: RefCell<Vec<String>>,
    opening: RefCell<Vec<String>>,
    polling: Cell<bool>,
    checking_guest: Cell<bool>,
    /// Apps were open in this run of a headless VM (for shutting it down when they all close).
    had_sessions: Cell<bool>,
    apps_loaded: Cell<bool>,
    apps: RefCell<Vec<String>>,
    last_cpu: Cell<Option<(Instant, f64)>>,
    cpu_history: Rc<RefCell<VecDeque<f64>>>,
    guest: Arc<Mutex<GuestStats>>,
    guest_watch: Cell<Option<Instant>>,
    /// The first poll has read the VM's state; commands (from the command line, the launcher's
    /// menu) wait for it in `queued`.
    polled: Cell<bool>,
    queued: RefCell<Vec<Cmd>>,
}

/// What the command line and the app's actions ask for.
#[derive(Clone, Debug)]
enum Cmd {
    StartDesktop,
    StartApps,
    ShutDown,
    Open(String),
    Close(String),
}

/// Does `cmd` once the VM's state is known.
fn run_cmd(app: &Rc<App>, cmd: Cmd) {
    if !app.polled.get() {
        app.queued.borrow_mut().push(cmd);
        return;
    }
    let running = app.vm.borrow().running;
    match cmd {
        Cmd::StartDesktop if !running => start_vm(app, false),
        Cmd::StartApps if !running => start_vm(app, true),
        Cmd::ShutDown if running => stop_vm(app, false),
        Cmd::Open(name) => {
            if !app.sessions.borrow().contains(&name) {
                toggle_app(app, &name);
            }
        }
        Cmd::Close(name) => close_app(app, &name),
        _ => {}
    }
}

fn build(gapp: &adw::Application) {
    // Our icon, where it is not installed (run from the build tree or an AppImage).
    if let Some(display) = gtk::gdk::Display::default() {
        {
            let exe = backend::self_exe();
            if let Some(share) = exe.parent().and_then(|d| d.parent()).map(|d| d.join("share/icons")) {
                gtk::IconTheme::for_display(&display).add_search_path(share);
            }
        }
    }

    let stack = adw::ViewStack::new();
    let toasts = adw::ToastOverlay::new();

    // ---- macOS
    let spinner = adw::Spinner::builder().visible(false).width_request(32).height_request(32).build();
    let pill = |label: &str, class: Option<&str>| {
        let b = gtk::Button::builder().label(label).width_request(260).build();
        b.add_css_class("pill");
        if let Some(c) = class {
            b.add_css_class(c);
        }
        b
    };
    let start_desktop = pill("Start macOS", Some("suggested-action"));
    let start_apps = pill("Start for Apps Only", None);
    start_apps.set_tooltip_text(Some("Boot macOS with no desktop window: its apps open as Linux windows"));
    let stop = pill("Shut Down", Some("destructive-action"));
    let set_up = pill("Set Up macOS…", Some("suggested-action"));
    let force = gtk::Button::builder().label("Force Off").halign(gtk::Align::Center).build();
    force.add_css_class("flat");
    let buttons = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).halign(gtk::Align::Center).build();
    for w in [spinner.upcast_ref::<gtk::Widget>(), set_up.upcast_ref(), start_desktop.upcast_ref(), start_apps.upcast_ref(), stop.upcast_ref(), force.upcast_ref()] {
        buttons.append(w);
    }
    let status = adw::StatusPage::builder().icon_name("computer-symbolic").title("macOS").child(&buttons).build();
    stack.add_titled_with_icon(&status, Some("macos"), "macOS", "computer-symbolic");

    // ---- Apps
    let banner = adw::Banner::new("macOS is off. Opening an app starts it without its desktop.");
    let search = gtk::SearchEntry::builder().placeholder_text("Search apps").build();
    let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
    {
        let search = search.clone();
        list.set_filter_func(move |row| {
            let q = search.text().to_lowercase();
            q.is_empty()
                || row.downcast_ref::<adw::ActionRow>().is_some_and(|r| r.title().to_lowercase().contains(&q))
        });
    }
    {
        let list = list.clone();
        search.connect_search_changed(move |_| list.invalidate_filter());
    }
    let apps_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(12)
        .margin_bottom(24)
        .margin_start(12)
        .margin_end(12)
        .build();
    apps_box.append(&search);
    apps_box.append(&list);
    let apps_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&adw::Clamp::builder().maximum_size(640).child(&apps_box).build())
        .build();
    let no_apps = adw::StatusPage::builder()
        .icon_name("view-app-grid-symbolic")
        .title("No Apps Yet")
        .description("CoreFerry reads the list of apps from macOS while it runs.")
        .vexpand(true)
        .build();
    let apps_page = gtk::Box::new(gtk::Orientation::Vertical, 0);
    apps_page.append(&banner);
    apps_page.append(&no_apps);
    apps_page.append(&apps_scroll);
    stack.add_titled_with_icon(&apps_page, Some("apps"), "Apps", "view-app-grid-symbolic");

    // ---- Stats
    let stats_page = adw::PreferencesPage::new();
    let mut stats = HashMap::new();
    let mut stat = |group: &adw::PreferencesGroup, key: &'static str, title: &str, level: bool| {
        let row = adw::ActionRow::builder().title(title).build();
        let value = gtk::Label::builder().label("—").css_classes(["dim-label"]).build();
        let bar = level.then(|| {
            let b = gtk::LevelBar::builder().min_value(0.0).max_value(1.0).width_request(140).valign(gtk::Align::Center).build();
            row.add_suffix(&b);
            b
        });
        row.add_suffix(&value);
        group.add(&row);
        stats.insert(key, Stat { value, level: bar });
    };
    let vm_group = adw::PreferencesGroup::builder().title("Virtual Machine").build();
    stat(&vm_group, "state", "State", false);
    stat(&vm_group, "uptime", "Running For", false);
    stat(&vm_group, "cpu", "CPU", false);
    let cpu_history = Rc::new(RefCell::new(VecDeque::with_capacity(CPU_HISTORY)));
    let cpu_graph = gtk::DrawingArea::builder().content_height(64).margin_top(6).margin_bottom(6).build();
    {
        let hist = cpu_history.clone();
        cpu_graph.set_draw_func(move |area, cr, w, h| draw_graph(area, cr, w, h, &hist.borrow()));
    }
    let graph_row = adw::PreferencesRow::builder().activatable(false).child(&cpu_graph).build();
    graph_row.set_margin_start(12);
    graph_row.set_margin_end(12);
    vm_group.add(&graph_row);
    stat(&vm_group, "memory", "Memory Used on Linux", true);
    stat(&vm_group, "disk", "Disk Image", false);
    stats_page.add(&vm_group);
    let guest_group = adw::PreferencesGroup::builder().title("macOS").build();
    stat(&guest_group, "version", "Version", false);
    stat(&guest_group, "load", "Load Average", false);
    stat(&guest_group, "gmemory", "Memory Free", true);
    stat(&guest_group, "gdisk", "Disk", false);
    stats_page.add(&guest_group);
    let ferry_group = adw::PreferencesGroup::builder().title("CoreFerry").build();
    stat(&ferry_group, "apps", "Open Apps", false);
    stats_page.add(&ferry_group);
    stack.add_titled_with_icon(&stats_page, Some("stats"), "Stats", "power-profile-performance-symbolic");

    // ---- Window
    let menu = gio::Menu::new();
    menu.append(Some("Set Up a New Mac…"), Some("app.setup"));
    menu.append(Some("Refresh App List"), Some("app.refresh-apps"));
    menu.append(Some("Settings"), Some("app.settings"));
    menu.append(Some("About CoreFerry"), Some("app.about"));
    let menu_button = gtk::MenuButton::builder().icon_name("open-menu-symbolic").menu_model(&menu).primary(true).build();
    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(
        &adw::ViewSwitcher::builder().stack(&stack).policy(adw::ViewSwitcherPolicy::Wide).build(),
    ));
    header.pack_end(&menu_button);
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toasts.set_child(Some(&stack));
    toolbar.set_content(Some(&toasts));
    let window = adw::ApplicationWindow::builder()
        .application(gapp)
        .title("CoreFerry")
        .icon_name(APP_ID)
        .default_width(720)
        .default_height(640)
        .content(&toolbar)
        .build();

    let app = Rc::new(App {
        ui: Ui {
            window: window.clone(),
            toasts,
            status,
            spinner,
            set_up: set_up.clone(),
            start_desktop: start_desktop.clone(),
            start_apps: start_apps.clone(),
            stop: stop.clone(),
            force: force.clone(),
            banner,
            no_apps,
            apps_scroll,
            list,
            rows: RefCell::new(HashMap::new()),
            stats,
            cpu_graph,
        },
        settings: RefCell::new(Settings::load()),
        vm: RefCell::new(VmStatus::default()),
        config: RefCell::new(None),
        sessions: RefCell::new(Vec::new()),
        busy: RefCell::new(Some("Looking for macOS…".into())),
        pending: RefCell::new(Vec::new()),
        opening: RefCell::new(Vec::new()),
        polling: Cell::new(false),
        checking_guest: Cell::new(false),
        had_sessions: Cell::new(false),
        apps_loaded: Cell::new(false),
        apps: RefCell::new(backend::cached_apps()),
        last_cpu: Cell::new(None),
        cpu_history,
        guest: Arc::new(Mutex::new(GuestStats::default())),
        guest_watch: Cell::new(None),
        polled: Cell::new(false),
        queued: RefCell::new(Vec::new()),
    });

    set_up.connect_clicked(glib::clone!(#[weak] app, move |_| wizard::show(&app)));
    start_desktop.connect_clicked(glib::clone!(#[weak] app, move |_| start_vm(&app, false)));
    start_apps.connect_clicked(glib::clone!(#[weak] app, move |_| start_vm(&app, true)));
    stop.connect_clicked(glib::clone!(#[weak] app, move |_| stop_vm(&app, false)));
    force.connect_clicked(glib::clone!(#[weak] app, move |_| stop_vm(&app, true)));

    let actions = [
        gio::ActionEntry::builder("settings")
            .activate(glib::clone!(#[weak] app, move |_: &adw::Application, _, _| show_settings(&app)))
            .build(),
        gio::ActionEntry::builder("about")
            .activate(glib::clone!(#[weak] app, move |_: &adw::Application, _, _| {
                adw::AboutDialog::builder()
                    .application_name("CoreFerry")
                    .application_icon(APP_ID)
                    .developer_name("Louay Ghanney")
                    .version(env!("CARGO_PKG_VERSION"))
                    .comments("Run macOS, or single Mac apps, as Linux windows.")
                    .license_type(gtk::License::Gpl30)
                    .website("https://github.com/Stem-LG/CoreFerry")
                    .issue_url("https://github.com/Stem-LG/CoreFerry/issues")
                    .build()
                    .present(Some(&app.ui.window));
            }))
            .build(),
        gio::ActionEntry::builder("setup")
            .activate(glib::clone!(#[weak] app, move |_: &adw::Application, _, _| wizard::show(&app)))
            .build(),
        gio::ActionEntry::builder("refresh-apps")
            .activate(glib::clone!(#[weak] app, move |_: &adw::Application, _, _| {
                app.apps_loaded.set(false);
                load_apps(&app);
            }))
            .build(),
    ];
    gapp.add_action_entries(actions);
    // Also for the launcher's menu and other programs: `gapplication action app.corethic.CoreFerry
    // open-app "'Safari'"`.
    let simple = |name: &str, cmd: Cmd| {
        let action = gio::SimpleAction::new(name, None);
        action.connect_activate(glib::clone!(#[weak] app, move |_, _| run_cmd(&app, cmd.clone())));
        gapp.add_action(&action);
    };
    simple("start-desktop", Cmd::StartDesktop);
    simple("start-apps", Cmd::StartApps);
    simple("shut-down", Cmd::ShutDown);
    let with_app = |name: &str, cmd: fn(String) -> Cmd| {
        let action = gio::SimpleAction::new(name, Some(glib::VariantTy::STRING));
        action.connect_activate(glib::clone!(#[weak] app, move |_, v| {
            if let Some(n) = v.and_then(|v| v.get::<String>()) {
                run_cmd(&app, cmd(n));
            }
        }));
        gapp.add_action(&action);
    };
    with_app("open-app", Cmd::Open);
    with_app("close-app", Cmd::Close);
    if std::env::var_os("COREFERRY_DEV").is_some() {
        let action = gio::SimpleAction::new("snapshot", Some(glib::VariantTy::STRING));
        action.connect_activate(glib::clone!(#[weak] app, move |_, v| {
            if let Some(path) = v.and_then(|v| v.get::<String>()) {
                snapshot(&app.ui.window, &path);
            }
        }));
        gapp.add_action(&action);
        let action = gio::SimpleAction::new("page", Some(glib::VariantTy::STRING));
        action.connect_activate(glib::clone!(#[weak] stack, move |_, v| {
            if let Some(page) = v.and_then(|v| v.get::<String>()) {
                stack.set_visible_child_name(&page);
            }
        }));
        gapp.add_action(&action);
    }
    gapp.set_accels_for_action("app.settings", &["<Control>comma"]);
    gapp.set_accels_for_action("app.refresh-apps", &["<Control>r"]);

    fill_apps(&app);
    refresh(&app);
    poll(&app);
    // The poll holds the state for as long as the app runs; everything else holds it weakly.
    let held = app.clone();
    glib::timeout_add_local(POLL, move || {
        poll(&held);
        glib::ControlFlow::Continue
    });
    window.present();

    // For development: COREFERRY_SNAPSHOT=file.png [COREFERRY_PAGE=apps] saves the window as it
    // shows a few seconds in, then quits.
    if let Ok(path) = std::env::var("COREFERRY_SNAPSHOT") {
        if let Ok(page) = std::env::var("COREFERRY_PAGE") {
            stack.set_visible_child_name(&page);
        }
        let delay = std::env::var("COREFERRY_SNAPSHOT_DELAY").ok().and_then(|d| d.parse().ok()).unwrap_or(4);
        glib::timeout_add_seconds_local_once(delay, glib::clone!(#[weak] app, move || {
            if std::env::var_os("COREFERRY_SETTINGS").is_some() {
                show_settings(&app);
            }
            glib::timeout_add_local_once(Duration::from_millis(2500), glib::clone!(#[weak] app, move || {
                let window = &app.ui.window;
                snapshot(window, &path);
                if let Some(a) = window.application() {
                    a.quit();
                }
            }));
        }));
    }
}

/// Saves `window` as it shows now to a PNG (for development).
fn snapshot(window: &adw::ApplicationWindow, path: &str) {
    let widget = window;
    let paintable = gtk::WidgetPaintable::new(Some(widget));
    let snap = gtk::Snapshot::new();
    paintable.snapshot(&snap, widget.width() as f64, widget.height() as f64);
    if let (Some(node), Some(renderer)) = (snap.to_node(), window.native().and_then(|n| n.renderer())) {
        let _ = renderer.render_texture(&node, None).save_to_png(path);
    }
}

fn toast(app: &App, text: &str) {
    app.ui.toasts.add_toast(adw::Toast::builder().title(glib::markup_escape_text(text)).timeout(5).build());
}

/// Runs `work` off the main loop, then `done` with its result on it.
fn background<T: Send + 'static>(
    app: &Rc<App>,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&Rc<App>, T) + 'static,
) {
    let app = app.clone();
    glib::spawn_future_local(async move {
        if let Ok(v) = gio::spawn_blocking(work).await {
            done(&app, v);
        }
    });
}

// ---------------------------------------------------------------------------------------------
// The VM

fn start_vm(app: &Rc<App>, headless: bool) {
    *app.busy.borrow_mut() = Some(if headless { "Starting macOS for apps…" } else { "Starting macOS…" }.into());
    refresh(app);
    let s = app.settings.borrow().clone();
    background(app, move || backend::start(&s, headless), |app, r| {
        *app.busy.borrow_mut() = None;
        if let Err(e) = r {
            app.pending.borrow_mut().clear();
            toast(app, &format!("macOS did not start: {e}"));
        }
        app.had_sessions.set(false);
        app.apps_loaded.set(false);
        poll(app);
    });
}

fn stop_vm(app: &Rc<App>, force: bool) {
    *app.busy.borrow_mut() = Some(if force { "Powering macOS off…" } else { "Shutting macOS down…" }.into());
    app.pending.borrow_mut().clear();
    refresh(app);
    let s = app.settings.borrow().clone();
    background(
        app,
        move || {
            // Its apps' windows go first: they would only wait for a guest that is gone.
            let quiet = Settings { quit_app_on_close: false, ..s.clone() };
            for a in &backend::sessions() {
                let _ = backend::close_app(&quiet, a);
            }
            backend::stop(&s, force)
        },
        |app, r| {
            *app.busy.borrow_mut() = None;
            if let Err(e) = r {
                toast(app, &format!("macOS did not shut down: {e}"));
            }
            poll(app);
        },
    );
}

/// Reads the VM's state and the open apps, then acts on them: opens the apps waiting for macOS
/// to boot, shuts an idle app-only VM down.
fn poll(app: &Rc<App>) {
    if app.polling.replace(true) {
        return;
    }
    let s = app.settings.borrow().clone();
    let need_config = app.config.borrow().is_none();
    background(
        app,
        move || {
            let st = backend::status(&s);
            let config = (need_config && st.as_ref().is_ok_and(|v| v.exists)).then(|| backend::config(&s).ok()).flatten();
            (st, backend::sessions(), config)
        },
        |app, (st, sessions, config)| {
            app.polling.set(false);
            if app.busy.borrow().as_deref() == Some("Looking for macOS…") {
                *app.busy.borrow_mut() = None;
            }
            if let Some(c) = config {
                *app.config.borrow_mut() = Some(c);
            }
            let st = match st {
                Ok(st) => st,
                Err(e) => {
                    // No VM to show (reims-ctl missing, most often): the Set Up page, whose checks
                    // say what is missing, with the reason.
                    *app.vm.borrow_mut() = VmStatus::default();
                    refresh(app);
                    let why = format!("CoreFerry runs macOS with reims-ctl, from reims-vgpu. reims-ctl: {e}");
                    app.ui.status.set_description(Some(&glib::markup_escape_text(&why)));
                    return;
                }
            };
            let was_running = app.vm.borrow().running;
            if !st.running && was_running {
                app.last_cpu.set(None);
                app.cpu_history.borrow_mut().clear();
                *app.guest.lock().unwrap() = GuestStats::default();
            }
            *app.vm.borrow_mut() = st;
            {
                let mut opening = app.opening.borrow_mut();
                opening.retain(|a| !sessions.contains(a));
            }
            if !sessions.is_empty() {
                app.had_sessions.set(true);
            }
            *app.sessions.borrow_mut() = sessions;
            sample_host(app);
            after_poll(app);
            refresh(app);
            if !app.polled.replace(true) {
                let queued = std::mem::take(&mut *app.queued.borrow_mut());
                for cmd in queued {
                    run_cmd(app, cmd);
                }
            }
        },
    );
}

fn after_poll(app: &Rc<App>) {
    let vm = app.vm.borrow().clone();
    if !vm.running || app.busy.borrow().is_some() {
        return;
    }
    // Guest stats: one ssh session, started again where it ended.
    let connected = app.guest.lock().unwrap().connected;
    if !connected && app.guest_watch.get().is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
        app.guest_watch.set(Some(Instant::now()));
        backend::watch_guest(&app.settings.borrow(), app.guest.clone());
    }
    // Apps waiting for macOS, and the app list, once it has booted.
    let want_guest = !app.pending.borrow().is_empty() || !app.apps_loaded.get();
    if want_guest && !app.checking_guest.replace(true) {
        let s = app.settings.borrow().clone();
        background(app, move || backend::guest_ready(&s), |app, ready| {
            app.checking_guest.set(false);
            if !ready {
                return;
            }
            let pending = std::mem::take(&mut *app.pending.borrow_mut());
            for a in pending {
                launch(app, a);
            }
            if !app.apps_loaded.get() {
                load_apps(app);
            }
        });
    }
    // An app-only macOS with none of its apps open any more.
    let s = app.settings.borrow().clone();
    if s.stop_when_idle
        && vm.headless
        && app.had_sessions.get()
        && app.sessions.borrow().is_empty()
        && app.pending.borrow().is_empty()
        && app.opening.borrow().is_empty()
    {
        app.had_sessions.set(false);
        toast(app, "The last app closed: shutting macOS down");
        stop_vm(app, false);
    }
}

fn sample_host(app: &App) {
    let pid = app.vm.borrow().pid;
    let Some(sample) = pid.and_then(backend::host_sample) else { return };
    let now = Instant::now();
    let cpus = app.config.borrow().as_ref().map(|c| c.cpus).filter(|&c| c > 0).unwrap_or(1) as f64;
    if let Some((then, secs)) = app.last_cpu.get() {
        let dt = now.duration_since(then).as_secs_f64();
        if dt > 0.2 {
            let pct = ((sample.cpu_seconds - secs) / dt / cpus * 100.0).clamp(0.0, 100.0);
            let mut h = app.cpu_history.borrow_mut();
            if h.len() == CPU_HISTORY {
                h.pop_front();
            }
            h.push_back(pct);
        }
    }
    app.last_cpu.set(Some((now, sample.cpu_seconds)));
    let set = |key: &str, text: &str, level: Option<f64>| {
        if let Some(s) = app.ui.stats.get(key) {
            s.value.set_label(text);
            if let (Some(bar), Some(v)) = (&s.level, level) {
                bar.set_value(v.clamp(0.0, 1.0));
            }
        }
    };
    set("uptime", &backend::duration(sample.uptime), None);
    // QEMU's whole use (macOS's memory, graphics, QEMU itself), against this host's memory.
    let host = backend::host_memory_bytes();
    let mem = format!("{} of {}", backend::bytes(sample.rss_bytes), backend::bytes(host));
    set("memory", &mem, (host > 0).then(|| sample.rss_bytes as f64 / host as f64));
}

// ---------------------------------------------------------------------------------------------
// Apps

fn load_apps(app: &Rc<App>) {
    if !app.vm.borrow().running {
        toast(app, "The app list is read from macOS: start it first");
        return;
    }
    app.apps_loaded.set(true);
    let s = app.settings.borrow().clone();
    background(app, move || backend::list_apps(&s), |app, r| match r {
        Ok(apps) => {
            *app.apps.borrow_mut() = apps.clone();
            fill_apps(app);
            let s = app.settings.borrow().clone();
            background(app, move || backend::fetch_icons(&s, &apps), |app, wrote| {
                let rows = app.ui.rows.borrow();
                for a in wrote {
                    if let Some((_, _, img)) = rows.get(&a) {
                        img.set_from_file(Some(backend::icon_path(&a)));
                    }
                }
            });
        }
        Err(e) => {
            app.apps_loaded.set(false);
            toast(app, &format!("Could not read the app list: {e}"));
        }
    });
}

fn fill_apps(app: &Rc<App>) {
    app.ui.list.remove_all();
    let mut rows = app.ui.rows.borrow_mut();
    rows.clear();
    for name in app.apps.borrow().iter() {
        let icon = backend::icon_path(name);
        let img = if icon.exists() {
            gtk::Image::from_file(&icon)
        } else {
            gtk::Image::from_icon_name("application-x-executable-symbolic")
        };
        img.set_pixel_size(32);
        let button = gtk::Button::builder().label("Open").valign(gtk::Align::Center).build();
        let row = adw::ActionRow::builder().title(name.as_str()).activatable_widget(&button).build();
        row.add_prefix(&img);
        row.add_suffix(&button);
        let n = name.clone();
        button.connect_clicked(glib::clone!(#[weak] app, move |_| toggle_app(&app, &n)));
        app.ui.list.append(&row);
        rows.insert(name.clone(), (row, button, img));
    }
    let empty = rows.is_empty();
    drop(rows);
    app.ui.no_apps.set_visible(empty);
    app.ui.apps_scroll.set_visible(!empty);
    refresh(app);
}

/// Closes `name`'s windows (and quits it, per the settings), whether or not it is known open.
fn close_app(app: &Rc<App>, name: &str) {
    let s = app.settings.borrow().clone();
    let n = name.to_string();
    app.opening.borrow_mut().retain(|a| a != name);
    app.pending.borrow_mut().retain(|a| a != name);
    let running = app.vm.borrow().running;
    background(app, move || backend::close_app(&s, &n), move |app, r| {
        if let (Err(e), true) = (r, running) {
            toast(app, &format!("Could not quit the app: {e}"));
        }
        poll(app);
    });
}

fn toggle_app(app: &Rc<App>, name: &str) {
    if app.sessions.borrow().iter().any(|a| a == name) {
        return close_app(app, name);
    }
    if app.pending.borrow().iter().any(|a| a == name) || app.opening.borrow().iter().any(|a| a == name) {
        return;
    }
    let vm = app.vm.borrow().clone();
    if !vm.exists {
        toast(app, "There is no macOS VM: choose one in Settings");
        return;
    }
    app.pending.borrow_mut().push(name.to_string());
    if !vm.running && app.busy.borrow().is_none() {
        start_vm(app, true);
    }
    refresh(app);
    poll(app);
}

fn launch(app: &Rc<App>, name: String) {
    app.opening.borrow_mut().push(name.clone());
    refresh(app);
    let s = app.settings.borrow().clone();
    let n = name.clone();
    background(app, move || backend::open_app(&s, &n), move |app, r| {
        if let Err(e) = r {
            app.opening.borrow_mut().retain(|a| *a != name);
            toast(app, &format!("Could not open {name}: {e}"));
        }
        poll(app);
    });
}

// ---------------------------------------------------------------------------------------------
// Showing the state

fn refresh(app: &App) {
    let vm = app.vm.borrow().clone();
    let busy = app.busy.borrow().clone();
    let s = app.settings.borrow().clone();
    let booting = vm.running && !app.pending.borrow().is_empty();
    let ui = &app.ui;

    let setup = setup::SetupState::load();
    let unfinished = vm.exists && setup.vm == s.vm && setup.stage != "ready" && !setup.stage.is_empty();
    let (title, description) = if !vm.exists && busy.is_none() {
        ("Set Up macOS".to_string(), "CoreFerry makes a virtual Mac for you: you install macOS in it, CoreFerry does the rest.".to_string())
    } else if !vm.running {
        ("macOS Is Off".into(), "Start it in its own window, or for apps alone: they open as Linux windows.".into())
    } else if vm.headless {
        ("macOS Is Running for Apps".into(), "There is no desktop window: its apps open as Linux windows.".into())
    } else {
        ("macOS Is Running".into(), "In its own window. Its apps can also open as Linux windows.".into())
    };
    let title = match busy.as_deref() {
        Some(b) if b.starts_with("Starting") => "Starting macOS".into(),
        Some(b) if b.starts_with("Shutting") || b.starts_with("Powering") => "Shutting Down".into(),
        _ if booting => "Starting macOS".into(),
        _ => title,
    };
    ui.status.set_title(&title);
    let description = match (&busy, booting) {
        (Some(b), _) => b.clone(),
        (None, true) => "Waiting for macOS to boot to open the app…".into(),
        _ => description,
    };
    ui.status.set_description(Some(&glib::markup_escape_text(&description)));
    let working = busy.is_some() || booting;
    ui.spinner.set_visible(working);
    ui.set_up.set_visible((!vm.exists || unfinished) && busy.is_none());
    ui.set_up.set_label(if unfinished { "Continue Setup…" } else { "Set Up macOS…" });
    ui.start_desktop.set_visible(vm.exists && !vm.running && busy.is_none());
    ui.start_apps.set_visible(vm.exists && !vm.running && busy.is_none());
    ui.stop.set_visible(vm.running && busy.is_none());
    ui.force.set_visible(vm.running || busy.as_deref().is_some_and(|b| b.starts_with("Shutting")));

    ui.banner.set_revealed(!vm.running && busy.is_none());
    let sessions = app.sessions.borrow();
    let pending = app.pending.borrow();
    let opening = app.opening.borrow();
    for (name, (row, button, _)) in ui.rows.borrow().iter() {
        let open = sessions.contains(name);
        let waiting = pending.contains(name) || opening.contains(name);
        row.set_subtitle(if open { "Open" } else if waiting { "Opening…" } else { "" });
        button.set_label(if open { "Close" } else { "Open" });
        button.set_sensitive(!waiting);
        if open {
            button.add_css_class("destructive-action");
        } else {
            button.remove_css_class("destructive-action");
        }
    }

    let set = |key: &str, text: &str, level: Option<f64>| {
        if let Some(s) = ui.stats.get(key) {
            s.value.set_label(text);
            if let (Some(bar), Some(v)) = (&s.level, level) {
                bar.set_value(v.clamp(0.0, 1.0));
            }
        }
    };
    let state = if !vm.running {
        "Off".to_string()
    } else if vm.headless {
        "Running, for apps".into()
    } else {
        "Running, desktop".into()
    };
    set("state", &state, None);
    let cpu = app.cpu_history.borrow().back().copied();
    let config = app.config.borrow();
    set(
        "cpu",
        &match (cpu, config.as_ref()) {
            (Some(c), Some(cfg)) if vm.running => format!("{c:.0} % of {} cores", cfg.cpus),
            _ => "—".into(),
        },
        None,
    );
    if !vm.running {
        set("uptime", "—", None);
        set("memory", "—", Some(0.0));
    }
    let disk = config.as_ref().and_then(|c| c.disk.as_deref()).and_then(backend::disk_usage);
    set("disk", &disk.map(backend::bytes).unwrap_or_else(|| "—".into()), None);
    let g = app.guest.lock().unwrap().clone();
    set("version", g.version.as_deref().unwrap_or("—"), None);
    set("load", g.load.as_deref().unwrap_or("—"), None);
    set(
        "gmemory",
        &g.memory_free_percent.map(|p| format!("{p} %")).unwrap_or_else(|| "—".into()),
        Some(g.memory_free_percent.map(|p| p as f64 / 100.0).unwrap_or(0.0)),
    );
    set("gdisk", g.disk.as_deref().unwrap_or("—"), None);
    set("apps", &if sessions.is_empty() { "None".to_string() } else { sessions.join(", ") }, None);
    ui.cpu_graph.queue_draw();
}

/// The CPU history: a filled line, newest at the right, 0–100 %.
fn draw_graph(area: &gtk::DrawingArea, cr: &gtk::cairo::Context, w: i32, h: i32, hist: &VecDeque<f64>) {
    let (w, h) = (w as f64, h as f64);
    #[allow(deprecated)]
    let fg = area.style_context().color();
    cr.set_source_rgba(fg.red() as f64, fg.green() as f64, fg.blue() as f64, 0.08);
    cr.rectangle(0.0, 0.0, w, h);
    let _ = cr.fill();
    if hist.len() < 2 {
        return;
    }
    let step = w / (CPU_HISTORY - 1) as f64;
    let x0 = w - step * (hist.len() - 1) as f64;
    let y = |v: f64| h - 2.0 - (h - 4.0) * v / 100.0;
    cr.move_to(x0, y(hist[0]));
    for (i, v) in hist.iter().enumerate().skip(1) {
        cr.line_to(x0 + step * i as f64, y(*v));
    }
    // Adwaita's blue accent.
    cr.set_source_rgba(0.21, 0.52, 0.89, 1.0);
    cr.set_line_width(2.0);
    let _ = cr.stroke_preserve();
    cr.line_to(w, h);
    cr.line_to(x0, h);
    cr.close_path();
    cr.set_source_rgba(0.21, 0.52, 0.89, 0.2);
    let _ = cr.fill();
}

// ---------------------------------------------------------------------------------------------
// Settings

fn show_settings(app: &Rc<App>) {
    let s = app.settings.borrow().clone();
    let dialog = adw::PreferencesDialog::new();

    let general = adw::PreferencesPage::builder().title("General").icon_name("preferences-system-symbolic").build();
    let windows = adw::PreferencesGroup::builder().title("Mac App Windows").build();
    let ctrl = adw::SwitchRow::builder()
        .title("Ctrl Acts as ⌘")
        .subtitle("Linux shortcuts (Ctrl+C, Ctrl+Q…) work in Mac apps")
        .active(s.ctrl_is_cmd)
        .build();
    let menubar = adw::SwitchRow::builder()
        .title("Menu Bar in Windows")
        .subtitle("The app's menus show above each of its windows")
        .active(s.menubar)
        .build();
    let radius = adw::SpinRow::with_range(0.0, 40.0, 1.0);
    radius.set_title("Corner Radius");
    radius.set_value(s.radius as f64);
    let quit = adw::SwitchRow::builder()
        .title("Quit Apps When Closed Here")
        .subtitle("Closing an app from CoreFerry also quits it in macOS")
        .active(s.quit_app_on_close)
        .build();
    let idle = adw::SwitchRow::builder()
        .title("Shut Down When the Last App Closes")
        .subtitle("Where macOS was started for apps alone")
        .active(s.stop_when_idle)
        .build();
    for r in [ctrl.upcast_ref::<gtk::Widget>(), menubar.upcast_ref(), radius.upcast_ref(), quit.upcast_ref(), idle.upcast_ref()] {
        windows.add(r);
    }
    windows.set_description(Some("Apps already open keep their settings until they are opened again."));
    general.add(&windows);
    let connection = adw::PreferencesGroup::builder().title("Connection").build();
    let vm_name = adw::EntryRow::builder().title("VM (reims-ctl)").text(s.vm.as_str()).build();
    let ssh = adw::EntryRow::builder().title("SSH Host").text(s.ssh.as_str()).build();
    let reims = adw::EntryRow::builder().title("reims-ctl Path (empty: automatic)").text(s.reims_ctl.as_str()).build();
    connection.add(&vm_name);
    connection.add(&ssh);
    connection.add(&reims);
    general.add(&connection);
    dialog.add(&general);

    // The VM's own settings: reims-ctl's, applied at its next start.
    let old = app.config.borrow().clone();
    let vm_page = adw::PreferencesPage::builder().title("Virtual Machine").icon_name("computer-symbolic").build();
    let hw = adw::PreferencesGroup::builder()
        .title("Hardware")
        .description("Changes apply the next time macOS starts.")
        .build();
    let cpus = adw::SpinRow::with_range(1.0, backend::host_cpus() as f64, 1.0);
    cpus.set_title("CPU Cores");
    let memory = adw::SpinRow::with_range(2.0, backend::host_memory_gib().max(4) as f64, 1.0);
    memory.set_title("Memory (GB)");
    let resolution = adw::EntryRow::builder().title("Resolution (WIDTHxHEIGHT)").build();
    let audio = adw::SwitchRow::builder().title("Audio").build();
    if let Some(c) = &old {
        cpus.set_value(c.cpus as f64);
        memory.set_value(c.memory as f64);
        resolution.set_text(&c.resolution);
        audio.set_active(c.audio);
    } else {
        hw.set_sensitive(false);
        hw.set_description(Some("The VM's settings could not be read."));
    }
    for r in [cpus.upcast_ref::<gtk::Widget>(), memory.upcast_ref(), resolution.upcast_ref(), audio.upcast_ref()] {
        hw.add(r);
    }
    vm_page.add(&hw);
    dialog.add(&vm_page);

    dialog.connect_closed(glib::clone!(#[weak] app, move |_| {
        let new = Settings {
            vm: vm_name.text().trim().to_string(),
            ssh: ssh.text().trim().to_string(),
            reims_ctl: reims.text().trim().to_string(),
            ctrl_is_cmd: ctrl.is_active(),
            menubar: menubar.is_active(),
            radius: radius.value() as u32,
            quit_app_on_close: quit.is_active(),
            stop_when_idle: idle.is_active(),
            ..app.settings.borrow().clone()
        };
        let vm_changed = new.vm != app.settings.borrow().vm;
        new.save();
        *app.settings.borrow_mut() = new.clone();
        if vm_changed {
            *app.config.borrow_mut() = None;
            app.apps_loaded.set(false);
            poll(&app);
            return;
        }
        if let Some(old) = old.clone() {
            let want = VmConfig {
                cpus: cpus.value() as u32,
                memory: memory.value() as u32,
                resolution: resolution.text().trim().to_string(),
                audio: audio.is_active(),
                disk: old.disk.clone(),
            };
            if want != old {
                background(&app, move || backend::set_config(&new, &old, &want).map(|c| (c, want)), |app, r| match r {
                    Ok((changed, want)) => {
                        if changed {
                            let running = app.vm.borrow().running;
                            *app.config.borrow_mut() = Some(want);
                            toast(app, if running { "Saved: they apply when macOS next starts" } else { "Saved" });
                        }
                    }
                    Err(e) => toast(app, &format!("The VM's settings were not changed: {e}")),
                });
            }
        }
    }));
    dialog.present(Some(&app.ui.window));
}

//! The setup dialog: checks, a new VM, installing macOS (by hand, in the VM's window), one command
//! in the Mac's Terminal, then CoreFerry's agent over SSH. Its progress is kept (`SetupState`), so
//! it opens again where it stopped.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adw::prelude::*;
use gtk::glib;

use crate::setup::{self, Bootstrap, NewVm, SetupState};
use crate::{App, background, poll, toast};

struct Wizard {
    app: Rc<App>,
    dialog: adw::Dialog,
    stack: gtk::Stack,
    // Working pages.
    work: adw::StatusPage,
    // Connect page.
    password: adw::PasswordEntryRow,
    command: gtk::Label,
    connect_status: gtk::Label,
    state: RefCell<SetupState>,
    bootstrap: RefCell<Option<Bootstrap>>,
}

pub fn show(app: &Rc<App>) {
    let state = SetupState::load();
    let dialog = adw::Dialog::builder().title("Set Up macOS").content_width(620).content_height(640).build();
    let stack = gtk::Stack::builder().transition_type(gtk::StackTransitionType::SlideLeftRight).vhomogeneous(false).build();
    let header = adw::HeaderBar::new();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&stack));
    dialog.set_child(Some(&toolbar));

    // ---- 1. Checks and the new VM
    let s = app.settings.borrow().clone();
    let start = adw::PreferencesPage::new();
    let intro = adw::PreferencesGroup::builder()
        .title("A Mac for CoreFerry")
        .description(
            "CoreFerry makes a virtual Mac, downloads macOS’s installer from Apple (about 1 GB), and turns \
             System Integrity Protection off in it so its apps can show as Linux windows. You install macOS \
             yourself in the VM’s window; CoreFerry does the rest. By installing macOS you accept Apple’s \
             software license.",
        )
        .build();
    start.add(&intro);
    let checks_group = adw::PreferencesGroup::builder().title("This Computer").build();
    let checks = setup::checks(&s);
    let blocking = checks.iter().any(|c| !c.ok && c.title != "Disk Space");
    for c in &checks {
        let row = adw::ActionRow::builder().title(c.title).subtitle(glib::markup_escape_text(&c.detail)).build();
        let icon = gtk::Image::from_icon_name(if c.ok { "object-select-symbolic" } else { "dialog-warning-symbolic" });
        icon.add_css_class(if c.ok { "success" } else { "warning" });
        row.add_suffix(&icon);
        checks_group.add(&row);
    }
    start.add(&checks_group);
    let vm_group = adw::PreferencesGroup::builder().title("The Virtual Mac").build();
    let taken = crate::backend::status(&s).map(|st| st.names).unwrap_or_default();
    let mut name = String::from("coreferry");
    let mut n = 2;
    while taken.contains(&name) {
        name = format!("coreferry{n}");
        n += 1;
    }
    let name_row = adw::EntryRow::builder().title("Name").text(name.as_str()).build();
    let host_cpus = crate::backend::host_cpus();
    let host_mem = crate::backend::host_memory_gib();
    let cpus = adw::SpinRow::with_range(2.0, host_cpus as f64, 1.0);
    cpus.set_title("CPU Cores");
    cpus.set_value((host_cpus / 2).clamp(2, 8) as f64);
    let memory = adw::SpinRow::with_range(4.0, host_mem.max(4) as f64, 1.0);
    memory.set_title("Memory (GB)");
    memory.set_value((host_mem / 2).clamp(4, 12) as f64);
    let disk = adw::SpinRow::with_range(64.0, 1024.0, 16.0);
    disk.set_title("Disk (GB)");
    disk.set_subtitle("Grows as it fills");
    disk.set_value(128.0);
    for r in [name_row.upcast_ref::<gtk::Widget>(), cpus.upcast_ref(), memory.upcast_ref(), disk.upcast_ref()] {
        vm_group.add(r);
    }
    start.add(&vm_group);
    let create = gtk::Button::builder().label("Create the Mac").halign(gtk::Align::Center).sensitive(!blocking).build();
    create.add_css_class("pill");
    create.add_css_class("suggested-action");
    let create_group = adw::PreferencesGroup::new();
    create_group.add(&create);
    start.add(&create_group);
    stack.add_named(&start, Some("start"));

    // ---- Working (creating, finishing)
    let spinner = adw::Spinner::builder().width_request(48).height_request(48).build();
    let work = adw::StatusPage::builder().title("Creating the Mac").child(&spinner).build();
    stack.add_named(&work, Some("work"));

    // ---- 2. Installing macOS
    let steps = gtk::Label::builder()
        .use_markup(true)
        .wrap(true)
        .xalign(0.0)
        .label(
            "1. Open the installer: the Mac’s window opens, showing macOS Recovery.\n\
             2. Choose <b>Disk Utility</b>, select the empty disk (about the size you gave), click \
             <b>Erase</b>, name it <b>Macintosh HD</b>, format <b>APFS</b>. Quit Disk Utility.\n\
             3. Choose <b>Reinstall macOS Tahoe</b> and install it on Macintosh HD. It downloads macOS and \
             restarts a few times: about an hour.\n\
             4. Go through the setup screens and create your account. Choose a <b>US keyboard</b> \
             (CoreFerry types for you with it). Signing in with an Apple ID is optional.\n\
             5. Once you see the macOS desktop, come back here.",
        )
        .build();
    let open_installer = gtk::Button::builder().label("Open the Installer").build();
    open_installer.add_css_class("pill");
    open_installer.add_css_class("suggested-action");
    let installed = gtk::Button::builder().label("macOS Is Installed").build();
    installed.add_css_class("pill");
    let install_box = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(18).build();
    install_box.append(&steps);
    let buttons = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).halign(gtk::Align::Center).build();
    buttons.append(&open_installer);
    buttons.append(&installed);
    install_box.append(&buttons);
    let install = adw::StatusPage::builder()
        .icon_name("system-software-install-symbolic")
        .title("Install macOS")
        .child(&adw::Clamp::builder().maximum_size(520).child(&install_box).build())
        .build();
    install.add_css_class("compact");
    stack.add_named(&gtk::ScrolledWindow::builder().child(&install).build(), Some("install"));

    // ---- 3. Connecting
    let connect = adw::PreferencesPage::new();
    let pw_group = adw::PreferencesGroup::builder()
        .title("Let CoreFerry In")
        .description(
            "One command in the Mac’s Terminal turns SSH on with a key of CoreFerry’s, lets your account use \
             sudo without its password, signs it in when the Mac starts, and keeps the Mac awake.",
        )
        .build();
    let password = adw::PasswordEntryRow::builder().title("Your macOS Password").build();
    pw_group.add(&password);
    let pw_note = gtk::Label::builder()
        .label("Used for signing in at startup and typed at sudo’s prompt. It is not kept here.")
        .wrap(true)
        .xalign(0.0)
        .css_classes(["dim-label", "caption"])
        .margin_top(6)
        .build();
    pw_group.add(&pw_note);
    connect.add(&pw_group);
    let cmd_group = adw::PreferencesGroup::builder().title("The Command").build();
    let command = gtk::Label::builder().selectable(true).wrap(true).xalign(0.0).css_classes(["monospace", "title-4"]).build();
    let type_it = gtk::Button::builder().label("Type It for Me").build();
    type_it.add_css_class("pill");
    type_it.add_css_class("suggested-action");
    let copy = gtk::Button::builder().label("Copy").build();
    copy.add_css_class("pill");
    let cmd_buttons = gtk::Box::builder().spacing(12).halign(gtk::Align::Center).margin_top(12).build();
    cmd_buttons.append(&type_it);
    cmd_buttons.append(&copy);
    let connect_status = gtk::Label::builder().wrap(true).css_classes(["dim-label"]).margin_top(12).build();
    let cmd_box = gtk::Box::builder().orientation(gtk::Orientation::Vertical).build();
    cmd_box.append(&command);
    cmd_box.append(&cmd_buttons);
    cmd_box.append(&connect_status);
    cmd_group.add(&cmd_box);
    let howto = gtk::Label::builder()
        .label(
            "Type It for Me opens Terminal in the Mac (⌘Space, “terminal”) and types the command and your \
             password. Or type the command yourself in the Mac’s Terminal.",
        )
        .wrap(true)
        .xalign(0.0)
        .css_classes(["dim-label", "caption"])
        .margin_top(12)
        .build();
    cmd_group.add(&howto);
    connect.add(&cmd_group);
    stack.add_named(&connect, Some("connect"));

    // ---- 4. Ready
    let done_button = gtk::Button::builder().label("Done").halign(gtk::Align::Center).build();
    done_button.add_css_class("pill");
    done_button.add_css_class("suggested-action");
    let ready = adw::StatusPage::builder()
        .icon_name("object-select-symbolic")
        .title("Your Mac Is Ready")
        .description("Open its apps from the Apps page: they show as Linux windows.")
        .child(&done_button)
        .build();
    stack.add_named(&ready, Some("ready"));

    let w = Rc::new(Wizard {
        app: app.clone(),
        dialog: dialog.clone(),
        stack: stack.clone(),
        work,
        password,
        command,
        connect_status,
        state: RefCell::new(state.clone()),
        bootstrap: RefCell::new(None),
    });

    create.connect_clicked(glib::clone!(#[weak] w, move |_| {
        let vm = NewVm {
            name: name_row.text().trim().to_string(),
            cpus: cpus.value() as u32,
            memory: memory.value() as u32,
            disk: disk.value() as u32,
        };
        if vm.name.is_empty() || !vm.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            toast(&w.app, "Name the Mac with letters, digits, - and _");
            return;
        }
        create_vm(&w, vm);
    }));
    open_installer.connect_clicked(glib::clone!(#[weak] w, move |b| {
        b.set_sensitive(false);
        let s = vm_settings(&w);
        background(&w.app, move || crate::backend::start(&s, false), glib::clone!(#[weak] b, move |app, r| {
            b.set_sensitive(true);
            if let Err(e) = r {
                toast(app, &format!("The Mac did not start: {e}"));
            }
            poll(app);
        }));
    }));
    installed.connect_clicked(glib::clone!(#[weak] w, move |_| {
        w.state.borrow_mut().stage = "installing".into();
        w.state.borrow().save();
        show_connect(&w);
    }));
    copy.connect_clicked(glib::clone!(#[weak] w, move |_| {
        w.dialog.clipboard().set_text(&w.command.label());
        toast(&w.app, "Copied");
    }));
    type_it.connect_clicked(glib::clone!(#[weak] w, move |b| {
        let pw = w.password.text().to_string();
        if pw.is_empty() {
            toast(&w.app, "Enter your macOS password first");
            return;
        }
        if !setup::typeable(&pw) {
            toast(&w.app, "The password has characters CoreFerry cannot type: type the command yourself");
            return;
        }
        // The script is made with the password (for signing in at startup): serve it again.
        if !start_bootstrap(&w) {
            return;
        }
        let port = w.bootstrap.borrow().as_ref().map(|b| b.port).unwrap_or(0);
        let display = w.state.borrow().vnc_display;
        b.set_sensitive(false);
        w.connect_status.set_label("Typing in the Mac…");
        background(&w.app, move || setup::type_bootstrap(display, port, &pw), glib::clone!(#[weak] w, #[weak] b, move |_, r| {
            b.set_sensitive(true);
            match r {
                Ok(()) => w.connect_status.set_label("Waiting for the Mac…"),
                Err(e) => w.connect_status.set_label(&format!("Could not type: {e}")),
            }
        }));
    }));
    done_button.connect_clicked(glib::clone!(#[weak] w, move |_| {
        w.dialog.close();
    }));
    w.password.connect_changed(glib::clone!(#[weak] w, move |_| {
        // A new password changes the script: serve the new one.
        if w.bootstrap.borrow().is_some() {
            start_bootstrap(&w);
        }
    }));

    // Where setup stopped.
    let page = match state.stage.as_str() {
        "created" if !state.vm.is_empty() => "install",
        "installing" => "connect",
        "connected" => "work",
        _ => "start",
    };
    stack.set_visible_child_name(page);
    match page {
        "connect" => show_connect(&w),
        "work" => finish(&w),
        _ => {}
    }
    // Keep the wizard alive with its dialog.
    let held = RefCell::new(Some(w.clone()));
    dialog.connect_closed(move |_| {
        held.borrow_mut().take();
    });
    dialog.present(Some(&app.ui.window));
}

/// The app's settings, pointed at the Mac being set up.
fn vm_settings(w: &Wizard) -> crate::settings::Settings {
    let st = w.state.borrow();
    crate::settings::Settings {
        vm: st.vm.clone(),
        ssh: st.ssh_host(),
        vnc: format!("127.0.0.1:{}", 5900 + st.vnc_display),
        surfaces: st.surfaces(),
        ..w.app.settings.borrow().clone()
    }
}

fn working(w: &Wizard, title: &str, line: &str) {
    w.work.set_title(title);
    w.work.set_description(Some(&glib::markup_escape_text(line)));
    w.stack.set_visible_child_name("work");
}

fn create_vm(w: &Rc<Wizard>, vm: NewVm) {
    working(w, "Creating the Mac", "Starting…");
    let s = w.app.settings.borrow().clone();
    let line = Arc::new(Mutex::new(String::new()));
    let shown = line.clone();
    let tick = glib::timeout_add_local(Duration::from_millis(300), glib::clone!(#[weak] w, #[upgrade_or] glib::ControlFlow::Break, move || {
        let l = shown.lock().unwrap().clone();
        if !l.is_empty() {
            w.work.set_description(Some(&glib::markup_escape_text(&l)));
        }
        glib::ControlFlow::Continue
    }));
    let tick = RefCell::new(Some(tick));
    background(
        &w.app,
        move || setup::create_vm(&s, &vm, &move |l| *line.lock().unwrap() = l),
        glib::clone!(#[weak] w, move |app, r| {
            if let Some(t) = tick.borrow_mut().take() {
                t.remove();
            }
            match r {
                Ok(state) => {
                    *w.state.borrow_mut() = state;
                    w.stack.set_visible_child_name("install");
                    poll(app);
                }
                Err(e) => {
                    toast(app, &format!("The Mac was not created: {e}"));
                    w.stack.set_visible_child_name("start");
                }
            }
        }),
    );
}

/// (Re)starts the one-shot server with the password as entered now; false where it failed.
fn start_bootstrap(w: &Rc<Wizard>) -> bool {
    let pw = w.password.text().to_string();
    match setup::serve_bootstrap((!pw.is_empty()).then_some(pw)) {
        Ok(b) => {
            w.command.set_label(&setup::bootstrap_command(b.port));
            *w.bootstrap.borrow_mut() = Some(b);
            true
        }
        Err(e) => {
            toast(&w.app, &format!("Could not start the setup server: {e}"));
            false
        }
    }
}

fn show_connect(w: &Rc<Wizard>) {
    w.stack.set_visible_child_name("connect");
    if w.bootstrap.borrow().is_none() && !start_bootstrap(w) {
        return;
    }
    w.connect_status.set_label("Waiting for the command to run in the Mac…");
    // Watch for the Mac's report.
    glib::timeout_add_local(Duration::from_secs(1), glib::clone!(#[weak] w, #[upgrade_or] glib::ControlFlow::Break, move || {
        let (user, fetched) = match w.bootstrap.borrow().as_ref() {
            Some(b) => (b.user.lock().unwrap().clone(), *b.fetched.lock().unwrap()),
            None => (None, false),
        };
        if let Some(user) = user {
            {
                let mut st = w.state.borrow_mut();
                st.user = user;
                st.stage = "connected".into();
                st.save();
            }
            finish(&w);
            return glib::ControlFlow::Break;
        }
        if fetched {
            w.connect_status.set_label("The Mac is running the setup…");
        }
        glib::ControlFlow::Continue
    }));
}

fn finish(w: &Rc<Wizard>) {
    working(w, "Finishing", "Connecting over SSH…");
    let state = w.state.borrow().clone();
    let line = Arc::new(Mutex::new(String::new()));
    let shown = line.clone();
    let tick = glib::timeout_add_local(Duration::from_millis(300), glib::clone!(#[weak] w, #[upgrade_or] glib::ControlFlow::Break, move || {
        let l = shown.lock().unwrap().clone();
        if !l.is_empty() {
            w.work.set_description(Some(&glib::markup_escape_text(&l)));
        }
        glib::ControlFlow::Continue
    }));
    let tick = RefCell::new(Some(tick));
    let st = state.clone();
    background(
        &w.app,
        move || setup::finish(&st, &move |l| *line.lock().unwrap() = l),
        glib::clone!(#[weak] w, move |app, r| {
            if let Some(t) = tick.borrow_mut().take() {
                t.remove();
            }
            match r {
                Ok(()) => {
                    let s = vm_settings(&w);
                    s.save();
                    *app.settings.borrow_mut() = s;
                    *app.config.borrow_mut() = None;
                    app.apps_loaded.set(false);
                    {
                        let mut st = w.state.borrow_mut();
                        st.stage = "ready".into();
                        st.save();
                    }
                    w.stack.set_visible_child_name("ready");
                    poll(app);
                }
                Err(e) => {
                    toast(app, &format!("Setup did not finish: {e}"));
                    w.stack.set_visible_child_name("connect");
                    w.connect_status.set_label(&format!("Setup did not finish: {e}. Run the command again."));
                }
            }
        }),
    );
}

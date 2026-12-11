//! One window: pick a zip, see whether it fits, extract it while the zip shrinks.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gio, glib};
use shrinkzip_core::plan::{self, Plan, size};
use shrinkzip_core::{Outcome, Progress};

const APP_ID: &str = "io.github.tuzkituan.shrinkzip";

const CSS: &str = "
.big-number { font-size: 1.1em; font-weight: 700; font-feature-settings: 'tnum'; }
.run-box { padding: 24px; }
";

enum Msg {
    Progress(Progress),
    Finished(Result<Outcome, String>),
}

pub fn run() -> glib::ExitCode {
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    let ui: Rc<RefCell<Option<Rc<Ui>>>> = Rc::default();
    let get = {
        let ui = ui.clone();
        move |app: &adw::Application| -> Rc<Ui> {
            let mut slot = ui.borrow_mut();
            slot.get_or_insert_with(|| Ui::build(app)).clone()
        }
    };
    let get2 = get.clone();
    app.connect_activate(move |app| get(app).window.present());
    app.connect_open(move |app, files, _| {
        let ui = get2(app);
        ui.window.present();
        if let Some(path) = files.first().and_then(|f| f.path()) {
            ui.load(path, None);
        }
    });
    app.run()
}

/// Runs `work` on a thread and hands its result to `done` on the main loop.
fn background<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static, done: impl FnOnce(T) + 'static) {
    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = tx.send_blocking(work());
    });
    glib::spawn_future_local(async move {
        if let Ok(v) = rx.recv().await {
            done(v);
        }
    });
}

struct Ui {
    window: adw::ApplicationWindow,
    stack: gtk::Stack,
    toasts: adw::ToastOverlay,
    open_btn: gtk::Button,

    zip_row: adw::ActionRow,
    out_row: adw::ActionRow,
    out_btn: gtk::Button,
    unpacked: gtk::Label,
    largest: gtk::Label,
    free: gtk::Label,
    checks: adw::PreferencesGroup,
    check_rows: RefCell<Vec<adw::ActionRow>>,
    start_btn: gtk::Button,

    run_title: gtk::Label,
    run_file: gtk::Label,
    run_bar: gtk::ProgressBar,
    run_files: gtk::Label,
    run_zip: gtk::Label,
    cancel_btn: gtk::Button,

    done_page: adw::StatusPage,

    plan: RefCell<Option<Plan>>,
    cancel: Arc<AtomicBool>,
}

fn value_label() -> gtk::Label {
    let l = gtk::Label::new(None);
    l.add_css_class("dim-label");
    l
}

/// A row with a number on the right; returns the row and that number's label.
fn info_row(title: &str) -> (adw::ActionRow, gtk::Label) {
    let row = adw::ActionRow::builder().title(title).build();
    let l = value_label();
    row.add_suffix(&l);
    (row, l)
}

impl Ui {
    fn build(app: &adw::Application) -> Rc<Self> {
        let css = gtk::CssProvider::new();
        css.load_from_string(CSS);
        gtk::style_context_add_provider_for_display(
            &gtk::gdk::Display::default().unwrap(),
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Shrinkzip")
            .default_width(560)
            .default_height(640)
            .build();
        let open_btn = gtk::Button::builder().label("Open Zip…").build();
        let header = adw::HeaderBar::new();
        header.pack_start(&open_btn);
        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();

        // Empty.
        let pick_btn = gtk::Button::builder()
            .label("Open Zip…")
            .halign(gtk::Align::Center)
            .build();
        pick_btn.add_css_class("pill");
        pick_btn.add_css_class("suggested-action");
        let empty = adw::StatusPage::builder()
            .icon_name("package-x-generic-symbolic")
            .title("Extract a Big Zip")
            .description(
                "For a disk too full to hold the zip and its files at once. \
                 The zip shrinks as the files come out, so you only need room for the biggest file.",
            )
            .child(&pick_btn)
            .build();
        stack.add_named(&empty, Some("empty"));

        // Plan.
        let zip_row = adw::ActionRow::builder().title("Zip").subtitle_selectable(true).build();
        let out_row = adw::ActionRow::builder()
            .title("Extract to")
            .subtitle_selectable(true)
            .build();
        let out_btn = gtk::Button::builder()
            .label("Change…")
            .valign(gtk::Align::Center)
            .build();
        out_row.add_suffix(&out_btn);
        let where_group = adw::PreferencesGroup::new();
        where_group.add(&zip_row);
        where_group.add(&out_row);

        let (unpacked_row, unpacked) = info_row("Unpacked");
        let (largest_row, largest) = info_row("Biggest file");
        largest_row.set_subtitle("The extra room needed at the peak");
        let (free_row, free) = info_row("Free space");
        let size_group = adw::PreferencesGroup::builder().title("Space").build();
        size_group.add(&unpacked_row);
        size_group.add(&largest_row);
        size_group.add(&free_row);

        let checks = adw::PreferencesGroup::builder().title("Checks").build();

        let start_btn = gtk::Button::builder()
            .label("Extract")
            .halign(gtk::Align::Center)
            .build();
        start_btn.add_css_class("pill");
        start_btn.add_css_class("destructive-action");
        let warn = gtk::Label::builder()
            .label(
                "The zip is used up as the files come out. \
                 You can stop and resume, but the zip can't be brought back.",
            )
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build();
        warn.add_css_class("dim-label");
        warn.add_css_class("caption");
        let start_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .build();
        start_box.append(&start_btn);
        start_box.append(&warn);

        let page = adw::PreferencesPage::new();
        page.add(&where_group);
        page.add(&size_group);
        page.add(&checks);
        let start_group = adw::PreferencesGroup::new();
        start_group.add(&start_box);
        page.add(&start_group);
        stack.add_named(&page, Some("plan"));

        // Running.
        let run_title = gtk::Label::builder().label("Extracting…").build();
        run_title.add_css_class("title-2");
        let run_file = gtk::Label::builder()
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        run_file.add_css_class("dim-label");
        let run_bar = gtk::ProgressBar::builder().show_text(true).build();
        let run_files = gtk::Label::builder().halign(gtk::Align::Start).hexpand(true).build();
        run_files.add_css_class("big-number");
        let run_zip = gtk::Label::builder().halign(gtk::Align::End).build();
        run_zip.add_css_class("big-number");
        let nums = gtk::Box::builder().spacing(12).build();
        nums.append(&run_files);
        nums.append(&run_zip);
        let cancel_btn = gtk::Button::builder().label("Stop").halign(gtk::Align::Center).build();
        cancel_btn.add_css_class("pill");
        let note = gtk::Label::builder()
            .label("Stopping is safe: open the same zip again to resume.")
            .wrap(true)
            .build();
        note.add_css_class("dim-label");
        note.add_css_class("caption");
        let run_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(16)
            .valign(gtk::Align::Center)
            .build();
        run_box.add_css_class("run-box");
        for w in [
            run_title.upcast_ref::<gtk::Widget>(),
            run_file.upcast_ref(),
            run_bar.upcast_ref(),
        ] {
            run_box.append(w);
        }
        run_box.append(&nums);
        run_box.append(&cancel_btn);
        run_box.append(&note);
        let clamp = adw::Clamp::builder().maximum_size(480).child(&run_box).build();
        stack.add_named(&clamp, Some("run"));

        // Done.
        let show_btn = gtk::Button::builder()
            .label("Open Folder")
            .halign(gtk::Align::Center)
            .build();
        show_btn.add_css_class("pill");
        show_btn.add_css_class("suggested-action");
        let done_page = adw::StatusPage::builder()
            .icon_name("folder-symbolic")
            .title("Done")
            .child(&show_btn)
            .build();
        stack.add_named(&done_page, Some("done"));

        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&stack));
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&toasts));
        window.set_content(Some(&view));

        let ui = Rc::new(Ui {
            window,
            stack,
            toasts,
            open_btn,
            zip_row,
            out_row,
            out_btn,
            unpacked,
            largest,
            free,
            checks,
            check_rows: RefCell::default(),
            start_btn,
            run_title,
            run_file,
            run_bar,
            run_files,
            run_zip,
            cancel_btn,
            done_page,
            plan: RefCell::default(),
            cancel: Arc::default(),
        });

        for b in [&ui.open_btn, &pick_btn] {
            let u = ui.clone();
            b.connect_clicked(move |_| u.pick_zip());
        }
        let u = ui.clone();
        ui.out_btn.connect_clicked(move |_| u.pick_out());
        let u = ui.clone();
        ui.start_btn.connect_clicked(move |_| u.confirm());
        let u = ui.clone();
        ui.cancel_btn.connect_clicked(move |b| {
            u.cancel.store(true, Ordering::Relaxed);
            b.set_sensitive(false);
            u.run_title.set_text("Stopping…");
        });
        let u = ui.clone();
        show_btn.connect_clicked(move |_| {
            if let Some(p) = u.plan.borrow().as_ref() {
                let _ = gio::AppInfo::launch_default_for_uri(
                    &gio::File::for_path(&p.out).uri(),
                    None::<&gio::AppLaunchContext>,
                );
            }
        });
        ui
    }

    fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(text));
    }

    fn running(&self) -> bool {
        self.stack.visible_child_name().as_deref() == Some("run")
    }

    fn pick_zip(self: &Rc<Self>) {
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Zip files"));
        filter.add_suffix("zip");
        filter.add_mime_type("application/zip");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        let dialog = gtk::FileDialog::builder()
            .title("Open Zip")
            .filters(&filters)
            .default_filter(&filter)
            .build();
        let u = self.clone();
        dialog.open(Some(&self.window), None::<&gio::Cancellable>, move |r| {
            if let Some(path) = r.ok().and_then(|f| f.path()) {
                u.load(path, None);
            }
        });
    }

    fn pick_out(self: &Rc<Self>) {
        let Some(plan) = self.plan.borrow().clone() else { return };
        let dialog = gtk::FileDialog::builder().title("Extract To").build();
        if let Some(parent) = plan.out.parent() {
            dialog.set_initial_folder(Some(&gio::File::for_path(parent)));
        }
        let u = self.clone();
        dialog.select_folder(Some(&self.window), None::<&gio::Cancellable>, move |r| {
            if let Some(dir) = r.ok().and_then(|f| f.path()) {
                // A folder of its own inside the one picked, unless the picked one is empty.
                let empty = std::fs::read_dir(&dir).is_ok_and(|mut d| d.next().is_none());
                let out = if empty {
                    dir
                } else {
                    dir.join(plan::default_out(&plan.zip).file_name().unwrap())
                };
                u.load(plan.zip.clone(), Some(out));
            }
        });
    }

    /// Reads the zip's index off the main thread, then shows the plan.
    fn load(self: &Rc<Self>, zip: PathBuf, out: Option<PathBuf>) {
        if self.running() {
            self.toast("Wait for the current zip to finish");
            return;
        }
        self.open_btn.set_sensitive(false);
        self.start_btn.set_sensitive(false);
        let u = self.clone();
        background(
            move || shrinkzip_core::inspect(&zip, out.as_deref()).map_err(|e| format!("{e:#}")),
            move |r| {
                u.open_btn.set_sensitive(true);
                match r {
                    Ok(plan) => u.show_plan(plan),
                    Err(e) => u.toast(&e),
                }
            },
        );
    }

    fn show_plan(&self, plan: Plan) {
        self.zip_row
            .set_subtitle(&format!("{} · {}", path_text(&plan.zip), size(plan.zip_len)));
        self.out_row.set_subtitle(&path_text(&plan.out));
        self.out_btn.set_visible(!plan.resuming);
        self.unpacked
            .set_text(&format!("{} in {} files", size(plan.total), plan.files));
        self.largest.set_text(&size(plan.largest));
        self.free.set_text(&size(plan.free));

        for r in self.check_rows.borrow_mut().drain(..) {
            self.checks.remove(&r);
        }
        let mut rows = Vec::new();
        if plan.resuming {
            rows.push(check_row(
                "media-playback-pause-symbolic",
                "Stopped part-way",
                &format!("{} of {} left to extract", size(plan.remaining), size(plan.total)),
            ));
        }
        if !plan.same_fs {
            rows.push(check_row(
                "dialog-information-symbolic",
                "The folder is on another disk",
                "Shrinking the zip won't free room there; a normal unzip would do",
            ));
        }
        for p in &plan.problems {
            let r = check_row("dialog-warning-symbolic", &capitalize(p), "");
            r.add_css_class("error");
            rows.push(r);
        }
        if plan.problems.is_empty() {
            let r = check_row(
                "object-select-symbolic",
                "Ready",
                "There is room, and every entry can be read safely",
            );
            r.add_css_class("success");
            rows.push(r);
        }
        for r in &rows {
            self.checks.add(r);
        }
        *self.check_rows.borrow_mut() = rows;

        self.start_btn
            .set_label(if plan.resuming { "Resume" } else { "Extract" });
        self.start_btn.set_sensitive(plan.problems.is_empty());
        *self.plan.borrow_mut() = Some(plan);
        self.stack.set_visible_child_name("plan");
    }

    fn confirm(self: &Rc<Self>) {
        let Some(plan) = self.plan.borrow().clone() else { return };
        if plan.resuming {
            self.start(plan);
            return;
        }
        let dialog = adw::AlertDialog::new(
            Some("Extract and Use Up the Zip?"),
            Some(&format!(
                "{} is cut down as each file comes out, and deleted at the end. \
                 Keep a copy elsewhere if you might need it again.",
                plan.zip.file_name().unwrap_or_default().to_string_lossy()
            )),
        );
        dialog.add_responses(&[("cancel", "Cancel"), ("extract", "Extract")]);
        dialog.set_response_appearance("extract", adw::ResponseAppearance::Destructive);
        dialog.set_close_response("cancel");
        let u = self.clone();
        dialog.connect_response(None, move |_, r| {
            if r == "extract" {
                u.start(plan.clone());
            }
        });
        dialog.present(Some(&self.window));
    }

    fn start(self: &Rc<Self>, plan: Plan) {
        self.cancel.store(false, Ordering::Relaxed);
        self.cancel_btn.set_sensitive(true);
        self.open_btn.set_sensitive(false);
        self.run_title.set_text("Extracting…");
        self.run_file.set_text("");
        self.stack.set_visible_child_name("run");

        let (tx, rx) = async_channel::unbounded();
        let cancel = self.cancel.clone();
        std::thread::spawn(move || {
            let mut last = Instant::now() - Duration::from_secs(1);
            let r = shrinkzip_core::extract(&plan, &cancel, |p| {
                if last.elapsed() >= Duration::from_millis(100) {
                    last = Instant::now();
                    let _ = tx.send_blocking(Msg::Progress(p.clone()));
                }
            });
            let _ = tx.send_blocking(Msg::Finished(r.map_err(|e| format!("{e:#}"))));
        });
        let u = self.clone();
        glib::spawn_future_local(async move {
            while let Ok(m) = rx.recv().await {
                match m {
                    Msg::Progress(p) => u.show_progress(&p),
                    Msg::Finished(r) => u.finished(r),
                }
            }
        });
    }

    fn show_progress(&self, p: &Progress) {
        let frac = if p.bytes == 0 {
            1.0
        } else {
            p.done_bytes as f64 / p.bytes as f64
        };
        self.run_bar.set_fraction(frac);
        self.run_bar
            .set_text(Some(&format!("{} of {}", size(p.done_bytes), size(p.bytes))));
        self.run_file.set_text(&p.current.to_string_lossy());
        self.run_files
            .set_text(&format!("{} of {} files", p.done_files, p.files));
        self.run_zip.set_text(&format!("Zip: {}", size(p.zip_len)));
    }

    fn finished(self: &Rc<Self>, r: Result<Outcome, String>) {
        self.open_btn.set_sensitive(true);
        let zip = self.plan.borrow().as_ref().map(|p| p.zip.clone());
        match r {
            Ok(Outcome::Done) => {
                if let Some(p) = self.plan.borrow().as_ref() {
                    self.done_page.set_description(Some(&format!(
                        "{} files are in {}. The zip is gone.",
                        p.files,
                        path_text(&p.out)
                    )));
                }
                self.stack.set_visible_child_name("done");
            }
            Ok(Outcome::Cancelled) => {
                self.toast("Stopped. Resume any time.");
                self.stack.set_visible_child_name("plan");
                if let Some(z) = zip {
                    self.load(z, None);
                }
            }
            Err(e) => {
                let dialog = adw::AlertDialog::new(Some("Extraction Stopped"), Some(&e));
                dialog.add_response("ok", "OK");
                dialog.present(Some(&self.window));
                self.stack.set_visible_child_name("plan");
                if let Some(z) = zip {
                    self.load(z, None);
                }
            }
        }
    }
}

fn check_row(icon: &str, title: &str, subtitle: &str) -> adw::ActionRow {
    let row = adw::ActionRow::builder().title(title).build();
    if !subtitle.is_empty() {
        row.set_subtitle(subtitle);
    }
    row.add_prefix(&gtk::Image::from_icon_name(icon));
    row
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// The path with the home folder shown as ~.
fn path_text(p: &Path) -> String {
    let home = glib::home_dir();
    match p.strip_prefix(&home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    }
}

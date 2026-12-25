//! A launcher for a game recompiled with recomp, in egui: it installs the game from its CD or an
//! image of it, shows the port's settings (the pages of `Game::options`, outside the game: what
//! they save in the registry), backs up saves and starts the game. What it does is the same for every
//! game; how it looks is the game's own (`Look`).
//!
//! A game's launcher is a program of its own next to the game's (`launcher/` in the template):
//!
//! ```ignore
//! fn main() -> launcher::eframe::Result {
//!     launcher::run(launcher::Launcher::new(&mygame::GAME, look::MyLook, "mygame"))
//! }
//! ```
//!
//! Its files: `launcher.cfg` (the CD image chosen; every image of a game with several CDs) and
//! `backups/` next to it; the game files are where the game looks for them
//! (`win32::setup::root`).

pub mod look;
mod saves;

pub use eframe::{self, egui};
pub use look::{Look, Plain};

use eframe::egui::{ComboBox, RichText, Sense, vec2};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use win32::Game;
use win32::platform::options::Page;

/// A word or sentence of the launcher in the game's language (`Game::text`).
fn t(english: &'static str) -> &'static str {
    win32::game::text(english)
}

/// `template` (a sentence from `t`) with each `{}` replaced by the next of `args`: a
/// translation may put them where its language wants them, in the same order.
fn fill(template: &str, args: &[&dyn std::fmt::Display]) -> String {
    let mut out = String::new();
    let mut args = args.iter();
    let mut rest = template;
    while let Some(k) = rest.find("{}") {
        out += &rest[..k];
        if let Some(a) = args.next() {
            out += &a.to_string();
        }
        rest = &rest[k + 2..];
    }
    out + rest
}

/// A tab of the game's own (its tools): drawn with the launcher's look; what it returns goes to
/// the status line.
pub struct Tab {
    pub title: &'static str,
    pub ui: Box<dyn FnMut(&mut egui::Ui, &dyn Look) -> Option<String>>,
}

/// What a game's launcher is made of.
pub struct Launcher {
    pub game: &'static dyn Game,
    pub look: Box<dyn Look>,
    /// the game's program next to the launcher, without ".exe": "fcop"
    pub program: &'static str,
    /// shown in the header: the launcher crate's `env!("CARGO_PKG_VERSION")`
    pub version: &'static str,
    pub icon: Option<egui::IconData>,
    /// the game's own tabs, after the launcher's
    pub tabs: Vec<Tab>,
}

impl Launcher {
    pub fn new(
        game: &'static dyn Game,
        look: impl Look + 'static,
        program: &'static str,
    ) -> Launcher {
        Launcher {
            game,
            look: Box::new(look),
            program,
            version: "",
            icon: None,
            tabs: Vec::new(),
        }
    }
}

/// Open the launcher's window; returns when it is closed.
pub fn run(l: Launcher) -> eframe::Result {
    win32::game::set(l.game);
    let (size, min) = l.look.window_size();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(format!("{} - {}", win32::setup::title(), t("Launcher")))
        .with_inner_size(size)
        .with_min_inner_size(min);
    if let Some(icon) = l.icon.clone() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "launcher",
        options,
        Box::new(|cc| {
            l.look.install(&cc.egui_ctx);
            Ok(Box::new(App::new(l, &cc.egui_ctx)))
        }),
    )
}

/// The game folder the game is (or will be) set up in, where its settings are saved.
fn settings_dir() -> PathBuf {
    win32::setup::root().join(win32::game::id().folder)
}

/// The launcher's folder: its settings, its backups and the game's program.
fn home() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// A setting's row in a settings tab.
const ROW_HEIGHT: f32 = 26.0;
/// A settings tab with more rows than this is shown in two columns.
const LONG_PAGE: usize = 10;

/// What a task on its own thread reports.
enum Msg {
    Progress(String),
    /// a task ended well
    Done(String),
    Failed(String),
    /// the game is set up: its EXE
    Installed(PathBuf),
    Launched,
    /// a CD image found next to the launcher or in game_files, or the game's CD in a drive
    Found(PathBuf),
    /// the CD drives with a disc in them
    Drives(Vec<PathBuf>),
    /// the images of a game with several CDs, as `setup::find_discs` found them
    Discs(Vec<Option<PathBuf>>),
}

struct Status {
    text: String,
    error: bool,
}

struct App {
    l: Launcher,
    tab: usize,
    settings: saves::Settings,
    /// the game's EXE, when it is set up
    exe: Option<PathBuf>,
    /// `Game::options` without what needs the running game (also before the game is set up:
    /// they are saved into the game folder, made for them)
    pages: Vec<Page>,
    backups: Vec<String>,
    backup: usize,
    status: Status,
    busy: bool,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    ctx: egui::Context,
    /// the restore waiting for the player's yes
    ask_restore: bool,
    /// the CD drives with a disc in them (before the game is set up)
    drives: Vec<PathBuf>,
}

impl App {
    fn new(l: Launcher, ctx: &egui::Context) -> App {
        let (tx, rx) = channel();
        // `--tab=2`: the tab shown at the start (to look at one without a click)
        let tab = std::env::args()
            .find_map(|a| a.strip_prefix("--tab=")?.parse().ok())
            .unwrap_or(0);
        let mut app = App {
            l,
            tab,
            settings: saves::Settings::load(&home()),
            exe: None,
            pages: Vec::new(),
            backups: Vec::new(),
            backup: 0,
            status: Status {
                text: t("Ready.").into(),
                error: false,
            },
            busy: false,
            tx,
            rx,
            ctx: ctx.clone(),
            ask_restore: false,
            drives: Vec::new(),
        };
        match win32::setup::installed(&win32::setup::root()) {
            Some(exe) => app.installed(exe),
            // the settings before the first start: in the folder the game will be set up in
            None => {
                win32::platform::set_game_dir(settings_dir());
            }
        }
        app.pages = app
            .l
            .game
            .options()
            .into_iter()
            .map(|mut p| {
                // (bindings and controls to learn: in the game, which reads keys and pads)
                p.rows.retain(|r| {
                    use win32::platform::options::Kind;
                    !r.run_only && !matches!(r.kind, Kind::Bind(..) | Kind::Learn(..))
                });
                p
            })
            .filter(|p| !p.rows.is_empty())
            .collect();
        app.refresh_backups();
        if !win32::setup::edition().discs.is_empty() {
            // a CD's place for each; an image that is no longer there (a .cue: with the file it
            // names), not that CD's or another edition's than the first one's is forgotten
            app.settings.discs = win32::setup::saved_discs(&home())
                .into_iter()
                .map(|d| d.map_or(String::new(), |p| p.display().to_string()))
                .collect();
            app.settings.discs.resize(win32::setup::edition().discs.len(), String::new());
            app.settings.image = app.settings.discs[0].clone();
            // the others around one that is known
            let known = app.settings.discs.iter().find(|d| !d.is_empty()).cloned();
            if let Some(d) = known.filter(|_| app.missing_disc().is_some()) {
                app.look_for_discs(PathBuf::from(d));
            }
        }
        if app.exe.is_none() {
            // a drive with no disc can take seconds to answer
            let (tx, ctx) = (app.tx.clone(), ctx.clone());
            std::thread::spawn(move || {
                let _ = tx.send(Msg::Drives(win32::cdrom::drives()));
                ctx.request_repaint();
            });
        }
        if app.exe.is_none() && app.settings.image.is_empty() {
            let (tx, ctx) = (app.tx.clone(), ctx.clone());
            std::thread::spawn(move || {
                let root = win32::setup::root();
                if let Some(p) = win32::setup::found_image(&root).or_else(win32::setup::found_disc)
                {
                    let _ = tx.send(Msg::Found(p));
                    ctx.request_repaint();
                }
            });
        }
        app
    }

    /// The game is set up: its settings are its folder's registry (when the launcher started
    /// before the game was set up, the folder was named already: the same one).
    fn installed(&mut self, exe: PathBuf) {
        let dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
        win32::platform::set_game_dir(dir);
        self.exe = Some(exe);
    }

    fn game_dir(&self) -> Option<PathBuf> {
        Some(self.exe.as_ref()?.parent()?.to_path_buf())
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.status = Status {
            text: text.into(),
            error,
        };
    }

    fn refresh_backups(&mut self) {
        self.backups = saves::list(&home().join(saves::BACKUP_DIR));
        self.backup = self.backup.min(self.backups.len().saturating_sub(1));
    }

    /// A game with several CDs: the first of them without an image.
    fn missing_disc(&self) -> Option<usize> {
        saves::missing_disc(win32::setup::edition().discs, &self.settings.discs)
    }

    /// Look for the game's CD images around `image` on a thread of its own (`Msg::Discs`).
    fn look_for_discs(&self, image: PathBuf) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Discs(win32::setup::find_discs(&image)));
            ctx.request_repaint();
        });
    }

    /// The player chose `image` for CD `k` (from 0): taken when it is that CD, and the CDs
    /// still without an image are looked for around it. That CD of another edition (language)
    /// than the images so far: the launcher changes to that edition and forgets the others'
    /// images; the game changes over at its next start (`setup::game_exe`).
    fn choose_disc(&mut self, k: usize, image: PathBuf) {
        let labels = win32::setup::edition().discs;
        match win32::setup::image_label(&image) {
            Ok(label) if win32::setup::disc_named(&label).is_some_and(|(_, n)| n == k) => {
                let (edition, _) = win32::setup::disc_named(&label).unwrap();
                if !std::ptr::eq(edition, win32::setup::edition()) {
                    win32::setup::set_edition(edition);
                    self.settings.discs = vec![String::new(); edition.discs.len()];
                }
                self.settings.discs[k] = image.display().to_string();
                self.settings.image = self.settings.discs[0].clone();
                self.save_settings();
                self.say(format!("CD {}: {}", k + 1, image.display()), false);
                self.look_for_discs(image);
            }
            Ok(label) => self.say(
                fill(t("That is {}, not CD {} ({})."), &[&label, &(k + 1), &labels[k]]),
                true,
            ),
            Err(e) => self.say(e, true),
        }
    }

    /// What `setup::find_discs` found goes into the places still empty.
    fn found_discs(&mut self, found: Vec<Option<PathBuf>>) {
        let mut new = false;
        for (d, f) in self.settings.discs.iter_mut().zip(found) {
            if let (true, Some(f)) = (d.is_empty(), f) {
                *d = f.display().to_string();
                new = true;
            }
        }
        if new {
            self.settings.image = self.settings.discs[0].clone();
            self.save_settings();
        }
    }

    fn save_settings(&mut self) {
        if let Err(e) = self.settings.save(&home()) {
            self.say(fill(t("Cannot save the launcher's settings: {}"), &[&e]), true);
        }
    }

    /// Set the game up from the chosen image on a thread of its own; then start it with `play`.
    fn install(&mut self, play: bool) {
        if let Some(k) = self.missing_disc() {
            self.say(
                fill(t("The image of CD {} is missing. Choose it on the Game page."), &[&(k + 1)]),
                true,
            );
            return;
        }
        self.save_settings();
        self.busy = true;
        self.say(t("Installing the game..."), false);
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        let image = PathBuf::from(self.settings.image.trim());
        let program = self.program();
        let exe = self.exe.clone();
        let perf_log = self.settings.perf_log;
        std::thread::spawn(move || {
            let send = |m: Msg| {
                let _ = tx.send(m);
                ctx.request_repaint();
            };
            let result = (|| {
                let exe = match exe {
                    Some(exe) => exe,
                    None => {
                        if image.as_os_str().is_empty() {
                            return Err(t(
                                "Choose the game's CD (its drive) or an image of it first.",
                            )
                            .to_string());
                        }
                        let (tx, ctx) = (tx.clone(), ctx.clone());
                        win32::splash::set_listener(Some(Box::new(move |t: &str| {
                            let _ = tx.send(Msg::Progress(t.to_string()));
                            ctx.request_repaint();
                        })));
                        // a folder: a CD drive, a copied CD or an installed game
                        let exe = if image.is_dir() {
                            win32::setup::install_disc(&image, &win32::setup::root())
                        } else {
                            win32::setup::install_image(&image, &win32::setup::root())
                        };
                        win32::splash::set_listener(None);
                        let exe = exe?;
                        send(Msg::Installed(exe.clone()));
                        exe
                    }
                };
                if play {
                    if !program.is_file() {
                        return Err(fill(
                            t("The game's program is missing: {}"),
                            &[&program.display()],
                        ));
                    }
                    let mut args = vec![exe.as_os_str()];
                    if perf_log {
                        args.push(std::ffi::OsStr::new("--sample"));
                    }
                    // without our handles: the game would keep the OpenGL driver's until its
                    // end (win32::spawn); it writes its log itself (no console)
                    #[cfg(windows)]
                    let started = win32::spawn::start(&program, &args);
                    // elsewhere its output goes into the log beside it, for players' reports
                    #[cfg(not(windows))]
                    let started = {
                        let mut cmd = std::process::Command::new(&program);
                        cmd.args(&args);
                        if let Ok(log) = std::fs::File::create(home().join(win32::game::id().log_file))
                            && let Ok(err) = log.try_clone()
                        {
                            cmd.stdout(log).stderr(err);
                        }
                        cmd.spawn().map(drop)
                    };
                    started
                        .map_err(|e| fill(t("Cannot start {}: {}"), &[&program.display(), &e]))?;
                    send(Msg::Launched);
                } else {
                    send(Msg::Done(t("The game is installed.").into()));
                }
                Ok(())
            })();
            if let Err(e) = result {
                send(Msg::Failed(e));
            }
        });
    }

    fn program(&self) -> PathBuf {
        home().join(format!(
            "{}{}",
            self.l.program,
            std::env::consts::EXE_SUFFIX
        ))
    }

    fn messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Progress(t) => self.say(t, false),
                Msg::Done(t) => {
                    self.say(t, false);
                    self.busy = false;
                }
                Msg::Failed(t) => {
                    self.say(t, true);
                    self.busy = false;
                }
                Msg::Installed(exe) => self.installed(exe),
                Msg::Launched => {
                    // the game runs on its own: the launcher's work is done
                    self.busy = false;
                    self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Msg::Drives(d) => self.drives = d,
                Msg::Discs(found) => self.found_discs(found),
                // one of the game's several CDs: its place by its label, the others around it
                Msg::Found(p) if !win32::setup::edition().discs.is_empty() => {
                    // the edition is the found image's
                    if let Ok(Some((e, _))) = win32::setup::disc_of(&p)
                        && !std::ptr::eq(e, win32::setup::edition())
                        && self.settings.discs.iter().all(|d| d.is_empty())
                    {
                        win32::setup::set_edition(e);
                        self.settings.discs = vec![String::new(); e.discs.len()];
                    }
                    self.look_for_discs(p)
                }
                Msg::Found(p) => {
                    if self.settings.image.is_empty() {
                        self.settings.image = p.display().to_string();
                    }
                }
            }
        }
    }

    /// The tabs: the game, the settings' pages, saves, the game's own.
    fn titles(&self) -> Vec<&'static str> {
        let mut v = vec![t("Game")];
        v.extend(self.pages.iter().map(|p| t(p.title)));
        v.push(t("Saves"));
        v.extend(self.l.tabs.iter().map(|tab| t(tab.title)));
        v
    }

    fn game_tab(&mut self, ui: &mut egui::Ui) {
        let mut install = false;
        let look = &*self.l.look;
        look.section(ui, t("Installation"));
        let discs = win32::setup::edition().discs;
        // (CD, image) the player chose
        let mut chosen = None;
        if !discs.is_empty() {
            if let Some(dir) = self.game_dir() {
                look.note(ui, &fill(t("Installed in {}"), &[&dir.display()]));
            }
            look.note(ui, t("Choose the image of CD 1 (.cue with its .bin file, .iso, .bin, .img, .mdf); the launcher looks for the others next to it. The images are read while you play and never changed."));
            egui::Grid::new("discs").num_columns(3).show(ui, |ui| {
                for k in 0..discs.len() {
                    let image = self.settings.discs.get(k).map_or("", |d| d.as_str());
                    ui.label(format!("CD {}", k + 1));
                    if look
                        .button(ui, t("Image"))
                        .on_hover_text(fill(t("Choose the image of CD {}"), &[&(k + 1)]))
                        .clicked()
                        && let Some(p) = rfd::FileDialog::new()
                            .add_filter(t("CD image"), &["cue", "iso", "bin", "img", "mdf"])
                            .pick_file()
                    {
                        chosen = Some((k, p));
                    }
                    // (no tick: a look's font need not have one)
                    if image.is_empty() {
                        ui.weak(t("not found"));
                    } else {
                        // a long path is cut at the tab's edge (whole when pointed at)
                        ui.add(egui::Label::new(image).truncate()).on_hover_text(image);
                    }
                    ui.end_row();
                }
            });
            if self.exe.is_none() && look.button(ui, t("Install")).clicked() {
                install = true;
            }
        }
        match self.game_dir() {
            _ if !discs.is_empty() => {}
            Some(dir) => look.note(ui, &fill(t("Installed in {}"), &[&dir.display()])),
            None => {
                look.note(ui, t("The game's CD in a drive, or an image of it (.cue with its .bin files, .iso, .bin, .img, .mdf): the game and its music installed at the first Play, the CD or image never changed."));
                ui.add(
                    egui::TextEdit::singleline(&mut self.settings.image)
                        .desired_width(f32::INFINITY)
                        .hint_text(t("No CD or image chosen")),
                );
                // under the field, from its left edge
                ui.horizontal(|ui| {
                    if look
                        .button(ui, t("Image"))
                        .on_hover_text(t("Choose an image of the CD"))
                        .clicked()
                        && let Some(p) = rfd::FileDialog::new()
                            .add_filter(t("CD image"), &["cue", "iso", "bin", "img", "mdf"])
                            .pick_file()
                    {
                        self.settings.image = p.display().to_string();
                    }
                    if look
                        .button(ui, t("Drive"))
                        .on_hover_text(t("Choose the CD's drive (or a folder with a copy of the CD)"))
                        .clicked()
                        && let Some(p) = rfd::FileDialog::new().pick_folder()
                    {
                        self.settings.image = p.display().to_string();
                    }
                });
                // the drives with a disc in them: one click chooses one
                let drives = self.drives.clone();
                if !drives.is_empty() {
                    ui.horizontal(|ui| {
                        for d in drives {
                            let text = fill(t("CD in {}"), &[&d.display()]);
                            if look.button(ui, &text).clicked() {
                                self.settings.image = d.display().to_string();
                            }
                        }
                    });
                }
                if look.button(ui, t("Install")).clicked() {
                    install = true;
                }
            }
        }
        ui.add_space(6.0);
        look.section(ui, t("Problems"));
        let perf_log = ui
            .checkbox(&mut self.settings.perf_log, t("Detailed performance log"))
            .changed();
        let log = win32::game::id().log_file;
        look.note(ui, &fill(t("The game writes {} beside the launcher: the computer, the settings and the frame rate every 10 s; detailed, also where the time goes (a little slower). Send it with a report."), &[&log]));
        let open_log = look.button(ui, t("Open log folder")).clicked();
        ui.add_space(6.0);
        look.section(ui, t("Game folder"));
        if look.button(ui, t("Open folder")).clicked() {
            let dir = self.game_dir().unwrap_or_else(win32::setup::root);
            if let Err(e) = open_folder(&dir) {
                self.say(fill(t("Cannot open {}: {}"), &[&dir.display(), &e]), true);
            }
        }
        if perf_log {
            self.save_settings();
        }
        if open_log && let Err(e) = open_folder(&home()) {
            self.say(fill(t("Cannot open {}: {}"), &[&home().display(), &e]), true);
        }
        if let Some((k, image)) = chosen {
            self.choose_disc(k, image);
        }
        if install {
            self.install(false);
        }
    }

    fn page_tab(&mut self, ui: &mut egui::Ui, k: usize) {
        let look = &*self.l.look;
        let display = ui.ctx().input(|i| {
            let ppp = i.pixels_per_point;
            i.viewport()
                .monitor_size
                .map_or((1920, 1080), |s| ((s.x * ppp) as u32, (s.y * ppp) as u32))
        });
        let page = &self.pages[k];
        let mut error = None;
        look.section(ui, t(page.title));
        look.note(ui, t("Saved at once; the game uses them at its next start. Point at a name for what it does."));
        let rows: Vec<_> = page
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, row)| {
                row.saved_choices(display)
                    .map(|(choices, cur)| (i, row, choices, cur))
            })
            .collect();
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                // a long page in two columns, read down the left one first: all of it without
                // scrolling
                let columns = if rows.len() > LONG_PAGE { 2 } else { 1 };
                let per_column = rows.len().div_ceil(columns).max(1);
                ui.columns(columns, |uis| {
                    for (ui, rows) in uis.iter_mut().zip(rows.chunks(per_column)) {
                        for (i, row, choices, cur) in rows {
                            let mut chosen = *cur;
                            ui.horizontal(|ui| {
                                // (and a gap to the column at the right)
                                let gap = if columns > 1 { 16.0 } else { 0.0 };
                                let choice =
                                    ui.spacing().combo_width + ui.spacing().item_spacing.x + gap;
                                let name = (ui.available_width() - choice).min(200.0);
                                let (rect, label) =
                                    ui.allocate_exact_size(vec2(name, ROW_HEIGHT), Sense::hover());
                                ui.painter().text(
                                    rect.left_center(),
                                    egui::Align2::LEFT_CENTER,
                                    t(row.name),
                                    egui::TextStyle::Body.resolve(ui.style()),
                                    ui.visuals().text_color(),
                                );
                                if !row.note.is_empty() {
                                    label.on_hover_text(t(row.note));
                                }
                                let shown = choices.get(*cur).cloned().unwrap_or_default();
                                let mut combo =
                                    ComboBox::from_id_salt((k, *i)).selected_text(shown);
                                if columns > 1 {
                                    // a long choice stays in its column
                                    combo = combo.truncate();
                                }
                                combo.show_ui(ui, |ui| {
                                    for (n, text) in choices.iter().enumerate() {
                                        ui.selectable_value(&mut chosen, n, text);
                                    }
                                });
                            });
                            if chosen != *cur {
                                // not set up yet: the game folder is made for the settings
                                match std::fs::create_dir_all(win32::platform::game_dir()) {
                                    Ok(()) => row.choose_saved(chosen, display),
                                    Err(e) => {
                                        error = Some(fill(
                                            t("Cannot make {}: {}"),
                                            &[&win32::platform::game_dir().display(), &e],
                                        ))
                                    }
                                }
                            }
                        }
                    }
                });
            });
        if let Some(e) = error {
            self.say(e, true);
        }
    }

    fn saves_tab(&mut self, ui: &mut egui::Ui) {
        let look = &*self.l.look;
        look.section(ui, t("Backups"));
        look.note(
            ui,
            &fill(
                t("Saves and settings, kept in {} next to the launcher. Close the game first."),
                &[&saves::BACKUP_DIR],
            ),
        );
        let Some(game) = self.game_dir() else {
            look.note(ui, t("The game is not installed yet."));
            return;
        };
        if look.button(ui, t("Back up now")).clicked() {
            let r = saves::backup(&game, &home().join(saves::BACKUP_DIR), &saves::save_files());
            match r {
                Ok(p) => self.say(
                    fill(
                        t("Backup made: {}"),
                        &[&p.file_name().unwrap_or_default().to_string_lossy()],
                    ),
                    false,
                ),
                Err(e) => self.say(fill(t("Backup failed: {}"), &[&e]), true),
            }
            self.refresh_backups();
            self.backup = 0;
        }
        let look = &*self.l.look;
        ui.horizontal(|ui| {
            let shown = self
                .backups
                .get(self.backup)
                .cloned()
                .unwrap_or_else(|| t("No backups yet").into());
            ComboBox::from_id_salt("backups")
                .selected_text(shown)
                .width(300.0)
                .show_ui(ui, |ui| {
                    for (i, name) in self.backups.iter().enumerate() {
                        ui.selectable_value(&mut self.backup, i, name);
                    }
                });
            ui.add_enabled_ui(!self.backups.is_empty(), |ui| {
                if look.button(ui, t("Restore")).clicked() {
                    self.ask_restore = true;
                }
            });
        });
    }

    fn restore(&mut self) {
        let (Some(game), Some(name)) = (self.game_dir(), self.backups.get(self.backup).cloned())
        else {
            return;
        };
        let r = saves::restore(
            &home().join(saves::BACKUP_DIR),
            &name,
            &game,
            &saves::save_files(),
        );
        match r {
            // the settings shown were read before (the registry is read once)
            Ok(n) => self.say(fill(t("Restored {} files (the ones replaced were backed up first). Start the launcher again to see the settings restored."), &[&n]), false),
            Err(e) => self.say(fill(t("Restore failed: {}"), &[&e]), true),
        }
        self.refresh_backups();
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        if !self.ask_restore {
            return;
        }
        let look = &*self.l.look;
        let mut answer = None;
        let modal = egui::Modal::new(egui::Id::unique("restore")).frame(look.dialog_frame(ctx)).show(ctx, |ui| {
            ui.set_width(400.0);
            look.dialog_title(ui, t("Please confirm"));
            ui.add_space(8.0);
            ui.label(t("Close the game first. Restore this backup? The files it replaces are backed up before."));
            ui.add_space(14.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if look.big_button(ui, t("Yes"), vec2(100.0, 32.0), true).clicked() {
                    answer = Some(true);
                }
                if look.big_button(ui, t("No"), vec2(100.0, 32.0), false).clicked() {
                    answer = Some(false);
                }
            });
        });
        if modal.should_close() {
            answer = Some(false);
        }
        if let Some(yes) = answer {
            self.ask_restore = false;
            if yes {
                self.restore();
            }
        }
    }
}

fn open_folder(dir: &Path) -> std::io::Result<()> {
    let program = if cfg!(windows) {
        "explorer.exe"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    win32::spawn::start(Path::new(program), &[dir.as_os_str()])
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.messages();
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.busy {
                // installing: closing waits for it
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.say(t("Please wait until this is done."), false);
            } else {
                self.save_settings();
            }
        }
        let full = ui.max_rect();
        self.l.look.background(ui.painter(), full);
        let inner = full.shrink2(vec2(20.0, 14.0));
        let titles = self.titles();
        self.tab = self.tab.min(titles.len() - 1);
        ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
            ui.add_enabled_ui(!self.busy, |ui| {
                self.l
                    .look
                    .header(ui, win32::setup::title(), self.l.version);
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let n = titles.len() as f32;
                    let w = ((ui.available_width() - 8.0 * (n - 1.0)) / n).min(140.0);
                    for (i, t) in titles.iter().enumerate() {
                        if self
                            .l
                            .look
                            .tab(ui, t, vec2(w, 30.0), self.tab == i)
                            .clicked()
                        {
                            self.tab = i;
                        }
                    }
                });
                ui.add_space(10.0);
                let rect = egui::Rect::from_min_max(
                    ui.cursor().min,
                    egui::pos2(inner.right(), inner.bottom() - 54.0),
                );
                self.l.look.panel(ui.painter(), rect);
                ui.scope_builder(
                    egui::UiBuilder::new().max_rect(rect.shrink2(vec2(20.0, 14.0))),
                    |ui| {
                        let pages = self.pages.len();
                        match self.tab {
                            // (five CDs' rows and long words in another language: it
                            // scrolls in a small window)
                            0 => {
                                egui::ScrollArea::vertical()
                                    .auto_shrink(false)
                                    .show(ui, |ui| self.game_tab(ui));
                            }
                            k if k <= pages => self.page_tab(ui, k - 1),
                            k if k == pages + 1 => self.saves_tab(ui),
                            k => {
                                let look = &*self.l.look;
                                if let Some(t) = self.l.tabs.get_mut(k - pages - 2)
                                    && let Some(text) = (t.ui)(ui, look)
                                {
                                    self.status = Status { text, error: false };
                                }
                            }
                        }
                    },
                );
            });
            let bottom = egui::Rect::from_min_max(
                egui::pos2(
                    inner.left() + self.l.look.status_inset(),
                    inner.bottom() - 38.0,
                ),
                inner.max,
            );
            ui.scope_builder(egui::UiBuilder::new().max_rect(bottom), |ui| {
                ui.horizontal(|ui| {
                    if self.busy {
                        ui.spinner();
                    }
                    let mut text = RichText::new(&self.status.text);
                    if self.status.error {
                        text = text.color(self.l.look.error_colour());
                    }
                    ui.label(text);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_enabled_ui(!self.busy, |ui| {
                            if self
                                .l
                                .look
                                .big_button(ui, t("Play"), vec2(140.0, 38.0), true)
                                .clicked()
                            {
                                self.install(true);
                            }
                        });
                    });
                });
            });
        });
        self.dialogs(&ctx);
    }
}

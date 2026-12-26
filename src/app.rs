//! The eframe application: owns the state and drives the bar and its windows.

use std::time::{Duration, Instant};

use chrono::{DateTime, Local};

use crate::domain::ports::{Alarm, IdleProbe, Journal, Snapshot, Store, StoreError};
use crate::domain::task::{PAUSE_ID, TaskId};
use crate::domain::tracker::Tracker;
use crate::infrastructure::beeper::Beeper;
use crate::infrastructure::idle::SystemIdle;
use crate::infrastructure::journal::FileJournal;
use crate::infrastructure::launcher;
use crate::infrastructure::screens::Screens;
use crate::infrastructure::xdesk;
use crate::theme;
use crate::ui::bar::{self, BarAction};
use crate::ui::format;
use crate::ui::hint;
use crate::ui::menu::{self, MenuAction};
use crate::ui::place::Placement;
use crate::ui::windows::{self, OpenWindows, Tab};

/// Which windowing backend the app asks for on Linux.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Backend {
    X11,
    Wayland,
}

/// The environment variable that overrides the choice below, for anyone who would rather
/// have the native path and can live without the bar staying on top.
pub const BACKEND_OVERRIDE: &str = "WIPTRACKER_BACKEND";

/// Which backend to ask for.
///
/// Three things this app is built on are missing on Wayland, and none of them fail loudly:
/// a window cannot be placed, cannot be kept above other windows, and there is no popup
/// protocol. The library underneath implements none of them — `set_window_level` is an
/// empty function there — so always-on-top, the point of the app, silently does nothing.
///
/// winit picks Wayland whenever `WAYLAND_DISPLAY` is set, even when XWayland is running.
/// Under XWayland all three work again, and nearly every Wayland desktop runs it, so that
/// is what the app asks for. `WIPTRACKER_BACKEND=wayland` forces the native path anyway.
pub fn choose_backend() -> Backend {
    backend_for(
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
        x11_is_reachable(),
        std::env::var(BACKEND_OVERRIDE).ok().as_deref(),
    )
}

/// Whether there is an X server behind `DISPLAY` that will actually answer.
///
/// A `DISPLAY` left over from an X server that has gone is common enough — exported in a
/// shell profile, inherited from a dead session — and winit cannot recover from being
/// pointed at one: asking for X11 and failing ends the process, and a second event loop
/// cannot be built to try the other backend afterwards. So the socket is opened before the
/// choice is made rather than after.
///
/// A display on another host is taken at its word; only the local socket is cheap enough
/// to test.
///
/// Public within the crate: the idle probe needs the same answer, because the library
/// underneath it dereferences a null display rather than reporting one.
#[cfg(unix)]
pub(crate) fn x11_is_reachable() -> bool {
    // Kept to lines that run whether or not this machine has a DISPLAY, so the coverage
    // measurement reads the same on a workstation and a headless runner; the branching
    // lives in `x11_reachable_at`, which the tests drive both ways everywhere.
    let display = std::env::var_os("DISPLAY").unwrap_or_default();
    x11_reachable_at(
        &display.to_string_lossy(),
        std::path::Path::new("/tmp/.X11-unix"),
    )
}

/// The reachability test against a named socket directory, so it can be exercised with a
/// scratch socket on any machine — the answer must not depend on where the tests run.
#[cfg(unix)]
fn x11_reachable_at(display: &str, sockets: &std::path::Path) -> bool {
    let Some((host, rest)) = display.split_once(':') else {
        return false;
    };
    if !host.is_empty() && host != "unix" {
        return true;
    }
    let number = rest.split('.').next().unwrap_or_default();
    std::os::unix::net::UnixStream::connect(sockets.join(format!("X{number}"))).is_ok()
}

/// Windows has no X server and no unix sockets to look for one on. The answer is never
/// used there — `WAYLAND_DISPLAY` is not set either, so the choice never reaches it — but
/// the function has to exist for the code around it to compile.
#[cfg(not(unix))]
pub(crate) fn x11_is_reachable() -> bool {
    false
}

/// The rule behind [`choose_backend`], kept apart from the environment so it can be tested.
fn backend_for(wayland: bool, x11_reachable: bool, forced: Option<&str>) -> Backend {
    match forced {
        Some("wayland") => Backend::Wayland,
        Some("x11") => Backend::X11,
        _ if wayland && !x11_reachable => Backend::Wayland,
        _ => Backend::X11,
    }
}

/// The backend to ask winit for, or `None` where winit's own choice is already right.
///
/// Only a Wayland session needs the choice made for it: winit would pick Wayland even
/// with XWayland running. Everywhere else forcing a backend can only go wrong.
pub fn backend_to_force() -> Option<Backend> {
    std::env::var_os("WAYLAND_DISPLAY")
        .is_some()
        .then(choose_backend)
}

/// What to tell the user when the app really is running on Wayland.
pub const WAYLAND_NOTICE: &str = "Wayland cannot keep a window above the others, and XWayland — which can — is not \
     running. Use your compositor's own rule; see the README.";

/// Whether this environment gets a window frame unless the user says otherwise.
///
/// A frameless window has to be placed and moved by the app, which is exactly what native
/// Wayland refuses to do. Everywhere else, including under XWayland, the bar is frameless.
pub fn prefers_decorations() -> bool {
    prefers_decorations_on(choose_backend())
}

/// [`prefers_decorations`] for a backend that has already been chosen, which the startup
/// path needs: it may have to try one backend and then the other.
pub fn prefers_decorations_on(backend: Backend) -> bool {
    backend == Backend::Wayland
}

/// Pins the dark look, whatever the desktop's own theme is.
///
/// egui follows the system theme by default and re-applies it every frame, which on a
/// light desktop left the bar's own dark frame filled with light widgets: white buttons
/// carrying near-white labels, and a white text field with white text. Pinning the
/// preference is what makes the explicit colours below stick.
fn install_theme(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Dark);
    // egui refuses to call a press a click once it has lasted longer than this, and it is
    // one global setting, so it cannot serve both a half-second hold and a two-second one.
    // Lifting it hands the decision to `track_press`, which knows which widget was held
    // and for how long. Dragging still works: a drag is what happens once the pointer has
    // moved further than a click may.
    ctx.options_mut(|options| options.input_options.max_click_duration = f64::INFINITY);

    // Tooltips are reference material, not part of the interaction: they should only
    // appear once the pointer has clearly settled, not while passing over a button.
    ctx.all_styles_mut(|style| {
        style.interaction.tooltip_delay = 2.0;
        // The menu window's height and its rows are laid out for this gap (egui 0.38 widened it).
        style.spacing.item_spacing.y = 3.0;
    });

    let palette = theme::current();
    let mut visuals = if palette.light {
        egui::Visuals::light()
    } else {
        egui::Visuals::dark()
    };
    visuals.panel_fill = palette.background;
    visuals.window_fill = palette.background;
    // The background behind a text field, which is what the rename editor sits on.
    visuals.extreme_bg_color = palette.field;
    visuals.widgets.noninteractive.bg_fill = palette.background;
    visuals.widgets.inactive.bg_fill = palette.button_idle;
    visuals.widgets.inactive.weak_bg_fill = palette.button_idle;
    visuals.widgets.hovered.bg_fill = palette.button_hover;
    visuals.widgets.hovered.weak_bg_fill = palette.button_hover;
    visuals.widgets.active.bg_fill = palette.button_active;
    visuals.widgets.active.weak_bg_fill = palette.button_active;
    visuals.selection.bg_fill = palette.button_active;
    visuals.override_text_color = None;

    ctx.set_visuals_of(egui::Theme::Dark, visuals.clone());
    ctx.set_visuals_of(egui::Theme::Light, visuals);
}

/// How often state is written even when nothing changed, so a crash costs little.
const SAVE_INTERVAL: Duration = Duration::from_secs(30);
/// How often the platform is asked where the monitors are, in seconds.
const MONITORS_EVERY: f64 = 3.0;

/// Whether the monitors are due another read: never read yet, or read long enough ago.
fn monitors_due(read_at: Option<f64>, now: f64) -> bool {
    read_at.is_none_or(|read_at| now - read_at >= MONITORS_EVERY)
}

pub struct WipTracker {
    tracker: Tracker,
    show_duration: bool,
    /// `None` until the user chooses; see [`prefers_decorations`].
    decorated: Option<bool>,
    /// Whether the bar takes a place in the taskbar. `None` until the user chooses,
    /// and the default is to show up there.
    taskbar: Option<bool>,
    /// Whether the always-on-top level has been asked for again since the window became
    /// visible. eframe opens every window hidden to avoid a white flash, and X11 window
    /// managers ignore the keep-above request winit sends while a window is hidden — so
    /// without repeating it the bar starts underneath everything.
    level_asserted: bool,
    /// Since when the pointer has been resting on a control with a hint. `None` while it
    /// is not; the hint window waits out [`hint::HOVER_DELAY`] from here.
    hint_since: Option<Instant>,
    /// Whether the hint window explains the bar's controls at all.
    hints: bool,
    /// Whether the light palette is used instead of the dark one.
    light_mode: bool,
    /// Hue rotation applied to the palette, in degrees. `None` means the stock colours.
    hue_shift: Option<f32>,
    /// The X server connection the taskbar sweep talks over. `None` off X11, and until
    /// the first frame tries; see `xdesk_tried`.
    xdesk: Option<xdesk::XDesk>,
    /// Whether connecting was attempted, so a machine without X is asked exactly once.
    xdesk_tried: bool,
    /// What answers where the monitors are; opened on the first frame that needs it.
    screens: Option<Screens>,
    /// The monitors as last read, in egui points, for placing windows next to the bar.
    monitors: Vec<egui::Rect>,
    /// When `monitors` was last read, in egui's clock. Monitors come and go rarely, so
    /// the platform is asked every few seconds rather than every frame.
    monitors_read_at: Option<f64>,
    store: Option<Box<dyn Store>>,
    /// Set when the store could not be read: the app then refuses to write over it.
    fatal: Option<String>,
    dirty: bool,
    last_save: Instant,
    /// The window's outer top-left, persisted so the bar reopens where it was.
    window_pos: Option<(f32, f32)>,
    /// The whole outer rect, frame included — what the menu and the hint place against.
    /// Not persisted; refreshed every frame.
    window_rect: Option<egui::Rect>,
    menu_open: bool,
    menu_was_focused: bool,
    /// When the menu last closed because the focus went somewhere else. Clicking the
    /// burger while the menu is open does exactly that a frame before the click lands, so
    /// without this the click would reopen what it was meant to close.
    menu_dismissed_at: Option<f64>,
    /// A short message shown in the menu, such as "restart to apply".
    notice: Option<String>,
    /// Sounds when a task's daily timer runs out. `None` in tests that want silence.
    alarm: Option<Box<dyn Alarm>>,
    /// Knows how long the user has been away. `None` in tests that fake it directly.
    idle_probe: Option<Box<dyn IdleProbe>>,
    /// Where the events that move time around are written down. `None` in tests.
    journal: Option<Box<dyn Journal>>,
    /// The task that was focused when the clock last ran, so a switch made anywhere —
    /// bar, menu, stack window, auto-pause — is journaled from one place.
    journaled_focus: Option<TaskId>,
    /// The tasks whose alarm sounded this session, kept for the tests to inspect.
    alarms_sounded: Vec<TaskId>,
    /// How often the day alarm sounded this session, kept for the tests to inspect.
    day_alarms_sounded: usize,
    /// Whether the offer to add WipTracker to the application menu was declined for good.
    launcher_offer_dismissed: bool,
    /// The focus span for which ending earlier was already offered, so a span that ran
    /// through midnight is offered once, on the first interaction, and not again.
    end_earlier_offered_for: Option<DateTime<Local>>,
    /// Whether WipTracker starts with the session, read once at startup; `None` where
    /// the platform will not say, which disables the menu toggle.
    autostart: Option<bool>,
    /// Whether a frame has been painted yet, so the window is known to be visible.
    painted: bool,
    /// Where the launcher entry would be installed. Settable so tests write to scratch.
    launcher_data_home: Option<std::path::PathBuf>,
    /// Overrides where the autostart entry goes, so tests never touch the real config.
    autostart_config_home: Option<std::path::PathBuf>,
    rename: Option<Rename>,
    windows: OpenWindows,
}

struct Rename {
    id: TaskId,
    text: String,
    focus_requested: bool,
}

impl WipTracker {
    /// The app as the binary starts it: reading from, and writing to, `store`.
    pub fn start(
        cc: &eframe::CreationContext<'_>,
        store: Box<dyn Store>,
        snapshot: Option<Snapshot>,
    ) -> Self {
        let now = Local::now();
        let last_seen = snapshot.as_ref().and_then(|snapshot| snapshot.last_seen);
        let mut app = match snapshot {
            Some(snapshot) => {
                let tracker = Tracker::from_snapshot(&snapshot, now);
                let mut app = Self::with_tracker(cc, tracker);
                app.show_duration = snapshot.show_duration;
                app.decorated = snapshot.decorated;
                app.taskbar = snapshot.taskbar;
                app.hints = snapshot.hints;
                app.window_pos = snapshot.window_pos;
                app.launcher_offer_dismissed = snapshot.launcher_offer_dismissed;
                app.light_mode = snapshot.light_mode;
                app.hue_shift = snapshot.hue_shift;
                app
            }
            None => Self::with_tracker(cc, Tracker::new(now)),
        };
        // `with_tracker` installed the stock dark palette; the stored preference may say
        // otherwise, so the theme is set again from it.
        theme::set_current(theme::palette_for(app.light_mode, app.hue_shift));
        install_theme(&cc.egui_ctx);
        app.store = Some(store);
        app.alarm = Some(Box::new(Beeper::new()));
        app.idle_probe = Some(Box::new(SystemIdle));
        app.journal = Some(Box::new(FileJournal::new(FileJournal::default_path())));
        app.journal_start(last_seen, now);
        app.autostart = launcher::autostart_enabled();
        // Only Linux menus lose track of a binary outside the system prefixes; macOS has
        // the bundle and Windows the Start-menu shortcut. Asked once, at most — and never
        // where viewports cannot be real windows (the test harness, the web build): there
        // the offer would be drawn over the bar and swallow its clicks, and the answer
        // would depend on whatever machine the tests happen to run on. The same guard
        // keeps the repair from rewriting the developing user's real entries out of a
        // test run.
        if cfg!(target_os = "linux") && !cc.egui_ctx.embed_viewports() {
            app.repair_launcher();
            if !app.launcher_offer_dismissed && !launcher::is_visible() {
                app.windows.launcher_offer = true;
            }
        }
        app
    }

    /// The app in a state where it can only report why it will not run.
    pub fn broken(cc: &eframe::CreationContext<'_>, error: &StoreError) -> Self {
        let mut app = Self::with_tracker(cc, Tracker::new(Local::now()));
        app.fatal = Some(error.to_string());
        app
    }

    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        Self::with_tracker(cc, Tracker::new(Local::now()))
    }

    /// Builds the app around a prepared tracker. Used by tests to start from a known state.
    pub fn with_tracker(cc: &eframe::CreationContext<'_>, tracker: Tracker) -> Self {
        install_theme(&cc.egui_ctx);

        Self {
            tracker,
            show_duration: true,
            decorated: None,
            taskbar: None,
            level_asserted: false,
            hint_since: None,
            hints: true,
            light_mode: false,
            hue_shift: None,
            xdesk: None,
            xdesk_tried: false,
            screens: None,
            monitors: Vec::new(),
            monitors_read_at: None,
            store: None,
            fatal: None,
            dirty: false,
            last_save: Instant::now(),
            window_pos: None,
            window_rect: None,
            menu_open: false,
            menu_was_focused: false,
            menu_dismissed_at: None,
            notice: None,
            alarm: None,
            idle_probe: None,
            journal: None,
            journaled_focus: None,
            alarms_sounded: Vec::new(),
            day_alarms_sounded: 0,
            end_earlier_offered_for: None,
            launcher_offer_dismissed: false,
            autostart: None,
            painted: false,
            launcher_data_home: launcher::data_home(),
            autostart_config_home: None,
            rename: None,
            windows: OpenWindows::default(),
        }
    }

    pub fn tracker(&self) -> &Tracker {
        &self.tracker
    }

    pub fn tracker_mut(&mut self) -> &mut Tracker {
        &mut self.tracker
    }

    pub fn set_show_duration(&mut self, show: bool) {
        self.show_duration = show;
    }

    /// Whether the window currently wears its window manager's frame.
    pub fn is_decorated(&self) -> bool {
        self.decorated.unwrap_or_else(prefers_decorations)
    }

    /// Whether the bar takes a place in the taskbar.
    pub fn shows_in_taskbar(&self) -> bool {
        self.taskbar.unwrap_or(true)
    }

    /// Whether the hint window explains the bar's controls on hover.
    pub fn shows_hints(&self) -> bool {
        self.hints
    }

    pub fn windows(&self) -> &OpenWindows {
        &self.windows
    }

    pub fn windows_mut(&mut self) -> &mut OpenWindows {
        &mut self.windows
    }

    pub fn set_menu_open(&mut self, open: bool) {
        self.menu_open = open;
        self.menu_was_focused = false;
        self.menu_dismissed_at = None;
    }

    pub fn is_menu_open(&self) -> bool {
        self.menu_open
    }

    /// Replaces the alarm, so a test can hear it without a sound card.
    pub fn set_alarm(&mut self, alarm: Box<dyn Alarm>) {
        self.alarm = Some(alarm);
    }

    /// Replaces the idle probe, so a test can be idle without waiting.
    pub fn set_idle_probe(&mut self, probe: Box<dyn IdleProbe>) {
        self.idle_probe = Some(probe);
    }

    /// Replaces the journal, so a test can read what the app writes down.
    pub fn set_journal(&mut self, journal: Box<dyn Journal>) {
        self.journal = Some(journal);
    }

    fn journal(&self, event: &str) {
        if let Some(journal) = &self.journal {
            journal.record(event);
        }
    }

    /// The start line: which task is on top, and whether the gap since the last save was
    /// credited to it (under four hours, same day) or left out.
    fn journal_start(&mut self, last_seen: Option<DateTime<Local>>, now: DateTime<Local>) {
        let focused = self.tracker.focused_name().to_owned();
        let gap = last_seen.map(|last| {
            let gap = now.signed_duration_since(last);
            let span = gap.to_std().unwrap_or_default();
            let recovered =
                gap <= Tracker::RECOVERABLE_GAP && last.date_naive() == now.date_naive();
            let verdict = if recovered {
                "credited"
            } else {
                "not credited"
            };
            format!(
                ", {} since {} {verdict}",
                format::clock(span),
                last.format("%Y-%m-%d %H:%M")
            )
        });
        self.journal(&format!(
            "start: focused '{focused}'{}",
            gap.unwrap_or_default()
        ));
        self.journaled_focus = Some(self.tracker.focused_id());
    }

    /// Journals a change of the focused task, wherever it was made.
    fn journal_focus_change(&mut self) {
        let focused = self.tracker.focused_id();
        if self.journaled_focus == Some(focused) {
            return;
        }
        let was = self
            .journaled_focus
            .and_then(|id| self.tracker.task(id))
            .map_or("nothing", |task| task.name.as_str())
            .to_owned();
        let name = self.tracker.focused_name().to_owned();
        self.journaled_focus = Some(focused);
        self.journal(&format!("focus '{name}' (was '{was}')"));
    }

    /// The tasks whose daily timer has gone off since the app started.
    pub fn alarms_sounded(&self) -> &[TaskId] {
        &self.alarms_sounded
    }

    /// How often the day alarm has sounded since the app started.
    pub fn day_alarms_sounded(&self) -> usize {
        self.day_alarms_sounded
    }

    pub fn is_renaming(&self) -> bool {
        self.rename.is_some()
    }

    /// Writes the state out if anything changed, or if the save interval has elapsed.
    fn maybe_save(&mut self) {
        if self.fatal.is_some() {
            return;
        }
        if !self.dirty && self.last_save.elapsed() < SAVE_INTERVAL {
            return;
        }
        let Some(store) = &self.store else {
            self.dirty = false;
            return;
        };
        let mut snapshot =
            self.tracker
                .snapshot(self.show_duration, self.decorated, self.window_pos);
        snapshot.launcher_offer_dismissed = self.launcher_offer_dismissed;
        snapshot.taskbar = self.taskbar;
        snapshot.hints = self.hints;
        snapshot.light_mode = self.light_mode;
        snapshot.hue_shift = self.hue_shift;
        match store.save(&snapshot) {
            Ok(()) => {
                self.dirty = false;
                self.last_save = Instant::now();
            }
            Err(error) => self.fatal = Some(error.to_string()),
        }
    }

    /// Today's time on the focused task, what to say about it on hover, and which timer —
    /// task or whole day — has been passed. The day outranks the task: red beats amber.
    fn clock_parts(&self, now: DateTime<Local>) -> Option<(String, String, bar::Over)> {
        let task = self.tracker.focused()?;
        let day = now.date_naive();
        let today = self.tracker.duration_on(task.id, day);
        let mut tooltip = format!(
            "Today: {}\nAll time: {}",
            format::clock(today),
            format::clock(task.total)
        );
        let over_limit = task.has_timer() && today >= task.timer;
        if task.has_timer() {
            tooltip.push_str(&format!("\nDaily timer: {}", format::coarse(task.timer)));
            if over_limit {
                tooltip.push_str(" — reached");
            }
        }
        let day_timer = self.tracker.day_timer();
        if !day_timer.is_zero() {
            tooltip.push_str(&format!(
                "\nDay: {} of {}",
                format::coarse(self.tracker.worked_on(day)),
                format::coarse(day_timer)
            ));
        }
        let over = if self.tracker.day_over(day) {
            tooltip.push_str(" — the day is over");
            bar::Over::Day
        } else if over_limit {
            bar::Over::Task
        } else {
            bar::Over::None
        };
        Some((format::clock(today), tooltip, over))
    }

    /// Refreshes the monitor list every [`MONITORS_EVERY`] seconds. Embedded viewports —
    /// the test harness — have no monitors to ask about.
    fn refresh_monitors(&mut self, ctx: &egui::Context) {
        if ctx.embed_viewports() {
            return;
        }
        let now = ctx.input(|input| input.time);
        if !monitors_due(self.monitors_read_at, now) {
            return;
        }
        self.monitors_read_at = Some(now);
        let screens = self.screens.get_or_insert_with(Screens::connect);
        self.monitors = screens
            .monitors(ctx.pixels_per_point(), ctx.zoom_factor())
            .unwrap_or_default();
    }

    fn remember_window_pos(&mut self, ctx: &egui::Context) {
        // Wayland never reports a window position; there the bar simply opens where the
        // compositor puts it.
        let Some(rect) = ctx.input(|i| i.viewport().outer_rect) else {
            return;
        };
        self.window_rect = Some(rect);
        // Deliberately not marked dirty: a drag would otherwise commit a transaction per
        // frame. The periodic save and the save on exit pick the position up.
        self.window_pos = Some((rect.min.x, rect.min.y));
    }

    /// Rewrites launcher and autostart entries left pointing at a removed binary, which
    /// is what a Homebrew upgrade leaves behind: the versioned directory the entry named
    /// is gone, and menus keep showing the dead entry despite `TryExec`. Silent — done
    /// before anyone clicks it. Public so tests can aim it at scratch directories.
    pub fn repair_launcher(&mut self) {
        let Some(data_home) = self.launcher_data_home.clone() else {
            return;
        };
        let config_home = self
            .autostart_config_home
            .clone()
            .or_else(launcher::config_home);
        if let Ok(true) = launcher::repair_stale_entries(
            &data_home,
            config_home.as_deref(),
            &launcher::stable_exe(),
        ) {
            launcher::refresh_caches(&data_home);
        }
    }

    /// Writes the launcher entry and icons, and says how it went in the menu's notice.
    fn install_launcher(&mut self) {
        let Some(data_home) = self.launcher_data_home.clone() else {
            self.notice = Some("No home directory to install into.".to_owned());
            return;
        };
        let exe = launcher::stable_exe();
        match launcher::install_into(&data_home, &exe) {
            Ok(()) => {
                launcher::refresh_caches(&data_home);
                self.notice = Some("Added to the application menu.".to_owned());
            }
            Err(error) => self.notice = Some(format!("Could not add the entry: {error}")),
        }
    }

    /// Points the installer somewhere else, so a test can watch it write.
    pub fn set_launcher_data_home(&mut self, path: std::path::PathBuf) {
        self.launcher_data_home = Some(path);
    }

    /// Points the autostart switch somewhere else, and arms the toggle, for tests.
    pub fn set_autostart_config_home(&mut self, path: std::path::PathBuf) {
        self.autostart = Some(path.join("autostart/wiptracker.desktop").exists());
        self.autostart_config_home = Some(path);
    }

    /// Begins renaming the focused task, as a right-click on its name does.
    pub fn start_rename(&mut self) {
        let id = self.tracker.focused_id();
        let Some(task) = self.tracker.task(id) else {
            return;
        };
        if task.is_pause() {
            return;
        }
        self.rename = Some(Rename {
            id,
            text: task.name.clone(),
            focus_requested: false,
        });
    }

    /// Starts a task and opens its name for editing.
    ///
    /// A fresh task is called "new task 7"; the point of creating it is to say what it
    /// really is, so the name is immediately open for editing with the placeholder
    /// selected.
    fn add_task(&mut self, now: DateTime<Local>) {
        self.tracker.push_new_task(now);
        self.start_rename();
        self.dirty = true;
    }

    fn finish_task(&mut self, now: DateTime<Local>) {
        self.tracker.finish_focused(now);
        self.rename = None;
        self.dirty = true;
    }

    fn switch_to_pause(&mut self, now: DateTime<Local>) {
        let _ = self.tracker.select(PAUSE_ID, now);
        self.dirty = true;
    }

    /// How long a burger click is ignored after the menu closed by losing the focus.
    const REOPEN_GUARD: f64 = 0.25;

    fn toggle_menu(&mut self, time: f64) {
        // The press that reaches the burger is the same press that took the focus off the
        // menu window, which already closed it. Reopening here would make the burger look
        // like it only ever opens the menu.
        if !self.menu_open
            && self
                .menu_dismissed_at
                .is_some_and(|dismissed| time - dismissed < Self::REOPEN_GUARD)
        {
            self.menu_dismissed_at = None;
            return;
        }
        self.menu_open = !self.menu_open;
        self.menu_was_focused = false;
        self.menu_dismissed_at = None;
    }

    fn apply_bar_action(&mut self, action: BarAction, now: DateTime<Local>, time: f64) {
        match action {
            BarAction::AddTask => self.add_task(now),
            BarAction::FinishTask => self.finish_task(now),
            BarAction::ToggleMenu => self.toggle_menu(time),
            BarAction::StartRename => self.start_rename(),
            BarAction::OpenStack => self.windows.tab = Some(Tab::Stack),
            BarAction::SwitchToPause => self.switch_to_pause(now),
            BarAction::OpenRevive => self.windows.tab = Some(Tab::Revive),
            BarAction::OpenTimer => self.windows.tab = Some(Tab::Timers),
            BarAction::None => {}
        }
    }

    /// Recomputes the palette from the current preferences and repaints everything with it.
    fn apply_palette(&mut self, ctx: &egui::Context) {
        theme::set_current(theme::palette_for(self.light_mode, self.hue_shift));
        install_theme(ctx);
        self.dirty = true;
    }

    /// A hue rotation nobody chose: seeded from the clock's nanoseconds, and kept away
    /// from zero so every shuffle visibly changes something.
    fn random_hue() -> f32 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.subsec_nanos())
            .unwrap_or(0);
        30.0 + (nanos % 300) as f32
    }

    fn apply_menu_action(&mut self, ctx: &egui::Context, action: MenuAction, now: DateTime<Local>) {
        match action {
            MenuAction::NewTask => self.add_task(now),
            MenuAction::Rename => self.start_rename(),
            MenuAction::Finish => self.finish_task(now),
            MenuAction::Pause => self.switch_to_pause(now),
            MenuAction::OpenStack => self.windows.tab = Some(Tab::Stack),
            MenuAction::OpenTimer => self.windows.tab = Some(Tab::Timers),
            MenuAction::ToggleDuration => {
                self.show_duration = !self.show_duration;
                self.dirty = true;
            }
            MenuAction::ToggleDecorations => {
                // Changing this on a live window leaves the frame drawn over the bar, so
                // the preference is only stored; the window is built from it at startup.
                self.decorated = Some(!self.is_decorated());
                self.notice = Some(if self.is_decorated() {
                    "Restart WipTracker to get the window frame.".to_owned()
                } else {
                    "Restart WipTracker to drop the window frame.".to_owned()
                });
                self.dirty = true;
            }
            MenuAction::ToggleHints => {
                self.hints = !self.hints;
                self.dirty = true;
            }
            MenuAction::ToggleTaskbar => {
                self.taskbar = Some(!self.shows_in_taskbar());
                // On X11 the sweep applies it the next frame; Windows can only choose
                // while the window is created, so there it is a restart away.
                #[cfg(not(target_os = "linux"))]
                {
                    self.notice = Some(if self.shows_in_taskbar() {
                        "Restart WipTracker to show up in the taskbar.".to_owned()
                    } else {
                        "Restart WipTracker to leave the taskbar.".to_owned()
                    });
                }
                self.dirty = true;
            }
            MenuAction::ToggleAutostart => {
                let wanted = self.autostart != Some(true);
                let exe = launcher::stable_exe();
                let switched = match &self.autostart_config_home {
                    Some(config) => launcher::set_autostart_in(config, wanted, &exe),
                    None => launcher::set_autostart(wanted, &exe),
                };
                match switched {
                    Ok(()) => {
                        self.autostart = Some(wanted);
                        self.notice = Some(if wanted {
                            "WipTracker starts with your session now.".to_owned()
                        } else {
                            "WipTracker no longer starts with your session.".to_owned()
                        });
                    }
                    Err(error) => self.notice = Some(format!("Could not change that: {error}")),
                }
            }
            MenuAction::ToggleLightMode => {
                self.light_mode = !self.light_mode;
                self.apply_palette(ctx);
            }
            MenuAction::ShufflePalette => {
                self.hue_shift = Some(Self::random_hue());
                self.apply_palette(ctx);
            }
            MenuAction::ResetPalette => {
                self.hue_shift = None;
                self.apply_palette(ctx);
            }
            MenuAction::OpenGroom => self.windows.tab = Some(Tab::Groom),
            MenuAction::OpenToday => self.windows.tab = Some(Tab::Today),
            MenuAction::OpenEndEarlier => self.windows.tab = Some(Tab::EndEarlier),
            MenuAction::OpenWeek => self.windows.tab = Some(Tab::Week),
            MenuAction::OpenRevive => self.windows.tab = Some(Tab::Revive),
            MenuAction::None => {}
        }
    }

    /// Offers to end the focused task's span earlier when it ran through midnight — a
    /// machine that did not shut down — on the first press or keystroke that reaches the
    /// bar, once per span. The user is back at the machine; 00:01 is not that moment.
    fn offer_end_earlier(&mut self, ctx: &egui::Context, now: DateTime<Local>) {
        if !self.tracker.span_crossed_midnight(now) {
            return;
        }
        let since = self.tracker.focused_since();
        if self.end_earlier_offered_for == Some(since) {
            return;
        }
        let interacted = ctx.input(|input| {
            input.pointer.any_pressed()
                || input.events.iter().any(|event| {
                    matches!(
                        event,
                        egui::Event::Key { pressed: true, .. } | egui::Event::Text(_)
                    )
                })
        });
        if !interacted {
            return;
        }
        self.end_earlier_offered_for = Some(since);
        self.windows.end_earlier_offered = true;
        self.journal(&format!(
            "end earlier: offered, '{}' focused since {}",
            self.tracker.focused_name(),
            since.format("%Y-%m-%d %H:%M")
        ));
    }

    fn show_rename_editor(&mut self, ui: &mut egui::Ui) -> bool {
        let Some(rename) = &mut self.rename else {
            return false;
        };
        let id = egui::Id::unique("rename_editor");
        // Both colours are named here rather than left to the theme. The field's
        // background otherwise comes from `visuals.extreme_bg_color`, and a mac user saw
        // white text in a white field — whatever reaches the style on that platform, an
        // explicit colour cannot be overridden by it.
        let output = egui::TextEdit::singleline(&mut rename.text)
            .id(id)
            .text_color(theme::current().text)
            .background_color(theme::current().field)
            .desired_width(theme::LABEL_WIDTH)
            .show(ui);
        let response = egui::Response::clone(&output.response).accessible_name("task name");
        if !rename.focus_requested {
            response.request_focus();
            // Select the whole placeholder, so the first keystroke replaces it.
            let mut state = output.state;
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(rename.text.chars().count()),
                )));
            state.store(ui.ctx(), id);
            rename.focus_requested = true;
        }

        let cancel = ui.input(|i| i.key_pressed(egui::Key::Escape));
        let commit = response.lost_focus() && !cancel;
        if cancel {
            self.rename = None;
        } else if commit && let Some(rename) = self.rename.take() {
            let _ = self.tracker.rename(rename.id, &rename.text);
            self.dirty = true;
        }
        true
    }
}

impl eframe::App for WipTracker {
    /// The clock. It lives here and not in [`Self::ui`] because eframe runs `ui` only
    /// while the window is visible, and `logic` whenever a repaint was asked for, visible
    /// or not. On macOS the bar is occluded on every other Space, behind any fullscreen
    /// app, while the display sleeps and behind the lock screen; on X11 any window that
    /// covers it does the same. With the clock in `ui`, nothing was credited while the
    /// bar was out of sight — a quarter of a day spent in fullscreen went uncounted.
    ///
    /// There is deliberately no gap detection: a hole in the once-a-second stream, from a
    /// sleep or from anything else, is credited like any other span. The focused task is
    /// the user's word on what they are doing; only the pause task stops the clock.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.fatal.is_some() {
            return;
        }
        let now = Local::now();

        self.tracker.accrue(now);
        self.journal_focus_change();
        if !self.tracker.idle_pause().is_zero()
            && let Some(idle) = self.idle_probe.as_ref().and_then(|probe| probe.idle())
        {
            let was = self.tracker.focused_name().to_owned();
            if self.tracker.pause_after_idle(idle, now) {
                self.journal(&format!(
                    "auto-pause after {} idle: took that off '{was}'",
                    format::clock(idle)
                ));
                self.journaled_focus = Some(PAUSE_ID);
                self.dirty = true;
            }
        }
        for id in self.tracker.take_due_alarms(now) {
            self.alarms_sounded.push(id);
            if let Some(alarm) = &self.alarm {
                let name = self.tracker.task(id).map(|task| task.name.as_str());
                alarm.sound(name.unwrap_or("a task"));
            }
            self.dirty = true;
        }
        if self.tracker.take_due_day_alarm(now) {
            self.day_alarms_sounded = self.day_alarms_sounded.saturating_add(1);
            if let Some(alarm) = &self.alarm {
                alarm.sound_day_over();
            }
            self.windows.day_over = true;
            self.journal("day timer: reached, asked whether to end the day");
            self.dirty = true;
        }
        if self.tracker.take_due_day_prompt(now) {
            self.windows.day_over = true;
            self.journal("day timer: asked again");
        }
        if self.tracker.take_due_pause_reminder(now) {
            self.windows.pause_reminder = true;
            self.journal("pause reminder: asked");
            self.dirty = true;
        }
        // Asked for here rather than in `ui`: it is what keeps `logic` running while the
        // window is hidden. The periodic save runs here too, so the stored `last_seen`
        // stays fresh during a long spell out of sight.
        ctx.request_repaint_after(Duration::from_secs(1));
        self.maybe_save();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let now = Local::now();

        // eframe opens the window hidden until the first frame is painted, and X11 window
        // managers ignore the keep-above request winit sends while a window is hidden —
        // so the always-on-top of the viewport builder never took effect. Asked again
        // once the window is visible, which is any frame after the first, it sticks.
        if !self.level_asserted && self.painted {
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                egui::viewport::WindowLevel::AlwaysOnTop,
            ));
            self.level_asserted = true;
        }
        self.painted = true;

        // The taskbar state of every window of this process, swept each frame: winit has
        // no X11 API for SKIP_TASKBAR, so the app asks the server itself (a stub off
        // Linux).
        xdesk::sweep_frame(
            &mut self.xdesk,
            &mut self.xdesk_tried,
            ctx.embed_viewports(),
            self.taskbar.unwrap_or(true),
        );

        if let Some(error) = self.fatal.clone() {
            egui::CentralPanel::default()
                .frame(bar::frame())
                .show(ui, |ui| bar::show_error(ui, &error));
            return;
        }

        // The desktop can switch to a light theme while the app runs, and egui follows it
        // by default, so the preference is re-asserted rather than set once at startup.
        //
        // The palette is checked as well as the preference. Something that replaces the
        // style without touching the preference would leave the app light and the older
        // guard would never have noticed — which is the shape of the mac report that has
        // not been explained, so the app repairs itself instead of trusting one flag.
        if ctx.options(|options| options.theme_preference) != egui::ThemePreference::Dark
            || ctx.style_of(egui::Theme::Dark).visuals.extreme_bg_color != theme::current().field
        {
            install_theme(&ctx);
        }

        self.remember_window_pos(&ctx);
        self.refresh_monitors(&ctx);

        let name = self.tracker.focused_name().to_owned();
        // The clock shows today's time so that the number agrees with the task's timer and
        // with today's report; the all-time total lives in the tooltip.
        let clock_parts = self.show_duration.then(|| self.clock_parts(now)).flatten();
        let clock = clock_parts
            .as_ref()
            .map(|(today, tooltip, over)| bar::Clock {
                today,
                tooltip,
                over: *over,
            });

        let can_revive = !self
            .tracker
            .recently_finished(windows::REVIVE_DAYS, now)
            .is_empty();
        let state = bar::BarState {
            clock,
            decorated: self.is_decorated(),
            can_revive,
        };
        let time = ctx.input(|input| input.time);
        let placement = Placement::new(
            self.window_rect,
            &self.monitors,
            ctx.input(|input| input.viewport().monitor_size),
        );
        self.windows.placing.placement = placement;

        let mut outcome = bar::BarOutcome::default();
        let mut renaming = false;
        egui::CentralPanel::default()
            .frame(bar::frame())
            .show(ui, |ui| {
                if self.rename.is_some() {
                    renaming = true;
                    outcome = bar::show_with_editor(ui, state, |ui| {
                        self.show_rename_editor(ui);
                    });
                } else {
                    outcome = bar::show(ui, &name, state);
                }
            });
        let _ = renaming;
        self.apply_bar_action(outcome.action, now, time);

        // The hint window only exists while there is something to explain, so it appears
        // and disappears with the pointer — and only once the pointer has rested on the
        // bar a while, so passing over it does not flash a window up. A running hold is
        // shown at once. Or not at all: the hints can be turned off in the menu.
        // Never while the menu is up: the menu closes itself when the focus goes
        // somewhere else, and the hint window appearing was exactly that.
        if let Some(hint) = outcome
            .hint
            .as_ref()
            .filter(|_| self.hints && !self.menu_open)
        {
            let since = *self.hint_since.get_or_insert(Instant::now());
            if hint.progress.is_some() || since.elapsed() >= hint::HOVER_DELAY {
                hint::show(&ctx, hint, &placement);
            } else {
                ctx.request_repaint_after(hint::HOVER_DELAY.saturating_sub(since.elapsed()));
            }
        } else {
            self.hint_since = None;
        }

        if self.menu_open {
            let outcome = menu::show(
                &ctx,
                &menu::MenuContext {
                    can_revive,
                    paused: self.tracker.focused_id() == PAUSE_ID,
                    show_duration: self.show_duration,
                    decorated: self.is_decorated(),
                    taskbar_shown: self.shows_in_taskbar(),
                    hints_shown: self.hints,
                    autostart: self.autostart,
                    light_mode: self.light_mode,
                    palette_shuffled: self.hue_shift.is_some(),
                    notice: self.notice.as_deref(),
                    placement,
                    platform_notice: (choose_backend() == Backend::Wayland)
                        .then_some(WAYLAND_NOTICE),
                    was_focused: self.menu_was_focused,
                },
            );
            self.menu_open = outcome.keep_open;
            if !self.menu_open {
                self.notice = None;
                // Only a dismissal by focus loss can be undone by the burger click that
                // caused it; picking an entry closes the menu on purpose.
                if outcome.action == MenuAction::None {
                    self.menu_dismissed_at = Some(time);
                }
            }
            self.menu_was_focused = outcome.was_focused;
            self.apply_menu_action(&ctx, outcome.action, now);
        }

        if self.windows.launcher_offer {
            match windows::launcher_offer(&ctx, &mut self.windows) {
                windows::LauncherChoice::Install => {
                    self.install_launcher();
                    self.launcher_offer_dismissed = true;
                    self.dirty = true;
                }
                windows::LauncherChoice::Dismiss => {
                    self.launcher_offer_dismissed = true;
                    self.dirty = true;
                }
                windows::LauncherChoice::None => {}
            }
        }

        if self.windows.pause_reminder {
            let at = self.tracker.pause_reminder();
            match windows::pause_reminder(&ctx, &mut self.windows, at) {
                windows::ReminderChoice::PauseNow => {
                    self.journal("pause reminder: pause now");
                    self.switch_to_pause(now);
                }
                windows::ReminderChoice::NotNow => {
                    self.journal("pause reminder: not now");
                    self.tracker.snooze_pause_reminder(now);
                }
                windows::ReminderChoice::None => {}
            }
        }

        let mut day_ended = false;
        if self.windows.day_over {
            let worked = self.tracker.worked_on(now.date_naive());
            match windows::day_over(&ctx, &mut self.windows, worked) {
                windows::DayOverChoice::EndDay => {
                    self.tracker.close_day(now);
                    self.dirty = true;
                    day_ended = true;
                }
                windows::DayOverChoice::NotYet => {
                    self.journal("day timer: not yet");
                    self.tracker.snooze_day_prompt(now);
                }
                windows::DayOverChoice::None => {}
            }
        }

        self.offer_end_earlier(&ctx, now);

        let outcome = windows::show_all(&ctx, &mut self.windows, &mut self.tracker, now);
        if outcome.changed {
            self.dirty = true;
        }
        if let Some(ended) = &outcome.ended_earlier {
            self.journal(&format!(
                "end earlier: '{}' cut at {}, took {} off",
                ended.task,
                ended.cut.format("%Y-%m-%d %H:%M"),
                format::clock(ended.removed)
            ));
        }
        // Copying from the root context, not from inside the report window: an immediate
        // viewport's output never reaches the platform, so the clipboard would stay empty.
        if let Some(json) = outcome.copy {
            ctx.copy_text(json);
        }

        self.maybe_save();

        // Ending the day is the end of the session: there is nothing left for the bar to
        // show, and a clock left running overnight would credit the wrong day.
        if outcome.day_closed || day_ended {
            self.journal("day closed");
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn on_exit(&mut self) {
        let today = self.tracker.worked_on(Local::now().date_naive());
        self.journal(&format!(
            "exit: focused '{}', worked today {}",
            self.tracker.focused_name(),
            format::clock(today)
        ));
        self.dirty = true;
        self.maybe_save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// XWayland is what makes always-on-top work again, so it wins whenever it answers.
    #[test]
    fn the_monitors_are_read_at_once_and_then_every_few_seconds() {
        assert!(monitors_due(None, 0.0));
        assert!(!monitors_due(Some(10.0), 10.0 + MONITORS_EVERY / 2.0));
        assert!(monitors_due(Some(10.0), 10.0 + MONITORS_EVERY));
    }

    #[test]
    fn a_wayland_session_with_xwayland_uses_x11() {
        assert_eq!(backend_for(true, true, None), Backend::X11);
    }

    /// A `DISPLAY` that nothing answers on counts as no X11 at all: asking winit for it
    /// would end the process rather than degrade.
    #[test]
    fn a_wayland_session_without_xwayland_has_no_choice() {
        assert_eq!(backend_for(true, false, None), Backend::Wayland);
        assert!(prefers_decorations_on(Backend::Wayland));
        assert!(!prefers_decorations_on(Backend::X11));
    }

    #[test]
    fn a_plain_x11_session_uses_x11() {
        assert_eq!(backend_for(false, true, None), Backend::X11);
    }

    /// Reachability is a socket check, exercised against a scratch socket so the answer
    /// is the same on a workstation and a headless runner.
    #[cfg(unix)]
    #[test]
    fn x11_reachability_is_the_socket_answering() {
        let scratch = tempfile::tempdir().expect("tempdir");
        let _listener =
            std::os::unix::net::UnixListener::bind(scratch.path().join("X7")).expect("bind");

        assert!(x11_reachable_at(":7", scratch.path()), "socket answers");
        assert!(
            x11_reachable_at(":7.0", scratch.path()),
            "screen suffix is fine"
        );
        assert!(
            !x11_reachable_at(":8", scratch.path()),
            "nothing listens on 8"
        );
        assert!(
            !x11_reachable_at("not-a-display", scratch.path()),
            "garbage is not a display"
        );
        assert!(
            x11_reachable_at("otherhost:0", scratch.path()),
            "a remote display is taken at its word"
        );
    }

    #[test]
    fn the_override_wins_either_way() {
        assert_eq!(backend_for(true, true, Some("wayland")), Backend::Wayland);
        assert_eq!(backend_for(true, false, Some("x11")), Backend::X11);
        // Anything else is ignored rather than refused.
        assert_eq!(backend_for(true, true, Some("nonsense")), Backend::X11);
    }
}

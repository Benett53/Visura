//! The application shell: window, state, and the path a capture takes from a
//! hotkey to a file in the library.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::capture::{self, Mode};
use crate::config::Config;
use crate::hotkeys;
use crate::library::{self, Shot};
use crate::overlay::{self, Overlay};
use crate::platform::{self, LocalTime, WindowInfo};
use crate::thumbs::Thumbs;
use crate::{clipboard, tray, ui};

/// How long to keep asking whether the window has really gone before giving
/// up and capturing anyway.
const HIDE_TIMEOUT: Duration = Duration::from_millis(400);
/// A last pause once the window reports itself gone, for the compositor to
/// finish putting the pixels underneath back.
const HIDE_SETTLE: Duration = Duration::from_millis(40);
const TOAST_LIFETIME: Duration = Duration::from_secs(5);
/// See `App::release_memory_at`.
const RELEASE_MEMORY_AFTER: Duration = Duration::from_secs(2);

#[derive(PartialEq, Eq, Clone, Copy)]
pub enum Page {
    Recent,
    Settings,
}

/// Where the window belongs once a capture is over.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Restore {
    /// It was on screen, so it goes back on screen.
    Shown,
    /// It was on the task bar only, and that is where it stays.
    Minimized,
    /// It was in the notification area, or never shown at all.
    Hidden,
}

pub struct Toast {
    pub text: String,
    pub error: bool,
    pub at: Instant,
}

/// A capture in flight. The window has to be out of the way before the screen
/// is read, and that takes a frame or two.
struct Pending {
    mode: Mode,
    /// Where the window belongs when the capture is done.
    restore: Restore,
    /// Whether this capture hid the window and has to wait for it to go.
    hiding: bool,
    /// Captured before hiding, because afterwards the front window is a
    /// different one.
    front_window: Option<WindowInfo>,
}

/// Which of the two built-in windows a shot should open in.
pub enum OpenRequest {
    View(PathBuf),
    Edit(PathBuf),
}

/// A window position being corrected after a capture.
struct GeometryFix {
    target: egui::Pos2,
    sent: egui::Pos2,
    tries: u8,
    next: std::time::Instant,
}

pub struct App {
    pub config: Config,
    /// The settings being edited. Applied on save, discarded on cancel.
    pub draft: Config,
    pub page: Page,

    pub shots: Vec<Shot>,
    /// Indices into `shots` that match the search, newest first.
    pub view: Vec<usize>,
    /// Headings and the range of `view` they cover.
    pub groups: Vec<(String, std::ops::Range<usize>)>,
    pub selection: HashSet<PathBuf>,
    pub last_clicked: Option<(crate::ui::history::List, usize)>,
    pub search: String,
    pub renaming: Option<(PathBuf, String)>,
    /// A shot to show or edit, opened on the next pass where a context for
    /// its texture is at hand.
    pub open_request: Option<OpenRequest>,
    pub viewer: Option<ui::viewer::Viewer>,
    pub editor: Option<crate::editor::Editor>,
    /// The editor's last tool and settings, for the next edit.
    pub editor_settings: crate::editor::Settings,
    pub pending_delete: Vec<PathBuf>,

    pub thumbs: Thumbs,
    pub hotkeys: hotkeys::Manager,
    pub toast: Option<Toast>,
    pub today: LocalTime,

    overlay: Option<Overlay>,
    pending: Option<Pending>,
    /// Where the window sat before it became the overlay: outer position
    /// and inner size, both in points.
    last_geometry: Option<(egui::Pos2, egui::Vec2)>,
    geometry_fix: Option<GeometryFix>,
    /// Minimised is not the same as hidden: the window is still on the task
    /// bar and still has a place to go back to. Tracked from the platform
    /// rather than assumed, because the user can minimise at any time.
    minimized: bool,
    /// How the window should end up once the overlay is done.
    overlay_restore: Restore,
    /// Linux: the overlay has been asked to come to the front.
    #[cfg(target_os = "linux")]
    overlay_raised: bool,
    /// Where the window was before the overlay took it over.
    saved_placement: Option<platform::Placement>,
    /// Applied one pass after the overlay closes, once the window has its
    /// decorations back.
    deferred_placement: Option<(platform::Placement, Restore)>,
    /// Every file saved since Visura started, for deleting them on quit when
    /// that is switched on. Kept up to date when one is renamed.
    session_shots: Vec<PathBuf>,
    /// The window is put in the middle of the screen once, on the first frame,
    /// when its real size is known.
    centred: bool,
    /// The full history lives in a window of its own.
    pub history_open: bool,
    /// Which shortcut is currently listening for a key press.
    pub recording: Option<hotkeys::Action>,
    tray: Option<tray::Tray>,
    /// When to hand the memory a capture needed back to the system: a moment
    /// after it, once the encoders are done.
    release_memory_at: Option<Instant>,
    /// Requests handed over by a second copy of the program, such as
    /// `visura --shot region` bound to a key in the desktop settings.
    requests: Arc<Mutex<Vec<platform::Request>>>,
    /// When shots past `keep_days` were last looked for.
    last_sweep: Option<Instant>,
    visible: bool,
    quitting: bool,
    startup_note: Option<String>,
    pub updater: crate::update::Updater,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        start_hidden: bool,
        first_request: Option<platform::Request>,
    ) -> Self {
        // The exact window handle, rather than one found by guesswork later.
        #[cfg(windows)]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(handle) = cc.window_handle()
                && let RawWindowHandle::Win32(win32) = handle.as_raw()
            {
                platform::set_main_window(win32.hwnd.get());
            }
        }
        // On X11, so a drag out does not offer Visura itself as a target.
        #[cfg(unix)]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(handle) = cc.window_handle() {
                match handle.as_raw() {
                    RawWindowHandle::Xlib(xlib) => platform::set_main_window(xlib.window as u32),
                    RawWindowHandle::Xcb(xcb) => platform::set_main_window(xcb.window.get()),
                    _ => {}
                }
            }
        }

        let (config, problem) = Config::load();
        let editor_settings = crate::editor::Settings::from_prefs(&config.editor);
        ui::theme::apply(&cc.egui_ctx, config.ui.theme, config.ui.accent);
        // Ctrl+plus and Ctrl+minus zoom the image in the viewer and editor,
        // not the whole interface.
        cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);

        let mut hotkeys = hotkeys::Manager::new(cc.egui_ctx.clone());
        hotkeys.apply(&config.hotkeys);

        // A shot asked for on the command line of this very start is handled
        // like one handed over later.
        let requests = Arc::new(Mutex::new(Vec::from_iter(first_request)));
        if let Some(guard) = crate::INSTANCE.lock().ok().and_then(|mut g| g.take()) {
            let queue = requests.clone();
            let ctx = cc.egui_ctx.clone();
            platform::spawn_request_listener(guard, move |request| {
                if let Ok(mut queue) = queue.lock() {
                    queue.push(request);
                }
                ctx.request_repaint();
            });
        }

        let updater = {
            let ctx = cc.egui_ctx.clone();
            let state = Config::path().with_file_name("last-update-check");
            crate::update::Updater::new(config.updates.check_automatically, state, move || {
                ctx.request_repaint()
            })
        };

        let tray = tray::Tray::new(cc.egui_ctx.clone());
        let shots = library::scan(&config.folder);

        let mut app = Self {
            draft: config.clone(),
            config,
            page: Page::Recent,
            shots,
            view: Vec::new(),
            groups: Vec::new(),
            selection: HashSet::new(),
            last_clicked: None,
            search: String::new(),
            renaming: None,
            open_request: None,
            viewer: None,
            editor: None,
            editor_settings,
            pending_delete: Vec::new(),
            thumbs: Thumbs::new(),
            hotkeys,
            toast: None,
            today: platform::local_now(),
            overlay: None,
            pending: None,
            last_geometry: None,
            geometry_fix: None,
            minimized: false,
            overlay_restore: Restore::Hidden,
            #[cfg(target_os = "linux")]
            overlay_raised: false,
            saved_placement: None,
            deferred_placement: None,
            session_shots: Vec::new(),
            centred: false,
            history_open: false,
            recording: None,
            tray,
            release_memory_at: None,
            requests,
            last_sweep: None,
            visible: !start_hidden,
            quitting: false,
            startup_note: problem,
            updater,
        };
        app.rebuild_view();
        app
    }

    // -------------------------------------------------------- library ----

    pub fn refresh(&mut self) {
        self.shots = library::scan(&self.config.folder);
        // Anything that vanished should not stay selected.
        let present: HashSet<&PathBuf> = self.shots.iter().map(|s| &s.path).collect();
        self.selection.retain(|p| present.contains(p));
        self.rebuild_view();
    }

    pub fn rebuild_view(&mut self) {
        let needle = self.search.trim().to_lowercase();
        self.view = self
            .shots
            .iter()
            .enumerate()
            .filter(|(_, shot)| needle.is_empty() || shot.name.to_lowercase().contains(&needle))
            .map(|(i, _)| i)
            .collect();

        self.groups.clear();
        let mut start = 0;
        let mut current_day = None;
        for (position, &index) in self.view.iter().enumerate() {
            let day = self.shots[index].taken.day_number();
            if current_day != Some(day) {
                if let Some(previous) = current_day {
                    let _ = previous;
                    self.groups.push((
                        library::day_label(self.shots[self.view[start]].taken, self.today),
                        start..position,
                    ));
                }
                current_day = Some(day);
                start = position;
            }
        }
        if current_day.is_some() && start < self.view.len() {
            self.groups.push((
                library::day_label(self.shots[self.view[start]].taken, self.today),
                start..self.view.len(),
            ));
        }
    }

    pub fn selected_paths(&self) -> Vec<PathBuf> {
        // Kept in library order so a multi-file drag arrives sorted.
        self.shots
            .iter()
            .filter(|s| self.selection.contains(&s.path))
            .map(|s| s.path.clone())
            .collect()
    }

    pub fn note(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            error: false,
            at: Instant::now(),
        });
    }

    pub fn warn(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            error: true,
            at: Instant::now(),
        });
    }

    // -------------------------------------------------------- actions ----

    pub fn request_capture(&mut self, mode: Mode) {
        if self.pending.is_some() || self.overlay.is_some() {
            return;
        }
        // Triggered from the hotkey, the front window is the one the user is
        // looking at. Triggered from a button it is Visura itself, which the
        // platform layer refuses to report, so the window behind it is meant.
        let front_window = platform::foreground_window()
            .or_else(|| platform::windows_in_z_order().into_iter().next());
        // A minimised window is already out of the shot and must not be
        // pulled back onto the screen afterwards.
        let on_screen = self.visible && !self.minimized;
        // Taken before anything is hidden or moved: where the window was, what
        // it sat under, and which window had the keyboard.
        self.saved_placement = platform::save_window_placement();
        // On Wayland the compositor decides which window is in front, and
        // right after a click on "Capture window" that is Visura itself. It
        // steps aside first, so the window behind it gets the keyboard.
        let step_aside = mode == Mode::ActiveWindow && platform::is_wayland();
        self.pending = Some(Pending {
            mode,
            restore: self.where_the_window_belongs(),
            hiding: on_screen && (self.config.overlay.hide_self || step_aside),
            front_window,
        });
    }

    pub fn delete_selected(&mut self) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        if self.config.ui.confirm_delete {
            self.pending_delete = paths;
            return;
        }
        self.perform_delete(paths);
    }

    pub fn perform_delete(&mut self, paths: Vec<PathBuf>) {
        let count = paths.len();
        match library::delete(&paths) {
            Ok(()) => {
                for path in &paths {
                    self.thumbs.forget(path);
                }
                self.selection.clear();
                library::prune_empty_dirs(&self.config.folder);
                self.refresh();
                self.note(if count == 1 {
                    "Moved to the recycle bin".to_string()
                } else {
                    format!("{count} images moved to the recycle bin")
                });
            }
            Err(e) => self.warn(format!("Deleting failed: {e}")),
        }
    }

    /// Where a shot sits in the library, and how many there are.
    pub fn position_of(&self, path: &PathBuf) -> Option<(usize, usize)> {
        self.shots
            .iter()
            .position(|s| &s.path == path)
            .map(|i| (i, self.shots.len()))
    }

    /// The shot `step` places away from `path` in the library.
    pub fn neighbour_of(&self, path: &PathBuf, step: i32) -> Option<PathBuf> {
        let (index, total) = self.position_of(path)?;
        let target = index as i64 + step as i64;
        (0..total as i64)
            .contains(&target)
            .then(|| self.shots[target as usize].path.clone())
    }

    pub fn copy_image_of(&mut self, path: &std::path::Path) {
        match crate::codec::open(path) {
            Ok(decoded) => {
                let rgba = decoded.to_rgba8();
                let image = platform::Image {
                    width: rgba.width(),
                    height: rgba.height(),
                    rgba: rgba.into_raw(),
                };
                match clipboard::copy_image(&image) {
                    Ok(()) => self.note("Image copied"),
                    Err(e) => self.warn(format!("Copying failed: {e}")),
                }
            }
            Err(e) => self.warn(format!("The image could not be read: {e}")),
        }
    }

    pub fn start_drag(&mut self) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        if let Err(e) = platform::start_file_drag(&paths) {
            self.warn(e);
        }
    }

    pub fn finish_rename(&mut self) {
        let Some((path, new_name)) = self.renaming.take() else {
            return;
        };
        let cleaned = crate::naming::sanitise(&new_name);
        if cleaned.is_empty() {
            return;
        }
        let extension = path
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        let stem_matches = cleaned.ends_with(&extension) && !extension.is_empty();
        let target = path.with_file_name(if stem_matches {
            cleaned
        } else {
            format!("{cleaned}{extension}")
        });
        if target == path {
            return;
        }
        if target.exists() {
            self.warn("A file with that name already exists");
            return;
        }
        match std::fs::rename(&path, &target) {
            Ok(()) => {
                self.thumbs.forget(&path);
                self.selection.remove(&path);
                // A renamed shot is still one from this session.
                for shot in &mut self.session_shots {
                    if *shot == path {
                        *shot = target.clone();
                    }
                }
                self.selection.insert(target);
                self.refresh();
            }
            Err(e) => self.warn(format!("Renaming failed: {e}")),
        }
    }

    /// Move shots past the configured age to the recycle bin. Runs soon after
    /// the start and then once an hour, which is plenty for a limit counted in
    /// days.
    fn sweep_old_shots(&mut self) {
        const EVERY: Duration = Duration::from_secs(60 * 60);
        if self.last_sweep.is_some_and(|at| at.elapsed() < EVERY) {
            return;
        }
        self.last_sweep = Some(Instant::now());
        let days = self.config.keep_days;
        let expired = library::older_than(&self.shots, std::time::SystemTime::now(), days);
        if expired.is_empty() {
            return;
        }
        match library::delete(&expired) {
            Ok(()) => {
                library::prune_empty_dirs(&self.config.folder);
                self.refresh();
                let count = expired.len();
                let shots = if count == 1 { "shot" } else { "shots" };
                self.note(format!(
                    "Moved {count} {shots} older than {days} days to the recycle bin"
                ));
            }
            Err(e) => self.warn(format!("Old shots could not be removed: {e}")),
        }
    }

    /// Keep the editor's settings for the next run.
    pub fn remember_editor_settings(&mut self, settings: crate::editor::Settings) {
        self.editor_settings = settings;
        let prefs = settings.to_prefs();
        if self.config.editor == prefs {
            return;
        }
        self.config.editor = prefs.clone();
        self.draft.editor = prefs;
        if let Err(e) = self.config.save() {
            self.warn(format!("The editor settings were not saved: {e}"));
        }
    }

    pub fn apply_settings(&mut self, ctx: &egui::Context) {
        // The settings screen does not show the editor's settings; the draft
        // may hold an older copy of them, which must not win.
        self.draft.editor = self.config.editor.clone();
        let folder_changed = self.draft.folder != self.config.folder;
        let keep_changed = self.draft.keep_days != self.config.keep_days;
        let hotkeys_changed = self.draft.hotkeys != self.config.hotkeys;
        let theme_changed = self.draft.ui.theme != self.config.ui.theme
            || self.draft.ui.accent != self.config.ui.accent;
        let autostart_changed = self.draft.autostart != self.config.autostart;

        self.config = self.draft.clone();
        self.updater
            .set_automatic(self.config.updates.check_automatically);
        if let Err(e) = self.config.save() {
            self.warn(format!("The settings were not saved: {e}"));
            return;
        }
        if hotkeys_changed {
            let keys = self.config.hotkeys.clone();
            self.hotkeys.apply(&keys);
        }
        if autostart_changed && let Err(e) = platform::set_autostart(self.config.autostart) {
            self.warn(format!("Autostart could not be changed: {e}"));
            return;
        }
        if folder_changed {
            self.refresh();
        }
        if folder_changed || keep_changed {
            // The next pass checks straight away rather than within the hour.
            self.last_sweep = None;
        }
        if theme_changed {
            // egui caches the whole style, so the new colours only reach
            // buttons and panels once it is handed a new one.
            ui::theme::apply(ctx, self.config.ui.theme, self.config.ui.accent);
        }
        self.note("Settings saved");
    }

    /// One time setup that needs a window to already exist: switch off the
    /// open and close animation, and put the window in the middle of the
    /// monitor the mouse is on.
    ///
    /// Both wait for the first frame, because the real window size is only
    /// known after the window manager has had its say.
    fn prepare_window(&mut self, ctx: &egui::Context) {
        let Some(size) = ctx.input(|i| i.viewport().outer_rect.map(|r| r.size())) else {
            return;
        };
        if size.x < 1.0 || size.y < 1.0 {
            return;
        }
        let area = platform::work_area_at_cursor();
        if area.is_empty() {
            self.centred = true;
            return;
        }
        let points = ctx.pixels_per_point().max(0.1);
        let (w, h) = (area.w as f32 / points, area.h as f32 / points);
        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
            area.x as f32 / points + (w - size.x) / 2.0,
            area.y as f32 / points + (h - size.y) / 2.0,
        )));
        self.centred = true;
    }

    fn where_the_window_belongs(&self) -> Restore {
        if !self.visible {
            Restore::Hidden
        } else if self.minimized {
            Restore::Minimized
        } else {
            Restore::Shown
        }
    }

    /// Finish a capture: put the window back the way it was, if the capture
    /// changed anything about it.
    ///
    /// A window that was neither hidden nor turned into the overlay is left
    /// completely alone. It used to be brought to the front after every shot,
    /// which pulled a window sitting in the background into view.
    fn finish_capture(&mut self, ctx: &egui::Context, restore: Restore, touched: bool) {
        let placement = self.saved_placement.take();
        if !touched {
            return;
        }
        match placement {
            // Applied on the next pass, once any change of decorations or
            // window level from this one has reached the window.
            Some(placement) => self.deferred_placement = Some((placement, restore)),
            None => {
                self.restore_geometry(ctx);
                self.restore_window(ctx, restore);
            }
        }
        ctx.request_repaint();
    }

    /// Move and size the window back to where it was. A window manager may
    /// place a framed window a little off when decorations come back in the
    /// same pass, so `settle_geometry` checks the result and nudges it.
    fn restore_geometry(&mut self, ctx: &egui::Context) {
        // A cold --shot region can start before the first normal UI frame.
        let size = self
            .last_geometry
            .map_or(crate::INITIAL_SIZE.into(), |(_, size)| size);
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
        // KWin knows where the frame was and places it exactly. Moving it here
        // as well would only add a jump, and the toolkit's idea of the
        // position is off by the border and title bar.
        #[cfg(target_os = "linux")]
        if platform::place_own_window() {
            return;
        }
        let Some((position, _)) = self.last_geometry else {
            return;
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(position));
        self.geometry_fix = Some(GeometryFix {
            target: position,
            sent: position,
            tries: 6,
            next: std::time::Instant::now() + std::time::Duration::from_millis(150),
        });
        ctx.request_repaint_after(std::time::Duration::from_millis(150));
    }

    /// Compare where the window ended up with where it was, and correct the
    /// difference. Runs a few times at most, then gives up.
    fn settle_geometry(&mut self, ctx: &egui::Context) {
        let Some(fix) = &mut self.geometry_fix else {
            return;
        };
        if self.overlay.is_some() || self.pending.is_some() {
            self.geometry_fix = None;
            return;
        }
        if !self.visible || self.minimized {
            // Nothing to correct on screen, and a later move by the user
            // must not be undone.
            self.geometry_fix = None;
            return;
        }
        let now = std::time::Instant::now();
        if now < fix.next {
            ctx.request_repaint_after(fix.next - now);
            return;
        }
        let Some(outer) = ctx.input(|i| i.viewport().outer_rect) else {
            return;
        };
        let off = fix.target - outer.min;
        if off.x.abs() < 1.0 && off.y.abs() < 1.0 || fix.tries == 0 {
            self.geometry_fix = None;
            return;
        }
        fix.tries -= 1;
        fix.sent += off;
        fix.next = now + std::time::Duration::from_millis(120);
        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(fix.sent));
        ctx.request_repaint_after(std::time::Duration::from_millis(120));
    }

    /// Put the window back the way it was before a capture. The fallback for
    /// platforms without a window placement.
    fn restore_window(&mut self, ctx: &egui::Context, restore: Restore) {
        match restore {
            Restore::Shown => {
                self.visible = true;
                self.minimized = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                // No focus: putting a window back is not a reason to put it
                // in front.
            }
            Restore::Minimized => {
                // Visible and minimised: on the task bar, off the screen.
                self.visible = true;
                self.minimized = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
            Restore::Hidden => self.hide_window(ctx),
        }
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        self.visible = true;
        self.minimized = false;
        // Minimised and hidden are different states, and the window can be in
        // either one when a shortcut or the tray asks for it back.
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    fn hide_window(&mut self, ctx: &egui::Context) {
        self.visible = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }

    // --------------------------------------------------------- capture ----

    fn tick_capture(&mut self, ctx: &egui::Context) {
        let Some(pending) = &mut self.pending else {
            return;
        };

        // The hide command only reaches the window manager at the end of this
        // pass, so hiding always costs one frame before anything else happens.
        if pending.hiding && self.visible {
            self.visible = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            ctx.request_repaint();
            return;
        }

        let Some(pending) = self.pending.take() else {
            return;
        };
        if pending.hiding {
            // Wait for the window to actually be gone instead of guessing how
            // long that takes. Guessing is what left a half transparent ghost
            // of the window in the shot.
            let deadline = std::time::Instant::now() + HIDE_TIMEOUT;
            while platform::own_window_is_visible() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(HIDE_SETTLE);
        }

        // Where the desktop only reveals the front window to its own
        // screenshot tool, that tool takes it.
        if pending.mode == Mode::ActiveWindow
            && let Some(result) = platform::capture_active_window()
        {
            match result {
                Ok((image, window)) => self.store(&image, window.as_ref()),
                Err(e) => self.warn(format!("The window could not be captured: {e}")),
            }
            self.finish_capture(ctx, pending.restore, pending.hiding);
            return;
        }

        let (image, screen) = match capture::grab_screen() {
            Ok(result) => result,
            Err(e) => {
                self.warn(format!("The screen could not be read: {e}"));
                self.finish_capture(ctx, pending.restore, pending.hiding);
                return;
            }
        };

        match pending.mode {
            Mode::Fullscreen => {
                self.store(&image, None);
                self.finish_capture(ctx, pending.restore, pending.hiding);
            }
            Mode::ActiveWindow => {
                // Asked again after stepping aside on Wayland; see above.
                let front = if platform::is_wayland() {
                    platform::foreground_window().or(pending.front_window)
                } else {
                    pending.front_window
                };
                match front {
                    Some(window) => {
                        let cropped = capture::crop_desktop(&image, screen, window.rect);
                        self.store(&cropped, Some(&window));
                    }
                    None => self.warn("No window is in front"),
                }
                self.finish_capture(ctx, pending.restore, pending.hiding);
            }
            Mode::Region => {
                let windows = platform::windows_in_z_order();
                let overlay = Overlay::new(
                    image,
                    screen,
                    windows,
                    self.config.overlay.clone(),
                    self.config.ui.accent.rgb(),
                );
                self.enter_overlay(ctx, overlay, pending.restore);
            }
        }
    }

    fn store(&mut self, image: &platform::Image, window: Option<&WindowInfo>) {
        self.release_memory_at = Some(Instant::now() + RELEASE_MEMORY_AFTER);
        match capture::store(image, &self.config, window) {
            Ok(outcome) => {
                for note in &outcome.notes {
                    self.warn(note.clone());
                }
                let name = outcome
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if self.toast.is_none() || !self.toast.as_ref().unwrap().error {
                    self.note(format!("{name}  ·  {} × {}", outcome.width, outcome.height));
                }
                self.today = platform::local_now();
                self.refresh();
                self.selection.clear();
                self.session_shots.push(outcome.path.clone());
                self.selection.insert(outcome.path);
            }
            Err(e) => self.warn(e),
        }
    }

    // --------------------------------------------------------- overlay ----

    /// Turn the main window itself into the full screen overlay.
    ///
    /// A separate window would be tidier on paper, but eframe skips the whole
    /// UI pass for a viewport the platform reports as not visible, and a tray
    /// application is in exactly that state when the hotkey arrives. Reusing
    /// the one window keeps the overlay working from the tray either way, and
    /// saves a second GL surface.
    fn enter_overlay(&mut self, ctx: &egui::Context, overlay: Overlay, restore: Restore) {
        let screen = overlay.screen;
        self.overlay = Some(overlay);
        self.overlay_restore = restore;
        platform::set_overlay_active(true);

        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
            egui::WindowLevel::AlwaysOnTop,
        ));
        Self::cover_screen(ctx, screen);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        self.visible = true;
        self.minimized = false;
        ctx.request_repaint();
    }

    /// Make the window cover exactly the given part of the desktop.
    fn cover_screen(ctx: &egui::Context, screen: platform::Rect) {
        if platform::overlay_fullscreen() {
            // Also covers panels a window manager keeps normal windows off.
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
        }
        let points = ctx.pixels_per_point().max(0.1);
        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
            screen.x as f32 / points,
            screen.y as f32 / points,
        )));
        // One pixel wider than the desktop on Windows. A window that covers
        // a monitor exactly is taken for a full screen game by the graphics
        // driver, which may then switch the display mode (G-SYNC, direct
        // scan-out) and leave the screen black for a second or two. The extra
        // column lies beyond the desktop, where nothing is shown.
        let extra = platform::OVERLAY_OVERSCAN as f32;
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
            (screen.w as f32 + extra) / points,
            screen.h as f32 / points,
        )));
    }

    fn leave_overlay(&mut self, ctx: &egui::Context) {
        platform::set_overlay_active(false);
        self.overlay = None;
        self.pending = None;
        // Going back to a hidden window: unmap first, then undo full screen
        // and decorations. The other order shows the frozen frame shrinking
        // back to window size for a moment before it disappears.
        if self.overlay_restore == Restore::Hidden {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
            egui::WindowLevel::Normal,
        ));
        if platform::overlay_fullscreen() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(true));
        let restore = self.overlay_restore;
        self.finish_capture(ctx, restore, true);
    }

    fn overlay_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let Some(mut overlay) = self.overlay.take() else {
            return;
        };
        let outcome = overlay.ui(ui);
        ctx.request_repaint();
        if overlay.wants_geometry() {
            Self::cover_screen(&ctx, overlay.screen);
        }

        match outcome {
            overlay::Outcome::Pending => self.overlay = Some(overlay),
            overlay::Outcome::Cancelled => self.leave_overlay(&ctx),
            overlay::Outcome::Selected(region) => {
                let cropped = overlay.crop(region);
                let source = overlay
                    .window_at(region.x + region.w / 2, region.y + region.h / 2)
                    .cloned();
                self.leave_overlay(&ctx);
                self.store(&cropped, source.as_ref());
            }
        }
    }

    // ----------------------------------------------------------- input ----

    // ----------------------------------------------------------- input ----

    fn tick_hotkeys(&mut self, ctx: &egui::Context) {
        for action in self.hotkeys.poll() {
            let mode = match action {
                hotkeys::Action::Region => Mode::Region,
                hotkeys::Action::Window => Mode::ActiveWindow,
                hotkeys::Action::Fullscreen => Mode::Fullscreen,
            };
            self.request_capture(mode);
            ctx.request_repaint();
        }
    }

    fn tick_tray(&mut self, ctx: &egui::Context) {
        let Some(tray) = &self.tray else {
            return;
        };
        for action in tray.poll() {
            match action {
                tray::Action::Region => self.request_capture(Mode::Region),
                tray::Action::Window => self.request_capture(Mode::ActiveWindow),
                tray::Action::Fullscreen => self.request_capture(Mode::Fullscreen),
                tray::Action::Show => {
                    self.page = Page::Recent;
                    self.refresh();
                    self.show_window(ctx);
                }
                tray::Action::Settings => {
                    self.draft = self.config.clone();
                    self.page = Page::Settings;
                    self.show_window(ctx);
                }
                tray::Action::Quit => self.quitting = true,
            }
            ctx.request_repaint();
        }
    }
}

impl eframe::App for App {
    /// Runs even while the window is hidden, which is where a tray application
    /// spends most of its life.
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // eframe maps the window after its first frame even when it was
        // created hidden, so `--background` and a first `--shot` showed the
        // window, and the shot then contained it. Hidden means unmapped.
        #[cfg(target_os = "linux")]
        {
            use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
            if let Ok(handle) = frame.window_handle() {
                match handle.as_raw() {
                    RawWindowHandle::Xlib(x) => platform::remember_own_window(x.window as u32),
                    RawWindowHandle::Xcb(x) => platform::remember_own_window(x.window.get()),
                    _ => {}
                }
            }
            if self.overlay.is_none() && self.pending.is_none() {
                // Puts the normal window type back after an overlay, once the
                // overlay is off the screen. Does nothing otherwise.
                platform::set_overlay_active(false);
            }
            // Once per overlay, as soon as it is on screen: KWin may have
            // let it open behind other windows.
            if self.overlay.is_none() {
                self.overlay_raised = false;
            } else if !self.overlay_raised && platform::own_window_is_visible() {
                self.overlay_raised = true;
                platform::raise_own_window();
            }
            if !self.visible
                && self.overlay.is_none()
                && self.pending.is_none()
                && platform::own_window_is_visible()
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                platform::withdraw_own_window();
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = frame;

        if let Some((placement, restore)) = self.deferred_placement.take() {
            let shown = restore != Restore::Hidden;
            let minimized = restore == Restore::Minimized;
            if platform::restore_window_placement(&placement, shown, minimized) {
                self.visible = restore != Restore::Hidden;
                self.minimized = restore == Restore::Minimized;
            } else {
                self.restore_geometry(ctx);
                self.restore_window(ctx, restore);
            }
        }

        self.settle_geometry(ctx);

        // The user can minimise at any time without telling the program, so
        // this is read rather than remembered.
        if self.overlay.is_none() && self.pending.is_none() {
            self.minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        }

        let requests = match self.requests.lock() {
            Ok(mut queue) => std::mem::take(&mut *queue),
            Err(_) => Vec::new(),
        };
        for request in requests {
            match request {
                platform::Request::Show => {
                    self.refresh();
                    self.show_window(ctx);
                }
                platform::Request::Region => self.request_capture(Mode::Region),
                platform::Request::Window => self.request_capture(Mode::ActiveWindow),
                platform::Request::Screen => self.request_capture(Mode::Fullscreen),
            }
        }

        self.tick_tray(ctx);
        self.tick_hotkeys(ctx);
        self.tick_capture(ctx);
        if self.pending.is_none() && self.overlay.is_none() {
            self.sweep_old_shots();
            if let Some(at) = self.release_memory_at {
                let now = Instant::now();
                if now >= at {
                    self.release_memory_at = None;
                    platform::release_memory();
                } else {
                    ctx.request_repaint_after(at - now);
                }
            }
        }

        // The new version is being installed and takes over from here.
        if self.updater.wants_exit() {
            self.quitting = true;
        }

        if self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        // Hidden means no rendering at all, just a slow pulse so a tray click
        // is noticed within a fraction of a second. On Linux the tray,
        // shortcuts and `--shot` requests wake the program themselves, so a
        // hidden Visura sleeps there until one arrives.
        #[cfg(not(target_os = "linux"))]
        if !self.visible && !self.quitting {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if let Some(note) = self.startup_note.take() {
            self.warn(note);
        }

        if self.overlay.is_some() {
            self.overlay_ui(ui);
            return;
        }

        if !self.centred {
            self.prepare_window(&ctx);
        }

        // Remembered every frame, so the overlay can put the window back
        // wherever the user last had it.
        // Not while a capture is in flight: the window is being moved and
        // hidden then, and remembering that would lose where it really lives.
        if self.visible && !self.minimized && self.pending.is_none() && self.geometry_fix.is_none()
        {
            ctx.input(|i| {
                if let (Some(outer), Some(inner)) =
                    (i.viewport().outer_rect, i.viewport().inner_rect)
                    && i.viewport().fullscreen != Some(true)
                    && inner.is_positive()
                {
                    self.last_geometry = Some((outer.min, inner.size()));
                }
            });
        }

        if self.thumbs.collect(&ctx) {
            ctx.request_repaint();
        }

        // Closing the window with a tray icon present only puts it away;
        // without one there would be no way back, so it really quits.
        if ctx.input(|i| i.viewport().close_requested())
            && self.config.ui.close_to_tray
            && self.tray.is_some()
            && !self.quitting
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_window(&ctx);
        }

        if let Some(toast) = &self.toast
            && toast.at.elapsed() > TOAST_LIFETIME
        {
            self.toast = None;
        }

        ui::shell(self, ui);

        if self.thumbs.is_busy() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(editor) = &self.editor {
            let settings = editor.settings;
            self.remember_editor_settings(settings);
        }
        if self.config.after.delete_on_exit {
            // Only files that are still there: the user may have deleted or
            // moved some already, and the recycle bin refuses the whole batch
            // when a single path is missing.
            let leftover: Vec<PathBuf> = self
                .session_shots
                .iter()
                .filter(|path| path.exists())
                .cloned()
                .collect();
            if !leftover.is_empty() && library::delete(&leftover).is_ok() {
                library::prune_empty_dirs(&self.config.folder);
                self.shots = library::scan(&self.config.folder);
            }
        }

        let known: HashSet<u64> = self
            .shots
            .iter()
            .map(|s| crate::thumbs::key_for(&s.path, s.modified, s.bytes))
            .collect();
        crate::thumbs::sweep_cache(&known);
    }
}

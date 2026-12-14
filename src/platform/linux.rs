//! Linux backend.
//!
//! X11 is the native path: it can read the whole screen and the geometry of
//! every window, which is what the selection overlay is built on.
//!
//! Under Wayland neither is allowed. XWayland answers the connection but
//! `GetImage` on the root window fails, because the root is never rendered.
//! The capture then goes through the compositor (KWin) or the screenshot
//! helper the desktop ships, which yields the same frozen frame the overlay
//! needs. Window outlines come from the compositor where it answers, see
//! `wayland`.

use super::{APP_ID, APP_NAME};
use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, ImageFormat, Screen, Window, get_geometry, get_image, get_property,
    translate_coordinates,
};
use x11rb::rust_connection::RustConnection;

use super::{Image, LocalTime, Rect, Request, WindowInfo};

mod kwin;
mod portal;
mod wayland;
mod xdnd;

pub use portal::DesktopShortcuts;
pub use xdnd::set_main_window;

// ------------------------------------------------------------- connection ----

struct Display {
    conn: RustConnection,
    root: Window,
    screen: Screen,
}

/// One connection for the whole process. Opening an X connection per capture
/// costs a round trip that is plainly visible when the overlay appears.
fn display() -> Option<&'static Display> {
    static DISPLAY: OnceLock<Option<Display>> = OnceLock::new();
    DISPLAY
        .get_or_init(|| {
            let (conn, screen_num) = x11rb::connect(None).ok()?;
            let screen = conn.setup().roots.get(screen_num)?.clone();
            Some(Display {
                root: screen.root,
                screen,
                conn,
            })
        })
        .as_ref()
}

// ---------------------------------------------------------------- screen ----

pub fn virtual_screen() -> Rect {
    match display() {
        // The root window already spans every monitor, so its geometry is the
        // virtual desktop without asking RandR.
        Some(d) => Rect::new(
            0,
            0,
            d.screen.width_in_pixels as i32,
            d.screen.height_in_pixels as i32,
        ),
        None => Rect::new(0, 0, 0, 0),
    }
}

/// The usable area of the monitor the mouse is on.
///
/// Used to put the window in the middle of the screen someone is actually
/// looking at, whatever its resolution.
/// The primary monitor as RandR names it, or the whole screen without one.
pub fn primary_work_area() -> Rect {
    let whole = virtual_screen();
    let Some(d) = display() else {
        return whole;
    };
    let Some(reply) = d
        .conn
        .randr_get_monitors(d.root, true)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return whole;
    };
    reply
        .monitors
        .iter()
        .find(|m| m.primary)
        .or(reply.monitors.first())
        .map(|m| Rect::new(m.x as i32, m.y as i32, m.width as i32, m.height as i32))
        .unwrap_or(whole)
}

pub fn work_area_at_cursor() -> Rect {
    let whole = virtual_screen();
    let Some(d) = display() else {
        return whole;
    };
    let (cx, cy) = cursor_position();
    let Some(reply) = d
        .conn
        .randr_get_monitors(d.root, true)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return whole;
    };
    for monitor in &reply.monitors {
        let rect = Rect::new(
            monitor.x as i32,
            monitor.y as i32,
            monitor.width as i32,
            monitor.height as i32,
        );
        if rect.contains(cx, cy) {
            return rect;
        }
    }
    whole
}

/// Modifier and button state of the pointer, as the X server reports it.
fn pointer_mask() -> u16 {
    let Some(d) = display() else {
        return 0;
    };
    d.conn
        .query_pointer(d.root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|p| u16::from(p.mask))
        .unwrap_or(0)
}

/// The primary and secondary mouse button. The server applies any button
/// swap before reporting, so button one is always the primary one.
///
/// The overlay reads the buttons here rather than through egui. egui only
/// passes a click on once it knows where the pointer is, and it learns that
/// from a mouse movement; an overlay that opens under a mouse that has not
/// moved would otherwise swallow the click and look frozen.
pub fn mouse_buttons() -> (bool, bool) {
    const BUTTON1: u16 = 1 << 8;
    const BUTTON3: u16 = 1 << 10;
    let mask = pointer_mask();
    (mask & BUTTON1 != 0, mask & BUTTON3 != 0)
}

/// Whether a Ctrl key is held, read the same way as the mouse buttons.
pub fn ctrl_key_down() -> bool {
    const CONTROL: u16 = 1 << 2;
    pointer_mask() & CONTROL != 0
}

/// Only Windows needs the overlay oversized; see the Windows version.
pub const OVERLAY_OVERSCAN: i32 = 0;

/// Whether the overlay changed the window type and has to change it back.
static OVERLAY_RETYPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Prepare the window for the overlay, or undo that.
///
/// Open and close effects (KWin's own, and Burn My Windows which some setups
/// add) animate every normal application window as it appears. The overlay
/// is a frozen frame of the screen; growing or flickering into view is what
/// made taking a shot feel unclean. Those effects leave utility windows
/// alone, so while hidden the window is typed as one before it is mapped, and
/// asked to appear full screen and above everything right away instead of
/// being resized into place afterwards. A window already on screen keeps its
/// type: it is not added again, so nothing animates it.
///
/// `false` puts the normal type back once the window is gone; it is called
/// again on every pass while hidden until that has happened.
pub fn set_overlay_active(active: bool) {
    use std::sync::atomic::Ordering;
    use x11rb::protocol::xproto::PropMode;
    use x11rb::wrapper::ConnectionExt as _;

    // Called on every pass while hidden: nothing to do costs no round trip.
    if !active && !OVERLAY_RETYPED.load(Ordering::Relaxed) {
        return;
    }
    let window = OWN_WINDOW.load(Ordering::Relaxed);
    let Some(d) = display() else {
        return;
    };
    if window == 0 {
        return;
    }
    let (Some(window_type), Some(state)) =
        (atom(d, "_NET_WM_WINDOW_TYPE"), atom(d, "_NET_WM_STATE"))
    else {
        return;
    };

    if active {
        if own_window_is_visible() {
            return;
        }
        let (Some(utility), Some(fullscreen), Some(above)) = (
            atom(d, "_NET_WM_WINDOW_TYPE_UTILITY"),
            atom(d, "_NET_WM_STATE_FULLSCREEN"),
            atom(d, "_NET_WM_STATE_ABOVE"),
        ) else {
            return;
        };
        let _ = d.conn.change_property32(
            PropMode::REPLACE,
            window,
            window_type,
            AtomEnum::ATOM,
            &[utility],
        );
        let _ = d.conn.change_property32(
            PropMode::REPLACE,
            window,
            state,
            AtomEnum::ATOM,
            &[fullscreen, above],
        );
        OVERLAY_RETYPED.store(true, Ordering::Relaxed);
    } else if OVERLAY_RETYPED.load(Ordering::Relaxed) && !own_window_is_visible() {
        // Only once the overlay is off the screen: changing the type of the
        // mapped window would let the window manager restyle it in view.
        OVERLAY_RETYPED.store(false, Ordering::Relaxed);
        if let Some(normal) = atom(d, "_NET_WM_WINDOW_TYPE_NORMAL") {
            let _ = d.conn.change_property32(
                PropMode::REPLACE,
                window,
                window_type,
                AtomEnum::ATOM,
                &[normal],
            );
        }
        let _ = d.conn.delete_property(window, state);
    }
    let _ = d.conn.flush();
}

/// Whether a Super key is held. egui has no modifier for it.
pub fn super_key_down() -> bool {
    let Some(d) = display() else {
        return false;
    };
    let Some(pressed) = d.conn.query_keymap().ok().and_then(|c| c.reply().ok()) else {
        return false;
    };
    // XK_Super_L and XK_Super_R
    [0xffebu32, 0xffec].iter().any(|sym| {
        keycode_for(d, *sym)
            .is_some_and(|code| pressed.keys[(code / 8) as usize] & (1 << (code % 8)) != 0)
    })
}

/// Keys egui cannot report, polled while a shortcut is being recorded.
pub fn poll_special_key() -> Option<&'static str> {
    let d = display()?;
    let pressed = d.conn.query_keymap().ok()?.reply().ok()?.keys;
    for (keysym, name) in [
        (0xff61u32, "PrintScreen"),
        (0xff13, "Pause"),
        (0xff14, "ScrollLock"),
    ] {
        let Some(code) = keycode_for(d, keysym) else {
            continue;
        };
        // query_keymap returns a bitmap of the 256 possible keycodes.
        if pressed[(code / 8) as usize] & (1 << (code % 8)) != 0 {
            return Some(name);
        }
    }
    None
}

fn keycode_for(d: &Display, keysym: u32) -> Option<u8> {
    let setup = d.conn.setup();
    let first = setup.min_keycode;
    let count = setup.max_keycode - setup.min_keycode + 1;
    let reply = d
        .conn
        .get_keyboard_mapping(first, count)
        .ok()?
        .reply()
        .ok()?;
    let per_code = reply.keysyms_per_keycode as usize;
    if per_code == 0 {
        return None;
    }
    reply
        .keysyms
        .chunks(per_code)
        .position(|syms| syms.contains(&keysym))
        .map(|i| first + i as u8)
}

/// X11 has no equivalent of a window placement, so the caller falls back to
/// setting size, position and visibility one command at a time.
pub struct Placement;

/// Where KWin had the window frame before the overlay took it over.
static SAVED_FRAME: std::sync::Mutex<Option<(i32, i32)>> = std::sync::Mutex::new(None);

/// There is no placement to save on X11, but under KDE the exact frame
/// position is noted here so that `place_own_window` can put it back.
pub fn save_window_placement() -> Option<Placement> {
    let frame = if wayland::is_kde() {
        kwin::own_frame()
    } else {
        None
    };
    if let Ok(mut saved) = SAVED_FRAME.lock() {
        *saved = frame;
    }
    None
}

pub fn restore_window_placement(_placement: &Placement, _shown: bool, _minimized: bool) -> bool {
    false
}

/// The X window Visura draws into, once the UI has reported it.
static OWN_WINDOW: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Tell the platform layer which X window is ours.
pub fn remember_own_window(window: u32) {
    let previous = OWN_WINDOW.swap(window, std::sync::atomic::Ordering::Relaxed);
    if previous != window {
        skip_close_animation(window);
    }
}

/// Take our window off the screen and off the task bar.
///
/// Unmapping alone does not do that for a minimised window, which is already
/// unmapped: ICCCM wants a synthetic UnmapNotify sent to the root window so
/// the window manager withdraws it (this is what `XWithdrawWindow` does).
pub fn withdraw_own_window() {
    use x11rb::protocol::xproto::{EventMask, UNMAP_NOTIFY_EVENT, UnmapNotifyEvent};

    let window = OWN_WINDOW.load(std::sync::atomic::Ordering::Relaxed);
    let Some(d) = display() else {
        return;
    };
    if window == 0 {
        return;
    }
    let _ = d.conn.unmap_window(window);
    let event = UnmapNotifyEvent {
        response_type: UNMAP_NOTIFY_EVENT,
        sequence: 0,
        event: d.root,
        window,
        from_configure: false,
    };
    let _ = d.conn.send_event(
        false,
        d.root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        event,
    );
    let _ = d.conn.flush();
}

/// Make sure the overlay is in front and has the focus. KWin's focus stealing
/// prevention often refuses a window that a shortcut-started program maps, so
/// it opens behind the others until clicked. Asking through a KWin script is
/// not subject to that. Runs on its own thread; other desktops ignore it.
pub fn raise_own_window() {
    if wayland::is_kde() {
        std::thread::spawn(kwin::activate_window);
    }
}

/// Put the window frame back where `save_window_placement` found it, through
/// KWin: exact, and it also works while the window is minimised. Runs on its
/// own thread. Returns false when there is nothing to restore (another
/// desktop, or the window was not on screen).
pub fn place_own_window() -> bool {
    let Some((x, y)) = SAVED_FRAME.lock().ok().and_then(|saved| *saved) else {
        return false;
    };
    std::thread::spawn(move || kwin::place_window(x, y));
    true
}

/// Ask KWin not to animate our window away. Without this the frozen overlay
/// fades out over the live desktop after a selection, which looks like the
/// screen stutters. Other window managers ignore the property.
fn skip_close_animation(window: u32) {
    let Some(d) = display() else {
        return;
    };
    let Some(property) = atom(d, "_KDE_NET_WM_SKIP_CLOSE_ANIMATION") else {
        return;
    };
    use x11rb::wrapper::ConnectionExt as _;
    let _ = d.conn.change_property32(
        x11rb::protocol::xproto::PropMode::REPLACE,
        window,
        property,
        AtomEnum::CARDINAL,
        &[1],
    );
    let _ = d.conn.flush();
}

/// Whether our window is on screen or on the task bar. Hiding is not instant
/// under a compositor, and eframe maps the window once on its own after the
/// first frame, even when it was created hidden (KWin may then minimise it);
/// both are caught by asking the X server.
pub fn own_window_is_visible() -> bool {
    let window = OWN_WINDOW.load(std::sync::atomic::Ordering::Relaxed);
    if window == 0 {
        return false;
    }
    let Some(d) = display() else {
        return false;
    };
    let mapped = d
        .conn
        .get_window_attributes(window)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|a| a.map_state == x11rb::protocol::xproto::MapState::VIEWABLE);
    // A minimised window is unmapped but still has a task bar entry. ICCCM
    // `WM_STATE` tells it apart from a withdrawn one: 3 is iconic.
    mapped
        || atom(d, "WM_STATE")
            .and_then(|state| cardinals(d, window, state))
            .is_some_and(|values| values.first() == Some(&3))
}

/// Where the mouse is right now, in physical screen pixels.
pub fn cursor_position() -> (i32, i32) {
    let Some(d) = display() else {
        return (0, 0);
    };
    match d
        .conn
        .query_pointer(d.root)
        .ok()
        .and_then(|c| c.reply().ok())
    {
        Some(p) => (p.root_x as i32, p.root_y as i32),
        None => (0, 0),
    }
}

/// Read a rectangle of the root window.
///
/// The read is split into horizontal strips. A full 4K desktop in one GetImage
/// reply is around 30 MB, which some X servers refuse outright.
pub fn capture_rect(r: Rect) -> Result<Image, String> {
    if r.is_empty() {
        return Err("empty capture rectangle".into());
    }
    let d = display().ok_or("no X11 display; Visura needs X11 or XWayland")?;

    const STRIP: i32 = 128;
    let mut rgba = Vec::with_capacity((r.w as usize) * (r.h as usize) * 4);

    let mut y = 0;
    while y < r.h {
        let rows = STRIP.min(r.h - y);
        let cookie = get_image(
            &d.conn,
            ImageFormat::Z_PIXMAP,
            d.root,
            r.x as i16,
            (r.y + y) as i16,
            r.w as u16,
            rows as u16,
            !0,
        )
        .map_err(|e| format!("GetImage failed: {e}"))?;
        let reply = cookie
            .reply()
            .map_err(|e| format!("GetImage failed: {e}"))?;

        // 24 and 32 bit TrueColor visuals both hand back four bytes per pixel
        // in BGRX order on little endian machines, which is every machine that
        // matters here.
        if reply.depth != 24 && reply.depth != 32 {
            return Err(format!("unsupported colour depth {}", reply.depth));
        }
        for px in reply.data.as_chunks::<4>().0 {
            rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
        }
        y += rows;
    }

    Ok(Image {
        width: r.w as u32,
        height: r.h as u32,
        rgba,
    })
}

/// The whole desktop, as one image plus the rectangle it covers.
///
/// X11 first. Under Wayland that fails and the desktop helper takes over; the
/// size then comes from the image the helper produced, because the X server
/// does not know the real layout in that case.
pub fn capture_screen() -> Result<(Image, Rect), String> {
    let screen = virtual_screen();
    let x11_error = if screen.is_empty() {
        "no X11 screen".to_string()
    } else {
        match capture_rect(screen) {
            Ok(image) => {
                if let Ok(mut frame) = HELPER_FRAME.lock() {
                    *frame = None;
                }
                return Ok((image, screen));
            }
            Err(e) => e,
        }
    };

    match capture_via_helper() {
        Ok(image) => {
            // The frame is placed in the X server's coordinates, because that
            // is where the pointer and the overlay window live. With display
            // scaling the frame has more pixels than that; the overlay and
            // the cropping scale between the two.
            let rect = if screen.is_empty() {
                Rect::new(0, 0, image.width as i32, image.height as i32)
            } else {
                screen
            };
            if let Ok(mut frame) = HELPER_FRAME.lock() {
                *frame = Some(rect);
            }
            Ok((image, rect))
        }
        Err(helper_error) => Err(format!(
            "the screen could not be read.\nX11: {x11_error}\n{helper_error}"
        )),
    }
}

/// The desktop rectangle of the last frame that came from a screenshot helper
/// rather than from X11, which means a Wayland session. `None` after an X11
/// capture.
static HELPER_FRAME: Mutex<Option<Rect>> = Mutex::new(None);

/// A Wayland session. Visura itself always runs through XWayland there.
pub fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v == "wayland")
}

/// Which desktop this is, from `XDG_CURRENT_DESKTOP`, in lower case.
fn desktop() -> String {
    std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// How long a screenshot helper may take before it is given up on. Without a
/// limit a helper waiting for something that never comes would hang Visura.
const HELPER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Run a helper that writes an image to `target`. `None` when the program is
/// not installed, otherwise whether it finished in time and successfully.
fn run_helper(program: &str, args: &[&str]) -> Option<Result<(), String>> {
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + HELPER_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Some(Ok(())),
            Ok(Some(status)) => return Some(Err(format!("{program} failed ({status})"))),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Some(Err(format!("{program} did not finish in time")));
            }
        }
    }
}

fn read_image(path: &Path, program: &str) -> Result<Image, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{program} wrote no image: {e}"))?;
    let _ = std::fs::remove_file(path);
    let decoded = image::load_from_memory(&bytes)
        .map_err(|e| format!("{program} produced an unreadable image: {e}"))?
        .to_rgba8();
    let (width, height) = (decoded.width(), decoded.height());
    Ok(Image {
        width,
        height,
        rgba: decoded.into_raw(),
    })
}

/// Whether the overlay should ask to be full screen rather than only for the
/// size of the desktop. With one monitor this also covers panels, which a
/// window manager would otherwise keep a normal window off.
pub fn overlay_fullscreen() -> bool {
    let Some(d) = display() else {
        return false;
    };
    d.conn
        .randr_get_monitors(d.root, true)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|reply| reply.monitors.len() == 1)
}

/// The window in front as an image of its own, straight from the desktop,
/// where that is the only way to know which window it is, together with what
/// the compositor says about that window. KWin hands the pixels over itself;
/// GNOME does not tell other programs where its windows are, so its
/// screenshot tool takes the picture.
pub fn capture_active_window() -> Option<Result<(Image, Option<WindowInfo>), String>> {
    if !is_wayland() {
        return None;
    }
    let desktop = desktop();
    let target = std::env::temp_dir().join(format!("visura-window-{}.png", std::process::id()));
    let path = target.to_string_lossy().into_owned();
    let (program, args): (&str, Vec<&str>) = if desktop.contains("kde") {
        // Asked first: taking the picture must not change the answer.
        let window = wayland::focused(virtual_screen());
        if let Ok(image) = kwin::capture_active_window() {
            return Some(Ok((image, window)));
        }
        ("spectacle", vec!["-b", "-n", "-a", "-o", &path])
    } else if desktop.contains("gnome") {
        ("gnome-screenshot", vec!["-w", "-f", &path])
    } else {
        return None;
    };
    let _ = std::fs::remove_file(&target);
    match run_helper(program, &args)? {
        Ok(()) => Some(read_image(&target, program).map(|image| (image, None))),
        Err(e) => Some(Err(e)),
    }
}

/// Ask whatever screenshot helper the desktop ships for a full screen PNG.
///
/// Every Wayland compositor keeps screen contents to itself, and the portal
/// that exists for this opens the compositor's own region picker, which would
/// replace the overlay rather than feed it. These helpers hand back a plain
/// image instead, which is exactly what is needed.
fn capture_via_helper() -> Result<Image, String> {
    // On KDE the compositor hands the frame over directly, which is what
    // makes the overlay appear without a noticeable pause.
    let kwin_error = if desktop().contains("kde") {
        match kwin::capture_workspace() {
            Ok(image) => return Ok(image),
            Err(e) => Some(e),
        }
    } else {
        None
    };

    let target = std::env::temp_dir().join(format!("visura-frame-{}.png", std::process::id()));
    let path = target.to_string_lossy().into_owned();

    let wlroots: [(&str, Vec<&str>); 2] = [
        // Sway, Hyprland, river, niri, Wayfire
        ("grim", vec![&path]),
        ("wayshot", vec!["-f", &path]),
    ];
    let kde = ("spectacle", vec!["-b", "-n", "-f", "-o", path.as_str()]);
    let gnome = ("gnome-screenshot", vec!["-f", path.as_str()]);
    // The desktop's own tool first: trying grim on KDE only costs time, and
    // a tool meant for another desktop may do something unexpected.
    let desktop = desktop();
    let mut candidates: Vec<(&str, Vec<&str>)> = Vec::new();
    if desktop.contains("kde") {
        candidates.push(kde.clone());
    } else if desktop.contains("gnome") {
        candidates.push(gnome.clone());
    }
    candidates.extend(wlroots);
    candidates.push(kde);
    candidates.push(gnome);
    // X11, in case the connection failed for some other reason
    candidates.push(("scrot", vec!["-o", path.as_str()]));

    let mut failures: Vec<String> = kwin_error.into_iter().collect();
    let mut seen = Vec::new();
    for (program, args) in candidates {
        if seen.contains(&program) {
            continue;
        }
        seen.push(program);
        let _ = std::fs::remove_file(&target);
        match run_helper(program, &args) {
            None => continue, // not installed
            Some(Ok(())) => match read_image(&target, program) {
                Ok(image) => return Ok(image),
                Err(e) => failures.push(e),
            },
            Some(Err(e)) => failures.push(e),
        }
    }

    if failures.is_empty() {
        Err("no screenshot helper found. Install spectacle (KDE), gnome-screenshot (GNOME) or grim (Sway, Hyprland and other wlroots desktops)".into())
    } else {
        Err(failures.join("; "))
    }
}

// --------------------------------------------------------------- windows ----

fn atom(d: &Display, name: &str) -> Option<u32> {
    d.conn
        .intern_atom(false, name.as_bytes())
        .ok()?
        .reply()
        .ok()
        .map(|r| r.atom)
}

fn text_property(d: &Display, window: Window, property: u32) -> Option<String> {
    let reply = get_property(&d.conn, false, window, property, AtomEnum::ANY, 0, 1024)
        .ok()?
        .reply()
        .ok()?;
    if reply.value.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&reply.value).into_owned())
}

fn cardinals(d: &Display, window: Window, property: u32) -> Option<Vec<u32>> {
    let reply = get_property(&d.conn, false, window, property, AtomEnum::ANY, 0, 64)
        .ok()?
        .reply()
        .ok()?;
    Some(reply.value32()?.collect())
}

/// Top level windows, front most first.
///
/// `_NET_CLIENT_LIST_STACKING` is the window manager's own stacking order,
/// bottom to top, so it is reversed here. Without a compliant window manager
/// the list comes back empty and the overlay simply shows no highlight.
pub fn windows_in_z_order() -> Vec<WindowInfo> {
    // On Wayland the X server only knows the XWayland windows, and not where
    // they really are; the compositor is asked instead where it answers.
    let helper_frame = HELPER_FRAME.lock().ok().and_then(|frame| *frame);
    if let Some(area) = helper_frame {
        return wayland::windows(area);
    }
    let Some(d) = display() else {
        return Vec::new();
    };
    let Some(stacking) = atom(d, "_NET_CLIENT_LIST_STACKING") else {
        return Vec::new();
    };
    let Some(list) = cardinals(d, d.root, stacking) else {
        return Vec::new();
    };

    let net_name = atom(d, "_NET_WM_NAME");
    let frame_extents = atom(d, "_NET_FRAME_EXTENTS");
    let net_pid = atom(d, "_NET_WM_PID");
    let screen = virtual_screen();

    let mut windows = Vec::new();
    for &window in list.iter().rev() {
        if let Some(info) = describe_window(d, window, net_name, frame_extents, net_pid, &screen) {
            windows.push(info);
        }
    }
    windows
}

fn describe_window(
    d: &Display,
    window: Window,
    net_name: Option<u32>,
    frame_extents: Option<u32>,
    net_pid: Option<u32>,
    screen: &Rect,
) -> Option<WindowInfo> {
    let geometry = get_geometry(&d.conn, window).ok()?.reply().ok()?;
    let origin = translate_coordinates(&d.conn, window, d.root, 0, 0)
        .ok()?
        .reply()
        .ok()?;

    // Reparenting window managers put the decoration outside the client area.
    // _NET_FRAME_EXTENTS gives left, right, top, bottom of that decoration.
    let extents = frame_extents
        .and_then(|a| cardinals(d, window, a))
        .filter(|v| v.len() >= 4)
        .unwrap_or_else(|| vec![0, 0, 0, 0]);

    let rect = Rect::new(
        origin.dst_x as i32 - extents[0] as i32,
        origin.dst_y as i32 - extents[2] as i32,
        geometry.width as i32 + extents[0] as i32 + extents[1] as i32,
        geometry.height as i32 + extents[2] as i32 + extents[3] as i32,
    )
    .intersect(screen);
    if rect.w < 8 || rect.h < 8 {
        return None;
    }

    let title = net_name
        .and_then(|a| text_property(d, window, a))
        .or_else(|| text_property(d, window, AtomEnum::WM_NAME.into()))
        .unwrap_or_default();
    if title.is_empty() {
        return None;
    }

    let pid = net_pid
        .and_then(|a| cardinals(d, window, a))
        .and_then(|v| v.first().copied());
    // Visura's own window is the overlay, or in the way; never a target.
    if pid == Some(std::process::id()) {
        return None;
    }
    let app = pid
        .and_then(|pid| std::fs::read_to_string(format!("/proc/{pid}/comm")).ok())
        .map(|s| s.trim().to_string())
        .or_else(|| {
            // WM_CLASS is two null separated strings; the second is the class.
            text_property(d, window, AtomEnum::WM_CLASS.into())
                .and_then(|s| s.split(char::from(0)).nth(1).map(str::to_string))
        })
        .unwrap_or_default();

    // X11 child windows are mostly the toolkit's own business and say little
    // about what is on screen, so no panes are offered here.
    Some(WindowInfo {
        rect,
        title,
        app,
        areas: Vec::new(),
    })
}

pub fn foreground_window() -> Option<WindowInfo> {
    // On Wayland the X server only knows about XWayland windows; the
    // compositor knows which window really has the keyboard.
    if is_wayland() {
        let area = virtual_screen();
        if let Some(window) = wayland::focused(area) {
            return Some(window);
        }
    }
    let d = display()?;
    let active = atom(d, "_NET_ACTIVE_WINDOW")?;
    let window = cardinals(d, d.root, active)?.first().copied()?;
    describe_window(
        d,
        window,
        atom(d, "_NET_WM_NAME"),
        atom(d, "_NET_FRAME_EXTENTS"),
        atom(d, "_NET_WM_PID"),
        &virtual_screen(),
    )
}

// ------------------------------------------------------------------ time ----

fn to_local(epoch_secs: i64, millis: u32) -> LocalTime {
    unsafe {
        let t = epoch_secs as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return LocalTime {
                year: 1970,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
                millis: 0,
            };
        }
        LocalTime {
            year: tm.tm_year + 1900,
            month: tm.tm_mon as u32 + 1,
            day: tm.tm_mday as u32,
            hour: tm.tm_hour as u32,
            minute: tm.tm_min as u32,
            second: tm.tm_sec as u32,
            millis,
        }
    }
}

pub fn local_now() -> LocalTime {
    local_from_system_time(SystemTime::now())
}

pub fn local_from_system_time(t: SystemTime) -> LocalTime {
    let d = t.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    to_local(d.as_secs() as i64, d.subsec_millis())
}

// ------------------------------------------------------------ drag source ----

/// Drag files out to another program over XDND; see `xdnd`.
///
/// Where that cannot start, for example on a Wayland session without
/// XWayland, the paths go to the clipboard instead and the caller says so.
pub fn start_file_drag(paths: &[PathBuf]) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt as _;
    if paths.is_empty() {
        return Err("nothing to drag".into());
    }
    let uris: Vec<String> = paths
        .iter()
        .map(|p| super::file_uri(p.as_os_str().as_bytes()))
        .collect();
    let plain: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();

    let drag_error = match xdnd::prepare(&uris, &plain).and_then(xdnd::start) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    let mut clipboard = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    clipboard
        .set_text(uris.join("\n"))
        .map_err(|e| e.to_string())?;
    Err(format!(
        "dragging out did not work ({drag_error}); the file path was copied instead"
    ))
}

// ----------------------------------------------------------------- shell ----

fn run(program: &str, args: &[&str]) -> Option<std::process::Output> {
    std::process::Command::new(program).args(args).output().ok()
}

pub fn reveal_in_file_manager(path: &Path) {
    // The freedesktop interface for "show this file" is a D-Bus call that not
    // every file manager implements, so the folder is opened instead.
    if let Some(parent) = path.parent() {
        let _ = std::process::Command::new("xdg-open").arg(parent).spawn();
    }
}

pub fn open_path(path: &Path) {
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}

/// Move files into the freedesktop trash so the history delete stays undoable.
pub fn move_to_trash(paths: &[PathBuf]) -> Result<(), String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is not set")?;
    let trash = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"))
        .join("Trash");
    let files = trash.join("files");
    let info = trash.join("info");
    std::fs::create_dir_all(&files).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&info).map_err(|e| e.to_string())?;

    for path in paths {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or("path has no file name")?;

        // Never overwrite something already in the trash.
        let mut target = files.join(&name);
        let mut suffix = 1;
        while target.exists() {
            target = files.join(format!("{suffix}_{name}"));
            suffix += 1;
        }
        let stamp = local_now();
        let record = format!(
            "[Trash Info]\nPath={}\nDeletionDate={:04}-{:02}-{:02}T{:02}:{:02}:{:02}\n",
            path.display(),
            stamp.year,
            stamp.month,
            stamp.day,
            stamp.hour,
            stamp.minute,
            stamp.second
        );
        let info_name = target.file_name().unwrap().to_string_lossy().into_owned();
        std::fs::write(info.join(format!("{info_name}.trashinfo")), record)
            .map_err(|e| e.to_string())?;
        std::fs::rename(path, &target).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn pick_folder(start: &Path) -> Option<PathBuf> {
    let start = start.to_string_lossy().into_owned();
    let candidates: [(&str, Vec<&str>); 2] = [
        (
            "zenity",
            vec!["--file-selection", "--directory", "--filename", &start],
        ),
        ("kdialog", vec!["--getexistingdirectory", &start]),
    ];
    for (program, args) in candidates {
        if let Some(output) = run(program, &args)
            && output.status.success()
        {
            let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !path.is_empty() {
                return Some(PathBuf::from(path));
            }
        }
    }
    None
}

fn xdg_user_dir(key: &str, fallback: &str) -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    if let Some(dir) = std::env::var_os(key) {
        return PathBuf::from(dir);
    }
    // user-dirs.dirs is the file xdg-user-dirs writes; parsing it beats
    // guessing for localised folder names.
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    if let Ok(text) = std::fs::read_to_string(config.join("user-dirs.dirs")) {
        for line in text.lines() {
            if let Some(value) = line.strip_prefix(&format!("{key}=")) {
                let value = value.trim().trim_matches('"');
                if let Some(rest) = value.strip_prefix("$HOME/") {
                    return home.join(rest);
                }
                return PathBuf::from(value);
            }
        }
    }
    home.join(fallback)
}

pub fn pictures_dir() -> PathBuf {
    xdg_user_dir("XDG_PICTURES_DIR", "Pictures")
}

pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".config")
        })
        .join(APP_ID)
}

pub fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".cache")
        })
        .join(APP_ID)
}

// ---------------------------------------------------------------- memory ----

/// Keep whole frames out of the heap.
///
/// A desktop frame is tens of megabytes. glibc serves blocks that large with
/// `mmap` and returns them on `free`, but it also raises the limit for that
/// each time such a block is freed, up to 32 MB. After the first shot the
/// frames come out of the heap instead, where freed memory mostly stays with
/// the process: a hidden Visura grew by some 200 MB over a few shots. A fixed
/// limit switches the adjustment off.
pub fn tune_memory() {
    #[cfg(target_env = "gnu")]
    // SAFETY: mallopt only changes a tuning value of the allocator.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 1 << 20);
    }
}

/// Hand freed heap memory back to the system. Worth it after a capture, when
/// the encoders have let go of their many smaller buffers.
pub fn release_memory() {
    #[cfg(target_env = "gnu")]
    // SAFETY: malloc_trim has no preconditions.
    unsafe {
        libc::malloc_trim(0);
    }
}

// ------------------------------------------------------------- autostart ----

pub fn set_autostart(enabled: bool) -> Result<(), String> {
    let dir = config_dir()
        .parent()
        .map(|p| p.join("autostart"))
        .ok_or("no config directory")?;
    let file = dir.join(format!("{APP_ID}.desktop"));
    if !enabled {
        let _ = std::fs::remove_file(&file);
        return Ok(());
    }
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName={APP_NAME}\nExec={} --background\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
        desktop_exec_quote(&exe.to_string_lossy())
    );
    std::fs::write(&file, entry).map_err(|e| e.to_string())
}

/// Quote a program path for the `Exec` key of a desktop entry, so a path with
/// spaces still starts the program.
fn desktop_exec_quote(path: &str) -> String {
    let mut quoted = String::from("\"");
    for c in path.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    // A literal percent sign must be doubled in the Exec key.
    quoted.replace('%', "%%")
}

// --------------------------------------------------------------- install ----

/// Where `--install` puts things: all inside the home directory, in the
/// places the desktop looks at by itself.
struct InstallPaths {
    binary: PathBuf,
    desktop_entry: PathBuf,
    icon: PathBuf,
}

fn install_paths() -> Result<InstallPaths, String> {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or("HOME is not set")?;
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    Ok(InstallPaths {
        binary: home.join(".local/bin").join(APP_ID),
        desktop_entry: data.join(format!("applications/{APP_ID}.desktop")),
        icon: data.join(format!("icons/hicolor/256x256/apps/{APP_ID}.png")),
    })
}

/// The menu entry. Its actions are what a desktop offers for keyboard
/// shortcuts, and the restricted interface is what lets KWin hand Visura the
/// screen without asking.
fn desktop_entry(binary: &str) -> String {
    let exec = desktop_exec_quote(binary);
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name={APP_NAME}\n\
         Comment=Take screenshots\n\
         Exec={exec}\n\
         Icon={APP_ID}\n\
         Terminal=false\n\
         Categories=Utility;\n\
         StartupWMClass=visura\n\
         X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2\n\
         Actions=region;window;screen;\n\
         \n\
         [Desktop Action region]\n\
         Name=Capture region\n\
         Exec={exec} --shot region\n\
         \n\
         [Desktop Action window]\n\
         Name=Capture window\n\
         Exec={exec} --shot window\n\
         \n\
         [Desktop Action screen]\n\
         Name=Capture screen\n\
         Exec={exec} --shot screen\n"
    )
}

fn write_with_parents(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("{} could not be created: {e}", parent.display()))?;
    }
    std::fs::write(path, bytes).map_err(|e| format!("{} could not be written: {e}", path.display()))
}

/// Copy this program to `~/.local/bin` and give it a menu entry and an icon.
/// Returns what was done, for the terminal.
pub fn install() -> Result<String, String> {
    use std::os::unix::fs::PermissionsExt as _;

    let paths = install_paths()?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let same = std::fs::canonicalize(&exe).ok() == std::fs::canonicalize(&paths.binary).ok();
    if !same {
        // Written next to the target and renamed over it: a running Visura
        // keeps its old file, and nothing ever sees half a program.
        let staged = paths.binary.with_extension("new");
        let bytes =
            std::fs::read(&exe).map_err(|e| format!("{} is unreadable: {e}", exe.display()))?;
        write_with_parents(&staged, &bytes)?;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
            .and_then(|()| std::fs::rename(&staged, &paths.binary))
            .map_err(|e| format!("{} could not be written: {e}", paths.binary.display()))?;
    }
    write_with_parents(&paths.icon, include_bytes!("../../assets/icon.png"))?;
    write_with_parents(
        &paths.desktop_entry,
        desktop_entry(&paths.binary.to_string_lossy()).as_bytes(),
    )?;
    Ok(format!(
        "Installed:\n  {}\n  {}\n  {}",
        paths.binary.display(),
        paths.desktop_entry.display(),
        paths.icon.display()
    ))
}

/// Remove what `install` and the autostart setting created. Settings and
/// screenshots stay.
pub fn uninstall() -> Result<String, String> {
    let paths = install_paths()?;
    let _ = set_autostart(false);
    // Before the menu entry goes: the portal wants it to know who is asking.
    portal::forget_shortcuts();
    let mut removed = Vec::new();
    for path in [&paths.desktop_entry, &paths.icon, &paths.binary] {
        match std::fs::remove_file(path) {
            Ok(()) => removed.push(format!("  {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{} could not be removed: {e}", path.display())),
        }
    }
    if removed.is_empty() {
        Ok("Nothing to remove.".into())
    } else {
        Ok(format!("Removed:\n{}", removed.join("\n")))
    }
}

// -------------------------------------------------------- single instance ----

/// The per-user runtime directory, or the temporary directory with the user
/// id in the name. A bare `/tmp/visura.sock` would be shared by every user of
/// the machine: one could take shots in another's session, or keep the other
/// from starting at all.
fn socket_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir).join(format!("{APP_ID}.sock")),
        None => {
            // SAFETY: getuid cannot fail and has no preconditions.
            let uid = unsafe { libc::getuid() };
            std::env::temp_dir().join(format!("{APP_ID}-{uid}.sock"))
        }
    }
}

/// Only the owner may talk to the socket.
fn restrict_socket(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

pub struct InstanceGuard(UnixListener);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(socket_path());
    }
}

/// Returns `None` when another copy already runs; that copy is handed the
/// request instead.
pub fn acquire_single_instance(request: Request) -> Option<InstanceGuard> {
    let path = socket_path();
    match UnixListener::bind(&path) {
        Ok(listener) => {
            restrict_socket(&path);
            Some(InstanceGuard(listener))
        }
        Err(_) => {
            // Either a live instance or a socket left behind by a crash.
            match UnixStream::connect(&path) {
                Ok(mut stream) => {
                    let _ = stream.write_all(request.name().as_bytes());
                    None
                }
                Err(_) => {
                    let _ = std::fs::remove_file(&path);
                    let listener = UnixListener::bind(&path).ok()?;
                    restrict_socket(&path);
                    Some(InstanceGuard(listener))
                }
            }
        }
    }
}

/// Call `on_request` whenever another copy of the program is started and
/// hands this one a request. The guard is kept alive by the thread.
pub fn spawn_request_listener(guard: InstanceGuard, on_request: impl Fn(Request) + Send + 'static) {
    std::thread::Builder::new()
        .name("visura-instance".into())
        .spawn(move || {
            let guard = guard;
            for stream in guard.0.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                // The sender writes one word and closes. Anything unreadable
                // is taken as the oldest request there is: show the window.
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(1)));
                let mut text = String::new();
                let _ = (&mut stream).take(64).read_to_string(&mut text);
                on_request(Request::parse(&text).unwrap_or(Request::Show));
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a running desktop session:
    /// `cargo test -- --ignored live_desktop --nocapture`
    #[test]
    #[ignore]
    fn live_desktop_frame_and_windows() {
        let start = std::time::Instant::now();
        let (image, rect) = capture_screen().expect("no screen capture");
        println!(
            "frame {}×{} for {rect:?} after {:?}",
            image.width,
            image.height,
            start.elapsed()
        );
        let start = std::time::Instant::now();
        let windows = windows_in_z_order();
        println!("{} windows after {:?}", windows.len(), start.elapsed());
        for window in &windows {
            println!("  {:?} {:?} {:?}", window.rect, window.app, window.title);
        }
        println!("front: {:?}", foreground_window().map(|w| w.title));
    }

    #[test]
    fn the_menu_entry_offers_the_three_captures() {
        let entry = desktop_entry("/home/a b/.local/bin/visura");
        assert!(entry.starts_with("[Desktop Entry]\nType=Application\nName=Visura-dev\n"));
        assert!(entry.contains("\nIcon=visura-dev\n"));
        assert!(entry.contains("\nExec=\"/home/a b/.local/bin/visura\"\n"));
        assert!(entry.contains("\nActions=region;window;screen;\n"));
        for mode in ["region", "window", "screen"] {
            assert!(entry.contains(&format!("\n[Desktop Action {mode}]\n")));
            assert!(entry.contains(&format!(
                "\nExec=\"/home/a b/.local/bin/visura\" --shot {mode}\n"
            )));
        }
        // No indentation may survive from the source: keys start the line.
        assert!(entry.lines().all(|line| !line.starts_with(' ')));
    }

    #[test]
    fn desktop_entries_quote_awkward_paths() {
        assert_eq!(desktop_exec_quote("/opt/visura"), "\"/opt/visura\"");
        assert_eq!(
            desktop_exec_quote("/home/a b/50% \"x\"/visura"),
            "\"/home/a b/50%% \\\"x\\\"/visura\""
        );
    }
}

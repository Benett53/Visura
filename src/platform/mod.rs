//! Everything that differs between Windows and Linux lives behind this module.
//!
//! The rest of the program only sees plain data: rectangles, RGBA buffers and
//! a list of windows sorted front to back. Adding a third platform means
//! adding a file here and nothing else.

use std::path::PathBuf;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::*;

#[cfg(all(unix, not(target_os = "macos")))]
mod linux;
#[cfg(all(unix, not(target_os = "macos")))]
pub use self::linux::*;

/// Debug and test builds go by their own names. Configuration, cache, the
/// single-instance slot, autostart, the menu entry and with it the desktop's
/// shortcuts are all derived from these, so such a build never changes
/// anything belonging to the installed copy.
pub const DEV_BUILD: bool = cfg!(any(debug_assertions, test));
/// Name of files, sockets and desktop ids.
#[cfg_attr(windows, allow(dead_code))]
pub const APP_ID: &str = if DEV_BUILD { "visura-dev" } else { "visura" };
/// Name the user sees, also of folders and registry values.
pub const APP_NAME: &str = if DEV_BUILD { "Visura-dev" } else { "Visura" };

/// A rectangle in physical screen pixels. The origin is the top left of the
/// virtual desktop, which can be negative on multi monitor setups.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    /// Build a rectangle from two corners in any order.
    pub fn from_corners(a: (i32, i32), b: (i32, i32)) -> Self {
        let x = a.0.min(b.0);
        let y = a.1.min(b.1);
        Self {
            x,
            y,
            w: (a.0 - b.0).abs(),
            h: (a.1 - b.1).abs(),
        }
    }

    pub fn right(&self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.right() && y < self.bottom()
    }

    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    /// Clip to `other`, returning an empty rectangle when they do not overlap.
    pub fn intersect(&self, other: &Rect) -> Rect {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let r = self.right().min(other.right());
        let b = self.bottom().min(other.bottom());
        Rect {
            x,
            y,
            w: (r - x).max(0),
            h: (b - y).max(0),
        }
    }
}

/// An RGBA8 image, row major, no padding.
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Image {
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        if x >= self.width || y >= self.height {
            return [0, 0, 0, 255];
        }
        let i = ((y * self.width + x) * 4) as usize;
        [
            self.rgba[i],
            self.rgba[i + 1],
            self.rgba[i + 2],
            self.rgba[i + 3],
        ]
    }

    /// Copy a sub rectangle out of the image. The rectangle is in image
    /// coordinates and is clipped to the image bounds.
    pub fn crop(&self, r: Rect) -> Image {
        let r = r.intersect(&Rect::new(0, 0, self.width as i32, self.height as i32));
        let mut rgba = Vec::with_capacity((r.w * r.h * 4).max(0) as usize);
        for row in 0..r.h {
            let start = (((r.y + row) as u32 * self.width + r.x as u32) * 4) as usize;
            rgba.extend_from_slice(&self.rgba[start..start + (r.w as usize) * 4]);
        }
        Image {
            width: r.w.max(0) as u32,
            height: r.h.max(0) as u32,
            rgba,
        }
    }
}

/// A top level window as the overlay sees it.
#[derive(Clone, Debug)]
pub struct WindowInfo {
    /// Visible bounds, shadows already removed on Windows.
    pub rect: Rect,
    pub title: String,
    /// Executable name without extension, used for the `%app` token.
    pub app: String,
    /// Panes inside the window that are worth capturing on their own, such as
    /// the page area of a browser without its tabs and address bar. Empty
    /// where the platform cannot tell.
    pub areas: Vec<Rect>,
}

impl WindowInfo {
    /// What a click at this point should take: the smallest pane that
    /// contains it, or the whole window when the point is on the frame, the
    /// title bar or anywhere else outside a pane.
    pub fn target_at(&self, x: i32, y: i32, use_areas: bool) -> Rect {
        if use_areas {
            self.areas
                .iter()
                .filter(|area| area.contains(x, y))
                .min_by_key(|area| area.w as i64 * area.h as i64)
                .copied()
                .unwrap_or(self.rect)
        } else {
            self.rect
        }
    }
}

/// Wall clock time in the machine's own time zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub millis: u32,
}

impl LocalTime {
    /// Days since the epoch, used to group the history by day.
    pub fn day_number(&self) -> i64 {
        // Howard Hinnant's days_from_civil.
        let y = if self.month <= 2 {
            self.year - 1
        } else {
            self.year
        } as i64;
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let m = self.month as i64;
        let d = self.day as i64;
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }
}

/// A `file://` URI for an absolute path given as raw bytes. Everything but
/// unreserved characters and the slashes is percent encoded, which is what
/// file managers expect in a `text/uri-list`.
#[cfg_attr(windows, allow(dead_code))]
pub fn file_uri(path: &[u8]) -> String {
    let mut uri = String::from("file://");
    for &byte in path {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// What a second copy of the program asks the running one to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Show,
    Region,
    Window,
    Screen,
}

impl Request {
    pub const ALL: [Request; 4] = [
        Request::Show,
        Request::Region,
        Request::Window,
        Request::Screen,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Request::Show => "show",
            Request::Region => "region",
            Request::Window => "window",
            Request::Screen => "screen",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.name() == text.trim())
    }
}

/// A global shortcut the desktop is asked to hold for us.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(windows, allow(dead_code))]
pub struct DesktopShortcut {
    /// Stays the same between runs; the desktop files the key under it.
    pub id: &'static str,
    pub description: &'static str,
    /// The keys from our settings, only a proposal to the desktop.
    pub keys: String,
}

/// What the desktop says about the shortcuts it holds.
#[derive(Clone, Debug, Default)]
pub struct DesktopShortcutState {
    /// The desktop holds the shortcuts and our own key grab is not needed.
    pub active: bool,
    /// The desktop can open its own dialog for them.
    pub can_configure: bool,
    /// The key each id is really bound to, in the desktop's words; empty when
    /// it has none.
    pub triggers: Vec<(String, String)>,
    pub problem: Option<String>,
}

impl DesktopShortcutState {
    /// The key behind `id`, when the desktop has given it one.
    pub fn trigger(&self, id: &str) -> Option<&str> {
        self.triggers
            .iter()
            .find(|(bound, trigger)| bound == id && !trigger.is_empty())
            .map(|(_, trigger)| trigger.as_str())
    }
}

/// Fall back to a sensible picture folder when the configuration is empty.
pub fn default_screenshot_dir() -> PathBuf {
    pictures_dir().join(APP_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uris_escape_what_needs_escaping() {
        assert_eq!(file_uri(b"/home/a/shot.png"), "file:///home/a/shot.png");
        assert_eq!(
            file_uri("/tmp/my shot #1 ä.png".as_bytes()),
            "file:///tmp/my%20shot%20%231%20%C3%A4.png"
        );
    }

    #[test]
    fn requests_survive_the_trip_as_text() {
        for request in Request::ALL {
            assert_eq!(Request::parse(request.name()), Some(request));
        }
        assert_eq!(
            Request::parse(
                "region
"
            ),
            Some(Request::Region)
        );
        assert_eq!(Request::parse("everything"), None);
    }

    fn browser() -> WindowInfo {
        WindowInfo {
            rect: Rect::new(0, 0, 1600, 1000),
            title: "Example - Browser".into(),
            app: "browser".into(),
            // The page, and a sidebar inside it.
            areas: vec![Rect::new(0, 120, 1600, 880), Rect::new(0, 120, 300, 880)],
        }
    }

    #[test]
    fn a_point_on_the_page_takes_the_page() {
        assert_eq!(
            browser().target_at(900, 500, true),
            Rect::new(0, 120, 1600, 880)
        );
    }

    #[test]
    fn the_smallest_pane_wins_where_panes_overlap() {
        assert_eq!(
            browser().target_at(100, 500, true),
            Rect::new(0, 120, 300, 880)
        );
    }

    #[test]
    fn the_title_bar_takes_the_whole_window() {
        assert_eq!(
            browser().target_at(900, 40, true),
            Rect::new(0, 0, 1600, 1000)
        );
    }

    #[test]
    fn with_panes_switched_off_it_is_always_the_window() {
        assert_eq!(
            browser().target_at(900, 500, false),
            Rect::new(0, 0, 1600, 1000)
        );
    }
}

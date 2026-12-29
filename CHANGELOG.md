# Changelog

## 0.6.1

- Restore the window size after a region capture on KDE Plasma and on background startup.
- Check file ages again before moving old screenshots to the recycle bin.
- Skip symbolic links when removing empty folders.
- Refresh thumbnails when images change at the same path.

- Debug and test builds use their own names (`visura-dev`) for configuration, cache, screenshot folder, running-instance slot, autostart, menu entry and desktop shortcuts, and do not update themselves. Release builds are unchanged.

## 0.6.0

New:

- Wayland: global shortcuts work everywhere where the desktop has the shortcut
  portal, such as KDE Plasma. The keys come from the settings; the desktop may
  ask to confirm them.
- Editor: an eyedropper (`I`) takes a colour from the image.
- Editor: easier navigation in a zoomed image, with an overview in the corner,
  panning with the right mouse button, the arrow keys or `Shift` + wheel, and
  zoom buttons in the status bar. The image can no longer be moved out of
  sight.

## 0.5.3

Fixed:

- KDE Plasma (Wayland): the window moved a little further after every
  capture. Its position is now read from and restored through KWin.
- KDE Plasma (Wayland): the region overlay could still open behind other
  windows. It is now activated through KWin.

## 0.5.2

Fixed:

- Linux: the window moved a little after every capture. Its position is now
  checked after the capture and corrected.

## 0.5.1

Fixed:

- KDE Plasma (Wayland): the region overlay could open behind other windows
  when started from a shortcut. It is now brought to the front through KWin.
- Linux: the updater downloaded into a folder with a fixed name in the shared
  temporary directory. Another local user could prepare that folder and swap
  the file between the checksum check and the installation. The folder is now
  created anew for each update, with an unpredictable name and for this user
  only.

## 0.5.0

Added:

- Linux: tray icon (StatusNotifierItem) with the same menu as on Windows.
  "Closing only hides Visura in the notification area" and "Start without a
  window" are now available on Linux too.
- KDE Plasma (Wayland): the region overlay outlines windows, and a click
  takes the window under the cursor. The positions come from KWin.
- Linux: `visura --install` copies Visura to `~/.local/bin` and adds a menu
  entry with an icon and actions for keyboard shortcuts; `visura --uninstall`
  removes them.

Changed:

- KDE Plasma (Wayland): the active window is read directly from KWin instead
  of through `spectacle`, and the file is named after its program.

Fixed:

- Linux: a Visura running in the background kept the memory of every
  capture, some 200 MB after a few full screen shots. It now returns to about
  where it started.

## 0.4.2

Changed:

- On KDE Plasma (Wayland) the screen is read directly from KWin instead of
  through `spectacle`. The region overlay appears about half a second sooner;
  `spectacle` remains the fallback.

Fixed:

- Linux: `--background`, and a `--shot` that started Visura, showed the main
  window anyway, and the screenshot then contained it.
- Linux: after a region selection, KWin faded the frozen overlay out over the
  live desktop, and the window could briefly show at its normal size before
  it disappeared.
- Linux: window open and close effects animated the region overlay like a
  new application window. It now appears as a utility window, already full
  screen and on top, which those effects leave alone.
- Linux: Visura running in the background could sit minimised on the task
  bar. It is now withdrawn completely.
- Linux: a hidden Visura woke up eight times a second. It now sleeps until a
  shortcut or `visura --shot` arrives.

## 0.4.1

Added:

- Updates from the settings: the current version, "Check for updates" and
  "Download and install". A small dot next to Settings shows when a new
  version is out; there are no pop-ups.
- Automatic check at most once a day, switchable in the settings.
- `visura --update` installs the latest release from a terminal.
- Releases carry `SHA256SUMS` and a minisign signature. An update is installed
  only if both checks pass.

## 0.4.0

Added:

- JPEG XL as a format for saving, written lossless. On a full screen shot it
  is about a third smaller than PNG. The library, the viewer and the editor
  read JPEG XL as well, and the editor can save edits in it.

Fixed:

- WebP files were listed in the library but could not be shown or opened.
- Saving in the editor wrote straight over the original file; a crash or a
  full disk at that moment could leave the screenshot broken. Edits and new
  shots are now written to a temporary file first and then moved into place.
- A program or file name such as "con" or "nul", which Windows reserves, made
  saving fail. Such names now get an underscore.
- The same shortcut set for two actions was reported as taken by another
  program. The message now says which action already uses it.

## 0.3.2

Changed:

- New logo, also shown in the sidebar. Icons are scaled with a sharper filter
  and the small sizes are drawn larger.

Fixed:

- The configuration file is written to a temporary file and then moved into
  place, so a crash or a full disk can no longer leave it empty. A file that
  cannot be read is kept as `config.toml.broken` instead of being replaced by
  the defaults on the next save.
- Images and desktops larger than the graphics driver's texture limit are
  shown scaled down instead of failing. Cropping and saving still use every
  pixel.
- Linux: without `XDG_RUNTIME_DIR` the single instance socket was shared by
  all users of the machine. It now carries the user id and only its owner can
  use it.
- Linux: autostart failed when the program path contained spaces.

## 0.3.1

Fixed:

- Windows: taking a screenshot could turn the screen black for a moment on
  some NVIDIA setups. The selection overlay covered the monitor exactly, which
  the driver took for a full screen game and switched the display mode for. It
  is now one pixel wider than the desktop.

## 0.3.0

Fixed:

- Linux, Wayland: the selection overlay could swallow every click and look like
  a frozen desktop. It waited for the window to cover the screen exactly, which
  never happened with display scaling or when the desktop kept it off a panel.
  It now works with whatever part of the screen it covers, goes full screen on
  a single monitor, and scales between the screenshot's pixels and XWayland's
  coordinates.
- Linux, Wayland: "Capture window" found no window. It now steps aside and asks
  the desktop: `spectacle -a` on KDE, `gnome-screenshot -w` on GNOME, the
  compositor on Sway and Hyprland.
- Linux: a screenshot tool that hangs is stopped after ten seconds instead of
  blocking Visura, and the desktop's own tool is tried first.
- Linux: Visura's own window is no longer offered as a capture target.

Added:

- Icons for every editor tool.
- More settings per tool: opacity, dashed lines, corner radius, arrow head size
  and heads at both ends, drop shadow, monospace text, the colour of black-out
  boxes, and a fixed aspect ratio for cropping.
- Each tool keeps its own settings, and the editor remembers them and the last
  tool between runs (`[editor]` in the configuration).
- The viewer and the editor open in the middle of the primary monitor.
- A note in the settings on Wayland about binding `visura --shot` instead of
  global shortcuts.

## 0.2.0

Added:

- Image viewer. Double-click a shot to open it; zoom with the mouse wheel,
  pan by dragging, arrow keys for the previous and next shot.
- Image editor, opened with `Edit` on a selected shot or from the right-click
  menu: rectangle, ellipse, arrow, line, pen, highlighter, text, step numbers,
  spotlight, blur, pixelate, black box and crop. Colour, width, fill and text
  size are adjustable, every object can be selected, moved, resized and
  restyled afterwards, with undo and redo. The result can be copied, saved
  over the file or saved as a copy. Every tool has a key; `F1` lists them.

Changed:

- Double-click opens the built-in viewer. The default program is still
  available from the right-click menu.

Fixed:

- Long notices wrapped into a narrow column.

## 0.1.3

Changed:

- A click in the overlay takes the whole window again; holding `Ctrl` takes
  the pane under the cursor. In programs covered by panes edge to edge, such
  as Explorer, the whole window was out of reach. `panes_first` restores the
  0.1.2 behaviour; `detect_areas` is no longer read.

Added:

- `--shot region|window|screen` on the command line. A running Visura takes
  the shot; otherwise Visura starts in the background and takes it.
- Shots older than a set number of days can be moved to the recycle bin
  automatically (`keep_days`, off by default).
- Linux: dragging shots out of the list into other programs over XDND.
- Linux: window outlines on Wayland under Hyprland and Sway.

Fixed:

- `--help` printed German text.

## 0.1.2

Fixed:

- Dragging from the very edge of the screen grabbed the overlay's invisible
  frame: the overlay moved or shrank into a picture of the desktop and the
  program stopped responding. The overlay now reports its whole area as
  content to Windows.
- A window left in the background was brought to the front after every shot.
  It now keeps its place in the window order, and the previously active
  window gets the keyboard back.
- A click in the overlay was lost when the mouse had not moved since the
  overlay opened. Buttons are now read from the system.

Added:

- Panes inside a window are outlined separately, such as the page in Chromium
  based browsers and Electron apps. `Ctrl` + click takes the whole window.
  Programs that draw everything into one surface, such as Firefox, still get
  the whole window. Setting: `detect_areas`.
- Setting to move the shots of the current session to the recycle bin when
  Visura quits (`delete_on_exit`, off by default).

## 0.1.1

Fixed:

- Shortcuts did nothing while the window was minimised or behind a full screen
  program. They were read once per drawn frame, and an idle window draws none;
  the press only arrived when something else happened to wake the window. The
  system now wakes the program itself, so a shortcut works whatever the window
  is doing. Taking a shot from a minimised window also leaves it minimised.
- The window came back as a stub in the corner after a capture that started
  from the task bar.
- The shortcut printed next to each sidebar entry overlapped the label and was
  cut off for anything longer than a single key. Removed; the settings screen
  shows shortcuts.

Changed:

- The outline around a detected window is dashed and moving, and slides to the
  next window rather than jumping.
- Anonymous file names keep the dated folders, so a shot is still easy to find.
  Only the name changes, and neither encoder writes a timestamp or EXIF.
- Theme and accent take effect when saved instead of on the next start.

## 0.1.0

First release.

- Region, window and full screen capture; only region has a shortcut out of
  the box (`Print`), the other two start unbound
- Selection overlay on a frozen frame: dimming, crosshair, window outlining,
  optional magnifier with a colour readout
- File names from the program and the date, or random characters when names
  should say nothing
- Recent shots in the main window, the full library in a window of its own
  with search and day headings
- Drag a shot out of the list; delete moves to the recycle bin
- Shortcuts are set by pressing the key combination, and can be left unset
- Dark, black and light themes
- Windows installer, per user, with an update path that keeps the settings

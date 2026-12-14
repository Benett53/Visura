//! Global shortcuts on Wayland, through
//! `org.freedesktop.portal.GlobalShortcuts`.
//!
//! An X11 key grab under XWayland only fires while an X11 window has the
//! keyboard. The portal hands the shortcuts to the desktop instead. The
//! desktop owns the keys: Visura names three actions and proposes the keys
//! from its settings, the desktop asks the user about new ones and reports
//! what each is really bound to.
//!
//! KDE keeps the key of an action it already knows and ignores a new proposal.
//! An action whose keys were changed in Visura is therefore bound away first,
//! which makes it new again for the second binding.
//!
//! Every call that may wait for the user runs on a thread of its own.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::{MatchRule, message};

// `APP_ID` is the basename of the menu entry `--install` writes; the portal
// files the shortcuts under it.
use super::super::{APP_ID, DesktopShortcut, DesktopShortcutState};

const SERVICE: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";
const REGISTRY: &str = "org.freedesktop.host.portal.Registry";

type Results = HashMap<String, OwnedValue>;
type Listed = Vec<(String, Results)>;

enum Command {
    Apply(Vec<DesktopShortcut>),
    Configure,
    /// The portal was restarted and has forgotten us.
    Restarted,
}

struct Shared {
    active: AtomicBool,
    state: Mutex<DesktopShortcutState>,
    /// The current session, so signals of a closed one are ignored.
    session: Mutex<String>,
    wake: Box<dyn Fn() + Send + Sync>,
    activated: Box<dyn Fn(&str) + Send + Sync>,
}

impl Shared {
    fn update(&self, change: impl FnOnce(&mut DesktopShortcutState)) {
        if let Ok(mut state) = self.state.lock() {
            change(&mut state);
            self.active.store(state.active, Ordering::Release);
        }
        (self.wake)();
    }

    fn is_current(&self, session: &str) -> bool {
        self.session.lock().is_ok_and(|current| *current == session)
    }
}

pub struct DesktopShortcuts {
    commands: mpsc::Sender<Command>,
    shared: Arc<Shared>,
}

impl DesktopShortcuts {
    /// `None` outside Wayland, where the X11 grab does the job. `wake` is
    /// called when the state changes, `activated` with the id of a shortcut
    /// that was pressed.
    pub fn new(
        wake: impl Fn() + Send + Sync + 'static,
        activated: impl Fn(&str) + Send + Sync + 'static,
    ) -> Option<Self> {
        if !super::is_wayland() || disabled() {
            return None;
        }
        Some(Self::start(None, wake, activated))
    }

    fn start(
        address: Option<String>,
        wake: impl Fn() + Send + Sync + 'static,
        activated: impl Fn(&str) + Send + Sync + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            active: AtomicBool::new(false),
            state: Mutex::new(DesktopShortcutState::default()),
            session: Mutex::new(String::new()),
            wake: Box::new(wake),
            activated: Box::new(activated),
        });
        let (commands, receiver) = mpsc::channel();
        {
            let shared = shared.clone();
            let commands = commands.clone();
            std::thread::spawn(move || work(address, &shared, &commands, &receiver));
        }
        Self { commands, shared }
    }

    /// Bind exactly these. An unchanged list does nothing.
    pub fn apply(&self, shortcuts: Vec<DesktopShortcut>) {
        let _ = self.commands.send(Command::Apply(shortcuts));
    }

    /// Open the desktop's own dialog for these shortcuts.
    pub fn configure(&self) {
        let _ = self.commands.send(Command::Configure);
    }

    /// Whether the desktop holds the shortcuts.
    pub fn is_active(&self) -> bool {
        self.shared.active.load(Ordering::Acquire)
    }

    pub fn state(&self) -> DesktopShortcutState {
        self.shared
            .state
            .lock()
            .map(|state| state.clone())
            .unwrap_or_default()
    }
}

/// Leave the desktop's shortcuts alone altogether. Debug builds have their own
/// name on the portal; a release build run for testing shares the installed
/// one's and needs this.
fn disabled() -> bool {
    std::env::var_os("VISURA_NO_PORTAL").is_some_and(|v| !v.is_empty())
}

/// Take the shortcuts out of the desktop again, for `--uninstall`. Does
/// nothing where there is no portal.
pub fn forget_shortcuts() {
    if !super::is_wayland() || disabled() {
        return;
    }
    let (done, wait) = mpsc::channel();
    std::thread::spawn(move || {
        if let Ok(portal) = Portal::connect(None) {
            let shared = Shared {
                active: AtomicBool::new(false),
                state: Mutex::new(DesktopShortcutState::default()),
                session: Mutex::new(String::new()),
                wake: Box::new(|| {}),
                activated: Box::new(|_| {}),
            };
            let _ = portal.bind(&shared, &[]);
        }
        let _ = done.send(());
    });
    let _ = wait.recv_timeout(Duration::from_secs(5));
}

fn work(
    address: Option<String>,
    shared: &Arc<Shared>,
    commands: &mpsc::Sender<Command>,
    receiver: &mpsc::Receiver<Command>,
) {
    let portal = match Portal::connect(address.as_deref()) {
        Ok(portal) => portal,
        Err(problem) => {
            shared.update(|state| state.problem = problem);
            return;
        }
    };
    if portal.listen(shared, commands).is_err() {
        return;
    }
    let can_configure = portal.version >= 2;

    // What the current session was asked for.
    let mut bound: Option<Vec<DesktopShortcut>> = None;
    while let Ok(command) = receiver.recv() {
        let (wanted, stale) = match command {
            Command::Apply(wanted) => {
                if bound.as_ref() == Some(&wanted) {
                    continue;
                }
                let stale = bound
                    .as_deref()
                    .map(|old| changed(old, &wanted))
                    .unwrap_or_default();
                (wanted, stale)
            }
            Command::Restarted => {
                let _ = portal.register();
                if let Ok(mut session) = shared.session.lock() {
                    session.clear();
                }
                match bound.take() {
                    Some(wanted) => (wanted, HashSet::new()),
                    None => continue,
                }
            }
            Command::Configure => {
                portal.configure(shared);
                continue;
            }
        };

        let result = if stale.is_empty() {
            portal.bind(shared, &wanted)
        } else {
            let kept: Vec<DesktopShortcut> = wanted
                .iter()
                .filter(|s| !stale.contains(s.id))
                .cloned()
                .collect();
            portal
                .bind(shared, &kept)
                .and_then(|_| portal.bind(shared, &wanted))
        };
        match result {
            Ok(listed) => {
                bound = Some(wanted);
                shared.update(|state| {
                    state.active = true;
                    state.can_configure = can_configure;
                    state.triggers = triggers(&listed);
                    state.problem = None;
                });
            }
            Err(e) => {
                bound = None;
                shared.update(|state| {
                    state.active = false;
                    state.problem = Some(format!("The desktop did not take the shortcuts: {e}"));
                });
            }
        }
    }
}

/// The ids that are in both lists with different keys.
fn changed(old: &[DesktopShortcut], new: &[DesktopShortcut]) -> HashSet<&'static str> {
    new.iter()
        .filter(|n| old.iter().any(|o| o.id == n.id && o.keys != n.keys))
        .map(|n| n.id)
        .collect()
}

fn triggers(listed: &Listed) -> Vec<(String, String)> {
    listed
        .iter()
        .map(|(id, info)| {
            let trigger = info
                .get("trigger_description")
                .and_then(|v| match &**v {
                    Value::Str(s) => Some(s.to_string()),
                    _ => None,
                })
                .unwrap_or_default();
            (id.clone(), trigger)
        })
        .collect()
}

struct Portal {
    connection: Connection,
    version: u32,
    tokens: std::sync::atomic::AtomicU32,
}

impl Portal {
    /// The error is the text for the settings screen, or `None` where there
    /// simply is no such portal and nothing needs saying.
    fn connect(address: Option<&str>) -> Result<Self, Option<String>> {
        let connection = match address {
            Some(address) => {
                zbus::blocking::connection::Builder::address(address).and_then(|b| b.build())
            }
            None => Connection::session(),
        }
        .map_err(|_| None)?;
        let mut portal = Self {
            connection,
            version: 0,
            tokens: Default::default(),
        };
        // Has to come before anything else on this connection. Without it the
        // portal guesses the application from the process that started us, and
        // binding would then replace that program's shortcuts.
        portal.register().map_err(|e| match e {
            zbus::Error::MethodError(name, _, _)
                if name.as_str().ends_with(".ServiceUnknown")
                    || name.as_str().ends_with(".UnknownMethod")
                    || name.as_str().ends_with(".UnknownInterface") =>
            {
                None
            }
            e => Some(format!(
                "The desktop's shortcut portal did not accept Visura ({e}). \
                 It needs the menu entry that visura --install creates."
            )),
        })?;
        portal.version = portal
            .connection
            .call_method(
                Some(SERVICE),
                PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(SHORTCUTS, "version"),
            )
            .ok()
            .and_then(|reply| reply.body().deserialize::<OwnedValue>().ok())
            .and_then(|value| u32::try_from(value).ok())
            .ok_or(None)?;
        Ok(portal)
    }

    fn register(&self) -> zbus::Result<()> {
        let options: HashMap<&str, Value> = HashMap::new();
        self.connection.call_method(
            Some(SERVICE),
            PATH,
            Some(REGISTRY),
            "Register",
            &(APP_ID, options),
        )?;
        Ok(())
    }

    /// Forward presses, changes made in the desktop's settings and a restart
    /// of the portal.
    fn listen(&self, shared: &Arc<Shared>, commands: &mpsc::Sender<Command>) -> zbus::Result<()> {
        let rule = MatchRule::builder()
            .msg_type(message::Type::Signal)
            .interface(SHORTCUTS)?
            .path(PATH)?
            .build();
        let signals = MessageIterator::for_match_rule(rule, &self.connection, Some(16))?;
        let shared = shared.clone();
        std::thread::spawn(move || {
            for message in signals {
                let Ok(message) = message else {
                    break;
                };
                let header = message.header();
                let body = message.body();
                match header.member().map(|m| m.as_str()) {
                    Some("Activated") => {
                        type Activated = (OwnedObjectPath, String, u64, Results);
                        if let Ok((session, id, _, _)) = body.deserialize::<Activated>()
                            && shared.is_current(session.as_str())
                        {
                            (shared.activated)(&id);
                        }
                    }
                    Some("ShortcutsChanged") => {
                        if let Ok((session, listed)) =
                            body.deserialize::<(OwnedObjectPath, Listed)>()
                            && shared.is_current(session.as_str())
                        {
                            shared.update(|state| state.triggers = triggers(&listed));
                        }
                    }
                    _ => {}
                }
            }
        });

        let rule = MatchRule::builder()
            .msg_type(message::Type::Signal)
            .sender("org.freedesktop.DBus")?
            .interface("org.freedesktop.DBus")?
            .member("NameOwnerChanged")?
            .arg(0, SERVICE)?
            .build();
        let owners = MessageIterator::for_match_rule(rule, &self.connection, Some(4))?;
        let commands = commands.clone();
        std::thread::spawn(move || {
            for message in owners {
                let Ok(message) = message else {
                    break;
                };
                // A restart shows as the name being given up and taken again,
                // so every new owner counts.
                if let Ok((_, _, new)) = message.body().deserialize::<(String, String, String)>()
                    && !new.is_empty()
                    && commands.send(Command::Restarted).is_err()
                {
                    break;
                }
            }
        });
        Ok(())
    }

    fn token(&self) -> String {
        let n = self.tokens.fetch_add(1, Ordering::Relaxed);
        format!("visura_{}_{n}", std::process::id())
    }

    /// Make a portal request and wait for its answer, which comes as a signal
    /// on an object named after our token. `body` receives that token.
    fn request<B>(
        &self,
        method: &str,
        body: impl FnOnce(String) -> B,
    ) -> Result<(u32, Results), String>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let fail = |e: zbus::Error| e.to_string();
        let token = self.token();
        let sender = self
            .connection
            .unique_name()
            .ok_or("no name on the bus")?
            .trim_start_matches(':')
            .replace('.', "_");
        let path = format!("{PATH}/request/{sender}/{token}");
        // Listening starts before the call, so a quick answer is not missed.
        let rule = MatchRule::builder()
            .msg_type(message::Type::Signal)
            .interface("org.freedesktop.portal.Request")
            .map_err(fail)?
            .member("Response")
            .map_err(fail)?
            .path(path)
            .map_err(fail)?
            .build();
        let mut answers =
            MessageIterator::for_match_rule(rule, &self.connection, Some(1)).map_err(fail)?;
        self.connection
            .call_method(Some(SERVICE), PATH, Some(SHORTCUTS), method, &body(token))
            .map_err(fail)?;
        let answer = answers
            .next()
            .ok_or("the portal went away")?
            .map_err(fail)?;
        answer.body().deserialize::<(u32, Results)>().map_err(fail)
    }

    /// A fresh session holding exactly `wanted`; the portal allows only one
    /// binding per session.
    fn bind(&self, shared: &Shared, wanted: &[DesktopShortcut]) -> Result<Listed, String> {
        self.close(shared);

        let session_token = self.token();
        let (code, results) = self.request("CreateSession", |token| {
            let options: HashMap<&str, Value> = HashMap::from([
                ("handle_token", Value::from(token)),
                ("session_handle_token", Value::from(session_token)),
            ]);
            (options,)
        })?;
        let session = match results.get("session_handle").map(|v| &**v) {
            Some(Value::Str(path)) if code == 0 => path.to_string(),
            _ => return Err(format!("no session (answer {code})")),
        };
        let handle = ObjectPath::try_from(session.clone()).map_err(|e| e.to_string())?;
        if let Ok(mut current) = shared.session.lock() {
            current.clone_from(&session);
        }

        let shortcuts: Vec<(&str, HashMap<&str, Value>)> = wanted
            .iter()
            .map(|shortcut| {
                let mut info = HashMap::from([("description", Value::from(shortcut.description))]);
                if let Some(trigger) = xdg_trigger(&shortcut.keys) {
                    info.insert("preferred_trigger", Value::from(trigger));
                }
                (shortcut.id, info)
            })
            .collect();
        let (code, results) = self.request("BindShortcuts", |token| {
            let options: HashMap<&str, Value> =
                HashMap::from([("handle_token", Value::from(token))]);
            (handle, shortcuts, "", options)
        })?;
        match code {
            0 => Ok(results
                .get("shortcuts")
                .and_then(|v| v.try_clone().ok())
                .and_then(|v| Listed::try_from(v).ok())
                .unwrap_or_default()),
            // The user closed the dialog. The actions exist without keys and
            // can be given some in the desktop's settings.
            1 => Ok(wanted
                .iter()
                .map(|s| (s.id.to_string(), Results::new()))
                .collect()),
            other => Err(format!("answer {other}")),
        }
    }

    fn close(&self, shared: &Shared) {
        let Ok(mut session) = shared.session.lock() else {
            return;
        };
        if session.is_empty() {
            return;
        }
        let _ = self.connection.call_method(
            Some(SERVICE),
            session.as_str(),
            Some("org.freedesktop.portal.Session"),
            "Close",
            &(),
        );
        session.clear();
    }

    fn configure(&self, shared: &Shared) {
        let Some(session) = shared.session.lock().ok().map(|s| s.clone()) else {
            return;
        };
        let Ok(handle) = ObjectPath::try_from(session) else {
            return;
        };
        let options: HashMap<&str, Value> = HashMap::new();
        if let Err(e) = self.connection.call_method(
            Some(SERVICE),
            PATH,
            Some(SHORTCUTS),
            "ConfigureShortcuts",
            &(handle, "", options),
        ) {
            shared.update(|state| {
                state.problem = Some(format!("The desktop's settings did not open: {e}"));
            });
        }
    }
}

/// A shortcut in the format of the XDG shortcuts specification, which names
/// keys like xkbcommon does: `Ctrl+PrintScreen` becomes `CTRL+Print`.
fn xdg_trigger(shortcut: &str) -> Option<String> {
    let (ctrl, alt, shift, meta, key) = crate::hotkeys::split(shortcut);
    let upper = key.to_ascii_uppercase();
    let mut numpad = false;
    let name = if let Some(digit) = upper.strip_prefix("NUMPAD") {
        numpad = true;
        format!("KP_{digit}")
    } else if upper.len() == 1 {
        key.to_ascii_lowercase()
    } else if upper.starts_with('F') && upper[1..].parse::<u8>().is_ok() {
        upper.clone()
    } else {
        match upper.as_str() {
            "PRINTSCREEN" | "PRTSC" | "PRINT" | "SNAPSHOT" => "Print",
            "INSERT" | "INS" => "Insert",
            "DELETE" | "DEL" => "Delete",
            "HOME" => "Home",
            "END" => "End",
            "PAGEUP" | "PGUP" => "Prior",
            "PAGEDOWN" | "PGDN" => "Next",
            "SPACE" => "space",
            "ESCAPE" | "ESC" => "Escape",
            "ENTER" | "RETURN" => "Return",
            "TAB" => "Tab",
            "BACKSPACE" => "BackSpace",
            "UP" | "ARROWUP" => "Up",
            "DOWN" | "ARROWDOWN" => "Down",
            "LEFT" | "ARROWLEFT" => "Left",
            "RIGHT" | "ARROWRIGHT" => "Right",
            "PAUSE" => "Pause",
            "SCROLLLOCK" => "Scroll_Lock",
            "MINUS" => "minus",
            "EQUAL" => "equal",
            "COMMA" => "comma",
            "PERIOD" => "period",
            "SLASH" => "slash",
            "BACKSLASH" => "backslash",
            "SEMICOLON" => "semicolon",
            "QUOTE" => "apostrophe",
            "BACKQUOTE" => "grave",
            "BRACKETLEFT" => "bracketleft",
            "BRACKETRIGHT" => "bracketright",
            _ => return None,
        }
        .to_string()
    };
    let mut parts: Vec<&str> = [
        (ctrl, "CTRL"),
        (alt, "ALT"),
        (shift, "SHIFT"),
        (meta, "LOGO"),
        (numpad, "NUM"),
    ]
    .into_iter()
    .filter_map(|(on, modifier)| on.then_some(modifier))
    .collect();
    parts.push(&name);
    Some(parts.join("+"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shortcut(id: &'static str, keys: &str) -> DesktopShortcut {
        DesktopShortcut {
            id,
            description: "Capture",
            keys: keys.into(),
        }
    }

    #[test]
    fn shortcuts_are_written_the_way_the_specification_wants_them() {
        for (ours, theirs) in [
            ("PrintScreen", "Print"),
            ("Ctrl+Shift+S", "CTRL+SHIFT+s"),
            ("Super+Alt+PageDown", "ALT+LOGO+Next"),
            ("F12", "F12"),
            ("F", "f"),
            ("Ctrl+Numpad7", "CTRL+NUM+KP_7"),
            ("Alt+Backquote", "ALT+grave"),
        ] {
            assert_eq!(xdg_trigger(ours).as_deref(), Some(theirs), "{ours}");
        }
        assert_eq!(xdg_trigger(""), None);
    }

    #[test]
    fn every_recordable_key_has_a_portal_name() {
        for key in egui::Key::ALL {
            if let Some(name) = crate::hotkeys::name_of_egui_key(*key) {
                assert!(xdg_trigger(name).is_some(), "{name}");
            }
        }
        for name in ["PrintScreen", "Pause", "ScrollLock"] {
            assert!(xdg_trigger(name).is_some(), "{name}");
        }
    }

    #[test]
    fn only_new_keys_for_a_known_action_need_a_second_binding() {
        let old = [shortcut("region", "F1"), shortcut("window", "F2")];
        let new = [
            shortcut("region", "F3"),
            shortcut("window", "F2"),
            shortcut("screen", "F4"),
        ];
        assert_eq!(changed(&old, &new), HashSet::from(["region"]));
        assert!(changed(&old, &old[..1]).is_empty());
    }

    /// Drives a whole exchange on a bus of its own, where something answers
    /// for the portal. On the real session bus this opens the desktop's
    /// dialog and changes its shortcuts:
    /// `VISURA_TEST_BUS=<address> cargo test -- --ignored portal_live --nocapture`
    #[test]
    #[ignore]
    fn portal_live_exchange() {
        let address = std::env::var("VISURA_TEST_BUS").expect("VISURA_TEST_BUS is not set");
        let (sender, pressed) = mpsc::channel();
        let sender = Mutex::new(sender);
        let desktop = DesktopShortcuts::start(
            Some(address),
            || {},
            move |id| {
                let _ = sender.lock().map(|s| s.send(id.to_string()));
            },
        );
        let wait = Duration::from_secs(5);
        let settle = || std::thread::sleep(Duration::from_millis(800));
        let show = |label: &str| println!("{label}: {:?}", desktop.state());

        desktop.apply(vec![
            shortcut("region", "PrintScreen"),
            shortcut("window", "Alt+PrintScreen"),
        ]);
        println!("pressed: {:?}", pressed.recv_timeout(wait));
        settle();
        show("first binding");

        desktop.apply(vec![
            shortcut("region", "Ctrl+Shift+S"),
            shortcut("window", "Alt+PrintScreen"),
        ]);
        settle();
        show("region changed");

        desktop.apply(vec![shortcut("region", "Ctrl+Shift+S")]);
        settle();
        show("window cleared");

        desktop.configure();
        settle();
        desktop.apply(Vec::new());
        settle();
        show("all cleared");
    }
}

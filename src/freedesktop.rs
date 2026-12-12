//! What the Linux desktop does for Nimbra outside its windows, over D-Bus and XDG files: the
//! unread count on the launcher icon, opening at login, the default mail app, notifications,
//! waking from sleep, the network coming back, and the display options (animations,
//! contrast). Each works on any desktop that follows the freedesktop.org specifications
//! (GNOME, KDE, Cinnamon, Xfce), and inside Flatpak through its portals.
//!
//! Every call that goes to D-Bus is made on a thread of its own: a desktop without one of
//! these services answers late or never, and the app's window never waits for it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock, PoisonError};

use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{OwnedValue, Value};

use crate::integration::{DisplayOptions, Event, MailApp, post};

/// The app's id: its desktop file's name, its icon's and its D-Bus name's.
pub const APP_ID: &str = "com.riangle.nimbra";

/// Its desktop file, as the desktop knows it.
const DESKTOP_FILE: &str = "com.riangle.nimbra.desktop";

/// Whether Nimbra runs inside Flatpak's sandbox, where the portals stand in for files it
/// cannot write (the autostart folder, the default apps).
fn in_flatpak() -> bool {
    std::path::Path::new("/.flatpak-info").exists()
}

/// Starts listening: sleep, the network, the display options and the answers to
/// notifications. Once, when the app starts.
pub fn install() {
    std::thread::Builder::new()
        .name("nimbra-system-bus".into())
        .spawn(watch_system)
        .ok();
    std::thread::Builder::new()
        .name("nimbra-settings".into())
        .spawn(watch_settings)
        .ok();
    notifications::listen();
}

// ---- The session bus, shared ----

/// The session bus, connected once. None when there is none (a bare X session).
fn session() -> Option<&'static Connection> {
    static SESSION: OnceLock<Option<Connection>> = OnceLock::new();
    SESSION
        .get_or_init(|| {
            Connection::session()
                .map_err(|error| log::warn!("no D-Bus session bus: {error}"))
                .ok()
        })
        .as_ref()
}

/// Work for the session bus, run in order on one thread (`send`).
type Job = Box<dyn FnOnce(&Connection) + Send>;

/// Runs `job` with the session bus on its own thread, never the caller's.
fn send(job: impl FnOnce(&Connection) + Send + 'static) {
    static JOBS: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();
    let jobs = JOBS.get_or_init(|| {
        let (sender, jobs) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("nimbra-session-bus".into())
            .spawn(move || {
                for job in jobs {
                    if let Some(bus) = session() {
                        job(bus);
                    }
                }
            })
            .ok();
        Mutex::new(sender)
    });
    jobs.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .send(Box::new(job))
        .ok();
}

// ---- The unread count ----

/// Shows `count` on the launcher's icon (GNOME's dock, KDE's task manager, Plank), or none
/// for zero: Unity's LauncherEntry signal, which those docks all read. A signal, so it needs
/// no permission inside Flatpak either.
pub fn set_badge(count: u32) {
    send(move |bus| {
        let mut properties: HashMap<&str, Value<'_>> = HashMap::new();
        properties.insert("count", Value::I64(i64::from(count)));
        properties.insert("count-visible", Value::Bool(count > 0));
        let app = format!("application://{DESKTOP_FILE}");
        bus.emit_signal(
            None::<zbus::names::BusName<'_>>,
            "/com/riangle/nimbra",
            "com.canonical.Unity.LauncherEntry",
            "Update",
            &(app, properties),
        )
        .map_err(|error| log::info!("the unread count was not sent: {error}"))
        .ok();
    });
}

// ---- Opening at login ----

/// The autostart entry Nimbra writes (outside Flatpak), per the XDG Autostart specification.
fn autostart_file() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(config.join("autostart").join(DESKTOP_FILE))
}

/// Inside Flatpak the portal keeps the entry where Nimbra cannot read it: the last answer
/// is kept here instead.
fn login_choice_file() -> Option<PathBuf> {
    crate::folders::data_file("open-at-login")
}

pub fn opens_at_login() -> bool {
    if in_flatpak() {
        return login_choice_file().is_some_and(|file| file.exists());
    }
    autostart_file().is_some_and(|file| file.exists())
}

pub fn set_open_at_login(on: bool) -> Result<(), String> {
    if in_flatpak() {
        return set_open_at_login_portal(on);
    }
    let file =
        autostart_file().ok_or_else(|| t!("system-login-item-no-settings-folder").to_string())?;
    if !on {
        return match std::fs::remove_file(&file) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(t!("system-login-item-off-failed").to_string()),
        };
    }
    let exe =
        std::env::current_exe().map_err(|_| t!("system-login-item-no-program").to_string())?;
    let entry = autostart_entry(&exe.to_string_lossy());
    let folder = file
        .parent()
        .ok_or_else(|| t!("system-login-item-no-settings-folder").to_string())?;
    std::fs::create_dir_all(folder)
        .and_then(|()| std::fs::write(&file, entry))
        .map_err(|_| t!("system-login-item-save-failed").to_string())
}

/// The desktop entry that opens Nimbra at login, with `exe` quoted as the Desktop Entry
/// specification asks for an Exec key.
fn autostart_entry(exe: &str) -> String {
    let mut quoted = String::from("\"");
    for c in exe.chars() {
        match c {
            '"' | '`' | '$' | '\\' => {
                quoted.push('\\');
                quoted.push(c);
            }
            // A percent sign starts a field code: written twice, it is one.
            '%' => quoted.push_str("%%"),
            '\n' | '\r' => {}
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    // Escaped once more for the desktop file's own string rules.
    let exec = quoted.replace('\\', "\\\\");
    format!(
        "[Desktop Entry]\nType=Application\nName=Nimbra\nExec={exec}\nIcon={APP_ID}\n\
         X-GNOME-Autostart-enabled=true\nNoDisplay=true\n"
    )
}

/// The Background portal adds (or takes away) Nimbra's autostart entry for it.
fn set_open_at_login_portal(on: bool) -> Result<(), String> {
    let bus = session().ok_or_else(|| t!("system-login-item-no-desktop").to_string())?;
    let mut options: HashMap<&str, Value<'_>> = HashMap::new();
    options.insert(
        "reason",
        Value::from(t!("system-login-item-reason").to_string()),
    );
    options.insert("autostart", Value::Bool(on));
    options.insert("commandline", Value::from(vec!["nimbra"]));
    options.insert("dbus-activatable", Value::Bool(false));
    bus.call_method(
        Some("org.freedesktop.portal.Desktop"),
        "/org/freedesktop/portal/desktop",
        Some("org.freedesktop.portal.Background"),
        "RequestBackground",
        &("", options),
    )
    .map_err(|_| t!("system-login-item-refused-desktop").to_string())?;
    let file =
        login_choice_file().ok_or_else(|| t!("system-login-item-choice-failed").to_string())?;
    if on {
        std::fs::write(file, b"").map_err(|_| t!("system-login-item-choice-failed").to_string())
    } else {
        match std::fs::remove_file(file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(t!("system-login-item-choice-failed").to_string())
            }
            _ => Ok(()),
        }
    }
}

// ---- The default mail app ----

/// Whether Nimbra is installed where the desktop finds it (its desktop file), which is what
/// it registers as the mail app.
pub fn installed() -> bool {
    ours().is_some()
}

/// Nimbra as the desktop lists its apps (by its desktop file).
fn ours() -> Option<gtk::gio::AppInfo> {
    use gtk::gio::prelude::AppInfoExt;
    gtk::gio::AppInfo::all()
        .into_iter()
        .find(|app| app.id().is_some_and(|id| id == DESKTOP_FILE))
}

/// The app that opens `mailto:` links. Blocking: off the main thread.
pub fn default_mail_app() -> Option<MailApp> {
    use gtk::gio::prelude::AppInfoExt;
    let app = gtk::gio::AppInfo::default_for_uri_scheme("mailto");
    Some(match app {
        Some(app) => MailApp {
            ours: app.id().is_some_and(|id| id == DESKTOP_FILE),
            name: app.display_name().to_string(),
        },
        None => MailApp {
            ours: false,
            name: String::new(),
        },
    })
}

/// Makes Nimbra the app for `mailto:` links. Inside Flatpak only the system's settings can.
pub fn make_default_mail_app() -> futures::channel::oneshot::Receiver<Result<(), String>> {
    let (done, answer) = futures::channel::oneshot::channel();
    std::thread::spawn(move || {
        use gtk::gio::prelude::AppInfoExt;
        let made = if in_flatpak() {
            Err(t!("system-mail-app-flatpak").to_string())
        } else {
            match ours() {
                None => Err(t!("system-mail-app-not-installed").to_string()),
                Some(app) => app
                    .set_as_default_for_type("x-scheme-handler/mailto")
                    .map_err(|_| t!("system-mail-app-failed").to_string()),
            }
        };
        done.send(made).ok();
    });
    answer
}

// ---- Sleep and the network ----

/// Waking from sleep (logind) and the network coming back (NetworkManager), on the system
/// bus. Either one ends the app's waits, so mail is checked at once.
fn watch_system() {
    let Ok(bus) = Connection::system() else {
        return;
    };
    let rule = |sender: &'static str, interface: &'static str, member: &'static str| {
        zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(sender)
            .and_then(|b| b.interface(interface))
            .and_then(|b| b.member(member))
            .map(|b| b.build())
    };
    let (Ok(sleep), Ok(network)) = (
        rule(
            "org.freedesktop.login1",
            "org.freedesktop.login1.Manager",
            "PrepareForSleep",
        ),
        rule(
            "org.freedesktop.NetworkManager",
            "org.freedesktop.NetworkManager",
            "StateChanged",
        ),
    ) else {
        return;
    };
    // Two iterators on one connection, each on its own thread.
    let network_bus = bus.clone();
    std::thread::spawn(move || {
        let Ok(messages) = MessageIterator::for_match_rule(network, &network_bus, None) else {
            return;
        };
        for message in messages.flatten() {
            // NM_STATE_CONNECTED_GLOBAL
            if message
                .body()
                .deserialize::<u32>()
                .is_ok_and(|state| state == 70)
            {
                post(Event::Online);
            }
        }
    });
    let Ok(messages) = MessageIterator::for_match_rule(sleep, &bus, None) else {
        return;
    };
    for message in messages.flatten() {
        // False: the machine has woken.
        if message
            .body()
            .deserialize::<bool>()
            .is_ok_and(|going| !going)
        {
            post(Event::Woke);
        }
    }
}

// ---- Display options ----

static REDUCE_MOTION: AtomicBool = AtomicBool::new(false);
static INCREASE_CONTRAST: AtomicBool = AtomicBool::new(false);

/// The display options as last read from the Settings portal.
pub fn display_options() -> DisplayOptions {
    DisplayOptions {
        reduce_motion: REDUCE_MOTION.load(Ordering::Relaxed),
        reduce_transparency: false,
        increase_contrast: INCREASE_CONTRAST.load(Ordering::Relaxed),
    }
}

const SETTINGS: &str = "org.freedesktop.portal.Settings";
const ANIMATIONS: (&str, &str) = ("org.gnome.desktop.interface", "enable-animations");
const CONTRAST: (&str, &str) = ("org.freedesktop.appearance", "contrast");

/// Reads the display options from the Settings portal, then follows their changes.
fn watch_settings() {
    let Some(bus) = session() else {
        return;
    };
    let read = |(namespace, key): (&str, &str)| -> Option<OwnedValue> {
        let reply = bus
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some(SETTINGS),
                "Read",
                &(namespace, key),
            )
            .ok()?;
        reply.body().deserialize::<OwnedValue>().ok()
    };
    if let Some(value) = read(ANIMATIONS) {
        apply_setting(ANIMATIONS, &value);
    }
    if let Some(value) = read(CONTRAST) {
        apply_setting(CONTRAST, &value);
    }
    post(Event::DisplayOptions);
    let Ok(rule) = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(SETTINGS)
        .and_then(|b| b.member("SettingChanged"))
        .map(|b| b.build())
    else {
        return;
    };
    let Ok(messages) = MessageIterator::for_match_rule(rule, bus, None) else {
        return;
    };
    for message in messages.flatten() {
        let Ok((namespace, key, value)) =
            message.body().deserialize::<(String, String, OwnedValue)>()
        else {
            continue;
        };
        let setting = (namespace.as_str(), key.as_str());
        if (setting == ANIMATIONS || setting == CONTRAST) && apply_setting(setting, &value) {
            post(Event::DisplayOptions);
        }
    }
}

/// Takes in one setting's value (the portal's Read wraps it in a second variant). Whether
/// it changed.
fn apply_setting(setting: (&str, &str), value: &Value<'_>) -> bool {
    let value = match value {
        Value::Value(inner) => inner.as_ref(),
        value => value,
    };
    if setting == ANIMATIONS {
        let Value::Bool(animations) = value else {
            return false;
        };
        REDUCE_MOTION.swap(!animations, Ordering::Relaxed) != !animations
    } else {
        // 1: higher contrast.
        let Value::U32(contrast) = value else {
            return false;
        };
        let high = *contrast == 1;
        INCREASE_CONTRAST.swap(high, Ordering::Relaxed) != high
    }
}

// ---- Notifications ----

pub mod notifications {
    //! The Desktop Notifications specification: a thread's notification has Open (a click),
    //! the buttons picked in Settings, and the same thread's is replaced, never stacked.

    use super::*;

    const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
    const PATH: &str = "/org/freedesktop/Notifications";

    /// The server's id for each of Nimbra's notifications shown (`notify`'s ids), and back.
    #[derive(Default)]
    struct Shown {
        by_note: HashMap<String, u32>,
        by_server: HashMap<u32, String>,
    }

    fn shown() -> &'static Mutex<Shown> {
        static SHOWN: OnceLock<Mutex<Shown>> = OnceLock::new();
        SHOWN.get_or_init(Mutex::default)
    }

    /// Follows the answers to notifications: a click or an action, and their closing.
    pub fn listen() {
        std::thread::Builder::new()
            .name("nimbra-notifications".into())
            .spawn(|| {
                let Some(bus) = session() else {
                    return;
                };
                // From the notification server only: any program on the session bus could
                // send these, and an action such as Trash acts on mail.
                let Ok(rule) = zbus::MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .sender(NOTIFICATIONS)
                    .and_then(|b| b.interface(NOTIFICATIONS))
                    .and_then(|b| b.path(PATH))
                    .map(|b| b.build())
                else {
                    return;
                };
                let Ok(messages) = MessageIterator::for_match_rule(rule, bus, None) else {
                    return;
                };
                for message in messages.flatten() {
                    let header = message.header();
                    let Some(member) = header.member() else {
                        continue;
                    };
                    match member.as_str() {
                        "ActionInvoked" => {
                            if let Ok((server, action)) =
                                message.body().deserialize::<(u32, String)>()
                            {
                                answered(server, &action);
                            }
                        }
                        "NotificationClosed" => {
                            if let Ok((server, _reason)) =
                                message.body().deserialize::<(u32, u32)>()
                            {
                                forget(server);
                            }
                        }
                        _ => {}
                    }
                }
            })
            .ok();
    }

    /// An action on one of Nimbra's notifications, as the app's event.
    fn answered(server: u32, action: &str) {
        let note = {
            let shown = shown().lock().unwrap_or_else(PoisonError::into_inner);
            shown.by_server.get(&server).cloned()
        };
        let Some(about) = note.as_deref().and_then(crate::notify::about_note) else {
            return;
        };
        let action = crate::notify::action_of(action);
        post(Event::Notification {
            account: about.0,
            thread: about.1,
            action,
        });
    }

    fn forget(server: u32) {
        let mut shown = shown().lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(note) = shown.by_server.remove(&server) {
            shown.by_note.remove(&note);
        }
    }

    /// Shows a notification `id` (see `notify`), replacing the one shown before under the
    /// same id. `picture` is a file with the sender's picture; `actions`, whether it has
    /// the buttons (`notify::buttons`).
    pub fn show(
        id: &str,
        title: &str,
        body: &str,
        actions: bool,
        picture: Option<PathBuf>,
        sound: bool,
    ) {
        let (id, title, body) = (id.to_string(), title.to_string(), body.to_string());
        // The buttons, in the language shown now.
        let open = t!("system-notification-open").to_string();
        let buttons: Vec<(&str, String)> = if actions {
            crate::notify::buttons()
                .into_iter()
                .map(|(id, label)| (id, label.to_string()))
                .collect()
        } else {
            Vec::new()
        };
        send(move |bus| {
            let replaces = shown()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .by_note
                .get(&id)
                .copied()
                .unwrap_or(0);
            let markup = capabilities(bus).iter().any(|c| c == "body-markup");
            let body = if markup { escape(&body) } else { body };
            let mut list = vec!["default", open.as_str()];
            for (id, label) in &buttons {
                list.extend([*id, label.as_str()]);
            }
            let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
            hints.insert("desktop-entry", Value::from(APP_ID));
            hints.insert("category", Value::from("email.arrived"));
            if let Some(picture) = picture.as_ref().and_then(|p| p.to_str()) {
                hints.insert("image-path", Value::from(picture.to_string()));
            }
            // The sound is the app's own (`notify::play`), not the server's.
            hints.insert("suppress-sound", Value::Bool(true));
            let reply = bus.call_method(
                Some(NOTIFICATIONS),
                PATH,
                Some(NOTIFICATIONS),
                "Notify",
                &(
                    "Nimbra",
                    replaces,
                    APP_ID,
                    title.as_str(),
                    body.as_str(),
                    list,
                    hints,
                    -1i32,
                ),
            );
            let server = match reply.and_then(|reply| reply.body().deserialize::<u32>()) {
                Ok(server) => server,
                // Never the content: only that it failed.
                Err(error) => {
                    log::warn!("notification not shown: {error}");
                    return;
                }
            };
            let mut shown = shown().lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(old) = shown.by_note.insert(id.clone(), server)
                && old != server
            {
                shown.by_server.remove(&old);
            }
            shown.by_server.insert(server, id);
            drop(shown);
            if sound {
                crate::notify::play_mail_sound();
            }
        });
    }

    /// Takes away the notification shown under `id`, if there is one.
    pub fn withdraw(id: &str) {
        let id = id.to_string();
        send(move |bus| {
            let server = {
                let mut shown = shown().lock().unwrap_or_else(PoisonError::into_inner);
                let Some(server) = shown.by_note.remove(&id) else {
                    return;
                };
                shown.by_server.remove(&server);
                server
            };
            bus.call_method(
                Some(NOTIFICATIONS),
                PATH,
                Some(NOTIFICATIONS),
                "CloseNotification",
                &(server,),
            )
            .ok();
        });
    }

    /// What the notification server can do, asked once.
    fn capabilities(bus: &Connection) -> &'static [String] {
        static CAPABILITIES: OnceLock<Vec<String>> = OnceLock::new();
        CAPABILITIES.get_or_init(|| {
            bus.call_method(
                Some(NOTIFICATIONS),
                PATH,
                Some(NOTIFICATIONS),
                "GetCapabilities",
                &(),
            )
            .and_then(|reply| reply.body().deserialize::<Vec<String>>())
            .unwrap_or_default()
        })
    }

    /// Text for a body that is read as markup: mail never adds any.
    pub(crate) fn escape(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                '\'' => out.push_str("&#39;"),
                c => out.push(c),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_is_never_markup() {
        assert_eq!(
            notifications::escape("<b>Hi</b> & \"you\""),
            "&lt;b&gt;Hi&lt;/b&gt; &amp; &quot;you&quot;"
        );
    }

    #[test]
    fn the_login_entry_quotes_the_program() {
        let entry = autostart_entry("/opt/My Apps/nimbra");
        assert!(entry.contains("Exec=\"/opt/My Apps/nimbra\"\n"));
        let entry = autostart_entry("/home/a$b/100%/nim\"bra");
        assert!(entry.contains(r#"Exec="/home/a\\$b/100%%/nim\\"bra""#));
    }

    #[test]
    fn display_settings_are_read_through_the_portals_variant() {
        let off = Value::Value(Box::new(Value::Bool(false)));
        apply_setting(ANIMATIONS, &off);
        assert!(display_options().reduce_motion);
        assert!(apply_setting(ANIMATIONS, &Value::Bool(true)));
        assert!(!display_options().reduce_motion);
        assert!(!apply_setting(CONTRAST, &Value::U32(0)));
        assert!(apply_setting(CONTRAST, &Value::U32(1)));
        assert!(display_options().increase_contrast);
    }
}

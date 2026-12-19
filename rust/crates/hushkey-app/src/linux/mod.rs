//! hushkey on Linux, X11 and Wayland: the key read from /dev/input (evdev),
//! the clipboard and a uinput keyboard (or xdotool) to insert, a GTK
//! overlay, an XDG autostart entry, and the GTK main loop the overlay and
//! dialogs live on. The tray is a StatusNotifierItem served over D-Bus from
//! its own thread.

mod access;
pub mod autostart;
mod clipboard;
mod hotkey;
mod insert;
mod overlay;
mod selection;
pub mod setup;
mod uinput;
mod xkey;

use std::cell::Cell;
use std::path::Path;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gtk::prelude::*;
use gtk::{gdk, glib};

use crate::config;
use crate::log;
pub use hotkey::{forget_press, since_last_seen, KeyEvent};
pub use insert::Restore;
pub use overlay::Overlay;

/// Set by SIGTERM, SIGINT or SIGHUP: quit like from the menu.
static QUIT: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    QUIT.store(true, Ordering::SeqCst);
}

pub fn init() {
    // The overlay must stay out of the focus and sit at the top of the
    // screen: Wayland lets a client do neither, X11 (XWayland too) both.
    // The tray is unaffected: it talks to the desktop over D-Bus.
    gdk::set_allowed_backends("x11,*");
    if let Err(e) = gtk::init() {
        log::line(&format!(
            "fatal: GTK could not start ({e}); hushkey needs a desktop session"
        ));
        std::process::exit(1);
    }
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        unsafe { libc::signal(signal, on_signal as *const () as libc::sighandler_t) };
    }
}

pub fn fatal(message: &str) -> ExitCode {
    could_not_start(message, None);
    ExitCode::FAILURE
}

/// [`fatal`], with a yes/no `question` after the error. True: yes.
pub fn fatal_offering(message: &str, question: &str) -> bool {
    could_not_start(message, Some(question))
}

fn could_not_start(message: &str, question: Option<&str>) -> bool {
    log::line(&format!("fatal: {message}"));
    eprintln!("hushkey: {message}");
    // --install, --uninstall and an unknown argument reach this without
    // platform::init(), and MessageDialog::new asserts GTK is initialized.
    // Without a desktop session (a terminal install over SSH) there is
    // nothing to show a dialog on either; the message above has to do.
    if gtk::init().is_err() {
        return false;
    }
    let (text, buttons) = match question {
        Some(q) => (
            format!("hushkey could not start:\n\n{message}\n\n{q}"),
            gtk::ButtonsType::YesNo,
        ),
        None => (
            format!("hushkey could not start:\n\n{message}"),
            gtk::ButtonsType::Ok,
        ),
    };
    let dialog = gtk::MessageDialog::new(
        None::<&gtk::Window>,
        gtk::DialogFlags::MODAL,
        gtk::MessageType::Error,
        buttons,
        &text,
    );
    dialog.set_title("hushkey");
    let answer = dialog.run();
    dialog.close();
    pump();
    question.is_some() && answer == gtk::ResponseType::Yes
}

/// Handle the GTK events that are waiting (the overlay and dialogs live on
/// them). False once the app is asked to quit (a signal).
pub fn pump() -> bool {
    while gtk::events_pending() {
        gtk::main_iteration_do(false);
    }
    !QUIT.load(Ordering::SeqCst)
}

/// Sleep until a GTK event arrives, at most `timeout`.
pub fn wait(timeout: Duration) {
    let fired = Rc::new(Cell::new(false));
    let source = glib::timeout_add_local_once(timeout, {
        let fired = fired.clone();
        move || fired.set(true)
    });
    gtk::main_iteration_do(true);
    if !fired.get() {
        source.remove();
    }
}

/// The push-to-talk key, watched while this lives.
pub struct Hotkey(#[allow(dead_code)] hotkey::Hotkey);

impl Hotkey {
    pub fn install(
        key: &str,
        on_key: impl Fn(KeyEvent) + Send + 'static,
    ) -> Result<Hotkey, String> {
        let code = config::virtual_key(key)
            .and_then(hotkey::key_code)
            .ok_or_else(|| format!("unknown key {key:?}"))?;
        let refused = access::offer();
        hotkey::Hotkey::install(code, on_key)
            .map(Hotkey)
            .map_err(|e| match refused {
                Some(why) => format!("{e} ({why})"),
                None => e,
            })
    }
}

/// Nothing to give back: the key is not swallowed on Linux, so a tapped
/// Caps Lock has toggled already.
pub fn tapped(_key: &str) {}

/// Put `text` into the focused window: pasted (typed if that fails), or
/// typed (pasted where typing is not possible: Wayland, or characters the
/// keyboard layout lacks). X11 terminals are typed into.
pub fn insert(text: &str, paste: bool, restore: bool) -> Result<Restore, String> {
    if paste && !insert::terminal_focused() {
        insert::paste(text, restore).or_else(|e| {
            log::line(&format!("paste failed ({e}); typing instead"));
            insert::type_text(text).map(|()| Restore::Nothing)
        })
    } else {
        insert::type_text(text)
            .map(|()| Restore::Nothing)
            .or_else(|e| {
                log::line(&format!("typing unavailable ({e}); pasting instead"));
                insert::paste(text, restore)
            })
    }
}

/// Put `text` on the clipboard (a history entry the user picked).
pub fn copy(text: &str) -> Result<(), String> {
    clipboard::write_text(text)
}

pub fn open_folder(path: &Path) {
    if let Ok(mut child) = std::process::Command::new("xdg-open").arg(path).spawn() {
        std::thread::spawn(move || child.wait());
    }
}

/// A notification has no window or action that can take the dictation target.
/// The tray also exposes the request if the desktop suppresses notifications.
fn pairing_notification(peer_name: &str, german: bool) -> glib::Variant {
    let peer = glib::markup_escape_text(peer_name);
    let (title, body) = if german {
        ("Freigabeanfrage", format!("{peer} möchte sich verbinden. Öffne die hushkey-Einstellungen über das Tray-Symbol und vergleiche den Code."))
    } else {
        ("Pairing request", format!("{peer} wants to connect. Open hushkey settings from the tray icon to compare the code."))
    };
    (
        "hushkey",
        0u32,
        "",
        title,
        body,
        Vec::<String>::new(),
        std::collections::HashMap::<String, glib::Variant>::new(),
        -1i32,
    )
        .to_variant()
}

pub fn notify_pairing(peer_name: &str, german: bool) {
    use gtk::gio::{self, BusType, DBusCallFlags};
    let args = pairing_notification(peer_name, german);
    let notify = async move {
        let bus = gio::bus_get_future(BusType::Session).await?;
        bus.call_future(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            "Notify",
            Some(&args),
            None,
            DBusCallFlags::NONE,
            2000,
        )
        .await
    };
    glib::MainContext::default().spawn_local(async move {
        if let Err(error) = notify.await {
            log::line(&format!("pairing notification: {error}"));
        }
    });
}

/// Whether the session is Wayland (GTK itself runs on XWayland there).
fn wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        && std::env::var("XDG_SESSION_TYPE").map_or(true, |t| t != "x11")
}

/// Whether `program` is on the PATH.
fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| {
            std::fs::metadata(dir.join(program)).is_ok_and(|m| {
                m.is_file()
                    && std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0
            })
        })
    })
}

/// True if another hushkey (Rust) already runs for this user: it holds the
/// lock on `hushkey-rs.lock` in the runtime folder.
pub fn already_running() -> bool {
    let dir = dirs::runtime_dir().unwrap_or_else(config::state_dir);
    crate::unix::already_running(&dir.join("hushkey-rs.lock"))
}

#[cfg(test)]
mod notification_tests {
    use super::*;

    #[test]
    fn pairing_notification_is_localized_and_contains_no_activation_action() {
        for (german, title) in [(false, "Pairing request"), (true, "Freigabeanfrage")] {
            let args = pairing_notification("<Studio>", german);
            assert_eq!(args.type_().as_str(), "(susssasa{sv}i)");
            assert_eq!(args.child_get::<String>(3), title);
            assert!(args.child_get::<String>(4).contains("&lt;Studio&gt;"));
            assert!(args.child_get::<Vec<String>>(5).is_empty());
        }
    }
}

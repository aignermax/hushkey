//! The permission hushkey needs where the X server cannot stand in: on
//! Wayland the key is read from the keyboards in /dev/input and the paste
//! chord sent through /dev/uinput, and neither belongs to the user by
//! default (group `input`, root).
//!
//! One password grants both: a udev rule tags the keyboards and
//! /dev/uinput `uaccess`, so the user of the active local session gets
//! access (an ACL for their uid), right away, without logging in again —
//! the way Steam opens /dev/uinput to its users. While that user is the
//! one at the computer, every process of theirs has it (also over SSH);
//! unlike the `input` group, no one has it otherwise. Uninstalling takes
//! the rule and the access away again ([`remove_rule`], the .deb's
//! postrm).

use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};

use gtk::prelude::*;

use super::{hotkey, setup, xkey};
use crate::log;
use crate::network::words;
use crate::strings;

/// Where the rule goes. Before 73-seat-late.rules, which acts on the
/// `uaccess` tag; after 60-input-id.rules, which tells keyboards. The
/// .deb's postrm removes this path too.
pub const RULE_PATH: &str = "/etc/udev/rules.d/70-hushkey.rules";

/// The rule written to `$1` ([`RULE_PATH`]), and udev told to apply it to
/// what is plugged in now. The script is fixed and reads nothing from the
/// user. `LC_ALL=C`: pkexec keeps the user's language, and the log is read
/// in English.
const GRANT: &str = r#"set -e
export LC_ALL=C
rule="$1"
cat > "$rule.tmp" <<'EOF'
# hushkey: the user logged in at this computer reads the keyboards (the
# push-to-talk key) and makes a virtual keyboard (the paste chord). Written
# by hushkey; remove this file to take the access back.
SUBSYSTEM=="input", KERNEL=="event*", ENV{ID_INPUT_KEYBOARD}=="1", TAG+="uaccess"
KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess", OPTIONS+="static_node=uinput"
EOF
chmod 644 "$rule.tmp"
mv "$rule.tmp" "$rule"
modprobe uinput 2>/dev/null || true
udevadm control --reload-rules
udevadm trigger --action=change --subsystem-match=input --property-match=ID_INPUT_KEYBOARD=1
udevadm trigger --action=change --subsystem-match=misc --sysname-match=uinput
udevadm settle --timeout=10 || true
"#;

/// The rule at `$1` removed, and the access it gave with it: neither udev
/// nor logind takes back an ACL once the tag is gone. Cleared where the
/// rule gave it (the keyboards, /dev/uinput), and those nodes triggered so
/// what other rules grant (Steam's uinput) comes back. udev's boot-time
/// note that /dev/uinput is `uaccess`, which logind before systemd 258
/// hands out at every login, goes too unless another rule asks for it.
/// The .deb's postrm does the same.
const REVOKE: &str = r#"set -e
export LC_ALL=C
rm -f "$1"
udevadm control --reload-rules 2>/dev/null || true
if command -v setfacl >/dev/null 2>&1; then
    for node in /dev/input/event*; do
        [ -e "$node" ] || continue
        if udevadm info -q property -n "$node" 2>/dev/null | grep -qx 'ID_INPUT_KEYBOARD=1'; then
            setfacl -b "$node" 2>/dev/null || true
        fi
    done
    setfacl -b /dev/uinput 2>/dev/null || true
fi
if ! cat /etc/udev/rules.d/*.rules /run/udev/rules.d/*.rules /usr/lib/udev/rules.d/*.rules \
        /lib/udev/rules.d/*.rules 2>/dev/null | grep 'static_node=uinput' | grep -q uaccess; then
    rm -f /run/udev/static_node-tags/uaccess/uinput
fi
udevadm trigger --action=change --subsystem-match=input --property-match=ID_INPUT_KEYBOARD=1 2>/dev/null || true
udevadm trigger --action=change --subsystem-match=misc --sysname-match=uinput 2>/dev/null || true
udevadm settle --timeout=10 2>/dev/null || true
"#;

/// Asked at most once per run: a "no" is not asked again when the key is
/// changed in the settings.
static ASKED: AtomicBool = AtomicBool::new(false);

/// What hushkey may not use in this session.
#[derive(Clone, Copy)]
struct Missing {
    keyboards: bool,
    uinput: bool,
}

impl Missing {
    fn any(self) -> bool {
        self.keyboards || self.uinput
    }

    fn describe(self) -> &'static str {
        match (self.keyboards, self.uinput) {
            (true, true) => "the keyboards and /dev/uinput",
            (true, false) => "the keyboards",
            _ => "/dev/uinput",
        }
    }
}

/// Whether /dev/uinput can be written (hushkey's virtual keyboard).
fn uinput_writable() -> bool {
    std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/uinput")
        .is_ok()
}

/// What is missing that the X server does not make up for: on X11 it
/// reports the key and takes the paste chord (XTEST) itself.
fn missing() -> Missing {
    if xkey::available() {
        return Missing {
            keyboards: false,
            uinput: false,
        };
    }
    Missing {
        keyboards: hotkey::denied(),
        uinput: !uinput_writable(),
    }
}

/// What [`offer`] does about what is `missing`.
#[derive(Debug, PartialEq)]
enum Step {
    Nothing,
    /// The rule is there, and yet: a password would not change that.
    Explain,
    Ask,
}

fn step(missing: Missing, rule_exists: bool) -> Step {
    if !missing.any() {
        Step::Nothing
    } else if rule_exists {
        Step::Explain
    } else {
        Step::Ask
    }
}

/// Where hushkey may not read the keyboards or type on Wayland, ask once
/// whether to allow it, and grant it with the administrator's password.
/// Not asked where the rule is in place already: then it cannot take
/// effect in this session, and a password would not change that. Returns
/// why access is still missing, for the error that may follow.
pub fn offer() -> Option<String> {
    if ASKED.load(Ordering::SeqCst) {
        return None;
    }
    let before = missing();
    match step(before, Path::new(RULE_PATH).exists()) {
        Step::Nothing => return None,
        Step::Explain => {
            ASKED.store(true, Ordering::SeqCst);
            log::line(&format!(
                "access: {RULE_PATH} is in place, yet {} cannot be used in this session",
                before.describe()
            ));
            return Some(format!(
                "{RULE_PATH} allows it only in the session logged in at the computer itself"
            ));
        }
        Step::Ask => ASKED.store(true, Ordering::SeqCst),
    }
    let what = before.describe();
    log::line(&format!(
        "access: hushkey may not use {what} in this session; asking to allow it"
    ));
    if !ask(before) {
        log::line("access: not allowed");
        return None;
    }
    let outcome = match setup::as_root(
        "allowing access to the keyboard",
        &["/bin/sh", "-c", GRANT, "hushkey-access", RULE_PATH],
        Stdio::null(),
    ) {
        Ok(true) => {
            let after = missing();
            if !after.any() {
                log::line(&format!("access: allowed ({RULE_PATH})"));
                return None;
            }
            format!(
                "{RULE_PATH} is in place, yet {} still cannot be used: udev without \
                 `uaccess` (no systemd-logind), or not the session at the computer",
                after.describe()
            )
        }
        Ok(false) => "the password dialog was dismissed".to_string(),
        Err(e) => e,
    };
    log::line(&format!("access: {outcome}"));
    Some(outcome)
}

/// The rule taken away again (uninstalling), with the administrator's
/// password. Nothing to do where it is not there.
pub fn remove_rule() -> Result<(), String> {
    if !Path::new(RULE_PATH).exists() {
        return Ok(());
    }
    let by_hand = format!("remove it with: sudo rm {RULE_PATH}");
    match setup::as_root(
        "removing hushkey's udev rule",
        &["/bin/sh", "-c", REVOKE, "hushkey-access", RULE_PATH],
        Stdio::null(),
    ) {
        Ok(true) if !super::on_path("setfacl") => Err(format!(
            "{RULE_PATH} removed; the access it gave stays until the computer restarts \
             (setfacl, which takes it back, is not installed)"
        )),
        Ok(true) => {
            log::line(&format!("access: {RULE_PATH} removed"));
            Ok(())
        }
        Ok(false) => Err(format!(
            "{RULE_PATH} stays (password dialog dismissed); {by_hand}"
        )),
        Err(e) => Err(format!("{e}; {by_hand}")),
    }
}

/// The question, in a dialog. True: allow.
fn ask(missing: Missing) -> bool {
    let s = strings::current();
    let problem = match (missing.keyboards, missing.uinput) {
        (true, true) => words(
            s,
            "hushkey darf in dieser Wayland-Sitzung weder die Push-to-Talk-Taste lesen \
             noch Text einfügen.",
            "hushkey may neither read the push-to-talk key nor insert text in this \
             Wayland session.",
        ),
        (true, false) => words(
            s,
            "hushkey darf in dieser Wayland-Sitzung die Push-to-Talk-Taste nicht lesen.",
            "hushkey may not read the push-to-talk key in this Wayland session.",
        ),
        _ => words(
            s,
            "hushkey darf in dieser Wayland-Sitzung keinen Text einfügen.",
            "hushkey may not insert text in this Wayland session.",
        ),
    };
    let rest = words(
        s,
        "Unter Wayland liest hushkey die Tastatur selbst und fügt über eine virtuelle \
         Tastatur ein; das erlaubt Linux nur mit Freigabe.\n\n\
         Freigeben? Das Passwort wird einmal abgefragt, neu anmelden ist nicht nötig. \
         Die Freigabe gilt für jeden, der an diesem Computer angemeldet ist, und \
         solange er es ist, für alle seine Programme: Sie könnten dann ebenfalls die \
         Tastatur lesen und Tasten senden. Beim Deinstallieren von hushkey wird sie \
         wieder entfernt.",
        "On Wayland hushkey reads the keyboard itself and pastes through a virtual \
         keyboard, which Linux allows only with permission.\n\n\
         Allow it? The password is asked once; there is no need to log in again. It \
         applies to whoever is logged in at this computer and, while they are, to all \
         their programs: those could then read the keyboard and send keys as well. \
         Uninstalling hushkey takes it back.",
    );
    let dialog = gtk::MessageDialog::new(
        None::<&gtk::Window>,
        gtk::DialogFlags::MODAL,
        gtk::MessageType::Question,
        gtk::ButtonsType::None,
        &format!("{problem} {rest}"),
    );
    dialog.set_title("hushkey");
    dialog.add_button(
        words(s, "Nicht jetzt", "Not now"),
        gtk::ResponseType::Cancel,
    );
    dialog.add_button(words(s, "Freigeben", "Allow"), gtk::ResponseType::Accept);
    let answer = dialog.run();
    dialog.close();
    super::pump();
    answer == gtk::ResponseType::Accept
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// The rule as the script writes it.
    fn rule() -> &'static str {
        let start = GRANT.find("<<'EOF'\n").unwrap() + "<<'EOF'\n".len();
        let end = GRANT[start..].find("\nEOF\n").unwrap();
        &GRANT[start..start + end + 1]
    }

    #[test]
    fn the_rule_comes_between_the_keyboard_ids_and_the_seat_acls() {
        let name = RULE_PATH.rsplit('/').next().unwrap();
        assert!("60-input-id.rules" < name && name < "73-seat-late.rules");
        assert!(rule().contains(r#"ENV{ID_INPUT_KEYBOARD}=="1", TAG+="uaccess""#));
        assert!(rule().contains(r#"KERNEL=="uinput""#));
    }

    #[test]
    fn the_script_writes_the_rule_where_it_is_told() {
        let dir = std::env::temp_dir().join(format!("hushkey-access-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("70-hushkey.rules");
        // Up to the rule only: udev itself is root's.
        let write = &GRANT[..GRANT.find("modprobe").unwrap()];
        let out = Command::new("/bin/sh")
            .args(["-c", write, "hushkey-access"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), rule());
        assert!(!dir.join("70-hushkey.rules.tmp").exists());
        // And taken away again, up to udev.
        let remove = &REVOKE[..REVOKE.find("udevadm").unwrap()];
        let out = Command::new("/bin/sh")
            .args(["-c", remove, "hushkey-access"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_package_removes_the_rule_the_app_writes_and_its_access() {
        let postrm = include_str!("../../../../packaging/linux/postrm");
        assert!(postrm.contains(&format!("rm -f {RULE_PATH}")));
        // The same clean-up in both, as the rule gives it.
        for script in [postrm, REVOKE] {
            for line in [
                "grep -qx 'ID_INPUT_KEYBOARD=1'",
                "setfacl -b /dev/uinput",
                "rm -f /run/udev/static_node-tags/uaccess/uinput",
                "udevadm trigger --action=change --subsystem-match=input \
                 --property-match=ID_INPUT_KEYBOARD=1",
            ] {
                assert!(script.contains(line), "{line}");
            }
        }
    }

    #[test]
    fn asked_only_where_something_is_missing_and_the_rule_is_not_there() {
        let none = Missing {
            keyboards: false,
            uinput: false,
        };
        let keys = Missing {
            keyboards: true,
            uinput: false,
        };
        let typing = Missing {
            keyboards: false,
            uinput: true,
        };
        assert_eq!(step(none, false), Step::Nothing);
        assert_eq!(step(none, true), Step::Nothing);
        assert_eq!(step(keys, false), Step::Ask);
        assert_eq!(step(typing, false), Step::Ask);
        assert_eq!(step(keys, true), Step::Explain);
        assert_eq!(step(typing, true), Step::Explain);
    }

    #[test]
    fn udev_takes_the_rule() {
        // `udevadm verify` came with systemd 254; older udev cannot check.
        let verify = Command::new("udevadm").args(["verify", "--help"]).output();
        if !verify.is_ok_and(|o| o.status.success()) {
            return;
        }
        let dir = std::env::temp_dir().join(format!("hushkey-verify-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("70-hushkey.rules");
        std::fs::write(&path, rule()).unwrap();
        let out = Command::new("udevadm")
            .arg("verify")
            .arg(&path)
            .output()
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(out.status.success(), "{out:?}");
    }
}

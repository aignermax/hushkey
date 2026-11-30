//! hushkey on Windows: a low-level keyboard hook for the key, the clipboard
//! and SendInput to insert, a GDI overlay, the Run key for autostart, and
//! the Win32 message loop the tray lives on.

pub mod autostart;
mod clipboard;
mod elevation;
mod hotkey;
mod insert;
mod overlay;
pub mod setup;

use std::path::Path;
use std::process::ExitCode;
use std::ptr;
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MessageBoxW, MsgWaitForMultipleObjects, PeekMessageW, TranslateMessage,
    IDYES, MB_ICONERROR, MB_OK, MB_YESNO, MSG, PM_REMOVE, QS_ALLINPUT, WM_QUIT,
};

use crate::config;
use crate::log;
pub use elevation::InsertTarget;
pub use hotkey::{forget_press, since_last_seen, KeyEvent};
pub use insert::Restore;
pub use overlay::Overlay;

const VK_CAPITAL: u32 = 0x14;

pub fn init() {
    // Physical pixels everywhere: the overlay sizes itself per monitor.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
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
    let (text, buttons) = match question {
        Some(q) => (
            format!("hushkey could not start:\n\n{message}\n\n{q}"),
            MB_YESNO,
        ),
        None => (format!("hushkey could not start:\n\n{message}"), MB_OK),
    };
    let text: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let title: Vec<u16> = "hushkey".encode_utf16().chain(Some(0)).collect();
    let answer = unsafe {
        MessageBoxW(
            ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            buttons | MB_ICONERROR,
        )
    };
    question.is_some() && answer == IDYES
}

/// True if another hushkey (Rust) already runs in this session. Otherwise
/// the mutex is now ours, its handle kept for the process's life; asking
/// again (an update waits for its predecessor) leaves no handle behind
/// that would keep the mutex alive.
pub fn already_running() -> bool {
    let mutex = if std::env::var_os("HUSHKEY_DATA_DIR").is_some() {
        use sha2::{Digest, Sha256};
        format!(
            "Local\\hushkey-rs-{:x}",
            Sha256::digest(config::state_dir().to_string_lossy().as_bytes())
        )
    } else {
        "Local\\hushkey-rs".to_string()
    };
    let name: Vec<u16> = mutex.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let handle = CreateMutexW(ptr::null(), 0, name.as_ptr());
        let exists = !handle.is_null() && GetLastError() == ERROR_ALREADY_EXISTS;
        if exists {
            CloseHandle(handle);
        }
        exists
    }
}

/// Handle the window messages that are waiting (the tray and its menu live
/// on them). False once the app is asked to quit.
pub fn pump() -> bool {
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            if msg.message == WM_QUIT {
                return false;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    true
}

/// Sleep until a window message arrives, at most `timeout`.
pub fn wait(timeout: Duration) {
    unsafe {
        MsgWaitForMultipleObjects(0, ptr::null(), 0, timeout.as_millis() as u32, QS_ALLINPUT)
    };
}

/// The push-to-talk key, watched while this lives.
pub struct Hotkey(#[allow(dead_code)] hotkey::Hotkey);

impl Hotkey {
    pub fn install(
        key: &str,
        on_key: impl Fn(KeyEvent) + Send + 'static,
    ) -> Result<Hotkey, String> {
        let vk = config::virtual_key(key).ok_or_else(|| format!("unknown key {key:?}"))?;
        hotkey::Hotkey::install(vk, on_key).map(Hotkey)
    }
}

/// The key was only tapped: the hook swallowed it, so Caps Lock still
/// toggles.
pub fn tapped(key: &str) {
    if config::virtual_key(key) == Some(VK_CAPITAL) {
        insert::tap_key(VK_CAPITAL as u16);
    }
}

/// Put `text` into the focused window: pasted (typed if that fails), or
/// typed. Caps Lock is off meanwhile: with it on, some windows (Windows
/// Terminal among them) do not take the paste chord as one, and typed
/// letters would come out inverted.
pub fn insert_into(
    target: InsertTarget,
    text: &str,
    paste: bool,
    restore: bool,
) -> Result<Restore, String> {
    match target.resolve() {
        elevation::Delivery::Clipboard | elevation::Delivery::RustDesk => {
            return copy_for_paste(text, None)
        }
        elevation::Delivery::Elevated(app) => return copy_for_paste(text, Some(app)),
        elevation::Delivery::Automatic => {}
    }
    let caps = insert::caps_lock_on();
    if caps {
        insert::tap_key(VK_CAPITAL as u16);
    }
    let result = insert_as_is(target, text, paste, restore);
    if caps {
        // Queued after the chord (or the typing): it applies once the
        // target has seen them.
        insert::tap_key(VK_CAPITAL as u16);
    }
    result.or_else(|e| {
        log::line(&format!("insert failed ({e}); copying for manual paste"));
        copy_for_paste(text, None).map_err(|copy_error| format!("{e}; {copy_error}"))
    })
}

fn copy_for_paste(text: &str, elevated: Option<String>) -> Result<Restore, String> {
    copy(text.trim_end())?;
    Ok(Restore::ManualPaste(elevated))
}

fn insert_as_is(
    target: InsertTarget,
    text: &str,
    paste: bool,
    restore: bool,
) -> Result<Restore, String> {
    if paste {
        match insert::paste(target, text, restore) {
            Ok(result) => return Ok(result),
            Err(e) => log::line(&format!("paste failed ({e}); typing instead")),
        }
    }
    insert::type_text(target, text).map(|()| Restore::Nothing)
}

/// Put `text` on the clipboard (a history entry the user picked, or a
/// dictation for a window hushkey cannot type into).
pub fn copy(text: &str) -> Result<(), String> {
    clipboard::write_text(text, false)
}

pub fn open_folder(path: &Path) {
    let _ = std::process::Command::new("explorer.exe").arg(path).spawn();
}

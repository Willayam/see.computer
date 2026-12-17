//! The ScreenCaptureKit side, in `native/timeline.m`.

use std::ffi::{c_char, c_void, CStr, CString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::mpsc::Sender;
use std::sync::{Mutex, PoisonError};

use chrono::{DateTime, Local, TimeZone};

use super::store::{self, Event, What};

/// Apps that show secrets in the clear. Their windows are left out of the
/// picture, and no frame is kept until they are.
const HIDDEN_APPS: &[&str] = &[
    "com.1password.1password",
    "com.agilebits.onepassword7",
    "com.apple.Passwords",
    // The popover in the menu bar is its own app.
    "com.apple.Passwords.MenuBarExtra",
    "com.apple.keychainaccess",
    "com.bitwarden.desktop",
    "com.dashlane.dashlanephonefinal",
    "com.lastpass.LastPass",
    "org.keepassxc.keepassxc",
];

/// 16 kHz mono samples of what the Mac plays, and when the first one was played.
pub type Played = (Vec<f32>, DateTime<Local>);

pub struct Capture {
    raw: *mut c_void,
    /// What the callbacks are given. Freed after the capture is closed.
    context: *mut Context,
}

// The native object does all its work on its own queues.
unsafe impl Send for Capture {}
unsafe impl Sync for Capture {}

struct Context {
    /// Taken at close, which is what ends the thread listening to it.
    played: Mutex<Option<Sender<Played>>>,
}

#[derive(Default, serde::Deserialize)]
pub struct State {
    pub screens: usize,
    pub sound: bool,
    pub stopped_by_user: bool,
    pub problem: Option<String>,
}

#[derive(serde::Deserialize)]
pub struct Read {
    pub display: u32,
    pub at_ms: i64,
    pub app: String,
    pub title: String,
    pub text: String,
}

impl Capture {
    pub fn open(played: Sender<Played>) -> Capture {
        let context = Box::into_raw(Box::new(Context {
            played: Mutex::new(Some(played)),
        }));
        let hidden = CString::new(HIDDEN_APPS.join("\n")).expect("no NUL in the list");
        let raw = unsafe { see_timeline_open(on_sound, on_movie, context.cast(), hidden.as_ptr()) };
        Capture { raw, context }
    }

    /// Brings the streams in line with what is wanted. Called every second.
    pub fn tick(&self, block: &Path, screens: bool, sound: bool) {
        if let Ok(block) = CString::new(block.as_os_str().as_bytes()) {
            unsafe { see_timeline_tick(self.raw, block.as_ptr(), screens, sound) };
        }
    }

    pub fn state(&self) -> State {
        crate::snapshot::json(unsafe { see_timeline_state(self.raw) })
    }

    /// The text on each display that changed since it was last read.
    pub fn read(&self) -> Vec<Read> {
        crate::snapshot::json(unsafe { see_timeline_read(self.raw) })
    }

    pub fn close(&self) {
        unsafe {
            see_timeline_close(self.raw);
            (*self.context)
                .played
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.close();
        unsafe {
            see_timeline_release(self.raw);
            drop(Box::from_raw(self.context));
        }
    }
}

pub fn local(ms: i64) -> DateTime<Local> {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .unwrap_or_else(Local::now)
}

extern "C" fn on_sound(context: *mut c_void, samples: *const f32, count: u32, at_ms: i64) {
    let context = unsafe { &*context.cast::<Context>() };
    if samples.is_null() {
        return;
    }
    let samples = unsafe { std::slice::from_raw_parts(samples, count as usize) };
    let played = context
        .played
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(played) = played.as_ref() {
        let _ = played.send((samples.to_vec(), local(at_ms)));
    }
}

extern "C" fn on_movie(_context: *mut c_void, display: u32, path: *const c_char, at_ms: i64) {
    let path = unsafe { CStr::from_ptr(path) }.to_string_lossy();
    let Some((dir, file)) = path.rsplit_once('/') else {
        return;
    };
    // Logged beside the movie even when its first frame is a moment older
    // than the block, so the name always resolves.
    let event = Event {
        at: local(at_ms),
        what: What::Video {
            display,
            file: file.to_owned(),
        },
    };
    if let Err(error) = store::append_in(Path::new(dir), &event) {
        eprintln!("could not log a timeline movie: {error}");
    }
}

pub fn write_m4a(path: &Path, samples: &[f32]) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    match unsafe { see_write_m4a(path.as_ptr(), samples.as_ptr(), samples.len() as u32) } {
        0 => Ok(()),
        status => Err(io::Error::other(format!("AAC encoder returned {status}"))),
    }
}

pub fn screen_locked() -> bool {
    unsafe { see_screen_locked() }
}

pub fn keep_out_of_backups(path: &Path) {
    if let Ok(path) = CString::new(path.as_os_str().as_bytes()) {
        unsafe { see_keep_out_of_backups(path.as_ptr()) };
    }
}

/// Whether macOS lets the app see the screen. `ask` shows the system prompt.
pub fn may_see_screen(ask: bool) -> bool {
    unsafe { CGPreflightScreenCaptureAccess() || (ask && CGRequestScreenCaptureAccess()) }
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}

extern "C" {
    fn see_timeline_open(
        sound: extern "C" fn(*mut c_void, *const f32, u32, i64),
        movie: extern "C" fn(*mut c_void, u32, *const c_char, i64),
        context: *mut c_void,
        hidden_apps: *const c_char,
    ) -> *mut c_void;
    fn see_timeline_tick(handle: *mut c_void, dir: *const c_char, screens: bool, sound: bool);
    fn see_timeline_state(handle: *mut c_void) -> *mut c_char;
    fn see_timeline_read(handle: *mut c_void) -> *mut c_char;
    fn see_timeline_close(handle: *mut c_void);
    fn see_timeline_release(handle: *mut c_void);
    fn see_write_m4a(path: *const c_char, samples: *const f32, count: u32) -> i32;
    fn see_screen_locked() -> bool;
    fn see_keep_out_of_backups(path: *const c_char);
}

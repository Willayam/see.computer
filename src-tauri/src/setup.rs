//! Setup for Microphone, Accessibility, and the speech model, with a test dictation.
//!
//! The window opens at launch if either permission is missing. Its buttons
//! request those permissions. Screen Recording is requested at first use.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tauri::{AppHandle, Emitter, Listener, Manager, WebviewUrl, WebviewWindowBuilder};

use crate::engine::Phase;
use crate::session::{EngineStatus, Msg};
use crate::trigger::Trigger;

const LABEL: &str = "setup";
const POLL: Duration = Duration::from_millis(500);

/// Set by the controller when a dictation lands, so the last step can turn
/// green. Process-wide because the window may open long after the controller.
static DICTATED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    Microphone,
    Accessibility,
    /// Asked for at the first screenshot or clip, not by this window.
    ScreenRecording,
}

const ORDER: [Permission; 2] = [Permission::Microphone, Permission::Accessibility];

/// After the Accessibility prompt, the button opens the Settings pane.
static ACCESSIBILITY_ASKED: AtomicBool = AtomicBool::new(false);

impl Permission {
    pub const ALL: [Self; 3] = [Self::Microphone, Self::Accessibility, Self::ScreenRecording];

    fn id(self) -> &'static str {
        match self {
            Self::Microphone => "microphone",
            Self::Accessibility => "accessibility",
            Self::ScreenRecording => "screen",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Microphone => "Microphone",
            Self::Accessibility => "Accessibility",
            Self::ScreenRecording => "Screen Recording",
        }
    }

    pub fn pane(self) -> &'static str {
        match self {
            Self::Microphone => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
            }
            Self::Accessibility => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            }
            Self::ScreenRecording => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
            }
        }
    }

    pub fn granted(self) -> bool {
        match self {
            Self::Microphone => microphone_granted(),
            Self::Accessibility => crate::paste::accessibility_trusted(false),
            Self::ScreenRecording => crate::recorder::screen_recording_granted(),
        }
    }

    fn asked(self) -> bool {
        if self == Self::Microphone {
            // The microphone reports a refusal, even one from an earlier launch.
            return unsafe { see_microphone_status() } != NOT_DETERMINED;
        }
        ACCESSIBILITY_ASKED.load(Ordering::Relaxed)
    }

    fn request(self) {
        if self.asked() {
            let _ = std::process::Command::new("open").arg(self.pane()).spawn();
            return;
        }
        match self {
            Self::Microphone => unsafe { see_microphone_request() },
            Self::Accessibility => {
                ACCESSIBILITY_ASKED.store(true, Ordering::Relaxed);
                crate::paste::accessibility_trusted(true);
            }
            Self::ScreenRecording => {}
        }
    }
}

const NOT_DETERMINED: i32 = 0;
const AUTHORIZED: i32 = 3;

extern "C" {
    fn see_microphone_status() -> i32;
    fn see_microphone_request();
    fn see_activate_app();
}

/// Opening the stream before consent would put the system prompt at launch,
/// ahead of the window that explains it.
pub fn microphone_granted() -> bool {
    unsafe { see_microphone_status() == AUTHORIZED }
}

pub fn note_dictation() {
    DICTATED.store(true, Ordering::Relaxed);
}

/// How many permissions hold-to-talk still needs. Queried live, so granting
/// one clears it on the next menu open.
pub fn missing() -> usize {
    ORDER
        .iter()
        .filter(|permission| !permission.granted())
        .count()
}

#[derive(Clone, serde::Serialize)]
struct Row {
    id: &'static str,
    granted: bool,
    asked: bool,
}

#[derive(Clone, serde::Serialize)]
struct State {
    rows: Vec<Row>,
    trigger: &'static str,
    dictated: bool,
    model: Model,
}

#[derive(Clone, serde::Serialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
enum Model {
    Downloading { pct: Option<u8> },
    Offline,
    Preparing,
    Ready,
    Failed,
}

fn state(trigger: &Mutex<Trigger>, status: &Mutex<EngineStatus>) -> State {
    let model = match *status.lock().unwrap_or_else(PoisonError::into_inner) {
        EngineStatus::Loading {
            phase: Phase::Downloading,
            pct,
        } => Model::Downloading { pct },
        EngineStatus::Loading {
            phase: Phase::Offline,
            ..
        } => Model::Offline,
        EngineStatus::Loading { .. } => Model::Preparing,
        EngineStatus::Ready => Model::Ready,
        EngineStatus::Broken => Model::Failed,
    };
    State {
        rows: ORDER
            .iter()
            .map(|permission| Row {
                id: permission.id(),
                granted: permission.granted(),
                asked: permission.asked(),
            })
            .collect(),
        trigger: trigger
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .label(),
        dictated: DICTATED.load(Ordering::Relaxed),
        model,
    }
}

/// Wires the window's buttons and opens it if hold-to-talk cannot work yet.
pub fn install(
    app: &AppHandle,
    trigger: Arc<Mutex<Trigger>>,
    status: Arc<Mutex<EngineStatus>>,
    tx: Sender<Msg>,
) {
    let acting = app.clone();
    app.listen_any("setup-action", move |event| {
        let id = event.payload().trim_matches('"');
        if id == "done" {
            if let Some(window) = acting.get_webview_window(LABEL) {
                let _ = window.close();
            }
            return;
        }
        if id == "retry-model" {
            let _ = tx.send(Msg::RetryEngine);
            return;
        }
        if let Some(permission) = ORDER.iter().find(|permission| permission.id() == id) {
            permission.request();
        }
    });

    // Polled rather than observed: macOS posts no notification when a privacy
    // toggle changes, and the page should tick the moment the user flips one.
    let polling = app.clone();
    let spawned = std::thread::Builder::new()
        .name("see-setup-poll".to_owned())
        .spawn(move || loop {
            if polling.get_webview_window(LABEL).is_some() {
                let _ = polling.emit_to(LABEL, "setup", state(&trigger, &status));
            }
            std::thread::sleep(POLL);
        });
    if let Err(error) = spawned {
        eprintln!("could not start setup poll: {error}");
    }

    if missing() > 0 {
        show(app);
    }
}

/// Opens the window, or brings it forward if it is already open.
pub fn show(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(LABEL) {
        let _ = window.show();
        let _ = window.set_focus();
        unsafe { see_activate_app() };
        return;
    }
    let built = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("setup.html".into()))
        .title("Set up see.computer")
        .inner_size(460.0, 580.0)
        .resizable(false)
        .minimizable(false)
        .maximizable(false)
        .center()
        .focused(true)
        .build();
    match built {
        Ok(_) => unsafe { see_activate_app() },
        Err(error) => eprintln!("could not open setup window: {error}"),
    }
}

//! The Settings window, and the preferences it changes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, PoisonError};

use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_autostart::ManagerExt;

use crate::config::Config;
use crate::history::History;
use crate::pill::{Notice, PillEvent};
use crate::setup::Permission;
use crate::sync::{Status, Sync};
use crate::timeline::{self, Timeline};
use crate::trigger::{self, Trigger};

const LABEL: &str = "settings";
const TRIGGERS: [Trigger; 3] = [Trigger::Fn, Trigger::LeftOption, Trigger::RightOption];
const ICLOUD_SETTINGS: &str = "x-apple.systempreferences:com.apple.preferences.AppleIDPrefPane";
const FILES_SETTINGS: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders";

/// Everything the window can read and change.
#[derive(Clone)]
pub struct Settings {
    pub trigger: Arc<Mutex<Trigger>>,
    pub pill: Sender<PillEvent>,
    pub history: History,
    pub sync: Sync,
    pub sharing: crate::sharing::Sharing,
    pub updater: crate::updater::Updater,
    pub meeting_autostart: Arc<AtomicBool>,
    pub cloud: Arc<AtomicBool>,
    pub timeline: Timeline,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    trigger: Trigger,
    triggers: Vec<(Trigger, &'static str)>,
    /// A macOS shortcut that answers the same Globe taps, and how to stop it.
    trigger_warning: Option<&'static str>,
    open_at_login: bool,
    sync: bool,
    sync_status: String,
    /// The sync status names something only System Settings can fix.
    sync_blocked: bool,
    history: bool,
    cloud: bool,
    meetings: bool,
    sharing: bool,
    sharing_status: String,
    timeline: bool,
    timeline_status: String,
    timeline_problem: Option<String>,
    timeline_paused: bool,
    /// How much the timeline holds and since when, once it holds anything.
    timeline_kept: Option<String>,
    missing_permissions: Vec<&'static str>,
    version: String,
    update: String,
}

/// One switch in the window, by the name `View` gives it.
#[derive(serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Switch {
    OpenAtLogin,
    Sync,
    History,
    Cloud,
    Meetings,
    Sharing,
    Timeline,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    FixTrigger,
    FixSync,
    FixPermissions,
    RetryUploads,
    RemoveLastLink,
    Update,
    ShowFiles,
    PauseTimeline,
    ResumeTimeline,
    ShowTimeline,
    EraseTimeline,
}

impl Settings {
    pub fn trigger(&self) -> Trigger {
        *self.trigger.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Only Globe shares its taps with macOS; the Option keys have nothing
    /// bound to a bare tap.
    pub fn globe_claim(&self) -> Option<trigger::GlobeClaim> {
        (self.trigger() == Trigger::Fn)
            .then(trigger::globe_claim)
            .flatten()
    }

    fn save(&self) {
        let config = Config {
            trigger: self.trigger(),
            history: self.history.enabled(),
            sharing: self.sharing.enabled(),
            meeting_autostart: self.meeting_autostart.load(Ordering::Relaxed),
            cloud: self.cloud.load(Ordering::Relaxed),
            timeline: self.timeline.enabled(),
            sync: self.sync.enabled(),
        };
        if let Err(error) = config.save() {
            eprintln!("could not save preferences: {error}");
        }
    }

    fn view(&self, app: &AppHandle) -> View {
        let status = self.sync.status();
        let timeline = self.timeline.status();
        View {
            trigger: self.trigger(),
            triggers: TRIGGERS.map(|trigger| (trigger, trigger.label())).to_vec(),
            trigger_warning: self.globe_claim().map(trigger::GlobeClaim::hint),
            open_at_login: app.autolaunch().is_enabled().unwrap_or_else(|error| {
                eprintln!("could not read open-at-login status: {error}");
                false
            }),
            sync: self.sync.enabled(),
            sync_status: if self.sync.enabled() && !self.history.enabled() {
                "Paused while history is off".to_owned()
            } else {
                sync_status(&status)
            },
            sync_blocked: matches!(status, Status::NoICloud | Status::Denied),
            history: self.history.enabled(),
            cloud: self.cloud.load(Ordering::Relaxed),
            meetings: self.meeting_autostart.load(Ordering::Relaxed),
            sharing: self.sharing.enabled(),
            sharing_status: self.sharing.status(),
            timeline: timeline.enabled,
            timeline_status: timeline_status(&timeline, crate::setup::microphone_granted()),
            timeline_paused: timeline.paused_until.is_some(),
            timeline_kept: timeline.since.map(|since| {
                let size = match timeline.bytes {
                    bytes if bytes < 1_000_000_000 => format!("{} MB", bytes / 1_000_000),
                    bytes => format!("{:.1} GB", bytes as f64 / 1e9),
                };
                format!("{size} since {}", since.format("%-d %b"))
            }),
            timeline_problem: timeline.problem,
            missing_permissions: Permission::ALL
                .into_iter()
                .filter(|permission| !permission.granted())
                .map(Permission::name)
                .collect(),
            version: app.package_info().version.to_string(),
            update: self.updater.label(),
        }
    }

    fn switch(&self, app: &AppHandle, switch: &Switch, on: bool) -> Result<(), String> {
        match switch {
            Switch::OpenAtLogin => {
                let login = app.autolaunch();
                let result = if on { login.enable() } else { login.disable() };
                return result.map_err(|error| error.to_string());
            }
            Switch::Sync => self.sync.set_enabled(on),
            Switch::History => self.history.set_enabled(on),
            Switch::Cloud => self.cloud.store(on, Ordering::Relaxed),
            Switch::Meetings => self.meeting_autostart.store(on, Ordering::Relaxed),
            Switch::Sharing => self.sharing.set_enabled(on),
            Switch::Timeline => self.timeline.set_enabled(on),
        }
        self.save();
        Ok(())
    }

    fn act(&self, app: &AppHandle, action: &Action) {
        match action {
            Action::FixTrigger => {
                if let Some(claim) = self.globe_claim() {
                    open(claim.settings_url());
                }
            }
            Action::FixSync => open(match self.sync.status() {
                Status::NoICloud => ICLOUD_SETTINGS,
                _ => FILES_SETTINGS,
            }),
            Action::FixPermissions => {
                if crate::setup::missing() > 0 {
                    crate::setup::show(app);
                } else {
                    open(Permission::ScreenRecording.pane());
                }
            }
            Action::RetryUploads => self.sharing.retry(),
            Action::RemoveLastLink => self.sharing.revoke_latest(),
            Action::Update => {
                if self.updater.ready() {
                    self.updater.install();
                } else {
                    self.updater.check();
                }
            }
            Action::ShowFiles => open(crate::paths::documents()),
            Action::PauseTimeline => self.timeline.pause(Some(chrono::Duration::hours(1))),
            Action::ResumeTimeline => self.timeline.pause(None),
            Action::ShowTimeline => open(crate::paths::timeline()),
            Action::EraseTimeline => {
                self.timeline.erase();
                let _ = self.pill.send(PillEvent::Flash(Notice::Info(
                    "Timeline deleted".to_owned(),
                )));
            }
        }
    }
}

/// What the timeline records, or why it records nothing right now.
fn timeline_status(status: &timeline::Status, mic: bool) -> String {
    match (status.enabled, status.paused_until) {
        (false, _) => "Screens, microphone and system audio, kept on this Mac".to_owned(),
        (true, Some(until)) => format!("Paused until {}", until.format("%H:%M")),
        (true, None) => {
            let mut parts = match status.screens {
                0 => Vec::new(),
                1 => vec!["1 screen".to_owned()],
                count => vec![format!("{count} screens")],
            };
            // The window is drawn before the streams are up.
            let starting = parts.is_empty() && !status.sound && status.problem.is_none();
            parts.extend(mic.then(|| "microphone".to_owned()));
            parts.extend(status.sound.then(|| "system audio".to_owned()));
            if starting {
                "Starting…".to_owned()
            } else if parts.is_empty() {
                "Nothing is being recorded".to_owned()
            } else {
                format!("Recording {}", parts.join(", "))
            }
        }
    }
}

fn sync_status(status: &Status) -> String {
    match status {
        Status::Off => "See every dictation on all your Macs, through iCloud Drive".to_owned(),
        Status::NoICloud => "Turn on iCloud Drive to sync".to_owned(),
        Status::Denied => "macOS is blocking access to iCloud Drive".to_owned(),
        Status::Working => "Syncing…".to_owned(),
        Status::Current { macs: 0 } => "On. Turn it on for your other Macs too".to_owned(),
        Status::Current { macs: 1 } => "Up to date with 1 other Mac".to_owned(),
        Status::Current { macs } => format!("Up to date with {macs} other Macs"),
    }
}

pub fn open(path: impl AsRef<std::ffi::OsStr>) {
    let _ = std::process::Command::new("open").arg(path).spawn();
}

/// Async so the window never waits on the main thread, which draws the panel.
#[tauri::command]
pub async fn settings_load(app: AppHandle, settings: State<'_, Settings>) -> Result<View, ()> {
    Ok(settings.view(&app))
}

#[tauri::command]
pub async fn settings_switch(
    app: AppHandle,
    settings: State<'_, Settings>,
    switch: Switch,
    on: bool,
) -> Result<View, String> {
    settings.switch(&app, &switch, on)?;
    Ok(settings.view(&app))
}

#[tauri::command]
pub async fn settings_trigger(
    app: AppHandle,
    settings: State<'_, Settings>,
    trigger: Trigger,
) -> Result<View, ()> {
    *settings
        .trigger
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = trigger;
    settings.save();
    let _ = settings
        .pill
        .send(PillEvent::Flash(Notice::TriggerChanged(trigger.gestures())));
    Ok(settings.view(&app))
}

#[tauri::command]
pub async fn settings_act(
    app: AppHandle,
    settings: State<'_, Settings>,
    action: Action,
) -> Result<View, ()> {
    settings.act(&app, &action);
    Ok(settings.view(&app))
}

#[tauri::command]
pub async fn settings_open(app: AppHandle) {
    let opening = app.clone();
    let _ = app.run_on_main_thread(move || show(&opening));
}

/// Opens the window, or brings it forward if it is already open.
pub fn show(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(LABEL) {
        let _ = window.show();
        let _ = window.set_focus();
        crate::library::activate(app);
        return;
    }
    match WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("settings.html".into()))
        .title("Settings")
        .inner_size(480.0, 640.0)
        .resizable(false)
        .minimizable(false)
        .maximizable(false)
        .center()
        .focused(true)
        .build()
    {
        Ok(window) => {
            crate::library::hand_back_on_close(app, &window);
            crate::library::activate(app);
        }
        Err(error) => eprintln!("could not open Settings: {error}"),
    }
}

//! Menu-bar icon, and the state the glass panel is drawn from.

use std::sync::{mpsc::Sender, Arc, Mutex, PoisonError};
use tauri::tray::{MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::AppHandle;

use crate::meeting::controller::Status;
use crate::meeting::recorder::{Ask, Call};
use crate::menu::{self, Row};
use crate::pill::{Notice, PillEvent};
use crate::recents::{self, Payload};
use crate::session::{EngineStatus, Msg};
use crate::settings::Settings;
use crate::tally::Tally;
use crate::timeline;
use crate::trigger::Trigger;

/// How far back "Copy the last 5 minutes" reaches.
const TIMELINE_TAKE: chrono::Duration = chrono::Duration::minutes(5);
const HEARD_IDS: [&str; 5] = ["heard-0", "heard-1", "heard-2", "heard-3", "heard-4"];
const RECENT_IDS: [&str; 5] = ["recent-0", "recent-1", "recent-2", "recent-3", "recent-4"];
const WARNING: &str = "exclamationmark.triangle.fill";
const RECORD: &str = "record.circle";

/// Everything the panel is drawn from and everything a pick needs. Rust owns
/// the whole menu state; the recent-row payloads live here so the native side
/// only ever sees the five static `recent-*` ids.
#[derive(Clone)]
struct Panel {
    app: AppHandle,
    inbox: Sender<Msg>,
    pill: Sender<PillEvent>,
    settings: Settings,
    saved: crate::saved::Saved,
    meetings: crate::meeting::controller::Meetings,
    status: Arc<Mutex<EngineStatus>>,
    payloads: Arc<Mutex<Vec<Payload>>>,
    /// The words behind the heard entries, as last drawn.
    heard: Arc<Mutex<Vec<String>>>,
    /// The recents as last read. They live in ~/Documents, which iCloud
    /// evicts under disk pressure, and one evicted day file held the main
    /// thread for 5 s. So the panel draws this copy and pokes `reread`.
    recents: Arc<Mutex<Vec<recents::Recent>>>,
    reread: Sender<()>,
}

pub struct Wiring {
    pub inbox: Sender<Msg>,
    pub pill: Sender<PillEvent>,
    pub settings: Settings,
    pub saved: crate::saved::Saved,
    pub status: Arc<Mutex<EngineStatus>>,
    pub meetings: crate::meeting::controller::Meetings,
}

pub fn install(app: &AppHandle, wiring: Wiring) -> tauri::Result<()> {
    let Wiring {
        inbox,
        pill,
        settings,
        saved,
        status,
        meetings,
    } = wiring;
    let (reread, pokes) = std::sync::mpsc::channel::<()>();
    let panel = Panel {
        app: app.clone(),
        inbox,
        pill,
        settings,
        saved,
        meetings,
        status,
        payloads: Arc::new(Mutex::new(Vec::new())),
        heard: Arc::default(),
        recents: Arc::new(Mutex::new(Vec::new())),
        reread,
    };
    let reader = panel.clone();
    crate::qos::spawn("see-recents", crate::qos::Class::Upkeep, move || {
        while pokes.recv().is_ok() {
            while pokes.try_recv().is_ok() {}
            let fresh = recents::recent(&reader.settings.history, RECENT_IDS.len());
            let changed = {
                let mut slot = reader
                    .recents
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let changed = slot
                    .iter()
                    .map(recents::Recent::row)
                    .ne(fresh.iter().map(recents::Recent::row));
                *slot = fresh;
                changed
            };
            if changed {
                let panel = reader.clone();
                let _ = reader
                    .app
                    .run_on_main_thread(move || menu::refresh(&panel.main_rows()));
            }
        }
    });
    let _ = panel.reread.send(());
    let picked = panel.clone();
    menu::on_pick(move |id| picked.pick(id));
    let watched = panel.clone();
    panel.meetings.watch(move || {
        let _ = watched.reread.send(());
        let panel = watched.clone();
        let _ = watched
            .app
            .run_on_main_thread(move || menu::refresh(&panel.main_rows()));
    });

    let synced = panel.clone();
    panel.settings.sync.watch(move || {
        let _ = synced.reread.send(());
    });

    let image = tauri::image::Image::from_bytes(include_bytes!("../icons/tray.png"))?;
    TrayIconBuilder::with_id("main")
        .icon(image)
        .icon_as_template(true)
        .tooltip("see.computer")
        .on_tray_icon_event(move |_tray, event| {
            if let TrayIconEvent::Click {
                button_state: MouseButtonState::Down,
                ..
            } = event
            {
                let _ = panel.reread.send(());
                panel.settings.sync.poke();
                menu::toggle(&panel.main_rows());
            }
        })
        .build(app)?;
    Ok(())
}

impl Panel {
    fn main_rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        rows.extend(self.problem_rows());
        if self.settings.updater.ready() {
            rows.push(item(
                "update",
                &self.settings.updater.label(),
                Some("arrow.down.circle"),
            ));
        }
        // Words a slow engine still owes. App Support is local, so counting
        // here cannot stall the main thread the way ~/Documents can.
        let saved = self.saved.list().len();
        if saved > 0 {
            let label = match saved {
                1 => "Transcribe 1 saved dictation".to_owned(),
                count => format!("Transcribe {count} saved dictations"),
            };
            rows.push(item("saved-retry", &label, Some("arrow.clockwise")));
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        // A running recording is news and goes on top; the offer to start one
        // waits with the other actions.
        let mut meeting = meeting_rows(&self.meetings.status(), now_ms);
        if matches!(self.meetings.status(), Status::Recording { .. }) {
            rows.append(&mut meeting);
        }
        if !rows.is_empty() {
            rows.push(Row::Separator);
        }

        let recents = self.recents.lock().unwrap_or_else(PoisonError::into_inner);
        if recents.is_empty() {
            // The native panel draws the globe as the SF Symbol on the key.
            let key = match self.settings.trigger() {
                Trigger::Fn => "🌐",
                other => other.label(),
            };
            rows.push(Row::Hint(format!("Hold {key} to dictate")));
        }
        rows.extend(recent_rows(&recents, chrono::Local::now()));
        let payloads = recents
            .iter()
            .map(|recent| recent.payload.clone())
            .collect();
        drop(recents);
        *self.payloads.lock().unwrap_or_else(PoisonError::into_inner) = payloads;

        rows.push(Row::Separator);
        rows.append(&mut meeting);
        rows.push(item("library", "Library", Some("books.vertical")));
        rows.push(Row::Separator);
        let stats = self.settings.history.words();
        let heard = self.settings.timeline.heard();
        rows.push(Row::Footer {
            id: "statistics",
            stats: stats.map_or_else(String::new, |tally| {
                stats_line(&tally, chrono::Local::now().date_naive())
            }),
            more: more_actions(
                &self.settings.timeline.status(),
                &heard,
                self.settings.sharing.enabled(),
            ),
        });
        *self.heard.lock().unwrap_or_else(PoisonError::into_inner) = heard;
        rows
    }

    /// One problem, highest priority wins: unfinished setup, then a macOS
    /// shortcut that answers the same Globe taps, then a broken model, then
    /// model loading.
    fn problem_rows(&self) -> Vec<Row> {
        let missing = crate::setup::missing();
        if missing > 0 {
            let label = match missing {
                1 => "Finish setup · 1 permission left".to_owned(),
                count => format!("Finish setup · {count} permissions left"),
            };
            return vec![item("setup", &label, Some(WARNING))];
        }
        if let Some(claim) = self.settings.globe_claim() {
            return vec![
                item("globe-claim", claim.label(), Some(WARNING)),
                Row::Hint(claim.hint().to_owned()),
            ];
        }
        let status = self
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if status == EngineStatus::Broken {
            return vec![item(
                "retry",
                "Speech model missing. Download again",
                Some(WARNING),
            )];
        }
        if let EngineStatus::Loading { phase, pct } = status {
            let label = match (phase, pct) {
                (crate::engine::Phase::Downloading, Some(pct)) => {
                    format!("Downloading model · {pct}%")
                }
                (crate::engine::Phase::Offline, _) => {
                    "Waiting for internet to download the model".to_owned()
                }
                _ => "Preparing model…".to_owned(),
            };
            return vec![item("", &label, Some("arrow.down.circle"))];
        }
        Vec::new()
    }

    fn pick(&self, id: &str) {
        if let Some(index) = RECENT_IDS.iter().position(|recent_id| *recent_id == id) {
            self.pick_recent(index);
            return;
        }
        if let Some(index) = HEARD_IDS.iter().position(|heard_id| *heard_id == id) {
            let heard = self.heard.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(text) = heard.get(index) {
                self.copy(text.clone());
            }
            return;
        }
        match id {
            "timeline-copy" => self.copy_timeline(),
            "timeline-pause" => self
                .settings
                .timeline
                .pause(Some(chrono::Duration::hours(1))),
            "timeline-resume" => self.settings.timeline.pause(None),
            "meeting" => self.meetings.toggle(),
            "meeting-hear-again" => self.meetings.hear(Ask::Again),
            "meeting-hear-wider" => self.meetings.hear(Ask::Wider),
            "update" => self.settings.updater.install(),
            "globe-claim" => {
                if let Some(claim) = self.settings.globe_claim() {
                    crate::settings::open(claim.settings_url());
                }
            }
            "setup" => crate::setup::show(&self.app),
            "retry" => {
                let _ = self.inbox.send(Msg::RetryEngine);
            }
            "saved-retry" => {
                let _ = self.inbox.send(Msg::RetrySaved);
            }
            "library" => crate::library::show(&self.app, None),
            "statistics" => crate::library::show(&self.app, Some("words".to_owned())),
            "settings" => crate::settings::show(&self.app),
            "quit" => self.app.exit(0),
            _ => {}
        }
    }

    fn pick_recent(&self, index: usize) {
        let Some(payload) = self
            .payloads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(index)
            .cloned()
        else {
            return;
        };
        match payload.pick() {
            recents::Pick::Copy(text) => self.copy(text),
            recents::Pick::Library(id) => crate::library::show(&self.app, Some(id)),
        }
    }

    fn copy(&self, text: String) {
        match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text)) {
            Ok(()) => {
                let _ = self.pill.send(PillEvent::Flash(Notice::Copied));
            }
            Err(error) => eprintln!("could not copy from the menu: {error}"),
        }
    }

    /// Packages the last few minutes as a take, shares it when recordings are
    /// shared, and puts what a take would have pasted on the clipboard.
    fn copy_timeline(&self) {
        let (sharing, pill) = (self.settings.sharing.clone(), self.pill.clone());
        let _ = pill.send(PillEvent::Flash(Notice::Info(
            "Packaging the last 5 minutes".to_owned(),
        )));
        crate::qos::spawn("see-timeline-take", crate::qos::Class::Engine, move || {
            let now = chrono::Local::now();
            let result = timeline::take(now - TIMELINE_TAKE, now, &sharing).and_then(|paste| {
                arboard::Clipboard::new()
                    .and_then(|mut clipboard| clipboard.set_text(paste))
                    .map_err(|error| error.to_string())
            });
            let _ = pill.send(PillEvent::Flash(match result {
                Ok(()) => Notice::Copied,
                Err(error) => Notice::Info(error),
            }));
        });
    }
}

/// What the three dots open. While the timeline holds anything, the quickest
/// ways to get it back out come first: the last five minutes as a take, and
/// the last things the microphone heard. Settings and Quit always end it.
fn more_actions(
    timeline: &timeline::Status,
    heard: &[String],
    shared: bool,
) -> Vec<(&'static str, String)> {
    let rule = || ("", "-".to_owned());
    let mut more = Vec::new();
    if timeline.since.is_some() {
        let title = if shared {
            "Share a link to the last 5 minutes"
        } else {
            "Copy the last 5 minutes"
        };
        more.push(("timeline-copy", title.to_owned()));
    }
    if timeline.enabled {
        more.push(if timeline.paused_until.is_some() {
            ("timeline-resume", "Resume the timeline".to_owned())
        } else {
            ("timeline-pause", "Pause the timeline for 1 hour".to_owned())
        });
    }
    if timeline.since.is_some() && !heard.is_empty() {
        more.push(rule());
        more.push(("", "Heard just now. Click to copy".to_owned()));
        more.extend(HEARD_IDS.iter().zip(heard).map(|(id, text)| {
            // One line each: the entries travel as lines, and a menu grows as
            // wide as its longest title.
            let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let title = match words.char_indices().nth(48) {
                Some((end, _)) => format!("{}…", &words[..end]),
                None => words,
            };
            (*id, title)
        }));
    }
    if !more.is_empty() {
        more.push(rule());
    }
    more.push(("settings", "Settings…".to_owned()));
    more.push(("quit", "Quit see.computer".to_owned()));
    more
}

fn item(id: &'static str, label: &str, symbol: Option<&'static str>) -> Row {
    Row::Item {
        id,
        label: label.to_owned(),
        symbol,
    }
}

/// The newest words in full, then one line for each older item. Without any
/// words to copy, every item is a line.
fn recent_rows(recents: &[recents::Recent], now: chrono::DateTime<chrono::Local>) -> Vec<Row> {
    let mut rows = Vec::new();
    for (recent, id) in recents.iter().zip(RECENT_IDS) {
        if let (0, Some(words)) = (rows.len(), recent.words()) {
            rows.push(Row::Latest {
                id,
                text: words.split_whitespace().collect::<Vec<_>>().join(" "),
                note: recent.age(now),
            });
            if recents.len() > 1 {
                rows.push(Row::Separator);
            }
            continue;
        }
        let (label, symbol) = recent.row();
        rows.push(Row::Recent {
            id,
            label,
            note: recent.time(now),
            symbol,
        });
    }
    rows
}

/// The word counts, small and last because nobody opens the menu for them.
/// Empty until there is something to count.
fn stats_line(tally: &Tally, today: chrono::NaiveDate) -> String {
    if tally.total().words == 0 {
        return String::new();
    }
    format!(
        "{} today · {} last 7d",
        compact(tally.on(today).words),
        compact(tally.since(today - chrono::Days::new(6)).words)
    )
}

/// 8100 as "8.1k", so a count never outgrows its corner.
fn compact(value: u64) -> String {
    let (scaled, unit) = match value {
        0..1_000 => return value.to_string(),
        1_000..1_000_000 => (value as f64 / 1_000.0, "k"),
        _ => (value as f64 / 1_000_000.0, "M"),
    };
    if scaled < 9.95 {
        format!("{scaled:.1}{unit}")
    } else {
        format!("{scaled:.0}{unit}")
    }
}

/// The meeting row, and under a recording that hears only the microphone,
/// the ways to bring in the other side. Taking in every app's audio is
/// always a row the user picks and never something a failed lookup does.
fn meeting_rows(status: &Status, now_ms: i64) -> Vec<Row> {
    let (app, started_ms, call) = match status {
        Status::Idle => return vec![item("meeting", "Record a meeting", Some(RECORD))],
        Status::Offered(app) => {
            return vec![item(
                "meeting",
                &format!("Record {} meeting", app.name),
                Some(RECORD),
            )]
        }
        Status::Recording {
            app,
            started_ms,
            call,
        } => (app, started_ms, call),
    };
    let minutes = now_ms.saturating_sub(*started_ms) / 60_000;
    let duration = if minutes == 0 {
        "under 1 min".to_owned()
    } else {
        format!("{minutes} min")
    };
    let mut rows = vec![item(
        "meeting",
        &format!("Stop recording · {duration}"),
        Some("stop.circle.fill"),
    )];
    match (call, app) {
        (Call::Recorded(_), _) => {}
        (Call::Missing(_), Some(app)) => {
            rows.push(Row::Hint(format!(
                "{} audio is not being recorded",
                app.name
            )));
            rows.push(item(
                "meeting-hear-again",
                &format!("Retry {} audio", app.name),
                Some("arrow.clockwise"),
            ));
            rows.push(item(
                "meeting-hear-wider",
                "Record all system audio",
                Some("speaker.wave.2"),
            ));
        }
        (Call::Missing(_), None) => {
            rows.push(Row::Hint("System audio is not being recorded".to_owned()));
            rows.push(item(
                "meeting-hear-again",
                "Retry system audio",
                Some("arrow.clockwise"),
            ));
        }
    }
    rows
}

#[cfg(test)]
mod meeting_tests {
    use super::*;
    use crate::meeting::folder::Scope;

    fn recording(app: Option<&str>, call: Call) -> Status {
        Status::Recording {
            app: app.map(|bundle| crate::meeting::app_for(bundle).unwrap()),
            started_ms: 0,
            call,
        }
    }

    fn ids(rows: &[Row]) -> Vec<&str> {
        rows.iter()
            .filter_map(|row| match row {
                Row::Item { id, .. } => Some(*id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_recording_without_the_other_side_offers_how_to_get_it() {
        let whole = meeting_rows(
            &recording(Some("us.zoom.xos"), Call::Recorded(Scope::App)),
            125_000,
        );
        assert_eq!(
            whole,
            [item(
                "meeting",
                "Stop recording · 2 min",
                Some("stop.circle.fill")
            )]
        );

        let missing = Call::Missing("Zoom has no audio to record yet".into());
        let alone = meeting_rows(&recording(Some("us.zoom.xos"), missing.clone()), 0);
        assert_eq!(
            ids(&alone),
            ["meeting", "meeting-hear-again", "meeting-hear-wider"]
        );
        assert_eq!(
            alone[1],
            Row::Hint("Zoom audio is not being recorded".into())
        );
        assert_eq!(
            alone[2],
            item(
                "meeting-hear-again",
                "Retry Zoom audio",
                Some("arrow.clockwise")
            )
        );

        let by_hand = meeting_rows(&recording(None, missing), 0);
        assert_eq!(ids(&by_hand), ["meeting", "meeting-hear-again"]);
        assert_eq!(
            by_hand[1],
            Row::Hint("System audio is not being recorded".into())
        );
    }
}

#[cfg(test)]
mod stats_tests {
    use super::*;
    use crate::tally::Count;

    #[test]
    fn the_three_dots_lead_with_the_timeline_only_while_it_holds_something() {
        let titles = |status: &timeline::Status, heard: &[&str]| {
            let heard: Vec<_> = heard.iter().map(|text| (*text).to_owned()).collect();
            more_actions(status, &heard, false)
                .into_iter()
                .map(|(id, title)| format!("{id}={title}"))
                .collect::<Vec<_>>()
        };
        let mut status = timeline::Status::default();
        assert_eq!(
            titles(&status, &["never shown"]),
            ["settings=Settings…", "quit=Quit see.computer"]
        );

        status.enabled = true;
        status.since = chrono::NaiveDate::from_ymd_opt(2026, 12, 3);
        assert_eq!(
            titles(&status, &["two\twords\nhere"]),
            [
                "timeline-copy=Copy the last 5 minutes",
                "timeline-pause=Pause the timeline for 1 hour",
                "=-",
                "=Heard just now. Click to copy",
                "heard-0=two words here",
                "=-",
                "settings=Settings…",
                "quit=Quit see.computer",
            ]
        );
    }

    #[test]
    fn the_counts_are_short_and_wait_for_words() {
        let today: chrono::NaiveDate = "2026-12-15".parse().unwrap();
        let mut tally = Tally::default();
        assert_eq!(stats_line(&tally, today), "");

        let said = |words| Count {
            words,
            dictations: 1,
            ..Count::default()
        };
        tally.days.insert(today, said(640));
        tally.days.insert(today - chrono::Days::new(6), said(7_460));
        tally.days.insert(today - chrono::Days::new(7), said(9_000));
        assert_eq!(stats_line(&tally, today), "640 today · 8.1k last 7d");

        for (value, text) in [
            (999, "999"),
            (1_000, "1.0k"),
            (9_949, "9.9k"),
            (9_950, "10k"),
            (96_200, "96k"),
            (1_250_000, "1.2M"),
        ] {
            assert_eq!(compact(value), text);
        }
    }
}

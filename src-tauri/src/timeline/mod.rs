//! The always-on record of what this Mac saw and heard, kept on this Mac only.
//!
//! One supervisor thread owns the recording. It brings the capture in line with
//! what the user wants every second, moves it to a new folder every five
//! minutes, and deletes the oldest media when the timeline outgrows its share
//! of the disk. Sound goes through a gate that drops silence, then to a
//! transcriber with its own engine. A reader thread runs OCR on screens that
//! changed. Nothing here is on the path of a dictation.

mod listen;
mod look;
mod native;
mod prune;
pub mod show;
pub mod store;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};

use crate::mic::{self, StreamingResampler};
use crate::qos::{self, Class};
use crate::session::Msg;

use listen::{Gate, Transcriber};
use native::Capture;
use prune::Limits;
use store::{Event, Source, What};

const TICK: Duration = Duration::from_secs(1);
/// A dead input stream is replaced this soon, so the user does not have to
/// press the key to bring the microphone back.
const MIC_CHECK: Duration = Duration::from_secs(5);
/// A run reads the size of every file, 1.7 s for half a year of text.
const PRUNE_EVERY: Duration = Duration::from_secs(5 * 60);
const GB: u64 = 1_000_000_000;
const LIMITS: Limits = Limits {
    total: 20 * GB,
    keep_free: 10 * GB,
};
const HEARD_KEPT: usize = 5;
/// Takes cut from the timeline, kept beside it so erasing takes them along.
const TAKES: &str = "takes";
/// Holds when a pause ends.
const PAUSED: &str = "paused-until";

/// What the menu shows about the timeline.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub enabled: bool,
    pub paused_until: Option<DateTime<Local>>,
    pub screens: usize,
    pub sound: bool,
    pub bytes: u64,
    pub since: Option<chrono::NaiveDate>,
    pub problem: Option<String>,
}

#[derive(Clone)]
pub struct Timeline(Arc<Shared>);

struct Shared {
    root: PathBuf,
    enabled: AtomicBool,
    paused_until: Mutex<Option<DateTime<Local>>>,
    status: Mutex<Status>,
    /// The latest things the microphone heard, newest first.
    heard: Mutex<VecDeque<String>>,
    wake: Sender<Wake>,
}

enum Wake {
    Changed,
    Erase,
    Quit,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Timeline {
    pub fn start(enabled: bool, controller: Sender<Msg>) -> (Timeline, JoinHandle<()>) {
        let (wake, woken) = std::sync::mpsc::channel();
        let root = crate::paths::timeline();
        // Someone may have moved it to another disk and left a link behind.
        let root = root.canonicalize().unwrap_or(root);
        let timeline = Timeline(Arc::new(Shared {
            enabled: AtomicBool::new(enabled),
            paused_until: Mutex::new(saved_pause(&root)),
            root,
            status: Mutex::default(),
            heard: Mutex::default(),
            wake,
        }));
        let shared = timeline.0.clone();
        let thread = qos::spawn("see-timeline", Class::Upkeep, move || {
            supervise(&shared, &woken, &controller);
        });
        (timeline, thread)
    }

    /// Records nothing, for controllers under test.
    #[cfg(test)]
    pub fn off() -> Timeline {
        Timeline(Arc::new(Shared {
            root: PathBuf::new(),
            enabled: AtomicBool::new(false),
            paused_until: Mutex::default(),
            status: Mutex::default(),
            heard: Mutex::default(),
            wake: std::sync::mpsc::channel().0,
        }))
    }

    pub fn enabled(&self) -> bool {
        self.0.enabled.load(Ordering::Relaxed)
    }

    /// Turning it on is also the answer to a pause.
    pub fn set_enabled(&self, on: bool) {
        if on {
            native::may_see_screen(true);
        }
        self.0.pause_until(None);
        self.0.enabled.store(on, Ordering::Relaxed);
        let _ = self.0.wake.send(Wake::Changed);
    }

    pub fn pause(&self, length: Option<chrono::Duration>) {
        self.0
            .pause_until(length.map(|length| Local::now() + length));
        let _ = self.0.wake.send(Wake::Changed);
    }

    pub fn recording(&self) -> bool {
        self.enabled() && self.0.paused_until().is_none()
    }

    pub fn status(&self) -> Status {
        Status {
            enabled: self.enabled(),
            paused_until: self.0.paused_until(),
            ..lock(&self.0.status).clone()
        }
    }

    pub fn heard(&self) -> Vec<String> {
        lock(&self.0.heard).iter().cloned().collect()
    }

    /// Deletes everything recorded so far. Recording goes on if it was on.
    pub fn erase(&self) {
        let _ = self.0.wake.send(Wake::Erase);
    }

    pub fn dictated(&self, text: &str) {
        if !self.recording() {
            return;
        }
        let event = Event {
            at: Local::now(),
            what: What::Dictated {
                text: text.to_owned(),
            },
        };
        let shared = self.0.clone();
        // Off the controller thread, which the paste is waiting on.
        qos::spawn("see-timeline-note", Class::Upkeep, move || {
            shared.log(&event)
        });
    }

    /// Where an agent finds what happened around a take, for its `take.md`.
    /// Only the times go in, never what was recorded, since takes are shared.
    pub fn pointer(&self, from: DateTime<Local>, to: DateTime<Local>) -> Option<String> {
        if !self.recording() {
            return None;
        }
        let margin = chrono::Duration::minutes(2);
        let time = |at: DateTime<Local>| at.format("%Y-%m-%d %H:%M:%S").to_string();
        Some(format!(
            "\n## Before and after\n\nThe Mac this was captured on also keeps a private timeline of \
             its screens and sound. To see what happened around this take, run this on that Mac:\n\n\
             ```sh\n{command} --from \"{}\" --to \"{}\"\n```\n\n\
             The timeline has every display, including any the clip leaves out. The take began at \
             {}, so a sentence at 0:41 was said 41 seconds later. To see every display at one \
             moment, put that time in this command:\n\n\
             ```sh\n{command} frame \"{}\"\n```\n",
            time(from - margin),
            time(to + margin),
            time(from),
            time(from),
            command = command(),
        ))
    }

    pub fn quit(&self) {
        let _ = self.0.wake.send(Wake::Quit);
    }
}

impl Shared {
    fn paused_until(&self) -> Option<DateTime<Local>> {
        lock(&self.paused_until).filter(|until| *until > Local::now())
    }

    /// Kept on disk too, because an update restarts the app by itself.
    fn pause_until(&self, until: Option<DateTime<Local>>) {
        *lock(&self.paused_until) = until;
        let path = self.root.join(PAUSED);
        let saved = match until {
            Some(until) => std::fs::write(path, until.to_rfc3339()),
            None => std::fs::remove_file(path),
        };
        if let Err(error) = saved {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("could not save the timeline pause: {error}");
            }
        }
    }

    fn log(&self, event: &Event) {
        if let Err(error) = store::append(&self.root, event) {
            eprintln!("could not write to the timeline: {error}");
        }
    }

    fn note(&self, on: bool, why: &str) {
        self.log(&Event {
            at: Local::now(),
            what: What::Recording {
                on,
                why: why.to_owned(),
            },
        });
    }

    fn remember(&self, text: &str) {
        let mut heard = lock(&self.heard);
        heard.push_front(text.to_owned());
        heard.truncate(HEARD_KEPT);
    }
}

fn supervise(shared: &Arc<Shared>, woken: &Receiver<Wake>, controller: &Sender<Msg>) {
    let mut running: Option<Running> = None;
    loop {
        let paused = shared.paused_until().is_some();
        let wanted = shared.enabled.load(Ordering::Relaxed) && !paused;
        match (&mut running, wanted) {
            (None, true) => running = Running::start(shared),
            (Some(_), false) => {
                if let Some(running) = running.take() {
                    running.stop(if paused { "paused" } else { "turned off" });
                }
            }
            (Some(running), true) => {
                if running.tick(controller) {
                    // Stopped from the macOS screen sharing menu. Starting
                    // again by itself would ignore what the user just asked.
                    shared.pause_until(Some(Local::now() + chrono::Duration::hours(1)));
                    continue;
                }
            }
            (None, false) => {}
        }
        let wait = if wanted || paused { TICK } else { TICK * 3600 };
        match woken.recv_timeout(wait) {
            Ok(Wake::Changed) | Err(RecvTimeoutError::Timeout) => {}
            Ok(Wake::Erase) => {
                if let Some(running) = running.take() {
                    running.stop("erased");
                }
                erase(shared);
            }
            Ok(Wake::Quit) | Err(RecvTimeoutError::Disconnected) => {
                if let Some(running) = running.take() {
                    running.stop("quit");
                }
                return;
            }
        }
    }
}

fn saved_pause(root: &Path) -> Option<DateTime<Local>> {
    std::fs::read_to_string(root.join(PAUSED))
        .ok()?
        .parse()
        .ok()
}

fn erase(shared: &Shared) {
    if let Err(error) = prune::erase(&shared.root, TAKES) {
        eprintln!("could not erase the timeline: {error}");
    }
    let mut status = lock(&shared.status);
    status.bytes = 0;
    status.since = None;
}

/// Creates the folder, closed to other users and left out of backups, with a
/// note in it for whoever reads it next.
fn prepare(root: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)?;
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))?;
    native::keep_out_of_backups(root);
    std::fs::write(root.join("README.md"), readme())
}

/// The command line that reads the timeline, quoted for a shell.
pub fn command() -> String {
    let program = std::env::current_exe().unwrap_or_else(|_| "see-computer".into());
    // `$HOME` rather than the path, because a take that names this can be shared.
    let program = match dirs::home_dir().and_then(|home| program.strip_prefix(home).ok()) {
        Some(inside) => format!("$HOME/{}", inside.display()),
        None => program.display().to_string(),
    };
    format!("\"{program}\" timeline")
}

fn readme() -> String {
    let command = command();
    format!(
        r#"# What this Mac saw and heard

see.computer records every screen, the microphone and the sound the Mac plays,
and keeps it here. Nothing in this folder is uploaded. The oldest video goes
first when it outgrows its share of the disk, then the oldest sound. The text
stays longest.

## Read it

```sh
{command}                              # the last 10 minutes
{command} --last 2h
{command} --from 14:00 --to 14:20
{command} --from "2026-12-17 14:00" --to "2026-12-17 14:20"
{command} --find "invoice"             # newest first
{command} frame 14:05:30               # what each screen showed then, as JPEG
{command} take --last 5m               # a folder to hand to someone else
```

## Files

Each folder `<date>/<HHMM>/` holds five minutes, in local time.

- `events.jsonl` has one JSON object a line, in the order things finished.
  Sort by `at`.
  - `heard` is a stretch of sound. `from` is `mic` for the user and the room,
    or `system` for what the Mac played. `text` is the transcript and is empty
    when there were no words. `audio` names the recording.
  - `screen` is text that appeared on a display, read with OCR. The first one
    in a folder has everything on that display. Later ones have only new lines.
  - `video` names a movie and the display it shows. `at` is its first frame.
    Frames exist only where the screen changed.
  - `dictated` is text the user dictated into an app with see.computer.
  - `recording` says when recording stopped or started, and why.
- `*-mic.m4a` and `*-system.m4a` hold the sound, with silence left out.
- `*-screen-<display>.mov` holds the screen.

`takes/` holds what was cut out of the timeline to hand on.

The microphone also hears the speakers, so `mic` lines can repeat `system`
lines. The commands above leave those out.
"#
    )
}

struct Running {
    shared: Arc<Shared>,
    capture: Arc<Capture>,
    transcriber: Arc<Transcriber>,
    ears: Vec<JoinHandle<()>>,
    stopped: Arc<AtomicBool>,
    mic_checked: Instant,
    pruned: Option<Instant>,
    pruner: Option<JoinHandle<()>>,
    disk_full: Arc<AtomicBool>,
    locked: bool,
}

impl Running {
    fn start(shared: &Arc<Shared>) -> Option<Running> {
        if let Err(error) = prepare(&shared.root) {
            lock(&shared.status).problem = Some(format!("Could not create its folder: {error}"));
            std::thread::sleep(TICK);
            return None;
        }
        shared.note(true, "recording");
        let on_heard = shared.clone();
        let transcriber = Arc::new(Transcriber::start(
            shared.root.clone(),
            listen::Deps {
                load: Box::new(crate::meeting::live::model),
                write: Box::new(native::write_m4a),
                read: Box::new(crate::clip::extract_audio),
                busy: Box::new(crate::session::busy),
                heard: Box::new(move |event| {
                    if let What::Heard {
                        from: Source::Mic,
                        text,
                        ..
                    } = &event.what
                    {
                        if !text.is_empty() {
                            on_heard.remember(text);
                        }
                    }
                }),
            },
        ));
        let (played_tx, played) = std::sync::mpsc::channel::<native::Played>();
        let capture = Arc::new(Capture::open(played_tx));
        let (mic_tx, mic) = std::sync::mpsc::channel::<mic::Block>();
        *lock(mic::timeline_sink()) = Some(mic_tx);

        let to = transcriber.clone();
        let system_ear = qos::spawn("see-timeline-system", Class::Upkeep, move || {
            let mut gate = Gate::new(Source::System);
            for (samples, at) in played {
                for stretch in gate.push(&samples, at) {
                    to.push(stretch);
                }
            }
            gate.finish().into_iter().for_each(|rest| to.push(rest));
        });
        let to = transcriber.clone();
        let mic_ear = qos::spawn("see-timeline-mic", Class::Upkeep, move || {
            hear_mic(mic, |stretch| to.push(stretch));
        });
        let stopped = Arc::new(AtomicBool::new(false));
        let eyes = (shared.root.clone(), capture.clone(), stopped.clone());
        // Not joined at stop: the first OCR after a macOS update compiles
        // Vision's model, which took 35 s on an M3 Max.
        qos::spawn("see-timeline-read", Class::Upkeep, move || {
            let (root, capture, stopped) = eyes;
            let mut seen = look::Seen::default();
            while !stopped.load(Ordering::Relaxed) {
                for read in capture.read() {
                    if let Some(event) = seen.news(read) {
                        // Not after an erase or a stop.
                        if stopped.load(Ordering::Relaxed) {
                            return;
                        }
                        if let Err(error) = store::append(&root, &event) {
                            eprintln!("could not log screen text: {error}");
                        }
                    }
                }
                std::thread::sleep(TICK);
            }
        });
        Some(Running {
            shared: shared.clone(),
            capture,
            transcriber,
            ears: vec![system_ear, mic_ear],
            stopped,
            mic_checked: Instant::now(),
            pruned: None,
            pruner: None,
            disk_full: Arc::default(),
            locked: false,
        })
    }

    /// True when the user stopped the capture from macOS.
    fn tick(&mut self, controller: &Sender<Msg>) -> bool {
        let now = Local::now();
        if self.pruned.is_none_or(|at| at.elapsed() >= PRUNE_EVERY) {
            self.pruned = Some(Instant::now());
            self.prune(now);
        }
        if self.mic_checked.elapsed() >= MIC_CHECK {
            self.mic_checked = Instant::now();
            let _ = controller.send(Msg::KeepMicOpen);
        }
        let locked = native::screen_locked();
        if locked != self.locked {
            self.locked = locked;
            self.shared.note(
                true,
                if locked {
                    "screen locked, sound only"
                } else {
                    "screen unlocked"
                },
            );
        }
        let allowed = native::may_see_screen(false);
        let disk_full = self.disk_full.load(Ordering::Relaxed);
        let room = allowed && !disk_full;
        self.capture
            .tick(&store::block(&self.shared.root, now), room && !locked, room);
        let state = self.capture.state();
        let problem = if !allowed {
            Some("Allow Screen Recording to record the screen and system audio".to_owned())
        } else if disk_full {
            Some("The disk is too full to record the screen".to_owned())
        } else {
            state.problem.filter(|_| state.screens == 0 && !locked)
        };
        let mut status = lock(&self.shared.status);
        status.screens = state.screens;
        status.sound = state.sound;
        status.problem = problem;
        state.stopped_by_user
    }

    /// On its own thread, so a pause or a lock never waits for it.
    fn prune(&mut self, now: DateTime<Local>) {
        if self.pruner.as_ref().is_some_and(|run| !run.is_finished()) {
            return;
        }
        let (shared, disk_full) = (self.shared.clone(), self.disk_full.clone());
        self.pruner = Some(qos::spawn("see-timeline-prune", Class::Upkeep, move || {
            let root = &shared.root;
            let pruned =
                prune::free_bytes(root).and_then(|free| prune::prune(root, LIMITS, free, now));
            match pruned {
                Ok(pruned) => {
                    disk_full.store(!pruned.met, Ordering::Relaxed);
                    let mut status = lock(&shared.status);
                    status.bytes = pruned.total;
                    status.since = pruned.oldest_day;
                }
                Err(error) => eprintln!("could not prune the timeline: {error}"),
            }
        }));
    }

    fn stop(self, why: &str) {
        self.stopped.store(true, Ordering::Relaxed);
        *lock(mic::timeline_sink()) = None;
        self.capture.close();
        for ear in self.ears {
            let _ = ear.join();
        }
        if let Some(transcriber) = Arc::into_inner(self.transcriber) {
            transcriber.stop();
        }
        if let Some(pruner) = self.pruner {
            let _ = pruner.join();
        }
        self.shared.note(false, why);
        lock(&self.shared.heard).clear();
        let mut status = lock(&self.shared.status);
        status.screens = 0;
        status.sound = false;
        status.problem = None;
    }
}

/// Turns device blocks into 16 kHz mono with wall-clock times.
fn hear_mic(blocks: Receiver<mic::Block>, mut push: impl FnMut(listen::Stretch)) {
    let mut gate = Gate::new(Source::Mic);
    let mut source = (0, 0);
    let mut resampler = StreamingResampler::new(mic::RATE, mic::RATE);
    for block in blocks {
        if block.rate == 0 || block.channels == 0 {
            continue;
        }
        if source != (block.stream_id, block.rate) {
            source = (block.stream_id, block.rate);
            resampler = StreamingResampler::new(block.rate, mic::RATE);
        }
        let age = mic::input_time().saturating_duration_since(block.captured_at);
        let at = Local::now() - chrono::Duration::from_std(age).unwrap_or_default();
        let mono = mic::downmix(&block.samples, block.channels);
        for stretch in gate.push(&resampler.push(&mono, false), at) {
            push(stretch);
        }
    }
    gate.finish().into_iter().for_each(push);
}

/// A new folder for a take cut from the timeline. Documents would put it in
/// iCloud, and out of reach of "Delete Everything".
pub fn take_dir() -> std::io::Result<PathBuf> {
    crate::recorder::Recorder::screencapture(crate::paths::timeline().join(TAKES)).session_dir()
}

/// A stretch of the timeline as an ordinary take folder, and what to paste.
pub fn take(
    from: DateTime<Local>,
    to: DateTime<Local>,
    sharing: &crate::sharing::Sharing,
) -> Result<String, String> {
    let dir = take_dir().map_err(|error| error.to_string())?;
    sharing.begin(&dir);
    match show::take(&crate::paths::timeline(), from, to, &dir) {
        Ok(packaged) => Ok(sharing.finalize_paste(&packaged.markdown, packaged.paste)),
        Err(error) => {
            sharing.cancel(Some(&dir));
            let _ = std::fs::remove_dir_all(&dir);
            Err(error.to_string())
        }
    }
}

//! The single-owner state machine for dictation, take packaging, and paste.

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use crate::clip;
use crate::cloud::{self, CLOUD_BUDGET};
use crate::context::Screen;
use crate::engine::{self, EngineError, JobId, Progress};
use crate::mic::{self, Mic};
use crate::paste;
use crate::pill::{Activity, Notice, PillEvent};
use crate::recorder::{self, Recorder};
use crate::text::{stray_letter, Text};
use crate::trigger;

#[derive(Clone, PartialEq, Debug)]
pub enum EngineStatus {
    Loading {
        phase: crate::engine::Phase,
        pct: Option<u8>,
    },
    Ready,
    Broken,
}

struct LateJob {
    job: JobId,
    path: Option<PathBuf>,
    screen: Option<Screen>,
}

pub enum Race {
    Both,
    LocalOnly,
    Holding(Result<engine::Transcription, EngineError>),
}

pub enum Session {
    Idle,
    Dictating {
        armed: mic::Armed,
        cloud: cloud::Stream,
        since: Instant,
        /// 16 kHz samples already drained to the engine, so release math sees
        /// the whole utterance, not just the tail.
        fed: usize,
        capture_dir: Option<PathBuf>,
        captures: Vec<Capture>,
        active_clip: Option<ActiveClip>,
        screen: Screen,
    },
    Transcribing {
        job: JobId,
        since: Instant,
        race: Race,
        /// The whole utterance, saved to disk if the engine misses the deadline.
        audio: mic::Audio16k,
        screen: Screen,
    },
    TranscribingTake {
        job: JobId,
        take: Take,
        duration_ms: u64,
        since: Instant,
        audio: mic::Audio16k,
        screen: Screen,
    },
    PackagingTake {
        turn: Turn,
        since: Instant,
    },
    Pasting {
        turn: Turn,
        since: Instant,
        /// What the pill shows if nothing can receive this. Held here rather
        /// than on the controller so it dies with the paste it belongs to.
        held: crate::pill::Held,
    },
}

pub enum Capture {
    Shot {
        at_ms: u64,
        pending: recorder::PendingShot,
    },
    Clip {
        start_ms: u64,
        end_ms: u64,
        recording_start_ms: u64,
        path: PathBuf,
        finished: Receiver<recorder::Finished>,
    },
}

pub struct ActiveClip {
    active: recorder::Active,
    started: Instant,
    recording_start_ms: u64,
}

pub struct Take {
    dir: Option<PathBuf>,
    captures: Vec<Capture>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
/// Minted per finalize or paste. A reply from an operation that timed out
/// cannot be mistaken for the current one, the same way `JobId` guards
/// transcription.
pub struct Turn(u64);

pub enum Readiness {
    Loading(Progress),
    Ready,
    Broken(EngineError),
}

/// A finished take, as the controller needs it: the string that goes to the
/// cursor, and the two pieces the pill shows if nothing can receive it.
#[derive(Clone, Debug)]
pub struct Packaged {
    pub paste: String,
    pub spoken: Option<String>,
    pub note: Option<String>,
}

pub enum Msg {
    MainPressed,
    MainReleased,
    /// The visual edges bracket the whole tap/hold fork, while the artifact
    /// messages carry the instant the finger moved so captures are stamped
    /// where the user meant them, not when the fork resolved.
    CaptureStarted,
    CaptureEnded,
    ShotTaken(Instant),
    ClipStarted(Instant),
    ClipEnded(Instant),
    /// The take just opened is locked: it stays live with nothing on the
    /// trigger, until a tap of the trigger finishes it or Esc cancels it.
    TakeLocked,
    VideoLocked,
    TriggerEdge {
        at: std::time::SystemTime,
        held: bool,
        shift: bool,
    },
    TriggerReset,
    TriggerReady,
    TriggerUnavailable,
    HoldIgnored(trigger::Ignored),
    Deadline(Instant),
    Cancel,
    Quit,
    RetryEngine,
    /// Transcribe the dictations saved after a timeout again.
    RetrySaved,
    PrepareUpdate {
        quiet_period: Duration,
        reply: Sender<bool>,
    },
    UpdateAborted,
    /// The timeline listens all day, so a dead input is replaced while idle
    /// rather than at the next press.
    KeepMicOpen,
    Engine(engine::Event),
    Cloud(u64, cloud::Report),
    Packaged(Turn, Result<Packaged, String>),
    Paste(Turn, paste::Outcome),
}

impl From<engine::Event> for Msg {
    fn from(event: engine::Event) -> Self {
        Msg::Engine(event)
    }
}

impl From<(u64, cloud::Report)> for Msg {
    fn from((utterance, report): (u64, cloud::Report)) -> Self {
        Msg::Cloud(utterance, report)
    }
}

pub struct Wiring {
    pub mic: mic::Source,
    pub engine: engine::Loader,
    pub cloud: cloud::Cloud,
    pub recorder: Recorder,
    pub paste: paste::Paste,
    pub pill: Sender<PillEvent>,
    pub trail: Trail,
    pub history: crate::history::History,
    pub ledger: crate::ledger::Ledger,
    pub saved: crate::saved::Saved,
    pub empties: crate::saved::Saved,
    pub sharing: crate::sharing::Sharing,
    pub timeline: crate::timeline::Timeline,
    pub status: std::sync::Arc<std::sync::Mutex<EngineStatus>>,
    pub gesture: std::sync::Arc<trigger::Gesture>,
}

pub fn spawn(wiring: Wiring, inbox: (Sender<Msg>, Receiver<Msg>)) -> std::thread::JoinHandle<()> {
    crate::qos::spawn("see-controller", crate::qos::Class::Keystroke, move || {
        Controller::new(wiring, inbox).run()
    })
}

/// Captured audio always includes the pre-roll, so this is time after the press.
pub const MIN_DICTATION: Duration = Duration::from_millis(250);
/// Enough empty dictations to hear a pattern in, at about 1.5 MB.
const EMPTY_TAKES_KEPT: usize = 30;
/// A shorter hold is an accidental combo tap; the file would be unplayable noise.
pub const MIN_RECORDING: Duration = Duration::from_millis(600);
/// While Dictating the controller checks the physical key this often, so a
/// lost key-up event (the classic hold-to-talk failure) cannot strand it.
pub const RELEASE_POLL: Duration = Duration::from_millis(200);
pub const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(15);
/// This covers packaging a half-hour recording.
pub const PACKAGE_TIMEOUT: Duration = Duration::from_secs(90);
pub const PASTE_TIMEOUT: Duration = Duration::from_secs(3);

static BUSY: AtomicBool = AtomicBool::new(true);

/// Whether a dictation or take is in progress, or the speech model is still
/// loading, for background work that must not compete with either.
pub fn busy() -> bool {
    BUSY.load(Ordering::Relaxed)
}

struct Controller {
    session: Session,
    readiness: Readiness,
    mic: Option<Mic>,
    mic_source: mic::Source,
    engine: engine::Worker,
    engine_loader: engine::Loader,
    cloud: cloud::Cloud,
    recorder: Recorder,
    paste: paste::Paste,
    pill: Sender<PillEvent>,
    trail: Trail,
    history: crate::history::History,
    ledger: crate::ledger::Ledger,
    saved: crate::saved::Saved,
    empties: crate::saved::Saved,
    /// Jobs that outran the deadline, still owed their words, with the audio
    /// file that stands in for them if the engine never answers.
    late: Vec<LateJob>,
    recovered: std::collections::HashSet<PathBuf>,
    /// Every sample of the live take sent to the engine so far.
    heard: Vec<f32>,
    sharing: crate::sharing::Sharing,
    timeline: crate::timeline::Timeline,
    updating: bool,
    idle_since: Option<Instant>,
    pending_output: std::collections::HashSet<Turn>,
    share_take: bool,
    status: std::sync::Arc<std::sync::Mutex<EngineStatus>>,
    gesture: std::sync::Arc<trigger::Gesture>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    next_turn: u64,
    next_mic_poll: Instant,
    deadline_queued: bool,
    /// The engine's number for the take now live, which its previews carry.
    utterance: u64,
    /// The user sat through a download or pressed the key before the model
    /// was up, so its arrival is news. An ordinary launch stays quiet.
    announce_ready: bool,
}

impl Controller {
    fn new(wiring: Wiring, inbox: (Sender<Msg>, Receiver<Msg>)) -> Controller {
        let mic_source = wiring.mic.clone();
        // Without consent, opening now would raise the system prompt at launch.
        // The first press opens it instead, or the setup window asks first.
        let mic = match wiring.mic {
            mic::Source::Default if !crate::setup::microphone_granted() => None,
            source => Mic::open(source).ok(),
        };
        let engine_loader = wiring.engine.clone();
        let engine = engine::Worker::spawn(wiring.engine, inbox.0.clone());
        Controller {
            session: Session::Idle,
            readiness: Readiness::Loading(Progress {
                phase: engine::Phase::Downloading,
                done: 0,
                total: None,
            }),
            mic,
            mic_source,
            engine,
            engine_loader,
            cloud: wiring.cloud,
            recorder: wiring.recorder,
            paste: wiring.paste,
            pill: wiring.pill,
            trail: wiring.trail,
            history: wiring.history,
            ledger: wiring.ledger,
            saved: wiring.saved,
            empties: wiring.empties,
            late: Vec::new(),
            recovered: Default::default(),
            heard: Vec::new(),
            sharing: wiring.sharing,
            timeline: wiring.timeline,
            updating: false,
            idle_since: None,
            pending_output: Default::default(),
            share_take: false,
            status: wiring.status,
            gesture: wiring.gesture,
            tx: inbox.0,
            rx: inbox.1,
            next_turn: 0,
            next_mic_poll: Instant::now() + RELEASE_POLL,
            deadline_queued: false,
            utterance: 0,
            announce_ready: false,
        }
    }

    #[cfg(test)]
    fn for_test(wiring: Wiring) -> Controller {
        let mut controller = Controller::new(wiring, std::sync::mpsc::channel());
        if let Ok(message) = controller.rx.recv_timeout(Duration::from_secs(1)) {
            controller.step(message);
        }
        controller
    }

    fn run(mut self) {
        loop {
            match self.receive_message() {
                Ok(message) => {
                    let quitting = matches!(message, Msg::Quit);
                    self.step(message);
                    let free = matches!(self.session, Session::Idle)
                        && !matches!(self.readiness, Readiness::Loading(_));
                    BUSY.store(!free, Ordering::Relaxed);
                    if quitting {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn receive_message(&mut self) -> Result<Msg, RecvTimeoutError> {
        if !self.deadline_queued {
            if let Some(deadline) = self.deadline() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if !remaining.is_zero() {
                    // On macOS a single long timed wait can overshoot by
                    // 10 ms. When the local words are ready, wake at most
                    // twice more near the cutoff. A cloud reply can still
                    // wake every wait, and only the original deadline wins.
                    let wait = if matches!(
                        self.session,
                        Session::Transcribing {
                            race: Race::Holding(_),
                            ..
                        }
                    ) {
                        [12, 4]
                            .into_iter()
                            .map(Duration::from_millis)
                            .find(|&guard| guard < remaining)
                            .map_or(remaining, |guard| remaining - guard)
                    } else {
                        remaining
                    };
                    return self.rx.recv_timeout(wait);
                }
                self.tx
                    .send(Msg::Deadline(deadline))
                    .map_err(|_| RecvTimeoutError::Disconnected)?;
                self.deadline_queued = true;
            }
        }
        self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
    }

    /// Moves `self.session` out and applies the complete transition table.
    ///
    /// | session | Main press/release | capture messages | Cancel | matching worker result | liveness/quit |
    /// |---|---|---|---|---|---|
    /// | Idle | arm/ignore | ignore | ignore | stale | quit |
    /// | Dictating | ignore/submit | capture | drain | ignore | max length/disarm |
    /// | Transcribing | notice/ignore | ignore | cancel/idle | matching job pastes | timeout/quit |
    /// | TranscribingTake | notice/ignore | ignore | discard/idle | matching job packages | timeout/quit |
    /// | PackagingTake | notice/ignore | ignore | ignore | matching `Turn` pastes | timeout/quit |
    /// | Pasting | ignore | ignore | ignore | matching `Turn` ends | timeout/quit |
    fn step(&mut self, mut msg: Msg) {
        if let Msg::Engine(engine::Event::Timing(job, timing)) = msg {
            let state = session_label(&self.session);
            self.trail.note(state, "EngineTiming", &format!(
                "job={} queue_ms={} inference_ms={} preview_overlap_ms={} previews={} interrupted_previews={} preview_ms={}",
                job.0, timing.queued.as_millis(), timing.inference.as_millis(),
                timing.preview_overlap.as_millis(), timing.preview_count, timing.preview_interrupts, timing.preview_total.as_millis()
            ));
            return;
        }
        if let Msg::Deadline(at) = msg {
            self.deadline_queued = false;
            if self.deadline() == Some(at) {
                self.expire();
                if matches!(self.session, Session::Idle) {
                    self.idle_since = Some(Instant::now());
                }
            }
            return;
        }
        let from = session_label(&self.session);
        let message = msg_label(&msg);
        if let Msg::Cloud(utterance, report) = &mut msg {
            if matches!(&report.outcome, cloud::Outcome::Text(text) if stray_letter(text.as_str()))
            {
                report.outcome = cloud::Outcome::Missed(cloud::Miss::Empty);
            }
            if !matches!(report.outcome, cloud::Outcome::Missed(cloud::Miss::Off)) {
                self.trail.note(
                    from,
                    message,
                    &format!("outcome={} {}", report.outcome.label(), report.timings()),
                );
            }
            if *utterance != self.utterance {
                return;
            }
        }
        if let Msg::TriggerEdge { at, .. } = msg {
            self.trail.record_at(from, message, from, at);
            return;
        }
        // Not trailed, since a take sends one every 400 ms or more.
        if let Msg::Engine(engine::Event::Preview(utterance, text)) = msg {
            if utterance == self.utterance && matches!(self.session, Session::Dictating { .. }) {
                let _ = self.pill.send(PillEvent::Preview(text));
            }
            return;
        }
        // Not trailed either, since one comes every few seconds all day.
        if matches!(msg, Msg::KeepMicOpen) {
            self.keep_mic_open();
            return;
        }
        if matches!(msg, Msg::Quit) {
            self.quit();
            self.trail.record(from, message, "Idle");
            return;
        }
        if let Msg::Packaged(turn, _) | Msg::Paste(turn, _) = &msg {
            self.pending_output.remove(turn);
        }
        match msg {
            Msg::PrepareUpdate {
                quiet_period,
                reply,
            } => {
                let allowed = matches!(self.session, Session::Idle)
                    && !self.updating
                    && (quiet_period.is_zero()
                        || (self
                            .idle_since
                            .is_none_or(|since| since.elapsed() >= quiet_period)
                            && self.pending_output.is_empty()
                            && !self.paste.readback_pending()
                            && self.late.iter().all(|job| job.path.is_some())));
                // Reserve the idle controller before replying, so a hotkey cannot race installation.
                if allowed {
                    self.updating = true;
                }
                if reply.send(allowed).is_err() && allowed {
                    self.updating = false;
                }
            }
            Msg::UpdateAborted => self.updating = false,
            Msg::Engine(engine::Event::Done(job, result))
                if self.late.iter().any(|late| late.job == job) =>
            {
                self.late_done(job, result)
            }
            Msg::RetrySaved => self.retry_saved(),
            Msg::TriggerReset
            | Msg::TriggerReady
            | Msg::TriggerUnavailable
            | Msg::HoldIgnored(_) => {}
            Msg::Engine(engine::Event::Progress(progress)) => {
                let activity = Activity::Preparing {
                    phase: progress.phase,
                    pct: progress.percent(),
                };
                self.publish_status(EngineStatus::Loading {
                    phase: progress.phase,
                    pct: progress.percent(),
                });
                self.announce_ready |= matches!(
                    progress.phase,
                    engine::Phase::Downloading | engine::Phase::Offline
                );
                self.readiness = Readiness::Loading(progress);
                if matches!(self.session, Session::Idle) {
                    self.show(activity);
                }
            }
            Msg::Engine(engine::Event::Ready(Ok(()))) => {
                self.publish_status(EngineStatus::Ready);
                self.readiness = Readiness::Ready;
                if matches!(self.session, Session::Idle) {
                    if std::mem::take(&mut self.announce_ready) {
                        self.finish(Notice::Ready);
                    } else {
                        let _ = self.pill.send(PillEvent::Hide);
                    }
                }
            }
            Msg::Engine(engine::Event::Ready(Err(error))) => {
                self.publish_status(EngineStatus::Broken);
                if matches!(self.session, Session::Idle) {
                    self.finish(Notice::Unavailable(error.clone()));
                }
                self.readiness = Readiness::Broken(error);
            }
            Msg::RetryEngine => {
                if matches!(self.readiness, Readiness::Broken(_)) {
                    self.publish_status(EngineStatus::Loading {
                        phase: engine::Phase::Downloading,
                        pct: None,
                    });
                    self.readiness = Readiness::Loading(Progress {
                        phase: engine::Phase::Downloading,
                        done: 0,
                        total: None,
                    });
                    self.engine =
                        engine::Worker::spawn(self.engine_loader.clone(), self.tx.clone());
                    if matches!(self.session, Session::Idle) {
                        self.show(Activity::Preparing {
                            phase: engine::Phase::Downloading,
                            pct: None,
                        });
                    }
                }
            }
            other if !self.updating => {
                let was_idle = matches!(self.session, Session::Idle);
                self.step_session(other);
                if !was_idle && matches!(self.session, Session::Idle) {
                    self.idle_since = Some(Instant::now());
                }
            }
            _ => {}
        }
        if message == "MainPressed" && !matches!(self.session, Session::Dictating { .. }) {
            self.gesture.request_unlock();
        }
        let to = session_label(&self.session);
        // The report already left a note. Only its state change is news here.
        if message != "Cloud" || from != to {
            self.trail.record(from, message, to);
        }
    }

    fn keep_mic_open(&mut self) {
        if !matches!(self.session, Session::Idle) || !crate::setup::microphone_granted() {
            return;
        }
        let opened = match self.mic.as_mut() {
            Some(mic) => mic.ensure_live(),
            None => Mic::open(self.mic_source.clone()).map(|mic| self.mic = Some(mic)),
        };
        // The next check tries again, and a press still reports the failure.
        let _ = opened;
    }

    fn step_session(&mut self, msg: Msg) {
        let current = std::mem::replace(&mut self.session, Session::Idle);
        let current = if matches!(&msg, Msg::MainReleased) {
            self.close_dictating_clip(current, Instant::now())
        } else {
            current
        };
        self.session = match (current, msg) {
            (Session::Idle, Msg::MainPressed) => match &self.readiness {
                Readiness::Loading(progress) => {
                    self.finish(Notice::Loading(progress.phase, progress.percent()));
                    self.announce_ready = true;
                    Session::Idle
                }
                Readiness::Broken(error) => {
                    self.finish(Notice::Unavailable(error.clone()));
                    Session::Idle
                }
                Readiness::Ready => {
                    if self.mic.is_none() {
                        match Mic::open(self.mic_source.clone()) {
                            Ok(mic) => self.mic = Some(mic),
                            Err(error) => {
                                self.finish(Notice::MicUnavailable(error.to_string()));
                                return;
                            }
                        }
                    }
                    match self.mic.as_mut() {
                        Some(mic) => {
                            if let Err(error) = mic.ensure_live() {
                                self.finish(Notice::MicUnavailable(error.to_string()));
                                return;
                            }
                            let armed = mic.arm();
                            self.next_mic_poll = Instant::now() + RELEASE_POLL;
                            self.heard.clear();
                            self.share_take = self.sharing.enabled();
                            let (terms, screen) = crate::context::begin(self.ledger.clone());
                            self.utterance = self.engine.begin_context(terms);
                            self.engine.warm();
                            self.show(Activity::Listening);
                            Session::Dictating {
                                armed,
                                cloud: self.cloud.begin(self.utterance, self.tx.clone()),
                                since: Instant::now(),
                                fed: 0,
                                capture_dir: self.recorder.session_dir().ok(),
                                captures: Vec::new(),
                                active_clip: None,
                                screen,
                            }
                        }
                        None => Session::Idle,
                    }
                }
            },
            (
                Session::Dictating {
                    armed,
                    cloud,
                    fed,
                    capture_dir,
                    captures,
                    active_clip: None,
                    screen,
                    ..
                },
                Msg::MainReleased,
            ) if captures.is_empty() => {
                let since = Instant::now();
                if let Some(dir) = capture_dir {
                    let _ = std::fs::remove_dir_all(dir);
                }
                let audio = self.mic.as_mut().map(|mic| mic.disarm(armed));
                let mic_live = self.mic.as_ref().is_some_and(Mic::is_live);
                let mic_heard = self.mic.as_ref().is_some_and(Mic::heard);
                if let Some(audio) = &audio {
                    let detail = format!(
                        "{} mic_live={mic_live} mic_heard={mic_heard} mic={}",
                        audio_detail(&self.heard, audio.samples()),
                        self.mic.as_ref().map_or("none", Mic::link)
                    );
                    self.trail.note("Dictating", "Heard", &detail);
                }
                if let Some(notice) = audio
                    .as_ref()
                    .and_then(|audio| incomplete_dictation_notice(fed, audio, mic_live, mic_heard))
                {
                    if notice == Notice::MicSilent {
                        if let Some(mic) = &self.mic {
                            mic.gave_silence();
                        }
                        self.mic = None;
                    }
                    self.engine.discard();
                    self.finish(notice);
                    Session::Idle
                } else if let Some(audio) = audio {
                    let whole = self.take_heard(&audio);
                    let race = if cloud.is_live() {
                        Race::Both
                    } else {
                        Race::LocalOnly
                    };
                    cloud.finish(&audio);
                    match self.engine.submit(audio) {
                        Ok(job) => {
                            self.show(Activity::Transcribing);
                            Session::Transcribing {
                                job,
                                since,
                                race,
                                audio: whole,
                                screen,
                            }
                        }
                        Err(error) => {
                            self.finish(Notice::TranscriptionFailed(error.to_string()));
                            Session::Idle
                        }
                    }
                } else {
                    self.engine.discard();
                    self.finish(Notice::MicUnavailable("microphone closed".to_owned()));
                    Session::Idle
                }
            }
            (
                Session::Dictating {
                    armed,
                    fed,
                    capture_dir,
                    captures,
                    active_clip: None,
                    screen,
                    ..
                },
                Msg::MainReleased,
            ) => {
                let audio = self.mic.as_mut().map(|mic| mic.disarm(armed));
                let duration_ms = audio
                    .as_ref()
                    .map(|audio| (utterance_seconds(fed, audio) * 1_000.0).round() as u64)
                    .unwrap_or_default()
                    .max(captures.iter().map(capture_end_ms).max().unwrap_or(0));
                let capture_dir = if capture_dir.is_none() {
                    match self.recorder.session_dir() {
                        Ok(dir) => Some(dir),
                        Err(error) => {
                            self.flash(Notice::ScreenRecordingFailed(error.to_string()));
                            None
                        }
                    }
                } else {
                    capture_dir
                };
                let take = Take {
                    dir: capture_dir,
                    captures,
                };
                let whole = audio.as_ref().map(|audio| self.take_heard(audio));
                match audio.map(|audio| self.engine.submit(audio)) {
                    Some(Ok(job)) => {
                        self.show(Activity::Transcribing);
                        Session::TranscribingTake {
                            job,
                            take,
                            duration_ms,
                            since: Instant::now(),
                            audio: whole.unwrap_or_else(|| mic::Audio16k::silence(0.0)),
                            screen,
                        }
                    }
                    Some(Err(_)) | None => {
                        self.engine.discard();
                        self.spawn_take_package(take, duration_ms, engine::Transcription::empty())
                    }
                }
            }
            (state @ Session::Dictating { .. }, Msg::MainPressed) => state,
            (state @ Session::Dictating { .. }, Msg::CaptureStarted) => {
                self.show(Activity::Recording);
                state
            }
            (state @ Session::Dictating { .. }, Msg::VideoLocked) => {
                if matches!(
                    state,
                    Session::Dictating {
                        active_clip: Some(_),
                        ..
                    }
                ) {
                    self.show(Activity::RecordingLocked);
                } else {
                    self.gesture.request_unlock();
                }
                state
            }
            (state @ Session::Dictating { .. }, Msg::TakeLocked) => {
                self.show(Activity::Locked);
                state
            }
            (state @ Session::Dictating { .. }, Msg::CaptureEnded) => {
                self.show(self.take_activity());
                state
            }
            (
                Session::Dictating {
                    armed,
                    cloud,
                    since,
                    fed,
                    mut capture_dir,
                    mut captures,
                    active_clip,
                    screen,
                },
                Msg::ShotTaken(at),
            ) => {
                // Shift is one statement now, so a clip and a shot can never be
                // live at the same instant and this is always a real capture.
                let at_ms = capture_offset_ms(since, at);
                self.take_screenshot(&mut capture_dir, &mut captures, at_ms);
                Session::Dictating {
                    armed,
                    cloud,
                    since,
                    fed,
                    capture_dir,
                    captures,
                    active_clip,
                    screen,
                }
            }
            (
                Session::Dictating {
                    armed,
                    cloud,
                    since,
                    fed,
                    capture_dir,
                    captures,
                    active_clip,
                    screen,
                },
                Msg::ClipStarted(at),
            ) => {
                let active_clip = if active_clip.is_some() {
                    active_clip
                } else {
                    let result = match &capture_dir {
                        Some(dir) => self.recorder.start_in(&dir.join("live")),
                        None => self.recorder.start(),
                    };
                    match result {
                        Ok(active) => {
                            if self.share_take {
                                if let Some(dir) = &capture_dir {
                                    self.sharing.begin(dir);
                                }
                            }
                            Some(ActiveClip {
                                active,
                                started: at,
                                recording_start_ms: capture_offset_ms(since, Instant::now()),
                            })
                        }
                        Err(error) => {
                            self.flash(Notice::ScreenRecordingFailed(error.to_string()));
                            None
                        }
                    }
                };
                Session::Dictating {
                    armed,
                    cloud,
                    since,
                    fed,
                    capture_dir,
                    captures,
                    active_clip,
                    screen,
                }
            }
            (
                Session::Dictating {
                    armed,
                    cloud,
                    since,
                    fed,
                    capture_dir,
                    captures,
                    active_clip,
                    screen,
                },
                Msg::ClipEnded(at),
            ) => self.close_dictating_clip(
                Session::Dictating {
                    armed,
                    cloud,
                    since,
                    fed,
                    capture_dir,
                    captures,
                    active_clip,
                    screen,
                },
                at,
            ),
            (
                Session::Dictating {
                    armed,
                    capture_dir,
                    captures,
                    active_clip,
                    ..
                },
                Msg::Cancel,
            ) => {
                if let Some(mic) = self.mic.as_mut() {
                    let _ = mic.disarm(armed);
                }
                self.engine.discard();
                self.gesture.request_unlock();
                if let Some(clip) = active_clip {
                    clip.active.abort();
                }
                self.sharing.cancel(capture_dir.as_deref());
                discard_captures(capture_dir, captures);
                self.finish(Notice::Cancelled);
                Session::Idle
            }
            (state @ Session::Transcribing { .. }, Msg::MainPressed) => {
                self.flash(Notice::StillTranscribing);
                state
            }
            (Session::Transcribing { .. }, Msg::Cancel) => {
                self.finish(Notice::Cancelled);
                Session::Idle
            }
            (
                state @ Session::Transcribing { job, .. },
                Msg::Engine(engine::Event::Done(done, _result)),
            ) if job != done => state,
            (
                state @ Session::Transcribing {
                    race: Race::Holding(_),
                    ..
                },
                Msg::Engine(engine::Event::Done(_, _)),
            ) => state,
            (
                Session::Transcribing {
                    job,
                    since,
                    audio,
                    screen,
                    race: Race::Both,
                },
                Msg::Engine(engine::Event::Done(_, result)),
            ) if since.elapsed() < CLOUD_BUDGET => Session::Transcribing {
                job,
                since,
                audio,
                screen,
                race: Race::Holding(result),
            },
            (
                Session::Transcribing {
                    audio,
                    screen,
                    since,
                    ..
                },
                Msg::Engine(engine::Event::Done(_, result)),
            ) => self.finish_local(result, audio, screen, since),
            (
                Session::Transcribing {
                    since,
                    audio,
                    screen,
                    race: Race::Both | Race::Holding(_),
                    ..
                },
                Msg::Cloud(
                    _,
                    cloud::Report {
                        outcome: cloud::Outcome::Text(text),
                        ..
                    },
                ),
            ) => self.paste_dictation(text, Some(audio), screen, since, "cloud"),
            (
                Session::Transcribing {
                    job,
                    since,
                    audio,
                    screen,
                    race: Race::Both,
                },
                Msg::Cloud(
                    _,
                    cloud::Report {
                        outcome: cloud::Outcome::Missed(_),
                        ..
                    },
                ),
            ) => Session::Transcribing {
                job,
                since,
                audio,
                screen,
                race: Race::LocalOnly,
            },
            (
                Session::Transcribing {
                    since,
                    audio,
                    screen,
                    race: Race::Holding(result),
                    ..
                },
                Msg::Cloud(
                    _,
                    cloud::Report {
                        outcome: cloud::Outcome::Missed(_),
                        ..
                    },
                ),
            ) => self.finish_local(result, audio, screen, since),
            (state @ Session::TranscribingTake { .. }, Msg::MainPressed) => {
                self.flash(Notice::StillTranscribing);
                state
            }
            (Session::TranscribingTake { take, .. }, Msg::Cancel) => {
                self.sharing.cancel(take.dir.as_deref());
                discard_take(take);
                self.finish(Notice::Cancelled);
                Session::Idle
            }
            (
                state @ Session::TranscribingTake { job, .. },
                Msg::Engine(engine::Event::Done(done, _)),
            ) if job != done => state,
            (
                Session::TranscribingTake {
                    take, duration_ms, ..
                },
                Msg::Engine(engine::Event::Done(_, result)),
            ) => {
                let transcription = result.unwrap_or_else(|_| engine::Transcription::empty());
                if let Some(text) = &transcription.text {
                    self.history.record(text.as_str(), None);
                    self.timeline.dictated(text.as_str());
                }
                self.spawn_take_package(take, duration_ms, transcription)
            }
            (state @ Session::PackagingTake { turn, .. }, Msg::Packaged(done, _))
                if turn != done =>
            {
                state
            }
            (Session::PackagingTake { .. }, Msg::Packaged(_, result)) => match result {
                Ok(packaged) => {
                    let held = crate::pill::Held {
                        // A take with no narration still names what it caught.
                        text: packaged.spoken.clone().unwrap_or_else(|| {
                            packaged
                                .note
                                .clone()
                                .unwrap_or_else(|| "No narration.".to_owned())
                        }),
                        note: packaged.note.clone(),
                        clipboard: packaged.paste.clone(),
                        ..Default::default()
                    };
                    self.begin_paste(
                        Text::literal(packaged.paste),
                        paste::Clipboard::Keep,
                        held,
                        None,
                    )
                }
                Err(error) => {
                    self.finish(Notice::ScreenRecordingFailed(error));
                    Session::Idle
                }
            },
            (state @ Session::Pasting { turn, .. }, Msg::Paste(done, _)) if turn != done => state,
            (Session::Pasting { held, .. }, Msg::Paste(_, paste::Outcome(result))) => {
                match result {
                    Ok(paste::Landing::Pasted) => {
                        let _ = self.pill.send(PillEvent::Hide);
                        Session::Idle
                    }
                    Ok(paste::Landing::Held) => {
                        let _ = self.pill.send(PillEvent::Held(held));
                        Session::Idle
                    }
                    Err(paste::Error::AccessibilityDenied) => {
                        self.finish(Notice::CopiedNoPaste);
                        Session::Idle
                    }
                    Err(error) => {
                        self.hold_failed_paste(held, Notice::PasteFailed(error.to_string()));
                        Session::Idle
                    }
                }
            }
            (state, _) => state,
        };
        if !matches!(self.session, Session::Dictating { .. }) {
            self.heard = Vec::new();
        }
    }

    fn take_screenshot(
        &mut self,
        capture_dir: &mut Option<PathBuf>,
        captures: &mut Vec<Capture>,
        at_ms: u64,
    ) {
        let dir = match capture_dir.clone() {
            Some(dir) => Ok(dir),
            None => self.recorder.session_dir(),
        };
        match dir {
            Ok(dir) => {
                let path = dir
                    .join("shots")
                    .join(format!("{:03}.png", capture_screenshot_count(captures) + 1));
                match self.recorder.screenshot(&path) {
                    Ok(pending) => {
                        if self.share_take {
                            self.sharing.begin(&dir);
                        }
                        *capture_dir = Some(dir);
                        captures.push(Capture::Shot { at_ms, pending });
                        self.shot();
                    }
                    Err(error) => {
                        if captures.is_empty() {
                            let _ = std::fs::remove_dir_all(dir);
                        }
                        self.flash(Notice::ScreenRecordingFailed(error.to_string()));
                    }
                }
            }
            Err(error) => self.flash(Notice::ScreenRecordingFailed(error.to_string())),
        }
    }

    fn close_dictating_clip(&mut self, state: Session, at: Instant) -> Session {
        let Session::Dictating {
            armed,
            cloud,
            since,
            fed,
            mut capture_dir,
            mut captures,
            active_clip,
            screen,
        } = state
        else {
            return state;
        };
        if let Some(clip) = active_clip {
            if at.saturating_duration_since(clip.started) < MIN_RECORDING {
                clip.active.abort();
                let at_ms = capture_offset_ms(since, clip.started);
                self.take_screenshot(&mut capture_dir, &mut captures, at_ms);
            } else {
                let start_ms = capture_offset_ms(since, clip.started);
                let end_ms = capture_offset_ms(since, at);
                let path = clip.active.path().to_path_buf();
                let (finished_tx, finished) = std::sync::mpsc::channel();
                clip.active.stop(move |result| {
                    let _ = finished_tx.send(result);
                });
                captures.push(Capture::Clip {
                    start_ms,
                    end_ms,
                    recording_start_ms: clip.recording_start_ms,
                    path,
                    finished,
                });
            }
        }
        Session::Dictating {
            armed,
            cloud,
            since,
            fed,
            capture_dir,
            captures,
            active_clip: None,
            screen,
        }
    }

    /// What a take rests on once a capture inside it ends. A locked take goes
    /// back to looking locked, not to looking like a finger is on the trigger.
    fn take_activity(&self) -> Activity {
        if self.gesture.locked() {
            Activity::Locked
        } else {
            Activity::Listening
        }
    }

    fn deadline(&self) -> Option<Instant> {
        match &self.session {
            Session::Dictating { .. } => Some(self.next_mic_poll),
            Session::Transcribing {
                since,
                race: Race::Holding(_),
                ..
            } => Some(*since + CLOUD_BUDGET),
            Session::Transcribing { since, .. } | Session::TranscribingTake { since, .. } => {
                Some(*since + TRANSCRIBE_TIMEOUT)
            }
            Session::PackagingTake { since, .. } => Some(*since + PACKAGE_TIMEOUT),
            Session::Pasting { since, .. } => Some(*since + PASTE_TIMEOUT),
            Session::Idle => None,
        }
    }

    fn expire(&mut self) {
        if let Session::Dictating { .. } = &self.session {
            self.next_mic_poll = Instant::now() + RELEASE_POLL;
            // A locked take has no key left to poll, so the watchdog stands
            // down for it. The flag is cleared by the event tap itself if the
            // tap dies, and the take then ends here as it always would.
            let release = !self.gesture.held() && !self.gesture.locked();
            if release {
                self.gesture.request_unlock();
                self.trail.record("Dictating", "MissedRelease", "Dictating");
                self.step(Msg::MainReleased);
            } else if let Session::Dictating {
                armed, cloud, fed, ..
            } = &mut self.session
            {
                if let Some(audio) = self.mic.as_mut().map(|mic| mic.drain(armed)) {
                    if !audio.samples().is_empty() {
                        *fed += audio.samples().len();
                        self.heard.extend_from_slice(audio.samples());
                        cloud.feed(&audio);
                        self.engine.feed(audio);
                    }
                }
            }
            return;
        }
        // A slow engine is not a failed one. The job stays queued and its words
        // arrive later, so only the wait ends here, never the dictation.
        if matches!(
            self.session,
            Session::Transcribing { .. } | Session::TranscribingTake { .. }
        ) {
            let from = session_label(&self.session);
            let message = match std::mem::replace(&mut self.session, Session::Idle) {
                Session::Transcribing {
                    since,
                    audio,
                    screen,
                    race: Race::Holding(result),
                    ..
                } => {
                    self.session = self.finish_local(result, audio, screen, since);
                    "CloudBudget"
                }
                Session::Transcribing {
                    job, audio, screen, ..
                } => {
                    let notice = self.keep_late(job, &audio, screen);
                    self.finish(notice);
                    "Timeout"
                }
                Session::TranscribingTake {
                    job,
                    take,
                    duration_ms,
                    audio,
                    screen,
                    ..
                } => {
                    // The screenshots and video are already on disk, so the
                    // take is packaged now and its narration follows alone.
                    self.keep_late(job, &audio, screen);
                    self.session =
                        self.spawn_take_package(take, duration_ms, engine::Transcription::empty());
                    "Timeout"
                }
                _ => "Timeout",
            };
            let to = session_label(&self.session);
            self.trail.record(from, message, to);
            return;
        }
        let from = session_label(&self.session);
        match std::mem::replace(&mut self.session, Session::Idle) {
            Session::PackagingTake { .. } => self.finish(Notice::TimedOut("Saving")),
            Session::Pasting { held, .. } => {
                self.hold_failed_paste(held, Notice::TimedOut("Paste"))
            }
            state => {
                self.session = state;
                return;
            }
        }
        self.trail.record(from, "Timeout", "Idle");
    }

    fn hold_failed_paste(&self, held: crate::pill::Held, notice: Notice) {
        self.finish(notice);
        let _ = self.pill.send(PillEvent::Recovered(held));
    }

    /// The whole utterance as the engine received it: what was fed during the
    /// take, then the tail that goes with the release.
    fn take_heard(&mut self, tail: &mic::Audio16k) -> mic::Audio16k {
        let mut samples = std::mem::take(&mut self.heard);
        samples.extend_from_slice(tail.samples());
        mic::Audio16k::from_samples(samples)
    }

    /// Logs why a dictation came back without words and keeps its audio, so
    /// the cause can be heard rather than guessed.
    fn keep_empty(&mut self, why: &str, audio: &mic::Audio16k) {
        let file = self.empties.keep(audio).ok();
        self.empties.trim(EMPTY_TAKES_KEPT);
        let name = file
            .as_deref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let detail = format!(
            "why={why} {} file={name}",
            audio_detail(&[], audio.samples())
        );
        self.trail.note("Transcribing", "EngineEmpty", &detail);
    }

    /// Stops waiting on a job without giving up on it. Its words still come
    /// back as an ordinary `Done`, and the audio on disk covers an engine that
    /// never answers, for a retry from the menu.
    fn keep_late(&mut self, job: JobId, audio: &mic::Audio16k, screen: Screen) -> Notice {
        let path = self.saved.keep(audio).ok();
        let notice = if path.is_some() {
            Notice::Saved
        } else {
            Notice::SaveFailed
        };
        self.late.push(LateJob {
            job,
            path,
            screen: Some(screen),
        });
        notice
    }

    /// Words that missed their deadline. They are filed like any dictation but
    /// not pasted, because the cursor has likely moved on, so the pill holds
    /// them for a copy when nothing else is on screen.
    fn late_done(&mut self, job: JobId, result: Result<engine::Transcription, EngineError>) {
        let Some(index) = self.late.iter().position(|late| late.job == job) else {
            return;
        };
        let LateJob { path, screen, .. } = self.late.remove(index);
        let outcome = match result {
            Ok(engine::Transcription {
                text: Some(text),
                audio,
                ..
            }) if !stray_letter(text.as_str()) => {
                let text = match &screen {
                    Some(screen) => screen.spell(text),
                    None => text,
                };
                let spoken = audio.as_ref().map(crate::mic::Audio16k::duration);
                let id = self.ledger.mint();
                if let Some(audio) = audio {
                    self.ledger.dictated(&id, text.as_str(), audio);
                    if let Some(screen) = screen {
                        screen.save(id);
                    }
                }
                self.history
                    .record_recovery(text.as_str(), spoken, path.clone());
                self.recovered.retain(|path| path.exists());
                let held = crate::pill::Held {
                    id: self.mint_turn().0,
                    text: text.as_str().to_owned(),
                    note: None,
                    clipboard: text.as_str().to_owned(),
                    recovery: path.clone().map_or(
                        crate::pill::Recovery::AwaitingCopy,
                        crate::pill::Recovery::SavedAudio,
                    ),
                };
                if self.pill.send(PillEvent::Recovered(held)).is_ok() {
                    if let Some(path) = path {
                        self.recovered.insert(path);
                    }
                }
                "LateText"
            }
            Ok(_) => "LateEmpty",
            // Kept on disk, so the menu can offer another pass.
            Err(_) => "LateFailed",
        };
        let state = session_label(&self.session);
        self.trail.record(state, outcome, state);
    }

    /// Sends every saved dictation through the engine again, oldest first.
    /// Their words come back as late jobs, so they are filed the same way.
    fn retry_saved(&mut self) {
        if !matches!(self.session, Session::Idle) {
            self.flash(Notice::Info("Finish this dictation first".to_owned()));
            return;
        }
        match &self.readiness {
            Readiness::Loading(progress) => {
                self.finish(Notice::Loading(progress.phase, progress.percent()));
                self.announce_ready = true;
                return;
            }
            Readiness::Broken(error) => {
                self.finish(Notice::Unavailable(error.clone()));
                return;
            }
            Readiness::Ready => {}
        }
        let mut sent = 0;
        let mut waiting = 0;
        for path in self.saved.list() {
            if self.recovered.contains(&path) {
                continue;
            }
            if self
                .late
                .iter()
                .any(|late| late.path.as_ref() == Some(&path))
            {
                waiting += 1;
                continue;
            }
            let audio = match mic::Audio16k::from_wav(&path) {
                Ok(audio) => audio,
                Err(_) => {
                    // Set aside rather than deleted, and out of the menu's count.
                    let _ = std::fs::rename(&path, path.with_extension("wav.unreadable"));
                    continue;
                }
            };
            // Fed rather than submitted whole, so a long take is cut into the
            // same chunks it would have been while it was spoken.
            self.engine.discard();
            self.engine.feed(audio);
            match self.engine.submit(mic::Audio16k::silence(0.0)) {
                Ok(job) => {
                    self.late.push(LateJob {
                        job,
                        path: Some(path),
                        screen: None,
                    });
                    sent += 1;
                }
                Err(error) => {
                    self.finish(Notice::TranscriptionFailed(error.to_string()));
                    return;
                }
            }
        }
        if sent > 0 {
            self.flash(Notice::Info(match sent {
                1 => "Transcribing 1 saved dictation".to_owned(),
                count => format!("Transcribing {count} saved dictations"),
            }));
        } else if waiting > 0 {
            self.flash(Notice::StillTranscribing);
        }
    }

    fn spawn_take_package(
        &mut self,
        take: Take,
        duration_ms: u64,
        transcription: engine::Transcription,
    ) -> Session {
        let turn = self.mint_turn();
        let tx = self.tx.clone();
        let sharing = self.sharing.clone();
        let ended = chrono::Local::now();
        // Whoever opens a shared take has no use for it, and need not know.
        let around = (!self.share_take)
            .then(|| {
                let began = ended - chrono::Duration::milliseconds(duration_ms as i64);
                self.timeline.pointer(began, ended)
            })
            .flatten();
        self.pending_output.insert(turn);
        std::thread::spawn(move || {
            let mut captured = Vec::new();
            for capture in take.captures {
                match capture {
                    Capture::Shot { at_ms, pending } => {
                        if let Some(path) = pending.finish() {
                            captured.push(clip::SessionCapture::Shot(clip::Shot { at_ms, path }));
                        }
                    }
                    Capture::Clip {
                        start_ms,
                        end_ms,
                        recording_start_ms,
                        path,
                        finished,
                    } => {
                        if matches!(finished.recv(), Ok(recorder::Finished(Ok(_)))) {
                            captured.push(clip::SessionCapture::Clip(clip::SessionClip {
                                start_ms,
                                end_ms,
                                recording_start_ms,
                                path,
                            }));
                        }
                    }
                }
            }
            let take_dir = take.dir.clone();
            let empty = captured.is_empty();
            let result = clip::package_take(take.dir, duration_ms, &transcription, captured)
                .map(|packaged| {
                    if let Some(around) = around {
                        let added = std::fs::OpenOptions::new()
                            .append(true)
                            .open(&packaged.markdown)
                            .and_then(|mut file| file.write_all(around.as_bytes()));
                        if let Err(error) = added {
                            eprintln!("could not point the take at the timeline: {error}");
                        }
                    }
                    let paste = if empty {
                        sharing.cancel(take_dir.as_deref());
                        packaged.paste
                    } else {
                        sharing.finalize_paste(&packaged.markdown, packaged.paste)
                    };
                    Packaged {
                        paste,
                        spoken: packaged.spoken,
                        note: packaged.note,
                    }
                })
                .map_err(|error| error.to_string());
            if result.is_err() {
                sharing.cancel(take_dir.as_deref());
            }
            let _ = tx.send(Msg::Packaged(turn, result));
        });
        self.show(Activity::Finalizing);
        Session::PackagingTake {
            turn,
            since: Instant::now(),
        }
    }

    fn finish_local(
        &mut self,
        result: Result<engine::Transcription, EngineError>,
        whole: mic::Audio16k,
        screen: Screen,
        since: Instant,
    ) -> Session {
        match result {
            Ok(engine::Transcription {
                text: Some(text),
                audio,
                ..
            }) if !stray_letter(text.as_str()) => {
                self.paste_dictation(text, audio, screen, since, "local")
            }
            Ok(transcription) => {
                let why = if transcription.text.is_some() {
                    "stray-letter"
                } else {
                    "no-text"
                };
                self.keep_empty(why, &whole);
                self.finish(Notice::NothingHeard);
                Session::Idle
            }
            Err(error) => {
                self.keep_empty("error", &whole);
                self.finish(Notice::TranscriptionFailed(error.to_string()));
                Session::Idle
            }
        }
    }

    fn paste_dictation(
        &mut self,
        text: Text,
        audio: Option<mic::Audio16k>,
        screen: Screen,
        since: Instant,
        engine: &str,
    ) -> Session {
        let text = screen.spell(text);
        let spoken = audio.as_ref().map(mic::Audio16k::duration);
        let id = self.ledger.mint();
        if let Some(audio) = audio {
            self.ledger.dictated(&id, text.as_str(), audio);
            screen.save(id.clone());
        }
        self.ledger
            .context(&id, &self.engine.context_used(), text.as_str());
        self.history.record(text.as_str(), spoken);
        self.timeline.dictated(text.as_str());
        crate::setup::note_dictation();
        let held = crate::pill::Held {
            text: text.as_str().to_owned(),
            note: None,
            clipboard: text.as_str().to_owned(),
            ..Default::default()
        };
        self.trail.note(
            "Transcribing",
            "DictationPaste",
            &format!("engine={engine} wait_ms={}", since.elapsed().as_millis()),
        );
        self.begin_paste(
            text.followed_by_space(),
            paste::Clipboard::RestorePrior,
            held,
            Some(id),
        )
    }

    /// `held` is what the pill shows if nothing turns out to be able to receive
    /// the text. It rides with the state, so it cannot outlive the paste.
    fn begin_paste(
        &mut self,
        text: Text,
        clipboard: paste::Clipboard,
        mut held: crate::pill::Held,
        dictation: Option<crate::ledger::Id>,
    ) -> Session {
        let turn = self.mint_turn();
        held.id = turn.0;
        let tx = self.tx.clone();
        self.pending_output.insert(turn);
        self.paste
            .paste(text, clipboard, dictation, move |outcome| {
                let _ = tx.send(Msg::Paste(turn, outcome));
            });
        Session::Pasting {
            turn,
            since: Instant::now(),
            held,
        }
    }

    fn mint_turn(&mut self) -> Turn {
        self.next_turn = self.next_turn.wrapping_add(1);
        Turn(self.next_turn)
    }

    fn quit(&mut self) {
        match std::mem::replace(&mut self.session, Session::Idle) {
            Session::Dictating {
                armed,
                capture_dir,
                captures,
                active_clip,
                ..
            } => {
                if let Some(mic) = self.mic.as_mut() {
                    let _ = mic.disarm(armed);
                }
                self.engine.discard();
                self.gesture.request_unlock();
                if let Some(clip) = active_clip {
                    clip.active.abort();
                }
                self.sharing.cancel(capture_dir.as_deref());
                discard_captures(capture_dir, captures);
            }
            // Words still owed at quit wait on disk for a retry after relaunch.
            Session::Transcribing { audio, .. } => {
                let _ = self.saved.keep(&audio);
            }
            Session::TranscribingTake { take, audio, .. } => {
                let _ = self.saved.keep(&audio);
                self.sharing.cancel(take.dir.as_deref());
                discard_take(take);
            }
            _ => {}
        }
    }

    fn show(&self, activity: Activity) {
        let _ = self.pill.send(PillEvent::Show(activity));
    }

    fn shot(&self) {
        let _ = self.pill.send(PillEvent::Shot);
    }

    fn flash(&self, notice: Notice) {
        let _ = self.pill.send(PillEvent::Flash(notice));
    }

    fn finish(&self, notice: Notice) {
        let _ = self.pill.send(PillEvent::Finish(notice));
    }

    fn publish_status(&self, status: EngineStatus) {
        *self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = status;
    }
}

fn capture_offset_ms(since: Instant, at: Instant) -> u64 {
    let offset = if at >= since {
        mic::PREROLL + at.duration_since(since)
    } else {
        mic::PREROLL.saturating_sub(since.duration_since(at))
    };
    u64::try_from(offset.as_millis()).unwrap_or(u64::MAX)
}

fn utterance_seconds(fed: usize, tail: &mic::Audio16k) -> f32 {
    (fed + tail.samples().len()) as f32 / mic::RATE as f32
}

/// Length and loudness of a dictation's audio, for the trail. Never its words.
fn audio_detail(fed: &[f32], tail: &[f32]) -> String {
    let samples = fed.iter().chain(tail);
    let count = fed.len() + tail.len();
    let peak = samples
        .clone()
        .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
    let power = samples
        .map(|sample| f64::from(*sample).powi(2))
        .sum::<f64>();
    let rms = if count == 0 {
        0.0
    } else {
        (power / count as f64).sqrt()
    };
    format!(
        "secs={:.2} peak={peak:.3} rms={rms:.4}",
        count as f32 / mic::RATE as f32
    )
}

fn incomplete_dictation_notice(
    fed: usize,
    tail: &mic::Audio16k,
    mic_live: bool,
    mic_heard: bool,
) -> Option<Notice> {
    if fed == 0 && tail.samples().is_empty() && !mic_live {
        Some(Notice::MicUnavailable("audio stream stopped".to_owned()))
    } else if utterance_seconds(fed, tail) < (mic::PREROLL + MIN_DICTATION).as_secs_f32() {
        Some(Notice::NothingHeard)
    } else if !mic_heard {
        Some(Notice::MicSilent)
    } else {
        None
    }
}

fn capture_end_ms(capture: &Capture) -> u64 {
    match capture {
        Capture::Shot { at_ms, .. } => *at_ms,
        Capture::Clip { end_ms, .. } => *end_ms,
    }
}

fn capture_screenshot_count(captures: &[Capture]) -> usize {
    captures
        .iter()
        .filter(|capture| matches!(capture, Capture::Shot { .. }))
        .count()
}

fn discard_captures(dir: Option<PathBuf>, captures: Vec<Capture>) {
    discard_take(Take { dir, captures });
}

fn discard_take(take: Take) {
    std::thread::spawn(move || {
        for capture in take.captures {
            match capture {
                Capture::Shot { pending, .. } => {
                    let _ = pending.finish();
                }
                Capture::Clip { path, finished, .. } => {
                    let _ = finished.recv();
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        if let Some(dir) = take.dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    });
}

fn session_label(session: &Session) -> &'static str {
    match session {
        Session::Idle => "Idle",
        Session::Dictating { .. } => "Dictating",
        Session::Transcribing { .. } => "Transcribing",
        Session::TranscribingTake { .. } => "Transcribing",
        Session::PackagingTake { .. } => "Packaging",
        Session::Pasting { .. } => "Pasting",
    }
}

pub fn msg_label(message: &Msg) -> &'static str {
    match message {
        Msg::Engine(engine::Event::Timing(..)) => "EngineTiming",
        Msg::Cloud(..) => "Cloud",
        Msg::Deadline(_) => "Deadline",
        Msg::MainPressed => "MainPressed",
        Msg::MainReleased => "MainReleased",
        Msg::CaptureStarted => "CaptureStarted",
        Msg::CaptureEnded => "CaptureEnded",
        Msg::ShotTaken(_) => "ShotTaken",
        Msg::ClipStarted(_) => "ClipStarted",
        Msg::ClipEnded(_) => "ClipEnded",
        Msg::TakeLocked => "TakeLocked",
        Msg::VideoLocked => "VideoLocked",
        Msg::TriggerEdge {
            held: true,
            shift: true,
            ..
        } => "TriggerWithShift",
        Msg::TriggerEdge {
            held: true,
            shift: false,
            ..
        } => "TriggerWithoutShift",
        Msg::TriggerEdge { held: false, .. } => "TriggerUp",
        Msg::TriggerReset => "TriggerReset",
        Msg::TriggerReady => "TriggerReady",
        Msg::TriggerUnavailable => "TriggerUnavailable",
        Msg::HoldIgnored(why) => why.label(),
        Msg::Cancel => "Cancel",
        Msg::Quit => "Quit",
        Msg::RetryEngine => "RetryEngine",
        Msg::RetrySaved => "RetrySaved",
        Msg::PrepareUpdate { .. } => "PrepareUpdate",
        Msg::UpdateAborted => "UpdateAborted",
        Msg::KeepMicOpen => "KeepMicOpen",
        Msg::Engine(engine::Event::Progress(_)) => "EngineProgress",
        Msg::Engine(engine::Event::Ready(_)) => "EngineReady",
        Msg::Engine(engine::Event::Preview(..)) => "EnginePreview",
        Msg::Engine(engine::Event::Done(_, _)) => "EngineDone",
        Msg::Packaged(_, Ok(_)) => "PackagedOk",
        Msg::Packaged(_, Err(_)) => "PackagedErr",
        Msg::Paste(_, paste::Outcome(Ok(paste::Landing::Pasted))) => "PasteOk",
        Msg::Paste(_, paste::Outcome(Ok(paste::Landing::Held))) => "PasteHeld",
        Msg::Paste(_, paste::Outcome(Err(_))) => "PasteErr",
    }
}

pub struct Trail(Option<std::fs::File>);

impl Trail {
    pub fn from_env() -> Trail {
        let path = std::env::var_os("SEE_COMPUTER_STATE_LOG")
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::paths::app_support().join("events.tsv"));
        let file = (|| {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).ok()?;
            }
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()
        })();
        Trail(file)
    }

    #[cfg(test)]
    pub fn off() -> Trail {
        Trail(None)
    }

    pub fn record(&mut self, from: &str, msg: &str, to: &str) {
        self.record_at(from, msg, to, std::time::SystemTime::now());
    }

    /// A row that changes no state and carries measurements in a fifth column.
    fn note(&mut self, state: &str, msg: &str, detail: &str) {
        self.write(
            state,
            msg,
            state,
            std::time::SystemTime::now(),
            Some(detail),
        );
    }

    fn record_at(&mut self, from: &str, msg: &str, to: &str, at: std::time::SystemTime) {
        self.write(from, msg, to, at, None);
    }

    fn write(
        &mut self,
        from: &str,
        msg: &str,
        to: &str,
        at: std::time::SystemTime,
        detail: Option<&str>,
    ) {
        let Some(file) = self.0.as_mut() else {
            return;
        };
        // Keep at most 1 MiB of event labels. Never record key contents or speech.
        if file
            .metadata()
            .is_ok_and(|metadata| metadata.len() >= 1024 * 1024)
        {
            let _ = file.set_len(0);
        }
        let millis = at
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let _ = match detail {
            Some(detail) => writeln!(file, "{millis}\t{from}\t{msg}\t{to}\t{detail}"),
            None => writeln!(file, "{millis}\t{from}\t{msg}\t{to}"),
        };
        let _ = file.flush();
    }
}

#[cfg(test)]
mod tests;

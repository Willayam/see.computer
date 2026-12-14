//! The C interface. See `include/see_core.h`.

use std::ffi::{c_char, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Instant;

use crate::boost::Lexicon;
use crate::cloud::{Cloud, Report, Stream};
use crate::engine::{Event, Loader, Models, Phase, Worker};
use crate::mic::Audio16k;
use crate::race::{Action, Comparison, Race, Source, Take};

const PROGRESS_DOWNLOADING: i32 = 0;
const PROGRESS_LOADING: i32 = 1;
const PROGRESS_WARMING: i32 = 2;
const READY: i32 = 3;
const FAILED: i32 = 4;
const PREVIEW: i32 = 5;
const DONE: i32 = 6;
const CLOUD_REPORT: i32 = 7;
const COMPARE: i32 = 8;

type Callback = extern "C" fn(*mut c_void, i32, u64, u64, *const c_char);

pub struct SeeEngine {
    worker: Worker,
    events: mpsc::Sender<Message>,
    cloud: Cloud,
    stream: Option<(u64, Stream)>,
}

enum Message {
    Engine(Event),
    Finish(Take, bool, Instant),
    Cloud(u64, Report),
    Begin,
    Cancel,
}

impl From<Event> for Message {
    fn from(event: Event) -> Self {
        Self::Engine(event)
    }
}

impl From<(u64, Report)> for Message {
    fn from((utterance, report): (u64, Report)) -> Self {
        Self::Cloud(utterance, report)
    }
}

#[derive(Clone, Copy)]
struct Sink(Callback, *mut c_void);
unsafe impl Send for Sink {}

impl Sink {
    fn send(self, kind: i32, a: u64, b: u64, text: &str) {
        let text = CString::new(text.replace('\0', "")).unwrap_or_default();
        (self.0)(self.1, kind, a, b, text.as_ptr());
    }
}

fn owned_path(raw: *const c_char) -> PathBuf {
    PathBuf::from(
        unsafe { CStr::from_ptr(raw) }
            .to_string_lossy()
            .into_owned(),
    )
}

/// # Safety
/// Both paths are NUL-terminated. `context` stays valid for the process's life.
#[no_mangle]
pub unsafe extern "C" fn see_engine_start(
    models: *const c_char,
    dictionary: *const c_char,
    previews: bool,
    context: *mut c_void,
    callback: Callback,
) -> *mut SeeEngine {
    crate::paths::set(owned_path(models), owned_path(dictionary));
    std::env::set_var("SEE_COMPUTER_PREVIEW", if previews { "1" } else { "0" });
    let (reply, events) = mpsc::channel::<Message>();
    let worker = Worker::spawn(Loader::Models(Models::default_root()), reply.clone());
    let sink = Sink(callback, context);
    crate::qos::spawn("see-events", crate::qos::Class::Keystroke, move || {
        run_events(sink, events);
    });
    Box::into_raw(Box::new(SeeEngine {
        worker,
        events: reply,
        cloud: Cloud::with_key(false, Lexicon::default_path(), None),
        stream: None,
    }))
}

/// # Safety
/// The handle came from `see_engine_start`. No other call may use it during or after release.
#[no_mangle]
pub unsafe extern "C" fn see_engine_release(engine: *mut SeeEngine) {
    drop(Box::from_raw(engine));
}

fn forward(sink: Sink, event: Event) {
    match event {
        Event::Timing(..) | Event::Done(..) => {}
        Event::Progress(progress) => {
            let kind = match progress.phase {
                Phase::Downloading | Phase::Offline => PROGRESS_DOWNLOADING,
                Phase::Loading => PROGRESS_LOADING,
                Phase::Warming => PROGRESS_WARMING,
            };
            sink.send(kind, progress.done, progress.total.unwrap_or(0), "");
        }
        Event::Ready(Ok(())) => sink.send(READY, 0, 0, ""),
        Event::Ready(Err(error)) => sink.send(FAILED, 0, 0, &error.to_string()),
        Event::Preview(utterance, text) => sink.send(PREVIEW, utterance, 0, &text),
    }
}

fn run_events(sink: Sink, events: mpsc::Receiver<Message>) {
    use mpsc::RecvTimeoutError::{Disconnected, Timeout};

    let mut race = Race::default();
    loop {
        let message = if let Some(deadline) = race.deadline() {
            events.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        } else {
            events.recv().map_err(|_| Disconnected)
        };
        let action = match message {
            Ok(Message::Finish(take, live, since)) => {
                race.finish(take, live, since);
                Action::Wait
            }
            Ok(Message::Begin) => {
                race.begin();
                Action::Wait
            }
            Ok(Message::Cancel) => {
                race.cancel();
                Action::Wait
            }
            Ok(Message::Engine(Event::Done(job, result))) => race.local(
                job,
                result.map(|transcription| transcription.text),
                Instant::now(),
            ),
            Ok(Message::Engine(event)) => {
                forward(sink, event);
                Action::Wait
            }
            Ok(Message::Cloud(utterance, mut report)) => {
                forward_action(sink, race.cloud(utterance, &mut report, Instant::now()));
                let metadata = serde_json::json!({
                    "outcome": report.outcome.label(),
                    "open_ms": report.open_ms,
                    "ready_ms": report.ready_ms,
                    "reply_ms": report.reply_ms,
                });
                sink.send(CLOUD_REPORT, utterance, 0, &metadata.to_string());
                continue;
            }
            Err(Timeout) => race.tick(Instant::now()),
            Err(Disconnected) => break,
        };
        forward_action(sink, action);
    }
}

fn forward_action(sink: Sink, action: Action) {
    match action {
        Action::Wait => {}
        Action::Compare(comparison) => compare(sink, comparison),
        Action::Deliver {
            job,
            result,
            source,
            comparison,
        } => {
            match result {
                Ok(text) => sink.send(
                    DONE,
                    job.0,
                    source_code(source),
                    text.as_ref().map_or("", |text| text.as_str()),
                ),
                Err(error) => sink.send(DONE, job.0, 1, &error.to_string()),
            }
            if let Some(comparison) = comparison {
                compare(sink, comparison);
            }
        }
    }
}

fn compare(sink: Sink, comparison: Comparison) {
    let payload = serde_json::json!({
        "ms": comparison.elapsed.as_millis() as u64,
        "delivered_ms": comparison.delivered.as_millis() as u64,
        "text": comparison.text.as_str(),
    });
    sink.send(
        COMPARE,
        comparison.job.0,
        source_code(comparison.source),
        &payload.to_string(),
    );
}

fn source_code(source: Source) -> u64 {
    match source {
        Source::Local => 0,
        Source::Cloud => 2,
    }
}

/// # Safety
/// `engine` came from `see_engine_start`. `key` is null or NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn see_engine_cloud(
    engine: *mut SeeEngine,
    enabled: bool,
    key: *const c_char,
) {
    let key = (!key.is_null())
        .then(|| CStr::from_ptr(key).to_str().ok())
        .flatten()
        .filter(|key| !key.is_empty())
        .map(str::to_owned);
    (*engine).cloud = Cloud::with_key(enabled, Lexicon::default_path(), key);
}

/// # Safety
/// `engine` came from `see_engine_start`.
#[no_mangle]
pub unsafe extern "C" fn see_engine_begin(engine: *mut SeeEngine) -> u64 {
    let engine = &mut *engine;
    let _ = engine.events.send(Message::Begin);
    let (terms, receiver) = mpsc::channel();
    let _ = terms.send(Vec::new());
    let utterance = engine.worker.begin_context(receiver);
    engine.stream = Some((
        utterance,
        engine.cloud.begin(utterance, engine.events.clone()),
    ));
    utterance
}

fn audio(samples: *const f32, count: usize) -> Audio16k {
    if samples.is_null() || count == 0 {
        return Audio16k::from_samples(Vec::new());
    }
    Audio16k::from_samples(unsafe { std::slice::from_raw_parts(samples, count) }.to_vec())
}

/// # Safety
/// `engine` came from `see_engine_start`. `samples` holds `count` 16 kHz mono floats.
#[no_mangle]
pub unsafe extern "C" fn see_engine_feed(
    engine: *mut SeeEngine,
    samples: *const f32,
    count: usize,
) {
    let engine = &*engine;
    let audio = audio(samples, count);
    if let Some((_, stream)) = &engine.stream {
        stream.feed(&audio);
    }
    engine.worker.feed(audio);
}

/// # Safety
/// `engine` came from `see_engine_start`. `samples` holds `count` 16 kHz mono floats.
#[no_mangle]
pub unsafe extern "C" fn see_engine_finish(
    engine: *mut SeeEngine,
    samples: *const f32,
    count: usize,
) -> u64 {
    let since = Instant::now();
    let engine = &mut *engine;
    let Some((utterance, stream)) = engine.stream.take() else {
        return 0;
    };
    let tail = audio(samples, count);
    let job = engine.worker.next_job_id();
    let take = Take { job, utterance };
    // Both workers can reply immediately, so register the race first.
    let _ = engine
        .events
        .send(Message::Finish(take, stream.is_live(), since));
    stream.finish(&tail);
    if let Err(error) = engine.worker.submit(tail) {
        let _ = engine.events.send(Event::Done(job, Err(error)).into());
    }
    job.0
}

/// # Safety
/// `engine` came from `see_engine_start`.
#[no_mangle]
pub unsafe extern "C" fn see_engine_discard(engine: *mut SeeEngine) {
    let engine = &mut *engine;
    let _ = engine.events.send(Message::Cancel);
    engine.stream = None;
    engine.worker.discard();
}

/// # Safety
/// `engine` came from `see_engine_start`.
#[no_mangle]
pub unsafe extern "C" fn see_engine_warm(engine: *mut SeeEngine) {
    (*engine).worker.warm();
}

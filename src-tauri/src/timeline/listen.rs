use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, NaiveTime, TimeDelta, TimeZone};

use crate::engine::{chunk_cut, Engine};
use crate::mic::Audio16k;
use crate::qos::{self, Class};

use super::store::{self, Event, Source, What};

const RATE: usize = crate::mic::RATE as usize;
const FRAME: usize = RATE / 50;
const PRE_ROLL: usize = 20;
const OPEN_WINDOW: usize = 5;
const CLOSE: usize = 75 * FRAME;
const TAIL: usize = 15 * FRAME;
const MIN_VOICED: usize = 15;
const CHUNK_TARGET: usize = 20 * RATE;
const CHUNK_MAX: usize = 30 * RATE;
const FLOOR_HISTORY: usize = 1_000;
const FLOOR_BINS: usize = 101;
const FLOOR_STEP: f32 = 0.0001;

fn sample_time(samples: usize) -> TimeDelta {
    TimeDelta::nanoseconds(samples as i64 * (1_000_000_000 / RATE as i64))
}

#[derive(Debug, PartialEq)]
pub struct Stretch {
    pub source: Source,
    pub at: DateTime<Local>,
    pub samples: Vec<f32>,
}

impl Stretch {
    pub fn until(&self) -> DateTime<Local> {
        self.at + sample_time(self.samples.len())
    }
}

struct NoiseFloor {
    history: VecDeque<usize>,
    counts: [usize; FLOOR_BINS],
}

impl NoiseFloor {
    fn new() -> Self {
        Self {
            history: VecDeque::with_capacity(FLOOR_HISTORY),
            counts: [0; FLOOR_BINS],
        }
    }

    fn threshold(&self) -> f32 {
        let rank = self.history.len().saturating_sub(1) / 5;
        let mut count = 0;
        for (bin, n) in self.counts.iter().enumerate() {
            count += n;
            if count > rank {
                return (3.0 * bin as f32 * FLOOR_STEP).max(0.0008);
            }
        }
        0.0008
    }

    fn observe(&mut self, rms: f32) {
        if self.history.len() == FLOOR_HISTORY {
            self.counts[self.history.pop_front().unwrap()] -= 1;
        }
        let bin = ((rms / FLOOR_STEP).round() as usize).min(FLOOR_BINS - 1);
        self.history.push_back(bin);
        self.counts[bin] += 1;
    }
}

struct Frame {
    samples: [f32; FRAME],
    loud: bool,
}

struct Open {
    stretch: Stretch,
    voiced: usize,
    quiet: usize,
    next_cut: usize,
}

pub struct Gate {
    source: Source,
    floor: NoiseFloor,
    preroll: VecDeque<Frame>,
    partial: [f32; FRAME],
    filled: usize,
    next_at: Option<DateTime<Local>>,
    open: Option<Open>,
}

impl Gate {
    pub fn new(source: Source) -> Self {
        Self {
            source,
            floor: NoiseFloor::new(),
            preroll: VecDeque::with_capacity(PRE_ROLL + 1),
            partial: [0.0; FRAME],
            filled: 0,
            next_at: None,
            open: None,
        }
    }

    pub fn push(&mut self, mut samples: &[f32], at: DateTime<Local>) -> Vec<Stretch> {
        let mut ready = Vec::new();
        if samples.is_empty() {
            return ready;
        }
        if self
            .next_at
            .is_some_and(|expected| (at - expected).abs() > TimeDelta::milliseconds(250))
        {
            ready.extend(self.finish());
        }
        let mut cursor = if self.open.is_some() {
            self.next_at.unwrap_or(at)
        } else {
            at
        };
        while !samples.is_empty() {
            let count = (FRAME - self.filled).min(samples.len());
            self.partial[self.filled..self.filled + count].copy_from_slice(&samples[..count]);
            self.filled += count;
            cursor += sample_time(count);
            samples = &samples[count..];
            if self.filled == FRAME {
                self.filled = 0;
                self.frame(cursor, &mut ready);
            }
        }
        self.next_at = Some(cursor);
        ready
    }

    fn frame(&mut self, end: DateTime<Local>, ready: &mut Vec<Stretch>) {
        let rms = (self
            .partial
            .iter()
            .map(|sample| sample * sample)
            .sum::<f32>()
            / FRAME as f32)
            .sqrt();
        let threshold = match self.source {
            Source::System => 0.0005,
            Source::Mic => {
                let threshold = self.floor.threshold();
                self.floor.observe(rms);
                threshold
            }
        };
        let loud = rms > threshold;
        if self.preroll.len() > PRE_ROLL {
            self.preroll.pop_front();
        }
        self.preroll.push_back(Frame {
            samples: self.partial,
            loud,
        });

        if let Some(open) = &mut self.open {
            open.stretch.samples.extend_from_slice(&self.partial);
            open.voiced += usize::from(loud);
            open.quiet = if loud { 0 } else { open.quiet + FRAME };
            if open.quiet >= CLOSE {
                ready.extend(self.close());
                return;
            }

            let len = open.stretch.samples.len();
            if open.voiced < MIN_VOICED {
                if len >= CHUNK_MAX {
                    self.close();
                }
                return;
            }
            if len >= open.next_cut {
                // Check at sample counts so capture buffer sizes cannot move a cut.
                open.next_cut = (open.next_cut + RATE).min(CHUNK_MAX);
                if let Some(cut) = chunk_cut(&open.stretch.samples[..len.min(CHUNK_MAX)]) {
                    let cut = ((cut + FRAME / 2) / FRAME) * FRAME;
                    let remainder = open.stretch.samples.split_off(cut);
                    let at = open.stretch.until();
                    let samples = std::mem::replace(&mut open.stretch.samples, remainder);
                    ready.push(Stretch {
                        source: self.source,
                        at: std::mem::replace(&mut open.stretch.at, at),
                        samples,
                    });
                    open.next_cut = CHUNK_TARGET;
                }
            }
        } else if self
            .preroll
            .iter()
            .rev()
            .take(OPEN_WINDOW)
            .filter(|frame| frame.loud)
            .count()
            >= 3
        {
            let samples: Vec<_> = self
                .preroll
                .iter()
                .flat_map(|frame| frame.samples)
                .collect();
            let voiced = self.preroll.iter().filter(|frame| frame.loud).count();
            let quiet = self
                .preroll
                .iter()
                .rev()
                .take_while(|frame| !frame.loud)
                .count()
                * FRAME;
            self.open = Some(Open {
                stretch: Stretch {
                    source: self.source,
                    at: end - sample_time(samples.len()),
                    samples,
                },
                voiced,
                quiet,
                next_cut: CHUNK_TARGET,
            });
        }
    }

    fn close(&mut self) -> Option<Stretch> {
        let mut open = self.open.take()?;
        let trim = open.quiet.saturating_sub(TAIL);
        open.stretch
            .samples
            .truncate(open.stretch.samples.len().saturating_sub(trim));
        (open.voiced >= MIN_VOICED && !open.stretch.samples.is_empty()).then_some(open.stretch)
    }

    pub fn finish(&mut self) -> Option<Stretch> {
        if let Some(open) = &mut self.open {
            open.stretch
                .samples
                .extend_from_slice(&self.partial[..self.filled]);
            if open.quiet > 0 {
                open.quiet += self.filled;
            }
        }
        let stretch = self.close();
        *self = Self::new(self.source);
        stretch
    }
}

const MEMORY_LIMIT: usize = 8;
const BUSY_POLL: Duration = Duration::from_millis(200);
const LOAD_RETRY: Duration = Duration::from_secs(60);
const ENGINE_IDLE: Duration = Duration::from_secs(5 * 60);
const TEMP_PREFIX: &str = ".tmp-";

type Load = Box<dyn Fn() -> Result<Box<dyn Engine>, String> + Send>;
type Write = Box<dyn Fn(&Path, &[f32]) -> io::Result<()> + Send>;
type Read = Box<dyn Fn(&Path) -> Option<Audio16k> + Send>;
type Busy = Box<dyn Fn() -> bool + Send>;
type Heard = Box<dyn Fn(&Event) + Send>;

pub struct Deps {
    pub load: Load,
    pub write: Write,
    pub read: Read,
    pub busy: Busy,
    pub heard: Heard,
}

struct Job {
    source: Source,
    at: DateTime<Local>,
    path: PathBuf,
    samples: Option<Vec<f32>>,
}

#[derive(Default)]
struct Queue {
    fresh: VecDeque<Job>,
    recovered: VecDeque<Job>,
}

impl Queue {
    fn push(&mut self, mut job: Job) {
        if self.fresh.len() >= MEMORY_LIMIT {
            job.samples = None;
        }
        self.fresh.push_back(job);
    }
}

struct Work {
    queue: Mutex<Queue>,
    pending: AtomicUsize,
    stopped: AtomicBool,
}

pub struct Transcriber {
    input: Option<SyncSender<Stretch>>,
    writer: Option<JoinHandle<()>>,
    reader: Option<JoinHandle<()>>,
    work: Arc<Work>,
}

impl Transcriber {
    pub fn start(root: PathBuf, deps: Deps) -> Self {
        let recovered = recover(&root, Local::now());
        let work = Arc::new(Work {
            pending: AtomicUsize::new(recovered.len()),
            queue: Mutex::new(Queue {
                recovered,
                ..Queue::default()
            }),
            stopped: AtomicBool::new(false),
        });
        let (input, incoming) = mpsc::sync_channel::<Stretch>(0);
        let Deps {
            load,
            write,
            read,
            busy,
            heard,
        } = deps;
        let reader = {
            let work = work.clone();
            let root = root.clone();
            qos::spawn("see-timeline-transcribe", Class::Upkeep, move || {
                transcribe(&root, &work, load, read, busy, heard);
            })
        };
        let writer = {
            let work = work.clone();
            let reader = reader.thread().clone();
            // The encoder must keep saving while the model is busy or unavailable.
            qos::spawn("see-timeline-write", Class::Upkeep, move || {
                while let Ok(stretch) = incoming.recv() {
                    match save(&root, stretch, &write) {
                        Ok(job) => {
                            work.queue.lock().unwrap().push(job);
                            reader.unpark();
                        }
                        Err(error) => {
                            eprintln!("could not save timeline audio: {error}");
                            work.pending.fetch_sub(1, Ordering::Relaxed);
                        }
                    }
                }
            })
        };
        Self {
            input: Some(input),
            writer: Some(writer),
            reader: Some(reader),
            work,
        }
    }

    pub fn push(&self, stretch: Stretch) {
        self.work.pending.fetch_add(1, Ordering::Relaxed);
        if self.input.as_ref().unwrap().send(stretch).is_err() {
            self.work.pending.fetch_sub(1, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    fn pending(&self) -> usize {
        self.work.pending.load(Ordering::Relaxed)
    }

    pub fn stop(self) {
        drop(self);
    }
}

impl Drop for Transcriber {
    fn drop(&mut self) {
        self.work.stopped.store(true, Ordering::Release);
        self.input.take();
        if let Some(reader) = &self.reader {
            reader.thread().unpark();
        }
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn save(root: &Path, stretch: Stretch, write: &Write) -> io::Result<Job> {
    let dir = store::block(root, stretch.at);
    let name = store::media_name(stretch.at, stretch.source.name(), "m4a");
    fs::create_dir_all(&dir)?;
    let path = dir.join(&name);
    if path.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            path.display().to_string(),
        ));
    }
    let temporary = dir.join(format!("{TEMP_PREFIX}{name}"));
    if let Err(error) =
        write(&temporary, &stretch.samples).and_then(|()| fs::rename(&temporary, &path))
    {
        let _ = fs::remove_file(temporary);
        return Err(error);
    }
    Ok(Job {
        source: stretch.source,
        at: stretch.at,
        path,
        samples: Some(stretch.samples),
    })
}

fn transcribe(root: &Path, work: &Work, load: Load, read: Read, busy: Busy, heard: Heard) {
    let mut engine = None;
    let mut last_work = Instant::now();
    let mut load_after = last_work;
    while !work.stopped.load(Ordering::Acquire) {
        if last_work.elapsed() >= ENGINE_IDLE {
            engine = None;
        }
        if work.pending.load(Ordering::Relaxed) == 0 {
            if engine.is_some() {
                thread::park_timeout(ENGINE_IDLE.saturating_sub(last_work.elapsed()));
            } else {
                thread::park();
            }
            continue;
        }
        if busy() || Instant::now() < load_after {
            thread::park_timeout(BUSY_POLL);
            continue;
        }

        // A pending write already counts as work, but only renamed files can be read.
        {
            let queue = work.queue.lock().unwrap();
            if queue.fresh.is_empty() && queue.recovered.is_empty() {
                drop(queue);
                thread::park_timeout(BUSY_POLL);
                continue;
            }
        }
        if engine.is_none() {
            match load() {
                Ok(loaded) => {
                    engine = Some(loaded);
                    last_work = Instant::now();
                }
                Err(error) => {
                    eprintln!("could not load timeline speech model: {error}");
                    load_after = Instant::now() + LOAD_RETRY;
                }
            }
            continue;
        }
        let (mut job, recovered) = {
            let mut queue = work.queue.lock().unwrap();
            match queue.fresh.pop_front() {
                Some(job) => (job, false),
                None => (queue.recovered.pop_front().unwrap(), true),
            }
        };
        let audio = match job.samples.take() {
            Some(samples) => Some(Audio16k::from_samples(samples)),
            None => read(&job.path),
        };
        if let Some(audio) = audio {
            if work.stopped.load(Ordering::Acquire) {
                break;
            }
            if busy() {
                {
                    let mut queue = work.queue.lock().unwrap();
                    if recovered {
                        queue.recovered.push_front(job);
                    } else {
                        queue.fresh.push_front(job);
                    }
                }
                thread::park_timeout(BUSY_POLL);
                continue;
            }
            let text = engine
                .as_mut()
                .unwrap()
                .transcribe(&audio)
                .map(|said| {
                    said.segments
                        .iter()
                        .map(|segment| segment.text.trim())
                        .filter(|text| !text.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            last_work = Instant::now();
            let event = Event {
                at: job.at,
                what: What::Heard {
                    from: job.source,
                    until: job.at + TimeDelta::from_std(audio.duration()).unwrap(),
                    text,
                    audio: job.path.file_name().unwrap().to_string_lossy().into_owned(),
                },
            };
            match store::append(root, &event) {
                Ok(()) => heard(&event),
                Err(error) => eprintln!("could not append timeline audio event: {error}"),
            }
        } else {
            eprintln!("could not read timeline audio: {}", job.path.display());
        }
        work.pending.fetch_sub(1, Ordering::Relaxed);
    }
}

fn recover(root: &Path, now: DateTime<Local>) -> VecDeque<Job> {
    let today = now.date_naive();
    let mut jobs = Vec::new();
    for date in [today.pred_opt().unwrap(), today] {
        let Ok(blocks) = fs::read_dir(root.join(date.to_string())) else {
            continue;
        };
        for block in blocks.flatten() {
            let dir = block.path();
            let Ok(files) = fs::read_dir(&dir) else {
                continue;
            };
            let named: HashSet<_> = fs::File::open(dir.join(store::EVENTS))
                .into_iter()
                .flat_map(|file| BufReader::new(file).lines().map_while(Result::ok))
                .filter_map(|line| serde_json::from_str::<Event>(&line).ok())
                .filter_map(|event| match event.what {
                    What::Heard { audio, .. } => Some(audio),
                    _ => None,
                })
                .collect();
            for file in files.flatten() {
                let name = file.file_name();
                let Some(name) = name.to_str() else { continue };
                let (temporary, media) = match name.strip_prefix(TEMP_PREFIX) {
                    Some(media) => (true, media),
                    None => (false, name),
                };
                let Some((stamp, suffix)) = media.split_once('-') else {
                    continue;
                };
                let source = match suffix {
                    "mic.m4a" => Source::Mic,
                    "system.m4a" => Source::System,
                    _ => continue,
                };
                let Ok(time) = NaiveTime::parse_from_str(stamp, "%H%M%S%3f") else {
                    continue;
                };
                let Some(at) = Local.from_local_datetime(&date.and_time(time)).earliest() else {
                    continue;
                };
                if store::block(root, at) != dir
                    || store::media_name(at, source.name(), "m4a") != media
                {
                    continue;
                }
                if temporary {
                    let _ = fs::remove_file(file.path());
                } else if !named.contains(name) {
                    jobs.push(Job {
                        source,
                        at,
                        path: file.path(),
                        samples: None,
                    });
                }
            }
        }
    }
    jobs.sort_by_key(|job| (job.at, job.source.name()));
    jobs.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{EngineError, Segment, Transcription};

    fn time() -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 12, 17, 12, 0, 0).unwrap()
    }

    fn gate(source: Source, samples: &[f32], size: usize) -> Vec<Stretch> {
        let mut gate = Gate::new(source);
        let mut stretches = Vec::new();
        for (index, chunk) in samples.chunks(size).enumerate() {
            stretches.extend(gate.push(chunk, time() + sample_time(index * size)));
        }
        stretches.extend(gate.finish());
        stretches
    }

    #[test]
    fn hears_speech_over_room_noise() {
        let mut samples = vec![0.004; 24 * RATE];
        let voice = 21 * RATE;
        samples[voice..voice + RATE].fill(0.023);
        let kept = gate(Source::Mic, &samples, 435);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].at, time() + sample_time(voice - 18 * FRAME));
        assert_eq!(kept[0].until(), time() + sample_time(voice + RATE + TAIL));
    }

    #[test]
    fn steady_fan_settles_without_audio() {
        let samples = vec![0.018; 60 * RATE];
        assert!(gate(Source::Mic, &samples, 511).is_empty());
    }

    #[test]
    fn keeps_quiet_system_audio_and_drops_clicks() {
        let mut samples = vec![0.0; 5 * RATE];
        samples[2 * RATE..3 * RATE].fill(0.0007);
        let kept = gate(Source::System, &samples, 1612);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].until(), time() + sample_time(3 * RATE + TAIL));
        samples[2 * RATE..3 * RATE].fill(0.0);
        samples[2 * RATE..2 * RATE + 6 * FRAME].fill(0.7);
        assert!(gate(Source::System, &samples, 1612).is_empty());
    }

    #[test]
    fn long_speech_cuts_in_a_pause_and_keeps_each_sample() {
        let mut samples: Vec<_> = (0..65 * RATE)
            .map(|index| 0.1 + (index % 10_001) as f32 / 100_000.0)
            .collect();
        samples[19 * RATE..19 * RATE + RATE / 2].fill(0.0);
        let kept = gate(Source::System, &samples, 1097);
        assert!(kept.len() >= 3);
        assert!(kept
            .iter()
            .all(|stretch| stretch.samples.len() <= CHUNK_MAX));
        for pair in kept.windows(2) {
            assert_eq!(pair[0].until(), pair[1].at);
        }
        let first = kept[0].samples.len();
        assert!((19 * RATE..19 * RATE + RATE / 2).contains(&first));
        assert!(kept
            .iter()
            .flat_map(|stretch| &stretch.samples)
            .eq(&samples));
    }

    #[test]
    fn push_size_cannot_change_results() {
        let mut samples = vec![0.003; 57 * RATE + 11];
        samples[2 * RATE..25 * RATE + 9].fill(0.08);
        samples[30 * RATE..].fill(0.048);
        let whole = gate(Source::Mic, &samples, samples.len());
        assert!(!whole.is_empty());
        for size in [1, FRAME - 1, FRAME, 10 * RATE] {
            assert_eq!(gate(Source::Mic, &samples, size), whole);
        }
    }

    #[test]
    fn clock_jump_finishes_the_previous_stretch() {
        let mut gate = Gate::new(Source::System);
        let voice = vec![0.06; RATE + 11];
        let start = time();
        assert!(gate.push(&voice, start).is_empty());
        let next = start + sample_time(voice.len());
        assert!(gate
            .push(&voice, next + TimeDelta::milliseconds(190))
            .is_empty());
        let after_sleep = start + TimeDelta::hours(2);
        let ready = gate.push(&voice, after_sleep);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].at, start);
        assert_eq!(
            ready[0].samples,
            [voice.as_slice(), voice.as_slice()].concat()
        );
        assert_eq!(gate.finish().unwrap().at, after_sleep);
    }

    #[test]
    fn keeps_fixture_speech_with_low_room_noise() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/en.wav");
        let fixture = Audio16k::from_wav(&path).unwrap();
        let lead = 2 * RATE;
        let mut samples = vec![0.0; lead + fixture.samples().len() + 2 * RATE];
        samples[lead..lead + fixture.samples().len()].copy_from_slice(fixture.samples());
        for (i, sample) in samples.iter_mut().enumerate() {
            *sample += if i % 2 == 0 { 0.002 } else { -0.002 };
        }
        let kept = gate(Source::Mic, &samples, 777);
        assert_eq!(kept.len(), 1);
        let fixture_at = time() + sample_time(lead);
        let relative = |at: DateTime<Local>| (at - fixture_at).num_milliseconds();
        let (start, end) = (relative(kept[0].at), relative(kept[0].until()));
        println!("fixture-relative kept span: {start} ms to {end} ms");
        assert!(start <= 20 && end >= 5400);
        assert!(start >= -400 && end <= 6_000);
    }

    struct FakeEngine;

    impl Engine for FakeEngine {
        fn transcribe(&mut self, audio: &Audio16k) -> Result<Transcription, EngineError> {
            if audio.samples()[0] < 0.0 {
                return Err(EngineError::Inference("test failure".into()));
            }
            Ok(Transcription {
                segments: vec![
                    Segment {
                        start_ms: 0,
                        end_ms: 100,
                        text: "hello".into(),
                    },
                    Segment {
                        start_ms: 100,
                        end_ms: 200,
                        text: "there".into(),
                    },
                ],
                ..Transcription::empty()
            })
        }
    }

    fn deps(busy: Arc<AtomicBool>, heard: mpsc::Sender<Event>) -> Deps {
        Deps {
            load: Box::new(|| Ok(Box::new(FakeEngine))),
            write: Box::new(|path, samples| {
                let bytes: Vec<_> = samples
                    .iter()
                    .flat_map(|sample| sample.to_le_bytes())
                    .collect();
                fs::write(path, bytes)
            }),
            read: Box::new(|path| {
                let bytes = fs::read(path).ok()?;
                let samples = bytes
                    .chunks_exact(4)
                    .map(|sample| f32::from_le_bytes(sample.try_into().unwrap()))
                    .collect();
                Some(Audio16k::from_samples(samples))
            }),
            busy: Box::new(move || busy.load(Ordering::Acquire)),
            heard: Box::new(move |event| heard.send(event.clone()).unwrap()),
        }
    }

    fn recent() -> DateTime<Local> {
        Local::now()
            .date_naive()
            .and_hms_opt(12, 0, 0)
            .and_then(|at| Local.from_local_datetime(&at).earliest())
            .unwrap()
    }

    fn stretch(at: DateTime<Local>, amplitude: f32) -> Stretch {
        Stretch {
            source: Source::Mic,
            at,
            samples: vec![amplitude; RATE],
        }
    }

    fn media(root: &Path, at: DateTime<Local>) -> PathBuf {
        store::block(root, at).join(store::media_name(at, "mic", "m4a"))
    }

    fn receive(events: &mpsc::Receiver<Event>) -> Event {
        events.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    #[test]
    fn saves_while_busy_and_reads_back_the_backlog() {
        let root = tempfile::tempdir().unwrap();
        let (heard, events) = mpsc::channel();
        let busy = Arc::new(AtomicBool::new(true));
        let mut dependencies = deps(busy.clone(), heard);
        let read = dependencies.read;
        let from_disk = Arc::new(AtomicUsize::new(0));
        let reads = from_disk.clone();
        dependencies.read = Box::new(move |path| {
            reads.fetch_add(1, Ordering::Relaxed);
            read(path)
        });
        let worker = Transcriber::start(root.path().into(), dependencies);
        let at = recent();
        for offset in 0..11 {
            let at = at + TimeDelta::seconds(offset);
            worker.push(stretch(at, if offset == 9 { -0.08 } else { 0.08 }));
        }
        assert!(media(root.path(), at + TimeDelta::seconds(9)).is_file());
        assert_eq!(worker.pending(), 11);
        assert!(events.try_recv().is_err());
        busy.store(false, Ordering::Release);
        for offset in 0..11 {
            let event = receive(&events);
            assert_eq!(event.at, at + TimeDelta::seconds(offset));
            let What::Heard { text, until, .. } = event.what else {
                panic!("expected audio event");
            };
            assert_eq!(text, if offset == 9 { "" } else { "hello there" });
            assert_eq!(until, event.at + TimeDelta::seconds(1));
        }
        assert!((2..=3).contains(&from_disk.load(Ordering::Relaxed)));
        worker.stop();
    }

    #[test]
    fn restart_recovers_only_unlogged_audio_and_prefers_fresh_audio() {
        let root = tempfile::tempdir().unwrap();
        let at = recent() - TimeDelta::days(1);
        let busy = Arc::new(AtomicBool::new(true));
        let (heard, events) = mpsc::channel();
        let worker = Transcriber::start(root.path().into(), deps(busy.clone(), heard));
        worker.push(stretch(at, 0.1));
        worker.stop();
        assert!(events.try_recv().is_err());

        let path = media(root.path(), at);
        let temp = path.with_file_name(format!(
            "{TEMP_PREFIX}{}",
            path.file_name().unwrap().to_string_lossy()
        ));
        fs::write(&temp, []).unwrap();
        let (heard, events) = mpsc::channel();
        let worker = Transcriber::start(root.path().into(), deps(busy.clone(), heard));
        assert_eq!(worker.pending(), 1);
        assert!(!temp.exists());
        let fresh = recent();
        worker.push(stretch(fresh, 0.1));
        worker.push(stretch(fresh + TimeDelta::seconds(1), 0.1));
        busy.store(false, Ordering::Release);
        assert_eq!(receive(&events).at, fresh);
        let next = receive(&events).at;
        let last = receive(&events).at;
        assert!([next, last].contains(&at));
        worker.stop();

        let (heard, _) = mpsc::channel();
        let worker = Transcriber::start(root.path().into(), deps(busy, heard));
        assert_eq!(worker.pending(), 0);
        worker.stop();
    }

    #[test]
    fn failed_load_leaves_audio_without_an_event() {
        let root = tempfile::tempdir().unwrap();
        let (heard, events) = mpsc::channel();
        let (attempted, attempts) = mpsc::channel();
        let mut dependencies = deps(Arc::new(AtomicBool::new(false)), heard);
        dependencies.load = Box::new(move || {
            attempted.send(()).unwrap();
            Err("model unavailable".into())
        });
        let at = recent();
        let worker = Transcriber::start(root.path().into(), dependencies);
        worker.push(stretch(at, 0.1));
        attempts.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(media(root.path(), at).is_file());
        assert_eq!(worker.pending(), 1);
        assert!(events.try_recv().is_err());
        worker.stop();
    }
}

use std::collections::BTreeMap;
use std::io;
#[cfg(target_os = "macos")]
use std::io::Read;
use std::net::TcpStream;
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::process::{Command as Process, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use tungstenite::client::IntoClientRequest;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{HandshakeError, Message, WebSocket};

use crate::boost::Lexicon;
use crate::mic::{Audio16k, RATE};
use crate::text::Text;

const ENDPOINT: &str = "wss://streaming.eu.assemblyai.com/v3/ws";
const MODEL: &str = "assemblyai-stt-3-7-realtime-agent";
const STARTUP: Duration = Duration::from_secs(3);
const REPLY: Duration = Duration::from_secs(3);
/// One unreachable address must not use up the whole startup window.
const CONNECT: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_millis(5);
const WRITE: Duration = Duration::from_millis(100);
// The service asks for frames of 50 ms to 1 s. The iPhone's microphone hands over 43 ms blocks.
const MIN_FRAME: usize = RATE as usize / 20;
const MAX_FRAME: usize = RATE as usize;
pub const CLOUD_BUDGET: Duration = Duration::from_millis(300);
#[cfg(target_os = "macos")]
pub const SERVICE: &str = "computer.see.cloud";
#[cfg(target_os = "macos")]
pub const ACCOUNT: &str = "assemblyai";

#[derive(Clone)]
pub struct Cloud {
    enabled: Arc<AtomicBool>,
    vocabulary: PathBuf,
    endpoint: Arc<str>,
    key: Arc<OnceLock<Option<String>>>,
}

impl Cloud {
    pub fn new(enabled: Arc<AtomicBool>, vocabulary: PathBuf) -> Self {
        Self {
            enabled,
            vocabulary,
            endpoint: std::env::var("SEE_COMPUTER_CLOUD_URL")
                .unwrap_or_else(|_| ENDPOINT.into())
                .into(),
            key: Arc::new(OnceLock::new()),
        }
    }

    #[cfg_attr(not(target_os = "ios"), allow(dead_code))]
    pub fn with_key(enabled: bool, vocabulary: PathBuf, key: Option<String>) -> Self {
        let mut cloud = Self::new(Arc::new(AtomicBool::new(enabled)), vocabulary);
        cloud.key = Arc::new(OnceLock::from(key));
        cloud
    }

    #[cfg(test)]
    pub fn off() -> Self {
        Self::new(Arc::new(AtomicBool::new(false)), PathBuf::new())
    }

    pub fn begin<M: From<(u64, Report)> + Send + 'static>(
        &self,
        utterance: u64,
        reply: Sender<M>,
    ) -> Stream {
        let reply: Reply = Box::new(move |report| {
            let _ = reply.send((utterance, report).into());
        });
        let miss = if !self.enabled.load(Ordering::Relaxed) {
            Some(Miss::Off)
        } else if matches!(self.key.get(), Some(None)) {
            Some(Miss::NoKey)
        } else {
            None
        };
        let status = Arc::new(Mutex::new(Status::default()));
        let mut stream = Stream {
            tx: None,
            status: status.clone(),
            reply: Some(reply),
        };
        if let Some(miss) = miss {
            lock(&status).outcome = Some(Outcome::Missed(miss));
            return stream;
        }

        let started = Instant::now();
        let cloud = self.clone();
        let (tx, rx) = mpsc::channel();
        let worker_status = status.clone();
        if std::thread::Builder::new()
            .name("see-cloud".into())
            .spawn(move || {
                crate::qos::apply(crate::qos::Class::Keystroke);
                let (outcome, socket) = cloud.run(started, &rx, &worker_status);
                {
                    let mut status = lock(&worker_status);
                    if let Some(reply) = status.reply.take() {
                        reply(status.report(outcome));
                    } else {
                        status.outcome = Some(outcome);
                    }
                }
                // The words are on their way before the session is torn down.
                if let Some(mut socket) = socket {
                    let _ = socket.send(Message::Text(r#"{"type":"Terminate"}"#.into()));
                    let _ = socket.close(None);
                }
            })
            .is_ok()
        {
            stream.tx = Some(tx);
        } else {
            lock(&status).outcome = Some(Outcome::Missed(Miss::Connect));
        }
        stream
    }

    fn run(
        &self,
        started: Instant,
        rx: &Receiver<Command>,
        status: &Mutex<Status>,
    ) -> (Outcome, Option<Socket>) {
        let deadline = started + STARTUP;
        let Some(key) = self.key.get_or_init(|| read_key(deadline)) else {
            return (Outcome::Missed(Miss::NoKey), None);
        };
        let Some(mut socket) = self.connect(key, deadline, status) else {
            return (Outcome::Missed(Miss::Connect), None);
        };
        lock(status).open_ms = Some(ms(started.elapsed()));
        // Read during the hold, so no file access sits between the reply and the paste.
        let lexicon = Lexicon::load(self.vocabulary.clone());
        let outcome = match converse(&mut socket, started, rx, status) {
            Ok(raw) => Text::parse(crate::text::tidy(&raw, &lexicon))
                .map(Text::for_dictation)
                .map_or(Outcome::Missed(Miss::Empty), Outcome::Text),
            Err(miss) => Outcome::Missed(miss),
        };
        (outcome, Some(socket))
    }

    fn connect(&self, key: &str, deadline: Instant, status: &Mutex<Status>) -> Option<Socket> {
        let mut url = url::Url::parse(&self.endpoint).ok()?;
        url.query_pairs_mut()
            .append_pair("speech_model", MODEL)
            .append_pair("sample_rate", "16000")
            .append_pair("encoding", "pcm_s16le")
            .append_pair("mode", "manual")
            .append_pair("include_partial_turns", "true");
        let mut request = url.as_str().into_client_request().ok()?;
        let mut authorization: tungstenite::http::HeaderValue = key.parse().ok()?;
        authorization.set_sensitive(true);
        request.headers_mut().insert("authorization", authorization);
        let addresses = url.socket_addrs(|| None).ok()?;
        for address in addresses {
            if lock(status).cancelled {
                return None;
            }
            let remaining = deadline.checked_duration_since(Instant::now())?;
            let Ok(tcp) = TcpStream::connect_timeout(&address, remaining.min(CONNECT)) else {
                continue;
            };
            tcp.set_nodelay(true).ok()?;
            tcp.set_nonblocking(true).ok()?;
            let mut handshake = tungstenite::client_tls(request, tcp);
            let socket = loop {
                match handshake {
                    Ok((socket, _)) => break socket,
                    Err(HandshakeError::Interrupted(handshake_state))
                        if Instant::now() < deadline && !lock(status).cancelled =>
                    {
                        std::thread::sleep(POLL);
                        handshake = handshake_state.handshake();
                    }
                    Err(_) => return None,
                }
            };
            let tcp = transport(&socket)?;
            tcp.set_read_timeout(Some(POLL)).ok()?;
            tcp.set_write_timeout(Some(WRITE)).ok()?;
            tcp.set_nonblocking(false).ok()?;
            return Some(socket);
        }
        None
    }
}

fn transport(socket: &Socket) -> Option<&TcpStream> {
    match socket.get_ref() {
        MaybeTlsStream::Plain(tcp) => Some(tcp),
        MaybeTlsStream::Rustls(tls) => Some(&tls.sock),
        _ => None,
    }
}

fn read_key(deadline: Instant) -> Option<String> {
    if let Some(key) = std::env::var_os("SEE_COMPUTER_CLOUD_KEY") {
        return key.into_string().ok().filter(|key| !key.is_empty());
    }
    read_keychain(deadline)
}

#[cfg(not(target_os = "macos"))]
fn read_keychain(_: Instant) -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
fn read_keychain(deadline: Instant) -> Option<String> {
    let key = process_output(
        Process::new("/usr/bin/security").args([
            "find-generic-password",
            "-s",
            SERVICE,
            "-a",
            ACCOUNT,
            "-w",
        ]),
        deadline,
    )?;
    let key = key.trim_end_matches(['\r', '\n']);
    (!key.is_empty()).then(|| key.to_owned())
}

#[cfg(target_os = "macos")]
fn process_output(command: &mut Process, deadline: Instant) -> Option<String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    loop {
        match child.try_wait() {
            Ok(Some(exit)) if exit.success() => {
                let mut output = String::new();
                child.stdout.take()?.read_to_string(&mut output).ok()?;
                return Some(output);
            }
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;
type Reply = Box<dyn FnOnce(Report) + Send>;

enum Command {
    Audio(Audio16k),
    Finish(Audio16k, Instant),
}

#[derive(Default)]
struct Status {
    open_ms: Option<u64>,
    ready_ms: Option<u64>,
    reply_ms: Option<u64>,
    outcome: Option<Outcome>,
    pending: usize,
    cancelled: bool,
    reply: Option<Reply>,
}

impl Status {
    fn report(&self, outcome: Outcome) -> Report {
        Report {
            outcome,
            open_ms: self.open_ms,
            ready_ms: self.ready_ms,
            reply_ms: self.reply_ms,
        }
    }
}

pub struct Stream {
    tx: Option<Sender<Command>>,
    status: Arc<Mutex<Status>>,
    reply: Option<Reply>,
}

impl Stream {
    pub fn is_live(&self) -> bool {
        self.tx.is_some()
    }

    pub fn feed(&self, audio: &Audio16k) {
        if let Some(tx) = &self.tx {
            let mut status = lock(&self.status);
            if status.outcome.is_none() && !audio.samples().is_empty() {
                status.pending += 1;
                let _ = tx.send(Command::Audio(audio.clone()));
            }
        }
    }

    pub fn finish(mut self, tail: &Audio16k) {
        let finished = Instant::now();
        let reply = self.reply.take().unwrap();
        let mut status = lock(&self.status);
        let outcome = if let Some(outcome) = status.outcome.take() {
            outcome
        // One block can still be in the channel when the worker is only a
        // poll behind. More than that means the session is catching up.
        } else if status.ready_ms.is_some() && status.pending <= 1 {
            let _ = self
                .tx
                .as_ref()
                .unwrap()
                .send(Command::Finish(tail.clone(), finished));
            status.reply = Some(reply);
            return;
        } else {
            status.cancelled = true;
            Outcome::Missed(Miss::NotReady)
        };
        reply(status.report(outcome));
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if self.reply.is_some() && self.tx.is_some() {
            lock(&self.status).cancelled = true;
        }
    }
}

pub enum Outcome {
    Text(Text),
    Missed(Miss),
}

impl Outcome {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Text(_) => "text",
            Self::Missed(miss) => match miss {
                Miss::Off => "off",
                Miss::NoKey => "no-key",
                Miss::Connect => "connect",
                Miss::NotReady => "not-ready",
                Miss::Empty => "empty",
                Miss::Timeout => "timeout",
                Miss::Closed => "closed",
            },
        }
    }
}

#[derive(Debug)]
pub enum Miss {
    Off,
    NoKey,
    Connect,
    NotReady,
    Empty,
    Timeout,
    Closed,
}

pub struct Report {
    pub outcome: Outcome,
    pub open_ms: Option<u64>,
    pub ready_ms: Option<u64>,
    pub reply_ms: Option<u64>,
}

impl Report {
    pub fn timings(&self) -> String {
        let field = |value: Option<u64>| value.map(|ms| ms.to_string()).unwrap_or_default();
        format!(
            "open_ms={} ready_ms={} reply_ms={}",
            field(self.open_ms),
            field(self.ready_ms),
            field(self.reply_ms)
        )
    }
}

fn lock(status: &Mutex<Status>) -> MutexGuard<'_, Status> {
    status.lock().unwrap_or_else(PoisonError::into_inner)
}

fn ms(duration: Duration) -> u64 {
    duration.as_millis() as u64
}

#[derive(serde::Deserialize)]
#[serde(tag = "type")]
enum Event {
    Begin {
        configuration: Option<Configuration>,
    },
    Turn {
        turn_order: u64,
        end_of_turn: bool,
        turn_is_formatted: bool,
        transcript: String,
    },
    Termination,
    Error,
    #[serde(other)]
    Other,
}

#[derive(serde::Deserialize)]
struct Configuration {
    model: Option<String>,
    mode: Option<String>,
}

fn converse(
    socket: &mut Socket,
    started: Instant,
    rx: &Receiver<Command>,
    status: &Mutex<Status>,
) -> Result<String, Miss> {
    let mut ready = false;
    let mut forced = None;
    let mut idle = false;
    let mut finish: Option<(Audio16k, Instant)> = None;
    let mut turns = BTreeMap::new();
    let mut ended_before_force = None;
    let mut complete = false;
    let mut samples = Vec::new();
    loop {
        if lock(status).cancelled {
            return Err(Miss::Closed);
        }
        if !ready && started.elapsed() >= STARTUP {
            return Err(Miss::Connect);
        }
        if let Some((_, deadline)) = forced {
            if Instant::now() >= deadline {
                return Err(Miss::Timeout);
            }
        } else if let Some((_, released)) = &finish {
            if released.elapsed() >= REPLY {
                return Err(Miss::Timeout);
            }
        } else if ready {
            // While the key is held, wait on the channel the release wakes.
            // Keep draining queued server frames without an intervening wait.
            let wait = if idle { POLL } else { Duration::ZERO };
            match rx.recv_timeout(wait) {
                Ok(Command::Audio(audio)) => {
                    if send_audio(socket, &mut samples, &audio, false).is_err() {
                        return Err(Miss::Closed);
                    }
                    lock(status).pending -= 1;
                    idle = false;
                    continue;
                }
                Ok(Command::Finish(tail, finished)) => {
                    // Drain any already queued final turns before we ask for
                    // the last one. They must not end a long take early.
                    finish = Some((tail, finished));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Miss::Closed),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        // Block only while waiting for Begin or a missing final. Drain
        // frames already in the same packet as a final without a timer.
        let drain = ready && (forced.is_none() || complete);
        if drain {
            transport(socket)
                .ok_or(Miss::Closed)?
                .set_nonblocking(true)
                .map_err(|_| Miss::Closed)?;
        }
        let incoming = socket.read();
        if drain {
            transport(socket)
                .ok_or(Miss::Closed)?
                .set_nonblocking(false)
                .map_err(|_| Miss::Closed)?;
        }
        idle = false;
        let message = match incoming {
            Ok(Message::Text(text)) => serde_json::from_str::<Event>(&text).ok(),
            Ok(Message::Close(_)) => break,
            Ok(_) => continue,
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if complete {
                    break;
                }
                if let Some((tail, finished)) = finish.take() {
                    send_audio(socket, &mut samples, &tail, true).map_err(|_| Miss::Closed)?;
                    socket
                        .send(Message::Text(r#"{"type":"ForceEndpoint"}"#.into()))
                        .map_err(|_| Miss::Closed)?;
                    forced = Some((finished, Instant::now() + REPLY));
                }
                idle = true;
                continue;
            }
            Err(_) => break,
        };
        match message {
            Some(Event::Begin { configuration }) if !ready => {
                if configuration.is_some_and(|config| {
                    config.model.is_some_and(|model| model != MODEL)
                        || config.mode.is_some_and(|mode| mode != "manual")
                }) {
                    return Err(Miss::Connect);
                }
                ready = true;
                lock(status).ready_ms = Some(ms(started.elapsed()));
            }
            Some(Event::Turn {
                turn_order,
                end_of_turn,
                turn_is_formatted,
                transcript,
            }) => {
                // An ended turn may still be waiting for formatting when
                // we release. ForceEndpoint gets a final of its own, even
                // if there are no more words. Wait for that turn too.
                if end_of_turn && forced.is_none() {
                    ended_before_force = ended_before_force.max(Some(turn_order));
                }
                if end_of_turn && turn_is_formatted {
                    turns.insert(turn_order, Some(transcript));
                } else {
                    turns.entry(turn_order).or_insert(None);
                }
                complete = forced.is_some()
                    && turns.keys().next_back().copied() > ended_before_force
                    && turns.values().all(Option::is_some);
            }
            Some(Event::Termination | Event::Error) => break,
            _ => {}
        }
    }
    if let Some((finished, _)) = forced.filter(|_| complete) {
        lock(status).reply_ms = Some(ms(finished.elapsed()));
        return Ok(turns
            .values()
            .flatten()
            .map(|text| text.trim())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" "));
    }
    Err(if ready { Miss::Closed } else { Miss::Connect })
}

fn send_audio(
    socket: &mut Socket,
    samples: &mut Vec<f32>,
    audio: &Audio16k,
    tail: bool,
) -> tungstenite::Result<()> {
    samples.extend_from_slice(audio.samples());
    let mut sent = 0;
    for frame in samples.chunks(MAX_FRAME) {
        if frame.len() < MIN_FRAME && !tail {
            break;
        }
        let mut pcm = Vec::with_capacity(frame.len().max(MIN_FRAME) * 2);
        for sample in frame {
            pcm.extend_from_slice(&((*sample * 32768.0).round() as i16).to_le_bytes());
        }
        pcm.resize(pcm.len().max(MIN_FRAME * 2), 0);
        socket.send(Message::Binary(pcm.into()))?;
        sent += frame.len();
    }
    samples.drain(..sent);
    Ok(())
}

#[cfg(test)]
#[path = "cloud/tests.rs"]
mod tests;

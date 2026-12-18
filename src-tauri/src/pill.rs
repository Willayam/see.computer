//! The transparent, click-through, never-key activity overlay.

use serde::Serialize;

use crate::engine::{EngineError, Phase};

#[link(name = "objc", kind = "dylib")]
extern "C" {
    fn object_setClass(
        object: *mut objc2::runtime::AnyObject,
        class: *const objc2::runtime::AnyClass,
    ) -> *const objc2::runtime::AnyClass;
}
use std::sync::mpsc::Receiver;
use tauri::{AppHandle, Emitter, Listener, Manager, PhysicalPosition, WebviewWindow};

#[derive(Clone, Debug, PartialEq)]
pub enum PillEvent {
    Show(Activity),
    Shot,
    Flash(Notice),
    Finish(Notice),
    /// Nothing could take the words, so the chip stretches into a card that
    /// shows them with a Copy button and a dismiss.
    Held(Held),
    /// Offer the words after the current activity ends.
    Recovered(Held),
    /// Read-back recorded a fix to a word the learner can use. Waits for the
    /// pill to be idle, so it never covers a dictation.
    Fixed(Fix),
    LevelUp(LevelUp),
    /// What the take reads as so far, shown in the chip beside the bars.
    Preview(String),
    Hide,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LevelUp {
    pub index: usize,
    pub name: &'static str,
    pub at: u64,
    pub total: u64,
    pub times_typing: Option<f64>,
}

/// A spelling the user fixed in place, as the card shows it.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Fix {
    pub heard: String,
    pub wrote: String,
    /// Whether this fix was the one that taught the word.
    pub learned: bool,
}

/// What the card is up for: the words that had nowhere to land, or a fix.
#[derive(Clone, Debug, PartialEq)]
enum Card {
    Held(Held),
    Fixed(Fix),
    LevelUp(LevelUp),
}

fn queue_fixed(pending: &mut std::collections::VecDeque<Card>, next: Fix) {
    pending.retain(|card| !matches!(card, Card::Fixed(_)));
    pending.push_back(Card::Fixed(next));
}

fn keep_interrupted_card(pending: &mut std::collections::VecDeque<Card>, card: Card) {
    if matches!(&card, Card::Held(held) if held.recovery != Recovery::Acknowledged) {
        pending.push_front(card);
    }
}

/// What the stretched pill shows. `note` mirrors the tray's glyph column: a
/// dictation has none and gets `waveform`, a capture has one and gets
/// `video.fill` (`DICTATION` and `CLIP` in `tray.rs`).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Held {
    pub id: u64,
    pub text: String,
    pub note: Option<String>,
    /// The whole paste, which for a capture is the narration *and* the path.
    /// The card shows `text`; Copy writes this. Never sent to the webview.
    #[serde(skip)]
    pub clipboard: String,
    #[serde(skip)]
    pub recovery: Recovery,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Recovery {
    #[default]
    AwaitingCopy,
    SavedAudio(std::path::PathBuf),
    Acknowledged,
}

impl Held {
    fn acknowledge(&mut self) {
        if let Recovery::SavedAudio(path) =
            std::mem::replace(&mut self.recovery, Recovery::Acknowledged)
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(tag = "activity", rename_all = "kebab-case")]
pub enum Activity {
    Listening,
    /// Listening with nothing on the trigger. Its own state because a live mic
    /// the user is not touching must never look like an idle one.
    Locked,
    Transcribing,
    Recording,
    RecordingLocked,
    Finalizing,
    Preparing {
        phase: Phase,
        pct: Option<u8>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Notice {
    Info(String),
    NothingHeard,
    MicSilent,
    StillTranscribing,
    Cancelled,
    Loading(Phase, Option<u8>),
    /// The model the user was waiting on is up.
    Ready,
    TriggerChanged(String),
    Unavailable(EngineError),
    MicUnavailable(String),
    ScreenRecordingFailed(String),
    Copied,
    CopiedNoPaste,
    TranscriptionFailed(String),
    PasteFailed(String),
    TimedOut(&'static str),
    /// A transcription outran its deadline. Its audio is saved and its words
    /// still come.
    Saved,
    SaveFailed,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Tone {
    Info,
    Error,
}

impl Notice {
    pub fn tone(&self) -> Tone {
        match self {
            Notice::Info(_) => Tone::Info,
            Notice::NothingHeard
            | Notice::StillTranscribing
            | Notice::Cancelled
            | Notice::Loading(..)
            | Notice::Ready
            | Notice::TriggerChanged(_)
            | Notice::Copied
            | Notice::CopiedNoPaste
            | Notice::Saved => Tone::Info,
            Notice::MicSilent
            | Notice::SaveFailed
            | Notice::Unavailable(_)
            | Notice::MicUnavailable(_)
            | Notice::ScreenRecordingFailed(_)
            | Notice::TranscriptionFailed(_)
            | Notice::PasteFailed(_)
            | Notice::TimedOut(_) => Tone::Error,
        }
    }

    pub fn text(&self) -> String {
        match self {
            Notice::Info(text) => text.clone(),
            Notice::NothingHeard => "Nothing heard".to_owned(),
            Notice::MicSilent => "No sound from the microphone, try again".to_owned(),
            Notice::StillTranscribing => "Still transcribing".to_owned(),
            Notice::Cancelled => "Cancelled".to_owned(),
            Notice::Loading(Phase::Offline, _) => "Waiting for internet".to_owned(),
            Notice::Loading(_, Some(percent)) => format!("Model loading {percent}%"),
            Notice::Loading(_, None) => "Model loading".to_owned(),
            Notice::Ready => "Ready to dictate".to_owned(),
            Notice::TriggerChanged(text) => text.clone(),
            Notice::Unavailable(error @ EngineError::Download(_)) => error.to_string(),
            Notice::Unavailable(error) => format!("Model unavailable: {error}"),
            Notice::MicUnavailable(error) => format!("Microphone unavailable: {error}"),
            Notice::ScreenRecordingFailed(error) => format!("Screen recording failed: {error}"),
            Notice::Copied => "Copied".to_owned(),
            Notice::CopiedNoPaste => {
                "Copied — allow Accessibility to paste automatically".to_owned()
            }
            Notice::TranscriptionFailed(error) => format!("Transcription failed: {error}"),
            Notice::PasteFailed(error) => format!("Paste failed: {error}"),
            Notice::TimedOut(activity) => format!("{activity} timed out"),
            Notice::Saved => "Slow to transcribe · saved, the words will follow".to_owned(),
            Notice::SaveFailed => "Still transcribing. Couldn’t save audio for retry.".to_owned(),
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum Wire {
    Show(Activity),
    Shot,
    Flash {
        tone: Tone,
        text: String,
        ends: bool,
    },
    Held(Held),
    Level(LevelUp),
    Fixed {
        text: String,
        note: &'static str,
    },
    Preview {
        text: String,
    },
    Hide,
}

impl Wire {
    fn fixed(fix: &Fix) -> Wire {
        Wire::Fixed {
            text: format!("{} → {}", fix.heard, fix.wrote),
            note: if fix.learned {
                "Learned"
            } else {
                "In your dictionary"
            },
        }
    }
}

/// How long a fix waits for the pill to settle before it shows. A notice
/// that ends an activity is up for 1.6 s.
const FIX_DELAY: std::time::Duration = std::time::Duration::from_millis(1_800);

struct CopyCards {
    visible: std::sync::Arc<std::sync::Mutex<Option<Card>>>,
    queued: std::sync::atomic::AtomicBool,
}

fn awaits_copy(card: &Card) -> bool {
    matches!(card, Card::Held(held) if held.recovery == Recovery::AwaitingCopy)
}

pub fn has_uncopied_text(app: &AppHandle) -> bool {
    app.try_state::<std::sync::Arc<CopyCards>>()
        .is_some_and(|cards| {
            let visible = cards.visible.lock();
            cards.queued.load(std::sync::atomic::Ordering::Relaxed)
                || visible.map_or(true, |card| card.as_ref().is_some_and(awaits_copy))
        })
}

pub fn attach(app: &AppHandle, rx: Receiver<PillEvent>, on_armed: impl Fn(bool) + Send + 'static) {
    let Some(window) = app.get_webview_window("pill") else {
        return;
    };
    configure_hud(&window);
    let levels_on = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    spawn_level_emitter(app.clone(), levels_on.clone());
    let card = std::sync::Arc::new(std::sync::Mutex::new(None::<Card>));
    let copy_cards = std::sync::Arc::new(CopyCards {
        visible: card.clone(),
        queued: false.into(),
    });
    app.manage(copy_cards.clone());
    attach_card_listeners(app, window.clone(), card.clone());
    let app = app.clone();
    crate::qos::spawn("see-pill", crate::qos::Class::Upkeep, move || {
        let mut current = None;
        let mut cancel_armed = false;
        let mut pending = std::collections::VecDeque::<Card>::new();
        let mut last_wire = std::time::Instant::now();
        loop {
            let event = if !pending.is_empty() {
                match rx.recv_timeout(FIX_DELAY.saturating_sub(last_wire.elapsed())) {
                    Ok(event) => event,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        let showing = card.lock().map(|slot| slot.is_some()).unwrap_or(true);
                        if current.is_none() && !showing {
                            if let Some(next) = pending.pop_front() {
                                if let Ok(mut slot) = card.lock() {
                                    *slot = Some(next.clone());
                                    copy_cards.queued.store(
                                        pending.iter().any(awaits_copy),
                                        std::sync::atomic::Ordering::Relaxed,
                                    );
                                }
                                let wire = match next {
                                    Card::Fixed(fix) => Wire::fixed(&fix),
                                    Card::LevelUp(level) => Wire::Level(level),
                                    Card::Held(held) => Wire::Held(held),
                                };
                                let _ = app.emit_to("pill", "pill", wire);
                            }
                        }
                        last_wire = std::time::Instant::now();
                        continue;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match rx.recv() {
                    Ok(event) => event,
                    Err(_) => break,
                }
            };
            if let PillEvent::Fixed(next) = event {
                queue_fixed(&mut pending, next);
                continue;
            }
            if let PillEvent::LevelUp(next) = event {
                pending.push_back(Card::LevelUp(next));
                continue;
            }
            if let PillEvent::Recovered(held) = event {
                if matches!(held.recovery, Recovery::SavedAudio(_)) {
                    let same_audio = |card: &Card| matches!(card, Card::Held(other) if other.recovery == held.recovery);
                    let showing = card
                        .lock()
                        .is_ok_and(|slot| slot.as_ref().is_some_and(same_audio));
                    if showing || pending.iter().any(same_audio) {
                        continue;
                    }
                }
                let next = Card::Held(held);
                if awaits_copy(&next) {
                    copy_cards
                        .queued
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                pending.push_back(next);
                continue;
            }
            if let PillEvent::Preview(text) = event {
                // One that lost the race with the end of its take has
                // nothing left to describe.
                if current.is_some() {
                    let _ = app.emit_to("pill", "pill", Wire::Preview { text });
                    last_wire = std::time::Instant::now();
                }
                continue;
            }
            let starts_activity = matches!(event, PillEvent::Show(_)) && current.is_none();
            match &event {
                PillEvent::Show(activity) => current = Some(*activity),
                PillEvent::Finish(_) | PillEvent::Hide | PillEvent::Held(_) => current = None,
                PillEvent::Shot
                | PillEvent::Flash(_)
                | PillEvent::Recovered(_)
                | PillEvent::LevelUp(_)
                | PillEvent::Fixed(_)
                | PillEvent::Preview(_) => {}
            }
            let wire = match event {
                PillEvent::Show(activity) => Wire::Show(activity),
                PillEvent::Shot => Wire::Shot,
                PillEvent::Flash(notice) => Wire::Flash {
                    tone: notice.tone(),
                    text: notice.text(),
                    ends: false,
                },
                PillEvent::Finish(notice) => Wire::Flash {
                    tone: notice.tone(),
                    text: notice.text(),
                    ends: true,
                },
                PillEvent::Held(held) => {
                    if let Ok(mut slot) = card.lock() {
                        if let Some(old) = slot.replace(Card::Held(held.clone())) {
                            keep_interrupted_card(&mut pending, old);
                            copy_cards.queued.store(
                                pending.iter().any(awaits_copy),
                                std::sync::atomic::Ordering::Relaxed,
                            );
                        }
                    }
                    Wire::Held(held)
                }
                PillEvent::Hide => Wire::Hide,
                PillEvent::Fixed(_)
                | PillEvent::LevelUp(_)
                | PillEvent::Preview(_)
                | PillEvent::Recovered(_) => continue,
            };
            if starts_activity {
                let dispatcher = app.clone();
                let window = window.clone();
                let _ = dispatcher.run_on_main_thread(move || move_to_cursor_monitor(&window));
            }
            // Anything that is not the card returns the window to its resting
            // size and makes it click-through again.
            if !matches!(wire, Wire::Held(_)) {
                if let Ok(mut slot) = card.lock() {
                    if let Some(old) = slot.take() {
                        keep_interrupted_card(&mut pending, old);
                        copy_cards.queued.store(
                            pending.iter().any(awaits_copy),
                            std::sync::atomic::Ordering::Relaxed,
                        );
                        let dispatcher = app.clone();
                        let window = window.clone();
                        let _ = dispatcher.run_on_main_thread(move || {
                            resize_and_centre(&window, rest_size());
                            set_click_through(&window, true);
                        });
                    }
                }
            }
            levels_on.store(
                matches!(
                    current,
                    Some(
                        Activity::Listening
                            | Activity::Locked
                            | Activity::Recording
                            | Activity::RecordingLocked
                    )
                ),
                std::sync::atomic::Ordering::Relaxed,
            );
            let armed = matches!(
                current,
                Some(
                    Activity::Listening
                        | Activity::Locked
                        | Activity::Transcribing
                        | Activity::Recording
                        | Activity::RecordingLocked
                        | Activity::Finalizing
                )
            );
            let armed_changed = armed != cancel_armed;
            cancel_armed = armed;
            if armed_changed {
                on_armed(armed);
            }
            let _ = app.emit_to("pill", "pill", wire);
            last_wire = std::time::Instant::now();
        }
    });
}

/// Ordered in once with `orderFrontRegardless` and never hidden again; Tauri's
/// `show()` calls `makeKeyAndOrderFront`, which would steal the key focus that
/// the synthetic Cmd+V needs to land in the user's app. Level 25 sits above
/// other apps' floating chrome, which `always_on_top` (level 3) does not.
fn configure_hud(window: &WebviewWindow) {
    const NS_STATUS_WINDOW_LEVEL: i64 = 25;
    const CAN_JOIN_ALL_SPACES: usize = 1 << 0;
    const FULL_SCREEN_AUXILIARY: usize = 1 << 8;
    const NONACTIVATING_PANEL: usize = 1 << 7;
    const SHARING_NONE: usize = 0;

    unsafe {
        use objc2::msg_send;
        use objc2::runtime::{AnyClass, AnyObject};
        let Ok(pointer) = window.ns_window() else {
            return;
        };
        let window = pointer.cast::<AnyObject>();
        if window.is_null() {
            return;
        }
        // The card's buttons are clicked while another app is frontmost. An
        // ordinary NSWindow spends that first click activating see.computer,
        // so Copy needs two clicks, and worse, we become frontmost: the next
        // dictation then classifies our own pill as not editable and holds
        // again. A nonactivating panel delivers the click and never takes
        // frontmost. NSPanel adds no instance variables, so re-classing a
        // live NSWindow is safe.
        if let Some(panel) = AnyClass::get(c"NSPanel") {
            object_setClass(window, panel);
            let mask: usize = msg_send![window, styleMask];
            let _: () = msg_send![window, setStyleMask: mask | NONACTIVATING_PANEL];
            let _: () = msg_send![window, setBecomesKeyOnlyIfNeeded: true];
        }
        let _: () = msg_send![window, setLevel: NS_STATUS_WINDOW_LEVEL];
        let current: usize = msg_send![window, collectionBehavior];
        let behavior = current | CAN_JOIN_ALL_SPACES | FULL_SCREEN_AUXILIARY;
        let _: () = msg_send![window, setCollectionBehavior: behavior];
        let _: () = msg_send![window, setIgnoresMouseEvents: true];
        let _: () = msg_send![window, setHidesOnDeactivate: false];
        // Kept out of screenshots and recordings, except when a verification
        // run needs to see it (the seam mirrors the ones read in main.rs).
        if std::env::var_os("SEE_COMPUTER_CAPTURABLE").is_none() {
            let _: () = msg_send![window, setSharingType: SHARING_NONE];
        }
        let _: () = msg_send![window, orderFrontRegardless];
    }
    draw_when_covered(window);
}

/// WebKit stops drawing a page whose window AppKit reports as covered. After a
/// display change that report can stay wrong until something else redraws the
/// screen, and a take then runs with an empty pill.
fn draw_when_covered(window: &WebviewWindow) {
    let _ = window.with_webview(|webview| unsafe {
        use objc2::runtime::AnyObject;
        use objc2::{msg_send, sel};
        let Some(view) = webview.inner().cast::<AnyObject>().as_ref() else {
            return;
        };
        // Private to WebKit, so a release without it keeps the old behaviour.
        let setter = sel!(_setWindowOcclusionDetectionEnabled:);
        let known: bool = msg_send![view, respondsToSelector: setter];
        if known {
            let _: () = msg_send![view, _setWindowOcclusionDetectionEnabled: false];
        }
    });
}

/// The card's width depends on the text, which only the webview can measure.
/// It reports the size it needs, the window grows to exactly that, and only
/// then does the card animate in, so it is never clipped by a 260px window.
fn attach_card_listeners(
    app: &AppHandle,
    window: WebviewWindow,
    card: std::sync::Arc<std::sync::Mutex<Option<Card>>>,
) {
    #[derive(serde::Deserialize)]
    struct Size {
        width: f64,
        height: f64,
    }

    let sizing = app.clone();
    let sizing_window = window.clone();
    let sizing_card = card.clone();
    app.listen_any("pill-size", move |event| {
        let Ok(size) = serde_json::from_str::<Size>(event.payload()) else {
            return;
        };
        if sizing_card
            .lock()
            .map(|slot| slot.is_none())
            .unwrap_or(true)
        {
            return; // the card went away while we were asked to grow
        }
        let window = sizing_window.clone();
        let _ = sizing.run_on_main_thread(move || {
            resize_and_centre(&window, (size.width, size.height));
            set_click_through(&window, false);
            let _ = window.emit_to("pill", "pill-fitted", ());
        });
    });

    let acting = app.clone();
    let acting_window = window;
    app.listen_any("pill-action", move |event| {
        #[derive(serde::Deserialize)]
        struct Action {
            action: String,
            id: Option<u64>,
        }
        let Ok(action) = serde_json::from_str::<Action>(event.payload()) else {
            return;
        };
        match action.action.as_str() {
            "copy" | "discard" => {
                let Ok(mut slot) = card.lock() else { return };
                let Some(Card::Held(held)) = slot.as_mut() else {
                    return;
                };
                if action.id != Some(held.id) {
                    return;
                }
                if action.action == "discard" {
                    held.acknowledge();
                } else {
                    let copied = arboard::Clipboard::new()
                        .and_then(|mut clipboard| clipboard.set_text(held.clipboard.as_str()))
                        .is_ok();
                    if copied {
                        held.acknowledge()
                    }
                    let _ = acting.emit_to("pill", "pill-copy-result", (held.id, copied));
                }
            }
            // The click is the user asking for the Library, so it may come
            // forward. Nothing else about the card ever takes focus.
            "review" => {
                let fixed = card.lock().ok().and_then(|slot| slot.clone());
                if let Some(Card::Fixed(fix)) = fixed {
                    crate::library::show(&acting, Some(format!("dictionary:{}", fix.wrote)));
                }
            }
            // Sent once the card has finished collapsing, however it was
            // dismissed, so the window shrinks after the animation not during.
            // Names the card it closes, so a dismissal that arrives after
            // the next card was stored leaves that card up.
            dismiss @ ("dismiss-held" | "dismiss-fixed" | "dismiss-level") => {
                if let Ok(mut slot) = card.lock() {
                    let same = match slot.as_ref() {
                        Some(Card::Held(held)) => {
                            dismiss == "dismiss-held" && action.id == Some(held.id)
                        }
                        Some(Card::Fixed(_)) => dismiss == "dismiss-fixed",
                        Some(Card::LevelUp(_)) => dismiss == "dismiss-level",
                        None => true,
                    };
                    if !same {
                        return;
                    }
                    *slot = None;
                }
                let window = acting_window.clone();
                let _ = acting.run_on_main_thread(move || {
                    resize_and_centre(&window, rest_size());
                    set_click_through(&window, true);
                });
            }
            _ => {}
        }
    });
}

/// The window is click-through except while the stretched card is up. It is
/// never permanently large, so the dead zone is exactly the card and never the
/// empty band around it, which would otherwise swallow clicks aimed at the
/// text field the user is heading for.
fn set_click_through(window: &WebviewWindow, through: bool) {
    unsafe {
        use objc2::msg_send;
        use objc2::runtime::AnyObject;
        let Ok(pointer) = window.ns_window() else {
            return;
        };
        let ns_window = pointer.cast::<AnyObject>();
        if ns_window.is_null() {
            return;
        }
        let _: () = msg_send![ns_window, setIgnoresMouseEvents: through];
    }
}

/// The chip's own size, and the ceiling the card may stretch to.
const IDLE_SIZE: (u32, u32) = (260, 48);
/// Wider than the canvas `pill.html` derives from `MAX_W` and `CV_MARGIN`,
/// which holds the capsule at its widest with its shadow and lock ring.
const PREVIEW_SIZE: (u32, u32) = (520, 150);

/// The window's size whenever no card is up. With previews on it is already
/// big enough for the widest capsule before a take starts, so a take never
/// resizes the window under the chip. The webview repaints a frame after the
/// window grows, and in that frame the chip would jump. The window is
/// transparent and click-through, so the extra room costs nothing.
fn rest_size() -> (f64, f64) {
    let (width, height) = if crate::engine::previews_enabled() {
        PREVIEW_SIZE
    } else {
        IDLE_SIZE
    };
    (width as f64, height as f64)
}

/// Per-frame band energies for the pill's spectrum, on the prototype's scale:
/// 24 log-spaced bands 85 Hz..8 kHz, each already normalized 0..1.
#[derive(Clone, Serialize)]
struct Levels {
    b: [f32; 24],
    avg: f32,
    peak: f32,
}

/// ~30 Hz while the pill shows Listening or Recording; silent otherwise.
fn spawn_level_emitter(app: AppHandle, on: std::sync::Arc<std::sync::atomic::AtomicBool>) {
    crate::qos::spawn("see-levels", crate::qos::Class::Upkeep, move || {
        let mut gain = Gain::new();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(33));
            if !on.load(std::sync::atomic::Ordering::Relaxed) {
                continue;
            }
            let (window, rate) = crate::mic::level_tap().window();
            if window.len() < 256 || rate == 0 {
                continue;
            }
            let mut levels = analyze(&window, rate);
            gain.apply(&mut levels.b);
            let _ = app.emit_to("pill", "levels", levels);
        }
    });
}

/// Scales the bands to the loudest thing heard lately, so a quiet microphone
/// fills the pill the way a loud one does. The reference rises at once and
/// decays over about two seconds of ticks toward a floor that keeps room
/// noise from filling the bars.
struct Gain {
    reference: f32,
}

impl Gain {
    const FLOOR: f32 = 0.25;
    const DECAY: f32 = 0.015;

    fn new() -> Gain {
        Gain {
            reference: Gain::FLOOR,
        }
    }

    fn apply(&mut self, bands: &mut [f32; 24]) {
        let loud = bands.iter().copied().fold(0.0, f32::max);
        self.reference = if loud > self.reference {
            loud
        } else {
            (self.reference - (self.reference - loud) * Gain::DECAY).max(Gain::FLOOR)
        };
        for band in bands.iter_mut() {
            *band = (*band / self.reference).min(1.0);
        }
    }
}

fn analyze(samples: &[f32], rate: u32) -> Levels {
    let n = samples.len().min(2048);
    let tail = &samples[samples.len() - n..];
    let mut sum = 0.0f32;
    let mut peak = 0.0f32;
    for &value in tail {
        sum += value * value;
        peak = peak.max(value.abs());
    }
    let rms = (sum / n as f32).sqrt();
    let mut b = [0.0f32; 24];
    for (k, out) in b.iter_mut().enumerate() {
        let freq = 85.0 * (8000.0f32 / 85.0).powf((k as f32 + 0.5) / 24.0);
        let db = 20.0 * (goertzel(tail, rate as f32, freq) + 1e-9).log10();
        *out = ((db + 78.0) / 48.0).clamp(0.0, 1.0).powf(1.4);
    }
    Levels {
        b,
        avg: (rms * 6.0).min(1.0),
        peak: (peak * 3.0).min(1.0),
    }
}

/// Hann-windowed Goertzel, returning the tone's amplitude at `freq`.
fn goertzel(samples: &[f32], rate: f32, freq: f32) -> f32 {
    let n = samples.len();
    let omega = 2.0 * std::f32::consts::PI * freq / rate;
    let coeff = 2.0 * omega.cos();
    let (mut s1, mut s2) = (0.0f32, 0.0f32);
    for (i, &x) in samples.iter().enumerate() {
        let hann = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (n as f32 - 1.0)).cos();
        let s0 = x * hann + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let power = (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0);
    // 2/N for the DFT scale, /0.5 for the Hann coherent gain.
    power.sqrt() * 4.0 / n as f32
}

/// Resizes and re-centres in one step. Splitting them centres against a size
/// the window does not have yet, because `outer_size` still reports the old one
/// immediately after `set_size`.
fn resize_and_centre(window: &WebviewWindow, logical: (f64, f64)) {
    let _ = window.set_size(tauri::LogicalSize::new(logical.0, logical.1));
    place(window, logical);
}

fn move_to_cursor_monitor(window: &WebviewWindow) {
    resize_and_centre(window, rest_size());
}

/// Centres on the monitor under the cursor, sized by the caller. The size is
/// passed rather than read back, because `outer_size` still reports the old one
/// immediately after `set_size`.
fn place(window: &WebviewWindow, logical: (f64, f64)) {
    let cursor = match window.cursor_position() {
        Ok(position) => position,
        Err(_) => return,
    };
    let monitors = match window.available_monitors() {
        Ok(monitors) => monitors,
        Err(_) => return,
    };
    let Some(monitor) = monitors.into_iter().find(|monitor| {
        let origin = monitor.position();
        let size = monitor.size();
        cursor.x >= origin.x as f64
            && cursor.x < (origin.x + size.width as i32) as f64
            && cursor.y >= origin.y as f64
            && cursor.y < (origin.y + size.height as i32) as f64
    }) else {
        return;
    };
    let scale = monitor.scale_factor();
    let size = tauri::PhysicalSize::new(
        (logical.0 * scale).round() as u32,
        (logical.1 * scale).round() as u32,
    );
    let origin = monitor.position();
    let screen = monitor.size();
    let x = origin.x + (screen.width.saturating_sub(size.width) / 2) as i32;
    // Bottom-center, hovering where Wispr Flow's bar lives. The window is
    // transparent and click-through, so overlapping the Dock's edge is fine.
    let margin = (44.0 * scale) as u32;
    let y = origin.y + screen.height.saturating_sub(size.height + margin) as i32;
    let _ = window.set_position(PhysicalPosition::new(x, y));
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_new_take_preserves_each_unclaimed_copy_even_when_the_words_repeat() {
        let mut pending = std::collections::VecDeque::new();
        for id in [1, 2] {
            keep_interrupted_card(
                &mut pending,
                Card::Held(Held {
                    id,
                    text: "again".to_owned(),
                    clipboard: "again".to_owned(),
                    ..Default::default()
                }),
            );
        }
        for id in [2, 1] {
            let Some(Card::Held(mut held)) = pending.pop_front() else {
                panic!("missing copy card {id}");
            };
            assert_eq!((held.id, held.clipboard.as_str()), (id, "again"));
            held.acknowledge();
            keep_interrupted_card(&mut pending, Card::Held(held));
        }
        assert!(pending.is_empty());
    }

    #[test]
    fn fixed_coalesces_without_dropping_level() {
        use super::*;
        let mut pending = std::collections::VecDeque::new();
        queue_fixed(&mut pending, Fix::default());
        queue_fixed(
            &mut pending,
            Fix {
                wrote: "second".into(),
                ..Fix::default()
            },
        );
        assert_eq!(pending.len(), 1);
        pending.push_back(Card::LevelUp(LevelUp {
            index: 1,
            name: "Letter",
            at: 1000,
            total: 1001,
            times_typing: None,
        }));
        queue_fixed(
            &mut pending,
            Fix {
                wrote: "third".into(),
                ..Fix::default()
            },
        );
        assert_eq!(pending.len(), 2);
        assert!(matches!(pending[0], Card::LevelUp(_)));
        assert!(matches!(&pending[1], Card::Fixed(fix) if fix.wrote == "third"));
    }

    use super::*;

    #[test]
    fn level_wire_matches_library_contract() {
        let wire = Wire::Level(LevelUp {
            index: 1,
            name: "Letter",
            at: 1000,
            total: 1004,
            times_typing: Some(3.0),
        });
        assert_eq!(
            serde_json::to_value(wire).unwrap(),
            serde_json::json!({"kind":"level","index":1,"name":"Letter","at":1000,"total":1004,"timesTyping":3.0})
        );
    }

    /// The loudest band per 100 ms window of `fixtures/en.wav`, attenuated
    /// by `gain_db`, after the running reference has scaled it.
    fn scaled_peaks(gain_db: f32) -> Vec<f32> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/en.wav");
        let audio = crate::mic::Audio16k::from_wav(std::path::Path::new(path)).unwrap();
        let scale = 10.0_f32.powf(gain_db / 20.0);
        let window = crate::mic::RATE as usize / 10;
        let mut gain = Gain::new();
        audio
            .samples()
            .chunks_exact(window)
            .map(|chunk| {
                let quiet: Vec<f32> = chunk.iter().map(|sample| sample * scale).collect();
                let mut levels = analyze(&quiet, crate::mic::RATE);
                gain.apply(&mut levels.b);
                levels.b.iter().copied().fold(0.0, f32::max)
            })
            .collect()
    }

    fn percentile(values: &[f32], p: f32) -> f32 {
        let mut sorted = values.to_vec();
        sorted.sort_by(f32::total_cmp);
        sorted[((sorted.len() - 1) as f32 * p) as usize]
    }

    #[test]
    fn quiet_speech_fills_the_bars_like_loud_speech_and_pauses_stay_flat() {
        let loud = scaled_peaks(0.0);
        let quiet = scaled_peaks(-20.0);
        assert!(
            percentile(&loud, 0.9) >= 0.95,
            "loud p90 {}",
            percentile(&loud, 0.9)
        );
        assert!(
            percentile(&quiet, 0.9) >= 0.95,
            "quiet p90 {}",
            percentile(&quiet, 0.9)
        );
        assert!(
            percentile(&quiet, 0.5) >= 0.6,
            "quiet p50 {}",
            percentile(&quiet, 0.5)
        );
        assert!(
            percentile(&quiet, 0.1) <= 0.05,
            "quiet p10 {}",
            percentile(&quiet, 0.1)
        );
    }
}

//! Reads the pasted field back after insertion to capture in-place corrections.
//!
//! After a paste, watches the edited field for up to 90 seconds to learn the
//! user's corrections. Also supplies the accessibility text for screen snapshots.

use std::collections::HashSet;
use std::ffi::{c_char, c_void, CStr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::ledger::{Id, Ledger, Source};

pub struct Watch {
    pub id: Id,
    pub posted_at: Instant,
    pub pid: i32,
    /// Only for the diagnostic log, which must name an app across restarts.
    pub bundle: String,
    pub pasted: String,
    pub element: Option<crate::target::Element>,
}

#[derive(Clone)]
pub struct Readback {
    tx: Option<mpsc::Sender<PendingWatch>>,
    pending: Arc<AtomicUsize>,
}

struct PendingWatch(Watch, Arc<AtomicUsize>);

impl Drop for PendingWatch {
    fn drop(&mut self) {
        self.1.fetch_sub(1, Ordering::Release);
    }
}

static OPENED: OnceLock<Mutex<HashSet<i32>>> = OnceLock::new();

extern "C" {
    fn see_watch_app_termination();
}

#[no_mangle]
extern "C" fn see_readback_app_terminated(pid: i32) {
    if let Some(opened) = OPENED.get() {
        opened
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&pid);
    }
}

#[cfg(test)]
#[test]
fn termination_forgets_opened_accessibility_tree() {
    let pid = i32::MAX;
    OPENED
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap()
        .insert(pid);
    assert!(opened_up(pid));
    see_readback_app_terminated(pid);
    assert!(!opened_up(pid));
}

pub fn opened_up(pid: i32) -> bool {
    OPENED.get().is_some_and(|set| {
        set.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&pid)
    })
}

impl Readback {
    pub fn start(ledger: Ledger) -> Readback {
        if std::env::var("SEE_COMPUTER_READBACK").is_ok_and(|value| value == "0") {
            return Self::off();
        }
        unsafe { see_watch_app_termination() };
        let (tx, rx) = mpsc::channel::<PendingWatch>();
        crate::qos::spawn("see-readback", crate::qos::Class::Upkeep, move || {
            let mut next = None;
            loop {
                let watch = match next.take() {
                    Some(watch) => watch,
                    None => match rx.recv() {
                        Ok(watch) => watch,
                        Err(_) => break,
                    },
                };
                next = run(&watch.0, &ledger, &rx);
            }
        });
        Readback {
            tx: Some(tx),
            pending: Arc::default(),
        }
    }

    pub fn off() -> Readback {
        Readback {
            tx: None,
            pending: Arc::default(),
        }
    }

    pub fn watch(&self, watch: Watch) {
        if let Some(tx) = &self.tx {
            self.pending.fetch_add(1, Ordering::Relaxed);
            let _ = tx.send(PendingWatch(watch, self.pending.clone()));
        }
    }

    pub fn pending(&self) -> bool {
        self.pending.load(Ordering::Acquire) != 0
    }
}

/// The text around the dictation when it landed. A side that reached the
/// edge of the field is matched at that edge, because a short one, such as
/// the space a paste leaves behind, also occurs inside the dictation.
pub struct Anchor {
    before: String,
    after: String,
    at_start: bool,
    at_end: bool,
}

fn utf16_byte(value: &str, units: usize) -> usize {
    let mut count = 0;
    for (byte, ch) in value.char_indices() {
        if count >= units {
            return byte;
        }
        count += ch.len_utf16();
    }
    value.len()
}

pub fn anchor(value: &str, pasted: &str, caret_utf16: Option<usize>) -> Option<Anchor> {
    let pasted = pasted.trim();
    if pasted.is_empty() {
        return None;
    }
    let caret = caret_utf16.map(|units| utf16_byte(value, units));
    let start = value
        .match_indices(pasted)
        .map(|(start, _)| start)
        .min_by_key(|start| {
            let end = start + pasted.len();
            (
                caret.map_or(0, |caret| end.abs_diff(caret)),
                usize::MAX - start,
            )
        })?;
    let end = start + pasted.len();
    Some(Anchor {
        before: value[..start]
            .chars()
            .rev()
            .take(80)
            .collect::<String>()
            .chars()
            .rev()
            .collect(),
        after: value[end..].chars().take(80).collect(),
        at_start: value[..start].chars().count() <= 80,
        at_end: value[end..].chars().count() <= 80,
    })
}

pub fn region(value: &str, anchor: &Anchor) -> Option<String> {
    // Whitespace alone says nothing about where the dictation sits, and
    // trim_unrelated drops any words typed beside it.
    let meaningful = |side: &str| !side.trim().is_empty();
    let before = &anchor.before;
    let after = &anchor.after;
    let start = if !meaningful(before) {
        0
    } else if anchor.at_start && value.starts_with(before.as_str()) {
        before.len()
    } else {
        value
            .match_indices(before.as_str())
            .map(|(start, _)| start + before.len())
            .find(|end| !meaningful(after) || value[*end..].contains(after.as_str()))?
    };
    let end = if !meaningful(after) {
        value.len()
    } else if anchor.at_end && value[start..].ends_with(after.as_str()) {
        value.len() - after.len()
    } else {
        start + value[start..].find(after.as_str())?
    };
    Some(value[start..end].to_owned())
}

/// Drops words the user typed before or after the dictation, which are not a
/// correction of it.
///
/// The tail is the hard side: at the end of a field, an edit to the last word
/// and a new sentence typed after it look alike. Dictations end on sentence
/// punctuation, so the region ends at the first sentence end past the last
/// unchanged word; without one, it keeps as many words as the dictation had
/// left to change.
pub fn trim_unrelated(pasted: &str, region: &str) -> String {
    let a: Vec<_> = pasted.split_whitespace().collect();
    let b: Vec<_> = region.split_whitespace().collect();
    if a.len() > 400 || b.len() > 400 {
        return region.to_owned();
    }
    let matches = crate::align::alignment(&a, &b);
    let (Some(&(first_a, first_b)), Some(&(last_a, last_b))) = (matches.first(), matches.last())
    else {
        return region.to_owned();
    };
    let left = first_b.saturating_sub(first_a);
    let tail = a.len() - 1 - last_a;
    let closes = |word: &str| word.ends_with(['.', '!', '?']);
    let right = if tail == 0 {
        last_b + 1
    } else {
        let sentence_end = a
            .last()
            .filter(|word| closes(word))
            .and_then(|_| b[last_b + 1..].iter().position(|word| closes(word)))
            .map(|offset| last_b + 2 + offset);
        sentence_end.unwrap_or((last_b + 1 + tail).min(b.len()))
    };
    b[left..right].join(" ")
}

pub fn resembles(pasted: &str, region: &str) -> bool {
    let a: Vec<_> = pasted.split_whitespace().collect();
    let b: Vec<_> = region.split_whitespace().collect();
    !a.is_empty()
        && !b.is_empty()
        && a.len() <= 400
        && b.len() <= 400
        && crate::align::alignment(&a, &b).len() * 2 >= a.len()
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCreateApplication(pid: i32) -> *mut c_void;
    fn AXUIElementSetMessagingTimeout(element: *mut c_void, seconds: f32) -> i32;
    fn AXUIElementCopyAttributeValue(
        element: *mut c_void,
        attribute: *const c_void,
        value: *mut *mut c_void,
    ) -> i32;
    fn AXUIElementSetAttributeValue(
        element: *mut c_void,
        attribute: *const c_void,
        value: *const c_void,
    ) -> i32;
    fn AXValueGetValue(value: *const c_void, value_type: i32, output: *mut c_void) -> bool;
}
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(value: *mut c_void);
    fn CFGetTypeID(value: *const c_void) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
    fn CFStringCreateWithCString(
        allocator: *const c_void,
        value: *const c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFStringGetLength(value: *const c_void) -> isize;
    fn CFStringGetCharacters(value: *const c_void, range: CFRange, buffer: *mut u16);
    fn CFNumberGetValue(value: *const c_void, number_type: i32, output: *mut c_void) -> bool;
    static kCFBooleanTrue: *const c_void;
}

#[repr(C)]
#[derive(Default)]
struct CFRange {
    location: isize,
    length: isize,
}

struct Cf(*mut c_void);
impl Drop for Cf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) }
        }
    }
}
fn attribute(name: &std::ffi::CStr) -> Cf {
    Cf(unsafe {
        CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), 0x0800_0100) as *mut c_void
    })
}
fn copy(element: *mut c_void, name: &std::ffi::CStr) -> Result<Cf, i32> {
    let name = attribute(name);
    let mut value = std::ptr::null_mut();
    let status = unsafe { AXUIElementCopyAttributeValue(element, name.0, &mut value) };
    if status == 0 && !value.is_null() {
        Ok(Cf(value))
    } else {
        if !value.is_null() {
            unsafe { CFRelease(value) }
        }
        Err(status)
    }
}
fn value(element: *mut c_void) -> Result<Option<String>, i32> {
    value_capped(element, 100_000)
}

fn value_capped(element: *mut c_void, cap: isize) -> Result<Option<String>, i32> {
    if let Ok(count) = copy(element, c"AXNumberOfCharacters") {
        let mut number = 0i64;
        if unsafe {
            CFGetTypeID(count.0) == CFNumberGetTypeID()
                && CFNumberGetValue(count.0, 4, &mut number as *mut _ as *mut c_void)
        } && number > cap as i64
        {
            return Ok(None);
        }
    }
    string_attribute(element, c"AXValue", cap)
}

fn string_attribute(element: *mut c_void, name: &CStr, cap: isize) -> Result<Option<String>, i32> {
    let text = copy(element, name)?;
    if unsafe { CFGetTypeID(text.0) != CFStringGetTypeID() } {
        return Ok(None);
    }
    let len = unsafe { CFStringGetLength(text.0) };
    if !(0..=cap).contains(&len) {
        return Ok(None);
    }
    let mut units = vec![0u16; len as usize];
    unsafe {
        CFStringGetCharacters(
            text.0,
            CFRange {
                location: 0,
                length: len,
            },
            units.as_mut_ptr(),
        )
    };
    Ok(Some(String::from_utf16_lossy(&units)))
}

pub fn screen_text() -> crate::snapshot::AxText {
    let start = Instant::now();
    let deadline = start + Duration::from_millis(800);
    let observation = crate::target::observe();
    let mut snapshot = crate::snapshot::AxText {
        app: observation.app,
        bundle: observation.bundle,
        focus_ms: start.elapsed().as_millis(),
        ..Default::default()
    };
    if observation.pid <= 0
        || !crate::paste::accessibility_trusted(false)
        || Instant::now() >= deadline
    {
        return snapshot;
    }
    let app = Cf(unsafe { AXUIElementCreateApplication(observation.pid) });
    if app.0.is_null() {
        return snapshot;
    }
    unsafe { AXUIElementSetMessagingTimeout(app.0, 0.2) };
    let mut focused = if observation.element.is_some() {
        None
    } else {
        Some(copy(app.0, c"AXFocusedUIElement"))
    };
    if Instant::now() < deadline && matches!(&focused, Some(Err(-25212 | -25211))) {
        let name = attribute(c"AXManualAccessibility");
        if unsafe { AXUIElementSetAttributeValue(app.0, name.0, kCFBooleanTrue) } == 0 {
            OPENED
                .get_or_init(|| Mutex::new(HashSet::new()))
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(observation.pid);
            if Instant::now() < deadline {
                focused = Some(copy(app.0, c"AXFocusedUIElement"));
            }
        }
    }
    let fallback = focused.and_then(Result::ok);
    let window = (Instant::now() < deadline)
        .then(|| copy(app.0, c"AXFocusedWindow").ok())
        .flatten();
    let focused_element = observation
        .element
        .as_ref()
        .map(crate::target::Element::as_ptr)
        .or_else(|| fallback.as_ref().map(|value| value.0));
    snapshot.title = window
        .as_ref()
        .filter(|_| Instant::now() < deadline)
        .and_then(|window| string_attribute(window.0, c"AXTitle", 4096).ok().flatten())
        .unwrap_or_default();
    snapshot.focus_ms = start.elapsed().as_millis();

    let field_start = Instant::now();
    if let Some(element) = focused_element.filter(|_| field_start < deadline) {
        unsafe { AXUIElementSetMessagingTimeout(element, 0.1) };
        snapshot.selected = string_attribute(element, c"AXSelectedText", 16_000)
            .ok()
            .flatten()
            .unwrap_or_default();
        if Instant::now() < deadline {
            snapshot.field = string_attribute(element, c"AXValue", 16_000)
                .ok()
                .flatten()
                .unwrap_or_default();
        }
    }
    snapshot.field_ms = field_start.elapsed().as_millis();

    let window_start = Instant::now();
    if let Some(element) = window.as_ref().map(|value| value.0).or(focused_element) {
        collect_window_text(element, &mut snapshot.window, &mut 0, 0, deadline);
    }
    snapshot.window_ms = window_start.elapsed().as_millis();
    snapshot
}

/// Web apps nest their text deep: T3 Code's transcript sits about 27 levels
/// under its window, so a shallow walk read only the toolbar.
const WINDOW_NODES: usize = 800;
const WINDOW_DEPTH: usize = 64;

fn collect_window_text(
    element: *mut c_void,
    text: &mut String,
    nodes: &mut usize,
    depth: usize,
    deadline: Instant,
) {
    if *nodes >= WINDOW_NODES
        || depth > WINDOW_DEPTH
        || Instant::now() >= deadline
        || text.len() >= 16_000
    {
        return;
    }
    *nodes += 1;
    unsafe { AXUIElementSetMessagingTimeout(element, 0.1) };
    if let Ok(Some(value)) = value_capped(element, (16_000 - text.len()) as isize) {
        for ch in value.chars() {
            if text.len() + ch.len_utf8() >= 16_000 {
                break;
            }
            text.push(ch);
        }
        // One line per element, so a label's capital reads as opening a line.
        if text.len() < 16_000 {
            text.push('\n');
        }
    }
    if let Ok(children) = copy(element, c"AXChildren") {
        if unsafe { CFGetTypeID(children.0) } == unsafe { CFArrayGetTypeID() } {
            let count = unsafe { CFArrayGetCount(children.0) }.min(WINDOW_NODES as isize);
            for index in 0..count {
                let child = unsafe { CFArrayGetValueAtIndex(children.0, index) };
                if !child.is_null() {
                    collect_window_text(child as *mut c_void, text, nodes, depth + 1, deadline);
                }
            }
        }
    }
}
fn caret(element: *mut c_void) -> Option<usize> {
    let range = copy(element, c"AXSelectedTextRange").ok()?;
    let mut selected = CFRange::default();
    if unsafe { AXValueGetValue(range.0, 4, &mut selected as *mut _ as *mut c_void) } {
        usize::try_from(selected.location.checked_add(selected.length)?).ok()
    } else {
        None
    }
}
fn log(watch: &Watch, opened: bool, outcome: &str) {
    use std::io::Write;
    if std::env::var_os("SEE_COMPUTER_READBACK_LOG").is_none() {
        return;
    }
    let path = crate::paths::app_support().join("readback-log.tsv");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(
            file,
            "{}\t{}\t{}\t{}\t{}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            watch.bundle,
            opened,
            outcome,
            watch.posted_at.elapsed().as_millis()
        );
    }
}
fn finish(watch: &Watch, ledger: &Ledger, opened: bool, outcome: &str, last: Option<String>) {
    if !ledger.enabled() {
        return;
    }
    if let Some(last) = last {
        let n = watch.pasted.split_whitespace().count();
        let words = last.split_whitespace().count();
        if words > n + 3.max(n / 4) || words < n.saturating_sub(3.max(n / 2)) {
            log(watch, opened, "rewritten");
            return;
        }
        let normalized = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        if normalized(&last) != normalized(&watch.pasted) {
            ledger.corrected(&watch.id, &last, Source::ReadBack);
            log(watch, opened, "corrected");
            return;
        }
    }
    log(watch, opened, outcome);
}
fn run(watch: &Watch, ledger: &Ledger, rx: &mpsc::Receiver<PendingWatch>) -> Option<PendingWatch> {
    let deadline = Instant::now() + Duration::from_secs(90);
    if !ledger.enabled() {
        return None;
    }
    match rx.recv_timeout(Duration::from_millis(250)) {
        Ok(next) => {
            log(watch, false, "not-found");
            return Some(next);
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        Err(_) => {}
    }
    if !ledger.enabled() {
        return None;
    }
    let app = Cf(unsafe { AXUIElementCreateApplication(watch.pid) });
    if !app.0.is_null() {
        unsafe { AXUIElementSetMessagingTimeout(app.0, 0.25) };
    }
    let mut focused = if watch.element.is_some() || app.0.is_null() {
        None
    } else {
        Some(copy(app.0, c"AXFocusedUIElement"))
    };
    if matches!(&focused, Some(Err(-25212 | -25211)))
        && std::env::var("SEE_COMPUTER_READBACK_ELECTRON")
            .ok()
            .as_deref()
            != Some("0")
    {
        let name = attribute(c"AXManualAccessibility");
        if !opened_up(watch.pid)
            && unsafe { AXUIElementSetAttributeValue(app.0, name.0, kCFBooleanTrue) } == 0
        {
            OPENED
                .get_or_init(|| Mutex::new(HashSet::new()))
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(watch.pid);
        }
        std::thread::sleep(Duration::from_millis(300));
        focused = Some(copy(app.0, c"AXFocusedUIElement"));
    }
    let opened = opened_up(watch.pid);
    let fallback = focused.and_then(Result::ok);
    let element = watch
        .element
        .as_ref()
        .map(crate::target::Element::as_ptr)
        .or_else(|| fallback.as_ref().map(|value| value.0));
    let Some(element) = element else {
        log(watch, opened, "no-element");
        return None;
    };
    unsafe { AXUIElementSetMessagingTimeout(element, 0.25) };
    let initial = match value(element) {
        Ok(Some(text)) => text,
        Ok(None) => {
            log(watch, opened, "too-long");
            return None;
        }
        Err(_) => {
            log(watch, opened, "no-text");
            return None;
        }
    };
    let Some(anchor) = anchor(&initial, &watch.pasted, caret(element)) else {
        log(watch, opened, "not-found");
        return None;
    };
    log(watch, opened, "observed");
    let mut last = Some(watch.pasted.clone());
    let mut misses = 0;
    let mut outcome = "unchanged".to_owned();
    while Instant::now() < deadline {
        if !ledger.enabled() {
            return None;
        }
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(next) => {
                finish(watch, ledger, opened, "unchanged", last);
                return Some(next);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if !ledger.enabled() {
            return None;
        }
        // The log names why a watch ended early, never the text.
        let miss = match value(element) {
            Err(-25202) => {
                outcome = "lost -25202".to_owned();
                break;
            }
            Err(status) => status.to_string(),
            Ok(None) => "too-long".to_owned(),
            Ok(Some(text)) => match region(&text, &anchor) {
                None => "no-anchor".to_owned(),
                Some(region) => {
                    let edited = trim_unrelated(&watch.pasted, &region);
                    if resembles(&watch.pasted, &edited) {
                        last = Some(edited);
                        misses = 0;
                        continue;
                    }
                    "unlike".to_owned()
                }
            },
        };
        misses += 1;
        if misses == 3 {
            outcome = format!("lost {miss}");
            break;
        }
    }
    finish(watch, ledger, opened, &outcome, last);
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rewritten_text_is_not_recorded() {
        let root = std::env::temp_dir().join(format!("see-readback-{}", std::process::id()));
        let ledger = Ledger::start_at(
            root.clone(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            500,
            Some(root.join("vocabulary.md")),
            None,
        );
        let watch = Watch {
            id: Id::test("rewrite"),
            posted_at: Instant::now(),
            pid: 0,
            bundle: String::new(),
            pasted: "we use superbase.".into(),
            element: None,
        };
        finish(
            &watch,
            &ledger,
            false,
            "unchanged",
            Some("we use Supabase and my password is secret.".into()),
        );
        ledger.flush();
        assert!(crate::ledger::read(&root).is_empty());
    }
    #[test]
    fn contexts_and_edits() {
        let a = anchor(
            "Hi team. we use superbase for auth. Thanks",
            "we use superbase for auth.",
            None,
        )
        .unwrap();
        assert_eq!(
            region("Hi team. we use Supabase for auth. Thanks", &a).unwrap(),
            "we use Supabase for auth."
        );
        let a = anchor(
            "Notes: ship the turbo repo change",
            "ship the turbo repo change",
            None,
        )
        .unwrap();
        assert_eq!(
            trim_unrelated(
                "ship the turbo repo change",
                &region("Notes: ship the turborepo change and then go home", &a).unwrap()
            ),
            "ship the turborepo change"
        );
        let a = anchor("hello world", "hello world", None).unwrap();
        assert_eq!(
            region("hello there world", &a).unwrap(),
            "hello there world"
        );
    }
    #[test]
    fn caret_and_resemblance() {
        let value = "😀 åäö hey hey";
        let a = anchor(value, "hey", Some(value.encode_utf16().count())).unwrap();
        assert_eq!(a.before, "😀 åäö hey ");
        assert!(!resembles("one two three", ""));
        assert!(!resembles("one two three", "else entirely"));
        assert!(resembles(
            "one two three four five six seven eight nine ten",
            "one two three four FIX six seven eight nine ten"
        ));
        assert!(!opened_up(-999));
    }

    /// The value an Electron TipTap editor reported after a real paste on
    /// 2026-10-16: the dictation and the space the paste adds. Matching that
    /// space from the start cut the region to "I", so every poll missed and
    /// the watch gave up three seconds after the paste.
    #[test]
    fn a_paste_that_ends_the_field_is_read_whole() {
        let pasted = "I sent the file to Larston yesterday.";
        for tail in [" ", " \n", "\u{a0}", "\n"] {
            let a = anchor(&format!("{pasted}{tail}"), pasted, None).unwrap();
            let edited = format!("I sent the file to Larsten yesterday.{tail}");
            let region = region(&edited, &a).unwrap();
            assert_eq!(
                trim_unrelated(pasted, &region),
                "I sent the file to Larsten yesterday."
            );
            let typed_after = region_of(&a, "I sent the file to Larsten yesterday. Thanks\n");
            assert_eq!(
                trim_unrelated(pasted, &typed_after),
                "I sent the file to Larsten yesterday."
            );
            assert!(region_of(&a, "\n").trim().is_empty());
        }
        let a = anchor("Re: I sent it. ", "I sent it.", None).unwrap();
        assert_eq!(region_of(&a, "Re: I sent that. ").trim(), "I sent that.");
        let a = anchor("I sent it.\nThanks", "I sent it.", None).unwrap();
        assert_eq!(region_of(&a, "I sent that.\nThanks"), "I sent that.");
    }

    fn region_of(anchor: &Anchor, value: &str) -> String {
        region(value, anchor).unwrap()
    }

    #[test]
    fn a_fix_to_the_last_word_survives_text_typed_after_it() {
        assert_eq!(
            trim_unrelated("we use superbase.", "we use Supabase. And then more words"),
            "we use Supabase."
        );
        assert_eq!(
            trim_unrelated("we use superbase", "we use Supabase and more"),
            "we use Supabase"
        );
        assert_eq!(
            trim_unrelated("deploy on work os.", "deploy on WorkOS. Then lunch."),
            "deploy on WorkOS."
        );
        assert_eq!(
            trim_unrelated("Ship it now.", "Ship it now. Also this."),
            "Ship it now."
        );
    }
}

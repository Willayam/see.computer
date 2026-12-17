use crate::shadow::{self, evicted, Text};
use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder};

use crate::history::History;
use crate::ledger::Ledger;
use crate::meeting::folder;

#[derive(Serialize, Hash)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    id: String,
    kind: &'static str,
    state: &'static str,
    error: Option<String>,
    at: i64,
    duration_ms: Option<u64>,
    title: String,
    source: Option<String>,
    lines: Vec<Line>,
    media: Vec<Media>,
    paste: String,
    files: Files,
    share: Option<Share>,
}

#[derive(Serialize, Hash)]
#[serde(rename_all = "camelCase")]
struct Line {
    start_ms: i64,
    end_ms: Option<i64>,
    speaker: Option<&'static str>,
    text: String,
    mac: Option<String>,
    file: Option<String>,
}

#[derive(Serialize, Hash)]
#[serde(rename_all = "camelCase")]
struct Media {
    kind: &'static str,
    at_ms: i64,
    duration_ms: Option<u64>,
    speaker: Option<&'static str>,
    path: String,
    poster: Option<String>,
    cloud: bool,
}

#[derive(Serialize, Hash)]
struct Files {
    folder: String,
    markdown: Option<String>,
}

#[derive(Serialize, Hash)]
struct Share {
    url: String,
}

static APP: OnceLock<AppHandle> = OnceLock::new();

extern "C" {
    fn see_windows_close_on_command_q();
}

pub fn attach(app: &AppHandle) {
    let _ = APP.set(app.clone());
    unsafe { see_windows_close_on_command_q() };
}

pub fn changed() {
    if let Some(app) = APP.get() {
        if app.get_webview_window("library").is_some() {
            let _ = app.emit_to("library", "library-changed", ());
        }
    }
}

pub fn show(app: &AppHandle, select: Option<String>) {
    if let Some(window) = app.get_webview_window("library") {
        let _ = window.show();
        let _ = window.set_focus();
        if let Some(id) = select {
            let _ = app.emit_to("library", "library-select", id);
        }
        activate(app);
        return;
    }
    let url = select.map_or_else(
        || "library.html".to_owned(),
        |id| format!("library.html#{id}"),
    );
    match WebviewWindowBuilder::new(app, "library", WebviewUrl::App(url.into()))
        .title("Library")
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true)
        .inner_size(960.0, 660.0)
        .min_inner_size(720.0, 480.0)
        .resizable(true)
        .center()
        .focused(true)
        .build()
    {
        Ok(window) => {
            hand_back_on_close(app, &window);
            activate(app);
        }
        Err(error) => eprintln!("could not open Library: {error}"),
    }
}

/// The next dictation pastes into the frontmost app, so when the last of our
/// windows closes that has to be the one the user came from, not us.
pub(crate) fn hand_back_on_close(app: &AppHandle, window: &tauri::WebviewWindow) {
    let closing = app.clone();
    window.on_window_event(move |event| {
        let others = ["library", "settings"]
            .iter()
            .any(|label| closing.get_webview_window(label).is_some());
        if matches!(event, tauri::WindowEvent::Destroyed) && !others {
            set_active(&closing, false);
        }
    });
}

/// The app the user was in when the Library came forward, by process id.
/// `[NSApp deactivate]` alone leaves see.computer as the workspace's
/// frontmost app after the window closes, and the next dictation would then
/// paste into nothing, so closing hands activation back to this app.
static CAME_FROM: std::sync::Mutex<Option<i32>> = std::sync::Mutex::new(None);

pub(crate) fn activate(app: &AppHandle) {
    set_active(app, true);
}

fn set_active(app: &AppHandle, active: bool) {
    let _ = app.run_on_main_thread(move || unsafe {
        use objc2::msg_send;
        use objc2::runtime::{AnyClass, AnyObject};
        let (Some(application), Some(workspace), Some(running)) = (
            AnyClass::get(c"NSApplication"),
            AnyClass::get(c"NSWorkspace"),
            AnyClass::get(c"NSRunningApplication"),
        ) else {
            return;
        };
        let application: *mut AnyObject = msg_send![application, sharedApplication];
        let ours = std::process::id() as i32;
        let mut came_from = CAME_FROM
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active {
            let shared: *mut AnyObject = msg_send![workspace, sharedWorkspace];
            let front: *mut AnyObject = msg_send![shared, frontmostApplication];
            if !front.is_null() {
                let pid: i32 = msg_send![front, processIdentifier];
                if pid != ours {
                    *came_from = Some(pid);
                }
            }
            let _: () = msg_send![application, activate];
            return;
        }
        let previous: *mut AnyObject = match came_from.take() {
            Some(pid) => msg_send![running, runningApplicationWithProcessIdentifier: pid],
            None => std::ptr::null_mut(),
        };
        if previous.is_null() {
            let _: () = msg_send![application, deactivate];
            return;
        }
        let current: *mut AnyObject = msg_send![running, currentApplication];
        let _: bool = msg_send![previous, activateFromApplication: current, options: 0usize];
    });
}

#[derive(Serialize)]
pub struct Changes {
    versions: BTreeMap<String, String>,
    changed: Vec<Item>,
}

fn version(value: impl Hash) -> String {
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    format!("{:x}", hash.finish())
}

/// Async so the file reads run off the main thread, which also draws the panel.
#[tauri::command]
pub async fn library_items(
    history: State<'_, History>,
    known: BTreeMap<String, String>,
) -> Result<Changes, String> {
    let root = history.root();
    let synced = history.synced();
    let documents = crate::paths::documents();
    tauri::async_runtime::spawn_blocking(move || {
        request(&read_by_items(&root, &documents));
        let result = changes(&root, &synced, &documents, &known);
        shadow::prune();
        result
    })
    .await
    .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn library_download(paths: Vec<String>) {
    let Ok(root) = crate::paths::documents().canonicalize() else {
        return;
    };
    let paths: Vec<_> = paths
        .into_iter()
        .filter_map(|path| Path::new(&path).canonicalize().ok())
        .filter(|path| path.starts_with(&root) && evicted(path))
        .collect();
    if paths.is_empty() {
        return;
    }
    download(&paths);
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        while paths.iter().any(|path| evicted(path)) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        changed();
    });
}

/// The files `items` reads, as opposed to the media it only links to.
fn read_by_items(history_root: &Path, documents: &Path) -> Vec<std::path::PathBuf> {
    let listed = |dir: &Path| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect::<Vec<_>>()
    };
    let mut files: Vec<_> = crate::history::day_files(history_root)
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    for dir in listed(documents).into_iter().filter(|path| path.is_dir()) {
        for name in [
            folder::MANIFEST,
            folder::MARKDOWN,
            "transcript.json",
            "share.json",
        ] {
            files.push(dir.join(name));
        }
    }
    files
}

static FETCHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PENDING: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn request(sources: &[PathBuf]) {
    use std::sync::atomic::Ordering;
    let missing: Vec<_> = sources
        .iter()
        .filter(|path| shadow::behind(path))
        .cloned()
        .collect();
    if missing.is_empty() {
        return;
    }
    download(&missing);
    let mut pending = PENDING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    pending.extend(missing);
    pending.sort();
    pending.dedup();
    if FETCHING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    std::thread::spawn(|| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        let mut reported = std::time::Instant::now();
        let mut arrived = false;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let mut pending = PENDING
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let before = pending.len();
            pending.retain(|path| shadow::behind(path));
            arrived |= pending.len() < before;
            let done = pending.is_empty() || std::time::Instant::now() >= deadline;
            if arrived && (done || reported.elapsed().as_secs() >= 5) {
                changed();
                reported = std::time::Instant::now();
                arrived = false;
            }
            if done {
                pending.clear();
                FETCHING.store(false, Ordering::SeqCst);
                break;
            }
        }
    });
}

pub(crate) fn download(paths: &[std::path::PathBuf]) {
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};
    objc2::rc::autoreleasepool(|_| unsafe {
        let (Some(manager), Some(url), Some(string)) = (
            AnyClass::get(c"NSFileManager"),
            AnyClass::get(c"NSURL"),
            AnyClass::get(c"NSString"),
        ) else {
            return;
        };
        let manager: *mut AnyObject = msg_send![manager, defaultManager];
        for path in paths {
            let Ok(path) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) else {
                continue;
            };
            let path: *mut AnyObject = msg_send![string, stringWithUTF8String: path.as_ptr()];
            if path.is_null() {
                continue;
            }
            let file: *mut AnyObject = msg_send![url, fileURLWithPath: path];
            let error: *mut *mut AnyObject = std::ptr::null_mut();
            let _: bool =
                msg_send![manager, startDownloadingUbiquitousItemAtURL: file, error: error];
        }
    });
}

/// What a file still in iCloud shows as until it downloads.
fn in_cloud(
    id: String,
    kind: &'static str,
    at: i64,
    folder: &Path,
    markdown: Option<String>,
) -> Item {
    Item {
        id,
        kind,
        state: "cloud",
        error: None,
        at,
        duration_ms: None,
        title: "Downloading from iCloud".to_owned(),
        source: None,
        lines: Vec::new(),
        media: Vec::new(),
        paste: String::new(),
        files: Files {
            folder: path_string(folder),
            markdown,
        },
        share: None,
    }
}

#[tauri::command]
pub fn library_copy(text: String) -> Result<(), String> {
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.set_text(text))
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub fn library_reveal(path: String, history: State<'_, History>) -> Result<(), String> {
    let target = Path::new(&path)
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let allowed = [crate::paths::documents(), history.root()];
    if !allowed.iter().any(|root| {
        root.canonicalize()
            .is_ok_and(|root| target.starts_with(root))
    }) {
        return Err("path is outside the Library".to_owned());
    }
    std::process::Command::new("open")
        .arg("-R")
        .arg(target)
        .spawn()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub fn library_retry(
    folder: String,
    meetings: State<'_, crate::meeting::controller::Meetings>,
) -> Result<(), String> {
    let folder = Path::new(&folder)
        .canonicalize()
        .map_err(|error| error.to_string())?;
    if !crate::paths::documents()
        .canonicalize()
        .is_ok_and(|root| folder.starts_with(root))
    {
        return Err("path is outside the Library".to_owned());
    }
    meetings.retry(&folder)
}

/// Fixes one transcript line where the Library shows it, then teaches the
/// learner from the fix, as the Fix dialog did. Dictations are rewritten by
/// the history thread, which owns the day files; a finished meeting's
/// markdown has no other writer.
#[tauri::command]
pub async fn library_fix(
    id: String,
    start_ms: i64,
    original: String,
    edited: String,
    history: State<'_, History>,
    ledger: State<'_, Ledger>,
) -> Result<(), String> {
    let edited = edited.trim();
    if edited.is_empty() {
        return Err("Type the corrected text, or press Cancel.".to_owned());
    }
    if edited == original.trim() {
        return Ok(());
    }
    match id.split_once(':') {
        Some(("dictation", file)) => {
            if edited.lines().any(|line| line.starts_with("## ")) {
                return Err(
                    "Start no line with \"## \"; the history uses it to mark a dictation."
                        .to_owned(),
                );
            }
            history
                .replace(crate::history::Fix {
                    file: file.to_owned(),
                    start_ms,
                    original: original.clone(),
                    edited: edited.to_owned(),
                })
                .recv()
                .map_err(|_| "Unable to save. Quit and reopen see.computer, then try again.")??;
            ledger.fixed(start_ms, &original, edited);
            Ok(())
        }
        Some(("meeting", name)) if !name.contains(['/', '\\']) && name != ".." => {
            if edited.contains('\n') {
                return Err("Keep a meeting line on one line.".to_owned());
            }
            let folder = crate::paths::documents().join(name);
            let at = save_meeting_line(&folder, start_ms, &original, edited)?;
            changed();
            ledger.fixed(at, &original, edited);
            Ok(())
        }
        _ => Err("Only dictations and meetings can be fixed here.".to_owned()),
    }
}

fn save_meeting_line(
    folder: &Path,
    start_ms: i64,
    original: &str,
    edited: &str,
) -> Result<i64, String> {
    let failed = |error: std::io::Error| format!("Unable to save: {error}.");
    let _editing = folder::lock_transcript(folder).map_err(failed)?;
    let manifest = folder::read(folder).ok_or("That meeting is no longer in the Library.")?;
    if manifest.state != folder::State::Done {
        return Err("Wait until the meeting has finished transcribing.".to_owned());
    }
    let path = folder.join(folder::MARKDOWN);
    let before = std::fs::read_to_string(&path).map_err(failed)?;
    let after = fixed_meeting(&before, start_ms, original, edited)
        .ok_or("That line changed on disk, so the Library has been reloaded.")?;
    let staged = folder::stage(folder, after.as_bytes()).map_err(failed)?;
    if std::fs::read_to_string(&path).map_err(failed)? != before {
        return Err("The meeting changed while saving. Try again.".to_owned());
    }
    staged.persist(path).map_err(|error| failed(error.error))?;
    Ok(manifest.started_ms + start_ms)
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn local_ms(date: &str, time: &str) -> Option<i64> {
    let naive =
        NaiveDateTime::parse_from_str(&format!("{date} {time}"), "%Y-%m-%d %H:%M:%S").ok()?;
    Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|at| at.timestamp_millis())
}

#[derive(Default)]
struct Day {
    lines: Vec<Line>,
    own: Option<PathBuf>,
    waiting: Option<PathBuf>,
}

fn dictation_days(root: &Path, synced: &[crate::sync::RemoteDay]) -> Vec<Item> {
    let mut days = BTreeMap::<NaiveDate, Day>::new();
    let mut seen = crate::history::Seen::default();
    for (date, path) in crate::history::day_files(root) {
        let day = days.entry(date).or_default();
        day.own.get_or_insert_with(|| path.clone());
        match shadow::read(&path) {
            Text::Waiting => {
                day.waiting.get_or_insert(path);
            }
            Text::Current(text) | Text::Stale(text) => {
                let file = path.file_stem().and_then(|stem| stem.to_str());
                for entry in seen.fresh(&crate::history::day_entries(date, &text)) {
                    day.lines.push(dictation_line(entry, file));
                }
            }
            Text::Missing => {}
        }
    }
    for remote in synced {
        let day = days.entry(remote.date).or_default();
        for entry in seen.fresh(&remote.entries) {
            day.lines.push(dictation_line(entry, None));
        }
    }
    days.into_iter()
        .filter_map(|(date, day)| day_item(date, day))
        .collect()
}

fn dictation_line(entry: &crate::history::Entry, file: Option<&str>) -> Line {
    Line {
        start_ms: entry.start_ms,
        end_ms: None,
        speaker: None,
        text: entry.text.trim().to_owned(),
        mac: entry.mac.clone(),
        file: file.map(str::to_owned),
    }
}

fn day_item(date: NaiveDate, day: Day) -> Option<Item> {
    let Day {
        mut lines,
        own,
        waiting,
    } = day;
    let id = format!("dictation:{date}");
    if lines.is_empty() {
        let path = waiting?;
        return Some(in_cloud(
            id,
            "dictation",
            local_ms(&date.to_string(), "00:00:00")?,
            path.parent()?,
            Some(path_string(&path)),
        ));
    }
    lines.sort_by_key(|line| line.start_ms);
    let at = lines.first()?.start_ms;
    let paste = lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    Some(Item {
        id,
        kind: "dictation",
        state: "done",
        error: None,
        at,
        duration_ms: None,
        title: format!(
            "{} dictation{}",
            lines.len(),
            if lines.len() == 1 { "" } else { "s" }
        ),
        source: None,
        lines,
        media: Vec::new(),
        paste,
        files: Files {
            folder: own
                .as_deref()
                .and_then(Path::parent)
                .map_or_else(String::new, path_string),
            markdown: own.as_deref().map(path_string),
        },
        share: None,
    })
}

/// `[mm:ss] You: text` as its start, speaker, and where the text begins.
fn meeting_line(line: &str) -> Option<(i64, &'static str, usize)> {
    let (clock, rest) = line.strip_prefix('[')?.split_once("] ")?;
    let parts = clock
        .split(':')
        .map(str::parse::<i64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let seconds = match parts.as_slice() {
        [minutes, seconds] => minutes * 60 + seconds,
        [hours, minutes, seconds] => hours * 3600 + minutes * 60 + seconds,
        _ => return None,
    };
    let (speaker, _) = rest.split_once(": ")?;
    let speaker = match speaker {
        "You" => "you",
        "Them" => "them",
        _ => return None,
    };
    Some((seconds * 1000, speaker, clock.len() + 3 + speaker.len() + 2))
}

fn meeting_lines(markdown: &str) -> Vec<Line> {
    markdown
        .lines()
        .filter_map(|line| {
            let (start_ms, speaker, text) = meeting_line(line)?;
            Some(Line {
                start_ms,
                end_ms: None,
                speaker: Some(speaker),
                mac: None,
                file: None,
                text: line[text..].trim().to_owned(),
            })
        })
        .collect()
}

/// The markdown with one line's words replaced, or `None` when no line at
/// that time still reads as `original`. Every other byte is kept.
fn fixed_meeting(markdown: &str, start_ms: i64, original: &str, edited: &str) -> Option<String> {
    let mut out = String::with_capacity(markdown.len() + edited.len());
    let mut done = false;
    for chunk in markdown.split_inclusive('\n') {
        let body = chunk.trim_end_matches(['\n', '\r']);
        match meeting_line(body) {
            Some((at, _, text))
                if !done && at == start_ms && body[text..].trim() == original.trim() =>
            {
                out.push_str(&body[..text]);
                out.push_str(edited.trim());
                out.push_str(&chunk[body.len()..]);
                done = true;
            }
            _ => out.push_str(chunk),
        }
    }
    done.then_some(out)
}

fn meeting(path: &Path) -> Option<Item> {
    let name = path.file_name()?.to_str()?;
    let manifest = shadow::read(&path.join(folder::MANIFEST));
    let text = shadow::read(&path.join(folder::MARKDOWN));
    if matches!(manifest, Text::Waiting) || matches!(text, Text::Waiting) {
        let started =
            NaiveDateTime::parse_from_str(name.strip_prefix("meeting-")?, "%Y-%m-%d-%H-%M-%S")
                .ok()?;
        let at = Local
            .from_local_datetime(&started)
            .single()?
            .timestamp_millis();
        return Some(in_cloud(
            format!("meeting:{name}"),
            "meeting",
            at,
            path,
            None,
        ));
    }
    let manifest: folder::Manifest = serde_json::from_str(&manifest.text()?).ok()?;
    let markdown = path.join(folder::MARKDOWN);
    let present = markdown.is_file();
    let paste = text.text().unwrap_or_default();
    let media = [(folder::YOU, "you"), (folder::THEM, "them")]
        .into_iter()
        .filter_map(|(name, speaker)| {
            let file = path.join(name);
            file.is_file().then(|| Media {
                kind: "audio",
                at_ms: 0,
                duration_ms: None,
                speaker: Some(speaker),
                path: path_string(&file),
                poster: None,
                cloud: evicted(&file),
            })
        })
        .collect();
    Some(Item {
        id: format!("meeting:{}", path.file_name()?.to_string_lossy()),
        kind: "meeting",
        state: match manifest.state {
            folder::State::Done => "done",
            folder::State::Recording => "recording",
            folder::State::Transcribing => "transcribing",
            folder::State::Failed => "failed",
        },
        error: manifest.error.clone(),
        at: manifest.started_ms,
        duration_ms: manifest.duration_ms(),
        title: folder::title_from_text(&paste, &manifest),
        source: manifest.app,
        lines: meeting_lines(&paste),
        media,
        paste,
        files: Files {
            folder: path_string(path),
            markdown: present.then(|| path_string(&markdown)),
        },
        share: None,
    })
}

fn take(path: &Path) -> Option<Item> {
    let markdown = [path.join("take.md"), path.join("clip.md")]
        .into_iter()
        .find(|file| file.is_file());
    let transcript = shadow::read(&path.join("transcript.json"));
    if matches!(transcript, Text::Waiting) {
        let name = path.file_name()?.to_str()?;
        let at = name
            .get(..10)
            .zip(name.get(11..))
            .and_then(|(date, clock)| local_ms(date, &clock.replace('-', ":")))?;
        let markdown = markdown.as_ref().map(|file| path_string(file));
        return Some(in_cloud(format!("take:{name}"), "take", at, path, markdown));
    }
    let transcript = transcript
        .text()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .unwrap_or_default();
    if markdown.is_none() && transcript.is_null() {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    let at = name
        .get(..10)
        .zip(name.get(11..))
        .and_then(|(date, clock)| local_ms(date, &clock.replace('-', ":")))
        .or_else(|| {
            std::fs::metadata(path)
                .ok()?
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|duration| duration.as_millis() as i64)
        })?;
    let full_text = transcript
        .get("fullText")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let lines = transcript
        .get("segments")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|segment| {
            Some(Line {
                start_ms: segment.get("startMs")?.as_i64()?,
                end_ms: segment.get("endMs").and_then(serde_json::Value::as_i64),
                speaker: None,
                mac: None,
                file: None,
                text: segment.get("text")?.as_str()?.to_owned(),
            })
        })
        .collect();
    let mut media = Vec::new();
    for capture in transcript
        .get("captures")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        match capture.get("type").and_then(serde_json::Value::as_str) {
            Some("shot") => {
                if let (Some(file), Some(at_ms)) = (
                    capture.get("file").and_then(serde_json::Value::as_str),
                    capture.get("atMs").and_then(serde_json::Value::as_i64),
                ) {
                    media.push(Media {
                        kind: "shot",
                        at_ms,
                        duration_ms: None,
                        speaker: None,
                        path: path_string(&path.join(file)),
                        poster: None,
                        cloud: evicted(&path.join(file)),
                    });
                }
            }
            Some("clip") => {
                if let (Some(file), Some(at_ms)) = (
                    capture.get("video").and_then(serde_json::Value::as_str),
                    capture.get("startMs").and_then(serde_json::Value::as_i64),
                ) {
                    let poster = capture
                        .get("frames")
                        .and_then(serde_json::Value::as_array)
                        .and_then(|frames| frames.first())
                        .and_then(|frame| frame.get("file"))
                        .and_then(serde_json::Value::as_str)
                        .map(|file| path_string(&path.join(file)));
                    media.push(Media {
                        kind: "clip",
                        at_ms,
                        duration_ms: capture
                            .get("durationMs")
                            .and_then(serde_json::Value::as_u64),
                        speaker: None,
                        path: path_string(&path.join(file)),
                        cloud: evicted(&path.join(file))
                            || poster.as_ref().is_some_and(|file| evicted(Path::new(file))),
                        poster,
                    });
                }
                for frame in capture
                    .get("frames")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let (Some(file), Some(at_ms)) = (
                        frame.get("file").and_then(serde_json::Value::as_str),
                        frame.get("atMs").and_then(serde_json::Value::as_i64),
                    ) {
                        media.push(Media {
                            kind: "frame",
                            at_ms,
                            duration_ms: None,
                            speaker: None,
                            path: path_string(&path.join(file)),
                            poster: None,
                            cloud: evicted(&path.join(file)),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    media.sort_by_key(|entry| entry.at_ms);
    let markdown_path = markdown.as_ref().map(|path| path_string(path));
    let share = match shadow::read(&path.join("share.json")) {
        Text::Current(text) => crate::sharing::eligible_url(&text).map(|url| Share { url }),
        Text::Stale(_) | Text::Waiting | Text::Missing => None,
    };
    let title = full_text
        .split_whitespace()
        .take(7)
        .collect::<Vec<_>>()
        .join(" ");
    let fallback = path_string(path);
    Some(Item {
        id: format!("take:{name}"),
        kind: "take",
        state: "done",
        error: None,
        at,
        duration_ms: transcript
            .get("durationMs")
            .and_then(serde_json::Value::as_u64),
        title: if title.is_empty() {
            "Screen take".to_owned()
        } else {
            title
        },
        source: None,
        lines,
        media,
        paste: format!(
            "{full_text}\n\n{}",
            markdown_path.as_deref().unwrap_or(&fallback)
        ),
        files: Files {
            folder: path_string(path),
            markdown: markdown_path,
        },
        share,
    })
}

fn bare_movie(path: &Path) -> Option<Item> {
    let name = path.file_name()?.to_str()?;
    let at = std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis() as i64;
    let paste = url::Url::from_file_path(path).ok()?.to_string();
    Some(Item {
        id: format!("take:{name}"),
        kind: "take",
        state: "done",
        error: None,
        at,
        duration_ms: None,
        title: "Screen take".to_owned(),
        source: None,
        lines: Vec::new(),
        media: vec![Media {
            kind: "clip",
            at_ms: 0,
            duration_ms: None,
            speaker: None,
            path: path_string(path),
            poster: None,
            cloud: evicted(path),
        }],
        paste,
        files: Files {
            folder: path_string(path.parent()?),
            markdown: None,
        },
        share: None,
    })
}

fn changes(
    history_root: &Path,
    synced: &[crate::sync::RemoteDay],
    documents: &Path,
    known: &BTreeMap<String, String>,
) -> Changes {
    let mut result = Changes {
        versions: BTreeMap::new(),
        changed: Vec::new(),
    };
    for item in dictation_days(history_root, synced) {
        let stamp = version(&item);
        result.versions.insert(item.id.clone(), stamp.clone());
        if known.get(&item.id) != Some(&stamp) {
            result.changed.push(item);
        }
    }
    for path in std::fs::read_dir(documents)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
    {
        let item = if path.is_dir() {
            meeting(&path).or_else(|| take(&path))
        } else if path.extension().is_some_and(|extension| extension == "mov")
            && !path.with_extension("").is_dir()
        {
            bare_movie(&path)
        } else {
            None
        };
        if let Some(item) = item {
            let stamp = version(&item);
            result.versions.insert(item.id.clone(), stamp.clone());
            if known.get(&item.id) != Some(&stamp) {
                result.changed.push(item);
            }
        }
    }
    result
        .changed
        .sort_by_key(|item| std::cmp::Reverse(item.at));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictation_day_has_first_epoch_and_paste() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("2026-10-07.md");
        std::fs::write(&path, "## 09:00:00\n\nFirst.\n\n## 10:00:00\n\nSecond.\n\n").unwrap();
        let item = dictation_days(root, &[]).pop().unwrap();
        assert_eq!(item.id, "dictation:2026-10-07");
        assert_eq!(item.title, "2 dictations");
        assert_eq!(item.at, local_ms("2026-10-07", "09:00:00").unwrap());
        assert_eq!(
            item.lines[1].start_ms,
            local_ms("2026-10-07", "10:00:00").unwrap()
        );
        assert_eq!(item.paste, "First.\n\nSecond.");
    }

    #[test]
    fn conflict_copy_merges_into_its_date_and_keeps_its_edit_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("2026-10-13 2.md");
        std::fs::write(&path, "## 10:00:00\n\nSecond\n\n").unwrap();
        let item = dictation_days(root, &[]).pop().unwrap();
        let canonical = root.join("2026-10-13.md");
        std::fs::write(&canonical, "## 09:00:00\n\nFirst\n\n").unwrap();
        let merged = dictation_days(root, &[]);
        assert_eq!(item.id, "dictation:2026-10-13");
        assert_eq!(item.files.markdown.as_deref(), path.to_str());
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].paste, "First\n\nSecond");
        assert_eq!(merged[0].lines[1].file.as_deref(), Some("2026-10-13 2"));
        assert_eq!(merged[0].files.markdown.as_deref(), canonical.to_str());
    }

    #[test]
    fn synced_dictations_are_read_only_and_local_lines_win() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let date = "2026-10-13".parse().unwrap();
        std::fs::write(
            root.join("2026-10-13.md"),
            "## 09:00:00 +00:00\n\nLocal\n\n",
        )
        .unwrap();
        let mut entries = crate::history::day_entries(
            date,
            "## 09:00:00 +00:00\n\nDuplicate\n\n## 10:00:00 +00:00\n\nRemote\n\n",
        );
        for entry in &mut entries {
            entry.mac = Some("MacBook Pro".to_owned());
        }
        let synced = [crate::sync::RemoteDay { date, entries }];
        let mut items = dictation_days(root, &synced);
        assert_eq!(items.len(), 1);
        let item = items.pop().unwrap();
        assert_eq!(item.paste, "Local\n\nRemote");
        assert_eq!(item.lines[0].file.as_deref(), Some("2026-10-13"));
        assert_eq!(item.lines[1].mac.as_deref(), Some("MacBook Pro"));
        assert_eq!(item.lines[1].file, None);
        assert_eq!(
            dictation_days(&root.join("missing"), &synced)[0]
                .files
                .markdown,
            None
        );
    }

    #[test]
    fn a_waiting_local_day_shows_cloud_until_any_lines_are_readable() {
        let date = "2026-10-13".parse().unwrap();
        let path = PathBuf::from("/tmp/2026-10-13.md");
        let cloud = day_item(
            date,
            Day {
                own: Some(path.clone()),
                waiting: Some(path.clone()),
                lines: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(cloud.state, "cloud");
        let entries = crate::history::day_entries(date, "## 09:00:00 +00:00\n\nRemote\n\n");
        let ready = day_item(
            date,
            Day {
                own: Some(path.clone()),
                waiting: Some(path.clone()),
                lines: entries
                    .iter()
                    .map(|entry| dictation_line(entry, None))
                    .collect(),
            },
        )
        .unwrap();
        assert_eq!(ready.state, "done");
        assert_eq!(ready.files.markdown.as_deref(), path.to_str());
    }

    #[test]
    fn refresh_transfers_only_changed_days_and_drops_deleted_ids() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let doc = root.join("documents");
        let day = root.join("2026-10-25.md");
        std::fs::write(&day, "## 02:15:00 +02:00\n\nfirst\n\n").unwrap();
        let first = changes(root, &[], &doc, &BTreeMap::new());
        assert_eq!(first.changed[0].paste, "first");
        assert!(changes(root, &[], &doc, &first.versions).changed.is_empty());
        std::fs::write(&day, "## 02:15:00 +01:00\n\nsecond\n\n").unwrap();
        let next = changes(root, &[], &doc, &first.versions);
        assert_eq!(next.changed[0].paste, "second");
        std::fs::remove_file(&day).unwrap();
        let removed = changes(root, &[], &doc, &next.versions);
        assert!(removed.versions.is_empty() && removed.changed.is_empty());
    }

    #[test]
    fn meeting_lines_parse_minutes_and_hours() {
        let lines = meeting_lines("[01:23] You: Hello.\n[1:02:03] Them: Hi.\n");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].start_ms, 83_000);
        assert_eq!(lines[0].speaker, Some("you"));
        assert_eq!(lines[1].start_ms, 3_723_000);
        assert_eq!(lines[1].speaker, Some("them"));
        assert_eq!(lines[1].text, "Hi.");
    }

    #[test]
    fn a_meeting_fix_changes_only_its_line() {
        let markdown = "# Zoom meeting\n\nOct 7.\n\n[00:05] You: we use superbase\n\n[00:05] Them: we use superbase\n";
        assert_eq!(
            fixed_meeting(markdown, 5_000, "we use superbase", "we use Supabase").as_deref(),
            Some("# Zoom meeting\n\nOct 7.\n\n[00:05] You: we use Supabase\n\n[00:05] Them: we use superbase\n")
        );
        assert_eq!(
            fixed_meeting(markdown, 6_000, "we use superbase", "x"),
            None,
            "a line that is no longer there is not rewritten"
        );
    }

    #[test]
    fn simultaneous_library_edits_keep_both_lines() {
        let root = tempfile::tempdir().unwrap();
        let meeting = folder::create(root.path(), None, 0).unwrap();
        let mut manifest = folder::read(&meeting).unwrap();
        manifest.state = folder::State::Done;
        folder::write(&meeting, &manifest).unwrap();
        let path = meeting.join(folder::MARKDOWN);
        std::fs::write(&path, "[00:01] You: One.\n[00:02] Them: Two.\n").unwrap();
        let gate = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for (at, original, edited) in [(1000, "One.", "First."), (2000, "Two.", "Second.")] {
                let (meeting, gate) = (&meeting, &gate);
                scope.spawn(move || {
                    gate.wait();
                    assert_eq!(save_meeting_line(meeting, at, original, edited), Ok(at));
                });
            }
        });
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "[00:01] You: First.\n[00:02] Them: Second.\n"
        );
    }

    #[test]
    fn take_uses_real_capture_schema_and_sorts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let history = root.join("history");
        let documents = root.join("documents");
        std::fs::create_dir_all(&history).unwrap();
        std::fs::create_dir_all(&documents).unwrap();
        std::fs::write(history.join("2026-10-06.md"), "## 09:00:00\n\nOld.\n\n").unwrap();
        let path = documents.join("2026-10-07-10-00-00");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("take.md"), "# Screen take").unwrap();
        std::fs::write(path.join("transcript.json"), r#"{"type":"see-computer.session","version":1,"durationMs":25000,"fullText":"Look at the button","segments":[{"startMs":1000,"endMs":2000,"text":"Look at the button"}],"captures":[{"type":"shot","atMs":3000,"file":"shots/001.png"},{"type":"clip","startMs":4000,"durationMs":5000,"video":"clips/001/clip.mov","frames":[{"atMs":4500,"file":"clips/001/frames/0004500.jpg"}]}]}"#).unwrap();
        let found = changes(&history, &[], &documents, &BTreeMap::new()).changed;
        assert_eq!(
            found
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["take:2026-10-07-10-00-00", "dictation:2026-10-06"]
        );
        assert_eq!(found[0].duration_ms, Some(25_000));
        assert_eq!(found[0].lines[0].end_ms, Some(2_000));
        assert_eq!(
            found[0]
                .media
                .iter()
                .map(|media| media.kind)
                .collect::<Vec<_>>(),
            vec!["shot", "clip", "frame"]
        );
        assert_eq!(
            found[0].media[1].poster.as_deref(),
            Some(path.join("clips/001/frames/0004500.jpg").to_str().unwrap())
        );
    }
}

#[tauri::command]
pub async fn library_words(history: State<'_, History>) -> Result<serde_json::Value, String> {
    let history = history.inner().clone();
    tauri::async_runtime::spawn_blocking(move || match history.refresh_words() {
        Some(tally) if history.enabled() => {
            serde_json::to_value(crate::tally::summary(&tally, Local::now().date_naive()))
                .map_err(|e| e.to_string())
        }
        _ => Ok(serde_json::json!({"history": false})),
    })
    .await
    .map_err(|e| e.to_string())?
}

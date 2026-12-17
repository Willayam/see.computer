//! What the timeline keeps on disk. Plain files, so any agent can read them
//! with `cat` and `grep`:
//!
//! ```text
//! <root>/README.md
//! <root>/2026-12-17/2205/events.jsonl
//! <root>/2026-12-17/2205/220512345-screen-1.mov
//! <root>/2026-12-17/2205/220514120-mic.m4a
//! ```
//!
//! A block is one folder of five minutes. `events.jsonl` only ever grows, one
//! event a line, in the order things finished rather than the order they began.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, Timelike};
use serde::{Deserialize, Serialize};

pub const EVENTS: &str = "events.jsonl";
pub const BLOCK_MINUTES: u32 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    /// The microphone: the user and the room.
    Mic,
    /// Everything the Mac plays.
    System,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::Mic => "mic",
            Source::System => "system",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// When it began. Files named in an event sit in the same block folder.
    pub at: DateTime<Local>,
    #[serde(flatten)]
    pub what: What,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum What {
    /// A stretch of sound. `text` is empty when no words were recognized.
    Heard {
        from: Source,
        until: DateTime<Local>,
        text: String,
        audio: String,
    },
    /// Text that appeared on a display. The first one in a block holds all the
    /// text on that display; the rest hold only lines that were not there before.
    Screen {
        display: u32,
        app: String,
        title: String,
        text: String,
    },
    /// A movie began. Its time zero is `at`. Frames exist only where the
    /// screen changed, so a frame stands until the next one.
    Video { display: u32, file: String },
    /// Words the user dictated into an app through see.computer.
    Dictated { text: String },
    /// Recording stopped or started, and why.
    Recording { on: bool, why: String },
}

/// The folder an event that began at `at` belongs in.
pub fn block(root: &Path, at: DateTime<Local>) -> PathBuf {
    let minute = at.minute() - at.minute() % BLOCK_MINUTES;
    root.join(at.format("%Y-%m-%d").to_string())
        .join(format!("{:02}{minute:02}", at.hour()))
}

/// The name of a media file that began at `at`, such as `220514120-mic.m4a`.
pub fn media_name(at: DateTime<Local>, what: &str, extension: &str) -> String {
    format!("{}-{what}.{extension}", at.format("%H%M%S%3f"))
}

/// Adds one line to the block's log. One write per line, so lines from two
/// threads never interleave.
pub fn append(root: &Path, event: &Event) -> io::Result<()> {
    append_in(&block(root, event.at), event)
}

/// The same for a block named by the caller, for media that already sits there.
pub fn append_in(dir: &Path, event: &Event) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut line = serde_json::to_vec(event).map_err(io::Error::other)?;
    line.push(b'\n');
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(EVENTS))?
        .write_all(&line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn events_read_back_from_the_block_they_began_in() {
        let root = tempfile::tempdir().unwrap();
        let at = Local.with_ymd_and_hms(2026, 12, 17, 22, 9, 59).unwrap();
        let event = Event {
            at,
            what: What::Heard {
                from: Source::Mic,
                until: at + chrono::Duration::seconds(4),
                text: "hello there".into(),
                audio: media_name(at, "mic", "m4a"),
            },
        };
        append(root.path(), &event).unwrap();
        append(root.path(), &event).unwrap();
        let text =
            std::fs::read_to_string(root.path().join("2026-12-17/2205/events.jsonl")).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains(r#""kind":"heard","from":"mic""#), "{text}");
        assert!(text.contains("220959000-mic.m4a"), "{text}");
        let read: Event = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(read, event);
    }
}

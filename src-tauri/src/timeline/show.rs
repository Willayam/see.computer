use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Local};

use super::prune::{is_block, is_day};
use super::store::{Event, Source, What, BLOCK_MINUTES, EVENTS};
use crate::clip::{self, SessionCapture, Shot, MAX_FRAMES};
use crate::engine::{Segment, Transcription};
use crate::meeting::transcript::is_echo;
use crate::text::Text;

pub struct Placed {
    pub dir: PathBuf,
    pub event: Event,
}

fn is_dir(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
}

fn events_in(dir: &Path) -> impl Iterator<Item = Placed> + '_ {
    let path = dir.join(EVENTS);
    let file = (is_dir(dir)
        && dir.parent().is_some_and(is_dir)
        && path.symlink_metadata().is_ok_and(|meta| meta.is_file()))
    .then(|| File::open(path).ok())
    .flatten();
    file.into_iter()
        .flat_map(|file| BufReader::new(file).split(b'\n').map_while(Result::ok))
        .filter_map(|line| serde_json::from_slice(&line).ok())
        .map(|event| Placed {
            dir: dir.to_owned(),
            event,
        })
}

pub fn read(root: &Path, from: DateTime<Local>, to: DateTime<Local>) -> Vec<Placed> {
    if from > to {
        return Vec::new();
    }
    let Ok(root) = std::path::absolute(root) else {
        return Vec::new();
    };
    // Folders carry the local time they were written in. After a flight the
    // same moment has another name, up to a day away.
    let day =
        |at: DateTime<Local>, shift| (at + Duration::days(shift)).format("%Y-%m-%d").to_string();
    let (first, last) = (day(from, -1), day(to, 1));
    let near = |name: &str| is_day(name) && *first <= *name && *name <= *last;
    let mut events: Vec<_> = dirs(&root, near)
        .iter()
        .flat_map(|day| dirs(day, is_block))
        .flat_map(|dir| events_in(&dir).collect::<Vec<_>>())
        .filter(|placed| {
            let Event { at, what } = &placed.event;
            *at <= to
                && match what {
                    What::Heard { until, .. } => *until >= from,
                    _ => *at >= from,
                }
        })
        .collect();
    events.sort_by_key(|placed| placed.event.at);
    events
}

fn segment(at: DateTime<Local>, until: DateTime<Local>, text: String) -> Segment {
    Segment {
        start_ms: at.timestamp_millis() as u64,
        end_ms: until.timestamp_millis() as u64,
        text,
    }
}

fn audible(events: &[Placed]) -> impl Iterator<Item = &Placed> {
    let system: Vec<_> = events
        .iter()
        .filter_map(|placed| match &placed.event.what {
            What::Heard {
                from: Source::System,
                until,
                text,
                ..
            } if !text.trim().is_empty() => Some(segment(placed.event.at, *until, text.clone())),
            _ => None,
        })
        .collect();
    events
        .iter()
        .filter(move |placed| match &placed.event.what {
            What::Heard {
                from, until, text, ..
            } => {
                !text.trim().is_empty()
                    && (*from == Source::System
                        || !is_echo(&segment(placed.event.at, *until, text.clone()), &system))
            }
            _ => true,
        })
}

fn speaker(from: Source) -> &'static str {
    match from {
        Source::Mic => "Microphone",
        Source::System => "Computer",
    }
}

pub fn render(events: &[Placed], from: DateTime<Local>, to: DateTime<Local>) -> String {
    let mut out = format!(
        "# Timeline from {} to {}\n\nSee the screens at a moment with `{} frame 'YYYY-MM-DD HH:MM:SS'`.\n",
        from.format("%Y-%m-%d %H:%M:%S"),
        to.format("%Y-%m-%d %H:%M:%S"),
        super::command(),
    );
    let mut day = None;
    let mut ordered: Vec<_> = audible(events).collect();
    ordered.sort_by_key(|placed| placed.event.at);
    for placed in ordered {
        let Event { at, what } = &placed.event;
        let line = match what {
            What::Heard {
                from, text, audio, ..
            } => {
                let audio = placed.dir.join(audio);
                let audio = std::path::absolute(&audio).unwrap_or(audio);
                format!(
                    "{}: {} (`{}`)",
                    speaker(*from),
                    text.split_whitespace().collect::<Vec<_>>().join(" "),
                    audio.display()
                )
            }
            What::Screen { app, title, .. } => [app.as_str(), title.as_str()]
                .into_iter()
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>()
                .join(", "),
            What::Dictated { text } => format!("Dictated: {text}"),
            What::Recording { on, why } => {
                let state = if *on { "started" } else { "stopped" };
                format!("Recording {state}: {why}")
            }
            What::Video { .. } => continue,
        };
        if day != Some(at.date_naive()) {
            day = Some(at.date_naive());
            let _ = writeln!(out, "\n{}\n", at.format("%Y-%m-%d"));
        }
        let _ = writeln!(out, "- {} {line}", at.format("%H:%M:%S"));
        if let What::Screen { text, .. } = what {
            for line in text.lines() {
                let _ = writeln!(out, "  {line}");
            }
        }
    }
    out
}

fn dirs(path: &Path, valid: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut dirs: Vec<_> = fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_type().is_ok_and(|kind| kind.is_dir())
                && entry.file_name().to_str().is_some_and(&valid)
        })
        .map(|entry| entry.path())
        .collect();
    dirs.sort_unstable_by(|a, b| b.cmp(a));
    dirs
}

pub fn find(root: &Path, words: &str, limit: usize) -> Vec<Placed> {
    let words: Vec<_> = words.split_whitespace().map(str::to_lowercase).collect();
    let Ok(root) = std::path::absolute(root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    if words.is_empty() || limit == 0 || !is_dir(&root) {
        return found;
    }
    for day in dirs(&root, is_day) {
        let mut matches: Vec<_> = dirs(&day, is_block)
            .iter()
            .flat_map(|dir| events_in(dir))
            .filter(|placed| {
                let haystack = match &placed.event.what {
                    What::Screen {
                        app, title, text, ..
                    } => format!("{app}\n{title}\n{text}"),
                    What::Heard { text, .. } | What::Dictated { text } => text.clone(),
                    _ => return false,
                }
                .to_lowercase();
                words.iter().all(|word| haystack.contains(word))
            })
            .collect();
        matches.sort_by_key(|placed| std::cmp::Reverse(placed.event.at));
        found.extend(matches.into_iter().take(limit - found.len()));
        if found.len() == limit {
            break;
        }
    }
    found
}

/// Every movie that can hold a frame from between `from` and `to`.
fn movies(root: &Path, from: DateTime<Local>, to: DateTime<Local>) -> Vec<Placed> {
    let mut events = read(
        root,
        from - Duration::minutes(2 * i64::from(BLOCK_MINUTES)),
        to,
    );
    events.retain(|placed| matches!(placed.event.what, What::Video { .. }));
    events
}

fn frames(
    movies: &[Placed],
    at: DateTime<Local>,
    display: Option<u32>,
    out_dir: &Path,
    limit: usize,
) -> Vec<PathBuf> {
    let Ok(out_dir) = std::path::absolute(out_dir) else {
        return Vec::new();
    };
    if fs::create_dir_all(&out_dir).is_err() {
        return Vec::new();
    }
    let mut videos = BTreeMap::new();
    // Oldest first, so the last movie to begin on a display is the one kept.
    for placed in movies {
        let Event {
            at: began,
            what: What::Video { display: id, file },
        } = &placed.event
        else {
            continue;
        };
        let name = Path::new(file);
        if *began > at
            || display.is_some_and(|display| *id != display)
            || name.file_name().is_none_or(|part| part != name.as_os_str())
        {
            continue;
        }
        videos.insert(*id, (*began, placed.dir.join(name)));
    }
    videos
        .into_iter()
        .filter_map(|(id, (began, movie))| {
            if !movie.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
                return None;
            }
            let output = tempfile::Builder::new()
                .prefix(&format!("see-frame-{}-{id}-", at.format("%Y%m%d-%H%M%S")))
                .suffix(".jpg")
                .tempfile_in(&out_dir)
                .ok()?;
            let offset = (at - began).num_nanoseconds()?;
            if clip::extract_frame_at_or_before(&movie, offset, output.path()) {
                output.keep().ok().map(|(_, path)| path)
            } else {
                None
            }
        })
        .take(limit)
        .collect()
}

pub fn frame(
    root: &Path,
    at: DateTime<Local>,
    display: Option<u32>,
    out_dir: &Path,
) -> Vec<PathBuf> {
    frames(&movies(root, at, at), at, display, out_dir, usize::MAX)
}

pub fn take(
    root: &Path,
    from: DateTime<Local>,
    to: DateTime<Local>,
    dir: &Path,
) -> Result<clip::Packaged, clip::PackageError> {
    let events = read(root, from, to);
    let position =
        |at: DateTime<Local>| (at - from).max(Duration::zero()).num_milliseconds() as u64;
    let segments: Vec<_> = audible(&events)
        .filter_map(|placed| match &placed.event.what {
            What::Heard {
                from, until, text, ..
            } => Some(Segment {
                start_ms: position(placed.event.at),
                end_ms: position((*until).min(to).max(placed.event.at)),
                text: format!("{}: {}", speaker(*from), text.trim()),
            }),
            _ => None,
        })
        .collect();
    let text = segments
        .iter()
        .map(|segment| segment.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let transcription = Transcription {
        text: (!text.is_empty()).then(|| Text::literal(text)),
        segments,
        audio: None,
    };

    let changes: Vec<_> = events
        .iter()
        .filter_map(|placed| match placed.event.what {
            What::Screen { display, .. } if placed.event.at > from => {
                Some((placed.event.at, Some(display)))
            }
            _ => None,
        })
        .collect();
    let count = changes.len().min(MAX_FRAMES - 1);
    let moments = std::iter::once((from, None))
        .chain((1..=count).map(|i| changes[i * changes.len() / count - 1]));
    let scratch = tempfile::tempdir()?;
    let movies = movies(root, from, to);
    let captures: Vec<_> = moments
        .flat_map(|(at, display)| {
            frames(&movies, at, display, scratch.path(), 1)
                .into_iter()
                .map(move |path| {
                    SessionCapture::Shot(Shot {
                        at_ms: position(at),
                        path,
                    })
                })
        })
        .collect();
    clip::package_session(dir, position(to), &transcription, &captures)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::store::{append, append_in, block};
    use chrono::TimeZone;
    use std::io::Write as _;

    fn at(day: u32, hour: u32, min: u32, sec: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 12, day, hour, min, sec)
            .unwrap()
    }

    fn dictated(at: DateTime<Local>, text: &str) -> Event {
        Event {
            at,
            what: What::Dictated { text: text.into() },
        }
    }

    fn heard(at: DateTime<Local>, from: Source, seconds: i64, text: &str) -> Event {
        Event {
            at,
            what: What::Heard {
                from,
                until: at + Duration::seconds(seconds),
                text: text.into(),
                audio: format!("{}.m4a", from.name()),
            },
        }
    }

    #[test]
    fn reads_overlapping_events_across_blocks_and_midnight_despite_bad_lines() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let earlier = at(16, 23, 59, 45);
        let from = at(17, 0, 0, 10);
        let to = at(17, 0, 5, 5);
        let crossing = heard(earlier, Source::Mic, 25, "Crosses midnight");
        let later = dictated(at(17, 0, 0, 15), "Later");
        let last = dictated(to, "Last");
        for event in [
            &later,
            &crossing,
            &last,
            &dictated(earlier, "Too early"),
            &heard(earlier, Source::Mic, 24, "Finished too early"),
            &dictated(to + Duration::seconds(1), "Too late"),
        ] {
            append(root, event).unwrap();
        }
        let mut log = fs::OpenOptions::new()
            .append(true)
            .open(block(root, to).join(EVENTS))
            .unwrap();
        writeln!(
            log,
            r#"{{"at":"{}","kind":"unrecognized"}}"#,
            to.to_rfc3339()
        )
        .unwrap();
        write!(log, "{{\"at\":").unwrap();
        assert_eq!(
            read(root, from, to)
                .into_iter()
                .map(|placed| placed.event)
                .collect::<Vec<_>>(),
            [crossing, later, last]
        );
    }

    #[test]
    fn a_moment_recorded_in_another_time_zone_is_still_found() {
        let root = tempfile::tempdir().unwrap();
        let now = at(17, 4, 0, 10);
        let abroad = root.path().join("2026-12-16/2200");
        append_in(&abroad, &dictated(now, "Before the flight")).unwrap();
        let found = read(root.path(), now - Duration::minutes(5), now);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].dir, abroad);
    }

    #[test]
    fn render_and_take_drop_speaker_echo() {
        let root = tempfile::tempdir().unwrap();
        let from = at(17, 0, 0, 0);
        let to = from + Duration::seconds(20);
        for event in [
            heard(from, Source::System, 2, "Hello there friend."),
            heard(from, Source::Mic, 2, "hello there friend"),
            heard(
                from + Duration::seconds(8),
                Source::Mic,
                2,
                "hello there friend",
            ),
            heard(from + Duration::seconds(10), Source::Mic, 1, ""),
        ] {
            append(root.path(), &event).unwrap();
        }
        let rendered = render(&read(root.path(), from, to), from, to);
        assert!(rendered.contains("00:00:00 Computer: Hello there friend."));
        assert!(rendered.contains("00:00:08 Microphone: hello there friend"));
        assert!(rendered.contains(&format!(
            "{}/2026-12-17/0000/mic.m4a",
            root.path().display()
        )));
        assert_eq!(rendered.matches("Microphone:").count(), 1);
        let dir = root.path().join("take");
        let packaged = take(root.path(), from, to, &dir).unwrap();
        assert!(packaged
            .paste
            .contains("Computer: Hello there friend.\nMicrophone: hello there friend"));
        let session: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("transcript.json")).unwrap()).unwrap();
        assert_eq!(session["segments"][1]["startMs"], 8000);
    }

    #[test]
    fn finds_all_words_across_fields_and_orders_by_start_time() {
        let root = tempfile::tempdir().unwrap();
        let screen = Event {
            at: at(17, 0, 1, 0),
            what: What::Screen {
                display: 1,
                app: "Notes".into(),
                title: "Budget".into(),
                text: String::new(),
            },
        };
        let latest = dictated(at(17, 0, 2, 0), "Budget notes");
        for event in [
            &latest,
            &screen,
            &dictated(at(17, 1, 0, 0), "Notes only"),
            &dictated(at(16, 23, 59, 0), "Yesterday's notes on the budget"),
        ] {
            append(root.path(), event).unwrap();
        }
        let found = find(root.path(), "notes BUDGET", 2);
        assert_eq!(
            found
                .into_iter()
                .map(|placed| placed.event)
                .collect::<Vec<_>>(),
            [latest, screen]
        );
    }

    #[test]
    fn sparse_frames_hold_until_the_next_sample_and_past_the_end() {
        let ffmpeg = Path::new("/opt/homebrew/bin/ffmpeg");
        if !ffmpeg.is_file() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let from = at(17, 0, 4, 58);
        let dir = block(root.path(), from);
        let out = root.path().join("frames");
        fs::create_dir_all(&dir).unwrap();
        let movie = dir.join("sparse.mov");
        let generated = std::process::Command::new(ffmpeg)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=64x64:r=10:d=2",
                "-vf",
                "select=eq(n\\,0)+eq(n\\,5)+eq(n\\,13)",
                "-fps_mode",
                "vfr",
                "-c:v",
                "libx264",
            ])
            .arg(&movie)
            .status()
            .unwrap();
        assert!(generated.success());
        append(
            root.path(),
            &Event {
                at: from,
                what: What::Video {
                    display: 3,
                    file: "sparse.mov".into(),
                },
            },
        )
        .unwrap();
        let capture = |ms| {
            let at = from + Duration::milliseconds(ms);
            let frames = frame(root.path(), at, Some(3), &out);
            assert_eq!(frames.len(), 1, "at {ms} ms");
            fs::read(&frames[0]).unwrap()
        };
        assert_eq!(capture(0), capture(499));
        assert_ne!(capture(0), capture(500));
        assert_eq!(capture(500), capture(1299));
        assert_ne!(capture(500), capture(1300));
        assert_eq!(capture(1300), capture(3000));
        assert!(frame(root.path(), from, Some(4), &out).is_empty());
        let restart = from + Duration::seconds(2);
        let next = block(root.path(), restart);
        fs::create_dir_all(&next).unwrap();
        fs::hard_link(&movie, next.join("next.mov")).unwrap();
        for (began, display, file) in [(restart, 3, "next.mov"), (from, 4, "sparse.mov")] {
            append(
                root.path(),
                &Event {
                    at: began,
                    what: What::Video {
                        display,
                        file: file.into(),
                    },
                },
            )
            .unwrap();
        }
        let frames = frame(root.path(), restart, None, &out);
        assert_eq!(frames.len(), 2);
        assert_eq!(fs::read(&frames[0]).unwrap(), capture(0));
        assert_eq!(fs::read(&frames[1]).unwrap(), capture(1300));
    }
}

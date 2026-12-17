//! The five most recent dictations and takes, merged by time.

use chrono::{DateTime, Local, TimeZone};
use std::path::{Path, PathBuf};

use crate::history::{Entry, History};
use crate::meeting::folder;

/// Every recent names its kind, so the glyphs line up as one column.
const DICTATION: &str = "waveform";
const CLIP: &str = "video.fill";
const MEETING: &str = "person.2.fill";

#[derive(Clone)]
pub(crate) struct Meeting {
    pub folder: PathBuf,
    pub manifest: folder::Manifest,
}

pub(crate) enum Pick {
    Copy(String),
    Library(String),
}

#[derive(Clone)]
pub(crate) enum Payload {
    Transcript(String),
    /// A recording that was packaged into a clip folder: the row reads as the
    /// narration and copies the paragraph the recording pasted.
    Clip(crate::clip::Summary),
    /// A recording with no clip folder beside it — packaging failed, or the
    /// movie predates the folder. The plain `file://` link is all there is.
    Recording(PathBuf),
    Meeting(Meeting),
}

impl Payload {
    pub fn pick(self) -> Pick {
        match self {
            Payload::Transcript(text) => Pick::Copy(text),
            Payload::Clip(summary) => Pick::Copy(summary.paste()),
            Payload::Recording(path) => Pick::Copy(file_link(&path)),
            Payload::Meeting(meeting) => Pick::Library(format!(
                "meeting:{}",
                meeting
                    .folder
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
            )),
        }
    }
}

fn file_link(path: &Path) -> String {
    let plain = path.to_string_lossy().into_owned();
    if path.is_absolute() {
        url::Url::from_file_path(path)
            .map(|url| url.to_string())
            .unwrap_or(plain)
    } else {
        plain
    }
}

pub struct Recent {
    at: DateTime<Local>,
    /// The other Mac it was spoken on, when it was not this one.
    mac: Option<String>,
    pub payload: Payload,
}

impl Recent {
    /// What a recent reads as: the words when there are any, and the glyph for
    /// what it is.
    pub fn row(&self) -> (String, &'static str) {
        match &self.payload {
            Payload::Transcript(text) => (transcript_label(text), DICTATION),
            Payload::Clip(summary) => (
                summary
                    .text
                    .as_deref()
                    .map_or_else(|| "Recording".to_owned(), transcript_label),
                CLIP,
            ),
            Payload::Recording(_) => ("Recording".to_owned(), CLIP),
            Payload::Meeting(meeting) => {
                (meeting_label(&meeting.folder, &meeting.manifest), MEETING)
            }
        }
    }

    /// The words a click copies, when that is what a click does.
    pub fn words(&self) -> Option<&str> {
        match &self.payload {
            Payload::Transcript(text) => Some(text),
            Payload::Clip(summary) => summary.text.as_deref(),
            Payload::Recording(_) | Payload::Meeting(_) => None,
        }
    }

    /// When it happened, short enough for the edge of a row.
    pub fn time(&self, now: DateTime<Local>) -> String {
        match (now.date_naive() - self.at.date_naive()).num_days() {
            ..=0 => self.at.format("%H:%M").to_string(),
            1 => "Yesterday".to_owned(),
            _ => self.at.format("%b %-d").to_string(),
        }
    }

    /// When it happened, and on which Mac, as the newest one says it.
    pub fn age(&self, now: DateTime<Local>) -> String {
        let age = match (now - self.at).num_minutes() {
            ..=0 => "Just now".to_owned(),
            minutes @ 1..=59 => format!("{minutes} min ago"),
            _ => match (now.date_naive() - self.at.date_naive()).num_days() {
                ..=0 => self.at.format("%H:%M").to_string(),
                _ => format!("{}, {}", self.time(now), self.at.format("%H:%M")),
            },
        };
        match &self.mac {
            Some(mac) => format!("{age} · {mac}"),
            None => age,
        }
    }
}

pub fn recent(history: &History, limit: usize) -> Vec<Recent> {
    merge_recents(
        history.recent(limit),
        recent_recordings(&crate::paths::documents(), limit),
        limit,
    )
}

fn recent_recordings(dir: &Path, limit: usize) -> Vec<(DateTime<Local>, PathBuf)> {
    let mut recordings = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            entry
                .metadata()
                .ok()
                .filter(|metadata| {
                    metadata.is_file()
                        && path.extension().is_some_and(|extension| extension == "mov")
                        || metadata.is_dir()
                            && (path.join("take.md").is_file()
                                || path.join("clip.md").is_file()
                                || path.join(folder::MANIFEST).is_file())
                })
                .and_then(|metadata| metadata.modified().ok())
                .map(|modified| {
                    let at = folder::read(&path)
                        .and_then(|manifest| {
                            Local.timestamp_millis_opt(manifest.started_ms).single()
                        })
                        .unwrap_or_else(|| DateTime::<Local>::from(modified));
                    (at, path)
                })
        })
        .collect::<Vec<_>>();
    recordings.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    recordings.truncate(limit);
    recordings
}

fn merge_recents(
    transcripts: Vec<Entry>,
    recordings: Vec<(DateTime<Local>, PathBuf)>,
    limit: usize,
) -> Vec<Recent> {
    let mut recents = transcripts
        .into_iter()
        .filter_map(|entry| {
            Some(Recent {
                at: DateTime::from_timestamp_millis(entry.start_ms)?.with_timezone(&Local),
                mac: entry.mac,
                payload: Payload::Transcript(entry.text),
            })
        })
        .chain(recordings.into_iter().map(|(at, path)| Recent {
            at,
            mac: None,
            payload: recording_payload(path),
        }))
        .collect::<Vec<_>>();
    recents.sort_by_key(|recent| std::cmp::Reverse(recent.at));
    // The newest words come first whatever happened since, because copying
    // them again is what the panel is opened for.
    if let Some(index) = recents.iter().position(|recent| recent.words().is_some()) {
        recents[..=index].rotate_right(1);
    }
    recents.truncate(limit);
    recents
}

/// The take folder is what the recording pasted, so the row follows it when
/// it is there and falls back to the movie when it is not.
fn recording_payload(path: PathBuf) -> Payload {
    if let Some(manifest) = folder::read(&path) {
        return Payload::Meeting(Meeting {
            folder: path,
            manifest,
        });
    }
    match crate::clip::summary(&path) {
        Some(summary) => Payload::Clip(summary),
        None => Payload::Recording(path),
    }
}

fn meeting_label(path: &Path, manifest: &folder::Manifest) -> String {
    let title = folder::title(path, manifest);
    match manifest.state {
        folder::State::Recording => format!("{title} · recording"),
        folder::State::Transcribing => format!("{title} · transcribing"),
        folder::State::Failed => format!("{title} · failed"),
        folder::State::Done => title,
    }
}

fn transcript_label(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveDateTime, TimeZone};
    use std::time::{Duration, SystemTime};

    fn temp_dir() -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("see-tray-test-{unique}"));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn local(date: &str, time: &str) -> DateTime<Local> {
        let naive =
            NaiveDateTime::parse_from_str(&format!("{date} {time}"), "%Y-%m-%d %H:%M:%S").unwrap();
        Local.from_local_datetime(&naive).single().unwrap()
    }

    #[test]
    fn recent_recordings_are_newest_first_and_limited() {
        let dir = temp_dir();
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        for (name, offset) in [("old.mov", 1), ("new.mov", 3), ("middle.mov", 2)] {
            let file = std::fs::File::create(dir.join(name)).unwrap();
            file.set_times(
                std::fs::FileTimes::new().set_modified(base + Duration::from_secs(offset)),
            )
            .unwrap();
        }
        std::fs::write(dir.join("ignored.txt"), "not a recording").unwrap();

        let recordings = recent_recordings(&dir, 2);
        assert_eq!(recordings.len(), 2);
        assert_eq!(recordings[0].1.file_name().unwrap(), "new.mov");
        assert_eq!(recordings[1].1.file_name().unwrap(), "middle.mov");
    }

    #[test]
    fn recent_recordings_include_nested_take_directories() {
        let dir = temp_dir();
        let take = dir.join("2026-08-28-10-12-09");
        std::fs::create_dir_all(take.join("clips/001")).unwrap();
        std::fs::write(take.join("clips/001/clip.mov"), b"movie").unwrap();
        std::fs::write(take.join("take.md"), "# Screen take").unwrap();

        let recordings = recent_recordings(&dir, 10);

        assert!(recordings.iter().any(|(_, path)| path == &take));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn screenshot_only_takes_appear_in_recents() {
        let dir = temp_dir();
        let take = dir.join("2026-09-09-10-00-00");
        std::fs::create_dir_all(take.join("shots")).unwrap();
        std::fs::write(take.join("take.md"), "# Screenshot").unwrap();
        assert_eq!(recent_recordings(&dir, 5)[0].1, take);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn transcript_labels_collapse_whitespace_and_cap_on_chars() {
        assert_eq!(transcript_label("  hej\n  på\t dig  "), "hej på dig");
        let long = "å".repeat(121);
        let label = transcript_label(&long);
        assert_eq!(label.chars().count(), 120);
        assert!(label.chars().all(|character| character == 'å'));
    }

    #[test]
    fn a_packaged_recording_carries_its_take_paste() {
        let dir = temp_dir();
        let mov = dir.join("2026-08-26_14-32-01.mov");
        std::fs::write(&mov, b"not a movie").unwrap();
        let clip = mov.with_extension("");
        std::fs::create_dir_all(&clip).unwrap();
        std::fs::write(clip.join("clip.md"), "# Screen recording with narration").unwrap();
        std::fs::write(
            clip.join("transcript.json"),
            r#"{"durationMs": 25000, "fullText": "Look at the misaligned button."}"#,
        )
        .unwrap();

        let merged = merge_recents(Vec::new(), recent_recordings(&dir, 1), 1);
        let Payload::Clip(summary) = &merged[0].payload else {
            panic!("a movie with a clip folder is a clip");
        };
        assert_eq!(
            summary.text.as_deref(),
            Some("Look at the misaligned button.")
        );
        assert_eq!(
            summary.paste(),
            format!(
                "\"Look at the misaligned button.\"\n\n1 clip (0:25): {}",
                clip.join("clip.md").display()
            )
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_unpackaged_recording_stays_a_plain_movie() {
        let dir = temp_dir();
        std::fs::write(dir.join("lonely.mov"), b"not a movie").unwrap();

        let merged = merge_recents(Vec::new(), recent_recordings(&dir, 1), 1);
        assert!(
            matches!(&merged[0].payload, Payload::Recording(path) if path.ends_with("lonely.mov"))
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn each_kind_of_recent_names_itself() {
        let at = local("2026-08-20", "14:32:00");
        let dictation = Recent {
            at,
            mac: None,
            payload: Payload::Transcript("Hej på dig".to_owned()),
        };
        assert_eq!(dictation.row(), ("Hej på dig".to_owned(), DICTATION));

        let clip = Recent {
            at,
            mac: None,
            payload: Payload::Clip(crate::clip::Summary {
                markdown: PathBuf::from("/tmp/demo/take.md"),
                text: Some("Look at the button.".to_owned()),
                screenshot_count: 0,
                clip_count: 1,
                clip_duration_ms: 25_000,
            }),
        };
        assert_eq!(clip.row(), ("Look at the button.".to_owned(), CLIP));

        let silent = Recent {
            at,
            mac: None,
            payload: Payload::Clip(crate::clip::Summary {
                markdown: PathBuf::from("/tmp/demo/take.md"),
                text: None,
                screenshot_count: 0,
                clip_count: 1,
                clip_duration_ms: 25_000,
            }),
        };
        assert_eq!(silent.row(), ("Recording".to_owned(), CLIP));
    }

    #[test]
    fn merges_transcripts_and_recordings_by_timestamp() {
        let transcripts = vec![
            Entry {
                mac: None,
                start_ms: local("2026-08-20", "12:00:00").timestamp_millis(),
                text: "newest".to_owned(),
            },
            Entry {
                mac: None,
                start_ms: local("2026-08-20", "10:00:00").timestamp_millis(),
                text: "oldest".to_owned(),
            },
        ];
        let recordings = vec![(local("2026-08-20", "11:00:00"), PathBuf::from("middle.mov"))];

        let merged = merge_recents(transcripts, recordings, 3);
        assert!(matches!(
            &merged[0].payload,
            Payload::Transcript(text) if text == "newest"
        ));
        assert!(
            matches!(&merged[1].payload, Payload::Recording(path) if path == Path::new("middle.mov"))
        );
        assert!(matches!(
            &merged[2].payload,
            Payload::Transcript(text) if text == "oldest"
        ));
    }

    #[test]
    fn the_newest_words_lead_even_after_a_later_recording() {
        let said = |time: &str, text: &str| Entry {
            start_ms: local("2026-08-20", time).timestamp_millis(),
            text: text.to_owned(),
            mac: None,
        };
        let merged = merge_recents(
            vec![said("12:00:00", "newest words"), said("10:00:00", "older")],
            vec![
                (local("2026-08-20", "14:00:00"), PathBuf::from("b.mov")),
                (local("2026-08-20", "13:00:00"), PathBuf::from("a.mov")),
            ],
            3,
        );
        assert_eq!(merged[0].words(), Some("newest words"));
        assert!(
            matches!(&merged[1].payload, Payload::Recording(path) if path == Path::new("b.mov"))
        );
        assert!(
            matches!(&merged[2].payload, Payload::Recording(path) if path == Path::new("a.mov"))
        );
    }

    #[test]
    fn times_shorten_as_they_age() {
        let at = |date, time| Recent {
            at: local(date, time),
            mac: None,
            payload: Payload::Transcript(String::new()),
        };
        let now = local("2026-08-20", "14:32:00");
        for (date, time, age, short) in [
            ("2026-08-20", "14:31:40", "Just now", "14:31"),
            ("2026-08-20", "14:20:00", "12 min ago", "14:20"),
            ("2026-08-20", "09:05:00", "09:05", "09:05"),
            ("2026-08-19", "18:12:00", "Yesterday, 18:12", "Yesterday"),
            ("2026-08-12", "18:12:00", "Aug 12, 18:12", "Aug 12"),
        ] {
            let recent = at(date, time);
            assert_eq!(recent.age(now), age);
            assert_eq!(recent.time(now), short);
        }
        let mut elsewhere = at("2026-08-20", "14:20:00");
        elsewhere.mac = Some("MacBook Air".to_owned());
        assert_eq!(elsewhere.age(now), "12 min ago · MacBook Air");
    }

    #[test]
    fn meetings_use_manifest_time_state_and_open_target() {
        let dir = temp_dir();
        let started = local("2026-08-20", "14:32:00").timestamp_millis();
        let meeting = folder::create(&dir, Some("Zoom"), started).unwrap();
        let movie = dir.join("later.mov");
        std::fs::write(&movie, b"movie").unwrap();
        let mut manifest = folder::read(&meeting).unwrap();
        for (state, label) in [
            (folder::State::Recording, "Zoom meeting · recording"),
            (folder::State::Transcribing, "Zoom meeting · transcribing"),
            (folder::State::Failed, "Zoom meeting · failed"),
            (folder::State::Done, "Zoom meeting"),
        ] {
            manifest.state = state;
            manifest.ended_ms = Some(started + 42 * 60_000);
            folder::write(&meeting, &manifest).unwrap();
            let rows = merge_recents(Vec::new(), recent_recordings(&dir, 2), 2);
            let row = rows
                .iter()
                .find(|row| matches!(row.payload, Payload::Meeting(_)))
                .unwrap();
            assert_eq!(row.row(), (label.to_owned(), MEETING));
        }
        let rows = merge_recents(Vec::new(), recent_recordings(&dir, 2), 2);
        assert!(matches!(rows[0].payload, Payload::Recording(_)));
        let id = format!("meeting:{}", meeting.file_name().unwrap().to_string_lossy());
        assert!(
            matches!(recording_payload(meeting.clone()).pick(), Pick::Library(value) if value == id)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn meeting_order_uses_start_time_even_after_folder_changes() {
        let dir = temp_dir();
        let older = folder::create(
            &dir,
            Some("Zoom"),
            local("2026-08-20", "10:00:00").timestamp_millis(),
        )
        .unwrap();
        let newer = folder::create(
            &dir,
            Some("Zoom"),
            local("2026-08-20", "11:00:00").timestamp_millis(),
        )
        .unwrap();
        let old_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_900_000_000);
        std::fs::File::open(&older)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old_time))
            .unwrap();
        let rows = merge_recents(Vec::new(), recent_recordings(&dir, 2), 2);
        assert!(matches!(&rows[0].payload, Payload::Meeting(meeting) if meeting.folder == newer));
        assert!(matches!(&rows[1].payload, Payload::Meeting(meeting) if meeting.folder == older));
        std::fs::remove_dir_all(dir).unwrap();
    }
}

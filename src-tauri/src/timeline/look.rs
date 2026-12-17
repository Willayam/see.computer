//! Turns one reading of a display after another into what is new on it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::native::{local, Read};
use super::store::{self, Event, What};

#[derive(Default)]
pub struct Seen(HashMap<u32, Last>);

struct Last {
    block: PathBuf,
    app: String,
    title: String,
    lines: HashSet<String>,
}

impl Seen {
    /// The event for a reading, or `None` when it shows nothing new. A new
    /// block starts over, so every folder can be understood by itself.
    pub fn news(&mut self, read: Read) -> Option<Event> {
        let at = local(read.at_ms);
        let block = store::block(Path::new(""), at);
        let last = self.0.get(&read.display).filter(|last| last.block == block);
        let lines: Vec<&str> = read
            .text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        let fresh: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|line| last.is_none_or(|last| !last.lines.contains(*line)))
            .collect();
        let moved = last.is_none_or(|last| last.app != read.app || last.title != read.title);
        let text = fresh.join("\n");
        self.0.insert(
            read.display,
            Last {
                block,
                app: read.app.clone(),
                title: read.title.clone(),
                lines: lines.into_iter().map(str::to_owned).collect(),
            },
        );
        (moved || !text.is_empty()).then_some(Event {
            at,
            what: What::Screen {
                display: read.display,
                app: read.app,
                title: read.title,
                text,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(at_ms: i64, title: &str, text: &str) -> Read {
        Read {
            display: 1,
            at_ms,
            app: "Notes".into(),
            title: title.into(),
            text: text.into(),
        }
    }

    fn text(event: Option<Event>) -> Option<String> {
        match event?.what {
            What::Screen { text, .. } => Some(text),
            _ => None,
        }
    }

    #[test]
    fn only_new_lines_are_logged_until_the_next_block() {
        let start = 1_781_000_100_000;
        let mut seen = Seen::default();
        assert_eq!(
            text(seen.news(read(start, "a", "one\ntwo"))).as_deref(),
            Some("one\ntwo")
        );
        assert_eq!(text(seen.news(read(start + 1, "a", "one\ntwo"))), None);
        assert_eq!(
            text(seen.news(read(start + 2, "a", "two\n three "))).as_deref(),
            Some("three")
        );
        assert_eq!(
            text(seen.news(read(start + 3, "b", "two\nthree"))).as_deref(),
            Some(""),
            "another window is news by itself"
        );
        assert_eq!(
            text(seen.news(read(start + 300_000, "b", "two\nthree"))).as_deref(),
            Some("two\nthree")
        );
    }
}

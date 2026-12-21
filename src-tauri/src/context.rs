//! Short-lived words visible to the paste target or recently described by Daybook.

use std::collections::HashSet;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::boost::{Lexicon, Rule};
use crate::spelling::Names;
use crate::text::Text;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Term {
    pub text: String,
    pub source: &'static str,
}

/// At most this many terms from the focused window, the most frequent first.
const SCREEN_TERMS: usize = 32;
/// Daybook describes the last two hours, so it gets fewer and ranks last.
const DAYBOOK_TERMS: usize = 8;
/// Every other unusual word or pair on screen, for matching after decoding
/// only. Boosting this many terms would pull ordinary speech toward them.
const CANDIDATES: usize = 400;

/// The terms one dictation gets from what is on screen and from Daybook.
/// Live capture and the eval both come through here.
pub fn from_screen(text: &str, daybook: &[String]) -> Vec<Term> {
    let words = crate::learn::Words::shared();
    crate::learn::warm_screen_words(text, words);
    gather(
        &crate::learn::context_terms(text, words),
        &crate::learn::screen_candidates(text, words),
        daybook,
    )
}

/// Screen terms, then Daybook ones, each ranked and capped, then the
/// candidates that only post-decode matching reads. No spelling twice.
pub fn gather(screen: &[String], candidates: &[String], daybook: &[String]) -> Vec<Term> {
    let mut seen = HashSet::new();
    screen
        .iter()
        .take(SCREEN_TERMS)
        .map(|text| (text, "screen"))
        .chain(
            daybook
                .iter()
                .take(DAYBOOK_TERMS)
                .map(|text| (text, "daybook")),
        )
        .chain(candidates.iter().map(|text| (text, "candidate")))
        .filter(|(text, _)| seen.insert(text.to_lowercase()))
        .take(SCREEN_TERMS + DAYBOOK_TERMS + CANDIDATES)
        .map(|(text, source)| Term {
            text: text.clone(),
            source,
        })
        .collect()
}

impl Term {
    /// Whether the decoder is pushed toward this term while it decodes.
    pub fn boosted(&self) -> bool {
        self.source != "candidate"
    }
}

pub fn near_misses(
    text: &str,
    terms: &[Term],
    saved: &[&str],
    words: &crate::learn::Words,
) -> String {
    crate::sounds_like::rewrite(text, terms, saved, words)
}

fn enabled(name: &str) -> bool {
    std::env::var(name).ok().as_deref() != Some("0")
}

static DAYBOOK: OnceLock<Arc<Mutex<Vec<String>>>> = OnceLock::new();

fn daybook_cache() -> Arc<Mutex<Vec<String>>> {
    DAYBOOK
        .get_or_init(|| {
            let cache = Arc::new(Mutex::new(Vec::new()));
            let update = cache.clone();
            crate::qos::spawn("see-daybook", crate::qos::Class::Upkeep, move || loop {
                let terms = daybook_text()
                    .map(|text| crate::learn::context_terms(&text, crate::learn::Words::shared()))
                    .unwrap_or_default();
                *update
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = terms;
                std::thread::sleep(Duration::from_secs(180));
            });
            cache
        })
        .clone()
}

/// The snapshot, corrections and audio must all belong to this take.
/// A slow capture simply leaves spelling to the dictionary.
pub struct Screen {
    accepted: mpsc::Sender<crate::ledger::Id>,
    names: Arc<OnceLock<Names>>,
}

impl Screen {
    pub fn save(self, id: crate::ledger::Id) {
        let _ = self.accepted.send(id);
    }

    pub fn spell(&self, text: Text) -> Text {
        let Some(names) = self.names.get() else {
            return text;
        };
        Text::parse(names.apply(text.as_str())).unwrap_or(text)
    }
}

/// Only join words into identifiers with distinctive spelling. Ordinary
/// headings and OCR fragments are too common to serve as dictionary entries.
fn spellings(screen: &str, forms: Vec<Rule>, lexicon: &Lexicon) -> Names {
    let mut visible = HashSet::new();
    let mut identifiers = HashSet::new();
    for line in screen.lines() {
        let mut words = line.split_whitespace().map(crate::align::strip).peekable();
        while let Some(word) = words.next() {
            if word.is_empty() || word.len() > 48 {
                continue;
            }
            visible.insert(word.to_lowercase());
            let numbered = word.starts_with(char::is_uppercase)
                && word.chars().skip(1).any(|c| c.is_ascii_digit());
            let mixed = word.chars().skip(1).any(char::is_uppercase)
                && word.chars().any(char::is_lowercase);
            let stem = word.strip_suffix(".md");
            if (numbered || mixed || stem.is_some())
                && stem.unwrap_or(word).chars().all(char::is_alphanumeric)
                && identifiers.len() < CANDIDATES
            {
                identifiers.insert(word.to_owned());
                if numbered {
                    if let Some(next) = words.peek().filter(|s| {
                        s.starts_with(char::is_uppercase)
                            && s.chars().all(char::is_alphabetic)
                            && s.len() <= 24
                    }) {
                        identifiers.insert(format!("{word} {next}"));
                    }
                }
            }
        }
    }
    let mut names = Names::screen(identifiers.iter().map(String::as_str));
    let mut saved = HashSet::new();
    for term in lexicon.terms() {
        names.protect(&term.text);
        saved.insert(term.text.to_lowercase());
    }
    for rule in lexicon.rules() {
        names.protect(&rule.heard);
        saved.insert(rule.heard.to_lowercase());
    }
    for rule in forms {
        let heard = rule.heard.to_lowercase();
        // A previously corrected file name has two clues even when the file
        // is closed. Require the speaker to have dictated the extension too.
        let file = rule.term.ends_with(".md") && rule.heard.ends_with("MD");
        if (file || visible.contains(&rule.term.to_lowercase()))
            && !visible.contains(&heard)
            && !saved.contains(&heard)
            && lexicon.terms().iter().any(|entry| entry.text == rule.term)
        {
            names.heard(rule.heard, &rule.term);
        }
    }
    names
}

/// The receiver is polled by the engine. An AX timeout or a slow database
/// never holds up release-to-paste.
pub fn begin(ledger: crate::ledger::Ledger) -> (mpsc::Receiver<Vec<Term>>, Screen) {
    let (tx, rx) = mpsc::channel();
    let (accepted, take) = mpsc::channel();
    let names = Arc::new(OnceLock::new());
    let screen = Screen {
        accepted,
        names: names.clone(),
    };
    let forms = ledger.heard_forms();
    let cache = enabled("SEE_COMPUTER_DAYBOOK_CONTEXT").then(daybook_cache);
    crate::qos::spawn("see-screen-context", crate::qos::Class::Upkeep, move || {
        let snapshot = crate::snapshot::Snapshot::capture();
        let text = snapshot.as_ref().map(crate::snapshot::Snapshot::render);
        let daybook = cache
            .map(|cache| {
                cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            })
            .unwrap_or_default();
        let visible = text.as_deref().unwrap_or_default();
        let _ = tx.send(from_screen(visible, &daybook));
        let forms = forms.try_recv().unwrap_or_default();
        if !visible.is_empty() || !forms.is_empty() {
            let lexicon = Lexicon::load(Lexicon::default_path());
            let _ = names.set(spellings(visible, forms, &lexicon));
        }
        if let Some(text) = text {
            // The ledger gets the audio first and can reject an already-pruned take.
            if let Ok(id) = take.recv() {
                ledger.screen(id, text);
            }
        }
    });
    (rx, screen)
}

fn daybook_path() -> PathBuf {
    std::env::var_os("SEE_COMPUTER_DAYBOOK_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_default()
                .join("Development/automation-project/data/daybook.db")
        })
}

fn daybook_text() -> Option<String> {
    read_daybook(&daybook_path())
}

fn read_daybook(path: &Path) -> Option<String> {
    let mut uri = url::Url::from_file_path(path).ok()?;
    uri.query_pairs_mut().append_pair("mode", "ro");
    let uri = CString::new(uri.as_str()).ok()?;
    let mut raw = std::ptr::null_mut();
    let status = unsafe {
        sqlite3_open_v2(
            uri.as_ptr(),
            &mut raw,
            0x0000_0001 | 0x0000_0040,
            std::ptr::null(),
        )
    };
    if status != 0 || raw.is_null() {
        if !raw.is_null() {
            unsafe { sqlite3_close(raw) };
        }
        return None;
    }
    let db = Db(raw);
    unsafe { sqlite3_busy_timeout(db.0, 0) };
    // Fail closed if the privacy column or description schema changes.
    let sql = c"SELECT coalesce(d_on_screen,'') || char(10) || coalesce(d_working_on,'') \
               FROM screenshots WHERE d_personal = 0 \
               AND julianday(captured_at) >= julianday('now') - 2.0/24.0 \
               ORDER BY captured_at DESC LIMIT 500";
    let mut raw_stmt = std::ptr::null_mut();
    if unsafe { sqlite3_prepare_v2(db.0, sql.as_ptr(), -1, &mut raw_stmt, std::ptr::null_mut()) }
        != 0
    {
        return None;
    }
    let statement = Statement(raw_stmt);
    let mut text = String::new();
    loop {
        match unsafe { sqlite3_step(statement.0) } {
            100 => {
                let pointer = unsafe { sqlite3_column_text(statement.0, 0) };
                if !pointer.is_null() {
                    let row = unsafe { CStr::from_ptr(pointer.cast::<c_char>()) }.to_string_lossy();
                    if text.len() + row.len() > 64_000 {
                        break;
                    }
                    text.push_str(&row);
                    text.push('\n');
                }
            }
            101 => return Some(text),
            _ => return None,
        }
    }
    Some(text)
}

struct Db(*mut c_void);
impl Drop for Db {
    fn drop(&mut self) {
        unsafe { sqlite3_close(self.0) };
    }
}
struct Statement(*mut c_void);
impl Drop for Statement {
    fn drop(&mut self) {
        unsafe { sqlite3_finalize(self.0) };
    }
}

#[link(name = "sqlite3")]
extern "C" {
    fn sqlite3_open_v2(
        path: *const c_char,
        db: *mut *mut c_void,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close(db: *mut c_void) -> c_int;
    fn sqlite3_busy_timeout(db: *mut c_void, ms: c_int) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut c_void,
        sql: *const c_char,
        len: c_int,
        statement: *mut *mut c_void,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_step(statement: *mut c_void) -> c_int;
    fn sqlite3_column_text(statement: *mut c_void, column: c_int) -> *const u8;
    fn sqlite3_finalize(statement: *mut c_void) -> c_int;
    #[cfg(test)]
    fn sqlite3_exec(
        db: *mut c_void,
        sql: *const c_char,
        callback: *const c_void,
        arg: *mut c_void,
        error: *mut *mut c_char,
    ) -> c_int;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_matching_visible_term_can_activate_a_personal_correction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vocabulary.md");
        let spell = |terms: &str, screen: &str| {
            std::fs::write(&path, terms).unwrap();
            let forms = vec![Rule {
                heard: "Zentrixx".into(),
                term: "Zentrix".into(),
            }];
            spellings(screen, forms, &Lexicon::load(path.clone())).apply("Ask Zentrixx.")
        };
        assert_eq!(spell("- Zentrix", "Open Zentrix"), "Ask Zentrix.");
        assert_eq!(spell("- Zentrix", ""), "Ask Zentrixx.");
        assert_eq!(spell("- Zentrix", "Zentrix zentrixx"), "Ask Zentrixx.");
        assert_eq!(spell("", "Zentrix"), "Ask Zentrixx.");
        assert_eq!(spell("- Zentrix\n- Zentrixx", "Zentrix"), "Ask Zentrixx.");
        assert_eq!(
            spell("- Zentrix\n- zentrixx -> Zee", "Zentrix"),
            "Ask Zentrixx."
        );
    }

    #[test]
    fn screen_spelling_is_optional_local_to_one_recording_and_respects_the_dictionary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vocabulary.md");
        std::fs::write(&path, "- Open AI").unwrap();
        let make = || Screen {
            accepted: mpsc::channel().0,
            names: Arc::new(OnceLock::new()),
        };
        let screen = make();
        let phrase = Text::parse("V three studio and Open AI.").unwrap();
        assert_eq!(screen.spell(phrase.clone()), phrase);
        let names = spellings("V3 Studio and OpenAI", vec![], &Lexicon::load(path));
        assert!(screen.names.set(names).is_ok());
        assert_eq!(
            screen.spell(phrase.clone()).as_str(),
            "V3 Studio and Open AI."
        );
        assert_eq!(make().spell(phrase.clone()), phrase);
    }

    #[test]
    fn missing_daybook_is_empty() {
        assert!(read_daybook(Path::new("/nonexistent/daybook.db")).is_none());
    }

    #[test]
    fn context_keeps_names_and_drops_labels_and_prose() {
        let words = crate::learn::Words::from_list(&[
            "and",
            "pro",
            "comparing",
            "settings",
            "the",
            "file",
            "to",
            "sent",
            "i",
            "follow",
            "up",
            "right",
            "new",
            "on",
            "prices",
            "a",
            "with",
            "yesterday",
            "convex",
            "we",
            "store",
            "rows",
            "now",
            "chat",
            "agent",
            "yeah",
            "it",
            "came",
            "out",
            "as",
            "from",
            "quiet",
            "audio",
        ]);
        let screen = "Settings\nKlarna\nI sent the file to Larsten yesterday. And then Larsten replied.\n\
                      Comparing prices on Prisjakt.nu with a MacBook Pro, a dropdown and a follow-up.\n\
                      RIGHT 3D T3 n8n API, Sep 3 PM. I'll ask Larsten's team.\n\
                      We store the rows in Convex now.\nNew Chat With The Agent\n\
                      It came out as \u{201c}Yeah.\u{201d} and \u{201c}Okay.\u{201d} from quiet audio.";
        assert_eq!(
            crate::learn::context_terms(screen, &words),
            ["Larsten", "Klarna", "Prisjakt.nu", "MacBook", "n8n", "API"]
        );
        let daybook = ["Larsten".to_owned(), "Klarna".to_owned()];
        let screen: Vec<String> = (0..40).map(|n| format!("Term{n}")).collect();
        let terms = gather(&screen, &[], &daybook);
        assert_eq!(terms.len(), SCREEN_TERMS + 2);
        assert!(terms[..SCREEN_TERMS].iter().all(|t| t.source == "screen"));
        assert_eq!(terms[SCREEN_TERMS].text, "Larsten");
        let terms = gather(&["Larsten".to_owned()], &[], &daybook);
        assert_eq!(
            terms,
            [
                Term {
                    text: "Larsten".into(),
                    source: "screen"
                },
                Term {
                    text: "Klarna".into(),
                    source: "daybook"
                },
            ]
        );
    }

    #[test]
    fn candidates_keep_lowercase_products_pairs_and_capitals_mid_sentence() {
        let words = crate::learn::Words::from_list(&[
            "open", "the", "board", "in", "and", "ask", "about", "it", "bot", "finance", "kindle",
            "settings", "we", "use", "click", "new", "didn't",
        ]);
        let screen = "Settings\nOpen the zorboard in Quillo Bot and ask Kindle about it.\n\
                      We use Pellmark Finance. Click New Board, we didn't open it.\nnew board";
        let candidates = crate::learn::screen_candidates(screen, &words);
        for expected in [
            "zorboard",
            "Quillo",
            "Quillo Bot",
            "Kindle",
            "Pellmark Finance",
        ] {
            assert!(
                candidates.contains(&expected.to_owned()),
                "{expected} in {candidates:?}"
            );
        }
        for ordinary in [
            "Settings",
            "Open",
            "We",
            "board",
            "Bot and",
            "Kindle about",
            "New",
            "didn",
            "Finance Click",
        ] {
            assert!(
                !candidates.contains(&ordinary.to_owned()),
                "{ordinary} in {candidates:?}"
            );
        }
        let terms = gather(&["Quillo".to_owned()], &candidates, &[]);
        assert_eq!(terms.iter().filter(|term| term.text == "Quillo").count(), 1);
        assert!(terms[0].boosted());
        assert!(terms[1..].iter().all(|term| !term.boosted()));
    }

    #[test]
    fn a_near_miss_of_an_on_screen_name_is_written_as_the_name() {
        let words =
            crate::learn::Words::from_list(&["i", "sent", "the", "file", "to", "larson", "frida"]);
        let screen = |names: &[&str]| -> Vec<Term> {
            names
                .iter()
                .map(|text| Term {
                    text: (*text).into(),
                    source: "screen",
                })
                .collect()
        };
        let fix = |text: &str, terms: &[Term]| near_misses(text, terms, &[], &words);
        let terms = screen(&["Larsten", "Frida"]);
        assert_eq!(
            fix("I sent the file to Larston yesterday.", &terms),
            "I sent the file to Larsten yesterday."
        );
        assert_eq!(fix("Ask Lasrten.", &terms), "Ask Larsten.");
        // A known word, a letter added or dropped, and lowercase stay as heard.
        assert_eq!(
            fix("Larson and Fridag and larston", &terms),
            "Larson and Fridag and larston"
        );
        // Two names it could be is no answer, and Daybook is not the screen.
        assert_eq!(fix("Larston", &screen(&["Larsten", "Larstan"])), "Larston");
        // A saved vocabulary word is what the user meant.
        let kvittu = screen(&["Kvittu"]);
        assert_eq!(fix("Kvitto", &kvittu), "Kvittu");
        assert_eq!(
            near_misses("Kvitto", &kvittu, &["kvitto"], &words),
            "Kvitto"
        );
        let daybook = [Term {
            text: "Larsten".into(),
            source: "daybook",
        }];
        assert_eq!(fix("Larston", &daybook), "Larston");
    }

    #[test]
    fn screen_term_can_land_only_in_the_boosted_hunk() {
        let words = crate::learn::Words::from_list(&["use", "the", "project"]);
        let extracted = crate::learn::context_terms("use the Zorvia project", &words);
        assert_eq!(extracted, ["Zorvia"]);
        let terms = extracted
            .into_iter()
            .map(|text| crate::boost::Term { text, weight: 0.5 })
            .collect::<Vec<_>>();
        assert_eq!(
            crate::boost::merge("Use the Zorvia project", "Use the Zorvia project", &terms),
            "Use the Zorvia project"
        );
        assert_eq!(
            crate::boost::merge("Use the Sylvia project", "Use the Zorvia project", &terms),
            "Use the Zorvia project"
        );
        assert_eq!(
            crate::boost::merge("Use the Sylvia project", "Use the Zorvia project", &[]),
            "Use the Sylvia project"
        );
    }

    #[test]
    fn daybook_excludes_private_and_old_descriptions() {
        let path = std::env::temp_dir().join(format!("see-daybook-test-{}.db", std::process::id()));
        let name = CString::new(path.to_string_lossy().as_bytes()).unwrap();
        let mut db = std::ptr::null_mut();
        assert_eq!(
            unsafe {
                sqlite3_open_v2(
                    name.as_ptr(),
                    &mut db,
                    0x0000_0002 | 0x0000_0004,
                    std::ptr::null(),
                )
            },
            0
        );
        let db = Db(db);
        let sql = c"CREATE TABLE screenshots (captured_at TEXT, d_personal INTEGER, d_on_screen TEXT, d_working_on TEXT); \
            INSERT INTO screenshots VALUES (datetime('now'), 0, 'Zorvia visible', 'coding'); \
            INSERT INTO screenshots VALUES (datetime('now'), 1, 'Secretoria', 'private'); \
            INSERT INTO screenshots VALUES (datetime('now', '-3 hours'), 0, 'Oldoria', 'old');";
        assert_eq!(
            unsafe {
                sqlite3_exec(
                    db.0,
                    sql.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        drop(db);
        let result = read_daybook(&path).unwrap();
        assert!(result.contains("Zorvia"));
        assert!(!result.contains("Secretoria"));
        assert!(!result.contains("Oldoria"));
        let mut db = std::ptr::null_mut();
        assert_eq!(
            unsafe { sqlite3_open_v2(name.as_ptr(), &mut db, 0x0000_0002, std::ptr::null()) },
            0
        );
        let db = Db(db);
        assert_eq!(
            unsafe {
                sqlite3_exec(
                    db.0,
                    c"DROP TABLE screenshots; CREATE TABLE screenshots (captured_at TEXT);"
                        .as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        drop(db);
        assert!(read_daybook(&path).is_none());
        let _ = std::fs::remove_file(path);
    }
}

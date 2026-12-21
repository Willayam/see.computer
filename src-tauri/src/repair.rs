//! A few corrections with evidence on both sides of the pause.
//!
//! Kept separate from removing hesitation. "I mean" on its own is never
//! enough to discard words. Look for a restart or a matching pair of values.

use crate::text::{push_capitalised, spoken_words};

struct Word<'a> {
    space: &'a str,
    raw: &'a str,
    key: String,
}

impl Word<'_> {
    fn key(&self) -> &str {
        &self.key
    }

    fn dash(&self) -> bool {
        matches!(self.raw, "-" | "—" | "–" | "…" | "...")
    }

    fn pause(&self) -> bool {
        self.raw.ends_with(',') || self.broken()
    }

    fn broken(&self) -> bool {
        self.raw.ends_with(['-', '—', '–', '…']) || self.raw.ends_with("...")
    }
}

/// Keep the second attempt, including its punctuation. The first attempt
/// supplies its leading whitespace and any sentence capital.
pub fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut phrase = Vec::new();
    for (space, raw, protected) in spoken_words(text) {
        if protected || space.contains('\n') {
            write_phrase(&mut out, &mut phrase);
            phrase.clear();
        }
        if protected {
            out.push_str(space);
            out.push_str(raw);
            continue;
        }
        let key = raw
            .trim_end_matches([',', '.', '?', '!', '-', '—', '–', '…'])
            .to_lowercase();
        let word = Word { space, raw, key };
        let stop = raw.ends_with(['.', '?', '!', ':', ';']) && !word.broken();
        phrase.push(word);
        if stop {
            write_phrase(&mut out, &mut phrase);
            phrase.clear();
        }
    }
    write_phrase(&mut out, &mut phrase);
    out
}

fn write_phrase(out: &mut String, mut words: &mut [Word]) {
    if let Some((start, replacement)) = restatement(out, words) {
        out.truncate(start);
        out.push_str(&replacement);
        return;
    }
    while let Some(first) = words.first() {
        let space = first.space;
        let start = out.is_empty() || space.contains('\n') || out.ends_with(['.', '!', '?']);
        let capital = start && first.raw.starts_with(char::is_uppercase);
        while let Some(n) = restart(words, start, out).or_else(|| correction(words, out)) {
            words = &mut words[n..];
        }
        let kept = if request_infinitive(out, words) {
            "you to"
        } else {
            words[0].raw
        };
        out.push_str(space);
        if capital && kept.starts_with(char::is_lowercase) {
            push_capitalised(out, kept);
        } else {
            out.push_str(kept);
        }
        words = &mut words[1..];
    }
}

/// Cross a sentence boundary only for an explicit retraction followed by
/// the same short sentence with exactly one different value. Keep the
/// first sentence verbatim everywhere else, including its capitalization.
fn restatement(out: &str, words: &[Word]) -> Option<(usize, String)> {
    if words.first()?.space != " " || !words.last()?.raw.ends_with('.') {
        return None;
    }
    let (previous, repeat) = match words {
        [a, b, rest @ ..]
            if b.raw.ends_with(',')
                && matches!(
                    (a.key(), b.key()),
                    ("actually", "no")
                        | ("scratch", "that")
                        | ("nej", "förresten")
                        | ("nej", "vänta")
                ) =>
        {
            (out, rest)
        }
        _ => (out.strip_suffix(" Scratch that.")?, words),
    };
    if !(3..=8).contains(&repeat.len()) || repeat.iter().any(|w| w.pause() || negative(w.key())) {
        return None;
    }
    let sentence = previous
        .strip_suffix('.')?
        .rsplit(['.', '?', '!', ';', ':', '\n'])
        .next()?
        .trim_start();
    let mut old = crate::text::words(sentence);
    let mut offset = 0;
    let mut changed = None;
    for (i, word) in repeat.iter().enumerate() {
        let (space, prior) = old.next()?;
        offset += space.len();
        let span = offset..offset + prior.len();
        offset = span.end;
        let key = prior.to_lowercase();
        if key == word.key() {
            continue;
        }
        if i == 0 || changed.is_some() || !alternatives(&key, word.key()) {
            return None;
        }
        changed = Some((span, word.raw.trim_end_matches('.')));
    }
    if old.next().is_some() {
        return None;
    }
    let (span, replacement) = changed?;
    let mut result = sentence.to_owned();
    result.replace_range(span, replacement);
    result.push('.');
    Some((previous.len() - sentence.len() - 1, result))
}

/// A recurring recognition error in spoken requests. Require both a request
/// and a following verb with its object. "I want YouTube Music" stays intact.
fn request_infinitive(before: &str, words: &[Word]) -> bool {
    let [word, verb, object, ..] = words else {
        return false;
    };
    word.raw == "YouTube"
        && ["I want", "I need", "I would like", "I'd like"]
            .iter()
            .any(|lead| before.ends_with(lead))
        && matches!(
            verb.raw,
            "create"
                | "connect"
                | "show"
                | "make"
                | "write"
                | "check"
                | "update"
                | "add"
                | "change"
                | "fix"
        )
        && matches!(
            object.key(),
            "a" | "an" | "the" | "to" | "this" | "that" | "it" | "me" | "us" | "my" | "these"
        )
}

/// An unfinished grammatical phrase can restart. A repeated adjective, a
/// complete thought, "had had" or "that that" can all be deliberate.
fn unfinished(word: &str) -> bool {
    const FRAGMENTS: &[&str] = &[
        "i", "i'm", "we", "we're", "you", "they", "he", "she", "it's", "my", "our", "your", "the",
        "a", "an", "and", "to", "of", "for", "with", "can", "could", "would", "should", "let's",
        "jag", "vi", "du", "ni", "en", "ett", "och", "att", "på", "med", "till", "för", "kan",
        "ska", "skulle", "måste", "borde",
    ];
    FRAGMENTS.contains(&word)
}

fn restart(words: &[Word], start: bool, before: &str) -> Option<usize> {
    let [first, _, ..] = words else {
        return None;
    };
    if !first.key.starts_with(char::is_alphabetic) {
        return None;
    }
    if first.broken() && first.key.chars().all(char::is_alphabetic) && !negative(first.key()) {
        // Require a completion, even when the same syllable was started
        // more than once. A lone fragment at the end stays untouched.
        let count = words
            .iter()
            .take(6)
            .take_while(|w| w.broken() && w.key == first.key)
            .count();
        if (count > 1 || first.key.chars().count() > 1)
            && words.get(count).is_some_and(|w| {
                !w.broken() && w.key.len() > first.key.len() && w.key.starts_with(first.key())
            })
        {
            return Some(count);
        }
    }
    // The pause must be between attempts. Starting in the middle of
    // "I can, I can, I promise" would otherwise match "can, I" twice.
    let limit = words
        .iter()
        .take(6)
        .position(Word::pause)
        .map_or(6, |i| i + 1);
    for n in (1..=limit.min(words.len() - 1)).rev() {
        let last = &words[n - 1];
        let dash = words[n].dash();
        let at = n + usize::from(dash);
        let second = &words[at..];
        let Some(again) = second.first() else {
            continue;
        };
        let cut = last.broken() || dash;
        let paused = cut || last.pause();
        // A cut-off request can restart with a different object. It is
        // safe to drop "get us" in "get us— get a copy", but the comma in
        // "get us, get a copy" can introduce another request.
        if cut
            && n == 2
            && first.key == again.key
            && second.len() >= 2
            && matches!(
                last.key(),
                "the" | "a" | "an" | "us" | "me" | "with" | "en" | "ett" | "oss" | "mig" | "med"
            )
            && !matches!(first.key(), "and" | "or" | "for" | "och" | "eller" | "för")
        {
            return Some(at);
        }
        if first.key == again.key
            && second.len() >= n
            && words[..n].iter().zip(second).all(|(x, y)| x.key == y.key)
        {
            if n == 1 {
                // "Move, move the folder" supplies an object. "Go, go,
                // go!" supplies only emphasis.
                if paused
                    && !again.pause()
                    && matches!(
                        first.key(),
                        "put"
                            | "move"
                            | "send"
                            | "open"
                            | "add"
                            | "lägg"
                            | "flytta"
                            | "skicka"
                            | "öppna"
                    )
                    && second.get(1).is_some_and(|w| {
                        matches!(
                            w.key(),
                            "a" | "an" | "the" | "it" | "this" | "den" | "det" | "en" | "ett"
                        )
                    })
                {
                    return Some(at);
                }
                // "Plan A, a backup", "World War I, I think", "The The".
                let label = first.raw.starts_with(char::is_uppercase)
                    && !start
                    && (first.key != "i"
                        || before
                            .split_whitespace()
                            .next_back()
                            .is_some_and(|word| word.starts_with(char::is_uppercase)));
                if label
                    || (again.raw.starts_with(char::is_uppercase) && first.key != "i")
                    || (!start && matches!(first.key(), "you" | "att" | "med") && !cut)
                    || (first.key == "my" && paused)
                    || !unfinished(first.key())
                {
                    continue;
                }
            } else if !incomplete_repeat(&words[..n], second, paused, cut) {
                continue;
            }
            return Some(at);
        }
        if n >= 2 && paused && (cut || unfinished(last.key())) && false_start(&words[..n], second) {
            return Some(at);
        }
    }
    None
}

/// The second attempt starts with the same words. Accept a repeated
/// question stem ("Can you, can you...") but keep complete clauses like
/// "thank you, thank you" and comparisons like "faster and faster and...".
fn incomplete_repeat(first: &[Word], second: &[Word], paused: bool, cut: bool) -> bool {
    const QUESTIONS: &[&str] = &[
        "can", "could", "would", "will", "do", "did", "have", "were", "are", "should", "kan",
        "skulle", "ska", "är",
    ];
    const SUBJECTS: &[&str] = &[
        "i", "we", "you", "they", "he", "she", "jag", "vi", "du", "ni", "de",
    ];
    let start = first[0].key();
    let continues = second.len() > first.len() && !second[first.len() - 1].pause();
    match first[first.len() - 1].key() {
        "and" | "och" => false,
        "to" | "till" => paused || unfinished(start),
        "is" | "are" | "was" | "were" | "är" | "var" | "har" | "have" | "has" => {
            continues
                && (paused
                    || SUBJECTS.contains(&start)
                    || matches!(start, "this" | "there" | "it" | "the" | "den" | "det"))
        }
        "until" | "tills" | "din" | "ditt" | "min" | "mitt" => paused && continues,
        "i" if paused && continues && first[first.len() - 1].raw.starts_with('i') => true,
        "you" | "i" | "we" | "du" | "vi" | "ni" => QUESTIONS.contains(&start),
        "can" | "kan" | "could" | "would" | "should" => {
            first.len() == 2 && SUBJECTS.contains(&start) && second.len() > 2 && !second[1].pause()
        }
        last => {
            cut || unfinished(last)
                || (paused
                    && continues
                    && (matches!(start, "if" | "when" | "om" | "när")
                        || (matches!(start, "the" | "den" | "det" | "on" | "in" | "på" | "pick")
                            && second.get(first.len()).is_some_and(|w| {
                                matches!(
                                    w.key(),
                                    "at" | "from" | "in" | "on" | "by" | "vid" | "i" | "på" | "the"
                                )
                            }))))
        }
    }
}

/// Require an incomplete first attempt, a boundary and a shared subject
/// or object. Never drop a negation or a complete instruction.
fn false_start(before: &[Word], after: &[Word]) -> bool {
    let [first, next, ..] = after else {
        return false;
    };
    let subject = before[0].key();
    let end = before.last().unwrap().key();
    if before.len() == 2 && end == next.key() {
        let question = |s| matches!(s, "can" | "could" | "would" | "will" | "kan" | "skulle");
        return matches!(end, "you" | "we" | "du" | "ni" | "vi")
            && question(subject)
            && (question(first.key())
                || (before[1].broken() && matches!(first.key(), "are" | "have" | "är" | "har")));
    }
    if !matches!(
        end,
        "to" | "the" | "a" | "an" | "att" | "en" | "ett" | "till"
    ) {
        return false;
    }
    if before.len() == 3
        && matches!(before[1].key(), "it" | "det")
        && before[1].key == next.key
        && after.get(2).is_some_and(|w| w.key == end)
    {
        return true;
    }
    if matches!(subject, "if" | "when" | "om" | "när")
        && subject == first.key
        && before[1].key == next.key
    {
        return !before.iter().any(|w| negative(w.key()));
    }
    let intent = |s| {
        matches!(
            s,
            "want" | "wanted" | "need" | "needed" | "would" | "like" | "vill" | "ville" | "behöver"
        )
    };
    subject == first.key
        && matches!(subject, "i" | "we" | "jag" | "vi")
        && intent(next.key())
        && after.get(2).is_some_and(|w| {
            !matches!(w.key(), "to" | "att") || (!w.pause() && !w.raw.ends_with(['.', '!', '?']))
        })
        && before[1..].iter().all(|w| {
            intent(w.key())
                || matches!(
                    w.key(),
                    "was" | "were" | "going" | "to" | "the" | "a" | "an" | "att" | "en" | "ett"
                )
        })
}

fn negative(s: &str) -> bool {
    s.ends_with("n't")
        || s.ends_with("n’t")
        || matches!(
            s,
            "no" | "not" | "never" | "inte" | "aldrig" | "ingen" | "inget" | "inga" | "nej"
        )
}

fn cue(words: &[Word]) -> Option<usize> {
    const CUES: &[&[&str]] = &[
        &["no", "i", "mean"],
        &["no", "make", "that"],
        &["sorry", "i", "mean"],
        &["nej", "jag", "menar"],
        &["eller", "rättare", "sagt"],
        &["actually", "no"],
        &["no", "wait"],
        &["no", "sorry"],
        &["scratch", "that"],
        &["make", "that"],
        &["i", "mean"],
        &["or", "rather"],
        &["jag", "menar"],
        &["eller", "snarare"],
        &["rättare", "sagt"],
        &["nej", "vänta"],
        &["nej", "förresten"],
        &["eller", "nej"],
        &["no"],
        &["sorry"],
        &["nej"],
        &["förlåt"],
    ];
    CUES.iter().find_map(|cue| {
        (words.len() > cue.len()
            && words
                .iter()
                .map(Word::key)
                .take(cue.len())
                .eq(cue.iter().copied()))
        .then_some(cue.len())
    })
}

fn modifier(word: &str) -> bool {
    const STARTS: &[&str] = &[
        "at", "in", "on", "for", "after", "before", "about", "with", "this", "by", "i", "på",
        "för", "efter", "före", "om", "med", "klockan", "vid", "innan",
    ];
    STARTS.contains(&word)
}

/// A correction can restate the whole phrase ("send it to Ada, no wait,
/// send it to Grace") or just change a value ("five, sorry, six").
fn correction(words: &mut [Word], before: &str) -> Option<usize> {
    let end = words.iter().take(6).position(|w| w.pause())?;
    let dash = words[end].dash();
    let mut start = end + 1;
    if words.get(start)?.dash() {
        start += 1;
    }
    let length = cue(&words[start..])?;
    let mut at = start + length;
    // "Red, no blue" and "actually no one" are negations.
    if matches!(words[at - 1].key(), "no" | "nej") && !words[at - 1].pause() && !words[at].dash() {
        return None;
    }
    at += usize::from(words[at].dash());
    let old = &words[..end + usize::from(!dash)];
    if old.is_empty()
        || old.iter().any(|w| negative(w.key()))
        || before
            .rsplit([',', '.', '!', '?', ';', '\n'])
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .rev()
            .take(6)
            .any(|s| negative(&s.to_lowercase()))
    {
        return None;
    }
    let new = &words[at..];
    let prefix = old
        .iter()
        .zip(new)
        .take_while(|(a, b)| a.key == b.key)
        .count();
    if prefix == old.len() {
        return None;
    }
    let mut value = at + prefix;
    if prefix == 0 {
        if let [verb, it, ..] = new {
            if matches!(
                (verb.key(), it.key()),
                ("make", "it") | ("gör", "den") | ("gör", "det")
            ) {
                value += 2;
                at += 2;
            }
        }
    }
    let (a, b) = (&old[prefix], words.get(value)?);
    // The same unit or noun must follow both values.
    let tail = &old[prefix + 1..];
    if tail.len() > 2
        || !tail
            .iter()
            .map(Word::key)
            .eq(words[value + 1..].iter().take(tail.len()).map(Word::key))
    {
        return None;
    }
    // A repeated preposition ("in the bag, sorry, in the box") or an
    // identical noun after two adjectives provides a second clue.
    let lead = &old[..prefix];
    let article = lead.last().is_some_and(|w| {
        matches!(
            w.key(),
            "the" | "a" | "an" | "den" | "det" | "en" | "ett" | "de"
        )
    });
    let place = lead
        .iter()
        .rev()
        .nth(usize::from(article))
        .is_some_and(|w| {
            matches!(
                w.key(),
                "to" | "from" | "in" | "on" | "at" | "till" | "från" | "i" | "på" | "vid" | "hos"
            )
        });
    let named = |w: &Word| w.raw.starts_with(char::is_uppercase) && w.key.len() > 1;
    let explicit = length > 1
        && matches!(
            words[start].key(),
            "no" | "nej" | "eller" | "actually" | "scratch"
        );
    let edit = explicit
        || matches!(words[start].key(), "sorry" | "förlåt" | "no" | "nej")
        || (article && !tail.is_empty() && length > 1);
    let complete = b.pause() || words.get(value + 1).is_none_or(|w| modifier(w.raw));
    let fits = edit && ((place && tail.is_empty() && complete) || (article && !tail.is_empty()));
    let name_change = explicit
        && tail.is_empty()
        && named(a)
        && named(b)
        && (words.len() == value + 1 || b.pause());
    let word_change = (fits || name_change)
        && [a, b].iter().all(|w| {
            w.key.chars().all(char::is_alphabetic)
                && !negative(w.key())
                && !matches!(
                    w.key(),
                    "i" | "we" | "jag" | "vi" | "you" | "du" | "the" | "and" | "och"
                )
        });
    if !word_change && !alternatives(a.key(), b.key()) {
        return None;
    }
    let last = value + tail.len();
    if let Some(next) = words.get(last + 1) {
        // A new subject can start a clause: "I like blue, I mean red is
        // fine too." The second colour does not replace the first.
        if prefix == 0
            && matches!(
                next.key(),
                "is" | "was" | "did" | "does" | "has" | "will" | "är" | "var" | "har" | "gjorde"
            )
        {
            return None;
        }
        // Close a parenthetical repair before a modifier. Leave list
        // separators, dates and clause boundaries alone.
        if modifier(next.raw) {
            words[last].raw = words[last].raw.trim_end_matches(',');
        }
    }
    Some(at)
}

/// Values that can unambiguously occupy the same slot in a sentence.
fn alternatives(a: &str, b: &str) -> bool {
    const GROUPS: &[&[&str]] = &[
        &[
            "january",
            "february",
            "march",
            "april",
            "may",
            "june",
            "july",
            "august",
            "september",
            "october",
            "november",
            "december",
            "januari",
            "februari",
            "mars",
            "maj",
            "juni",
            "juli",
            "augusti",
            "oktober",
        ],
        &["dark", "light", "mörk", "ljus", "mörkt", "ljust"],
        &[
            "old", "new", "gamla", "nya", "gammal", "ny", "gammalt", "nytt",
        ],
        &["staging", "production", "development"],
        &[
            "monday",
            "tuesday",
            "wednesday",
            "thursday",
            "friday",
            "saturday",
            "sunday",
            "today",
            "tomorrow",
            "yesterday",
            "måndag",
            "tisdag",
            "onsdag",
            "torsdag",
            "fredag",
            "lördag",
            "söndag",
            "idag",
            "imorgon",
            "igår",
        ],
        &[
            "red", "orange", "yellow", "green", "blue", "purple", "pink", "black", "white", "gray",
            "grey", "brown", "röd", "rött", "gul", "gult", "grön", "grönt", "blå", "blått", "lila",
            "rosa", "svart", "vit", "vitt", "grå", "grått",
        ],
        &[
            "left", "right", "top", "bottom", "up", "down", "höger", "vänster", "upp", "ner", "ned",
        ],
    ];
    fn number(s: &str) -> bool {
        const SMALL: &[&str] = &[
            "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "noll",
            "en", "ett", "två", "tre", "fyra", "fem", "sex", "sju", "åtta", "nio",
        ];
        SMALL.contains(&s)
            || (s.starts_with(|c: char| c.is_ascii_digit())
                && s.chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | ':' | '%')))
    }
    (number(a) && number(b) && a.ends_with('%') == b.ends_with('%'))
        || GROUPS
            .iter()
            .any(|group| group.contains(&a) && group.contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejoins_fragments_and_keeps_the_second_ending() {
        for (text, expected) in [
            ("We we should go.", "We should go."),
            ("I can I can send it now.", "I can send it now."),
            ("We should, we should leave.", "We should leave."),
            ("The door is, the door is open.", "The door is open."),
            (
                "If the lamp, if the lamp blinks, stop.",
                "If the lamp blinks, stop.",
            ),
            (
                "We can wait until, we can wait until May.",
                "We can wait until May.",
            ),
            ("Flytta, flytta den till höger.", "Flytta den till höger."),
            ("Jag har, jag har gjort det.", "Jag har gjort det."),
            ("Did you, did you leave?", "Did you leave?"),
            ("Turn the the light off.", "Turn the light off."),
            ("Can you, can you move it?", "Can you move it?"),
            (
                "Jag vill att jag vill att vi ses nu.",
                "Jag vill att vi ses nu.",
            ),
            ("I want to — I need to leave.", "I need to leave."),
            ("I was going to, I want to stay.", "I want to stay."),
            ("I wanted to— I need help.", "I need help."),
            ("Get us— get a copy.", "Get a copy."),
            ("Can you— are you there?", "Are you there?"),
            ("Exit with— exit the app.", "Exit the app."),
            ("Could you, can you send it?", "Can you send it?"),
            ("Kan du, skulle du kunna kolla?", "Skulle du kunna kolla?"),
            ("Send it to, forward it to Lee.", "Forward it to Lee."),
            ("If you open the, if you go there.", "If you go there."),
            ("The pri- print is ready.", "The print is ready."),
            ("Plea- plea- please close it.", "Please close it."),
            ("Jag ska hä- hä- hämta den.", "Jag ska hämta den."),
            ("Set the b- b- baseline.", "Set the baseline."),
            ("One. We, we can.\nVi vi kan.", "One. We can.\nVi kan."),
        ] {
            assert_eq!(clean(text), expected);
        }
    }

    #[test]
    fn takes_the_final_choice_only_with_an_explicit_edit() {
        for (text, expected) in [
            (
                "Change the button to blue, actually no, make it green.",
                "Change the button to green.",
            ),
            ("Use 12, sorry, 15 pixels.", "Use 15 pixels."),
            (
                "First. Use 12 pixels. Actually no, use 14 pixels.",
                "First. Use 14 pixels.",
            ),
            (
                "Select the red button. Scratch that. Select the blue button.",
                "Select the blue button.",
            ),
            (
                "Boka två rum. Nej, förresten, boka tre rum.",
                "Boka tre rum.",
            ),
            ("Use 12, no, make that 14 pixels.", "Use 14 pixels."),
            ("Try the tall jar, no, the small jar.", "Try the small jar."),
            (
                "We left it in the bag, sorry, in the box.",
                "We left it in the box.",
            ),
            (
                "Vi ses vid ån, nej, vid bron innan lunch.",
                "Vi ses vid bron innan lunch.",
            ),
            (
                "Ta den vita bilen, nej, den gröna bilen.",
                "Ta den gröna bilen.",
            ),
            (
                "Book Monday, no, Tuesday, at five.",
                "Book Tuesday at five.",
            ),
            (
                "Set it to red, sorry, blue, for the demo.",
                "Set it to blue for the demo.",
            ),
            (
                "Möt oss på fredag, nej, lördag, i parken.",
                "Möt oss på lördag i parken.",
            ),
            (
                "Use blue, no, red, white and green.",
                "Use red, white and green.",
            ),
            ("We met in May, sorry, in June.", "We met in June."),
            ("Skicka till Alex, förlåt, till Kim.", "Skicka till Kim."),
            (
                "Get 12 red apples, sorry, 15 red apples.",
                "Get 15 red apples.",
            ),
            ("The left, I mean right corner.", "The right corner."),
            (
                "Remind me in 5 minutes, no, 10 minutes.",
                "Remind me in 10 minutes.",
            ),
            (
                "Let's meet on Monday, no, on Tuesday.",
                "Let's meet on Tuesday.",
            ),
            ("Vi ses på torsdag, nej, fredag.", "Vi ses på fredag."),
            ("Blå — nej — grön.", "Grön."),
            (
                "Meet for 30 seconds, scratch that, 60 seconds.",
                "Meet for 60 seconds.",
            ),
            (
                "Use the left column, I mean the right column.",
                "Use the right column.",
            ),
            (
                "Mail it to Ada, no wait, mail it to Grace.",
                "Mail it to Grace.",
            ),
            (
                "Skicka det till Per, eller nej, till Mia.",
                "Skicka det till Mia.",
            ),
        ] {
            assert_eq!(clean(text), expected);
        }
    }

    #[test]
    fn distinguishes_requests_from_video_titles() {
        assert_eq!(
            clean("I want YouTube show me the file."),
            "I want you to show me the file."
        );
        assert_eq!(
            clean("I would like YouTube create a folder."),
            "I would like you to create a folder."
        );
        for s in [
            "I want YouTube Music.",
            "I want YouTube to show me the file.",
            "I want YouTube show recommendations.",
            "I want YouTube Create to work.",
            "I want YouTube.",
            "Watch the YouTube show this week.",
        ] {
            assert_eq!(clean(s), s);
        }
    }

    #[test]
    fn leaves_meaningful_repetition_and_uncertain_corrections_alone() {
        for text in [
            "It gets faster and faster and cheaper.",
            "The price is going up, up, up!",
            "I love you, I love you.",
            "Thank you, thank you so much!",
            "Yes I can, yes I can.",
            "I can, I can, I promise.",
            "You and I, you and I.",
            "You and I, you and I can win.",
            "Stop, stop the car!",
            "I get it, I get it now.",
            "Move, move, move!",
            "Följer du med med tåget?",
            "My, my, what a surprise.",
            "If I touch it, it wakes up.",
            "We had had enough.",
            "We need red, no blue lights.",
            "The answer is not blue, no, red.",
            "I don’t want it in the bag, sorry, in the box.",
            "Listen to me, no, to be clear, wait.",
            "No— nobody knew.",
            "The rec- rec-",
            "They sell pre- and post-war items.",
            "We need Plan A, a backup.",
            "It ended after World War I, I think.",
            "The The played last night.",
            "I have back to back to back meetings.",
            "I want to, I need to, but I can't.",
            "Hon som som barn bodde i Lund är min granne.",
            "We invited Anna, actually no, Erik did.",
            "I like blue, I mean red is fine too.",
            "I like Monday, I mean Tuesday was busy.",
            "Use 12 pixels. Actually no, use 14 points.",
            "Try Monday at 5. Actually no, try Friday at 6.",
            "Don't use red. Actually no, don't use blue.",
            "Set it to blue. Scratch that. Leave the room.",
            "Call at 5.\nActually no, call at 6.",
            "He said no, I mean no.",
            "She said that that works.",
            "I promise you you will get it.",
            "There were two, actually no one could tell.",
            "I wrote to Tom, I mean I tried to.",
            "If he didn't open the, if he went home.",
            "If he didn’t open the, if he went home.",
            "Move it 3 inches, sorry, 4 feet.",
            "Keep ‘a the the example’ and 'we we' literal.",
            "It's very — very important.",
            "For us— for the team.",
            "We should get us, get a copy.",
            "What I mean is green.",
            "Ta det, det är bra.",
            "Lägg till 10%, nej 13 poster.",
            "Say \"the the\" and write `we we`.",
            "I\nI want this.",
            "I do not want to, I want to go later.",
            "I want to, I don't know.",
            "Go —",
            "A, no —",
            "A — B.",
            "No, no, leave it!",
            "Open the PR, don't merge it.",
            "Set it to 10- 100.",
        ] {
            assert_eq!(clean(text), text);
        }
    }
}

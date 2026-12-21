//! Restore names the recognizer split into ordinary words. Build the
//! index during the hold. Matching at release only visits up to six words.

use crate::text::spoken_words;
use std::collections::HashMap;

type Index = HashMap<String, Option<String>>;

#[derive(Default)]
pub struct Names {
    forms: Index,
    learned: Index,
    longest: usize,
    from_screen: bool,
}

fn compact(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Two different spellings for the same sound cancel each other out.
fn register(index: &mut Index, key: String, name: &str) {
    index
        .entry(key)
        .and_modify(|old| {
            if old.as_deref() != Some(name) {
                *old = None;
            }
        })
        .or_insert_with(|| Some(name.to_owned()));
}

impl Names {
    pub fn new<'a>(terms: impl Iterator<Item = &'a str>) -> Self {
        let mut names = Self::default();
        for name in terms {
            if name.len() > 64
                || !name.chars().any(char::is_alphabetic)
                || !name
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '.' | '-'))
                || !name.starts_with(char::is_alphanumeric)
                || !name.ends_with(char::is_alphanumeric)
            {
                continue;
            }
            let key = compact(name);
            if key.len() < 3 && !key.ends_with(|c: char| c.is_ascii_digit()) {
                continue;
            }
            names.insert(key, name);
            if let Some(stem) = name.strip_suffix("ctl").filter(|stem| stem.len() >= 3) {
                names.insert(format!("{}control", compact(stem)), name);
            }
            if name.contains('.') {
                for dot in ["dot", "punkt"] {
                    names.insert(compact(&name.replace('.', dot)), name);
                }
            }
        }
        names
    }

    pub fn screen<'a>(terms: impl Iterator<Item = &'a str>) -> Self {
        Self {
            from_screen: true,
            ..Self::new(terms)
        }
    }

    /// Case matters for personal corrections. A corrected "Rose" must not
    /// rewrite the verb in "prices rose".
    pub fn heard(&mut self, heard: String, term: &str) {
        register(&mut self.learned, heard, term);
    }

    /// An on-screen variant must not override an explicit spelling.
    pub fn protect(&mut self, name: &str) {
        self.forms.remove(&compact(name));
    }

    fn insert(&mut self, key: String, name: &str) {
        self.longest = self.longest.max(key.len());
        register(&mut self.forms, key, name);
    }

    pub fn apply(&self, text: &str) -> String {
        if self.forms.is_empty() && self.learned.is_empty() {
            return text.to_owned();
        }
        let tokens: Vec<_> = spoken_words(text).collect();
        let mut out = String::with_capacity(text.len());
        let mut rest = tokens.as_slice();
        let mut key = String::with_capacity(self.longest);
        let mut heard = String::new();
        while let Some(&(space, first, _)) = rest.first() {
            out.push_str(space);
            key.clear();
            heard.clear();
            let mut best = None;
            for (i, &(gap, word, quoted)) in rest.iter().take(6).enumerate() {
                if quoted || (i > 0 && gap != " ") || word.len() > 80 {
                    break;
                }
                let core = word.trim_end_matches(['.', ',', ';', ':', '?', '!']);
                let letters = if i > 0 {
                    core.strip_prefix('.').unwrap_or(core)
                } else {
                    core
                };
                // Neither a path, flag nor the inside of a compound is speech.
                if letters.is_empty() || !letters.chars().all(char::is_alphanumeric) {
                    break;
                }
                if !self.learned.is_empty() && i < 4 {
                    if i > 0 {
                        heard.push(' ');
                    }
                    heard.push_str(core);
                    if let Some(Some(name)) = self.learned.get(&heard) {
                        best = Some((i + 1, name, &word[core.len()..]));
                    }
                }
                if let Some(d) = digit_after_letter(i, first, core) {
                    key.push(d);
                } else {
                    key.extend(letters.chars().flat_map(char::to_lowercase));
                }
                if key.len() > self.longest && (self.learned.is_empty() || i >= 3) {
                    break;
                }
                if let Some(Some(name)) = self.forms.get(&key) {
                    if spelling_match(name, first, core, i, self.from_screen) {
                        best = Some((i + 1, name, &word[core.len()..]));
                    }
                }
                if core.len() < word.len() {
                    break;
                }
            }
            if let Some((n, name, tail)) = best {
                out.push_str(name);
                out.push_str(tail);
                rest = &rest[n..];
                if tail.is_empty() {
                    if let Some((" ", mark @ ("," | "." | "?" | "!"), false)) =
                        rest.first().copied()
                    {
                        out.push_str(mark);
                        rest = &rest[1..];
                    }
                }
            } else {
                out.push_str(first);
                rest = &rest[1..];
            }
        }
        out
    }
}

fn spelling_match(name: &str, first: &str, last: &str, index: usize, from_screen: bool) -> bool {
    let camel = |s: &str| s.chars().skip(1).any(char::is_uppercase);
    let numbered = name.chars().any(|c| c.is_ascii_digit());
    if last.starts_with('.') && !name.ends_with(last) {
        return false;
    }
    // A single ordinary word like "wise" is weak evidence of a name.
    if index == 0 {
        return name.contains('.')
            || (last.starts_with(char::is_uppercase)
                && ((camel(name) && name.chars().any(char::is_lowercase)) || camel(last))
                && name.starts_with(char::is_uppercase));
    }
    if numbered {
        // "Plan B two weeks later" is not about cell B2.
        return !(matches!(first, "A" | "I" | "a" | "i") || (from_screen && name.len() <= 2));
    }
    if name.contains('.') || name.contains('-') {
        return true;
    }
    let pronounced_as_name = first.starts_with(char::is_uppercase)
        && last.starts_with(char::is_uppercase)
        || camel(first)
        || camel(last);
    if pronounced_as_name {
        return true;
    }
    // On-screen labels alone must never turn "linked in" into LinkedIn.
    if from_screen {
        return false;
    }
    if name.starts_with(char::is_lowercase) && camel(name) {
        return true;
    }
    if name.ends_with("ctl") && last.eq_ignore_ascii_case("control") {
        return true;
    }
    // With an explicit dictionary spelling also allow a split compound,
    // but never absorb an article, conjunction or common time expression.
    index == 1
        && first.len() >= 3
        && last.len() >= 3
        && name.len() >= 7
        && name.starts_with(char::is_uppercase)
        && !name.contains(' ')
        && !matches!(
            first.to_lowercase().as_str(),
            "the" | "can" | "for" | "and" | "one" | "every" | "any" | "ett" | "den" | "det" | "som"
        )
        && !matches!(
            last.to_lowercase().as_str(),
            "day" | "time" | "week" | "month" | "year" | "dag" | "tid"
        )
}

fn digit_after_letter(index: usize, first: &str, word: &str) -> Option<char> {
    if index != 1
        || first.len() != 1
        || !first.starts_with(char::is_uppercase)
        || matches!(first, "A" | "I")
    {
        return None;
    }
    Some(match word.to_ascii_lowercase().as_str() {
        "zero" | "noll" => '0',
        "one" | "ett" => '1',
        "two" | "två" => '2',
        "three" | "tre" => '3',
        "four" | "fyra" => '4',
        "five" | "fem" => '5',
        "six" | "sex" => '6',
        "seven" | "sju" => '7',
        "eight" | "åtta" => '8',
        "nine" | "nio" => '9',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_spoken_spellings_and_preserves_punctuation() {
        let names = Names::new(["OpenAI", "ABC.md", "V3 Studio", "FooBar"].into_iter());
        assert_eq!(
            names.apply("Open AI, ABC dot MD, Foo Bar?"),
            "OpenAI, ABC.md, FooBar?"
        );
        assert_eq!(
            names.apply("See abc .md and V three studio."),
            "See ABC.md and V3 Studio."
        );
        assert_eq!(
            names.apply("Öppna V tre Studio och ABC punkt MD!"),
            "Öppna V3 Studio och ABC.md!"
        );
        assert_eq!(names.apply("Read abc .md ?"), "Read ABC.md?");
    }

    #[test]
    fn screen_labels_do_not_compact_ordinary_phrases() {
        let screen = Names::screen(["LinkedIn", "FaceTime", "OneNote", "B2", "OpenAI"].into_iter());
        for s in [
            "This was linked in the notes.",
            "Have some face time.",
            "I made one note.",
            "Plan B two weeks later.",
        ] {
            assert_eq!(screen.apply(s), s);
        }
        assert_eq!(screen.apply("Open AI"), "OpenAI");
        let dictionary = Names::new(["Papertrail", "dockctl"].into_iter());
        assert_eq!(
            dictionary.apply("Try paper trail and dock control."),
            "Try Papertrail and dockctl."
        );
    }

    #[test]
    fn does_not_guess_between_spellings_or_cross_boundaries() {
        let names = Names::new(
            [
                "FooBar", "Foo.Bar", "Wise", "IT", "OpenAI", "CAN", "A1", "Everyday",
            ]
            .into_iter(),
        );
        for s in [
            "Foo bar",
            "Open. AI",
            "Do not change \"my Open AI example\" here.",
            "echo --OpenAI",
            "Open-AI",
            ".OpenAI",
            "Open .AI",
            "Open AI.com",
            "Can you call every day?",
            "A one hour call.",
            "A 1 hour call.",
            "Open\nAI",
            "Open AI's",
            "It's wise to use it.",
            "file/openai.txt",
            "open AI-tools",
            "`open AI`",
            "Open AIKit",
            "https://open.ai/",
        ] {
            assert_eq!(names.apply(s), s);
        }
    }
}

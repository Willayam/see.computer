//! Transcript cleanup and the non-empty, trimmed text the app pastes.

/// Both engines remove hesitation before matching spoken numbers and phrases.
pub fn tidy(raw: &str, lexicon: &crate::boost::Lexicon) -> String {
    let words = crate::filler::strip(raw);
    lexicon.spell(&crate::numbers::normalise(&words))
}

/// Splits into words, each carrying the whitespace that came before it, so the
/// original spacing survives everywhere the pass does not touch.
pub(crate) fn words(text: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut rest = text;
    std::iter::from_fn(move || {
        let split = rest.find(|c: char| !c.is_whitespace())?;
        let (space, tail) = rest.split_at(split);
        let end = tail.find(char::is_whitespace).unwrap_or(tail.len());
        let (word, remainder) = tail.split_at(end);
        rest = remainder;
        Some((space, word))
    })
}

/// A quoted example or a code span can include the very disfluencies we
/// normally remove. Apostrophes inside words do not start quotations.
pub(crate) fn spoken_words(text: &str) -> impl Iterator<Item = (&str, &str, bool)> {
    let mut closing = None;
    words(text).map(move |(space, word)| {
        if space.contains('\n') {
            closing = None;
        }
        let mut rest = word;
        if closing.is_none() {
            closing = match word.chars().next() {
                Some('“') => Some('”'),
                Some('‘') => Some('’'),
                Some(c @ ('"' | '\'' | '`')) => Some(c),
                _ => None,
            };
            if closing.is_some() {
                rest = &word[word.chars().next().unwrap().len_utf8()..];
            }
        }
        let quoted = closing.is_some();
        if closing.is_some_and(|end| {
            rest.trim_end_matches(['.', ',', '?', '!', ':', ';', ')'])
                .ends_with(end)
        }) {
            closing = None;
        }
        (space, word, quoted)
    })
}

pub(crate) fn push_capitalised(out: &mut String, word: &str) {
    // The recognizer may already have supplied the case of a product name.
    if word.chars().skip(1).any(char::is_uppercase) {
        out.push_str(word);
        return;
    }
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
        None => out.push_str(word),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Text(String);

impl Text {
    pub fn parse(raw: impl Into<String>) -> Option<Text> {
        let text = raw.into().trim().to_owned();
        (!text.is_empty()).then_some(Text(text))
    }

    /// Only edit restarts once the full dictation has arrived. Meeting segments
    /// and partial previews still describe the words as spoken.
    pub fn for_dictation(self) -> Self {
        Self(crate::repair::clean(self.as_str()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn literal(raw: String) -> Text {
        Text(raw)
    }

    /// Dictated sentences land mid-document; a trailing space keeps the next
    /// one from gluing onto this one.
    pub fn followed_by_space(mut self) -> Text {
        self.0.push(' ');
        self
    }
}

pub fn stray_letter(text: &str) -> bool {
    let text = text.trim_end_matches(|ch: char| ch.is_ascii_punctuation());
    text.chars().count() == 1 && text.chars().all(char::is_alphabetic)
}

#[cfg(test)]
mod tests {
    use super::Text;

    #[test]
    fn dictation_cleans_pauses_before_numbers_names_and_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vocabulary.md");
        std::fs::write(&path, "- OpenAI\n- zul vek -> Zylvok\n").unwrap();
        let lexicon = crate::boost::Lexicon::load(path);
        for (raw, expected) in [
            (
                "Give it two hours, uh, tonight.",
                "Give it two hours tonight.",
            ),
            (
                "Öh, vi ses på, eh, måndag, nej, tisdag.",
                "Vi ses på tisdag.",
            ),
            ("Can you, uh, can you open Open AI?", "Can you open OpenAI?"),
            ("Uh, send zul um vek twenty percent.", "Send Zylvok 20%."),
            (
                "Use the gr- gr- gray one, ah, please.",
                "Use the gray one, please.",
            ),
            (
                "Keep “um and twenty five” as written.",
                "Keep “um and twenty five” as written.",
            ),
        ] {
            let cleaned = Text::parse(super::tidy(raw, &lexicon))
                .unwrap()
                .for_dictation();
            assert_eq!(cleaned.as_str(), expected, "{raw}");
        }
        assert!(Text::parse(super::tidy("Uhm. Ah, uh.", &lexicon)).is_none());
    }

    #[test]
    fn text_is_trimmed_and_non_empty() {
        assert_eq!(
            Text::parse("  hello \n").map(|text| text.0),
            Some("hello".to_owned())
        );
        assert!(Text::parse("  ").is_none());
    }
}

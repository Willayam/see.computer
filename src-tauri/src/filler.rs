//! Dropping the sounds you make while thinking.
//!
//! The streaming recognizer often returns both commas in "the, um, title".
//! Parakeet usually returns "the um title". Remove the pause in either form.
//! Hedges such as "actually" and "like", the Swedish word "er", and quoted
//! sounds can carry meaning.

use crate::text::{push_capitalised, spoken_words};

/// Removes hesitation sounds, then closes the gap they leave.
///
/// Returns an empty string when the whole utterance was a hum, which the caller
/// reads as nothing heard.
pub fn strip(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut capitalise_next = false;
    let mut words = spoken_words(text).peekable();
    let mut indent = None;
    while let Some((space, word, quoted)) = words.next() {
        if space.contains('\n') {
            indent = Some(space);
        }
        if !quoted
            && is_filler(word, &out)
            && !spoken_deliberately(&out, word, words.peek().map(|w| w.1))
        {
            // A recognizer can set off a pause with separate dashes. Keep
            // an unmatched dash, since it can also mark a restart.
            if out.ends_with(['—', '–'])
                && (word.ends_with(['—', '–'])
                    || words
                        .next_if(|(gap, next, _)| !gap.contains('\n') && matches!(*next, "—" | "–"))
                        .is_some())
            {
                out.pop();
                if out.ends_with(' ') {
                    out.pop();
                }
            }
            // The filler was carrying the sentence's capital letter. Whichever
            // word takes its place has to carry it instead.
            let starts = indent.is_some() || opens_a_sentence(&out);
            // Some engines put the punctuation in its own token.
            let mark = words
                .next_if(|(gap, next, _)| {
                    !gap.contains('\n') && matches!(*next, "," | "." | "!" | "?" | "…")
                })
                .map_or(word, |(_, next, _)| next);
            capitalise_next |= starts;
            let end = mark
                .chars()
                .next_back()
                .filter(|c| matches!(c, '.' | '?' | '!'));
            if !starts
                && out.ends_with(',')
                && (end.is_some()
                    || words.peek().is_none()
                    || !keep_comma(&out, words.peek().map(|w| w.1)))
            {
                out.pop();
            }
            if let Some(c) = end {
                if !starts && !mark.ends_with("...") {
                    out.push(c);
                }
            }
            continue;
        }
        out.push_str(indent.take().unwrap_or(space));
        if std::mem::take(&mut capitalise_next) {
            push_capitalised(&mut out, word);
        } else {
            out.push_str(word);
        }
    }
    out.trim().to_owned()
}

/// Drop a pause inside a phrase, but preserve list separators. Commas
/// between names can change who the recipient is.
fn keep_comma(out: &str, next: Option<&str>) -> bool {
    const INCOMPLETE: &[&str] = &[
        "the", "a", "an", "to", "of", "with", "for", "from", "and", "or", "i", "we", "you", "they",
        "it", "is", "was", "can", "should", "have", "need", "want", "my", "your", "our", "their",
        "very", "really", "that", "this", "en", "ett", "den", "det", "att", "och", "för", "med",
        "till", "jag", "du", "vi", "de", "är", "var", "kan", "ska", "har", "vill", "at", "in",
        "on", "by", "på", "hos", "från", "av", "utan", "om", "ur", "mot", "be", "are", "been",
        "were", "take", "takes", "took", "put", "add", "give", "send", "move", "use", "spare",
        "extra", "vara", "varit", "bli", "tar", "tog", "lägg", "sätt", "skicka", "flytta",
        "använd", "would", "could", "will", "must", "but", "because", "couldn't", "might", "men",
        "kunde", "skulle", "måste", "borde",
    ];
    const CONTINUATION: &[&str] = &[
        "up", "down", "back", "there", "tonight", "today", "tomorrow", "the", "a", "an", "here",
        "before", "after", "at", "in", "on", "to", "is", "was", "are", "that", "upp", "ner", "här",
        "där", "idag", "imorgon", "är", "var", "att", "unless", "about",
    ];
    let next = next
        .unwrap_or_default()
        .trim_end_matches([',', '.', '?', '!']);
    let before = out
        .trim_end_matches(',')
        .split_whitespace()
        .next_back()
        .unwrap_or_default();
    // An introductory clause may end on a pronoun.
    let intro = matches!(before, "it" | "them" | "that" | "den" | "det")
        && out
            .trim_end_matches(',')
            .rsplit(['.', '!', '?', ',', '\n'])
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .next()
            .is_some_and(|w| {
                matches!(
                    w.to_lowercase().as_str(),
                    "before" | "after" | "when" | "if" | "once" | "när" | "om" | "innan"
                )
            });
    if intro
        || matches!(next, "but" | "so" | "please" | "though" | "men" | "så")
        || matches!(
            before.to_lowercase().as_str(),
            "well" | "yes" | "no" | "okay" | "ja" | "nej" | "okej"
        )
    {
        return true;
    }
    !INCOMPLETE.contains(&before.to_lowercase().as_str())
        && !["'ll", "’ll", "'ve", "’ve", "'re", "’re"]
            .iter()
            .any(|suffix| before.ends_with(suffix))
        && !CONTINUATION.contains(&next)
        && !(next.len() > 4 && next.starts_with(char::is_lowercase) && next.ends_with("ed"))
}

fn spoken_deliberately(before: &str, word: &str, next: Option<&str>) -> bool {
    // Swedish "Äh, strunt i det" dismisses a thought. An unquoted
    // mention of a sound can also be the object of "said" or "says".
    if matches!(word, "Äh," | "Äh!") && matches!(next, Some("strunt" | "glöm" | "skit" | "sluta"))
    {
        return true;
    }
    let previous = before.split_whitespace().next_back().unwrap_or_default();
    before.ends_with("the word")
        || before.ends_with("the sound")
        || matches!(previous, "ordet" | "ljudet")
        || (word.ends_with(char::is_alphabetic)
            && matches!(previous, "said" | "says" | "saying" | "sa" | "säger")
            && matches!(
                next,
                Some(
                    "after" | "before" | "again" | "instead" | "twice" | "efter" | "före" | "igen"
                )
            ))
}

fn is_filler(word: &str, preceding: &str) -> bool {
    // Only trim speech punctuation. A quoted or backticked sound can be the
    // subject of the sentence. An internal hyphen keeps "Mm-hmm" intact.
    let core = word.trim_matches(['.', ',', '?', '!', ':', ';', '…', '(', ')', '–', '—']);
    // Keep acronyms, the battery unit "5 Ah", and a question tag.
    if (core.len() > 1 && core.chars().all(char::is_uppercase))
        || (core == "Ah" && preceding.ends_with(|c: char| c.is_ascii_digit()))
        || (!preceding.is_empty() && word == "eh?")
    {
        return false;
    }
    // A prolonged sound may stretch either letter, as in "uuh" or "ahhh".
    let mut chars = core.chars().flat_map(char::to_lowercase);
    let Some(first) = chars.next() else {
        return false;
    };
    let second = chars.find(|c| *c != first);
    match (first, second) {
        ('u' | 'h', Some('m')) => chars.all(|c| c == 'm'),
        ('a', Some('h')) => chars.all(|c| c == 'h'),
        ('u' | 'e' | 'ö' | 'ä', Some('h')) => chars.skip_while(|&c| c == 'h').all(|c| c == 'm'),
        ('e', Some('r')) => chars.find(|&c| c != 'r') == Some('m') && chars.all(|c| c == 'm'),
        _ => false,
    }
}

/// Keep the narrower rules used by timecoded meeting and timeline text.
/// They drop um, uh and hm without changing a preceding list separator.
pub fn captions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut capital = false;
    for (space, word) in crate::text::words(text) {
        let core = word.trim_matches(|c: char| !c.is_alphanumeric());
        let mut chars = core.chars().flat_map(char::to_lowercase);
        let filler = match (chars.next(), chars.next()) {
            (Some('u' | 'h'), Some('m')) => chars.all(|c| c == 'm'),
            (Some('u'), Some('h')) => chars.all(|c| c == 'h'),
            _ => false,
        };
        if filler {
            capital |= opens_a_sentence(&out) && word.starts_with(char::is_uppercase);
            continue;
        }
        out.push_str(space);
        if std::mem::take(&mut capital) {
            let mut chars = word.chars();
            out.extend(chars.next().into_iter().flat_map(char::to_uppercase));
            out.push_str(chars.as_str());
        } else {
            out.push_str(word);
        }
    }
    out.trim().to_owned()
}

fn opens_a_sentence(out: &str) -> bool {
    match out.trim_end().chars().next_back() {
        None => true,
        Some(c) => matches!(c, '.' | '!' | '?'),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_hesitation_and_closes_the_gap() {
        assert_eq!(
            strip("It should um lead into the section"),
            "It should lead into the section"
        );
    }

    #[test]
    fn keeps_list_separators_and_acronyms() {
        for (raw, expected) in [
            (
                "We need apples, um, pears and milk.",
                "We need apples, pears and milk.",
            ),
            (
                "Invite Anna, um, Erik and Lisa.",
                "Invite Anna, Erik and Lisa.",
            ),
            (
                "Bjud in Anna, öh, Erik och Lisa.",
                "Bjud in Anna, Erik och Lisa.",
            ),
            ("I work in ERM.", "I work in ERM."),
            ("It's cold, eh?", "It's cold, eh?"),
        ] {
            assert_eq!(strip(raw), expected);
        }
    }

    #[test]
    fn timecoded_text_keeps_the_original_filler_rules() {
        assert_eq!(captions("Um, ah, over, um, there."), "Ah, over, there.");
        assert_eq!(captions("uh listen, eh, now."), "listen, eh, now.");
        assert_eq!(captions("Um. Hm. Uh."), "");
    }

    #[test]
    fn drops_a_run_of_them() {
        assert_eq!(
            strip("kind of um uh making it smaller"),
            "kind of making it smaller"
        );
        assert_eq!(strip("Ähm, uuuh, aaah, gå nu."), "Gå nu.");
    }

    #[test]
    fn drops_ah_and_ahh_but_keeps_whole_words() {
        assert_eq!(strip("Ah, go ahh ahead. Aha!"), "Go ahead. Aha!");
        assert_eq!(strip("Ah-ha, 5 Ah or 5Ah."), "Ah-ha, 5 Ah or 5Ah.");
    }

    #[test]
    fn drops_both_sides_of_a_pause() {
        assert_eq!(
            strip("Move the, um, caption, uh, up."),
            "Move the caption up."
        );
        assert_eq!(strip("Uhm , put it, erm , there."), "Put it there.");
        assert_eq!(strip("Öhm, är det, eh, er tur?"), "Är det er tur?");
        assert_eq!(strip("Vi ses på, eh, måndag."), "Vi ses på måndag.");
        assert_eq!(strip("Meet me at, um, work."), "Meet me at work.");
        assert_eq!(
            strip("When you find it, uh, call me."),
            "When you find it, call me."
        );
        assert_eq!(
            strip("Lägg, öh, nyckeln på bordet."),
            "Lägg nyckeln på bordet."
        );
        assert_eq!(strip("Well, uh, hmm, yes."), "Well, yes.");
        assert_eq!(strip("Take the — uh — second one."), "Take the second one.");
        assert_eq!(strip("Try this— um— one."), "Try this one.");
        assert_eq!(strip("— Uh —"), "");
    }

    #[test]
    fn keeps_sentence_endings_but_not_a_trailing_comma() {
        assert_eq!(strip("Is this it, uh?"), "Is this it?");
        assert_eq!(strip("Ship it, um."), "Ship it.");
        assert_eq!(strip("Ship it, um,"), "Ship it");
        assert_eq!(strip("Um , uh ."), "");
    }

    #[test]
    fn preserves_literal_sounds_and_identifiers() {
        let s = "Keep “um” and `uh` in the hmm.txt file under /ah.";
        assert_eq!(strip(s), s);
        assert_eq!(strip("It's uh-huh, not uh-oh."), "It's uh-huh, not uh-oh.");
        for text in [
            "He said um before each answer.",
            "She repeated the word uh.",
            "Äh, strunt i det.",
            "Keep “a long um or ah” in the notes.",
            "He wrote 'I, uh, forgot' yesterday.",
            "Say \"keep um and uh\" again.",
            "Run `echo um ah` in the shell.",
        ] {
            assert_eq!(strip(text), text);
        }
        assert_eq!(
            strip("It's uh, “an um sound”, ah, right?"),
            "It's “an um sound”, right?"
        );
    }

    #[test]
    fn preserves_newlines_brand_case_and_clause_commas() {
        assert_eq!(
            strip("First line\n  Um, second line."),
            "First line\n  Second line."
        );
        assert_eq!(strip("Uh, iOS or, um, macOS?"), "iOS or macOS?");
        assert_eq!(strip("I would, um, but I can't."), "I would, but I can't.");
        assert_eq!(strip("uh, yes, please."), "Yes, please.");
    }

    #[test]
    fn takes_the_comma_with_it() {
        assert_eq!(strip("Well, um, that's uh fine"), "Well, that's fine");
    }

    #[test]
    fn hands_the_capital_to_the_next_word() {
        assert_eq!(
            strip("Um and I think you should try"),
            "And I think you should try"
        );
        assert_eq!(
            strip("One is interesting. Um and I think so too"),
            "One is interesting. And I think so too"
        );
    }

    #[test]
    fn leaves_a_sentence_that_already_starts_capitalised() {
        assert_eq!(
            strip("Um I think for me to release this"),
            "I think for me to release this"
        );
    }

    #[test]
    fn a_whole_utterance_of_humming_comes_back_empty() {
        assert_eq!(strip("Hmm."), "");
        assert_eq!(strip("Hm. Um, uh."), "");
    }

    #[test]
    fn spares_words_that_merely_contain_one() {
        for word in ["thumb", "uhoh", "human", "hummus", "umbrella"] {
            assert_eq!(strip(word), word);
        }
    }

    #[test]
    fn spares_the_affirmative_mm_hmm() {
        assert_eq!(strip("Mm-hmm."), "Mm-hmm.");
    }

    #[test]
    fn spares_er_because_swedish_needs_it() {
        assert_eq!(strip("Det är er tur"), "Det är er tur");
    }

    #[test]
    fn spares_the_hedges_it_is_not_here_to_judge() {
        let said = "It's like actually basically fine";
        assert_eq!(strip(said), said);
    }

    #[test]
    fn keeps_the_spacing_it_did_not_touch() {
        assert_eq!(
            strip("first line\nsecond um line"),
            "first line\nsecond line"
        );
    }

    #[test]
    fn leaves_clean_speech_untouched() {
        let said = "Push the words you keep saying into the decoder.";
        assert_eq!(strip(said), said);
    }
}

//! Whoever thinks while talking says some words twice: "I I want you to to fix the the button".
//! Nobody means that, so it is written once.

/// English words that hardly ever come twice in a row on purpose. Others do and are left alone:
/// "log in in Safari", "I think that that works", "if you click it it breaks", "very very small".
const ONCE: [&str; 43] = [
    "a", "an", "and", "because", "but", "don't", "for", "from", "he", "he's", "his", "how", "i", "i'd", "i'll", "i'm",
    "i've", "if", "it's", "just", "like", "my", "of", "or", "our", "she", "she's", "so", "that's", "the", "their",
    "there's", "they", "they're", "to", "we", "we're", "what", "when", "which", "with", "you're", "your",
];

/// An English text without the stumbles.
pub fn tidy(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    // The last word and where it ends in `out`, if saying it again would be a stumble.
    let mut last: Option<(String, usize)> = None;
    for piece in text.split_inclusive(' ') {
        let word = piece.trim_end_matches(|c: char| !c.is_alphanumeric());
        let after = &piece[word.len()..];
        let spoken = word.to_lowercase().replace('’', "'");
        let end = match last {
            Some((before, end)) if before == spoken => {
                out.truncate(end);
                end
            }
            _ => {
                out.push_str(word);
                out.len()
            }
        };
        out.push_str(after);
        // After a full stop it is the start of something new.
        last = (matches!(after, " " | ", ") && ONCE.contains(&spoken.as_str())).then_some((spoken, end));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stumbles_are_written_once() {
        for (said, meant) in [
            ("I I want you to to fix the the button.", "I want you to fix the button."),
            ("I I I don't know", "I don't know"),
            ("So so so, the API is slow", "So, the API is slow"),
            ("I, I think it's it's fine", "I think it's fine"),
            ("And and I’m I'm done", "And I’m done"),
            ("The the.", "The."),
            ("they they made it for for me and and", "they made it for me and"),
        ] {
            assert_eq!(tidy(said), meant);
            assert_eq!(tidy(meant), meant);
        }
    }

    #[test]
    fn what_is_meant_twice_stays() {
        for said in [
            "",
            " ",
            "Log in in Safari and turn it on on mobile.",
            "I think that that works, and what it is is a bug.",
            "Like I told you you need to fix it, and if you click it it breaks.",
            "No no, make it very very small.",
            "It had had 5 5 times 10 10.",
            "That is what I said. I said it twice.",
            "Call it the \"the\" button (the the one).",
        ] {
            assert_eq!(tidy(said), said);
        }
    }
}

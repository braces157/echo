//! Speech models can get stuck on a hesitation and write "uh uh uh uh…" until they are stopped.
//! Qwen's own library quietly squashes such loops, and so does Echo, which also hangs up as
//! soon as one begins instead of sitting through all of it.

/// The longest phrase a loop is made of, in characters.
const LONGEST: usize = 60;

/// How often `pattern` has to come in a row before nobody can have said it on purpose.
fn limit(pattern: &[char]) -> usize {
    let words = pattern.iter().any(|c| c.is_alphabetic()) && pattern.iter().any(|c| c.is_whitespace());
    match (words, pattern.len()) {
        (true, 21..) => 5,
        (true, _) => 10,
        // Long numbers are real, and so is written laughter.
        (false, _) => 20,
    }
}

/// How often the first `length` characters of `text` come in a row.
fn repeats(text: &[char], length: usize) -> usize {
    let (pattern, rest) = text.split_at(length);
    1 + rest.chunks_exact(length).take_while(|chunk| *chunk == pattern).count()
}

/// The text ends in a loop, so nothing useful will follow.
pub fn is_stuck(text: &str) -> bool {
    // Backwards, the end is the start and a loop is still a loop.
    let tail: Vec<char> = text.chars().rev().take(LONGEST * 20).collect();
    (1..=LONGEST.min(tail.len())).any(|length| repeats(&tail, length) >= limit(&tail[..length]))
}

/// The text with every loop said just once.
pub fn squash(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < chars.len() {
        let rest = &chars[at..];
        let stuck = (1..=LONGEST.min(rest.len()))
            .map(|length| (length, repeats(rest, length)))
            .find(|&(length, times)| times >= limit(&rest[..length]));
        let (keep, skip) = stuck.map_or((1, 1), |(length, times)| (length, length * times));
        out.extend(&rest[..keep]);
        at += skip;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loops_are_noticed_early_and_said_once() {
        let stuck = format!("uh you know eating vegetable{}", " uh".repeat(10));
        assert!(is_stuck(&stuck));
        assert!(!is_stuck(&stuck[..stuck.len() - 3]));
        assert_eq!(squash(&stuck), "uh you know eating vegetable uh");

        let phrase = format!("Right.{}", " Thank you for watching this.".repeat(5));
        assert!(is_stuck(&phrase));
        assert_eq!(squash(&phrase), "Right. Thank you for watching this.");
        // What was said after a loop is kept.
        assert_eq!(squash(&format!("{}then stop", "no ".repeat(30))), "no then stop");
        assert_eq!(squash(&"哈".repeat(25)), "哈");
    }

    #[test]
    fn what_people_really_say_is_left_alone() {
        for said in [
            "",
            "no no no no no, not that one",
            "ha ha ha ha ha ha",
            "It costs 10000000000 dollars, or 1,000,000,000,000",
            "-------- wait",
            "very very very very very very good",
            "Tôi nghĩ là là là được rồi",
        ] {
            assert!(!is_stuck(said), "{said}");
            assert_eq!(squash(said), said);
        }
    }
}

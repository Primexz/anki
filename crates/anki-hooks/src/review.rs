//! Local hints for a single follow-up after a "no durable facts" answer.
//! Neither text nor matched terms are sent to Anki or saved in receipts.

fn words(text: &str) -> String {
    let mut result = String::from(" ");
    for c in text[..text.floor_char_boundary(8192)].chars() {
        match c {
            '\'' | '’' => result.push('\''),
            c if c.is_alphanumeric() => result.push(c.to_ascii_lowercase()),
            _ if !result.ends_with(' ') => result.push(' '),
            _ => {}
        }
    }
    if !result.ends_with(' ') {
        result.push(' ');
    }
    result
}

pub fn prompt_needs_review(prompt: &str) -> bool {
    let text = words(prompt);
    [
        " i prefer ",
        " from now on ",
        " always use ",
        " never use ",
        " don't use ",
        " do not use ",
        " instead of ",
        " i meant ",
        " i asked for ",
        " that's wrong ",
        " that's incorrect ",
        " please implement ",
        " implement the plan ",
        " fix the bug ",
        " add support for ",
    ]
    .iter()
    .any(|phrase| text.contains(phrase))
        || (text.contains(" use ") && text.contains(" instead "))
}

pub fn reports_changes(message: &str) -> bool {
    let text = words(message);
    let mut changes = 0;
    let mut evidence = false;
    for word in text.split_whitespace() {
        match word {
            "implemented" | "fixed" | "refactored" | "migrated" | "added" | "updated"
            | "changed" | "replaced" | "removed" => changes += 1,
            "tests" | "tested" | "verified" | "build" | "files" | "regression" => evidence = true,
            _ => {}
        }
    }
    changes >= 2 || (changes == 1 && evidence)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguish_corrections_and_implementation_from_questions_and_chitchat() {
        for prompt in [
            "Implement the plan.",
            "Don't use Bun.",
            "Use pnpm instead!",
            "Please don’t use the reference colors",
            "From now on, use TypeScript.",
        ] {
            assert!(prompt_needs_review(prompt), "{prompt}");
        }
        for prompt in [
            "thanks",
            "How is this implemented?",
            "What is the current usage?",
        ] {
            assert!(!prompt_needs_review(prompt), "{prompt}");
        }
        assert!(reports_changes("Fixed the race. All tests passed."));
        assert!(reports_changes(
            "I implemented the API and updated the docs."
        ));
        assert!(!reports_changes("The tests passed."));
        assert!(!reports_changes("I can explain what changed."));
        assert!(!reports_changes(&"🦀文".repeat(2000)));
    }
}

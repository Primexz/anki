//! Conservative loss checks for model-written replacements. These detect
//! deletion, not semantic equivalence, and never put note text in errors.
use super::{HashSet, Result, protected_change};

const LONG_NOTE: usize = 512;

fn size(text: &str) -> usize {
    text.chars().filter(|c| !c.is_whitespace()).count()
}

pub(super) fn check(originals: &[&str], replacement: &str) -> Result<()> {
    let mut retained = None;
    let mut examples = None;
    for &original in originals {
        if original == replacement {
            continue;
        }
        let length = size(original);
        if length >= LONG_NOTE && *retained.get_or_insert_with(|| size(replacement)) * 3 < length {
            return Err(protected_change(
                "Replacement would discard most of a long memory",
            ));
        }
        let required = code_blocks(original);
        if !required.is_empty()
            && !required.is_subset(examples.get_or_insert_with(|| code_blocks(replacement)))
        {
            return Err(protected_change("Replacement would discard a code example"));
        }
    }
    Ok(())
}

// A quoted fence inside an ordinary example must not close that example.
fn unquote(line: &str) -> (usize, &str) {
    let mut line = line.trim_start();
    let mut depth = 0;
    while let Some(rest) = line.strip_prefix('>') {
        depth += 1;
        line = rest.trim_start();
    }
    (depth, line)
}

fn fence(line: &str) -> Option<(u8, usize, &str)> {
    let marker = *line.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let width = line.bytes().take_while(|&b| b == marker).count();
    (width >= 3).then_some((marker, width, &line[width..]))
}

fn opening(line: &str) -> Option<(usize, u8, usize)> {
    let (depth, line) = unquote(line);
    let digits = line.trim_start_matches(|c: char| c.is_ascii_digit());
    let item = if digits.len() < line.len() {
        digits.strip_prefix(['.', ')'])
    } else {
        line.strip_prefix(['-', '+', '*'])
    };
    let line = item
        .filter(|s| s.starts_with([' ', '\t']))
        .unwrap_or(line)
        .trim_start();
    let (marker, width, info) = fence(line)?;
    if marker == b'`' && info.contains('`') {
        return None;
    }
    Some((depth, marker, width))
}

fn indented(line: &str) -> bool {
    line.starts_with("    ") || line.starts_with('\t')
}

// Compare distinct nonempty bodies, not counts. One shared example may
// cover multiple duplicates. Preserve indentation and normalize CRLF.
fn code_blocks(text: &str) -> HashSet<String> {
    let mut blocks = HashSet::new();
    let mut lines = text.lines().peekable();
    let mut paragraph_start = true;
    while let Some(line) = lines.next() {
        let mut body = String::new();
        if let Some((depth, marker, width)) = opening(line) {
            for inner in lines.by_ref() {
                let (quotes, rest) = unquote(inner);
                if quotes == depth
                    && fence(rest).is_some_and(|(m, n, tail)| {
                        m == marker && n >= width && tail.trim().is_empty()
                    })
                {
                    break;
                }
                body.push_str(inner);
                body.push('\n');
            }
        } else if paragraph_start && indented(line) && !line.trim().is_empty() {
            body.push_str(line);
            while let Some(inner) = lines.next_if(|next| indented(next) || next.trim().is_empty()) {
                body.push('\n');
                body.push_str(inner);
            }
        } else {
            paragraph_start = line.trim().is_empty();
            continue;
        }
        paragraph_start = true;
        body.truncate(body.trim_end_matches('\n').len());
        if !body.trim().is_empty() {
            blocks.insert(body);
        }
    }
    blocks
}

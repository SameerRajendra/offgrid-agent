//! Cuts a document's text into passages that remember their line, so a hit can
//! be opened with fs_read at the right place.

/// Characters per passage: a few paragraphs, well inside the model's 2048 tokens.
const TARGET: usize = 1200;
/// Repeated from the end of the previous passage, so a sentence on the cut is whole in one of them.
const OVERLAP: usize = 150;
/// Fewer letters than this is not worth finding (page numbers, table rules).
const MIN_LETTERS: usize = 20;

#[derive(Debug, Clone, PartialEq)]
pub struct Passage {
    /// 1-based line of the text where the passage starts.
    pub line: usize,
    pub text: String,
}

/// Up to `max` passages, and whether the text had more.
pub fn split(text: &str, max: usize) -> (Vec<Passage>, bool) {
    let mut out: Vec<Passage> = Vec::new();
    let mut cur: Vec<(usize, String)> = Vec::new();
    let mut len = 0;
    for (i, raw) in text.lines().enumerate() {
        // PDF and spreadsheet text is full of padding.
        let line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            continue;
        }
        for piece in pieces(&line) {
            let n = piece.chars().count();
            if len > 0 && len + n > TARGET {
                push(&mut out, &cur);
                if out.len() > max {
                    out.truncate(max);
                    return (out, true);
                }
                let mut keep = 0;
                let from = cur.iter().rposition(|(_, l)| {
                    keep += l.chars().count() + 1;
                    keep > OVERLAP
                });
                cur.drain(..from.map_or(0, |f| f + 1));
                len = cur.iter().map(|(_, l)| l.chars().count() + 1).sum();
            }
            len += n + 1;
            cur.push((i + 1, piece));
        }
    }
    push(&mut out, &cur);
    let cut = out.len() > max;
    out.truncate(max);
    (out, cut)
}

fn push(out: &mut Vec<Passage>, lines: &[(usize, String)]) {
    let text = lines.iter().map(|(_, l)| l.as_str()).collect::<Vec<_>>().join("\n");
    if text.chars().filter(|c| c.is_alphabetic()).count() >= MIN_LETTERS {
        out.push(Passage { line: lines[0].0, text });
    }
}

/// A line longer than a passage, cut at spaces where it has any.
fn pieces(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest: Vec<char> = line.chars().collect();
    while rest.len() > TARGET {
        let at = rest[..TARGET].iter().rposition(|c| *c == ' ').filter(|p| *p > TARGET / 2).unwrap_or(TARGET);
        out.push(rest[..at].iter().collect::<String>().trim().to_string());
        rest.drain(..at);
    }
    out.push(rest.iter().collect::<String>().trim().to_string());
    out.retain(|p| !p.is_empty());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passages_keep_their_line_and_overlap() {
        let text = (1..=60).map(|i| format!("line {i} has some   ordinary words in it for testing")).collect::<Vec<_>>().join("\n\n");
        let (p, cut) = split(&text, 100);
        assert!(!cut && p.len() > 1);
        let lines: Vec<&str> = text.lines().collect();
        for x in &p {
            let first = x.text.lines().next().unwrap();
            assert_eq!(lines[x.line - 1].split_whitespace().collect::<Vec<_>>().join(" "), first);
            assert!(x.text.chars().count() <= TARGET + 1);
        }
        assert!(p[0].text.contains(p[1].text.lines().next().unwrap()), "overlap");
        assert!(p.last().unwrap().text.contains("line 60 "));
    }

    #[test]
    fn long_lines_limits_and_noise() {
        let (p, cut) = split(&"word ".repeat(2000), 3);
        assert!(cut && p.len() == 3 && p.iter().all(|x| x.line == 1 && x.text.chars().count() <= TARGET + 1));
        assert!(split("1\n2\n---\n3.5 4.5", 10).0.is_empty());
        let (p, _) = split(&"é".repeat(3000), 10);
        assert_eq!(p.iter().map(|x| x.text.chars().count()).sum::<usize>(), 3000);
    }
}

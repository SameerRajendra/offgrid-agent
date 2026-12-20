/// Keeps the head and tail of long text, marking what was cut.
pub fn truncate_head_tail(s: &str, max_chars: usize) -> (String, bool) {
    let total = s.chars().count();
    if total <= max_chars {
        return (s.to_string(), false);
    }
    let head_n = max_chars * 2 / 3;
    let tail_n = max_chars - head_n;
    let head: String = s.chars().take(head_n).collect();
    let tail: String = s.chars().skip(total - tail_n).collect();
    let cut = total - head_n - tail_n;
    (format!("{head}\n… [{cut} characters truncated] …\n{tail}"), true)
}

/// First line of `s`, cut to `max` characters.
pub fn first_line(s: &str, max: usize) -> String {
    let line = s.lines().next().unwrap_or("");
    if line.chars().count() > max {
        let mut t: String = line.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    } else {
        line.to_string()
    }
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{bytes} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

/// Heuristic: a NUL byte in the first 8 KB means binary.
pub fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|&b| b == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_keeps_both_ends() {
        let s: String = (0..1000).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
        let (t, cut) = truncate_head_tail(&s, 90);
        assert!(cut);
        assert!(t.starts_with(&s[..60]));
        assert!(t.ends_with(&s[970..]));
        assert!(t.contains("910 characters truncated"));
        assert_eq!(truncate_head_tail("short", 90), ("short".into(), false));
    }

    #[test]
    fn sizes() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KB");
    }
}

//! Pure string helpers shared by the API and the indexer.

use base64::Engine;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, URL_SAFE_NO_PAD};
use base64::engine::{DecodePaddingMode, general_purpose};
use jiff::Timestamp;
use jiff::civil;
use jiff::tz::Offset;
use regex::{Regex, RegexBuilder};

/// Sorts names with numbers in numeric order: every run of ASCII digits is
/// left-padded to 10 digits, then the whole key is lowercased, so `file2`
/// (`file0000000002`) sorts before `file10`. Stored next to the value it
/// sorts so `ORDER BY` can use it directly.
pub fn natural_sort_key(value: &str) -> String {
    let mut key = String::with_capacity(value.len() + 10);
    let mut digits = String::new();
    let flush = |digits: &mut String, key: &mut String| {
        for _ in digits.len()..10 {
            key.push('0');
        }
        key.push_str(digits);
        digits.clear();
    };
    for c in value.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
        } else {
            if !digits.is_empty() {
                flush(&mut digits, &mut key);
            }
            key.push(c);
        }
    }
    if !digits.is_empty() {
        flush(&mut digits, &mut key);
    }
    key.to_lowercase()
}

/// Escape `\`, `%` and `_` for a `LIKE … ESCAPE '\'` literal match.
pub fn escape_like(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        if matches!(c, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

fn escape_html_into(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
}

/// A case-insensitive literal matcher for a search query.
pub fn query_matcher(query: &str) -> Regex {
    RegexBuilder::new(&regex::escape(query))
        .case_insensitive(true)
        .build()
        .expect("an escaped literal is a valid pattern")
}

/// HTML-escape `text`, wrapping each match of `matcher` in `<mark>`. The
/// frontend renders the result as HTML.
pub fn highlight(text: &str, matcher: &Regex) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut last = 0;
    for m in matcher.find_iter(text) {
        escape_html_into(&mut out, &text[last..m.start()]);
        out.push_str("<mark>");
        escape_html_into(&mut out, m.as_str());
        out.push_str("</mark>");
        last = m.end();
    }
    escape_html_into(&mut out, &text[last..]);
    out
}

const SNIPPET_CONTEXT_CHARS: usize = 80;

/// Up to 80 characters either side of the first match, with `...` where the
/// text was cut; the first 160 characters when nothing matches.
pub fn extract_snippet(text: &str, matcher: &Regex) -> String {
    let Some(m) = matcher.find(text) else {
        return text.chars().take(SNIPPET_CONTEXT_CHARS * 2).collect();
    };
    let start = text[..m.start()]
        .char_indices()
        .rev()
        .nth(SNIPPET_CONTEXT_CHARS - 1)
        .map_or(0, |(i, _)| i);
    let end = text[m.end()..]
        .char_indices()
        .nth(SNIPPET_CONTEXT_CHARS)
        .map_or(text.len(), |(i, _)| m.end() + i);
    let mut snippet = String::with_capacity(end - start + 6);
    if start > 0 {
        snippet.push_str("...");
    }
    snippet.push_str(&text[start..end]);
    if end < text.len() {
        snippet.push_str("...");
    }
    snippet
}

/// The base64url (unpadded) form of an S3 key: the document `id`, and how the
/// frontend passes keys in query strings.
pub fn key_to_id(key: &str) -> String {
    URL_SAFE_NO_PAD.encode(key)
}

const LENIENT_URL_SAFE: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::URL_SAFE,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// Decode a base64url key from a query string; `None` when it is not base64url.
pub fn decode_key(encoded: &str) -> Option<String> {
    if !encoded
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let bytes = LENIENT_URL_SAFE.decode(encoded).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Decode standard base64 (padding required), as in `AUTH_CREDENTIAL_B64`.
pub fn decode_base64(encoded: &str) -> Option<Vec<u8>> {
    general_purpose::STANDARD.decode(encoded).ok()
}

pub fn encode_base64(bytes: &[u8]) -> String {
    general_purpose::STANDARD.encode(bytes)
}

/// The lowercased text after the last `.`; the whole lowercased key when it
/// has none.
pub fn extension(key: &str) -> String {
    key.rsplit('.').next().unwrap_or_default().to_lowercase()
}

pub fn basename(key: &str) -> &str {
    key.rsplit('/').next().unwrap_or(key)
}

/// The folder part of a key; empty at the bucket root.
pub fn folder(key: &str) -> &str {
    key.rsplit_once('/').map_or("", |(folder, _)| folder)
}

/// Parse the date formats `metadata.json` and the timestamp manifest use:
/// RFC 3339, or a date or date-time without an offset, taken as UTC.
pub fn parse_date(value: &str) -> Option<Timestamp> {
    let value = value.trim();
    if let Ok(ts) = value.parse::<Timestamp>() {
        return Some(ts);
    }
    let dt = value
        .parse::<civil::DateTime>()
        .or_else(|_| {
            value
                .parse::<civil::Date>()
                .map(|d| d.to_datetime(civil::Time::midnight()))
        })
        .ok()?;
    Offset::UTC.to_timestamp(dt).ok()
}

/// `2024-01-15T10:30:00.000Z`.
pub fn iso_millis(ts: Timestamp) -> String {
    format!("{ts:.3}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_sort_orders_numbers_numerically() {
        assert_eq!(natural_sort_key("File2"), "file0000000002");
        assert_eq!(natural_sort_key("a10b"), "a0000000010b");
        assert_eq!(natural_sort_key(""), "");
        let mut names = vec!["ep10", "Ep2", "ep1", "ep 3"];
        names.sort_by_key(|n| natural_sort_key(n));
        assert_eq!(names, ["ep 3", "ep1", "Ep2", "ep10"]);
    }

    #[test]
    fn like_wildcards_are_escaped() {
        assert_eq!(escape_like(r"50%_off\"), r"50\%\_off\\");
    }

    #[test]
    fn highlight_escapes_and_marks_case_insensitively() {
        let matcher = query_matcher("a.b");
        assert_eq!(
            highlight("<A.B> axb a.b", &matcher),
            "&lt;<mark>A.B</mark>&gt; axb <mark>a.b</mark>"
        );
        assert_eq!(highlight("none", &matcher), "none");
    }

    #[test]
    fn snippet_keeps_context_around_the_match() {
        let matcher = query_matcher("needle");
        let text = format!("{}needle{}", "x".repeat(100), "y".repeat(100));
        let snippet = extract_snippet(&text, &matcher);
        assert_eq!(
            snippet,
            format!("...{}needle{}...", "x".repeat(80), "y".repeat(80))
        );
        assert_eq!(extract_snippet("short needle", &matcher), "short needle");
        let multibyte = format!("{}needle", "字".repeat(90));
        assert_eq!(
            extract_snippet(&multibyte, &matcher),
            format!("...{}needle", "字".repeat(80))
        );
        assert_eq!(extract_snippet(&"z".repeat(200), &matcher), "z".repeat(160));
    }

    #[test]
    fn keys_round_trip_through_base64url() {
        for key in ["a/b c.md", "中文/文件.txt", "x?y=1&z"] {
            assert_eq!(decode_key(&key_to_id(key)).as_deref(), Some(key));
        }
        assert_eq!(decode_key("YWJj"), Some("abc".to_string()));
        assert_eq!(decode_key("a+b/"), None);
        assert_eq!(decode_key("YQ=="), None);
    }

    #[test]
    fn key_parts() {
        assert_eq!(extension("a/b/Notes.MD"), "md");
        assert_eq!(extension("README"), "readme");
        assert_eq!(basename("a/b/c.txt"), "c.txt");
        assert_eq!(basename("c.txt"), "c.txt");
        assert_eq!(folder("a/b/c.txt"), "a/b");
        assert_eq!(folder("c.txt"), "");
    }

    #[test]
    fn dates() {
        let expect = |s: &str, iso: &str| {
            assert_eq!(parse_date(s).map(iso_millis).as_deref(), Some(iso), "{s}");
        };
        expect("2024-01-15T10:30:00.000Z", "2024-01-15T10:30:00.000Z");
        expect("2024-01-15T18:30:00+08:00", "2024-01-15T10:30:00.000Z");
        expect("2024-01-15T10:30:00", "2024-01-15T10:30:00.000Z");
        expect("2024-01-15", "2024-01-15T00:00:00.000Z");
        assert!(parse_date("yesterday").is_none());
        assert!(parse_date("").is_none());
    }
}

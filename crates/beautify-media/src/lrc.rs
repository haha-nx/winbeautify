//! LRC parsing.
//!
//! Handles the shapes real `.lrc` files use in the wild: `[mm:ss]`,
//! `[mm:ss.xx]`, `[mm:ss.xxx]`, several timestamps sharing one line (repeat
//! choruses), `[offset:±ms]` metadata, `[ti:]`/`[ar:]`/`[al:]` tags, QQ Music
//! HTML entities (`&apos;`, `&#39;`, `&#10;`), enhanced inline word timestamps
//! (`<mm:ss.xx>`), same-timestamp bilingual lines, and interlude blank markers.

use beautify_core::model::{LyricLine, Lyrics};
use std::borrow::Cow;

/// Parse an LRC document. Never fails: unparseable lines are dropped.
pub fn parse(text: &str) -> Lyrics {
    let decoded = unescape_html(text);
    let mut lines: Vec<LyricLine> = Vec::new();
    // `[offset:+500]` shifts every timestamp; LRC defines positive as "earlier",
    // so it is subtracted.
    let mut offset_ms: i64 = 0;

    for raw in decoded.lines() {
        let line = raw.trim_start_matches('\u{feff}').trim();
        if line.is_empty() {
            continue;
        }

        let mut stamps: Vec<i64> = Vec::new();
        let mut rest = line;

        // Consume the leading run of `[..]` groups; they are all timestamps
        // unless they are metadata tags.
        loop {
            let trimmed = rest.trim_start();
            if !trimmed.starts_with('[') {
                rest = trimmed;
                break;
            }
            let Some(close) = trimmed.find(']') else {
                rest = trimmed;
                break;
            };
            let inside = &trimmed[1..close];
            match parse_timestamp(inside) {
                Some(ms) => {
                    stamps.push(ms);
                    rest = &trimmed[close + 1..];
                }
                None => {
                    // Metadata like `[ti:...]`, `[ar:...]`, `[al:...]`, `[by:...]`.
                    if let Some(value) = inside.split_once(':').map(|(_, v)| v.trim()) {
                        if inside.starts_with("offset:") {
                            offset_ms = value.parse().unwrap_or(0);
                        }
                    }
                    rest = &trimmed[close + 1..];
                }
            }
        }

        if stamps.is_empty() {
            continue;
        }

        let cleaned = strip_inline_timestamps(rest);
        let text = cleaned.trim();
        // QQ Music uses `//` as a placeholder for untranslated lines.
        let text = if text == "//" { "" } else { text };

        for ms in stamps {
            lines.push(LyricLine {
                time_ms: ms,
                text: text.to_string(),
            });
        }
    }

    if offset_ms != 0 {
        for line in &mut lines {
            line.time_ms -= offset_ms;
        }
    }

    // A file with out-of-order timestamps is common enough that sorting is
    // cheaper than trusting the source. Stable sort keeps file order for lines
    // that share a timestamp (e.g. original followed by translation).
    lines.sort_by_key(|l| l.time_ms);

    // Collapse lines sharing an exact timestamp: prefer the first non-empty
    // line (original lyrics over translation or empty placeholders) so binary
    // search in `Lyrics::index_at` never jumps past the original text.
    let mut merged: Vec<LyricLine> = Vec::with_capacity(lines.len());
    for line in lines {
        if let Some(prev) = merged.last_mut() {
            if prev.time_ms == line.time_ms {
                if prev.text.is_empty() && !line.text.is_empty() {
                    prev.text = line.text;
                }
                continue;
            }
        }
        merged.push(line);
    }

    // Leading empty timestamps carry no lyric (and a file with only empty
    // timestamps must parse as empty so callers treat it as missing lyrics).
    let first_non_empty = merged.iter().position(|l| !l.text.is_empty());
    let Some(start) = first_non_empty else {
        return Lyrics::default();
    };
    let mut final_lines: Vec<LyricLine> = Vec::with_capacity(merged.len() - start);
    for line in merged.into_iter().skip(start) {
        // Collapse consecutive blank interlude markers.
        if line.text.is_empty()
            && final_lines
                .last()
                .map(|prev| prev.text.is_empty())
                .unwrap_or(false)
        {
            continue;
        }
        final_lines.push(line);
    }

    Lyrics {
        lines: final_lines,
        source: String::new(),
    }
}

/// Decode common HTML entities returned by QQ Music and web lyric APIs.
/// Zero-copy fast path when the input contains no `&`.
fn unescape_html(input: &str) -> Cow<'_, str> {
    if !input.contains('&') {
        return Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi_rel) = bytes[i + 1..].iter().take(12).position(|&b| b == b';') {
                let entity = &input[i + 1..i + 1 + semi_rel];
                let decoded = match entity {
                    "apos" => Some('\''),
                    "quot" => Some('"'),
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "nbsp" => Some(' '),
                    _ if entity.starts_with('#') => parse_numeric_entity(&entity[1..]),
                    _ => None,
                };
                if let Some(ch) = decoded {
                    if ch != '\r' {
                        out.push(ch);
                    }
                    i += semi_rel + 2;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    Cow::Owned(out)
}

fn parse_numeric_entity(body: &str) -> Option<char> {
    let code = if let Some(hex) = body.strip_prefix('x').or_else(|| body.strip_prefix('X')) {
        u32::from_str_radix(hex, 16).ok()?
    } else {
        body.parse::<u32>().ok()?
    };
    char::from_u32(code)
}

/// Strip Enhanced-LRC inline word timestamps like `<00:12.40>` while keeping
/// normal angle-bracketed text untouched.
fn strip_inline_timestamps(input: &str) -> Cow<'_, str> {
    if !input.contains('<') {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('>') {
            let inside = &after_open[..close];
            if parse_timestamp(inside).is_some() {
                rest = &after_open[close + 1..];
                continue;
            }
        }
        out.push('<');
        rest = after_open;
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// `mm:ss`, `mm:ss.xx`, `mm:ss.xxx`, `h:mm:ss.xx`.
fn parse_timestamp(s: &str) -> Option<i64> {
    let s = s.trim();
    let mut parts = s.split(':');
    let first = parts.next()?;

    // Determine whether this is `mm:ss` or `h:mm:ss` by how many fields follow.
    let second = parts.next();
    let (hours, minutes, seconds_part) = match (second, parts.next()) {
        (Some(sec), None) => (0i64, first, sec),
        (Some(min), Some(sec)) => (first.parse().ok()?, min, sec),
        _ => return None,
    };
    let minutes: i64 = minutes.parse().ok()?;

    let (secs, frac) = match seconds_part.split_once(['.', ',']) {
        Some((a, b)) => (a, Some(b)),
        None => (seconds_part, None),
    };
    let seconds: i64 = secs.trim().parse().ok()?;
    if seconds >= 60 {
        return None;
    }

    let millis = match frac {
        Some(f) => {
            let digits: String = f.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() {
                0
            } else {
                // ".5" means 500ms, ".05" means 50ms, ".005" means 5ms.
                let value: i64 = digits.parse().ok()?;
                match digits.len() {
                    1 => value * 100,
                    2 => value * 10,
                    3 => value,
                    _ => value / 10i64.pow(digits.len() as u32 - 3),
                }
            }
        }
        None => 0,
    };

    Some(((hours * 60 + minutes) * 60 + seconds) * 1000 + millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_timestamps() {
        let lrc = "[00:01.00]first\n[00:12.50]second\n[01:05.25]third\n";
        let out = parse(lrc);
        assert_eq!(out.lines.len(), 3);
        assert_eq!(out.lines[0].time_ms, 1000);
        assert_eq!(out.lines[1].time_ms, 12_500);
        assert_eq!(out.lines[2].time_ms, 65_250);
        assert_eq!(out.lines[2].text, "third");
    }

    #[test]
    fn fraction_width_does_not_change_meaning() {
        assert_eq!(parse("[00:01.5]a").lines[0].time_ms, 1500);
        assert_eq!(parse("[00:01.05]a").lines[0].time_ms, 1050);
        assert_eq!(parse("[00:01.005]a").lines[0].time_ms, 1005);
        assert_eq!(parse("[00:01]a").lines[0].time_ms, 1000);
    }

    #[test]
    fn metadata_tags_are_not_lyrics() {
        let lrc = "[ti:Song]\n[ar:Artist]\n[al:Album]\n[by:me]\n[00:01.00]real line\n";
        let out = parse(lrc);
        assert_eq!(out.lines.len(), 1);
        assert_eq!(out.lines[0].text, "real line");
    }

    #[test]
    fn multiple_timestamps_share_one_text() {
        let out = parse("[00:10.00][00:40.00]chorus\n");
        assert_eq!(out.lines.len(), 2);
        assert!(out.lines.iter().all(|l| l.text == "chorus"));
        assert_eq!(out.lines[0].time_ms, 10_000);
        assert_eq!(out.lines[1].time_ms, 40_000);
    }

    #[test]
    fn offset_shifts_every_line_earlier() {
        // LRC defines a positive offset as "shift earlier".
        let out = parse("[offset:500]\n[00:10.00]a\n");
        assert_eq!(out.lines[0].time_ms, 9_500);
    }

    #[test]
    fn out_of_order_input_is_sorted() {
        let out = parse("[00:30.00]c\n[00:10.00]a\n[00:20.00]b\n");
        let times: Vec<i64> = out.lines.iter().map(|l| l.time_ms).collect();
        assert_eq!(times, vec![10_000, 20_000, 30_000]);
    }

    #[test]
    fn junk_lines_are_dropped() {
        let out = parse("not a lyric\n\n[00:05.00]\n[]\n[ab:cd]x\n[00:06.00]ok\n");
        assert_eq!(out.lines.len(), 1);
        assert_eq!(out.lines[0].text, "ok");
    }

    #[test]
    fn hour_long_timestamps_work() {
        let out = parse("[1:02:03.00]long\n");
        assert_eq!(out.lines[0].time_ms, (3600 + 120 + 3) * 1000);
    }

    #[test]
    fn index_at_walks_the_cursor() {
        let out = parse("[00:01.00]a\n[00:05.00]b\n[00:09.00]c\n");
        assert_eq!(out.index_at(0), None, "before the first line");
        assert_eq!(out.index_at(1000), Some(0));
        assert_eq!(out.index_at(4000), Some(0));
        assert_eq!(out.index_at(5000), Some(1));
        assert_eq!(out.index_at(99_000), Some(2));

        assert_eq!(out.current(5000).map(|l| l.text.as_str()), Some("b"));
        assert_eq!(out.next(5000).map(|l| l.text.as_str()), Some("c"));
        assert_eq!(out.next(99_000), None);
    }

    #[test]
    fn empty_input_yields_empty_lyrics() {
        assert!(parse("").is_empty());
        assert!(parse("\n\n\n").is_empty());
        assert!(parse("[00:01.00]\n[00:02.00]//\n").is_empty());
    }

    #[test]
    fn decodes_html_entities_from_qq_music() {
        let raw =
            "[00:01.00]I&apos;m &quot;fine&quot; &amp; free&#10;[00:05.00]Don&#39;t cry &lt;3";
        let out = parse(raw);
        assert_eq!(out.lines.len(), 2);
        assert_eq!(out.lines[0].text, "I'm \"fine\" & free");
        assert_eq!(out.lines[1].text, "Don't cry <3");
    }

    #[test]
    fn same_timestamp_prefers_first_non_empty_original_line() {
        let raw = "\
[00:10.00]Hello world\n\
[00:10.00]你好世界\n\
[00:20.00]Second line\n\
[00:20.00]//\n";
        let out = parse(raw);
        assert_eq!(out.lines.len(), 2);
        assert_eq!(
            out.current(10_500).map(|l| l.text.as_str()),
            Some("Hello world")
        );
        assert_eq!(
            out.current(20_500).map(|l| l.text.as_str()),
            Some("Second line")
        );
    }

    #[test]
    fn preserves_interlude_blank_markers_between_verses() {
        let raw = "\
[00:10.00]Verse 1\n\
[00:20.00]\n\
[00:25.00]\n\
[00:40.00]Verse 2\n";
        let out = parse(raw);
        assert_eq!(out.lines.len(), 3);
        assert_eq!(out.lines[0].text, "Verse 1");
        assert_eq!(out.lines[1].time_ms, 20_000);
        assert_eq!(out.lines[1].text, "");
        assert_eq!(out.lines[2].text, "Verse 2");
    }

    #[test]
    fn strips_enhanced_lrc_inline_timestamps_but_keeps_angle_text() {
        let raw = "[00:12.00]<00:12.00>Hel<00:12.40>lo <00:12.80><world>";
        let out = parse(raw);
        assert_eq!(out.lines.len(), 1);
        assert_eq!(out.lines[0].text, "Hello <world>");
    }
}

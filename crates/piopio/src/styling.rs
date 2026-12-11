//! Message styling (XEP-0393) and links, turned into Pango markup.
//!
//! Spans: *strong*, _emphasis_, ~strike~ and `code`, each within one line,
//! opened before a non-space and closed after one. Blocks: ``` fences for
//! preformatted text and "> " for quotes. Links (http, https, xmpp, mailto)
//! become clickable. Everything else is escaped.

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

const SCHEMES: &[&str] = &["https://", "http://", "xmpp:", "mailto:", "geo:"];

/// A place from a geo: link (RFC 5870).
#[derive(Debug, PartialEq)]
pub struct Geo {
    pub latitude: f64,
    pub longitude: f64,
    /// How far off it may be, in metres, if the link says.
    pub uncertainty: Option<f64>,
}

impl Geo {
    /// "41.87811° N, 87.62980° W"
    pub fn degrees(&self) -> String {
        format!(
            "{:.5}° {}, {:.5}° {}",
            self.latitude.abs(),
            if self.latitude < 0.0 { 'S' } else { 'N' },
            self.longitude.abs(),
            if self.longitude < 0.0 { 'W' } else { 'E' }
        )
    }

    /// "41.87811, −87.62980", for within a sentence.
    pub fn short(&self) -> String {
        let n = |v: f64| format!("{v:.5}").replace('-', "−");
        format!("{}, {}", n(self.latitude), n(self.longitude))
    }
}

/// Reads a geo: link: "geo:lat,lon[,alt][;u=metres][;…][?…]".
pub fn parse_geo(link: &str) -> Option<Geo> {
    let rest = link.strip_prefix("geo:")?;
    let rest = rest.split('?').next()?;
    let mut parts = rest.split(';');
    let mut coords = parts.next()?.split(',');
    let latitude: f64 = coords.next()?.trim().parse().ok()?;
    let longitude: f64 = coords.next()?.trim().parse().ok()?;
    if !(-90.0..=90.0).contains(&latitude) || !(-180.0..=180.0).contains(&longitude) {
        return None;
    }
    let mut uncertainty = None;
    for p in parts {
        match p.split_once('=') {
            Some(("u", v)) => uncertainty = v.parse::<f64>().ok().filter(|u| *u > 0.0),
            Some(("crs", v)) if !v.eq_ignore_ascii_case("wgs84") => return None,
            _ => {}
        }
    }
    Some(Geo {
        latitude,
        longitude,
        uncertainty,
    })
}

/// The place, when a message is nothing but a geo: link.
pub fn location_only(body: &str) -> Option<Geo> {
    let body = body.trim();
    (!body.contains(char::is_whitespace))
        .then(|| parse_geo(body))
        .flatten()
}

/// Escapes text and makes its links clickable.
fn linkify(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    'outer: while !rest.is_empty() {
        // Find the earliest link start that begins a word.
        let mut best: Option<usize> = None;
        for scheme in SCHEMES {
            let mut from = 0;
            while let Some(i) = rest[from..].find(scheme) {
                let at = from + i;
                let starts_word = rest[..at]
                    .chars()
                    .next_back()
                    .is_none_or(|c| c.is_whitespace() || "([<\"'".contains(c));
                if starts_word {
                    best = Some(best.map_or(at, |b: usize| b.min(at)));
                    break;
                }
                from = at + scheme.len();
            }
        }
        let Some(start) = best else {
            out.push_str(&link_numbers(rest));
            break 'outer;
        };
        out.push_str(&link_numbers(&rest[..start]));
        let tail = &rest[start..];
        let mut end = tail
            .find(|c: char| c.is_whitespace() || c == '<' || c == '>' || c == '"')
            .unwrap_or(tail.len());
        // Trailing punctuation belongs to the sentence, not the link.
        while end > 0 {
            let last = tail[..end].chars().next_back().unwrap_or(' ');
            if ".,;:!?'".contains(last) || (last == ')' && !tail[..end].contains('(')) {
                end -= last.len_utf8();
            } else {
                break;
            }
        }
        let url = &tail[..end];
        if let Some(geo) = url.starts_with("geo:").then(|| parse_geo(url)).flatten() {
            // A place reads as one, not as its link.
            out.push_str(&format!(
                "<a href=\"{}\">📍 {}</a>",
                escape(url),
                escape(&geo.short())
            ));
        } else if url.starts_with("geo:") {
            out.push_str(&escape(url));
        } else if SCHEMES
            .iter()
            .any(|s| url.len() > s.len() && url.starts_with(s))
        {
            out.push_str(&format!("<a href=\"{}\">{}</a>", escape(url), escape(url)));
        } else {
            out.push_str(&escape(url));
        }
        rest = &tail[end..];
        if end == 0 {
            // Not a link after all: move past one character.
            let c = rest.chars().next().unwrap();
            out.push_str(&escape(&c.to_string()));
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// One line's spans, as markup.
fn spans(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::new();
    let mut plain = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let tag = match c {
            '*' => Some(("<b>", "</b>")),
            '_' => Some(("<i>", "</i>")),
            '~' => Some(("<s>", "</s>")),
            '`' => Some(("<tt>", "</tt>")),
            _ => None,
        };
        let opens = tag.is_some()
            && (i == 0 || chars[i - 1].is_whitespace() || "*_~`(".contains(chars[i - 1]))
            && chars
                .get(i + 1)
                .is_some_and(|n| !n.is_whitespace() && *n != c);
        if let (true, Some((open, close))) = (opens, tag)
            && let Some(len) = chars[i + 1..]
                .iter()
                .enumerate()
                .position(|(k, &x)| x == c && !chars[i + k].is_whitespace())
        {
            let inner: String = chars[i + 1..i + 1 + len].iter().collect();
            out.push_str(&linkify(&plain));
            plain.clear();
            let inner = if c == '`' {
                escape(&inner)
            } else {
                spans(&inner)
            };
            out.push_str(&format!(
                "<span alpha=\"60%\">{}</span>{open}{inner}{close}<span alpha=\"60%\">{}</span>",
                escape(&c.to_string()),
                escape(&c.to_string())
            ));
            i += len + 2;
            continue;
        }
        plain.push(c);
        i += 1;
    }
    out.push_str(&linkify(&plain));
    out
}

/// How many emoji a message is, if it's nothing but emoji (and spaces).
/// A sequence joined with zero-width joiners, a flag, a keycap or an emoji
/// with a skin tone counts as one.
pub fn emoji_only(body: &str) -> Option<usize> {
    use unicode_properties::{EmojiStatus, UnicodeEmoji};
    let chars: Vec<char> = body.chars().filter(|c| !c.is_whitespace()).collect();
    if chars.is_empty() {
        return None;
    }
    let (mut count, mut joined, mut half_flag) = (0, false, false);
    for (i, &c) in chars.iter().enumerate() {
        let next = chars.get(i + 1).copied();
        match c {
            '\u{200D}' => joined = true,
            // Presentation selectors, skin tones, tags and the keycap.
            '\u{FE0E}'
            | '\u{FE0F}'
            | '\u{20E3}'
            | '\u{1F3FB}'..='\u{1F3FF}'
            | '\u{E0020}'..='\u{E007F}' => {}
            // Flags are pairs of regional indicators.
            '\u{1F1E6}'..='\u{1F1FF}' => {
                if !half_flag {
                    count += 1;
                }
                half_flag = !half_flag;
            }
            _ if c.is_emoji_char() => {
                // Digits, #, *, ©, ® and the like are text unless they
                // ask to be emoji.
                let texty = matches!(
                    c.emoji_status(),
                    EmojiStatus::EmojiOther | EmojiStatus::EmojiOtherAndEmojiComponent
                ) && (c as u32) < 0x2000;
                if texty && !matches!(next, Some('\u{FE0F}' | '\u{20E3}')) {
                    return None;
                }
                if !joined {
                    count += 1;
                }
                joined = false;
            }
            _ => return None,
        }
    }
    Some(count)
}

/// Whether `word` appears in `text` on its own, in any case.
pub fn contains_word(text: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let (text, word) = (text.to_lowercase(), word.to_lowercase());
    let wordy = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(&word).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        !before.is_some_and(wordy) && !after.is_some_and(wordy)
    })
}

/// A phone number starting at the beginning of `s`, if any: an optional
/// "+", then digit groups split by single spaces, dashes, dots or
/// parentheses, 7 to 15 digits in all. Dates and times are not numbers.
fn phone_number(s: &str) -> Option<usize> {
    let mut end = 0;
    let mut digits = 0;
    let mut separators = 0;
    let mut chars = s.char_indices().peekable();
    if let Some((_, '+')) = chars.peek() {
        chars.next();
        end = 1;
    }
    let plus = end == 1;
    while let Some((i, c)) = chars.next() {
        if c.is_ascii_digit() {
            digits += 1;
            end = i + 1;
        } else if " -.()".contains(c) {
            // One separator at a time, followed by more of the number.
            let continues = chars
                .peek()
                .is_some_and(|(_, n)| n.is_ascii_digit() || (c != '(' && *n == '('));
            if !continues && c != ')' {
                break;
            }
            separators += 1;
            if c == ')' {
                end = i + 1;
            }
        } else {
            break;
        }
    }
    let number = &s[..end];
    let after = s[end..].chars().next();
    if !(7..=15).contains(&digits) || after.is_some_and(|c| c.is_alphanumeric()) {
        return None;
    }
    // 2026-12-10, 12.10.2026 and 10:30 are not numbers to call.
    let groups: Vec<&str> = number
        .split(|c: char| !c.is_ascii_digit())
        .filter(|g| !g.is_empty())
        .collect();
    let short = |g: &str| g.len() <= 2;
    let date = groups.len() == 3
        && ((groups[0].len() == 4 && short(groups[1]) && short(groups[2]))
            || (groups[2].len() == 4 && short(groups[0]) && short(groups[1])))
        && !plus
        && !number.contains(' ');
    // 3.14159265 is a decimal.
    let decimal = groups.len() == 2 && number.contains('.') && !plus;
    if date || decimal {
        return None;
    }
    // Without "+", a long run of digits needs some shape to be a number.
    if !plus && separators == 0 && !(10..=11).contains(&digits) {
        return None;
    }
    Some(end)
}

/// Escapes text, making the phone numbers in it callable.
fn link_numbers(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while !rest.is_empty() {
        let starts =
            rest.char_indices()
                .filter(|&(i, c)| {
                    (c == '+' || c == '(' || c.is_ascii_digit())
                        && rest[..i].chars().next_back().is_none_or(|p| {
                            !p.is_alphanumeric() && p != '+' && p != '-' && p != '.'
                        })
                })
                .map(|(i, _)| i);
        let found = starts
            .into_iter()
            .find_map(|i| phone_number(&rest[i..]).map(|len| (i, len)));
        let Some((at, len)) = found else {
            out.push_str(&escape(rest));
            break;
        };
        out.push_str(&escape(&rest[..at]));
        let number = &rest[at..at + len];
        let dial: String = number
            .chars()
            .filter(|c| c.is_ascii_digit() || *c == '+')
            .collect();
        out.push_str(&format!("<a href=\"tel:{dial}\">{}</a>", escape(number)));
        rest = &rest[at + len..];
    }
    out
}

/// How deeply a line is quoted, and the line without its markers: "> ",
/// ">" alone, and nested quotes both as "> > " and ">> ".
fn quote_depth(line: &str) -> (usize, &str) {
    let (mut depth, mut rest) = (0, line);
    while let Some(after) = rest.strip_prefix('>') {
        depth += 1;
        rest = after.strip_prefix(' ').unwrap_or(after);
    }
    (depth, rest)
}

/// A message body cut into runs of lines quoted equally deeply (0 for
/// lines not quoted), each as Pango markup without its quote markers.
/// Lines within a ``` fence are never quotes.
pub fn blocks(body: &str) -> Vec<(usize, String)> {
    let mut runs: Vec<(usize, Vec<&str>)> = Vec::new();
    let mut fenced = false;
    for line in body.split('\n') {
        let (depth, text) = if fenced { (0, line) } else { quote_depth(line) };
        if depth == 0 && line.starts_with("```") && (!fenced || line == "```") {
            fenced = !fenced;
        }
        match runs.last_mut() {
            Some((d, lines)) if *d == depth => lines.push(text),
            _ => runs.push((depth, vec![text])),
        }
    }
    runs.into_iter()
        .map(|(depth, lines)| (depth, markup(&lines.join("\n"))))
        .collect()
}

/// A message body as Pango markup.
pub fn markup(body: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut lines = body.split('\n').peekable();
    while let Some(line) = lines.next() {
        if line.starts_with("```") {
            // Preformatted until a closing fence (or the end).
            let mut block = vec![escape(line)];
            for next in lines.by_ref() {
                let closing = next == "```";
                block.push(escape(next));
                if closing {
                    break;
                }
            }
            out.push(format!("<tt>{}</tt>", block.join("\n")));
        } else {
            out.push(spans(line));
        }
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_are_styled() {
        assert!(markup("a *bold* word").contains("<b>bold</b>"));
        assert!(markup("_it_").contains("<i>it</i>"));
        assert!(markup("~gone~").contains("<s>gone</s>"));
        assert!(markup("`x < y`").contains("<tt>x &lt; y</tt>"));
    }

    #[test]
    fn not_spans() {
        assert_eq!(markup("2 * 3 * 4"), "2 * 3 * 4");
        assert_eq!(markup("snake_case_name"), "snake_case_name");
        assert_eq!(markup("**"), "**");
        assert_eq!(markup("* not *"), "* not *");
    }

    #[test]
    fn escaping_and_links() {
        assert_eq!(markup("<b>&"), "&lt;b&gt;&amp;");
        let m = markup("see https://dunevent.net/a?b=1&c=2.");
        assert!(
            m.contains("<a href=\"https://dunevent.net/a?b=1&amp;c=2\">"),
            "{m}"
        );
        assert!(m.ends_with("</a>."));
        assert!(markup("join xmpp:room@conf.example.org?join").contains("<a href=\"xmpp:"));
        assert_eq!(markup("nothttps://x"), "nothttps://x");
    }

    #[test]
    fn places() {
        let g = parse_geo("geo:41.87811,-87.6298;u=15").unwrap();
        assert_eq!(g.uncertainty, Some(15.0));
        assert_eq!(g.degrees(), "41.87811° N, 87.62980° W");
        assert!(location_only(" geo:52.52,13.40 ").is_some());
        assert!(location_only("meet at geo:52.52,13.40").is_none());
        assert!(parse_geo("geo:91,0").is_none());
        assert!(parse_geo("geo:1,2;crs=other").is_none());
        let m = markup("meet at geo:41.87811,-87.6298, ok?");
        assert!(
            m.contains("<a href=\"geo:41.87811,-87.6298\">📍 41.87811, −87.62980</a>, ok?"),
            "{m}"
        );
    }

    #[test]
    fn emoji_only_messages() {
        assert_eq!(emoji_only("😀"), Some(1));
        assert_eq!(emoji_only(" 👍🏽 ❤️ "), Some(2));
        assert_eq!(emoji_only("👨‍👩‍👧"), Some(1));
        assert_eq!(emoji_only("🇺🇸🇩🇪"), Some(2));
        assert_eq!(emoji_only("1️⃣"), Some(1));
        assert_eq!(emoji_only("❤"), Some(1));
        assert_eq!(emoji_only("1"), None);
        assert_eq!(emoji_only("©"), None);
        assert_eq!(emoji_only("hi 😀"), None);
        assert_eq!(emoji_only(""), None);
    }

    #[test]
    fn words_found_whole() {
        assert!(contains_word("hey Bob, look", "bob"));
        assert!(contains_word("BOB!", "bob"));
        assert!(!contains_word("bobcat", "bob"));
        assert!(!contains_word("kabob", "bob"));
    }

    #[test]
    fn phone_numbers_link() {
        for (text, dial) in [
            ("call 555-867-5309 now", "5558675309"),
            ("+1 (555) 867-5309", "+15558675309"),
            ("(555) 867-5309", "5558675309"),
            ("+44 20 7946 0958", "+442079460958"),
            ("5558675309", "5558675309"),
            ("1-800-555-0199", "18005550199"),
        ] {
            assert!(
                markup(text).contains(&format!("href=\"tel:{dial}\"")),
                "{text}: {}",
                markup(text)
            );
        }
        for text in [
            "on 2026-12-10",
            "on 12.10.2026",
            "at 10:30",
            "version 1.2.3",
            "order 12345",
            "pi is 3.14159265",
            "id abc5558675309",
        ] {
            assert!(!markup(text).contains("tel:"), "{text}: {}", markup(text));
        }
    }

    #[test]
    fn quotes_nest_either_way() {
        let b = blocks("> one *bold*\n>two\n> > deep\n>> deeper\n>\nplain");
        let depths: Vec<usize> = b.iter().map(|(d, _)| *d).collect();
        assert_eq!(depths, [1, 2, 1, 0]);
        assert!(b[0].1.starts_with("one ") && b[0].1.contains("<b>bold</b>"));
        assert!(b[0].1.ends_with("\ntwo"));
        assert_eq!(b[1].1, "deep\ndeeper");
        assert_eq!(b[2].1, "");
        assert_eq!(b[3].1, "plain");
    }

    #[test]
    fn fences_hold_no_quotes() {
        let b = blocks("```\n> not a quote\n```\n> quote");
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].0, 0);
        assert!(b[0].1.contains("&gt; not a quote"));
        assert_eq!(b[1], (1, "quote".to_owned()));
    }

    #[test]
    fn fences_are_preformatted() {
        let m = markup("```\nlet *x* = 1;\n```\nafter");
        assert!(m.contains("<tt>```\nlet *x* = 1;\n```</tt>"));
        assert!(m.ends_with("after"));
    }

    #[test]
    fn markup_always_parses() {
        for s in [
            "*a _b* c_",
            "`*`*",
            "> > >",
            "~~~",
            "*\u{1F426}*",
            "http://",
            "a & *b < c*",
        ] {
            let m = markup(s);
            assert!(
                adw::gtk::pango::parse_markup(&m, '\0').is_ok(),
                "bad markup for {s:?}: {m}"
            );
        }
    }
}

//! Message Styling (XEP-0393) for what's being written, for those who don't
//! know it by heart. After Spoon's, with XMPP's marks.

use crate::i18n::gettext;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// Goes around a part of a line.
    Around(&'static str),
    /// Goes before each line.
    Lines(&'static str),
    Block,
}

/// What there is, by the name of its action, and how the menu shows it: the
/// way it's written.
pub fn all() -> Vec<(&'static str, String, Kind)> {
    let around = |action, mark: &'static str, name: String| {
        (action, format!("{mark}{name}{mark}"), Kind::Around(mark))
    };
    vec![
        around("bold", "*", gettext("Bold")),
        around("italics", "_", gettext("Italics")),
        around("strikethrough", "~", gettext("Strikethrough")),
        around("code", "`", gettext("Code")),
        (
            "block",
            format!("```{}```", gettext("Code Block")),
            Kind::Block,
        ),
        (
            "quote",
            format!("> {}", gettext("Quote")),
            Kind::Lines("> "),
        ),
    ]
}

/// A change to a text, all in characters: what to put in place of which part,
/// and what's selected then.
#[derive(Debug, PartialEq)]
pub struct Change {
    pub part: (usize, usize),
    pub text: String,
    pub select: (usize, usize),
}

/// Formats what's selected in `text`, from `from` to `to`, or makes a place
/// to write in.
pub fn change(text: &str, from: usize, to: usize, kind: Kind) -> Change {
    let all: Vec<char> = text.chars().collect();
    let (mut from, mut to) = (from.min(all.len()), to.min(all.len()));
    let line_start = |at: usize| {
        all[..at]
            .iter()
            .rposition(|c| *c == '\n')
            .map_or(0, |n| n + 1)
    };
    let line_end = |at: usize| {
        all[at..]
            .iter()
            .position(|c| *c == '\n')
            .map_or(all.len(), |n| at + n)
    };
    if let Kind::Around(mark) = kind {
        // With a space on the inside it wouldn't count.
        while from < to && all[from].is_whitespace() {
            from += 1;
        }
        while from < to && all[to - 1].is_whitespace() {
            to -= 1;
        }
        let inside: String = all[from..to].iter().collect();
        // Styling stops at the end of a line: each line its own.
        let new = inside
            .split('\n')
            .map(|line| {
                let words = line.trim();
                if words.is_empty() && inside.contains('\n') {
                    return line.to_owned();
                }
                let start = line.len() - line.trim_start().len();
                let end = line.trim_end().len();
                format!("{}{mark}{words}{mark}{}", &line[..start], &line[end..])
            })
            .collect::<Vec<_>>()
            .join("\n");
        let marks = mark.chars().count();
        let select = if inside.contains('\n') {
            (from, from + new.chars().count())
        } else {
            (from + marks, from + marks + to - from)
        };
        return Change {
            part: (from, to),
            text: new,
            select,
        };
    }
    // Whole lines, but not the one after a line that's selected to its end.
    let cursor = (from == to).then_some(from);
    if to > from && all[to - 1] == '\n' {
        to -= 1;
    }
    from = line_start(from);
    to = line_end(to);
    let inside: String = all[from..to].iter().collect();
    if kind == Kind::Block {
        let len = inside.chars().count();
        let start = cursor.map_or(from + 4, |at| at + 4);
        return Change {
            part: (from, to),
            text: format!("```\n{inside}\n```"),
            select: (start, cursor.map_or(from + 4 + len, |at| at + 4)),
        };
    }
    let Kind::Lines(mark) = kind else {
        unreachable!("handled above")
    };
    let new = inside
        .split('\n')
        .map(|line| format!("{mark}{line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let len = new.chars().count();
    // Where it was in the line, or behind it all.
    let grown = len - inside.chars().count();
    let at = cursor.map_or(from + len, |at| at + grown);
    Change {
        part: (from, to),
        text: new,
        select: (at, at),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `[` and `]` are around what's selected, before and after.
    fn check(before: &str, kind: Kind, after: &str) {
        let read = |marked: &str| {
            let from = marked.chars().position(|c| c == '[').unwrap();
            let to = marked.chars().position(|c| c == ']').unwrap() - 1;
            (marked.replace(['[', ']'], ""), from, to)
        };
        let (text, from, to) = read(before);
        let change = change(&text, from, to, kind);
        let (start, end) = change.part;
        let part = |a: usize, b: usize| text.chars().skip(a).take(b - a).collect::<String>();
        let new = part(0, start) + &change.text + &part(end, text.chars().count());
        assert_eq!(
            (new, change.select.0, change.select.1),
            read(after),
            "{before}"
        );
    }

    #[test]
    fn formatting() {
        check("é [ab ]c", Kind::Around("*"), "é *[ab]* c");
        check("a []", Kind::Around("_"), "a _[]_");
        check("[a b\n\n c]", Kind::Around("~"), "[~a b~\n\n ~c~]");
        check("a\nb[]c\nd", Kind::Lines("> "), "a\n> b[]c\nd");
        check("[]", Kind::Lines("> "), "> []");
        check("[a\n\nb]", Kind::Lines("> "), "> a\n> \n> b[]");
        check("a\n[b\nc]", Kind::Block, "a\n```\n[b\nc]\n```");
        check("[]", Kind::Block, "```\n[]\n```");
    }
}

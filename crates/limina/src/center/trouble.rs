// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

//! Why a machine cannot be read, said for a person: one sentence for its card and its list row,
//! the whole of it with the faulty line for its details page, and the raw error to copy.
//! AppKit-free; `overview` draws the page's part.

use std::io::ErrorKind;
use std::ops::Range;

use crate::vmlib::bundle::VmBundle;
use crate::vmlib::schema::CONFIG_VERSION;

/// Characters of a long line shown in the excerpt.
const EXCERPT_WIDTH: usize = 80;
/// Of those, how many may stand before the fault.
const EXCERPT_LEAD: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trouble {
    /// One plain sentence.
    pub reason: String,
    /// The same with everything the reader of the file said, what it expected included.
    pub full: String,
    /// The faulty line, when the error is about one.
    pub excerpt: Option<Excerpt>,
    /// The error as it came, the file's path in it.
    pub raw: String,
    /// What brings the machine back.
    pub way_out: &'static str,
    /// Whether there is a `vm.toml` to open.
    pub has_file: bool,
}

/// A line of `vm.toml` in three parts, the middle one at fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Excerpt {
    pub line: usize,
    pub before: String,
    pub fault: String,
    pub after: String,
}

impl Trouble {
    /// What `error`, from [`VmBundle::load`] of `bundle`, comes to.
    pub fn of(bundle: &VmBundle, error: &anyhow::Error) -> Trouble {
        // `load` keeps the text to itself. Should the file have changed since, the next snapshot
        // says so.
        let text = std::fs::read_to_string(bundle.vm_toml()).unwrap_or_default();
        Self::explain(&text, bundle.vm_toml().exists(), error)
    }

    fn explain(text: &str, has_file: bool, error: &anyhow::Error) -> Trouble {
        let newer = newer(text);
        let (reason, full, excerpt) = if let Some(e) = error.downcast_ref::<std::io::Error>() {
            let said = io_reason(e);
            (said.clone(), said, None)
        } else if let Some(version) = newer {
            (
                "It was made by a newer Limina.".into(),
                format!(
                    "It was made by a newer Limina: its vm.toml is of format {version}, and this \
                     one reads format {CONFIG_VERSION}."
                ),
                None,
            )
        } else if let Some(e) = error.downcast_ref::<toml::de::Error>() {
            let message = one_line(e.message());
            // A missing field is nowhere: the parser points at the whole table instead.
            let excerpt = e
                .span()
                .filter(|_| !message.starts_with("missing field"))
                .and_then(|s| excerpt(text, s));
            let start = match &excerpt {
                Some(x) => format!("Line {} of vm.toml is not valid", x.line),
                None => "vm.toml is not valid".into(),
            };
            (
                format!("{start}: {}.", first_clause(&message, ", expected")),
                format!("{start}: {message}."),
                excerpt,
            )
        } else {
            let message = one_line(&error.root_cause().to_string());
            (
                format!("{}.", first_clause(&message, "; ")),
                format!("{message}."),
                None,
            )
        };
        Trouble {
            reason,
            full,
            excerpt,
            raw: format!("{error:#}").trim_end().to_string(),
            way_out: if newer.is_some() {
                "A newer Limina can open it."
            } else if has_file {
                "The machine comes back by itself once the file is right."
            } else {
                "The machine comes back by itself once the file is back."
            },
            has_file,
        }
    }
}

fn io_reason(e: &std::io::Error) -> String {
    match e.kind() {
        ErrorKind::NotFound => "vm.toml is missing.".into(),
        ErrorKind::PermissionDenied => "Limina is not allowed to read vm.toml.".into(),
        ErrorKind::InvalidData => "vm.toml is not a text file.".into(),
        _ => format!("vm.toml could not be read: {e}."),
    }
}

/// The format `text` says it is of, if later than this Limina's, whatever else of it can or cannot
/// be understood.
fn newer(text: &str) -> Option<i64> {
    toml::from_str::<toml::Table>(text)
        .ok()?
        .get("config_version")?
        .as_integer()
        .filter(|&v| v > i64::from(CONFIG_VERSION))
}

fn one_line(message: &str) -> String {
    message
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
        .trim_end_matches('.')
        .to_string()
}

fn first_clause<'a>(message: &'a str, end: &str) -> &'a str {
    message.split_once(end).map_or(message, |(first, _)| first)
}

/// The line `span` starts on, with the words it touches marked. `None` when there is nothing on
/// that line to point at.
fn excerpt(text: &str, span: Range<usize>) -> Option<Excerpt> {
    let start = text.floor_char_boundary(span.start.min(text.len()));
    let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
    let line = text[line_start..].lines().next().unwrap_or_default();
    // In characters from here on: the mark must never split one.
    let chars: Vec<char> = line.chars().collect();
    let column = |byte: usize| {
        let byte = byte.saturating_sub(line_start).min(line.len());
        line[..line.floor_char_boundary(byte)].chars().count()
    };
    let (mut from, mut to) = (column(start), column(span.end));
    let blank = |i: usize| chars.get(i).is_none_or(|c| c.is_whitespace());
    // Past the end of a word (often of the line): the word before is what to look at.
    while from > 0 && blank(from) {
        from -= 1;
    }
    if blank(from) {
        return None;
    }
    while from > 0 && !blank(from - 1) {
        from -= 1;
    }
    to = to.max(from + 1);
    while !blank(to) {
        to += 1;
    }
    let first = if from > EXCERPT_LEAD && chars.len() > EXCERPT_WIDTH {
        from - EXCERPT_LEAD
    } else {
        0
    };
    let last = chars.len().min(first + EXCERPT_WIDTH);
    let to = to.min(last);
    let part = |r: Range<usize>| {
        chars[r]
            .iter()
            .map(|c| if *c == '\t' { ' ' } else { *c })
            .collect::<String>()
    };
    let cut = |yes: bool| if yes { "…" } else { "" };
    Some(Excerpt {
        line: text[..line_start].matches('\n').count() + 1,
        before: format!("{}{}", cut(first > 0), part(first..from)),
        fault: part(from..to),
        after: format!("{}{}", part(to..last), cut(last < chars.len())),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vmlib::schema::VmConfig;
    use anyhow::Context;

    fn parsed(text: &str) -> Trouble {
        let e = toml::from_str::<VmConfig>(text)
            .context("parsing /lib/Bad.liminavm/vm.toml")
            .unwrap_err();
        Trouble::explain(text, true, &e)
    }

    fn parts(t: &Trouble) -> (usize, &str, &str, &str) {
        let x = t.excerpt.as_ref().expect("a line to point at");
        (x.line, &x.before, &x.fault, &x.after)
    }

    #[test]
    fn a_syntax_error_names_its_line_and_marks_the_word() {
        let t = parsed("config_version = 1\nthis is [not toml\n");
        assert_eq!(
            t.reason,
            "Line 2 of vm.toml is not valid: key with no value."
        );
        assert_eq!(
            t.full,
            "Line 2 of vm.toml is not valid: key with no value, expected `=`."
        );
        assert_eq!(parts(&t), (2, "this ", "is", " [not toml"));
        assert!(t.raw.starts_with("parsing /lib/Bad.liminavm/vm.toml: "));
    }

    #[test]
    fn a_wrong_value_is_marked_whole() {
        let t = parsed(
            "config_version = 1\n[identity]\nuuid = \"u\"\ncreated = \"c\"\n[hardware]\ncpus = \"two\"\n",
        );
        assert!(
            t.reason.starts_with("Line 6 of vm.toml is not valid: "),
            "{}",
            t.reason
        );
        assert!(!t.reason.contains("expected"), "{}", t.reason);
        assert!(t.full.contains("expected"), "{}", t.full);
        assert_eq!(parts(&t), (6, "cpus = ", "\"two\"", ""));
    }

    #[test]
    fn a_missing_field_points_nowhere() {
        let t = parsed("");
        assert_eq!(t.excerpt, None);
        assert_eq!(
            t.reason,
            "vm.toml is not valid: missing field `config_version`."
        );
    }

    #[test]
    fn a_value_cut_off_at_the_end_marks_the_last_word() {
        let t = parsed("config_version = 1\n[hardware]\ncpus =");
        assert_eq!(parts(&t).0, 3);
        assert_eq!(parts(&t).2, "=");
    }

    #[test]
    fn a_long_line_is_cut_around_the_fault_and_never_inside_a_character() {
        let line = format!("{}wrong {}", "é ".repeat(100), "ü".repeat(200));
        let at = line.find("wrong").unwrap();
        let x = excerpt(&line, at..at + 1).unwrap();
        assert_eq!(x.fault, "wrong");
        assert!(x.before.starts_with('…') && x.after.ends_with('…'));
        let shown = [&x.before, &x.fault, &x.after]
            .iter()
            .map(|s| s.chars().count())
            .sum::<usize>();
        assert_eq!(shown, EXCERPT_WIDTH + 2);
        // A fault wider than the excerpt, one past the end, and one on an empty line.
        assert!(excerpt(&"x".repeat(500), 0..500).is_some());
        assert_eq!(excerpt("a = b", 90..99).unwrap().fault, "b");
        assert_eq!(excerpt("a\n\nb", 2..2), None);
    }

    #[test]
    fn a_definition_from_a_newer_limina_says_so_even_where_it_does_not_parse() {
        let t = parsed("config_version = 2\n[hardware]\ncpus = \"two\"\n");
        assert_eq!(t.reason, "It was made by a newer Limina.");
        assert!(t.full.contains("format 2"), "{}", t.full);
        assert_eq!(t.way_out, "A newer Limina can open it.");
        assert_eq!(t.excerpt, None);
    }

    #[test]
    fn a_refused_definition_gives_its_first_clause() {
        let e =
            anyhow::anyhow!("vm.toml [[share]] path must be absolute: x; a relative share is …")
                .context("validating /lib/Bad.liminavm/vm.toml");
        let t = Trouble::explain("config_version = 1", true, &e);
        assert_eq!(t.reason, "vm.toml [[share]] path must be absolute: x.");
        assert!(t.full.contains("a relative share"), "{}", t.full);
    }

    #[test]
    fn a_file_that_cannot_be_opened_says_so() {
        let of = |kind: ErrorKind| {
            let e = anyhow::Error::from(std::io::Error::from(kind)).context("reading vm.toml");
            Trouble::explain("", kind != ErrorKind::NotFound, &e)
        };
        assert_eq!(of(ErrorKind::NotFound).reason, "vm.toml is missing.");
        assert!(!of(ErrorKind::NotFound).has_file);
        assert_eq!(
            of(ErrorKind::PermissionDenied).reason,
            "Limina is not allowed to read vm.toml."
        );
        assert_eq!(
            of(ErrorKind::InvalidData).reason,
            "vm.toml is not a text file."
        );
    }
}

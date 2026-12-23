//! The question a Windows console asks before it starts anything: where is the cursor?
//!
//! `portable-pty` opens every console with `PSEUDOCONSOLE_INHERIT_CURSOR`, so its host prints
//! `ESC[6n` and reads until the answer comes; the shell cannot do anything before that. The
//! screen that shows the terminal answers. Without one the terminal would hang, and once it is
//! closed the host keeps reading the broken pipe in a loop that takes a whole core for good.

use std::{
    borrow::Cow,
    io::Write,
    time::{Duration, Instant},
};

/// The top left corner, where a console that nobody watches starts.
pub(crate) const ANSWER: &str = "\u{1b}[1;1R";
/// How long a screen has to answer. It knows better, since it may show earlier scrollback.
pub(crate) const VIEWER_ANSWERS: Duration = Duration::from_secs(1);
/// A screen's answer to the same question may still come this long after Saint's.
const LATE: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cursor {
    Asked,
    /// Saint answered. A second answer would be typed into the shell.
    Assumed(Instant),
    Known,
}

impl Cursor {
    pub fn new(asks: bool) -> Self {
        if asks {
            Self::Asked
        } else {
            Self::Known
        }
    }

    /// Whether Saint has to answer. It counts as answered from here on.
    pub fn answer_now(&mut self) -> bool {
        let asked = *self == Self::Asked;
        if asked {
            *self = Self::Assumed(Instant::now());
        }
        asked
    }

    /// Looks for the screen's answer in what is typed, and leaves out one that comes too late.
    pub fn typed<'a>(&mut self, data: &'a str) -> Cow<'a, str> {
        if *self == Self::Known {
            return Cow::Borrowed(data);
        }
        let Some((from, to)) = position_report(data) else {
            return Cow::Borrowed(data);
        };
        let late = matches!(*self, Self::Assumed(at) if at.elapsed() < LATE);
        *self = Self::Known;
        if late {
            Cow::Owned(format!("{}{}", &data[..from], &data[to..]))
        } else {
            Cow::Borrowed(data)
        }
    }
}

/// Where `ESC[<row>;<column>R` is.
fn position_report(data: &str) -> Option<(usize, usize)> {
    data.match_indices("\u{1b}[").find_map(|(from, lead)| {
        let body = from + lead.len();
        let end = body + data[body..].find(|c: char| !c.is_ascii_digit() && c != ';')?;
        let (row, column) = data[body..end].split_once(';')?;
        let report = !row.is_empty() && !column.is_empty() && data[end..].starts_with('R');
        report.then_some((from, end + 1))
    })
}

pub(crate) fn answer(writer: &super::Writer) {
    if let Some(writer) = super::lock(writer).as_mut() {
        let _ = writer.write_all(ANSWER.as_bytes());
        let _ = writer.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_screen_answers_first() {
        let mut cursor = Cursor::new(true);
        assert_eq!(cursor.typed("ls\r"), "ls\r");
        assert_eq!(cursor, Cursor::Asked);
        assert_eq!(cursor.typed("\u{1b}[12;1R"), "\u{1b}[12;1R");
        assert!(!cursor.answer_now());
        // A program that asks later gets its answers.
        assert_eq!(cursor.typed("\u{1b}[3;4R"), "\u{1b}[3;4R");
    }

    #[test]
    fn a_late_answer_is_not_typed_into_the_shell() {
        let mut cursor = Cursor::new(true);
        assert!(cursor.answer_now());
        assert!(!cursor.answer_now());
        assert_eq!(cursor.typed("\u{1b}[A"), "\u{1b}[A");
        assert_eq!(cursor.typed("a\u{1b}[12;1Rb"), "ab");
        assert_eq!(cursor.typed("\u{1b}[3;4R"), "\u{1b}[3;4R");
    }

    #[test]
    fn other_systems_ask_nothing() {
        let mut cursor = Cursor::new(false);
        assert!(!cursor.answer_now());
        assert_eq!(cursor.typed("\u{1b}[3;4R"), "\u{1b}[3;4R");
    }
}

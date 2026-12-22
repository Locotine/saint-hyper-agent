//! What a terminal prints, read once: the text kept for scrollback, what the agents in it
//! report, and the modes a program turned on (TypeScript `sanitizeTerminalHistoryChunk`,
//! `terminalModeReplay.ts` and `terminalHistory.ts`).

pub(crate) const HOOK_PREFIX: &str = "633;SAINT_AGENT_EVENT=";
const MAX_LINES: usize = 5_000;
const MAX_BYTES: usize = 1_048_576;
/// How far a cut may move to land on a line or an escape sequence.
const CUT_WINDOW: usize = 65_536;
/// An unfinished control sequence longer than this is given up, so that a broken program or
/// `cat` on a binary cannot stop scrollback for good.
const MAX_PENDING_BYTES: usize = 65_536;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgentEvent {
    Start,
    Stop,
    PermissionRequest,
}

/// The modes a fresh screen needs again to match the program in the terminal. Mouse reporting
/// is left out: with its program gone, every mouse move would type into the shell.
#[derive(Debug, Clone, PartialEq)]
struct Modes {
    application_cursor: bool,
    application_keypad: bool,
    bracketed_paste: bool,
    insert: bool,
    origin: bool,
    reverse_wraparound: bool,
    focus: bool,
    wraparound: bool,
    cursor_hidden: bool,
    keyboard: u32,
    keyboard_stack: Vec<u32>,
}

impl Default for Modes {
    fn default() -> Self {
        Self {
            application_cursor: false,
            application_keypad: false,
            bracketed_paste: false,
            insert: false,
            origin: false,
            reverse_wraparound: false,
            focus: false,
            wraparound: true,
            cursor_hidden: false,
            keyboard: 0,
            keyboard_stack: Vec::new(),
        }
    }
}

impl Modes {
    fn csi(&mut self, body: &str, last: char) {
        match (body.chars().next(), last) {
            (Some('?'), 'h' | 'l') => {
                let on = last == 'h';
                for mode in body[1..].split(';') {
                    match mode {
                        "1" => self.application_cursor = on,
                        "6" => self.origin = on,
                        "7" => self.wraparound = on,
                        "25" => self.cursor_hidden = !on,
                        "45" => self.reverse_wraparound = on,
                        "66" => self.application_keypad = on,
                        "1004" => self.focus = on,
                        "2004" => self.bracketed_paste = on,
                        _ => {}
                    }
                }
            }
            (_, 'h' | 'l') if body.split(';').any(|mode| mode == "4") => self.insert = last == 'h',
            // A soft reset.
            (Some('!'), 'p') => {
                self.cursor_hidden = false;
                self.insert = false;
                self.origin = false;
                self.wraparound = true;
                self.application_cursor = false;
                self.application_keypad = false;
            }
            (Some(change @ ('<' | '=' | '>')), 'u') => {
                let flags = body[1..].split(';').next().unwrap_or_default();
                let flags = flags.parse().unwrap_or(0);
                match change {
                    '>' => {
                        self.keyboard_stack.push(self.keyboard);
                        self.keyboard = flags;
                    }
                    '<' => self.keyboard = self.keyboard_stack.pop().unwrap_or(0),
                    _ => {
                        self.keyboard = flags;
                        self.keyboard_stack.clear();
                    }
                }
            }
            _ => {}
        }
    }

    fn escape(&mut self, sequence: &str) {
        match sequence {
            "\u{1b}=" => self.application_keypad = true,
            "\u{1b}>" => self.application_keypad = false,
            "\u{1b}c" => *self = Self::default(),
            _ => {}
        }
    }

    fn preamble(&self) -> String {
        let mut out = String::new();
        for (on, sequence) in [
            (self.application_cursor, "\u{1b}[?1h"),
            (self.application_keypad, "\u{1b}[?66h"),
            (self.bracketed_paste, "\u{1b}[?2004h"),
            (self.insert, "\u{1b}[4h"),
            (self.origin, "\u{1b}[?6h"),
            (self.reverse_wraparound, "\u{1b}[?45h"),
            (self.focus, "\u{1b}[?1004h"),
            (!self.wraparound, "\u{1b}[?7l"),
            (self.cursor_hidden, "\u{1b}[?25l"),
        ] {
            if on {
                out.push_str(sequence);
            }
        }
        if self.keyboard > 0 {
            out.push_str(&format!("\u{1b}[={};1u", self.keyboard));
        }
        out
    }
}

#[derive(Default)]
pub(crate) struct Reader {
    /// The start of a control sequence whose end has not been printed yet.
    pending: String,
    modes: Modes,
}

pub(crate) struct Printed {
    /// Without what moves the cursor, erases or asks the terminal something: replayed later,
    /// that would blank the screen or answer into the shell.
    pub text: String,
    pub last_event: Option<AgentEvent>,
}

/// Where a string sequence starting at `from` ends: after its terminator, and before it.
fn string_end(input: &str, from: usize) -> Option<(usize, usize)> {
    let mut chars = input[from..].char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let at = from + at;
        if c == '\u{7}' || c == '\u{9c}' {
            return Some((at + c.len_utf8(), at));
        }
        if c == '\u{1b}' && chars.peek().is_some_and(|(_, next)| *next == '\\') {
            return Some((at + 2, at));
        }
    }
    None
}

fn agent_event(content: &str) -> Option<AgentEvent> {
    match content.strip_prefix(HOOK_PREFIX)?.trim() {
        "Start" => Some(AgentEvent::Start),
        "Stop" => Some(AgentEvent::Stop),
        "PermissionRequest" => Some(AgentEvent::PermissionRequest),
        _ => None,
    }
}

/// Answers to colour questions, and Saint's own reports.
fn is_private_osc(content: &str) -> bool {
    let colour = ["10;", "11;", "12;"]
        .iter()
        .find_map(|code| content.strip_prefix(code));
    colour.is_some_and(|rest| rest.starts_with('?') || rest.starts_with("rgb:"))
        || content.starts_with(HOOK_PREFIX)
}

impl Reader {
    pub fn read(&mut self, data: &str) -> Printed {
        let mut input = std::mem::take(&mut self.pending);
        input.push_str(data);
        let mut text = String::with_capacity(input.len());
        let mut last_event = None;
        let mut at = 0;
        let unfinished = loop {
            let Some(next) =
                input[at..].find(['\u{1b}', '\u{90}', '\u{9b}', '\u{9d}', '\u{9e}', '\u{9f}'])
            else {
                text.push_str(&input[at..]);
                break None;
            };
            text.push_str(&input[at..at + next]);
            at += next;
            let mut chars = input[at..].chars();
            let lead = chars.next().unwrap_or_default();
            // The 8-bit forms are one character, the 7-bit ones ESC and another.
            let (kind, body) = if lead == '\u{1b}' {
                let Some(kind) = chars.next() else {
                    break Some(at);
                };
                (kind, at + 1 + kind.len_utf8())
            } else {
                let kind = char::from(u8::try_from(u32::from(lead) - 0x40).unwrap_or_default());
                (kind, at + lead.len_utf8())
            };
            match kind {
                '[' => {
                    let Some(end) = input[body..].find(|c| ('@'..='~').contains(&c)) else {
                        break Some(at);
                    };
                    let end = body + end;
                    let last = char::from(input.as_bytes()[end]);
                    self.modes.csi(&input[body..end], last);
                    if last == 'm' {
                        text.push_str(&input[at..=end]);
                    }
                    at = end + 1;
                }
                ']' | 'P' | '^' | '_' => {
                    let Some((end, content_end)) = string_end(&input, body) else {
                        break Some(at);
                    };
                    let content = &input[body..content_end];
                    last_event = agent_event(content).or(last_event);
                    if kind != ']' || !is_private_osc(content) {
                        text.push_str(&input[at..end]);
                    }
                    at = end;
                }
                _ => {
                    // ESC, any intermediate bytes, then a final one.
                    let rest = &input[at + 1..];
                    let Some(end) = rest.find(|c| !(' '..='/').contains(&c)) else {
                        break Some(at);
                    };
                    let last = rest[end..].chars().next().unwrap_or_default();
                    let end = if ('0'..='~').contains(&last) {
                        at + 1 + end + 1
                    } else {
                        // Not a sequence: only ESC and what follows it at once.
                        at + 1 + rest.chars().next().map_or(0, char::len_utf8)
                    };
                    let sequence = &input[at..end];
                    self.modes.escape(sequence);
                    if sequence != "\u{1b}7" && sequence != "\u{1b}8" {
                        text.push_str(sequence);
                    }
                    at = end;
                }
            }
        };
        if let Some(from) = unfinished {
            let pending = &input[from..];
            if pending.len() > MAX_PENDING_BYTES {
                text.push_str(pending);
                text.push_str("\u{1b}\\");
            } else {
                self.pending = pending.to_string();
            }
        }
        Printed { text, last_event }
    }

    /// What a fresh screen must be told before it shows the program still running.
    pub fn preamble(&self) -> Option<String> {
        Some(self.modes.preamble()).filter(|preamble| !preamble.is_empty())
    }
}

/// Appends to scrollback. Up to twice the limit is kept, so that a full one is not moved at
/// every line printed; [`capped`] is what is shown and saved.
pub(crate) fn append(history: &mut String, text: &str) {
    history.push_str(text);
    if history.len() > MAX_BYTES * 2 {
        *history = capped(history).to_string();
    }
}

/// The end of the scrollback, cut at a line or an escape sequence so that nothing replayed
/// starts in the middle of one.
pub(crate) fn capped(history: &str) -> &str {
    let mut kept = history;
    if kept.len() > MAX_BYTES {
        let mut cut = kept.len() - MAX_BYTES;
        let window = &kept.as_bytes()[cut..kept.len().min(cut + CUT_WINDOW)];
        if let Some(found) = window.iter().position(|byte| [0x1b, b'\n'].contains(byte)) {
            cut += found + usize::from(window[found] == b'\n');
        }
        while !kept.is_char_boundary(cut) {
            cut += 1;
        }
        kept = &kept[cut..];
    }
    let body = kept.strip_suffix('\n').unwrap_or(kept);
    match body.rmatch_indices('\n').nth(MAX_LINES - 1) {
        Some((at, _)) => &kept[at + 1..],
        None => kept,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrollback_keeps_colours_and_drops_what_moves_the_cursor() {
        let mut reader = Reader::default();
        let printed = reader.read("a\u{1b}[31mred\u{1b}[2J\u{1b}[H\u{1b}7\u{1b}[6n\u{1b}(Bz");
        assert_eq!(printed.text, "a\u{1b}[31mred\u{1b}(Bz");
        let titled = reader.read("\u{1b}]0;title\u{7}\u{1b}]11;rgb:0/0/0\u{1b}\\x\u{9b}2K\u{9b}1m");
        assert_eq!(titled.text, "\u{1b}]0;title\u{7}x\u{9b}1m");
        // Not a sequence, and not in the middle of a character either.
        assert_eq!(reader.read("\u{1b}é!").text, "\u{1b}é!");
    }

    #[test]
    fn a_sequence_cut_by_a_read_is_joined_and_an_endless_one_given_up() {
        let mut reader = Reader::default();
        assert_eq!(reader.read("a\u{1b}").text, "a");
        assert_eq!(reader.read("[3").text, "");
        assert_eq!(reader.read("1mb").text, "\u{1b}[31mb");
        assert_eq!(reader.read("\u{1b}]633;SAINT_AGENT").last_event, None);
        let done = reader.read("_EVENT=Start\u{7}\u{1b}]633;SAINT_AGENT_EVENT=Stop\u{7}");
        assert_eq!((done.last_event, &*done.text), (Some(AgentEvent::Stop), ""));
        let endless = format!("\u{1b}P{}", "x".repeat(MAX_PENDING_BYTES));
        assert_eq!(reader.read(&endless).text, format!("{endless}\u{1b}\\"));
        assert_eq!(reader.read("ok").text, "ok");
    }

    #[test]
    fn a_fresh_screen_gets_the_modes_of_the_program_back() {
        let mut reader = Reader::default();
        assert_eq!(reader.preamble(), None);
        reader.read("\u{1b}[?1;2004;1000h\u{1b}[?25l\u{1b}=\u{1b}[>5u\u{1b}[?7l");
        assert_eq!(
            reader.preamble().unwrap(),
            "\u{1b}[?1h\u{1b}[?66h\u{1b}[?2004h\u{1b}[?7l\u{1b}[?25l\u{1b}[=5;1u"
        );
        reader.read("\u{1b}[<u\u{1b}[!p");
        assert_eq!(reader.preamble().unwrap(), "\u{1b}[?2004h");
        reader.read("\u{1b}c");
        assert_eq!(reader.preamble(), None);
    }

    #[test]
    fn scrollback_is_limited_by_lines_and_bytes() {
        let lines: String = (0..MAX_LINES + 3).map(|n| format!("{n}\n")).collect();
        assert!(capped(&lines).starts_with("3\n"));
        assert_eq!(capped(&lines).lines().count(), MAX_LINES);
        assert_eq!(capped("a\nb"), "a\nb");
        let wide = "é".repeat(MAX_BYTES);
        assert_eq!(capped(&wide).len(), MAX_BYTES);
        let mut history = String::new();
        for _ in 0..50 {
            append(&mut history, &"y".repeat(100_000));
            assert!(history.len() <= MAX_BYTES * 2);
        }
        let coloured = format!("{}\u{1b}[1m{}", "x".repeat(100), "z".repeat(MAX_BYTES - 50));
        assert!(capped(&coloured).starts_with("z") || capped(&coloured).starts_with('\u{1b}'));
    }
}

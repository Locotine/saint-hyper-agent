//! What a terminal is running, from the command typed into it or a process below it
//! (TypeScript `@saint/shared/terminalThreads`).

const MAX_INPUT_CHARS: usize = 512;
const MAX_TITLE_CHARS: usize = 48;
const WRAPPERS: [&str; 6] = ["builtin", "command", "env", "noglob", "nocorrect", "sudo"];
/// Commands that say nothing about what a terminal is for.
const UNTITLED: [&str; 16] = [
    ".", "alias", "cd", "clear", "exit", "export", "history", "la", "ll", "logout", "ls", "pwd",
    "reset", "source", "unalias", "unset",
];

/// The title of a terminal thread nothing has run in yet.
pub const GENERIC_TITLE: &str = "New terminal";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliKind {
    Codex,
    Claude,
    Antigravity,
}

impl CliKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Antigravity => "antigravity",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Codex => "Codex CLI",
            Self::Claude => "Claude Code",
            Self::Antigravity => "Antigravity CLI",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim().to_ascii_lowercase();
        [Self::Codex, Self::Claude, Self::Antigravity]
            .into_iter()
            .find(|kind| kind.as_str() == value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub cli_kind: Option<CliKind>,
    pub title: String,
}

/// The last part of a path, in lower case.
fn name(token: &str) -> String {
    let parts = token.split(['/', '\\']);
    let last = parts.rev().find(|part| !part.is_empty());
    last.unwrap_or(token).to_lowercase()
}

fn kind_of_token(token: &str) -> Option<CliKind> {
    let mut token = name(token);
    for extension in ["cjs", "cts", "js", "jsx", "mjs", "mts", "py", "ts", "tsx"] {
        if let Some(stem) = token.strip_suffix(&format!(".{extension}")) {
            token = stem.to_string();
            break;
        }
    }
    match token.trim() {
        "codex" | "codex-cli" => Some(CliKind::Codex),
        "claude" | "claude-code" | "claude_code" => Some(CliKind::Claude),
        "agy" | "antigravity" | "antigravity-cli" => Some(CliKind::Antigravity),
        _ => None,
    }
}

fn is_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn tokenize(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in command.trim().chars() {
        if escaped {
            current.push(c);
            escaped = false;
        } else if c == '\\' {
            if quote == Some('\'') {
                current.push(c);
            } else {
                escaped = true;
            }
        } else if let Some(open) = quote {
            if c == open {
                quote = None;
            } else {
                current.push(c);
            }
        } else if c == '\'' || c == '"' {
            quote = Some(c);
        } else if c.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// The coding CLI a process belongs to, by its command line.
pub fn of_process(command: &str) -> Option<CliKind> {
    let tokens = tokenize(command);
    tokens
        .iter()
        .find_map(|token| kind_of_token(token))
        .or_else(|| {
            let command = command.to_lowercase();
            let has = |text: &str| command.contains(text);
            if has("@openai/codex") {
                Some(CliKind::Codex)
            } else if has("anthropic-ai/claude-code") || has("anthropic/claude-code") {
                Some(CliKind::Claude)
            } else if has("google-antigravity/antigravity-cli") {
                Some(CliKind::Antigravity)
            } else {
                None
            }
        })
}

/// What a submitted shell command is, or `None` for one that only looks around.
pub fn of_command(command: &str) -> Option<Identity> {
    let tokens = tokenize(command);
    let assignments = |from: usize| {
        let rest = &tokens[from..];
        from + rest.iter().take_while(|token| is_assignment(token)).count()
    };
    let mut start = assignments(0);
    while start < tokens.len() && WRAPPERS.contains(&name(&tokens[start]).as_str()) {
        start = assignments(start + 1);
    }
    let mut tokens = &tokens[start..];
    let word = |tokens: &[String], at: usize| tokens.get(at).map(|token| name(token));
    match (word(tokens, 0).as_deref(), word(tokens, 1).as_deref()) {
        (Some("npx" | "bunx"), Some(_)) => tokens = &tokens[1..],
        (Some("pnpm"), Some("dlx")) | (Some("npm"), Some("exec")) if tokens.len() > 2 => {
            tokens = &tokens[2..];
        }
        _ => {}
    }
    let words: Vec<String> = tokens.iter().map(|token| name(token)).collect();
    let first = words.first()?.as_str();
    if first.is_empty() || UNTITLED.contains(&first) {
        return None;
    }
    if let Some(kind) = tokens.iter().find_map(|token| kind_of_token(token)) {
        return Some(Identity {
            cli_kind: Some(kind),
            title: kind.title().to_string(),
        });
    }
    let runs_script = ["bun", "npm", "pnpm", "yarn"].contains(&first)
        && words.len() > 2
        && ["create", "dlx", "exec", "run"].contains(&words[1].as_str());
    let title = words[..words.len().min(if runs_script { 3 } else { 2 })].join(" ");
    let title: String = title.chars().take(MAX_TITLE_CHARS).collect();
    Some(Identity {
        cli_kind: None,
        title: title.trim_end().to_string(),
    })
}

/// Follows what is typed, and says what the last command was once it is submitted.
pub fn consume_input(buffer: &mut String, data: &str) -> Option<Identity> {
    if data.contains('\u{1b}') {
        return None;
    }
    let mut submitted = None;
    for c in data.chars() {
        match c {
            '\r' | '\n' => {
                submitted = of_command(buffer);
                buffer.clear();
            }
            '\u{8}' | '\u{7f}' => {
                buffer.pop();
            }
            '\t' => buffer.push(' '),
            '\u{3}' | '\u{4}' | '\u{15}' => buffer.clear(),
            c if c >= ' ' => buffer.push(c),
            _ => {}
        }
    }
    let extra = buffer.chars().count().saturating_sub(MAX_INPUT_CHARS);
    if extra > 0 {
        *buffer = buffer.chars().skip(extra).collect();
    }
    submitted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_named_after_what_they_run() {
        for (command, kind, title) in [
            ("codex", Some(CliKind::Codex), "Codex CLI"),
            (
                "FOO=1 sudo claude --resume",
                Some(CliKind::Claude),
                "Claude Code",
            ),
            ("npx @openai/codex", Some(CliKind::Codex), "Codex CLI"),
            (
                "pnpm dlx antigravity-cli",
                Some(CliKind::Antigravity),
                "Antigravity CLI",
            ),
            ("bun run dev --port 3", None, "bun run dev"),
            ("npm test", None, "npm test"),
            ("git push origin main", None, "git push"),
            ("/usr/bin/python3 'my app.py'", None, "python3 my app.py"),
        ] {
            let identity = of_command(command).unwrap();
            assert_eq!(
                (identity.cli_kind, &*identity.title),
                (kind, title),
                "{command}"
            );
        }
        for command in ["", "cd ..", "ls -la", "FOO=1", "sudo"] {
            assert_eq!(of_command(command), None, "{command}");
        }
        let node = "node /usr/lib/node_modules/@anthropic-ai/claude-code/cli.js";
        assert_eq!(of_process(node), Some(CliKind::Claude));
        assert_eq!(of_process("vim notes.txt"), None);
    }

    #[test]
    fn a_command_is_read_as_it_is_typed_and_corrected() {
        let mut buffer = String::new();
        assert_eq!(consume_input(&mut buffer, "clauz\u{7f}d"), None);
        assert_eq!(consume_input(&mut buffer, "\u{1b}[A"), None);
        let identity = consume_input(&mut buffer, "e\r").unwrap();
        assert_eq!(identity.cli_kind, Some(CliKind::Claude));
        assert_eq!(buffer, "");
        assert_eq!(consume_input(&mut buffer, "codex\u{3}\r"), None);
    }
}

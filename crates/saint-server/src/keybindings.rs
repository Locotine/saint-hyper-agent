//! Keybindings: parsing, validation, migration, default backfill, and persistence of the
//! user's `keybindings.json`.
//!
//! The file holds config rules (`{ key, command, when? }`). Clients never see those: the
//! contract (`ResolvedKeybindingsConfig` in `packages/contracts/src/keybindings.ts`) is a
//! list of compiled rules (`{ command, shortcut, whenAst? }`) merged with the shipped
//! defaults. The grammar mirrors `packages/shared/src/keybindingRules.ts`; the command
//! inventory mirrors `STATIC_KEYBINDING_COMMANDS`, which a test below checks.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const MAX_KEYBINDING_VALUE_LENGTH: usize = 64;
pub const MAX_KEYBINDING_WHEN_LENGTH: usize = 256;
pub const MAX_WHEN_EXPRESSION_DEPTH: usize = 64;
pub const MAX_SCRIPT_ID_LENGTH: usize = 24;
pub const MAX_KEYBINDINGS_COUNT: usize = 256;
pub const MAX_KEYBINDING_EDITS: usize = 64;
pub const UNASSIGNED_KEYBINDING_KEY: &str = "unassigned";

pub const KEYBINDING_EDIT_STALE_DETAIL: &str =
    "Shortcuts changed while you were editing. Review them and try again.";
pub const KEYBINDING_INVALID_RULE_DETAIL: &str = "invalid shortcut or condition expression";

pub fn keybinding_limit_detail() -> String {
    format!(
        "You have reached the limit of {MAX_KEYBINDINGS_COUNT} shortcuts. Remove some before adding more."
    )
}

/// Mirrors `STATIC_KEYBINDING_COMMANDS` in `packages/contracts/src/keybindings.ts`.
pub const STATIC_KEYBINDING_COMMANDS: &[&str] = &[
    "sidebar.toggle",
    "sidebar.search",
    "sidebar.activity",
    "sidebar.addProject",
    "sidebar.importThread",
    "space.previous",
    "space.next",
    "space.jump.1",
    "space.jump.2",
    "space.jump.3",
    "space.jump.4",
    "space.jump.5",
    "space.jump.6",
    "space.jump.7",
    "space.jump.8",
    "space.jump.9",
    "terminal.toggle",
    "terminal.split",
    "terminal.splitRight",
    "terminal.splitLeft",
    "terminal.splitDown",
    "terminal.splitUp",
    "terminal.new",
    "terminal.close",
    "terminal.workspace.newFullWidth",
    "terminal.workspace.closeActive",
    "terminal.workspace.terminal",
    "terminal.workspace.chat",
    "browser.toggle",
    "device.toggle",
    "diff.toggle",
    "diff.change.next",
    "diff.change.previous",
    "composer.focus.toggle",
    "chat.find",
    "modelPicker.toggle",
    "model.next",
    "model.previous",
    "model.effort.next",
    "traitsPicker.toggle",
    "settings.usage",
    "chat.new",
    "chat.newLatestProject",
    "chat.newChat",
    "chat.newLocal",
    "chat.newTerminal",
    "chat.newClaude",
    "chat.newCodex",
    "chat.split",
    "sidechat.toggle",
    "view.recent.next",
    "view.recent.previous",
    "thread.jump.1",
    "thread.jump.2",
    "thread.jump.3",
    "thread.jump.4",
    "thread.jump.5",
    "thread.jump.6",
    "thread.jump.7",
    "thread.jump.8",
    "thread.jump.9",
    "thread.copyId",
    "thread.archive",
    "thread.snooze",
    "thread.markUnread",
    "chat.visible.next",
    "chat.visible.previous",
    "chat.attention.next",
    "threadTab.next",
    "threadTab.previous",
    "threadTab.close",
    "editor.openFavorite",
    "editor.file.save",
    "editor.commands",
    "editor.rename",
    "editor.goToDefinition",
    "editor.findReferences",
    "editor.goToSymbol",
    "editor.goToLine",
    "editor.problems",
    "editor.quickFix",
    "editor.debug.start",
    "editor.debug.stop",
    "editor.debug.toggleBreakpoint",
    "editor.debug.stepOver",
    "editor.debug.stepInto",
    "editor.debug.stepOut",
    "git.commitAndPush",
    "search.files",
    "search.content",
];

/// Runtime snapshots reserve room for the shipped defaults on top of the user budget.
pub fn max_resolved_keybindings_count() -> usize {
    MAX_KEYBINDINGS_COUNT + 2 * STATIC_KEYBINDING_COMMANDS.len()
}

const TERMINAL_ESCAPE: &str = "!terminalFocus || isMac";
const THREAD_JUMP_GUARD: &str = "(!terminalFocus && !terminalWorkspaceOpen) || isMac";

/// The shipped bindings, in precedence order (later rules win).
const DEFAULT_KEYBINDINGS: &[(&str, &str, Option<&str>)] = &[
    ("mod+b", "sidebar.toggle", Some("!terminalFocus")),
    // Cmd-only on macOS so Ctrl+K stays kill-to-end-of-line; Ctrl+K elsewhere.
    ("cmd+k", "sidebar.search", None),
    ("ctrl+k", "sidebar.search", Some("!isMac")),
    ("mod+alt+u", "sidebar.activity", Some(TERMINAL_ESCAPE)),
    ("mod+shift+o", "sidebar.addProject", Some("!terminalFocus")),
    ("mod+i", "sidebar.importThread", Some("!terminalFocus")),
    (
        "mod+alt+arrowleft",
        "space.previous",
        Some("!terminalFocus"),
    ),
    ("mod+alt+arrowright", "space.next", Some("!terminalFocus")),
    ("mod+alt+1", "space.jump.1", Some(TERMINAL_ESCAPE)),
    ("mod+alt+2", "space.jump.2", Some(TERMINAL_ESCAPE)),
    ("mod+alt+3", "space.jump.3", Some(TERMINAL_ESCAPE)),
    ("mod+alt+4", "space.jump.4", Some(TERMINAL_ESCAPE)),
    ("mod+alt+5", "space.jump.5", Some(TERMINAL_ESCAPE)),
    ("mod+alt+6", "space.jump.6", Some(TERMINAL_ESCAPE)),
    ("mod+alt+7", "space.jump.7", Some(TERMINAL_ESCAPE)),
    ("mod+alt+8", "space.jump.8", Some(TERMINAL_ESCAPE)),
    ("mod+alt+9", "space.jump.9", Some(TERMINAL_ESCAPE)),
    ("mod+j", "terminal.toggle", None),
    ("mod+t", "terminal.new", Some("terminalFocus")),
    ("mod+w", "terminal.close", Some("terminalFocus")),
    ("mod+shift+j", "terminal.workspace.newFullWidth", None),
    (
        "mod+w",
        "terminal.workspace.closeActive",
        Some("terminalWorkspaceOpen"),
    ),
    (
        "mod+w",
        "threadTab.close",
        Some("!terminalFocus && !terminalWorkspaceOpen"),
    ),
    (
        "ctrl+1",
        "terminal.workspace.terminal",
        Some("terminalWorkspaceOpen"),
    ),
    (
        "ctrl+2",
        "terminal.workspace.chat",
        Some("terminalWorkspaceOpen"),
    ),
    ("mod+shift+b", "browser.toggle", Some("!terminalFocus")),
    ("mod+alt+s", "sidechat.toggle", Some(TERMINAL_ESCAPE)),
    ("mod+d", "diff.toggle", Some("!terminalFocus")),
    ("alt+arrowdown", "diff.change.next", Some("!terminalFocus")),
    (
        "alt+arrowup",
        "diff.change.previous",
        Some("!terminalFocus"),
    ),
    (
        "cmd+l",
        "composer.focus.toggle",
        Some("!terminalFocus && isMac"),
    ),
    (
        "ctrl+shift+l",
        "composer.focus.toggle",
        Some("!terminalFocus && !isMac"),
    ),
    ("mod+f", "chat.find", Some("!terminalFocus")),
    ("mod+p", "search.files", Some("!terminalFocus")),
    ("mod+shift+f", "search.content", Some("!terminalFocus")),
    ("mod+shift+m", "modelPicker.toggle", Some("!terminalFocus")),
    ("alt+]", "model.next", Some("!terminalFocus")),
    ("alt+[", "model.previous", Some("!terminalFocus")),
    ("shift+tab", "model.effort.next", Some("composerFocus")),
    ("mod+shift+e", "traitsPicker.toggle", Some("!terminalFocus")),
    ("mod+shift+u", "settings.usage", Some("!terminalFocus")),
    ("mod+n", "chat.new", Some(TERMINAL_ESCAPE)),
    (
        "mod+shift+n",
        "chat.newLatestProject",
        Some(TERMINAL_ESCAPE),
    ),
    ("mod+alt+n", "chat.newChat", Some(TERMINAL_ESCAPE)),
    ("mod+shift+t", "chat.newTerminal", Some(TERMINAL_ESCAPE)),
    ("mod+alt+c", "chat.newClaude", Some(TERMINAL_ESCAPE)),
    ("mod+alt+x", "chat.newCodex", Some(TERMINAL_ESCAPE)),
    ("mod+\\", "chat.split", Some(TERMINAL_ESCAPE)),
    ("ctrl+tab", "view.recent.next", None),
    ("ctrl+shift+tab", "view.recent.previous", None),
    ("mod+1", "thread.jump.1", Some(THREAD_JUMP_GUARD)),
    ("mod+2", "thread.jump.2", Some(THREAD_JUMP_GUARD)),
    ("mod+3", "thread.jump.3", Some(THREAD_JUMP_GUARD)),
    ("mod+4", "thread.jump.4", Some(THREAD_JUMP_GUARD)),
    ("mod+5", "thread.jump.5", Some(THREAD_JUMP_GUARD)),
    ("mod+6", "thread.jump.6", Some(THREAD_JUMP_GUARD)),
    ("mod+7", "thread.jump.7", Some(THREAD_JUMP_GUARD)),
    ("mod+8", "thread.jump.8", Some(THREAD_JUMP_GUARD)),
    ("mod+9", "thread.jump.9", Some(THREAD_JUMP_GUARD)),
    ("mod+shift+c", "thread.copyId", Some(TERMINAL_ESCAPE)),
    ("mod+alt+shift+a", "thread.archive", Some(TERMINAL_ESCAPE)),
    ("mod+alt+shift+s", "thread.snooze", Some(TERMINAL_ESCAPE)),
    (
        "mod+alt+shift+u",
        "thread.markUnread",
        Some(TERMINAL_ESCAPE),
    ),
    ("mod+shift+]", "chat.visible.next", Some("!terminalFocus")),
    (
        "mod+shift+[",
        "chat.visible.previous",
        Some("!terminalFocus"),
    ),
    ("mod+alt+a", "chat.attention.next", Some(TERMINAL_ESCAPE)),
    ("mod+ctrl+arrowright", "threadTab.next", Some("isMac")),
    ("mod+ctrl+arrowleft", "threadTab.previous", Some("isMac")),
    (
        "ctrl+pagedown",
        "threadTab.next",
        Some("!terminalFocus && !isMac"),
    ),
    (
        "ctrl+pageup",
        "threadTab.previous",
        Some("!terminalFocus && !isMac"),
    ),
    (
        "meta+ctrl+p",
        "git.commitAndPush",
        Some("!terminalFocus && isMac"),
    ),
    (
        "ctrl+alt+p",
        "git.commitAndPush",
        Some("!terminalFocus && !isMac"),
    ),
    ("mod+o", "editor.openFavorite", None),
    ("mod+s", "editor.file.save", Some("!terminalFocus")),
    ("f1", "editor.commands", Some("!terminalFocus")),
    ("f2", "editor.rename", Some("!terminalFocus")),
    ("f12", "editor.goToDefinition", Some("!terminalFocus")),
    ("shift+f12", "editor.findReferences", Some("!terminalFocus")),
    ("mod+.", "editor.quickFix", Some("!terminalFocus")),
    ("f5", "editor.debug.start", Some("!terminalFocus")),
    ("shift+f5", "editor.debug.stop", Some("!terminalFocus")),
    (
        "f9",
        "editor.debug.toggleBreakpoint",
        Some("!terminalFocus"),
    ),
    ("f10", "editor.debug.stepOver", Some("!terminalFocus")),
    ("f11", "editor.debug.stepInto", Some("!terminalFocus")),
    ("shift+f11", "editor.debug.stepOut", Some("!terminalFocus")),
];

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeybindingRule {
    pub key: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
}

impl KeybindingRule {
    fn new(key: &str, command: &str, when: Option<&str>) -> Self {
        Self {
            key: key.to_string(),
            command: command.to_string(),
            when: when.map(str::to_string),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeybindingShortcut {
    pub key: String,
    pub meta_key: bool,
    pub ctrl_key: bool,
    pub shift_key: bool,
    pub alt_key: bool,
    pub mod_key: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum WhenNode {
    Identifier {
        name: String,
    },
    Not {
        node: Box<WhenNode>,
    },
    And {
        left: Box<WhenNode>,
        right: Box<WhenNode>,
    },
    Or {
        left: Box<WhenNode>,
        right: Box<WhenNode>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedKeybindingRule {
    pub command: String,
    pub shortcut: KeybindingShortcut,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_ast: Option<WhenNode>,
}

/// One step of a shortcut-editor change (`ServerKeybindingEdit`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum KeybindingEdit {
    Set {
        rule: KeybindingRule,
        #[serde(default)]
        replacing: Option<KeybindingRule>,
    },
    Remove {
        rule: KeybindingRule,
    },
    Reset {
        #[serde(default)]
        command: Option<String>,
    },
}

/// A non-fatal problem with the config file (`ServerConfigIssue`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigIssue {
    MalformedConfig { message: String },
    InvalidEntry { index: usize, message: String },
}

impl ConfigIssue {
    pub fn to_json(&self) -> Value {
        match self {
            Self::MalformedConfig { message } => {
                json!({ "kind": "keybindings.malformed-config", "message": message })
            }
            Self::InvalidEntry { index, message } => {
                json!({ "kind": "keybindings.invalid-entry", "index": index, "message": message })
            }
        }
    }
}

/// What clients see: compiled rules merged with defaults, plus non-fatal issues.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeybindingsState {
    pub keybindings: Vec<ResolvedKeybindingRule>,
    pub issues: Vec<ConfigIssue>,
}

impl KeybindingsState {
    pub fn keybindings_json(&self) -> Value {
        serde_json::to_value(&self.keybindings).unwrap_or_else(|_| json!([]))
    }

    pub fn issues_json(&self) -> Value {
        Value::Array(self.issues.iter().map(ConfigIssue::to_json).collect())
    }
}

/// Why a write was refused or failed; nothing was written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeybindingsWriteError {
    Rejected {
        reason: RejectReason,
        detail: String,
    },
    Config {
        path: String,
        detail: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectReason {
    Invalid,
    Stale,
    Limit,
}

impl KeybindingsWriteError {
    fn rejected(reason: RejectReason, detail: impl Into<String>) -> Self {
        Self::Rejected {
            reason,
            detail: detail.into(),
        }
    }

    fn invalid_rule() -> Self {
        Self::rejected(RejectReason::Invalid, KEYBINDING_INVALID_RULE_DETAIL)
    }

    pub fn message(&self) -> String {
        match self {
            Self::Rejected { detail, .. } => detail.clone(),
            Self::Config { path, detail } => {
                format!("Unable to parse keybindings config at {path}: {detail}")
            }
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Rejected {
                reason: RejectReason::Invalid,
                ..
            } => "KEYBINDINGS_EDIT_INVALID",
            Self::Rejected {
                reason: RejectReason::Stale,
                ..
            } => "KEYBINDINGS_EDIT_STALE",
            Self::Rejected {
                reason: RejectReason::Limit,
                ..
            } => "KEYBINDINGS_EDIT_LIMIT",
            Self::Config { .. } => "KEYBINDINGS_CONFIG_ERROR",
        }
    }
}

// ---------------------------------------------------------------------------
// Grammar (mirrors packages/shared/src/keybindingRules.ts)
// ---------------------------------------------------------------------------

fn normalize_key_token(token: &str) -> String {
    match token {
        "space" => " ".to_string(),
        "esc" => "escape".to_string(),
        other => other.to_string(),
    }
}

/// The shortcut a config key string such as `mod+shift+k` stands for.
pub fn parse_keybinding_shortcut(value: &str) -> Option<KeybindingShortcut> {
    let lowered = value.to_lowercase();
    let mut tokens: Vec<String> = lowered.split('+').map(|t| t.trim().to_string()).collect();
    let mut trailing_empty = 0;
    while tokens.last().is_some_and(String::is_empty) {
        trailing_empty += 1;
        tokens.pop();
    }
    if trailing_empty > 0 {
        tokens.push("+".to_string());
    }
    if tokens.is_empty() || tokens.iter().any(String::is_empty) {
        return None;
    }

    let mut key: Option<String> = None;
    let mut shortcut = KeybindingShortcut {
        key: String::new(),
        meta_key: false,
        ctrl_key: false,
        shift_key: false,
        alt_key: false,
        mod_key: false,
    };
    for token in &tokens {
        match token.as_str() {
            "cmd" | "meta" => shortcut.meta_key = true,
            "ctrl" | "control" => shortcut.ctrl_key = true,
            "shift" => shortcut.shift_key = true,
            "alt" | "option" => shortcut.alt_key = true,
            "mod" => shortcut.mod_key = true,
            other => {
                if key.is_some() {
                    return None;
                }
                key = Some(normalize_key_token(other));
            }
        }
    }
    shortcut.key = key?;
    Some(shortcut)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum WhenToken {
    Identifier(String),
    Not,
    And,
    Or,
    LParen,
    RParen,
}

fn tokenize_when_expression(expression: &str) -> Option<Vec<WhenToken>> {
    let chars: Vec<char> = expression.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        if current.is_whitespace() {
            index += 1;
            continue;
        }
        let next = chars.get(index + 1).copied();
        if current == '&' && next == Some('&') {
            tokens.push(WhenToken::And);
            index += 2;
            continue;
        }
        if current == '|' && next == Some('|') {
            tokens.push(WhenToken::Or);
            index += 2;
            continue;
        }
        match current {
            '!' => {
                tokens.push(WhenToken::Not);
                index += 1;
                continue;
            }
            '(' => {
                tokens.push(WhenToken::LParen);
                index += 1;
                continue;
            }
            ')' => {
                tokens.push(WhenToken::RParen);
                index += 1;
                continue;
            }
            _ => {}
        }
        if !(current.is_ascii_alphabetic() || current == '_') {
            return None;
        }
        let start = index;
        index += 1;
        while index < chars.len() {
            let c = chars[index];
            if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' {
                index += 1;
            } else {
                break;
            }
        }
        tokens.push(WhenToken::Identifier(chars[start..index].iter().collect()));
    }
    Some(tokens)
}

struct WhenParser {
    tokens: Vec<WhenToken>,
    index: usize,
}

impl WhenParser {
    fn peek(&self) -> Option<&WhenToken> {
        self.tokens.get(self.index)
    }

    fn parse_primary(&mut self, depth: usize) -> Option<WhenNode> {
        if depth > MAX_WHEN_EXPRESSION_DEPTH {
            return None;
        }
        match self.peek()?.clone() {
            WhenToken::Identifier(name) => {
                self.index += 1;
                Some(WhenNode::Identifier { name })
            }
            WhenToken::LParen => {
                self.index += 1;
                let node = self.parse_or(depth + 1)?;
                if self.peek() != Some(&WhenToken::RParen) {
                    return None;
                }
                self.index += 1;
                Some(node)
            }
            _ => None,
        }
    }

    fn parse_unary(&mut self, depth: usize) -> Option<WhenNode> {
        let mut not_count = 0;
        while self.peek() == Some(&WhenToken::Not) {
            self.index += 1;
            not_count += 1;
            if not_count > MAX_WHEN_EXPRESSION_DEPTH {
                return None;
            }
        }
        let mut node = self.parse_primary(depth)?;
        for _ in 0..not_count {
            node = WhenNode::Not {
                node: Box::new(node),
            };
        }
        Some(node)
    }

    fn parse_and(&mut self, depth: usize) -> Option<WhenNode> {
        let mut left = self.parse_unary(depth)?;
        while self.peek() == Some(&WhenToken::And) {
            self.index += 1;
            let right = self.parse_unary(depth)?;
            left = WhenNode::And {
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Some(left)
    }

    fn parse_or(&mut self, depth: usize) -> Option<WhenNode> {
        let mut left = self.parse_and(depth)?;
        while self.peek() == Some(&WhenToken::Or) {
            self.index += 1;
            let right = self.parse_and(depth)?;
            left = WhenNode::Or {
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Some(left)
    }
}

/// The condition tree a `when` expression stands for.
pub fn parse_keybinding_when_expression(expression: &str) -> Option<WhenNode> {
    let tokens = tokenize_when_expression(expression)?;
    if tokens.is_empty() {
        return None;
    }
    let mut parser = WhenParser { tokens, index: 0 };
    let ast = parser.parse_or(0)?;
    (parser.index == parser.tokens.len()).then_some(ast)
}

/// A config rule compiled to the shortcut and condition tree it stands for.
pub fn compile_keybinding_rule(rule: &KeybindingRule) -> Option<ResolvedKeybindingRule> {
    let shortcut = parse_keybinding_shortcut(&rule.key)?;
    let when_ast = match &rule.when {
        None => None,
        Some(when) => Some(parse_keybinding_when_expression(when)?),
    };
    Some(ResolvedKeybindingRule {
        command: rule.command.clone(),
        shortcut,
        when_ast,
    })
}

/// The config key string for `shortcut`, or None for a key the grammar cannot spell.
pub fn encode_keybinding_shortcut(shortcut: &KeybindingShortcut) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    if shortcut.mod_key {
        parts.push("mod");
    }
    if shortcut.meta_key {
        parts.push("meta");
    }
    if shortcut.ctrl_key {
        parts.push("ctrl");
    }
    if shortcut.alt_key {
        parts.push("alt");
    }
    if shortcut.shift_key {
        parts.push("shift");
    }
    if shortcut.key.is_empty() {
        return None;
    }
    if shortcut.key != "+" && shortcut.key.contains('+') {
        return None;
    }
    let key = if shortcut.key == " " {
        "space"
    } else {
        shortcut.key.as_str()
    };
    parts.push(key);
    Some(parts.join("+"))
}

fn when_precedence(node: &WhenNode) -> u8 {
    match node {
        WhenNode::Or { .. } => 1,
        WhenNode::And { .. } => 2,
        WhenNode::Not { .. } => 3,
        WhenNode::Identifier { .. } => 4,
    }
}

/// Writes a condition tree back as a `when` expression with only the parentheses it needs.
pub fn encode_keybinding_when(node: &WhenNode) -> String {
    let operand = |child: &WhenNode, needs_parens: bool| {
        if needs_parens {
            format!("({})", encode_keybinding_when(child))
        } else {
            encode_keybinding_when(child)
        }
    };
    let precedence = when_precedence(node);
    match node {
        WhenNode::Identifier { name } => name.clone(),
        WhenNode::Not { node: child } => {
            format!("!{}", operand(child, when_precedence(child) < precedence))
        }
        WhenNode::And { left, right } | WhenNode::Or { left, right } => {
            let op = if matches!(node, WhenNode::And { .. }) {
                "&&"
            } else {
                "||"
            };
            format!(
                "{} {op} {}",
                operand(left, when_precedence(left) < precedence),
                operand(right, when_precedence(right) <= precedence)
            )
        }
    }
}

fn is_unassigned_shortcut(shortcut: &KeybindingShortcut) -> bool {
    shortcut.key == UNASSIGNED_KEYBINDING_KEY
}

pub fn is_unassigned_keybinding_rule(rule: &KeybindingRule) -> bool {
    parse_keybinding_shortcut(&rule.key).is_some_and(|s| is_unassigned_shortcut(&s))
}

/// One string per distinct rule, however the config spelled it.
pub fn resolved_keybinding_rule_identity(rule: &ResolvedKeybindingRule) -> String {
    let key = if is_unassigned_shortcut(&rule.shortcut) {
        UNASSIGNED_KEYBINDING_KEY.to_string()
    } else {
        encode_keybinding_shortcut(&rule.shortcut).unwrap_or_else(|| rule.shortcut.key.clone())
    };
    let when = rule
        .when_ast
        .as_ref()
        .map(encode_keybinding_when)
        .unwrap_or_default();
    format!("{}\u{0}{key}\u{0}{when}", rule.command)
}

pub fn keybinding_rule_identity(rule: &KeybindingRule) -> Option<String> {
    compile_keybinding_rule(rule).map(|r| resolved_keybinding_rule_identity(&r))
}

// ---------------------------------------------------------------------------
// Validation (mirrors the KeybindingRule schema)
// ---------------------------------------------------------------------------

fn is_script_run_command(command: &str) -> bool {
    let Some(id) = command
        .strip_prefix("script.")
        .and_then(|r| r.strip_suffix(".run"))
    else {
        return false;
    };
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    id.chars().count() <= MAX_SCRIPT_ID_LENGTH
        && (first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

pub fn is_valid_keybinding_command(command: &str) -> bool {
    STATIC_KEYBINDING_COMMANDS.contains(&command) || is_script_run_command(command)
}

/// Decodes one file or wire entry the way the `KeybindingRule` schema does (trimming
/// `key` and `when`, ignoring extra properties), then checks that it compiles.
pub fn decode_keybinding_rule(entry: &Value) -> Result<KeybindingRule, String> {
    let Some(object) = entry.as_object() else {
        return Err(format!(
            "expected a rule object, got {}",
            describe_json_shape(entry)
        ));
    };
    let key = match object.get("key") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(other) => {
            return Err(format!(
                "\"key\": expected string, got {}",
                describe_json_shape(other)
            ))
        }
        None => return Err("\"key\": missing".to_string()),
    };
    if key.is_empty() || key.chars().count() > MAX_KEYBINDING_VALUE_LENGTH {
        return Err(format!(
            "\"key\": expected 1 to {MAX_KEYBINDING_VALUE_LENGTH} characters"
        ));
    }
    let command = match object.get("command") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => {
            return Err(format!(
                "\"command\": expected string, got {}",
                describe_json_shape(other)
            ));
        }
        None => return Err("\"command\": missing".to_string()),
    };
    if !is_valid_keybinding_command(&command) {
        return Err(format!("\"command\": unknown command {command:?}"));
    }
    let when = match object.get("when") {
        None => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim().to_string();
            if trimmed.is_empty() || trimmed.chars().count() > MAX_KEYBINDING_WHEN_LENGTH {
                return Err(format!(
                    "\"when\": expected 1 to {MAX_KEYBINDING_WHEN_LENGTH} characters"
                ));
            }
            Some(trimmed)
        }
        Some(other) => {
            return Err(format!(
                "\"when\": expected string, got {}",
                describe_json_shape(other)
            ));
        }
    };
    let rule = KeybindingRule { key, command, when };
    if compile_keybinding_rule(&rule).is_none() {
        return Err(format!(
            "Invalid keybinding rule: {KEYBINDING_INVALID_RULE_DETAIL}"
        ));
    }
    Ok(rule)
}

fn describe_json_shape(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
        Value::String(_) => "string",
        Value::Number(_) => "number",
        Value::Bool(_) => "boolean",
    }
}

// ---------------------------------------------------------------------------
// Defaults, merge, and edits
// ---------------------------------------------------------------------------

pub fn default_keybindings() -> Vec<KeybindingRule> {
    DEFAULT_KEYBINDINGS
        .iter()
        .map(|(key, command, when)| KeybindingRule::new(key, command, *when))
        .collect()
}

pub fn default_resolved_keybindings() -> Vec<ResolvedKeybindingRule> {
    compile_rules(&default_keybindings())
}

fn compile_rules(rules: &[KeybindingRule]) -> Vec<ResolvedKeybindingRule> {
    rules.iter().filter_map(compile_keybinding_rule).collect()
}

fn default_command_set() -> HashSet<&'static str> {
    DEFAULT_KEYBINDINGS
        .iter()
        .map(|(_, command, _)| *command)
        .collect()
}

fn same_resolved_rule(left: &KeybindingRule, right: &KeybindingRule) -> bool {
    match keybinding_rule_identity(left) {
        Some(identity) => keybinding_rule_identity(right).as_deref() == Some(identity.as_str()),
        None => false,
    }
}

fn shortcut_context(rule: &KeybindingRule) -> Option<String> {
    let encoded = encode_keybinding_shortcut(&parse_keybinding_shortcut(&rule.key)?)?;
    Some(format!(
        "{encoded}\u{0}{}",
        rule.when.as_deref().unwrap_or("")
    ))
}

fn has_same_shortcut_context(left: &KeybindingRule, right: &KeybindingRule) -> bool {
    match (shortcut_context(left), shortcut_context(right)) {
        (Some(l), Some(r)) => l == r,
        _ => false,
    }
}

fn shipped_rule_index(rule: &KeybindingRule) -> Option<usize> {
    let identity = keybinding_rule_identity(rule)?;
    default_keybindings()
        .iter()
        .position(|shipped| keybinding_rule_identity(shipped).as_deref() == Some(identity.as_str()))
}

/// Later rules win, and a few shipped bindings share a key on purpose. A rule matching a
/// shipped one goes back before the shipped rules that follow it; anything else is appended.
fn insert_keybinding_rule(rules: &[KeybindingRule], rule: KeybindingRule) -> Vec<KeybindingRule> {
    let mut next = rules.to_vec();
    let insert_at = shipped_rule_index(&rule).and_then(|shipped| {
        next.iter()
            .position(|existing| shipped_rule_index(existing).is_some_and(|i| i > shipped))
    });
    match insert_at {
        Some(index) => next.insert(index, rule),
        None => next.push(rule),
    }
    next
}

fn insert_shipped_rules(rules: &[KeybindingRule], command: &str) -> Vec<KeybindingRule> {
    default_keybindings()
        .into_iter()
        .filter(|rule| rule.command == command)
        .fold(rules.to_vec(), |next, rule| {
            insert_keybinding_rule(&next, rule)
        })
}

/// Startup may leave a shipped command with nothing on disk (its key was taken). Write
/// its shipped rules out before editing one, so the edit keeps its other bindings.
fn materialize_shipped_rules(rules: &[KeybindingRule], command: &str) -> Vec<KeybindingRule> {
    if rules.iter().any(|rule| rule.command == command) {
        rules.to_vec()
    } else {
        insert_shipped_rules(rules, command)
    }
}

fn is_valid_assignable_rule(rule: &KeybindingRule) -> bool {
    !is_unassigned_keybinding_rule(rule) && compile_keybinding_rule(rule).is_some()
}

fn has_resolved_rule(rules: &[KeybindingRule], rule: &KeybindingRule) -> bool {
    rules
        .iter()
        .any(|existing| same_resolved_rule(existing, rule))
}

fn validate_wire_rule(rule: &KeybindingRule) -> Result<KeybindingRule, KeybindingsWriteError> {
    let value = serde_json::to_value(rule).map_err(|_| KeybindingsWriteError::invalid_rule())?;
    decode_keybinding_rule(&value).map_err(|_| KeybindingsWriteError::invalid_rule())
}

/// Applies editor changes in order. A `set` that replaces a rule, or a `remove`, must name
/// a live rule; otherwise the editor acted on an old snapshot and the batch is refused.
pub fn apply_keybinding_edits(
    rules: &[KeybindingRule],
    edits: &[KeybindingEdit],
) -> Result<Vec<KeybindingRule>, KeybindingsWriteError> {
    let stale =
        || KeybindingsWriteError::rejected(RejectReason::Stale, KEYBINDING_EDIT_STALE_DETAIL);
    let mut next = rules.to_vec();
    for edit in edits {
        match edit {
            KeybindingEdit::Set { rule, replacing } => {
                let rule = validate_wire_rule(rule)?;
                if !is_valid_assignable_rule(&rule) {
                    return Err(KeybindingsWriteError::invalid_rule());
                }
                let replacing = replacing.as_ref().map(validate_wire_rule).transpose()?;
                if let Some(replacing) = &replacing {
                    if replacing.command != rule.command {
                        return Err(KeybindingsWriteError::rejected(
                            RejectReason::Invalid,
                            "a shortcut can only replace one of its own command",
                        ));
                    }
                }
                next = materialize_shipped_rules(&next, &rule.command);
                if let Some(replacing) = &replacing {
                    if !has_resolved_rule(&next, replacing) {
                        return Err(stale());
                    }
                }
                next.retain(|existing| {
                    !(existing.command == rule.command && is_unassigned_keybinding_rule(existing))
                        && !replacing
                            .as_ref()
                            .is_some_and(|r| same_resolved_rule(existing, r))
                        && !same_resolved_rule(existing, &rule)
                });
                next = insert_keybinding_rule(&next, rule);
            }
            KeybindingEdit::Remove { rule } => {
                let rule = validate_wire_rule(rule)?;
                next = materialize_shipped_rules(&next, &rule.command);
                if !has_resolved_rule(&next, &rule) {
                    return Err(stale());
                }
                next.retain(|existing| !same_resolved_rule(existing, &rule));
                // Only shipped commands need the marker: nothing re-adds a binding for a
                // command without a default.
                if default_command_set().contains(rule.command.as_str())
                    && !next.iter().any(|existing| existing.command == rule.command)
                {
                    next.push(KeybindingRule::new(
                        UNASSIGNED_KEYBINDING_KEY,
                        &rule.command,
                        None,
                    ));
                }
            }
            KeybindingEdit::Reset { command: None } => {
                // Project script shortcuts belong to their project, not to this reset.
                let mut reset = default_keybindings();
                reset.extend(
                    next.into_iter().filter(|rule| {
                        !STATIC_KEYBINDING_COMMANDS.contains(&rule.command.as_str())
                    }),
                );
                next = reset;
            }
            KeybindingEdit::Reset {
                command: Some(command),
            } => {
                if !is_valid_keybinding_command(command) {
                    return Err(KeybindingsWriteError::invalid_rule());
                }
                next.retain(|rule| &rule.command != command);
                next = insert_shipped_rules(&next, command);
            }
        }
    }
    Ok(next)
}

/// User rules override every default of their command; defaults for other commands stay.
pub fn merge_with_default_keybindings(
    custom: Vec<ResolvedKeybindingRule>,
) -> Vec<ResolvedKeybindingRule> {
    if custom.is_empty() {
        return default_resolved_keybindings();
    }
    // Legacy files may exceed the write cap: keep their newest rules within budget.
    let skip = custom.len().saturating_sub(MAX_KEYBINDINGS_COUNT);
    let active: Vec<ResolvedKeybindingRule> = custom.into_iter().skip(skip).collect();
    let overridden: HashSet<&str> = active.iter().map(|rule| rule.command.as_str()).collect();
    let mut merged: Vec<ResolvedKeybindingRule> = default_resolved_keybindings()
        .into_iter()
        .filter(|rule| !overridden.contains(rule.command.as_str()))
        .collect();
    merged.extend(active);
    merged
}

// ---------------------------------------------------------------------------
// Legacy normalization and default-rule migrations
// ---------------------------------------------------------------------------

fn legacy_command_alias(command: &str) -> Option<&'static str> {
    Some(match command {
        "commandPalette.toggle" => "sidebar.search",
        "composer.effortPicker.toggle" => "traitsPicker.toggle",
        "composer.modelPicker.toggle" => "modelPicker.toggle",
        "effortPicker.toggle" => "traitsPicker.toggle",
        "reasoningPicker.toggle" => "traitsPicker.toggle",
        "thread.previous" => "chat.visible.previous",
        "thread.next" => "chat.visible.next",
        _ => return None,
    })
}

fn is_retired_legacy_command(command: &str) -> bool {
    if matches!(command, "chat.newGemini" | "chat.newCursor") {
        return true;
    }
    let rest = command.strip_prefix("composer.").unwrap_or(command);
    rest.strip_prefix("modelPicker.jump.")
        .is_some_and(|digit| digit.len() == 1 && matches!(digit.as_bytes()[0], b'1'..=b'9'))
}

const CREATION_COMMANDS_WITH_TERMINAL_ESCAPE: &[&str] = &[
    "chat.new",
    "chat.newLatestProject",
    "chat.newChat",
    "chat.newLocal",
    "chat.newTerminal",
    "chat.newClaude",
    "chat.newCodex",
    "chat.split",
];

fn migrate_outdated_default_rule(rule: KeybindingRule) -> (KeybindingRule, bool) {
    // The first Mac tab defaults collided with space navigation.
    let tab_arrow = match rule.command.as_str() {
        "threadTab.next" => Some("arrowright"),
        "threadTab.previous" => Some("arrowleft"),
        _ => None,
    };
    if let Some(arrow) = tab_arrow {
        if rule.key == format!("mod+alt+{arrow}") && rule.when.as_deref() == Some("isMac") {
            return (
                KeybindingRule {
                    key: format!("mod+ctrl+{arrow}"),
                    ..rule
                },
                true,
            );
        }
    }
    let recent = match rule.command.as_str() {
        "view.recent.next" => Some("ctrl+tab"),
        "view.recent.previous" => Some("ctrl+shift+tab"),
        _ => None,
    };
    if recent.is_some_and(|key| rule.key == key) && rule.when.as_deref() == Some("!terminalFocus") {
        return (KeybindingRule { when: None, ..rule }, true);
    }
    (rule, false)
}

/// Every rewrite of an outdated shipped default, in loader order. Writes go through it too.
fn migrate_outdated_default_rules(rules: Vec<KeybindingRule>) -> (Vec<KeybindingRule>, usize) {
    let mut migrated = 0;
    let per_rule: Vec<KeybindingRule> = rules
        .into_iter()
        .map(|rule| {
            let (rule, changed) = migrate_outdated_default_rule(rule);
            migrated += usize::from(changed);
            rule
        })
        .collect();

    // `mod+k` sidebar search expands to the Cmd/Ctrl pair.
    let mut expanded = Vec::with_capacity(per_rule.len());
    for rule in per_rule {
        if rule.command == "sidebar.search" && rule.key == "mod+k" && rule.when.is_none() {
            migrated += 1;
            expanded.push(KeybindingRule::new("cmd+k", "sidebar.search", None));
            expanded.push(KeybindingRule::new(
                "ctrl+k",
                "sidebar.search",
                Some("!isMac"),
            ));
        } else {
            expanded.push(rule);
        }
    }

    // Creation commands gain the `|| isMac` terminal escape hatch.
    let relaxed: Vec<KeybindingRule> = expanded
        .into_iter()
        .map(|rule| {
            if rule.when.as_deref() == Some("!terminalFocus")
                && CREATION_COMMANDS_WITH_TERMINAL_ESCAPE.contains(&rule.command.as_str())
            {
                migrated += 1;
                KeybindingRule {
                    when: Some(TERMINAL_ESCAPE.to_string()),
                    ..rule
                }
            } else {
                rule
            }
        })
        .collect();

    // Workspace tabs move to literal Ctrl; thread jumps gain the macOS escape hatch.
    let numbered: Vec<KeybindingRule> = relaxed
        .into_iter()
        .map(|rule| {
            let outdated_workspace = match rule.command.as_str() {
                "terminal.workspace.terminal" => Some(("mod+1", "ctrl+1")),
                "terminal.workspace.chat" => Some(("mod+2", "ctrl+2")),
                _ => None,
            };
            if let Some((old, new)) = outdated_workspace {
                if rule.key == old && rule.when.as_deref() == Some("terminalWorkspaceOpen") {
                    migrated += 1;
                    return KeybindingRule {
                        key: new.to_string(),
                        ..rule
                    };
                }
            }
            if let Some(digit) = rule.command.strip_prefix("thread.jump.") {
                if digit.len() == 1
                    && matches!(digit.as_bytes()[0], b'1'..=b'9')
                    && rule.key == format!("mod+{digit}")
                    && rule.when.as_deref() == Some("!terminalFocus && !terminalWorkspaceOpen")
                {
                    migrated += 1;
                    return KeybindingRule {
                        when: Some(THREAD_JUMP_GUARD.to_string()),
                        ..rule
                    };
                }
            }
            rule
        })
        .collect();

    // An expansion can recreate a rule the config already holds; keep its later copy.
    let identities: Vec<Option<String>> = numbered.iter().map(keybinding_rule_identity).collect();
    let deduped = numbered
        .into_iter()
        .enumerate()
        .filter(|(index, _)| match &identities[*index] {
            None => true,
            Some(identity) => !identities[index + 1..]
                .iter()
                .any(|later| later.as_ref() == Some(identity)),
        })
        .map(|(_, rule)| rule)
        .collect();
    (deduped, migrated)
}

// ---------------------------------------------------------------------------
// File decoding
// ---------------------------------------------------------------------------

/// A file entry that did not decode; written back verbatim so a save never destroys it.
#[derive(Clone, Debug, PartialEq)]
struct InvalidEntry {
    index: usize,
    entry: Value,
    detail: String,
}

#[derive(Clone, Debug, PartialEq)]
struct CustomConfig {
    rules: Vec<KeybindingRule>,
    invalid_entries: Vec<InvalidEntry>,
    migrated_legacy_count: usize,
    migrated_default_count: usize,
    migrated_shape: bool,
}

impl CustomConfig {
    fn empty() -> Self {
        Self {
            rules: Vec::new(),
            invalid_entries: Vec::new(),
            migrated_legacy_count: 0,
            migrated_default_count: 0,
            migrated_shape: false,
        }
    }

    fn needs_rewrite(&self) -> bool {
        self.migrated_legacy_count > 0 || self.migrated_default_count > 0 || self.migrated_shape
    }

    fn to_state(&self) -> KeybindingsState {
        KeybindingsState {
            keybindings: merge_with_default_keybindings(compile_rules(&self.rules)),
            issues: self
                .invalid_entries
                .iter()
                .map(|invalid| ConfigIssue::InvalidEntry {
                    index: invalid.index,
                    message: trim_issue_message(&invalid.detail),
                })
                .collect(),
        }
    }
}

enum LoadResult {
    Loaded(CustomConfig),
    Malformed(String),
}

fn trim_issue_message(message: &str) -> String {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        "Invalid keybindings configuration.".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Tolerates non-canonical top-level shapes (empty, `null`, `{}`, `{"keybindings": [...]}`,
/// a single rule) and flags them so the file is rewritten as a JSON array.
fn decode_raw_entries(raw: &str) -> Result<(Vec<Value>, bool), String> {
    if raw.trim().is_empty() {
        return Ok((Vec::new(), true));
    }
    let parsed: Value =
        serde_json::from_str(raw).map_err(|error| format!("expected JSON array ({error})"))?;
    match parsed {
        Value::Array(entries) => Ok((entries, false)),
        Value::Null => Ok((Vec::new(), true)),
        Value::Object(ref record) => {
            if let Some(Value::Array(entries)) = record.get("keybindings") {
                return Ok((entries.clone(), true));
            }
            if record.is_empty() {
                return Ok((Vec::new(), true));
            }
            if record.get("key").is_some_and(Value::is_string)
                && record.get("command").is_some_and(Value::is_string)
            {
                return Ok((vec![parsed.clone()], true));
            }
            Err("expected JSON array, got object".to_string())
        }
        other => Err(format!(
            "expected JSON array, got {}",
            describe_json_shape(&other)
        )),
    }
}

fn decode_custom_config(raw: &str) -> LoadResult {
    let (entries, migrated_shape) = match decode_raw_entries(raw) {
        Ok(result) => result,
        Err(detail) => return LoadResult::Malformed(detail),
    };
    let mut rules = Vec::new();
    let mut invalid_entries = Vec::new();
    let mut migrated_legacy_count = 0;
    for (index, entry) in entries.into_iter().enumerate() {
        let command = entry
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_string);
        if command.as_deref().is_some_and(is_retired_legacy_command) {
            migrated_legacy_count += 1;
            continue;
        }
        let normalized = match command.as_deref().and_then(legacy_command_alias) {
            Some(alias) => {
                migrated_legacy_count += 1;
                let mut entry = entry.clone();
                if let Some(object) = entry.as_object_mut() {
                    object.insert("command".to_string(), Value::String(alias.to_string()));
                }
                entry
            }
            None => entry.clone(),
        };
        match decode_keybinding_rule(&normalized) {
            Ok(rule) => rules.push(rule),
            Err(detail) => invalid_entries.push(InvalidEntry {
                index,
                entry,
                detail,
            }),
        }
    }
    let (rules, migrated_default_count) = migrate_outdated_default_rules(rules);
    LoadResult::Loaded(CustomConfig {
        rules,
        invalid_entries,
        migrated_legacy_count,
        migrated_default_count,
        migrated_shape,
    })
}

// ---------------------------------------------------------------------------
// Runtime: cached snapshot, startup sync, writes
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct Fingerprint {
    len: u64,
    modified: Option<SystemTime>,
}

fn fingerprint(path: &Path) -> Option<Fingerprint> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(Fingerprint {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

struct Cached {
    fingerprint: Option<Fingerprint>,
    state: KeybindingsState,
}

/// Owns `keybindings.json`. Reads are cached by file fingerprint so an external edit is
/// picked up on the next read; writes are serialized and atomic.
pub struct KeybindingsRuntime {
    path: PathBuf,
    write_lock: Mutex<()>,
    cache: Mutex<Option<Cached>>,
    last_published: Mutex<Option<Option<Fingerprint>>>,
}

impl KeybindingsRuntime {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            write_lock: Mutex::new(()),
            cache: Mutex::new(None),
            last_published: Mutex::new(None),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn path_display(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    fn load_custom(&self) -> Result<LoadResult, KeybindingsWriteError> {
        match std::fs::read_to_string(&self.path) {
            Ok(raw) => Ok(decode_custom_config(&raw)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(LoadResult::Loaded(CustomConfig::empty()))
            }
            Err(error) => Err(KeybindingsWriteError::Config {
                path: self.path_display(),
                detail: format!("failed to read keybindings config ({error})"),
            }),
        }
    }

    fn load_writable(&self) -> Result<CustomConfig, KeybindingsWriteError> {
        match self.load_custom()? {
            LoadResult::Loaded(config) => Ok(config),
            LoadResult::Malformed(detail) => Err(KeybindingsWriteError::Config {
                path: self.path_display(),
                detail,
            }),
        }
    }

    fn state_from_disk(&self) -> KeybindingsState {
        match self.load_custom() {
            Ok(LoadResult::Loaded(config)) => config.to_state(),
            Ok(LoadResult::Malformed(detail)) => KeybindingsState {
                keybindings: default_resolved_keybindings(),
                issues: vec![ConfigIssue::MalformedConfig {
                    message: trim_issue_message(&detail),
                }],
            },
            Err(error) => KeybindingsState {
                keybindings: default_resolved_keybindings(),
                issues: vec![ConfigIssue::MalformedConfig {
                    message: trim_issue_message(&error.message()),
                }],
            },
        }
    }

    /// The current snapshot, reloaded when the file changed since the last read.
    pub fn snapshot(&self) -> KeybindingsState {
        let current = fingerprint(&self.path);
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = cache.as_ref() {
            if cached.fingerprint == current {
                return cached.state.clone();
            }
        }
        let state = self.state_from_disk();
        *cache = Some(Cached {
            fingerprint: current,
            state: state.clone(),
        });
        state
    }

    /// Returns the new snapshot when the file changed since the last call (first call
    /// only records the baseline). Drives change notifications for external edits.
    pub fn poll_external_change(&self) -> Option<KeybindingsState> {
        let current = fingerprint(&self.path);
        let mut last = self
            .last_published
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match last.as_ref() {
            None => {
                *last = Some(current);
                None
            }
            Some(previous) if *previous == current => None,
            Some(_) => {
                *last = Some(current);
                drop(last);
                Some(self.snapshot())
            }
        }
    }

    fn mark_published(&self) {
        let current = fingerprint(&self.path);
        *self
            .last_published
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(current);
    }

    fn write_rules(
        &self,
        rules: &[KeybindingRule],
        invalid: &[InvalidEntry],
    ) -> Result<(), KeybindingsWriteError> {
        let mut entries: Vec<Value> = rules
            .iter()
            .map(|rule| serde_json::to_value(rule).unwrap_or(Value::Null))
            .collect();
        entries.extend(invalid.iter().map(|entry| entry.entry.clone()));
        let mut contents =
            serde_json::to_string_pretty(&Value::Array(entries)).map_err(|error| {
                KeybindingsWriteError::Config {
                    path: self.path_display(),
                    detail: format!("failed to encode keybindings config ({error})"),
                }
            })?;
        contents.push('\n');
        write_file_atomically(&self.path, contents.as_bytes()).map_err(|error| {
            KeybindingsWriteError::Config {
                path: self.path_display(),
                detail: format!("failed to write keybindings config ({error})"),
            }
        })
    }

    /// Creates the file with the defaults, or backfills shipped commands it lacks and
    /// rewrites migrated entries. A file with problems is left untouched.
    pub fn sync_defaults_on_startup(&self) -> Result<(), KeybindingsWriteError> {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let result = self.sync_defaults_locked();
        self.mark_published();
        result
    }

    fn sync_defaults_locked(&self) -> Result<(), KeybindingsWriteError> {
        if !self.path.exists() {
            if let Some(parent) = self.path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            return self.write_rules(&default_keybindings(), &[]);
        }
        let config = match self.load_custom()? {
            LoadResult::Malformed(detail) => {
                tracing::warn!(path = %self.path.display(), %detail, "skipping keybindings default sync: malformed config");
                return Ok(());
            }
            LoadResult::Loaded(config) => config,
        };
        if !config.invalid_entries.is_empty() {
            tracing::warn!(
                path = %self.path.display(),
                invalid = config.invalid_entries.len(),
                "skipping keybindings default sync: config has invalid entries"
            );
            return Ok(());
        }
        let existing: HashSet<&str> = config
            .rules
            .iter()
            .map(|rule| rule.command.as_str())
            .collect();
        let mut missing = Vec::new();
        for default in default_keybindings() {
            if existing.contains(default.command.as_str()) {
                continue;
            }
            if let Some(conflict) = config
                .rules
                .iter()
                .find(|rule| has_same_shortcut_context(rule, &default))
            {
                tracing::warn!(
                    default_command = %default.command,
                    conflicting_command = %conflict.command,
                    key = %default.key,
                    "skipping default keybinding: shortcut already used"
                );
                continue;
            }
            missing.push(default);
        }
        let exceeds = !missing.is_empty()
            && exceeds_limit(config.rules.len(), config.rules.len() + missing.len());
        if exceeds {
            tracing::warn!(
                max = MAX_KEYBINDINGS_COUNT,
                "skipping default keybinding backfill at max entries"
            );
        }
        if missing.is_empty() || exceeds {
            if config.needs_rewrite() {
                self.write_rules(&config.rules, &[])?;
            }
            return Ok(());
        }
        let mut next = config.rules.clone();
        next.extend(missing);
        self.write_rules(&next, &[])
    }

    fn persist(
        &self,
        current: &CustomConfig,
        edited: Vec<KeybindingRule>,
    ) -> Result<KeybindingsState, KeybindingsWriteError> {
        let (next, _) = migrate_outdated_default_rules(edited);
        if exceeds_limit(current.rules.len(), next.len()) {
            return Err(KeybindingsWriteError::rejected(
                RejectReason::Limit,
                keybinding_limit_detail(),
            ));
        }
        let invalid: Vec<InvalidEntry> = current
            .invalid_entries
            .iter()
            .enumerate()
            .map(|(offset, entry)| InvalidEntry {
                index: next.len() + offset,
                ..entry.clone()
            })
            .collect();
        self.write_rules(&next, &invalid)?;
        let config = CustomConfig {
            rules: next,
            invalid_entries: invalid,
            ..CustomConfig::empty()
        };
        let state = config.to_state();
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(Cached {
            fingerprint: fingerprint(&self.path),
            state: state.clone(),
        });
        self.mark_published();
        Ok(state)
    }

    /// Adds `rule`; replaces only `replacing` when given, otherwise every rule of the command.
    pub fn upsert(
        &self,
        rule: &KeybindingRule,
        replacing: Option<&KeybindingRule>,
    ) -> Result<KeybindingsState, KeybindingsWriteError> {
        let rule = validate_wire_rule(rule)?;
        let replacing = replacing.map(validate_wire_rule).transpose()?;
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.load_writable()?;
        let mut next: Vec<KeybindingRule> = current
            .rules
            .iter()
            .filter(|existing| {
                // A command that gains a binding is no longer unassigned.
                if existing.command == rule.command && is_unassigned_keybinding_rule(existing) {
                    return false;
                }
                match &replacing {
                    Some(replacing) => !same_resolved_rule(existing, replacing),
                    None => existing.command != rule.command,
                }
            })
            .cloned()
            .collect();
        next.push(rule);
        self.persist(&current, next)
    }

    /// Applies editor changes in order and persists them in one write.
    pub fn edit(
        &self,
        edits: &[KeybindingEdit],
    ) -> Result<KeybindingsState, KeybindingsWriteError> {
        if edits.is_empty() || edits.len() > MAX_KEYBINDING_EDITS {
            return Err(KeybindingsWriteError::rejected(
                RejectReason::Invalid,
                format!("expected 1 to {MAX_KEYBINDING_EDITS} shortcut edits"),
            ));
        }
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.load_writable()?;
        let next = apply_keybinding_edits(&current.rules, edits)?;
        self.persist(&current, next)
    }
}

// Loading tolerates a file already over the cap; a write may only shrink it there.
fn exceeds_limit(previous: usize, next: usize) -> bool {
    next > MAX_KEYBINDINGS_COUNT && next > previous
}

/// Replaces a file in one step and keeps its permissions.
pub(crate) fn write_file_atomically(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    replace_file(path, contents, false)
}

/// Replaces a file that holds secrets in one step. Only this user can read it afterwards, also
/// when the old one was open to others.
pub(crate) fn write_secret_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    replace_file(path, contents, true)
}

fn replace_file(path: &Path, contents: &[u8], private: bool) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = parent.join(format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        #[cfg(unix)]
        if let Some(existing) = std::fs::metadata(path).ok().filter(|_| !private) {
            let _ = std::fs::set_permissions(&temp, existing.permissions());
        }
        let _ = private;
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(key: &str, command: &str, when: Option<&str>) -> KeybindingRule {
        KeybindingRule::new(key, command, when)
    }

    fn temp_runtime(contents: Option<&str>) -> (tempdir::Dir, KeybindingsRuntime) {
        let dir = tempdir::Dir::new();
        let path = dir.path.join("keybindings.json");
        if let Some(contents) = contents {
            std::fs::write(&path, contents).unwrap();
        }
        (dir, KeybindingsRuntime::new(path))
    }

    mod tempdir {
        pub struct Dir {
            pub path: std::path::PathBuf,
        }
        impl Dir {
            pub fn new() -> Self {
                let path = std::env::temp_dir()
                    .join(format!("saint-keybindings-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&path).unwrap();
                Self { path }
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.path);
            }
        }
    }

    #[test]
    fn static_commands_match_contracts() {
        let source = include_str!("../../../packages/contracts/src/keybindings.ts");
        let start = source
            .find("export const STATIC_KEYBINDING_COMMANDS = [")
            .expect("list start");
        let body = &source[start..];
        let end = body.find("] as const;").expect("list end");
        let contract: Vec<&str> = body[..end]
            .lines()
            .filter_map(|line| {
                line.trim()
                    .strip_prefix('"')
                    .and_then(|l| l.strip_suffix("\","))
            })
            .collect();
        assert_eq!(contract, STATIC_KEYBINDING_COMMANDS);
    }

    #[test]
    fn contract_limits_match() {
        let source = include_str!("../../../packages/contracts/src/keybindings.ts");
        assert!(source.contains(&format!(
            "MAX_KEYBINDING_VALUE_LENGTH = {MAX_KEYBINDING_VALUE_LENGTH};"
        )));
        assert!(source.contains(&format!(
            "MAX_KEYBINDING_WHEN_LENGTH = {MAX_KEYBINDING_WHEN_LENGTH};"
        )));
        assert!(source.contains(&format!(
            "MAX_WHEN_EXPRESSION_DEPTH = {MAX_WHEN_EXPRESSION_DEPTH};"
        )));
        assert!(source.contains(&format!("MAX_SCRIPT_ID_LENGTH = {MAX_SCRIPT_ID_LENGTH};")));
        assert!(source.contains(&format!("MAX_KEYBINDINGS_COUNT = {MAX_KEYBINDINGS_COUNT};")));
        let server = include_str!("../../../packages/contracts/src/server.ts");
        assert!(server.contains(&format!("MAX_KEYBINDING_EDITS = {MAX_KEYBINDING_EDITS};")));
    }

    #[test]
    fn every_default_compiles_and_uses_a_known_command() {
        for rule in default_keybindings() {
            assert!(
                is_valid_keybinding_command(&rule.command),
                "{}",
                rule.command
            );
            assert!(compile_keybinding_rule(&rule).is_some(), "{rule:?}");
        }
        assert_eq!(
            default_resolved_keybindings().len(),
            DEFAULT_KEYBINDINGS.len()
        );
    }

    #[test]
    fn parses_shortcuts() {
        let s = parse_keybinding_shortcut("Mod+Shift+K").unwrap();
        assert_eq!(s.key, "k");
        assert!(s.mod_key && s.shift_key && !s.meta_key && !s.ctrl_key && !s.alt_key);
        assert_eq!(parse_keybinding_shortcut("ctrl++").unwrap().key, "+");
        assert_eq!(parse_keybinding_shortcut("space").unwrap().key, " ");
        assert_eq!(parse_keybinding_shortcut("esc").unwrap().key, "escape");
        assert!(parse_keybinding_shortcut("a+b").is_none());
        assert!(parse_keybinding_shortcut("ctrl").is_none());
        assert!(parse_keybinding_shortcut("ctrl+ +k").is_none());
    }

    #[test]
    fn parses_and_encodes_when_expressions() {
        let ast =
            parse_keybinding_when_expression("(!terminalFocus && !terminalWorkspaceOpen) || isMac")
                .unwrap();
        assert_eq!(
            encode_keybinding_when(&ast),
            "!terminalFocus && !terminalWorkspaceOpen || isMac"
        );
        let ast = parse_keybinding_when_expression("a && (b || c)").unwrap();
        assert_eq!(encode_keybinding_when(&ast), "a && (b || c)");
        assert!(parse_keybinding_when_expression("a &&").is_none());
        assert!(parse_keybinding_when_expression("a b").is_none());
        assert!(parse_keybinding_when_expression("").is_none());
        assert!(parse_keybinding_when_expression("a == b").is_none());
        let deep = format!("{}a{}", "(".repeat(70), ")".repeat(70));
        assert!(parse_keybinding_when_expression(&deep).is_none());
    }

    #[test]
    fn resolved_rule_serializes_to_contract_shape() {
        let resolved =
            compile_keybinding_rule(&rule("mod+b", "sidebar.toggle", Some("!terminalFocus")))
                .unwrap();
        assert_eq!(
            serde_json::to_value(&resolved).unwrap(),
            json!({
                "command": "sidebar.toggle",
                "shortcut": {
                    "key": "b", "metaKey": false, "ctrlKey": false,
                    "shiftKey": false, "altKey": false, "modKey": true
                },
                "whenAst": { "type": "not", "node": { "type": "identifier", "name": "terminalFocus" } }
            })
        );
        let plain = compile_keybinding_rule(&rule("mod+j", "terminal.toggle", None)).unwrap();
        assert!(serde_json::to_value(&plain)
            .unwrap()
            .get("whenAst")
            .is_none());
    }

    #[test]
    fn validates_commands() {
        assert!(is_valid_keybinding_command("script.build-app.run"));
        assert!(!is_valid_keybinding_command("script.Build.run"));
        assert!(!is_valid_keybinding_command("script..run"));
        assert!(!is_valid_keybinding_command(&format!(
            "script.{}.run",
            "a".repeat(25)
        )));
        assert!(!is_valid_keybinding_command("nope.command"));
    }

    #[test]
    fn decode_reports_invalid_entries_and_migrates_legacy_ones() {
        let raw = r#"[
            {"key": "mod+b", "command": "sidebar.toggle"},
            {"key": "mod+e", "command": "commandPalette.toggle"},
            {"key": "mod+g", "command": "chat.newGemini"},
            {"key": "mod+1", "command": "composer.modelPicker.jump.1"},
            {"key": "a+b", "command": "diff.toggle"},
            {"key": "mod+x", "command": "unknown.cmd"},
            {"key": "  mod+y  ", "command": "chat.find", "when": " composerFocus ", "extra": 1}
        ]"#;
        let LoadResult::Loaded(config) = decode_custom_config(raw) else {
            panic!("malformed")
        };
        assert_eq!(config.migrated_legacy_count, 3);
        assert_eq!(
            config.rules,
            vec![
                rule("mod+b", "sidebar.toggle", None),
                rule("mod+e", "sidebar.search", None),
                rule("mod+y", "chat.find", Some("composerFocus")),
            ]
        );
        let indexes: Vec<usize> = config.invalid_entries.iter().map(|e| e.index).collect();
        assert_eq!(indexes, vec![4, 5]);
        let state = config.to_state();
        assert_eq!(state.issues.len(), 2);
        assert!(state
            .keybindings
            .iter()
            .any(|r| r.command == "terminal.toggle"));
        assert_eq!(
            state
                .keybindings
                .iter()
                .filter(|r| r.command == "sidebar.toggle")
                .count(),
            1
        );
    }

    #[test]
    fn tolerated_shapes_and_malformed_files() {
        for raw in ["", "null", "{}"] {
            let LoadResult::Loaded(c) = decode_custom_config(raw) else {
                panic!("{raw}")
            };
            assert!(c.migrated_shape && c.rules.is_empty());
        }
        let LoadResult::Loaded(c) = decode_custom_config(
            r#"{"keybindings":[{"key":"mod+j","command":"terminal.toggle"}]}"#,
        ) else {
            panic!()
        };
        assert_eq!(c.rules.len(), 1);
        assert!(matches!(
            decode_custom_config("[1,"),
            LoadResult::Malformed(_)
        ));
        assert!(matches!(
            decode_custom_config("42"),
            LoadResult::Malformed(_)
        ));
    }

    #[test]
    fn migrates_outdated_defaults() {
        let (rules, count) = migrate_outdated_default_rules(vec![
            rule("mod+k", "sidebar.search", None),
            rule("mod+n", "chat.new", Some("!terminalFocus")),
            rule(
                "mod+1",
                "terminal.workspace.terminal",
                Some("terminalWorkspaceOpen"),
            ),
            rule(
                "mod+3",
                "thread.jump.3",
                Some("!terminalFocus && !terminalWorkspaceOpen"),
            ),
            rule("ctrl+tab", "view.recent.next", Some("!terminalFocus")),
            rule("mod+alt+arrowright", "threadTab.next", Some("isMac")),
        ]);
        assert_eq!(count, 6);
        assert_eq!(
            rules,
            vec![
                rule("cmd+k", "sidebar.search", None),
                rule("ctrl+k", "sidebar.search", Some("!isMac")),
                rule("mod+n", "chat.new", Some(TERMINAL_ESCAPE)),
                rule(
                    "ctrl+1",
                    "terminal.workspace.terminal",
                    Some("terminalWorkspaceOpen")
                ),
                rule("mod+3", "thread.jump.3", Some(THREAD_JUMP_GUARD)),
                rule("ctrl+tab", "view.recent.next", None),
                rule("mod+ctrl+arrowright", "threadTab.next", Some("isMac")),
            ]
        );
    }

    #[test]
    fn startup_creates_and_backfills_the_file() {
        let (_dir, runtime) = temp_runtime(None);
        runtime.sync_defaults_on_startup().unwrap();
        let written: Vec<KeybindingRule> =
            serde_json::from_str(&std::fs::read_to_string(runtime.path()).unwrap()).unwrap();
        assert_eq!(written, default_keybindings());

        let (_dir, runtime) = temp_runtime(Some(r#"[{"key":"mod+j","command":"sidebar.toggle"}]"#));
        runtime.sync_defaults_on_startup().unwrap();
        let written: Vec<KeybindingRule> =
            serde_json::from_str(&std::fs::read_to_string(runtime.path()).unwrap()).unwrap();
        assert_eq!(written[0], rule("mod+j", "sidebar.toggle", None));
        // terminal.toggle's default key is taken by the custom rule's context, so it is skipped.
        assert!(!written.iter().any(|r| r.command == "terminal.toggle"));
        assert!(written.iter().any(|r| r.command == "chat.new"));
        assert!(!written
            .iter()
            .skip(1)
            .any(|r| r.command == "sidebar.toggle"));
    }

    #[test]
    fn startup_leaves_problem_files_alone() {
        let raw = r#"[{"key":"a+b","command":"diff.toggle"}]"#;
        let (_dir, runtime) = temp_runtime(Some(raw));
        runtime.sync_defaults_on_startup().unwrap();
        assert_eq!(std::fs::read_to_string(runtime.path()).unwrap(), raw);
        let (_dir, runtime) = temp_runtime(Some("[oops"));
        runtime.sync_defaults_on_startup().unwrap();
        assert_eq!(std::fs::read_to_string(runtime.path()).unwrap(), "[oops");
        let state = runtime.snapshot();
        assert!(matches!(
            state.issues[0],
            ConfigIssue::MalformedConfig { .. }
        ));
        assert_eq!(state.keybindings, default_resolved_keybindings());
    }

    #[test]
    fn upsert_replaces_command_or_one_rule_and_keeps_invalid_entries() {
        let raw = r#"[
            {"key":"cmd+k","command":"sidebar.search"},
            {"key":"ctrl+k","command":"sidebar.search","when":"!isMac"},
            {"key":"a+b","command":"diff.toggle"}
        ]"#;
        let (_dir, runtime) = temp_runtime(Some(raw));
        let state = runtime
            .upsert(
                &rule("mod+e", "sidebar.search", None),
                Some(&rule("meta+k", "sidebar.search", None)),
            )
            .unwrap();
        let search: Vec<String> = state
            .keybindings
            .iter()
            .filter(|r| r.command == "sidebar.search")
            .map(|r| encode_keybinding_shortcut(&r.shortcut).unwrap())
            .collect();
        assert_eq!(search, vec!["ctrl+k", "mod+e"]);
        assert!(matches!(
            state.issues.as_slice(),
            [ConfigIssue::InvalidEntry { index: 2, .. }]
        ));
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(runtime.path()).unwrap()).unwrap();
        assert_eq!(written[2], json!({"key":"a+b","command":"diff.toggle"}));

        let state = runtime
            .upsert(&rule("mod+u", "sidebar.search", None), None)
            .unwrap();
        assert_eq!(
            state
                .keybindings
                .iter()
                .filter(|r| r.command == "sidebar.search")
                .count(),
            1
        );
        assert!(matches!(
            runtime.upsert(&rule("a+b", "sidebar.search", None), None),
            Err(KeybindingsWriteError::Rejected {
                reason: RejectReason::Invalid,
                ..
            })
        ));
    }

    #[test]
    fn edits_set_remove_reset_and_detect_stale() {
        let base = vec![rule("mod+b", "sidebar.toggle", Some("!terminalFocus"))];
        let removed = apply_keybinding_edits(
            &base,
            &[KeybindingEdit::Remove {
                rule: rule("mod+b", "sidebar.toggle", Some("!terminalFocus")),
            }],
        )
        .unwrap();
        assert_eq!(
            removed,
            vec![rule(UNASSIGNED_KEYBINDING_KEY, "sidebar.toggle", None)]
        );

        let set = apply_keybinding_edits(
            &removed,
            &[KeybindingEdit::Set {
                rule: rule("mod+shift+b", "sidebar.toggle", None),
                replacing: None,
            }],
        )
        .unwrap();
        assert_eq!(set, vec![rule("mod+shift+b", "sidebar.toggle", None)]);

        let stale = apply_keybinding_edits(
            &set,
            &[KeybindingEdit::Remove {
                rule: rule("mod+q", "sidebar.toggle", None),
            }],
        );
        assert!(matches!(
            stale,
            Err(KeybindingsWriteError::Rejected {
                reason: RejectReason::Stale,
                ..
            })
        ));

        // Editing a shipped command with nothing on disk materializes its defaults first.
        let materialized = apply_keybinding_edits(
            &[],
            &[KeybindingEdit::Remove {
                rule: rule("ctrl+k", "sidebar.search", Some("!isMac")),
            }],
        )
        .unwrap();
        assert_eq!(materialized, vec![rule("cmd+k", "sidebar.search", None)]);

        let reset = apply_keybinding_edits(
            &[
                rule("mod+q", "sidebar.toggle", None),
                rule("mod+r", "script.build.run", None),
            ],
            &[KeybindingEdit::Reset { command: None }],
        )
        .unwrap();
        assert_eq!(reset.len(), DEFAULT_KEYBINDINGS.len() + 1);
        assert_eq!(
            reset.last().unwrap(),
            &rule("mod+r", "script.build.run", None)
        );

        let shipped_close = rule(
            "mod+w",
            "threadTab.close",
            Some("!terminalFocus && !terminalWorkspaceOpen"),
        );
        let reset_one = apply_keybinding_edits(
            &[rule("mod+q", "terminal.close", None), shipped_close.clone()],
            &[KeybindingEdit::Reset {
                command: Some("terminal.close".into()),
            }],
        )
        .unwrap();
        // terminal.close ships before threadTab.close, so its default goes back ahead of it.
        assert_eq!(
            reset_one,
            vec![
                rule("mod+w", "terminal.close", Some("terminalFocus")),
                shipped_close
            ]
        );

        let cross = apply_keybinding_edits(
            &base,
            &[KeybindingEdit::Set {
                rule: rule("mod+x", "diff.toggle", None),
                replacing: Some(rule("mod+b", "sidebar.toggle", Some("!terminalFocus"))),
            }],
        );
        assert!(matches!(
            cross,
            Err(KeybindingsWriteError::Rejected {
                reason: RejectReason::Invalid,
                ..
            })
        ));
    }

    #[test]
    fn writes_refuse_to_grow_past_the_limit() {
        let rules: Vec<Value> = (0..MAX_KEYBINDINGS_COUNT)
            .map(|i| json!({"key": format!("mod+f{}", i + 1), "command": format!("script.s{i}.run")}))
            .collect();
        let (_dir, runtime) = temp_runtime(Some(&serde_json::to_string(&rules).unwrap()));
        let result = runtime.upsert(&rule("mod+z", "script.new.run", None), None);
        assert!(matches!(
            result,
            Err(KeybindingsWriteError::Rejected {
                reason: RejectReason::Limit,
                ..
            })
        ));
        let state = runtime.snapshot();
        assert!(state.keybindings.len() <= max_resolved_keybindings_count());
    }

    #[test]
    fn snapshot_follows_external_edits_and_poll_reports_them() {
        let (_dir, runtime) =
            temp_runtime(Some(r#"[{"key":"mod+j","command":"terminal.toggle"}]"#));
        assert!(runtime.poll_external_change().is_none());
        let first = runtime.snapshot();
        assert!(first
            .keybindings
            .iter()
            .any(|r| r.shortcut.key == "j" && r.command == "terminal.toggle"));
        std::fs::write(
            runtime.path(),
            r#"[{"key":"mod+shift+y","command":"terminal.toggle"}]"#,
        )
        .unwrap();
        let changed = runtime.poll_external_change().expect("change detected");
        assert!(changed
            .keybindings
            .iter()
            .any(|r| r.shortcut.key == "y" && r.command == "terminal.toggle"));
        assert!(runtime.poll_external_change().is_none());
        // A write through the runtime is not reported again as an external change.
        runtime
            .upsert(&rule("mod+shift+z", "terminal.toggle", None), None)
            .unwrap();
        assert!(runtime.poll_external_change().is_none());
    }
}

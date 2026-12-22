//! Commands Saint puts first in a terminal's `PATH`: `claude` with hooks that report what it
//! does, and one command per provider account (TypeScript `managedTerminalWrappers.ts`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const PROFILES: &str = "provider-profiles.json";
/// What an account's command may inherit; everything else could hold another account's login.
const INHERITED: [&str; 38] = [
    "ALL_PROXY",
    "CURL_CA_BUNDLE",
    "COLORTERM",
    "COMSPEC",
    "SYSTEMROOT",
    "WINDIR",
    "PATHEXT",
    "TEMP",
    "TMP",
    "FORCE_COLOR",
    "GIT_SSL_CAINFO",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "http_proxy",
    "https_proxy",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LOGNAME",
    "NODE_EXTRA_CA_CERTS",
    "NO_COLOR",
    "NO_PROXY",
    "no_proxy",
    "PATH",
    "REQUESTS_CA_BUNDLE",
    "SHELL",
    "SSL_CERT_DIR",
    "SSL_CERT_FILE",
    "SSH_AUTH_SOCK",
    "TERM",
    "TMPDIR",
    "TZ",
    "USER",
    "XDG_RUNTIME_DIR",
    // A sign-in opens the browser.
    "BROWSER",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
];

/// A command that runs a provider CLI as one of its accounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountCommand {
    pub name: String,
    pub program: PathBuf,
    pub environment: BTreeMap<String, String>,
    /// The account has settings of its own, so the rest of the environment is not passed on.
    pub isolated: bool,
    /// Variables that are secret. They are named in the file, never written.
    pub withheld: Vec<String>,
}

/// The variables of `from` an isolated account may see.
pub fn inherited(name: &str) -> bool {
    INHERITED.iter().any(|allowed| {
        if cfg!(windows) {
            allowed.eq_ignore_ascii_case(name)
        } else {
            *allowed == name
        }
    })
}

/// What terminals run instead of the plain CLIs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Commands {
    pub claude: Option<PathBuf>,
    pub accounts: Vec<AccountCommand>,
}

#[cfg_attr(windows, allow(dead_code))]
#[derive(Debug, Clone, Default)]
pub(crate) struct Installed {
    pub bin: Option<PathBuf>,
    pub zsh: Option<PathBuf>,
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r#"'"'"'"#))
}

/// Reports to the terminal the hook runs under. Nothing goes to its output, which Claude would
/// read as part of the conversation.
const HOOK: &str = r#"#!/bin/sh
input="$(cat)"
event="$(printf '%s' "$input" | sed -n 's/.*"hook_event_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
case "$event" in
  UserPromptSubmit|PostToolUse|PostToolUseFailure) state=Start ;;
  Stop) state=Stop ;;
  PermissionRequest|Notification) state=PermissionRequest ;;
  *) exit 0 ;;
esac
tty="${SAINT_TERMINAL_TTY:-/dev/tty}"
{ printf '\033]633;SAINT_AGENT_EVENT=%s\007' "$state" > "$tty"; } 2>/dev/null
exit 0
"#;

fn claude_settings(hook: &Path) -> String {
    let run = serde_json::json!({ "type": "command", "command": quote(&hook.to_string_lossy()) });
    let always = serde_json::json!([{ "hooks": [run] }]);
    let tools = serde_json::json!([{ "matcher": "*", "hooks": [run] }]);
    let settings = serde_json::json!({ "hooks": {
        "UserPromptSubmit": always,
        "Stop": always,
        "PostToolUse": tools,
        "PostToolUseFailure": tools,
        "PermissionRequest": tools,
        "Notification": tools,
    }});
    format!("{settings:#}\n")
}

fn claude_command(program: &Path, settings: &Path) -> String {
    let (program, settings) = (program.to_string_lossy(), settings.to_string_lossy());
    format!(
        "#!/bin/sh\n# Saint: reports to its terminal what Claude Code is doing.\n\
         {{ printf '\\033]0;%s\\007' 'Claude Code' > /dev/tty; }} 2>/dev/null\n\
         export SAINT_TERMINAL_CLI_KIND=claude\n\
         SAINT_TERMINAL_TTY=\"$(tty 2>/dev/null)\" && export SAINT_TERMINAL_TTY || unset SAINT_TERMINAL_TTY\n\
         exec {} --settings {} \"$@\"\n",
        quote(&program),
        quote(&settings),
    )
}

fn account_command(account: &AccountCommand) -> String {
    let mut script = format!("#!/bin/sh\n# Saint: {}\n", account.name);
    if !account.withheld.is_empty() {
        let names = account.withheld.join(", ");
        script.push_str(&format!("# Secret, so not written here: {names}\n"));
    }
    let program = account.program.to_string_lossy();
    let set: Vec<String> = account
        .environment
        .iter()
        .map(|(name, value)| format!("{name}={}", quote(value)))
        .collect();
    if account.isolated {
        script.push_str("exec env -i \\\n");
        for name in INHERITED {
            // Unset stays unset: an empty proxy or certificate path is not the same.
            script.push_str(&format!("  ${{{name}+\"{name}=${name}\"}} \\\n"));
        }
        for entry in set {
            script.push_str(&format!("  {entry} \\\n"));
        }
        script.push_str(&format!("  {} \"$@\"\n", quote(&program)));
    } else {
        for entry in set {
            script.push_str(&format!("export {entry}\n"));
        }
        script.push_str(&format!("exec {} \"$@\"\n", quote(&program)));
    }
    script
}

/// Keeps Saint's folders first in `PATH`, which the user's own startup files may have rebuilt,
/// and picks up a GitLab sign-in made after the shell started.
pub(crate) const SHELL_HOOKS: &str = r#"_saint_path() {
  local want="${SAINT_GITLAB_SHIM_BIN_DIR:+$SAINT_GITLAB_SHIM_BIN_DIR:}${SAINT_MANAGED_BIN_DIR:+$SAINT_MANAGED_BIN_DIR:}"
  [ -n "$want" ] || return 0
  case "$PATH:" in "$want"*) ;; *) PATH="$want$PATH" ;; esac
}
_saint_gitlab() {
  [ -n "$SAINT_GITLAB_SHIM_URL" ] && [ -n "$SAINT_GITLAB_SHIM_TOKEN" ] || return 0
  local out
  out="$(command curl -fsS --max-time 1 -H "Authorization: Bearer $SAINT_GITLAB_SHIM_TOKEN" ${SAINT_GITLAB_SHIM_SCOPE:+-H "X-Saint-Client-Scope: $SAINT_GITLAB_SHIM_SCOPE"} "${SAINT_GITLAB_SHIM_URL%/env}/shell-env?since=${_SAINT_GITLAB_ENV_VER:-0}" 2>/dev/null)"
  [ -n "$out" ] && eval "$out"
  return 0
}
"#;

fn zsh_files() -> [(&'static str, String); 3] {
    let source = |file: &str| {
        format!(
            "_saint_zsh=\"$ZDOTDIR\"\nZDOTDIR=\"${{SAINT_ORIGINAL_ZDOTDIR:-$HOME}}\"\n\
             [ -f \"$ZDOTDIR/{file}\" ] && source \"$ZDOTDIR/{file}\"\n"
        )
    };
    // A startup file may move ZDOTDIR; the user's next files are then looked for there.
    let resume = "SAINT_ORIGINAL_ZDOTDIR=\"$ZDOTDIR\"\nZDOTDIR=\"$_saint_zsh\"\n";
    // macOS sets the history file from ZDOTDIR before this file is read.
    let history = "case \"$HISTFILE\" in \"$ZDOTDIR\"/*) HISTFILE=\"${SAINT_ORIGINAL_ZDOTDIR:-$HOME}/.zsh_history\" ;; esac\n";
    let rc = format!(
        "{history}{}{}{}",
        source(".zshrc"),
        SHELL_HOOKS,
        "autoload -Uz add-zsh-hook\n\
         add-zsh-hook precmd _saint_path\n\
         add-zsh-hook precmd _saint_gitlab\n\
         add-zsh-hook preexec _saint_gitlab\n\
         _saint_path\n_saint_gitlab\n\
         [ \"$ZDOTDIR\" = \"$HOME\" ] && unset ZDOTDIR\n\
         unset SAINT_ORIGINAL_ZDOTDIR _saint_zsh\n",
    );
    [
        (".zshenv", format!("{}{resume}", source(".zshenv"))),
        (".zprofile", format!("{}{resume}", source(".zprofile"))),
        (".zshrc", rc),
    ]
}

/// Makes a folder only this user can open.
pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Replaces a file in one step, so that a shell never reads half of one. Only this user can
/// read it.
pub fn write_private(path: &Path, content: &str, program: bool) -> std::io::Result<()> {
    use std::io::Write;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut draft = path.as_os_str().to_owned();
    draft.push(format!(".tmp-{}-{next}", std::process::id()));
    let draft = PathBuf::from(draft);
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(if program { 0o700 } else { 0o600 });
        }
        let _ = program;
        options.open(&draft)?.write_all(content.as_bytes())?;
        std::fs::rename(&draft, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&draft);
    }
    written
}

fn write_if_changed(path: &Path, content: &str, program: bool) -> std::io::Result<()> {
    match std::fs::read_to_string(path) {
        Ok(current) if current == content => Ok(()),
        _ => write_private(path, content, program),
    }
}

/// Whether a command name can be a file name and be typed.
fn is_command_name(name: &str) -> bool {
    name.len() <= 128
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Writes the commands under `root` and removes those of accounts that are gone. Windows has
/// none: these are shell scripts.
pub(crate) fn install(root: &Path, commands: &Commands) -> std::io::Result<Installed> {
    if cfg!(windows) {
        return Ok(Installed::default());
    }
    let zsh = root.join("_managed-zsh");
    private_dir(&zsh)?;
    for (name, content) in zsh_files() {
        write_if_changed(&zsh.join(name), &content, false)?;
    }
    let bin = root.join("_managed-bin");
    private_dir(&bin)?;
    if let Some(program) = &commands.claude {
        let (hook, settings) = (bin.join("notify-hook.sh"), bin.join("claude-settings.json"));
        write_if_changed(&hook, HOOK, true)?;
        write_if_changed(&settings, &claude_settings(&hook), false)?;
        write_if_changed(
            &bin.join("claude"),
            &claude_command(program, &settings),
            true,
        )?;
    } else {
        remove(&bin.join("claude"))?;
    }
    // Left by an earlier version, which gave Codex an empty home without the user's sign-in.
    remove(&bin.join("codex"))?;

    let accounts = commands.accounts.iter().filter(|account| {
        is_command_name(&account.name) && !["claude", "codex"].contains(&&*account.name)
    });
    let accounts: BTreeMap<&str, &AccountCommand> =
        accounts.map(|account| (&*account.name, account)).collect();
    let list = bin.join(PROFILES);
    let before: Vec<String> = std::fs::read_to_string(&list)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    for name in before {
        if is_command_name(&name) && name != "claude" && !accounts.contains_key(&*name) {
            remove(&bin.join(name))?;
        }
    }
    for (name, account) in &accounts {
        write_if_changed(&bin.join(name), &account_command(account), true)?;
    }
    let names: Vec<&&str> = accounts.keys().collect();
    write_if_changed(&list, &format!("{:#}\n", serde_json::json!(names)), false)?;
    Ok(Installed {
        bin: Some(bin),
        zsh: Some(zsh),
    })
}

pub(crate) fn remove(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        done => done,
    }
}

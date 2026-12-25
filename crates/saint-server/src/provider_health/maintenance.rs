//! How a provider CLI was installed, and so how it is updated (TypeScript
//! `providerMaintenance.ts`). An install Saint does not recognize gets no command: a guess
//! could update a different copy than the one in use.

use std::path::{Path, PathBuf};

use saint_contracts::ProviderKind;

/// Where the newest version of a package is published.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Published {
    Npm(&'static str),
    HomebrewCask(&'static str),
    /// Claude's own installer. It follows the release channel set in Claude's settings,
    /// published as the npm tag of the same name.
    ClaudeNative,
}

/// The npm tag of the release channel Claude's installer follows (`autoUpdatesChannel`).
pub(super) fn claude_release_channel(home_dir: &Path) -> &'static str {
    let config_dir = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .map(|dir| dir.trim().to_string())
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir.join(".claude"));
    let settings = std::fs::read_to_string(config_dir.join("settings.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
    match settings
        .as_ref()
        .and_then(|s| s["autoUpdatesChannel"].as_str())
    {
        Some("stable") => "stable",
        _ => "latest",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Update {
    /// A name to look up, or the configured path of the CLI itself.
    pub program: String,
    pub args: Vec<String>,
    /// Updates with the same lock would write to the same place.
    pub lock: &'static str,
    /// Searched first, so the package manager matches the selected CLI.
    pub path_first: Option<PathBuf>,
}

impl Update {
    /// The command as a person would type it.
    pub fn text(&self) -> String {
        let parts = std::iter::once(&self.program).chain(&self.args);
        let quoted = parts.map(|part| {
            if part.contains(char::is_whitespace) {
                format!("\"{part}\"")
            } else {
                part.clone()
            }
        });
        quoted.collect::<Vec<_>>().join(" ")
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Maintenance {
    /// `None` when only the CLI knows which release it follows.
    pub published: Option<Published>,
    pub update: Option<Update>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Native,
    Bun,
    Pnpm,
    Npm,
    Homebrew,
}

fn normalized(path: &str) -> String {
    path.replace('\\', "/").to_lowercase()
}

fn source(kind: ProviderKind, path: &str) -> Option<Source> {
    let path = normalized(path);
    let native = match kind {
        ProviderKind::ClaudeAgent => {
            path.ends_with("/.local/bin/claude")
                || path.ends_with("/.local/bin/claude.exe")
                || path.contains("/.local/share/claude/")
        }
        ProviderKind::Opencode => {
            path.ends_with("/.opencode/bin/opencode")
                || path.ends_with("/.opencode/bin/opencode.exe")
        }
        ProviderKind::Codex | ProviderKind::Antigravity => false,
    };
    let has = |parts: &[&str]| parts.iter().any(|part| path.contains(part));
    if native {
        Some(Source::Native)
    } else if has(&["/.bun/bin/"]) {
        Some(Source::Bun)
    } else if has(&[
        "/local/share/pnpm/",
        "/.local/share/pnpm/",
        "/library/pnpm/",
        "/appdata/local/pnpm/",
        "/pnpm/global/",
    ]) {
        Some(Source::Pnpm)
    } else if has(&[
        "/node_modules/.bin/",
        "/lib/node_modules/",
        "/npm/node_modules/",
    ]) {
        Some(Source::Npm)
    } else if has(&[
        "/opt/homebrew/caskroom/",
        "/usr/local/caskroom/",
        "/opt/homebrew/cellar/",
        "/usr/local/cellar/",
        "/homebrew/cellar/",
    ]) || path.starts_with("/opt/homebrew/bin/")
        || path.starts_with("/usr/local/bin/")
    {
        Some(Source::Homebrew)
    } else {
        None
    }
}

/// npm installs into the prefix of the `node` that runs it, which may not be where the CLI
/// lives.
fn npm_prefix(path: &str) -> Option<&str> {
    // ASCII lowercasing keeps every byte in place.
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let after = |part: &str, keep: usize| {
        let at = lower.find(part).filter(|at| *at > 0)?;
        path.get(..at + keep)
    };
    after("/lib/node_modules/", 0).or_else(|| after("/npm/node_modules/", "/npm".len()))
}

/// `requested` is the CLI as the settings name it and `found` the file that names.
pub(super) fn of(
    kind: ProviderKind,
    requested: &str,
    found: &Path,
    version: Option<&str>,
) -> Maintenance {
    let package = match kind {
        ProviderKind::Codex => Some("@openai/codex"),
        ProviderKind::ClaudeAgent => Some("@anthropic-ai/claude-code"),
        ProviderKind::Antigravity => None,
        // Version 2 ships under other names.
        ProviderKind::Opencode if version.is_some_and(|v| v.starts_with("2.")) => {
            Some("@opencode/cli")
        }
        ProviderKind::Opencode => Some("opencode-ai"),
    };
    let named = !requested.contains(['/', '\\']);
    let real = std::fs::canonicalize(found).unwrap_or_else(|_| found.to_path_buf());
    let paths = [real.to_string_lossy(), requested.into()];
    let known = paths
        .iter()
        .find_map(|path| Some((source(kind, path)?, path.as_ref())));
    let published = package.map(Published::Npm);
    if known.is_none() && !named {
        return Maintenance {
            published,
            update: None,
        };
    }
    let path_first = named
        .then(|| found.parent().map(Path::to_path_buf))
        .flatten();
    let update = |program: &str, args: &[&str], lock| {
        Some(Update {
            program: program.to_string(),
            args: args.iter().map(ToString::to_string).collect(),
            lock,
            path_first: path_first.clone(),
        })
    };
    let source = known.map(|(source, _)| source);
    match kind {
        // It follows a release channel of its own.
        ProviderKind::Antigravity => {
            return Maintenance {
                published: None,
                update: update(requested, &["update"], "antigravity-native"),
            }
        }
        ProviderKind::ClaudeAgent if source == Some(Source::Native) => {
            return Maintenance {
                published: Some(Published::ClaudeNative),
                update: update(requested, &["update"], "claude-native"),
            }
        }
        ProviderKind::Opencode if source != Some(Source::Homebrew) => {
            let method = match source {
                Some(Source::Bun) => Some("bun"),
                Some(Source::Pnpm) => Some("pnpm"),
                Some(Source::Npm) => Some("npm"),
                _ => None,
            };
            let mut args = vec!["upgrade"];
            args.extend(method.iter().flat_map(|method| ["--method", *method]));
            return Maintenance {
                published,
                update: update(requested, &args, "opencode-native"),
            };
        }
        _ => {}
    }
    let latest = package
        .map(|package| format!("{package}@latest"))
        .unwrap_or_default();
    match (source, known) {
        (Some(Source::Bun), _) => Maintenance {
            published,
            update: update("bun", &["i", "-g", &latest], "bun-global"),
        },
        (Some(Source::Pnpm), _) => Maintenance {
            published,
            update: update("pnpm", &["add", "-g", &latest], "pnpm-global"),
        },
        (Some(Source::Npm), Some((_, path))) => {
            let mut args = vec!["install", "-g"];
            if let Some(prefix) = npm_prefix(path) {
                args.extend(["--prefix", prefix]);
            }
            args.push(&latest);
            Maintenance {
                published,
                update: update("npm", &args, "npm-global"),
            }
        }
        (Some(Source::Homebrew), Some((_, path))) => {
            let latest_cask = normalized(path).contains("/caskroom/claude-code@latest/");
            let (args, published) = match kind {
                ProviderKind::Opencode => {
                    let formula = if package == Some("@opencode/cli") {
                        "anomalyco/tap/opencode-v2"
                    } else {
                        "anomalyco/tap/opencode"
                    };
                    // Homebrew's own site does not list a tap.
                    (vec!["upgrade", formula], published)
                }
                _ => {
                    let cask = match kind {
                        ProviderKind::ClaudeAgent if latest_cask => "claude-code@latest",
                        ProviderKind::ClaudeAgent => "claude-code",
                        _ => "codex",
                    };
                    let published = Some(Published::HomebrewCask(cask));
                    (vec!["upgrade", "--cask", cask], published)
                }
            };
            Maintenance {
                published,
                update: update("brew", &args, "homebrew"),
            }
        }
        _ => Maintenance {
            published,
            update: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_native_follows_the_channel_in_its_settings() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(claude_release_channel(home.path()), "latest");
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        let settings = home.path().join(".claude/settings.json");
        std::fs::write(&settings, r#"{"autoUpdatesChannel":"stable"}"#).unwrap();
        assert_eq!(claude_release_channel(home.path()), "stable");
        std::fs::write(&settings, r#"{"autoUpdatesChannel":"latest"}"#).unwrap();
        assert_eq!(claude_release_channel(home.path()), "latest");
    }

    #[test]
    fn the_update_command_follows_the_install() {
        use ProviderKind::{Antigravity, ClaudeAgent, Codex, Opencode};
        let npm = |package| Some(Published::Npm(package));
        let cask = |cask| Some(Published::HomebrewCask(cask));
        for (kind, requested, found, version, command, published) in [
            (
                Codex,
                "codex",
                "/n/lib/node_modules/@openai/codex/bin/codex.js",
                None,
                Some("npm install -g --prefix /n @openai/codex@latest"),
                npm("@openai/codex"),
            ),
            (
                Codex,
                "codex",
                "/a b/lib/node_modules/x",
                None,
                Some("npm install -g --prefix \"/a b\" @openai/codex@latest"),
                npm("@openai/codex"),
            ),
            (
                Codex,
                "codex",
                "/h/.bun/bin/codex",
                None,
                Some("bun i -g @openai/codex@latest"),
                npm("@openai/codex"),
            ),
            (
                Codex,
                "codex",
                "/opt/homebrew/Caskroom/codex/1/codex",
                None,
                Some("brew upgrade --cask codex"),
                cask("codex"),
            ),
            (
                Codex,
                "codex",
                "/h/bin/codex",
                None,
                None,
                npm("@openai/codex"),
            ),
            (
                ClaudeAgent,
                "claude",
                "/h/.local/share/claude/versions/2.1.0",
                None,
                Some("claude update"),
                Some(Published::ClaudeNative),
            ),
            (
                ClaudeAgent,
                "/h/.local/bin/claude",
                "/h/.local/bin/claude",
                None,
                Some("/h/.local/bin/claude update"),
                Some(Published::ClaudeNative),
            ),
            (
                ClaudeAgent,
                "claude",
                "/opt/homebrew/Caskroom/claude-code@latest/2/claude",
                None,
                Some("brew upgrade --cask claude-code@latest"),
                cask("claude-code@latest"),
            ),
            (
                ClaudeAgent,
                "claude",
                "/h/.local/share/pnpm/claude",
                None,
                Some("pnpm add -g @anthropic-ai/claude-code@latest"),
                npm("@anthropic-ai/claude-code"),
            ),
            (
                Antigravity,
                "agy",
                "/h/.local/bin/agy",
                None,
                Some("agy update"),
                None,
            ),
            (
                Opencode,
                "opencode",
                "/h/.opencode/bin/opencode",
                None,
                Some("opencode upgrade"),
                npm("opencode-ai"),
            ),
            (
                Opencode,
                "opencode",
                "/n/lib/node_modules/o/bin/opencode",
                Some("2.6.6"),
                Some("opencode upgrade --method npm"),
                npm("@opencode/cli"),
            ),
            (
                Opencode,
                "opencode",
                "/opt/homebrew/bin/opencode",
                None,
                Some("brew upgrade anomalyco/tap/opencode"),
                npm("opencode-ai"),
            ),
            (
                Opencode,
                "/x/opencode",
                "/x/opencode",
                None,
                None,
                npm("opencode-ai"),
            ),
        ] {
            let of = of(kind, requested, Path::new(found), version);
            assert_eq!(
                of.update.map(|update| update.text()).as_deref(),
                command,
                "{found}"
            );
            assert_eq!(of.published, published, "{found}");
        }
        assert_eq!(npm_prefix(r"C:\U\npm\node_modules\x"), Some(r"C:\U\npm"));
    }
}

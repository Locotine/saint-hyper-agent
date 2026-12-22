//! Whether a chat may use the computer (TypeScript `ComputerControlState`). Switching it off
//! starts a new generation, so a message queued before that can no longer turn it on.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ThreadControl {
    pub disabled: bool,
    pub generation: u64,
    /// The generation a chat-wide opt-in was given in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_generation: Option<u64>,
}

pub(super) struct ControlFile {
    path: PathBuf,
    /// `None` when the file is broken: that switches Computer off, not the server.
    threads: Option<BTreeMap<String, ThreadControl>>,
}

impl ControlFile {
    pub fn open(state_dir: &Path) -> Self {
        let path = state_dir.join("computer-control.json");
        let threads = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).ok(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(BTreeMap::new()),
            Err(_) => None,
        };
        if threads.is_none() {
            tracing::warn!("Computer authorization state could not be loaded; control is off.");
        }
        Self { path, threads }
    }

    pub fn get(&self, thread_id: &str) -> ThreadControl {
        match &self.threads {
            Some(threads) => threads.get(thread_id).cloned().unwrap_or_default(),
            None => ThreadControl {
                disabled: true,
                ..ThreadControl::default()
            },
        }
    }

    pub fn allows(&self, thread_id: &str, generation: u64) -> bool {
        let control = self.get(thread_id);
        !control.disabled && control.generation == generation
    }

    pub fn set_enabled(&mut self, thread_id: &str, enabled: bool) -> Result<(), String> {
        let before = self.get(thread_id);
        if enabled && !before.disabled {
            return Ok(());
        }
        self.save(
            thread_id,
            ThreadControl {
                disabled: !enabled,
                generation: before.generation + u64::from(!enabled),
                chat_generation: None,
            },
        )
    }

    /// Remembers that the user opened the whole chat to Computer, for the turns that follow
    /// without a message of theirs.
    pub fn record_chat(&mut self, thread_id: &str, chat: bool) -> Result<(), String> {
        let before = self.get(thread_id);
        let chat_generation = chat.then_some(before.generation);
        if before.chat_generation == chat_generation {
            return Ok(());
        }
        self.save(
            thread_id,
            ThreadControl {
                chat_generation,
                ..before
            },
        )
    }

    pub fn continues_chat(&self, thread_id: &str) -> bool {
        let control = self.get(thread_id);
        !control.disabled && control.chat_generation == Some(control.generation)
    }

    pub fn forget(&mut self, thread_id: &str) -> Result<(), String> {
        let known = |threads: &BTreeMap<_, _>| threads.contains_key(thread_id);
        if !self.threads.as_ref().is_some_and(known) {
            return Ok(());
        }
        self.store(|threads| {
            threads.remove(thread_id);
        })
    }

    fn save(&mut self, thread_id: &str, control: ThreadControl) -> Result<(), String> {
        self.store(|threads| {
            threads.insert(thread_id.to_string(), control);
        })
    }

    /// Changes the file and then what this server believes, never only one of them.
    fn store(
        &mut self,
        change: impl FnOnce(&mut BTreeMap<String, ThreadControl>),
    ) -> Result<(), String> {
        let Some(mut threads) = self.threads.clone() else {
            return Err(
                "Computer authorization state could not be loaded; control remains disabled."
                    .to_string(),
            );
        };
        change(&mut threads);
        let bytes = serde_json::to_vec(&threads).map_err(|error| error.to_string())?;
        crate::keybindings::write_file_atomically(&self.path, &bytes)
            .map_err(|error| format!("Computer authorization could not be saved: {error}"))?;
        self.threads = Some(threads);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_off_outlives_a_restart_and_older_messages() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = ControlFile::open(dir.path());
        assert!(file.allows("t", 0));
        file.record_chat("t", true).unwrap();
        assert!(file.continues_chat("t"));

        file.set_enabled("t", false).unwrap();
        let mut file = ControlFile::open(dir.path());
        assert!(!file.allows("t", 0) && !file.allows("t", 1) && !file.continues_chat("t"));

        file.set_enabled("t", true).unwrap();
        // The message that was queued before the switch still names generation 0.
        assert!(!file.allows("t", 0) && file.allows("t", 1));
        assert!(!file.continues_chat("t"));
        file.forget("t").unwrap();
        assert_eq!(
            ControlFile::open(dir.path()).get("t"),
            ThreadControl::default()
        );
    }

    #[test]
    fn a_broken_file_keeps_control_off_and_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("computer-control.json");
        std::fs::write(&path, "{").unwrap();
        let mut file = ControlFile::open(dir.path());
        assert!(!file.allows("t", 0));
        assert!(file.set_enabled("t", true).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "{");
    }
}

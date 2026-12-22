//! The managed Studio folder: its subfolders and the instructions that tell agents where
//! deliverables belong (TypeScript `studioWorkspaceScaffold.ts`).

use std::path::Path;

/// `tmp` is scratch space the outputs listing ignores.
const FOLDERS: [&str; 11] = [
    "Inbox",
    "Context",
    "Logs",
    "Skills",
    "tmp",
    "Outbox/Content",
    "Outbox/Daily",
    "Outbox/Images",
    "Outbox/Notion",
    "Outbox/TikTok",
    "Outbox/YouTube",
];

const INSTRUCTIONS: &str = "# Studio Workspace

This folder is the shared workspace for Saint Studio chats. Keep it organized so the
app can attribute and surface what you produce.

## Where files go

- `Outbox/<Category>/` — every final deliverable: documents, PDFs, images, exports,
  anything the user asked you to produce. Use an existing category (Content, Daily,
  Images, Notion, TikTok, YouTube) or create a new one that fits.
- `tmp/` — scratch space: helper scripts, intermediate artifacts, downloads you only
  need while working. Anything here may be cleaned up at any time.
- `Inbox/` — files the user drops in for you to process. Read from here; do not write.
- `Context/` — reference material and background docs. Read-only unless asked.
- `Logs/` and `Skills/` — managed by Saint; leave them alone.

## Rules

- Never leave a deliverable in `tmp/` or loose in this root: move the finished file
  into `Outbox/<Category>/` as the last step of your work.
- Prefer descriptive, dated file names, e.g. `2026-07-08_customer_report.pdf`.
";

/// Creates what is missing in the Studio folder `root`; existing files stay as they are.
pub(crate) fn prepare(root: &Path) -> std::io::Result<()> {
    for folder in FOLDERS {
        std::fs::create_dir_all(root.join(folder))?;
    }
    crate::project_agent::write_missing_instructions(root, INSTRUCTIONS);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_studio_folder_gets_what_it_misses() {
        let root = std::env::temp_dir().join(format!("saint-studio-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("AGENTS.md"), "mine").unwrap();
        prepare(&root).unwrap();
        prepare(&root).unwrap();
        assert!(root.join("Outbox/Images").is_dir());
        let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap();
        assert_eq!(read("AGENTS.md"), "mine");
        assert!(read("CLAUDE.md").starts_with("# Studio Workspace\n"));
        std::fs::remove_dir_all(root).unwrap();
    }
}

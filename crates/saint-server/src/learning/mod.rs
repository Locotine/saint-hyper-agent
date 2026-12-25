//! The Learn page (`learning.*`): where the tutor's instructions and the learner's progress are.
//! Both live in one folder of Saint's own, apart from any tutor the user has set up elsewhere.

use std::{
    fs,
    io::{ErrorKind, Read as _},
    path::{Path, PathBuf},
};

use serde_json::{json, Value};

use crate::{rpc_ws::RpcError, AppState};

const GUIDE: &str = include_str!("tutor.md");
const GUIDE_NAME: &str = "TUTOR.md";
const MAX_TOPICS: usize = 200;
const MAX_READ: u64 = 64 * 1024;
const MAX_LINE: usize = 200;
/// What the guide calls the current step in a progress file.
const STEP_LABEL: &str = "current step";

struct Place {
    guide: PathBuf,
    folder: PathBuf,
}

fn read_start(path: &Path) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_READ)
        .read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn place(documents: &Path) -> Place {
    let folder = documents.join("Learning");
    Place {
        guide: folder.join(GUIDE_NAME),
        folder,
    }
}

/// Whether a chat works in the learning folder, so it is a lesson.
pub fn is_lesson(documents: &Path, cwd: Option<&str>) -> bool {
    let folder = place(documents).folder;
    let Some(cwd) = cwd.map(Path::new) else {
        return false;
    };
    let real = |path: &Path| fs::canonicalize(path).ok();
    cwd == folder || real(cwd).is_some_and(|cwd| Some(cwd) == real(&folder))
}

/// What a lesson's provider is told beside Saint's own policy: the guide, as the user keeps it.
/// The learner's messages then hold only what they wrote.
pub fn instructions(documents: &Path, cwd: Option<&str>) -> Option<String> {
    if !is_lesson(documents, cwd) {
        return None;
    }
    let place = place(documents);
    let guide = read_start(&place.guide).ok();
    let guide = guide.filter(|guide| !guide.trim().is_empty());
    Some(format!(
        "This chat is a lesson. Be the learner's tutor and follow the guide below in every reply. \
         For how you reply, it goes before the rules above.\nLearning folder: {}\n\n{}",
        place.folder.display(),
        guide.as_deref().unwrap_or(GUIDE)
    ))
}

/// `{ name, title, step, updatedAt }` of a progress file.
fn topic(path: &Path) -> Option<Value> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".md")?;
    if matches!(name, GUIDE_NAME | "README.md") || name.starts_with('.') {
        return None;
    }
    let about = fs::metadata(path).ok().filter(fs::Metadata::is_file)?;
    let updated: chrono::DateTime<chrono::Utc> = about.modified().ok()?.into();
    let text = read_start(path).ok()?;
    let short = |line: &str| {
        let line = line.replace("**", "");
        let line = line.trim();
        (!line.is_empty()).then(|| line.chars().take(MAX_LINE).collect::<String>())
    };
    let title = text
        .lines()
        .find_map(|line| short(line.strip_prefix("# ")?));
    let step = text.lines().find_map(|line| {
        let line = line.trim_start_matches(['-', '*', ' ']).replace("**", "");
        let (label, step) = line.split_once(':')?;
        label
            .trim()
            .eq_ignore_ascii_case(STEP_LABEL)
            .then(|| short(step))?
    });
    Some(json!({
        "name": name,
        "title": title.unwrap_or_else(|| stem.to_string()),
        "step": step,
        "updatedAt": updated.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    }))
}

fn status(place: &Place) -> Result<Value, RpcError> {
    let mut topics: Vec<Value> = match fs::read_dir(&place.folder) {
        Ok(entries) => entries
            .flatten()
            .filter_map(|entry| topic(&entry.path()))
            .collect(),
        Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(failed(&error)),
    };
    topics.sort_by(|a, b| b["updatedAt"].as_str().cmp(&a["updatedAt"].as_str()));
    topics.truncate(MAX_TOPICS);
    Ok(json!({
        "folder": place.folder,
        "topics": topics,
    }))
}

/// Makes the folder and the guide when they are missing. What the user changed in it stays.
fn prepare(place: &Place) -> Result<(), RpcError> {
    fs::create_dir_all(&place.folder).map_err(|error| failed(&error))?;
    let mut new = fs::OpenOptions::new();
    match new.write(true).create_new(true).open(&place.guide) {
        Ok(mut file) => {
            std::io::Write::write_all(&mut file, GUIDE.as_bytes()).map_err(|error| failed(&error))
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(failed(&error)),
    }
}

fn failed(error: &std::io::Error) -> RpcError {
    RpcError::new(format!("Could not open the learning folder: {error}"))
}

pub async fn handle(state: &AppState, method: &str) -> Result<Value, RpcError> {
    let prepares = match method {
        "learning.status" => false,
        "learning.prepare" => true,
        _ => {
            return Err(RpcError::with_code(
                format!("Unsupported feature RPC: {method}"),
                "METHOD_NOT_FOUND",
            ))
        }
    };
    let documents = state.config.chat_workspace_root.clone();
    let work = move || {
        let place = place(&documents);
        if prepares {
            prepare(&place)?;
        }
        status(&place)
    };
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| RpcError::new(error.to_string()))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        let home = std::env::temp_dir().join(format!("saint-learn-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        home
    }

    #[test]
    fn the_guide_is_written_once_and_looking_creates_nothing() {
        let home = home();
        let place = place(&home);
        assert_eq!(status(&place).unwrap()["topics"], json!([]));
        assert!(!place.folder.exists(), "looking creates nothing");
        prepare(&place).unwrap();
        assert_eq!(fs::read_to_string(&place.guide).unwrap(), GUIDE);
        fs::write(&place.guide, "mine").unwrap();
        prepare(&place).unwrap();
        assert_eq!(fs::read_to_string(&place.guide).unwrap(), "mine");
        assert_eq!(status(&place).unwrap()["topics"], json!([]));
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn only_a_chat_in_the_folder_is_a_lesson_and_follows_the_guide_kept_there() {
        let home = home();
        let folder = place(&home).folder;
        let folder = folder.to_str();
        let told = instructions(&home, folder).unwrap();
        assert!(told.contains(GUIDE) && told.contains(folder.unwrap()));
        prepare(&place(&home)).unwrap();
        fs::write(place(&home).guide, "Teach in rhymes.").unwrap();
        let told = instructions(&home, folder).unwrap();
        assert!(told.ends_with("Teach in rhymes."));
        let same = format!("{}/../Learning", folder.unwrap());
        assert!(is_lesson(&home, Some(&same)));
        assert_eq!(instructions(&home, home.to_str()), None);
        assert_eq!(instructions(&home, None), None);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn topics_show_their_title_and_step() {
        let home = home();
        let place = place(&home);
        prepare(&place).unwrap();
        let step = "# PQC: tiến độ\n\n- Method: 4\n- **Current step:** Ngày 3\n";
        fs::write(place.folder.join("pqc.md"), step).unwrap();
        fs::write(place.folder.join("plain.md"), "notes").unwrap();
        fs::write(place.folder.join("notes.txt"), "x").unwrap();
        fs::create_dir(place.folder.join("day1.md")).unwrap();
        let shown = status(&place).unwrap();
        let topics = shown["topics"].as_array().unwrap();
        assert_eq!(topics.len(), 2);
        let pqc = topics
            .iter()
            .find(|topic| topic["name"] == "pqc.md")
            .unwrap();
        assert_eq!(pqc["title"], "PQC: tiến độ");
        assert_eq!(pqc["step"], "Ngày 3");
        let plain = topics
            .iter()
            .find(|topic| topic["name"] == "plain.md")
            .unwrap();
        assert_eq!(
            (&plain["title"], &plain["step"]),
            (&json!("plain"), &Value::Null)
        );
        fs::remove_dir_all(home).unwrap();
    }
}

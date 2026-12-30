//! Pictures pasted or dropped into a terminal. Each is kept on the computer the terminal runs
//! on, outside the project, so that a program there can open it by its path.

use std::{io::Write, path::Path, time::Duration};

/// Long enough to go back to a command of last week.
const KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);

fn extension(body: &[u8]) -> Option<&'static str> {
    match body {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => Some("png"),
        [0xff, 0xd8, 0xff, ..] => Some("jpg"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("webp"),
        [b'B', b'M', ..] => Some("bmp"),
        _ => None,
    }
}

/// Saves the picture and returns its absolute path, or `None` when `body` is not one.
pub fn save(folder: &Path, body: &[u8]) -> std::io::Result<Option<String>> {
    let Some(extension) = extension(body) else {
        return Ok(None);
    };
    std::fs::create_dir_all(folder)?;
    let id = uuid::Uuid::new_v4().simple().to_string();
    let path = folder.join(format!("image-{}.{extension}", &id[..12]));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&path)?.write_all(body);
    if let Err(error) = written {
        let _ = std::fs::remove_file(&path);
        return Err(error);
    }
    Ok(Some(path.to_string_lossy().into_owned()))
}

/// Deletes the pictures older than a week.
pub fn sweep(folder: &Path) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let saved = entry.metadata().and_then(|file| file.modified()).ok();
        if saved.and_then(|at| at.elapsed().ok()).is_some_and(|age| age > KEEP) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pictures_are_kept_and_only_for_a_week() {
        let folder = std::env::temp_dir().join(format!("saint-ti-{}", uuid::Uuid::new_v4()));
        assert_eq!(save(&folder, b"#!/bin/sh").unwrap(), None);
        assert!(!folder.exists());
        let old = save(&folder, b"\x89PNG\r\n\x1a\nold").unwrap().unwrap();
        let new = save(&folder, b"\xff\xd8\xffnew").unwrap().unwrap();
        assert!(old.ends_with(".png") && new.ends_with(".jpg"));
        assert_eq!(std::fs::read(&new).unwrap(), b"\xff\xd8\xffnew");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&new).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let week_ago = std::time::SystemTime::now() - KEEP - Duration::from_secs(60);
        let file = std::fs::File::options().write(true).open(&old).unwrap();
        file.set_modified(week_ago).unwrap();
        sweep(&folder);
        assert!(!Path::new(&old).exists() && Path::new(&new).exists());
        std::fs::remove_dir_all(folder).unwrap();
    }
}

//! Turns the documents the app cannot draw itself (Office before 2007, OpenDocument, RTF) into
//! PDF with the LibreOffice of this computer, for the file viewer.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

const TIMEOUT: Duration = Duration::from_secs(120);
/// Converted files nobody opened again are deleted after this.
const KEPT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub(crate) fn can_convert(path: &Path) -> bool {
    let extension = path.extension().and_then(|extension| extension.to_str());
    let extension = extension.unwrap_or_default().to_ascii_lowercase();
    matches!(extension.as_str(), "doc" | "xls" | "ppt" | "odt" | "ods" | "odp" | "rtf")
}

fn program() -> Option<PathBuf> {
    let on_path = ["soffice", "libreoffice"]
        .into_iter()
        .find_map(saint_providers::generic_cli::resolve_binary_path);
    on_path.or_else(|| {
        let usual = [
            "/Applications/LibreOffice.app/Contents/MacOS/soffice",
            "C:\\Program Files\\LibreOffice\\program\\soffice.exe",
        ];
        usual.into_iter().map(PathBuf::from).find(|path| path.is_file())
    })
}

/// The PDF of `source`, made once for each version of the file.
pub(crate) async fn pdf_of(source: &Path, state_dir: &Path) -> Result<PathBuf, String> {
    let failed = |error: std::io::Error| format!("Could not convert this document: {error}");
    let meta = std::fs::metadata(source).map_err(failed)?;
    let version = format!("{}\0{}\0{:?}", source.display(), meta.len(), meta.modified().ok());
    let name = hex::encode(Sha256::digest(version.as_bytes()));
    let folder = state_dir.join("office-pdf");
    let pdf = folder.join(format!("{name}.pdf"));
    if let Ok(file) = std::fs::File::options().append(true).open(&pdf) {
        let _ = file.set_modified(SystemTime::now());
        return Ok(pdf);
    }
    let program = program().ok_or(
        "Install LibreOffice on the computer that has this file to view it here.",
    )?;
    std::fs::create_dir_all(&folder).map_err(failed)?;
    forget_old(&folder);
    let work = folder.join(format!("work-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&work).map_err(failed)?;
    let made = convert(&program, source, &work).await;
    let made = made.and_then(|made| std::fs::rename(made, &pdf).map_err(|_| UNREADABLE.into()));
    let _ = std::fs::remove_dir_all(&work);
    made.map(|()| pdf)
}

const UNREADABLE: &str = "LibreOffice could not read this document.";

async fn convert(program: &Path, source: &Path, work: &Path) -> Result<PathBuf, String> {
    // Its own profile: LibreOffice hands the work to a window that is already open otherwise.
    let profile = reqwest::Url::from_directory_path(work.join("profile"))
        .map_err(|()| "Could not convert this document.")?;
    let mut command = crate::rpc::projects_and_git::no_window_cmd(program);
    command
        .arg(format!("-env:UserInstallation={profile}"))
        .args(["--headless", "--norestore", "--convert-to", "pdf", "--outdir"])
        .arg(work)
        .arg(source);
    let ended = crate::bounded_command::run(command, tokio::time::sleep(TIMEOUT), 4096).await;
    let ended = ended.map_err(|error| error.to_string())?;
    let mut made = source.file_stem().unwrap_or_default().to_os_string();
    made.push(".pdf");
    if ended.stopped {
        return Err("This document took too long to convert.".into());
    }
    Ok(work.join(made))
}

fn forget_old(folder: &Path) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let modified = entry.metadata().and_then(|meta| meta.modified());
        let age = modified.ok().and_then(|at| at.elapsed().ok());
        if age.is_some_and(|age| age > KEPT) {
            let path = entry.path();
            let _ = std::fs::remove_file(&path).or_else(|_| std::fs::remove_dir_all(&path));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn only_what_the_app_cannot_draw_is_converted() {
        for name in ["a.doc", "b.XLS", "c.ppt", "d.odt", "e.rtf"] {
            assert!(can_convert(Path::new(name)), "{name}");
        }
        for name in ["a.docx", "b.pdf", "doc", "c.html"] {
            assert!(!can_convert(Path::new(name)), "{name}");
        }
    }

    #[tokio::test]
    async fn a_document_is_converted_once_for_each_version() {
        if program().is_none() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let source = home.path().join("báo cáo v1.2.rtf");
        std::fs::write(&source, r"{\rtf1 Hello}").unwrap();
        let first = pdf_of(&source, home.path()).await.unwrap();
        assert!(std::fs::read(&first).unwrap().starts_with(b"%PDF"));
        assert_eq!(pdf_of(&source, home.path()).await.unwrap(), first);
        std::fs::write(&source, r"{\rtf1 Hello again}").unwrap();
        assert_ne!(pdf_of(&source, home.path()).await.unwrap(), first);
        // Only the two results stay: no work folder.
        assert_eq!(std::fs::read_dir(home.path().join("office-pdf")).unwrap().count(), 2);
    }
}

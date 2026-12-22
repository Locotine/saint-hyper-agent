//! Answers that carry a file: read from the disk as they are sent, whole, in part or zipped.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use axum::body::{Body, Bytes};
use flate2::{write::DeflateEncoder, Compression, Crc};

const CHUNK: usize = 64 * 1024;
/// No ZIP64: offsets and counts must fit the classic fields, with room for what does not compress.
pub(crate) const ZIP_MAX_BYTES: u64 = 3 * 1024 * 1024 * 1024;
pub(crate) const ZIP_MAX_ENTRIES: usize = 65_534;

/// A download's name. Browsers read `filename=` first, so a name outside ASCII goes only into
/// `filename*`, where it survives (TypeScript `attachmentContentDisposition`).
pub(crate) fn content_disposition(name: &str) -> String {
    let name = name.replace('"', "");
    if name.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
        return format!("attachment; filename=\"{name}\"");
    }
    let mut encoded = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("attachment; filename*=UTF-8''{encoded}")
}

/// Runs `write` on its own thread and streams what it writes. A failure breaks the connection
/// off, so that half a file is never taken for a whole one.
fn streamed(write: impl FnOnce(&mut Channel) -> std::io::Result<()> + Send + 'static) -> Body {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
    tokio::task::spawn_blocking(move || {
        let mut channel = Channel(sender);
        if let Err(error) = write(&mut channel) {
            let _ = channel.0.blocking_send(Err(error));
        }
    });
    Body::from_stream(futures_util::stream::poll_fn(move |cx| {
        receiver.poll_recv(cx)
    }))
}

struct Channel(tokio::sync::mpsc::Sender<std::io::Result<Bytes>>);

impl Write for Channel {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let sent = self.0.blocking_send(Ok(Bytes::copy_from_slice(bytes)));
        // The reader is gone.
        sent.map_err(|_| std::io::ErrorKind::BrokenPipe)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `length` bytes of an open file from `start`.
pub(crate) fn file_body(mut file: std::fs::File, start: u64, length: u64) -> Body {
    streamed(move |out| {
        file.seek(SeekFrom::Start(start))?;
        let mut part = file.take(length);
        let mut buffer = vec![0; CHUNK];
        let mut left = length;
        while left > 0 {
            let read = part.read(&mut buffer)?;
            if read == 0 {
                // The answer already promised this many bytes.
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            out.write_all(&buffer[..read])?;
            left -= read as u64;
        }
        Ok(())
    })
}

/// The part a `Range` header asks for, first and last byte. `None` is the whole file and `Err` a
/// part the file does not have (TypeScript `parseHttpByteRange`).
pub(crate) fn byte_range(header: Option<&str>, size: u64) -> Result<Option<(u64, u64)>, ()> {
    let spec = header.and_then(|header| header.trim().strip_prefix("bytes="));
    let Some((first, last)) = spec.and_then(|spec| spec.split_once('-')) else {
        return Ok(None);
    };
    let (first, last) = (first.trim(), last.trim());
    let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(first) || !digits(last) || (first.is_empty() && last.is_empty()) {
        return Ok(None);
    }
    if first.is_empty() {
        let suffix = last.parse::<u64>().map_err(|_| ())?;
        return if suffix == 0 || size == 0 {
            Err(())
        } else {
            Ok(Some((size.saturating_sub(suffix), size - 1)))
        };
    }
    let first = first.parse::<u64>().map_err(|_| ())?;
    let last = match last {
        "" => u64::MAX,
        last => last.parse::<u64>().map_err(|_| ())?,
    };
    if first >= size || last < first {
        return Err(());
    }
    Ok(Some((first, last.min(size - 1))))
}

pub(crate) enum Content {
    Bytes(Vec<u8>),
    File(PathBuf),
}

/// The files of a folder in name order, without `.git`, `node_modules` and links. `Err` when they
/// do not fit into one ZIP file.
pub(crate) fn folder_entries(folder: &Path) -> Result<Vec<(String, Content)>, ()> {
    let mut entries = Vec::new();
    let mut total = 0u64;
    let walk = walkdir::WalkDir::new(folder).sort_by_file_name();
    let walk = walk.into_iter().filter_entry(|e| {
        e.depth() == 0 || (e.file_name() != ".git" && e.file_name() != "node_modules")
    });
    for entry in walk.flatten().filter(|entry| entry.file_type().is_file()) {
        let Ok(relative) = entry.path().strip_prefix(folder) else {
            continue;
        };
        total += entry.metadata().map(|meta| meta.len()).unwrap_or(0);
        if total > ZIP_MAX_BYTES || entries.len() >= ZIP_MAX_ENTRIES {
            return Err(());
        }
        let name = relative.to_string_lossy().replace('\\', "/");
        entries.push((name, Content::File(entry.into_path())));
    }
    Ok(entries)
}

pub(crate) fn zip_body(entries: Vec<(String, Content)>) -> Body {
    streamed(move |out| write_zip(out, entries))
}

/// Counts what passes, for the offsets a ZIP needs.
struct Counted<'a, W>(&'a mut W, u64);

impl<W: Write> Write for Counted<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.0.write(bytes)?;
        self.1 += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

/// Sizes and checksums follow each file (flag bit 3), so nothing is read twice or kept.
fn write_zip(out: &mut impl Write, entries: Vec<(String, Content)>) -> std::io::Result<()> {
    let too_big = || std::io::Error::other("The ZIP file grew too large.");
    let mut out = Counted(out, 0);
    let mut directory = Vec::new();
    let count = u16::try_from(entries.len()).map_err(|_| too_big())?;
    for (name, content) in entries {
        let mut source: Box<dyn Read> = match content {
            Content::Bytes(bytes) => Box::new(std::io::Cursor::new(bytes)),
            Content::File(path) => Box::new(std::fs::File::open(path)?),
        };
        let offset = u32::try_from(out.1).map_err(|_| too_big())?;
        let length = u16::try_from(name.len()).map_err(|_| too_big())?;
        // Version 2.0, data descriptor and UTF-8 name, deflate, 1 January 1980.
        let mut common = Vec::new();
        for field in [20u16, 0x0808, 8, 0, 0x21] {
            common.extend_from_slice(&field.to_le_bytes());
        }
        out.write_all(&0x0403_4b50u32.to_le_bytes())?;
        out.write_all(&common)?;
        out.write_all(&[0; 12])?;
        out.write_all(&length.to_le_bytes())?;
        out.write_all(&[0; 2])?;
        out.write_all(name.as_bytes())?;

        let start = out.1;
        let mut crc = Crc::new();
        let mut size = 0u64;
        let mut buffer = vec![0; CHUNK];
        let mut packed = DeflateEncoder::new(&mut out, Compression::fast());
        loop {
            let read = source.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            crc.update(&buffer[..read]);
            size += read as u64;
            packed.write_all(&buffer[..read])?;
        }
        packed.finish()?;
        let mut sizes = crc.sum().to_le_bytes().to_vec();
        for number in [out.1 - start, size] {
            let number = u32::try_from(number).map_err(|_| too_big())?;
            sizes.extend_from_slice(&number.to_le_bytes());
        }
        out.write_all(&0x0807_4b50u32.to_le_bytes())?;
        out.write_all(&sizes)?;

        directory.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        directory.extend_from_slice(&20u16.to_le_bytes());
        directory.extend_from_slice(&common);
        directory.extend_from_slice(&sizes);
        directory.extend_from_slice(&length.to_le_bytes());
        directory.extend_from_slice(&[0; 12]);
        directory.extend_from_slice(&offset.to_le_bytes());
        directory.extend_from_slice(name.as_bytes());
    }
    let start = u32::try_from(out.1).map_err(|_| too_big())?;
    let size = u32::try_from(directory.len()).map_err(|_| too_big())?;
    out.write_all(&directory)?;
    out.write_all(&0x0605_4b50u32.to_le_bytes())?;
    out.write_all(&[0; 4])?;
    out.write_all(&count.to_le_bytes())?;
    out.write_all(&count.to_le_bytes())?;
    out.write_all(&size.to_le_bytes())?;
    out.write_all(&start.to_le_bytes())?;
    out.write_all(&[0; 2])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_match_the_file() {
        let of = |header| byte_range(Some(header), 10);
        assert_eq!(byte_range(None, 10), Ok(None));
        assert_eq!(of("bytes=0-"), Ok(Some((0, 9))));
        assert_eq!(of("bytes=2-4"), Ok(Some((2, 4))));
        assert_eq!(of("bytes=2-99"), Ok(Some((2, 9))));
        assert_eq!(of("bytes=-3"), Ok(Some((7, 9))));
        for whole in ["bytes=0-1,4-5", "items=0-1", "bytes=-", "bytes=a-b"] {
            assert_eq!(of(whole), Ok(None), "{whole}");
        }
        for missing in ["bytes=10-", "bytes=5-4", "bytes=-0"] {
            assert_eq!(of(missing), Err(()), "{missing}");
        }
    }

    #[test]
    fn a_download_keeps_its_name() {
        assert_eq!(
            content_disposition("a \"b\".zip"),
            "attachment; filename=\"a b.zip\""
        );
        assert_eq!(
            content_disposition("é (1).txt"),
            "attachment; filename*=UTF-8''%C3%A9%20%281%29.txt"
        );
    }

    #[tokio::test]
    async fn a_folder_is_zipped_without_its_history_and_packages() {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in [
            ("a.txt", "one"),
            ("sub/é.txt", "two"),
            (".git/config", "x"),
            ("sub/node_modules/x.js", "x"),
        ] {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let entries = folder_entries(dir.path()).unwrap();
        let names: Vec<&str> = entries.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["a.txt", "sub/é.txt"]);
        let zip = axum::body::to_bytes(zip_body(entries), usize::MAX).await;
        let zip = zip.unwrap();
        // The central directory names both files and the end record counts them.
        let end = zip.len() - 22;
        assert_eq!(zip[end..end + 4], 0x0605_4b50u32.to_le_bytes());
        assert_eq!(zip[end + 10], 2);
        let missing = vec![("gone".into(), Content::File(dir.path().join("gone")))];
        let broken = axum::body::to_bytes(zip_body(missing), usize::MAX).await;
        assert!(broken.is_err());
    }
}

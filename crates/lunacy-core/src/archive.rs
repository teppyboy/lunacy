use anyhow::{ensure, Result};
use std::{
    collections::HashSet,
    fs,
    io::{self, Cursor, Read},
    path::Path,
};
use zip::unstable::read::ZipIterable;

fn portable(part: &str) -> bool {
    if part.is_empty()
        || part.len() > 255
        || part.ends_with(['.', ' '])
        || part
            .bytes()
            .any(|b| !b.is_ascii() || b.is_ascii_control() || b"<>:\"/\\|?*".contains(&b))
    {
        return false;
    }
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) && !matches!(
        stem.as_bytes(),
        [b'C', b'O', b'M', b'0'..=b'9'] | [b'L', b'P', b'T', b'0'..=b'9']
    )
}

/// Extract into a fresh directory under the caller's private staging root.
#[cfg(test)]
fn extract_zip(bytes: &[u8], dest: &Path, remaining: &mut u64) -> Result<()> {
    extract_bounded(bytes, dest, remaining, &mut 10_000, &mut 20_000)
}

pub(crate) fn extract_bounded(
    bytes: &[u8],
    dest: &Path,
    remaining: &mut u64,
    entries: &mut usize,
    paths: &mut usize,
) -> Result<()> {
    // Stream metadata: ZipArchive indexes every name before we can check the count.
    let mut zip = ZipIterable::try_new(Cursor::new(bytes), Default::default())?
        .enforce_header_consistency(true);
    ensure!(zip.len() <= *entries, "too many ZIP entries");
    let mut files = zip.files_with_cloned_reader(Default::default())?;
    let mut directories = HashSet::new();
    let mut folded = HashSet::new();
    let mut explicit = HashSet::new();
    fs::create_dir(dest)?;
    while let Some(entry) = files.next() {
        *entries = entries
            .checked_sub(1)
            .ok_or_else(|| anyhow::anyhow!("too many ZIP entries"))?;
        let mut entry = entry?;
        ensure!(!entry.is_symlink(), "ZIP symlink");
        let name = std::str::from_utf8(entry.name_raw())?;
        ensure!(
            name.len() <= 1024 && name.ends_with('/') == entry.is_dir(),
            "invalid ZIP name"
        );
        let name = name.strip_suffix('/').unwrap_or(name);
        ensure!(explicit.insert(name.to_owned()), "duplicate ZIP path");
        let mut path = dest.to_owned();
        let mut parts = name.split('/').peekable();
        let mut depth = 0;
        while let Some(part) = parts.next() {
            depth += 1;
            ensure!(depth <= 32 && portable(part), "unsafe ZIP path");
            path.push(part);
            let dir = parts.peek().is_some() || entry.is_dir();
            if dir && !directories.insert(path.clone()) {
                continue;
            }
            ensure!(
                *paths > 0 && folded.insert(path.as_os_str().to_ascii_lowercase()),
                "too many or conflicting ZIP paths"
            );
            *paths -= 1;
            if dir {
                fs::create_dir(&path)?;
            }
        }
        let size = entry.size();
        ensure!(
            size <= *remaining && (!entry.is_dir() || size == 0),
            "invalid ZIP entry size"
        );
        let mut output: Box<dyn io::Write> = if entry.is_dir() {
            Box::new(io::sink())
        } else {
            Box::new(fs::File::create_new(path)?)
        };
        let written = io::copy(&mut entry.by_ref().take(size), &mut output)?;
        *remaining -= written;
        ensure!(
            written == size && entry.read(&mut [0])? == 0,
            "ZIP size mismatch"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::{write::SimpleFileOptions, ZipWriter};

    fn archive(names: &[&str]) -> Vec<u8> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default();
        for &name in names {
            if name == "link" {
                zip.add_symlink(name, "../outside", options).unwrap();
            } else if name.ends_with('/') {
                zip.add_directory(name, options).unwrap();
            } else {
                zip.start_file(name, options).unwrap();
                zip.write_all(b"data").unwrap();
            }
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn shares_metadata_budget_across_archives() {
        let root = tempfile::tempdir().unwrap();
        let bytes = archive(&["a/b"]);
        let (mut entries, mut paths) = (2, 3);
        extract_bounded(
            &bytes,
            &root.path().join("one"),
            &mut 20,
            &mut entries,
            &mut paths,
        )
        .unwrap();
        assert!(extract_bounded(
            &bytes,
            &root.path().join("two"),
            &mut 20,
            &mut entries,
            &mut paths
        )
        .is_err());
    }

    #[test]
    fn shares_budget_and_never_overwrites() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("one");
        let bytes = archive(&["dir/", "dir/file"]);
        let mut remaining = 7;
        extract_zip(&bytes, &dest, &mut remaining).unwrap();
        assert_eq!(remaining, 3);
        assert_eq!(fs::read(dest.join("dir/file")).unwrap(), b"data");
        assert!(extract_zip(&bytes, &dest, &mut 10).is_err());
        assert!(extract_zip(&bytes, &root.path().join("two"), &mut remaining).is_err());
    }

    #[test]
    fn rejects_deep_paths_and_false_sizes() {
        let root = tempfile::tempdir().unwrap();
        let deep = format!("{}file", "a/".repeat(32));
        assert!(extract_zip(&archive(&[&deep]), &root.path().join("deep"), &mut 100).is_err());
        let mut bytes = archive(&["file"]);
        let central = bytes.windows(4).position(|s| s == b"PK\x01\x02").unwrap();
        bytes[22..26].copy_from_slice(&2u32.to_le_bytes());
        bytes[central + 24..central + 28].copy_from_slice(&2u32.to_le_bytes());
        assert!(extract_zip(&bytes, &root.path().join("short"), &mut 2).is_err());
    }

    #[test]
    fn rejects_aliases_links_and_unsafe_paths() {
        for names in [
            vec!["link"],
            vec!["Dir/a", "dir/b"],
            vec!["file", "file/a"],
            vec!["a", "A"],
        ] {
            let root = tempfile::tempdir().unwrap();
            assert!(extract_zip(&archive(&names), &root.path().join("out"), &mut 100).is_err());
        }
        for name in [
            "..", ".", "", "a:b", "C:\\x", "CON.txt", "nul .js", "LPT9", "COM¹", "aux", "CONOUT$",
            "file.", "file ", "a?b", "a\0b",
        ] {
            assert!(!portable(name), "{name:?}");
        }
    }
}

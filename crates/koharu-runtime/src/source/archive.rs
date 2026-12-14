use std::{
    collections::HashMap,
    fs::{File, create_dir_all},
    io::{Read, copy},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use fast_glob::glob_match;
use flate2::read::GzDecoder;

pub(crate) fn extract(archive: &Path, destination: &Path, patterns: &[&str]) -> Result<()> {
    match archive.extension().and_then(|value| value.to_str()) {
        Some("zip" | "whl") => unzip(archive, destination, patterns),
        Some("gz") => untar(archive, destination, patterns),
        _ => anyhow::bail!("unsupported archive {}", archive.display()),
    }
}

fn selected(path: &Path, patterns: &[&str]) -> bool {
    let path = path.to_string_lossy();
    patterns
        .iter()
        .any(|pattern| glob_match(pattern, path.as_bytes()))
}

fn normalize_relative(path: &Path) -> Option<PathBuf> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => parts.push(part),
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    let mut normalized = PathBuf::new();
    for part in parts {
        normalized.push(part);
    }
    Some(normalized)
}

fn validate_symlink_target(entry_path: &Path, target: &str) -> Result<(PathBuf, PathBuf)> {
    ensure!(!target.is_empty(), "zip symlink target is empty");
    ensure!(
        !target.contains('\0'),
        "zip symlink target contains NUL byte"
    );
    let target_normalized = target.replace('\\', "/");
    let target_path = PathBuf::from(&target_normalized);
    ensure!(
        !Path::new(target).is_absolute() && !target_path.is_absolute(),
        "zip symlink target {target:?} must be relative"
    );
    if target.as_bytes().get(1) == Some(&b':') && target.as_bytes()[0].is_ascii_alphabetic() {
        bail!("zip symlink target {target:?} must not contain a drive prefix");
    }
    let parent = entry_path.parent().unwrap_or_else(|| Path::new(""));
    let resolved = normalize_relative(&parent.join(&target_path)).with_context(|| {
        format!(
            "zip symlink {} -> {target:?} escapes archive destination",
            entry_path.display()
        )
    })?;
    ensure!(
        !resolved.as_os_str().is_empty(),
        "zip symlink {} -> {target:?} resolves to archive root",
        entry_path.display()
    );
    Ok((target_path, resolved))
}

fn remove_existing(path: &Path) -> Result<()> {
    if std::fs::symlink_metadata(path).is_ok() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

fn unzip(archive: &Path, destination: &Path, patterns: &[&str]) -> Result<()> {
    let mut archive = zip::ZipArchive::new(File::open(archive)?)?;
    let mut pending_symlinks: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new();
    let mut symlink_targets: HashMap<PathBuf, PathBuf> = HashMap::new();

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let Some(path) = entry.enclosed_name() else {
            continue;
        };
        if entry.is_dir() || !selected(&path, patterns) {
            continue;
        }
        let output = destination.join(&path);
        create_dir_all(output.parent().context("archive entry has no parent")?)?;
        if entry.is_symlink() {
            let mut target = String::new();
            entry.read_to_string(&mut target)?;
            let (target_path, resolved) = validate_symlink_target(&path, &target)?;
            symlink_targets.insert(path.clone(), resolved);
            pending_symlinks.push((path, output, target_path));
            continue;
        }
        remove_existing(&output)?;
        copy(&mut entry, &mut File::create(&output)?)?;
    }

    for (entry_path, output, target_path) in pending_symlinks {
        remove_existing(&output)?;
        #[cfg(unix)]
        {
            let _ = (&entry_path, &symlink_targets);
            std::os::unix::fs::symlink(&target_path, &output)?;
        }
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_file(&target_path, &output).is_err() {
                let mut current = entry_path.clone();
                let mut hops = 0usize;
                while let Some(next) = symlink_targets.get(&current) {
                    hops += 1;
                    ensure!(
                        hops <= 16,
                        "zip symlink chain for {} exceeded depth limit",
                        entry_path.display()
                    );
                    current = next.clone();
                }
                let resolved_path = destination.join(&current);
                ensure!(
                    resolved_path.is_file(),
                    "zip symlink {} points to missing target {}",
                    entry_path.display(),
                    current.display()
                );
                std::fs::copy(&resolved_path, &output)?;
            }
        }
    }

    Ok(())
}

fn untar(archive: &Path, destination: &Path, patterns: &[&str]) -> Result<()> {
    let mut archive = tar::Archive::new(GzDecoder::new(File::open(archive)?));
    for entry in archive.entries()? {
        let mut entry = entry?;
        if selected(&entry.path()?, patterns) {
            entry.unpack_in(destination)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use zip::{ZipWriter, write::SimpleFileOptions};

    use super::*;

    #[test]
    fn patterns_are_path_aware() {
        assert!(selected(Path::new("bin/runtime.dll"), &["**/*.dll"]));
        assert!(!selected(Path::new("bin/runtime.so"), &["**/*.dll"]));
    }

    #[test]
    fn unzip_handles_symlink_entries_without_writing_plain_target_text() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("libs.zip");
        let dest = dir.path().join("out");

        let file = File::create(&archive_path).unwrap();
        let mut zip = ZipWriter::new(file);
        zip.add_symlink("lib/libfoo.so", "libfoo.so.1", SimpleFileOptions::default())
            .unwrap();
        zip.add_symlink(
            "lib/libfoo.so.1",
            "libfoo.so.1.0",
            SimpleFileOptions::default(),
        )
        .unwrap();

        zip.start_file("lib/libfoo.so.1.0", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"\x7fELF-mock-shared-lib").unwrap();
        zip.finish().unwrap();

        unzip(&archive_path, &dest, &["**/*.so", "**/*.so.*"]).unwrap();

        let extracted = dest.join("lib/libfoo.so");
        assert_eq!(
            std::fs::read(&extracted).unwrap(),
            b"\x7fELF-mock-shared-lib"
        );
        #[cfg(unix)]
        {
            assert!(
                std::fs::symlink_metadata(&extracted)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(
                std::fs::read_link(&extracted).unwrap(),
                PathBuf::from("libfoo.so.1")
            );
        }
    }

    #[test]
    fn unzip_rejects_escaping_symlink_target() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("evil.zip");
        let dest = dir.path().join("out");

        let file = File::create(&archive_path).unwrap();
        let mut zip = ZipWriter::new(file);
        zip.add_symlink(
            "lib/libevil.so",
            "../../etc/passwd",
            SimpleFileOptions::default(),
        )
        .unwrap();
        zip.finish().unwrap();

        assert!(unzip(&archive_path, &dest, &["**/*.so"]).is_err());
    }
}

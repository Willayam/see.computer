use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Local, NaiveDate, Timelike};

use super::store::{block, BLOCK_MINUTES};

pub struct Limits {
    pub total: u64,
    pub keep_free: u64,
}

#[derive(Debug)]
pub struct Pruned {
    pub removed: u64,
    pub total: u64,
    pub oldest_day: Option<NaiveDate>,
    pub met: bool,
}

pub(super) fn is_day(name: &str) -> bool {
    name.len() == 10
        && NaiveDate::parse_from_str(name, "%Y-%m-%d")
            .is_ok_and(|day| day.format("%Y-%m-%d").to_string() == name)
}

pub(super) fn is_block(name: &str) -> bool {
    name.len() == 4
        && name.bytes().all(|byte| byte.is_ascii_digit())
        && name[..2].parse::<u32>().is_ok_and(|hour| hour < 24)
        && name[2..]
            .parse::<u32>()
            .is_ok_and(|minute| minute < 60 && minute % BLOCK_MINUTES == 0)
}

/// Deletes every recording and the folder `also`, and nothing it does not know.
pub(super) fn erase(root: &Path, also: &str) -> io::Result<()> {
    let gone = |error: io::Error| match error.kind() {
        io::ErrorKind::NotFound => Ok(()),
        _ => Err(error),
    };
    fs::remove_dir_all(root.join(also)).or_else(gone)?;
    match dirs(root, is_day) {
        Ok(days) => days.iter().try_for_each(fs::remove_dir_all),
        Err(error) => gone(error),
    }
}

fn dirs(path: &Path, valid: impl Fn(&str) -> bool) -> io::Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && entry.file_name().to_str().is_some_and(&valid) {
            dirs.push(entry.path());
        }
    }
    dirs.sort_unstable();
    Ok(dirs)
}

fn files(dir: &Path) -> io::Result<Vec<(PathBuf, u64)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let meta = path.symlink_metadata()?;
        if meta.is_file() {
            files.push((path, meta.len()));
        } else if meta.is_dir() {
            files.extend(self::files(&path)?);
        }
    }
    files.sort_unstable();
    Ok(files)
}

pub fn prune(
    root: &Path,
    limits: Limits,
    free_bytes: u64,
    now: DateTime<Local>,
) -> io::Result<Pruned> {
    let mut result = Pruned {
        removed: 0,
        total: 0,
        oldest_day: None,
        met: free_bytes >= limits.keep_free,
    };
    match root.symlink_metadata() {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(result),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(result),
        Err(err) => return Err(err),
    }

    let current = block(root, now);
    let minutes = i64::from(now.minute() % BLOCK_MINUTES + 1);
    let previous = block(root, now - Duration::minutes(minutes));
    let days = dirs(root, is_day)?;
    let mut blocks = Vec::new();
    for day in &days {
        for dir in dirs(day, is_block)? {
            let contents = files(&dir)?;
            result.total += contents.iter().map(|(_, size)| size).sum::<u64>();
            if dir != current && dir != previous {
                blocks.push((dir, contents));
            }
        }
    }

    let over = result.total.saturating_sub(limits.total);
    let needed = over.max(limits.keep_free.saturating_sub(free_bytes));
    for extensions in [&["mov"][..], &["m4a", "wav", "aac"][..]] {
        for (dir, contents) in &mut blocks {
            let mut retained = Vec::new();
            for (file, size) in contents.drain(..) {
                let media = file.parent() == Some(dir.as_path())
                    && file
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| extensions.contains(&ext));
                if result.removed < needed && media {
                    fs::remove_file(file)?;
                    result.removed += size;
                } else {
                    retained.push((file, size));
                }
            }
            *contents = retained;
        }
    }
    // Text is too small to rescue a full disk, so only the timeline's own share
    // can cost it.
    for (dir, contents) in blocks {
        if result.removed >= over {
            break;
        }
        fs::remove_dir_all(dir)?;
        result.removed += contents.iter().map(|(_, size)| size).sum::<u64>();
    }

    result.total -= result.removed;
    result.met = result.removed >= needed;
    for day in days {
        match fs::remove_dir(&day) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::DirectoryNotEmpty => {
                if result.oldest_day.is_none() && !dirs(&day, is_block)?.is_empty() {
                    result.oldest_day = day
                        .file_name()
                        .and_then(|name| name.to_str())
                        .and_then(|name| NaiveDate::parse_from_str(name, "%Y-%m-%d").ok());
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(result)
}

pub fn free_bytes(path: &Path) -> io::Result<u64> {
    let path = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let mut stats = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::statfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let stats = unsafe { stats.assume_init() };
    Ok(u64::from(stats.f_bsize).saturating_mul(stats.f_bavail))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::os::unix::fs::symlink;

    fn put(root: &Path, file: &str, size: usize) -> PathBuf {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, vec![0; size]).unwrap();
        path
    }

    #[test]
    fn oldest_movies_go_first_then_audio_then_whole_blocks() {
        let root = tempfile::tempdir().unwrap();
        let now = Local.with_ymd_and_hms(2026, 12, 17, 0, 10, 0).unwrap();
        let old_movie = put(root.path(), "2026-12-16/2355/first.mov", 10);
        let new_movie = put(root.path(), "2026-12-17/0000/second.mov", 10);
        let old_audio = put(root.path(), "2026-12-16/2355/first.m4a", 8);
        let new_audio = put(root.path(), "2026-12-17/0000/second.m4a", 8);
        let old_text = put(root.path(), "2026-12-16/2355/events.jsonl", 2);
        let new_text = put(root.path(), "2026-12-17/0000/events.jsonl", 2);
        let result = prune(
            root.path(),
            Limits {
                total: 30,
                keep_free: 0,
            },
            0,
            now,
        )
        .unwrap();
        assert_eq!((result.removed, result.total, result.met), (10, 30, true));
        assert!(!old_movie.exists());
        assert!(new_movie.exists() && old_audio.exists());
        let result = prune(
            root.path(),
            Limits {
                total: 40,
                keep_free: 20,
            },
            2,
            now,
        )
        .unwrap();
        assert_eq!((result.removed, result.total, result.met), (18, 12, true));
        assert!(!new_movie.exists() && !old_audio.exists());
        assert!(new_audio.exists() && old_text.exists());
        let result = prune(
            root.path(),
            Limits {
                total: 12,
                keep_free: 20,
            },
            0,
            now,
        )
        .unwrap();
        assert_eq!((result.removed, result.total, result.met), (8, 4, false));
        assert!(!new_audio.exists() && old_text.exists());
        let result = prune(
            root.path(),
            Limits {
                total: 2,
                keep_free: 0,
            },
            0,
            now,
        )
        .unwrap();
        assert_eq!((result.removed, result.total, result.met), (2, 2, true));
        assert_eq!(result.oldest_day, NaiveDate::from_ymd_opt(2026, 12, 17));
        assert!(!root.path().join("2026-12-16").exists() && new_text.exists());
    }

    #[test]
    fn protects_live_blocks_and_ignores_invalid_paths_and_symlink_targets() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let now = Local.with_ymd_and_hms(2026, 12, 17, 0, 0, 3).unwrap();
        let current = put(root.path(), "2026-12-17/0000/current.mov", 10);
        let previous = put(root.path(), "2026-12-16/2355/previous.m4a", 8);
        let invalid = put(root.path(), "2026-12-16/2354/invalid.mov", 30);
        let unrelated = put(root.path(), "2026-02-30/2350/unrelated.mov", 30);
        let old = put(root.path(), "2026-12-16/2350/events.jsonl", 2);
        let target = put(other.path(), "2350/target.mov", 30);
        symlink(other.path(), root.path().join("2026-12-15")).unwrap();
        symlink(
            other.path().join("2350"),
            root.path().join("2026-12-16/2345"),
        )
        .unwrap();
        symlink(&target, old.with_file_name("link.mov")).unwrap();
        symlink(other.path(), old.with_file_name("directory")).unwrap();
        let result = prune(
            root.path(),
            Limits {
                total: 0,
                keep_free: 0,
            },
            0,
            now,
        )
        .unwrap();
        assert_eq!((result.removed, result.total, result.met), (2, 18, false));
        assert!(!old.exists());
        for path in [current, previous, invalid, unrelated, target] {
            assert!(path.exists(), "{}", path.display());
        }
        assert!(free_bytes(root.path()).unwrap() > 0);
    }

    #[test]
    fn erase_follows_a_linked_root_and_leaves_what_it_does_not_know() {
        let disk = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("timeline");
        symlink(disk.path(), &root).unwrap();
        let recorded = put(disk.path(), "2026-12-17/0000/mic.m4a", 1);
        let take = put(disk.path(), "takes/one/take.md", 1);
        let other = put(disk.path(), "photos/one.jpg", 1);
        erase(&root, "takes").unwrap();
        assert!(!recorded.exists() && !take.exists() && other.exists());
        erase(&root, "takes").unwrap();
        erase(&home.path().join("missing"), "takes").unwrap();
    }
}

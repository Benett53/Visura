//! The screenshot library.
//!
//! There is no database and no index file. The folder is the truth: whatever
//! the user does to it with a file manager is what Visura shows on the next
//! refresh. That is the whole reason tidying up stays simple.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::platform::{self, LocalTime};

/// Upper bound on entries read in one scan. A folder with more shots than this
/// is almost certainly the wrong folder, and the list stays responsive.
const MAX_ENTRIES: usize = 20_000;
const MAX_DEPTH: usize = 6;

pub const EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "webp", "jxl"];

#[derive(Clone, Debug)]
pub struct Shot {
    pub path: PathBuf,
    pub name: String,
    pub modified: SystemTime,
    pub taken: LocalTime,
    pub bytes: u64,
}

impl Shot {
    pub fn human_size(&self) -> String {
        let bytes = self.bytes as f64;
        if bytes >= 1024.0 * 1024.0 {
            format!("{:.1} MB", bytes / (1024.0 * 1024.0))
        } else {
            format!("{:.0} KB", bytes / 1024.0)
        }
    }

    pub fn clock(&self) -> String {
        format!("{:02}:{:02}", self.taken.hour, self.taken.minute)
    }
}

/// Read the whole library, newest first.
pub fn scan(root: &Path) -> Vec<Shot> {
    let mut shots = Vec::new();
    collect(root, 0, &mut shots);
    // Sorting by the file time rather than the name keeps the order right even
    // when the name pattern has been changed at some point.
    shots.sort_by_key(|s| std::cmp::Reverse(s.modified));
    shots
}

fn collect(dir: &Path, depth: usize, out: &mut Vec<Shot>) {
    if depth > MAX_DEPTH || out.len() >= MAX_ENTRIES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            subdirs.push(path);
            continue;
        }
        if !meta.is_file() || !has_image_extension(&path) {
            continue;
        }
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        out.push(Shot {
            name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            taken: platform::local_from_system_time(modified),
            modified,
            bytes: meta.len(),
            path,
        });
        if out.len() >= MAX_ENTRIES {
            return;
        }
    }
    // Newest folders first, so the recent months are read before the archive.
    subdirs.sort();
    for sub in subdirs.into_iter().rev() {
        collect(&sub, depth + 1, out);
    }
}

pub fn has_image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Heading for a group of shots taken on the same day.
pub fn day_label(day: LocalTime, today: LocalTime) -> String {
    match today.day_number() - day.day_number() {
        0 => "Today".to_string(),
        1 => "Yesterday".to_string(),
        n @ 2..=6 => format!("{n} days ago"),
        _ => format!("{:04}-{:02}-{:02}", day.year, day.month, day.day),
    }
}

/// The shots whose file is older than `days` days at `now`. Nothing when
/// `days` is 0, which means keep everything.
pub fn older_than(shots: &[Shot], now: SystemTime, days: u32) -> Vec<PathBuf> {
    if days == 0 {
        return Vec::new();
    }
    shots
        .iter()
        .filter(|shot| expired(shot.modified, now, days))
        .map(|shot| &shot.path)
        .filter(|path| {
            // The library snapshot may predate an external edit or replacement.
            std::fs::symlink_metadata(path).is_ok_and(|meta| {
                meta.is_file()
                    && meta
                        .modified()
                        .is_ok_and(|modified| expired(modified, now, days))
            })
        })
        .cloned()
        .collect()
}

fn expired(modified: SystemTime, now: SystemTime, days: u32) -> bool {
    days != 0
        && now
            .duration_since(modified)
            .is_ok_and(|age| age > std::time::Duration::from_secs(u64::from(days) * 86_400))
}

/// Replace `path` with `bytes` without ever leaving a half written file.
///
/// Used for everything Visura writes over: the configuration and edited
/// screenshots. A crash or a full disk halfway through then leaves the old
/// file as it was rather than a broken one.
pub fn write_replacing(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write as _;
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    let written = (|| {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("{} could not be written: {e}", path.display()));
    }
    // A rename onto an existing file replaces it on both platforms.
    std::fs::rename(&temp, path).map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        format!("{} could not be replaced: {e}", path.display())
    })
}

/// Delete through the recycle bin or trash, never by unlinking.
pub fn delete(paths: &[PathBuf]) -> Result<(), String> {
    platform::move_to_trash(paths)
}

/// Remove empty folders left behind after a clean-up, so the library does not
/// slowly fill up with empty month directories.
pub fn prune_empty_dirs(root: &Path) {
    fn walk(dir: &Path, depth: usize, root: &Path) -> bool {
        if depth > MAX_DEPTH {
            return false;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        let mut empty = true;
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                if !walk(&path, depth + 1, root) {
                    empty = false;
                }
            } else {
                empty = false;
            }
        }
        if empty && dir != root {
            return std::fs::remove_dir(dir).is_ok();
        }
        empty
    }
    walk(root, 0, root);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(year: i32, month: u32, day: u32) -> LocalTime {
        LocalTime {
            year,
            month,
            day,
            hour: 12,
            minute: 0,
            second: 0,
            millis: 0,
        }
    }

    #[test]
    fn extensions_are_matched_case_insensitively() {
        assert!(has_image_extension(Path::new("a.PNG")));
        assert!(has_image_extension(Path::new("a.jpeg")));
        assert!(!has_image_extension(Path::new("a.txt")));
        assert!(!has_image_extension(Path::new("a")));
    }

    #[test]
    fn day_labels_read_like_a_person_wrote_them() {
        let today = time(2026, 3, 10);
        assert_eq!(day_label(today, today), "Today");
        assert_eq!(day_label(time(2026, 3, 9), today), "Yesterday");
        assert_eq!(day_label(time(2026, 3, 7), today), "3 days ago");
        assert_eq!(day_label(time(2026, 2, 1), today), "2026-02-01");
    }

    #[test]
    fn day_numbers_survive_month_and_year_ends() {
        assert_eq!(
            time(2026, 3, 1).day_number() - time(2026, 2, 28).day_number(),
            1
        );
        assert_eq!(
            time(2027, 1, 1).day_number() - time(2026, 12, 31).day_number(),
            1
        );
        // 2028 is a leap year.
        assert_eq!(
            time(2028, 3, 1).day_number() - time(2028, 2, 28).day_number(),
            2
        );
    }

    #[test]
    fn only_shots_past_the_limit_expire() {
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(100 * 86_400);
        let days = |n| now - std::time::Duration::from_secs(n * 86_400u64);
        assert!(!expired(days(1), now, 30));
        assert!(!expired(days(30), now, 30));
        assert!(expired(days(31), now, 30));
        assert!(!expired(days(31), now, 0));
    }

    #[test]
    fn retention_rechecks_old_files_before_trashing() {
        let dir = std::env::temp_dir().join(format!("visura-age-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("a.png");
        std::fs::File::create(&file)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(86400))
            .unwrap();
        let shots = scan(&dir);
        let now = SystemTime::now();
        assert_eq!(older_than(&shots, now, 1), vec![file.clone()]);
        write_replacing(&file, b"new").unwrap();
        assert!(older_than(&shots, now, 1).is_empty());
        std::fs::remove_file(file).unwrap();
        assert!(older_than(&shots, now, 1).is_empty());
        std::fs::remove_dir(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn pruning_does_not_follow_links() {
        let dir = std::env::temp_dir().join(format!("visura-links-{}", std::process::id()));
        let root = dir.join("library");
        let outside = dir.join("outside");
        std::fs::create_dir_all(root.join("empty")).unwrap();
        std::fs::create_dir_all(outside.join("keep")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        prune_empty_dirs(&root);
        assert!(outside.join("keep").is_dir());
        assert!(!root.join("empty").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replacing_a_file_leaves_no_temporary_behind() {
        let dir = std::env::temp_dir().join(format!("visura-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.toml");
        write_replacing(&file, b"one").unwrap();
        write_replacing(&file, b"two").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scanning_finds_images_in_subfolders_newest_first() {
        let dir = std::env::temp_dir().join(format!("visura-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("2026-01")).unwrap();
        std::fs::write(dir.join("2026-01/a.png"), b"x").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(dir.join("b.jpg"), b"y").unwrap();
        std::fs::write(dir.join("notes.txt"), b"z").unwrap();

        let shots = scan(&dir);
        assert_eq!(shots.len(), 2);
        assert_eq!(shots[0].name, "b.jpg");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

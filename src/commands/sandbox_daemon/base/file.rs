//! Files written whole: a reader sees the old content or the new, never a part, and a crash leaves one of the two.
//!
//! Every write goes to a new temporary file beside its destination and is renamed over it. The temporary file is
//! created exclusively under a random name, readable by its owner only, so a link planted where it will be cannot
//! redirect the write and nobody else can read it while it is written. Its content is synced to disk before the
//! rename. The rename replaces whatever is at the destination, a symbolic link included, and never writes through it.

use std::io::{self, Write};
use std::path::Path;

use tempfile::NamedTempFile;

/// The mode of a file only its owner may read or write.
pub const PRIVATE: u32 = 0o600;

/// Writes `contents` to `path`, readable by its owner only. Directories are made as needed.
pub fn write_private(path: &Path, contents: impl AsRef<[u8]>) -> io::Result<()> {
    write_atomic(path, contents, PRIVATE)
}

/// Writes `contents` to `path` with `mode` (ignored where the platform has no Unix modes). Use [`PRIVATE`] unless
/// someone else must read or run the file. Directories are made as needed.
pub fn write_atomic(path: &Path, contents: impl AsRef<[u8]>, mode: u32) -> io::Result<()> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(dir)?;
    let mut temp = temp_beside(path, None, None)?;
    temp.write_all(contents.as_ref())?;
    if mode != PRIVATE {
        set_mode(temp.as_file(), mode)?;
    }
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Appends `contents` to the log at `path`, which is made readable by its owner only when it is new. A symbolic link
/// at `path` is never followed: the append fails (`ELOOP`) and writes nothing anywhere.
pub fn append_private(path: &Path, contents: impl AsRef<[u8]>) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(PRIVATE).custom_flags(nix::libc::O_NOFOLLOW);
    }
    options.open(path)?.write_all(contents.as_ref())
}

/// [`append_private`], the log kept under `cap` bytes with one rotation: when this append would take it past `cap`,
/// the log becomes `<name>.1` (replacing an older one) and the append starts a new log. At most about twice `cap`
/// is kept.
pub fn append_private_capped(path: &Path, contents: impl AsRef<[u8]>, cap: u64) -> io::Result<()> {
    let contents = contents.as_ref();
    let size = std::fs::symlink_metadata(path)
        .map(|m| m.len())
        .unwrap_or(0);
    if size > 0 && size + contents.len() as u64 > cap {
        let mut rotated = path.as_os_str().to_owned();
        rotated.push(".1");
        std::fs::rename(path, rotated)?;
    }
    append_private(path, contents)
}

/// [`write_atomic`], skipped when `path` already holds exactly `contents`. True when it wrote.
pub fn write_atomic_if_changed(
    path: &Path,
    contents: impl AsRef<[u8]>,
    mode: u32,
) -> io::Result<bool> {
    let contents = contents.as_ref();
    if std::fs::read(path).is_ok_and(|have| have == contents) {
        return Ok(false);
    }
    write_atomic(path, contents, mode)?;
    Ok(true)
}

#[cfg(unix)]
fn set_mode(file: &std::fs::File, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(mode))
}

/// Windows has no modes to set: the file keeps its directory's access rules.
#[cfg(not(unix))]
fn set_mode(_file: &std::fs::File, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// A new, empty file beside `path` for its next content, to be persisted over it (or removed when dropped).
///
/// It is created exclusively under a random name that begins `prefix` (default: `.<file name>.`) and ends `.tmp`: it
/// fails rather than open anything already there. Its mode at creation is `mode` as the process's umask leaves it, as
/// for any new file (`None`: readable by its owner only). `path`'s directory must exist.
pub fn temp_beside(
    path: &Path,
    prefix: Option<&str>,
    mode: Option<u32>,
) -> io::Result<NamedTempFile> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    #[cfg(test)]
    if let Some(fixed) = testing::fixed_temp(dir, &name) {
        return fixed;
    }
    let prefix = prefix.map_or_else(|| format!(".{name}."), str::to_string);
    let mut builder = tempfile::Builder::new();
    builder.prefix(&prefix).suffix(".tmp").rand_bytes(12);
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = mode;
    builder.tempfile_in(dir)
}

/// For a test that makes a write fail where its temporary file goes.
/// A JSON file read as `T`: `None` when it is absent, cannot be read, or is not a `T`.
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// When `path` was last modified, in milliseconds since the Unix epoch: `None` when it is not there or has no time.
pub fn modified_ms(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since.as_millis()).ok()
}

#[cfg(test)]
pub mod testing {
    use std::cell::RefCell;
    use std::io;
    use std::path::Path;

    use tempfile::{NamedTempFile, TempPath};

    thread_local! {
        static FIXED: RefCell<Option<String>> = const { RefCell::new(None) };
    }

    /// This thread's writes put their temporary file at `<name>.tmp-<suffix>` beside the destination (`None`: a
    /// random name again). A directory made there beforehand makes the write fail.
    pub fn fix_temp_suffix(suffix: Option<&str>) {
        FIXED.with(|f| *f.borrow_mut() = suffix.map(str::to_string));
    }

    pub(super) fn fixed_temp(dir: &Path, name: &str) -> Option<io::Result<NamedTempFile>> {
        let suffix = FIXED.with(|f| f.borrow().clone())?;
        let path = dir.join(format!("{name}.tmp-{suffix}"));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(super::PRIVATE);
        }
        Some(
            options
                .open(&path)
                .map(|file| NamedTempFile::from_parts(file, TempPath::from_path(path))),
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_private_file_is_its_owners_only_and_leaves_nothing_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("deep/er/state.json");
        write_private(&file, "{}\n").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{}\n");
        assert_eq!(mode(&file), 0o600);
        assert_eq!(names(&dir.path().join("deep/er")), ["state.json"]);
    }

    #[test]
    fn a_named_mode_is_the_files_mode_whatever_the_old_file_had() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("feed.json");
        write_private(&file, "old").unwrap();
        write_atomic(&file, "new", 0o644).unwrap();
        assert_eq!(
            (std::fs::read_to_string(&file).unwrap(), mode(&file)),
            ("new".to_string(), 0o644)
        );
        write_atomic(&file, "run", 0o755).unwrap();
        assert_eq!(mode(&file), 0o755);
    }

    #[test]
    fn a_link_at_the_destination_is_replaced_and_its_target_is_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "keep").unwrap();
        let file = dir.path().join("work/state.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &file).unwrap();
        write_private(&file, "mine").unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
        assert!(
            !std::fs::symlink_metadata(&file)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine");
    }

    #[test]
    fn a_log_is_its_owners_only_and_never_written_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("build.log");
        append_private(&log, "one\n").unwrap();
        append_private(&log, "two\n").unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "one\ntwo\n");
        assert_eq!(mode(&log), 0o600);
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "keep").unwrap();
        let planted = dir.path().join("planted.log");
        std::os::unix::fs::symlink(&outside, &planted).unwrap();
        assert!(append_private(&planted, "leak").is_err());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
    }

    #[test]
    fn a_capped_log_keeps_one_rotation_and_never_grows_past_its_cap() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("build.log");
        for n in 0..10 {
            append_private_capped(&log, format!("line {n}\n"), 20).unwrap();
        }
        let now = std::fs::read_to_string(&log).unwrap();
        let before = std::fs::read_to_string(dir.path().join("build.log.1")).unwrap();
        assert!(now.len() <= 20 && before.len() <= 20, "{now:?} {before:?}");
        assert!(now.ends_with("line 9\n"), "{now:?}");
        assert_eq!(names(dir.path()), ["build.log", "build.log.1"]);
        assert_eq!(mode(&dir.path().join("build.log.1")), 0o600);
    }

    #[test]
    fn an_unchanged_file_is_not_written_again() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.json");
        assert!(write_atomic_if_changed(&file, "x", PRIVATE).unwrap());
        std::fs::set_permissions(&file, Permissions::from_mode(0o640)).unwrap();
        assert!(!write_atomic_if_changed(&file, "x", PRIVATE).unwrap());
        assert_eq!(mode(&file), 0o640, "not rewritten");
        assert!(write_atomic_if_changed(&file, "y", PRIVATE).unwrap());
        assert_eq!(mode(&file), 0o600);
    }

    #[test]
    fn a_write_that_cannot_make_its_temporary_file_fails_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("verified.json");
        std::fs::write(&file, "before").unwrap();
        testing::fix_temp_suffix(Some("blocked"));
        std::fs::create_dir(dir.path().join("verified.json.tmp-blocked")).unwrap();
        let failed = write_private(&file, "after");
        testing::fix_temp_suffix(None);
        assert!(failed.is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "before");
        write_private(&file, "after").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "after");
    }
}

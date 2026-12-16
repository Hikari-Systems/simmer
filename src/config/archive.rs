//! D-122 — every configuration that is replaced is archived first.
//!
//! An API write (`PUT`, `PATCH`, `restore-previous`) archives the file it is
//! about to replace; a reload (`POST /reload`, SIGHUP) archives the text of the
//! running configuration it is about to replace — which covers a file edited
//! outside Simmer, whose previous version only the running process still holds.
//! Each version is one file, `<UTC timestamp>-<sha256 prefix>.yaml`, so the
//! directory lists oldest first and an entry says which version it is.
//!
//! **A version that cannot be archived is a change refused**: the callers write
//! nothing and reload nothing when [`Archive::record`] fails. And the archive is
//! **not a read path**: nothing in Simmer reads an entry back, and no endpoint
//! serves one — an outgoing file may hold a literal secret, which is why the
//! entries are `0600` in a `0700` directory.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use sha2::{Digest as _, Sha256};

use super::Admin;

/// How many hex characters of the sha256 an entry's name carries.
const SHA_CHARS: usize = 16;

/// Where versions go, and how many are kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Archive {
    dir: PathBuf,
    keep: Option<usize>,
}

/// What [`Archive::record`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recorded {
    /// A new entry.
    Written(PathBuf),
    /// The newest entry already holds exactly this text — a write followed by
    /// its own reload replaces the same version twice — so nothing was added.
    AlreadyArchived(PathBuf),
}

impl Recorded {
    pub fn path(&self) -> &Path {
        match self {
            Recorded::Written(p) | Recorded::AlreadyArchived(p) => p,
        }
    }
}

/// `<config file>.archive`, beside the file.
pub fn default_dir(config_path: &Path) -> PathBuf {
    let mut name = config_path.file_name().unwrap_or_default().to_os_string();
    name.push(".archive");
    config_path.with_file_name(name)
}

impl Archive {
    pub fn new(dir: impl Into<PathBuf>, keep: Option<usize>) -> Archive {
        Archive {
            dir: dir.into(),
            keep,
        }
    }

    /// `admin.config_archive_dir` (default [`default_dir`]) and
    /// `admin.config_archive_keep` (default: keep everything).
    pub fn for_config(config_path: &Path, admin: &Admin) -> Archive {
        let dir = admin
            .config_archive_dir
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| default_dir(config_path));
        Archive::new(dir, admin.config_archive_keep)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn keep(&self) -> Option<usize> {
        self.keep
    }

    /// Every entry, oldest first. A directory that does not exist yet is empty.
    pub fn entries(&self) -> io::Result<Vec<PathBuf>> {
        let read = match std::fs::read_dir(&self.dir) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out: Vec<PathBuf> = read
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(is_entry_name)
            })
            .collect();
        out.sort();
        Ok(out)
    }

    /// Archive `text` as the version being replaced at `now`, durably (the
    /// entry and its directory are fsynced before this returns), then prune to
    /// `keep`. An error means nothing usable was archived, and the caller must
    /// not go on to replace the version.
    ///
    /// Pruning comes after the new entry is safe, and a failure to prune is
    /// logged rather than returned: the version asked for *was* archived.
    pub fn record(&self, text: &str, now: DateTime<Utc>) -> io::Result<Recorded> {
        let sha = format!("{:x}", Sha256::digest(text.as_bytes()));
        let short = &sha[..SHA_CHARS];

        let existing = self.entries()?;
        if let Some(newest) = existing.last() {
            if entry_sha(newest) == Some(short) && std::fs::read(newest)? == text.as_bytes() {
                return Ok(Recorded::AlreadyArchived(newest.clone()));
            }
        }

        create_private_dir(&self.dir)?;
        let name = next_name(existing.last(), now, short);
        let path = self.dir.join(&name);
        let tmp = self.dir.join(format!(".{name}.tmp"));

        let written = (|| {
            let mut f = private_file(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, &path)?;
            std::fs::File::open(&self.dir)?.sync_all()
        })();
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }

        if let Some(keep) = self.keep {
            let mut entries = self.entries().unwrap_or_default();
            while entries.len() > keep.max(1) {
                let oldest = entries.remove(0);
                if let Err(e) = std::fs::remove_file(&oldest) {
                    tracing::warn!(
                        entry = %oldest.display(),
                        error = %e,
                        "could not prune an old configuration archive entry (D-122)"
                    );
                    break;
                }
            }
        }
        Ok(Recorded::Written(path))
    }

    /// Whether the directory can be created and written now — for a startup
    /// warning, so a refused change is not how an operator finds out.
    pub fn probe(&self) -> io::Result<()> {
        create_private_dir(&self.dir)?;
        let probe = self.dir.join(format!(".probe-{}", std::process::id()));
        private_file(&probe)?;
        std::fs::remove_file(&probe)
    }
}

/// The next entry's name, which always sorts after `newest`: the time, or —
/// when that would not sort later (two versions in one microsecond, or a clock
/// that stepped back) — the newest entry's time with the next sequence number.
fn next_name(newest: Option<&PathBuf>, now: DateTime<Utc>, short: &str) -> String {
    let stamp = now.format("%Y%m%dT%H%M%S%.6fZ").to_string();
    let newest = newest
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".yaml"))
        .and_then(|n| n.rsplit_once('-'))
        .map(|(stamp_part, _)| stamp_part);
    match newest {
        Some(prev) if prev >= stamp.as_str() => {
            let (base, seq) = match prev.rsplit_once("Z.") {
                Some((base, seq)) => (format!("{base}Z"), seq.parse::<u32>().unwrap_or(0)),
                None => (prev.to_string(), 0),
            };
            format!("{base}.{:04}-{short}.yaml", seq + 1)
        }
        _ => format!("{stamp}-{short}.yaml"),
    }
}

/// `20261216T110231.123456Z-0123456789abcdef.yaml`, or with `.NNNN` after
/// the stamp when it had to be made later than the entry before it.
fn is_entry_name(name: &str) -> bool {
    name.ends_with(".yaml")
        && name.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && entry_sha_of(name).is_some()
}

fn entry_sha(path: &Path) -> Option<&str> {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(entry_sha_of)
}

fn entry_sha_of(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".yaml")?;
    let (_, sha) = stem.rsplit_once('-')?;
    (sha.len() == SHA_CHARS && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sha)
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    if dir.is_dir() {
        return Ok(());
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

fn private_file(path: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone as _;

    fn at(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + secs, 0).unwrap()
    }

    fn contents(a: &Archive) -> Vec<String> {
        a.entries()
            .unwrap()
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect()
    }

    #[test]
    fn three_replaced_versions_are_three_entries_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let a = Archive::new(dir.path().join("simmer.yaml.archive"), None);
        assert!(
            a.entries().unwrap().is_empty(),
            "no directory yet is no entries"
        );
        for (i, v) in ["one\n", "two\n", "three\n"].iter().enumerate() {
            assert!(matches!(
                a.record(v, at(i as i64)).unwrap(),
                Recorded::Written(_)
            ));
        }
        assert_eq!(contents(&a), vec!["one\n", "two\n", "three\n"]);
    }

    #[test]
    fn the_same_version_twice_in_a_row_is_archived_once() {
        let dir = tempfile::tempdir().unwrap();
        let a = Archive::new(dir.path().join("arch"), None);
        let first = a.record("one\n", at(0)).unwrap();
        let again = a.record("one\n", at(1)).unwrap();
        assert_eq!(again, Recorded::AlreadyArchived(first.path().to_path_buf()));
        // Not consecutive: a version that comes back is archived again.
        a.record("two\n", at(2)).unwrap();
        a.record("one\n", at(3)).unwrap();
        assert_eq!(contents(&a), vec!["one\n", "two\n", "one\n"]);
    }

    #[test]
    fn two_versions_in_the_same_instant_both_survive_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let a = Archive::new(dir.path().join("arch"), None);
        a.record("one\n", at(0)).unwrap();
        a.record("two\n", at(0)).unwrap();
        a.record("three\n", at(0)).unwrap();
        assert_eq!(contents(&a), vec!["one\n", "two\n", "three\n"]);
    }

    #[test]
    fn a_clock_that_steps_back_still_archives_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let a = Archive::new(dir.path().join("arch"), None);
        for (i, v) in ["one\n", "two\n", "three\n"].iter().enumerate() {
            a.record(v, at(100 - i as i64)).unwrap();
        }
        assert_eq!(contents(&a), vec!["one\n", "two\n", "three\n"]);
    }

    #[test]
    fn keep_prunes_the_oldest_and_no_limit_keeps_everything() {
        let dir = tempfile::tempdir().unwrap();
        let kept = Archive::new(dir.path().join("kept"), Some(2));
        let all = Archive::new(dir.path().join("all"), None);
        for (i, v) in ["a\n", "b\n", "c\n", "d\n"].iter().enumerate() {
            kept.record(v, at(i as i64)).unwrap();
            all.record(v, at(i as i64)).unwrap();
        }
        assert_eq!(contents(&kept), vec!["c\n", "d\n"]);
        assert_eq!(contents(&all), vec!["a\n", "b\n", "c\n", "d\n"]);
    }

    #[test]
    fn entries_and_the_directory_are_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let a = Archive::new(dir.path().join("arch"), None);
        let r = a.record("secretish\n", at(0)).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(a.dir()), 0o700);
        assert_eq!(mode(r.path()), 0o600);
    }

    #[test]
    fn an_archive_that_cannot_be_written_is_an_error_and_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        // A regular file where the directory should be.
        let blocked = dir.path().join("arch");
        std::fs::write(&blocked, "not a directory").unwrap();
        let a = Archive::new(&blocked, None);
        assert!(a.record("one\n", at(0)).is_err());
        assert!(a.probe().is_err());
        assert_eq!(
            std::fs::read_to_string(&blocked).unwrap(),
            "not a directory"
        );
    }

    #[test]
    fn foreign_files_in_the_directory_are_not_entries() {
        let dir = tempfile::tempdir().unwrap();
        let a = Archive::new(dir.path().join("arch"), Some(1));
        a.record("one\n", at(0)).unwrap();
        std::fs::write(a.dir().join("README"), "mine").unwrap();
        std::fs::write(a.dir().join(".x.yaml.tmp"), "half").unwrap();
        a.record("two\n", at(1)).unwrap();
        assert_eq!(contents(&a), vec!["two\n"]);
        assert!(
            a.dir().join("README").exists(),
            "pruning touches only entries"
        );
    }

    #[test]
    fn the_default_directory_sits_beside_the_file_and_admin_can_move_it() {
        let path = Path::new("/app/config/simmer.yaml");
        assert_eq!(
            default_dir(path),
            PathBuf::from("/app/config/simmer.yaml.archive")
        );
        let admin = Admin {
            config_archive_dir: Some("/var/lib/simmer/archive".into()),
            config_archive_keep: Some(5),
            ..Admin::default()
        };
        let a = Archive::for_config(path, &admin);
        assert_eq!(a.dir(), Path::new("/var/lib/simmer/archive"));
        assert_eq!(a.keep(), Some(5));
        let a = Archive::for_config(path, &Admin::default());
        assert_eq!(a.dir(), Path::new("/app/config/simmer.yaml.archive"));
        assert_eq!(a.keep(), None);
    }
}

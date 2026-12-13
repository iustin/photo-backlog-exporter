use std::collections::HashMap;
use std::ffi::OsString;
use std::option::Option;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use log::{info, warn};
use regex::Regex;
use walkdir::os::unix::MetadataExt;
use walkdir::{Metadata, WalkDir};

use prometheus_client::encoding::{EncodeLabelValue, LabelValueEncoder};
use prometheus_client::metrics::histogram::Histogram;

const ROOT_FILE_DIR: &str = ".";

pub mod cli;
pub mod daemon;
pub mod prometheus;

/// Returns the first named directory from a given path.
///
/// When no named directories are passed (see examples), the behaviour
/// is to return none.
///
/// Example:
/// ```
/// # use std::path::{PathBuf, Path};
/// assert!(photo_backlog_exporter::first_dir(Path::new("")).is_none());
/// assert!(photo_backlog_exporter::first_dir(Path::new("a")).is_none());
/// assert_eq!(photo_backlog_exporter::first_dir(Path::new("a/b")), Some(PathBuf::from("a")));
/// assert_eq!(photo_backlog_exporter::first_dir(Path::new("/a/b")), Some(PathBuf::from("a")));
/// assert!(photo_backlog_exporter::first_dir(Path::new(".")).is_none());
/// assert!(photo_backlog_exporter::first_dir(Path::new("..")).is_none());
/// ```
pub fn first_dir(p: &Path) -> Option<PathBuf> {
    // Find first element that is a normal component.
    let parent = p.components().find_map(|c| match c {
        Component::Normal(d) => Some(d),
        _ => None,
    })?;
    if parent == p {
        // No parent for this item, so return None in this case.
        return None;
    }
    // And convert to valid UTF-8 string via lossy conversion. But we're back in safe land.
    let parent2: &Path = parent.as_ref();
    //let parent3 = Path::from(parent2.to_string_lossy());
    Some(PathBuf::from(parent2))
}

/// Returns the first directory from a given path, after removing a top prefix.
/// Example:
/// ```
/// # use std::path::{PathBuf, Path};
/// assert!(photo_backlog_exporter::relative_top(Path::new("/a/b"), Path::new("")).is_none());
/// assert_eq!(photo_backlog_exporter::relative_top(Path::new("a"), Path::new("a/b/c")), Some(PathBuf::from("b")));
/// assert!(photo_backlog_exporter::relative_top(Path::new("a/b/"), Path::new("a/b/c")).is_none());
/// assert_eq!(photo_backlog_exporter::relative_top(Path::new("/a/b/c"), Path::new("/a/b/c/d/e/f")), Some(PathBuf::from("d")));
/// ```
pub fn relative_top(root: &Path, p: &Path) -> Option<PathBuf> {
    let relative = p.strip_prefix(root).ok()?;
    first_dir(relative)
}

/// Folder key for a file under `root`.
///
/// `None` means the file sits in the scan root. A top-level directory
/// whose name matches `container_re` is a container: the key is
/// `container/child`, and anything deeper rolls into that child.
/// `container_re` must already be a full-name match, as produced by
/// `cli::parse_container_regex`. The default pattern matches no real
/// directory name.
///
/// ```
/// # use std::path::{Path, PathBuf};
/// # use photo_backlog_exporter::cli::parse_container_regex;
/// # use photo_backlog_exporter::folder_key;
/// let year = parse_container_regex(r"\d{4}").unwrap();
/// let flat = parse_container_regex("").unwrap();
/// let root = Path::new("/incoming");
/// assert!(folder_key(root, Path::new("/incoming/a.jpg"), &year).is_none());
/// assert_eq!(
///     folder_key(root, Path::new("/incoming/Trip/a.jpg"), &year),
///     Some(PathBuf::from("Trip"))
/// );
/// assert_eq!(
///     folder_key(root, Path::new("/incoming/Trip/Day 1/a.jpg"), &year),
///     Some(PathBuf::from("Trip"))
/// );
/// assert_eq!(
///     folder_key(root, Path::new("/incoming/2024/stray.jpg"), &year),
///     Some(PathBuf::from("2024"))
/// );
/// assert_eq!(
///     folder_key(root, Path::new("/incoming/2024/2024-01-01 Trip/a.jpg"), &year),
///     Some(PathBuf::from("2024/2024-01-01 Trip"))
/// );
/// assert_eq!(
///     folder_key(
///         root,
///         Path::new("/incoming/2024/2024-01-01 Trip/Day 1/a.jpg"),
///         &year
///     ),
///     Some(PathBuf::from("2024/2024-01-01 Trip"))
/// );
/// assert_eq!(
///     folder_key(root, Path::new("/incoming/2024/2025/event/a.jpg"), &year),
///     Some(PathBuf::from("2024/2025"))
/// );
/// assert_eq!(
///     folder_key(
///         root,
///         Path::new("/incoming/2024/2024-01-01 Trip/a.jpg"),
///         &flat
///     ),
///     Some(PathBuf::from("2024"))
/// );
/// assert_eq!(
///     folder_key(
///         root,
///         Path::new("/incoming/2024-01-01 Trip/Day 1/a.jpg"),
///         &year
///     ),
///     Some(PathBuf::from("2024-01-01 Trip"))
/// );
/// ```
pub fn folder_key(root: &Path, path: &Path, container_re: &Regex) -> Option<PathBuf> {
    let relative = path.strip_prefix(root).ok()?;
    let normals: Vec<PathBuf> = relative
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(PathBuf::from(s)),
            _ => None,
        })
        .collect();
    match normals.as_slice() {
        [top, child, _, ..] if container_re.is_match(&top.to_string_lossy()) => {
            Some(PathBuf::from(format!(
                "{}/{}",
                top.to_string_lossy(),
                child.to_string_lossy()
            )))
        }
        [top, _, ..] => Some(top.clone()),
        _ => None,
    }
}

/// Returns the age of a file relative to a given timestamp, or zero if the file is newer.
pub fn relative_age(reference: SystemTime, m: &Metadata) -> Duration {
    let modified = m.modified().unwrap_or(reference);
    reference.duration_since(modified).unwrap_or(Duration::ZERO)
}

#[derive(Copy, Clone, Debug, Hash, PartialEq, Eq)]
pub enum ErrorType {
    Scan,
    Ownership,
    Permissions,
    Unknown,
}

#[derive(PartialEq, Eq, Debug)]
pub enum FileKind {
    Raw,
    Editable,
    Ignored,
    None,
    Unknown,
}

impl EncodeLabelValue for ErrorType {
    fn encode(&self, encoder: &mut LabelValueEncoder) -> Result<(), std::fmt::Error> {
        let s = match self {
            ErrorType::Scan => "scan",
            ErrorType::Ownership => "ownership",
            ErrorType::Permissions => "permissions",
            ErrorType::Unknown => "unknown",
        };
        EncodeLabelValue::encode(&s, encoder)
    }
}

pub fn check_ownership(config: &Config, path: &Path, m: &Metadata, k: &FileKind) -> bool {
    let mut good = true;
    if *k == FileKind::Editable {
        if !config.editable_owners.is_empty() {
            good &= config.editable_owners.contains(&m.uid());
        }
    } else if let Some(owner) = config.raw_owner {
        good &= owner == m.uid();
    }
    if let Some(group) = config.group {
        good &= group == m.gid();
    }
    if !good {
        fn format_id(m_id: Option<u32>) -> String {
            match m_id {
                None => "(not checked)".to_string(),
                Some(p) => p.to_string(),
            }
        }
        info!(
            "{:?} '{}' has wrong owner:group {}:{}, expected {}:{}",
            k,
            path.display(),
            m.uid(),
            m.gid(),
            format_id(config.raw_owner),
            format_id(config.group)
        );
    }
    good
}

pub fn check_mode(config: &Config, path: &Path, m: &Metadata, k: &FileKind) -> bool {
    let mut good = true;
    let mut kind = "(unknown)";
    let mut expected = 0o0;
    let actual = m.mode() & 0o777;
    if m.is_dir() {
        kind = "directory";
        if let Some(dir_mode) = config.dir_mode {
            expected = dir_mode;
            good &= dir_mode == actual;
        }
    } else if m.is_file() {
        kind = "file";
        let expected_mode = match k {
            FileKind::Raw => config.raw_file_mode,
            FileKind::Editable => config.editable_file_mode,
            _ => None,
        };
        if let Some(file_mode) = expected_mode {
            expected = file_mode;
            good &= file_mode == actual;
        }
    }
    if !good {
        info!(
            "{} '{}' has wrong mode {:o}, expected {:o} (kind: {:?})",
            kind,
            path.display(),
            actual,
            expected,
            kind,
        );
    }
    good
}

pub struct Config<'a> {
    pub root_path: &'a Path,
    pub ignored_exts: &'a [OsString],
    pub raw_exts: &'a [OsString],
    pub editable_exts: &'a [OsString],
    pub raw_owner: Option<u32>,
    pub editable_owners: &'a Vec<u32>,
    pub group: Option<u32>,
    pub dir_mode: Option<u32>,
    pub raw_file_mode: Option<u32>,
    pub editable_file_mode: Option<u32>,
    pub container_regex: &'a Regex,
}

fn file_kind(path: &Path, config: &Config) -> FileKind {
    match path.extension() {
        None => FileKind::None,
        Some(ext) if config.ignored_exts.iter().any(|c| c == ext) => FileKind::Ignored,
        Some(ext) if config.raw_exts.iter().any(|c| c == ext) => FileKind::Raw,
        Some(ext) if config.editable_exts.iter().any(|c| c == ext) => FileKind::Editable,
        Some(_) => FileKind::Unknown,
    }
}

#[derive(Debug)]
pub struct Backlog {
    pub total_errors: HashMap<ErrorType, i64>,
    pub total_files: i64,
    pub folders: HashMap<String, (i64, f64)>,
    pub ages_histogram: Histogram,
    pub newest_mtime: SystemTime,
}

impl Backlog {
    pub fn new(buckets: impl Iterator<Item = f64>) -> Self {
        Self {
            total_errors: HashMap::from([
                (ErrorType::Scan, 0),
                (ErrorType::Ownership, 0),
                (ErrorType::Permissions, 0),
                (ErrorType::Unknown, 0),
            ]),
            total_files: 0,
            folders: HashMap::new(),
            ages_histogram: Histogram::new(buckets),
            newest_mtime: SystemTime::UNIX_EPOCH,
        }
    }
    pub fn record_file(&mut self) {
        self.total_files += 1;
    }

    pub fn record_error(&mut self, err: ErrorType) {
        self.total_errors
            .entry(err)
            .and_modify(|f| *f += 1)
            .or_insert(1);
    }

    pub fn scan(&mut self, config: &Config) {
        // First pass: collect all entries
        let mut all_entries = Vec::new();
        for maybe_entry in WalkDir::new(config.root_path) {
            let entry = match maybe_entry {
                Err(e) => {
                    info!("Error while scanning recursively: {}", e);
                    self.record_error(ErrorType::Scan);
                    continue;
                }
                Ok(entry) => entry,
            };
            all_entries.push(entry);
        }

        // Newest counted file. The age histogram is relative to this.
        for entry in &all_entries {
            if !entry.file_type().is_file() {
                continue;
            }
            if !matches!(
                file_kind(entry.path(), config),
                FileKind::Raw | FileKind::Editable
            ) {
                continue;
            }
            if let Ok(metadata) = entry.metadata() {
                let mtime = metadata.modified().unwrap_or(self.newest_mtime);
                if mtime > self.newest_mtime {
                    self.newest_mtime = mtime;
                }
            }
        }

        // Second pass: process entries
        for entry in all_entries {
            let path = entry.path();
            let metadata = match entry.metadata() {
                Ok(m) => m,
                Err(e) => {
                    info!("Can't stat '{}': {}", path.display(), e);
                    self.record_error(ErrorType::Scan);
                    continue;
                }
            };
            if entry.file_type().is_dir() {
                if !check_ownership(config, path, &metadata, &FileKind::None) {
                    self.record_error(ErrorType::Ownership);
                }
                if !check_mode(
                    config,
                    path,
                    &metadata,
                    &FileKind::None, /* misuse, but… */
                ) {
                    self.record_error(ErrorType::Permissions);
                }
                // We don't track directories by themselves,
                // only via file contents.
                continue;
            }
            if !entry.file_type().is_file() {
                // We don't care about other file types.
                continue;
            }
            let kind = file_kind(path, config);

            if kind == FileKind::Ignored || kind == FileKind::None {
                // We don't care about ignored files, or files without extension.
                continue;
            }

            if kind == FileKind::Unknown {
                warn!("Unknown file type: {}", entry.path().to_string_lossy());
                self.record_error(ErrorType::Unknown);
                continue;
            }

            // Here it's not an ignored entry, nor an unknown one, so let's process it.
            self.record_file();
            if !check_ownership(config, path, &metadata, &kind) {
                self.record_error(ErrorType::Ownership);
            }
            if !check_mode(config, path, &metadata, &kind) {
                self.record_error(ErrorType::Permissions);
            }

            // Find the picture-event folder, descending into containers.
            let parent = match folder_key(config.root_path, entry.path(), config.container_regex) {
                Some(x) => x,
                None => {
                    warn!(
                        "Can't determine parent path for {}",
                        entry.path().to_string_lossy()
                    );
                    PathBuf::from(ROOT_FILE_DIR)
                }
            };

            // And convert to valid UTF-8 string via lossy
            // conversion. But at least we're back in safe land.
            let folder = String::from(parent.to_string_lossy());

            // Now update folders struct.
            let mtime_secs = metadata
                .modified()
                .unwrap_or(self.newest_mtime)
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            self.folders
                .entry(folder)
                .and_modify(|(c, min_mt)| {
                    *c += 1;
                    if mtime_secs < *min_mt {
                        *min_mt = mtime_secs;
                    }
                })
                .or_insert((1, mtime_secs));

            // Compute relative age from newest file.
            let age = relative_age(self.newest_mtime, &metadata);
            // And observe the age for the ages histogram.
            self.ages_histogram.observe(age.as_secs_f64());
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::fixture;
    use rstest::rstest;
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use tempfile::tempdir;
    use tempfile::TempDir;
    extern crate speculoos;
    use speculoos::prelude::*;

    use regex::Regex;

    use crate::{Backlog, ROOT_FILE_DIR};
    use crate::{Config, ErrorType};

    const SUBDIR: &str = "dir1";

    #[derive(Debug)]
    pub struct TestData {
        pub temp_dir: TempDir,
        pub editable_owners: Vec<u32>,
        pub ignored_exts: Vec<OsString>,
        pub raw_exts: Vec<OsString>,
        pub editable_exts: Vec<OsString>,
        pub container_regex: Regex,
    }

    impl TestData {
        pub fn get_subdir(&self) -> PathBuf {
            let subdir = self.temp_dir.path().join(SUBDIR);
            std::fs::create_dir(&subdir).expect("Can't create subdir");
            subdir
        }

        pub fn build_config<'a>(
            &'a self,
            owner: Option<u32>,
            group: Option<u32>,
            dir_mode: Option<u32>,
            raw_file_mode: Option<u32>,
            editable_file_mode: Option<u32>,
        ) -> Config<'a> {
            Config {
                root_path: self.temp_dir.path(),
                ignored_exts: &self.ignored_exts,
                raw_exts: &self.raw_exts,
                editable_exts: &self.editable_exts,
                raw_owner: owner,
                editable_owners: &self.editable_owners,
                group,
                dir_mode,
                raw_file_mode,
                editable_file_mode,
                container_regex: &self.container_regex,
            }
        }
    }

    // This can't be moved into TestData because it needs to be mutable, and
    // that breaks the read-only borrow that Config does on the TestData
    // members.
    #[fixture]
    fn backlog() -> Backlog {
        Backlog::new([].into_iter())
    }

    #[fixture]
    fn test_data() -> TestData {
        TestData {
            temp_dir: tempdir().unwrap(),
            ignored_exts: vec![OsString::from("xmp")],
            raw_exts: vec![OsString::from("nef")],
            editable_exts: vec![OsString::from("jpg")],
            editable_owners: vec![],
            container_regex: Regex::new("^$").unwrap(),
        }
    }

    fn add_file(d: &Path, name: &str) -> PathBuf {
        let mut p = PathBuf::from(d);
        p.push(name);
        std::fs::write(&p, b"").expect("Can't create file");
        p
    }

    fn set_mtime(path: &Path, time: std::time::SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open file")
            .set_modified(time)
            .expect("set mtime");
    }

    fn check_backlog(
        backlog: &Backlog,
        expect_folders: usize,
        expect_files: i64,
        scan_errors: i64,
        ownership_errors: i64,
        permissions_errors: i64,
        unknown_errors: i64,
    ) {
        let expected_errors = HashMap::from([
            (ErrorType::Scan, scan_errors),
            (ErrorType::Ownership, ownership_errors),
            (ErrorType::Permissions, permissions_errors),
            (ErrorType::Unknown, unknown_errors),
        ]);
        assert_that!(backlog.folders).has_length(expect_folders);
        assert_that!(backlog.total_files).is_equal_to(expect_files);
        assert_that!(backlog.total_errors).is_equal_to(expected_errors);
    }

    fn check_has_dir_with(backlog: &Backlog, folder: &str, file_count: i64) {
        let folder_sizes: HashMap<String, i64> = backlog
            .folders
            .iter()
            .map(|(key, &value)| (key.clone(), value.0))
            .collect();
        assert_that!(&folder_sizes)
            .named("folder_sizes")
            .contains_entry(folder.to_string(), file_count);
    }

    #[test]
    fn first_dir_fails() {
        assert_that!(crate::first_dir(Path::new("."))).is_none();
        assert_that!(crate::first_dir(Path::new("a"))).is_none();
    }

    #[rstest]
    fn empty_dir(test_data: TestData, mut backlog: Backlog) {
        let config = test_data.build_config(None, None, None, None, None);
        backlog.scan(&config);
        check_backlog(&backlog, 0, 0, 0, 0, 0, 0);
    }
    #[rstest]
    fn empty_dir_is_empty(test_data: TestData, mut backlog: Backlog) {
        let _ = test_data.get_subdir();
        let config = test_data.build_config(None, None, None, None, None);
        backlog.scan(&config);
        check_backlog(&backlog, 0, 0, 0, 0, 0, 0);
    }
    #[rstest]
    fn no_extension_is_ignored(test_data: TestData, mut backlog: Backlog) {
        let subdir = test_data.get_subdir();
        add_file(&subdir, "readme");
        let config = test_data.build_config(None, None, None, None, None);
        backlog.scan(&config);
        check_backlog(&backlog, 0, 0, 0, 0, 0, 0);
    }
    #[rstest]
    fn ignored_extension_is_ignored(test_data: TestData, mut backlog: Backlog) {
        let subdir = test_data.get_subdir();
        add_file(&subdir, "file.nef");
        add_file(&subdir, "file.xmp");
        let config = test_data.build_config(None, None, None, None, None);
        backlog.scan(&config);
        check_backlog(&backlog, 1, 1, 0, 0, 0, 0);
        check_has_dir_with(&backlog, SUBDIR, 1);
    }
    #[rstest]
    fn one_dir_one_file(test_data: TestData, mut backlog: Backlog) {
        let subdir = test_data.get_subdir();
        add_file(&subdir, "file.nef");
        let config = test_data.build_config(None, None, None, None, None);
        backlog.scan(&config);
        check_backlog(&backlog, 1, 1, 0, 0, 0, 0);
        check_has_dir_with(&backlog, SUBDIR, 1);
    }
    #[rstest]
    fn one_dir_two_files(test_data: TestData, mut backlog: Backlog) {
        let subdir = test_data.get_subdir();
        add_file(&subdir, "dsc001.nef");
        add_file(&subdir, "dsc002.jpg");
        let config = test_data.build_config(None, None, None, None, None);
        backlog.scan(&config);
        check_backlog(&backlog, 1, 2, 0, 0, 0, 0);
        check_has_dir_with(&backlog, SUBDIR, 2);
    }
    #[rstest]
    fn unknown_files(test_data: TestData, mut backlog: Backlog) {
        let subdir = test_data.get_subdir();
        add_file(&subdir, "dsc001.nef");
        add_file(&subdir, "archive1.tar.gz");
        add_file(&subdir, "archive2.zip");
        let config = test_data.build_config(None, None, None, None, None);
        backlog.scan(&config);
        check_backlog(&backlog, 1, 1, 0, 0, 0, 2);
        check_has_dir_with(&backlog, SUBDIR, 1);
    }

    #[rstest]
    fn histogram_reference_is_newest_counted_file(test_data: TestData, mut backlog: Backlog) {
        let subdir = test_data.get_subdir();
        let older = add_file(&subdir, "old.nef");
        let newer = add_file(&subdir, "new.jpg");
        let ignored = add_file(&subdir, "sidecar.xmp");
        let unknown = add_file(&subdir, "notes.txt");
        let bare = add_file(&subdir, "README");
        let base =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let day = std::time::Duration::from_secs(86_400);
        set_mtime(&older, base);
        set_mtime(&newer, base + day);
        set_mtime(&ignored, base + day * 10);
        set_mtime(&unknown, base + day * 10);
        set_mtime(&bare, base + day * 10);

        let config = test_data.build_config(None, None, None, None, None);
        backlog.scan(&config);

        let newer_mtime = std::fs::metadata(&newer)
            .expect("stat newer")
            .modified()
            .expect("newer mtime");
        let ignored_mtime = std::fs::metadata(&ignored)
            .expect("stat ignored")
            .modified()
            .expect("ignored mtime");
        assert_that!(ignored_mtime > newer_mtime).is_true();
        assert_that!(backlog.newest_mtime).is_equal_to(newer_mtime);
        check_backlog(&backlog, 1, 2, 0, 0, 0, 1);
    }

    #[rstest]
    fn relative_age_from_walkdir_metadata(test_data: TestData) {
        let path = add_file(test_data.temp_dir.path(), "photo.nef");
        let base =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let day = std::time::Duration::from_secs(86_400);
        set_mtime(&path, base);
        let metadata = walkdir::metadata(&path).expect("stat file with walkdir");
        assert_that!(crate::relative_age(base + day, &metadata)).is_equal_to(day);
        assert_that!(crate::relative_age(base, &metadata)).is_equal_to(std::time::Duration::ZERO);
        assert_that!(crate::relative_age(base - day, &metadata))
            .is_equal_to(std::time::Duration::ZERO);
    }
    #[rstest]
    fn file_in_root_dir(test_data: TestData, mut backlog: Backlog) {
        add_file(test_data.temp_dir.path(), "file.nef");
        let config = test_data.build_config(None, None, None, None, None);
        backlog.scan(&config);
        check_backlog(&backlog, 1, 1, 0, 0, 0, 0);
        check_has_dir_with(&backlog, ROOT_FILE_DIR, 1);
    }

    #[rstest]
    fn no_such_dir(test_data: TestData, mut backlog: Backlog) {
        let _subdir = test_data.get_subdir();
        let mut missing_dir = test_data.temp_dir.path().to_path_buf();
        missing_dir.push("no-such_dir");
        let mut config = test_data.build_config(None, None, None, None, None);
        config.root_path = &missing_dir;
        backlog.scan(&config);
        check_backlog(&backlog, 0, 0, 1, 0, 0, 0);
    }

    enum FailMode {
        NoCheck,
        Good,
        Bad,
    }

    #[derive(PartialEq)]
    enum TestWhat {
        Directory,
        RawFile,
        EditableFile,
    }

    #[rstest]
    fn test_ownership(
        test_data: TestData,
        mut backlog: Backlog,
        #[values(FailMode::NoCheck, FailMode::Good, FailMode::Bad)] user_mode: FailMode,
        #[values(FailMode::NoCheck, FailMode::Good, FailMode::Bad)] group_mode: FailMode,
    ) {
        let _ = env_logger::builder().is_test(true).try_init();

        let fname = add_file(test_data.temp_dir.path(), "file.nef");
        let m = std::fs::metadata(fname).expect("Can't stat just created file!");
        fn generate_check(mode: &FailMode, id: u32) -> Option<u32> {
            match mode {
                FailMode::NoCheck => None,
                FailMode::Good => Some(id),
                FailMode::Bad => Some(id + 1),
            }
        }
        let user_check = generate_check(&user_mode, m.uid());
        let group_check = generate_check(&group_mode, m.gid());
        // No permissions check.
        let config = test_data.build_config(user_check, group_check, None, None, None);
        backlog.scan(&config);
        let expected_errors = match (user_mode, group_mode) {
            // The expected errors is two, because both the top level directory
            // and the file should fail the check.
            (FailMode::Bad, _) | (_, FailMode::Bad) => 2,
            _ => 0,
        };
        check_backlog(&backlog, 1, 1, 0, expected_errors, 0, 0);
        check_has_dir_with(&backlog, ROOT_FILE_DIR, 1);
    }

    #[rstest]
    fn test_ownership_editable(
        mut test_data: TestData,
        mut backlog: Backlog,
        #[values(true, false)] do_fail: bool,
        #[values(0, 1, 2, 5)] extra_allowed: u32,
    ) {
        let _ = env_logger::builder().is_test(true).try_init();

        let fname = add_file(test_data.temp_dir.path(), "file.jpg");
        let m = std::fs::metadata(fname).expect("Can't stat just created file!");
        fn generate_check(add_own: bool, id: u32, extras: u32) -> Vec<u32> {
            let mut v = vec![];
            if add_own {
                v.push(id);
            } else {
                v.push(id + 1);
            }
            for e in 0..extras {
                v.push(id + e + 2);
            }
            v
        }
        test_data
            .editable_owners
            .extend(generate_check(!do_fail, m.uid(), extra_allowed));
        let config = test_data.build_config(None, None, None, None, None);
        backlog.scan(&config);
        let expected_errors = if do_fail { 1 } else { 0 };
        check_backlog(&backlog, 1, 1, 0, expected_errors, 0, 0);
        check_has_dir_with(&backlog, ROOT_FILE_DIR, 1);
    }

    #[rstest]
    fn test_permissions(
        test_data: TestData,
        mut backlog: Backlog,
        // This is just the file permissions, not the directory. Directory
        // always gets execute on user.
        #[values(0o664, 0o644, 0o660, 0o640, 0o600)] perm: u32,
        #[values(TestWhat::Directory, TestWhat::RawFile, TestWhat::EditableFile)] what: TestWhat,
        #[values(true, false)] check_fail: bool,
    ) {
        let _ = env_logger::builder().is_test(true).try_init();

        let subdir = test_data.get_subdir();
        let raw_file = add_file(&subdir, "file.nef");
        let jpg_file = add_file(&subdir, "file.jpg");
        fn dir_mode_from_file(perm: u32) -> u32 {
            perm | 0o100
        }
        fn maybe_dir_mode(is_dir: bool, perm: u32) -> u32 {
            if is_dir {
                dir_mode_from_file(perm)
            } else {
                perm
            }
        }
        fn generate_check(
            subject: TestWhat,
            what: &TestWhat,
            check_fail: bool,
            perm: u32,
            is_dir: bool,
        ) -> Option<u32> {
            let bad_perm = if perm == 0o600 { 0o640 } else { 0o600 };
            if subject != *what {
                return None;
            }
            match check_fail {
                false => Some(maybe_dir_mode(is_dir, perm)),
                true => Some(maybe_dir_mode(is_dir, bad_perm)),
            }
        }
        let dir_check = generate_check(TestWhat::Directory, &what, check_fail, perm, true);
        let raw_check = generate_check(TestWhat::RawFile, &what, check_fail, perm, false);
        let jpg_check = generate_check(TestWhat::EditableFile, &what, check_fail, perm, false);
        // Set the actual permissions on the file first, then the two directories.
        std::fs::set_permissions(raw_file, std::fs::Permissions::from_mode(perm)).unwrap();
        std::fs::set_permissions(jpg_file, std::fs::Permissions::from_mode(perm)).unwrap();
        let dir_perms = std::fs::Permissions::from_mode(dir_mode_from_file(perm));
        std::fs::set_permissions(&test_data.temp_dir, dir_perms.clone()).unwrap();
        std::fs::set_permissions(&subdir, dir_perms).unwrap();
        // Now actually do the permissions check.
        let config = test_data.build_config(None, None, dir_check, raw_check, jpg_check);
        backlog.scan(&config);
        let expected_errors = match (what, check_fail) {
            (TestWhat::Directory, true) => 2,
            (_, true) => 1,
            _ => 0,
        };
        check_backlog(&backlog, 1, 2, 0, 0, expected_errors, 0);
        check_has_dir_with(&backlog, subdir.file_name().unwrap().to_str().unwrap(), 2);
    }

    #[rstest]
    fn ignored_files_are_ignored(test_data: TestData, mut backlog: Backlog) {
        let _ = env_logger::builder().is_test(true).try_init();

        let subdir = test_data.get_subdir();
        // File with good extension.
        let nef = add_file(&subdir, "file.nef");
        // File with ignored extension.
        let _xmp = add_file(&subdir, "file.xmp");
        // File with no extension.
        let _checksums = add_file(&subdir, "SHA1SUMS");
        std::fs::set_permissions(&nef, std::fs::Permissions::from_mode(0o600)).unwrap();
        let m = std::fs::metadata(&nef).expect("Can't stat just created file!");
        let wrong_mode = 0o644;
        let wrong_uid = m.uid() + 1;
        let wrong_gid = m.gid() + 1;

        let config = test_data.build_config(
            Some(wrong_uid),
            Some(wrong_gid),
            None,
            Some(wrong_mode),
            None,
        );
        backlog.scan(&config);
        // The top-level directory and sub-directory have wrong ownership (the
        // assumption here is that both temp directories and temp files have the
        // same ownership, which is generally correct), and the real file as
        // well, but the two extra files are ignored.
        let expected_errors = 3;
        check_backlog(&backlog, 1, 1, 0, expected_errors, 1, 0);
        check_has_dir_with(&backlog, subdir.file_name().unwrap().to_str().unwrap(), 1);
    }

    #[rstest]
    fn test_scan_errors(test_data: TestData, mut backlog: Backlog) {
        let temp_dir = &test_data.temp_dir;
        let _f1 = add_file(temp_dir.path(), "file1.nef");
        // File f2 is ignored (for statistics), but current semantics is that
        // all items should be scanable.
        let _f2 = add_file(temp_dir.path(), "file1.xmp");
        let _f3 = add_file(temp_dir.path(), "file2.nef");
        // Sigh, Rust. Do the dance of adding a finalizer that resets the
        // permissions to something that allows the directory and its files to
        // be deleted.
        struct Cleanup<'a> {
            path: &'a Path,
        }
        impl<'a> Drop for Cleanup<'a> {
            fn drop(&mut self) {
                std::fs::set_permissions(self.path, std::fs::Permissions::from_mode(0o700))
                    .unwrap();
            }
        }
        let _cleanup = Cleanup {
            path: temp_dir.path(),
        };
        std::fs::set_permissions(temp_dir, std::fs::Permissions::from_mode(0o600)).unwrap();
        let config = test_data.build_config(None, None, None, None, None);
        backlog.scan(&config);
        std::fs::set_permissions(temp_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        check_backlog(&backlog, 0, 0, 3, 0, 0, 0);
    }

    fn mixed_tree(root: &Path) {
        let event = root.join("2024").join("2024-01-01 Trip").join("Day 1");
        std::fs::create_dir_all(&event).unwrap();
        add_file(&event, "a.jpg");
        add_file(&event, "b.jpg");
        add_file(&root.join("2024"), "stray.jpg");
        let sibling = root.join("2023-11-19 Some pictures");
        std::fs::create_dir(&sibling).unwrap();
        add_file(&sibling, "d.jpg");
        add_file(root, "loose.jpg");
        std::fs::create_dir(root.join("2023")).unwrap();
    }

    #[rstest]
    fn container_regex_splits_matching_folders(test_data: TestData, mut backlog: Backlog) {
        mixed_tree(test_data.temp_dir.path());
        let re = Regex::new(r"^\d{4}$").unwrap();
        let mut config = test_data.build_config(None, None, None, None, None);
        config.container_regex = &re;
        backlog.scan(&config);
        check_backlog(&backlog, 4, 5, 0, 0, 0, 0);
        check_has_dir_with(&backlog, "2024/2024-01-01 Trip", 2);
        check_has_dir_with(&backlog, "2024", 1);
        check_has_dir_with(&backlog, "2023-11-19 Some pictures", 1);
        check_has_dir_with(&backlog, ROOT_FILE_DIR, 1);
        assert_that!(backlog.folders.contains_key("2023")).is_false();
    }

    #[rstest]
    fn default_container_regex_stays_flat(test_data: TestData, mut backlog: Backlog) {
        mixed_tree(test_data.temp_dir.path());
        let config = test_data.build_config(None, None, None, None, None);
        backlog.scan(&config);
        check_backlog(&backlog, 3, 5, 0, 0, 0, 0);
        check_has_dir_with(&backlog, "2024", 3);
        check_has_dir_with(&backlog, "2023-11-19 Some pictures", 1);
        check_has_dir_with(&backlog, ROOT_FILE_DIR, 1);
    }
}

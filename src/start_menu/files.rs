//! The files that can be searched for in the start menu.

use std::{
    path::{Path, PathBuf},
    sync::mpsc,
    time::SystemTime,
};

use ignore::{WalkBuilder, WalkState};
use itertools::Itertools;
use waybar_cffi::gtk::glib;

use crate::config::Files;

/// How many of the best matches to look at the modification times of, which means reading each one's
/// metadata.
const CANDIDATES: usize = 200;

/// A file or directory that matches a search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub path: String,
    pub directory: bool,
}

/// Where to look for files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    directories: Vec<PathBuf>,
    excluded_paths: Vec<PathBuf>,
    excluded_names: Vec<String>,
}

impl Scope {
    pub fn new(config: &Files) -> Self {
        let home = glib::home_dir();
        let (paths, names): (Vec<_>, Vec<_>) = config
            .exclude
            .iter()
            .partition(|exclude| exclude.contains('/') || *exclude == "~");
        Self {
            directories: config
                .directories
                .iter()
                .map(|directory| expand(directory, &home))
                .collect(),
            excluded_paths: paths.into_iter().map(|path| expand(path, &home)).collect(),
            excluded_names: names.into_iter().cloned().collect(),
        }
    }

    fn excludes(&self, path: &Path) -> bool {
        self.excluded_paths.iter().any(|excluded| excluded == path)
            || path.file_name().is_some_and(|name| {
                self.excluded_names
                    .iter()
                    .any(|excluded| name == &**excluded)
            })
    }
}

/// Makes a path absolute, where `~` and relative paths are in the home directory.
fn expand(path: &str, home: &Path) -> PathBuf {
    let path = match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => rest.trim_start_matches('/'),
        _ => path,
    };
    // Going through the components removes any trailing slash.
    home.join(path).components().collect()
}

struct Entry {
    path: Box<str>,
    /// Lowercased file name, cached so searches don't allocate per entry.
    lower_name: Box<str>,
    /// The length of the directory that the search started from, which isn't searched itself.
    root: usize,
    directory: bool,
}

/// The names of all the files in some directories.
#[derive(Default)]
pub struct Index(Vec<Entry>);

impl Index {
    /// Finds all the files, other than hidden ones and the ones that Git ignores.
    ///
    /// This blocks, and can take a while if the directories aren't in the disk cache.
    pub fn load(scope: &Scope) -> Self {
        let mut entries = Vec::new();
        for directory in &scope.directories {
            let root = directory.as_os_str().len();
            let excludes = scope.clone();
            let walk = WalkBuilder::new(directory)
                .filter_entry(move |entry| !excludes.excludes(entry.path()))
                .build_parallel();

            let (sender, receiver) = mpsc::channel();
            std::thread::scope(|threads| {
                threads.spawn(move || {
                    walk.run(|| {
                        let sender = sender.clone();
                        Box::new(move |entry| {
                            match entry {
                                Ok(entry) if entry.depth() > 0 => {
                                    let directory =
                                        entry.file_type().is_some_and(|kind| kind.is_dir());
                                    // Niri can only be given commands that are valid Unicode.
                                    if let Ok(path) =
                                        entry.into_path().into_os_string().into_string()
                                    {
                                        let lower_name = path[root..]
                                            .rsplit('/')
                                            .next()
                                            .unwrap_or_default()
                                            .to_lowercase()
                                            .into();
                                        let _ = sender.send(Entry {
                                            path: path.into(),
                                            lower_name,
                                            root,
                                            directory,
                                        });
                                    }
                                }
                                Ok(_) => {}
                                // Some directories not being readable is normal.
                                Err(e) => tracing::debug!(%e, "cannot look for files"),
                            }
                            WalkState::Continue
                        })
                    });
                });
                entries.extend(receiver);
            });
        }
        if scope.directories.len() > 1 {
            // The same file is there twice if one of the directories is inside another.
            entries.sort_unstable_by(|a, b| (&a.path, a.root).cmp(&(&b.path, b.root)));
            entries.dedup_by(|a, b| a.path == b.path);
        }
        entries.shrink_to_fit();
        Self(entries)
    }

    /// Returns how many files match every word in the query, and the best of them.
    pub fn search(&self, query: &str, limit: usize) -> (usize, Vec<File>) {
        let query = query.trim().to_lowercase();
        let words = query.split_whitespace().collect_vec();
        let matches = self
            .0
            .iter()
            .filter_map(|entry| {
                let path = &entry.path[entry.root..];
                let rank = rank(path, &entry.lower_name, &query, &words)?;
                let depth = path.matches('/').count();
                Some((rank, depth, &*entry.path, entry.directory))
            })
            .collect_vec();
        let total = matches.len();

        let files = matches
            .into_iter()
            .k_smallest(CANDIDATES)
            .filter_map(|(rank, depth, path, directory)| {
                // This also leaves out files that have been deleted since they were found.
                let metadata = std::fs::symlink_metadata(path).ok()?;
                let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                Some((rank, depth, std::cmp::Reverse(modified), path, directory))
            })
            .sorted()
            .take(limit)
            .map(|(.., path, directory)| File {
                path: path.to_owned(),
                directory,
            })
            .collect();
        (total, files)
    }
}

/// Returns how well a path matches a lower case query, where less is better.
fn rank(path: &str, name: &str, query: &str, words: &[&str]) -> Option<u8> {
    if name.is_empty() {
        return None;
    }
    // Something in the name has to match, or else everything in a matching directory would.
    if !words.iter().any(|word| name.contains(word)) {
        return None;
    }

    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    if name == query || stem == query {
        Some(0)
    } else if name.starts_with(query) {
        Some(1)
    } else if words.iter().all(|word| super::starts_word(name, word)) {
        Some(2)
    } else if words.iter().all(|word| name.contains(word)) {
        Some(3)
    } else {
        let path = path.to_lowercase();
        words.iter().all(|word| path.contains(word)).then_some(4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rank(path: &str, query: &str) -> Option<u8> {
        let name = path.rsplit('/').next()?.to_lowercase();
        super::rank(path, &name, query, &query.split_whitespace().collect_vec())
    }

    /// A directory that's deleted afterwards.
    struct Directory(PathBuf);

    impl Directory {
        fn new(name: &str, files: &[&str]) -> Self {
            let root =
                std::env::temp_dir().join(format!("niri-taskbar-{name}-{}", std::process::id()));
            for file in files {
                let path = root.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "").unwrap();
            }
            Self(root)
        }

        fn search(&self, exclude: &[&str], query: &str) -> Vec<String> {
            let root = self.0.to_str().unwrap();
            let index = Index::load(&Scope::new(&Files {
                // The second one shouldn't lead to duplicates.
                directories: vec![root.into(), format!("{root}/docs/")],
                exclude: exclude.iter().map(|name| name.replace('^', root)).collect(),
                ..Files::default()
            }));
            let (total, files) = index.search(query, 10);
            assert_eq!(total, files.len());
            files
                .into_iter()
                .map(|file| file.path[root.len() + 1..].to_owned())
                .collect()
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn better_matches_rank_lower() {
        assert_eq!(rank("/a/Report.pdf", "report"), Some(0));
        assert_eq!(rank("/a/report.pdf", "report.pdf"), Some(0));
        assert_eq!(rank("/a/reports.pdf", "report"), Some(1));
        assert_eq!(rank("/a/tax-report.pdf", "report"), Some(2));
        assert_eq!(rank("/a/taxreport.pdf", "report"), Some(3));
        assert_eq!(rank("/taxes/report.pdf", "tax report"), Some(4));
        assert_eq!(rank("/report/a.pdf", "report"), None);
        assert_eq!(rank("/a/report.pdf", "tax report"), None);
    }

    #[test]
    fn finds_files_and_directories() {
        let directory = Directory::new("find", &["deep/er/notes.txt", "docs/notes/a", ".notes"]);
        assert_eq!(
            directory.search(&[], "notes"),
            ["docs/notes", "deep/er/notes.txt"]
        );
    }

    #[test]
    fn excludes_names_and_paths() {
        let directory = Directory::new("exclude", &["a/x/file1", "b/x/file2", "c/file3"]);
        assert_eq!(directory.search(&["x"], "file"), ["c/file3"]);
        assert_eq!(
            directory.search(&["^/a/"], "file"),
            ["c/file3", "b/x/file2"]
        );
    }

    #[test]
    fn expands_home() {
        let home = Path::new("/home/me");
        assert_eq!(expand("~", home), home);
        assert_eq!(expand("~/a/", home), home.join("a"));
        assert_eq!(expand("a", home), home.join("a"));
        assert_eq!(expand("~a", home), home.join("~a"));
        assert_eq!(expand("/mnt", home), Path::new("/mnt"));
    }

    /// Run with `cargo test --release -- --ignored --nocapture home_directory`.
    #[test]
    #[ignore = "depends on what's in the home directory"]
    fn time_home_directory() {
        let scope = Scope::new(&Files::default());
        let start = std::time::Instant::now();
        let index = Index::load(&scope);
        let bytes: usize = index.0.iter().map(|entry| entry.path.len()).sum();
        println!(
            "{} files, {bytes} bytes of paths: {:?}",
            index.0.len(),
            start.elapsed()
        );
        for query in ["a", "readme", "config json"] {
            let start = std::time::Instant::now();
            let (total, files) = index.search(query, 10);
            println!("{query}: {total} in {:?}", start.elapsed());
            assert!(files.len() <= 10);
        }
    }
}

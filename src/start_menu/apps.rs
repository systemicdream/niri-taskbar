//! The applications in the start menu, and what to list when.

use std::{
    collections::{BTreeMap, HashMap},
    io,
    path::{Path, PathBuf},
};

use itertools::Itertools;
use waybar_cffi::gtk::{
    gio::{self, DesktopAppInfo},
    glib::{self, Cast},
    prelude::AppInfoExt,
};

/// How many applications to list before anything has been searched for.
const HOME_ROWS: usize = 10;

/// How many search results to list.
const MAX_RESULTS: usize = 30;

/// The folders under "All Programs", with the desktop entry categories that go in them. An
/// application goes in the first folder that matches.
const FOLDERS: [(&str, &[&str]); 8] = [
    ("Games", &["Game"]),
    ("Programming", &["Development"]),
    ("Office", &["Office"]),
    ("Graphics", &["Graphics"]),
    ("Music and Video", &["AudioVideo", "Audio", "Video"]),
    ("Internet", &["Network"]),
    ("System Tools", &["System", "Settings"]),
    ("Accessories", &["Utility"]),
];

/// An installed application.
#[derive(Debug, Default)]
pub struct App {
    /// The desktop entry ID, without the `.desktop` suffix.
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub icon: Option<gio::Icon>,
    /// The desktop entry itself.
    pub path: PathBuf,
    folder: Option<&'static str>,
    /// Lower case text that searches also look at.
    keywords: String,
}

/// Loads all the applications that should be shown, sorted by name.
pub fn load() -> Vec<App> {
    gio::AppInfo::all()
        .into_iter()
        .filter(|info| info.should_show())
        .filter_map(|info| info.downcast::<DesktopAppInfo>().ok())
        .filter_map(|info| {
            let categories = info.categories().unwrap_or_default();
            let keywords = info
                .generic_name()
                .into_iter()
                .chain(info.keywords())
                .chain(
                    info.executable()
                        .file_name()
                        .map(|name| name.to_string_lossy().as_ref().into()),
                )
                .join(" ")
                .to_lowercase();
            Some(App {
                id: strip_suffix(&info.id()?).to_owned(),
                name: info.display_name().into(),
                description: info.description().map(Into::into),
                icon: info.icon(),
                path: info.filename()?,
                folder: folder(&categories),
                keywords,
            })
        })
        .sorted_by_cached_key(|app| app.name.to_lowercase())
        .collect()
}

/// Returns the IDs of the default browser and file manager.
pub fn default_pinned() -> Vec<String> {
    [
        gio::AppInfo::default_for_uri_scheme("https"),
        gio::AppInfo::default_for_type("inode/directory", false),
    ]
    .into_iter()
    .flatten()
    .filter_map(|info| info.id())
    .map(|id| id.into())
    .collect()
}

fn strip_suffix(id: &str) -> &str {
    id.strip_suffix(".desktop").unwrap_or(id)
}

fn folder(categories: &str) -> Option<&'static str> {
    FOLDERS
        .iter()
        .find(|(_, wanted)| categories.split(';').any(|c| wanted.contains(&c)))
        .map(|(name, _)| *name)
}

/// Something listed on the left hand side of the menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    /// The application with this index.
    App {
        index: usize,
        nested: bool,
    },
    Folder {
        name: &'static str,
        open: bool,
    },
    Heading(String),
    Separator,
}

/// Lists the pinned applications, followed by the ones that are launched the most.
pub fn home(apps: &[App], pinned: &[String], usage: &Usage) -> Vec<Row> {
    let pinned: Vec<usize> = pinned
        .iter()
        .filter_map(|id| apps.iter().position(|app| app.id == strip_suffix(id)))
        .unique()
        .collect();
    let frequent: Vec<usize> = (0..apps.len())
        .filter(|index| !pinned.contains(index) && usage.count(&apps[*index].id) > 0)
        .sorted_by_key(|index| std::cmp::Reverse(usage.count(&apps[*index].id)))
        .take(HOME_ROWS.saturating_sub(pinned.len()))
        .collect();

    let separator = (!pinned.is_empty() && !frequent.is_empty()).then_some(Row::Separator);
    let app = |index| Row::App {
        index,
        nested: false,
    };
    pinned
        .into_iter()
        .map(app)
        .chain(separator)
        .chain(frequent.into_iter().map(app))
        .collect()
}

/// Lists all the applications: the ones that don't fit in a folder, then the folders.
pub fn all(apps: &[App], open: &[&'static str]) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut folders = BTreeMap::<_, Vec<_>>::new();
    for (index, app) in apps.iter().enumerate() {
        match app.folder {
            Some(folder) => folders.entry(folder).or_default().push(index),
            None => rows.push(Row::App {
                index,
                nested: false,
            }),
        }
    }

    for (name, contents) in folders {
        let open = open.contains(&name);
        rows.push(Row::Folder { name, open });
        if open {
            rows.extend(contents.into_iter().map(|index| Row::App {
                index,
                nested: true,
            }));
        }
    }
    rows
}

/// Lists the applications that match every word in the query, with the best matches first.
pub fn search(apps: &[App], usage: &Usage, query: &str) -> Vec<Row> {
    let query = query.trim().to_lowercase();
    let matches: Vec<usize> = apps
        .iter()
        .enumerate()
        .filter_map(|(index, app)| Some((rank(app, &query)?, index)))
        // The applications are already in order by name, and this is stable.
        .sorted_by_key(|(rank, index)| (*rank, std::cmp::Reverse(usage.count(&apps[*index].id))))
        .map(|(_, index)| index)
        .collect();

    if matches.is_empty() {
        return vec![Row::Heading("No items match your search.".into())];
    }
    let heading = Row::Heading(format!("Programs ({})", matches.len()));
    std::iter::once(heading)
        .chain(matches.into_iter().take(MAX_RESULTS).map(|index| Row::App {
            index,
            nested: false,
        }))
        .collect()
}

/// Returns how well an application matches a lower case query, where less is better.
fn rank(app: &App, query: &str) -> Option<u8> {
    let name = app.name.to_lowercase();
    if name.starts_with(query) {
        return Some(0);
    }

    let words = || query.split_whitespace();
    let starts_word = |text: &str, prefix: &str| {
        text.split(|c: char| !c.is_alphanumeric())
            .any(|word| word.starts_with(prefix))
    };
    if words().all(|word| starts_word(&name, word)) {
        Some(1)
    } else if words().all(|word| name.contains(word)) {
        Some(2)
    } else if words().all(|word| name.contains(word) || starts_word(&app.keywords, word)) {
        Some(3)
    } else {
        None
    }
}

/// How often each application has been launched from the menu.
#[derive(Debug, Default)]
pub struct Usage(HashMap<String, u32>);

impl Usage {
    fn path() -> PathBuf {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| glib::home_dir().join(".local/state"))
            .join("niri-taskbar/launches")
    }

    /// Loads the counts, which are shared by the menus on every output.
    pub fn load() -> Self {
        let path = Self::path();
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text),
            Err(e) => {
                if e.kind() != io::ErrorKind::NotFound {
                    tracing::warn!(%e, ?path, "cannot read launch counts");
                }
                Self::default()
            }
        }
    }

    /// Counts a launch, and saves the counts.
    pub fn record(id: &str) {
        let mut usage = Self::load();
        *usage.0.entry(id.to_owned()).or_default() += 1;

        let path = Self::path();
        if let Err(e) = write(&path, &usage.format()) {
            tracing::warn!(%e, ?path, "cannot save launch counts");
        }
    }

    fn count(&self, id: &str) -> u32 {
        self.0.get(id).copied().unwrap_or(0)
    }

    /// Parses lines of a count, a space, and an ID.
    fn parse(text: &str) -> Self {
        Self(
            text.lines()
                .filter_map(|line| {
                    let (count, id) = line.split_once(' ')?;
                    Some((id.to_owned(), count.parse().ok()?))
                })
                .collect(),
        )
    }

    fn format(&self) -> String {
        self.0
            .iter()
            .sorted()
            .map(|(id, count)| format!("{count} {id}\n"))
            .collect()
    }
}

fn write(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Renaming means there's never a half written file.
    let temporary = path.with_extension("new");
    std::fs::write(&temporary, text)?;
    std::fs::rename(temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, categories: &str, keywords: &str) -> App {
        App {
            id: name.to_lowercase(),
            name: name.into(),
            folder: folder(categories),
            keywords: keywords.into(),
            ..App::default()
        }
    }

    fn apps() -> Vec<App> {
        vec![
            app("Barcode", "", ""),
            app("Code", "Utility;Development;", "text editor"),
            app("Firefox", "Network;", "web browser"),
            app("Visual Code", "Development;", ""),
        ]
    }

    fn names(apps: &[App], rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|row| match row {
                Row::App { index, .. } => apps[*index].name.clone(),
                Row::Folder { name, .. } => format!("[{name}]"),
                Row::Heading(text) => text.clone(),
                Row::Separator => "-".into(),
            })
            .collect()
    }

    #[test]
    fn best_matches_come_first() {
        let apps = apps();
        let rows = search(&apps, &Usage::default(), " CODE ");
        assert_eq!(
            names(&apps, &rows),
            ["Programs (3)", "Code", "Visual Code", "Barcode"]
        );
    }

    #[test]
    fn launches_break_ties() {
        let apps = vec![app("Files", "", ""), app("Firefox", "", "")];
        let usage = Usage::parse("3 firefox\n");
        let rows = search(&apps, &usage, "fi");
        assert_eq!(names(&apps, &rows), ["Programs (2)", "Firefox", "Files"]);
    }

    #[test]
    fn every_word_has_to_match() {
        let apps = apps();
        let usage = Usage::default();
        let rows = search(&apps, &usage, "browser fire");
        assert_eq!(names(&apps, &rows), ["Programs (1)", "Firefox"]);
        let rows = search(&apps, &usage, "browser code");
        assert_eq!(names(&apps, &rows), ["No items match your search."]);
    }

    #[test]
    fn home_lists_pinned_then_frequent() {
        let apps = apps();
        let pinned = ["firefox.desktop".to_owned(), "missing".to_owned()];
        let usage = Usage::parse("1 barcode\n5 code\n9 firefox\n");
        let rows = home(&apps, &pinned, &usage);
        assert_eq!(names(&apps, &rows), ["Firefox", "-", "Code", "Barcode"]);

        let rows = home(&apps, &pinned, &Usage::default());
        assert_eq!(names(&apps, &rows), ["Firefox"]);
    }

    #[test]
    fn folders_open_in_place() {
        let apps = apps();
        assert_eq!(
            names(&apps, &all(&apps, &[])),
            ["Barcode", "[Internet]", "[Programming]"]
        );
        assert_eq!(
            names(&apps, &all(&apps, &["Internet"])),
            ["Barcode", "[Internet]", "Firefox", "[Programming]"]
        );
    }

    #[test]
    fn usage_round_trips() {
        let text = "2 code\n10 org.example.App\n";
        assert_eq!(Usage::parse(text).format(), text);
        assert_eq!(Usage::parse("nonsense\nx y\n\n").format(), "");
    }
}

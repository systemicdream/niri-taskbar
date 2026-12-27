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

use super::{files::File, starts_word};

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
    lower_name: String,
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
            let name: String = info.display_name().into();
            let lower_name = name.to_lowercase();
            Some(App {
                id: strip_suffix(&info.id()?).to_owned(),
                name,
                lower_name,
                description: info.description().map(Into::into),
                icon: info.icon(),
                path: info.filename()?,
                folder: folder(&categories),
                keywords,
            })
        })
        .sorted_by(|a, b| a.lower_name.cmp(&b.lower_name))
        .collect()
}

/// Returns the IDs of the default browser and file manager.
fn default_pinned() -> Vec<String> {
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

/// A secondary action from a desktop entry's `[Desktop Action ...]` sections (a "jump list" item).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopAction {
    pub name: String,
    pub command: Vec<String>,
}

/// Loads the desktop actions (such as "New Private Window") defined by an application's `.desktop`
/// file.
pub fn actions(app: &App) -> Vec<DesktopAction> {
    let Some(info) = DesktopAppInfo::from_filename(&app.path) else {
        return Vec::new();
    };
    let ids = info.list_actions();
    if ids.is_empty() {
        return Vec::new();
    }

    let keyfile = glib::KeyFile::new();
    if let Err(e) = keyfile.load_from_file(&app.path, glib::KeyFileFlags::NONE) {
        tracing::debug!(%e, path = ?app.path, "cannot load desktop file for actions");
        return Vec::new();
    }

    ids.into_iter()
        .filter_map(|action_id| {
            let group = format!("Desktop Action {action_id}");
            let exec = keyfile.string(&group, "Exec").ok()?;
            let command = parse_desktop_exec(&exec, &app.name, &app.path)?;
            Some(DesktopAction {
                name: info.action_name(&action_id).into(),
                command,
            })
        })
        .collect()
}

/// Parses a FreeDesktop `Exec` line into argv, expanding or stripping field codes for a no-file
/// launch.
fn parse_desktop_exec(exec: &str, app_name: &str, desktop_path: &Path) -> Option<Vec<String>> {
    let raw = glib::shell_parse_argv(exec).ok()?;
    let mut args = Vec::with_capacity(raw.len());
    for arg in raw {
        let arg = arg.to_string_lossy();
        if matches!(
            arg.as_ref(),
            "%f" | "%F" | "%u" | "%U" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" | "%i"
        ) {
            continue;
        }

        let mut expanded = String::with_capacity(arg.len());
        let mut chars = arg.chars();
        let mut had_placeholder = false;
        while let Some(c) = chars.next() {
            if c == '%' {
                match chars.next() {
                    Some('%') => expanded.push('%'),
                    Some('c') => expanded.push_str(app_name),
                    Some('k') => expanded.push_str(&desktop_path.to_string_lossy()),
                    Some('f' | 'F' | 'u' | 'U' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm' | 'i') => {
                        had_placeholder = true;
                    }
                    Some(other) => {
                        expanded.push('%');
                        expanded.push(other);
                    }
                    None => expanded.push('%'),
                }
            } else {
                expanded.push(c);
            }
        }
        if !expanded.is_empty() || !had_placeholder {
            args.push(expanded);
        }
    }
    (!args.is_empty()).then_some(args)
}

fn strip_suffix(id: &str) -> &str {
    id.strip_suffix(".desktop").unwrap_or(id)
}

/// Resolves a Wayland `app_id` to its installed desktop entry ID (without `.desktop`), if any.
pub fn desktop_id_for_app(app_id: &str) -> Option<String> {
    let exact = format!("{app_id}.desktop");
    let lower = format!("{}.desktop", app_id.to_lowercase());
    [exact.as_str(), lower.as_str()]
        .into_iter()
        .unique()
        .find_map(DesktopAppInfo::new)
        .and_then(|info| info.id())
        .map(|id| strip_suffix(&id).to_owned())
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
    File(File),
    Heading(String),
    Separator,
}

/// Lists the pinned applications, followed by the ones that are launched the most.
pub fn home(apps: &[App], pins: &Pins, usage: &Usage) -> Vec<Row> {
    let pinned: Vec<usize> = pins
        .0
        .iter()
        .filter_map(|id| apps.iter().position(|app| app.id == *id))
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

/// Lists the applications that match every word in the query, with the best matches first. There
/// aren't any rows if nothing matches.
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
        return Vec::new();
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
    let name = &app.lower_name;
    if name.starts_with(query) {
        return Some(0);
    }

    let words = || query.split_whitespace();
    if words().all(|word| starts_word(name, word)) {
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
        state_path("launches")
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

/// The IDs of the applications that are pinned, in order.
///
/// These come from the configuration until they're changed from the menu, and from a file after that.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Pins(Vec<String>);

impl Pins {
    /// Loads the pins, which are shared by the menus on every output.
    pub fn load(configured: Option<&[String]>) -> Self {
        Self::read(&state_path("pinned"), configured).unwrap_or_else(|e| {
            tracing::warn!(%e, "cannot read pinned applications");
            Self::configured(configured)
        })
    }

    /// Pins an application, or unpins it if it already is, and saves the pins.
    pub fn toggle(configured: Option<&[String]>, id: &str) -> io::Result<()> {
        Self::toggle_in(&state_path("pinned"), configured, id)
    }

    /// Moves a pinned application (or pins an unpinned one) to just before `before_id` (or to the
    /// end if `None`), and saves the pins if they changed.
    pub fn pin_before(
        configured: Option<&[String]>,
        id: &str,
        before_id: Option<&str>,
    ) -> io::Result<bool> {
        Self::pin_before_in(&state_path("pinned"), configured, id, before_id)
    }

    fn toggle_in(path: &Path, configured: Option<&[String]>, id: &str) -> io::Result<()> {
        // If the file can't be read, this doesn't replace it.
        let mut pins = Self::read(path, configured)?;
        if pins.contains(id) {
            pins.0.retain(|pin| pin != id);
        } else {
            pins.0.push(id.to_owned());
        }
        pins.save(path)
    }

    fn pin_before_in(
        path: &Path,
        configured: Option<&[String]>,
        id: &str,
        before_id: Option<&str>,
    ) -> io::Result<bool> {
        let mut pins = Self::read(path, configured)?;
        if !pins.insert_or_move_before(id, before_id) {
            return Ok(false);
        }
        pins.save(path)?;
        Ok(true)
    }

    fn insert_or_move_before(&mut self, id: &str, before_id: Option<&str>) -> bool {
        let id = strip_suffix(id);
        if id.is_empty() {
            return false;
        }
        let before_id = before_id.map(strip_suffix);
        if before_id == Some(id) {
            return false;
        }

        let old_index = self.0.iter().position(|pin| pin == id);
        let moved = match old_index {
            Some(index) => self.0.remove(index),
            None => id.to_owned(),
        };
        let new_index = match before_id {
            Some(target) => self
                .0
                .iter()
                .position(|pin| pin == target)
                .unwrap_or(self.0.len()),
            None => self.0.len(),
        };
        self.0.insert(new_index, moved);
        old_index != Some(new_index)
    }

    fn save(&self, path: &Path) -> io::Result<()> {
        let text: String = self.0.iter().map(|id| format!("{id}\n")).collect();
        write(path, &text)
    }

    fn read(path: &Path, configured: Option<&[String]>) -> io::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Self::new(text.lines().map(str::trim))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::configured(configured)),
            Err(e) => Err(e),
        }
    }

    fn configured(configured: Option<&[String]>) -> Self {
        match configured {
            Some(ids) => Self::new(ids.iter().map(String::as_str)),
            None => Self::new(default_pinned().iter().map(String::as_str)),
        }
    }

    fn new<'a>(ids: impl Iterator<Item = &'a str>) -> Self {
        Self(
            ids.map(strip_suffix)
                .filter(|id| !id.is_empty())
                .unique()
                .map(str::to_owned)
                .collect(),
        )
    }

    pub fn contains(&self, id: &str) -> bool {
        self.0.iter().any(|pin| pin == id)
    }
}

/// Returns the path of a file for something to remember.
fn state_path(name: &str) -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| glib::home_dir().join(".local/state"))
        .join("niri-taskbar")
        .join(name)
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
            lower_name: name.to_lowercase(),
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
                Row::File(file) => file.path.clone(),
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
        assert!(rows.is_empty());
    }

    #[test]
    fn home_lists_pinned_then_frequent() {
        let apps = apps();
        let pinned = Pins::new(["firefox.desktop", "missing"].into_iter());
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
    fn pins_start_from_the_configuration() {
        let root = std::env::temp_dir().join(format!("niri-taskbar-pins-{}", std::process::id()));
        let path = root.join("pinned");
        let configured = ["a.desktop".to_owned(), "b".to_owned()];
        let configured = Some(&configured[..]);
        let pins = || Pins::read(&path, configured).unwrap().0;
        let toggle = |id| Pins::toggle_in(&path, configured, id).unwrap();

        assert_eq!(pins(), ["a", "b"]);
        toggle("c");
        assert_eq!(pins(), ["a", "b", "c"]);
        toggle("a");
        assert_eq!(pins(), ["b", "c"]);
        toggle("b");
        toggle("c");
        // Having unpinned everything isn't the same as never having changed anything.
        assert_eq!(pins(), [""; 0]);

        // A file that can't be read is left alone.
        std::fs::write(&path, [0xff]).unwrap();
        assert!(Pins::toggle_in(&path, configured, "a").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), [0xff]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn pins_can_be_reordered_preserving_missing_entries() {
        let root =
            std::env::temp_dir().join(format!("niri-taskbar-pin-order-{}", std::process::id()));
        let path = root.join("pinned");
        let configured = [
            "a".to_owned(),
            "missing".to_owned(),
            "b".to_owned(),
            "c".to_owned(),
        ];
        let configured = Some(&configured[..]);
        let pins = || Pins::read(&path, configured).unwrap().0;

        // Moving to the same relative spot does nothing and doesn't write the file.
        assert!(!Pins::pin_before_in(&path, configured, "b", Some("c")).unwrap());
        assert!(!path.exists());

        // Move "c" to the front (before "a").
        assert!(Pins::pin_before_in(&path, configured, "c", Some("a")).unwrap());
        assert_eq!(pins(), ["c", "a", "missing", "b"]);

        // Move "c" to the end (None).
        assert!(Pins::pin_before_in(&path, configured, "c", None).unwrap());
        assert_eq!(pins(), ["a", "missing", "b", "c"]);

        // Move "a" before "c".
        assert!(Pins::pin_before_in(&path, configured, "a", Some("c")).unwrap());
        assert_eq!(pins(), ["missing", "b", "a", "c"]);

        // Pinning a new app inserts it at the requested slot.
        assert!(Pins::pin_before_in(&path, configured, "new", Some("a")).unwrap());
        assert_eq!(pins(), ["missing", "b", "new", "a", "c"]);

        // Pinning a new app at the end appends it.
        assert!(Pins::pin_before_in(&path, configured, "last", None).unwrap());
        assert_eq!(pins(), ["missing", "b", "new", "a", "c", "last"]);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn usage_round_trips() {
        let text = "2 code\n10 org.example.App\n";
        assert_eq!(Usage::parse(text).format(), text);
        assert_eq!(Usage::parse("nonsense\nx y\n\n").format(), "");
    }

    #[test]
    fn desktop_exec_expands_and_strips_field_codes() {
        let path = Path::new("/usr/share/applications/firefox.desktop");
        assert_eq!(
            parse_desktop_exec("firefox --private-window %u", "Firefox", path).unwrap(),
            ["firefox", "--private-window"]
        );
        assert_eq!(
            parse_desktop_exec(
                "env FOO=1 \"/opt/My App/bin\" --name=%c --desktop=%k --pct=100%% %F",
                "My App",
                path
            )
            .unwrap(),
            [
                "env",
                "FOO=1",
                "/opt/My App/bin",
                "--name=My App",
                "--desktop=/usr/share/applications/firefox.desktop",
                "--pct=100%"
            ]
        );
        assert_eq!(parse_desktop_exec("%U", "Empty", path), None);
    }
}

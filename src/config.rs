use std::collections::HashMap;

use itertools::Itertools;
use regex::Regex;
use serde::{Deserialize, Deserializer};

/// The taskbar configuration.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Config {
    apps: HashMap<String, Vec<AppConfig>>,
    middle_click_close: bool,
    #[serde(deserialize_with = "deserialise_notifications")]
    notifications: Notifications,
    previews: Previews,
    scroll_to_switch: bool,
    show_all_outputs: bool,
    start_menu: StartMenu,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            apps: Default::default(),
            middle_click_close: true,
            notifications: Default::default(),
            previews: Default::default(),
            scroll_to_switch: true,
            show_all_outputs: false,
            start_menu: Default::default(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct Notifications {
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    map_app_ids: HashMap<String, String>,
    #[serde(default = "default_true")]
    use_desktop_entry: bool,
    #[serde(default)]
    use_fuzzy_matching: bool,
}

impl Default for Notifications {
    fn default() -> Self {
        Self {
            enabled: true,
            map_app_ids: Default::default(),
            use_desktop_entry: true,
            use_fuzzy_matching: Default::default(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct Previews {
    #[serde(default = "default_true")]
    enabled: bool,
}

impl Default for Previews {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// The start menu, which is off unless it's asked for.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct StartMenu {
    pub enabled: bool,
    /// Whether to show a start button. Without one, the menu can only be opened by a signal.
    pub button: bool,
    /// The start button's icon: either a name from the icon theme, or an absolute path.
    pub icon: String,
    pub icon_size: i32,
    /// Toggles the menu when Waybar gets `SIGRTMIN` plus this number.
    pub signal: Option<i32>,
    /// The desktop entries to pin, or `None` for the default browser and file manager.
    pub pinned: Option<Vec<String>>,
    /// Extra links for the right hand side.
    pub links: Vec<Link>,
    pub power: Power,
    pub files: Files,
}

impl Default for StartMenu {
    fn default() -> Self {
        Self {
            enabled: false,
            button: true,
            icon: "start-here".into(),
            icon_size: 24,
            signal: None,
            pinned: None,
            links: Vec::new(),
            power: Power::default(),
            files: Files::default(),
        }
    }
}

/// Searching for files in the start menu.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Files {
    pub enabled: bool,
    /// Where to look, where `~` is the home directory.
    pub directories: Vec<String>,
    /// What to leave out: either names, or paths if they have a slash.
    pub exclude: Vec<String>,
    pub max_results: usize,
    /// Whether to show what's in files instead of an icon, where possible.
    pub thumbnails: bool,
}

impl Default for Files {
    fn default() -> Self {
        Self {
            enabled: true,
            directories: vec!["~".into()],
            exclude: Vec::new(),
            max_results: 10,
            thumbnails: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Link {
    pub name: String,
    /// A shell command.
    pub command: String,
    #[serde(default)]
    pub icon: Option<String>,
}

/// The shell commands behind the shut down button and its menu.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Power {
    pub shut_down: String,
    pub log_off: String,
    pub lock: String,
    pub restart: String,
    pub sleep: String,
}

impl Default for Power {
    fn default() -> Self {
        Self {
            shut_down: "systemctl poweroff".into(),
            log_off: "niri msg action quit --skip-confirmation".into(),
            lock: "loginctl lock-session".into(),
            restart: "systemctl reboot".into(),
            sleep: "systemctl suspend".into(),
        }
    }
}

fn default_true() -> bool {
    true
}

impl Config {
    /// Returns all possible CSS classes that a particular application might have set.
    pub fn app_classes(&self, app_id: &str) -> Vec<&str> {
        self.apps
            .get(app_id)
            .map(|configs| {
                configs
                    .iter()
                    .map(|config| config.class.as_str())
                    .collect_vec()
            })
            .unwrap_or_default()
    }

    /// Returns the actual CSS classes that should be set for the given application and title.
    pub fn app_matches<'a>(
        &'a self,
        app_id: &str,
        title: &'a str,
    ) -> Box<dyn Iterator<Item = &'a str> + 'a> {
        match self.apps.get(app_id) {
            Some(configs) => Box::new(
                configs
                    .iter()
                    .filter(|config| config.re.is_match(title))
                    .map(|config| config.class.as_str()),
            ),
            None => Box::new(std::iter::empty()),
        }
    }

    /// Returns true if notification support is enabled.
    pub fn notifications_enabled(&self) -> bool {
        self.notifications.enabled
    }

    /// Returns any mapping that might exist for this app ID.
    pub fn notifications_app_map(&self, app_id: &str) -> Option<&'_ str> {
        self.notifications
            .map_app_ids
            .get(app_id)
            .map(String::as_str)
    }

    /// Returns true if notification support should use the desktop entry as a
    /// fallback.
    pub fn notifications_use_desktop_entry(&self) -> bool {
        self.notifications.use_desktop_entry
    }

    pub fn notifications_use_fuzzy_matching(&self) -> bool {
        self.notifications.use_fuzzy_matching
    }

    /// Returns true if middle-clicking a taskbar button should close its window.
    pub fn middle_click_close(&self) -> bool {
        self.middle_click_close
    }

    /// Returns true if hovering over a button should show a picture of its window.
    pub fn previews_enabled(&self) -> bool {
        self.previews.enabled
    }

    /// Returns true if scrolling over the taskbar should cycle focus between windows.
    pub fn scroll_to_switch(&self) -> bool {
        self.scroll_to_switch
    }

    pub fn show_all_outputs(&self) -> bool {
        self.show_all_outputs
    }

    pub fn start_menu(&self) -> &StartMenu {
        &self.start_menu
    }
}

#[derive(Deserialize, Debug)]
struct AppConfig {
    #[serde(rename = "match", deserialize_with = "deserialise_regex")]
    re: Regex,
    class: String,
}

fn deserialise_regex<'de, D>(de: D) -> Result<Regex, D::Error>
where
    D: Deserializer<'de>,
{
    Regex::new(&String::deserialize(de)?).map_err(serde::de::Error::custom)
}

fn deserialise_notifications<'de, D>(de: D) -> Result<Notifications, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NotificationsConfig {
        Enabled(bool),
        Full(Notifications),
    }

    match NotificationsConfig::deserialize(de)? {
        NotificationsConfig::Enabled(enabled) => Ok(Notifications {
            enabled,
            ..Notifications::default()
        }),
        NotificationsConfig::Full(notifications) => Ok(notifications),
    }
}

#[cfg(test)]
mod tests {
    use serde::de::IntoDeserializer;
    use serde::de::value::{BoolDeserializer, Error as ValueError, MapDeserializer};

    use super::*;

    #[test]
    fn notifications_accepts_bool_or_object() {
        let disabled =
            deserialise_notifications(BoolDeserializer::<ValueError>::new(false)).unwrap();
        assert!(!disabled.enabled);
        assert!(disabled.use_desktop_entry);

        let enabled =
            deserialise_notifications(BoolDeserializer::<ValueError>::new(true)).unwrap();
        assert!(enabled.enabled);

        let map = MapDeserializer::<_, ValueError>::new(
            [("enabled", false), ("use_fuzzy_matching", true)].into_iter(),
        );
        let full = deserialise_notifications(map.into_deserializer()).unwrap();
        assert!(!full.enabled);
        assert!(full.use_fuzzy_matching);
        assert!(full.use_desktop_entry);
    }
}

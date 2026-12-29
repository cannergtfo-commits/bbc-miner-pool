//! Visual theme preference. Stored apart from mining settings.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// Available color themes. Gold is the default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// Blazar gold.
    #[default]
    Gold,
    /// Original purple and blue.
    Classic,
}

impl Theme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gold => "gold",
            Self::Classic => "classic",
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThemeFile {
    pub theme: Theme,
}

/// Missing or unreadable preferences fall back to the default theme.
pub fn load(dir: &Path) -> Theme {
    std::fs::read_to_string(dir.join("theme.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<ThemeFile>(&raw).ok())
        .map(|f| f.theme)
        .unwrap_or_default()
}

pub fn save(dir: &Path, theme: Theme) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let raw = serde_json::to_string(&ThemeFile { theme }).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("theme.json"), raw).map_err(|e| e.to_string())
}

/// Point the initial page at the saved theme so it does not flash the other one.
pub fn render_index(html: &str, theme: Theme) -> String {
    match theme {
        Theme::Gold => html.to_string(),
        Theme::Classic => html
            .replace(
                "<html lang=\"en\" data-theme=\"gold\">",
                "<html lang=\"en\" data-theme=\"classic\">",
            )
            .replace(
                "<link id=\"favicon\" rel=\"icon\" href=\"/favicon.svg\"",
                "<link id=\"favicon\" rel=\"icon\" href=\"/favicon-classic.svg\"",
            )
            .replace(
                "<img id=\"brandicon\" src=\"/favicon.svg\"",
                "<img id=\"brandicon\" src=\"/favicon-classic.svg\"",
            )
            .replace(
                "data-theme-choice=\"gold\" aria-pressed=\"true\"",
                "data-theme-choice=\"gold\" aria-pressed=\"false\"",
            )
            .replace(
                "data-theme-choice=\"classic\" aria-pressed=\"false\"",
                "data-theme-choice=\"classic\" aria-pressed=\"true\"",
            ),
    }
}

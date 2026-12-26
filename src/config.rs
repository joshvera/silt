//! The configuration file, parsed into the areas and rules the rest of the program trusts.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

pub const DEFAULT: &str = include_str!("default.toml");

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeName {
    #[default]
    Dark,
    Light,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub theme: ThemeName,
    /// A shell command that says whether anyone is looking at the live view.
    pub looked_at_command: Option<String>,
    #[serde(default)]
    pub clean: CleanRules,
    #[serde(rename = "area")]
    pub areas: Vec<Area>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CleanRules {
    pub idle_hours: f64,
    pub min_mib: u64,
    pub protect_mentions_in: Vec<PathBuf>,
}

impl Default for CleanRules {
    fn default() -> Self {
        Self { idle_hours: 6.0, min_mib: 100, protect_mentions_in: Vec::new() }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Area {
    pub name: String,
    pub include: Vec<PathBuf>,
    #[serde(default)]
    pub exclude: Vec<PathBuf>,
    #[serde(default)]
    pub scratch: bool,
    #[serde(default)]
    pub clean: bool,
    #[serde(default)]
    pub split_groups: bool,
}

/// Where this program keeps its files, following the XDG variables when they are set.
#[derive(Debug, Clone)]
pub struct Places {
    pub home: PathBuf,
    pub config: PathBuf,
    pub cache: PathBuf,
}

impl Places {
    pub fn from_env() -> Result<Self> {
        let home = std::env::home_dir().filter(|h| h.is_absolute()).context("cannot find the home folder")?;
        let home = home.canonicalize().context("cannot read the home folder")?;
        let base = |variable: &str, fallback: &str| {
            std::env::var_os(variable).map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(fallback))
        };
        Ok(Self {
            config: base("XDG_CONFIG_HOME", ".config").join("silt/config.toml"),
            cache: base("XDG_CACHE_HOME", ".cache").join("silt"),
            home,
        })
    }
}

impl Config {
    pub fn load(places: &Places) -> Result<Self> {
        let text = match std::fs::read_to_string(&places.config) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => DEFAULT.to_owned(),
            Err(error) => return Err(error).with_context(|| format!("cannot read {}", places.config.display())),
        };
        Self::parse(&text, &places.home).with_context(|| format!("in {}", places.config.display()))
    }

    pub fn parse(text: &str, home: &Path) -> Result<Self> {
        let mut config: Self = toml::from_str(text)?;
        if config.clean.idle_hours.is_nan() || config.clean.idle_hours < 1.0 {
            bail!("clean.idle_hours must be at least 1");
        }
        if config.looked_at_command.as_ref().is_some_and(|c| c.trim().is_empty()) {
            bail!("looked_at_command is empty: remove it, or give it a command");
        }
        let areas = config.areas.iter_mut().flat_map(|a| a.include.iter_mut().chain(a.exclude.iter_mut()));
        for path in areas.chain(config.clean.protect_mentions_in.iter_mut()) {
            if let Ok(rest) = path.strip_prefix("~") {
                *path = home.join(rest);
            }
            if !path.is_absolute() {
                bail!("{} must start with / or ~/", path.display());
            }
        }
        for (index, area) in config.areas.iter().enumerate() {
            if config.areas.iter().skip(index + 1).any(|other| other.name == area.name) {
                bail!("two areas are named {:?}", area.name);
            }
        }
        Ok(config)
    }

    pub fn area(&self, name: &str) -> Option<&Area> {
        self.areas.iter().find(|a| a.name == name)
    }

    pub fn is_scratch(&self, name: &str) -> bool {
        self.area(name).is_some_and(|a| a.scratch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_file_is_valid_and_expands_home() {
        let config = Config::parse(DEFAULT, Path::new("/home/someone")).unwrap();
        assert!(config.area("Home").unwrap().include.contains(&PathBuf::from("/home/someone/*")));
        assert!(config.area("Temp").unwrap().clean);
        assert!(!config.area("Caches").unwrap().clean);
    }

    #[test]
    fn mistakes_are_refused() {
        let area = |extra: &str| format!("[[area]]\nname = \"A\"\ninclude = [\"/a/*\"]\n{extra}");
        for bad in [
            area("claen = true"),
            area("exclude = [\"relative\"]"),
            format!("{}\n{}", area(""), area("")),
            format!("[clean]\nidle_hours = 0\n{}", area("")),
            format!("looked_at_command = \" \"\n{}", area("")),
        ] {
            assert!(Config::parse(&bad, Path::new("/h")).is_err(), "accepted: {bad}");
        }
    }
}

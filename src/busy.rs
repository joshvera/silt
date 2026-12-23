//! What running programs and job records are using, so it is left alone.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

/// Folders some process is running in, with every parent, so a lookup is one set check.
pub fn working_folders() -> Result<HashSet<PathBuf>> {
    let mut found = HashSet::new();
    for path in lsof(&["-d", "cwd"])? {
        for folder in path.ancestors() {
            if !found.insert(folder.to_owned()) {
                break;
            }
        }
    }
    Ok(found)
}

/// The language setting decides how names with accents are printed.
const UTF8: &str = if cfg!(target_vendor = "apple") { "en_US.UTF-8" } else { "C.UTF-8" };

/// Every open file and every command line, taken at one moment.
pub struct Busy {
    open: Vec<PathBuf>,
    commands: String,
}

impl Busy {
    /// Fails when either list may be incomplete, because then nothing can be called idle.
    pub fn now() -> Result<Self> {
        let output =
            Command::new("ps").env("LC_ALL", UTF8).args(["-axww", "-o", "command="]).output().context("cannot run ps")?;
        let commands = String::from_utf8_lossy(&output.stdout).into_owned();
        if !output.status.success() || commands.trim().is_empty() {
            bail!("could not list running programs");
        }
        Ok(Self { open: lsof(&[])?, commands })
    }

    pub fn uses(&self, folder: &Path) -> bool {
        self.open.iter().any(|p| p.starts_with(folder)) || mentions(&self.commands, folder)
    }
}

/// lsof and ps rewrite unusual characters, so a folder with such a path could be in use without showing it.
pub fn can_check(folder: &Path) -> bool {
    folder.to_str().is_some_and(|p| p.bytes().all(|b| (b' '..=b'~').contains(&b) && b != b'\\'))
}

fn lsof(extra: &[&str]) -> Result<Vec<PathBuf>> {
    let mut command = Command::new("lsof");
    let output =
        command.env("LC_ALL", UTF8).args(["-w", "-n", "-P"]).args(extra).arg("-Fpn").output().context("cannot run lsof")?;
    // It exits with an error when it could not read even one process, but a signal means it was cut short.
    if output.status.code().is_none() {
        bail!("lsof was stopped before it finished");
    }
    open_files(&String::from_utf8_lossy(&output.stdout), std::process::id())
}

/// Reads lsof's output, which must at least mention this program.
fn open_files(listing: &str, me: u32) -> Result<Vec<PathBuf>> {
    if !listing.lines().any(|l| l.strip_prefix('p').is_some_and(|p| p.parse() == Ok(me))) {
        bail!("lsof did not list every process");
    }
    Ok(listing.lines().filter_map(|l| l.strip_prefix('n')).filter(|p| p.starts_with('/')).map(PathBuf::from).collect())
}

/// Job records whose mentions protect a folder.
pub struct Records(Vec<String>);

impl Records {
    /// Fails when a record cannot be read, so that nothing it protects is missed.
    pub fn load(files: &[PathBuf]) -> Result<Self> {
        let read = |p: &PathBuf| {
            let bytes =
                std::fs::read(p).with_context(|| format!("cannot read {}, listed in protect_mentions_in", p.display()))?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        };
        files.iter().map(read).collect::<Result<_>>().map(Self)
    }

    pub fn protect(&self, folder: &Path) -> bool {
        self.0.iter().any(|text| mentions(text, folder))
    }
}

/// True when `text` contains the folder's path, or a path inside it. Also finds the shorter spellings
/// `/tmp/...` for `/private/tmp/...` and `~/...` for the home folder.
fn mentions(text: &str, folder: &Path) -> bool {
    let Some(path) = folder.to_str() else { return true };
    if contains_path(text, path.strip_prefix("/private").unwrap_or(path)) {
        return true;
    }
    let home = std::env::home_dir();
    let short = home.and_then(|h| folder.strip_prefix(h).ok().map(|rest| Path::new("~").join(rest)));
    short.as_deref().and_then(Path::to_str).is_some_and(|p| contains_path(text, p))
}

fn contains_path(text: &str, path: &str) -> bool {
    text.match_indices(path).any(|(at, _)| {
        let mut after = text[at + path.len()..].chars();
        match after.next() {
            // The end of a sentence, or the start of a longer name such as `run.log`?
            Some('.') => !after.next().is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.')),
            Some(c) => !(c.is_alphanumeric() || matches!(c, '_' | '-')),
            None => true,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_only_names_a_folder_is_using_it() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path().canonicalize().unwrap();
        assert!(!Busy::now().unwrap().uses(&folder));
        let mut child = Command::new("sh").args(["-c", "sleep 60; :"]).arg(folder.join("out")).spawn().unwrap();
        let used = Busy::now().unwrap().uses(&folder);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(used);
    }

    #[test]
    fn a_mention_is_the_folder_or_something_inside_it() {
        let folder = Path::new("/private/tmp/run.a1");
        for text in [
            "/private/tmp/run.a1",
            "see /tmp/run.a1.",
            "(/tmp/run.a1/out/log)",
            "X=/private/tmp/run.a1:/bin",
            "a\t/tmp/run.a1\tb",
        ] {
            assert!(mentions(text, folder), "missed in {text:?}");
        }
        for text in ["", "/tmp/run.a10", "/tmp/run.a1.log", "/tmp/run.a1-old", "/tmp/run", "run.a1"] {
            assert!(!mentions(text, folder), "wrongly found in {text:?}");
        }
        let home = std::env::home_dir().unwrap();
        assert!(mentions("~/some dir/x", &home.join("some dir")));
    }

    #[test]
    fn an_incomplete_listing_is_refused() {
        assert_eq!(open_files("p7\nfcwd\nn/a b\nnpipe\np9\nn/c\n", 9).unwrap(), [PathBuf::from("/a b"), "/c".into()]);
        assert!(open_files("p7\nn/a\n", 9).is_err());
        assert!(open_files("", 9).is_err());
    }

    #[test]
    fn only_paths_that_print_unchanged_can_be_checked() {
        assert!(can_check(Path::new("/tmp/a b/c-1_~")));
        for path in ["/tmp/caf\u{e9}", "/tmp/a\tb", "/tmp/a\\b"] {
            assert!(!can_check(Path::new(path)), "{path:?}");
        }
    }

    #[test]
    fn a_missing_record_stops_the_run() {
        assert!(Records::load(&["/nonexistent/record".into()]).is_err());
    }
}

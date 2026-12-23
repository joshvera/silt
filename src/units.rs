//! Turns the configured areas into the list of folders to measure.
//!
//! Every path here is a real path, without links, because that is how the system reports files in use.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use crate::config::{Area, Config};

/// Files that mark a folder as one project rather than a group of them.
const PROJECT_FILES: [&str; 12] = [
    ".git",
    "Cargo.toml",
    "package.json",
    "Package.swift",
    "lakefile.lean",
    "lakefile.toml",
    "pyproject.toml",
    "go.mod",
    "CMakeLists.txt",
    "Makefile",
    "justfile",
    "build.gradle",
];

/// One folder measured as a whole and shown as one tile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub area: String,
    pub name: String,
    pub path: PathBuf,
    /// Build output may be removed: every area that matches this path allows it.
    pub clean: bool,
}

#[derive(Debug, Default)]
pub struct Units {
    pub list: Vec<Unit>,
    /// Existing paths each area excludes, including ones inside its folders.
    excluded: HashMap<String, HashSet<PathBuf>>,
    /// Paths some area matches without allowing it to be cleaned.
    kept: HashSet<PathBuf>,
}

impl Units {
    /// Finds every folder, most specific match first when areas overlap. No path appears twice.
    pub fn find(config: &Config) -> Self {
        let mut patterns: Vec<(&Area, &PathBuf)> =
            config.areas.iter().flat_map(|a| a.include.iter().map(move |p| (a, p))).collect();
        // On a tie, an area that forbids cleaning comes first.
        patterns.sort_by_key(|(a, p)| (Reverse(p.components().count()), a.clean));
        let excluded: HashMap<String, HashSet<PathBuf>> =
            config.areas.iter().map(|a| (a.name.clone(), a.exclude.iter().flat_map(|p| protects(p)).collect())).collect();
        let mut found = Vec::new();
        for (area, pattern) in patterns {
            let excluded = &excluded[&area.name];
            for path in expand(pattern, wildcard) {
                if area.split_groups && is_group(&path) {
                    found.extend(children(&path).into_iter().filter_map(|p| unit(area, excluded, p, true)));
                } else {
                    // The area's first pattern is its main one. Folders from the others say where they are.
                    let main =
                        area.include.first() == Some(pattern) || !pattern.components().any(|c| has_wildcard(c.as_os_str()));
                    found.extend(unit(area, excluded, path, !main));
                }
            }
        }
        let mut kept: HashSet<PathBuf> = found.iter().filter(|u| !u.clean).map(|u| u.path.clone()).collect();
        for area in config.areas.iter().filter(|a| !a.clean) {
            let excluded = &excluded[&area.name];
            kept.extend(area.include.iter().flat_map(|p| protects(p)).filter(|p| !excluded.contains(p)));
        }
        let mut seen = HashSet::new();
        found.retain(|u| seen.insert(u.path.clone()));
        found.iter_mut().for_each(|u| u.clean = !kept.contains(&u.path));
        // Scratch first: it is what fills up, so the map should show it first.
        found.sort_by_key(|u| !config.is_scratch(&u.area));
        Self { list: found, excluded, kept }
    }

    /// True when `path`, inside a folder of `area`, is protected or holds something measured on its own or excluded.
    pub fn is_protected(&self, area: &str, folder: &Path, path: &Path) -> bool {
        let excluded = self.excluded.get(area).into_iter().flatten();
        self.list.iter().any(|u| u.path != path && u.path.starts_with(path))
            // A protective area inside this folder covers all it holds. One around the folder is the less specific match.
            || self.kept.iter().any(|k| k.starts_with(path) || (k.starts_with(folder) && path.starts_with(k)))
            || excluded.into_iter().any(|e| e.starts_with(path) || path.starts_with(e))
    }

    #[cfg(test)]
    pub fn of(list: Vec<Unit>) -> Self {
        Self { list, ..Self::default() }
    }
}

/// `prefixed` puts the parent's name in front, for folders whose own name does not say enough.
fn unit(area: &Area, excluded: &HashSet<PathBuf>, path: PathBuf, prefixed: bool) -> Option<Unit> {
    // Links are not followed, and a path that is not UTF-8 could not be saved.
    if path.is_symlink() || path.to_str().is_none() || excluded.contains(&path) {
        return None;
    }
    let last = path.file_name()?.to_str()?;
    let name = match path.parent().and_then(Path::file_name).and_then(OsStr::to_str) {
        Some(parent) if prefixed => format!("{parent}/{last}"),
        _ => last.to_owned(),
    };
    Some(Unit { area: area.name.clone(), name, path, clean: area.clean })
}

/// A folder that only holds checkouts. Splitting a project would separate its build output from the source
/// that shows whether it is in use.
fn is_group(path: &Path) -> bool {
    !path.is_symlink()
        && !PROJECT_FILES.iter().any(|name| path.join(name).symlink_metadata().is_ok())
        && children(path).iter().any(|c| c.join(".git").symlink_metadata().is_ok())
}

fn children(folder: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.path()).collect();
    found.sort();
    found
}

/// Existing paths a pattern matches, with every link before the last name resolved.
fn expand(pattern: &Path, matches: fn(&OsStr, &OsStr) -> bool) -> Vec<PathBuf> {
    let mut found = vec![PathBuf::new()];
    for part in pattern.components() {
        found = match part {
            Component::Normal(name) if has_wildcard(name) => {
                found.iter().flat_map(|base| children(base)).filter(|p| p.file_name().is_some_and(|n| matches(name, n))).collect()
            }
            _ => found.into_iter().map(|base| base.join(part)).collect(),
        };
    }
    found.iter().filter_map(|p| real(p)).collect()
}

/// The path as the system spells it: links resolved and letter case corrected, except that a final link stays.
fn real(path: &Path) -> Option<PathBuf> {
    if path.is_symlink() { Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?)) } else { path.canonicalize().ok() }
}

/// What a pattern protects: every path it matches in any letter case and, for a link, also what it points to.
fn protects(pattern: &Path) -> impl Iterator<Item = PathBuf> {
    expand(pattern, |p, n| wildcard(&p.to_ascii_lowercase(), &n.to_ascii_lowercase())).into_iter().flat_map(|path| {
        let target = path.canonicalize().ok().filter(|t| *t != path);
        std::iter::once(path).chain(target)
    })
}

fn has_wildcard(name: &OsStr) -> bool {
    name.as_encoded_bytes().contains(&b'*')
}

fn wildcard(pattern: &OsStr, name: &OsStr) -> bool {
    fn go(pattern: &[u8], name: &[u8]) -> bool {
        match pattern.split_first() {
            None => name.is_empty(),
            Some((b'*', rest)) => (0..=name.len()).any(|skip| go(rest, &name[skip..])),
            Some((byte, rest)) => name.split_first().is_some_and(|(n, more)| n == byte && go(rest, more)),
        }
    }
    go(pattern.as_encoded_bytes(), name.as_encoded_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Tree;

    fn find(tree: &Tree, text: &str) -> Units {
        Units::find(&Config::parse(text, &tree.path("")).unwrap())
    }

    fn names(units: &Units) -> Vec<(&str, &str, bool)> {
        units.list.iter().map(|u| (u.area.as_str(), u.name.as_str(), u.clean)).collect()
    }

    #[test]
    fn overlapping_areas_split_groups_and_exclusions() {
        let tree = Tree::new();
        for path in ["work/repo/.git", "work/repo/src", "work/group/a/.git", "work/group/b", "other/x", "private"] {
            std::fs::create_dir_all(tree.path(path)).unwrap();
        }
        tree.write("work/plain/Cargo.toml", "");
        tree.write("work/plain/vendored/.git/HEAD", "");
        tree.write("work/loose/target/x", "");
        std::os::unix::fs::symlink(tree.path("other"), tree.path("link")).unwrap();
        let text = "[[area]]\nname = \"All\"\ninclude = [\"~/*\", \"~/other/*\"]\nexclude = [\"~/priv*\"]\n\
                    [[area]]\nname = \"Work\"\ninclude = [\"~/work/*\"]\nscratch = true\nclean = true\nsplit_groups = true\n";
        assert_eq!(
            names(&find(&tree, text)),
            [
                ("Work", "group/a", true),
                ("Work", "group/b", true),
                ("Work", "loose", true),
                ("Work", "plain", true),
                ("Work", "repo", true),
                ("All", "other/x", false),
                ("All", "other", false),
                ("All", "work", false),
            ]
        );
    }

    #[test]
    fn links_do_not_hide_an_exclusion_or_a_protective_area() {
        let tree = Tree::new();
        for path in ["real/keep", "real/out", "real/tie", "real/free/sub/deep"] {
            std::fs::create_dir_all(tree.path(path)).unwrap();
        }
        std::os::unix::fs::symlink(tree.path("real"), tree.path("link")).unwrap();
        let text = "[[area]]\nname = \"T\"\ninclude = [\"~/link/*\"]\nexclude = [\"~/link/out\", \"~/link/free/sub\"]\nclean = true\n\
                    [[area]]\nname = \"Literal\"\ninclude = [\"~/link/keep\"]\n[[area]]\nname = \"Tie\"\ninclude = [\"~/real/ti*\"]\n";
        let units = find(&tree, text);
        assert_eq!(names(&units), [("Literal", "keep", false), ("Tie", "tie", false), ("T", "free", true)]);
        assert!(units.list.iter().all(|u| u.path.starts_with(tree.path("real"))));
        for held in ["real/free", "real/free/sub", "real/free/sub/deep"] {
            assert!(units.is_protected("T", &tree.path("real/free"), &tree.path(held)), "{held}");
        }
        assert!(!units.is_protected("T", &tree.path("real/free"), &tree.path("real/free/target")));
    }

    #[test]
    fn a_link_protects_what_it_points_to() {
        let tree = Tree::new();
        for path in ["work/excluded", "work/other", "work/free/target/inner"] {
            std::fs::create_dir_all(tree.path(path)).unwrap();
        }
        for (link, target) in [("current", "work/excluded"), ("keep", "work/other"), ("deep", "work/free/target/inner")] {
            std::os::unix::fs::symlink(tree.path(target), tree.path(link)).unwrap();
        }
        let text = "[[area]]\nname = \"T\"\ninclude = [\"~/work/*\"]\nexclude = [\"~/current\"]\nclean = true\n\
                    [[area]]\nname = \"Keep\"\ninclude = [\"~/keep\", \"~/deep\"]\n";
        let units = find(&tree, text);
        assert_eq!(names(&units), [("T", "free", true), ("T", "other", false)]);
        assert!(units.is_protected("T", &tree.path("work/free"), &tree.path("work/free/target")));
    }

    #[test]
    fn letter_case_in_the_configuration_does_not_matter() {
        let tree = Tree::new();
        for path in ["work/proj", "work/out", "work/other"] {
            std::fs::create_dir_all(tree.path(path)).unwrap();
        }
        if !tree.path("WORK").exists() {
            return; // This volume tells upper and lower case apart, so the other spelling names nothing.
        }
        let text = "[[area]]\nname = \"T\"\ninclude = [\"~/work/PROJ\", \"~/work/*\"]\nexclude = [\"~/work/OUT\"]\nclean = true\n\
                    [[area]]\nname = \"Keep\"\ninclude = [\"~/work/OTHER\"]\n";
        assert_eq!(names(&find(&tree, text)), [("Keep", "other", false), ("T", "proj", true)]);
    }

    #[test]
    fn a_pattern_that_protects_ignores_letter_case() {
        let tree = Tree::new();
        for path in ["work/Keep-me", "work/Other-one", "work/free"] {
            std::fs::create_dir_all(tree.path(path)).unwrap();
        }
        let text = "[[area]]\nname = \"T\"\ninclude = [\"~/work/*\"]\nexclude = [\"~/work/keep*\"]\nclean = true\n\
                    [[area]]\nname = \"Keep\"\ninclude = [\"~/work/other*\"]\n";
        assert_eq!(names(&find(&tree, text)), [("T", "Other-one", false), ("T", "free", true)]);
    }

    #[test]
    fn wildcards_stay_within_a_name() {
        let yes = |p: &str, n: &str| wildcard(OsStr::new(p), OsStr::new(n));
        assert!(yes("*", ".hidden") && yes("a*c", "abbc") && yes("a*", "a"));
        assert!(!yes("a*c", "abcd") && !yes("", "x"));
    }
}

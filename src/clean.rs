//! Removes build output from folders nobody is using. Source, commits, logs and results stay.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::busy::{Busy, Records, can_check};
use crate::config::Config;
use crate::scan::{self, Build, Folder, REMOVING};
use crate::state::{GIB, Scan};
use crate::text::{self, amount, span};
use crate::units::{Unit, Units};

/// How long a listing of open files may be relied on.
const FRESH: Duration = Duration::from_secs(60);

pub struct Rules<'a> {
    pub config: &'a Config,
    pub units: &'a Units,
    pub device: u64,
    pub idle_hours: f64,
    pub minimum: u64,
}

/// What may be removed, and how many bytes of build output are left alone for each reason.
#[derive(Default)]
pub struct Plan {
    /// Largest first, each with only the build folders that may go.
    pub folders: Vec<Folder>,
    pub in_use: u64,
    pub protected: u64,
    pub tracked: u64,
    pub unsure: u64,
}

impl Plan {
    pub fn size(&self) -> u64 {
        self.folders.iter().map(Folder::build_size).sum()
    }
}

enum Verdict {
    Free,
    Written,
    InUse,
    Protected,
    Unsure,
}

impl Rules<'_> {
    fn idle(&self, folder: &Folder, now: f64) -> bool {
        folder.newest <= now - self.idle_hours * 3600.0
    }

    fn judge(&self, folder: &Folder, busy: &Busy, records: &Records, now: f64) -> Verdict {
        if folder.unread || !can_check(&folder.path) {
            Verdict::Unsure
        } else if busy.uses(&folder.path) {
            Verdict::InUse
        } else if records.protect(&folder.path) {
            Verdict::Protected
        } else if !self.idle(folder, now) {
            Verdict::Written
        } else {
            Verdict::Free
        }
    }

    /// Finds what may be removed. The saved scan only narrows the search: every folder is measured again.
    pub fn plan(&self, scan: &Scan, now: f64) -> Result<Plan> {
        let records = Records::load(&self.config.clean.protect_mentions_in)?;
        let known: HashMap<&Path, &Folder> = scan.folders.iter().map(|f| (f.path.as_path(), f)).collect();
        let minimum = self.minimum.max(1);
        let worth = |f: &&Folder| f.build_size() >= minimum && self.idle(f, now);
        let likely = self.units.list.iter().filter(|u| u.clean && known.get(u.path.as_path()).is_some_and(worth));
        let likely: Vec<Unit> = likely.cloned().collect();
        let mut fresh = scan::measure_now(&likely, &self.units.list, self.device);
        let busy = Busy::now()?;
        let mut plan = Plan::default();
        for unit in &likely {
            let Some(mut folder) = fresh.remove(&unit.path) else { continue };
            let size = folder.build_size();
            match self.judge(&folder, &busy, &records, now) {
                Verdict::Written => {}
                Verdict::InUse => plan.in_use += size,
                Verdict::Protected => plan.protected += size,
                Verdict::Unsure => plan.unsure += size,
                Verdict::Free => {
                    folder.builds.retain(|b| self.removable(&folder.area, &folder.path, b));
                    plan.tracked += size - folder.build_size();
                    if folder.build_size() >= minimum {
                        plan.folders.push(folder);
                    }
                }
            }
        }
        plan.folders.sort_by_key(|f| std::cmp::Reverse(f.build_size()));
        Ok(plan)
    }

    fn removable(&self, area: &str, folder: &Path, build: &Build) -> bool {
        !build.mixed && !self.units.is_protected(area, folder, &build.path) && !tracked(&build.path)
    }

    /// Removes what the plan lists, after checking each folder again. Returns how many could not be fully removed.
    ///
    /// Works in rounds: list open files once, then check folders and move their build output aside while that
    /// listing is recent, and only then do the slow deleting.
    pub fn remove(&self, plan: &Plan, clock: impl Fn() -> f64, out: &mut impl Write) -> Result<usize> {
        let mut failed = 0;
        let mut waiting = plan.folders.iter().peekable();
        while waiting.peek().is_some() {
            let records = Records::load(&self.config.clean.protect_mentions_in)?;
            let busy = Busy::now()?;
            let listed_at = Instant::now();
            let mut aside = Vec::new();
            while let Some(listed) = waiting.next_if(|_| listed_at.elapsed() < FRESH) {
                aside.push((listed, self.set_aside(listed, &busy, &records, clock())));
            }
            // What was moved aside is removed even when the output is closed, so nothing is left halfway.
            let mut written = Ok(());
            for (listed, moved) in aside {
                let name = format!("{}/{}", listed.area, listed.name);
                if moved.is_empty() {
                    written = written.and_then(|()| writeln!(out, "  skipped   {name}, changed or in use since it was listed"));
                    continue;
                }
                let (mut size, mut problem) = (0, None);
                for (bytes, path) in moved {
                    let removed = path.and_then(|path| {
                        std::fs::remove_dir_all(&path).with_context(|| format!("cannot finish removing {}", path.display()))
                    });
                    match removed {
                        Ok(()) => size += bytes,
                        Err(error) => problem = Some(error),
                    }
                }
                let size = amount(size as f64 / GIB);
                failed += usize::from(problem.is_some());
                let line = match problem {
                    None => format!("  removed {size:>9}  {name}"),
                    Some(error) => format!("  partly  {size:>9}  {name}: {error:#}"),
                };
                written = written.and_then(|()| writeln!(out, "{line}")).and_then(|()| out.flush());
            }
            written?;
        }
        Ok(failed)
    }

    /// Measures a listed folder again and moves its build output aside. Empty when it no longer qualifies.
    fn set_aside(&self, listed: &Folder, busy: &Busy, records: &Records, now: f64) -> Vec<(u64, Result<PathBuf>)> {
        let Some(unit) = self.units.list.iter().find(|u| u.path == listed.path && u.clean) else { return Vec::new() };
        let fresh = scan::measure_now(std::slice::from_ref(unit), &self.units.list, self.device).remove(&unit.path);
        let Some(folder) = fresh.filter(|f| matches!(self.judge(f, busy, records, now), Verdict::Free)) else {
            return Vec::new();
        };
        // Only what was listed, and only if it still looks like build output.
        let same = |b: &&Build| listed.builds.iter().any(|l| l.path == b.path) && self.removable(&unit.area, &unit.path, b);
        folder.builds.iter().filter(same).map(|b| (b.size, move_aside(&b.path))).collect()
    }
}

/// Renames the folder in one step, so a build starting now begins clean.
fn move_aside(path: &Path) -> Result<PathBuf> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { bail!("{} has no parent", path.display()) };
    let aside = parent.join(format!("{REMOVING}{}-{}", std::process::id(), name.to_string_lossy()));
    std::fs::rename(path, &aside).with_context(|| format!("cannot move {}", path.display()))?;
    Ok(aside)
}

/// True when git tracks anything in the folder, or when git cannot say.
fn tracked(path: &Path) -> bool {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { return true };
    let missing = |p: &Path| p.join(".git").symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    if parent.ancestors().all(missing) {
        return false; // No repository around it.
    }
    let mut git = list_tracked(parent, name, std::env::vars_os().map(|(key, _)| key));
    !git.output().is_ok_and(|o| o.status.success() && o.stdout.is_empty())
}

fn list_tracked(parent: &Path, name: &OsStr, inherited: impl Iterator<Item = OsString>) -> Command {
    let mut git = Command::new("git");
    // Settings from a surrounding git command could point at another repository.
    inherited.filter(|key| key.as_encoded_bytes().starts_with(b"GIT_")).for_each(|key| {
        git.env_remove(key);
    });
    // Without this, a repository's own configuration could start a program.
    git.args(["-c", "core.fsmonitor=false", "--literal-pathspecs", "-C"]).arg(parent).args(["ls-files", "--"]).arg(name);
    git
}

pub fn print_plan(plan: &Plan, idle_hours: f64, now: f64, out: &mut impl Write) -> Result<()> {
    writeln!(out, "Build output in folders idle for more than {idle_hours}h\n")?;
    for folder in &plan.folders {
        let mut kinds: Vec<&str> = folder.builds.iter().map(|b| b.kind.label()).collect();
        kinds.sort_unstable();
        kinds.dedup();
        let size = amount(folder.build_size() as f64 / GIB);
        writeln!(
            out,
            "  {size:>9}  idle {:<8} {:<12} {}/{}",
            span(now - folder.newest),
            kinds.join(", "),
            folder.area,
            folder.name
        )?;
    }
    writeln!(out, "\n{} in {}", amount(plan.size() as f64 / GIB), text::folders(plan.folders.len()))?;
    let left = [
        (plan.in_use, "in use"),
        (plan.protected, "mentioned in protected records"),
        (plan.tracked, "tracked by git, excluded, or mixed with other files"),
        (plan.unsure, "that could not be checked completely"),
    ];
    for (size, why) in left {
        if size > 0 {
            writeln!(out, "Left alone: {} {why}", amount(size as f64 / GIB))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::now;
    use crate::testing::{CARGO_TAG, Tree};
    use std::fs::File;

    // Everything removed here is inside a fresh temporary folder each test creates.

    fn project(tree: &Tree, name: &str) {
        tree.write(&format!("{name}/target/CACHEDIR.TAG"), CARGO_TAG);
        tree.write(&format!("{name}/target/debug/a.rlib"), &"x".repeat(9000));
        tree.write(&format!("{name}/src/main.rs"), "fn main() {}");
    }

    fn config(tree: &Tree) -> Config {
        let record = tree.path("records.tsv");
        tree.write("records.tsv", "");
        let text = format!("area = []\n[clean]\nprotect_mentions_in = [{record:?}]\n");
        Config::parse(&text, Path::new("/")).unwrap()
    }

    fn scan(tree: &Tree, units: &Units) -> Scan {
        let folders = scan::measure_now(&units.list, &units.list, tree.device()).into_values().collect();
        Scan { folders, ..Scan::default() }
    }

    fn git(tree: &Tree, folder: &str, args: &[&str]) {
        let base = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        let mut command = Command::new("git");
        // A surrounding git hook must not redirect this to its own repository.
        std::env::vars_os().filter(|(key, _)| key.as_encoded_bytes().starts_with(b"GIT_")).for_each(|(key, _)| {
            command.env_remove(key);
        });
        assert!(command.arg("-C").arg(tree.path(folder)).args(base).args(args).output().unwrap().status.success());
    }

    fn built(tree: &Tree, name: &str) -> bool {
        tree.path(name).join("target/debug/a.rlib").exists()
    }

    #[test]
    fn lists_only_idle_unprotected_build_output() {
        let tree = Tree::new();
        let names =
            ["good", "open", "cwd", "recorded", "fresh", "tracked", "stray", "precious", "holder", "unread", "caf\u{e9}", "repo"];
        names.iter().for_each(|n| project(&tree, n));
        for path in
            ["good/lib/target/notes.txt", "good/lean/lakefile.toml", "good/lean/.lake/build/a", "good/lean/.lake/packages/p"]
        {
            tree.write(path, "x");
        }
        std::os::unix::fs::symlink(tree.path("precious"), tree.path("good/target/debug/link")).unwrap();
        git(&tree, "tracked", &["init", "-q"]);
        git(&tree, "tracked", &["add", "-f", "target"]);
        tree.write("stray/.git", "gitdir: /nonexistent/worktrees/stray");
        tree.write("repo/target/debug/inner/.git/HEAD", "x");
        project(&tree, "holder/target/debug/nested");
        let config = config(&tree);
        tree.write("records.tsv", &format!("job-1\tsee {}/out, done\n", tree.path("recorded").display()));
        tree.age("", 10);
        tree.write("fresh/src/main.rs", "fn main() { edited() }");

        let mut list: Vec<Unit> = names.iter().map(|n| Unit { clean: *n != "precious", ..tree.unit(n) }).collect();
        list.push(Unit { clean: false, ..tree.unit("holder/target/debug/nested") });
        let units = Units::of(list);
        let rules = Rules { config: &config, units: &units, device: tree.device(), idle_hours: 6.0, minimum: 1 };
        let mut scan = scan(&tree, &units);
        scan.folders.iter_mut().for_each(|f| f.unread = false);
        let permit = |mode| {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
            std::fs::set_permissions(tree.path("unread/src"), mode).unwrap();
        };
        permit(0o000);
        let _open = File::open(tree.path("open/src/main.rs")).unwrap();
        let mut child = Command::new("sleep").arg("60").current_dir(tree.path("cwd")).spawn().unwrap();
        let plan = rules.plan(&scan, now()).unwrap();
        permit(0o700);
        assert_eq!(plan.folders.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["good"]);
        assert!(plan.in_use > 0 && plan.protected > 0 && plan.tracked > 0 && plan.unsure > 0);

        let mut out = Vec::new();
        let failed = rules.remove(&plan, now, &mut out).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(failed, 0, "{}", String::from_utf8_lossy(&out));
        assert!(!tree.path("good/target").exists() && !tree.path("good/lean/.lake/build").exists());
        for kept in ["good/src/main.rs", "good/lib/target/notes.txt", "good/lean/.lake/packages/p"] {
            assert!(tree.path(kept).exists(), "{kept} was removed");
        }
        names[1..].iter().for_each(|n| assert!(built(&tree, n), "{n} lost its build"));
        assert!(built(&tree, "holder/target/debug/nested"));
        let left = std::fs::read_dir(tree.path("good")).unwrap().flatten();
        assert!(left.into_iter().all(|e| !e.file_name().to_string_lossy().starts_with(REMOVING)));
    }

    /// Runs a whole cleanup of `~/work/*` with more configuration added, on folders idle for ten hours.
    fn clean_work(tree: &Tree, more: &str) {
        let text = format!("[clean]\nmin_mib = 0\n[[area]]\nname = \"Work\"\ninclude = [\"~/work/*\"]\nclean = true\n{more}");
        let config = Config::parse(&text, &tree.path("")).unwrap();
        tree.age("work", 10);
        let units = Units::find(&config);
        let rules = Rules { config: &config, units: &units, device: tree.device(), idle_hours: 6.0, minimum: 0 };
        let plan = rules.plan(&scan(tree, &units), now()).unwrap();
        assert_eq!(rules.remove(&plan, now, &mut Vec::new()).unwrap(), 0);
    }

    #[test]
    fn swift_dependencies_stay_because_they_can_hold_local_commits() {
        let tree = Tree::new();
        for path in
            ["Package.swift", ".build/arm64-apple-macosx/debug/app", ".build/checkouts/dep/.git/HEAD", ".build/checkouts/dep/fix"]
        {
            tree.write(&format!("work/app/{path}"), "x");
        }
        clean_work(&tree, "");
        assert!(tree.path("work/app/.build/checkouts/dep/fix").exists());
        assert!(!tree.path("work/app/.build/arm64-apple-macosx").exists());
    }

    #[test]
    fn an_area_given_through_a_link_protects_everything_inside() {
        let tree = Tree::new();
        project(&tree, "work/group/pinned");
        project(&tree, "work/group/free");
        std::os::unix::fs::symlink(tree.path("work/group/pinned"), tree.path("pin")).unwrap();
        clean_work(&tree, "[[area]]\nname = \"Pin\"\ninclude = [\"~/pin\"]\n");
        assert_eq!([built(&tree, "work/group/pinned"), built(&tree, "work/group/free")], [true, false]);
    }

    #[test]
    fn a_closed_output_does_not_leave_a_removal_halfway() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let tree = Tree::new();
        ["a", "b"].iter().for_each(|n| project(&tree, n));
        let config = config(&tree);
        tree.age("", 10);
        let units = Units::of(vec![tree.unit("a"), tree.unit("b")]);
        let rules = Rules { config: &config, units: &units, device: tree.device(), idle_hours: 6.0, minimum: 1 };
        let plan = rules.plan(&scan(&tree, &units), now()).unwrap();
        assert!(rules.remove(&plan, now, &mut Closed).is_err());
        for name in ["a", "b"] {
            let left: Vec<_> = std::fs::read_dir(tree.path(name)).unwrap().flatten().map(|e| e.file_name()).collect();
            assert_eq!(left, ["src"]);
        }
    }

    #[test]
    fn git_takes_a_folder_name_literally() {
        let tree = Tree::new();
        tree.write("repo/:(top)out/kept", "x");
        git(&tree, "repo", &["init", "-q"]);
        git(&tree, "repo", &["add", "."]);
        assert!(tracked(&tree.path("repo/:(top)out")));
    }

    #[test]
    fn a_folder_with_nothing_to_remove_is_not_listed() {
        let tree = Tree::new();
        project(&tree, "built");
        tree.write("plain/src/main.rs", "fn main() {}");
        let config = config(&tree);
        tree.age("", 10);
        let units = Units::of(vec![tree.unit("built"), tree.unit("plain")]);
        let rules = Rules { config: &config, units: &units, device: tree.device(), idle_hours: 6.0, minimum: 0 };
        let plan = rules.plan(&scan(&tree, &units), now()).unwrap();
        assert_eq!(plan.folders.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["built"]);
    }

    #[test]
    fn asks_only_the_folders_own_repository_and_runs_nothing_from_it() {
        use std::os::unix::fs::PermissionsExt;
        let tree = Tree::new();
        project(&tree, "repo");
        git(&tree, "repo", &["init", "-q"]);
        git(&tree, "repo", &["add", "src"]);
        tree.write("hook", &format!("#!/bin/sh\ntouch '{}'\n", tree.path("ran").display()));
        std::fs::set_permissions(tree.path("hook"), std::fs::Permissions::from_mode(0o755)).unwrap();
        git(&tree, "repo", &["config", "core.fsmonitor", tree.path("hook").to_str().unwrap()]);
        assert!(tracked(&tree.path("repo/src")) && !tracked(&tree.path("repo/target")));
        assert!(!tree.path("ran").exists(), "a program named in the repository's configuration ran");

        let command = list_tracked(Path::new("/"), OsStr::new("x"), ["GIT_DIR", "HOME"].map(OsString::from).into_iter());
        assert_eq!(command.get_envs().collect::<Vec<_>>(), [(OsStr::new("GIT_DIR"), None)]);
    }

    #[test]
    fn checks_everything_again_before_removing() {
        let tree = Tree::new();
        let names = ["steady", "written", "opened", "recorded", "committed"];
        names.iter().for_each(|n| project(&tree, n));
        tree.write("steady/js/package.json", "{}");
        let config = config(&tree);
        tree.age("", 10);
        let units = Units::of(names.iter().map(|n| tree.unit(n)).collect());
        let rules = Rules { config: &config, units: &units, device: tree.device(), idle_hours: 6.0, minimum: 1 };
        let plan = rules.plan(&scan(&tree, &units), now()).unwrap();
        assert_eq!(plan.folders.len(), names.len());

        tree.write("written/src/main.rs", "changed");
        let _open = File::open(tree.path("opened/src/main.rs")).unwrap();
        tree.write("records.tsv", tree.path("recorded").to_str().unwrap());
        git(&tree, "committed", &["init", "-q"]);
        git(&tree, "committed", &["add", "-f", "target"]);
        tree.write("steady/js/node_modules/new/index.js", "x");
        tree.age("committed", 10);
        tree.age("steady", 10);
        let mut out = Vec::new();
        assert_eq!(rules.remove(&plan, now, &mut out).unwrap(), 0);
        assert_eq!(names.map(|n| built(&tree, n)), [false, true, true, true, true], "{}", String::from_utf8_lossy(&out));
        assert!(tree.path("steady/js/node_modules/new/index.js").exists(), "removed something that was not listed");
    }
}

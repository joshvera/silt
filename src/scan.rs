//! Measures folders: size on disk, last write, and the build output inside. Reads only.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::units::Unit;

const WORKERS: usize = 4;
/// Prefix of a build folder that is being removed. One found later is left over from an interrupted run.
pub const REMOVING: &str = ".silt-removing-";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BuildKind {
    /// Has cargo's own CACHEDIR.TAG and a build inside.
    Cargo,
    /// `.lake/build` next to a lakefile.
    Lake,
    /// `node_modules` next to a package.json.
    Node,
    /// `.next` next to a package.json.
    Next,
    /// `out` or a platform folder in a `.build` next to a Package.swift.
    Swift,
    Leftover,
}

impl BuildKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cargo => "cargo",
            Self::Lake => "lake",
            Self::Node => "node",
            Self::Next => "next",
            Self::Swift => "swift",
            Self::Leftover => "leftover",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Build {
    pub kind: BuildKind,
    pub path: PathBuf,
    pub size: u64,
    /// Holds a git repository or another volume, so it is not only build output.
    #[serde(default)]
    pub mixed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Folder {
    pub area: String,
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    /// Newest write to any file inside, in seconds since 1970.
    pub newest: f64,
    pub files: u64,
    /// Something inside could not be read, so the size and time may be wrong.
    #[serde(default)]
    pub unread: bool,
    pub builds: Vec<Build>,
}

impl Folder {
    pub fn build_size(&self) -> u64 {
        self.builds.iter().map(|b| b.size).sum()
    }
}

struct Job {
    unit: usize,
    path: PathBuf,
    /// Index of the build folder this is part of.
    build: Option<usize>,
    /// Set on a `.lake` next to a lakefile and a `.build` next to a Package.swift: build output is inside.
    within: Option<BuildKind>,
}

struct Child {
    path: PathBuf,
    starts: Option<BuildKind>,
    within: Option<BuildKind>,
}

#[derive(Default)]
struct Visit {
    size: u64,
    newest: f64,
    files: u64,
    links: Vec<(u64, u64)>,
    unread: bool,
    /// Another volume is mounted inside.
    mixed: bool,
    repository: bool,
    /// This folder itself turned out to be a build folder.
    is_build: Option<BuildKind>,
    children: Vec<Child>,
}

#[derive(Default)]
struct Tally {
    open: usize,
    size: u64,
    newest: f64,
    files: u64,
    links: HashSet<u64>,
    unread: bool,
    builds: Vec<Build>,
}

struct Queue {
    jobs: Vec<Job>,
    running: usize,
}

/// Counts a job as finished when dropped, even after a panic, so no other worker waits for it forever.
struct Running<'a> {
    queue: &'a Mutex<Queue>,
    changed: &'a Condvar,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        lock(self.queue).running -= 1;
        self.changed.notify_all();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Measures `units` and hands over each folder as it completes. `all` lists every unit, so that one nested in
/// another is counted only once. Returns false when `stop` ended the scan early.
pub fn measure(units: &[Unit], all: &[Unit], device: u64, stop: &AtomicBool, done: &(dyn Fn(Folder) + Sync)) -> bool {
    let roots: HashSet<&Path> = all.iter().map(|u| u.path.as_path()).collect();
    let mut tallies = Vec::with_capacity(units.len());
    let mut jobs = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        let mut tally = Tally::default();
        if let Ok(info) = unit.path.symlink_metadata()
            && info.dev() == device
        {
            tally.size = info.blocks() * 512;
            if info.is_dir() {
                tally.open = 1;
                tally.newest = modified(&info);
                jobs.push(Job { unit: index, path: unit.path.clone(), build: None, within: None });
            } else {
                tally.files = 1;
                done(finish(unit, Tally { newest: written(&info), ..tally }));
                tally = Tally::default();
            }
        }
        tallies.push(Mutex::new(tally));
    }
    jobs.reverse(); // Taken from the end, so earlier units come first.
    let queue = Mutex::new(Queue { jobs, running: 0 });
    let changed = Condvar::new();
    std::thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| {
                while let Some(job) = next(&queue, &changed, stop) {
                    let _running = Running { queue: &queue, changed: &changed };
                    let visit = visit(&job, &roots, device);
                    let (more, complete) = apply(&job, visit, &tallies[job.unit]);
                    if let Some(tally) = complete {
                        done(finish(&units[job.unit], tally));
                    }
                    lock(&queue).jobs.extend(more);
                }
            });
        }
    });
    !stop.load(Ordering::Relaxed)
}

fn next(queue: &Mutex<Queue>, changed: &Condvar, stop: &AtomicBool) -> Option<Job> {
    let mut queue = lock(queue);
    loop {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(job) = queue.jobs.pop() {
            queue.running += 1;
            return Some(job);
        }
        if queue.running == 0 {
            return None;
        }
        queue = changed.wait(queue).unwrap_or_else(PoisonError::into_inner);
    }
}

fn start(tally: &mut Tally, kind: BuildKind, path: &Path) -> usize {
    tally.builds.push(Build { kind, path: path.to_owned(), size: 0, mixed: false });
    tally.builds.len() - 1
}

/// Adds one visited folder to its unit. Returns the folders to visit next, and the tally once nothing is open.
fn apply(job: &Job, visit: Visit, tally: &Mutex<Tally>) -> (Vec<Job>, Option<Tally>) {
    let mut guard = lock(tally);
    let tally = &mut *guard;
    let build = job.build.or_else(|| visit.is_build.map(|kind| start(tally, kind, &job.path)));
    let mut size = visit.size;
    for (inode, bytes) in visit.links {
        if tally.links.insert(inode) {
            size += bytes;
        }
    }
    tally.size += size;
    if let Some(build) = build {
        let build = &mut tally.builds[build];
        build.size += size;
        build.mixed |= visit.mixed || visit.repository;
    }
    // The folder's own time only counts until a file is seen: removing build output changes it.
    if visit.files > 0 {
        tally.newest = if tally.files == 0 { visit.newest } else { tally.newest.max(visit.newest) };
    }
    tally.files += visit.files;
    tally.unread |= visit.unread;
    let more: Vec<Job> = visit
        .children
        .into_iter()
        .map(|child| {
            let build = build.or_else(|| child.starts.map(|kind| start(tally, kind, &child.path)));
            Job { unit: job.unit, path: child.path, build, within: child.within }
        })
        .collect();
    tally.open = tally.open + more.len() - 1;
    let complete = (tally.open == 0).then(|| std::mem::take(tally));
    (more, complete)
}

fn finish(unit: &Unit, tally: Tally) -> Folder {
    let mut builds = tally.builds;
    builds.retain(|b| b.path.to_str().is_some());
    builds.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));
    Folder {
        area: unit.area.clone(),
        name: unit.name.clone(),
        path: unit.path.clone(),
        size: tally.size,
        newest: tally.newest,
        files: tally.files,
        unread: tally.unread,
        builds,
    }
}

fn visit(job: &Job, roots: &HashSet<&Path>, device: u64) -> Visit {
    let mut found = Visit::default();
    let Ok(listing) = std::fs::read_dir(&job.path) else { return Visit { unread: true, ..found } };
    let mut entries = Vec::new();
    for entry in listing {
        match entry {
            Ok(entry) => entries.push((entry.file_name(), entry)),
            Err(_) => found.unread = true,
        }
    }
    let has = |name: &str| entries.iter().any(|(n, _)| n == OsStr::new(name));
    if job.build.is_none() && has("CACHEDIR.TAG") && (has("debug") || has("release") || has(".rustc_info.json")) {
        found.is_build = made_by_cargo(&job.path.join("CACHEDIR.TAG")).then_some(BuildKind::Cargo);
    }
    found.repository = has(".git");
    let (package, swift, lakefile) = (has("package.json"), has("Package.swift"), has("lakefile.lean") || has("lakefile.toml"));
    for (name, entry) in &entries {
        // Does not follow links.
        let Ok(info) = entry.metadata() else {
            found.unread = true;
            continue;
        };
        let size = info.blocks() * 512;
        if info.is_dir() {
            let path = entry.path();
            if info.dev() != device {
                found.mixed = true;
                continue;
            }
            if roots.contains(path.as_path()) {
                continue;
            }
            found.size += size;
            let starts = match name.to_str() {
                Some(n) if n.starts_with(REMOVING) => Some(BuildKind::Leftover),
                Some("build") if job.within == Some(BuildKind::Lake) => Some(BuildKind::Lake),
                Some(n) if job.within == Some(BuildKind::Swift) && is_swift_output(n) => Some(BuildKind::Swift),
                Some("node_modules") if package => Some(BuildKind::Node),
                Some(".next") if package => Some(BuildKind::Next),
                _ => None,
            };
            let within = match name.to_str() {
                Some(".lake") if lakefile => Some(BuildKind::Lake),
                Some(".build") if swift => Some(BuildKind::Swift),
                _ => None,
            };
            found.children.push(Child { path, starts, within });
            continue;
        }
        found.files += 1;
        found.newest = found.newest.max(written(&info));
        if info.nlink() > 1 {
            found.links.push((info.ino(), size));
        } else {
            found.size += size;
        }
    }
    found
}

/// `out`, or a platform such as `arm64-apple-macosx` from older versions of Swift. The rest of `.build` holds
/// dependencies, which can have local commits.
fn is_swift_output(name: &str) -> bool {
    name == "out"
        || ["arm64", "aarch64", "x86_64"].iter().any(|arch| {
            name.strip_prefix(arch).is_some_and(|rest| rest.starts_with("-apple-") || rest.starts_with("-unknown-linux-"))
        })
}

fn made_by_cargo(tag: &Path) -> bool {
    let mut text = Vec::new();
    std::fs::File::open(tag).and_then(|f| f.take(400).read_to_end(&mut text)).is_ok()
        && String::from_utf8_lossy(&text).contains("created by cargo")
}

pub fn modified(info: &std::fs::Metadata) -> f64 {
    info.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64())
}

/// Copies can keep an old modified time, so the creation time counts as a write too.
fn written(info: &std::fs::Metadata) -> f64 {
    let created = info.created().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
    modified(info).max(created)
}

/// Measures and returns the folders by path. Used when a few must be checked again.
pub fn measure_now(units: &[Unit], all: &[Unit], device: u64) -> HashMap<PathBuf, Folder> {
    let found = Mutex::new(HashMap::new());
    measure(units, all, device, &AtomicBool::new(false), &|folder| {
        lock(&found).insert(folder.path.clone(), folder);
    });
    found.into_inner().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{CARGO_TAG, Tree};

    #[test]
    fn finds_build_output_by_its_markers_only() {
        let tree = Tree::new();
        for path in [
            "u/target/debug/a.rlib",
            "u/target/debug/node_modules/x",
            "u/lean/lakefile.toml",
            "u/lean/.lake/build/a.olean",
            "u/lean/.lake/packages/p.lean",
            "u/js/package.json",
            "u/js/node_modules/m/i.js",
            "u/js/.next/x",
            "u/sw/Package.swift",
            "u/sw/.build/arm64-apple-macosx/debug/x",
            "u/sw/.build/checkouts/arm64-notes/x",
            "u/sw/.build/checkouts/lib/out/x",
            "u/sw/.build/out/x",
            "u/plain/.build/arm64-apple-macosx/x",
            "u/plain/target/notes.txt",
            "u/plain/node_modules/x",
            "u/plain/.lake/build/x",
            "u/registry/crate",
        ] {
            tree.write(path, "x");
        }
        tree.write("u/target/CACHEDIR.TAG", CARGO_TAG);
        tree.write("u/registry/CACHEDIR.TAG", CARGO_TAG);
        tree.write("u/fake/CACHEDIR.TAG", "Signature: something else");
        tree.write("u/fake/debug/x", "x");
        let unit = tree.unit("u");
        let folder = measure_now(std::slice::from_ref(&unit), &[], tree.device()).remove(&unit.path).unwrap();
        let mut found: Vec<_> =
            folder.builds.iter().map(|b| (b.kind, b.path.strip_prefix(&unit.path).unwrap().to_str().unwrap())).collect();
        found.sort();
        assert_eq!(
            found,
            [
                (BuildKind::Cargo, "target"),
                (BuildKind::Lake, "lean/.lake/build"),
                (BuildKind::Node, "js/node_modules"),
                (BuildKind::Next, "js/.next"),
                (BuildKind::Swift, "sw/.build/arm64-apple-macosx"),
                (BuildKind::Swift, "sw/.build/out"),
            ]
        );
        assert!(folder.build_size() < folder.size);
    }

    #[test]
    fn finds_what_an_interrupted_removal_left() {
        let tree = Tree::new();
        tree.write(&format!("u/{REMOVING}1-target/debug/x"), "x");
        tree.write(&format!("u/sw/.build/{REMOVING}1-arm64-apple-macosx/debug/x"), "x");
        let unit = tree.unit("u");
        let folder = measure_now(std::slice::from_ref(&unit), &[], tree.device()).remove(&unit.path).unwrap();
        assert_eq!(folder.builds.len(), 2);
        assert!(folder.builds.iter().all(|b| !b.mixed));
    }

    #[test]
    fn counts_each_byte_once() {
        let tree = Tree::new();
        tree.write("u/a", &"x".repeat(1 << 20));
        std::fs::hard_link(tree.path("u/a"), tree.path("u/b")).unwrap();
        tree.write("u/inner/big", &"x".repeat(1 << 20));
        tree.write("outside/big", &"x".repeat(1 << 20));
        std::os::unix::fs::symlink(tree.path("outside"), tree.path("u/link")).unwrap();
        let all = [tree.unit("u"), tree.unit("u/inner")];
        let found = measure_now(&all, &all, tree.device());
        for unit in &all {
            let size = found[&unit.path].size;
            assert!((1 << 20..3 << 19).contains(&size), "{} is {size} bytes", unit.name);
        }
    }

    #[test]
    fn reports_what_it_could_not_read_and_builds_that_hold_a_repository() {
        use std::os::unix::fs::PermissionsExt;
        let tree = Tree::new();
        for unit in ["plain", "locked", "repo"] {
            tree.write(&format!("{unit}/target/CACHEDIR.TAG"), CARGO_TAG);
            tree.write(&format!("{unit}/target/debug/x"), "x");
        }
        tree.write("repo/target/debug/checkout/.git/HEAD", "x");
        tree.write("locked/secret/fresh", "x");
        let permit = |mode| std::fs::set_permissions(tree.path("locked/secret"), std::fs::Permissions::from_mode(mode)).unwrap();
        permit(0o000);
        let units = ["plain", "locked", "repo"].map(|u| tree.unit(u));
        let found = measure_now(&units, &units, tree.device());
        permit(0o700);
        let state = units.each_ref().map(|u| (found[&u.path].unread, found[&u.path].builds[0].mixed));
        assert_eq!(state, [(false, false), (true, false), (false, true)]);
    }

    #[test]
    fn other_volumes_and_empty_input() {
        let tree = Tree::new();
        tree.write("u/a", "x");
        assert!(measure_now(&[tree.unit("u")], &[], tree.device() + 1).is_empty());
        assert!(measure_now(&[], &[], tree.device()).is_empty());
        assert!(!measure(&[tree.unit("u")], &[], tree.device(), &AtomicBool::new(true), &|_| {}));
    }
}

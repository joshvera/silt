//! The live view: draws, records free space, and rescans in the background at low priority.

use std::fs::File;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyModifiers};

use crate::App;
use crate::busy::working_folders;
use crate::looked::{self, Looked};
use crate::scan::{self, Folder};
use crate::state::{GIB, SAMPLE_EVERY, Sample, Scan, Store, now, volume};
use crate::text::{amount, count, span};
use crate::ui::{self, theme::Theme};
use crate::units::Units;

/// Seconds a finished scan rests before the next one. A scan walks every folder, so it costs much more than the
/// free-space readings, and the view may well have nobody looking at it.
const REST: f64 = 3600.0;
/// The rest while `looked_at_command` says that someone is looking.
const REST_LOOKED_AT: f64 = 600.0;
/// Seconds between runs of that command, once someone looking would get a scan.
const ASK_EVERY: f64 = 10.0;
const ASK_LIMIT: Duration = Duration::from_secs(5);
const REDRAW: f64 = 3.0;

#[derive(Default)]
struct Progress {
    scan: Scan,
    /// Folders the running scan has finished.
    partial: Vec<Folder>,
    scanning: bool,
    problem: Option<String>,
}

#[derive(Default)]
struct Shared {
    progress: Mutex<Progress>,
    stop: AtomicBool,
    rescan: AtomicBool,
}

impl Shared {
    fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Runs one full scan and returns it, comparing sizes with `old`.
pub fn full_scan(app: &App, old: &Scan, stop: &AtomicBool, found: &(dyn Fn(Folder) + Sync)) -> Result<Option<Scan>> {
    let started = now();
    let used = working_folders()?;
    let units = Units::find(&app.config).list;
    let folders = Mutex::new(Vec::new());
    let complete = scan::measure(&units, &units, app.device, stop, &|folder| {
        folders.lock().unwrap_or_else(PoisonError::into_inner).push(folder.clone());
        found(folder);
    });
    if !complete {
        return Ok(None);
    }
    let folders = folders.into_inner().unwrap_or_else(PoisonError::into_inner);
    Ok(Some(Scan {
        in_use: folders.iter().filter(|f| used.contains(&f.path)).map(|f| f.path.clone()).collect(),
        before: old.folders.iter().map(|f| (f.path.clone(), f.size)).collect(),
        before_finished: old.finished,
        finished: now(),
        took: now() - started,
        folders,
    }))
}

/// True when the next scan should start: one was asked for, or the last one has rested and nobody said that
/// no one is looking. `not_before` holds off a retry after a scan that did not finish.
fn scan_due(now: f64, last: &Scan, not_before: f64, looked: Looked, asked: bool) -> bool {
    let rest = match looked {
        Looked::Yes => REST_LOOKED_AT,
        Looked::Unknown => REST,
        Looked::No => return asked,
    };
    // A slow scan rests twice as long as it took. `took` also counts time spent waiting, which can be hours, so this
    // stops at the hourly rest.
    asked || now >= (last.finished + rest.max((2.0 * last.took).min(REST))).max(not_before)
}

/// Decides when to scan, running the configured command only when its answer could start one.
struct Schedule<'a> {
    command: Option<&'a str>,
    limit: Duration,
    ask_after: f64,
}

impl<'a> Schedule<'a> {
    fn new(command: Option<&'a str>) -> Self {
        Self { command, limit: ASK_LIMIT, ask_after: 0.0 }
    }

    fn due(&mut self, now: f64, last: &Scan, not_before: f64, asked: bool, stop: &AtomicBool) -> bool {
        let looked = match self.command {
            Some(command) if !asked => {
                if now < self.ask_after || !scan_due(now, last, not_before, Looked::Yes, false) {
                    return false;
                }
                self.ask_after = now + ASK_EVERY;
                looked::ask(command, self.limit, stop)
            }
            _ => Looked::Unknown,
        };
        scan_due(now, last, not_before, looked, asked)
    }
}

fn keep_scanning(app: &App, store: &Store, shared: &Shared) {
    let mut wait_until = 0.0;
    let mut schedule = Schedule::new(app.config.looked_at_command.as_deref());
    while !shared.stop.load(Ordering::Relaxed) {
        let old = shared.progress().scan.clone();
        let asked = shared.rescan.swap(false, Ordering::Relaxed);
        // Quitting ends a running command, and must not look like a reason to start a scan.
        if !schedule.due(now(), &old, wait_until, asked, &shared.stop) || shared.stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(300));
            continue;
        }
        {
            let mut progress = shared.progress();
            progress.partial.clear();
            progress.scanning = true;
        }
        let result = full_scan(app, &old, &shared.stop, &|folder| shared.progress().partial.push(folder));
        let result = result.and_then(|scan| scan.map(|s| store.save(&s).map(|()| s)).transpose());
        let mut progress = shared.progress();
        progress.scanning = false;
        progress.problem = result.as_ref().err().map(|e| format!("{e:#}"));
        if let Ok(Some(scan)) = result {
            progress.scan = scan;
        }
        wait_until = now() + 60.0;
    }
}

fn note(progress: &Progress, shown: &Scan, now: f64) -> String {
    let total: u64 = shown.folders.iter().map(|f| f.size).sum();
    let mapped = if total > 0 { format!("{} mapped, ", amount(total as f64 / GIB)) } else { String::new() };
    if progress.scanning {
        let turn = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'][now as usize % 10];
        format!("{mapped}{turn} scanning, {} folders", count(progress.partial.len()))
    } else if let Some(problem) = &progress.problem {
        format!("scan failed: {problem}")
    } else if shown.finished > 0.0 {
        format!("{mapped}scanned {} ago", span(now - shown.finished))
    } else {
        String::new()
    }
}

pub fn run(app: App, store: Store) -> Result<()> {
    // Only one window measures. Another one shows its results, and takes over when it closes.
    let mut owner: Option<File> = store.lock("watch.lock")?;
    let shared = Arc::new(Shared::default());
    shared.progress().scan = store.scan().unwrap_or_default();
    let mut samples = store.samples();
    store_if_owner(&owner, || store.trim(&samples))?;
    let (app, store) = (Arc::new(app), Arc::new(store));
    let mut worker = None;
    let theme = Theme::named(app.config.theme);

    let result = ratatui::run(|terminal| -> Result<()> {
        let (mut sample_due, mut draw_due) = (0.0, 0.0);
        loop {
            let time = now();
            if owner.is_some() && worker.is_none() {
                let (app, store, shared) = (app.clone(), store.clone(), shared.clone());
                worker = Some(std::thread::spawn(move || keep_scanning(&app, &store, &shared)));
            }
            if time >= sample_due {
                sample_due = time + SAMPLE_EVERY;
                if owner.is_none() {
                    owner = store.lock("watch.lock")?;
                }
                if owner.is_some() {
                    store.add(&mut samples, Sample { at: time, free: volume(&app.home)?.free })?;
                } else {
                    samples = store.samples();
                    shared.progress().scan = store.scan().unwrap_or_default();
                }
            }
            if time >= draw_due {
                draw_due = time + REDRAW;
                let progress = shared.progress();
                let first;
                let scan = if progress.scan.folders.is_empty() && progress.scanning {
                    first = Scan { folders: progress.partial.clone(), ..Scan::default() };
                    &first
                } else {
                    &progress.scan
                };
                let note = note(&progress, scan, time);
                let volume = volume(&app.home)?;
                let view =
                    ui::View { config: &app.config, theme: &theme, volume, samples: &samples, scan, note: &note, now: time };
                terminal.draw(|frame| {
                    let area = frame.area();
                    ui::draw(&view, frame.buffer_mut(), area);
                })?;
            }
            if event::poll(Duration::from_millis(500))? {
                match event::read()? {
                    Event::Key(key) if key.is_press() => match key.code {
                        KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Ok(()),
                        KeyCode::Char('r') => shared.rescan.store(true, Ordering::Relaxed),
                        _ => {}
                    },
                    Event::Resize(..) => draw_due = 0.0,
                    _ => {}
                }
            }
        }
    });
    shared.stop.store(true, Ordering::Relaxed);
    if let Some(worker) = worker {
        let _ = worker.join(); // A panic there has already been reported.
    }
    result
}

fn store_if_owner(owner: &Option<File>, action: impl FnOnce() -> Result<()>) -> Result<()> {
    if owner.is_some() { action() } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(finished: f64, took: f64) -> Scan {
        Scan { finished, took, ..Scan::default() }
    }

    /// A schedule that waits long enough for a busy machine not to turn an answer into a timeout.
    fn patient(command: &str) -> Schedule<'_> {
        Schedule { limit: Duration::from_secs(60), ..Schedule::new(Some(command)) }
    }

    fn due(schedule: &mut Schedule, now: f64, last: &Scan) -> bool {
        schedule.due(now, last, 0.0, false, &AtomicBool::new(false))
    }

    /// A command that records each run in `runs` and then does `answer`.
    fn counted(runs: &std::path::Path, answer: &str) -> String {
        format!("echo >> '{}'; {answer}", runs.display())
    }

    fn count_runs(runs: &std::path::Path) -> usize {
        std::fs::read_to_string(runs).unwrap_or_default().lines().count()
    }

    #[test]
    fn without_a_command_a_scan_rests_for_an_hour() {
        let mut schedule = Schedule::new(None);
        let last = scan(10_000.0, 160.0);
        assert!(!due(&mut schedule, 13_599.0, &last), "scanned again within the hour");
        assert!(due(&mut schedule, 13_600.0, &last));
        assert!(due(&mut schedule, 1e9, &Scan::default()), "the first scan does not wait");
    }

    #[test]
    fn while_looked_at_a_scan_rests_for_ten_minutes_and_nothing_is_asked_before() {
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join("runs");
        let command = counted(&runs, "echo yes");
        let mut schedule = patient(&command);
        let last = scan(10_000.0, 160.0);
        assert!(!due(&mut schedule, 10_599.0, &last));
        assert_eq!(count_runs(&runs), 0, "asked when no scan could start");
        assert!(due(&mut schedule, 10_600.0, &last));
        assert_eq!(count_runs(&runs), 1);
    }

    #[test]
    fn while_nobody_is_looking_only_a_request_starts_a_scan() {
        let mut schedule = patient("echo no");
        let last = scan(10_000.0, 160.0);
        assert!(!due(&mut schedule, 1e9, &last));
        assert!(!due(&mut schedule, 2e9, &Scan::default()), "not even the first");
        assert!(schedule.due(2e9, &last, 0.0, true, &AtomicBool::new(false)));
    }

    #[test]
    fn becoming_looked_at_starts_a_scan_at_the_next_question() {
        let dir = tempfile::tempdir().unwrap();
        let (runs, watching) = (dir.path().join("runs"), dir.path().join("watching"));
        let command = counted(&runs, &format!("test -e '{}' && echo yes || echo no", watching.display()));
        let mut schedule = patient(&command);
        let last = scan(10_000.0, 160.0);
        assert!(!due(&mut schedule, 20_000.0, &last));
        std::fs::write(&watching, "").unwrap();
        assert!(!due(&mut schedule, 20_000.0 + ASK_EVERY - 1.0, &last));
        assert_eq!(count_runs(&runs), 1, "asked again too soon");
        assert!(due(&mut schedule, 20_000.0 + ASK_EVERY, &last));
    }

    #[test]
    fn a_command_that_fails_leaves_the_hourly_rest() {
        let mut schedule = patient("exit 1");
        let last = scan(10_000.0, 160.0);
        assert!(!due(&mut schedule, 13_599.0, &last));
        assert!(due(&mut schedule, 13_600.0 + ASK_EVERY, &last));
    }

    #[test]
    fn while_looked_at_a_slow_scan_rests_twice_as_long_as_it_took() {
        let last = scan(10_000.0, 1_000.0);
        assert!(!scan_due(11_999.0, &last, 0.0, Looked::Yes, false));
        assert!(scan_due(12_000.0, &last, 0.0, Looked::Yes, false));
    }

    #[test]
    fn a_very_slow_scan_delays_the_next_by_an_hour_at_most() {
        let last = scan(100_000.0, 80_000.0);
        for looked in [Looked::Yes, Looked::Unknown] {
            assert!(!scan_due(103_599.0, &last, 0.0, looked, false));
            assert!(scan_due(103_600.0, &last, 0.0, looked, false), "rested over an hour");
        }
    }

    #[test]
    fn an_unfinished_scan_is_retried_later() {
        let last = scan(10_000.0, 160.0);
        assert!(!scan_due(20_000.0, &last, 20_060.0, Looked::Yes, false));
        assert!(scan_due(20_060.0, &last, 20_060.0, Looked::Yes, false));
    }

    #[test]
    fn asking_for_a_scan_skips_every_wait() {
        for looked in [Looked::Yes, Looked::No, Looked::Unknown] {
            assert!(scan_due(10_001.0, &scan(10_000.0, 160.0), 20_000.0, looked, true));
        }
    }
}

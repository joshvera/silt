//! The live view: draws, records free space, and rescans in the background at low priority.

use std::fs::File;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyModifiers};

use crate::App;
use crate::busy::working_folders;
use crate::scan::{self, Folder};
use crate::state::{GIB, SAMPLE_EVERY, Sample, Scan, Store, now, volume};
use crate::text::{amount, count, span};
use crate::ui::{self, theme::Theme};
use crate::units::Units;

/// Seconds a finished scan rests before the next one. A scan walks every folder, so it costs much more than the
/// free-space readings, and the view may well have nobody looking at it.
const REST: f64 = 3600.0;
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

/// True when the next scan should start: the last one has rested, or one was asked for.
/// `not_before` holds off a retry after a scan that did not finish.
fn scan_due(now: f64, last: &Scan, not_before: f64, asked: bool) -> bool {
    asked || now >= (last.finished + REST.max(2.0 * last.took)).max(not_before)
}

fn keep_scanning(app: &App, store: &Store, shared: &Shared) {
    let mut wait_until = 0.0;
    while !shared.stop.load(Ordering::Relaxed) {
        let old = shared.progress().scan.clone();
        if !scan_due(now(), &old, wait_until, shared.rescan.swap(false, Ordering::Relaxed)) {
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

    #[test]
    fn a_scan_rests_for_an_hour() {
        let last = scan(10_000.0, 160.0);
        assert!(!scan_due(13_599.0, &last, 0.0, false), "scanned again within the hour");
        assert!(scan_due(13_600.0, &last, 0.0, false));
        assert!(scan_due(1e9, &Scan::default(), 0.0, false), "the first scan does not wait");
    }

    #[test]
    fn a_slow_scan_rests_twice_as_long_as_it_took() {
        let last = scan(10_000.0, 2_000.0);
        assert!(!scan_due(13_999.0, &last, 0.0, false));
        assert!(scan_due(14_000.0, &last, 0.0, false));
    }

    #[test]
    fn an_unfinished_scan_is_retried_later() {
        let last = scan(10_000.0, 160.0);
        assert!(!scan_due(20_000.0, &last, 20_060.0, false));
        assert!(scan_due(20_060.0, &last, 20_060.0, false));
    }

    #[test]
    fn asking_for_a_scan_skips_every_wait() {
        assert!(scan_due(10_001.0, &scan(10_000.0, 160.0), 20_000.0, true));
    }
}

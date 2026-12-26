//! silt: see what is filling the disk, and clear build output nobody is using.

mod busy;
mod clean;
mod config;
mod looked;
mod scan;
mod state;
#[cfg(test)]
mod testing;
mod text;
mod ui;
mod units;
mod watch;

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use crate::config::{Config, DEFAULT, Places};
use crate::scan::Folder;
use crate::state::{GIB, Scan, Store, now, rate, volume};
use crate::text::{amount, span};

/// See what is filling the disk, and clear build output nobody is using.
#[derive(Parser)]
#[command(version)]
struct Args {
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// Show the live view. This is the default. Keys: q quits, r rescans.
    Watch,
    /// Print the last scan with full paths.
    Report,
    /// Measure every folder once and save the result.
    Scan,
    /// List build output in idle folders. Nothing is removed without --delete.
    Clean {
        /// Remove what is listed, after checking each folder again.
        #[arg(long)]
        delete: bool,
        /// Hours without a write before a folder qualifies, at least 1. The default is in the configuration.
        #[arg(long)]
        hours: Option<f64>,
        /// Ignore folders with less build output than this. The default is in the configuration.
        #[arg(long)]
        min_mib: Option<u64>,
    },
    /// Write a commented configuration file, unless there already is one.
    Init,
}

pub struct App {
    pub config: Config,
    pub home: PathBuf,
    /// When the configuration file last changed, or 0 without one.
    pub configured: f64,
    /// Only this volume is measured. Mounts take no space on it.
    pub device: u64,
}

fn main() -> ExitCode {
    match run(Args::parse().command.unwrap_or(Action::Watch)) {
        Ok(code) => code,
        Err(error) if error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe) => {
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("silt: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(action: Action) -> Result<ExitCode> {
    let places = Places::from_env()?;
    if matches!(action, Action::Init) {
        return init(&places);
    }
    let config = Config::load(&places)?;
    let store = Store::open(&places.cache)?;
    let device = places.home.metadata().context("cannot read the home folder")?.dev();
    let configured = places.config.metadata().map_or(0.0, |info| scan::modified(&info));
    let app = App { config, home: places.home, configured, device };
    // Stay below the builds, but not last: at the lowest priority a busy machine starves a scan for minutes.
    let _ = rustix::process::nice(5);
    match action {
        Action::Watch => watch::run(app, store)?,
        Action::Report => report(&app, &store)?,
        Action::Scan => {
            let scan = scan_once(&app, &store)?;
            println!("Measured {} in {:.0}s", text::folders(scan.folders.len()), scan.took);
        }
        Action::Clean { delete, hours, min_mib } => return clean(&app, &store, delete, hours, min_mib),
        Action::Init => {}
    }
    Ok(ExitCode::SUCCESS)
}

fn init(places: &Places) -> Result<ExitCode> {
    if let Some(parent) = places.config.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file =
        std::fs::File::create_new(&places.config).with_context(|| format!("cannot create {}", places.config.display()))?;
    file.write_all(DEFAULT.as_bytes())?;
    println!("Wrote {}", places.config.display());
    Ok(ExitCode::SUCCESS)
}

fn scan_once(app: &App, store: &Store) -> Result<Scan> {
    let old = store.scan().unwrap_or_default();
    let scan = watch::full_scan(app, &old, &AtomicBool::new(false), &|_| {})?.context("the scan was stopped")?;
    store.save(&scan)?;
    Ok(scan)
}

fn report(app: &App, store: &Store) -> Result<()> {
    let mut out = std::io::stdout().lock();
    let space = volume(&app.home)?;
    let speed = rate(&store.samples()).map(|r| format!(", {r:+.0} GiB an hour")).unwrap_or_default();
    writeln!(out, "{:.0} GiB free of {}{speed}", space.free, amount(space.total))?;
    let Some(scan) = store.scan() else { bail!("no scan yet: run `silt scan`, or keep `silt` open until its first scan ends") };
    writeln!(out, "Scanned {} ago", span(now() - scan.finished))?;
    let mut areas: BTreeMap<&str, Vec<&Folder>> = BTreeMap::new();
    scan.folders.iter().for_each(|f| areas.entry(&f.area).or_default().push(f));
    let mut areas: Vec<_> = areas.into_iter().map(|(name, f)| (f.iter().map(|f| f.size).sum::<u64>(), name, f)).collect();
    areas.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (total, name, mut folders) in areas {
        writeln!(out, "\n{name}: {} in {}", amount(total as f64 / GIB), text::folders(folders.len()))?;
        folders.sort_by_key(|f| std::cmp::Reverse(f.size));
        for folder in folders.iter().take(15) {
            let used = scan.in_use.contains(&folder.path);
            let state = if used { "in use".to_owned() } else { format!("idle {}", span(now() - folder.newest)) };
            let build = folder.build_size() as f64 / folder.size.max(1) as f64 * 100.0;
            writeln!(
                out,
                "  {:>9}  {state:<13} {build:>3.0}% build  {}",
                amount(folder.size as f64 / GIB),
                folder.path.display()
            )?;
        }
    }
    Ok(())
}

fn clean(app: &App, store: &Store, delete: bool, hours: Option<f64>, min_mib: Option<u64>) -> Result<ExitCode> {
    let idle_hours = hours.unwrap_or(app.config.clean.idle_hours);
    if idle_hours.is_nan() || idle_hours < 1.0 {
        bail!("--hours must be at least 1");
    }
    let Some(_lock) = store.lock("clean.lock")? else { bail!("another cleanup is already running") };
    let scan = match store.scan().filter(|s| s.is_current(now(), app.configured)) {
        Some(scan) => {
            eprintln!("Using the scan from {} ago. Folders added since then are not listed.", span(now() - scan.finished));
            scan
        }
        None => {
            eprintln!("Measuring folders first. This can take a few minutes.");
            scan_once(app, store)?
        }
    };
    let units = units::Units::find(&app.config);
    let minimum = min_mib.unwrap_or(app.config.clean.min_mib).saturating_mul(1 << 20);
    let rules = clean::Rules { config: &app.config, units: &units, device: app.device, idle_hours, minimum };
    let mut out = std::io::stdout().lock();
    let plan = rules.plan(&scan, now())?;
    clean::print_plan(&plan, idle_hours, now(), &mut out)?;
    if plan.folders.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }
    if !delete {
        writeln!(out, "\nNothing was removed. To remove these, add --delete")?;
        return Ok(ExitCode::SUCCESS);
    }
    writeln!(out, "\nRemoving:")?;
    let before = volume(&app.home)?.free;
    let failed = rules.remove(&plan, now, &mut out)?;
    let after = volume(&app.home)?.free;
    writeln!(
        out,
        "\nFree space: {before:.0} GiB before, {after:.0} GiB now. The system may take a few minutes to release it all."
    )?;
    Ok(if failed > 0 { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

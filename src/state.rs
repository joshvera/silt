//! What is remembered between runs: free space over time, and the last full scan.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::scan::Folder;

pub const GIB: f64 = 1_073_741_824.0;
pub const SAMPLE_EVERY: f64 = 15.0;
const KEEP: f64 = 48.0 * 3600.0;
const RATE_WINDOW: f64 = 3600.0;
const RATE_MINIMUM: f64 = 300.0;
const RATE_GAP: f64 = 120.0;

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Volume {
    pub free: f64,
    pub total: f64,
}

/// Free and total GiB of the volume that holds `path`.
pub fn volume(path: &Path) -> Result<Volume> {
    let stat = rustix::fs::statvfs(path).context("cannot read free space")?;
    let gib = |blocks: u64| blocks as f64 * stat.f_frsize as f64 / GIB;
    Ok(Volume { free: gib(stat.f_bavail), total: gib(stat.f_blocks) })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub at: f64,
    pub free: f64,
}

/// The last full scan. `before` holds the sizes from the one before it, to show what grew.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Scan {
    pub folders: Vec<Folder>,
    pub in_use: HashSet<PathBuf>,
    pub finished: f64,
    pub took: f64,
    pub before: HashMap<PathBuf, u64>,
    pub before_finished: f64,
}

impl Scan {
    /// True when the scan began after the configuration last changed, and ended within the last hour.
    pub fn is_current(&self, now: f64, configured: f64) -> bool {
        now - self.finished < 3600.0 && self.finished - self.took > configured
    }
}

pub struct Store {
    folder: PathBuf,
}

impl Store {
    pub fn open(folder: &Path) -> Result<Self> {
        std::fs::create_dir_all(folder).with_context(|| format!("cannot create {}", folder.display()))?;
        Ok(Self { folder: folder.to_owned() })
    }

    /// Holds a lock until the returned file is dropped. None when another process has it.
    pub fn lock(&self, name: &str) -> Result<Option<File>> {
        let file = File::create(self.folder.join(name))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    pub fn samples(&self) -> Vec<Sample> {
        let oldest = now() - KEEP;
        let text = std::fs::read_to_string(self.folder.join("free.tsv")).unwrap_or_default();
        let parse = |line: &str| {
            let (at, free) = line.split_once('\t')?;
            Some(Sample { at: at.parse().ok()?, free: free.parse().ok()? })
        };
        text.lines().filter_map(parse).filter(|s| s.at >= oldest && s.free.is_finite()).collect()
    }

    /// Rewrites the history without samples that are too old to use.
    pub fn trim(&self, samples: &[Sample]) -> Result<()> {
        self.replace("free.tsv", samples.iter().map(line).collect::<String>().as_bytes())
    }

    pub fn add(&self, samples: &mut Vec<Sample>, sample: Sample) -> Result<()> {
        samples.retain(|s| s.at >= sample.at - KEEP);
        samples.push(sample);
        let mut file = File::options().create(true).append(true).open(self.folder.join("free.tsv"))?;
        Ok(file.write_all(line(&sample).as_bytes())?)
    }

    /// The last full scan, or None when there is none this version can read.
    pub fn scan(&self) -> Option<Scan> {
        serde_json::from_slice(&std::fs::read(self.folder.join("scan.json")).ok()?).ok()
    }

    pub fn save(&self, scan: &Scan) -> Result<()> {
        self.replace("scan.json", &serde_json::to_vec(scan)?)
    }

    fn replace(&self, name: &str, bytes: &[u8]) -> Result<()> {
        let temporary = self.folder.join(format!("{name}.{}.tmp", std::process::id()));
        std::fs::write(&temporary, bytes)?;
        Ok(std::fs::rename(temporary, self.folder.join(name))?)
    }
}

fn line(sample: &Sample) -> String {
    format!("{:.0}\t{:.3}\n", sample.at, sample.free)
}

/// GiB per hour: the median change between two-minute averages over the last hour.
///
/// A median, so one big cleanup or copy does not hide the steady trend. Only readings since the last gap count,
/// because what happened while nothing was recording is unknown. None until five minutes are covered.
pub fn rate(samples: &[Sample]) -> Option<f64> {
    let last = samples.last()?;
    let start = samples.partition_point(|s| s.at < last.at - RATE_WINDOW);
    let recent = &samples[start..];
    let gap = recent.windows(2).rposition(|pair| pair[1].at - pair[0].at > RATE_GAP);
    let recent = &recent[gap.map_or(0, |g| g + 1)..];
    if last.at - recent.first()?.at < RATE_MINIMUM {
        return None;
    }
    let bin = |s: &Sample| ((last.at - s.at) / 120.0) as u64;
    let mean = |group: &[Sample]| {
        let count = group.len() as f64;
        (group.iter().map(|s| s.at).sum::<f64>() / count, group.iter().map(|s| s.free).sum::<f64>() / count)
    };
    let means: Vec<(f64, f64)> = recent.chunk_by(|a, b| bin(a) == bin(b)).map(mean).collect();
    let mut changes: Vec<f64> = means.windows(2).map(|w| (w[1].1 - w[0].1) / (w[1].0 - w[0].0) * 3600.0).collect();
    changes.sort_by(f64::total_cmp);
    let middle = changes.len() / 2;
    let upper = changes.get(middle)?;
    Some(if changes.len() % 2 == 1 { *upper } else { (changes[middle - 1] + upper) / 2.0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steady(from: f64, count: usize, free: f64, per_hour: f64) -> Vec<Sample> {
        (0..count).map(|i| i as f64 * 15.0).map(|t| Sample { at: from + t, free: free + t * per_hour / 3600.0 }).collect()
    }

    fn close(rate: Option<f64>, wanted: f64) -> bool {
        rate.is_some_and(|r| (r - wanted).abs() < 0.5)
    }

    #[test]
    fn one_cleanup_does_not_hide_the_trend() {
        let mut samples = steady(0.0, 200, 200.0, -50.0);
        assert!(close(rate(&samples), -50.0));
        samples.iter_mut().skip(160).for_each(|s| s.free += 140.0);
        assert!(close(rate(&samples), -50.0));
    }

    #[test]
    fn a_scan_is_current_for_an_hour_unless_the_configuration_changes() {
        let scan = Scan { finished: 10_000.0, took: 100.0, ..Scan::default() };
        assert!(scan.is_current(10_060.0, 9_000.0));
        assert!(!scan.is_current(13_700.0, 9_000.0), "older than an hour");
        assert!(!scan.is_current(10_060.0, 9_950.0), "the configuration changed during the scan");
    }

    #[test]
    fn nothing_is_claimed_across_a_gap() {
        let mut samples = steady(0.0, 100, 200.0, -50.0);
        samples.extend(steady(3300.0, 5, 500.0, -20.0));
        assert_eq!(rate(&samples), None);
        samples.extend(steady(3375.0, 60, 499.6, -20.0));
        assert!(close(rate(&samples), -20.0));
        assert_eq!(rate(&[]), None);
    }

    #[test]
    fn history_survives_damage_and_only_one_process_records() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        std::fs::write(dir.path().join("free.tsv"), format!("junk\n1\t2\n{:.0}\t7.5\n5\n", now())).unwrap();
        assert_eq!(store.samples().iter().map(|s| s.free).collect::<Vec<_>>(), [7.5]);
        assert!(store.scan().is_none());
        store.save(&Scan { took: 3.0, ..Scan::default() }).unwrap();
        assert_eq!(store.scan().unwrap().took, 3.0);
        let held = store.lock("watch.lock").unwrap();
        assert!(held.is_some() && store.lock("watch.lock").unwrap().is_none());
    }
}

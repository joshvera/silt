//! One frame of the live view.

mod paint;
pub mod theme;
mod treemap;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;

use crate::config::Config;
use crate::scan::Folder;
use crate::state::{GIB, SAMPLE_EVERY, Sample, Scan, Volume, rate};
use crate::text::{amount, clip, span};
use crate::ui::paint::{Pixels, heading, right, text};
use crate::ui::theme::{Idle, Theme, bold, mix};

const SIDE: u16 = 50;
const GUTTER: u16 = 6;

pub struct View<'a> {
    pub config: &'a Config,
    pub theme: &'a Theme,
    pub volume: Volume,
    pub samples: &'a [Sample],
    pub scan: &'a Scan,
    pub note: &'a str,
    pub now: f64,
}

pub fn draw(view: &View, buffer: &mut Buffer, whole: Rect) {
    let area = Rect { x: whole.x + 1, width: whole.width.saturating_sub(2), ..whole };
    if area.width < 20 || area.height < 4 {
        text(buffer, whole, whole.x, whole.y, &format!("{:.0} GiB free", view.volume.free), view.theme.ink);
        return;
    }
    heading(buffer, area, area.y, "DISK", view.note, bold(view.theme.ink), view.theme.muted);
    let speed = rate(view.samples);
    let scale = if area.height >= 34 && area.width >= 70 { 2 } else { 1 };
    let head = Rect { y: area.y + 2, height: if scale == 2 { 5 } else { 3 }, ..area }.intersection(area);
    let end = hero(view, buffer, head, speed, scale);
    if area.width >= 76 {
        let x = end + 4;
        chart(view, buffer, Rect { x, width: area.right().saturating_sub(x), ..head }, speed);
    }
    let body = below(area, head.bottom() + 1);
    if view.scan.folders.is_empty() {
        text(buffer, body, body.x, body.y, "Measuring folders. The map fills in as they are read.", view.theme.muted);
        return;
    }
    if area.width >= 110 {
        let left = Rect { width: body.width - SIDE - 3, ..body };
        let side = Rect { x: left.right() + 3, width: SIDE, ..body };
        let used = idle_bar(view, buffer, left);
        map(view, buffer, below(left, used + u16::from(used > left.y)));
        let used = growing(view, buffer, side, 6);
        stalest(view, buffer, below(side, used + u16::from(used > side.y)));
    } else {
        let rows = if body.height >= 26 { (body.height / 4).min(11) } else { 0 };
        let used = idle_bar(view, buffer, body);
        let main = below(body, used + u16::from(used > body.y));
        map(view, buffer, Rect { height: main.height.saturating_sub(rows + u16::from(rows > 0)), ..main });
        stalest(view, buffer, below(main, main.bottom().saturating_sub(rows)));
    }
}

/// What is left of `area` from row `y` down.
fn below(area: Rect, y: u16) -> Rect {
    let y = y.clamp(area.y, area.bottom());
    Rect { y, height: area.bottom() - y, ..area }
}

fn map(view: &View, buffer: &mut Buffer, area: Rect) {
    if area.height >= 4 {
        treemap::draw(buffer, area, view.scan, &|name| view.config.is_scratch(name), view.theme, view.now);
    }
}

fn status(free: f64, speed: Option<f64>, theme: &Theme) -> (&'static str, Color) {
    let hours = speed.filter(|s| *s < -0.5).map_or(f64::INFINITY, |s| free / -s);
    if free < 50.0 || hours < 3.0 {
        ("▲ CRITICAL", theme.critical)
    } else if free < 150.0 || hours < 12.0 {
        ("◆ LOW", theme.warn)
    } else {
        ("● HEALTHY", theme.good)
    }
}

/// Rows of three-pixel-wide digits.
fn glyph(character: char) -> &'static [&'static str; 5] {
    match character {
        '0' => &["###", "# #", "# #", "# #", "###"],
        '1' => &[" # ", "## ", " # ", " # ", "###"],
        '2' => &["###", "  #", "###", "#  ", "###"],
        '3' => &["###", "  #", "###", "  #", "###"],
        '4' => &["# #", "# #", "###", "  #", "  #"],
        '5' => &["###", "#  ", "###", "  #", "###"],
        '6' => &["###", "#  ", "###", "# #", "###"],
        '7' => &["###", "  #", "  #", " # ", " # "],
        '8' => &["###", "# #", "###", "# #", "###"],
        '9' => &["###", "# #", "###", "  #", "###"],
        _ => &[" ", " ", " ", " ", "#"],
    }
}

/// The free space in large digits, with what it means beside them. Returns the column where it ends.
fn hero(view: &View, buffer: &mut Buffer, area: Rect, speed: Option<f64>, scale: usize) -> u16 {
    let theme = view.theme;
    let free = view.volume.free;
    let (word, color) = status(free, speed, theme);
    let value = if free >= 9.95 { format!("{free:.0}") } else { format!("{free:.1}") };
    let glyphs: Vec<_> = value.chars().map(glyph).collect();
    let width = (glyphs.iter().map(|g| g[0].len() + 1).sum::<usize>() - 1) * scale;
    let mut pixels = Pixels::new(width as u16, area.height);
    let light = mix(color, Color::Rgb(255, 255, 255), 0.35);
    let mut left = 0;
    for rows in glyphs {
        for (y, row) in rows.iter().enumerate() {
            for (x, _) in row.bytes().enumerate().filter(|(_, b)| *b == b'#') {
                for (dx, dy) in (0..scale).flat_map(|dx| (0..scale).map(move |dy| (dx, dy))) {
                    let y = y * scale + dy;
                    pixels.set(left + x * scale + dx, y, mix(light, color, y as f64 / (5 * scale - 1) as f64));
                }
            }
        }
        left += (rows[0].len() + 1) * scale;
    }
    pixels.draw(buffer, Rect { width: (width as u16).min(area.width), ..area });

    let (until, until_style, pace) = match speed {
        None => ("measuring the rate…".to_owned(), theme.muted.into(), "needs 5 minutes of readings".to_owned()),
        Some(s) if s < -0.5 => {
            let pace = if s <= -1.0 { format!("losing {:.0} GiB an hour", -s) } else { "losing under 1 GiB an hour".to_owned() };
            (format!("full in about {}", span(free / -s * 3600.0)), bold(color), pace)
        }
        Some(s) => {
            let pace = if s >= 1.0 { format!("gaining {s:.0} GiB an hour") } else { "holding steady".to_owned() };
            ("not filling up".to_owned(), bold(theme.muted), pace)
        }
    };
    let (x, y) = (area.x + width as u16 + 3, area.y);
    let after = text(buffer, area, x, y, "GiB free  ", bold(theme.ink));
    let mut end = text(buffer, area, after, y, word, bold(color));
    end = end.max(text(buffer, area, x, y + 1, &until, until_style));
    end = end.max(text(buffer, area, x, y + 2, &pace, theme.muted));
    end.max(text(buffer, area, x, y + 3, &format!("of {}", amount(view.volume.total)), theme.muted))
}

fn nice_top(value: f64) -> f64 {
    let step = 10f64.powf(value.max(1.0).log10().floor());
    [1.0, 1.5, 2.0, 3.0, 4.0, 5.0, 6.0, 8.0].iter().map(|m| m * step).find(|top| *top >= value).unwrap_or(step * 10.0)
}

/// Free space over time from zero, then a dotted projection of the current rate past `now`.
fn chart(view: &View, buffer: &mut Buffer, area: Rect, speed: Option<f64>) {
    let theme = view.theme;
    let (Some(first), Some(last)) = (view.samples.first(), view.samples.last()) else { return };
    if area.width < GUTTER + 20 || area.height < 3 {
        return;
    }
    let (rows, columns) = (area.height - 1, area.width - GUTTER);
    let falling = speed.filter(|s| *s < -0.5);
    let past = if falling.is_some() { columns * 2 / 3 } else { columns };
    let covered = (view.now - first.at).max(120.0);
    let each = covered / f64::from(past);
    let top = nice_top(view.samples.iter().map(|s| s.free).fold(0.0, f64::max) * 1.02);

    let mut sums = vec![(0.0, 0u32); usize::from(past)];
    for sample in view.samples {
        let column = ((sample.at - (view.now - covered)) / each).clamp(0.0, f64::from(past - 1)) as usize;
        sums[column] = (sums[column].0 + sample.free, sums[column].1 + 1);
    }
    let mut values: Vec<Option<f64>> = sums.iter().map(|(sum, n)| (*n > 0).then(|| sum / f64::from(*n))).collect();
    // Bridge only the gaps between ordinary readings. A longer gap means nothing was recorded.
    if each < 3.0 * SAMPLE_EVERY {
        for column in 1..values.len() {
            values[column] = values[column].or(values[column - 1]);
        }
    }
    let plot = area.x + GUTTER;
    for row in 0..rows {
        let (y, up) = (area.y + row, rows - 1 - row);
        let tick = match row {
            0 => format!("{top:.0}"),
            _ if up == 0 => "0".to_owned(),
            _ if row == rows / 2 && rows >= 5 => format!("{:.0}", top / 2.0),
            _ => String::new(),
        };
        if !tick.is_empty() {
            text(buffer, area, area.x, y, &format!("{tick:>4}"), theme.muted);
            text(buffer, area, plot - 1, y, "│", theme.track);
        }
        let shade = mix(theme.area_base, theme.area_top, f64::from(up) / f64::from((rows - 1).max(1)));
        for (column, value) in values.iter().enumerate() {
            let Some(value) = value else { continue };
            let level = (value / top * f64::from(rows) * 8.0).round().max(1.0) as i32 - i32::from(up) * 8;
            if level > 0 {
                let block = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"][level.min(8) as usize - 1];
                text(buffer, area, plot + column as u16, y, block, shade);
            }
        }
        for step in 0..falling.map_or(0, |_| columns - past) {
            let ahead = last.free + falling.unwrap_or(0.0) * f64::from(step + 1) * each / 3600.0;
            let dot = (ahead / top * f64::from(rows) * 4.0) as i32 - i32::from(up) * 4;
            if ahead > 0.0 && (0..4).contains(&dot) {
                text(buffer, area, plot + past + step, y, ["⣀", "⠤", "⠒", "⠉"][dot as usize], status(last.free, speed, theme).1);
            }
        }
    }
    let axis = area.y + rows;
    text(buffer, area, plot, axis, &format!("{} ago", span(covered)), theme.muted);
    text(buffer, area, plot + past - 3, axis, "now", bold(theme.ink));
    if falling.is_some() && columns - past >= 13 {
        right(buffer, area, axis, "projected", status(last.free, speed, theme).1);
    }
}

fn idle(view: &View, folder: &Folder) -> Idle {
    Idle::of(view.scan.in_use.contains(&folder.path), view.now - folder.newest)
}

/// Scratch space split by idle time. Also the map's legend. Returns the row after it.
fn idle_bar(view: &View, buffer: &mut Buffer, area: Rect) -> u16 {
    let theme = view.theme;
    let mut sizes = Idle::ALL.map(|step| (step, 0.0));
    for folder in view.scan.folders.iter().filter(|f| view.config.is_scratch(&f.area)) {
        sizes[idle(view, folder) as usize].1 += folder.size as f64 / GIB;
    }
    let total: f64 = sizes.iter().map(|s| s.1).sum();
    if total < 0.25 || area.height < 3 {
        return area.y;
    }
    let stale: f64 = sizes.iter().filter(|(step, _)| *step >= Idle::Days).map(|s| s.1).sum();
    let title = format!("SCRATCH {}", amount(total));
    heading(buffer, area, area.y, &title, &format!("{} idle for more than a day", amount(stale)), bold(theme.ink), theme.muted);
    let shown: Vec<(Idle, f64)> = sizes.into_iter().filter(|(_, size)| *size >= 0.05).collect();
    let space = f64::from(area.width) - shown.len() as f64 + 1.0;
    let (mut x, mut so_far) = (area.x, 0.0);
    for (index, (step, size)) in shown.iter().enumerate() {
        so_far += size;
        let end = area.x + index as u16 + (so_far / shown.iter().map(|s| s.1).sum::<f64>() * space).round() as u16;
        let width = usize::from(end.saturating_sub(x).max(1));
        x = text(buffer, area, x, area.y + 1, &"█".repeat(width), theme.idle(*step)) + 1;
    }
    let (mut x, mut y) = (area.x, area.y + 2);
    for (step, size) in shown {
        let label = format!(" {} {}", step.label(), amount(size));
        if x > area.x && usize::from(x) + label.len() + 1 > usize::from(area.right()) {
            (x, y) = (area.x, y + 1);
        }
        let after = text(buffer, area, x, y, "■", theme.idle(step));
        x = text(buffer, area, after, y, &label, theme.ink) + 3;
    }
    (y + 1).min(area.bottom())
}

/// What grew most since the scan before. Returns the row after it.
fn growing(view: &View, buffer: &mut Buffer, area: Rect, most: usize) -> u16 {
    let (scan, theme) = (view.scan, view.theme);
    if scan.before.is_empty() {
        return area.y;
    }
    let grown = |f: &Folder| (f.size as f64 - scan.before.get(&f.path).copied().unwrap_or(0) as f64) / GIB;
    let mut changes: Vec<(f64, &Folder)> = scan.folders.iter().map(|f| (grown(f), f)).filter(|(g, _)| *g > 0.25).collect();
    changes.sort_by(|a, b| b.0.total_cmp(&a.0));
    if changes.is_empty() {
        return area.y;
    }
    let note = format!("in {}", span(scan.finished - scan.before_finished));
    heading(buffer, area, area.y, "GROWING", &note, bold(theme.ink), theme.muted);
    let rows = below(area, area.y + 1).rows().zip(changes.into_iter().take(most));
    let mut end = area.y + 1;
    for (row, (size, folder)) in rows {
        let x = text(buffer, row, row.x, row.y, "▲ ", theme.critical);
        text(buffer, row, x, row.y, &clip(&folder.name, usize::from(row.width.saturating_sub(14))), theme.ink);
        right(buffer, row, row.y, &format!("+{}", amount(size)), theme.ink);
        end = row.bottom();
    }
    end
}

/// The biggest scratch folders that nothing runs in and nothing has written to for 12 hours.
fn stalest(view: &View, buffer: &mut Buffer, area: Rect) {
    let theme = view.theme;
    let mut quiet: Vec<&Folder> = view
        .scan
        .folders
        .iter()
        .filter(|f| view.config.is_scratch(&f.area) && idle(view, f) != Idle::InUse && view.now - f.newest > 12.0 * 3600.0)
        .collect();
    if quiet.is_empty() || area.height < 2 {
        return;
    }
    quiet.sort_by_key(|f| std::cmp::Reverse(f.size));
    heading(buffer, area, area.y, "BIGGEST IDLE", "size   idle   build", bold(theme.ink), theme.muted);
    for (row, folder) in below(area, area.y + 1).rows().zip(quiet) {
        let x = text(buffer, row, row.x, row.y, "■ ", theme.idle(idle(view, folder)));
        text(buffer, row, x, row.y, &clip(&folder.name, usize::from(row.width.saturating_sub(23))), theme.ink);
        let time = span(view.now - folder.newest);
        let time = time.split(' ').next().unwrap_or_default();
        let build = folder.build_size() as f64 / folder.size.max(1) as f64 * 100.0;
        let columns = Rect { width: row.width.saturating_sub(12), ..row };
        right(buffer, columns, row.y, &amount(folder.size as f64 / GIB), bold(theme.ink));
        right(buffer, row, row.y, &format!("{time:>5}{build:>6.0}%"), theme.muted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ThemeName;
    use crate::scan::{Build, BuildKind};
    use std::path::{Path, PathBuf};

    fn folder(index: usize, area: &str, gib: f64, idle_hours: f64) -> Folder {
        let path = PathBuf::from(format!("/{area}/{index}"));
        let size = (gib * GIB) as u64;
        let builds = vec![Build { kind: BuildKind::Cargo, path: path.join("target"), size: size / 2, mixed: false }];
        Folder {
            area: area.into(),
            name: format!("folder-name-{index}"),
            path,
            size,
            newest: 1e6 - idle_hours * 3600.0,
            files: 1,
            unread: false,
            builds,
        }
    }

    fn screen(scan: &Scan, samples: &[Sample], free: f64, width: u16, height: u16) -> String {
        let text = "[[area]]\nname = \"Temp\"\ninclude = []\nscratch = true\n[[area]]\nname = \"Home\"\ninclude = []\n";
        let config = Config::parse(text, Path::new("/")).unwrap();
        let theme = Theme::named(ThemeName::Light);
        let area = Rect::new(0, 0, width, height);
        let mut buffer = Buffer::empty(area);
        let volume = Volume { free, total: 1858.0 };
        draw(&View { config: &config, theme: &theme, volume, samples, scan, note: "note", now: 1e6 }, &mut buffer, area);
        area.rows().map(|r| r.columns().map(|c| buffer[(c.x, c.y)].symbol()).collect::<String>() + "\n").collect()
    }

    fn example() -> Scan {
        let mut folders: Vec<Folder> = (0..400).map(|i| folder(i, "Temp", 60.0 / (i + 1) as f64, i as f64)).collect();
        folders.extend((400..450).map(|i| folder(i, "Home", 2.0, 500.0)));
        let in_use = [folders[1].path.clone()].into();
        let before = folders.iter().map(|f| (f.path.clone(), f.size / 2)).collect();
        Scan { folders, in_use, finished: 1e6 - 60.0, took: 9.0, before, before_finished: 1e6 - 900.0 }
    }

    #[test]
    fn draws_at_every_size_without_failing() {
        let samples: Vec<Sample> =
            (0..200).map(|i| Sample { at: 1e6 - 3000.0 + i as f64 * 15.0, free: 200.0 - i as f64 / 5.0 }).collect();
        let scan = example();
        let uneven = Scan { folders: vec![folder(0, "Temp", 200.0, 1.0), folder(1, "Home", 0.1, 1.0)], ..Scan::default() };
        let tiny = Scan { folders: vec![folder(0, "Temp", 0.0, 1.0), folder(1, "Home", 0.01, 1.0)], ..Scan::default() };
        for width in (0..200).step_by(7) {
            for height in (0..70).step_by(3) {
                for (scan, samples, free) in [
                    (&scan, &samples[..], 160.0),
                    (&uneven, &samples[..9], 60.0),
                    (&tiny, &samples[..1], 0.0),
                    (&Scan::default(), &[], 1500.0),
                ] {
                    screen(scan, samples, free, width, height);
                }
            }
        }
    }

    #[test]
    fn shows_the_state_the_trend_and_the_biggest_idle_folders() {
        let samples: Vec<Sample> =
            (0..200).map(|i| Sample { at: 1e6 - 2985.0 + i as f64 * 15.0, free: 202.0 - i as f64 * 0.21 }).collect();
        let text = screen(&example(), &samples, 160.0, 170, 50);
        for wanted in [
            "◆ LOW",
            "losing 50 GiB an hour",
            "full in about 3h",
            "projected",
            "GROWING",
            "BIGGEST IDLE",
            "small folders",
            "50%",
            "TEMP ",
            "HOME 100 GiB",
        ] {
            assert!(text.contains(wanted), "{wanted:?} is missing from\n{text}");
        }
    }
}

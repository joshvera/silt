//! The map: every folder as a tile sized by the space it takes, grouped by area.

use std::collections::BTreeMap;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;

use crate::scan::Folder;
use crate::state::{GIB, Scan};
use crate::text::{amount, clip, count, folders as count_folders, span};
use crate::ui::paint::{Pixels, text};
use crate::ui::theme::{Idle, Theme, bold, on};

/// Smallest tile, in pixels, for one folder and for a group of small ones.
const FOLDER_PIXELS: f64 = 36.0;
const GROUP_PIXELS: f64 = 6.0;
const MOST_TILES: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Space {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

struct Tile {
    /// Labels to try, longest first.
    names: Vec<String>,
    /// Whether the last name may be cut. A count may not: half a number is wrong.
    cut: bool,
    note: String,
    size: f64,
    color: Color,
}

impl Tile {
    fn name(&self, room: usize) -> String {
        match self.names.iter().find(|n| n.chars().count() <= room) {
            Some(name) => name.clone(),
            None if self.cut => self.names.last().map(|n| clip(n, room)).unwrap_or_default(),
            None => String::new(),
        }
    }
}

pub fn draw(buffer: &mut Buffer, area: Rect, scan: &Scan, scratch: &dyn Fn(&str) -> bool, theme: &Theme, now: f64) {
    let mut areas: BTreeMap<&str, Vec<&Folder>> = BTreeMap::new();
    for folder in &scan.folders {
        areas.entry(&folder.area).or_default().push(folder);
    }
    let size = |folders: &[&Folder]| folders.iter().map(|f| f.size as f64 / GIB).sum::<f64>();
    let mut areas: Vec<(f64, &str, Vec<&Folder>)> = areas.into_iter().map(|(name, f)| (size(&f), name, f)).collect();
    areas.retain(|(total, ..)| *total >= 0.1);
    areas.sort_by(|a, b| b.0.total_cmp(&a.0));
    let whole = Space { x: 0.0, y: 0.0, w: f64::from(area.width) + 1.0, h: f64::from(area.height) * 2.0 };
    let density = whole.w * whole.h / areas.iter().map(|a| a.0).sum::<f64>();
    let totals: Vec<f64> = areas.iter().map(|a| a.0).collect();

    let mut placed: Vec<(Space, Tile)> = Vec::new();
    let mut titles = Vec::new();
    for (space, (total, name, mut folders)) in squarify(&totals, whole).into_iter().zip(areas) {
        let room = ((space.x + space.w).round() as usize).saturating_sub(space.x.round() as usize + 1);
        if room < 8 || space.h < 6.0 {
            placed.push((
                space,
                Tile { names: vec![name.to_owned()], cut: true, note: String::new(), size: total, color: theme.plain },
            ));
            continue;
        }
        let row = (space.y / 2.0).round();
        titles.push((space.x.round() as u16, row as u16, room, name, total, folders.len()));
        let top = row * 2.0 + 2.0;
        let inner = Space { y: top, h: space.y + space.h - top, ..space };
        folders.sort_by_key(|f| std::cmp::Reverse(f.size));
        let mut tiles = tiles(&folders, scan, scratch(name), theme, density, now);
        tiles.sort_by(|a, b| b.size.total_cmp(&a.size));
        let sizes: Vec<f64> = tiles.iter().map(|t| t.size).collect();
        placed.extend(squarify(&sizes, inner).into_iter().zip(tiles));
    }

    let mut pixels = Pixels::new(area.width, area.height);
    for (space, tile) in &placed {
        let (x0, x1, y0, y1) = edges(space);
        for y in y0..y1 {
            for x in x0..x1 {
                pixels.set(x, y, tile.color);
            }
        }
    }
    pixels.draw(buffer, area);
    for (space, tile) in &placed {
        label(buffer, area, space, tile);
    }
    for (x, y, room, name, total, folders) in titles {
        let (x, y) = (area.x + x, area.y + y);
        let title = format!("{} {}", name.to_uppercase(), amount(total));
        let end = text(buffer, area, x, y, &clip(&title, room), bold(theme.ink));
        let extra = format!("  {}", count_folders(folders));
        if title.chars().count() + extra.len() <= room {
            text(buffer, area, end, y, &extra, theme.muted);
        }
    }
}

fn tiles(folders: &[&Folder], scan: &Scan, scratch: bool, theme: &Theme, density: f64, now: f64) -> Vec<Tile> {
    let step = |f: &Folder| scratch.then(|| Idle::of(scan.in_use.contains(&f.path), now - f.newest));
    let color = |step: Option<Idle>| step.map_or(theme.plain, |s| theme.idle(s));
    let gib = |f: &Folder| f.size as f64 / GIB;
    let large = folders.iter().take(MOST_TILES).take_while(|f| gib(f) * density >= FOLDER_PIXELS).count();
    let (shown, rest) = folders.split_at(large);
    let mut tiles: Vec<Tile> = shown
        .iter()
        .map(|f| {
            let note = match step(f) {
                None => String::new(),
                Some(Idle::InUse) => "in use".to_owned(),
                Some(_) => format!("idle {}", span(now - f.newest)),
            };
            Tile { names: vec![f.name.clone()], cut: true, note, size: gib(f), color: color(step(f)) }
        })
        .collect();
    // Folders too small for their own tile are grouped by how stale they are, so they still show.
    let mut groups: BTreeMap<Option<Idle>, (usize, f64)> = BTreeMap::new();
    for folder in rest {
        let group = groups.entry(step(folder)).or_default();
        *group = (group.0 + 1, group.1 + gib(folder));
    }
    for (step, (members, size)) in groups {
        if size * density < GROUP_PIXELS {
            continue;
        }
        let members = count(members);
        let note = match step {
            None => String::new(),
            Some(Idle::InUse) => "in use".to_owned(),
            Some(step) => format!("idle {}", step.label()),
        };
        let names = vec![
            format!("{members} small folders"),
            format!("{members} folders"),
            format!("{members} more"),
            format!("+{members}"),
        ];
        tiles.push(Tile { names, cut: false, note, size, color: color(step) });
    }
    tiles
}

/// Pixel edges, leaving one pixel between neighbors.
fn edges(space: &Space) -> (usize, usize, usize, usize) {
    let end = |v: f64| (v.round() as usize).saturating_sub(1);
    (space.x.round() as usize, end(space.x + space.w), space.y.round() as usize, end(space.y + space.h))
}

fn label(buffer: &mut Buffer, area: Rect, space: &Space, tile: &Tile) {
    let (x0, x1, y0, y1) = edges(space);
    // Text needs whole cells of the tile's color behind it.
    let (first, last) = (y0.div_ceil(2), y1 / 2);
    let (rows, room) = (last.saturating_sub(first), x1.saturating_sub(x0 + 2));
    if room < 4 || rows < 1 {
        return;
    }
    let ink = on(tile.color);
    let size = amount(tile.size);
    let x = area.x + x0 as u16 + 1;
    let y = area.y + first as u16;
    if rows == 1 {
        if room >= size.len() + 7 {
            text(buffer, area, x, y, &format!("{} {size}", tile.name(room - size.len() - 1)), ink);
        } else if room >= size.len() {
            text(buffer, area, x, y, &size, ink);
        }
        return;
    }
    let y = y + u16::from(rows >= 5);
    text(buffer, area, x, y, &tile.name(room), bold(ink));
    if room >= size.len() {
        text(buffer, area, x, y + 1, &size, ink);
    }
    if rows >= 3 && room >= tile.note.len() {
        text(buffer, area, x, y + 2, &tile.note, ink);
    }
}

/// Lays out descending sizes as near-square rectangles that fill the space.
fn squarify(sizes: &[f64], space: Space) -> Vec<Space> {
    let total: f64 = sizes.iter().sum();
    if total <= 0.0 || space.w <= 0.0 || space.h <= 0.0 {
        return Vec::new();
    }
    let scale = space.w * space.h / total;
    let mut left = space;
    let mut rest = sizes;
    let mut placed = Vec::with_capacity(sizes.len());
    while let Some(largest) = rest.first() {
        let side = left.w.min(left.h);
        // Grow the row while its worst tile keeps getting squarer.
        let (mut taken, mut row, mut best) = (0, 0.0, f64::INFINITY);
        for size in rest {
            let grown = row + size * scale;
            let square = side * side;
            let worst = (square * largest * scale / (grown * grown)).max(grown * grown / (square * size * scale));
            if taken > 0 && worst > best {
                break;
            }
            (taken, row, best) = (taken + 1, grown, worst);
        }
        let wide = left.w >= left.h;
        let thick = if side > 0.0 { row / side } else { 0.0 };
        let mut offset = 0.0;
        for size in &rest[..taken] {
            let length = if thick > 0.0 { size * scale / thick } else { 0.0 };
            placed.push(if wide {
                Space { x: left.x, y: left.y + offset, w: thick, h: length }
            } else {
                Space { x: left.x + offset, y: left.y, w: length, h: thick }
            });
            offset += length;
        }
        left = if wide {
            Space { x: left.x + thick, w: (left.w - thick).max(0.0), ..left }
        } else {
            Space { y: left.y + thick, h: (left.h - thick).max(0.0), ..left }
        };
        rest = &rest[taken..];
    }
    placed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_fill_the_space_in_proportion() {
        let sizes = [60.0, 25.0, 9.0, 4.0, 1.5, 0.5];
        let space = Space { x: 3.0, y: 2.0, w: 80.0, h: 30.0 };
        let placed = squarify(&sizes, space);
        assert_eq!(placed.len(), sizes.len());
        for (size, tile) in sizes.iter().zip(&placed) {
            assert!((tile.w * tile.h - size * 24.0).abs() < 1e-6);
            assert!(tile.x >= 3.0 && tile.y >= 2.0 && tile.x + tile.w <= 83.0 + 1e-6 && tile.y + tile.h <= 32.0 + 1e-6);
        }
        assert!(squarify(&[], space).is_empty());
    }

    #[test]
    fn a_count_is_never_cut() {
        let names = ["1,726 small folders", "1,726 folders", "+1,726"].map(String::from).to_vec();
        let tile = Tile { names, cut: false, note: String::new(), size: 1.0, color: Color::Reset };
        assert_eq!(
            [tile.name(19), tile.name(18), tile.name(6), tile.name(5)],
            ["1,726 small folders", "1,726 folders", "+1,726", ""]
        );
    }
}

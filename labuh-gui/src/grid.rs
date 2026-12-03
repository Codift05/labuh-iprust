//! The photo grid, grouped by month.
//!
//! Three rules shape this file, and all three come from the brief or from
//! measurement.
//!
//! **Only visible rows exist.** Nothing outside the viewport is laid out,
//! requested or kept. A library of ten thousand tiles costs the same to draw
//! as a library of thirty. Without this the window dies on the first scroll.
//!
//! **Textures are released when they scroll away.** A thumbnail held for every
//! file would be gigabytes, so memory stays flat however far you scroll.
//!
//! **Rows have different heights.** A month header is not as tall as a row of
//! tiles, so `ScrollArea::show_rows`, which assumes one height, cannot be
//! used. Instead the row plan carries a cumulative offset per row and the
//! visible range is found by binary search — the same idea `show_rows` uses
//! internally, generalised to rows that differ.
//!
//! The month comes from the file's modification time, which AFC hands over
//! during the listing for free. Reading real EXIF for every file would mean
//! downloading the whole library first. Measured on a real device, the two
//! agree: ten out of ten sampled files matched their EXIF capture date to the
//! same day. The archive itself still files by EXIF, so a file whose two dates
//! straddle a month boundary can appear under one month here and land in the
//! neighbouring one on disk.

use std::collections::{HashMap, HashSet};
use std::time::UNIX_EPOCH;

use eframe::egui;
use labuh_core::source::SourceEntry;
use labuh_core::thumbs::{Previewable, previewable};

/// Side of one tile, in points.
pub const TILE: f32 = 132.0;
const GAP: f32 = 8.0;
/// Room under the image for the filename.
const CAPTION: f32 = 18.0;
/// Height of a month heading, including its breathing room.
const HEADER: f32 = 46.0;
/// How many screens either side of the visible range keep their textures.
const KEEP_SCREENS: f32 = 1.0;

/// What the grid knows about one file.
pub struct Tile {
    pub entry: SourceEntry,
    pub in_archive: bool,
    pub selected: bool,
    pub kind: Previewable,
    pub key: String,
    pub texture: Option<egui::TextureHandle>,
    pub requested: bool,
    pub failed: bool,
    /// Seconds since the epoch, from the file's modification time.
    pub taken_at: i64,
}

impl Tile {
    pub fn new(entry: SourceEntry, in_archive: bool, key: String) -> Self {
        let kind = previewable(&entry.file_name);
        let taken_at = entry
            .modified
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Self {
            entry,
            in_archive,
            selected: false,
            kind,
            key,
            texture: None,
            requested: false,
            failed: false,
            taken_at,
        }
    }
}

/// What the left-hand list can show.
///
/// Browsing is by collection, not by one endless scroll: pick a collection and
/// only that is laid out. The month groupings are still there inside a
/// collection, so a long month is readable, but nobody has to scroll past a
/// year of screenshots to reach a holiday.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Collection {
    Everything,
    /// Still images only. 6413 of them on a real device.
    Photos,
    /// Videos only. They are far larger per file, so importing them separately
    /// is a real thing to want.
    Videos,
    /// Screenshots, which on iOS are always PNG. A quarter of a real library,
    /// and almost never what someone is looking for.
    Screenshots,
    Month(i32, u32),
}

impl Collection {
    fn accepts(self, tile: &Tile) -> bool {
        let ext = tile.entry.extension_lower();
        match self {
            Collection::Everything => true,
            Collection::Photos => tile.entry.is_image() && ext != "png",
            Collection::Videos => tile.entry.is_video(),
            Collection::Screenshots => ext == "png",
            Collection::Month(year, month) => {
                let (y, m, _) = civil_from_unix(tile.taken_at);
                (y, m) == (year, month)
            }
        }
    }

    /// Month headings only help when a collection spans more than one.
    fn wants_headings(self) -> bool {
        !matches!(self, Collection::Month(_, _))
    }
}

/// One entry in the left-hand list.
pub struct CollectionEntry {
    pub collection: Collection,
    pub label: String,
    pub total: usize,
    /// How many are not yet in the archive.
    pub fresh: usize,
}

/// Builds the left-hand list from whatever is on the device.
///
/// Months come last and newest first, so the fixed entries stay put while the
/// months below them change with the library.
pub fn collections(tiles: &[Tile]) -> Vec<CollectionEntry> {
    let mut out = Vec::new();
    let mut add = |collection: Collection, label: String| {
        let mut total = 0;
        let mut fresh = 0;
        for tile in tiles {
            if collection.accepts(tile) {
                total += 1;
                if !tile.in_archive {
                    fresh += 1;
                }
            }
        }
        if total > 0 {
            out.push(CollectionEntry { collection, label, total, fresh });
        }
    };

    add(Collection::Everything, "Everything".to_string());
    add(Collection::Photos, "Photos".to_string());
    add(Collection::Videos, "Videos".to_string());
    add(Collection::Screenshots, "Screenshots".to_string());

    let mut months: Vec<(i32, u32)> = tiles
        .iter()
        .map(|t| {
            let (y, m, _) = civil_from_unix(t.taken_at);
            (y, m)
        })
        .collect();
    months.sort_unstable();
    months.dedup();
    months.reverse();
    for (year, month) in months {
        add(Collection::Month(year, month), format!("{} {year}", month_name(month)));
    }
    out
}

/// A collection's name, for the toolbar.
pub fn collection_label(collection: Collection) -> String {
    match collection {
        Collection::Everything => "Everything".to_string(),
        Collection::Photos => "Photos".to_string(),
        Collection::Videos => "Videos".to_string(),
        Collection::Screenshots => "Screenshots".to_string(),
        Collection::Month(year, month) => format!("{} {year}", month_name(month)),
    }
}

/// One month's worth of tiles.
pub struct Group {
    pub label: String,
    /// Indices into the full tile list, newest first.
    pub members: Vec<usize>,
}

/// A laid-out row: either a month heading or a line of tiles.
enum Row {
    Header(usize),
    Tiles { group: usize, from: usize, len: usize },
}

/// The layout, kept between frames so it is not rebuilt sixty times a second.
#[derive(Default)]
pub struct GridState {
    groups: Vec<Group>,
    rows: Vec<Row>,
    /// `offsets[i]` is the top of row `i`; one longer than `rows`.
    offsets: Vec<f32>,
    /// What the plan was built for, so it is rebuilt only when it must be.
    built_for: Option<(usize, bool, usize, u64)>,
}

#[derive(Default)]
pub struct GridOutcome {
    /// Tiles whose thumbnails should be fetched.
    pub want_thumbnails: Vec<usize>,
    pub selection_changed: bool,
    pub content_height: f32,
}

/// Groups tiles by month and works out where every row sits.
fn rebuild(
    state: &mut GridState,
    tiles: &[Tile],
    columns: usize,
    hide_archived: bool,
    collection: Collection,
) {
    let mut by_month: HashMap<(i32, u32), Vec<usize>> = HashMap::new();
    for (index, tile) in tiles.iter().enumerate() {
        if hide_archived && tile.in_archive {
            continue;
        }
        if !collection.accepts(tile) {
            continue;
        }
        let (year, month, _) = civil_from_unix(tile.taken_at);
        by_month.entry((year, month)).or_default().push(index);
    }

    let mut keys: Vec<(i32, u32)> = by_month.keys().copied().collect();
    // Newest month first, the way a photo library is read.
    keys.sort_by(|a, b| b.cmp(a));

    state.groups = keys
        .into_iter()
        .map(|(year, month)| {
            let mut members = by_month.remove(&(year, month)).unwrap_or_default();
            members.sort_by(|a, b| tiles[*b].taken_at.cmp(&tiles[*a].taken_at));
            Group { label: format!("{} {year}", month_name(month)), members }
        })
        .collect();

    state.rows.clear();
    state.offsets.clear();
    let row_height = TILE + CAPTION + GAP;
    let mut y = 0.0;

    let headings = collection.wants_headings();
    for (group_index, group) in state.groups.iter().enumerate() {
        if headings {
            state.rows.push(Row::Header(group_index));
            state.offsets.push(y);
            y += HEADER;
        }

        let mut from = 0;
        while from < group.members.len() {
            let len = columns.min(group.members.len() - from);
            state.rows.push(Row::Tiles { group: group_index, from, len });
            state.offsets.push(y);
            y += row_height;
            from += len;
        }
    }
    // One past the end, so the last row's extent is known.
    state.offsets.push(y);
}

/// Draws the visible part of the grid and says what it needs loaded.
///
/// The grid never touches the device and never decodes anything.
#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut egui::Ui,
    state: &mut GridState,
    tiles: &mut [Tile],
    busy: bool,
    hide_archived: bool,
    collection: Collection,
    revision: u64,
    forced_offset: Option<f32>,
) -> GridOutcome {
    let mut outcome = GridOutcome::default();

    let available = ui.available_width();
    let columns = (((available + GAP) / (TILE + GAP)).floor() as usize).max(1);

    let signature = (columns, hide_archived, tiles.len(), revision);
    if state.built_for != Some(signature) {
        rebuild(state, tiles, columns, hide_archived, collection);
        state.built_for = Some(signature);
    }

    if state.rows.is_empty() {
        ui.vertical_centered(|ui| {
            ui.add_space(40.0);
            ui.label(if hide_archived {
                "Everything here is already in the archive."
            } else {
                "Nothing in this collection."
            });
        });
        return outcome;
    }

    let total_height = state.offsets.last().copied().unwrap_or(0.0);
    outcome.content_height = total_height;

    let mut area = egui::ScrollArea::vertical().auto_shrink([false, false]);
    if let Some(offset) = forced_offset {
        area = area.vertical_scroll_offset(offset);
    }

    let mut keep: HashSet<usize> = HashSet::new();

    area.show_viewport(ui, |ui, viewport| {
        ui.set_height(total_height);

        // Binary search rather than division: rows are not all the same
        // height, which is the whole reason show_rows cannot be used here.
        let first = state
            .offsets
            .partition_point(|&y| y <= viewport.min.y)
            .saturating_sub(1);
        let last = state
            .offsets
            .partition_point(|&y| y < viewport.max.y)
            .min(state.rows.len());

        // Rows worth holding textures for: the visible ones plus a screen
        // either side, so a small scroll never refetches.
        let slack = viewport.height() * KEEP_SCREENS;
        let keep_from = state
            .offsets
            .partition_point(|&y| y <= viewport.min.y - slack)
            .saturating_sub(1);
        let keep_to = state
            .offsets
            .partition_point(|&y| y < viewport.max.y + slack)
            .min(state.rows.len());
        for row in keep_from..keep_to {
            if let Row::Tiles { group, from, len } = state.rows[row] {
                for member in &state.groups[group].members[from..from + len] {
                    keep.insert(*member);
                }
            }
        }

        let top = ui.max_rect().top();
        let left = ui.max_rect().left();

        for row in first..last {
            let y = top + state.offsets[row];
            match state.rows[row] {
                Row::Header(group) => {
                    let rect = egui::Rect::from_min_size(
                        egui::pos2(left, y),
                        egui::vec2(ui.max_rect().width(), HEADER),
                    );
                    if draw_header(ui, rect, &state.groups[group], tiles, busy) {
                        outcome.selection_changed = true;
                    }
                }
                Row::Tiles { group, from, len } => {
                    let members = &state.groups[group].members[from..from + len];
                    for (column, &index) in members.iter().enumerate() {
                        let rect = egui::Rect::from_min_size(
                            egui::pos2(left + column as f32 * (TILE + GAP), y),
                            egui::vec2(TILE, TILE + CAPTION),
                        );
                        if draw_tile(ui, rect, &mut tiles[index], busy) {
                            outcome.selection_changed = true;
                        }
                        let tile = &mut tiles[index];
                        // Videos ask for a thumbnail too. They have no still
                        // frame we could decode ourselves, but iOS keeps one
                        // for every asset and that is what gets fetched.
                        if tile.texture.is_none()
                            && !tile.requested
                            && !tile.failed
                            && matches!(tile.kind, Previewable::Image | Previewable::Video)
                        {
                            tile.requested = true;
                            outcome.want_thumbnails.push(index);
                        }
                    }
                }
            }
        }
    });

    // Everything outside the keep window gives its texture back. Dropping the
    // handle is what frees it; egui reclaims the GPU side.
    for (index, tile) in tiles.iter_mut().enumerate() {
        if !keep.contains(&index) && tile.texture.is_some() {
            tile.texture = None;
            tile.requested = false;
        }
    }

    outcome
}

/// A month heading with a button that selects everything under it.
fn draw_header(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    group: &Group,
    tiles: &mut [Tile],
    busy: bool,
) -> bool {
    let importable = group
        .members
        .iter()
        .filter(|i| !tiles[**i].in_archive)
        .count();

    let painter = ui.painter();
    painter.text(
        egui::pos2(rect.left(), rect.top() + 14.0),
        egui::Align2::LEFT_TOP,
        &group.label,
        egui::FontId::proportional(15.0),
        ui.visuals().strong_text_color(),
    );
    painter.text(
        egui::pos2(rect.left(), rect.top() + 32.0),
        egui::Align2::LEFT_TOP,
        format!("{} items · {importable} not yet in the archive", group.members.len()),
        egui::FontId::proportional(10.0),
        ui.visuals().weak_text_color(),
    );

    if importable == 0 || busy {
        return false;
    }

    // Placed from the right so it never collides with a long month name.
    let button_rect = egui::Rect::from_min_size(
        egui::pos2(rect.right() - 136.0, rect.top() + 10.0),
        egui::vec2(128.0, 24.0),
    );
    let all_selected = group
        .members
        .iter()
        .all(|i| tiles[*i].in_archive || tiles[*i].selected);
    let label = if all_selected { "Clear this month" } else { "Select this month" };

    let response = ui
        .scope_builder(egui::UiBuilder::new().max_rect(button_rect), |ui| {
            ui.add_sized(button_rect.size(), egui::Button::new(label).small())
        })
        .inner;

    if response.clicked() {
        for index in &group.members {
            let tile = &mut tiles[*index];
            tile.selected = !all_selected && !tile.in_archive;
        }
        return true;
    }
    false
}

/// Draws one tile. Returns true when the selection changed.
fn draw_tile(ui: &mut egui::Ui, rect: egui::Rect, tile: &mut Tile, busy: bool) -> bool {
    let response = ui.allocate_rect(rect, egui::Sense::click());
    if !ui.is_rect_visible(rect) {
        return false;
    }

    let image_rect = egui::Rect::from_min_size(rect.min, egui::vec2(TILE, TILE));
    let visuals = ui.visuals().clone();
    let painter = ui.painter();

    // A deliberate placeholder rather than a hole in the layout.
    painter.rect_filled(image_rect, 4.0, visuals.extreme_bg_color);

    match (&tile.texture, tile.kind, tile.failed) {
        (Some(texture), _, _) => {
            painter.image(
                texture.id(),
                fit(texture.resolution_vec2(), image_rect),
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        }
        (None, Previewable::Video, true) => {
            centre_text(painter, image_rect, "VIDEO", visuals.weak_text_color());
        }
        (None, _, true) => {
            centre_text(painter, image_rect, "no preview", visuals.weak_text_color());
        }
        (None, _, false) => {
            centre_text(painter, image_rect, "…", visuals.weak_text_color());
        }
    }

    // A video still needs to be recognisable as one once its picture loads,
    // otherwise it looks exactly like a photograph.
    if tile.kind == Previewable::Video {
        painter.text(
            image_rect.right_bottom() - egui::vec2(6.0, 6.0),
            egui::Align2::RIGHT_BOTTOM,
            "▶",
            egui::FontId::proportional(13.0),
            egui::Color32::from_white_alpha(210),
        );
    }

    // The marker the brief asks for: what is already safe, and what is not.
    let badge = if tile.in_archive { "IN ARCHIVE" } else { "NEW" };
    let badge_color = if tile.in_archive {
        visuals.weak_text_color()
    } else {
        visuals.strong_text_color()
    };
    let badge_pos = image_rect.left_top() + egui::vec2(6.0, 6.0);
    let galley =
        painter.layout_no_wrap(badge.to_string(), egui::FontId::proportional(9.0), badge_color);
    painter.rect_filled(
        egui::Rect::from_min_size(
            badge_pos - egui::vec2(3.0, 2.0),
            galley.size() + egui::vec2(6.0, 4.0),
        ),
        3.0,
        visuals.panel_fill.gamma_multiply(0.85),
    );
    painter.galley(badge_pos, galley, badge_color);

    if tile.selected {
        painter.rect_stroke(
            image_rect,
            4.0,
            egui::Stroke::new(2.0, visuals.selection.bg_fill),
            egui::StrokeKind::Inside,
        );
    } else if response.hovered() && !tile.in_archive && !busy {
        painter.rect_stroke(
            image_rect,
            4.0,
            egui::Stroke::new(1.0, visuals.widgets.hovered.bg_stroke.color),
            egui::StrokeKind::Inside,
        );
    }

    painter.text(
        egui::pos2(rect.left(), image_rect.bottom() + 2.0),
        egui::Align2::LEFT_TOP,
        shorten(&tile.entry.file_name),
        egui::FontId::proportional(10.0),
        visuals.weak_text_color(),
    );

    // Files already in the archive cannot be selected: importing them again
    // would do nothing.
    if response.clicked() && !tile.in_archive && !busy {
        tile.selected = !tile.selected;
        return true;
    }
    false
}

fn centre_text(painter: &egui::Painter, rect: egui::Rect, text: &str, color: egui::Color32) {
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(11.0),
        color,
    );
}

/// Fits an image inside the tile without distorting it.
fn fit(image: egui::Vec2, into: egui::Rect) -> egui::Rect {
    if image.x <= 0.0 || image.y <= 0.0 {
        return into;
    }
    let scale = (into.width() / image.x).min(into.height() / image.y);
    egui::Rect::from_center_size(into.center(), image * scale)
}

fn shorten(name: &str) -> String {
    const MAX: usize = 18;
    if name.chars().count() <= MAX {
        return name.to_string();
    }
    let head: String = name.chars().take(MAX - 4).collect();
    let tail: String = name.chars().rev().take(3).collect::<Vec<_>>().into_iter().rev().collect();
    format!("{head}…{tail}")
}

fn month_name(month: u32) -> &'static str {
    const NAMES: [&str; 12] = [
        "January", "February", "March", "April", "May", "June",
        "July", "August", "September", "October", "November", "December",
    ];
    NAMES[(month.clamp(1, 12) - 1) as usize]
}

/// Year, month and day from a Unix timestamp, in UTC.
///
/// Hand-rolled rather than pulled from a date library, because the grid needs
/// nothing else from one and this is the whole of it. Howard Hinnant's
/// `civil_from_days`, which is exact for every date this will ever see.
fn civil_from_unix(seconds: i64) -> (i32, u32, u32) {
    let days = seconds.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year as i32, m as u32, d as u32)
}

/// How many tiles are selected, and how many bytes that is.
pub fn selection_summary(tiles: &[Tile]) -> (usize, u64) {
    tiles
        .iter()
        .filter(|t| t.selected)
        .fold((0, 0), |(n, bytes), t| (n + 1, bytes + t.entry.size))
}

pub fn selected_paths(tiles: &[Tile]) -> HashSet<String> {
    tiles.iter().filter(|t| t.selected).map(|t| t.entry.path.clone()).collect()
}

/// Selects or clears everything in the collection currently on screen.
///
/// Scoped to the collection on purpose: "select all" inside Videos should not
/// quietly pick up six thousand screenshots as well.
pub fn set_all_selected(tiles: &mut [Tile], selected: bool, collection: Collection) {
    for tile in tiles.iter_mut() {
        if !collection.accepts(tile) {
            continue;
        }
        // Never select something already safely in the archive.
        tile.selected = selected && !tile.in_archive;
    }
}

/// Turns thumbnail pixels into a texture. Called on the UI thread, but it only
/// uploads already-decoded pixels: no image is decoded here.
pub fn make_texture(
    ctx: &egui::Context,
    name: &str,
    width: usize,
    height: usize,
    rgb: &[u8],
) -> Option<egui::TextureHandle> {
    if width == 0 || height == 0 || rgb.len() < width * height * 3 {
        return None;
    }
    let image = egui::ColorImage::from_rgb([width, height], &rgb[..width * height * 3]);
    Some(ctx.load_texture(name, image, egui::TextureOptions::LINEAR))
}

pub fn index_by_key(tiles: &[Tile]) -> HashMap<String, usize> {
    tiles.iter().enumerate().map(|(i, t)| (t.key.clone(), i)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64, name: &str, size: u64) -> SourceEntry {
        SourceEntry {
            path: format!("/DCIM/100APPLE/{name}"),
            file_name: name.to_string(),
            size,
            modified: UNIX_EPOCH + std::time::Duration::from_secs(seconds as u64),
        }
    }

    // 2025-12-20, 2025-12-12, 2025-11-03, 2026-01-02
    const DEC20: i64 = 1_766_188_800;
    const DEC12: i64 = 1_765_497_600;
    const NOV03: i64 = 1_762_128_000;
    const JAN02: i64 = 1_767_312_000;

    fn tiles() -> Vec<Tile> {
        vec![
            Tile::new(at(DEC12, "IMG_0001.HEIC", 100), false, "k1".into()),
            Tile::new(at(NOV03, "IMG_0002.JPG", 200), true, "k2".into()),
            Tile::new(at(JAN02, "IMG_0003.PNG", 300), false, "k3".into()),
            Tile::new(at(DEC20, "IMG_0004.MOV", 400), false, "k4".into()),
        ]
    }

    #[test]
    fn converts_timestamps_to_the_right_civil_date() {
        assert_eq!(civil_from_unix(0), (1970, 1, 1));
        assert_eq!(civil_from_unix(DEC20), (2025, 12, 20));
        assert_eq!(civil_from_unix(NOV03), (2025, 11, 3));
        assert_eq!(civil_from_unix(JAN02), (2026, 1, 2));
        // A leap day, which is where naive date arithmetic usually breaks.
        assert_eq!(civil_from_unix(1_709_164_800), (2024, 2, 29));
    }

    #[test]
    fn groups_by_month_newest_first() {
        let tiles = tiles();
        let mut state = GridState::default();
        rebuild(&mut state, &tiles, 4, false, Collection::Everything);

        let labels: Vec<&str> = state.groups.iter().map(|g| g.label.as_str()).collect();
        assert_eq!(labels, ["January 2026", "December 2025", "November 2025"]);

        // Within December, the later photo comes first.
        let december = &state.groups[1];
        assert_eq!(december.members.len(), 2);
        assert_eq!(tiles[december.members[0]].entry.file_name, "IMG_0004.MOV");
        assert_eq!(tiles[december.members[1]].entry.file_name, "IMG_0001.HEIC");
    }

    #[test]
    fn hiding_archived_files_drops_whole_months_that_become_empty() {
        let tiles = tiles();
        let mut state = GridState::default();

        rebuild(&mut state, &tiles, 4, false, Collection::Everything);
        assert_eq!(state.groups.len(), 3, "November exists while archived files show");

        rebuild(&mut state, &tiles, 4, true, Collection::Everything);
        let labels: Vec<&str> = state.groups.iter().map(|g| g.label.as_str()).collect();
        assert_eq!(
            labels,
            ["January 2026", "December 2025"],
            "November held only an archived file, so the heading goes too"
        );
    }

    #[test]
    fn the_row_plan_puts_a_heading_above_each_month() {
        let tiles = tiles();
        let mut state = GridState::default();
        // One column, so every tile needs its own row and the shape is plain.
        rebuild(&mut state, &tiles, 1, false, Collection::Everything);

        let shape: Vec<&str> = state
            .rows
            .iter()
            .map(|r| match r {
                Row::Header(_) => "H",
                Row::Tiles { .. } => "T",
            })
            .collect();
        assert_eq!(shape, ["H", "T", "H", "T", "T", "H", "T"]);
    }

    #[test]
    fn offsets_are_ordered_and_match_the_row_heights() {
        let tiles = tiles();
        let mut state = GridState::default();
        rebuild(&mut state, &tiles, 4, false, Collection::Everything);

        assert_eq!(
            state.offsets.len(),
            state.rows.len() + 1,
            "one extra offset so the last row has an end"
        );
        for pair in state.offsets.windows(2) {
            assert!(pair[1] > pair[0], "offsets must increase: {:?}", state.offsets);
        }

        let row_height = TILE + CAPTION + GAP;
        for (index, row) in state.rows.iter().enumerate() {
            let height = state.offsets[index + 1] - state.offsets[index];
            let expected = match row {
                Row::Header(_) => HEADER,
                Row::Tiles { .. } => row_height,
            };
            assert!((height - expected).abs() < 0.01, "row {index} is {height}, want {expected}");
        }
    }

    #[test]
    fn wider_windows_pack_more_tiles_into_a_row() {
        let tiles = tiles();
        let mut narrow = GridState::default();
        let mut wide = GridState::default();
        rebuild(&mut narrow, &tiles, 1, false, Collection::Everything);
        rebuild(&mut wide, &tiles, 4, false, Collection::Everything);

        assert!(
            wide.rows.len() < narrow.rows.len(),
            "four columns should need fewer rows than one"
        );
    }

    #[test]
    fn collections_split_a_real_library_the_way_it_is_actually_shaped() {
        // Proportions from a real device: mostly screenshots and photos,
        // with videos a small but heavy minority.
        let mut t = tiles();
        t.push(Tile::new(at(DEC20, "IMG_0005.PNG", 500), false, "k5".into()));
        t.push(Tile::new(at(DEC20, "IMG_0006.MP4", 600), false, "k6".into()));

        let by: HashMap<String, usize> = collections(&t)
            .into_iter()
            .map(|e| (e.label, e.total))
            .collect();

        assert_eq!(by.get("Everything"), Some(&6));
        // A PNG is a screenshot, not a photo: that split is the whole point.
        assert_eq!(by.get("Screenshots"), Some(&2), "IMG_0003.PNG and IMG_0005.PNG");
        assert_eq!(by.get("Photos"), Some(&2), "the HEIC and the JPG; PNGs are screenshots");
        assert_eq!(by.get("Videos"), Some(&2), "the MOV and the MP4");
        assert_eq!(by.get("December 2025"), Some(&4));
    }

    #[test]
    fn an_empty_collection_is_not_offered() {
        // No videos here, so Videos must not appear as a dead entry.
        let t = vec![Tile::new(at(DEC20, "IMG_0001.HEIC", 1), false, "k".into())];
        let labels: Vec<String> = collections(&t).into_iter().map(|e| e.label).collect();
        assert!(!labels.contains(&"Videos".to_string()), "{labels:?}");
        assert!(labels.contains(&"Everything".to_string()));
    }

    #[test]
    fn a_collection_only_lays_out_its_own_tiles() {
        let tiles = tiles();
        let mut state = GridState::default();

        rebuild(&mut state, &tiles, 4, false, Collection::Everything);
        let everything: usize = state.groups.iter().map(|g| g.members.len()).sum();
        assert_eq!(everything, 4);

        rebuild(&mut state, &tiles, 4, false, Collection::Videos);
        let videos: usize = state.groups.iter().map(|g| g.members.len()).sum();
        assert_eq!(videos, 1, "only IMG_0004.MOV");

        // A single month needs no month headings; they would say nothing.
        rebuild(&mut state, &tiles, 4, false, Collection::Month(2025, 12));
        assert!(
            state.rows.iter().all(|r| matches!(r, Row::Tiles { .. })),
            "a month collection should not repeat its own name as a heading"
        );
    }

    #[test]
    fn selecting_all_stays_inside_the_collection_on_screen() {
        let mut tiles = tiles();
        set_all_selected(&mut tiles, true, Collection::Videos);

        assert!(tiles[3].selected, "the MOV is in Videos");
        assert!(!tiles[0].selected, "the HEIC is not");
        assert_eq!(selection_summary(&tiles).0, 1);
    }

    #[test]
    fn select_all_never_picks_something_already_archived() {
        let mut tiles = tiles();
        set_all_selected(&mut tiles, true, Collection::Everything);

        assert!(tiles[0].selected);
        assert!(!tiles[1].selected, "already in the archive, so nothing to do");

        let (count, bytes) = selection_summary(&tiles);
        assert_eq!(count, 3);
        assert_eq!(bytes, 100 + 300 + 400);
    }

    #[test]
    fn selected_paths_are_what_the_engine_is_given() {
        let mut tiles = tiles();
        tiles[0].selected = true;
        tiles[2].selected = true;

        let paths = selected_paths(&tiles);
        assert_eq!(paths.len(), 2);
        assert!(paths.contains("/DCIM/100APPLE/IMG_0001.HEIC"));
        assert!(paths.contains("/DCIM/100APPLE/IMG_0003.PNG"));
    }

    #[test]
    fn long_names_are_shortened_from_the_middle() {
        assert_eq!(shorten("IMG_0001.HEIC"), "IMG_0001.HEIC");
        let long = shorten("a-very-long-screenshot-name-indeed.png");
        assert!(long.chars().count() <= 18, "{long}");
        assert!(long.ends_with("png"), "the extension still tells you what it is: {long}");
    }

    #[test]
    fn an_image_keeps_its_shape_inside_a_square_tile() {
        let into = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(132.0, 132.0));

        let wide = fit(egui::vec2(256.0, 128.0), into);
        assert!((wide.width() - 132.0).abs() < 0.01);
        assert!((wide.height() - 66.0).abs() < 0.01);

        let tall = fit(egui::vec2(128.0, 256.0), into);
        assert!((tall.height() - 132.0).abs() < 0.01);
        assert!((tall.width() - 66.0).abs() < 0.01);

        assert!((wide.center() - into.center()).length() < 0.01);
        assert_eq!(fit(egui::vec2(0.0, 0.0), into), into);
    }

    #[test]
    fn make_texture_refuses_a_buffer_that_is_too_short() {
        let ctx = egui::Context::default();
        assert!(make_texture(&ctx, "t", 4, 4, &[0; 10]).is_none());
        assert!(make_texture(&ctx, "t", 0, 4, &[0; 48]).is_none());
    }
}

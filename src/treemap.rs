//! Squarified treemap of the scanned tree, colored by file type.
//!
//! The layout is computed for the folder being viewed and cached until that
//! folder, the panel size or (while scanning) the data changes. Entries too small
//! to see are merged into one gray block per folder, so the number of rectangles
//! is bounded by the panel size, not by the number of files.

use crate::fmt;
use crate::i18n::Strings;
use crate::tree::{NO_PARENT, Tree};
use eframe::egui;
use egui::{Color32, Mesh, Pos2, Rect, Sense, Vec2, pos2, vec2};
use std::time::{Duration, Instant};

/// Entries smaller than this (in px per side, roughly) are merged into the gray rest block.
const MIN_SIDE: f32 = 4.0;
/// Height of a folder's name bar.
const HEADER: f32 = 16.0;
/// Inset of a folder's contents.
const PAD: f32 = 2.0;
/// Folders smaller than this (px per side) get no frame, so their contents stay visible.
const MIN_FRAMED: f32 = 24.0;
/// Hard cap on rectangles per layout.
const MAX_ITEMS: usize = 60_000;
/// While scanning, the layout is rebuilt this often.
const LIVE_REFRESH: Duration = Duration::from_millis(1000);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Category {
    Video,
    Archive,
    Image,
    Audio,
    Document,
    Code,
    Program,
    Other,
}

pub const CATEGORIES: [Category; 8] = [
    Category::Video,
    Category::Archive,
    Category::Image,
    Category::Audio,
    Category::Document,
    Category::Code,
    Category::Program,
    Category::Other,
];

impl Category {
    pub fn of(name: &str) -> Category {
        let Some((_, ext)) = name.rsplit_once('.') else { return Category::Other };
        if ext.len() > 8 {
            return Category::Other;
        }
        let ext = ext.to_ascii_lowercase();
        match ext.as_str() {
            "mp4" | "mkv" | "avi" | "mov" | "wmv" | "webm" | "m4v" | "mpg" | "mpeg" | "ts" | "m2ts" | "flv"
            | "vob" | "3gp" => Category::Video,
            "zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "lz4" | "cab" | "iso" | "img"
            | "vhd" | "vhdx" | "vmdk" | "vdi" | "qcow2" | "wim" | "esd" | "msi" | "msix" | "appx" | "dmg"
            | "deb" | "rpm" | "apk" | "nupkg" | "crate" => Category::Archive,
            "jpg" | "jpeg" | "png" | "gif" | "bmp" | "tif" | "tiff" | "webp" | "heic" | "heif" | "avif" | "raw"
            | "cr2" | "cr3" | "nef" | "arw" | "dng" | "psd" | "svg" | "ico" | "exr" | "hdr" | "tga" | "dds" => {
                Category::Image
            }
            "mp3" | "flac" | "wav" | "ogg" | "m4a" | "aac" | "wma" | "opus" | "aiff" | "mid" | "midi" => {
                Category::Audio
            }
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp" | "txt" | "rtf"
            | "csv" | "epub" | "mobi" | "one" | "pst" | "ost" | "eml" | "msg" => Category::Document,
            "rs" | "c" | "cc" | "cpp" | "cxx" | "h" | "hpp" | "cs" | "java" | "kt" | "py" | "js" | "mjs" | "cjs"
            | "tsx" | "jsx" | "go" | "rb" | "php" | "swift" | "html" | "htm" | "css" | "scss" | "json" | "xml"
            | "yaml" | "yml" | "toml" | "ini" | "md" | "sh" | "ps1" | "bat" | "cmd" | "sql" | "lua" | "vue"
            | "ipynb" => Category::Code,
            "exe" | "dll" | "sys" | "so" | "dylib" | "lib" | "a" | "o" | "obj" | "pdb" | "rlib" | "rmeta" | "class"
            | "jar" | "wasm" | "pyc" | "node" | "bin" | "efi" | "drv" | "ocx" | "mui" | "pak" => Category::Program,
            _ => Category::Other,
        }
    }

    /// Categorical palette slots 1–7 in fixed order, gray for "other".
    /// Light and dark steps of the same hues.
    pub fn color(self, dark: bool) -> Color32 {
        let hex = match (self, dark) {
            (Category::Video, false) => 0x257de0,
            (Category::Video, true) => 0x338ced,
            (Category::Archive, false) => 0xf47230,
            (Category::Archive, true) => 0xe76624,
            (Category::Image, false) => 0x00b894,
            (Category::Image, true) => 0x00a888,
            (Category::Audio, false) => 0xf2a600,
            (Category::Audio, true) => 0xd28e05,
            (Category::Document, false) => 0xee7fac,
            (Category::Document, true) => 0xe24d8b,
            (Category::Code, false) => 0x008a17,
            (Category::Code, true) => 0x0aac23,
            (Category::Program, false) => 0x6a4ce2,
            (Category::Program, true) => 0x9887ef,
            (Category::Other, false) => 0xa3a3a3,
            (Category::Other, true) => 0x6e6e6e,
        };
        Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
    }

    pub fn label(self, t: &Strings) -> &'static str {
        t.categories[CATEGORIES.iter().position(|&c| c == self).unwrap()]
    }
}

#[derive(Clone, Copy)]
enum Kind {
    /// A folder. Small folders are not framed: their contents fill the whole rect.
    Dir { framed: bool, header: bool },
    File(Category),
    /// Entries of `node` that are too small to draw one by one, with the
    /// file type that takes the most space among them.
    Rest(Option<Category>),
}

#[derive(Clone, Copy)]
struct Item {
    rect: Rect,
    node: u32,
    kind: Kind,
}

struct Cache {
    root: u32,
    area: [i32; 4],
    built: Instant,
    items: Vec<Item>,
}

/// Treemap state of one scan.
pub struct MapState {
    /// The folder being viewed.
    pub root: u32,
    cache: Option<Cache>,
    /// Node the context menu was opened on.
    menu_node: Option<u32>,
}

pub enum MapAction {
    Select(u32),
    Open(u32),
    CopyPath(u32),
}

impl MapState {
    pub fn new() -> Self {
        MapState { root: 0, cache: None, menu_node: None }
    }

    /// Forces a new layout on the next frame (the tree has changed).
    pub fn invalidate(&mut self) {
        self.cache = None;
    }

    pub fn zoom(&mut self, tree: &Tree, idx: u32) {
        let n = &tree.nodes[idx as usize];
        let dir = if n.is_dir { idx } else { n.parent };
        if dir != NO_PARENT {
            self.root = dir;
        }
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        tree: &Tree,
        selected: Option<u32>,
        live: bool,
        t: &'static Strings,
    ) -> Option<MapAction> {
        if self.root as usize >= tree.nodes.len() {
            self.root = 0;
        }
        let mut action = None;
        let dark = ui.visuals().dark_mode;

        // Breadcrumbs on the left, legend on the right.
        ui.horizontal(|ui| {
            let up = tree.nodes[self.root as usize].parent;
            if ui.add_enabled(up != NO_PARENT, egui::Button::new("⬆")).on_hover_text(t.up_level).clicked() {
                self.root = up;
            }
            let mut chain = vec![self.root];
            while let Some(&last) = chain.last() {
                let p = tree.nodes[last as usize].parent;
                if p == NO_PARENT {
                    break;
                }
                chain.push(p);
            }
            for (i, &idx) in chain.iter().rev().enumerate() {
                if i > 0 {
                    ui.label(egui::RichText::new("›").weak());
                }
                let name = if idx == 0 { tree.root_path().to_string_lossy() } else { tree.nodes[idx as usize].name.as_ref().into() };
                if ui.selectable_label(idx == self.root, name.as_ref()).clicked() {
                    self.root = idx;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                for &c in CATEGORIES.iter().rev() {
                    ui.label(c.label(t));
                    let (r, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                    ui.painter().rect_filled(r, 2.0, c.color(dark));
                }
            });
        });

        let (area, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click());
        if area.width() < 8.0 || area.height() < 8.0 {
            return None;
        }
        let key = [area.min.x as i32, area.min.y as i32, area.width() as i32, area.height() as i32];
        let stale = match &self.cache {
            None => true,
            Some(c) => c.root != self.root || c.area != key || (live && c.built.elapsed() >= LIVE_REFRESH),
        };
        if stale {
            let mut items = Vec::new();
            lay_dir(tree, self.root, area, &mut items);
            self.cache = Some(Cache { root: self.root, area: key, built: Instant::now(), items });
        }
        let items = &self.cache.as_ref().unwrap().items;

        let painter = ui.painter_at(area);
        paint(&painter, ui.visuals(), tree, items, dark);

        // Interaction: the last item under the pointer is the deepest one.
        let hit = |pos: Pos2| items.iter().rev().find(|it| it.rect.contains(pos)).copied();
        let hovered = resp.hover_pos().and_then(hit);
        let outline = |rect: Rect, color: Color32| {
            painter.rect_stroke(rect.shrink(0.5), 0.0, egui::Stroke::new(2.0, color), egui::StrokeKind::Inside)
        };
        if let Some(sel) = selected
            && let Some(it) = items.iter().find(|it| it.node == sel && !matches!(it.kind, Kind::Rest(_)))
        {
            outline(it.rect, ui.visuals().selection.stroke.color);
        }
        if let Some(it) = hovered {
            outline(it.rect, ui.visuals().strong_text_color());
        }

        if let Some(it) = hovered {
            if resp.double_clicked() {
                self.zoom(tree, it.node);
            } else if resp.clicked() {
                action = Some(MapAction::Select(it.node));
            }
            if resp.secondary_clicked() {
                self.menu_node = Some(it.node);
            }
        }
        let menu_node = self.menu_node;
        resp.context_menu(|ui| {
            let Some(idx) = menu_node else { return };
            let n = &tree.nodes[idx as usize];
            if n.is_dir && idx != self.root && ui.button(t.zoom_in).clicked() {
                self.zoom(tree, idx);
                ui.close();
            }
            let up = tree.nodes[self.root as usize].parent;
            if up != NO_PARENT && ui.button(t.up_level).clicked() {
                self.root = up;
                ui.close();
            }
            ui.separator();
            if ui.button(t.open).clicked() {
                action = Some(MapAction::Open(idx));
                ui.close();
            }
            if ui.button(t.copy_path).clicked() {
                action = Some(MapAction::CopyPath(idx));
                ui.close();
            }
        });

        if let Some(it) = hovered {
            let root_size = tree.nodes[self.root as usize].size.max(1);
            resp.on_hover_ui_at_pointer(|ui| tooltip(ui, tree, it, root_size, t));
        }
        action
    }
}

fn tooltip(ui: &mut egui::Ui, tree: &Tree, it: Item, root_size: u64, t: &Strings) {
    let n = &tree.nodes[it.node as usize];
    let share = |size: u64| size as f64 * 100.0 / root_size as f64;
    match it.kind {
        Kind::Rest(cat) => {
            // The rest block stands for the children of `node` that were too small to draw.
            let title = match cat {
                Some(c) => format!("{} ({} {})", t.small_items, t.mostly, c.label(t)),
                None => t.small_items.to_string(),
            };
            ui.label(egui::RichText::new(title).strong());
            ui.label(tree.full_path(it.node).to_string_lossy());
        }
        Kind::Dir { .. } => {
            ui.label(egui::RichText::new(format!("📁 {}", display_name(tree, it.node))).strong());
            ui.label(format!(
                "{}  ·  {:.1} %  ·  {} {}  ·  {} {}",
                fmt::size(n.size),
                share(n.size),
                fmt::count(n.files, ','),
                t.files,
                fmt::count(n.dirs, ','),
                t.folders
            ));
            ui.label(egui::RichText::new(tree.full_path(it.node).to_string_lossy()).weak());
        }
        Kind::File(c) => {
            ui.label(egui::RichText::new(format!("📄 {}", n.name)).strong());
            ui.label(format!("{}  ·  {:.1} %  ·  {}", fmt::size(n.size), share(n.size), c.label(t)));
            ui.label(egui::RichText::new(tree.full_path(it.node).to_string_lossy()).weak());
        }
    }
}

fn display_name(tree: &Tree, idx: u32) -> String {
    if idx == 0 { tree.root_path().to_string_lossy().into_owned() } else { tree.nodes[idx as usize].name.to_string() }
}

fn lay_dir(tree: &Tree, idx: u32, rect: Rect, out: &mut Vec<Item>) {
    let framed = rect.width() >= MIN_FRAMED && rect.height() >= MIN_FRAMED;
    let header = framed && rect.width() >= 48.0 && rect.height() >= HEADER + 3.0 * MIN_SIDE;
    out.push(Item { rect, node: idx, kind: Kind::Dir { framed, header } });
    let mut inner = if framed { rect.shrink(PAD) } else { rect };
    if header {
        inner.min.y = rect.min.y + HEADER;
    }
    if inner.width() < MIN_SIDE || inner.height() < MIN_SIDE || out.len() >= MAX_ITEMS {
        return;
    }

    let nodes = &tree.nodes;
    let mut kids: Vec<(u32, u64)> = nodes[idx as usize]
        .children
        .iter()
        .map(|&c| (c, nodes[c as usize].size))
        .filter(|k| k.1 > 0)
        .collect();
    let total: u64 = kids.iter().map(|k| k.1).sum();
    if total == 0 {
        return;
    }
    kids.sort_unstable_by_key(|k| std::cmp::Reverse(k.1));
    let scale = inner.area() as f64 / total as f64;
    let min_area = (MIN_SIDE * MIN_SIDE * 2.0) as f64;
    let room = MAX_ITEMS.saturating_sub(out.len());
    let keep = kids.iter().position(|k| k.1 as f64 * scale < min_area).unwrap_or(kids.len()).min(room);
    let rest: u64 = kids[keep..].iter().map(|k| k.1).sum();

    let mut areas: Vec<f32> = kids[..keep].iter().map(|k| (k.1 as f64 * scale) as f32).collect();
    if rest > 0 {
        areas.push((rest as f64 * scale) as f32);
    }
    let rects = squarify(&areas, inner);
    for (i, r) in rects.into_iter().enumerate() {
        if i == keep {
            out.push(Item { rect: r, node: idx, kind: Kind::Rest(dominant(nodes, &kids[keep..])) });
            continue;
        }
        let c = kids[i].0;
        let n = &nodes[c as usize];
        if n.is_dir {
            lay_dir(tree, c, r, out);
        } else {
            out.push(Item { rect: r, node: c, kind: Kind::File(Category::of(&n.name)) });
        }
    }
}

/// The file type with the largest total size among `kids` (files only, first few thousand).
fn dominant(nodes: &[crate::tree::Node], kids: &[(u32, u64)]) -> Option<Category> {
    let mut sums = [0u64; CATEGORIES.len()];
    for &(c, size) in kids.iter().take(4096) {
        let n = &nodes[c as usize];
        if !n.is_dir {
            let cat = Category::of(&n.name);
            sums[CATEGORIES.iter().position(|&x| x == cat).unwrap()] += size;
        }
    }
    let (i, &max) = sums.iter().enumerate().max_by_key(|x| *x.1)?;
    (max > 0).then_some(CATEGORIES[i])
}

/// Squarified treemap layout (Bruls, Huizing, van Wijk). `areas` must be sorted
/// in descending order and sum to the area of `rect`.
fn squarify(areas: &[f32], mut rect: Rect) -> Vec<Rect> {
    fn worst(max: f32, min: f32, sum: f32, side: f32) -> f32 {
        let (s2, w2) = (sum * sum, side * side);
        (w2 * max / s2).max(s2 / (w2 * min))
    }
    let mut out = Vec::with_capacity(areas.len());
    let mut i = 0;
    while i < areas.len() {
        let side = rect.width().min(rect.height()).max(f32::EPSILON);
        let mut j = i + 1;
        let mut sum = areas[i];
        let mut best = worst(areas[i], areas[i], sum, side);
        while j < areas.len() {
            let s = sum + areas[j];
            let w = worst(areas[i], areas[j], s, side);
            if w > best {
                break;
            }
            best = w;
            sum = s;
            j += 1;
        }
        if rect.width() >= rect.height() {
            // Lay the row out as a column along the left edge.
            let w = (sum / rect.height().max(f32::EPSILON)).min(rect.width());
            let mut y = rect.min.y;
            for &a in &areas[i..j] {
                let h = a / w.max(f32::EPSILON);
                out.push(Rect::from_min_size(pos2(rect.min.x, y), vec2(w, h)));
                y += h;
            }
            rect.min.x += w;
        } else {
            let h = (sum / rect.width().max(f32::EPSILON)).min(rect.height());
            let mut x = rect.min.x;
            for &a in &areas[i..j] {
                let w = a / h.max(f32::EPSILON);
                out.push(Rect::from_min_size(pos2(x, rect.min.y), vec2(w, h)));
                x += w;
            }
            rect.min.y += h;
        }
        i = j;
    }
    out
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()))
}

/// Adds a quad lit from the top left, which makes neighboring tiles of the same color readable.
fn shaded_quad(mesh: &mut Mesh, r: Rect, base: Color32) {
    let light = mix(base, Color32::WHITE, 0.18);
    let dark = mix(base, Color32::BLACK, 0.22);
    let i = mesh.vertices.len() as u32;
    mesh.colored_vertex(r.left_top(), light);
    mesh.colored_vertex(r.right_top(), base);
    mesh.colored_vertex(r.right_bottom(), dark);
    mesh.colored_vertex(r.left_bottom(), base);
    mesh.add_triangle(i, i + 1, i + 2);
    mesh.add_triangle(i, i + 2, i + 3);
}

fn flat_quad(mesh: &mut Mesh, r: Rect, color: Color32) {
    let i = mesh.vertices.len() as u32;
    for p in [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom()] {
        mesh.colored_vertex(p, color);
    }
    mesh.add_triangle(i, i + 1, i + 2);
    mesh.add_triangle(i, i + 2, i + 3);
}

fn paint(painter: &egui::Painter, visuals: &egui::Visuals, tree: &Tree, items: &[Item], dark: bool) {
    let frame = visuals.widgets.noninteractive.bg_stroke.color;
    let dir_fill = [visuals.extreme_bg_color, visuals.faint_bg_color];
    let rest_fill = mix(Category::Other.color(dark), visuals.extreme_bg_color, 0.5);

    // Items are in pre-order, so folders are painted before their contents.
    let mut mesh = Mesh::default();
    let mut depth_of: Vec<(Rect, usize)> = Vec::new();
    for it in items {
        match it.kind {
            Kind::Dir { framed: false, .. } => {}
            Kind::Dir { .. } => {
                while depth_of.last().is_some_and(|(r, _)| !r.contains_rect(it.rect)) {
                    depth_of.pop();
                }
                let depth = depth_of.len();
                flat_quad(&mut mesh, it.rect, frame);
                flat_quad(&mut mesh, it.rect.shrink(1.0), dir_fill[depth % 2]);
                depth_of.push((it.rect, depth));
            }
            Kind::File(c) => shaded_quad(&mut mesh, it.rect.shrink(0.5), c.color(dark)),
            // Merged blocks are drawn flat and faded, so they read as "many small things".
            Kind::Rest(Some(c)) => {
                flat_quad(&mut mesh, it.rect.shrink(0.5), mix(c.color(dark), visuals.extreme_bg_color, 0.45))
            }
            Kind::Rest(None) => flat_quad(&mut mesh, it.rect.shrink(0.5), rest_fill),
        }
    }
    painter.add(egui::Shape::mesh(mesh));

    // Labels: folder name bars, and names on files that are large enough.
    let font = egui::FontId::proportional(11.5);
    for it in items {
        match it.kind {
            Kind::Dir { header: true, .. } => {
                let bar = Rect::from_min_size(it.rect.min, vec2(it.rect.width(), HEADER)).shrink2(vec2(4.0, 0.0));
                let n = &tree.nodes[it.node as usize];
                let text = format!("{}  {}", display_name(tree, it.node), fmt::size(n.size));
                painter.with_clip_rect(bar).text(
                    bar.left_center(),
                    egui::Align2::LEFT_CENTER,
                    text,
                    font.clone(),
                    visuals.text_color(),
                );
            }
            Kind::File(c) if it.rect.width() >= 56.0 && it.rect.height() >= 16.0 => {
                let fill = c.color(dark);
                let luma = 0.299 * fill.r() as f32 + 0.587 * fill.g() as f32 + 0.114 * fill.b() as f32;
                let ink = if luma > 150.0 { Color32::from_gray(25) } else { Color32::from_gray(245) };
                let r = it.rect.shrink2(vec2(4.0, 2.0));
                let n = &tree.nodes[it.node as usize];
                painter.with_clip_rect(r).text(
                    r.left_top() + Vec2::new(0.0, 1.0),
                    egui::Align2::LEFT_TOP,
                    &*n.name,
                    font.clone(),
                    ink,
                );
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squarify_fills_the_rect() {
        let rect = Rect::from_min_size(pos2(10.0, 20.0), vec2(300.0, 200.0));
        let sizes = [500.0f32, 300.0, 120.0, 50.0, 20.0, 10.0];
        let total: f32 = sizes.iter().sum();
        let areas: Vec<f32> = sizes.iter().map(|s| s / total * rect.area()).collect();
        let rects = squarify(&areas, rect);
        assert_eq!(rects.len(), areas.len());
        for (r, a) in rects.iter().zip(&areas) {
            assert!((r.area() - a).abs() < 0.5, "{} vs {a}", r.area());
            assert!(rect.expand(0.01).contains_rect(*r));
        }
        let overlap = |a: &Rect, b: &Rect| {
            let w = (a.max.x.min(b.max.x) - a.min.x.max(b.min.x)).max(0.0);
            let h = (a.max.y.min(b.max.y) - a.min.y.max(b.min.y)).max(0.0);
            w * h
        };
        for (i, a) in rects.iter().enumerate() {
            for b in &rects[i + 1..] {
                assert!(overlap(a, b) < 0.5);
            }
        }
    }

    #[test]
    fn categories() {
        assert_eq!(Category::of("movie.MKV"), Category::Video);
        assert_eq!(Category::of("backup.tar.gz"), Category::Archive);
        assert_eq!(Category::of("main.rs"), Category::Code);
        assert_eq!(Category::of("Makefile"), Category::Other);
    }
}

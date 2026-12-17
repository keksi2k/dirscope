//! egui front end: scan controls and a virtualized tree table.

use crate::fmt;
use crate::i18n::{Lang, Strings, tr};
use crate::platform;
use crate::scan::{self, Method, Progress, ScanOutput};
use crate::tree::{NO_PARENT, SortKey, Tree};
use crate::treemap::{MapAction, MapState};
use eframe::egui;
use egui::{Align, Layout, RichText, Sense, Vec2};
use egui_extras::{Column, TableBuilder};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How often the live tree is re-sorted and its rows rebuilt while scanning.
const LIVE_REFRESH: Duration = Duration::from_millis(300);

pub fn run(path: Option<PathBuf>, auto_scan: bool) -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("dirscope")
            .with_inner_size([1100.0, 720.0])
            .with_min_inner_size([600.0, 300.0]),
        ..Default::default()
    };
    eframe::run_native(
        "dirscope",
        options,
        Box::new(move |_cc| Ok(Box::new(App::new(path, auto_scan)))),
    )
    .map_err(|e| e.to_string())
}

struct Running {
    progress: Arc<Progress>,
    handle: JoinHandle<Result<ScanOutput, String>>,
    started: Instant,
    mft: bool,
}

/// The tree table. It exists from the start of a scan; in walk mode the tree
/// fills while the scan runs.
struct View {
    tree: Arc<Mutex<Tree>>,
    /// Set when the scan has finished; `None` while scanning or after a cancel.
    meta: Option<ScanOutput>,
    cancelled: bool,
    expanded: Vec<bool>,
    /// Flattened visible rows: (node, depth).
    rows: Vec<(u32, u16)>,
    dirty: bool,
    selected: Option<u32>,
    scroll_to: Option<usize>,
    /// Last live re-sort; `None` forces one on the next frame.
    last_sort: Option<Instant>,
    /// Node to scroll to once the rows are rebuilt (selected from the treemap).
    reveal: Option<u32>,
    map: MapState,
}

struct App {
    lang: Lang,
    path_input: String,
    drives: Vec<platform::Drive>,
    show_files: bool,
    show_treemap: bool,
    use_mft: bool,
    elevated: bool,
    sort: (SortKey, bool),
    running: Option<Running>,
    view: Option<View>,
    error: Option<String>,
    /// Cache for "is the path in the input field on a network share?".
    net_check: (String, bool),
}

impl App {
    fn new(path: Option<PathBuf>, auto_scan: bool) -> Self {
        let drives = platform::drives();
        let path_input = path
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| drives.first().map(|d| d.path.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let mut app = App {
            lang: Lang::En,
            path_input,
            drives,
            show_files: true,
            show_treemap: true,
            use_mft: true,
            elevated: platform::is_elevated(),
            sort: (SortKey::Size, true),
            running: None,
            view: None,
            error: None,
            net_check: (String::new(), false),
        };
        if auto_scan {
            app.start_scan();
        }
        app
    }

    fn t(&self) -> &'static Strings {
        tr(self.lang)
    }

    fn sep(&self) -> char {
        match self.lang {
            Lang::En => ',',
            Lang::De => '.',
        }
    }

    fn start_scan(&mut self) {
        if self.running.is_some() {
            return;
        }
        let path = PathBuf::from(self.path_input.trim());
        let progress = Arc::new(Progress::default());
        let opts = scan::Options { allow_mft: self.use_mft, ..Default::default() };
        let tree = Arc::new(Mutex::new(Tree::new(PathBuf::new())));
        let (p, t) = (progress.clone(), tree.clone());
        let handle = std::thread::spawn(move || scan::scan(&path, &opts, &p, &t));
        self.error = None;
        self.view = Some(View {
            tree,
            meta: None,
            cancelled: false,
            expanded: vec![true],
            rows: Vec::new(),
            dirty: true,
            selected: Some(0),
            scroll_to: None,
            last_sort: None,
            reveal: None,
            map: MapState::new(),
        });
        self.running = Some(Running { progress, handle, started: Instant::now(), mft: self.use_mft });
    }

    fn poll_scan(&mut self) {
        if !self.running.as_ref().is_some_and(|r| r.handle.is_finished()) {
            return;
        }
        let r = self.running.take().unwrap();
        let cancelled = r.progress.cancelled();
        let walked = r.progress.walking.load(Ordering::Relaxed);
        match r.handle.join() {
            Ok(Ok(out)) => {
                if let Some(v) = &mut self.view {
                    let (key, desc) = self.sort;
                    if (key, desc) != (SortKey::Size, true) {
                        v.tree.lock().unwrap().sort(key, desc);
                    }
                    v.meta = Some(out);
                    v.dirty = true;
                    v.map.invalidate();
                }
            }
            // A cancelled walk keeps what it found so far.
            Ok(Err(_)) if cancelled && walked => {
                if let Some(v) = &mut self.view {
                    let (key, desc) = self.sort;
                    v.tree.lock().unwrap().sort(key, desc);
                    v.cancelled = true;
                    v.dirty = true;
                    v.map.invalidate();
                }
            }
            Ok(Err(e)) => {
                self.view = None;
                if !cancelled {
                    self.error = Some(e)
                }
            }
            Err(_) => {
                self.view = None;
                self.error = Some("scanner thread panicked".into());
            }
        }
    }

    /// The table is shown once the walk has started (or the scan is over).
    fn view_visible(&self) -> bool {
        self.view.is_some() && self.running.as_ref().is_none_or(|r| r.progress.walking.load(Ordering::Relaxed))
    }

    fn path_is_network(&mut self) -> bool {
        let p = self.path_input.trim();
        if self.net_check.0 != p {
            self.net_check = (p.to_string(), !p.is_empty() && platform::is_network_path(Path::new(p)));
        }
        self.net_check.1
    }
}

impl View {
    fn rebuild_rows(&mut self, tree: &Tree, show_files: bool) {
        let nodes = &tree.nodes;
        self.rows.clear();
        let mut stack = vec![(0u32, 0u16)];
        while let Some((idx, depth)) = stack.pop() {
            self.rows.push((idx, depth));
            if self.expanded[idx as usize] {
                for &c in nodes[idx as usize].children.iter().rev() {
                    if show_files || nodes[c as usize].is_dir {
                        stack.push((c, depth + 1));
                    }
                }
            }
        }
        self.dirty = false;
    }

    fn has_visible_children(tree: &Tree, idx: u32, show_files: bool) -> bool {
        let n = &tree.nodes[idx as usize];
        if show_files { !n.children.is_empty() } else { n.dirs > 0 }
    }

    /// Selects a node and opens all folders above it, so the table can scroll to it.
    fn reveal(&mut self, tree: &Tree, idx: u32, show_files: bool) {
        let n = &tree.nodes[idx as usize];
        let idx = if !show_files && !n.is_dir { n.parent } else { idx };
        self.expanded.resize(tree.nodes.len(), false);
        let mut p = tree.nodes[idx as usize].parent;
        while p != NO_PARENT {
            if !self.expanded[p as usize] {
                self.expanded[p as usize] = true;
                self.dirty = true;
            }
            p = tree.nodes[p as usize].parent;
        }
        self.selected = Some(idx);
        self.reveal = Some(idx);
    }

    fn toggle(&mut self, idx: u32) {
        self.expanded[idx as usize] ^= true;
        self.dirty = true;
    }

    fn expand_all(&mut self, tree: &Tree, idx: u32) {
        let nodes = &tree.nodes;
        let mut stack = vec![idx];
        while let Some(i) = stack.pop() {
            if nodes[i as usize].is_dir {
                self.expanded[i as usize] = true;
                stack.extend(nodes[i as usize].children.iter().copied());
            }
        }
        self.dirty = true;
    }

    fn handle_keys(&mut self, ctx: &egui::Context, tree: &Tree, show_files: bool) {
        let Some(sel) = self.selected else { return };
        let Some(pos) = self.rows.iter().position(|r| r.0 == sel) else { return };
        let (up, down, left, right, enter, pgup, pgdn) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowUp),
                i.key_pressed(egui::Key::ArrowDown),
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
                i.key_pressed(egui::Key::Enter),
                i.key_pressed(egui::Key::PageUp),
                i.key_pressed(egui::Key::PageDown),
            )
        });
        let mut new_pos = pos;
        if up {
            new_pos = pos.saturating_sub(1);
        }
        if down {
            new_pos = (pos + 1).min(self.rows.len() - 1);
        }
        if pgup {
            new_pos = pos.saturating_sub(20);
        }
        if pgdn {
            new_pos = (pos + 20).min(self.rows.len() - 1);
        }
        let expandable = Self::has_visible_children(tree, sel, show_files);
        if right && expandable && !self.expanded[sel as usize] {
            self.toggle(sel);
        }
        if enter && expandable {
            self.toggle(sel);
        }
        if left {
            if self.expanded[sel as usize] && expandable && sel != 0 {
                self.toggle(sel);
            } else {
                let parent = tree.nodes[sel as usize].parent;
                if let Some(p) = self.rows.iter().position(|r| r.0 == parent) {
                    new_pos = p;
                }
            }
        }
        if new_pos != pos {
            self.selected = Some(self.rows[new_pos].0);
            self.scroll_to = Some(new_pos);
        }
    }
}

enum RowAction {
    Toggle(u32),
    Select(u32),
    ExpandAll(u32),
    Open(u32),
    CopyPath(u32),
    ScanHere(u32),
    ShowInMap(u32),
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_scan();
        if self.running.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        let t = self.t();

        egui::Panel::top("controls").show(ui, |ui| {
            ui.add_space(6.0);
            self.controls(ui, t);
            ui.add_space(6.0);
        });

        egui::Panel::bottom("status").show(ui, |ui| {
            ui.add_space(3.0);
            self.status(ui, t);
            ui.add_space(3.0);
        });

        if self.show_treemap && self.view_visible() {
            egui::Panel::bottom("treemap")
                .resizable(true)
                .default_size(320.0)
                .min_size(120.0)
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    self.treemap_panel(ui, &ctx, t);
                });
        }

        egui::CentralPanel::default().show(ui, |ui| {
            if let Some(e) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, format!("{}: {e}", t.error));
            }
            if self.view_visible() {
                self.table(ui, &ctx, t);
            } else if self.running.is_none() && self.error.is_none() {
                ui.centered_and_justified(|ui| ui.label(RichText::new(t.empty_hint).weak().size(16.0)));
            }
        });
    }
}

impl App {
    fn treemap_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, t: &'static Strings) {
        let show_files = self.show_files;
        let live = self.running.is_some();
        let Some(v) = self.view.as_mut() else { return };
        let shared = v.tree.clone();
        let tree = shared.lock().unwrap();
        match v.map.show(ui, &tree, v.selected, live, t) {
            Some(MapAction::Select(i)) => v.reveal(&tree, i, show_files),
            Some(MapAction::Open(i)) => platform::open_in_file_manager(&tree.full_path(i), tree.nodes[i as usize].is_dir),
            Some(MapAction::CopyPath(i)) => ctx.copy_text(tree.full_path(i).to_string_lossy().into_owned()),
            None => {}
        }
    }

    fn controls(&mut self, ui: &mut egui::Ui, t: &'static Strings) {
        ui.horizontal(|ui| {
            let busy = self.running.is_some();
            egui::ComboBox::from_id_salt("drives").selected_text(t.drives).width(110.0).show_ui(ui, |ui| {
                for d in &self.drives {
                    if ui.selectable_label(false, &d.label).clicked() {
                        self.path_input = d.path.to_string_lossy().into_owned();
                    }
                }
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.selectable_value(&mut self.lang, Lang::De, "DE");
                ui.selectable_value(&mut self.lang, Lang::En, "EN");
                ui.separator();
                if busy {
                    if ui.button(t.cancel).clicked() {
                        if let Some(r) = &self.running {
                            r.progress.cancel.store(true, Ordering::Relaxed);
                        }
                    }
                } else {
                    let label = if self.view.is_some() { t.rescan } else { t.scan };
                    if ui.add(egui::Button::new(RichText::new(label).strong())).clicked() {
                        self.start_scan();
                    }
                }
                if ui.add_enabled(!busy, egui::Button::new(t.browse)).clicked() {
                    let mut dlg = rfd::FileDialog::new();
                    if !self.path_input.is_empty() {
                        dlg = dlg.set_directory(self.path_input.trim());
                    }
                    if let Some(p) = dlg.pick_folder() {
                        self.path_input = p.to_string_lossy().into_owned();
                        self.start_scan();
                    }
                }
                let edit = ui.add_sized(
                    [ui.available_width(), 22.0],
                    egui::TextEdit::singleline(&mut self.path_input).hint_text(t.path_hint),
                );
                if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !busy {
                    self.start_scan();
                }
            });
        });
        ui.horizontal(|ui| {
            let mut show_files = self.show_files;
            if ui.checkbox(&mut show_files, t.show_files).changed() {
                self.show_files = show_files;
                if let Some(v) = &mut self.view {
                    v.dirty = true;
                }
            }
            ui.checkbox(&mut self.show_treemap, t.treemap).on_hover_text(t.treemap_tip);
            if cfg!(windows) {
                ui.checkbox(&mut self.use_mft, t.use_mft).on_hover_text(t.use_mft_tip);
                // MFT never applies to network paths, and an elevated process
                // would not even see the user's mapped drives.
                if !self.elevated && self.use_mft && !self.path_is_network() {
                    let resp = ui.button(format!("🛡 {}", t.restart_admin)).on_hover_text(t.restart_admin_tip);
                    if resp.clicked() {
                        let path = self.path_input.trim();
                        let args = if path.is_empty() {
                            String::new()
                        } else {
                            // A trailing backslash would escape the closing quote; "C:" is read as "C:\".
                            format!("\"{}\" --scan", path.trim_end_matches('\\'))
                        };
                        if platform::restart_as_admin(&args) {
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    }
                }
            }
        });
    }

    fn status(&self, ui: &mut egui::Ui, t: &'static Strings) {
        let sep = self.sep();
        ui.horizontal(|ui| {
            if let Some(r) = &self.running {
                ui.spinner();
                let p = &r.progress;
                let elapsed = fmt::duration(r.started.elapsed());
                if p.cancelled() {
                    ui.label(t.cancelling);
                } else if r.mft && p.files.load(Ordering::Relaxed) == 0 && p.mft_total.load(Ordering::Relaxed) > 0 {
                    let (d, tot) = (p.mft_done.load(Ordering::Relaxed), p.mft_total.load(Ordering::Relaxed));
                    ui.label(format!("{}  {:.0} %  ·  {elapsed}", t.reading_mft, d as f64 * 100.0 / tot.max(1) as f64));
                } else {
                    ui.label(format!(
                        "{}  {} {}  ·  {} {}  ·  {}  ·  {elapsed}",
                        t.scanning,
                        fmt::count(p.files.load(Ordering::Relaxed), sep),
                        t.files,
                        fmt::count(p.dirs.load(Ordering::Relaxed), sep),
                        t.folders,
                        fmt::size(p.bytes.load(Ordering::Relaxed)),
                    ));
                }
            } else if let Some(v) = &self.view {
                let tree = v.tree.lock().unwrap();
                let root = &tree.nodes[0];
                let totals = format!(
                    "{}  ·  {} {}  ·  {} {}",
                    fmt::size(root.size),
                    fmt::count(root.files, sep),
                    t.files,
                    fmt::count(root.dirs, sep),
                    t.folders,
                );
                let Some(meta) = &v.meta else {
                    ui.label(totals);
                    ui.separator();
                    ui.colored_label(ui.visuals().warn_fg_color, format!("⚠ {}", t.cancelled_partial));
                    return;
                };
                let method = match meta.method {
                    Method::Mft => t.method_mft,
                    Method::Walk => t.method_walk,
                };
                ui.label(format!("{totals}  ·  {} {} ({method})", t.done_in, fmt::duration(meta.elapsed)));
                if meta.errors > 0 {
                    ui.separator();
                    ui.colored_label(ui.visuals().warn_fg_color, format!("⚠ {} {}", fmt::count(meta.errors, sep), t.unreadable));
                }
                if let Some(why) = &meta.mft_fallback {
                    if self.elevated || !why.contains("administrator") {
                        ui.separator();
                        ui.label(RichText::new(format!("{}: {why}", t.mft_unavailable)).weak());
                    }
                }
            }
        });
    }

    fn table(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, t: &'static Strings) {
        let show_files = self.show_files;
        let show_treemap = self.show_treemap;
        let sep = self.sep();
        let mut sort_clicked = None;
        let mut action = None;
        let (cur_key, cur_desc) = self.sort;
        let live = self.running.is_some();
        let loaded = self.view.as_mut().unwrap();
        let shared = loaded.tree.clone();
        let mut guard = shared.lock().unwrap();
        // Nodes keep arriving while scanning.
        loaded.expanded.resize(guard.nodes.len(), false);
        if live && loaded.last_sort.is_none_or(|t| t.elapsed() >= LIVE_REFRESH) {
            // Only open folders are visible, so only their children need sorting.
            let open: Vec<u32> = std::iter::once(0)
                .chain(loaded.rows.iter().map(|r| r.0).filter(|&i| i != 0 && loaded.expanded[i as usize]))
                .collect();
            guard.sort_children_of(open, cur_key, cur_desc);
            loaded.last_sort = Some(Instant::now());
            loaded.dirty = true;
        }
        let tree: &Tree = &guard;
        if loaded.dirty {
            loaded.rebuild_rows(tree, show_files);
        }
        if let Some(r) = loaded.reveal.take() {
            loaded.scroll_to = loaded.rows.iter().position(|row| row.0 == r);
        }
        if !ctx.egui_wants_keyboard_input() {
            loaded.handle_keys(ctx, tree, show_files);
            if loaded.dirty {
                loaded.rebuild_rows(tree, show_files);
            }
        }

        let row_h = 20.0;
        let bar_color = ui.visuals().selection.bg_fill.gamma_multiply(0.8);
        let dir_color = ui.visuals().strong_text_color();
        let weak = ui.visuals().weak_text_color();

        let mut builder = TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::remainder().at_least(250.0).clip(true))
            .column(Column::initial(95.0).at_least(60.0))
            .column(Column::initial(150.0).at_least(80.0))
            .column(Column::initial(100.0).at_least(60.0))
            .column(Column::initial(90.0).at_least(60.0));
        if let Some(r) = loaded.scroll_to.take() {
            builder = builder.scroll_to_row(r, None);
        }

        let header = |ui: &mut egui::Ui, key: SortKey, label: &str, sort_clicked: &mut Option<SortKey>| {
            let arrow = if cur_key == key { if cur_desc { " ▼" } else { " ▲" } } else { "" };
            if ui.selectable_label(cur_key == key, RichText::new(format!("{label}{arrow}")).strong()).clicked() {
                *sort_clicked = Some(key);
            }
        };

        builder
            .header(row_h + 2.0, |mut h| {
                h.col(|ui| header(ui, SortKey::Name, t.name, &mut sort_clicked));
                h.col(|ui| header(ui, SortKey::Size, t.size, &mut sort_clicked));
                h.col(|ui| {
                    ui.label(RichText::new(t.percent).strong());
                });
                h.col(|ui| header(ui, SortKey::Files, t.files, &mut sort_clicked));
                h.col(|ui| header(ui, SortKey::Dirs, t.folders, &mut sort_clicked));
            })
            .body(|body| {
                body.rows(row_h, loaded.rows.len(), |mut row| {
                    let (idx, depth) = loaded.rows[row.index()];
                    let n = &tree.nodes[idx as usize];
                    let expandable = if show_files { !n.children.is_empty() } else { n.dirs > 0 };
                    let expanded = loaded.expanded[idx as usize];
                    row.set_selected(loaded.selected == Some(idx));

                    row.col(|ui| {
                        ui.add_space(depth as f32 * 16.0);
                        let (rect, resp) = ui.allocate_exact_size(Vec2::new(14.0, row_h), Sense::click());
                        if expandable {
                            let c = rect.center();
                            let s = 4.0;
                            let color = if resp.hovered() { ui.visuals().strong_text_color() } else { ui.visuals().text_color() };
                            let pts = if expanded {
                                vec![c + Vec2::new(-s, -s * 0.5), c + Vec2::new(s, -s * 0.5), c + Vec2::new(0.0, s * 0.7)]
                            } else {
                                vec![c + Vec2::new(-s * 0.5, -s), c + Vec2::new(-s * 0.5, s), c + Vec2::new(s * 0.7, 0.0)]
                            };
                            ui.painter().add(egui::Shape::convex_polygon(pts, color, egui::Stroke::NONE));
                            if resp.clicked() {
                                action = Some(RowAction::Toggle(idx));
                            }
                        }
                        let name = if idx == 0 { tree.root_path().to_string_lossy() } else { n.name.as_ref().into() };
                        let text = if n.is_dir {
                            RichText::new(format!("📁 {name}")).color(dir_color)
                        } else {
                            RichText::new(format!("📄 {name}"))
                        };
                        let text = if n.error { text.color(ui.visuals().warn_fg_color) } else { text };
                        ui.add(egui::Label::new(text).truncate().selectable(false));
                    });
                    row.col(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(fmt::size(n.size));
                        });
                    });
                    row.col(|ui| {
                        let parent_size = if n.parent == crate::tree::NO_PARENT {
                            n.size
                        } else {
                            tree.nodes[n.parent as usize].size
                        };
                        let frac = if parent_size == 0 { 0.0 } else { n.size as f32 / parent_size as f32 };
                        let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), row_h - 6.0), Sense::hover());
                        let painter = ui.painter();
                        painter.rect_filled(rect, 2.0, ui.visuals().extreme_bg_color);
                        let mut bar = rect;
                        bar.set_width(rect.width() * frac);
                        painter.rect_filled(bar, 2.0, bar_color);
                        painter.text(
                            rect.right_center() - Vec2::new(4.0, 0.0),
                            egui::Align2::RIGHT_CENTER,
                            format!("{:.1} %", frac * 100.0),
                            egui::FontId::proportional(12.0),
                            ui.visuals().text_color(),
                        );
                    });
                    row.col(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(fmt::count(n.files, sep));
                        });
                    });
                    row.col(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if n.is_dir {
                                ui.label(fmt::count(n.dirs, sep));
                            } else {
                                ui.label(RichText::new("–").color(weak));
                            }
                        });
                    });

                    let resp = row.response();
                    if resp.clicked() && action.is_none() {
                        action = Some(RowAction::Select(idx));
                    }
                    if resp.double_clicked() && expandable {
                        action = Some(RowAction::Toggle(idx));
                    }
                    resp.context_menu(|ui| {
                        if n.is_dir {
                            if ui.button(if expanded { t.collapse } else { t.expand_all }).clicked() {
                                action = Some(if expanded { RowAction::Toggle(idx) } else { RowAction::ExpandAll(idx) });
                                ui.close();
                            }
                            if show_treemap && ui.button(t.show_in_treemap).clicked() {
                                action = Some(RowAction::ShowInMap(idx));
                                ui.close();
                            }
                            if idx != 0 && !live && ui.button(t.scan_this).clicked() {
                                action = Some(RowAction::ScanHere(idx));
                                ui.close();
                            }
                            ui.separator();
                        }
                        if ui.button(t.open).clicked() {
                            action = Some(RowAction::Open(idx));
                            ui.close();
                        }
                        if ui.button(t.copy_path).clicked() {
                            action = Some(RowAction::CopyPath(idx));
                            ui.close();
                        }
                    });
                });
            });

        if let Some(a) = action {
            match a {
                RowAction::Toggle(i) => {
                    loaded.toggle(i);
                    loaded.selected = Some(i);
                }
                RowAction::Select(i) => loaded.selected = Some(i),
                RowAction::ExpandAll(i) => loaded.expand_all(tree, i),
                RowAction::ShowInMap(i) => loaded.map.zoom(tree, i),
                RowAction::Open(i) => platform::open_in_file_manager(&tree.full_path(i), tree.nodes[i as usize].is_dir),
                RowAction::CopyPath(i) => ctx.copy_text(tree.full_path(i).to_string_lossy().into_owned()),
                RowAction::ScanHere(i) => {
                    let path = tree.full_path(i).to_string_lossy().into_owned();
                    drop(guard);
                    self.path_input = path;
                    self.start_scan();
                    return;
                }
            }
        }

        drop(guard);
        if let Some(key) = sort_clicked {
            let desc = if key == self.sort.0 { !self.sort.1 } else { key != SortKey::Name };
            self.sort = (key, desc);
            if let Some(v) = &mut self.view {
                if live {
                    // Sort just the open folders now; the full sort follows when the scan ends.
                    v.last_sort = None;
                } else {
                    v.tree.lock().unwrap().sort(key, desc);
                }
                v.dirty = true;
            }
        }
    }
}

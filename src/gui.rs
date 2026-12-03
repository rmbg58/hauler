//! Optional lightweight GUI (feature "gui"). Agent scenarios never compile this module.
//!
//! Design: macOS / Apple HIG. Three rules drive the layout:
//!
//!   1. **Hierarchy by weight and colour, not by boxes.** One primary action
//!      (filled accent button), everything else is quiet. Secondary fields
//!      (connections / rate limit / token) are hidden behind one disclosure row
//!      so the default state is three controls, not seven.
//!   2. **Show decisions, not internals.** A task row leads with the file name
//!      and its state; the task id, the mirror list and the byte counters that
//!      nobody acts on are demoted to a tooltip. A number earns its place only if
//!      it changes what you would do next.
//!   3. **Space is the separator.** Cards on a grouped background, one hairline
//!      between chrome and content - no nested bordered boxes.
//!
//! Two platform traps this module has to handle, both learned the hard way:
//!
//!   * **CJK glyphs.** egui's bundled fonts contain no Han characters at all, so
//!     Chinese renders as tofu unless a CJK face is installed explicitly. We load
//!     SF Pro for Latin and a system CJK face for Han, then fall back to English
//!     labels if no CJK face exists.
//!   * **Never block the UI thread on the network.** `submit()` runs HEAD probes
//!     to rank mirrors; doing that inside `update()` freezes the window. Every
//!     network call is spawned onto the tokio runtime.
use crate::app::App;
use crate::model::{TaskKind, TaskResult, TaskStatus};
use crate::naming::derive_submission_output;
use crate::ratelimit::parse_speed;
use crate::settings::{Settings, Theme};
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontFamily, FontId, Layout, Margin, RichText, Sense,
    Stroke, TextStyle, Vec2,
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ---------------------------------------------------------------- typography

/// Latin faces, most preferred first. SF is the system face on macOS.
const LATIN_FONTS: &[&str] = &[
    "/System/Library/Fonts/SFNS.ttf",
    "/System/Library/Fonts/HelveticaNeue.ttc",
    "/System/Library/Fonts/Helvetica.ttc",
    "C:\\Windows\\Fonts\\segoeui.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
];

/// Named font family used for runs that mix Han and digits (see `install_fonts`).
const CJK_UI: &str = "ui-cjk";

/// Faces that contain Han glyphs, most preferred first.
const CJK_FONTS: &[&str] = &[
    "/System/Library/Fonts/PingFang.ttc",
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
    "/System/Library/Fonts/STHeiti Light.ttc",
    "/System/Library/Fonts/Supplemental/Songti.ttc",
    "C:\\Windows\\Fonts\\msyh.ttc",
    "C:\\Windows\\Fonts\\segoeui.ttf",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
];

// ------------------------------------------------------------------- palette

/// Apple system colours. Two fixed palettes rather than live theme following:
/// a native window repainting its whole palette mid-session looks worse than
/// simply matching the appearance that was active at launch.
#[derive(Clone)]
struct Palette {
    /// Grouped background behind the cards.
    bg: Color32,
    /// Card / chrome surface.
    surface: Color32,
    /// Hairline between chrome and content.
    separator: Color32,
    /// Primary label colour.
    text: Color32,
    /// Secondary label colour (metrics, captions).
    secondary: Color32,
    /// Tertiary - disabled, placeholder.
    tertiary: Color32,
    /// Filled control background (secondary buttons).
    control: Color32,
    control_hover: Color32,
    /// Progress track.
    track: Color32,
    /// Text field fill. Sits on `surface`, so it must differ from it but stay
    /// quiet - Apple uses a flat grey well, not a bordered box.
    field: Color32,
    accent: Color32,
    green: Color32,
    orange: Color32,
    red: Color32,
}

impl Palette {
    fn light() -> Self {
        Self {
            bg: Color32::from_rgb(0xF2, 0xF2, 0xF7),
            surface: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            separator: Color32::from_rgb(0xE3, 0xE3, 0xE8),
            text: Color32::from_rgb(0x1C, 0x1C, 0x1E),
            secondary: Color32::from_rgb(0x86, 0x86, 0x8B),
            tertiary: Color32::from_rgb(0xB8, 0xB8, 0xBE),
            control: Color32::from_rgb(0xE9, 0xE9, 0xEE),
            control_hover: Color32::from_rgb(0xDE, 0xDE, 0xE4),
            track: Color32::from_rgb(0xE6, 0xE6, 0xEB),
            field: Color32::from_rgb(0xF2, 0xF2, 0xF7),
            accent: Color32::from_rgb(0x00, 0x7A, 0xFF),
            green: Color32::from_rgb(0x34, 0xC7, 0x59),
            orange: Color32::from_rgb(0xFF, 0x95, 0x00),
            red: Color32::from_rgb(0xFF, 0x3B, 0x30),
        }
    }

    fn dark() -> Self {
        Self {
            bg: Color32::from_rgb(0x1C, 0x1C, 0x1E),
            surface: Color32::from_rgb(0x2C, 0x2C, 0x2E),
            separator: Color32::from_rgb(0x38, 0x38, 0x3A),
            text: Color32::from_rgb(0xF5, 0xF5, 0xF7),
            secondary: Color32::from_rgb(0x98, 0x98, 0x9D),
            tertiary: Color32::from_rgb(0x63, 0x63, 0x68),
            control: Color32::from_rgb(0x3A, 0x3A, 0x3C),
            control_hover: Color32::from_rgb(0x48, 0x48, 0x4A),
            track: Color32::from_rgb(0x3A, 0x3A, 0x3C),
            field: Color32::from_rgb(0x1E, 0x1E, 0x20),
            accent: Color32::from_rgb(0x0A, 0x84, 0xFF),
            green: Color32::from_rgb(0x30, 0xD1, 0x58),
            orange: Color32::from_rgb(0xFF, 0x9F, 0x0A),
            red: Color32::from_rgb(0xFF, 0x45, 0x3A),
        }
    }
}

/// Read the appearance that was active when the app launched.
fn system_is_dark() -> bool {
    if let Ok(v) = std::env::var("HAULER_THEME") {
        return v.eq_ignore_ascii_case("dark");
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .output()
        {
            return String::from_utf8_lossy(&out.stdout).trim().eq_ignore_ascii_case("dark");
        }
    }
    false
}

// --------------------------------------------------------------------- fonts

fn install_fonts(ctx: &egui::Context) -> bool {
    let mut fonts = egui::FontDefinitions::default();

    let mut order: Vec<String> = Vec::new();
    for (name, candidates) in [("latin", LATIN_FONTS), ("cjk", CJK_FONTS)] {
        for p in candidates {
            if let Ok(bytes) = std::fs::read(p) {
                if bytes.len() < 1024 {
                    continue;
                }
                fonts.font_data.insert(name.to_owned(), Arc::new(egui::FontData::from_owned(bytes)));
                order.push(name.to_owned());
                tracing::info!(font = %p, family = name, "font installed");
                break;
            }
        }
    }
    if !order.contains(&"cjk".to_string()) {
        tracing::warn!(
            "no CJK font found; UI falls back to English labels. \
             Install a font with Han glyphs (PingFang / Microsoft YaHei / Noto Sans CJK)."
        );
    }

    // Insert in front so our faces win, keeping egui's built-ins as last resort.
    for i in (0..order.len()).rev() {
        let name = order[i].clone();
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            let list = fonts.families.entry(family).or_default();
            list.insert(0, name.clone());
        }
    }
    let has_cjk = order.iter().any(|n| n == "cjk");
    // One face for EVERY run: PingFang / Noto CJK carry Latin glyphs too. With
    // the Latin face first, "默认连接数 16" is typeset in two faces and the
    // digits sit a pixel off the Han baseline - which is exactly the "中文和
    // 数字错位" the screenshots showed. Putting the CJK face first fixes all
    // mixed-script rows at once, including modal labels and button text.
    if has_cjk {
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            let list = fonts.families.entry(family).or_default();
            if let Some(pos) = list.iter().position(|n| n == "cjk") {
                let name = list.remove(pos);
                list.insert(0, name);
            }
        }
    }
    // A family that starts with the Han face, for runs that mix Chinese and
    // digits. In `Proportional` the Latin face comes first, so "进行中 1" is set
    // in two different fonts: the digit lands about a pixel below the Han
    // baseline, and the space between them takes the Latin face's narrow
    // advance, so the number ends up glued to the text. One face for the whole
    // run gives one baseline and consistent spacing.
    if has_cjk {
        let mut fam = vec!["cjk".to_string()];
        for name in fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default() {
            if name != "cjk" {
                fam.push(name);
            }
        }
        fonts.families.insert(FontFamily::Name(CJK_UI.into()), fam);
    }
    ctx.set_fonts(fonts);
    has_cjk
}

fn apply_style(ctx: &egui::Context, p: &Palette, dark: bool) {
    let mut v = if dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.panel_fill = p.bg;
    v.window_fill = p.surface;
    v.extreme_bg_color = p.track; // progress track + text edit background
    v.faint_bg_color = p.control;
    v.override_text_color = Some(p.text);
    v.hyperlink_color = p.accent;
    v.selection.bg_fill = p.accent.gamma_multiply(0.28);
    v.selection.stroke = Stroke::new(1.0_f32, p.accent);

    // One corner radius everywhere: 8 for controls, 12 for cards (set per-card).
    let r = CornerRadius::same(8);
    for w in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.corner_radius = r;
    }
    v.widgets.noninteractive.bg_stroke = Stroke::NONE;
    v.widgets.inactive.weak_bg_fill = p.control;
    v.widgets.inactive.bg_stroke = Stroke::NONE;
    v.widgets.hovered.weak_bg_fill = p.control_hover;
    v.widgets.hovered.bg_stroke = Stroke::NONE;
    v.widgets.active.weak_bg_fill = p.control_hover;
    v.widgets.active.bg_stroke = Stroke::NONE;
    v.widgets.open.weak_bg_fill = p.control;
    ctx.set_visuals(v);

    ctx.style_mut(|s| {
        s.text_styles = [
            (TextStyle::Heading, FontId::new(19.0, FontFamily::Proportional)),
            (TextStyle::Body, FontId::new(13.0, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(13.0, FontFamily::Proportional)),
            (TextStyle::Small, FontId::new(11.5, FontFamily::Proportional)),
            (TextStyle::Monospace, FontId::new(12.0, FontFamily::Monospace)),
        ]
        .into();
        s.spacing.item_spacing = Vec2::new(8.0, 8.0);
        s.spacing.button_padding = Vec2::new(14.0, 6.0);
        s.spacing.interact_size.y = 28.0;
        s.spacing.scroll.bar_width = 6.0;
        s.spacing.scroll.floating = true;
    });
}

/// Window/taskbar icon. Stored as raw RGBA rather than PNG so the GUI feature
/// does not have to pull in an image decoder just to show 128x128 pixels.
const ICON_RGBA: &[u8] = include_bytes!("../assets/icon-128.rgba");

fn window_icon() -> egui::IconData {
    egui::IconData {
        rgba: ICON_RGBA.to_vec(),
        width: 128,
        height: 128,
    }
}

pub fn run(work_dir: PathBuf) -> anyhow::Result<()> {
    let app = App::new(work_dir.clone())?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("hauler")
            .with_icon(window_icon())
            .with_inner_size([900.0, 620.0])
            .with_min_inner_size([760.0, 520.0]),
        ..Default::default()
    };
    eframe::run_native(
        "hauler",
        options,
        Box::new(move |cc| Ok(Box::new(DownloadGui::new(app, cc, work_dir)))),
    )
    .map_err(|e| anyhow::anyhow!("GUI error: {}", e))
}

/// Pick a label without borrowing `self` inside a closure that also mutates it.
fn l(cjk: bool, cn: &'static str, en: &'static str) -> &'static str {
    if cjk { cn } else { en }
}

/// Which records a pending removal would touch.
#[derive(Clone)]
enum RemoveTarget {
    One(String),
    Many(Vec<String>),
}

/// Deletion is two-step: removal of the record is the default, and deleting the
/// downloaded bytes needs its own explicit confirmation listing the paths.
#[derive(Clone)]
enum RemoveDialog {
    Choose { target: RemoveTarget },
    ConfirmFiles { target: RemoveTarget },
}

struct DownloadGui {
    app: Arc<App>,
    rt: tokio::runtime::Handle,
    work_dir: PathBuf,
    settings: Settings,
    /// Unsaved copy edited in the settings sheet; `None` means the sheet is shut.
    settings_draft: Option<Settings>,
    settings_error: Option<String>,
    p: Palette,
    tasks: Vec<TaskResult>,
    selected: Option<String>,
    hover_row: Option<String>,
    url_input: String,
    output_input: String,
    token_input: String,
    speed_input: String,
    connections: usize,
    show_advanced: bool,
    cjk: bool,
    status: Arc<Mutex<String>>,
    busy: Arc<Mutex<bool>>,
    last_refresh: std::time::Instant,
    /// Last non-zero throughput per task, with the time it was seen.
    ///
    /// The engine samples throughput once a second; a peer that stalls for part
    /// of a window yields 0 bps, and dropping the text on that sample made the
    /// metrics line blink and the row reflow. Holding the last value for a few
    /// seconds keeps the line stable without inventing throughput.
    speed_memo: std::collections::HashMap<String, StickySpeed>,
    /// Set by the remove buttons; never act on a delete without this dialog.
    pending_remove: Option<RemoveDialog>,
    /// Checkbox list inside the "Clear records" sheet. `None` = sheet closed.
    batch_picker: Option<Vec<(String, bool, String)>>,
    /// Debug-build only: `HAULER_SNAPSHOT=/path.png` draws a few frames, dumps
    /// the framebuffer and exits. Reading the framebuffer through the renderer
    /// rather than the window server means documentation screenshots do not
    /// depend on the display being awake or unlocked.
    #[cfg(debug_assertions)]
    snapshot: Option<(PathBuf, u32)>,
}

impl DownloadGui {
    fn new(app: App, cc: &eframe::CreationContext<'_>, work_dir: PathBuf) -> Self {
        let cjk = install_fonts(&cc.egui_ctx);
        let settings = crate::settings::load(&work_dir);
        let dark = match settings.theme {
            Theme::System => system_is_dark(),
            Theme::Light => false,
            Theme::Dark => true,
        };
        let p = if dark { Palette::dark() } else { Palette::light() };
        apply_style(&cc.egui_ctx, &p, dark);
        let gui = Self {
            app: Arc::new(app),
            rt: tokio::runtime::Handle::current(),
            work_dir,
            settings: settings.clone(),
            settings_draft: None,
            settings_error: None,
            p,
            tasks: Vec::new(),
            selected: None,
            hover_row: None,
            url_input: String::new(),
            output_input: String::new(),
            token_input: String::new(),
            speed_input: settings.max_speed.clone(),
            connections: settings.connections,
            show_advanced: false,
            cjk,
            status: Arc::new(Mutex::new(String::new())),
            busy: Arc::new(Mutex::new(false)),
            last_refresh: std::time::Instant::now() - Duration::from_secs(1),
            speed_memo: std::collections::HashMap::new(),
            pending_remove: None,
            batch_picker: None,
            #[cfg(debug_assertions)]
            snapshot: std::env::var("HAULER_SNAPSHOT").ok().map(|p| (PathBuf::from(p), 0)),
        };
        // Debug only: lets the disclosure sections be screenshotted without
        // synthesising a click on the user's desktop.
        #[cfg(debug_assertions)]
        let mut gui = gui;
        #[cfg(debug_assertions)]
        if std::env::var("HAULER_SNAPSHOT_ADV").is_ok() {
            gui.show_advanced = true;
        }
        gui
    }

    fn refresh(&mut self) {
        // Listing is a local state read (no network), safe to block on.
        if let Ok(tasks) = self.rt.block_on(self.app.list()) {
            self.tasks = tasks;
            // In-progress work floats to the top; finished work settles below.
            self.tasks.sort_by(|a, b| status_rank(&a.status).cmp(&status_rank(&b.status)));

            let now = std::time::Instant::now();
            for t in &self.tasks {
                if let Some(bps) = t.speed_bps.filter(|&b| b > 0) {
                    self.speed_memo.insert(
                        t.task_id.clone(),
                        StickySpeed { bps, eta: t.eta_secs, at: now },
                    );
                }
            }
            // Three seconds: long enough to bridge a stalled sample, short
            // enough that a genuinely stopped task stops claiming a rate.
            self.speed_memo
                .retain(|_, s| now.duration_since(s.at) < Duration::from_secs(3));
            tracing::debug!(
                tasks = self.tasks.len(),
                bytes = self.tasks.iter().map(|t| t.downloaded).sum::<u64>(),
                "gui refresh"
            );
        }
    }

    fn set_status(&self, msg: impl Into<String>) {
        if let Ok(mut s) = self.status.lock() {
            *s = msg.into();
        }
    }

    fn status_text(&self) -> String {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }

    fn is_busy(&self) -> bool {
        self.busy.lock().map(|b| *b).unwrap_or(false)
    }

    /// Submit every URL in the box (one per line). The common one-link case is
    /// identical to before; multiple links share the connection/cap/token but
    /// each gets its own derived output name.
    fn add_downloads(&mut self) {
        let cjk = self.cjk;
        let urls: Vec<String> = self
            .url_input
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if urls.is_empty() {
            self.set_status(l(cjk, "请先粘贴链接", "Paste a link first"));
            return;
        }
        let out_override = self.output_input.trim().to_string();
        if urls.len() > 1 && !out_override.is_empty() {
            self.set_status(l(
                cjk,
                "多个链接不能共用一个输出路径，请清空「输出路径」",
                "Multiple links cannot share one output path; clear the Save as field",
            ));
            return;
        }
        let cap = if self.speed_input.trim().is_empty() {
            None
        } else {
            match parse_speed(self.speed_input.trim()) {
                Ok(0) => None,
                Ok(n) => Some(n),
                Err(e) => {
                    self.set_status(format!("--max-speed: {}", e));
                    return;
                }
            }
        };
        let headers = if self.token_input.trim().is_empty() {
            Vec::new()
        } else {
            vec![(
                "Authorization".to_string(),
                format!("Bearer {}", self.token_input.trim()),
            )]
        };
        let conn = self.connections;
        let app = self.app.clone();
        let status = self.status.clone();
        let busy = self.busy.clone();
        if let Ok(mut b) = busy.lock() {
            *b = true;
        }
        self.set_status(format!(
            "{} {}",
            l(cjk, "正在提交", "Submitting"),
            urls.len()
        ));

        // All network work happens off the UI thread. Each accepted task is
        // started in its own task so one slow HEAD probe does not block others.
        self.rt.spawn(async move {
            let mut ok = 0usize;
            let mut errors: Vec<String> = Vec::new();
            for url in urls {
                let out = if out_override.is_empty() {
                    derive_submission_output(&url)
                } else {
                    out_override.clone()
                };
                if out.is_empty() {
                    errors.push(format!("{}: no output name", url));
                    continue;
                }
                match app
                    .submit(&url, &out, Some(conn), None, false, headers.clone(), cap, false)
                    .await
                {
                    Ok(r) => {
                        let id = r.task_id.clone();
                        let task_app = app.clone();
                        tokio::spawn(async move {
                            let _ = task_app.start(&id).await;
                        });
                        ok += 1;
                    }
                    Err(e) => errors.push(format!("{}: {}", url, e)),
                }
            }
            if let Ok(mut b) = busy.lock() {
                *b = false;
            }
            let msg = if errors.is_empty() {
                format!("{} {} {}", l(cjk, "已添加", "Added"), ok, l(cjk, "个任务", "task(s)"))
            } else {
                format!(
                    "{} {} {}，{} {}：{}",
                    l(cjk, "已添加", "Added"),
                    ok,
                    l(cjk, "个任务", "task(s)"),
                    errors.len(),
                    l(cjk, "个失败", "failed"),
                    errors[0]
                )
            };
            if let Ok(mut s) = status.lock() {
                *s = msg;
            }
        });

        self.url_input.clear();
        self.output_input.clear();
        self.token_input.clear();
    }

    /// Delete task records. `delete_file` is never implied by clicking a remove
    /// button: the dialog sets it explicitly after a second confirmation.
    /// Same local-state path as pause and cancel - a file write, not a network
    /// call - so blocking here is fine.
    fn remove_task(&mut self, id: String, delete_file: bool) {
        let app = self.app.clone();
        match self.rt.block_on(app.remove(&[id], false, delete_file)) {
            Ok(v) => {
                let n = v["removed"].as_u64().unwrap_or(0);
                let d = v["deleted_files"].as_u64().unwrap_or(0);
                self.selected = None;
                let msg = if self.cjk {
                    format!("已删除 {} 条记录，删除 {} 个文件", n, d)
                } else {
                    format!("Removed {} record(s), deleted {} file(s)", n, d)
                };
                self.set_status(msg);
            }
            Err(e) => self.set_status(e.to_string()),
        }
        self.refresh();
    }

    /// Delete an explicit set of records chosen with the row checkboxes.
    fn remove_many(&mut self, ids: Vec<String>, delete_file: bool) {
        let app = self.app.clone();
        match self.rt.block_on(app.remove(&ids, false, delete_file)) {
            Ok(v) => {
                let n = v["removed"].as_u64().unwrap_or(0);
                let d = v["deleted_files"].as_u64().unwrap_or(0);
                self.set_status(format!(
                    "{} {} / {} {}",
                    l(self.cjk, "已删除", "Removed"),
                    n,
                    l(self.cjk, "条记录，删除", "record(s), deleted"),
                    d
                ));
            }
            Err(e) => self.set_status(e.to_string()),
        }
        self.batch_picker = None;
        self.selected = None;
        self.refresh();
    }

    /// Only regular files can be offered for deletion. Repository and torrent
    /// tasks write a directory, which the engine deliberately never removes
    /// recursively (it may hold files the user put there).
    fn removable_files(&self, target: &RemoveTarget) -> Vec<String> {
        let tasks: Vec<&TaskResult> = match target {
            RemoveTarget::One(id) => self.tasks.iter().filter(|t| &t.task_id == id).collect(),
            RemoveTarget::Many(ids) => self.tasks.iter().filter(|t| ids.contains(&t.task_id)).collect(),
        };
        tasks
            .iter()
            .filter(|t| std::fs::metadata(&t.path).map(|m| m.is_file()).unwrap_or(false))
            .map(|t| t.path.clone())
            .collect()
    }

    /// The confirmation step. Nothing is deleted until the user makes an
    /// explicit choice, and "records only" is the safe default button.
    fn draw_remove_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.pending_remove.clone() else { return };
        let target = match &dialog {
            RemoveDialog::Choose { target } | RemoveDialog::ConfirmFiles { target } => target.clone(),
        };
        let files = self.removable_files(&target);
        let p = self.p.clone();
        let cjk = self.cjk;

        enum Action {
            Close,
            Show(RemoveDialog),
            Apply(RemoveTarget, bool),
        }
        let mut action: Option<Action> = None;

        egui::Modal::new(egui::Id::new("hauler-remove-confirm")).show(ctx, |ui| {
            ui.set_width(400.0);
            ui.label(
                RichText::new(l(cjk, "删除记录", "Remove records"))
                    .size(16.0)
                    .strong()
                    .color(p.text),
            );
            ui.add_space(10.0);

            match &dialog {
                RemoveDialog::Choose { .. } => {
                    let intro: String = match &target {
                        RemoveTarget::One(_) => l(
                            cjk,
                            "只删除这条任务记录，已下载的文件默认保留在磁盘上。",
                            "Only this task record is removed. The downloaded file stays on disk by default.",
                        ).to_string(),
                        RemoveTarget::Many(ids) => if cjk {
                            format!("只删除选中的 {} 条记录，已下载的文件默认保留在磁盘上。", ids.len())
                        } else {
                            format!("Only the {} selected records are removed. Downloaded files stay on disk by default.", ids.len())
                        },
                    };
                    ui.label(RichText::new(intro).size(12.5).color(p.secondary));
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(l(
                            cjk,
                            "要一并删除已下载的文件吗？删除后无法恢复。",
                            "Also delete the downloaded files? This cannot be undone.",
                        ))
                        .size(12.5)
                        .color(p.text),
                    );
                    if files.is_empty() {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(l(
                                cjk,
                                "没有可删除的文件（目录型任务的文件始终保留）。",
                                "No deletable files (directory outputs are always kept).",
                            ))
                            .size(11.5)
                            .color(p.tertiary),
                        );
                    }
                }
                RemoveDialog::ConfirmFiles { .. } => {
                    ui.label(
                        RichText::new(l(
                            cjk,
                            "将永久删除以下文件，无法恢复：",
                            "These files will be permanently deleted:",
                        ))
                        .size(12.5)
                        .color(p.red),
                    );
                    ui.add_space(4.0);
                    for path in files.iter().take(5) {
                        ui.add(egui::Label::new(RichText::new(path).size(11.5).color(p.secondary)).truncate());
                    }
                    if files.len() > 5 {
                        ui.label(
                            RichText::new(format!("… +{}", files.len() - 5))
                                .size(11.5)
                                .color(p.tertiary),
                        );
                    }
                }
            }

            ui.add_space(16.0);
            ui.horizontal(|ui| {
                if action_button(ui, &p, l(cjk, "取消", "Cancel"), 30.0, ButtonStyle::Quiet, true).clicked() {
                    action = Some(Action::Close);
                }
                match &dialog {
                    RemoveDialog::Choose { .. } => {
                        // The safe choice is also the primary and first action.
                        if action_button(ui, &p, l(cjk, "只删记录", "Records only"), 30.0, ButtonStyle::Primary, true).clicked() {
                            action = Some(Action::Apply(target.clone(), false));
                        }
                        if !files.is_empty()
                            && ui
                                .add(egui::Button::new(
                                    RichText::new(l(cjk, "同时删除文件…", "Also delete files…")).color(p.red),
                                ))
                                .clicked()
                        {
                            action = Some(Action::Show(RemoveDialog::ConfirmFiles {
                                target: target.clone(),
                            }));
                        }
                    }
                    RemoveDialog::ConfirmFiles { .. } => {
                        if action_button(ui, &p, l(cjk, "返回", "Back"), 30.0, ButtonStyle::Quiet, true).clicked() {
                            action = Some(Action::Show(RemoveDialog::Choose {
                                target: target.clone(),
                            }));
                        }
                        if ui
                            .add(egui::Button::new(
                                RichText::new(l(cjk, "确认删除文件", "Delete files")).color(p.red),
                            ))
                            .clicked()
                        {
                            action = Some(Action::Apply(target.clone(), true));
                        }
                    }
                }
            });
        });

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            action = Some(Action::Close);
        }
        match action {
            Some(Action::Close) => self.pending_remove = None,
            Some(Action::Show(d)) => self.pending_remove = Some(d),
            Some(Action::Apply(t, delete_file)) => {
                self.pending_remove = None;
                match t {
                    RemoveTarget::One(id) => self.remove_task(id, delete_file),
                    RemoveTarget::Many(ids) => self.remove_many(ids, delete_file),
                }
            }
            None => {}
        }
    }

    /// One sheet replaces the old "batch mode". Clicking 清除记录 opens the
    /// list with everything selected; untick what to keep, then either remove
    /// records (safe) or go through the file-deletion confirmation.
    fn draw_batch_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut rows) = self.batch_picker.clone() else { return };
        let p = self.p.clone();
        let cjk = self.cjk;
        let mut cancel = false;
        let mut records = false;
        let mut files = false;
        let mut select_all: Option<bool> = None;
        let selected = rows.iter().filter(|r| r.1).count();
        let ids: Vec<String> = rows.iter().filter(|r| r.1).map(|r| r.0.clone()).collect();
        let file_count = self.removable_files(&RemoveTarget::Many(ids.clone())).len();

        egui::Modal::new(egui::Id::new("hauler-clear-records")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.label(
                RichText::new(l(cjk, "清除记录", "Clear records"))
                    .size(16.0)
                    .strong()
                    .color(p.text),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new(l(
                    cjk,
                    "勾选要删除的记录，文件默认保留。",
                    "Tick the records to remove. Files are kept by default.",
                ))
                .size(12.5)
                .color(p.secondary),
            );
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if action_button(ui, &p, l(cjk, "全选", "Select all"), 26.0, ButtonStyle::Quiet, true).clicked() {
                    select_all = Some(true);
                }
                if action_button(ui, &p, l(cjk, "全不选", "Select none"), 26.0, ButtonStyle::Quiet, true).clicked() {
                    select_all = Some(false);
                }
                ui.label(RichText::new(format!("{} / {}", selected, rows.len())).size(12.0).color(p.secondary));
            });
            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .max_height(240.0)
                .show(ui, |ui| {
                    for row in &mut rows {
                        ui.checkbox(&mut row.1, &row.2);
                    }
                });
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if action_button(ui, &p, l(cjk, "取消", "Cancel"), 30.0, ButtonStyle::Quiet, true).clicked() {
                    cancel = true;
                }
                let label = if cjk {
                    format!("删除所选记录 ({})", selected)
                } else {
                    format!("Delete records ({})", selected)
                };
                if action_button(ui, &p, &label, 30.0, ButtonStyle::Primary, selected > 0).clicked() {
                    records = true;
                }
                if file_count > 0
                    && action_button(
                        ui,
                        &p,
                        l(cjk, "同时删除文件…", "Also delete files…"),
                        30.0,
                        ButtonStyle::Danger,
                        selected > 0,
                    )
                    .clicked()
                {
                    files = true;
                }
            });
        });

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            cancel = true;
        }
        if cancel {
            self.batch_picker = None;
            return;
        }
        if let Some(v) = select_all {
            for row in &mut rows {
                row.1 = v;
            }
            self.batch_picker = Some(rows);
        }
        if records {
            self.remove_many(ids, false);
        } else if files {
            self.batch_picker = None;
            self.pending_remove = Some(RemoveDialog::ConfirmFiles {
                target: RemoveTarget::Many(ids),
            });
        }
    }

    /// Preferences sheet. Edited in a draft so Cancel and Esc change nothing,
    /// including the palette: swapping themes mid-edit looks broken.
    fn draw_settings(&mut self, ctx: &egui::Context) {
        let Some(mut draft) = self.settings_draft.clone() else { return };
        let p = self.p.clone();
        let cjk = self.cjk;
        let effective = crate::settings::effective_download_dir(&self.work_dir);
        let mut save = false;
        let mut cancel = false;

        egui::Modal::new(egui::Id::new("hauler-settings")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.label(
                RichText::new(l(cjk, "设置", "Settings"))
                    .size(16.0)
                    .strong()
                    .color(p.text),
            );
            ui.add_space(12.0);

            ui.label(RichText::new(l(cjk, "默认下载目录", "Default download folder")).size(12.5).color(p.text));
            ui.add_space(4.0);
            field(
                ui,
                &p,
                &mut draft.download_dir,
                ui.available_width() - 24.0,
                l(cjk, "留空则使用状态目录（下方路径）", "empty = state directory (path below)"),
                false,
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "{}: {}",
                    l(cjk, "当前生效", "effective"),
                    effective.display()
                ))
                .size(11.5)
                .color(p.tertiary),
            );
            ui.add_space(10.0);

            ui.horizontal(|ui| {
                ui.label(RichText::new(l(cjk, "默认连接数", "Default connections")).size(12.5).color(p.text));
                ui.add(egui::DragValue::new(&mut draft.connections).range(1..=64));
            });
            ui.add_space(10.0);

            ui.label(RichText::new(l(cjk, "默认限速", "Default speed cap")).size(12.5).color(p.text));
            ui.add_space(4.0);
            field(
                ui,
                &p,
                &mut draft.max_speed,
                ui.available_width() - 24.0,
                l(cjk, "例如 5M，留空不限速", "e.g. 5M; empty = unlimited"),
                false,
            );
            ui.add_space(10.0);

            ui.label(RichText::new(l(cjk, "外观", "Appearance")).size(12.5).color(p.text));
            ui.horizontal(|ui| {
                ui.radio_value(&mut draft.theme, Theme::System, l(cjk, "跟随系统", "System"));
                ui.radio_value(&mut draft.theme, Theme::Light, l(cjk, "浅色", "Light"));
                ui.radio_value(&mut draft.theme, Theme::Dark, l(cjk, "深色", "Dark"));
            });
            ui.add_space(6.0);
            ui.label(
                RichText::new(l(
                    cjk,
                    "不保存 GitHub token：凭据只在本次提交中使用，不会写入配置文件。",
                    "No GitHub token is stored: credentials are used for this submission only, never written to config.",
                ))
                .size(11.5)
                .color(p.tertiary),
            );

            if let Some(e) = &self.settings_error {
                ui.add_space(6.0);
                ui.label(RichText::new(e).size(11.5).color(p.red));
            }
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if action_button(ui, &p, l(cjk, "取消", "Cancel"), 30.0, ButtonStyle::Quiet, true).clicked() {
                    cancel = true;
                }
                if action_button(ui, &p, l(cjk, "保存", "Save"), 30.0, ButtonStyle::Primary, true).clicked() {
                    save = true;
                }
            });
        });

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            cancel = true;
        }
        if cancel {
            self.settings_draft = None;
            self.settings_error = None;
            return;
        }
        if save {
            let draft = draft.sanitized();
            if !draft.max_speed.is_empty() {
                if let Err(e) = parse_speed(&draft.max_speed) {
                    self.settings_error = Some(format!("{}: {}", l(cjk, "限速格式错误", "bad speed cap"), e));
                    self.settings_draft = Some(draft);
                    return;
                }
            }
            if let Err(e) = crate::settings::save(&self.work_dir, &draft) {
                self.settings_error = Some(e.to_string());
                self.settings_draft = Some(draft);
                return;
            }
            let dark = match draft.theme {
                Theme::System => system_is_dark(),
                Theme::Light => false,
                Theme::Dark => true,
            };
            let palette = if dark { Palette::dark() } else { Palette::light() };
            apply_style(ctx, &palette, dark);
            self.p = palette;
            self.connections = draft.connections;
            self.speed_input = draft.max_speed.clone();
            self.settings = draft;
            self.settings_draft = None;
            self.settings_error = None;
            self.set_status(l(cjk, "设置已保存", "Settings saved"));
        }
    }

    fn action_on_selected(&mut self, action: &str) {
        let Some(id) = self.selected.clone() else { return };
        let cjk = self.cjk;
        let app = self.app.clone();
        match action {
            "start" => {
                let spawn_id = id.clone();
                self.rt.spawn(async move {
                    let _ = app.start(&spawn_id).await;
                });
                self.set_status("");
            }
            // pause/cancel only touch in-memory state - no network, safe to block.
            "pause" => {
                let _ = self.rt.block_on(app.pause(&id));
            }
            "cancel" => {
                let _ = self.rt.block_on(app.cancel(&id));
            }
            "reveal" => {
                if let Some(t) = self.tasks.iter().find(|t| t.task_id == id) {
                    reveal_in_file_manager(&t.path);
                }
            }
            _ => {}
        }
        let _ = cjk;
        self.refresh();
    }

    fn selected_task(&self) -> Option<&TaskResult> {
        let id = self.selected.as_deref()?;
        self.tasks.iter().find(|t| t.task_id == id)
    }
}

// ------------------------------------------------------------------ painting

// ------------------------------------------------------------------ painting

/// A filled gear (eight teeth + a ring), not the "sun with rays" outline that
/// read as a brightness control in the first screenshot.
fn gear_button(ui: &mut egui::Ui, p: &Palette, size: f32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let c = if resp.hovered() { p.text } else { p.secondary };
    let center = rect.center();
    let s = size / 28.0;
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::TAU / 8.0 + std::f32::consts::FRAC_PI_8;
        let d = Vec2::new(a.cos(), a.sin());
        let t = Vec2::new(-d.y, d.x);
        let inner = center + d * (5.3 * s);
        let outer = center + d * (8.4 * s);
        ui.painter().add(egui::Shape::convex_polygon(
            vec![inner + t * 1.8 * s, outer + t * 1.5 * s, outer - t * 1.5 * s, inner - t * 1.8 * s],
            c,
            Stroke::NONE,
        ));
    }
    ui.painter().circle_filled(center, 6.3 * s, c);
    ui.painter().circle_filled(center, 2.6 * s, p.surface);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// Circular delete affordance. The rectangle is allocated even when hidden, so
/// revealing it on hover NEVER moves "Open" or the status text.
fn hover_delete(ui: &mut egui::Ui, p: &Palette, visible: bool, size: f32) -> bool {
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::splat(size),
        if visible { Sense::click() } else { Sense::hover() },
    );
    if !visible {
        return false;
    }
    let c = p.control;
    ui.painter().circle_filled(
        rect.center(),
        size * 0.5,
        Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 150),
    );
    let st = Stroke::new(1.8_f32, p.red);
    let r = size * 0.22;
    ui.painter().line_segment(
        [rect.center() + Vec2::new(-r, -r), rect.center() + Vec2::new(r, r)],
        st,
    );
    ui.painter().line_segment(
        [rect.center() + Vec2::new(r, -r), rect.center() + Vec2::new(-r, r)],
        st,
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

#[derive(Clone, Copy)]
enum ButtonStyle {
    Primary,
    Quiet,
    Danger,
}

/// One button implementation for the whole window: fixed height, vertically
/// centred text, no `small_button` clipping its glyphs.
fn action_button(
    ui: &mut egui::Ui,
    p: &Palette,
    text: &str,
    height: f32,
    style: ButtonStyle,
    enabled: bool,
) -> egui::Response {
    let fg = match style {
        ButtonStyle::Quiet => p.text,
        _ => Color32::WHITE,
    };
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), FontId::proportional(12.5), fg);
    let size = Vec2::new(galley.size().x + 22.0, height);
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    let fill = if !enabled {
        p.control
    } else {
        match style {
            ButtonStyle::Primary => {
                if resp.is_pointer_button_down_on() { p.accent.gamma_multiply(0.8) }
                else if resp.hovered() { p.accent.gamma_multiply(0.92) }
                else { p.accent }
            }
            ButtonStyle::Quiet => {
                if resp.hovered() { p.control_hover } else { p.control }
            }
            ButtonStyle::Danger => {
                if resp.hovered() { p.red } else { p.red.gamma_multiply(0.82) }
            }
        }
    };
    ui.painter().rect_filled(rect, CornerRadius::same(8), fill);
    ui.painter().galley(
        rect.center() - galley.size() * 0.5,
        galley,
        if enabled { fg } else { p.tertiary },
    );
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// A text field drawn as an Apple "well": filled, rounded, borderless until it
/// has focus, when a 2px accent ring appears. egui's own `TextEdit` frame uses
/// `extreme_bg_color`, which on a white surface is invisible - hence this.
fn field(
    ui: &mut egui::Ui,
    p: &Palette,
    buf: &mut String,
    width: f32,
    hint: &str,
    password: bool,
) -> egui::Response {
    let inner = egui::Frame::NONE
        .fill(p.field)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(10, 7))
        .show(ui, |ui| {
            let mut te = egui::TextEdit::singleline(buf)
                .frame(false)
                .desired_width(width)
                .hint_text(RichText::new(hint).color(p.tertiary));
            if password {
                te = te.password(true);
            }
            ui.add(te)
        });
    // Focus ring after the fact: the response only exists once the field is laid out.
    if inner.inner.has_focus() {
        ui.painter().rect_stroke(
            inner.response.rect,
            CornerRadius::same(8),
            Stroke::new(2.0_f32, p.accent),
            egui::StrokeKind::Inside,
        );
    }
    inner.inner
}

/// Same "well" as `field`, but multi-line so one paste can hold several URLs.
fn multiline_field(
    ui: &mut egui::Ui,
    p: &Palette,
    buf: &mut String,
    width: f32,
    hint: &str,
) -> egui::Response {
    let inner = egui::Frame::NONE
        .fill(p.field)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(10, 7))
        .show(ui, |ui| {
            let te = egui::TextEdit::multiline(buf)
                .frame(false)
                .desired_width(width)
                .hint_text(RichText::new(hint).color(p.tertiary));
            ui.add_sized(Vec2::new(width, 38.0), te)
        });
    inner.inner
}

/// Disclosure chevron, drawn as two strokes. U+203A came out as a stray comma
/// with the bundled SF face, and a glyph that is wrong is worse than none.
fn chevron(ui: &mut egui::Ui, open: bool, color: Color32) -> egui::Rect {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(10.0, 10.0), Sense::hover());
    let c = rect.center();
    let r = 3.2;
    let pts = if open {
        vec![
            egui::pos2(c.x - r, c.y - r * 0.5),
            egui::pos2(c.x, c.y + r * 0.6),
            egui::pos2(c.x + r, c.y - r * 0.5),
        ]
    } else {
        vec![
            egui::pos2(c.x - r * 0.5, c.y - r),
            egui::pos2(c.x + r * 0.6, c.y),
            egui::pos2(c.x - r * 0.5, c.y + r),
        ]
    };
    ui.painter()
        .add(egui::Shape::line(pts, Stroke::new(1.4_f32, color)));
    rect
}

/// One word of the section-header statistic. Han and digits share a family and
/// a size so the whole run sits on one baseline; spacing between the parts is
/// explicit pixels rather than a space glyph, which the fallback face renders
/// about one pixel wide.
fn stat(ui: &mut egui::Ui, text: &str, color: Color32) {
    ui.label(
        RichText::new(text)
            .size(11.5)
            .color(color)
            .family(FontFamily::Name(CJK_UI.into())),
    );
}

/// Right-aligned "进行中 1 · 共 3", optionally followed by a clear action.
///
/// Returns true when the user asked to clear finished tasks. The button lives in
/// this row rather than a toolbar because it only makes sense next to the count
/// it is about to change.
fn stat_row(
    ui: &mut egui::Ui,
    p: &Palette,
    active: usize,
    total: usize,
    finished: usize,
    cjk: bool,
) -> bool {
    let mut open_picker = false;
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if finished > 0 {
            // One button covers both jobs: delete every finished record, or
            // untick a few and delete the rest. No separate mode to enter.
            if action_button(ui, p, l(cjk, "清除记录", "Clear records"), 26.0, ButtonStyle::Quiet, true)
                .on_hover_text(l(
                    cjk,
                    "勾选要删除的记录；文件默认保留，可再确认一并删除",
                    "Pick which records to remove; files are kept unless you confirm otherwise",
                ))
                .clicked()
            {
                open_picker = true;
            }
            ui.add_space(12.0);
        }
        stat(ui, &total.to_string(), p.secondary);
        ui.add_space(4.0);
        stat(ui, l(cjk, "共", "of"), p.tertiary);
        if active > 0 {
            ui.add_space(9.0);
            stat(ui, "·", p.tertiary);
            ui.add_space(9.0);
            stat(ui, &active.to_string(), p.secondary);
            ui.add_space(4.0);
            stat(ui, l(cjk, "进行中", "active"), p.tertiary);
        }
    });
    open_picker
}

/// Sort weight for the task list: live work first, finished work last.
fn status_rank(status: &TaskStatus) -> u8 {
    match status {
        TaskStatus::Active => 0,
        TaskStatus::Paused => 1,
        TaskStatus::Pending => 2,
        TaskStatus::Error => 3,
        TaskStatus::Complete => 4,
        TaskStatus::Canceled => 5,
    }
}

fn status_color(status: &TaskStatus, p: &Palette) -> Color32 {
    match status {
        TaskStatus::Active => p.accent,
        TaskStatus::Complete => p.green,
        TaskStatus::Error => p.red,
        TaskStatus::Paused => p.orange,
        TaskStatus::Pending | TaskStatus::Canceled => p.secondary,
    }
}

fn status_text(status: &TaskStatus, cjk: bool) -> &'static str {
    match (status, cjk) {
        (TaskStatus::Pending, true) => "等待中",
        (TaskStatus::Pending, false) => "Waiting",
        (TaskStatus::Active, true) => "下载中",
        (TaskStatus::Active, false) => "Downloading",
        (TaskStatus::Paused, true) => "已暂停",
        (TaskStatus::Paused, false) => "Paused",
        (TaskStatus::Complete, true) => "已完成",
        (TaskStatus::Complete, false) => "Done",
        (TaskStatus::Error, true) => "失败",
        (TaskStatus::Error, false) => "Failed",
        (TaskStatus::Canceled, true) => "已取消",
        (TaskStatus::Canceled, false) => "Cancelled",
    }
}

impl eframe::App for DownloadGui {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Poll task state 2.5x/s. The repaint request must be issued every frame,
        // not only on the frames that refresh: if it lives inside the branch, the
        // very first frame can skip both and egui then idles until the user moves
        // the mouse - which reads as "the list is empty".
        if self.last_refresh.elapsed() >= Duration::from_millis(400) {
            self.refresh();
            self.last_refresh = std::time::Instant::now();
        }
        ctx.request_repaint_after(Duration::from_millis(400));

        #[cfg(debug_assertions)]
        if let Some((path, frame)) = self.snapshot.clone() {
            self.snapshot = Some((path.clone(), frame + 1));
            // Let layout settle for a few frames (fonts, first data poll) before
            // asking the renderer for the framebuffer.
            if frame == 4 {
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
            }
            let shot = ctx.input(|i| {
                i.events.iter().find_map(|e| match e {
                    egui::Event::Screenshot { image, .. } => Some(image.clone()),
                    _ => None,
                })
            });
            if let Some(img) = shot {
                let mut raw = Vec::with_capacity(8 + img.pixels.len() * 4);
                raw.extend_from_slice(&(img.size[0] as u32).to_le_bytes());
                raw.extend_from_slice(&(img.size[1] as u32).to_le_bytes());
                for px in &img.pixels {
                    raw.extend_from_slice(&px.to_array());
                }
                let _ = std::fs::write(&path, raw);
                std::process::exit(0);
            }
            ctx.request_repaint();
        }

        let cjk = self.cjk;
        // Cloned, not borrowed: the closures below mutate `self`, and holding a
        // reference into it across them does not compile. Every field is Copy.
        let p = self.p.clone();
        let busy = self.is_busy();
        let active = self.tasks.iter().filter(|t| t.status == TaskStatus::Active).count();

        // ---------------------------------------------------------- toolbar
        let compose = egui::TopBottomPanel::top("compose")
            .frame(
                egui::Frame::NONE
                    .fill(p.surface)
                    .inner_margin(Margin::symmetric(24, 18)),
            )
            .show(ctx, |ui| {
                // One compact row: gear + link box + Add. The old layout spent
                // a full 56 px line on a lonely settings button.
                let url_count = self
                    .url_input
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .count();
                ui.horizontal(|ui| {
                    if gear_button(ui, &p, 26.0)
                        .on_hover_text(l(cjk, "设置", "Settings"))
                        .clicked()
                    {
                        self.settings_draft = Some(self.settings.clone());
                        self.settings_error = None;
                    }
                    ui.add_space(10.0);
                    let w = ui.available_width() - 96.0 - 36.0;
                    let resp = multiline_field(
                        ui,
                        &p,
                        &mut self.url_input,
                        w,
                        l(
                            cjk,
                            "每行一个链接，⌘/Ctrl + 回车添加",
                            "One link per line, Cmd/Ctrl+Enter to add",
                        ),
                    );
                    let enter = ui.input(|i| {
                        i.key_pressed(egui::Key::Enter) && (i.modifiers.command || i.modifiers.ctrl)
                    }) && !busy;
                    let _ = resp;
                    ui.add_space(4.0);
                    let label = if busy {
                        l(cjk, "准备中…", "Starting…").to_string()
                    } else if url_count > 1 {
                        format!("{} {}", l(cjk, "添加", "Add"), url_count)
                    } else {
                        l(cjk, "添加", "Add").to_string()
                    };
                    if action_button(ui, &p, &label, 52.0, ButtonStyle::Primary, !busy).clicked()
                        || enter
                    {
                        self.add_downloads();
                    }
                });

                ui.add_space(10.0);
                // One disclosure hides three secondary fields. Collapsed is the
                // default so the first screen asks for exactly one decision.
                let t = ui
                    .horizontal(|ui| {
                        let r = chevron(ui, self.show_advanced, p.secondary);
                        let lab = ui.add(
                            egui::Label::new(
                                RichText::new(l(cjk, "高级选项", "Advanced"))
                                    .size(12.0)
                                    .color(p.secondary),
                            )
                            .sense(Sense::click()),
                        );
                        lab.rect.union(r)
                    })
                    .inner;
                let t = ui.interact(t, egui::Id::new("adv-toggle"), Sense::click());
                if t.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if t.clicked() {
                    self.show_advanced = !self.show_advanced;
                }
                if self.show_advanced {
                    ui.add_space(10.0);
                    egui::Grid::new("adv")
                        .num_columns(2)
                        .spacing(Vec2::new(16.0, 10.0))
                        .show(ui, |ui| {
                            ui.label(RichText::new(l(cjk, "输出路径", "Save as")).size(12.0).color(p.secondary));
                            field(
                                ui,
                                &p,
                                &mut self.output_input,
                                ui.available_width() - 20.0,
                                l(cjk, "留空则按链接自动命名", "auto from the URL"),
                                false,
                            );
                            ui.end_row();

                            ui.label(RichText::new(l(cjk, "连接数", "Connections")).size(12.0).color(p.secondary));
                            ui.horizontal(|ui| {
                                ui.spacing_mut().slider_width = 200.0;
                                ui.add(egui::Slider::new(&mut self.connections, 1..=64));
                            });
                            ui.end_row();

                            ui.label(RichText::new(l(cjk, "限速", "Rate limit")).size(12.0).color(p.secondary));
                            ui.horizontal(|ui| {
                                field(ui, &p, &mut self.speed_input, 46.0, "0", false);
                                ui.label(
                                    RichText::new(l(cjk, "留空或 0 = 不限速，如 5M", "empty or 0 = unlimited, e.g. 5M"))
                                        .size(11.5)
                                        .color(p.tertiary),
                                );
                            });
                            ui.end_row();

                            ui.label(RichText::new("Token").size(12.0).color(p.secondary));
                            field(
                                ui,
                                &p,
                                &mut self.token_input,
                                ui.available_width() - 20.0,
                                l(cjk, "可选：私有仓库", "optional: private repos"),
                                true,
                            );
                            ui.end_row();
                        });
                }
            });
        // Hairline instead of a bordered box: space separates, a 1px line confirms.
        let hair = egui::LayerId::new(egui::Order::Middle, egui::Id::new("hairlines"));
        ctx.layer_painter(hair).hline(
            compose.response.rect.x_range(),
            compose.response.rect.bottom() - 0.5,
            Stroke::new(1.0_f32, p.separator),
        );

        // ------------------------------------------------------- status bar
        // An empty bar saying "select a task" is noise. Show it only when there
        // is a status message or a selected task with actual actions.
        let show_actions = self.selected.is_some() || !self.status_text().is_empty();
        if show_actions {
        let actions = egui::TopBottomPanel::bottom("actions")
            .frame(
                egui::Frame::NONE
                    .fill(p.surface)
                    .inner_margin(Margin::symmetric(24, 12)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(self.status_text()).size(11.5).color(p.secondary));

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let sel = self.selected_task().cloned();
                        // Only the actions that apply to the selected task. A row of
                        // three greyed-out buttons is noise, not an affordance.
                        let Some(t) = sel else { return };
                        let st = t.status.clone();
                        if matches!(st, TaskStatus::Active | TaskStatus::Paused | TaskStatus::Pending) {
                            if action_button(ui, &p, l(cjk, "取消", "Cancel"), 28.0, ButtonStyle::Quiet, true).clicked() {
                                self.action_on_selected("cancel");
                            }
                        }
                        if st == TaskStatus::Active {
                            if action_button(ui, &p, l(cjk, "暂停", "Pause"), 28.0, ButtonStyle::Quiet, true).clicked() {
                                self.action_on_selected("pause");
                            }
                        }
                        if matches!(
                            st,
                            TaskStatus::Paused | TaskStatus::Pending | TaskStatus::Error | TaskStatus::Canceled
                        ) && action_button(ui, &p, l(cjk, "继续", "Resume"), 28.0, ButtonStyle::Quiet, true).clicked()
                        {
                            self.action_on_selected("start");
                        }
                    });
                });
            });
        ctx.layer_painter(hair).hline(
            actions.response.rect.x_range(),
            actions.response.rect.top() + 0.5,
            Stroke::new(1.0_f32, p.separator),
        );
        }

        // ------------------------------------------------------ task cards
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(p.bg))
            .show(ctx, |ui| {
                if self.tasks.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space(90.0);
                        ui.label(
                            RichText::new(l(cjk, "还没有下载任务", "No downloads yet"))
                                .size(15.0)
                                .color(p.secondary),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(l(
                                cjk,
                                "把链接粘到上方，回车即可开始",
                                "Paste a link above and press Enter",
                            ))
                            .size(12.0)
                            .color(p.tertiary),
                        );
                    });
                    return;
                }

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add_space(14.0);
                        let finished = self
                            .tasks
                            .iter()
                            .filter(|t| t.status.is_terminal())
                            .count();
                        let mut open_picker = false;
                        // Section header and count share one row, laid out on the
                        // same optical column as the cards (20 px inset each side)
                        // instead of floating in the window chrome. Both sides are
                        // 11 px, so the label and the numbers sit on one baseline.
                        ui.horizontal(|ui| {
                            ui.add_space(20.0);
                            let w = ui.available_width() - 20.0;
                            ui.vertical(|ui| {
                                ui.set_width(w);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(l(cjk, "任务", "TASKS"))
                                            .size(11.0)
                                            .color(p.tertiary)
                                            .family(FontFamily::Name(CJK_UI.into())),
                                    );
                                    open_picker = stat_row(
                                        ui,
                                        &p,
                                        active,
                                        self.tasks.len(),
                                        finished,
                                        cjk,
                                    );
                                });
                            });
                        });
                        if open_picker {
                            self.batch_picker = Some(
                                self.tasks
                                    .iter()
                                    .filter(|t| t.status.is_terminal())
                                    .map(|t| {
                                        let label = format!(
                                            "{}  ·  {}",
                                            file_name(&t.path),
                                            status_text(&t.status, cjk)
                                        );
                                        (t.task_id.clone(), true, label)
                                    })
                                    .collect(),
                            );
                        }
                        ui.add_space(6.0);

                        let mut new_hover: Option<String> = None;
                        let mut clicked: Option<String> = None;

                        for t in &self.tasks {
                            let selected = self.selected.as_deref() == Some(t.task_id.as_str());
                            let hovered = self.hover_row.as_deref() == Some(t.task_id.as_str());
                            let card = if selected {
                                p.accent.gamma_multiply(0.10)
                            } else if hovered {
                                p.surface.gamma_multiply(0.97)
                            } else {
                                p.surface
                            };

                            // The card body is a vertical stack, so it needs a
                            // top-down child. `allocate_ui` with a zero height -
                            // or a bare Frame::show inside a horizontal ui -
                            // clips everything after the first row: the progress
                            // bar then collapses to a single dot.
                            let mut card_rect = egui::Rect::NOTHING;
                            let mut reveal = false;
                            let mut remove = false;
                            ui.horizontal(|ui| {
                                ui.add_space(20.0);
                                let width = ui.available_width() - 20.0;
                                ui.vertical(|ui| {
                                    ui.set_width(width);
                                    let frame = egui::Frame::NONE
                                        .fill(card)
                                        .corner_radius(CornerRadius::same(12))
                                        .inner_margin(Margin::symmetric(16, 13))
                                        .show(ui, |ui| {
                                            ui.set_width(width - 32.0);
                                            (reveal, remove) = task_card_body(
                                                ui,
                                                t,
                                                &p,
                                                cjk,
                                                self.speed_memo.get(&t.task_id),
                                                hovered,
                                            );
                                        });
                                    card_rect = frame.response.rect;
                                });
                            });
                            {
                                let id = ui.make_persistent_id(("task", &t.task_id));
                                let resp = ui.interact(card_rect, id, Sense::click());
                                let hovered = resp.hovered();
                                let was_clicked = resp.clicked();
                                if hovered {
                                    new_hover = Some(t.task_id.clone());
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    // Documentation snapshots must not depend on
                                    // where the pointer happened to be parked.
                                    #[cfg(debug_assertions)]
                                    let tooltips_off = self.snapshot.is_some();
                                    #[cfg(not(debug_assertions))]
                                    let tooltips_off = false;
                                    let (tid, tpath) = (t.task_id.clone(), t.path.clone());
                                    if !tooltips_off {
                                        resp.on_hover_ui(|ui| {
                                            ui.label(RichText::new(tid).size(11.5).monospace());
                                            ui.label(
                                                RichText::new(tpath).size(11.5).color(p.secondary),
                                            );
                                        });
                                    }
                                }
                                if was_clicked {
                                    clicked = Some(t.task_id.clone());
                                }
                            }
                            if remove {
                                self.pending_remove = Some(RemoveDialog::Choose {
                                    target: RemoveTarget::One(t.task_id.clone()),
                                });
                            }
                            if reveal {
                                reveal_in_file_manager(&t.path);
                            }
                            ui.add_space(8.0);
                        }

                        self.hover_row = new_hover;
                        if let Some(id) = clicked {
                            self.selected = Some(id);
                        }
                        ui.add_space(8.0);
                    });
            });

        self.draw_remove_dialog(ctx);
        self.draw_batch_dialog(ctx);
        self.draw_settings(ctx);
    }
}

/// Last throughput sample seen for a task, held briefly across stalls.
///
/// The engine samples bytes once per second. When a peer stalls for a slice of
/// that window the delta is exactly zero, so `speed_bps` legitimately reports 0
/// — and simply dropping the string made the metrics line blink once a second
/// and the card reflow under the cursor. Holding the previous value for a few
/// seconds is honest (it is still the rate we last measured) and makes the row
/// stop jumping; the TTL keeps a genuinely dead task from claiming a rate.
struct StickySpeed {
    bps: u64,
    eta: Option<u64>,
    at: std::time::Instant,
}

/// One task row: name + state, a thin bar while it is in motion, then a single
/// metrics line. Anything that is not actionable is left out or tooltipped.
///
/// A finished task deliberately has **no bar**: `egui::ProgressBar` at 100% is a
/// full-width saturated rule, and four of them drown out the one card that is
/// still moving. Progress belongs only where progress exists; a finished task is
/// summarised by its size and its verification result.
fn task_card_body(
    ui: &mut egui::Ui,
    t: &TaskResult,
    p: &Palette,
    cjk: bool,
    sticky: Option<&StickySpeed>,
    hovered: bool,
) -> (bool, bool) {
    let mut reveal = false;
    let mut remove = false;
    let total = t.total_len.unwrap_or(0);
    let progress = if total > 0 {
        (t.downloaded as f32 / total as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let done = t.status == TaskStatus::Complete;

    ui.horizontal(|ui| {
        // Status dot instead of an icon font: no glyph dependency.
        let (dot, _) = ui.allocate_exact_size(Vec2::new(9.0, 9.0), Sense::hover());
        ui.painter().circle_filled(dot.center(), 3.5, status_color(&t.status, p));

        let name = file_name(&t.path);
        ui.add(
            egui::Label::new(RichText::new(name).size(13.5).color(p.text))
                .truncate(),
        );

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            // Delete lives on the record itself, revealed only while hovered so
            // a finished list stays quiet. Still goes through the same confirm.
            if hover_delete(ui, &p, hovered && t.status.is_terminal(), 24.0) {
                remove = true;
            }
            if hovered {
                ui.add_space(6.0);
            }
            // The folder action belongs to THIS record, not behind a selection
            // + bottom-toolbar round trip.
            if done
                && action_button(ui, p, l(cjk, "打开", "Open"), 26.0, ButtonStyle::Quiet, true)
                    .on_hover_text(l(
                        cjk,
                        "在文件夹中显示已下载的内容",
                        "Show the downloaded content in Finder",
                    ))
                    .clicked()
            {
                reveal = true;
            }
            ui.label(
                RichText::new(status_text(&t.status, cjk))
                    .size(11.5)
                    .color(status_color(&t.status, p)),
            );
            // 100% next to "已完成" says the same thing twice.
            if !done && total > 0 {
                ui.label(
                    RichText::new(format!("{:.0}%", progress * 100.0))
                        .size(11.5)
                        .color(p.secondary),
                );
            } else if !done {
                // No Content-Length: a percentage would be a fabrication.
                ui.label(
                    RichText::new(l(cjk, "大小未知", "size unknown"))
                        .size(11.5)
                        .color(p.secondary),
                );
            }
        });
    });

    if !done {
        ui.add_space(7.0);
        let fill = if t.status == TaskStatus::Error { p.track } else { p.accent };
        if total > 0 {
            progress_bar(ui, progress, fill, p);
        } else if t.status == TaskStatus::Active {
            // A zero-filled bar is indistinguishable from a stalled download.
            // Sweep a stub instead so "unknown" still looks alive.
            let now = ui.input(|i| i.time);
            indeterminate_bar(ui, fill, p, now);
        } else {
            progress_bar(ui, 0.0, fill, p);
        }
    }

    // One metrics line, ordered by what a person checks next.
    let mut parts: Vec<String> = Vec::new();
    match t.status {
        TaskStatus::Error => {
            let e = t.error.clone().unwrap_or_else(|| l(cjk, "未知错误", "unknown error").to_string());
            ui.add_space(6.0);
            ui.add(egui::Label::new(RichText::new(e).size(11.5).color(p.red)).truncate());
            return (reveal, remove);
        }
        TaskStatus::Complete => {
            parts.push(human_size(t.downloaded));
            if t.kind == TaskKind::Repo {
                parts.push(l(cjk, "逐文件校验通过", "all files verified").to_string());
            } else if t.sha256_verified == Some(true) {
                parts.push(l(cjk, "校验通过", "verified").to_string());
            } else if t.integrity == "unverified" {
                parts.push(l(cjk, "完整性未验证", "not verified").to_string());
            }
        }
        _ => {
            if total > 0 {
                parts.push(format!("{} / {}", human_size(t.downloaded), human_size(total)));
            } else if t.downloaded > 0 {
                parts.push(human_size(t.downloaded));
            }
            if t.status == TaskStatus::Active {
                // Prefer the live sample; fall back to the last one for a few
                // seconds so a single stalled window does not erase the line.
                let held = t.speed_bps.filter(|&b| b > 0).is_none();
                let bps = t
                    .speed_bps
                    .filter(|&b| b > 0)
                    .or_else(|| if held { sticky.map(|s| s.bps) } else { None });
                match bps {
                    Some(v) => parts.push(format!("{}/s", human_size(v))),
                    None => parts.push("—".to_string()),
                }
                let eta = t.eta_secs.filter(|&e| e > 0).or_else(|| {
                    if held { sticky.and_then(|s| s.eta) } else { None }
                });
                if let Some(e) = eta {
                    parts.push(format!("{} {}", l(cjk, "剩余", "ETA"), human_eta(e)));
                }
            }
            // A repository is a directory of independently verified files;
            // saying "server gave no size" there would be both wrong and
            // alarming. The size appears as soon as the tree API answers.
            if t.kind == TaskKind::Repo {
                if total == 0 {
                    parts.push(l(cjk, "仓库模式：正在解析文件树", "repo mode: resolving file tree").to_string());
                } else {
                    parts.push(l(cjk, "仓库模式：逐文件校验", "repo mode: per-file verified").to_string());
                }
            } else if total == 0 {
                // Say why there is no percentage and no ETA, instead of leaving
                // the user to guess whether the download is broken.
                parts.push(l(cjk, "源站未提供大小，无法并发与续传", "no size from server: single stream, no resume").to_string());
            }
        }
    }
    if !parts.is_empty() {
        ui.add_space(6.0);
        ui.label(RichText::new(parts.join("  ·  ")).size(12.0).color(p.secondary));
    }
    (reveal, remove)
}

/// Hand-drawn 5 px bar. `egui::ProgressBar` takes its trough colour from
/// `visuals.extreme_bg_color`, which came out identical to the card and left a
/// bare blue stub floating on white - it read as a stray dash, not as a bar.
fn progress_bar(ui: &mut egui::Ui, frac: f32, fill: Color32, p: &Palette) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 5.0), Sense::hover());
    let r = CornerRadius::same(3);
    ui.painter().rect_filled(rect, r, p.track);
    if frac > 0.0 {
        // A minimum stub keeps 0.4% from rendering as nothing at all.
        let fw = (w * frac).max(7.0).min(w);
        let f = egui::Rect::from_min_size(rect.min, Vec2::new(fw, rect.height()));
        ui.painter().rect_filled(f, r, fill);
    }
}

/// Progress for a stream whose total size the server never declared.
///
/// Unknown length is not "0%": it means the bar cannot express progress at all,
/// so it sweeps instead of filling. Clipped to the trough so the stub cannot
/// paint past the rounded ends.
fn indeterminate_bar(ui: &mut egui::Ui, fill: Color32, p: &Palette, time: f64) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 5.0), Sense::hover());
    let r = CornerRadius::same(3);
    let painter = ui.painter();
    painter.rect_filled(rect, r, p.track);
    if w <= 1.0 {
        return;
    }
    let stub = (w * 0.24).max(22.0);
    let phase = (time * 0.55).rem_euclid(1.0) as f32;
    let x = (w + stub) * phase - stub;
    let x0 = x.max(0.0);
    let x1 = (x + stub).min(w);
    if x1 > x0 {
        let f = egui::Rect::from_min_size(
            egui::pos2(rect.min.x + x0, rect.min.y),
            Vec2::new(x1 - x0, rect.height()),
        );
        painter.rect_filled(f, r, fill);
    }
}

// -------------------------------------------------------------------- helpers


fn file_name(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
}

fn human_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut n = bytes as f64;
    let mut i = 0;
    while n >= 1024.0 && i < UNITS.len() - 1 {
        n /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} {}", bytes, UNITS[0])
    } else {
        format!("{:.1} {}", n, UNITS[i])
    }
}

/// Clock-style ETA reads faster than "537 秒".
fn human_eta(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}

fn reveal_in_file_manager(path: &str) {
    if path.is_empty() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").args(["-R", path]).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer")
            .arg(format!("/select,{}", path))
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dir = Path::new(path).parent().unwrap_or(Path::new("."));
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

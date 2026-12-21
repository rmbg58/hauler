//! Optional lightweight GUI (feature "gui"). Agent scenarios never compile this module.
//!
//! Design: a quiet, native-feeling macOS surface. Three rules shape it:
//!
//!   1. **One list, one primary action.** A sidebar carries the brand, the
//!      live throughput, the status filters and the speed switch; the main
//!      column holds the composer (the only filled button) and one task card
//!      whose rows keep every fact in the same column. Hierarchy comes from
//!      surface, hairline and weight - there are no boxes inside boxes.
//!   2. **Never rely on egui's cross-axis centring.** `Align::Center` inside a
//!      scroll area (infinite height) top-aligns the widget, which is how the
//!      row checkboxes once ended up beside the wrong card. Every row here is
//!      an explicit, fixed-height `Rect`; cells are child `Ui`s bound to that
//!      finite rect, so "centre" means the centre of the row.
//!   3. **Never block the UI thread on the network.** `submit()` runs HEAD
//!      probes to rank mirrors; doing that inside `update()` freezes the
//!      window. Every network call is spawned onto the tokio runtime.
//!
//! Platform traps this module has to handle, each learned the hard way:
//!
//!   * **CJK glyphs.** egui's bundled fonts contain no Han characters at all,
//!     so Chinese renders as tofu unless a CJK face is installed explicitly. We
//!     load SF Pro for Latin and a system CJK face for Han, then fall back to
//!     English labels if no CJK face exists.
//!   * **egui's stock widgets pick their own colours.** A checkbox paints
//!     `WidgetVisuals::bg_fill` and a menu button paints `weak_bg_fill`; styling
//!     only one of the two leaves bright white squares in dark mode. The five
//!     widget states are styled completely, and everything user-facing is drawn
//!     by the helpers in this file anyway.
use crate::app::App;
use crate::model::{TaskResult, TaskStatus};
use crate::naming::derive_submission_output;
use crate::ratelimit::parse_speed;
use crate::settings::{ExistingFile, Language, RemoveAction, Settings, SpeedProfile, Theme};
use eframe::egui::{
    self, pos2, vec2, Align, Color32, CornerRadius, FontFamily, FontId, Layout, Margin, Pos2, Rect,
    RichText, Sense, Stroke, Vec2,
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ------------------------------------------------------------------ metrics

// ------------------------------------------------------------------ metrics

const WIN_W: f32 = 1000.0;
const WIN_H: f32 = 680.0;
const WIN_MIN_W: f32 = 860.0;
const WIN_MIN_H: f32 = 580.0;
/// Horizontal margin between the window edge and the main content.
const EDGE: i8 = 20;
const BTN_H: f32 = 36.0;
/// Fixed navigation column on the left.
const SIDEBAR_W: f32 = 216.0;
/// Task rows are all exactly this tall, so a finished row and a row with a
/// progress bar occupy the same space and nothing reflows.
const ROW_H: f32 = 68.0;
const HEAD_H: f32 = 32.0;
/// Column pitch, left to right: checkbox, file tile, name (flex), state,
/// speed, ETA, actions.
const CHECK_W: f32 = 34.0;
const TILE: f32 = 40.0;
const COL_STATE: f32 = 78.0;
const COL_SPEED: f32 = 100.0;
const COL_ETA: f32 = 60.0;
const COL_ACT: f32 = 84.0;
const COL_GAP: f32 = 18.0;

// ---------------------------------------------------------------- typography

/// Latin faces, most preferred first. SF is the system face on macOS.
const LATIN_FONTS: &[&str] = &[
    "/System/Library/Fonts/SFNS.ttf",
    "/System/Library/Fonts/HelveticaNeue.ttc",
    "C:\\Windows\\Fonts\\segoeui.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
];

/// One face inside a font collection (`.ttc`).
struct Face {
    path: &'static str,
    index: u32,
}

/// Faces that carry Han glyphs, most preferred first. PingFang SC is the
/// macOS system face; its file moved into the font asset store on recent
/// releases, so `find_pingfang` looks there too.
const CJK_FONTS: &[Face] = &[
    Face {
        path: "/System/Library/Fonts/PingFang.ttc",
        index: 3,
    },
    Face {
        path: "/System/Library/Fonts/Hiragino Sans GB.ttc",
        index: 0,
    },
    Face {
        path: "/System/Library/Fonts/STHeiti Light.ttc",
        index: 1,
    },
    Face {
        path: "C:\\Windows\\Fonts\\msyh.ttc",
        index: 0,
    },
    Face {
        path: "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        index: 0,
    },
    Face {
        path: "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        index: 0,
    },
];

/// The medium-weight counterpart of the faces above, where one exists.
const CJK_SEMIBOLD: &[Face] = &[
    Face {
        path: "/System/Library/Fonts/PingFang.ttc",
        index: 11,
    },
    Face {
        path: "/System/Library/Fonts/Hiragino Sans GB.ttc",
        index: 2,
    },
    Face {
        path: "C:\\Windows\\Fonts\\msyhbd.ttc",
        index: 0,
    },
    Face {
        path: "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
        index: 0,
    },
];

/// Named family for titles and figures. A family that was never installed
/// falls back to the proportional one, so this name is always safe to use.
const SEMI_FAMILY: &str = "ui-semibold";

// ------------------------------------------------------------------- palette

/// Apple system colours. Two fixed palettes rather than live theme following:
/// a native window repainting its whole palette mid-session looks worse than
/// simply matching the appearance that was active at launch.
#[derive(Clone)]
struct Palette {
    dark: bool,
    /// Window background behind the table.
    bg: Color32,
    /// Table card, bars and dialogs.
    surface: Color32,
    /// Hover / pressed wash on top of `surface`.
    hover: Color32,
    separator: Color32,
    /// Primary label colour.
    text: Color32,
    /// Secondary label colour (metrics, captions).
    secondary: Color32,
    /// Tertiary - disabled, placeholder, empty cells.
    tertiary: Color32,
    /// Filled control background (secondary buttons, segmented tracks).
    control: Color32,
    control_hover: Color32,
    control_active: Color32,
    /// Progress track.
    track: Color32,
    /// Text field fill and its resting border.
    field: Color32,
    field_stroke: Color32,
    /// The composer's field stands on the window background, not a card.
    composer: Color32,
    composer_stroke: Color32,
    accent: Color32,
    accent_hover: Color32,
    accent_down: Color32,
    /// Vivid status dots.
    green: Color32,
    orange: Color32,
    red: Color32,
    /// The same hues darkened for 12 px text on a light surface.
    green_text: Color32,
    orange_text: Color32,
    /// Modal backdrop.
    dim: Color32,
}

/// `c` at an alpha, still a straight (unmultiplied) RGBA that epaint accepts.
fn alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

impl Palette {
    fn light() -> Self {
        Self {
            dark: false,
            bg: Color32::from_rgb(0xF3, 0xF3, 0xF6),
            surface: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            hover: Color32::from_rgb(0xF1, 0xF2, 0xF6),
            separator: Color32::from_rgb(0xE2, 0xE2, 0xE8),
            text: Color32::from_rgb(0x1D, 0x1D, 0x1F),
            secondary: Color32::from_rgb(0x64, 0x64, 0x6A),
            tertiary: Color32::from_rgb(0x8E, 0x8E, 0x95),
            control: Color32::from_rgb(0xE9, 0xE9, 0xEF),
            control_hover: Color32::from_rgb(0xDF, 0xDF, 0xE7),
            control_active: Color32::from_rgb(0xD3, 0xD3, 0xDC),
            track: Color32::from_rgb(0xE9, 0xE9, 0xEE),
            field: Color32::from_rgb(0xF4, 0xF4, 0xF8),
            field_stroke: Color32::from_rgb(0xD9, 0xD9, 0xE0),
            composer: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            composer_stroke: Color32::from_rgb(0xD3, 0xD3, 0xDB),
            accent: Color32::from_rgb(0x00, 0x74, 0xF0),
            accent_hover: Color32::from_rgb(0x1B, 0x82, 0xF5),
            accent_down: Color32::from_rgb(0x00, 0x5F, 0xC8),
            green: Color32::from_rgb(0x30, 0xB9, 0x55),
            orange: Color32::from_rgb(0xFF, 0x95, 0x00),
            red: Color32::from_rgb(0xFF, 0x3B, 0x30),
            green_text: Color32::from_rgb(0x1D, 0x8A, 0x3E),
            orange_text: Color32::from_rgb(0xB8, 0x5A, 0x00),
            dim: Color32::from_black_alpha(36),
        }
    }

    fn dark() -> Self {
        Self {
            dark: true,
            bg: Color32::from_rgb(0x12, 0x12, 0x14),
            surface: Color32::from_rgb(0x1C, 0x1C, 0x1F),
            hover: Color32::from_rgb(0x27, 0x27, 0x2B),
            separator: Color32::from_rgb(0x30, 0x30, 0x36),
            text: Color32::from_rgb(0xF5, 0xF5, 0xF7),
            secondary: Color32::from_rgb(0xA3, 0xA3, 0xAA),
            tertiary: Color32::from_rgb(0x74, 0x74, 0x7B),
            control: Color32::from_rgb(0x2A, 0x2A, 0x2F),
            control_hover: Color32::from_rgb(0x34, 0x34, 0x3A),
            control_active: Color32::from_rgb(0x40, 0x40, 0x47),
            track: Color32::from_rgb(0x33, 0x33, 0x39),
            field: Color32::from_rgb(0x16, 0x16, 0x18),
            field_stroke: Color32::from_rgb(0x3A, 0x3A, 0x41),
            composer: Color32::from_rgb(0x1C, 0x1C, 0x1F),
            composer_stroke: Color32::from_rgb(0x3C, 0x3C, 0x44),
            accent: Color32::from_rgb(0x0A, 0x84, 0xFF),
            accent_hover: Color32::from_rgb(0x2B, 0x96, 0xFF),
            accent_down: Color32::from_rgb(0x00, 0x70, 0xE0),
            green: Color32::from_rgb(0x30, 0xD1, 0x58),
            orange: Color32::from_rgb(0xFF, 0x9F, 0x0A),
            red: Color32::from_rgb(0xFF, 0x45, 0x3A),
            green_text: Color32::from_rgb(0x3D, 0xD4, 0x63),
            orange_text: Color32::from_rgb(0xFF, 0xA5, 0x1A),
            dim: Color32::from_black_alpha(150),
        }
    }

    fn status_text(&self, status: &TaskStatus) -> Color32 {
        match status {
            TaskStatus::Active => self.accent,
            TaskStatus::Complete => self.green_text,
            TaskStatus::Error => self.red,
            TaskStatus::Paused => self.orange_text,
            TaskStatus::Pending | TaskStatus::Canceled => self.secondary,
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
            return String::from_utf8_lossy(&out.stdout)
                .trim()
                .eq_ignore_ascii_case("dark");
        }
    }
    false
}

// --------------------------------------------------------------------- fonts

fn install_fonts(ctx: &egui::Context) -> bool {
    let mut fonts = egui::FontDefinitions::default();
    let pingfang = find_pingfang();

    // The regular and semibold faces share one buffer: a `.ttc` is tens of
    // megabytes and both faces live in the same file.
    let resolve = |face: &Face| -> Option<(String, Arc<Vec<u8>>)> {
        let path: std::borrow::Cow<Path> = if face.path.contains("PingFang") {
            match &pingfang {
                Some(p) => std::borrow::Cow::Borrowed(p.as_path()),
                None => std::borrow::Cow::Borrowed(Path::new(face.path)),
            }
        } else {
            std::borrow::Cow::Borrowed(Path::new(face.path))
        };
        let bytes = std::fs::read(path.as_ref()).ok()?;
        if bytes.len() < 1024 {
            return None;
        }
        Some((path.to_string_lossy().into_owned(), Arc::new(bytes)))
    };
    let face = |faces: &[Face]| -> Option<(String, u32, Arc<Vec<u8>>)> {
        faces
            .iter()
            .find_map(|f| resolve(f).map(|(p, b)| (p, f.index, b)))
    };
    let mut insert = |name: &str, path: &str, index: u32, bytes: Arc<Vec<u8>>| {
        let d = egui::FontData {
            // `FontData` owns a plain `Vec`, so the two faces of one `.ttc`
            // each hold their own copy; there is no way to share the buffer.
            font: std::borrow::Cow::Owned(bytes.as_ref().clone()),
            index,
            tweak: Default::default(),
        };
        fonts.font_data.insert(name.to_owned(), Arc::new(d));
        tracing::info!(font = %path, index, family = name, "font installed");
    };

    if let Some(path) = LATIN_FONTS.iter().find(|p| Path::new(p).is_file()) {
        if let Ok(bytes) = std::fs::read(path) {
            if bytes.len() >= 1024 {
                insert("latin", path, 0, Arc::new(bytes));
            }
        }
    }
    let has_cjk = if let Some((path, index, bytes)) = face(CJK_FONTS) {
        insert("cjk", &path, index, bytes);
        true
    } else {
        tracing::warn!(
            "no CJK font found; UI falls back to English labels. \
             Install a font with Han glyphs (PingFang / Microsoft YaHei / Noto Sans CJK)."
        );
        false
    };
    let has_semi = if let Some((path, index, bytes)) = face(CJK_SEMIBOLD) {
        insert("cjk-semibold", &path, index, bytes);
        true
    } else {
        false
    };

    // Latin first: SF sets every ASCII run and the CJK face supplies only the
    // glyphs it lacks, so numbers and file names keep the system face.
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        let list = fonts.families.entry(family.clone()).or_default();
        let mut front: Vec<String> = Vec::new();
        if fonts.font_data.contains_key("latin") && family == FontFamily::Proportional {
            front.push("latin".to_owned());
        }
        if has_cjk {
            front.push("cjk".to_owned());
        }
        let rest: Vec<String> = list
            .iter()
            .filter(|n| !front.contains(n))
            .cloned()
            .collect();
        *list = front.into_iter().chain(rest).collect();
    }
    if has_semi {
        let prop = fonts
            .families
            .get(&FontFamily::Proportional)
            .cloned()
            .unwrap_or_default();
        let mut fam = vec!["cjk-semibold".to_owned()];
        for name in prop {
            if !fam.contains(&name) {
                fam.push(name);
            }
        }
        fonts
            .families
            .insert(FontFamily::Name(SEMI_FAMILY.into()), fam);
    }
    ctx.set_fonts(fonts);
    has_cjk
}

/// PingFang lives in the font asset store on current macOS releases; its
/// directory name is stable, the hash-named folder above it is not.
fn find_pingfang() -> Option<PathBuf> {
    let dir = std::fs::read_dir("/System/Library/AssetsV2/com_apple_MobileAsset_Font8").ok()?;
    for entry in dir.flatten() {
        let p = entry.path().join("AssetData").join("PingFang.ttc");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Size of every named text style. One place, so labels, buttons and tables
/// cannot drift apart.
fn font(size: f32) -> FontId {
    FontId::proportional(size)
}

/// Titles, figures and file names: the medium-weight face when one exists.
fn font_semi(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(SEMI_FAMILY.into()))
}

fn apply_style(ctx: &egui::Context, p: &Palette) {
    let mut v = if p.dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    v.panel_fill = p.bg;
    v.window_fill = p.surface;
    v.window_stroke = Stroke::new(1.0_f32, p.separator);
    v.window_corner_radius = CornerRadius::same(12);
    v.window_shadow = shadow(if p.dark { 150 } else { 45 }, 44);
    v.popup_shadow = shadow(if p.dark { 130 } else { 34 }, 22);
    v.menu_corner_radius = CornerRadius::same(10);
    // DragValue frames and tooltips take this fill.
    v.extreme_bg_color = p.field;
    v.faint_bg_color = p.control;
    v.code_bg_color = p.control;
    v.override_text_color = Some(p.text);
    v.hyperlink_color = p.accent;
    v.error_fg_color = p.red;
    v.warn_fg_color = p.orange_text;
    v.selection.bg_fill = alpha(p.accent, 64);
    v.selection.stroke = Stroke::new(1.0_f32, p.accent);
    v.text_cursor.stroke = Stroke::new(2.0_f32, p.accent);

    // Every state, fully: egui picks bg_fill for check/radio boxes and
    // weak_bg_fill for buttons, and leaves either one default at its peril.
    let r = CornerRadius::same(8);
    let text_stroke = Stroke::new(1.0_f32, p.text);
    v.widgets.noninteractive.bg_fill = p.surface;
    v.widgets.noninteractive.weak_bg_fill = p.control;
    v.widgets.noninteractive.bg_stroke = Stroke::NONE;
    v.widgets.noninteractive.fg_stroke = text_stroke;
    for (w, fill, line) in [
        (&mut v.widgets.inactive, p.control, p.separator),
        (&mut v.widgets.hovered, p.control_hover, p.tertiary),
        (&mut v.widgets.active, p.control_active, p.tertiary),
        (&mut v.widgets.open, p.control_hover, p.tertiary),
    ] {
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.bg_stroke = Stroke::new(1.0_f32, line);
        w.fg_stroke = text_stroke;
    }
    for w in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.corner_radius = r;
    }
    ctx.set_visuals(v);

    ctx.style_mut(|s| {
        s.text_styles = [
            (egui::TextStyle::Heading, font(18.0)),
            (egui::TextStyle::Body, font(13.0)),
            (egui::TextStyle::Button, font(13.0)),
            (egui::TextStyle::Small, font(12.0)),
            (
                egui::TextStyle::Monospace,
                FontId::new(12.0, FontFamily::Monospace),
            ),
        ]
        .into();
        s.spacing.item_spacing = Vec2::new(8.0, 6.0);
        s.spacing.button_padding = Vec2::new(14.0, 6.0);
        s.spacing.interact_size.y = 30.0;
        s.spacing.scroll.bar_width = 6.0;
        s.spacing.scroll.floating = true;
        // Popups (tooltips, menus) use this margin; modals bring their own frame.
        s.spacing.menu_margin = Margin::symmetric(8, 6);
        s.spacing.menu_spacing = 2.0;
        s.spacing.tooltip_width = 360.0;
        // Tooltips wait for the pointer to settle: a row's id and path are
        // reference material, not something to flash on every pass.
        s.interaction.show_tooltips_only_when_still = true;
        s.interaction.tooltip_delay = 0.35;
        s.animation_time = 0.08;
    });
}

fn shadow(alpha_: u8, blur: u8) -> egui::Shadow {
    egui::Shadow {
        offset: [0, 10],
        blur,
        spread: 0,
        color: Color32::from_black_alpha(alpha_),
    }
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
            .with_title("Hauler")
            .with_icon(window_icon())
            .with_inner_size([WIN_W, WIN_H])
            .with_min_inner_size([WIN_MIN_W, WIN_MIN_H]),
        centered: true,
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
    if cjk {
        cn
    } else {
        en
    }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum StatusFilter {
    All,
    Active,
    Finished,
    Failed,
}

impl StatusFilter {
    fn matches(&self, t: &TaskResult) -> bool {
        match self {
            StatusFilter::All => true,
            StatusFilter::Active => matches!(
                t.status,
                TaskStatus::Active | TaskStatus::Pending | TaskStatus::Paused
            ),
            StatusFilter::Finished => t.status == TaskStatus::Complete,
            StatusFilter::Failed => {
                t.status == TaskStatus::Error || t.status == TaskStatus::Canceled
            }
        }
    }

    /// Name used in the empty-filter message ("没有进行中的任务").
    fn noun(&self, cjk: bool) -> &'static str {
        match self {
            StatusFilter::All => l(cjk, "任何", "any"),
            StatusFilter::Active => l(cjk, "进行中的", "active"),
            StatusFilter::Finished => l(cjk, "已完成的", "finished"),
            StatusFilter::Failed => l(cjk, "失败的", "failed"),
        }
    }
}

/// Tabs in the settings sheet. Only sections with real, low-cost value are
/// included: BT/antivirus/power were deliberately omitted.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsSection {
    General,
    Download,
    Speed,
}

/// Draft behind the "Add download" modal. Preloaded from settings so the
/// simple path (just a URL) and the advanced path share one default policy.
#[derive(Clone)]
struct AddDraft {
    url: String,
    output: String,
    connections: usize,
    speed: String,
    token: String,
    existing: ExistingFile,
    error: Option<String>,
    /// Whether the advanced rows are unfolded. They start folded: every value
    /// is preloaded from the settings, so the common path is URL + OK.
    advanced: bool,
}

struct DownloadGui {
    app: Arc<App>,
    rt: tokio::runtime::Handle,
    work_dir: PathBuf,
    settings: Settings,
    /// Unsaved copy edited in the settings sheet; `None` means the sheet is shut.
    settings_draft: Option<Settings>,
    settings_error: Option<String>,
    settings_section: SettingsSection,
    p: Palette,
    /// App icon, drawn as the brand mark in the sidebar.
    icon_tex: egui::TextureHandle,
    tasks: Vec<TaskResult>,
    /// Multi-selection. Every bulk action (pause / resume / cancel / delete)
    /// operates on this set.
    selected: std::collections::HashSet<String>,
    /// Last clicked row index, for Shift-range selection.
    anchor: Option<usize>,
    url_input: String,
    status_filter: StatusFilter,
    /// Add-download modal. `None` = closed.
    add_draft: Option<AddDraft>,
    speed_profile: SpeedProfile,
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
    /// Whether the "Select" menu beside the filter is unfolded.
    select_menu_open: bool,
    /// Debug-build only: `HAULER_SNAPSHOT=/path.raw` draws a few frames, dumps
    /// the framebuffer and exits. Reading the framebuffer through the renderer
    /// rather than the window server means documentation screenshots do not
    /// depend on the display being awake or unlocked.
    #[cfg(debug_assertions)]
    snapshot: Option<(PathBuf, u32)>,
}

impl DownloadGui {
    fn new(app: App, cc: &eframe::CreationContext<'_>, work_dir: PathBuf) -> Self {
        let font_cjk = install_fonts(&cc.egui_ctx);
        let settings = crate::settings::load(&work_dir);
        let cjk = match settings.language {
            Language::System => font_cjk,
            Language::Chinese => true,
            Language::English => false,
        };
        let dark = match settings.theme {
            Theme::System => system_is_dark(),
            Theme::Light => false,
            Theme::Dark => true,
        };
        let p = if dark {
            Palette::dark()
        } else {
            Palette::light()
        };
        apply_style(&cc.egui_ctx, &p);
        // Apply the persisted speed profile immediately, so a GUI restart keeps
        // the turtle/turbo choice for downloads already in flight.
        let cap = match parse_speed(settings.profile_speed()) {
            Ok(n) => n as i64,
            Err(_) => -1,
        };
        app.set_speed(cap);
        #[allow(unused_mut)] // debug-only snapshot hooks mutate this
        let mut gui = Self {
            app: Arc::new(app),
            rt: tokio::runtime::Handle::current(),
            work_dir,
            settings: settings.clone(),
            settings_draft: None,
            settings_error: None,
            settings_section: SettingsSection::General,
            icon_tex: {
                let image = egui::ColorImage::from_rgba_unmultiplied([128, 128], ICON_RGBA);
                cc.egui_ctx
                    .load_texture("app-icon", image, egui::TextureOptions::LINEAR)
            },
            p,
            tasks: Vec::new(),
            selected: std::collections::HashSet::new(),
            anchor: None,
            url_input: String::new(),
            status_filter: StatusFilter::All,
            add_draft: None,
            speed_profile: settings.speed_profile,
            cjk,
            status: Arc::new(Mutex::new(String::new())),
            busy: Arc::new(Mutex::new(false)),
            last_refresh: std::time::Instant::now() - Duration::from_secs(1),
            speed_memo: std::collections::HashMap::new(),
            pending_remove: None,
            batch_picker: None,
            select_menu_open: false,
            #[cfg(debug_assertions)]
            snapshot: std::env::var("HAULER_SNAPSHOT")
                .ok()
                .map(|p| (PathBuf::from(p), 0)),
        };
        // Debug-only: pre-open a sheet for documentation screenshots without
        // synthesising clicks on the user's desktop.
        #[cfg(debug_assertions)]
        {
            if std::env::var("HAULER_SNAPSHOT_ADD").is_ok() {
                let mut draft = gui.new_add_draft(true);
                draft.advanced = true;
                draft.url = "https://example.com/datasets/imagenet-1k.tar".to_string();
                gui.add_draft = Some(draft);
            }
            if std::env::var("HAULER_SNAPSHOT_SETTINGS").is_ok() {
                gui.settings_draft = Some(gui.settings.clone());
            }
            if std::env::var("HAULER_SNAPSHOT_CLEAR").is_ok() {
                gui.open_batch_picker();
            }
            if std::env::var("HAULER_SNAPSHOT_ACTIVE").is_ok() {
                gui.settings_draft = Some(gui.settings.clone());
                gui.settings_section = SettingsSection::Download;
            }
            if std::env::var("HAULER_SNAPSHOT_SPEED").is_ok() {
                gui.settings_draft = Some(gui.settings.clone());
                gui.settings_section = SettingsSection::Speed;
            }
        }
        gui
    }

    fn refresh(&mut self) {
        // Listing is a local state read (no network), safe to block on.
        if let Ok(tasks) = self.rt.block_on(self.app.list()) {
            self.tasks = tasks;
            // In-progress work floats to the top; finished work settles below.
            self.tasks.sort_by_key(|t| status_rank(&t.status));

            let now = std::time::Instant::now();
            for t in &self.tasks {
                if let Some(bps) = t.speed_bps.filter(|&b| b > 0) {
                    self.speed_memo.insert(
                        t.task_id.clone(),
                        StickySpeed {
                            bps,
                            eta: t.eta_secs,
                            at: now,
                        },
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

    /// Tasks actually drawn: the status filter only, active work first.
    /// Filtering happens on a clone so `refresh` stays the only writer.
    fn visible_tasks(&self) -> Vec<TaskResult> {
        let mut v: Vec<TaskResult> = self
            .tasks
            .iter()
            .filter(|t| self.status_filter.matches(t))
            .cloned()
            .collect();
        v.sort_by_key(|t| status_rank(&t.status));
        v
    }

    /// Sum of the live samples, with the same short sticky window the rows use.
    fn aggregate_speed(&self) -> u64 {
        let now = std::time::Instant::now();
        self.tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Active)
            .map(|t| {
                t.speed_bps
                    .filter(|&b| b > 0)
                    .or_else(|| {
                        self.speed_memo.get(&t.task_id).and_then(|s| {
                            if now.duration_since(s.at) < Duration::from_secs(3) {
                                Some(s.bps)
                            } else {
                                None
                            }
                        })
                    })
                    .unwrap_or(0)
            })
            .sum()
    }

    fn set_status(&self, msg: impl Into<String>) {
        if let Ok(mut s) = self.status.lock() {
            *s = msg.into();
        }
    }

    fn is_busy(&self) -> bool {
        self.busy.lock().map(|b| *b).unwrap_or(false)
    }

    /// Fill the "Clear records" sheet: every finished task starts ticked.
    fn open_batch_picker(&mut self) {
        let cjk = self.cjk;
        self.batch_picker = Some(
            self.tasks
                .iter()
                .filter(|t| t.status.is_terminal())
                .map(|t| {
                    let label =
                        format!("{}  ·  {}", file_name(&t.path), status_text(&t.status, cjk));
                    (t.task_id.clone(), true, label)
                })
                .collect(),
        );
    }

    // ------------------------------------------------------------ add dialog

    /// FDM-style Add modal. All advanced parameters are preloaded from the
    /// shared settings and start folded; the quick bar never shows this at all.
    fn draw_add_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut draft) = self.add_draft.clone() else {
            return;
        };
        let p = self.p.clone();
        let cjk = self.cjk;
        let mut submit = false;
        let mut cancel = false;
        let mut browse = false;
        const W: f32 = 520.0;

        let closed = modal_frame(
            ctx,
            &p,
            "hauler-add",
            l(cjk, "添加下载", "Add download"),
            W,
            |ui| {
                ui.add_space(6.0);
                caption(ui, &p, l(cjk, "链接", "LINK"));
                let fw = W - 12.0 - 96.0;
                hrow(ui, 36.0, Layout::left_to_right(Align::Center), |ui| {
                    field(
                        ui,
                        &p,
                        &mut draft.url,
                        fw,
                        "https://   或   magnet:",
                        Some(egui::Id::new("add-url")),
                        Some(Icon::Link),
                    );
                    ui.add_space(12.0);
                    if button_sized(
                        ui,
                        &p,
                        None,
                        l(cjk, "浏览…", "Browse…"),
                        Btn::Secondary,
                        true,
                        Some(96.0),
                    )
                    .clicked()
                    {
                        browse = true;
                    }
                });
                if let Some(e) = &draft.error {
                    ui.add_space(8.0);
                    ui.label(RichText::new(e.as_str()).size(12.5).color(p.red));
                }

                ui.add_space(16.0);
                if disclosure(
                    ui,
                    &p,
                    l(cjk, "高级选项", "Advanced options"),
                    draft.advanced,
                ) {
                    draft.advanced = !draft.advanced;
                }
                if draft.advanced {
                    ui.add_space(12.0);
                    let iw = W - 2.0 * 12.0;
                    form_row(ui, &p, 88.0, l(cjk, "保存为", "Save as"), |ui| {
                        field(
                            ui,
                            &p,
                            &mut draft.output,
                            iw - 88.0 - 8.0,
                            l(cjk, "留空则按链接自动命名", "auto from URL"),
                            None,
                            None,
                        );
                    });
                    ui.add_space(8.0);
                    form_row(ui, &p, 88.0, l(cjk, "连接数", "Connections"), |ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        connection_slider(ui, &mut draft.connections, 150.0);
                        ui.label(
                            RichText::new(draft.connections.to_string())
                                .size(13.0)
                                .color(p.text),
                        );
                    });
                    ui.add_space(8.0);
                    form_row(ui, &p, 88.0, l(cjk, "限速", "Speed cap"), |ui| {
                        speed_k_field(ui, &p, &mut draft.speed, 112.0, "0", None);
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(l(
                                cjk,
                                "KB/s；0 或留空不限速",
                                "KB/s; 0 or empty = unlimited",
                            ))
                            .size(12.0)
                            .color(p.tertiary),
                        );
                    });
                    ui.add_space(8.0);
                    form_row(ui, &p, 88.0, "Token", |ui| {
                        field(
                            ui,
                            &p,
                            &mut draft.token,
                            iw - 88.0 - 8.0,
                            l(
                                cjk,
                                "可选，私有仓库或受限数据集用",
                                "optional: private repos, gated datasets",
                            ),
                            None,
                            Some(Icon::Key),
                        );
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.add_space(96.0);
                        caption(
                            ui,
                            &p,
                            l(
                                cjk,
                                "只用于本次下载，不会写入配置文件。",
                                "Used for this download only, never written to config.",
                            ),
                        );
                    });
                    ui.add_space(4.0);
                    form_row(ui, &p, 88.0, l(cjk, "同名文件", "If exists"), |ui| {
                        let labels = [
                            l(cjk, "自动重命名", "Auto-rename"),
                            l(cjk, "覆盖", "Overwrite"),
                        ];
                        let on = if draft.existing == ExistingFile::Overwrite {
                            1
                        } else {
                            0
                        };
                        if let Some(i) = segmented(ui, &p, "add-existing", &labels, on) {
                            draft.existing = if i == 1 {
                                ExistingFile::Overwrite
                            } else {
                                ExistingFile::Rename
                            };
                        }
                    });
                }

                ui.add_space(22.0);
                hrow(ui, BTN_H, Layout::left_to_right(Align::Center), |ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let ready = !draft.url.trim().is_empty();
                        if button_sized(
                            ui,
                            &p,
                            Some(Icon::Download),
                            l(cjk, "添加", "Add"),
                            Btn::Primary,
                            ready,
                            Some(104.0),
                        )
                        .clicked()
                        {
                            submit = true;
                        }
                        ui.add_space(8.0);
                        if button_sized(
                            ui,
                            &p,
                            None,
                            l(cjk, "取消", "Cancel"),
                            Btn::Secondary,
                            true,
                            Some(84.0),
                        )
                        .clicked()
                        {
                            cancel = true;
                        }
                    });
                });
            },
        );
        if closed {
            cancel = true;
        }

        // Native file picker for a .torrent file (runs on the UI thread; it is
        // a single dialog, not network I/O).
        if browse {
            if let Some(path) = native_file_pick() {
                draft.url = path;
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            cancel = true;
        }
        if cancel {
            self.add_draft = None;
            return;
        }
        if submit {
            // Validate before closing so the user can correct a typo.
            if draft.url.trim().is_empty() {
                draft.error = Some(
                    l(
                        cjk,
                        "请先输入链接或选择文件",
                        "Enter a link or choose a file",
                    )
                    .to_string(),
                );
                self.add_draft = Some(draft);
                return;
            }
            self.add_draft = None;
            self.add_downloads(draft);
        } else {
            self.add_draft = Some(draft);
        }
    }

    /// Build a fresh add draft preloaded from the shared settings. Both the
    /// quick bar and the advanced modal start here, so "advanced" changes are
    /// just overrides on the global defaults.
    fn new_add_draft(&self, advanced: bool) -> AddDraft {
        AddDraft {
            url: if advanced {
                String::new()
            } else {
                self.url_input.clone()
            },
            output: String::new(),
            connections: self.settings.connections,
            speed: self.settings.profile_speed().to_string(),
            token: String::new(),
            existing: self.settings.existing_file,
            error: None,
            advanced: false,
        }
    }

    /// Submit every URL in a draft (one per line). Both the quick bar and the
    /// advanced modal funnel through here; they differ only in which defaults
    /// were preloaded into the draft.
    fn add_downloads(&mut self, draft: AddDraft) {
        let cjk = self.cjk;
        let urls: Vec<String> = draft
            .url
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if urls.is_empty() {
            self.set_status(l(cjk, "请先粘贴链接", "Paste a link first"));
            return;
        }
        let out_override = draft.output.trim().to_string();
        if urls.len() > 1 && !out_override.is_empty() {
            self.set_status(l(
                cjk,
                "多个链接不能共用一个输出路径，请清空「保存为」",
                "Multiple links cannot share one output path; clear the Save as field",
            ));
            return;
        }
        let cap = if draft.speed.trim().is_empty() {
            None
        } else {
            match parse_speed(draft.speed.trim()) {
                Ok(0) => None,
                Ok(n) => Some(n),
                Err(e) => {
                    self.set_status(format!("--max-speed: {}", e));
                    return;
                }
            }
        };
        let headers = if draft.token.trim().is_empty() {
            Vec::new()
        } else {
            vec![(
                "Authorization".to_string(),
                format!("Bearer {}", draft.token.trim()),
            )]
        };
        let conn = draft.connections;
        let rename = draft.existing == ExistingFile::Rename;
        // Resolve the "file exists" policy NOW, on the UI thread, against the
        // effective download dir. This is pure local I/O (stat), safe to do here.
        let base = crate::settings::effective_download_dir(&self.work_dir);
        let mut names: Vec<String> = Vec::new();
        for url in &urls {
            let derived = if out_override.is_empty() {
                derive_submission_output(url)
            } else {
                out_override.clone()
            };
            names.push(if rename {
                crate::naming::unique_output(&base, &derived)
            } else {
                derived
            });
        }
        for name in &names {
            if name.is_empty() {
                self.set_status(l(
                    cjk,
                    "无法从链接推导文件名，请在「添加」里指定保存路径",
                    "Cannot derive a file name; use Add to set Save as",
                ));
                return;
            }
        }
        // A quick-bar submission that got this far has been accepted: empty the
        // bar so a second Enter cannot resubmit the same link by accident.
        if self.url_input == draft.url {
            self.url_input.clear();
        }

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
            for (url, out) in urls.into_iter().zip(names.into_iter()) {
                match app
                    .submit(
                        &url,
                        &out,
                        Some(conn),
                        None,
                        false,
                        headers.clone(),
                        cap,
                        false,
                        false,
                    )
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
                format!(
                    "{} {} {}",
                    l(cjk, "已添加", "Added"),
                    ok,
                    l(cjk, "个任务", "task(s)")
                )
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
    }

    // --------------------------------------------------------- remove dialog

    /// Entry point for every delete action. Honours the configured policy:
    /// `RecordsOnly` removes immediately (still never touching files); `Ask`
    /// and `AskFiles` go through the two-step confirmation.
    fn request_remove(&mut self, target: RemoveTarget) {
        if self.settings.remove_action == RemoveAction::RecordsOnly {
            match target {
                RemoveTarget::One(id) => self.remove_task(id, false),
                RemoveTarget::Many(ids) => self.remove_many(ids, false),
            }
        } else {
            self.pending_remove = Some(RemoveDialog::Choose { target });
        }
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
                self.selected.clear();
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
        self.selected.clear();
        self.refresh();
    }

    /// Only regular files can be offered for deletion. Repository and torrent
    /// tasks write a directory, which the engine deliberately never removes
    /// recursively (it may hold files the user put there).
    fn removable_files(&self, target: &RemoveTarget) -> Vec<String> {
        let tasks: Vec<&TaskResult> = match target {
            RemoveTarget::One(id) => self.tasks.iter().filter(|t| &t.task_id == id).collect(),
            RemoveTarget::Many(ids) => self
                .tasks
                .iter()
                .filter(|t| ids.contains(&t.task_id))
                .collect(),
        };
        tasks
            .iter()
            .filter(|t| {
                std::fs::metadata(&t.path)
                    .map(|m| m.is_file())
                    .unwrap_or(false)
            })
            .map(|t| t.path.clone())
            .collect()
    }

    /// The confirmation step. Nothing is deleted until the user makes an
    /// explicit choice, and "records only" is the safe default button.
    fn draw_remove_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.pending_remove.clone() else {
            return;
        };
        let target = match &dialog {
            RemoveDialog::Choose { target } | RemoveDialog::ConfirmFiles { target } => {
                target.clone()
            }
        };
        let files = self.removable_files(&target);
        let p = self.p.clone();
        let cjk = self.cjk;
        const W: f32 = 430.0;

        enum Action {
            Close,
            Show(RemoveDialog),
            Apply(RemoveTarget, bool),
        }
        let mut action: Option<Action> = None;

        let closed = modal_frame(
            ctx,
            &p,
            "hauler-remove-confirm",
            l(cjk, "删除记录", "Remove records"),
            W,
            |ui| {
                ui.add_space(6.0);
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
                        ui.label(RichText::new(intro).size(13.0).color(p.secondary));
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(l(
                                cjk,
                                "要一并删除已下载的文件吗？删除后无法恢复。",
                                "Also delete the downloaded files? This cannot be undone.",
                            ))
                            .size(13.0)
                            .color(p.text),
                        );
                        if files.is_empty() {
                            ui.add_space(10.0);
                            caption(ui, &p, l(
                            cjk,
                            "没有可删除的文件：目录型任务（仓库 / BT）的文件始终保留。",
                            "No deletable files: directory tasks (repo / BT) are always kept.",
                        ));
                        }
                    }
                    RemoveDialog::ConfirmFiles { .. } => {
                        ui.label(
                            RichText::new(l(
                                cjk,
                                "将永久删除以下文件，无法恢复：",
                                "These files will be permanently deleted:",
                            ))
                            .size(13.0)
                            .color(p.red),
                        );
                        ui.add_space(10.0);
                        let list_rect = row_rect(ui, (files.len().min(5) * 22 + 20) as f32);
                        in_rect(ui, list_rect, Layout::top_down(Align::Min), |ui| {
                            ui.add_space(10.0);
                            ui.spacing_mut().item_spacing.y = 4.0;
                            for path in files.iter().take(5) {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(path.as_str()).size(12.0).color(p.secondary),
                                    )
                                    .truncate(),
                                );
                            }
                            if files.len() > 5 {
                                ui.add(egui::Label::new(
                                    RichText::new(format!("… +{}", files.len() - 5))
                                        .size(12.0)
                                        .color(p.tertiary),
                                ));
                            }
                        });
                    }
                }

                ui.add_space(22.0);
                hrow(ui, BTN_H, Layout::left_to_right(Align::Center), |ui| {
                    let mut danger_label: Option<&str> = None;
                    match &dialog {
                        RemoveDialog::Choose { .. } if !files.is_empty() => {
                            danger_label = Some(l(cjk, "同时删除文件…", "Also delete files…"));
                        }
                        RemoveDialog::ConfirmFiles { .. } => {
                            danger_label = Some(l(cjk, "删除文件", "Delete files"));
                        }
                        _ => {}
                    }
                    if let Some(label) = danger_label {
                        let style = if matches!(dialog, RemoveDialog::ConfirmFiles { .. }) {
                            Btn::DangerSolid
                        } else {
                            Btn::Danger
                        };
                        if button(ui, &p, Some(Icon::Trash), label, style, true).clicked() {
                            action = Some(match &dialog {
                                RemoveDialog::Choose { .. } => {
                                    Action::Show(RemoveDialog::ConfirmFiles {
                                        target: target.clone(),
                                    })
                                }
                                _ => Action::Apply(target.clone(), true),
                            });
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        match &dialog {
                            RemoveDialog::Choose { .. } => {
                                // The safe choice is also the primary action.
                                if button_sized(
                                    ui,
                                    &p,
                                    None,
                                    l(cjk, "只删记录", "Records only"),
                                    Btn::Primary,
                                    true,
                                    Some(108.0),
                                )
                                .clicked()
                                {
                                    action = Some(Action::Apply(target.clone(), false));
                                }
                            }
                            RemoveDialog::ConfirmFiles { .. } => {
                                if button_sized(
                                    ui,
                                    &p,
                                    None,
                                    l(cjk, "返回", "Back"),
                                    Btn::Secondary,
                                    true,
                                    Some(84.0),
                                )
                                .clicked()
                                {
                                    action = Some(Action::Show(RemoveDialog::Choose {
                                        target: target.clone(),
                                    }));
                                }
                            }
                        }
                        ui.add_space(8.0);
                        if button_sized(
                            ui,
                            &p,
                            None,
                            l(cjk, "取消", "Cancel"),
                            Btn::Secondary,
                            true,
                            Some(84.0),
                        )
                        .clicked()
                        {
                            action = Some(Action::Close);
                        }
                    });
                });
            },
        );
        if closed {
            action = Some(Action::Close);
        }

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

    // ---------------------------------------------------------- clear records

    /// One sheet for "Clear records": every finished task starts ticked; untick
    /// what to keep, then either remove records (safe) or go through the
    /// file-deletion confirmation.
    fn draw_batch_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut rows) = self.batch_picker.clone() else {
            return;
        };
        let p = self.p.clone();
        let cjk = self.cjk;
        let mut cancel = false;
        let mut records = false;
        let mut files = false;
        let mut select_all: Option<bool> = None;
        let selected = rows.iter().filter(|r| r.1).count();
        let ids: Vec<String> = rows.iter().filter(|r| r.1).map(|r| r.0.clone()).collect();
        let file_count = self.removable_files(&RemoveTarget::Many(ids.clone())).len();
        const W: f32 = 480.0;

        let closed = modal_frame(
            ctx,
            &p,
            "hauler-clear-records",
            l(cjk, "清除记录", "Clear records"),
            W,
            |ui| {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(l(
                        cjk,
                        "勾选要删除的记录，已下载的文件默认保留。",
                        "Tick the records to remove. Files are kept by default.",
                    ))
                    .size(13.0)
                    .color(p.secondary),
                );
                ui.add_space(14.0);
                hrow(ui, 28.0, Layout::left_to_right(Align::Center), |ui| {
                    if text_button(ui, &p, l(cjk, "全选", "Select all")).clicked() {
                        select_all = Some(true);
                    }
                    ui.add_space(4.0);
                    if text_button(ui, &p, l(cjk, "全不选", "Select none")).clicked() {
                        select_all = Some(false);
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{} / {}", selected, rows.len()))
                                .size(12.5)
                                .color(p.secondary),
                        );
                    });
                });
                ui.add_space(6.0);
                egui::ScrollArea::vertical()
                    .id_salt("clear-records-list")
                    .max_height(236.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width(W - 24.0);
                        ui.spacing_mut().item_spacing.y = 0.0;
                        for row in &mut rows {
                            let rect = row_rect(ui, 36.0);
                            let hovered = ui.rect_contains_pointer(rect);
                            let fill = if hovered && p.dark {
                                p.hover
                            } else if hovered {
                                p.hover
                            } else {
                                p.surface
                            };
                            if hovered {
                                ui.painter().rect_filled(rect, 6, fill);
                            }
                            in_rect(ui, rect, Layout::left_to_right(Align::Center), |ui| {
                                ui.add_space(8.0);
                                if check_box(ui, &p, row.1, false).clicked() {
                                    row.1 = !row.1;
                                }
                                ui.add_space(10.0);
                                let (name, state) = match row.2.split_once("  ·  ") {
                                    Some((n, s)) => (n, s),
                                    None => (row.2.as_str(), ""),
                                };
                                let nw = rect.width() - 18.0 - 8.0 - 10.0 - 140.0;
                                ui.add_sized(
                                    vec2(nw, 22.0),
                                    egui::Label::new(RichText::new(name).size(12.5).color(p.text))
                                        .truncate(),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.add_space(12.0);
                                    ui.add_sized(
                                        vec2(124.0, 22.0),
                                        egui::Label::new(
                                            RichText::new(state).size(12.0).color(p.secondary),
                                        )
                                        .truncate(),
                                    );
                                });
                            });
                        }
                    });
                ui.add_space(22.0);
                hrow(ui, BTN_H, Layout::left_to_right(Align::Center), |ui| {
                    if file_count > 0
                        && button(
                            ui,
                            &p,
                            Some(Icon::Trash),
                            l(cjk, "同时删除文件…", "Also delete files…"),
                            Btn::Danger,
                            selected > 0,
                        )
                        .clicked()
                    {
                        files = true;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let label = if cjk {
                            format!("删除所选记录 ({})", selected)
                        } else {
                            format!("Delete records ({})", selected)
                        };
                        if button_sized(ui, &p, None, &label, Btn::Primary, selected > 0, None)
                            .clicked()
                        {
                            records = true;
                        }
                        ui.add_space(8.0);
                        if button_sized(
                            ui,
                            &p,
                            None,
                            l(cjk, "取消", "Cancel"),
                            Btn::Secondary,
                            true,
                            Some(84.0),
                        )
                        .clicked()
                        {
                            cancel = true;
                        }
                    });
                });
            },
        );
        if closed {
            cancel = true;
        }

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
            return;
        }
        if records {
            self.remove_many(ids, false);
        } else if files {
            self.batch_picker = None;
            self.pending_remove = Some(RemoveDialog::ConfirmFiles {
                target: RemoveTarget::Many(ids),
            });
        } else {
            // Persist the ticks for the next frame.
            self.batch_picker = Some(rows);
        }
    }

    // -------------------------------------------------------------- settings

    /// Preferences sheet. Edited in a draft so Cancel and Esc change nothing,
    /// including the palette: swapping themes mid-edit looks broken.
    fn draw_settings(&mut self, ctx: &egui::Context) {
        let Some(mut draft) = self.settings_draft.clone() else {
            return;
        };
        let p = self.p.clone();
        let cjk = self.cjk;
        let effective = crate::settings::effective_download_dir(&self.work_dir);
        let mut save = false;
        let mut cancel = false;
        let mut section = self.settings_section;
        let saved = self.settings.clone();
        const W: f32 = 640.0;
        const NAV_W: f32 = 124.0;
        const PANE_W: f32 = W - NAV_W - 41.0;
        // Fits the six rows of the General page (language, appearance, folder,
        // proxy, TLS, page policy) plus the pinned footer.
        const BODY_H: f32 = 356.0;

        let closed = modal_frame(
            ctx,
            &p,
            "hauler-settings",
            l(cjk, "设置", "Settings"),
            W,
            |ui| {
                ui.add_space(8.0);
                ui.horizontal_top(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(NAV_W);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for (s, label) in [
                        (SettingsSection::General, l(cjk, "常规", "General")),
                        (SettingsSection::Download, l(cjk, "下载", "Download")),
                        (SettingsSection::Speed, l(cjk, "限速", "Speed")),
                    ] {
                        if nav_item(ui, &p, label, section == s) {
                            section = s;
                        }
                    }
                });
                ui.add_space(20.0);
                let line_x = ui.cursor().left();
                ui.add_space(21.0);
                ui.vertical(|ui| {
                    ui.set_width(PANE_W);
                    let top = ui.cursor().top();
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(match section {
                            SettingsSection::General => l(cjk, "常规", "General"),
                            SettingsSection::Download => l(cjk, "下载", "Download"),
                            SettingsSection::Speed => l(cjk, "限速", "Speed"),
                        })
                        .size(15.0)
                        .color(p.text),
                    );
                    ui.add_space(16.0);

                    match section {
                        SettingsSection::General => {
                            form_row(ui, &p, 124.0, l(cjk, "语言", "Language"), |ui| {
                                let labels = [l(cjk, "跟随系统", "System"), "中文", "English"];
                                let on = match draft.language {
                                    Language::System => 0,
                                    Language::Chinese => 1,
                                    Language::English => 2,
                                };
                                if let Some(i) = segmented(ui, &p, "set-language", &labels, on) {
                                    draft.language = match i {
                                        1 => Language::Chinese,
                                        2 => Language::English,
                                        _ => Language::System,
                                    };
                                }
                            });
                            ui.add_space(10.0);
                            form_row(ui, &p, 124.0, l(cjk, "外观", "Appearance"), |ui| {
                                let labels = [l(cjk, "跟随系统", "System"), l(cjk, "浅色", "Light"), l(cjk, "深色", "Dark")];
                                let on = match draft.theme {
                                    Theme::System => 0,
                                    Theme::Light => 1,
                                    Theme::Dark => 2,
                                };
                                if let Some(i) = segmented(ui, &p, "set-theme", &labels, on) {
                                    draft.theme = match i {
                                        1 => Theme::Light,
                                        2 => Theme::Dark,
                                        _ => Theme::System,
                                    };
                                }
                            });
                            ui.add_space(10.0);
                            form_row(ui, &p, 124.0, l(cjk, "下载目录", "Folder"), |ui| {
                                // Show the effective path in the field instead of
                                // an empty box plus a separate "Effective" label.
                                // An untouched field keeps the empty setting, so
                                // the folder still follows the state directory.
                                let mut shown = if draft.download_dir.trim().is_empty() {
                                    effective.display().to_string()
                                } else {
                                    draft.download_dir.clone()
                                };
                                let original = shown.clone();
                                let (_, picked) = dir_field(
                                    ui,
                                    &p,
                                    &mut shown,
                                    ui.available_width(),
                                    l(cjk, "点击选择下载目录", "Choose download folder"),
                                );
                                if picked {
                                    if let Some(dir) = native_dir_pick() {
                                        shown = dir;
                                    }
                                }
                                if shown != original {
                                    draft.download_dir = shown.trim().to_string();
                                }
                            });
                            ui.add_space(10.0);
                            form_row(ui, &p, 124.0, l(cjk, "代理", "Proxy"), |ui| {
                                field(
                                    ui,
                                    &p,
                                    &mut draft.proxy,
                                    ui.available_width().min(300.0),
                                    l(cjk, "http://127.0.0.1:7890，留空为直连", "http://127.0.0.1:7890, empty = direct"),
                                    Some(egui::Id::new("set-proxy")),
                                    None,
                                );
                            });
                            ui.add_space(10.0);
                            form_row(ui, &p, 124.0, l(cjk, "证书", "TLS"), |ui| {
                                let labels = [l(cjk, "校验", "Verify"), l(cjk, "不校验", "Skip")];
                                let on = if draft.insecure_tls { 1 } else { 0 };
                                if let Some(i) = segmented(ui, &p, "set-insecure", &labels, on) {
                                    draft.insecure_tls = i == 1;
                                }
                            });
                            ui.add_space(10.0);
                            form_row(ui, &p, 124.0, l(cjk, "网页链接", "Web pages"), |ui| {
                                let labels = [l(cjk, "拒绝", "Refuse"), l(cjk, "保存", "Save")];
                                let on = if draft.allow_html { 1 } else { 0 };
                                if let Some(i) = segmented(ui, &p, "set-allow-html", &labels, on) {
                                    draft.allow_html = i == 1;
                                }
                            });
                        }
                        SettingsSection::Download => {
                            form_row(ui, &p, 124.0, l(cjk, "默认连接数", "Connections"), |ui| {
                                ui.spacing_mut().item_spacing.x = 10.0;
                                connection_slider(ui, &mut draft.connections, 150.0);
                                ui.label(
                                    RichText::new(draft.connections.to_string())
                                        .size(13.0)
                                        .color(p.text),
                                );
                            });
                            ui.add_space(10.0);
                            form_row(ui, &p, 124.0, l(cjk, "同名文件", "If exists"), |ui| {
                                let labels = [l(cjk, "自动重命名", "Auto-rename"), l(cjk, "覆盖", "Overwrite")];
                                let on = if draft.existing_file == ExistingFile::Overwrite { 1 } else { 0 };
                                if let Some(i) = segmented(ui, &p, "set-existing", &labels, on) {
                                    draft.existing_file = if i == 1 { ExistingFile::Overwrite } else { ExistingFile::Rename };
                                }
                            });
                            ui.add_space(16.0);
                            ui.label(RichText::new(l(cjk, "点击「删除」时", "When Delete is clicked")).size(12.5).color(p.secondary));
                            ui.add_space(6.0);
                            for (value, title, desc) in [
                                (RemoveAction::Ask, l(cjk, "先询问，默认只删记录", "Ask, records only by default"), l(cjk, "最稳妥：文件永远需要第二次确认才会删除", "Safest: files need a second confirmation")),
                                (RemoveAction::RecordsOnly, l(cjk, "总是只删记录", "Always records only"), l(cjk, "不弹窗，文件原样保留", "No dialog, files are kept")),
                                (RemoveAction::AskFiles, l(cjk, "先询问，并提供删除文件", "Ask, offer file deletion"), l(cjk, "同默认项，确认框里多一个「删除文件」", "Same as the default, with a delete-files option")),
                            ] {
                                if radio_row(ui, &p, title, desc, draft.remove_action == value) {
                                    draft.remove_action = value;
                                }
                            }
                        }
                        SettingsSection::Speed => {
                            form_row(ui, &p, 124.0, l(cjk, "省流", "Throttle"), |ui| {
                                speed_k_field(ui, &p, &mut draft.speed_throttle, 112.0, "512", None);
                                ui.add_space(10.0);
                                ui.label(RichText::new(l(cjk, "左档：给其它应用让出带宽", "left position: free bandwidth for other apps")).size(12.0).color(p.tertiary));
                            });
                            ui.add_space(10.0);
                            form_row(ui, &p, 124.0, l(cjk, "智能", "Smart"), |ui| {
                                speed_k_field(ui, &p, &mut draft.max_speed, 112.0, "0", None);
                                ui.add_space(10.0);
                                ui.label(RichText::new(l(cjk, "中档：日常使用的全局限速，0 为不限速", "middle position: the everyday global cap, 0 = unlimited")).size(12.0).color(p.tertiary));
                            });
                            ui.add_space(10.0);
                            form_row(ui, &p, 124.0, l(cjk, "极速", "Turbo"), |ui| {
                                ui.add_space(2.0);
                                ui.label(RichText::new(l(cjk, "右档：不限速，新任务连接数拉满 64", "right position: unlimited, 64 connections for new tasks")).size(12.5).color(p.text));
                            });
                            ui.add_space(16.0);
                            caption(ui, &p, l(
                                cjk,
                                "底部状态栏的三档开关会实时作用于正在下载的任务，并记住你的选择。",
                                "The three-way switch in the status bar retunes running downloads live and remembers your choice.",
                            ));
                        }
                    }
                    if let Some(e) = &self.settings_error {
                        ui.add_space(8.0);
                        ui.label(RichText::new(e.as_str()).size(12.0).color(p.red));
                    }
                    // Footer pinned to the bottom of a fixed-height pane so the
                    // dialog does not jump when the section changes.
                    let used = ui.cursor().top() - top;
                    ui.add_space((BODY_H - used).max(12.0));
                    hrow(ui, BTN_H, Layout::left_to_right(Align::Center), |ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if button_sized(ui, &p, None, l(cjk, "保存", "Save"), Btn::Primary, draft != saved, Some(84.0)).clicked() {
                                save = true;
                            }
                            ui.add_space(8.0);
                            if button_sized(ui, &p, None, l(cjk, "取消", "Cancel"), Btn::Secondary, true, Some(84.0)).clicked() {
                                cancel = true;
                            }
                        });
                    });
                });
                // The divider takes the pane's final height, whatever it is.
                let span = ui.min_rect().y_range();
                ui.painter().vline(line_x, span, Stroke::new(1.0_f32, p.separator));
            });
            },
        );
        if closed {
            cancel = true;
        }
        // Which label set the UI speaks after Save; decided here rather than
        // inside the closure so `self` is not borrowed from two places at once.
        let lang_changed = draft.language != self.settings.language;

        self.settings_section = section;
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
            let caps = [draft.max_speed.clone(), draft.speed_throttle.clone()];
            let mut bad_cap = None;
            for cap in &caps {
                if !cap.is_empty() {
                    if let Err(e) = parse_speed(cap) {
                        bad_cap = Some(e);
                        break;
                    }
                }
            }
            if let Some(e) = bad_cap {
                self.settings_error = Some(format!(
                    "{}: {}",
                    l(cjk, "限速格式错误", "bad speed cap"),
                    e
                ));
                self.settings_draft = Some(draft);
                return;
            }
            // Proxy / TLS / page policy live in the HTTP client. Validate and
            // swap it BEFORE writing the file: a proxy string the client cannot
            // build must not be persisted, or the next launch would fail to
            // start. A failed swap leaves the previous client alive.
            let net = crate::engine::ClientOptions {
                proxy: Some(draft.proxy.trim().to_string()).filter(|p| !p.is_empty()),
                insecure_tls: draft.insecure_tls,
                allow_html: draft.allow_html,
                ca_bundle: Some(std::path::PathBuf::from(draft.ca_bundle.trim()))
                    .filter(|_| !draft.ca_bundle.trim().is_empty()),
            };
            if let Err(e) = self.app.reload_network(net) {
                self.settings_error = Some(e.to_string());
                self.settings_draft = Some(draft);
                return;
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
            let palette = if dark {
                Palette::dark()
            } else {
                Palette::light()
            };
            apply_style(ctx, &palette);
            self.p = palette;
            if lang_changed {
                self.cjk = match draft.language {
                    Language::System => install_fonts(ctx),
                    Language::Chinese => true,
                    Language::English => false,
                };
            }
            // Re-apply the cap in case smart/throttle values changed.
            self.app
                .set_speed(match parse_speed(draft.profile_speed()) {
                    Ok(n) => n as i64,
                    Err(_) => -1,
                });
            self.speed_profile = draft.speed_profile;
            self.settings = draft;
            self.settings_draft = None;
            self.settings_error = None;
            self.set_status(l(cjk, "设置已保存", "Settings saved"));
        } else {
            self.settings_draft = Some(draft);
        }
    }

    // ------------------------------------------------------------- actions

    /// Run an action on every selected task. `start` spawns (network); pause and
    /// cancel only touch local state, so blocking here is safe.
    fn action_on_selected(&mut self, action: &str) {
        let ids: Vec<String> = self.selected.iter().cloned().collect();
        if ids.is_empty() {
            return;
        }
        let app = self.app.clone();
        match action {
            "start" => {
                for id in ids {
                    let task_app = app.clone();
                    self.rt.spawn(async move {
                        let _ = task_app.start(&id).await;
                    });
                }
                self.set_status("");
            }
            "pause" => {
                for id in &ids {
                    let _ = self.rt.block_on(app.pause(id));
                }
            }
            "cancel" => {
                for id in &ids {
                    let _ = self.rt.block_on(app.cancel(id));
                }
            }
            "reveal" => {
                // Revealing many folders at once is noisy; open the first only.
                if let Some(id) = ids.first() {
                    if let Some(t) = self.tasks.iter().find(|t| &t.task_id == id) {
                        reveal_in_file_manager(&t.path);
                    }
                }
            }
            _ => {}
        }
        self.refresh();
    }

    /// Apply a slider position: push the cap into the running engine and
    /// persist it so a GUI restart keeps the same policy.
    fn apply_speed_profile(&mut self, profile: SpeedProfile) {
        let cap = match parse_speed(self.settings.profile_speed_for(profile)) {
            Ok(n) => n as i64,
            Err(_) => -1,
        };
        self.app.set_speed(cap);
        self.settings.speed_profile = profile;
        let _ = crate::settings::save(&self.work_dir, &self.settings);
    }

    /// Run pause / resume / cancel on one task straight from its row, without
    /// touching the multi-selection.
    fn act_on(&mut self, id: &str, action: &str) {
        let app = self.app.clone();
        match action {
            "start" => {
                let id = id.to_owned();
                self.rt.spawn(async move {
                    let _ = app.start(&id).await;
                });
                self.set_status("");
            }
            "pause" => {
                let _ = self.rt.block_on(app.pause(id));
            }
            _ => {
                let _ = self.rt.block_on(app.cancel(id));
            }
        }
        self.refresh();
    }

    /// Selected tasks in display order, cloned so callers can freely mutate
    /// `self` (e.g. open a dialog) without fighting the borrow checker.
    fn selected_tasks(&self) -> Vec<TaskResult> {
        self.tasks
            .iter()
            .filter(|t| self.selected.contains(&t.task_id))
            .cloned()
            .collect()
    }

    #[cfg(debug_assertions)]
    fn snapshot_step(&mut self, ctx: &egui::Context) {
        let Some((path, frame)) = self.snapshot.clone() else {
            return;
        };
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
}

// ------------------------------------------------------------------ widgets

/// Run `add` in a child `Ui` bound to `rect`. Nothing is allocated in the
/// parent: this is pure positioning.
fn in_rect<R>(
    ui: &mut egui::Ui,
    rect: Rect,
    layout: Layout,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(layout));
    add(&mut child)
}

/// Claim a full-width band of the parent and return it. The band is finite, so
/// a `Layout::Center` child inside it centres on the band - never on whatever
/// (possibly infinite) rect the parent happened to have.
fn row_rect(ui: &mut egui::Ui, h: f32) -> Rect {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    rect
}

fn hrow<R>(ui: &mut egui::Ui, h: f32, layout: Layout, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let rect = row_rect(ui, h);
    in_rect(ui, rect, layout, add)
}

/// A full-width hairline that allocates its own 1 px.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Btn {
    Primary,
    Secondary,
    /// No fill until hovered.
    Ghost,
    /// Destructive, red text, no fill until hovered.
    Danger,
    /// Destructive and filled: the "yes, delete the files" confirmation.
    DangerSolid,
}

#[derive(Clone, Copy)]
enum Icon {
    Plus,
    Download,
    Gear,
    Link,
    Key,
    Pause,
    Play,
    X,
    Trash,
    Folder,
    Copy,
    ChevronDown,
    Search,
    Check,
    List,
}

fn button(
    ui: &mut egui::Ui,
    p: &Palette,
    icon: Option<Icon>,
    text: &str,
    style: Btn,
    enabled: bool,
) -> egui::Response {
    button_sized(ui, p, icon, text, style, enabled, None)
}

/// One button implementation for the whole window: fixed height, content
/// centred, no `small_button` clipping its glyphs.
fn button_sized(
    ui: &mut egui::Ui,
    p: &Palette,
    icon: Option<Icon>,
    text: &str,
    style: Btn,
    enabled: bool,
    min_w: Option<f32>,
) -> egui::Response {
    let fg = match style {
        Btn::Primary => Color32::WHITE,
        Btn::Danger | Btn::DangerSolid => p.red,
        _ => p.text,
    };
    let text_col = if enabled { fg } else { p.tertiary };
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font(13.0), text_col);
    let icon_w = if icon.is_some() { 16.0 + 6.0 } else { 0.0 };
    let content = icon_w + galley.size().x;
    let w = (content + 28.0).max(min_w.unwrap_or(0.0));
    let (rect, resp) = ui.allocate_exact_size(
        vec2(w, BTN_H),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let pressed = enabled && resp.is_pointer_button_down_on();
    let hovered = enabled && resp.hovered();
    let fill = match (style, enabled) {
        (_, false) => alpha(p.control, 150),
        (Btn::Primary, true) => {
            if pressed {
                p.accent_down
            } else if hovered {
                p.accent_hover
            } else {
                p.accent
            }
        }
        (Btn::Secondary, true) => {
            if pressed {
                p.control_active
            } else if hovered {
                p.control_hover
            } else {
                p.control
            }
        }
        (Btn::Ghost, true) => {
            if pressed {
                alpha(p.text, 30)
            } else if hovered {
                alpha(p.text, 16)
            } else {
                Color32::TRANSPARENT
            }
        }
        (Btn::Danger, true) => {
            if pressed {
                alpha(p.red, 46)
            } else if hovered {
                alpha(p.red, 30)
            } else {
                Color32::TRANSPARENT
            }
        }
        (Btn::DangerSolid, true) => {
            if pressed {
                p.red.gamma_multiply(0.82)
            } else if hovered {
                p.red.gamma_multiply(0.92)
            } else {
                p.red
            }
        }
    };
    if fill != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 8, fill);
    }
    let x0 = rect.center().x - content * 0.5;
    let cy = rect.center().y;
    if let Some(ic) = icon {
        let icol = match (style, enabled) {
            (Btn::Primary, true) => Color32::WHITE,
            (Btn::Danger, true) | (Btn::DangerSolid, true) => {
                if matches!(style, Btn::DangerSolid) {
                    Color32::WHITE
                } else {
                    p.red
                }
            }
            (_, true) => p.text,
            _ => p.tertiary,
        };
        draw_icon(ui.painter(), ic, pos2(x0 + 8.0, cy), icol, fill);
    }
    ui.painter().galley(
        pos2(x0 + icon_w, cy - galley.size().y * 0.5),
        galley,
        text_col,
    );
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// Text-only button, for the small "select all / none" links in a sheet.
fn text_button(ui: &mut egui::Ui, p: &Palette, text: &str) -> egui::Response {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font(12.5), p.accent);
    let (rect, resp) = ui.allocate_exact_size(vec2(galley.size().x + 12.0, 26.0), Sense::click());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, 6, alpha(p.accent, if p.dark { 40 } else { 22 }));
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui.painter().galley(
        pos2(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        p.accent,
    );
    resp
}

/// Square icon button. `hover_fill` is the wash shown under the glyph.
fn icon_button(ui: &mut egui::Ui, p: &Palette, icon: Icon, visible: bool) -> egui::Response {
    icon_button_on(ui, p, icon, visible, p.hover)
}

fn icon_button_on(
    ui: &mut egui::Ui,
    p: &Palette,
    icon: Icon,
    visible: bool,
    hover_fill: Color32,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(
        vec2(28.0, 28.0),
        if visible {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    if visible {
        let hovered = resp.hovered();
        let col = if hovered { p.text } else { p.secondary };
        if hovered {
            ui.painter().circle_filled(rect.center(), 14.0, hover_fill);
        }
        draw_icon(ui.painter(), icon, rect.center(), col, hover_fill);
        if hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
    }
    resp
}

/// A 16 px check box drawn by hand: egui's own takes its fill from
/// `WidgetVisuals::bg_fill`, which is exactly the knob that produced white
/// squares in dark mode.
fn check_box(ui: &mut egui::Ui, p: &Palette, checked: bool, mixed: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::click());
    let r = Rect::from_center_size(rect.center(), vec2(16.0, 16.0));
    let hovered = resp.hovered();
    let on = checked || mixed;
    let (fill, ring) = if on {
        let f = if hovered && resp.is_pointer_button_down_on() {
            p.accent_down
        } else {
            p.accent
        };
        (f, Stroke::NONE)
    } else {
        let ring_col = if hovered { p.secondary } else { p.tertiary };
        (Color32::TRANSPARENT, Stroke::new(1.5_f32, ring_col))
    };
    let painter = ui.painter();
    if fill != Color32::TRANSPARENT {
        painter.rect_filled(r, 4, fill);
    }
    if ring != Stroke::NONE {
        painter.rect_stroke(r, 4, ring, egui::StrokeKind::Inside);
    }
    let white = Stroke::new(1.8_f32, Color32::WHITE);
    if mixed {
        painter.add(egui::Shape::hline(
            r.left() + 4.5..=r.right() - 4.5,
            r.center().y,
            white,
        ));
    } else if checked {
        painter.add(egui::Shape::line(
            vec![
                pos2(r.left() + 3.6, r.center().y + 0.5),
                pos2(r.left() + 6.8, r.bottom() - 4.3),
                pos2(r.right() - 4.0, r.top() + 5.0),
            ],
            white,
        ));
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// A segment strip: a track, one raised pill and N clickable cells. Returns
/// the clicked index. The pill glides between segments.
#[allow(clippy::type_complexity)]
fn segmented_core(
    ui: &mut egui::Ui,
    p: &Palette,
    id: egui::Id,
    widths: &[f32],
    h: f32,
    selected: usize,
    paint: impl Fn(&mut egui::Ui, Rect, usize, bool, egui::Response),
) -> Option<usize> {
    let track_w: f32 = widths.iter().sum();
    let (rect, _) = ui.allocate_exact_size(vec2(track_w, h), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 8, p.control);

    let x_at = |i: usize| rect.left() + widths[..i].iter().sum::<f32>();
    let pill_x = ui
        .ctx()
        .animate_value_with_time(id.with("pill-x"), x_at(selected), 0.12);
    let inset = 2.0;
    let pill = Rect::from_min_max(
        pos2(pill_x + inset, rect.top() + inset),
        pos2(pill_x + widths[selected] - inset, rect.bottom() - inset),
    );
    painter.rect_filled(
        pill.translate(vec2(0.0, 1.0)),
        7,
        Color32::from_black_alpha(if p.dark { 90 } else { 20 }),
    );
    painter.rect_filled(pill, 7, p.surface);

    let mut clicked = None;
    let mut x = rect.left();
    for (i, &w) in widths.iter().enumerate() {
        let cell = Rect::from_min_max(pos2(x, rect.top()), pos2(x + w, rect.bottom()));
        let resp = ui.interact(cell, id.with(i), Sense::click());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if resp.clicked() {
            clicked = Some(i);
        }
        paint(ui, cell, i, i == selected, resp);
        x += w;
    }
    clicked
}

/// Segment strip over plain labels.
fn segmented(
    ui: &mut egui::Ui,
    p: &Palette,
    id_salt: &'static str,
    labels: &[&str],
    selected: usize,
) -> Option<usize> {
    let widths: Vec<f32> = labels
        .iter()
        .map(|t| {
            ui.painter()
                .layout_no_wrap((*t).to_owned(), font(12.5), p.text)
                .size()
                .x
                + 24.0
        })
        .collect();
    segmented_core(
        ui,
        p,
        egui::Id::new(id_salt),
        &widths,
        30.0,
        selected,
        |ui, cell, i, on, _resp| {
            let g = ui.painter().layout_no_wrap(
                labels[i].to_owned(),
                font(12.5),
                if on { p.accent } else { p.secondary },
            );
            ui.painter().galley(
                pos2(
                    cell.center().x - g.size().x * 0.5,
                    cell.center().y - g.size().y * 0.5,
                ),
                g,
                Color32::PLACEHOLDER,
            );
        },
    )
}

/// Dropdown menu: a secondary button that unfolds a popup list. `open` is the
/// caller's state; this only draws and reports the chosen index.
fn dropdown(
    ui: &mut egui::Ui,
    p: &Palette,
    id: egui::Id,
    label: &str,
    open: &mut bool,
    items: &[(&str, Option<bool>)],
) -> Option<usize> {
    let g = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font(13.0), p.text);
    let w = g.size().x + 28.0 + 20.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, BTN_H), Sense::click());
    let fill = if *open || resp.is_pointer_button_down_on() {
        p.control_active
    } else if resp.hovered() {
        p.control_hover
    } else {
        p.control
    };
    ui.painter().rect_filled(rect, 8, fill);
    ui.painter().galley(
        pos2(rect.left() + 14.0, rect.center().y - g.size().y * 0.5),
        g,
        p.text,
    );
    draw_icon(
        ui.painter(),
        Icon::ChevronDown,
        pos2(rect.right() - 15.0, rect.center().y),
        p.secondary,
        fill,
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if resp.clicked() {
        *open = !*open;
    }
    if !*open {
        return None;
    }

    let menu_w = items
        .iter()
        .map(|(t, _)| {
            ui.painter()
                .layout_no_wrap((*t).to_owned(), font(12.5), p.text)
                .size()
                .x
                + 48.0
        })
        .fold(rect.width() - 16.0, f32::max);
    let area = egui::Area::new(id)
        .order(egui::Order::Foreground)
        .fixed_pos(rect.left_bottom() + vec2(0.0, 6.0))
        .show(ui.ctx(), |ui| {
            egui::Frame::popup(ui.style())
                .show(ui, |ui| {
                    ui.set_width(menu_w);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let mut chosen = None;
                    for (i, (text, checked)) in items.iter().enumerate() {
                        let r = row_rect(ui, 28.0);
                        let item = ui.interact(r, id.with(("item", i)), Sense::click());
                        let hov = item.hovered();
                        if hov {
                            ui.painter().rect_filled(
                                r,
                                6,
                                alpha(p.accent, if p.dark { 52 } else { 30 }),
                            );
                        }
                        ui.painter().text(
                            pos2(r.left() + 10.0, r.center().y),
                            egui::Align2::LEFT_CENTER,
                            *text,
                            font(12.5),
                            if hov { p.text } else { p.secondary },
                        );
                        if *checked == Some(true) {
                            draw_icon(
                                ui.painter(),
                                Icon::Check,
                                pos2(r.right() - 14.0, r.center().y),
                                p.accent,
                                Color32::TRANSPARENT,
                            );
                        }
                        if item.clicked() {
                            chosen = Some(i);
                        }
                    }
                    chosen
                })
                .inner
        });
    if let Some(i) = area.inner {
        *open = false;
        ui.ctx().request_repaint();
        return Some(i);
    }
    // An outside press or Escape folds the menu again.
    let menu_rect = area.response.rect;
    let dismiss = ui.input(|i| {
        i.key_pressed(egui::Key::Escape)
            || (i.pointer.any_pressed()
                && i.pointer
                    .interact_pos()
                    .is_some_and(|pos| !menu_rect.contains(pos) && !rect.contains(pos)))
    });
    if dismiss {
        *open = false;
    }
    None
}

/// A text field drawn as an Apple "well": filled, rounded, a hairline border
/// that turns into an accent ring on focus. egui's own `TextEdit` frame uses
/// `extreme_bg_color`, which on a white surface is invisible - hence this.
#[allow(clippy::too_many_arguments)]
fn field(
    ui: &mut egui::Ui,
    p: &Palette,
    buf: &mut String,
    width: f32,
    hint: &str,
    id: Option<egui::Id>,
    leading: Option<Icon>,
) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 36.0), Sense::hover());
    let hovered = ui.rect_contains_pointer(rect);
    let painter = ui.painter();
    painter.rect_filled(rect, 8, p.field);
    painter.rect_stroke(
        rect,
        8,
        Stroke::new(1.0_f32, if hovered { p.secondary } else { p.field_stroke }),
        egui::StrokeKind::Inside,
    );
    let lead = if leading.is_some() { 24.0 } else { 0.0 };
    let resp = in_rect(ui, rect, Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(12.0);
        if let Some(ic) = leading {
            let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
            draw_icon(ui.painter(), ic, r.center(), p.tertiary, p.field);
            ui.add_space(8.0);
        }
        let mut te = egui::TextEdit::singleline(buf)
            .frame(false)
            .desired_width(width - 24.0 - lead)
            .vertical_align(Align::Center)
            .hint_text(RichText::new(hint).size(13.0).color(p.tertiary));
        if let Some(id) = id {
            te = te.id(id);
        }
        ui.add(te)
    });
    if resp.has_focus() {
        ui.painter().rect_stroke(
            rect,
            8,
            Stroke::new(2.0_f32, p.accent),
            egui::StrokeKind::Inside,
        );
    }
    resp
}

/// Convert a stored speed spec into the KiB/s number shown in the UI.
/// Old settings may hold `5M`, `500K` or a bare byte count; converting via
/// `parse_speed` keeps the effective cap unchanged when the sheet is saved.
fn speed_k_digits(stored: &str) -> String {
    let s = stored.trim();
    if s.is_empty()
        || s == "0"
        || s.eq_ignore_ascii_case("off")
        || s.eq_ignore_ascii_case("none")
        || s.eq_ignore_ascii_case("unlimited")
    {
        return String::new();
    }
    // Fast path for values we wrote ourselves: keep leading zeroes intact so
    // the caret does not jump while the user is typing.
    if let Some(n) = s.strip_suffix('k').or_else(|| s.strip_suffix('K')) {
        if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) {
            return n.to_string();
        }
    }
    match parse_speed(s) {
        Ok(bps) if bps > 0 => (bps / 1024).to_string(),
        _ => s.chars().filter(|c| c.is_ascii_digit()).collect(),
    }
}

/// Numeric-only speed field with a fixed `k` (KiB/s) suffix. The backing
/// string stays in the engine's `Nk` form; empty means unlimited.
fn speed_k_field(
    ui: &mut egui::Ui,
    p: &Palette,
    buf: &mut String,
    width: f32,
    hint: &str,
    id: Option<egui::Id>,
) -> egui::Response {
    let mut digits = speed_k_digits(buf);
    if digits.len() > 7 {
        digits.truncate(7);
    }
    let (rect, _) = ui.allocate_exact_size(vec2(width, 36.0), Sense::hover());
    let hovered = ui.rect_contains_pointer(rect);
    let painter = ui.painter();
    painter.rect_filled(rect, 8, p.field);
    painter.rect_stroke(
        rect,
        8,
        Stroke::new(1.0_f32, if hovered { p.secondary } else { p.field_stroke }),
        egui::StrokeKind::Inside,
    );
    const UNIT_W: f32 = 16.0;
    let resp = in_rect(ui, rect, Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(12.0);
        let mut te = egui::TextEdit::singleline(&mut digits)
            .frame(false)
            .desired_width(width - 24.0 - UNIT_W)
            .vertical_align(Align::Center)
            .hint_text(RichText::new(hint).size(13.0).color(p.tertiary));
        if let Some(id) = id {
            te = te.id(id);
        }
        let edit = ui.add(te);
        ui.label(RichText::new("k").size(13.0).color(p.secondary));
        edit
    });
    if resp.has_focus() {
        ui.painter().rect_stroke(
            rect,
            8,
            Stroke::new(2.0_f32, p.accent),
            egui::StrokeKind::Inside,
        );
    }
    *buf = if digits.trim().is_empty() {
        String::new()
    } else {
        format!("{}k", digits.trim())
    };
    resp
}

/// Preset connection counts. The slider picks one of these steps; no
/// free-form number entry, so every value is known to be sane.
const CONNECTION_STEPS: [usize; 10] = [1, 2, 4, 8, 12, 16, 24, 32, 48, 64];

/// Discrete connection slider: one snap position per preset. Returns true
/// when the value changed.
fn connection_slider(ui: &mut egui::Ui, value: &mut usize, width: f32) -> bool {
    let mut idx = CONNECTION_STEPS
        .iter()
        .position(|&v| v == *value)
        .unwrap_or(CONNECTION_STEPS.len() / 2);
    // One step per preset; dragging snaps to the next preset value.
    ui.add_sized(
        vec2(width, 22.0),
        egui::Slider::new(&mut idx, 0..=CONNECTION_STEPS.len() - 1).show_value(false),
    );
    let next = CONNECTION_STEPS[idx];
    if next != *value {
        *value = next;
        true
    } else {
        false
    }
}

/// Read/write directory well: the folder glyph on the left is a button that
/// opens the OS folder chooser. The text itself stays editable so a path can
/// also be pasted. Returns (text response, picker clicked).
fn dir_field(
    ui: &mut egui::Ui,
    p: &Palette,
    buf: &mut String,
    width: f32,
    pick_tooltip: &str,
) -> (egui::Response, bool) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 36.0), Sense::hover());
    let hovered = ui.rect_contains_pointer(rect);
    let painter = ui.painter();
    painter.rect_filled(rect, 8, p.field);
    painter.rect_stroke(
        rect,
        8,
        Stroke::new(1.0_f32, if hovered { p.secondary } else { p.field_stroke }),
        egui::StrokeKind::Inside,
    );
    let icon_rect = Rect::from_min_size(rect.min + vec2(5.0, 4.0), vec2(28.0, 28.0));
    let pick = ui.interact(
        icon_rect,
        egui::Id::new("download-dir-pick"),
        Sense::click(),
    );
    if pick.hovered() {
        painter.rect_filled(icon_rect, 6, alpha(p.text, if p.dark { 24 } else { 14 }));
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    draw_icon(
        painter,
        Icon::Folder,
        icon_rect.center(),
        if pick.hovered() {
            p.accent
        } else {
            p.secondary
        },
        p.field,
    );
    pick.clone().on_hover_text(pick_tooltip.to_owned());
    let resp = in_rect(ui, rect, Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(38.0);
        ui.add(
            egui::TextEdit::singleline(buf)
                .frame(false)
                .desired_width(width - 50.0)
                .vertical_align(Align::Center),
        )
    });
    if resp.has_focus() {
        ui.painter().rect_stroke(
            rect,
            8,
            Stroke::new(2.0_f32, p.accent),
            egui::StrokeKind::Inside,
        );
    }
    (resp, pick.clicked())
}

/// Dialog shell shared by every sheet: dimmed backdrop (egui's Modal blocks
/// clicks behind it), a rounded card with one hairline, a title row with a
/// close button. Returns `true` when that button was clicked.
fn modal_frame(
    ctx: &egui::Context,
    p: &Palette,
    id: &'static str,
    title: &str,
    width: f32,
    body: impl FnOnce(&mut egui::Ui),
) -> bool {
    let mut close = false;
    egui::Modal::new(egui::Id::new(id))
        .backdrop_color(p.dim)
        .frame(
            egui::Frame::NONE
                .fill(p.surface)
                .corner_radius(14)
                .stroke(Stroke::new(1.0_f32, p.separator))
                .inner_margin(Margin::same(22))
                .shadow(shadow(if p.dark { 170 } else { 60 }, 40)),
        )
        .show(ctx, |ui| {
            ui.set_width(width);
            hrow(ui, 26.0, Layout::right_to_left(Align::Center), |ui| {
                if icon_button_on(ui, p, Icon::X, true, p.control).clicked() {
                    close = true;
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.label(RichText::new(title).size(16.0).color(p.text));
                });
            });
            body(ui);
        });
    close
}

/// Label on the left, control on the right, one 36 px line.
fn form_row(
    ui: &mut egui::Ui,
    p: &Palette,
    label_w: f32,
    label: &str,
    add: impl FnOnce(&mut egui::Ui),
) {
    hrow(ui, 36.0, Layout::left_to_right(Align::Center), |ui| {
        ui.add_sized(
            vec2(label_w, 30.0),
            egui::Label::new(RichText::new(label).size(12.5).color(p.secondary)),
        );
        ui.add_space(8.0);
        add(ui);
    });
}

fn caption(ui: &mut egui::Ui, p: &Palette, text: &str) {
    ui.add(egui::Label::new(
        RichText::new(text).size(11.5).color(p.tertiary),
    ));
}

/// A fold-out header. Returns `true` when toggled.
fn disclosure(ui: &mut egui::Ui, p: &Palette, label: &str, open: bool) -> bool {
    let g = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font(12.5), p.secondary);
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::click());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, 6, alpha(p.text, if p.dark { 24 } else { 14 }));
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    draw_chevron(
        ui.painter(),
        pos2(rect.left() + 9.0, rect.center().y),
        open,
        p.secondary,
    );
    ui.painter().galley(
        pos2(rect.left() + 22.0, rect.center().y - g.size().y * 0.5),
        g,
        p.secondary,
    );
    resp.clicked()
}

/// One entry of the settings side navigation.
fn nav_item(ui: &mut egui::Ui, p: &Palette, label: &str, selected: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::click());
    if selected {
        ui.painter()
            .rect_filled(rect, 6, alpha(p.accent, if p.dark { 52 } else { 28 }));
    } else if resp.hovered() {
        ui.painter().rect_filled(rect, 6, p.hover);
    }
    ui.painter().text(
        pos2(rect.left() + 10.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        font(12.5),
        if selected { p.accent } else { p.text },
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

/// A titled radio option with a one-line description.
fn radio_row(ui: &mut egui::Ui, p: &Palette, title: &str, desc: &str, selected: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 46.0), Sense::click());
    if selected {
        ui.painter()
            .rect_filled(rect, 8, alpha(p.accent, if p.dark { 46 } else { 24 }));
    } else if resp.hovered() {
        ui.painter().rect_filled(rect, 8, p.hover);
    }
    let cc = pos2(rect.left() + 18.0, rect.center().y);
    ui.painter().circle_stroke(
        cc,
        7.5,
        Stroke::new(1.5_f32, if selected { p.accent } else { p.tertiary }),
    );
    if selected {
        ui.painter().circle_filled(cc, 4.0, p.accent);
    }
    let cy = rect.center().y;
    ui.painter().text(
        pos2(rect.left() + 36.0, cy - 8.0),
        egui::Align2::LEFT_CENTER,
        title,
        font(12.5),
        p.text,
    );
    ui.painter().text(
        pos2(rect.left() + 36.0, cy + 9.0),
        egui::Align2::LEFT_CENTER,
        desc,
        font(11.5),
        p.tertiary,
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

// -------------------------------------------------------------------- icons

/// Stroke icons on a 16 px grid, drawn with the painter so no font needs the
/// glyph (the CJK face has none of them) and they stay crisp at any DPI.
/// `bg` is the colour behind the icon, used to occlude overlapping outlines.
fn draw_icon(painter: &egui::Painter, icon: Icon, c: Pos2, col: Color32, bg: Color32) {
    let st = Stroke::new(1.6_f32, col);
    match icon {
        Icon::Plus => {
            painter.add(egui::Shape::line(
                vec![c + vec2(-4.5, 0.0), c + vec2(4.5, 0.0)],
                st,
            ));
            painter.add(egui::Shape::line(
                vec![c + vec2(0.0, -4.5), c + vec2(0.0, 4.5)],
                st,
            ));
        }
        Icon::Download => {
            painter.add(egui::Shape::line(
                vec![c + vec2(0.0, -6.5), c + vec2(0.0, 3.6)],
                st,
            ));
            painter.add(egui::Shape::line(
                vec![
                    c + vec2(-4.2, -0.6),
                    c + vec2(0.0, 3.6),
                    c + vec2(4.2, -0.6),
                ],
                st,
            ));
            painter.add(egui::Shape::line(
                vec![c + vec2(-6.2, 6.4), c + vec2(6.2, 6.4)],
                st,
            ));
        }
        Icon::Gear => draw_gear(painter, c, 17.0, col, bg),
        Icon::Link => {
            let s = Stroke::new(1.5_f32, col);
            let left = stadium(c + vec2(-2.8, 0.0), 9.0, 7.2);
            let right = stadium(c + vec2(2.8, 0.0), 9.0, 7.2);
            painter.add(egui::Shape::closed_line(left, s));
            painter.add(egui::Shape::convex_polygon(right.clone(), bg, Stroke::NONE));
            painter.add(egui::Shape::closed_line(right, s));
            painter.add(egui::Shape::line(
                vec![c + vec2(-3.2, 0.0), c + vec2(3.2, 0.0)],
                s,
            ));
        }
        Icon::Key => {
            painter.add(egui::Shape::circle_stroke(
                c + vec2(-3.6, 0.0),
                2.7,
                Stroke::new(1.5_f32, col),
            ));
            painter.add(egui::Shape::line(
                vec![c + vec2(-0.9, 0.0), c + vec2(6.2, 0.0), c + vec2(6.2, 2.4)],
                Stroke::new(1.5_f32, col),
            ));
            painter.add(egui::Shape::line(
                vec![c + vec2(3.4, 0.0), c + vec2(3.4, 2.2)],
                Stroke::new(1.5_f32, col),
            ));
        }
        Icon::Pause => {
            painter.add(egui::Shape::vline(
                c.x - 2.5,
                egui::Rangef::new(c.y - 4.6, c.y + 4.6),
                Stroke::new(2.0_f32, col),
            ));
            painter.add(egui::Shape::vline(
                c.x + 2.5,
                egui::Rangef::new(c.y - 4.6, c.y + 4.6),
                Stroke::new(2.0_f32, col),
            ));
        }
        Icon::Play => {
            painter.add(egui::Shape::convex_polygon(
                vec![
                    c + vec2(-2.6, -5.2),
                    c + vec2(5.4, 0.0),
                    c + vec2(-2.6, 5.2),
                ],
                col,
                Stroke::NONE,
            ));
        }
        Icon::X => {
            painter.add(egui::Shape::line(
                vec![c + vec2(-4.0, -4.0), c + vec2(4.0, 4.0)],
                Stroke::new(1.7_f32, col),
            ));
            painter.add(egui::Shape::line(
                vec![c + vec2(4.0, -4.0), c + vec2(-4.0, 4.0)],
                Stroke::new(1.7_f32, col),
            ));
        }
        Icon::Trash => {
            let thin = Stroke::new(1.4_f32, col);
            painter.add(egui::Shape::hline(c.x - 5.6..=c.x + 5.6, c.y - 3.6, st));
            painter.add(egui::Shape::line(
                vec![c + vec2(-1.6, -5.8), c + vec2(1.6, -5.8)],
                thin,
            ));
            let body = Rect::from_center_size(c + vec2(0.0, 1.2), vec2(8.2, 9.6));
            painter.rect_stroke(body, 2, thin, egui::StrokeKind::Inside);
            painter.add(egui::Shape::vline(
                c.x - 1.6,
                egui::Rangef::new(c.y - 0.8, c.y + 3.4),
                thin,
            ));
            painter.add(egui::Shape::vline(
                c.x + 1.6,
                egui::Rangef::new(c.y - 0.8, c.y + 3.4),
                thin,
            ));
        }
        Icon::Folder => {
            let thin = Stroke::new(1.5_f32, col);
            let body = Rect::from_center_size(c + vec2(0.0, 1.6), vec2(12.6, 9.0));
            painter.rect_stroke(body, 2, thin, egui::StrokeKind::Inside);
            let tab_y = body.top() - 2.6;
            painter.add(egui::Shape::line(
                vec![
                    pos2(body.left() + 1.0, tab_y),
                    pos2(body.left() + 5.2, tab_y),
                    pos2(body.left() + 6.8, body.top()),
                ],
                thin,
            ));
        }
        Icon::Copy => {
            let thin = Stroke::new(1.4_f32, col);
            let back = Rect::from_center_size(c + vec2(-1.8, -1.8), vec2(9.4, 9.4));
            let front = Rect::from_center_size(c + vec2(1.8, 1.8), vec2(9.4, 9.4));
            painter.rect_stroke(back, 2, thin, egui::StrokeKind::Inside);
            painter.rect_filled(front, 2, bg);
            painter.rect_stroke(front, 2, thin, egui::StrokeKind::Inside);
        }
        Icon::ChevronDown => draw_chevron(painter, c, false, col),
        Icon::Check => {
            painter.add(egui::Shape::line(
                vec![
                    c + vec2(-4.2, 0.2),
                    c + vec2(-1.2, 3.2),
                    c + vec2(4.4, -3.2),
                ],
                Stroke::new(1.8_f32, col),
            ));
        }
        Icon::List => {
            painter.add(egui::Shape::hline(c.x - 6.0..=c.x - 3.0, c.y - 4.0, st));
            painter.add(egui::Shape::hline(c.x - 6.0..=c.x - 3.0, c.y, st));
            painter.add(egui::Shape::hline(c.x - 6.0..=c.x - 3.0, c.y + 4.0, st));
            painter.add(egui::Shape::hline(c.x - 0.5..=c.x + 6.0, c.y - 4.0, st));
            painter.add(egui::Shape::hline(c.x - 0.5..=c.x + 6.0, c.y, st));
            painter.add(egui::Shape::hline(c.x - 0.5..=c.x + 6.0, c.y + 4.0, st));
        }
        Icon::Search => {
            painter.add(egui::Shape::circle_stroke(c + vec2(-1.4, -1.4), 4.6, st));
            painter.add(egui::Shape::line(
                vec![c + vec2(2.0, 2.0), c + vec2(5.8, 5.8)],
                st,
            ));
        }
    }
}

/// A filled gear (eight teeth + a ring), not the "sun with rays" outline that
/// read as a brightness control in the first screenshot.
fn draw_gear(painter: &egui::Painter, center: Pos2, size: f32, col: Color32, hole: Color32) {
    let s = size / 28.0;
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::TAU / 8.0 + std::f32::consts::FRAC_PI_8;
        let d = vec2(a.cos(), a.sin());
        let t = Vec2::new(-d.y, d.x);
        let inner = center + d * (5.3 * s);
        let outer = center + d * (8.4 * s);
        painter.add(egui::Shape::convex_polygon(
            vec![
                inner + t * 1.8 * s,
                outer + t * 1.5 * s,
                outer - t * 1.5 * s,
                inner - t * 1.8 * s,
            ],
            col,
            Stroke::NONE,
        ));
    }
    painter.circle_filled(center, 6.3 * s, col);
    painter.circle_filled(center, 2.6 * s, hole);
}

fn draw_chevron(painter: &egui::Painter, c: Pos2, up: bool, col: Color32) {
    let s = if up { -1.0 } else { 1.0 };
    painter.add(egui::Shape::line(
        vec![
            c + vec2(-3.4, -1.6 * s),
            c + vec2(0.0, 2.0 * s),
            c + vec2(3.4, -1.6 * s),
        ],
        Stroke::new(1.6_f32, col),
    ));
}

/// Outline of a stadium (rounded bar), as a closed point loop.
fn stadium(c: Pos2, w: f32, h: f32) -> Vec<Pos2> {
    let r = h / 2.0;
    let d = w / 2.0 - r;
    let n = 8;
    let mut pts = Vec::with_capacity((n + 1) * 2);
    for i in 0..=n {
        let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * i as f32 / n as f32;
        pts.push(pos2(c.x + d + r * a.cos(), c.y + r * a.sin()));
    }
    for i in 0..=n {
        let a = std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * i as f32 / n as f32;
        pts.push(pos2(c.x - d + r * a.cos(), c.y + r * a.sin()));
    }
    pts
}

/// Text that ends in an ellipsis when it is wider than `max_w`.
fn truncated(
    ui: &egui::Ui,
    text: &str,
    size: f32,
    color: Color32,
    max_w: f32,
) -> std::sync::Arc<egui::text::Galley> {
    let mut job = egui::text::LayoutJob::simple(text.to_owned(), font(size), color, f32::INFINITY);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_w.max(1.0));
    ui.painter().layout_job(job)
}

/// Text centred on `(cx, cy)`.
fn text_centered(
    painter: &egui::Painter,
    galley: std::sync::Arc<egui::text::Galley>,
    cx: f32,
    cy: f32,
) {
    let s = galley.size();
    painter.galley(
        pos2(cx - s.x * 0.5, cy - s.y * 0.5),
        galley,
        Color32::PLACEHOLDER,
    );
}

/// Text centred vertically on `cy`, its left (or right) edge at `x`.
fn text_at(
    painter: &egui::Painter,
    galley: std::sync::Arc<egui::text::Galley>,
    x: f32,
    cy: f32,
    right_aligned: bool,
) {
    let w = galley.size().x;
    let px = if right_aligned { x - w } else { x };
    painter.galley(
        pos2(px, cy - galley.size().y * 0.5),
        galley,
        Color32::PLACEHOLDER,
    );
}

// ------------------------------------------------------------------- update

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
        self.snapshot_step(ctx);

        let cjk = self.cjk;
        // Cloned, not borrowed: the closures below mutate `self`, and holding a
        // reference into it across them does not compile.
        let p = self.p.clone();
        let busy = self.is_busy();
        // Files held over the window: the table and the drop hint light up.
        let files_hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let modal_open = self.add_draft.is_some()
            || self.settings_draft.is_some()
            || self.pending_remove.is_some()
            || self.batch_picker.is_some();

        // Dropped links land in the composer as extra lines. egui surfaces the
        // drop once as an event; reading it every frame would duplicate it.
        let dropped: Vec<String> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| {
                    f.path
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned())
                        .or_else(|| Some(f.name.clone()))
                })
                .collect()
        });
        for item in dropped {
            let line = item.trim();
            if line.is_empty() {
                continue;
            }
            if !self.url_input.is_empty() && !self.url_input.ends_with('\n') {
                self.url_input.push('\n');
            }
            self.url_input.push_str(line);
            self.url_input.push('\n');
        }
        // A multi-line paste aimed at the quick bar means "download all of
        // these". A single-line field would glue them into one broken link, so
        // the paste is taken out of the event queue and submitted directly.
        let quick_focused = ctx.memory(|m| m.has_focus(egui::Id::new("quick-url")));
        if quick_focused {
            let mut batch: Option<String> = None;
            ctx.input_mut(|i| {
                for ev in &mut i.events {
                    if let egui::Event::Paste(text) = ev {
                        let lines: Vec<&str> = text
                            .lines()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect();
                        if lines.len() > 1 {
                            batch = Some(std::mem::take(text));
                        }
                    }
                }
            });
            if let Some(text) = batch {
                if !self.url_input.trim().is_empty() {
                    self.url_input.push('\n');
                }
                self.url_input.push_str(&text);
                let draft = self.new_add_draft(false);
                self.add_downloads(draft);
            }
        }

        // ----------------------------------------------------------- sidebar
        // Brand, live throughput, the four status filters, and at the bottom
        // the speed switch and Settings. Nothing here is the primary action:
        // the one filled button in the window stays in the composer.
        let counts = [
            self.tasks.len(),
            self.tasks
                .iter()
                .filter(|t| StatusFilter::Active.matches(t))
                .count(),
            self.tasks
                .iter()
                .filter(|t| StatusFilter::Finished.matches(t))
                .count(),
            self.tasks
                .iter()
                .filter(|t| StatusFilter::Failed.matches(t))
                .count(),
        ];
        let active_now = counts[StatusFilter::Active as usize];
        let total_bps = self.aggregate_speed();
        let sidebar = egui::SidePanel::left("sidebar")
            .exact_width(SIDEBAR_W)
            .resizable(false)
            .frame(
                egui::Frame::NONE
                    .fill(p.bg)
                    .inner_margin(Margin::symmetric(16, 0)),
            )
            .show(ctx, |ui| {
                ui.add_space(20.0);
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::hover());
                // A cloned painter: the brand block keeps painting while the
                // cursor below it advances.
                let painter = ui.painter().clone();
                let mark = Rect::from_min_size(rect.min, vec2(32.0, 32.0));
                painter.image(
                    self.icon_tex.id(),
                    mark,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
                let g = painter.layout_no_wrap("Hauler".to_owned(), font_semi(17.0), p.text);
                painter.galley(
                    pos2(rect.left() + 42.0, rect.center().y - g.size().y * 0.5),
                    g,
                    p.text,
                );
                let g = painter.layout_no_wrap(
                    format!("v{}", env!("CARGO_PKG_VERSION")),
                    font(11.5),
                    p.tertiary,
                );
                painter.galley(
                    pos2(
                        rect.right() - g.size().x,
                        rect.center().y - g.size().y * 0.5,
                    ),
                    g,
                    p.tertiary,
                );

                // Live throughput, the one number the window exists to show.
                // Placed by hand: the three lines are one figure, not three
                // widgets, and their rhythm is tighter than item spacing.
                ui.add_space(28.0);
                let x0 = rect.left() + 2.0;
                let moving = total_bps > 0;
                let mut y = ui.cursor().top();
                let g = painter.layout_no_wrap(
                    l(cjk, "当前速度", "CURRENT SPEED").to_owned(),
                    font(11.0),
                    p.tertiary,
                );
                painter.galley(pos2(x0, y), g, p.tertiary);
                y += 20.0;
                let rate = if moving {
                    human_size(total_bps)
                } else {
                    l(cjk, "空闲", "Idle").to_owned()
                };
                let g = painter.layout_no_wrap(
                    rate,
                    font_semi(24.0),
                    if moving { p.text } else { p.tertiary },
                );
                let rw = g.size().x;
                let rh = g.size().y;
                painter.galley(pos2(x0, y), g, p.text);
                if moving {
                    let g = painter.layout_no_wrap("/s".to_owned(), font(13.0), p.secondary);
                    painter.galley(
                        pos2(x0 + rw + 2.0, y + rh - g.size().y - 3.0),
                        g,
                        p.secondary,
                    );
                }
                y += rh + 8.0;
                let g = painter.layout_no_wrap(
                    if cjk {
                        format!("{} 个进行中 · 共 {} 个任务", active_now, counts[0])
                    } else {
                        format!("{} active · {} tasks", active_now, counts[0])
                    },
                    font(12.0),
                    p.secondary,
                );
                let gh = g.size().y;
                painter.galley(pos2(x0, y), g, p.secondary);
                ui.add_space(y + gh - ui.cursor().top());

                ui.add_space(22.0);
                for (f, icon, label) in [
                    (StatusFilter::All, Icon::List, l(cjk, "全部", "All")),
                    (
                        StatusFilter::Active,
                        Icon::Download,
                        l(cjk, "进行中", "Active"),
                    ),
                    (
                        StatusFilter::Finished,
                        Icon::Check,
                        l(cjk, "已完成", "Finished"),
                    ),
                    (StatusFilter::Failed, Icon::X, l(cjk, "失败", "Failed")),
                ] {
                    if sidebar_item(
                        ui,
                        &p,
                        icon,
                        label,
                        counts[f as usize],
                        self.status_filter == f,
                    ) {
                        self.status_filter = f;
                    }
                    ui.add_space(2.0);
                }

                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    if sidebar_item(ui, &p, Icon::Gear, l(cjk, "设置", "Settings"), 0, false) {
                        self.settings_draft = Some(self.settings.clone());
                        self.settings_error = None;
                    }
                    ui.add_space(12.0);
                    let w = ui.available_width();
                    let mut profile = self.speed_profile;
                    if let Some(pr) = speed_control(ui, &p, cjk, &self.settings, profile, w) {
                        profile = pr;
                    }
                    if profile != self.speed_profile {
                        self.speed_profile = profile;
                        self.apply_speed_profile(profile);
                    }
                });
            });
        ctx.layer_painter(egui::LayerId::new(
            egui::Order::Middle,
            egui::Id::new("side-hair"),
        ))
        .vline(
            sidebar.response.rect.right() - 0.5,
            sidebar.response.rect.top()..=sidebar.response.rect.bottom(),
            Stroke::new(1.0_f32, p.separator),
        );

        // -------------------------------------------------------------- main
        // Composer, list header, then the task card. The composer holds the
        // only filled controls in the window.
        let visible = self.visible_tasks();
        let sel = self.selected_tasks();
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(p.bg).inner_margin(Margin {
                left: EDGE,
                right: EDGE,
                top: 20,
                bottom: 0,
            }))
            .show(ctx, |ui| {
                hrow(ui, 40.0, Layout::left_to_right(Align::Center), |ui| {
                    let has_url = !self.url_input.trim().is_empty();
                    if button(
                        ui,
                        &p,
                        Some(Icon::Plus),
                        l(cjk, "添加", "Add"),
                        Btn::Secondary,
                        true,
                    )
                    .clicked()
                    {
                        self.add_draft = Some(self.new_add_draft(true));
                        ctx.memory_mut(|m| m.request_focus(egui::Id::new("add-url")));
                    }
                    ui.add_space(10.0);
                    let url_w = ui.available_width() - 10.0 - 10.0 - 104.0;
                    let resp = composer_field(
                        ui,
                        &p,
                        &mut self.url_input,
                        url_w,
                        l(
                            cjk,
                            "粘贴链接或拖入文件，回车开始下载",
                            "Paste a link or drop a file · Enter to download",
                        ),
                        Some(egui::Id::new("quick-url")),
                        Some(Icon::Link),
                    );
                    ui.add_space(10.0);
                    let go = button_sized(
                        ui,
                        &p,
                        Some(Icon::Download),
                        l(cjk, "下载", "Download"),
                        Btn::Primary,
                        !busy && has_url,
                        Some(104.0),
                    )
                    .clicked();
                    let enter = ui.input(|i| i.key_pressed(egui::Key::Enter))
                        && resp.has_focus()
                        && !busy
                        && has_url;
                    if go || enter {
                        let draft = self.new_add_draft(false);
                        self.add_downloads(draft);
                    }
                });

                // ---- list header: select-all, the current filter, bulk actions
                ui.add_space(16.0);
                let head = row_rect(ui, 32.0);
                let mut toggle_all: Option<bool> = None;
                in_rect(ui, head, Layout::left_to_right(Align::Center), |ui| {
                    // Lines up with the row boxes, which sit 4 px inside the card.
                    ui.add_space(4.0);
                    let all = !visible.is_empty()
                        && visible.iter().all(|t| self.selected.contains(&t.task_id));
                    let some = visible.iter().any(|t| self.selected.contains(&t.task_id));
                    if check_box(ui, &p, all, some && !all)
                        .on_hover_text(l(cjk, "全选当前列表", "Select all in this list"))
                        .clicked()
                    {
                        toggle_all = Some(!all);
                    }
                    ui.add_space(12.0);
                    let title = match self.status_filter {
                        StatusFilter::All => l(cjk, "全部任务", "All tasks"),
                        StatusFilter::Active => l(cjk, "进行中", "Active"),
                        StatusFilter::Finished => l(cjk, "已完成", "Finished"),
                        StatusFilter::Failed => l(cjk, "失败", "Failed"),
                    };
                    let g = ui
                        .painter()
                        .layout_no_wrap(title.to_owned(), font_semi(15.0), p.text);
                    let (r, _) = ui.allocate_exact_size(vec2(g.size().x, 20.0), Sense::hover());
                    text_at(ui.painter(), g, r.left(), r.center().y, false);
                    ui.add_space(8.0);
                    let g = ui.painter().layout_no_wrap(
                        visible.len().to_string(),
                        font(12.5),
                        p.tertiary,
                    );
                    let (r, _) = ui.allocate_exact_size(vec2(g.size().x, 20.0), Sense::hover());
                    text_at(ui.painter(), g, r.left(), r.center().y, false);
                });
                in_rect(ui, head, Layout::right_to_left(Align::Center), |ui| {
                    if sel.is_empty() {
                        let any_done = self.tasks.iter().any(|t| t.status.is_terminal());
                        if any_done
                            && button(
                                ui,
                                &p,
                                Some(Icon::Trash),
                                l(cjk, "清除记录", "Clear records"),
                                Btn::Ghost,
                                true,
                            )
                            .on_hover_text(l(
                                cjk,
                                "删除已结束任务的记录（文件默认保留）",
                                "Remove finished records (files kept by default)",
                            ))
                            .clicked()
                        {
                            self.open_batch_picker();
                        }
                        ui.add_space(4.0);
                        let items: [(&str, Option<bool>); 4] = [
                            (l(cjk, "全选当前列表", "Select all"), None),
                            (l(cjk, "全不选", "Select none"), None),
                            (l(cjk, "选中进行中", "Select active"), None),
                            (l(cjk, "选中已结束", "Select finished"), None),
                        ];
                        if let Some(i) = dropdown(
                            ui,
                            &p,
                            egui::Id::new("menu-select"),
                            l(cjk, "选择", "Select"),
                            &mut self.select_menu_open,
                            &items,
                        ) {
                            match i {
                                0 => {
                                    for t in &visible {
                                        self.selected.insert(t.task_id.clone());
                                    }
                                }
                                1 => self.selected.clear(),
                                2 => self.select_by_status(StatusFilter::Active),
                                _ => self.select_by_status(StatusFilter::Finished),
                            }
                        }
                    } else {
                        let count = sel.len();
                        let g = ui.painter().layout_no_wrap(
                            if cjk {
                                format!("已选 {} 项", count)
                            } else {
                                format!("{} selected", count)
                            },
                            font(12.5),
                            p.accent,
                        );
                        let (r, _) = ui.allocate_exact_size(vec2(g.size().x, 20.0), Sense::hover());
                        text_at(ui.painter(), g, r.left(), r.center().y, false);
                        ui.add_space(10.0);
                        if button(
                            ui,
                            &p,
                            Some(Icon::Trash),
                            l(cjk, "删除", "Delete"),
                            Btn::Danger,
                            true,
                        )
                        .on_hover_text(l(
                            cjk,
                            "删除所选记录（文件默认保留）",
                            "Remove selected records (files kept by default)",
                        ))
                        .clicked()
                        {
                            let ids: Vec<String> = sel.iter().map(|t| t.task_id.clone()).collect();
                            self.request_remove(RemoveTarget::Many(ids));
                        }
                        if sel.iter().any(|t| {
                            matches!(
                                t.status,
                                TaskStatus::Active | TaskStatus::Paused | TaskStatus::Pending
                            )
                        }) && button(
                            ui,
                            &p,
                            Some(Icon::X),
                            l(cjk, "取消", "Cancel"),
                            Btn::Ghost,
                            true,
                        )
                        .clicked()
                        {
                            self.action_on_selected("cancel");
                        }
                        if sel.iter().any(|t| t.status == TaskStatus::Active)
                            && button(
                                ui,
                                &p,
                                Some(Icon::Pause),
                                l(cjk, "暂停", "Pause"),
                                Btn::Ghost,
                                true,
                            )
                            .clicked()
                        {
                            self.action_on_selected("pause");
                        }
                        if sel.iter().any(|t| {
                            matches!(
                                t.status,
                                TaskStatus::Paused
                                    | TaskStatus::Pending
                                    | TaskStatus::Error
                                    | TaskStatus::Canceled
                            )
                        }) && button(
                            ui,
                            &p,
                            Some(Icon::Play),
                            l(cjk, "继续", "Resume"),
                            Btn::Ghost,
                            true,
                        )
                        .clicked()
                        {
                            self.action_on_selected("start");
                        }
                    }
                });
                if let Some(v) = toggle_all {
                    for t in &visible {
                        if v {
                            self.selected.insert(t.task_id.clone());
                        } else {
                            self.selected.remove(&t.task_id);
                        }
                    }
                }
                // Ctrl+A selects all visible rows; Escape drops the selection.
                let ctrl_a = ctx.input(|i| {
                    i.key_pressed(egui::Key::A) && (i.modifiers.ctrl || i.modifiers.command)
                });
                if ctrl_a && !modal_open {
                    for t in &visible {
                        self.selected.insert(t.task_id.clone());
                    }
                }
                if !modal_open
                    && !self.select_menu_open
                    && ctx.input(|i| i.key_pressed(egui::Key::Escape))
                {
                    self.selected.clear();
                }

                // ---- the card
                ui.add_space(10.0);
                let avail = ui.available_rect_before_wrap();
                let card =
                    Rect::from_min_max(avail.min, pos2(avail.right(), avail.bottom() - 16.0));
                let painter = ui.painter();
                let hovering_files = files_hovering && !self.tasks.is_empty();
                let fill = if hovering_files {
                    alpha(p.accent, if p.dark { 22 } else { 12 })
                } else {
                    p.surface
                };
                // A soft shadow lifts the card off the window; there is no
                // box shadow API on rects in this egui, so it is its own shape.
                let soft = egui::Shadow {
                    offset: [0, 3],
                    blur: if hovering_files { 26 } else { 18 },
                    spread: 0,
                    color: Color32::from_black_alpha(if p.dark {
                        if hovering_files {
                            110
                        } else {
                            80
                        }
                    } else if hovering_files {
                        36
                    } else {
                        22
                    }),
                };
                painter.add(soft.as_shape(card, 14));
                painter.rect_filled(card, 14, fill);
                painter.rect_stroke(
                    card,
                    14,
                    if hovering_files {
                        Stroke::new(2.0_f32, p.accent)
                    } else {
                        Stroke::new(1.0_f32, p.separator)
                    },
                    egui::StrokeKind::Inside,
                );
                let g = geom(card);

                if self.tasks.is_empty() {
                    // Clean empty state: no dashed drop-target outline. The
                    // whole card is still a drop target (files_hovering tints
                    // it) and a click focuses the quick URL field.
                    in_rect(ui, card, Layout::top_down(Align::Min), |ui| {
                        ui.add_space((card.height() - 176.0).max(24.0) * 0.38);
                        ui.vertical_centered(|ui| {
                            let (ir, _) = ui.allocate_exact_size(vec2(64.0, 64.0), Sense::hover());
                            let ic = ir.center();
                            let halo = alpha(p.accent, if files_hovering { 52 } else { 20 });
                            ui.painter().circle_filled(ic, 28.0, halo);
                            draw_icon(ui.painter(), Icon::Download, ic, p.secondary, halo);
                            ui.add_space(16.0);
                            ui.label(
                                RichText::new(l(
                                    cjk,
                                    "把链接或文件拖到这里",
                                    "Drop links or files here",
                                ))
                                .size(15.0)
                                .color(p.text),
                            );
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(l(
                                    cjk,
                                    "或在上方粘贴链接，回车开始下载",
                                    "or paste a link above and press Enter",
                                ))
                                .size(12.5)
                                .color(p.secondary),
                            );
                        });
                    });
                    if ui
                        .interact(card, egui::Id::new("empty-card"), Sense::click())
                        .clicked()
                    {
                        ctx.memory_mut(|m| m.request_focus(egui::Id::new("quick-url")));
                    }
                    return;
                }

                if visible.is_empty() {
                    in_rect(ui, card, Layout::top_down(Align::Min), |ui| {
                        ui.add_space((card.height() - 120.0).max(24.0) * 0.5);
                        ui.vertical_centered(|ui| {
                            draw_icon(
                                ui.painter(),
                                Icon::Search,
                                ui.cursor().center() + vec2(0.0, 8.0),
                                p.tertiary,
                                fill,
                            );
                            ui.add_space(24.0);
                            ui.label(
                                RichText::new(if cjk {
                                    format!("没有{}任务", self.status_filter.noun(true))
                                } else {
                                    format!("No {} tasks", self.status_filter.noun(false))
                                })
                                .size(13.0)
                                .color(p.secondary),
                            );
                            ui.add_space(6.0);
                            if button(
                                ui,
                                &p,
                                None,
                                l(cjk, "显示全部任务", "Show all tasks"),
                                Btn::Secondary,
                                true,
                            )
                            .clicked()
                            {
                                self.status_filter = StatusFilter::All;
                            }
                        });
                    });
                    return;
                }

                // ---- column titles, glued to the top of the card
                let head_rect =
                    Rect::from_min_max(card.min, pos2(card.right(), card.top() + HEAD_H));
                let hp = ui.painter();
                for (text, x, right) in [
                    (l(cjk, "名称", "NAME"), g.name_x0, false),
                    (l(cjk, "状态", "STATUS"), g.state_x0 + 10.0, false),
                    (l(cjk, "速度", "SPEED"), g.speed_x1, true),
                    (l(cjk, "剩余", "REMAINING"), g.eta_x1, true),
                ] {
                    text_at(
                        hp,
                        truncated(ui, text, 11.0, p.tertiary, 200.0),
                        x,
                        head_rect.center().y,
                        right,
                    );
                }
                hp.hline(
                    card.left() + 14.0..=card.right() - 14.0,
                    head_rect.bottom() - 0.5,
                    Stroke::new(1.0_f32, p.separator),
                );

                // ---- rows
                let list = Rect::from_min_max(pos2(card.left(), card.top() + HEAD_H), card.max);
                in_rect(ui, list, Layout::top_down(Align::Min), |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("task-list")
                        .auto_shrink([false, false])
                        .show_viewport(ui, |ui, vp| {
                            ui.set_width(vp.width());
                            ui.spacing_mut().item_spacing.y = 0.0;
                            let mut clicked: Option<(usize, String, bool, bool)> = None;
                            let mut toggled: Option<String> = None;
                            let mut remove: Option<String> = None;
                            let mut reveal: Option<String> = None;
                            let mut copy: Option<String> = None;
                            let mut toggle: Option<(String, &'static str)> = None;
                            for (idx, t) in visible.iter().enumerate() {
                                let is_selected = self.selected.contains(&t.task_id);
                                let out = draw_row(
                                    ui,
                                    &p,
                                    cjk,
                                    t,
                                    self.speed_memo.get(&t.task_id),
                                    vp.width(),
                                    &g,
                                    is_selected,
                                    fill,
                                );
                                if out.clicked {
                                    let mods = ui.input(|i| {
                                        (i.modifiers.shift, i.modifiers.ctrl || i.modifiers.command)
                                    });
                                    clicked = Some((idx, t.task_id.clone(), mods.0, mods.1));
                                }
                                if out.toggled {
                                    toggled = Some(t.task_id.clone());
                                }
                                if out.acts.remove {
                                    remove = Some(t.task_id.clone());
                                }
                                if out.acts.reveal || out.double_clicked {
                                    reveal = Some(t.path.clone());
                                }
                                if out.acts.copy {
                                    copy = Some(t.url.clone());
                                }
                                if out.acts.toggle {
                                    let action = if t.status == TaskStatus::Active {
                                        "pause"
                                    } else {
                                        "start"
                                    };
                                    toggle = Some((t.task_id.clone(), action));
                                }
                            }
                            // Keep the list bottom anchored; no dashed hint box.
                            let top = ui.cursor().top();
                            ui.add_space((vp.bottom() - top - 12.0).max(0.0));
                            self.handle_row_events(clicked, toggled, &visible);
                            if let Some(id) = remove {
                                self.request_remove(RemoveTarget::One(id));
                            }
                            if let Some(path) = reveal {
                                reveal_in_file_manager(&path);
                            }
                            if let Some(url) = copy {
                                ctx.copy_text(url);
                                self.set_status(l(cjk, "链接已复制", "Link copied"));
                            }
                            if let Some((id, action)) = toggle {
                                self.act_on(&id, action);
                            }
                        });
                });
            });

        // -------------------------------------------------------- status bar
        // Left: the last thing that happened. Right: the standing hint that
        // the whole window is a drop target.
        egui::TopBottomPanel::bottom("statusbar")
            .frame(egui::Frame::NONE.fill(p.bg).inner_margin(Margin {
                left: EDGE,
                right: EDGE,
                top: 0,
                bottom: 0,
            }))
            .show(ctx, |ui| {
                hrow(ui, 36.0, Layout::left_to_right(Align::Center), |ui| {
                    let msg = self.status.lock().map(|s| s.clone()).unwrap_or_default();
                    if !msg.is_empty() {
                        ui.label(RichText::new(msg).size(12.0).color(p.secondary));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(l(
                                cjk,
                                "拖放链接或文件到窗口即可添加下载",
                                "Drop links or files anywhere in this window",
                            ))
                            .size(11.5)
                            .color(if files_hovering {
                                p.accent
                            } else {
                                p.tertiary
                            }),
                        );
                    });
                });
            });

        self.draw_remove_dialog(ctx);
        self.draw_batch_dialog(ctx);
        self.draw_add_dialog(ctx);
        self.draw_settings(ctx);
    }
}

impl DownloadGui {
    fn select_by_status(&mut self, f: StatusFilter) {
        for t in &self.tasks {
            if f.matches(t) {
                self.selected.insert(t.task_id.clone());
            }
        }
    }

    /// Selection semantics for one clicked row: plain click selects only it,
    /// Ctrl/Cmd toggles it, Shift extends from the anchor. A checkbox click
    /// toggles that row alone.
    fn handle_row_events(
        &mut self,
        clicked: Option<(usize, String, bool, bool)>,
        toggled: Option<String>,
        visible: &[TaskResult],
    ) {
        if let Some(id) = toggled {
            if !self.selected.remove(&id) {
                self.selected.insert(id);
            }
            return;
        }
        let Some((idx, id, shift, ctrl)) = clicked else {
            return;
        };
        if shift {
            // Select the contiguous range from the anchor.
            if let Some(a) = self.anchor {
                let (lo, hi) = if a <= idx { (a, idx) } else { (idx, a) };
                for t in visible.iter().take(hi + 1).skip(lo) {
                    self.selected.insert(t.task_id.clone());
                }
            } else {
                self.selected.insert(id.clone());
            }
        } else if ctrl {
            if !self.selected.remove(&id) {
                self.selected.insert(id.clone());
            }
            self.anchor = Some(idx);
        } else {
            self.selected.clear();
            self.selected.insert(id.clone());
            self.anchor = Some(idx);
        }
    }
}

// -------------------------------------------------------------------- table

/// Column geometry for one card width. Every row and the title band read the
/// same numbers, so the columns cannot drift apart.
struct Geom {
    name_x0: f32,
    name_x1: f32,
    state_x0: f32,
    speed_x1: f32,
    eta_x1: f32,
    act_x0: f32,
    act_x1: f32,
}

fn geom(card: Rect) -> Geom {
    let act_x1 = card.right() - 14.0;
    let act_x0 = act_x1 - COL_ACT;
    let eta_x1 = act_x0 - COL_GAP;
    let speed_x1 = eta_x1 - COL_ETA - COL_GAP;
    // Columns run right to left, each taking its own width plus the gap.
    let state_x0 = speed_x1 - COL_SPEED - COL_GAP - COL_STATE;
    Geom {
        name_x0: card.left() + CHECK_W + TILE + 14.0,
        name_x1: state_x0 - COL_GAP,
        state_x0,
        speed_x1,
        eta_x1,
        act_x0,
        act_x1,
    }
}

struct RowOut {
    acts: RowActs,
    clicked: bool,
    double_clicked: bool,
    toggled: bool,
}

struct RowActs {
    reveal: bool,
    remove: bool,
    copy: bool,
    /// Pause / resume this one task from the row itself.
    toggle: bool,
}

/// One row: a file-type tile, then the name over a details line and a thin
/// progress bar; then status, speed, ETA and the action icons, each pinned to
/// its column.
#[allow(clippy::too_many_arguments)]
fn draw_row(
    ui: &mut egui::Ui,
    p: &Palette,
    cjk: bool,
    t: &TaskResult,
    sticky: Option<&StickySpeed>,
    width: f32,
    g: &Geom,
    selected: bool,
    card_fill: Color32,
) -> RowOut {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, ROW_H), Sense::click());
    let hovered = resp.hovered();
    let fill = if selected {
        alpha(p.accent, if p.dark { 44 } else { 24 })
    } else if hovered {
        p.hover
    } else {
        Color32::TRANSPARENT
    };
    // The highlight is inset so it clears the card's rounded corners.
    let hl = Rect::from_min_max(
        pos2(rect.left() + 6.0, rect.top() + 1.0),
        pos2(rect.right() - 6.0, rect.bottom() - 1.0),
    );
    if fill != Color32::TRANSPARENT {
        ui.painter().rect_filled(hl, 8, fill);
    }
    let bg = if fill == Color32::TRANSPARENT {
        card_fill
    } else {
        fill
    };
    let top = rect.top();
    // Selection box, in its own column, centred on the row.
    let cb = Rect::from_min_max(
        pos2(rect.left() + 4.0, rect.top()),
        pos2(rect.left() + CHECK_W, rect.bottom()),
    );
    let toggled = in_rect(ui, cb, Layout::left_to_right(Align::Center), |ui| {
        check_box(ui, p, selected, false)
    })
    .clicked();
    let painter = ui.painter();

    let total = t.total_len.unwrap_or(0);
    let progress = if total > 0 {
        (t.downloaded as f32 / total as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let done = t.status == TaskStatus::Complete;

    // ---- file-type tile
    let tile = Rect::from_min_size(
        pos2(rect.left() + CHECK_W, top + (ROW_H - TILE) * 0.5),
        vec2(TILE, TILE),
    );
    file_tile(painter, p, tile, file_name(&t.path), done, bg);

    // ---- name, percent, details, progress
    let pct = if total > 0 && !done {
        Some(format!("{:.0}%", progress * 100.0))
    } else {
        None
    };
    let pct_w = if pct.is_some() { 44.0 } else { 0.0 };
    let name = truncated(
        ui,
        file_name(&t.path),
        13.5,
        p.text,
        (g.name_x1 - g.name_x0 - pct_w).max(40.0),
    );
    text_at(painter, name, g.name_x0, top + 21.0, false);
    if let Some(pct) = pct {
        let g_ = painter.layout_no_wrap(pct, font(12.5), p.secondary);
        text_at(painter, g_, g.name_x1, top + 21.0, true);
    }
    text_at(
        painter,
        painter.layout_no_wrap(row_meta(t, cjk, total), font(11.5), p.secondary),
        g.name_x0,
        top + 39.0,
        false,
    );

    let bar = Rect::from_min_max(pos2(g.name_x0, top + 51.0), pos2(g.name_x1, top + 55.0));
    match t.status {
        TaskStatus::Complete => {}
        TaskStatus::Pending if total == 0 => {
            painter.rect_filled(bar, 2, p.track);
        }

        TaskStatus::Error => progress_bar(painter, bar, progress, p.red, p),
        TaskStatus::Paused => progress_bar(painter, bar, progress, p.orange, p),
        TaskStatus::Canceled => progress_bar(painter, bar, progress, p.tertiary, p),
        _ if total == 0 => {
            indeterminate_bar(painter, bar, p.accent, p, ui.input(|i| i.time));
        }
        _ => progress_bar(painter, bar, progress, p.accent, p),
    }

    // ---- status pill
    let cy = top + 28.0;
    status_pill(
        painter,
        p,
        Rect::from_min_size(pos2(g.state_x0, cy - 11.0), vec2(COL_STATE, 22.0)),
        status_text(&t.status, cjk),
        p.status_text(&t.status),
    );
    if t.status == TaskStatus::Error {
        let r = Rect::from_min_max(
            pos2(g.state_x0, rect.top()),
            pos2(g.state_x0 + COL_STATE, rect.bottom()),
        );
        ui.interact(r, ui.id().with(("state", &t.task_id)), Sense::hover())
            .on_hover_text(
                t.error
                    .clone()
                    .unwrap_or_else(|| l(cjk, "未知错误", "unknown error").to_string()),
            );
    }

    // ---- speed / ETA: only an active task has either
    let bps = t
        .speed_bps
        .filter(|&b| b > 0)
        .or_else(|| sticky.map(|s| s.bps))
        .unwrap_or(0);
    let dash = || painter.layout_no_wrap("—".to_owned(), font(12.5), p.tertiary);
    // A finished task has nothing left to say here: blank, not a dash, so the
    // finished block of the list reads as settled.
    if t.status == TaskStatus::Active {
        if bps > 0 {
            text_at(
                painter,
                painter.layout_no_wrap(format!("{}/s", human_size(bps)), font(12.5), p.text),
                g.speed_x1,
                cy,
                true,
            );
        } else {
            text_at(painter, dash(), g.speed_x1, cy, true);
        }
        let eta = t
            .eta_secs
            .filter(|&e| e > 0)
            .or_else(|| sticky.and_then(|s| s.eta));
        match eta {
            Some(secs) => text_at(
                painter,
                painter.layout_no_wrap(human_eta(secs), font(12.5), p.secondary),
                g.eta_x1,
                cy,
                true,
            ),
            None => text_at(painter, dash(), g.eta_x1, cy, true),
        }
    } else if !done {
        text_at(painter, dash(), g.speed_x1, cy, true);
        text_at(painter, dash(), g.eta_x1, cy, true);
    }

    // ---- actions, right-aligned: pause / resume, copy link, show in folder,
    // remove. Icons appear on hover or selection; their slots are always
    // reserved so nothing shifts as the pointer moves.
    let terminal = t.status.is_terminal();
    let lit = hovered || selected;
    let act = Rect::from_min_max(pos2(g.act_x0, rect.top()), pos2(g.act_x1, rect.bottom()));
    let acts = in_rect(ui, act, Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let mut acts = RowActs {
            reveal: false,
            remove: false,
            copy: false,
            toggle: false,
        };
        let show_remove = terminal && lit;
        let del = icon_button(ui, p, Icon::X, show_remove);
        if show_remove {
            del.clone()
                .on_hover_text(l(cjk, "删除记录", "Remove record"));
        }
        acts.remove = del.clicked();
        if done {
            acts.reveal = icon_button(ui, p, Icon::Folder, lit)
                .on_hover_text(l(cjk, "在文件夹中显示", "Show in folder"))
                .clicked();
        }
        acts.copy = icon_button(ui, p, Icon::Copy, lit)
            .on_hover_text(l(cjk, "复制下载链接", "Copy link"))
            .clicked();
        if !terminal {
            let (icon, tip) = if t.status == TaskStatus::Active {
                (Icon::Pause, l(cjk, "暂停", "Pause"))
            } else {
                (Icon::Play, l(cjk, "继续", "Resume"))
            };
            acts.toggle = icon_button(ui, p, icon, lit).on_hover_text(tip).clicked();
        }
        acts
    });

    // Row tooltip: reference material that never earns a column.
    if hovered {
        let (tid, tpath) = (t.task_id.clone(), t.path.clone());
        resp.clone().on_hover_ui(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(tid).size(11.5).monospace().color(p.tertiary));
            ui.label(RichText::new(tpath).size(11.5).color(p.secondary));
        });
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    RowOut {
        acts,
        clicked: resp.clicked(),
        double_clicked: resp.double_clicked() && done,
        toggled,
    }
}

/// "host · size" under the name: where the file comes from and how big it is
/// (for an unfinished task, how far it has got). Finished tasks show the
/// checksum verdict when one was requested.
fn row_meta(t: &TaskResult, cjk: bool, total: u64) -> String {
    let size = if total > 0 && t.status == TaskStatus::Complete {
        human_size(total)
    } else if total > 0 {
        format!("{} / {}", human_size(t.downloaded), human_size(total))
    } else if t.downloaded > 0 {
        format!(
            "{}{}",
            human_size(t.downloaded),
            l(cjk, " · 大小未知", " · size unknown")
        )
    } else {
        l(cjk, "大小未知", "size unknown").to_owned()
    };
    let mut parts = vec![host_of(&t.url), size];
    if t.status == TaskStatus::Complete {
        match t.sha256_verified {
            Some(true) => parts.push(l(cjk, "校验通过", "checksum OK").to_owned()),
            Some(false) => parts.push(l(cjk, "校验失败", "checksum FAILED").to_owned()),
            None => {}
        }
    }
    parts.join(" · ")
}

/// Host of a URL without its scheme and "www."; a non-URL (a repo spec) is
/// shown as written.
fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = rest.split('/').next().unwrap_or(rest);
    let host = host.rsplit_once('@').map(|(_, h)| h).unwrap_or(host);
    let host = host.split(':').next().unwrap_or(host);
    let host = host.strip_prefix("www.").unwrap_or(host);
    host.to_owned()
}

/// A status pill: tinted stadium, a dot and the state's own word.
fn status_pill(painter: &egui::Painter, p: &Palette, rect: Rect, text: &str, col: Color32) {
    painter.rect_filled(rect, 11, alpha(col, if p.dark { 24 } else { 26 }));
    painter.circle_filled(pos2(rect.left() + 11.0, rect.center().y), 3.0, col);
    let g = truncated_painter(painter, text, 11.5, col, rect.width() - 30.0);
    text_at(painter, g, rect.left() + 19.0, rect.center().y, false);
}

/// Like `truncated`, but for callers holding only a painter.
fn truncated_painter(
    painter: &egui::Painter,
    text: &str,
    size: f32,
    color: Color32,
    max_w: f32,
) -> std::sync::Arc<egui::text::Galley> {
    let mut job = egui::text::LayoutJob::simple(text.to_owned(), font(size), color, f32::INFINITY);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_w.max(1.0));
    painter.layout_job(job)
}

/// File-type tile: a rounded square tinted by the kind of file, with the
/// extension in it. A finished file carries a green tick badge.
fn file_tile(
    painter: &egui::Painter,
    p: &Palette,
    rect: Rect,
    name: &str,
    done: bool,
    ring: Color32,
) {
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    let ext: String = ext
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(4)
        .collect::<String>()
        .to_lowercase();
    let fg = tile_color(&ext);
    let fg = if p.dark { fg.gamma_multiply(1.2) } else { fg };
    painter.rect_filled(rect, 10, alpha(fg, if p.dark { 24 } else { 34 }));
    let label = if ext.is_empty() {
        "FILE".to_owned()
    } else {
        ext.to_uppercase()
    };
    let g = painter.layout_no_wrap(label, font_semi(10.0), fg);
    text_centered(painter, g, rect.center().x, rect.center().y);
    if done {
        let c = pos2(rect.right() - 3.0, rect.bottom() - 3.0);
        painter.circle_filled(c, 8.0, ring);
        painter.circle_filled(c, 6.5, p.green);
        painter.add(egui::Shape::line(
            vec![
                c + vec2(-3.0, 0.0),
                c + vec2(-0.8, 2.2),
                c + vec2(3.0, -2.2),
            ],
            Stroke::new(1.5_f32, Color32::WHITE),
        ));
    }
}

/// One hue per kind of file, so a long list can be scanned by colour first.
fn tile_color(ext: &str) -> Color32 {
    let c = |r: u8, g: u8, b: u8| Color32::from_rgb(r, g, b);
    match ext {
        "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" | "zst" => c(0xD9, 0x77, 0x06),
        "safetensors" | "sft" | "pt" | "pth" | "ckpt" | "gguf" | "onnx" | "bin" | "h5" | "pkl"
        | "npz" | "pt2" => c(0x7A, 0x5A, 0xF0),
        "mp4" | "mov" | "mkv" | "avi" | "webm" | "m4v" => c(0xD6, 0x4A, 0x9A),
        "mp3" | "wav" | "flac" | "aac" | "m4a" | "ogg" | "opus" => c(0x0E, 0x9C, 0x8A),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "heic" | "bmp" | "tiff" => {
            c(0x2F, 0xA0, 0x5A)
        }
        "dmg" | "iso" | "img" | "app" | "pkg" => c(0x4C, 0x7A, 0xF0),
        "parquet" | "csv" | "json" | "jsonl" | "arrow" | "db" | "sqlite" | "npy" | "tfrecord"
        | "tsv" => c(0x0F, 0x8E, 0xB5),
        "pdf" | "md" | "txt" | "doc" | "docx" | "rst" | "ppt" | "pptx" | "xls" | "xlsx"
        | "epub" | "html" => c(0x5B, 0x6B, 0xC0),
        _ => c(0x8E, 0x8E, 0x93),
    }
}

/// One sidebar entry: icon, label, and the count right-aligned. `count` is
/// hidden when zero unless the entry is the one selected.
fn sidebar_item(
    ui: &mut egui::Ui,
    p: &Palette,
    icon: Icon,
    label: &str,
    count: usize,
    selected: bool,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click());
    let col = if selected { p.accent } else { p.text };
    if selected {
        ui.painter()
            .rect_filled(rect, 8, alpha(p.accent, if p.dark { 48 } else { 26 }));
    } else if resp.hovered() {
        ui.painter().rect_filled(rect, 8, p.hover);
    }
    let cy = rect.center().y;
    let bg = if selected {
        alpha(p.accent, if p.dark { 48 } else { 26 })
    } else {
        p.bg
    };
    draw_icon(
        ui.painter(),
        icon,
        pos2(rect.left() + 17.0, cy),
        if selected { p.accent } else { p.secondary },
        bg,
    );
    let g = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font(13.0), col);
    ui.painter()
        .galley(pos2(rect.left() + 36.0, cy - g.size().y * 0.5), g, col);
    if count > 0 {
        let g = ui.painter().layout_no_wrap(
            count.to_string(),
            font(12.0),
            if selected { p.accent } else { p.tertiary },
        );
        ui.painter().galley(
            pos2(rect.right() - 12.0 - g.size().x, cy - g.size().y * 0.5),
            g,
            p.tertiary,
        );
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

/// The composer's URL field: same geometry as `field`, but standing on the
/// window background, so it is white with a hairline rather than a grey
/// well on grey.
fn composer_field(
    ui: &mut egui::Ui,
    p: &Palette,
    buf: &mut String,
    width: f32,
    hint: &str,
    id: Option<egui::Id>,
    leading: Option<Icon>,
) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 40.0), Sense::hover());
    let hovered = ui.rect_contains_pointer(rect);
    let painter = ui.painter();
    painter.rect_filled(rect, 10, p.composer);
    let focused = id
        .map(|i| ui.ctx().memory(|m| m.has_focus(i)))
        .unwrap_or(false);
    painter.rect_stroke(
        rect,
        10,
        Stroke::new(
            if focused { 2.0_f32 } else { 1.0 },
            if focused {
                p.accent
            } else if hovered {
                p.secondary
            } else {
                p.composer_stroke
            },
        ),
        egui::StrokeKind::Inside,
    );
    let lead = if leading.is_some() { 24.0 } else { 0.0 };
    in_rect(
        ui,
        rect.shrink2(vec2(2.0, 2.0)),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(12.0);
            if let Some(ic) = leading {
                let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                draw_icon(ui.painter(), ic, r.center(), p.tertiary, p.composer);
                ui.add_space(8.0);
            }
            let mut te = egui::TextEdit::singleline(buf)
                .frame(false)
                .desired_width(width - 40.0 - lead)
                .vertical_align(Align::Center)
                .font(font(13.5))
                .hint_text(RichText::new(hint).size(13.0).color(p.tertiary));
            if let Some(id) = id {
                te = te.id(id);
            }
            ui.add(te)
        },
    )
}

/// Hand-drawn 4 px bar. `egui::ProgressBar` takes its trough colour from
/// `visuals.extreme_bg_color`, which differs from the card and reads as a
/// stray dash rather than a bar.
fn progress_bar(painter: &egui::Painter, rect: Rect, frac: f32, fill: Color32, p: &Palette) {
    painter.rect_filled(rect, 2, p.track);
    if frac > 0.0 {
        // A minimum stub keeps 0.4% from rendering as nothing at all.
        let fw = (rect.width() * frac).max(7.0).min(rect.width());
        let f = Rect::from_min_size(rect.min, vec2(fw, rect.height()));
        painter.rect_filled(f, 2, fill);
    }
}

/// Progress for a stream whose total size the server never declared.
///
/// Unknown length is not "0%": it means the bar cannot express progress at
/// all, so it sweeps instead of filling.
fn indeterminate_bar(painter: &egui::Painter, rect: Rect, fill: Color32, p: &Palette, time: f64) {
    let w = rect.width();
    painter.rect_filled(rect, 2, p.track);
    if w <= 1.0 {
        return;
    }
    let stub = (w * 0.24).max(22.0);
    let phase = (time * 0.55).rem_euclid(1.0) as f32;
    let x = (w + stub) * phase - stub;
    let x0 = x.max(0.0);
    let x1 = (x + stub).min(w);
    if x1 > x0 {
        let f = Rect::from_min_size(
            pos2(rect.min.x + x0, rect.min.y),
            vec2(x1 - x0, rect.height()),
        );
        painter.rect_filled(f, 2, fill);
    }
}

/// Three-way speed switch: a snail (release bandwidth), a gauge (the global
/// smart cap) and a lightning bolt (full speed). One icon language, unlike the
/// old snail / "Auto" / bolt mix.
fn speed_control(
    ui: &mut egui::Ui,
    p: &Palette,
    cjk: bool,
    settings: &Settings,
    profile: SpeedProfile,
    width: f32,
) -> Option<SpeedProfile> {
    let idx = match profile {
        SpeedProfile::Throttle => 0,
        SpeedProfile::Smart => 1,
        SpeedProfile::Turbo => 2,
    };
    // The tooltip names the cap each position really applies, so the switch
    // explains itself without a trip to Settings.
    let cap_of = |pr: SpeedProfile| -> String {
        match settings.profile_speed_for(pr) {
            "" => l(cjk, "不限速", "unlimited").to_string(),
            cap => format!("{} {}", l(cjk, "限速", "cap"), cap),
        }
    };
    let tips = [
        format!(
            "{} · {}",
            l(cjk, "省流", "Throttle"),
            cap_of(SpeedProfile::Throttle)
        ),
        format!(
            "{} · {}",
            l(cjk, "智能", "Smart"),
            cap_of(SpeedProfile::Smart)
        ),
        format!(
            "{} · {}",
            l(cjk, "极速", "Turbo"),
            l(cjk, "不限速，新任务 64 连接", "unlimited, 64 connections")
        ),
    ];
    let widths = [width / 3.0; 3];
    segmented_core(
        ui,
        p,
        egui::Id::new("speed-switch"),
        &widths,
        30.0,
        idx,
        |ui, cell, i, on, resp| {
            let col = if on { p.accent } else { p.secondary };
            let c = cell.center();
            match i {
                0 => draw_snail(ui.painter(), c, col),
                1 => draw_gauge(ui.painter(), c, col),
                _ => draw_bolt(ui.painter(), c, col),
            }
            resp.on_hover_text(tips[i].as_str());
        },
    )
    .map(|i| match i {
        0 => SpeedProfile::Throttle,
        2 => SpeedProfile::Turbo,
        _ => SpeedProfile::Smart,
    })
}

/// Snail: a spiral shell on the back, a low slug body, a head and two eye
/// stalks. Shapes are filled where possible so it still reads at 14 px.
fn draw_snail(painter: &egui::Painter, c: Pos2, col: Color32) {
    // Foot: a low oval tapering toward the tail.
    painter.add(egui::Shape::ellipse_filled(
        c + vec2(0.0, 3.2),
        vec2(7.0, 2.6),
        alpha(col, 170),
    ));
    // Head, slightly raised at the front.
    painter.add(egui::Shape::circle_filled(c + vec2(5.0, 1.6), 2.4, col));
    // Shell: a filled disc with a real spiral, not two plain rings.
    let shell = c + vec2(-2.4, -1.8);
    painter.add(egui::Shape::circle_filled(shell, 5.0, alpha(col, 70)));
    painter.add(egui::Shape::circle_stroke(
        shell,
        5.0,
        Stroke::new(1.3_f32, col),
    ));
    let mut spiral = Vec::with_capacity(23);
    for i in 0..23 {
        let t = (i as f32 / 22.0) * 2.3 * std::f32::consts::PI;
        let r = 3.9 - 3.3 * (i as f32 / 22.0);
        spiral.push(shell + vec2(r * t.cos(), r * t.sin()));
    }
    painter.add(egui::Shape::line(spiral, Stroke::new(1.2_f32, col)));
    // Eye stalks, each ending in a small dot.
    for (base, tip) in [
        (c + vec2(4.3, 0.2), c + vec2(3.7, -3.2)),
        (c + vec2(5.9, 0.2), c + vec2(7.1, -2.8)),
    ] {
        painter.add(egui::Shape::line(
            vec![base, tip],
            Stroke::new(1.3_f32, col),
        ));
        painter.add(egui::Shape::circle_filled(tip, 1.2, col));
    }
}

/// Gauge: a half-dial and a needle - the "capped, but not crawling" position.
fn draw_gauge(painter: &egui::Painter, c: Pos2, col: Color32) {
    let st = Stroke::new(1.5_f32, col);
    let r = 6.4;
    let mut pts = Vec::new();
    for i in 0..=14 {
        let a = std::f32::consts::PI + std::f32::consts::PI * i as f32 / 14.0;
        pts.push(c + vec2(r * a.cos(), r * a.sin()));
    }
    painter.add(egui::Shape::line(pts, st));
    let a = (-50.0_f32).to_radians();
    painter.add(egui::Shape::line(
        vec![c, c + vec2((r - 0.8) * a.cos(), (r - 0.8) * a.sin())],
        Stroke::new(1.8_f32, col),
    ));
    painter.add(egui::Shape::circle_filled(c, 1.8, col));
    painter.add(egui::Shape::hline(c.x - r..=c.x + r, c.y + 4.4, st));
}

/// Lightning bolt: a solid zigzag. A concave polygon cannot be fed to
/// `convex_polygon`, so it is split into two overlapping triangles.
fn draw_bolt(painter: &egui::Painter, c: Pos2, col: Color32) {
    painter.add(egui::Shape::convex_polygon(
        vec![
            c + vec2(2.0, -7.5),
            c + vec2(-4.0, 0.5),
            c + vec2(0.7, -1.3),
        ],
        col,
        Stroke::NONE,
    ));
    painter.add(egui::Shape::convex_polygon(
        vec![
            c + vec2(-0.5, 0.5),
            c + vec2(4.5, -1.5),
            c + vec2(-2.0, 7.5),
        ],
        col,
        Stroke::NONE,
    ));
}

// -------------------------------------------------------------------- helpers

/// Last throughput sample seen for a task, held briefly across stalls.
///
/// The engine samples bytes once per second. When a peer stalls for a slice of
/// that window the delta is exactly zero, so `speed_bps` legitimately reports 0 -
/// and simply dropping the string made the metrics line blink once a second
/// and the row reflow under the cursor. Holding the previous value for a few
/// seconds is honest (it is still the rate we last measured) and makes the row
/// stop jumping; the TTL keeps a genuinely dead task from claiming a rate.
struct StickySpeed {
    bps: u64,
    eta: Option<u64>,
    at: std::time::Instant,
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

/// Open a native "choose a folder" dialog without adding a GUI dependency.
/// Returns the chosen directory as a POSIX/Windows path, or None on cancel.
fn native_dir_pick() -> Option<String> {
    #[cfg(target_os = "macos")]
    let out = std::process::Command::new("osascript")
        .args([
            "-e",
            "tell application \"System Events\" to activate",
            "-e",
            "set p to choose folder with prompt \"选择下载目录\"",
            "-e",
            "return POSIX path of p",
        ])
        .output();
    #[cfg(target_os = "windows")]
    let out = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "Add-Type -AssemblyName System.Windows.Forms; $d=New-Object System.Windows.Forms.FolderBrowserDialog; if($d.ShowDialog() -eq 'OK'){$d.SelectedPath}",
        ])
        .output();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let out = std::process::Command::new("zenity")
        .args(["--directory-selection", "--title=选择下载目录"])
        .output();

    match out {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.is_empty() {
                None
            } else {
                // macOS appends a trailing slash; drop it for a clean display.
                Some(s.trim_end_matches('/').to_string())
            }
        }
        _ => None,
    }
}

/// Open a native "choose a file" dialog without adding a GUI dependency.
/// Uses the OS command available on each platform; returns the chosen path in
/// a form hauler can submit (a `.torrent` path or a URL).
fn native_file_pick() -> Option<String> {
    #[cfg(target_os = "macos")]
    let out = std::process::Command::new("osascript")
        .args([
            "-e",
            "tell application \"System Events\" to activate",
            "-e",
            "set p to choose file with prompt \"Select a .torrent file\"",
            "-e",
            "return POSIX path of p",
        ])
        .output();
    #[cfg(target_os = "windows")]
    let out = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "Add-Type -AssemblyName System.Windows.Forms; $d=New-Object System.Windows.Forms.OpenFileDialog; $d.Filter='Torrent|*.torrent'; if($d.ShowDialog() -eq 'OK'){$d.FileName}",
        ])
        .output();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let out = std::process::Command::new("zenity")
        .args(["--file-selection", "--title=Select a .torrent file"])
        .output();

    match out {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        }
        _ => None,
    }
}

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
        let _ = std::process::Command::new("open")
            .args(["-R", path])
            .spawn();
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

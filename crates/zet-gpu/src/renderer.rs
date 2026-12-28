// wgpu renderer: window surface, glyph atlas, textured text pipeline.
// term -> quads -> atlas texture -> present. M0: per-frame vertex upload,
// monochrome coverage tinted by cell color; LRU/persistent buffers later.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fmt::Write as _;
use std::sync::Arc;
use winit::window::Window;

use crate::atlas::{Atlas, Slot};
use crate::perf::{
    account_if_enabled, acquisition_outcome, enabled_instant, lookup_cached, CacheKind, PerfAccount,
};
use crate::presentation::UiTextStyle;
use crate::quad::{cell_quad, solid_rect_px, solid_triangle_px, textured_rect_px, Rgba, Vertex};
use crate::text::Shaper;
use crate::theme::APERTURE_INSTRUMENT;

const ATLAS_COLS: u32 = 16;
const ATLAS_ROWS: u32 = 16;
const UI_ATLAS_WIDTH: u32 = 2048;
const UI_ATLAS_HEIGHT: u32 = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct UiGlyphKey {
    character: char,
    size_bits: u32,
    line_height_bits: u32,
    weight: u16,
    family: crate::presentation::UiFontFamily,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct UiClusterKey {
    cluster: Box<str>,
    size_bits: u32,
    line_height_bits: u32,
    weight: u16,
    family: crate::presentation::UiFontFamily,
}

fn ui_cluster_key(cluster: &str, style: UiTextStyle) -> UiClusterKey {
    UiClusterKey {
        cluster: cluster.into(),
        size_bits: style.size_px.to_bits(),
        line_height_bits: style.line_height_px.to_bits(),
        weight: style.weight,
        family: style.family,
    }
}

#[derive(Debug, Clone, Copy)]
struct UiGlyph {
    slot: Option<Slot>,
    offset_x: i32,
    offset_y: i32,
    advance: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ClippedUiQuad {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    src_x: f32,
    src_y: f32,
    src_width: f32,
    src_height: f32,
}

fn clip_ui_cluster_quad(
    start_x: f32,
    baseline: f32,
    glyph: UiGlyph,
    max_width: Option<u32>,
) -> Option<ClippedUiQuad> {
    let slot = glyph.slot?;
    let rect_x = start_x + glyph.offset_x as f32;
    let rect_y = baseline + glyph.offset_y as f32;
    let rect_width = slot.w as f32;
    let mut x = rect_x;
    let mut width = rect_width;
    let mut src_x = slot.x as f32;
    let mut src_width = slot.w as f32;
    if let Some(max_width) = max_width {
        let clip_left = start_x;
        let clip_right = start_x + max_width as f32;
        let clipped_left = rect_x.max(clip_left);
        let clipped_right = (rect_x + rect_width).min(clip_right);
        if clipped_right <= clipped_left {
            return None;
        }
        let trim_left = clipped_left - rect_x;
        let trim_right = (rect_x + rect_width) - clipped_right;
        x = clipped_left;
        width = clipped_right - clipped_left;
        src_x = slot.x as f32 + trim_left;
        src_width = slot.w as f32 - trim_left - trim_right;
        if width <= 0.0 || src_width <= 0.0 {
            return None;
        }
    }
    Some(ClippedUiQuad {
        x,
        y: rect_y,
        width,
        height: slot.h as f32,
        src_x,
        src_y: slot.y as f32,
        src_width,
        src_height: slot.h as f32,
    })
}

fn ui_cluster_quad_vertices(quad: ClippedUiQuad, atlas_px: (u32, u32), ink: Rgba) -> [Vertex; 6] {
    let c = [ink.r, ink.g, ink.b, ink.a];
    let x0 = quad.x;
    let y0 = quad.y;
    let x1 = x0 + quad.width;
    let y1 = y0 + quad.height;
    let u0 = quad.src_x / atlas_px.0 as f32;
    let v0 = quad.src_y / atlas_px.1 as f32;
    let u1 = (quad.src_x + quad.src_width) / atlas_px.0 as f32;
    let v1 = (quad.src_y + quad.src_height) / atlas_px.1 as f32;
    let tl = Vertex {
        pos: [x0, y0],
        uv: [u0, v0],
        color: c,
    };
    let tr = Vertex {
        pos: [x1, y0],
        uv: [u1, v0],
        color: c,
    };
    let bl = Vertex {
        pos: [x0, y1],
        uv: [u0, v1],
        color: c,
    };
    let br = Vertex {
        pos: [x1, y1],
        uv: [u1, v1],
        color: c,
    };
    [tl, bl, br, tl, br, tr]
}

fn persist_ui_cluster_glyph(
    cache: &mut HashMap<UiClusterKey, UiGlyph>,
    key: UiClusterKey,
    glyph: UiGlyph,
) {
    if glyph.slot.is_some() {
        cache.insert(key, glyph);
    }
}

fn persist_ui_glyph(cache: &mut HashMap<UiGlyphKey, UiGlyph>, key: UiGlyphKey, glyph: UiGlyph) {
    if glyph.slot.is_some() {
        cache.insert(key, glyph);
    }
}

/// A small shelf allocator for variable-sized native chrome glyphs. The
/// terminal atlas remains fixed-cell and is never mixed with this cache.
#[derive(Debug)]
struct UiAtlasPacker {
    width: u32,
    height: u32,
    next_x: u32,
    next_y: u32,
    row_height: u32,
}

impl UiAtlasPacker {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            next_x: 0,
            next_y: 0,
            row_height: 0,
        }
    }

    fn reset(&mut self) {
        self.next_x = 0;
        self.next_y = 0;
        self.row_height = 0;
    }

    fn can_fit(&self, width: u32, height: u32) -> bool {
        width > 0 && height > 0 && width <= self.width && height <= self.height
    }

    fn alloc(&mut self, width: u32, height: u32) -> Option<Slot> {
        if !self.can_fit(width, height) {
            return None;
        }
        let gap = 1;
        let mut next_x = self.next_x;
        let mut next_y = self.next_y;
        let mut row_height = self.row_height;
        if next_x.saturating_add(width) > self.width {
            next_x = 0;
            next_y = next_y.saturating_add(row_height + gap);
            row_height = 0;
        }
        if next_y.saturating_add(height) > self.height {
            return None;
        }
        let slot = Slot {
            x: next_x,
            y: next_y,
            w: width,
            h: height,
        };
        self.next_x = next_x.saturating_add(width + gap);
        self.next_y = next_y;
        self.row_height = row_height.max(height);
        Some(slot)
    }
}

/// Bounded native UI atlas allocation cursor and glyph caches. The renderer
/// owns the wgpu texture upload; keeping placement and cache state together
/// lets rollover timing be exercised without a GPU.
#[derive(Debug)]
struct UiAtlasState {
    packer: UiAtlasPacker,
    glyphs: HashMap<UiGlyphKey, UiGlyph>,
    clusters: HashMap<UiClusterKey, UiGlyph>,
    reset_pending: bool,
    solid_slot: Option<Slot>,
}

impl UiAtlasState {
    fn new(width: u32, height: u32) -> Self {
        Self {
            packer: UiAtlasPacker::new(width, height),
            glyphs: HashMap::new(),
            clusters: HashMap::new(),
            reset_pending: false,
            solid_slot: None,
        }
    }

    fn reserve_solid(&mut self) -> Option<Slot> {
        if self.solid_slot.is_none() {
            self.solid_slot = self.packer.alloc(1, 1);
        }
        self.solid_slot
    }

    fn stage_raster(&mut self, raster: &crate::text::UiGlyphRaster) -> UiGlyph {
        let slotless = UiGlyph {
            slot: None,
            offset_x: raster.offset_x,
            offset_y: raster.offset_y,
            advance: raster.advance,
        };
        if raster.pixels.is_empty() {
            return slotless;
        }
        if !self.packer.can_fit(raster.width, raster.height) {
            // Impossible raster (including zero dimensions): no atlas reset
            // can ever make room, so fail closed without disturbing caches.
            return slotless;
        }
        if self.reset_pending {
            // Atlas rollover is deferred until the current frame has been
            // submitted; until then no slot may be reset or reused.
            return slotless;
        }
        match self.packer.alloc(raster.width, raster.height) {
            Some(slot) => UiGlyph {
                slot: Some(slot),
                ..slotless
            },
            None => {
                // True atlas exhaustion: schedule one rollover at the safe
                // frame boundary so quads already staged for this composition
                // keep referencing intact atlas slots.
                self.reset_pending = true;
                slotless
            }
        }
    }

    fn finish_frame(&mut self, ui_quads: &mut Vec<Vertex>) -> bool {
        if !self.reset_pending {
            return false;
        }
        self.reset_pending = false;
        self.packer.reset();
        self.glyphs.clear();
        self.clusters.clear();
        if self.solid_slot.is_some() {
            self.solid_slot = self.packer.alloc(1, 1);
        }
        ui_quads.clear();
        true
    }
}

const SHADER: &str = r#"
struct Uniforms { screen: vec2<f32> };
@group(0) @binding(0) var<uniform> u: Uniforms;
@group(1) @binding(0) var atlas_tex: texture_2d<f32>;
@group(1) @binding(1) var atlas_smp: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
};

@vertex
fn vs(@location(0) p: vec2<f32>, @location(1) uv: vec2<f32>,
       @location(2) col: vec4<f32>) -> VsOut {
    var o: VsOut;
    o.pos = vec4<f32>(p.x / u.screen.x * 2.0 - 1.0, 1.0 - p.y / u.screen.y * 2.0, 0.0, 1.0);
    o.uv = uv;
    o.color = col;
    return o;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    let tex = textureSample(atlas_tex, atlas_smp, in.uv);
    return vec4<f32>(in.color.rgb, in.color.a * tex.a);
}
"#;

#[derive(Debug)]
pub enum InitError {
    NoAdapter,
    NoSurfaceConfig,
    Device(wgpu::RequestDeviceError),
    Surface(wgpu::CreateSurfaceError),
}

impl fmt::Display for InitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InitError::NoAdapter => write!(f, "no suitable GPU adapter found"),
            InitError::NoSurfaceConfig => write!(f, "no surface configuration available"),
            InitError::Device(e) => write!(f, "device request failed: {e}"),
            InitError::Surface(e) => write!(f, "surface creation failed: {e}"),
        }
    }
}

impl std::error::Error for InitError {}

/// Renderer clear color as a quad tint (for inverted cursor glyphs).
const BG_RGBA: Rgba = APERTURE_INSTRUMENT.terminal;

/// Ghost-text ink: dimmed so suggestions read as preview, not content.
const GHOST_RGBA: Rgba = APERTURE_INSTRUMENT.muted;

/// Mouse-selection fill: dark mint-teal, solid (no blending) with white
/// ink — distinct from the white-block cursor.
const SEL_RGBA: Rgba = APERTURE_INSTRUMENT.selected;

/// Tab bar: near-black strip; the active segment lifts lighter with
/// white ink, inactive segments dim. Same quad machinery as cells.
pub const TABBAR_BG: Rgba = APERTURE_INSTRUMENT.top_bar;
pub const TAB_ACTIVE_BG: Rgba = APERTURE_INSTRUMENT.active;
pub const TAB_HOVER_BG: Rgba = APERTURE_INSTRUMENT.surface_raised;
pub const TAB_DIM_INK: Rgba = APERTURE_INSTRUMENT.secondary;
/// Inactive tab label ink; aliases the historical dim ink.
pub const TAB_INACTIVE_INK: Rgba = TAB_DIM_INK;
/// One-cell active-tab marker at the left edge of the active segment.
pub const TAB_ACTIVE_ACCENT: Rgba = APERTURE_INSTRUMENT.cyan;
/// One-cell separator between tab segments.
pub const TAB_SEPARATOR: Rgba = APERTURE_INSTRUMENT.border;

/// Rail panel surface: one step above the terminal's near-black grid.
pub const RAIL_BG: Rgba = APERTURE_INSTRUMENT.surface;
/// Rail right-edge rule separating chrome from the live terminal.
pub const RAIL_BORDER: Rgba = APERTURE_INSTRUMENT.border;
/// Selected session-card fill.
pub const RAIL_SELECTED_BG: Rgba = APERTURE_INSTRUMENT.selected;
/// Subtle fill for the active session when it is not the rail selection.
pub const RAIL_ACTIVE_BG: Rgba = APERTURE_INSTRUMENT.active;
/// Card hover surface, reserved for pointer-state wiring.
pub const RAIL_HOVER_BG: Rgba = APERTURE_INSTRUMENT.surface_raised;
/// Brand and active-session name ink.
pub const RAIL_HEADER_INK: Rgba = APERTURE_INSTRUMENT.text;
/// Section labels (`SESSIONS`, `OBSERVED COMMANDS`).
pub const RAIL_SECTION_INK: Rgba = APERTURE_INSTRUMENT.secondary;
/// Session names and command text.
pub const RAIL_TEXT_INK: Rgba = APERTURE_INSTRUMENT.text;
/// Paths, counts and secondary detail.
pub const RAIL_DIM_INK: Rgba = APERTURE_INSTRUMENT.muted;
/// Restrained cyan marker for the active/focused rail state.
pub const RAIL_ACCENT: Rgba = APERTURE_INSTRUMENT.cyan;
/// Brighter focus marker used only while the rail owns keyboard focus.
pub const RAIL_FOCUS: Rgba = APERTURE_INSTRUMENT.cyan;
/// Live/healthy session state.
pub const RAIL_OK: Rgba = APERTURE_INSTRUMENT.teal;
/// Exited/failed session state.
pub const RAIL_BAD: Rgba = APERTURE_INSTRUMENT.red;
/// Footer strip surface and ink.
pub const RAIL_FOOTER_BG: Rgba = APERTURE_INSTRUMENT.footer;
pub const RAIL_FOOTER_INK: Rgba = APERTURE_INSTRUMENT.secondary;

/// Shared contextual-panel tokens. These are public so the composition
/// layer can use the same semantic surfaces as the rail and tab bar.
pub const PANEL_BG: Rgba = APERTURE_INSTRUMENT.surface;
pub const PANEL_RAISED: Rgba = APERTURE_INSTRUMENT.surface_raised;
pub const PANEL_INSET: Rgba = APERTURE_INSTRUMENT.surface_inset;
pub const PANEL_BORDER: Rgba = APERTURE_INSTRUMENT.border;
pub const PANEL_BORDER_STRONG: Rgba = APERTURE_INSTRUMENT.border_strong;
pub const PANEL_TEXT: Rgba = APERTURE_INSTRUMENT.text;
pub const PANEL_SECONDARY: Rgba = APERTURE_INSTRUMENT.secondary;
pub const PANEL_MUTED: Rgba = APERTURE_INSTRUMENT.muted;
pub const PANEL_CYAN: Rgba = APERTURE_INSTRUMENT.cyan;
pub const PANEL_VIOLET: Rgba = APERTURE_INSTRUMENT.violet;
pub const PANEL_TEAL: Rgba = APERTURE_INSTRUMENT.teal;
pub const PANEL_RED: Rgba = APERTURE_INSTRUMENT.red;
pub const PANEL_AMBER: Rgba = APERTURE_INSTRUMENT.amber;
pub const PANEL_DANGER: Rgba = APERTURE_INSTRUMENT.danger;

/// Search hits: amber wash for matches, orange for the current one
/// (white ink, selection precedent — fill + re-inked glyphs).
const SEARCH_RGBA: Rgba = Rgba {
    r: 0.35,
    g: 0.26,
    b: 0.08,
    a: 1.0,
};
const SEARCH_CUR_RGBA: Rgba = Rgba {
    r: 0.65,
    g: 0.35,
    b: 0.08,
    a: 1.0,
};
/// Default Ghostty frame background: the ZET terminal theme surface (#080C14)
/// decoded from sRGB bytes to linear light. Ghostty frames may carry a
/// current OSC 11 background override through the additive background-
/// parameterized draw path; this remains the fallback for callers that do not
/// supply one. The renderer never sees FFI state.
pub const GHOSTTY_DEFAULT_BG: Rgba = APERTURE_INSTRUMENT.terminal;
const GHOSTTY_SELECTION_BG: Rgba = APERTURE_INSTRUMENT.cyan;
const GHOSTTY_CURSOR_RGBA: Rgba = Rgba {
    r: 0.8,
    g: 0.8,
    b: 0.8,
    a: 1.0,
};

/// One inclusive, viewport-relative search highlight span. Coordinates are
/// relative to the terminal viewport's top-left cell, never absolute rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportSearchSpan {
    pub row: u16,
    pub start_col: u16,
    pub end_col: u16,
}

/// Engine-neutral search highlights for one viewport: all visible matches plus
/// the separately styled selected match. Both vectors are owned; callers must
/// not pass raw terminal references.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewportSearchOverlay {
    pub matches: Vec<ViewportSearchSpan>,
    pub selected: Vec<ViewportSearchSpan>,
}

/// Fixed per-field bound mirroring the adapter's span cap. Oversized overlays
/// are ignored rather than partially presenting misleading highlights.
pub const MAX_SEARCH_OVERLAY_SPANS: usize = 65_536;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchMark {
    Match,
    Selected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SearchSegment {
    start: u32,
    end: u32,
    mark: SearchMark,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct SearchRowPlan {
    row: u32,
    segments: Vec<SearchSegment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct SearchOverlayPlan {
    rows: Vec<SearchRowPlan>,
}

type SearchRowRanges = (Vec<(u32, u32)>, Vec<(u32, u32)>);

fn merge_ranges(mut ranges: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    ranges.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut() {
            if start <= last.1.saturating_add(1) {
                last.1 = last.1.max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

fn subtract_ranges(matches: &[(u32, u32)], selected: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for &(ms, me) in matches {
        let mut cursor = ms;
        let mut consumed = false;
        for &(ss, se) in selected {
            if se < cursor {
                continue;
            }
            if ss > me {
                break;
            }
            if ss > cursor {
                let end = ss.saturating_sub(1).min(me);
                if cursor <= end {
                    out.push((cursor, end));
                }
            }
            if se >= me {
                consumed = true;
                break;
            }
            cursor = se.saturating_add(1);
            if cursor > me {
                consumed = true;
                break;
            }
        }
        if !consumed && cursor <= me {
            out.push((cursor, me));
        }
    }
    out
}

impl SearchOverlayPlan {
    fn new(overlay: Option<&ViewportSearchOverlay>, vp: Viewport) -> Self {
        let Some(overlay) = overlay else {
            return Self::default();
        };
        if vp.cols == 0
            || vp.rows == 0
            || overlay.matches.len() > MAX_SEARCH_OVERLAY_SPANS
            || overlay.selected.len() > MAX_SEARCH_OVERLAY_SPANS
        {
            return Self::default();
        }
        let max_col = vp.cols - 1;
        let mut by_row: BTreeMap<u32, SearchRowRanges> = BTreeMap::new();
        for (spans, selected) in [(&overlay.matches, false), (&overlay.selected, true)] {
            for span in spans {
                let row = u32::from(span.row);
                if row >= vp.rows || span.start_col > span.end_col {
                    continue;
                }
                let start = u32::from(span.start_col);
                if start > max_col {
                    continue;
                }
                let end = u32::from(span.end_col).min(max_col);
                if start > end {
                    continue;
                }
                let entry = by_row.entry(row).or_default();
                if selected {
                    entry.1.push((start, end));
                } else {
                    entry.0.push((start, end));
                }
            }
        }
        let mut rows = Vec::with_capacity(by_row.len());
        for (row, (matches, selected)) in by_row {
            let selected = merge_ranges(selected);
            let matches = subtract_ranges(&merge_ranges(matches), &selected);
            let mut segments = Vec::with_capacity(matches.len() + selected.len());
            for (start, end) in selected {
                segments.push(SearchSegment {
                    start,
                    end,
                    mark: SearchMark::Selected,
                });
            }
            for (start, end) in matches {
                segments.push(SearchSegment {
                    start,
                    end,
                    mark: SearchMark::Match,
                });
            }
            segments.sort_by_key(|segment| segment.start);
            rows.push(SearchRowPlan { row, segments });
        }
        Self { rows }
    }

    fn mark_at(&self, row: u32, col: u32) -> Option<SearchMark> {
        let idx = self
            .rows
            .binary_search_by_key(&row, |row_plan| row_plan.row)
            .ok()?;
        let segments = &self.rows[idx].segments;
        let pos = segments.partition_point(|segment| segment.start <= col);
        if pos == 0 {
            return None;
        }
        let segment = segments[pos - 1];
        (col <= segment.end).then_some(segment.mark)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct GhosttyCellLayers {
    fill: Option<Rgba>,
    ink: Rgba,
    draw_glyph: bool,
}

fn ghostty_fill_ink(
    fg: Rgba,
    bg: Option<Rgba>,
    inverse: bool,
    selected: bool,
    cursor_here: bool,
    mark: Option<SearchMark>,
    default_bg: Rgba,
) -> (Option<Rgba>, Rgba) {
    if cursor_here {
        return (Some(GHOSTTY_CURSOR_RGBA), default_bg);
    }
    // Native user selection sits above search highlights.
    if selected {
        return (Some(GHOSTTY_SELECTION_BG), APERTURE_INSTRUMENT.space);
    }
    if let Some(mark) = mark {
        let fill = match mark {
            SearchMark::Match => SEARCH_RGBA,
            SearchMark::Selected => SEARCH_CUR_RGBA,
        };
        return (Some(fill), Rgba::WHITE);
    }
    let fill = if inverse { Some(fg) } else { bg };
    let ink = if inverse {
        bg.unwrap_or(default_bg)
    } else {
        fg
    };
    (fill, ink)
}

fn ghostty_cell_layers(
    cell: &GhosttyCell,
    cursor_here: bool,
    mark: Option<SearchMark>,
    default_bg: Rgba,
) -> GhosttyCellLayers {
    let (fill, ink) = ghostty_fill_ink(
        cell.fg,
        cell.bg,
        cell.inverse,
        cell.selected,
        cursor_here,
        mark,
        default_bg,
    );
    GhosttyCellLayers {
        fill,
        ink,
        draw_glyph: cell.ch != ' ',
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct GhosttyRichCellPlan {
    fill: Option<Rgba>,
    ink: Rgba,
    glyph_width: Option<u32>,
}

fn ghostty_rich_glyph_width(
    cell: &GhosttyRichCell,
    col: usize,
    visible_cols: usize,
) -> Option<u32> {
    let plain_space =
        cell.grapheme.len() == 1 && cell.grapheme.codepoints().next() == Some(' ' as u32);
    if col >= visible_cols || plain_space || cell.grapheme.is_empty() {
        return None;
    }
    match cell.wide {
        GhosttyCellWide::Narrow => Some(1),
        GhosttyCellWide::Wide => Some(if visible_cols.saturating_sub(col) >= 2 {
            2
        } else {
            1
        }),
        GhosttyCellWide::SpacerTail | GhosttyCellWide::SpacerHead => None,
    }
}

fn ghostty_rich_cell_plan(
    cell: &GhosttyRichCell,
    col: usize,
    visible_cols: usize,
    cursor_here: bool,
    mark: Option<SearchMark>,
    default_bg: Rgba,
) -> GhosttyRichCellPlan {
    let (fill, ink) = ghostty_fill_ink(
        cell.fg,
        cell.bg,
        cell.inverse,
        cell.selected,
        cursor_here,
        mark,
        default_bg,
    );
    GhosttyRichCellPlan {
        fill,
        ink,
        glyph_width: ghostty_rich_glyph_width(cell, col, visible_cols),
    }
}

const GHOSTTY_CURSOR_MAX_RECTS: usize = 4;

/// Minimum shared UI vertex queue capacity: every fixed cursor-overlay rect
/// emits six vertices, so a sparse/blank frame containing only a bar,
/// underline, or hollow-block cursor never reallocates this queue. Ordinary UI
/// text still shares the queue and may grow it.
const GHOSTTY_CURSOR_OVERLAY_MAX_VERTICES: usize = GHOSTTY_CURSOR_MAX_RECTS * 6;

fn new_ui_quads() -> Vec<Vertex> {
    Vec::with_capacity(GHOSTTY_CURSOR_OVERLAY_MAX_VERTICES)
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct GhosttyCursorRect {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

/// Inline, fixed-capacity cursor overlay rectangles. The draw path never
/// allocates; the largest shape (a four-sided hollow block) fills all slots.
#[derive(Debug, Clone, Copy, PartialEq)]
struct GhosttyCursorRects {
    rects: [GhosttyCursorRect; GHOSTTY_CURSOR_MAX_RECTS],
    len: usize,
}

impl GhosttyCursorRects {
    const EMPTY: Self = Self {
        rects: [GhosttyCursorRect {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        }; GHOSTTY_CURSOR_MAX_RECTS],
        len: 0,
    };

    fn with_one(rect: GhosttyCursorRect) -> Self {
        let mut rects = Self::EMPTY;
        rects.push(rect);
        rects
    }

    fn push(&mut self, rect: GhosttyCursorRect) {
        debug_assert!(self.len < GHOSTTY_CURSOR_MAX_RECTS);
        if let Some(slot) = self.rects.get_mut(self.len) {
            *slot = rect;
            self.len += 1;
        }
    }

    fn as_slice(&self) -> &[GhosttyCursorRect] {
        &self.rects[..self.len]
    }
}

#[derive(Debug, Clone, PartialEq)]
struct GhosttyCursorOverlayPlan {
    cursor_x: usize,
    cursor_y: usize,
    block: bool,
    overlays: GhosttyCursorRects,
}

fn ghostty_cursor_stroke_rects(
    left: f32,
    top: f32,
    cell_w: f32,
    cell_h: f32,
    shape: GhosttyCursorShape,
) -> GhosttyCursorRects {
    if cell_w <= 0.0 || cell_h <= 0.0 {
        return GhosttyCursorRects::EMPTY;
    }
    match shape {
        GhosttyCursorShape::Block => GhosttyCursorRects::EMPTY,
        GhosttyCursorShape::Bar => {
            let width = (cell_w / 8.0).floor().max(1.0).min(cell_w);
            GhosttyCursorRects::with_one(GhosttyCursorRect {
                x: left,
                y: top,
                width,
                height: cell_h,
            })
        }
        GhosttyCursorShape::Underline => {
            let height = (cell_h / 8.0).floor().max(1.0).min(cell_h);
            GhosttyCursorRects::with_one(GhosttyCursorRect {
                x: left,
                y: top + cell_h - height,
                width: cell_w,
                height,
            })
        }
        GhosttyCursorShape::HollowBlock => {
            let min_dim = cell_w.min(cell_h);
            let stroke = (min_dim / 8.0).floor().max(1.0).min(min_dim);
            if cell_w <= 2.0 * stroke || cell_h <= 2.0 * stroke {
                GhosttyCursorRects::with_one(GhosttyCursorRect {
                    x: left,
                    y: top,
                    width: cell_w,
                    height: cell_h,
                })
            } else {
                let inner_height = cell_h - 2.0 * stroke;
                let mut rects = GhosttyCursorRects::EMPTY;
                rects.push(GhosttyCursorRect {
                    x: left,
                    y: top,
                    width: cell_w,
                    height: stroke,
                });
                rects.push(GhosttyCursorRect {
                    x: left,
                    y: top + cell_h - stroke,
                    width: cell_w,
                    height: stroke,
                });
                rects.push(GhosttyCursorRect {
                    x: left,
                    y: top + stroke,
                    width: stroke,
                    height: inner_height,
                });
                rects.push(GhosttyCursorRect {
                    x: left + cell_w - stroke,
                    y: top + stroke,
                    width: stroke,
                    height: inner_height,
                });
                rects
            }
        }
    }
}

fn ghostty_cursor_overlay_plan(
    frame: &GhosttyRichFrame,
    draw_vp: Viewport,
    cell_px: (u32, u32),
    shape: GhosttyCursorShape,
) -> Option<GhosttyCursorOverlayPlan> {
    if !frame.cursor_visible
        || !frame.cursor_in_bounds()
        || cell_px.0 == 0
        || cell_px.1 == 0
        || draw_vp.cols == 0
        || draw_vp.rows == 0
    {
        return None;
    }
    if frame.cursor_x >= draw_vp.cols as usize || frame.cursor_y >= draw_vp.rows as usize {
        return None;
    }
    let cell = frame.cell(frame.cursor_x, frame.cursor_y)?;
    // Orphan wide pieces have no complete partner: fail safe instead of
    // drawing over a spacer or an incomplete wide lead.
    let has_wide_partner = if cell.wide == GhosttyCellWide::SpacerTail {
        frame.cursor_x > 0
            && frame
                .cell(frame.cursor_x - 1, frame.cursor_y)
                .map(|partner| partner.wide == GhosttyCellWide::Wide)
                .unwrap_or(false)
    } else if cell.wide == GhosttyCellWide::Wide {
        frame.cursor_x + 1 < frame.cols
            && frame
                .cell(frame.cursor_x + 1, frame.cursor_y)
                .map(|partner| partner.wide == GhosttyCellWide::SpacerTail)
                .unwrap_or(false)
    } else {
        true
    };
    if !has_wide_partner
        && (cell.wide == GhosttyCellWide::Wide || cell.wide == GhosttyCellWide::SpacerTail)
    {
        return None;
    }
    // Infer a validated two-cell wide cursor from the existing frame. A lead
    // cell is `Wide` with a `SpacerTail` partner; a tail cursor is the same
    // pair viewed from its second cell. Malformed or orphan pairs stay on the
    // safe non-wide path.
    let (lead_x, wide) = if cell.wide == GhosttyCellWide::Wide
        && frame.cursor_x + 1 < frame.cols
        && frame
            .cell(frame.cursor_x + 1, frame.cursor_y)
            .map(|partner| partner.wide == GhosttyCellWide::SpacerTail)
            .unwrap_or(false)
    {
        (frame.cursor_x, true)
    } else if cell.wide == GhosttyCellWide::SpacerTail
        && frame.cursor_x > 0
        && frame
            .cell(frame.cursor_x - 1, frame.cursor_y)
            .map(|partner| partner.wide == GhosttyCellWide::Wide)
            .unwrap_or(false)
    {
        (frame.cursor_x - 1, true)
    } else {
        (frame.cursor_x, false)
    };

    if wide {
        if lead_x + 1 >= frame.cols {
            return None;
        }
        if frame
            .cell(lead_x, frame.cursor_y)
            .map(|lead| lead.wide != GhosttyCellWide::Wide)
            .unwrap_or(true)
        {
            return None;
        }
        if frame
            .cell(lead_x + 1, frame.cursor_y)
            .map(|tail| tail.wide != GhosttyCellWide::SpacerTail)
            .unwrap_or(true)
        {
            return None;
        }
        if lead_x + 2 > frame.cols || lead_x + 2 > draw_vp.cols as usize {
            return None;
        }
    }

    if lead_x >= draw_vp.cols as usize || frame.cursor_y >= draw_vp.rows as usize {
        return None;
    }
    let cursor_x = u32::try_from(lead_x).ok()?;
    let cursor_y = u32::try_from(frame.cursor_y).ok()?;
    let (cx, cy) = viewport_cell_origin(draw_vp, cursor_x, cursor_y)?;
    let cell_w = cell_px.0 as f32;
    let cell_h = cell_px.1 as f32;
    let left = cx as f32 * cell_w;
    let top = cy as f32 * cell_h;
    let span_w = if wide { cell_w * 2.0 } else { cell_w };
    let block = if wide {
        shape == GhosttyCursorShape::Block
    } else {
        shape == GhosttyCursorShape::Block || cell.wide != GhosttyCellWide::Narrow
    };
    let overlays = if block {
        GhosttyCursorRects::EMPTY
    } else {
        ghostty_cursor_stroke_rects(left, top, span_w, cell_h, shape)
    };
    Some(GhosttyCursorOverlayPlan {
        cursor_x: lead_x,
        cursor_y: frame.cursor_y,
        block,
        overlays,
    })
}

fn ghostty_rich_text_style(
    cell: &GhosttyRichCell,
    font_size_px: f32,
    line_height_px: f32,
) -> UiTextStyle {
    UiTextStyle {
        size_px: font_size_px,
        line_height_px,
        weight: if cell.bold { 700 } else { 400 },
        ..crate::presentation::UI_BODY
    }
}

fn ui_text_baseline_px(row_top: f32, cell_h: f32, style: UiTextStyle) -> f32 {
    row_top + ((cell_h - style.line_height_px).max(0.0) * 0.5) + style.baseline_offset()
}

/// Bottom-visible-row status strip geometry: anchored to the terminal
/// viewport, clipped to both the viewport and the window cell grid.
pub fn search_status_viewport(
    vp: Viewport,
    window_cols: u32,
    window_rows: u32,
) -> Option<Viewport> {
    let clipped = clip_viewport_to_window(vp, window_cols, window_rows)?;
    let last_row = clipped.rows.checked_sub(1)?;
    let y = clipped.y.checked_add(last_row)?;
    Some(Viewport {
        x: clipped.x,
        y,
        cols: clipped.cols,
        rows: 1,
    })
}

impl Renderer {
    pub fn draw_ghostty_frame(&mut self, frame: &GhosttyFrame, vp: Viewport) {
        self.draw_ghostty_frame_with_search(frame, vp, None);
    }

    /// Compose one authoritative Ghostty frame with optional engine-neutral
    /// search highlights. Highlights are clipped to the viewport/window, keep
    /// glyphs readable, and stay below the native selection and cursor.
    pub fn draw_ghostty_frame_with_search(
        &mut self,
        frame: &GhosttyFrame,
        vp: Viewport,
        search: Option<&ViewportSearchOverlay>,
    ) {
        self.draw_ghostty_frame_with_search_and_background(frame, vp, search, GHOSTTY_DEFAULT_BG);
    }

    /// Compose one authoritative Ghostty frame using its current background
    /// (for example an OSC 11 override) for viewport fill, cursor ink and
    /// inverse-cell ink. Search and native-selection precedence, cursor
    /// precedence and viewport/window clipping are unchanged.
    pub fn draw_ghostty_frame_with_search_and_background(
        &mut self,
        frame: &GhosttyFrame,
        vp: Viewport,
        search: Option<&ViewportSearchOverlay>,
        background: Rgba,
    ) {
        self.quads.clear();
        self.ui_quads.clear();
        let (window_cols, window_rows) = self.window_cell_dimensions();
        let Some((draw_vp, background_fill)) =
            ghostty_background_fill_plan(vp, window_cols, window_rows, background)
        else {
            return;
        };
        let (cw, ch) = self.cell_px();
        let plan = SearchOverlayPlan::new(search, draw_vp);
        // Background fill.
        if let Some(slot) = self.bg_slot {
            for (cx, cy) in viewport_fill_iter(draw_vp) {
                self.quads.extend(cell_quad(
                    cx,
                    cy,
                    cw as f32,
                    ch as f32,
                    (slot.x, slot.y),
                    self.atlas_size,
                    background_fill,
                ));
            }
        }
        let cursor_visible = frame.cursor_visible
            && frame.cursor_in_bounds()
            && frame.cursor_x < draw_vp.cols as usize
            && frame.cursor_y < draw_vp.rows as usize;
        let max_y = frame.rows.min(draw_vp.rows as usize);
        let max_x = frame.cols.min(draw_vp.cols as usize);
        for y in 0..max_y {
            for x in 0..max_x {
                // A frame must describe its own buffer; a short one draws
                // nothing rather than indexing out of range.
                let Some(cell) = frame.cell(x, y) else {
                    continue;
                };
                let Some((cx, cy)) = viewport_cell_origin(draw_vp, x as u32, y as u32) else {
                    continue;
                };
                let cursor_here = cursor_visible && x == frame.cursor_x && y == frame.cursor_y;
                let mark = plan.mark_at(y as u32, x as u32);
                let layers = ghostty_cell_layers(cell, cursor_here, mark, background);
                if let Some(fill) = layers.fill {
                    if let Some(slot) = self.bg_slot {
                        self.quads.extend(cell_quad(
                            cx,
                            cy,
                            cw as f32,
                            ch as f32,
                            (slot.x, slot.y),
                            self.atlas_size,
                            fill,
                        ));
                    }
                }
                if layers.draw_glyph {
                    self.draw_text_row(
                        draw_vp,
                        y as u32,
                        x as u32,
                        &cell.ch.to_string(),
                        layers.ink,
                    );
                }
            }
        }
    }

    /// Compose one authoritative Ghostty rich frame with optional
    /// engine-neutral search highlights. Every physical cell keeps its fills,
    /// highlights and cursor; wide leads draw one cluster in a two-cell
    /// region and spacer head/tail cells never draw a glyph.
    pub fn draw_ghostty_rich_frame_with_search_and_background(
        &mut self,
        frame: &GhosttyRichFrame,
        vp: Viewport,
        search: Option<&ViewportSearchOverlay>,
        background: Rgba,
    ) {
        self.draw_ghostty_rich_frame_with_search_background_and_cursor_shape(
            frame,
            vp,
            search,
            background,
            GhosttyCursorShape::Block,
        );
    }

    /// Shape-aware rich-frame draw path. Block keeps the existing fill and
    /// inverted ink; non-block shapes overlay bounded cell-clipped strokes on
    /// top of normal cell fill, selection/search styling and glyph ink.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_ghostty_rich_frame_with_search_background_and_cursor_shape(
        &mut self,
        frame: &GhosttyRichFrame,
        vp: Viewport,
        search: Option<&ViewportSearchOverlay>,
        background: Rgba,
        cursor_shape: GhosttyCursorShape,
    ) {
        self.quads.clear();
        self.ui_quads.clear();
        let (window_cols, window_rows) = self.window_cell_dimensions();
        let Some((draw_vp, background_fill)) =
            ghostty_background_fill_plan(vp, window_cols, window_rows, background)
        else {
            return;
        };
        let (cw, ch) = self.cell_px();
        let plan = SearchOverlayPlan::new(search, draw_vp);
        if let Some(slot) = self.bg_slot {
            for (cx, cy) in viewport_fill_iter(draw_vp) {
                self.quads.extend(cell_quad(
                    cx,
                    cy,
                    cw as f32,
                    ch as f32,
                    (slot.x, slot.y),
                    self.atlas_size,
                    background_fill,
                ));
            }
        }
        let cursor_plan = ghostty_cursor_overlay_plan(frame, draw_vp, (cw, ch), cursor_shape);
        let max_y = frame.rows.min(draw_vp.rows as usize);
        let max_x = frame.cols.min(draw_vp.cols as usize);
        for y in 0..max_y {
            for x in 0..max_x {
                let Some(cell) = frame.cell(x, y) else {
                    continue;
                };
                let Some((cx, cy)) = viewport_cell_origin(draw_vp, x as u32, y as u32) else {
                    continue;
                };
                let cursor_wide = cursor_plan.as_ref().is_some_and(|plan| {
                    plan.cursor_x + 1 < frame.cols
                        && frame
                            .cell(plan.cursor_x, plan.cursor_y)
                            .map(|lead| lead.wide == GhosttyCellWide::Wide)
                            .unwrap_or(false)
                        && frame
                            .cell(plan.cursor_x + 1, plan.cursor_y)
                            .map(|tail| tail.wide == GhosttyCellWide::SpacerTail)
                            .unwrap_or(false)
                });
                let block_cursor_here = cursor_plan.as_ref().is_some_and(|plan| {
                    plan.block
                        && plan.cursor_y == y
                        && (x == plan.cursor_x || (cursor_wide && x == plan.cursor_x + 1))
                });
                let mark = plan.mark_at(y as u32, x as u32);
                let cell_plan = ghostty_rich_cell_plan(
                    cell,
                    x,
                    draw_vp.cols as usize,
                    block_cursor_here,
                    mark,
                    background,
                );
                if let Some(fill) = cell_plan.fill {
                    if let Some(slot) = self.bg_slot {
                        self.quads.extend(cell_quad(
                            cx,
                            cy,
                            cw as f32,
                            ch as f32,
                            (slot.x, slot.y),
                            self.atlas_size,
                            fill,
                        ));
                    }
                }
                self.draw_ghostty_rich_cell_glyph(draw_vp, y as u32, x as u32, cell, cell_plan);
            }
        }
        if let Some(cursor_plan) = &cursor_plan {
            if !cursor_plan.block {
                self.draw_ghostty_cursor_overlays(
                    cursor_plan.overlays.as_slice(),
                    GHOSTTY_CURSOR_RGBA,
                );
            }
        }
    }

    fn draw_ghostty_cursor_overlays(&mut self, overlays: &[GhosttyCursorRect], color: Rgba) {
        let Some(slot) = self.ui_atlas.solid_slot else {
            return;
        };
        let uv = [
            (slot.x as f32 + 0.5) / self.ui_atlas_size.0 as f32,
            (slot.y as f32 + 0.5) / self.ui_atlas_size.1 as f32,
        ];
        for rect in overlays {
            let x1 = rect.x + rect.width;
            let y1 = rect.y + rect.height;
            if !(rect.width > 0.0
                && rect.height > 0.0
                && rect.x.is_finite()
                && rect.y.is_finite()
                && x1.is_finite()
                && y1.is_finite())
            {
                continue;
            }
            self.ui_quads
                .extend(solid_rect_px(rect.x, rect.y, x1, y1, uv, color));
        }
    }

    /// Bounded status strip anchored to the terminal viewport's visible bottom
    /// row. It is clipped to the viewport and window and never uses terminal
    /// cells or observer cursor geometry.
    pub fn draw_search_status(&mut self, vp: Viewport, text: &str) {
        let (window_cols, window_rows) = self.window_cell_dimensions();
        let Some(status_vp) = search_status_viewport(vp, window_cols, window_rows) else {
            return;
        };
        if !viewport_fill_allowed(status_vp.cols, status_vp.rows) {
            return;
        }
        self.draw_fill(status_vp, PANEL_BG);
        self.draw_text_row(status_vp, 0, 0, text, PANEL_TEXT);
    }
}
/// Map a terminal cell color to linear display RGB.
/// M0 palette: classic 16 ANSI colors picked as sRGB display values and
/// converted to linear (the swapchain is an sRGB format); Rgb passes
/// through the same conversion. Bold lifts 0-7 to bright 8-15.
pub fn term_color(color: zet_term::Color, bold: bool) -> Rgba {
    const PALETTE: [(f32, f32, f32); 16] = [
        (0.10, 0.10, 0.10), // 0 black
        (0.80, 0.20, 0.20), // 1 red
        (0.20, 0.70, 0.20), // 2 green
        (0.80, 0.70, 0.20), // 3 yellow
        (0.25, 0.40, 0.90), // 4 blue
        (0.70, 0.30, 0.80), // 5 magenta
        (0.20, 0.75, 0.80), // 6 cyan
        (0.85, 0.85, 0.85), // 7 white
        (0.40, 0.40, 0.40), // 8 bright black
        (1.00, 0.35, 0.35), // 9 bright red
        (0.35, 0.95, 0.35), // 10 bright green
        (1.00, 0.90, 0.40), // 11 bright yellow
        (0.45, 0.60, 1.00), // 12 bright blue
        (0.90, 0.50, 1.00), // 13 bright magenta
        (0.40, 0.95, 1.00), // 14 bright cyan
        (1.00, 1.00, 1.00), // 15 bright white
    ];
    match color {
        zet_term::Color::Default => Rgba::WHITE,
        zet_term::Color::Indexed(i) => {
            let i = if bold && i < 8 { i + 8 } else { i };
            let (r, g, b) = if i < 16 {
                PALETTE[i as usize]
            } else if i < 232 {
                let cube = i - 16;
                let b = cube % 6;
                let g = (cube / 6) % 6;
                let r = cube / 36;
                let level = |v: u8| {
                    if v == 0 {
                        0.0
                    } else {
                        (95.0 + f32::from(v - 1) * 40.0) / 255.0
                    }
                };
                (level(r), level(g), level(b))
            } else {
                let gray = (8.0 + f32::from(i - 232) * 10.0) / 255.0;
                (gray, gray, gray)
            };
            Rgba::srgb(r, g, b)
        }
        zet_term::Color::Rgb(r, g, b) => {
            Rgba::srgb(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0)
        }
    }
}

/// A cell-aligned rectangle in the window grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Viewport {
    pub x: u32,
    pub y: u32,
    pub cols: u32,
    pub rows: u32,
}

/// Conservative upper bound for cells staged by one chrome primitive.
pub const MAX_RENDERABLE_VIEWPORT_DIMENSION: u32 = 100_000;
/// Conservative upper bound for cells staged by one chrome primitive.
pub const MAX_RENDERABLE_VIEWPORT_CELLS: usize = 1_000_000;
/// Conservative upper bound for one vertical rule.
pub const MAX_RENDERABLE_RULE_ROWS: usize = 100_000;

pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    bg: wgpu::Color,
    pipeline: wgpu::RenderPipeline,
    uniform_buf: wgpu::Buffer,
    uniform_group: wgpu::BindGroup,
    text_group: wgpu::BindGroup,
    ui_text_group: wgpu::BindGroup,
    shaper: Shaper,
    cell_w: f32,
    cell_h: f32,
    atlas_alloc: Atlas,
    atlas_tex: wgpu::Texture,
    atlas_size: (u32, u32),
    coverage: HashMap<char, Vec<(i32, i32, u8)>>,
    slots: HashMap<char, Slot>,
    bg_slot: Option<Slot>,
    quads: Vec<Vertex>,
    ui_atlas_tex: wgpu::Texture,
    ui_atlas_size: (u32, u32),
    ui_atlas: UiAtlasState,
    ui_quads: Vec<Vertex>,
    perf: Option<PerfAccount>,
}

impl Renderer {
    pub async fn new(window: Arc<Window>) -> Result<Self, InitError> {
        crate::perf_mark("renderer_new");
        let size = window.inner_size();
        crate::perf_mark("instance_start");
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        crate::perf_mark("instance_done");

        crate::perf_mark("surface_create_start");
        let surface = instance
            .create_surface(window)
            .map_err(InitError::Surface)?;
        crate::perf_mark("surface_create_done");

        crate::perf_mark("adapter_request_start");
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
                ..Default::default()
            })
            .await
            .map_err(|_| InitError::NoAdapter)?;
        crate::perf_mark("adapter_request_done");
        crate::perf_mark("wgpu_adapter");
        {
            let info = adapter.get_info();
            crate::perf_mark("backend");
            if std::env::var_os("ZET_PERF").is_some() {
                eprintln!("perf: backend={:?} device={}", info.backend, info.device);
            }
        }
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor::default())
            .await
            .map_err(InitError::Device)?;
        crate::perf_mark("wgpu_device");
        crate::perf_mark("surface_config_start");
        let config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .ok_or(InitError::NoSurfaceConfig)?;
        surface.configure(&device, &config);
        crate::perf_mark("surface_config_done");
        eprintln!(
            "zet-gpu: format={:?} present={:?} {}x{}",
            config.format, config.present_mode, config.width, config.height
        );

        crate::perf_mark("shaper_new_start");
        let shaper = Shaper::new(16.0);
        crate::perf_mark("shaper_new_done");
        crate::perf_mark("font_system");
        let (cw, ch) = shaper.cell_px();
        let (cell_w, cell_h) = (cw as f32, ch as f32);
        let atlas_w = ATLAS_COLS * cw;
        let atlas_h = ATLAS_ROWS * ch;
        let atlas_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("zet-atlas"),
            size: wgpu::Extent3d {
                width: atlas_w,
                height: atlas_h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let ui_atlas_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("zet-ui-atlas"),
            size: wgpu::Extent3d {
                width: UI_ATLAS_WIDTH,
                height: UI_ATLAS_HEIGHT,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });

        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("zet-uniform"),
            size: 8,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let uniform_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("zet-uniform-layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let uniform_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("zet-uniform-group"),
            layout: &uniform_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buf.as_entire_binding(),
            }],
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("zet-atlas-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let atlas_view = atlas_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let ui_atlas_view = ui_atlas_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let text_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("zet-text-layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let text_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("zet-text-group"),
            layout: &text_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&atlas_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });
        let ui_text_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("zet-ui-text-group"),
            layout: &text_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&ui_atlas_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("zet-text-shader"),
            source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(SHADER)),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("zet-pipeline-layout"),
            bind_group_layouts: &[Some(&uniform_layout), Some(&text_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("zet-text-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: 32,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &Vertex::LAYOUT,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: config.format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        crate::perf_mark("pipeline");

        let mut renderer = Renderer {
            surface,
            device,
            queue,
            config,
            bg: wgpu::Color {
                r: APERTURE_INSTRUMENT.space.r as f64,
                g: APERTURE_INSTRUMENT.space.g as f64,
                b: APERTURE_INSTRUMENT.space.b as f64,
                a: 1.0,
            },
            pipeline,
            uniform_buf,
            uniform_group,
            text_group,
            ui_text_group,
            shaper,
            cell_w,
            cell_h,
            atlas_alloc: Atlas::new(ATLAS_COLS, ATLAS_ROWS, cw, ch),
            atlas_tex,
            atlas_size: (atlas_w, atlas_h),
            coverage: HashMap::new(),
            slots: HashMap::new(),
            bg_slot: None,
            quads: Vec::new(),
            ui_atlas_tex,
            ui_atlas_size: (UI_ATLAS_WIDTH, UI_ATLAS_HEIGHT),
            ui_atlas: UiAtlasState::new(UI_ATLAS_WIDTH, UI_ATLAS_HEIGHT),
            ui_quads: new_ui_quads(),
            perf: None,
        };
        renderer.write_uniform(size.width.max(1), size.height.max(1));
        // Reserve the first atlas slot as a solid-white texel for bg fills.
        if let Some(slot) = renderer.atlas_alloc.alloc() {
            let (cw, ch) = (renderer.cell_w as u32, renderer.cell_h as u32);
            renderer.write_slot(&slot, &vec![255u8; cw as usize * ch as usize * 4], cw, ch);
            renderer.bg_slot = Some(slot);
        }
        if let Some(slot) = renderer.ui_atlas.reserve_solid() {
            renderer.write_ui_solid(slot);
        }
        Ok(renderer)
    }

    fn write_uniform(&self, width: u32, height: u32) {
        let data = [width as f32, height as f32];
        self.queue
            .write_buffer(&self.uniform_buf, 0, bytemuck::cast_slice(&data));
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        self.config.width = width.max(1);
        self.config.height = height.max(1);
        self.surface.configure(&self.device, &self.config);
        self.write_uniform(self.config.width, self.config.height);
    }

    pub fn cell_px(&self) -> (u32, u32) {
        (self.cell_w as u32, self.cell_h as u32)
    }

    /// Opt in to fixed-size ZET_PERF rendering-efficiency accounting. The
    /// disabled state leaves `perf` as `None`: no counters, clock reads,
    /// allocations, or logging happen in the existing draw/render path.
    pub fn set_perf_enabled(&mut self, enabled: bool) {
        self.perf = account_if_enabled(enabled);
    }

    pub fn note_needs_draw_request(&mut self) {
        if let Some(perf) = self.perf.as_mut() {
            perf.record_needs_draw_request();
        }
    }

    pub fn note_heartbeat_only_request(&mut self) {
        if let Some(perf) = self.perf.as_mut() {
            perf.record_heartbeat_only_request();
        }
    }

    /// Configured default terminal colors as 8-bit RGB triples.
    pub fn default_colors(&self) -> ((u8, u8, u8), (u8, u8, u8)) {
        (
            (255, 255, 255),
            (
                (self.bg.r * 255.0).round() as u8,
                (self.bg.g * 255.0).round() as u8,
                (self.bg.b * 255.0).round() as u8,
            ),
        )
    }

    fn slot_for(&mut self, c: char) -> Option<Slot> {
        if let Some(slot) = lookup_cached(
            &self.slots,
            &c,
            self.perf.as_mut(),
            CacheKind::TerminalGlyphSlot,
        ) {
            return Some(slot);
        }
        let cov = self.coverage.entry(c).or_insert_with(|| {
            let shaped = self.shaper.shape_line(&c.to_string());
            shaped
                .into_iter()
                .next()
                .map(|g| g.pixels)
                .unwrap_or_default()
        });
        if cov.is_empty() {
            return None;
        }
        let slot = match self.atlas_alloc.alloc() {
            Some(s) => s,
            None => {
                // Atlas full: reset and start over (LRU is a follow-up).
                if let Some(perf) = &mut self.perf {
                    perf.record_terminal_atlas_reset();
                }
                self.atlas_alloc = Atlas::new(
                    ATLAS_COLS,
                    ATLAS_ROWS,
                    self.cell_w as u32,
                    self.cell_h as u32,
                );
                self.slots.clear();
                self.atlas_alloc.alloc()?
            }
        };
        let (cw, ch) = (self.cell_w as u32, self.cell_h as u32);
        let ascent = self.shaper.ascent_px();
        let rgba = crate::text::blit(cov, ascent, cw, ch, self.shaper.left_pad());
        self.write_slot(&slot, &rgba, cw, ch);
        self.slots.insert(c, slot);
        Some(slot)
    }

    fn write_slot(&mut self, slot: &Slot, rgba: &[u8], cw: u32, ch: u32) {
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.atlas_tex,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: slot.x,
                    y: slot.y,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(cw * 4),
                rows_per_image: Some(ch),
            },
            wgpu::Extent3d {
                width: cw,
                height: ch,
                depth_or_array_layers: 1,
            },
        );
        if let Some(perf) = &mut self.perf {
            perf.record_terminal_texture_payload(rgba);
        }
    }

    fn write_ui_glyph(&mut self, slot: Slot, raster: &crate::text::UiGlyphRaster) {
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.ui_atlas_tex,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: slot.x,
                    y: slot.y,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            &raster.pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(raster.width.saturating_mul(4)),
                rows_per_image: Some(raster.height),
            },
            wgpu::Extent3d {
                width: raster.width,
                height: raster.height,
                depth_or_array_layers: 1,
            },
        );
        if let Some(perf) = &mut self.perf {
            perf.record_ui_texture_payload(&raster.pixels);
        }
    }

    fn write_ui_solid(&mut self, slot: Slot) {
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.ui_atlas_tex,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: slot.x,
                    y: slot.y,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            &[255u8; 4],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
    }

    fn ui_glyph(&mut self, character: char, style: UiTextStyle) -> UiGlyph {
        let key = UiGlyphKey {
            character,
            size_bits: style.size_px.to_bits(),
            line_height_bits: style.line_height_px.to_bits(),
            weight: style.weight,
            family: style.family,
        };
        if let Some(glyph) = lookup_cached(
            &self.ui_atlas.glyphs,
            &key,
            self.perf.as_mut(),
            CacheKind::UiScalar,
        ) {
            return glyph;
        }

        let raster = self.shaper.rasterize_ui_glyph(
            character,
            style.size_px,
            style.line_height_px,
            style.weight,
            style.family,
        );
        let glyph = self.stage_ui_raster(&raster);
        persist_ui_glyph(&mut self.ui_atlas.glyphs, key, glyph);
        glyph
    }

    fn stage_ui_raster(&mut self, raster: &crate::text::UiGlyphRaster) -> UiGlyph {
        let glyph = self.ui_atlas.stage_raster(raster);
        if let Some(slot) = glyph.slot {
            self.write_ui_glyph(slot, raster);
        }
        glyph
    }

    fn ui_cluster_glyph(&mut self, cluster: &str, style: UiTextStyle) -> UiGlyph {
        let key = ui_cluster_key(cluster, style);
        if let Some(glyph) = lookup_cached(
            &self.ui_atlas.clusters,
            &key,
            self.perf.as_mut(),
            CacheKind::UiCluster,
        ) {
            return glyph;
        }

        let raster = self.shaper.rasterize_ui_cluster(
            cluster,
            style.size_px,
            style.line_height_px,
            style.weight,
            style.family,
        );
        let glyph = self.stage_ui_raster(&raster);
        persist_ui_cluster_glyph(&mut self.ui_atlas.clusters, key, glyph);
        glyph
    }

    /// Stage one shaped UI grapheme cluster at pixel coordinates as a single
    /// composite mask quad. Rich Ghostty rendering uses this instead of the
    /// scalar-character UI path so combining marks and multi-glyph sequences
    /// keep their single shaping run.
    fn draw_ui_cluster_px(
        &mut self,
        x: f32,
        baseline: f32,
        cluster: &str,
        style: UiTextStyle,
        ink: Rgba,
        max_width: Option<u32>,
    ) -> u32 {
        let mut pen_x = x;
        let start_x = x;
        if max_width.is_some_and(|width| pen_x - start_x >= width as f32) {
            return 0;
        }
        let glyph = self.ui_cluster_glyph(cluster, style);
        if let Some(quad) = clip_ui_cluster_quad(start_x, baseline, glyph, max_width) {
            self.ui_quads
                .extend(ui_cluster_quad_vertices(quad, self.ui_atlas_size, ink));
        }
        pen_x += glyph.advance.max(0.0) + style.tracking_px;
        (pen_x - start_x).max(0.0).round() as u32
    }

    /// Stage native application text at pixel coordinates. This is a separate
    /// atlas and vertex stream from the terminal grid, so chrome can choose
    /// its own font size, weight, family, tracking, and clipping width.
    pub fn draw_ui_text_px(
        &mut self,
        x: f32,
        baseline: f32,
        text: &str,
        style: UiTextStyle,
        ink: Rgba,
        max_width: Option<u32>,
    ) -> u32 {
        let mut pen_x = x;
        let start_x = x;
        for character in text.chars() {
            if character == '\n' || character == '\r' || character == '\t' {
                continue;
            }
            let glyph = self.ui_glyph(character, style);
            if max_width.is_some_and(|width| pen_x - start_x >= width as f32) {
                break;
            }
            if let Some(slot) = glyph.slot {
                let width = slot.w;
                let height = slot.h;
                self.ui_quads.extend(textured_rect_px(
                    pen_x + glyph.offset_x as f32,
                    baseline + glyph.offset_y as f32,
                    width,
                    height,
                    (slot.x, slot.y, slot.w, slot.h),
                    self.ui_atlas_size,
                    ink,
                ));
            }
            pen_x += glyph.advance.max(0.0) + style.tracking_px;
        }
        (pen_x - start_x).max(0.0).round() as u32
    }

    /// Measure a native UI text run in pixels without staging quads.
    pub fn measure_ui_text_px(&mut self, text: &str, style: UiTextStyle) -> u32 {
        let mut pen_x = 0.0f32;
        let start_x = 0.0f32;
        for character in text.chars() {
            if character == '\n' || character == '\r' || character == '\t' {
                continue;
            }
            let glyph = self.ui_glyph(character, style);
            pen_x += glyph.advance.max(0.0) + style.tracking_px;
        }
        (pen_x - start_x).max(0.0).round() as u32
    }

    /// Stage terminal grid cells as textured quads for the next render().
    /// M0: one glyph per cell; CJK/combining alignment is a follow-up.
    /// The cursor cell is drawn inverted (block cursor); mouse-selected
    /// cells draw in selection tint (absolute rows via scrollback).
    pub fn draw_terminal(
        &mut self,
        term: &zet_term::Terminal,
        cols: usize,
        rows: usize,
        sel: Option<crate::selection::Selection>,
        y_off: u32,
    ) {
        let vp = Viewport {
            x: 0,
            y: y_off,
            cols: cols as u32,
            rows: rows as u32,
        };
        self.draw_terminal_in(term, vp, sel);
    }

    /// Generalised terminal draw into a cell-aligned viewport. The viewport
    /// origin is applied exactly once and drawing is clipped to its bounds.
    pub fn draw_terminal_in(
        &mut self,
        term: &zet_term::Terminal,
        vp: Viewport,
        sel: Option<crate::selection::Selection>,
    ) {
        self.quads.clear();
        self.ui_quads.clear();
        let (cur_x, cur_y) = term.cursor();
        let show_cursor = term.cursor_visible() && term.view_offset() == 0;
        let sb = term.visible_base();
        for vy in 0..vp.rows as usize {
            if vy >= term.rows() {
                break;
            }
            let line: Vec<char> = term.visible_line_text(vy).chars().collect();
            for (vx, &c) in line.iter().enumerate().take(vp.cols as usize) {
                let cell = term.visible_cell(vx, vy);
                let fg = cell.map(|cell| cell.fg).unwrap_or_default();
                let bg = cell.map(|cell| cell.bg).unwrap_or_default();
                let bold = cell.map(|cell| cell.bold).unwrap_or(false);
                let reverse = cell.map(|cell| cell.reverse).unwrap_or(false);
                let cursor_here = show_cursor && vx == cur_x && vy == cur_y;
                let selected = sel.as_ref().is_some_and(|s| s.contains(vx, sb + vy));
                if bg != zet_term::Color::Default || cursor_here || selected || reverse {
                    let fill = if cursor_here {
                        match fg {
                            zet_term::Color::Default => Rgba::WHITE,
                            _ => term_color(fg, bold),
                        }
                    } else if selected {
                        SEL_RGBA
                    } else if reverse {
                        term_color(fg, bold)
                    } else {
                        term_color(bg, false)
                    };
                    if let Some(bg_slot) = self.bg_slot {
                        if let Some((cx, cy)) = viewport_cell_origin(vp, vx as u32, vy as u32) {
                            self.quads.extend(cell_quad(
                                cx,
                                cy,
                                self.cell_w,
                                self.cell_h,
                                (bg_slot.x, bg_slot.y),
                                self.atlas_size,
                                fill,
                            ));
                        }
                    }
                }
                if c == ' ' {
                    continue;
                }
                let ink = if cursor_here {
                    match bg {
                        zet_term::Color::Default => BG_RGBA,
                        _ => term_color(bg, false),
                    }
                } else if selected {
                    Rgba::WHITE
                } else if reverse {
                    match bg {
                        zet_term::Color::Default => Rgba::rgb(0.0, 0.0, 0.0),
                        _ => term_color(bg, false),
                    }
                } else {
                    term_color(fg, bold)
                };
                let Some(slot) = self.slot_for(c) else {
                    continue;
                };
                if let Some((cx, cy)) = viewport_cell_origin(vp, vx as u32, vy as u32) {
                    self.quads.extend(cell_quad(
                        cx,
                        cy,
                        self.cell_w,
                        self.cell_h,
                        (slot.x, slot.y),
                        self.atlas_size,
                        ink,
                    ));
                }
            }
        }
    }

    /// Tab bar on row 0: equal segments, active lifted + white ink,
    /// inactive dim. Labels pre-truncated by the caller; overlong text
    /// clips at the grid edge.
    ///
    /// With a zero-width rail this is byte-identical to the historical
    /// full-window tab bar. With a nonzero rail, tab controls occupy only
    /// the drawable strip `[rail_cols, cols)` so rail pixels are never
    /// painted as tab controls and every tab with a nonempty strip has a
    /// reachable hit region.
    pub fn draw_tabbar(&mut self, labels: &[String], active: usize, cols: usize) {
        self.draw_tabbar_with_rail(labels, active, cols, 0);
    }

    /// Paint only the native tab surface at an arbitrary grid row. Text is
    /// deliberately omitted: the application chrome uses the independent
    /// pixel UI text stream for variable-size labels.
    pub fn draw_tabbar_surface_at(
        &mut self,
        active: usize,
        tab_count: usize,
        cols: usize,
        rail_cols: usize,
        row: usize,
    ) {
        let n = tab_count.max(1);
        let segments = crate::selection::tabbar_segments(cols, rail_cols, n);
        for x in 0..cols {
            let seg = crate::selection::tabbar_segment_for_x(x, rail_cols, cols, n);
            let is_active = seg == Some(active);
            let seg_start = seg.and_then(|s| segments.get(s)).map(|(start, _)| *start);
            let is_seg_start = seg_start == Some(x);
            let fill = if is_seg_start {
                if is_active {
                    TAB_ACTIVE_ACCENT
                } else {
                    TAB_SEPARATOR
                }
            } else if is_active {
                TAB_ACTIVE_BG
            } else {
                TABBAR_BG
            };
            if let Some(bg_slot) = self.bg_slot {
                self.quads.extend(cell_quad(
                    x as u32,
                    row as u32,
                    self.cell_w,
                    self.cell_h,
                    (bg_slot.x, bg_slot.y),
                    self.atlas_size,
                    fill,
                ));
            }
        }
        if let Some((start, end)) = segments.get(active) {
            let (cw, ch) = (self.cell_w as u32, self.cell_h as u32);
            let x = (*start as u32).saturating_mul(cw);
            let width = end.saturating_sub(*start) as u32 * cw;
            if width > 0 {
                self.draw_rect_px(
                    x,
                    (row as u32)
                        .saturating_add(1)
                        .saturating_mul(ch)
                        .saturating_sub(2),
                    width,
                    2,
                    PANEL_CYAN,
                );
            }
        }
    }

    /// Tab bar variant with an excluded leading rail region.
    pub fn draw_tabbar_with_rail(
        &mut self,
        labels: &[String],
        active: usize,
        cols: usize,
        rail_cols: usize,
    ) {
        let n = labels.len().max(1);
        let segments = crate::selection::tabbar_segments(cols, rail_cols, n);
        for x in 0..cols {
            let seg = crate::selection::tabbar_segment_for_x(x, rail_cols, cols, n);
            let is_active = seg == Some(active);
            let seg_start = seg.and_then(|s| segments.get(s)).map(|(start, _)| *start);
            let is_seg_start = seg_start == Some(x);
            let fill = if is_seg_start {
                if is_active {
                    TAB_ACTIVE_ACCENT
                } else {
                    TAB_SEPARATOR
                }
            } else if is_active {
                TAB_ACTIVE_BG
            } else {
                TABBAR_BG
            };
            if let Some(bg_slot) = self.bg_slot {
                self.quads.extend(cell_quad(
                    x as u32,
                    0,
                    self.cell_w,
                    self.cell_h,
                    (bg_slot.x, bg_slot.y),
                    self.atlas_size,
                    fill,
                ));
            }
            let Some(seg) = seg else {
                continue;
            };
            let (start, _) = segments[seg];
            let lx = x - start;
            // The label carries one leading padding cell. That cell is the
            // segment's accent/separator block, so text starts at lx == 1.
            if lx == 0 {
                continue;
            }
            let text: Vec<char> = labels
                .get(seg)
                .map(|s| s.chars().collect())
                .unwrap_or_default();
            if lx < text.len() {
                let c = text[lx];
                if c != ' ' {
                    if let Some(slot) = self.slot_for(c) {
                        self.quads.extend(cell_quad(
                            x as u32,
                            0,
                            self.cell_w,
                            self.cell_h,
                            (slot.x, slot.y),
                            self.atlas_size,
                            if is_active {
                                Rgba::WHITE
                            } else {
                                TAB_INACTIVE_INK
                            },
                        ));
                    }
                }
            }
        }
    }

    /// Search hits over the visible grid: absolute (row, col, len)
    /// triples mapped through the current view; current hit orange,
    /// the rest amber. Follows the selection precedent (fill quad +
    /// re-inked glyph so text stays readable).
    pub fn draw_search(
        &mut self,
        term: &zet_term::Terminal,
        matches: &[(usize, usize, usize)],
        current: usize,
        vp: Viewport,
    ) {
        let sb = term.visible_base();
        let rows = term.rows();
        for (k, &(abs, col, len)) in matches.iter().enumerate() {
            let fill = if k == current {
                SEARCH_CUR_RGBA
            } else {
                SEARCH_RGBA
            };
            let line_row = abs as isize - sb as isize;
            if line_row < 0 || line_row as usize >= rows {
                continue;
            }
            let line: Vec<char> = term.visible_line_text(line_row as usize).chars().collect();
            for dx in 0..len {
                let x = col + dx;
                if x >= line.len() {
                    break;
                }
                let Some((cell_x, cell_y)) = viewport_search_cell(vp, abs, x, sb, rows) else {
                    // Keep scanning within the same hit only if it can still
                    // fit later columns; viewport_search_cell already clips.
                    if x as u32 >= vp.cols {
                        break;
                    }
                    continue;
                };
                if let Some(bg_slot) = self.bg_slot {
                    self.quads.extend(cell_quad(
                        cell_x,
                        cell_y,
                        self.cell_w,
                        self.cell_h,
                        (bg_slot.x, bg_slot.y),
                        self.atlas_size,
                        fill,
                    ));
                }
                let c = line[x];
                if c != ' ' {
                    if let Some(slot) = self.slot_for(c) {
                        self.quads.extend(cell_quad(
                            cell_x,
                            cell_y,
                            self.cell_w,
                            self.cell_h,
                            (slot.x, slot.y),
                            self.atlas_size,
                            Rgba::WHITE,
                        ));
                    }
                }
            }
        }
    }

    /// Ghost autocomplete suffix, dimmed, starting at (row, col) — the
    /// remainder of a suggestion after the typed prefix. Spaces advance
    /// without quads (matching draw_terminal). Wraps across rows so long
    /// previews and notices stay visible instead of clipping.
    pub fn draw_ghost(&mut self, vp: Viewport, row: usize, col: usize, text: &str) {
        for (x, y, c) in viewport_ghost_cells(vp, row, col, text) {
            if c != ' ' {
                if let Some(slot) = self.slot_for(c) {
                    self.quads.extend(cell_quad(
                        x,
                        y,
                        self.cell_w,
                        self.cell_h,
                        (slot.x, slot.y),
                        self.atlas_size,
                        GHOST_RGBA,
                    ));
                }
            }
        }
    }
    /// Solid, cell-aligned rectangle covering every cell of `vp`.
    /// Appends to the current quad buffer; it never clears terminal
    /// geometry. Uses the existing solid atlas texel.
    pub fn draw_fill(&mut self, vp: Viewport, color: Rgba) {
        let Some(bg_slot) = self.bg_slot else {
            return;
        };
        let (window_cols, window_rows) = self.window_cell_dimensions();
        let Some(clipped) = clip_viewport_to_window(vp, window_cols, window_rows) else {
            return;
        };
        for (cx, cy) in viewport_fill_iter(clipped) {
            self.quads.extend(cell_quad(
                cx,
                cy,
                self.cell_w,
                self.cell_h,
                (bg_slot.x, bg_slot.y),
                self.atlas_size,
                color,
            ));
        }
    }

    /// One row of application text at (`vp.x + col`, `vp.y + row`). The
    /// historical API is retained for callers that already express chrome
    /// geometry in cells, but the glyphs now enter the independent pixel UI
    /// stream rather than the terminal cell atlas.
    /// Newline and other control characters are non-rendering: they still
    /// consume one column in `viewport_text_cells`, but never reach
    /// `slot_for`, so a multi-line string stays on one row with gaps.
    pub fn draw_text_row(&mut self, vp: Viewport, row: u32, col: u32, text: &str, ink: Rgba) {
        self.draw_text_row_width(vp, row, col, text, ink, u32::MAX);
    }

    fn text_row_draw_geometry(
        &self,
        vp: Viewport,
        row: u32,
        col: u32,
        max_cells: u32,
        style: UiTextStyle,
    ) -> Option<(f32, f32, u32)> {
        if row >= vp.rows || col >= vp.cols {
            return None;
        }
        let (window_cols, window_rows) = self.window_cell_dimensions();
        let clipped = clip_viewport_to_window(vp, window_cols, window_rows)?;
        if row >= clipped.rows || col >= clipped.cols || max_cells == 0 {
            return None;
        }
        let x = (clipped.x + col) as f32 * self.cell_w;
        let row_top = (clipped.y + row) as f32 * self.cell_h;
        let baseline = ui_text_baseline_px(row_top, self.cell_h, style);
        let max_width = clipped
            .cols
            .saturating_sub(col)
            .min(max_cells)
            .saturating_mul(self.cell_w as u32);
        Some((x, baseline, max_width))
    }

    fn draw_text_row_width(
        &mut self,
        vp: Viewport,
        row: u32,
        col: u32,
        text: &str,
        ink: Rgba,
        max_cells: u32,
    ) {
        let style = crate::presentation::UI_BODY;
        let Some((x, baseline, max_width)) =
            self.text_row_draw_geometry(vp, row, col, max_cells, style)
        else {
            return;
        };
        self.draw_ui_text_px(x, baseline, text, style, ink, Some(max_width));
    }

    fn draw_ghostty_rich_cell_glyph(
        &mut self,
        vp: Viewport,
        row: u32,
        col: u32,
        cell: &GhosttyRichCell,
        plan: GhosttyRichCellPlan,
    ) {
        let Some(width_cells) = plan.glyph_width else {
            return;
        };
        let (font_size_px, line_height_px) = self.shaper.cell_size();
        let style = ghostty_rich_text_style(cell, font_size_px, line_height_px);
        let Some((x, baseline, max_width)) =
            self.text_row_draw_geometry(vp, row, col, width_cells, style)
        else {
            return;
        };
        let text = cell.grapheme.to_string();
        self.draw_ui_cluster_px(x, baseline, &text, style, plan.ink, Some(max_width));
    }

    /// A one-cell-wide vertical rule spanning rows `[y0, y1)` at column
    /// `x`. Appends to the current quad buffer and is a no-op for empty
    /// or inverted ranges.
    pub fn draw_rule(&mut self, x: u32, y0: u32, y1: u32, color: Rgba) {
        let Some(bg_slot) = self.bg_slot else {
            return;
        };
        let (window_cols, window_rows) = self.window_cell_dimensions();
        if x >= window_cols {
            return;
        }
        let Some((start, end)) = clip_rule_rows(y0, y1, window_rows) else {
            return;
        };
        for y in rule_rows_iter(start, end) {
            self.quads.extend(cell_quad(
                x,
                y,
                self.cell_w,
                self.cell_h,
                (bg_slot.x, bg_slot.y),
                self.atlas_size,
                color,
            ));
        }
    }

    /// Stage a bounded pixel-aligned rectangle for native chrome. Pixel
    /// geometry is deliberately separate from terminal-cell geometry so
    /// rounded panels never alter PTY sizing or hit testing.
    pub fn draw_rect_px(&mut self, x: u32, y: u32, width: u32, height: u32, color: Rgba) {
        if width == 0 || height == 0 || x >= self.config.width || y >= self.config.height {
            return;
        }
        let Some(atlas_uv) = self.solid_uv() else {
            return;
        };
        let x1 = x.saturating_add(width).min(self.config.width);
        let y1 = y.saturating_add(height).min(self.config.height);
        if x1 <= x || y1 <= y {
            return;
        }
        self.quads.extend(solid_rect_px(
            x as f32, y as f32, x1 as f32, y1 as f32, atlas_uv, color,
        ));
    }

    /// Stage a rounded pixel-aligned rectangle as a small triangle fan. Four
    /// segments per corner keep the silhouette smooth at normal display
    /// scales without introducing a second shader or a full-screen effect.
    pub fn draw_rounded_rect_px(
        &mut self,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        radius: u32,
        color: Rgba,
    ) {
        if width == 0 || height == 0 || x >= self.config.width || y >= self.config.height {
            return;
        }
        let Some(atlas_uv) = self.solid_uv() else {
            return;
        };
        let x1 = x.saturating_add(width).min(self.config.width);
        let y1 = y.saturating_add(height).min(self.config.height);
        if x1 <= x || y1 <= y {
            return;
        }
        let radius = radius.min((x1 - x) / 2).min((y1 - y) / 2) as f32;
        if radius < 0.5 {
            self.quads.extend(solid_rect_px(
                x as f32, y as f32, x1 as f32, y1 as f32, atlas_uv, color,
            ));
            return;
        }
        let x0 = x as f32;
        let y0 = y as f32;
        let x1 = x1 as f32;
        let y1 = y1 as f32;
        let corners = [
            (x0 + radius, y0 + radius, std::f32::consts::PI),
            (x1 - radius, y0 + radius, std::f32::consts::FRAC_PI_2 * 3.0),
            (x1 - radius, y1 - radius, 0.0),
            (x0 + radius, y1 - radius, std::f32::consts::FRAC_PI_2),
        ];
        let mut points = Vec::with_capacity(16);
        for (cx, cy, start) in corners {
            for segment in 0..4 {
                let angle = start + std::f32::consts::FRAC_PI_2 * segment as f32 / 4.0;
                points.push([cx + radius * angle.cos(), cy + radius * angle.sin()]);
            }
        }
        let center = [(x0 + x1) * 0.5, (y0 + y1) * 0.5];
        for i in 0..points.len() {
            let next = points[(i + 1) % points.len()];
            self.quads
                .extend(solid_triangle_px(center, points[i], next, atlas_uv, color));
        }
    }

    /// Stage an architectural panel with clipped corners. Aperture uses this
    /// for the global frame and selected evidence surfaces; ordinary rows can
    /// continue to use the cheaper rectangular/rounded primitives.
    pub fn draw_chamfered_rect_px(
        &mut self,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        cut: u32,
        color: Rgba,
    ) {
        if width == 0 || height == 0 || x >= self.config.width || y >= self.config.height {
            return;
        }
        let Some(atlas_uv) = self.solid_uv() else {
            return;
        };
        let x1 = x.saturating_add(width).min(self.config.width);
        let y1 = y.saturating_add(height).min(self.config.height);
        if x1 <= x || y1 <= y {
            return;
        }
        let cut = cut.min((x1 - x) / 2).min((y1 - y) / 2) as f32;
        if cut < 0.5 {
            self.quads.extend(solid_rect_px(
                x as f32, y as f32, x1 as f32, y1 as f32, atlas_uv, color,
            ));
            return;
        }
        let x0 = x as f32;
        let y0 = y as f32;
        let x1 = x1 as f32;
        let y1 = y1 as f32;
        let points = [
            [x0 + cut, y0],
            [x1 - cut, y0],
            [x1, y0 + cut],
            [x1, y1 - cut],
            [x1 - cut, y1],
            [x0 + cut, y1],
            [x0, y1 - cut],
            [x0, y0 + cut],
        ];
        let center = [(x0 + x1) * 0.5, (y0 + y1) * 0.5];
        for index in 0..points.len() {
            self.quads.extend(solid_triangle_px(
                center,
                points[index],
                points[(index + 1) % points.len()],
                atlas_uv,
                color,
            ));
        }
    }

    /// A one-pixel precision border plus a chamfered inset surface.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_chamfered_panel_px(
        &mut self,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        cut: u32,
        fill: Rgba,
        border: Rgba,
    ) {
        self.draw_chamfered_rect_px(x, y, width, height, cut, border);
        if width > 2 && height > 2 {
            self.draw_chamfered_rect_px(
                x.saturating_add(1),
                y.saturating_add(1),
                width.saturating_sub(2),
                height.saturating_sub(2),
                cut.saturating_sub(1),
                fill,
            );
        }
    }

    /// Draw the compact geometric Aperture identity mark. It is a stylized Z
    /// built from three precise bars, so it remains legible at small DPI and
    /// does not depend on a bundled logo font or an external image asset.
    pub fn draw_aperture_mark_px(&mut self, x: u32, y: u32, size: u32, color: Rgba) {
        let Some(atlas_uv) = self.solid_uv() else {
            return;
        };
        if size < 4 {
            return;
        }
        let x = x as f32;
        let y = y as f32;
        let s = size as f32;
        let t = (s * 0.22).max(2.0);
        let polygon = |a: [f32; 2], b: [f32; 2], c: [f32; 2], d: [f32; 2]| {
            [
                solid_triangle_px(a, b, c, atlas_uv, color),
                solid_triangle_px(a, c, d, atlas_uv, color),
            ]
        };
        let bars = [
            polygon([x, y], [x + s, y], [x + s - t, y + t], [x + t, y + t]),
            polygon(
                [x + s - t, y + t],
                [x + s, y + t],
                [x + t, y + s - t],
                [x, y + s - t],
            ),
            polygon(
                [x + t, y + s - t],
                [x + s, y + s - t],
                [x + s - t, y + s],
                [x, y + s],
            ),
        ];
        for bar in bars {
            self.quads.extend(bar.into_iter().flatten());
        }
    }

    /// Draw the faceted Aperture cyber crystal mark matching the owner-approved
    /// Aperture Instrument concept. Uses multi-tonal polygons for depth and
    /// electric cyan luminance.
    pub fn draw_aperture_crystal_mark_px(&mut self, x: u32, y: u32, width: u32, height: u32) {
        let Some(atlas_uv) = self.solid_uv() else {
            return;
        };
        if width < 6 || height < 6 {
            return;
        }
        let x = x as f32;
        let y = y as f32;
        let w = width as f32;
        let h = height as f32;

        let hi_color = Rgba::from_hex(0x7CE8FF);
        let main_color = Rgba::from_hex(0x38D9FA);
        let dark_color = Rgba::from_hex(0x0284C7);

        // Top highlight facet
        let p0 = [x + w * 0.15, y];
        let p1 = [x + w * 0.70, y];
        let p2 = [x + w * 0.55, y + h * 0.28];
        let p3 = [x + w * 0.08, y + h * 0.28];
        self.quads.extend(
            [
                solid_triangle_px(p0, p1, p2, atlas_uv, hi_color),
                solid_triangle_px(p0, p2, p3, atlas_uv, hi_color),
            ]
            .into_iter()
            .flatten(),
        );

        // Main diagonal body
        let p4 = [x, y + h * 0.82];
        let p5 = [x + w * 0.12, y + h];
        let p6 = [x + w * 0.48, y + h * 0.40];
        self.quads.extend(
            [
                solid_triangle_px(p3, p2, p6, atlas_uv, main_color),
                solid_triangle_px(p3, p6, p4, atlas_uv, main_color),
                solid_triangle_px(p4, p6, p5, atlas_uv, main_color),
            ]
            .into_iter()
            .flatten(),
        );

        // Lower right wedge
        let p7 = [x + w * 0.42, y + h];
        let p8 = [x + w * 0.92, y + h];
        let p9 = [x + w * 0.92, y + h * 0.45];
        self.quads
            .extend(solid_triangle_px(p7, p8, p9, atlas_uv, dark_color));

        // Wedge highlight
        let p10 = [x + w * 0.65, y + h * 0.45];
        self.quads
            .extend(solid_triangle_px(p7, p10, p9, atlas_uv, main_color));
    }

    /// Draw large, distinctive geometric ZET branding ('Z', 'E', 'T' vector letters).
    /// Returns the total width consumed in pixels.
    pub fn draw_zet_brand_px(&mut self, x: u32, y: u32, height: u32, color: Rgba) -> u32 {
        if height < 6 {
            return 0;
        }
        let h = height as f32;
        let w = (h * 0.72).round().max(4.0);
        let t = (h * 0.22).round().max(2.0);
        let gap = (h * 0.32).round().max(3.0);
        let x0 = x as f32;
        let y0 = y as f32;

        let Some(atlas_uv) = self.solid_uv() else {
            return 0;
        };

        // Letter 'Z'
        self.quads
            .extend(solid_rect_px(x0, y0, x0 + w, y0 + t, atlas_uv, color));
        self.quads.extend(solid_rect_px(
            x0,
            y0 + h - t,
            x0 + w,
            y0 + h,
            atlas_uv,
            color,
        ));
        // Diagonal bar of Z
        let z_diag = [
            solid_triangle_px(
                [x0 + w, y0 + t],
                [x0 + w - t * 0.75, y0 + t],
                [x0, y0 + h - t],
                atlas_uv,
                color,
            ),
            solid_triangle_px(
                [x0 + w, y0 + t],
                [x0, y0 + h - t],
                [x0 + t * 0.75, y0 + h - t],
                atlas_uv,
                color,
            ),
        ];
        self.quads.extend(z_diag.into_iter().flatten());

        // Letter 'E'
        let ex = x0 + w + gap;
        self.quads
            .extend(solid_rect_px(ex, y0, ex + t, y0 + h, atlas_uv, color));
        self.quads
            .extend(solid_rect_px(ex + t, y0, ex + w, y0 + t, atlas_uv, color));
        let mid_y = y0 + ((h - t) * 0.5).round();
        self.quads.extend(solid_rect_px(
            ex + t,
            mid_y,
            ex + w * 0.85,
            mid_y + t,
            atlas_uv,
            color,
        ));
        self.quads.extend(solid_rect_px(
            ex + t,
            y0 + h - t,
            ex + w,
            y0 + h,
            atlas_uv,
            color,
        ));

        // Letter 'T'
        let tx = ex + w + gap;
        self.quads
            .extend(solid_rect_px(tx, y0, tx + w, y0 + t, atlas_uv, color));
        let stem_x = tx + ((w - t) * 0.5).round();
        self.quads.extend(solid_rect_px(
            stem_x,
            y0 + t,
            stem_x + t,
            y0 + h,
            atlas_uv,
            color,
        ));

        (3.0 * w + 2.0 * gap) as u32
    }

    /// Draw precision cyan corner brackets/seams for Aperture Instrument panels.
    pub fn draw_corner_brackets_px(
        &mut self,
        x0: u32,
        y0: u32,
        x1: u32,
        y1: u32,
        cut: u32,
        color: Rgba,
    ) {
        if x1 <= x0 || y1 <= y0 || cut == 0 {
            return;
        }
        let Some(atlas_uv) = self.solid_uv() else {
            return;
        };
        let (x0, y0, x1, y1, cut) = (x0 as f32, y0 as f32, x1 as f32, y1 as f32, cut as f32);
        let arm = (cut * 0.8).max(5.0);
        let t = 2.0f32;

        // Top-Left: angled seam from (x0, y0+cut) to (x0+cut, y0) + arms
        self.draw_line_px(x0, y0 + cut, x0 + cut, y0, t, color);
        self.quads.extend(solid_rect_px(
            x0 + cut,
            y0,
            x0 + cut + arm,
            y0 + t,
            atlas_uv,
            color,
        ));
        self.quads.extend(solid_rect_px(
            x0,
            y0 + cut,
            x0 + t,
            y0 + cut + arm,
            atlas_uv,
            color,
        ));

        // Top-Right: angled seam from (x1-cut, y0) to (x1, y0+cut) + arms
        self.draw_line_px(x1 - cut, y0, x1, y0 + cut, t, color);
        self.quads.extend(solid_rect_px(
            x1 - cut - arm,
            y0,
            x1 - cut,
            y0 + t,
            atlas_uv,
            color,
        ));
        self.quads.extend(solid_rect_px(
            x1 - t,
            y0 + cut,
            x1,
            y0 + cut + arm,
            atlas_uv,
            color,
        ));

        // Bottom-Left: angled seam from (x0, y1-cut) to (x0+cut, y1) + arms
        self.draw_line_px(x0, y1 - cut, x0 + cut, y1, t, color);
        self.quads.extend(solid_rect_px(
            x0 + cut,
            y1 - t,
            x0 + cut + arm,
            y1,
            atlas_uv,
            color,
        ));
        self.quads.extend(solid_rect_px(
            x0,
            y1 - cut - arm,
            x0 + t,
            y1 - cut,
            atlas_uv,
            color,
        ));

        // Bottom-Right: angled seam from (x1-cut, y1) to (x1, y1-cut) + arms
        self.draw_line_px(x1 - cut, y1, x1, y1 - cut, t, color);
        self.quads.extend(solid_rect_px(
            x1 - cut - arm,
            y1 - t,
            x1 - cut,
            y1,
            atlas_uv,
            color,
        ));
        self.quads.extend(solid_rect_px(
            x1 - t,
            y1 - cut - arm,
            x1,
            y1 - cut,
            atlas_uv,
            color,
        ));
    }

    /// Draw a line segment of specified thickness with solid tint.
    pub fn draw_line_px(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        thickness: f32,
        color: Rgba,
    ) {
        let Some(atlas_uv) = self.solid_uv() else {
            return;
        };
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len = (dx * dx + dy * dy).sqrt();
        if len < 0.001 {
            return;
        }
        let nx = -dy / len * (thickness * 0.5);
        let ny = dx / len * (thickness * 0.5);

        let p0 = [x0 + nx, y0 + ny];
        let p1 = [x1 + nx, y1 + ny];
        let p2 = [x1 - nx, y1 - ny];
        let p3 = [x0 - nx, y0 - ny];

        self.quads.extend(
            [
                solid_triangle_px(p0, p1, p2, atlas_uv, color),
                solid_triangle_px(p0, p2, p3, atlas_uv, color),
            ]
            .into_iter()
            .flatten(),
        );
    }

    /// Draw a circular status dot with optional subtle aura/halo.
    pub fn draw_status_dot_px(
        &mut self,
        cx: u32,
        cy: u32,
        radius: u32,
        fill: Rgba,
        halo: Option<Rgba>,
    ) {
        let Some(atlas_uv) = self.solid_uv() else {
            return;
        };
        let (cx, cy) = (cx as f32, cy as f32);
        if let Some(halo_col) = halo {
            let hr = radius as f32 + 3.0;
            let segments = 12;
            for i in 0..segments {
                let a0 = i as f32 * std::f32::consts::TAU / segments as f32;
                let a1 = (i + 1) as f32 * std::f32::consts::TAU / segments as f32;
                let p0 = [cx + hr * a0.cos(), cy + hr * a0.sin()];
                let p1 = [cx + hr * a1.cos(), cy + hr * a1.sin()];
                self.quads
                    .extend(solid_triangle_px([cx, cy], p0, p1, atlas_uv, halo_col));
            }
        }
        let r = radius as f32;
        let segments = 12;
        for i in 0..segments {
            let a0 = i as f32 * std::f32::consts::TAU / segments as f32;
            let a1 = (i + 1) as f32 * std::f32::consts::TAU / segments as f32;
            let p0 = [cx + r * a0.cos(), cy + r * a0.sin()];
            let p1 = [cx + r * a1.cos(), cy + r * a1.sin()];
            self.quads
                .extend(solid_triangle_px([cx, cy], p0, p1, atlas_uv, fill));
        }
    }

    /// Stage a small geometric diamond for the ZET identity mark.
    pub fn draw_diamond_px(&mut self, center: (u32, u32), radius: u32, color: Rgba) {
        let Some(atlas_uv) = self.solid_uv() else {
            return;
        };
        let (cx, cy) = (center.0 as f32, center.1 as f32);
        let r = radius as f32;
        let top = [cx, cy - r];
        let right = [cx + r, cy];
        let bottom = [cx, cy + r];
        let left = [cx - r, cy];
        self.quads
            .extend(solid_triangle_px(top, right, bottom, atlas_uv, color));
        self.quads
            .extend(solid_triangle_px(top, bottom, left, atlas_uv, color));
    }

    fn solid_uv(&self) -> Option<[f32; 2]> {
        let slot = self.bg_slot?;
        Some([
            (slot.x as f32 + self.cell_w * 0.5) / self.atlas_size.0 as f32,
            (slot.y as f32 + self.cell_h * 0.5) / self.atlas_size.1 as f32,
        ])
    }
}

/// Visible cells for ghost/notice text starting at (row, col), wrapped
/// across rows and clipped to the grid. Pure coordinates — unit-tested
/// without a GPU.
pub fn wrap_ghost(
    row: usize,
    col: usize,
    text: &str,
    cols: usize,
    rows: usize,
) -> Vec<(u32, u32, char)> {
    let mut out = Vec::new();
    let (mut x, mut y) = (col, row);
    for c in text.chars() {
        if c == '\n' {
            x = 0;
            y += 1;
        } else {
            if x >= cols {
                x = 0;
                y += 1;
            }
            if y >= rows {
                break;
            }
            out.push((x as u32, y as u32, c));
            x += 1;
        }
    }
    out
}

impl Renderer {
    fn window_cell_dimensions(&self) -> (u32, u32) {
        let cell_w = self.cell_w.max(1.0);
        let cell_h = self.cell_h.max(1.0);
        let cols = (self.config.width as f64 / cell_w as f64).floor();
        let rows = (self.config.height as f64 / cell_h as f64).floor();
        (
            cols.min(u32::MAX as f64) as u32,
            rows.min(u32::MAX as f64) as u32,
        )
    }

    pub fn render(&mut self) {
        self.render_inner();
        if let Some(now) = enabled_instant(self.perf.is_some(), std::time::Instant::now) {
            if let Some(perf) = self.perf.as_mut() {
                if let Some(window) = perf.finish_redraw(now) {
                    eprintln!("{}", window.format());
                }
            }
        }
    }

    fn render_inner(&mut self) {
        use wgpu::CurrentSurfaceTexture as Cst;
        let result = self.surface.get_current_texture();
        if let Some(perf) = self.perf.as_mut() {
            perf.record_acquisition(acquisition_outcome(&result));
        }
        let frame = match result {
            Cst::Success(frame) | Cst::Suboptimal(frame) => frame,
            Cst::Outdated | Cst::Lost => {
                self.surface.configure(&self.device, &self.config);
                return;
            }
            Cst::Timeout | Cst::Occluded | Cst::Validation => return,
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let terminal_vertices = self.quads.len();
        let ui_vertices = self.ui_quads.len();
        let total_vertices = terminal_vertices.saturating_add(ui_vertices);
        let vbuf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("zet-quads"),
            size: (total_vertices * 32).max(32) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        if terminal_vertices > 0 {
            self.queue
                .write_buffer(&vbuf, 0, bytemuck::cast_slice(&self.quads));
        }
        if ui_vertices > 0 {
            self.queue.write_buffer(
                &vbuf,
                (terminal_vertices * 32) as u64,
                bytemuck::cast_slice(&self.ui_quads),
            );
        }
        if let Some(perf) = self.perf.as_mut() {
            perf.record_vertex_uploads(terminal_vertices, ui_vertices);
        }
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("zet-frame"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("zet-text"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(self.bg),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if total_vertices > 0 {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &self.uniform_group, &[]);
                pass.set_vertex_buffer(0, vbuf.slice(..));
                if terminal_vertices > 0 {
                    pass.set_bind_group(1, &self.text_group, &[]);
                    pass.draw(0..terminal_vertices as u32, 0..1);
                }
                if ui_vertices > 0 {
                    pass.set_bind_group(1, &self.ui_text_group, &[]);
                    pass.draw(terminal_vertices as u32..total_vertices as u32, 0..1);
                }
            }
        }
        self.queue.submit(Some(encoder.finish()));
        if let Some(now) = enabled_instant(self.perf.is_some(), std::time::Instant::now) {
            if let Some(perf) = self.perf.as_mut() {
                perf.record_submission(now);
            }
        }
        self.queue.present(frame);
        self.ui_atlas.finish_frame(&mut self.ui_quads);
    }
}

/// Pure coordinate helper: map an absolute scrollback row/column to a
/// viewport cell, applying the viewport origin exactly once and clipping
/// to the viewport and terminal bounds. Returns `None` when the hit is
/// outside the viewport.
pub fn viewport_search_cell(
    vp: Viewport,
    abs_row: usize,
    col: usize,
    visible_base: usize,
    term_rows: usize,
) -> Option<(u32, u32)> {
    let y = abs_row as isize - visible_base as isize;
    if y < 0 || y as usize >= term_rows || y as usize >= vp.rows as usize {
        return None;
    }
    if col as u32 >= vp.cols {
        return None;
    }
    let x = vp.x.checked_add(col as u32)?;
    let y = vp.y.checked_add(y as u32)?;
    Some((x, y))
}

/// Pure coordinate helper: ghost cells wrapped and clipped to the
/// terminal viewport, then translated by the viewport origin.
pub fn viewport_ghost_cells(
    vp: Viewport,
    row: usize,
    col: usize,
    text: &str,
) -> Vec<(u32, u32, char)> {
    wrap_ghost(row, col, text, vp.cols as usize, vp.rows as usize)
        .into_iter()
        .filter_map(|(x, y, c)| {
            let x = vp.x.checked_add(x)?;
            let y = vp.y.checked_add(y)?;
            Some((x, y, c))
        })
        .collect()
}

/// Pure hit test for a terminal viewport. The viewport origin is
/// subtracted exactly once and out-of-bounds coordinates are rejected
/// instead of clamped.
pub fn viewport_hit_test(
    px: f64,
    py: f64,
    vp: Viewport,
    cell_w: u32,
    cell_h: u32,
    scrollback: usize,
) -> Option<crate::selection::CellPos> {
    if cell_w == 0 || cell_h == 0 || vp.cols == 0 || vp.rows == 0 {
        return None;
    }
    let x = px - vp.x as f64 * cell_w as f64;
    let y = py - vp.y as f64 * cell_h as f64;
    if x < 0.0 || y < 0.0 {
        return None;
    }
    let col = (x / cell_w as f64).floor() as usize;
    let row = (y / cell_h as f64).floor() as usize;
    if col >= vp.cols as usize || row >= vp.rows as usize {
        return None;
    }
    let row = row.checked_add(scrollback)?;
    Some(crate::selection::CellPos { col, row })
}

/// True when a requested fill viewport is within the primitive's
/// defensive bounds. Used by both the production iterator and tests.
pub fn viewport_fill_allowed(cols: u32, rows: u32) -> bool {
    if cols == 0
        || rows == 0
        || cols > MAX_RENDERABLE_VIEWPORT_DIMENSION
        || rows > MAX_RENDERABLE_VIEWPORT_DIMENSION
    {
        return false;
    }
    (cols as usize)
        .checked_mul(rows as usize)
        .is_some_and(|area| area <= MAX_RENDERABLE_VIEWPORT_CELLS)
}

/// Pure plan for a Ghostty frame's viewport background fill: clip to the
/// drawable window cell grid, reject empty/oversized cells, and carry the
/// supplied current background through unchanged.
fn ghostty_background_fill_plan(
    vp: Viewport,
    window_cols: u32,
    window_rows: u32,
    background: Rgba,
) -> Option<(Viewport, Rgba)> {
    let clipped = clip_viewport_to_window(vp, window_cols, window_rows)?;
    if !viewport_fill_allowed(clipped.cols, clipped.rows) {
        return None;
    }
    Some((clipped, background))
}

/// Pure geometry helper for `draw_fill`: every cell covered by `vp`,
/// generated lazily and without an eager area-sized allocation.
pub fn viewport_fill_iter(vp: Viewport) -> impl Iterator<Item = (u32, u32)> {
    let allowed = viewport_fill_allowed(vp.cols, vp.rows);
    let max_cols = if allowed { vp.cols } else { 0 };
    let max_rows = if allowed { vp.rows } else { 0 };
    let mut x = 0;
    let mut y = 0;
    std::iter::from_fn(move || {
        while y < max_rows {
            if x >= max_cols {
                x = 0;
                y += 1;
                continue;
            }
            let Some(cx) = vp.x.checked_add(x) else {
                x = max_cols;
                continue;
            };
            let Some(cy) = vp.y.checked_add(y) else {
                break;
            };
            x += 1;
            return Some((cx, cy));
        }
        None
    })
}

/// Pure geometry helper for `draw_fill`: every cell covered by `vp`.
pub fn viewport_fill_cells(vp: Viewport) -> Vec<(u32, u32)> {
    viewport_fill_iter(vp).collect()
}

/// The documented single-line policy for text rows: spaces and control
/// characters consume a cell but never produce glyph output.
pub fn is_renderable_text_char(c: char) -> bool {
    c != ' ' && !c.is_control()
}

/// Pure geometry helper for `draw_text_row`: clipped text cells,
/// generated lazily.
pub fn viewport_text_iter<'a>(
    vp: Viewport,
    row: u32,
    col: u32,
    text: &'a str,
) -> impl Iterator<Item = (u32, u32, char)> + 'a {
    let valid = row < vp.rows && col < vp.cols;
    let cy = vp.y.checked_add(row);
    let max_cols = vp.cols.saturating_sub(col) as usize;
    text.chars()
        .enumerate()
        .take(if valid { max_cols } else { 0 })
        .filter_map(move |(i, c)| {
            let x = col.checked_add(i as u32)?;
            if x >= vp.cols {
                return None;
            }
            let cx = vp.x.checked_add(x)?;
            Some((cx, cy?, c))
        })
}

/// Pure geometry helper for `draw_text_row`: clipped text cells.
pub fn viewport_text_cells(vp: Viewport, row: u32, col: u32, text: &str) -> Vec<(u32, u32, char)> {
    viewport_text_iter(vp, row, col, text).collect()
}

/// Pure helper: clip a requested viewport to the drawable window cell
/// rectangle. Returns `None` when there is no intersection. Saturating
/// extent arithmetic prevents `vp.x + vp.cols` overflow from wrapping.
pub fn clip_viewport_to_window(
    vp: Viewport,
    window_cols: u32,
    window_rows: u32,
) -> Option<Viewport> {
    if window_cols == 0 || window_rows == 0 || vp.cols == 0 || vp.rows == 0 {
        return None;
    }
    let x0 = vp.x.min(window_cols);
    let x1 = vp.x.saturating_add(vp.cols).min(window_cols);
    let y0 = vp.y.min(window_rows);
    let y1 = vp.y.saturating_add(vp.rows).min(window_rows);
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    Some(Viewport {
        x: x0,
        y: y0,
        cols: x1 - x0,
        rows: y1 - y0,
    })
}

/// Pure helper: clip a vertical rule to the window's row bounds.
pub fn clip_rule_rows(y0: u32, y1: u32, window_rows: u32) -> Option<(u32, u32)> {
    if y1 <= y0 || window_rows == 0 {
        return None;
    }
    let start = y0.min(window_rows);
    let end = y1.min(window_rows);
    if start >= end {
        None
    } else {
        Some((start, end))
    }
}

/// Lazy, bounded rule rows. Empty for inverted or oversized ranges.
pub fn rule_rows_iter(y0: u32, y1: u32) -> impl Iterator<Item = u32> {
    let len = if y1 > y0 { (y1 - y0) as usize } else { 0 };
    let count = if len <= MAX_RENDERABLE_RULE_ROWS {
        len
    } else {
        0
    };
    (0..count).map(move |i| y0 + i as u32)
}

/// Pure geometry helper for `draw_rule`: rows in `[y0, y1)`.
pub fn rule_rows(y0: u32, y1: u32) -> Vec<u32> {
    rule_rows_iter(y0, y1).collect()
}

/// Pure origin helper for terminal cells: apply viewport X/Y exactly
/// once and clip to the viewport. Returns `None` for out-of-bounds or
/// overflowing coordinates.
pub fn viewport_cell_origin(vp: Viewport, col: u32, row: u32) -> Option<(u32, u32)> {
    if col >= vp.cols || row >= vp.rows {
        return None;
    }
    let x = vp.x.checked_add(col)?;
    let y = vp.y.checked_add(row)?;
    Some((x, y))
}

#[cfg(test)]
mod viewport_tests {
    use super::*;

    #[test]
    fn ui_atlas_packer_wraps_shelves_without_overlap() {
        let mut packer = UiAtlasPacker::new(10, 10);
        let first = packer.alloc(4, 3).expect("first slot");
        let second = packer.alloc(4, 3).expect("second slot");
        let third = packer.alloc(6, 3).expect("wrapped slot");

        assert_eq!((first.x, first.y), (0, 0));
        assert_eq!((second.x, second.y), (5, 0));
        assert_eq!((third.x, third.y), (0, 4));
        assert!(first.x + first.w <= second.x);
        assert!(second.x + second.w <= 10);
        assert!(third.y + third.h <= 10);
    }

    #[test]
    fn ui_atlas_packer_failed_allocation_preserves_shelf_cursor() {
        let mut packer = UiAtlasPacker::new(10, 10);
        let first = packer.alloc(6, 4).expect("first slot");
        assert_eq!((first.x, first.y), (0, 0));
        // This wrap would leave a partial next shelf but cannot fit height.
        assert!(packer.alloc(6, 7).is_none());
        // A failed allocation must not move the cursor or discard the row.
        assert_eq!((packer.next_x, packer.next_y, packer.row_height), (7, 0, 4));
        let second = packer.alloc(3, 4).expect("same shelf still has room");
        assert_eq!((second.x, second.y), (7, 0));
    }

    #[test]
    fn viewport_origin_offsets_search_cell() {
        let vp = Viewport {
            x: 24,
            y: 3,
            cols: 40,
            rows: 20,
        };
        assert_eq!(viewport_search_cell(vp, 103, 5, 100, 20), Some((29, 6)));
        assert_eq!(viewport_search_cell(vp, 99, 5, 100, 20), None);
        assert_eq!(viewport_search_cell(vp, 120, 5, 100, 20), None);
        assert_eq!(viewport_search_cell(vp, 103, 40, 100, 20), None);
    }

    #[test]
    fn viewport_origin_offsets_ghost_cells() {
        let vp = Viewport {
            x: 7,
            y: 2,
            cols: 5,
            rows: 4,
        };
        let cells = viewport_ghost_cells(vp, 0, 3, "abcde");
        assert_eq!(
            cells,
            vec![
                (10, 2, 'a'),
                (11, 2, 'b'),
                (7, 3, 'c'),
                (8, 3, 'd'),
                (9, 3, 'e')
            ]
        );
    }

    #[test]
    fn viewport_hit_test_rejects_out_of_bounds() {
        let vp = Viewport {
            x: 24,
            y: 3,
            cols: 40,
            rows: 20,
        };
        assert_eq!(
            viewport_hit_test(24.0 * 10.0, 3.0 * 20.0, vp, 10, 20, 7),
            Some(crate::selection::CellPos { col: 0, row: 7 })
        );
        assert_eq!(
            viewport_hit_test(23.0 * 10.0, 3.0 * 20.0, vp, 10, 20, 7),
            None
        );
        assert_eq!(
            viewport_hit_test(24.0 * 10.0, 2.0 * 20.0, vp, 10, 20, 7),
            None
        );
        assert_eq!(
            viewport_hit_test(64.0 * 10.0, 3.0 * 20.0, vp, 10, 20, 7),
            None
        );
        assert_eq!(
            viewport_hit_test(24.0 * 10.0, 23.0 * 20.0, vp, 10, 20, 7),
            None
        );
    }

    #[test]
    fn viewport_fill_covers_every_cell_once() {
        let vp = Viewport {
            x: 4,
            y: 7,
            cols: 3,
            rows: 2,
        };
        assert_eq!(
            viewport_fill_cells(vp),
            vec![(4, 7), (5, 7), (6, 7), (4, 8), (5, 8), (6, 8)]
        );
    }

    #[test]
    fn viewport_fill_is_empty_for_zero_size() {
        let vp = Viewport {
            x: 4,
            y: 7,
            cols: 0,
            rows: 2,
        };
        assert!(viewport_fill_cells(vp).is_empty());
    }

    #[test]
    fn viewport_text_clips_to_viewport() {
        let vp = Viewport {
            x: 2,
            y: 9,
            cols: 4,
            rows: 3,
        };
        assert_eq!(
            viewport_text_cells(vp, 1, 2, "abcdef"),
            vec![(4, 10, 'a'), (5, 10, 'b')]
        );
        assert!(viewport_text_cells(vp, 3, 0, "x").is_empty());
        assert!(viewport_text_cells(vp, 0, 4, "x").is_empty());
        assert!(viewport_text_cells(vp, 0, 0, "").is_empty());
    }

    #[test]
    fn viewport_text_handles_unicode_chars() {
        let vp = Viewport {
            x: 0,
            y: 0,
            cols: 4,
            rows: 1,
        };
        let cells = viewport_text_cells(vp, 0, 0, "aé😀");
        assert_eq!(cells.len(), 3);
        assert_eq!(cells[2].2, '😀');
    }

    #[test]
    fn rule_rows_is_safe_and_ordered() {
        assert_eq!(rule_rows(2, 5), vec![2, 3, 4]);
        assert!(rule_rows(5, 5).is_empty());
        assert!(rule_rows(7, 3).is_empty());
        assert!(rule_rows(u32::MAX, u32::MAX).is_empty());
    }

    #[test]
    fn fill_limits_reject_huge_requests_before_iteration() {
        assert!(!viewport_fill_allowed(
            MAX_RENDERABLE_VIEWPORT_DIMENSION + 1,
            1
        ));
        assert!(!viewport_fill_allowed(
            1,
            MAX_RENDERABLE_VIEWPORT_DIMENSION + 1
        ));
        assert!(!viewport_fill_allowed(1001, 1000));
        assert!(viewport_fill_allowed(1000, 1000));
        assert!(viewport_fill_allowed(MAX_RENDERABLE_VIEWPORT_DIMENSION, 1));
        assert!(viewport_fill_iter(Viewport {
            x: 0,
            y: 0,
            cols: u32::MAX,
            rows: 1,
        })
        .next()
        .is_none());
        assert!(viewport_fill_cells(Viewport {
            x: 0,
            y: 0,
            cols: 1001,
            rows: 1000,
        })
        .is_empty());
    }

    #[test]
    fn rule_limit_rejects_huge_nonempty_range() {
        assert!(rule_rows(0, u32::MAX).is_empty());
        assert!(rule_rows_iter(0, u32::MAX).next().is_none());
        assert_eq!(
            rule_rows_iter(0, MAX_RENDERABLE_RULE_ROWS as u32)
                .take(1)
                .count(),
            1
        );
        assert!(rule_rows_iter(0, MAX_RENDERABLE_RULE_ROWS as u32 + 1)
            .next()
            .is_none());
    }

    #[test]
    fn near_max_origins_do_not_wrap() {
        let base = u32::MAX - 1;
        let fill = viewport_fill_cells(Viewport {
            x: base,
            y: base,
            cols: 5,
            rows: 5,
        });
        assert_eq!(fill.len(), 4);
        assert!(fill.iter().all(|&(x, y)| x >= base && y >= base));

        let text = viewport_text_cells(
            Viewport {
                x: base,
                y: base,
                cols: 5,
                rows: 1,
            },
            0,
            0,
            "abc",
        );
        assert_eq!(text, vec![(base, base, 'a'), (u32::MAX, base, 'b')]);

        let vp = Viewport {
            x: base,
            y: base,
            cols: 3,
            rows: 1,
        };
        assert_eq!(viewport_search_cell(vp, 0, 1, 0, 1), Some((u32::MAX, base)));
        assert_eq!(viewport_search_cell(vp, 0, 2, 0, 1), None);

        let ghost = viewport_ghost_cells(vp, 0, 0, "abc");
        assert_eq!(ghost, vec![(base, base, 'a'), (u32::MAX, base, 'b')]);
    }

    #[test]
    fn clip_viewport_to_window_cases() {
        let inside = Viewport {
            x: 2,
            y: 3,
            cols: 4,
            rows: 2,
        };
        assert_eq!(clip_viewport_to_window(inside, 10, 10), Some(inside));

        let partial = Viewport {
            x: 8,
            y: 8,
            cols: 5,
            rows: 5,
        };
        assert_eq!(
            clip_viewport_to_window(partial, 10, 10),
            Some(Viewport {
                x: 8,
                y: 8,
                cols: 2,
                rows: 2,
            })
        );

        assert_eq!(
            clip_viewport_to_window(
                Viewport {
                    x: 10,
                    y: 0,
                    cols: 5,
                    rows: 5,
                },
                10,
                10,
            ),
            None
        );
        assert_eq!(
            clip_viewport_to_window(
                Viewport {
                    x: 95,
                    y: 0,
                    cols: u32::MAX,
                    rows: 1,
                },
                100,
                10,
            ),
            Some(Viewport {
                x: 95,
                y: 0,
                cols: 5,
                rows: 1,
            })
        );
        assert_eq!(
            clip_viewport_to_window(
                Viewport {
                    x: 0,
                    y: 0,
                    cols: 1,
                    rows: 1,
                },
                0,
                10,
            ),
            None
        );
    }

    #[test]
    fn clip_rule_rows_cases() {
        assert_eq!(clip_rule_rows(2, 5, 10), Some((2, 5)));
        assert_eq!(clip_rule_rows(8, 20, 10), Some((8, 10)));
        assert_eq!(clip_rule_rows(10, 20, 10), None);
        assert_eq!(clip_rule_rows(5, 5, 10), None);
        assert_eq!(clip_rule_rows(7, 3, 10), None);
        assert_eq!(clip_rule_rows(0, u32::MAX, 10), Some((0, 10)));
        assert_eq!(clip_rule_rows(0, 5, 0), None);
    }

    #[test]
    fn text_control_characters_consume_one_cell_without_newline() {
        assert!(is_renderable_text_char('a'));
        assert!(!is_renderable_text_char(' '));
        assert!(!is_renderable_text_char('\n'));
        assert!(!is_renderable_text_char('\t'));

        let vp = Viewport {
            x: 4,
            y: 6,
            cols: 5,
            rows: 1,
        };
        assert_eq!(
            viewport_text_cells(vp, 0, 0, "a\nb"),
            vec![(4, 6, 'a'), (5, 6, '\n'), (6, 6, 'b')]
        );
        assert_eq!(viewport_text_iter(vp, 0, 0, "a\nb").count(), 3);
        assert_eq!(viewport_text_iter(vp, 1, 0, "a").count(), 0);
    }

    #[test]
    fn viewport_cell_origin_applies_offsets_once() {
        let vp = Viewport {
            x: 24,
            y: 3,
            cols: 40,
            rows: 20,
        };
        assert_eq!(viewport_cell_origin(vp, 0, 0), Some((24, 3)));
        assert_eq!(viewport_cell_origin(vp, 39, 19), Some((63, 22)));
        assert_eq!(viewport_cell_origin(vp, 40, 0), None);
        assert_eq!(viewport_cell_origin(vp, 0, 20), None);
    }

    #[test]
    fn viewport_cell_origin_does_not_wrap() {
        let vp = Viewport {
            x: u32::MAX - 1,
            y: u32::MAX - 1,
            cols: 3,
            rows: 2,
        };
        assert_eq!(
            viewport_cell_origin(vp, 0, 0),
            Some((u32::MAX - 1, u32::MAX - 1))
        );
        assert_eq!(
            viewport_cell_origin(vp, 1, 0),
            Some((u32::MAX, u32::MAX - 1))
        );
        assert_eq!(viewport_cell_origin(vp, 2, 0), None);
        assert_eq!(
            viewport_cell_origin(vp, 0, 1),
            Some((u32::MAX - 1, u32::MAX))
        );
        assert_eq!(viewport_cell_origin(vp, 0, 2), None);
    }

    #[test]
    fn search_cell_nonzero_origin_and_scrollback() {
        let vp = Viewport {
            x: 12,
            y: 2,
            cols: 10,
            rows: 4,
        };
        assert_eq!(viewport_search_cell(vp, 103, 3, 100, 4), Some((15, 5)));
        assert_eq!(viewport_search_cell(vp, 100, 0, 100, 4), Some((12, 2)));
        assert_eq!(viewport_search_cell(vp, 102, 9, 100, 4), Some((21, 4)));
        assert_eq!(viewport_search_cell(vp, 103, 10, 100, 4), None);
        assert_eq!(viewport_search_cell(vp, 99, 0, 100, 4), None);
        assert_eq!(viewport_search_cell(vp, 104, 0, 100, 4), None);
    }

    #[test]
    fn search_cell_clips_right_edge() {
        let vp = Viewport {
            x: 0,
            y: 0,
            cols: 3,
            rows: 2,
        };
        assert_eq!(viewport_search_cell(vp, 0, 2, 0, 2), Some((2, 0)));
        assert_eq!(viewport_search_cell(vp, 0, 3, 0, 2), None);
    }

    #[test]
    fn ghost_cells_use_viewport_origin_and_width() {
        let vp = Viewport {
            x: 5,
            y: 1,
            cols: 4,
            rows: 3,
        };
        assert_eq!(
            viewport_ghost_cells(vp, 0, 2, "abcdef"),
            vec![
                (7, 1, 'a'),
                (8, 1, 'b'),
                (5, 2, 'c'),
                (6, 2, 'd'),
                (7, 2, 'e'),
                (8, 2, 'f')
            ]
        );
    }

    #[test]
    fn ghost_cells_reject_overflowing_origin() {
        let vp = Viewport {
            x: u32::MAX - 1,
            y: u32::MAX - 1,
            cols: 3,
            rows: 2,
        };
        assert_eq!(
            viewport_ghost_cells(vp, 0, 0, "abc"),
            vec![
                (u32::MAX - 1, u32::MAX - 1, 'a'),
                (u32::MAX, u32::MAX - 1, 'b')
            ]
        );
    }

    #[test]
    fn multiple_tab_offsets_are_viewport_relative() {
        let vp = Viewport {
            x: 24,
            y: 1,
            cols: 80,
            rows: 23,
        };
        assert_eq!(viewport_cell_origin(vp, 0, 0), Some((24, 1)));
        assert_eq!(viewport_cell_origin(vp, 79, 22), Some((103, 23)));
        assert_eq!(viewport_cell_origin(vp, 80, 0), None);
    }

    fn contrast(a: Rgba, b: Rgba) -> f32 {
        // Tokens are stored in linear light, which is also the space WCAG
        // relative luminance is defined in.
        fn lum(c: Rgba) -> f32 {
            0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b
        }
        let (l1, l2) = (lum(a), lum(b));
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn chrome_tokens_meet_text_and_marker_contrast() {
        // Text: WCAG AA 4.5:1. Markers/focus bars: 3:1.
        for (name, ink, bg) in [
            ("header", RAIL_HEADER_INK, RAIL_BG),
            ("section", RAIL_SECTION_INK, RAIL_BG),
            ("session", RAIL_TEXT_INK, RAIL_BG),
            ("detail", RAIL_DIM_INK, RAIL_BG),
            ("footer", RAIL_FOOTER_INK, RAIL_FOOTER_BG),
            ("inactive tab", TAB_INACTIVE_INK, TABBAR_BG),
            ("active tab", Rgba::WHITE, TAB_ACTIVE_BG),
        ] {
            let ratio = contrast(ink, bg);
            assert!(ratio >= 4.5, "{name} contrast {ratio:.2} < 4.5");
        }
        for (name, ink, bg) in [
            ("accent", RAIL_ACCENT, RAIL_BG),
            ("focus", RAIL_FOCUS, RAIL_SELECTED_BG),
            ("live", RAIL_OK, RAIL_BG),
            ("failed", RAIL_BAD, RAIL_BG),
        ] {
            let ratio = contrast(ink, bg);
            assert!(ratio >= 3.0, "{name} marker contrast {ratio:.2} < 3.0");
        }
    }
}

#[cfg(test)]
mod ui_cluster_tests {
    use super::{clip_ui_cluster_quad, persist_ui_cluster_glyph, UiClusterKey, UiGlyph};
    use crate::atlas::Slot;
    use crate::presentation::UiFontFamily;
    use std::collections::HashMap;

    fn cluster_key(cluster: &str) -> UiClusterKey {
        UiClusterKey {
            cluster: cluster.into(),
            size_bits: 15.5f32.to_bits(),
            line_height_bits: 20.0f32.to_bits(),
            weight: 400,
            family: UiFontFamily::Monospace,
        }
    }

    fn glyph(slot: Option<Slot>, offset_x: i32, offset_y: i32, advance: f32) -> UiGlyph {
        UiGlyph {
            slot,
            offset_x,
            offset_y,
            advance,
        }
    }

    #[test]
    fn ui_cluster_raster_clips_left_and_right_extents_to_one_and_two_cell_spans() {
        let cell_w = 10.0f32;
        let pen_x = 100.0f32;
        let baseline = 50.0f32;
        let overlong = glyph(
            Some(Slot {
                x: 40,
                y: 8,
                w: 30,
                h: 12,
            }),
            -6,
            -2,
            20.0,
        );

        for span_cells in [1u32, 2u32] {
            let max_width = span_cells * cell_w as u32;
            let span_left = pen_x;
            let span_right = pen_x + max_width as f32;
            let quad = clip_ui_cluster_quad(pen_x, baseline, overlong, Some(max_width))
                .expect("overlong cluster still intersects its span");
            assert!(
                quad.x >= span_left,
                "{span_cells}-cell span left extent {} < {span_left}",
                quad.x
            );
            assert!(
                quad.x + quad.width <= span_right,
                "{span_cells}-cell span right extent {} > {span_right}",
                quad.x + quad.width
            );
            assert_eq!(quad.x, span_left);
            assert_eq!(quad.x + quad.width, span_right);
            assert_eq!(quad.width, max_width as f32);
            assert_eq!(quad.src_x, 46.0);
            assert_eq!(quad.src_width, max_width as f32);
            assert_eq!(quad.y, 48.0);
            assert_eq!(quad.height, 12.0);
            assert_eq!(quad.src_y, 8.0);
            assert_eq!(quad.src_height, 12.0);
        }
    }

    #[test]
    fn ui_cluster_clip_trims_positive_right_bearing_and_rejects_outside_spans() {
        let pen_x = 100.0f32;
        let baseline = 50.0f32;
        let shifted = glyph(
            Some(Slot {
                x: 40,
                y: 8,
                w: 30,
                h: 12,
            }),
            4,
            0,
            20.0,
        );
        for span_cells in [1u32, 2u32] {
            let max_width = span_cells * 10;
            let span_right = pen_x + max_width as f32;
            let quad = clip_ui_cluster_quad(pen_x, baseline, shifted, Some(max_width))
                .expect("right-overflowing cluster remains visible");
            assert_eq!(quad.x, 104.0);
            assert_eq!(quad.x + quad.width, span_right);
            assert_eq!(quad.width, span_right - 104.0);
            assert_eq!(quad.src_x, 40.0);
            assert_eq!(quad.src_width, span_right - 104.0);
        }

        let unclipped = clip_ui_cluster_quad(pen_x, baseline, shifted, None)
            .expect("unbounded cluster draws full raster");
        assert_eq!(unclipped.x, 104.0);
        assert_eq!(unclipped.width, 30.0);
        assert_eq!(unclipped.src_x, 40.0);
        assert_eq!(unclipped.src_width, 30.0);

        let outside = glyph(
            Some(Slot {
                x: 0,
                y: 0,
                w: 4,
                h: 4,
            }),
            10,
            0,
            4.0,
        );
        assert!(clip_ui_cluster_quad(pen_x, baseline, outside, Some(5)).is_none());
    }

    #[test]
    fn slotless_ui_cluster_results_never_accumulate_in_persistent_cache() {
        let mut cache: HashMap<UiClusterKey, UiGlyph> = HashMap::new();
        let failed = glyph(None, -2, 1, 4.0);
        for index in 0..32 {
            persist_ui_cluster_glyph(&mut cache, cluster_key(&format!("failed-{index}")), failed);
        }
        assert!(
            cache.is_empty(),
            "slotless clusters must not enter the persistent cache"
        );

        let kept_key = cluster_key("kept");
        let kept = glyph(
            Some(Slot {
                x: 12,
                y: 34,
                w: 8,
                h: 9,
            }),
            -1,
            2,
            7.5,
        );
        persist_ui_cluster_glyph(&mut cache, kept_key.clone(), kept);
        persist_ui_cluster_glyph(&mut cache, cluster_key("still-failed"), failed);
        assert_eq!(cache.len(), 1);
        let entry = cache.get(&kept_key).expect("successful cluster cached");
        assert_eq!(entry.slot, kept.slot);
        assert_eq!(entry.offset_x, kept.offset_x);
        assert_eq!(entry.offset_y, kept.offset_y);
        assert_eq!(entry.advance, kept.advance);

        cache.clear();
        assert!(cache.is_empty(), "atlas reset clears the cluster cache");
        persist_ui_cluster_glyph(&mut cache, kept_key.clone(), kept);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(&kept_key).unwrap().slot, kept.slot);
    }
}

#[cfg(test)]
mod ui_atlas_rollover_tests {
    use super::{
        clip_ui_cluster_quad, persist_ui_glyph, ui_cluster_quad_vertices, UiAtlasState, UiGlyphKey,
    };
    use crate::presentation::UiFontFamily;
    use crate::quad::{Rgba, Vertex};
    use crate::text::UiGlyphRaster;

    fn glyph_key(character: char) -> UiGlyphKey {
        UiGlyphKey {
            character,
            size_bits: 15.5f32.to_bits(),
            line_height_bits: 20.0f32.to_bits(),
            weight: 400,
            family: UiFontFamily::Monospace,
        }
    }

    fn raster(width: u32, height: u32) -> UiGlyphRaster {
        let pixels = vec![255u8; (width as usize).max(1) * (height as usize).max(1) * 4];
        UiGlyphRaster {
            pixels,
            width,
            height,
            offset_x: -1,
            offset_y: -2,
            advance: 8.0,
        }
    }

    #[test]
    fn ui_atlas_exhaustion_defers_rollover_until_after_submitted_frame() {
        let mut atlas = UiAtlasState::new(10, 10);
        let key_a = glyph_key('A');
        let staged_a = atlas.stage_raster(&raster(6, 4));
        let slot_a = staged_a.slot.expect("first valid glyph gets an atlas slot");
        assert_eq!((slot_a.x, slot_a.y), (0, 0));
        atlas.glyphs.insert(key_a, staged_a);

        // Earlier UI quads in the current composition reference `slot_a`.
        let quad = clip_ui_cluster_quad(10.0, 30.0, staged_a, None)
            .expect("valid glyph produces a UI quad");
        let mut ui_quads: Vec<Vertex> =
            ui_cluster_quad_vertices(quad, (10, 10), Rgba::WHITE).to_vec();
        assert_eq!(ui_quads.len(), 6);

        // Mid-composition exhaustion: this raster fits a fresh atlas, but not
        // the remaining space after `slot_a`. Current-frame references must
        // stay intact and no replacement allocation may reuse their slots.
        let exhausted = atlas.stage_raster(&raster(6, 7));
        assert!(
            exhausted.slot.is_none(),
            "exhaustion must not reset the atlas or reuse a live slot"
        );
        assert_eq!(atlas.glyphs.get(&key_a).and_then(|g| g.slot), Some(slot_a));
        assert_eq!(atlas.glyphs.len(), 1);
        assert_eq!(ui_quads.len(), 6);

        // Further staging before the frame boundary remains deferred.
        assert!(atlas.stage_raster(&raster(6, 7)).slot.is_none());
        assert_eq!(atlas.glyphs.get(&key_a).and_then(|g| g.slot), Some(slot_a));
        assert_eq!(ui_quads.len(), 6);

        // The submitted frame is the safe boundary: apply the pending reset
        // and drop stale quads so they can never replay against the new atlas.
        assert!(
            atlas.finish_frame(&mut ui_quads),
            "exhaustion schedules rollover for the submitted-frame boundary"
        );
        assert!(
            ui_quads.is_empty(),
            "stale UI quads must be discarded with the atlas reset"
        );
        assert!(atlas.glyphs.is_empty(), "rollover clears glyph cache");
        assert!(atlas.clusters.is_empty(), "rollover clears cluster cache");

        // Next frame rebuilds safely from the fresh atlas.
        let rebuilt = atlas.stage_raster(&raster(6, 7));
        let rebuilt_slot = rebuilt
            .slot
            .expect("previously exhausted raster allocates after deferred reset");
        assert_eq!((rebuilt_slot.x, rebuilt_slot.y), (0, 0));
        atlas.glyphs.insert(glyph_key('B'), rebuilt);
        let rebuilt_quad = clip_ui_cluster_quad(10.0, 30.0, rebuilt, None)
            .expect("rebuilt glyph produces a UI quad");
        let mut next_quads: Vec<Vertex> =
            ui_cluster_quad_vertices(rebuilt_quad, (10, 10), Rgba::WHITE).to_vec();
        assert!(!atlas.finish_frame(&mut next_quads));
        assert_eq!(next_quads.len(), 6);
        assert!(atlas.glyphs.contains_key(&glyph_key('B')));
    }

    #[test]
    fn slotless_scalar_ui_glyph_results_never_accumulate_in_persistent_cache() {
        let mut atlas = UiAtlasState::new(10, 10);
        let empty_raster = UiGlyphRaster {
            pixels: Vec::new(),
            width: 4,
            height: 4,
            offset_x: 3,
            offset_y: -4,
            advance: 9.5,
        };
        for failed_raster in [&empty_raster, &raster(11, 1), &raster(0, 4)] {
            for index in 0..32 {
                let staged = atlas.stage_raster(failed_raster);
                assert!(
                    staged.slot.is_none(),
                    "empty and impossible rasters must remain slotless"
                );
                assert_eq!(staged.offset_x, failed_raster.offset_x);
                assert_eq!(staged.offset_y, failed_raster.offset_y);
                assert_eq!(staged.advance, failed_raster.advance);
                let key = glyph_key(char::from_u32(0xE000 + index).unwrap());
                persist_ui_glyph(&mut atlas.glyphs, key, staged);
            }
            assert!(
                atlas.glyphs.is_empty(),
                "slotless scalar glyphs must not enter the persistent cache"
            );
        }

        let kept_key = glyph_key('K');
        let kept = atlas.stage_raster(&raster(6, 4));
        let kept_slot = kept.slot.expect("valid scalar glyph gets an atlas slot");
        persist_ui_glyph(&mut atlas.glyphs, kept_key, kept);
        assert_eq!(atlas.glyphs.len(), 1);
        let entry = atlas
            .glyphs
            .get(&kept_key)
            .expect("slot-backed scalar glyph is cached");
        assert_eq!(entry.slot, Some(kept_slot));
        assert_eq!(entry.offset_x, kept.offset_x);
        assert_eq!(entry.offset_y, kept.offset_y);
        assert_eq!(entry.advance, kept.advance);

        let exhausted = atlas.stage_raster(&raster(6, 7));
        assert!(
            exhausted.slot.is_none(),
            "exhaustion returns a slotless scalar glyph"
        );
        persist_ui_glyph(&mut atlas.glyphs, glyph_key('X'), exhausted);
        assert_eq!(
            atlas.glyphs.len(),
            1,
            "pending-rollover scalar glyph must not enter the cache"
        );
        assert!(atlas.glyphs.contains_key(&kept_key));

        let deferred = atlas.stage_raster(&raster(2, 2));
        assert!(
            deferred.slot.is_none(),
            "rollover remains deferred until the submitted-frame boundary"
        );
        persist_ui_glyph(&mut atlas.glyphs, glyph_key('Y'), deferred);
        assert_eq!(
            atlas.glyphs.len(),
            1,
            "deferred-rollover scalar glyph must not enter the cache"
        );
        assert!(atlas.glyphs.contains_key(&kept_key));
    }

    #[test]
    fn oversized_ui_raster_never_schedules_atlas_exhaustion() {
        let mut atlas = UiAtlasState::new(10, 10);
        let key_a = glyph_key('A');
        let staged_a = atlas.stage_raster(&raster(6, 4));
        let slot_a = staged_a.slot.expect("valid glyph gets an atlas slot");
        atlas.glyphs.insert(key_a, staged_a);
        let quad = clip_ui_cluster_quad(10.0, 30.0, staged_a, None).unwrap();
        let mut ui_quads: Vec<Vertex> =
            ui_cluster_quad_vertices(quad, (10, 10), Rgba::WHITE).to_vec();

        // Oversized and zero-dimension rasters can never fit any reset, so
        // they must fail closed without clearing caches or scheduling reset.
        for (width, height) in [(11, 1), (1, 11), (0, 4), (4, 0)] {
            assert!(atlas.stage_raster(&raster(width, height)).slot.is_none());
            assert_eq!(atlas.glyphs.get(&key_a).and_then(|g| g.slot), Some(slot_a));
            assert_eq!(ui_quads.len(), 6);
            assert!(
                !atlas.finish_frame(&mut ui_quads),
                "impossible raster {width}x{height} must not request reset"
            );
            assert_eq!(ui_quads.len(), 6);
        }

        // The existing atlas still packs valid glyphs without reset/reuse.
        let next = atlas.stage_raster(&raster(3, 4));
        let next_slot = next.slot.expect("atlas retains remaining capacity");
        assert_ne!(next_slot, slot_a);
        assert_eq!((next_slot.x, next_slot.y), (7, 0));
    }
}

/// Maximum grapheme codepoints accepted from the pinned Ghostty cell API.
/// The library's page storage caps a stored cluster at 64 codepoints; the
/// renderer refuses anything larger instead of truncating or allocating it.
pub const MAX_GHOSTTY_GRAPHEME_CODEPOINTS: usize = 64;

/// One physical cell's full Ghostty grapheme cluster.
///
/// The base scalar stays inline so ordinary one-codepoint cells do not
/// allocate. Extra combining codepoints are stored as an exact bounded slice
/// only when the cell actually carries a multi-codepoint cluster.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GhosttyGrapheme {
    base: u32,
    extra: Box<[u32]>,
}

impl GhosttyGrapheme {
    /// Build a cluster from ordered codepoints. Returns `None` above the
    /// fixed adapter cap so callers fail closed rather than truncating.
    pub fn from_codepoints(codepoints: &[u32]) -> Option<Self> {
        if codepoints.len() > MAX_GHOSTTY_GRAPHEME_CODEPOINTS {
            return None;
        }
        let Some((&base, extra)) = codepoints.split_first() else {
            return Some(Self::default());
        };
        Some(Self {
            base,
            extra: extra.into(),
        })
    }

    pub fn len(&self) -> usize {
        usize::from(self.base != 0) + self.extra.len()
    }

    pub fn is_empty(&self) -> bool {
        self.base == 0 && self.extra.is_empty()
    }

    pub fn codepoints(&self) -> impl Iterator<Item = u32> + '_ {
        (self.base != 0)
            .then_some(self.base)
            .into_iter()
            .chain(self.extra.iter().copied())
    }
}

impl fmt::Display for GhosttyGrapheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for codepoint in self.codepoints() {
            if let Some(ch) = char::from_u32(codepoint) {
                f.write_char(ch)?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GhosttyCellWide {
    Narrow,
    Wide,
    SpacerTail,
    SpacerHead,
}

/// Renderer-facing cursor shape reported by the Ghostty render-state cursor
/// snapshot. Legacy draw paths default to [`Self::Block`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GhosttyCursorShape {
    #[default]
    Block,
    Bar,
    Underline,
    HollowBlock,
}

#[derive(Debug, Clone, Copy)]
pub struct GhosttyCell {
    pub ch: char,
    pub fg: Rgba,
    pub bg: Option<Rgba>,
    pub bold: bool,
    pub inverse: bool,
    /// Engine-neutral native-selection marker. Search highlights compose
    /// below a selected cell without exposing any FFI selection handle.
    pub selected: bool,
}

/// One physical Ghostty cell with its full grapheme cluster and width tag.
#[derive(Debug, Clone, PartialEq)]
pub struct GhosttyRichCell {
    pub ch: char,
    pub grapheme: GhosttyGrapheme,
    pub wide: GhosttyCellWide,
    pub fg: Rgba,
    pub bg: Option<Rgba>,
    pub bold: bool,
    pub inverse: bool,
    pub selected: bool,
}

#[derive(Debug, Clone)]
pub struct GhosttyRichFrame {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<GhosttyRichCell>,
    pub cursor_x: usize,
    pub cursor_y: usize,
    pub cursor_visible: bool,
}

impl GhosttyRichFrame {
    /// Bounds-checked physical-cell accessor for the rich frame.
    pub fn cell(&self, x: usize, y: usize) -> Option<&GhosttyRichCell> {
        if x >= self.cols || y >= self.rows {
            return None;
        }
        self.cells.get(y.checked_mul(self.cols)?.checked_add(x)?)
    }

    pub fn cursor_in_bounds(&self) -> bool {
        self.cursor_x < self.cols && self.cursor_y < self.rows
    }
}

#[derive(Debug, Clone)]
pub struct GhosttyFrame {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<GhosttyCell>,
    pub cursor_x: usize,
    pub cursor_y: usize,
    pub cursor_visible: bool,
}

impl GhosttyFrame {
    /// Bounds-checked cell accessor.
    ///
    /// A frame whose cell buffer is shorter than its declared grid yields
    /// `None` instead of indexing past the buffer.
    pub fn cell(&self, x: usize, y: usize) -> Option<&GhosttyCell> {
        if x >= self.cols || y >= self.rows {
            return None;
        }
        self.cells.get(y.checked_mul(self.cols)?.checked_add(x)?)
    }

    /// Whether the cursor sits inside the frame's own grid.
    pub fn cursor_in_bounds(&self) -> bool {
        self.cursor_x < self.cols && self.cursor_y < self.rows
    }
}

#[cfg(test)]
mod ghostty_frame_tests {
    use super::{GhosttyCell, GhosttyFrame, GhosttyGrapheme, MAX_GHOSTTY_GRAPHEME_CODEPOINTS};
    use crate::quad::Rgba;

    fn cell(ch: char) -> GhosttyCell {
        GhosttyCell {
            ch,
            fg: Rgba::rgb(1.0, 1.0, 1.0),
            bg: None,
            bold: false,
            inverse: false,
            selected: false,
        }
    }

    fn frame(cols: usize, rows: usize) -> GhosttyFrame {
        GhosttyFrame {
            cols,
            rows,
            cells: vec![cell(' '); cols * rows],
            cursor_x: 0,
            cursor_y: 0,
            cursor_visible: true,
        }
    }

    #[test]
    fn cells_are_addressed_row_major() {
        let mut f = frame(3, 2);
        f.cells[4] = cell('x');
        assert_eq!(f.cell(1, 1).unwrap().ch, 'x');
        assert_eq!(f.cell(0, 0).unwrap().ch, ' ');
    }

    #[test]
    fn cells_outside_the_grid_are_none() {
        let f = frame(3, 2);
        assert!(f.cell(3, 0).is_none());
        assert!(f.cell(0, 2).is_none());
        assert!(f.cell(usize::MAX, 0).is_none());
    }

    #[test]
    fn a_short_buffer_never_indexes_out_of_range() {
        let mut f = frame(4, 4);
        f.cells.truncate(5);
        assert!(f.cell(0, 0).is_some());
        assert!(f.cell(0, 1).is_some());
        assert!(f.cell(1, 1).is_none());
        assert!(f.cell(3, 3).is_none());
    }

    #[test]
    fn cursor_bounds_are_checked_against_the_frame() {
        let mut f = frame(4, 2);
        assert!(f.cursor_in_bounds());
        f.cursor_x = 3;
        f.cursor_y = 1;
        assert!(f.cursor_in_bounds());
        f.cursor_x = 4;
        assert!(!f.cursor_in_bounds());
        f.cursor_x = 0;
        f.cursor_y = 2;
        assert!(!f.cursor_in_bounds());
    }

    #[test]
    fn ghostty_grapheme_keeps_full_cluster_with_bounded_capacity() {
        assert_eq!(MAX_GHOSTTY_GRAPHEME_CODEPOINTS, 64);
        let combined = GhosttyGrapheme::from_codepoints(&[b'e' as u32, 0x301]).unwrap();
        assert_eq!(combined.len(), 2);
        assert_eq!(
            combined.codepoints().collect::<Vec<_>>(),
            vec![b'e' as u32, 0x301]
        );
        assert_eq!(combined.to_string(), "e\u{301}");

        let full = vec![0x61; MAX_GHOSTTY_GRAPHEME_CODEPOINTS];
        let full = GhosttyGrapheme::from_codepoints(&full).unwrap();
        assert_eq!(full.len(), MAX_GHOSTTY_GRAPHEME_CODEPOINTS);

        let above = vec![0x61; MAX_GHOSTTY_GRAPHEME_CODEPOINTS + 1];
        assert!(
            GhosttyGrapheme::from_codepoints(&above).is_none(),
            "oversized clusters must be refused instead of truncated"
        );

        let empty = GhosttyGrapheme::from_codepoints(&[]).unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.to_string(), "");
    }
}

#[cfg(test)]
mod ghostty_rich_frame_tests {
    use super::{
        ghostty_cursor_overlay_plan, ghostty_rich_cell_plan, ghostty_rich_glyph_width,
        ghostty_rich_text_style, new_ui_quads, persist_ui_cluster_glyph, ui_cluster_key,
        ui_text_baseline_px, GhosttyCellWide, GhosttyCursorOverlayPlan, GhosttyCursorRect,
        GhosttyCursorRects, GhosttyCursorShape, GhosttyGrapheme, GhosttyRichCell, GhosttyRichFrame,
        SearchMark, UiClusterKey, UiGlyph, Viewport, GHOSTTY_CURSOR_MAX_RECTS, GHOSTTY_CURSOR_RGBA,
        GHOSTTY_SELECTION_BG, SEARCH_CUR_RGBA, SEARCH_RGBA,
    };
    use crate::atlas::Slot;
    use crate::presentation::{UiFontFamily, UiTextStyle, UI_BODY};
    use crate::quad::{solid_rect_px, Rgba};
    use crate::text::Shaper;
    use crate::theme::APERTURE_INSTRUMENT;
    use std::collections::HashMap;

    const INJECTED_FONT_PX: f32 = 17.25;
    const INJECTED_LINE_HEIGHT_PX: f32 = 21.5;

    fn rich_cell(
        ch: char,
        codepoints: &[u32],
        wide: GhosttyCellWide,
        fg: Rgba,
        bg: Option<Rgba>,
        inverse: bool,
        selected: bool,
    ) -> GhosttyRichCell {
        GhosttyRichCell {
            ch,
            grapheme: GhosttyGrapheme::from_codepoints(codepoints).unwrap(),
            wide,
            fg,
            bg,
            bold: false,
            inverse,
            selected,
        }
    }

    #[test]
    fn ghostty_rich_frame_addresses_physical_cells_with_bounds_checks() {
        let blank = rich_cell(
            ' ',
            &[],
            GhosttyCellWide::Narrow,
            Rgba::WHITE,
            None,
            false,
            false,
        );
        let mut frame = GhosttyRichFrame {
            cols: 3,
            rows: 2,
            cells: vec![blank; 6],
            cursor_x: 0,
            cursor_y: 0,
            cursor_visible: true,
        };
        frame.cells[4] = rich_cell(
            'x',
            &[b'x' as u32],
            GhosttyCellWide::Narrow,
            Rgba::WHITE,
            None,
            false,
            false,
        );
        assert_eq!(frame.cell(1, 1).unwrap().ch, 'x');
        assert_eq!(frame.cell(0, 0).unwrap().ch, ' ');
        assert!(frame.cell(3, 0).is_none());
        assert!(frame.cell(0, 2).is_none());
        assert!(frame.cell(usize::MAX, 0).is_none());
        frame.cells.truncate(5);
        assert!(frame.cell(2, 1).is_none());
        assert!(frame.cell(1, 0).is_some());
        assert!(frame.cursor_in_bounds());
        frame.cursor_x = 3;
        assert!(!frame.cursor_in_bounds());
    }

    #[test]
    fn ghostty_rich_glyph_regions_draw_wide_leads_once_and_never_spacers() {
        let fg = Rgba::rgb(0.85, 0.85, 0.85);
        let wide = rich_cell(
            '界',
            &[0x754c],
            GhosttyCellWide::Wide,
            fg,
            None,
            false,
            false,
        );
        assert_eq!(ghostty_rich_glyph_width(&wide, 2, 6), Some(2));
        assert_eq!(
            ghostty_rich_glyph_width(&wide, 5, 6),
            Some(1),
            "a wide lead at the right edge is clipped to its visible cell"
        );
        assert_eq!(ghostty_rich_glyph_width(&wide, 6, 6), None);

        for wide_kind in [GhosttyCellWide::SpacerTail, GhosttyCellWide::SpacerHead] {
            let spacer = rich_cell(' ', &[], wide_kind, fg, None, false, false);
            assert_eq!(
                ghostty_rich_glyph_width(&spacer, 3, 6),
                None,
                "spacer cells must never duplicate a glyph"
            );
        }

        let combined = rich_cell(
            'e',
            &[b'e' as u32, 0x301],
            GhosttyCellWide::Narrow,
            fg,
            None,
            false,
            false,
        );
        assert_eq!(ghostty_rich_glyph_width(&combined, 0, 6), Some(1));

        let blank = rich_cell(' ', &[], GhosttyCellWide::Narrow, fg, None, false, false);
        assert_eq!(ghostty_rich_glyph_width(&blank, 0, 6), None);
        let space = rich_cell(
            ' ',
            &[b' ' as u32],
            GhosttyCellWide::Narrow,
            fg,
            None,
            false,
            false,
        );
        assert_eq!(ghostty_rich_glyph_width(&space, 0, 6), None);

        let space_with_combining_mark = rich_cell(
            ' ',
            &[b' ' as u32, 0x301],
            GhosttyCellWide::Narrow,
            fg,
            None,
            false,
            false,
        );
        assert_eq!(
            ghostty_rich_glyph_width(&space_with_combining_mark, 0, 6),
            Some(1),
            "a space-based grapheme with a combining mark must be shaped"
        );
    }

    #[test]
    fn ghostty_rich_text_style_maps_bold_and_reset_to_only_weight() {
        let reset = rich_cell(
            'b',
            &[b'b' as u32],
            GhosttyCellWide::Narrow,
            Rgba::WHITE,
            None,
            false,
            false,
        );
        let mut bold = reset.clone();
        bold.bold = true;

        let reset_style =
            ghostty_rich_text_style(&reset, INJECTED_FONT_PX, INJECTED_LINE_HEIGHT_PX);
        let bold_style = ghostty_rich_text_style(&bold, INJECTED_FONT_PX, INJECTED_LINE_HEIGHT_PX);
        assert_eq!(
            reset_style.size_px, INJECTED_FONT_PX,
            "rich style must use the injected font size, not UI_BODY's 15.5"
        );
        assert_eq!(
            reset_style.line_height_px, INJECTED_LINE_HEIGHT_PX,
            "rich style must use the injected line height, not UI_BODY's 20"
        );
        assert_eq!(
            reset_style.family,
            UiFontFamily::Monospace,
            "rich cells keep the monospace family"
        );
        assert_eq!(
            reset_style.tracking_px, UI_BODY.tracking_px,
            "rich cells keep UI_BODY tracking"
        );
        assert_eq!(bold_style.weight, 700, "bold rich cells request weight 700");
        assert_eq!(
            reset_style.weight, 400,
            "reset rich cells request weight 400"
        );
        assert_eq!(
            bold_style,
            UiTextStyle {
                size_px: INJECTED_FONT_PX,
                line_height_px: INJECTED_LINE_HEIGHT_PX,
                weight: 700,
                ..UI_BODY
            },
            "bold rich-cell style must preserve family/tracking and use injected metrics"
        );
        assert_eq!(
            reset_style,
            UiTextStyle {
                size_px: INJECTED_FONT_PX,
                line_height_px: INJECTED_LINE_HEIGHT_PX,
                weight: 400,
                ..UI_BODY
            },
            "reset rich-cell style must preserve family/tracking and use injected metrics"
        );
        assert_eq!(
            UiTextStyle {
                weight: reset_style.weight,
                ..bold_style
            },
            reset_style,
            "bold and reset rich-cell styles must differ only in weight"
        );
    }

    #[test]
    fn ghostty_rich_text_style_uses_terminal_shaper_cell_size_metrics() {
        let cell = rich_cell(
            'b',
            &[b'b' as u32],
            GhosttyCellWide::Narrow,
            Rgba::WHITE,
            None,
            false,
            false,
        );
        let shaper = Shaper::new(17.0);
        let (font_size, line_height) = shaper.cell_size();
        assert_eq!(
            (font_size, line_height),
            (17.0, 21.25),
            "fixture must exercise a non-default shaper metric pair"
        );
        let style = ghostty_rich_text_style(&cell, font_size, line_height);
        assert_eq!(
            style.size_px, font_size,
            "rich style must use the terminal shaper's font_size"
        );
        assert_eq!(
            style.line_height_px, line_height,
            "rich style must use the terminal shaper's line_height"
        );
        assert_ne!(
            style.size_px, UI_BODY.size_px,
            "rich style must not fall back to UI_BODY's 15.5px font size"
        );
        assert_eq!(style.weight, 400);
        assert_eq!(style.family, UiFontFamily::Monospace);
        assert_eq!(style.tracking_px, UI_BODY.tracking_px);
    }

    #[test]
    fn ghostty_rich_placement_baseline_uses_injected_metrics_and_preserves_legacy_body() {
        let cell = rich_cell(
            'b',
            &[b'b' as u32],
            GhosttyCellWide::Narrow,
            Rgba::WHITE,
            None,
            false,
            false,
        );
        let style = ghostty_rich_text_style(&cell, INJECTED_FONT_PX, INJECTED_LINE_HEIGHT_PX);
        let baseline = ui_text_baseline_px(40.0, 30.0, style);
        let expected = 40.0 + (30.0 - INJECTED_LINE_HEIGHT_PX) * 0.5 + INJECTED_FONT_PX * 0.82;
        assert!(
            (baseline - expected).abs() < 0.001,
            "rich baseline {baseline} != expected {expected}"
        );
        assert!(
            (baseline - 58.395).abs() < 0.001,
            "rich baseline {baseline} must track injected metrics, not UI_BODY"
        );

        let legacy = ui_text_baseline_px(40.0, 30.0, UI_BODY);
        assert!(
            (legacy - 57.71).abs() < 0.001,
            "legacy UI_BODY baseline changed: {legacy}"
        );

        let short = ui_text_baseline_px(40.0, 18.0, style);
        let expected_short = 40.0 + INJECTED_FONT_PX * 0.82;
        assert!(
            (short - expected_short).abs() < 0.001,
            "short-cell rich baseline {short} != expected {expected_short}"
        );
    }

    #[test]
    fn ghostty_rich_bold_and_reset_styles_use_distinct_ui_cluster_cache_keys() {
        let reset = rich_cell(
            'g',
            &[b'g' as u32],
            GhosttyCellWide::Narrow,
            Rgba::WHITE,
            None,
            false,
            false,
        );
        let mut bold = reset.clone();
        bold.bold = true;

        let reset_key = ui_cluster_key(
            "g",
            ghostty_rich_text_style(&reset, INJECTED_FONT_PX, INJECTED_LINE_HEIGHT_PX),
        );
        let bold_key = ui_cluster_key(
            "g",
            ghostty_rich_text_style(&bold, INJECTED_FONT_PX, INJECTED_LINE_HEIGHT_PX),
        );
        assert_eq!(reset_key.cluster, bold_key.cluster);
        assert_eq!(reset_key.size_bits, INJECTED_FONT_PX.to_bits());
        assert_eq!(bold_key.size_bits, INJECTED_FONT_PX.to_bits());
        assert_eq!(
            reset_key.line_height_bits,
            INJECTED_LINE_HEIGHT_PX.to_bits()
        );
        assert_eq!(reset_key.family, UiFontFamily::Monospace);
        assert_eq!(reset_key.weight, 400);
        assert_eq!(bold_key.weight, 700);
        assert_ne!(
            reset_key,
            ui_cluster_key("g", UI_BODY),
            "rich cluster cache keys must not reuse UI_BODY metrics"
        );
        assert_ne!(
            reset_key, bold_key,
            "bold and reset rich cells must not share a UI cluster cache key"
        );

        let mut cache: HashMap<UiClusterKey, UiGlyph> = HashMap::new();
        let reset_glyph = UiGlyph {
            slot: Some(Slot {
                x: 1,
                y: 2,
                w: 3,
                h: 4,
            }),
            offset_x: 0,
            offset_y: 0,
            advance: 5.0,
        };
        let bold_glyph = UiGlyph {
            slot: Some(Slot {
                x: 5,
                y: 6,
                w: 7,
                h: 8,
            }),
            offset_x: 0,
            offset_y: 0,
            advance: 9.0,
        };
        persist_ui_cluster_glyph(&mut cache, reset_key.clone(), reset_glyph);
        persist_ui_cluster_glyph(&mut cache, bold_key.clone(), bold_glyph);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&reset_key).unwrap().slot, reset_glyph.slot);
        assert_eq!(cache.get(&bold_key).unwrap().slot, bold_glyph.slot);
    }

    #[test]
    fn ghostty_rich_cell_fills_and_overlays_stay_physical_and_ordered() {
        let fg = Rgba::from_hex(0x112233);
        let bg = Rgba::from_hex(0x445566);
        let default_bg = Rgba::from_hex(0x080C14);

        let lead = rich_cell(
            '界',
            &[0x754c],
            GhosttyCellWide::Wide,
            fg,
            Some(bg),
            false,
            false,
        );
        let normal = ghostty_rich_cell_plan(&lead, 2, 6, false, None, default_bg);
        assert_eq!(normal.fill, Some(bg));
        assert_eq!(normal.ink, fg);
        assert_eq!(normal.glyph_width, Some(2));

        let search =
            ghostty_rich_cell_plan(&lead, 2, 6, false, Some(SearchMark::Match), default_bg);
        assert_eq!(search.fill, Some(SEARCH_RGBA));
        assert_eq!(search.ink, Rgba::WHITE);
        assert_eq!(search.glyph_width, Some(2));

        let selected_lead = rich_cell(
            '界',
            &[0x754c],
            GhosttyCellWide::Wide,
            fg,
            Some(bg),
            false,
            true,
        );
        let selection = ghostty_rich_cell_plan(
            &selected_lead,
            2,
            6,
            false,
            Some(SearchMark::Selected),
            default_bg,
        );
        assert_eq!(selection.fill, Some(APERTURE_INSTRUMENT.cyan));
        assert_eq!(selection.ink, APERTURE_INSTRUMENT.space);
        assert_eq!(selection.glyph_width, Some(2));

        let tail = rich_cell(
            ' ',
            &[],
            GhosttyCellWide::SpacerTail,
            fg,
            Some(bg),
            false,
            true,
        );
        let tail_selected =
            ghostty_rich_cell_plan(&tail, 3, 6, false, Some(SearchMark::Selected), default_bg);
        assert_eq!(tail_selected.fill, Some(APERTURE_INSTRUMENT.cyan));
        assert_eq!(tail_selected.ink, APERTURE_INSTRUMENT.space);
        assert_eq!(tail_selected.glyph_width, None);

        let tail_cursor =
            ghostty_rich_cell_plan(&tail, 3, 6, true, Some(SearchMark::Selected), default_bg);
        assert_eq!(tail_cursor.fill, Some(GHOSTTY_CURSOR_RGBA));
        assert_eq!(tail_cursor.ink, default_bg);
        assert_eq!(tail_cursor.glyph_width, None);

        let tail_selection_default =
            rich_cell(' ', &[], GhosttyCellWide::SpacerTail, fg, None, false, true);
        let tail_default_selection = ghostty_rich_cell_plan(
            &tail_selection_default,
            3,
            6,
            false,
            Some(SearchMark::Selected),
            default_bg,
        );
        assert_eq!(tail_default_selection.fill, Some(APERTURE_INSTRUMENT.cyan));
        assert_eq!(tail_default_selection.ink, APERTURE_INSTRUMENT.space);
        assert_eq!(tail_default_selection.glyph_width, None);

        let head = rich_cell(
            ' ',
            &[],
            GhosttyCellWide::SpacerHead,
            fg,
            Some(bg),
            false,
            false,
        );
        let head_search =
            ghostty_rich_cell_plan(&head, 3, 6, false, Some(SearchMark::Match), default_bg);
        assert_eq!(head_search.fill, Some(SEARCH_RGBA));
        assert_eq!(head_search.ink, Rgba::WHITE);
        assert_eq!(head_search.glyph_width, None);

        let current =
            ghostty_rich_cell_plan(&lead, 2, 6, false, Some(SearchMark::Selected), default_bg);
        assert_eq!(current.fill, Some(SEARCH_CUR_RGBA));
        assert_eq!(current.ink, Rgba::WHITE);

        let inverse = rich_cell(
            'v',
            &[b'v' as u32],
            GhosttyCellWide::Narrow,
            fg,
            Some(bg),
            true,
            false,
        );
        let inverse = ghostty_rich_cell_plan(&inverse, 0, 6, false, None, default_bg);
        assert_eq!(inverse.fill, Some(fg));
        assert_eq!(inverse.ink, bg);
        assert_eq!(inverse.glyph_width, Some(1));
    }

    fn cursor_plan_frame(
        cursor_x: usize,
        cursor_y: usize,
        wide: GhosttyCellWide,
    ) -> GhosttyRichFrame {
        let cell = rich_cell(
            'x',
            &[b'x' as u32],
            wide,
            Rgba::rgb(0.85, 0.85, 0.85),
            None,
            false,
            false,
        );
        GhosttyRichFrame {
            cols: 6,
            rows: 3,
            cells: vec![cell; 18],
            cursor_x,
            cursor_y,
            cursor_visible: true,
        }
    }

    fn vp() -> Viewport {
        Viewport {
            x: 10,
            y: 4,
            cols: 6,
            rows: 3,
        }
    }

    #[test]
    fn red_wide_cursor_spans_two_cells() {
        let base = 6;
        let mut cells = vec![
            rich_cell(
                'a',
                &[b'a' as u32],
                GhosttyCellWide::Narrow,
                Rgba::rgb(0.8, 0.8, 0.8),
                None,
                false,
                false
            );
            18
        ];
        cells[base + 2] = rich_cell(
            'W',
            &[b'W' as u32],
            GhosttyCellWide::Wide,
            Rgba::rgb(0.8, 0.8, 0.8),
            None,
            false,
            false,
        );
        cells[base + 3] = rich_cell(
            ' ',
            &[],
            GhosttyCellWide::SpacerTail,
            Rgba::rgb(0.8, 0.8, 0.8),
            None,
            false,
            false,
        );

        for cursor_x in [2usize, 3usize] {
            let frame = GhosttyRichFrame {
                cols: 6,
                rows: 3,
                cells: cells.clone(),
                cursor_x,
                cursor_y: 1,
                cursor_visible: true,
            };
            let plan =
                ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Underline)
                    .expect("wide cursor plan");
            assert!(
                !plan.overlays.as_slice().is_empty(),
                "wide cursor must draw an underline across its span"
            );
            assert_eq!(plan.overlays.as_slice()[0].width, 16.0);
        }
    }

    fn wide_pair_frame(lead_x: usize, cursor_x: usize) -> GhosttyRichFrame {
        let base = 6;
        let mut cells = vec![
            rich_cell(
                'a',
                &[b'a' as u32],
                GhosttyCellWide::Narrow,
                Rgba::rgb(0.8, 0.8, 0.8),
                None,
                false,
                false
            );
            18
        ];
        cells[base + lead_x] = rich_cell(
            'W',
            &[b'W' as u32],
            GhosttyCellWide::Wide,
            Rgba::rgb(0.8, 0.8, 0.8),
            None,
            false,
            false,
        );
        cells[base + lead_x + 1] = rich_cell(
            ' ',
            &[],
            GhosttyCellWide::SpacerTail,
            Rgba::rgb(0.8, 0.8, 0.8),
            None,
            false,
            false,
        );
        GhosttyRichFrame {
            cols: 6,
            rows: 3,
            cells,
            cursor_x,
            cursor_y: 1,
            cursor_visible: true,
        }
    }

    #[test]
    fn ghostty_cursor_overlay_plan_wide_lead_four_shapes() {
        let frame = wide_pair_frame(2, 2);
        let left = 12.0 * 8.0;
        let top = 5.0 * 16.0;
        let span_w = 16.0;
        let ch = 16.0;
        for shape in [
            GhosttyCursorShape::Block,
            GhosttyCursorShape::Bar,
            GhosttyCursorShape::Underline,
            GhosttyCursorShape::HollowBlock,
        ] {
            let plan = ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), shape).unwrap();
            assert_eq!(plan.cursor_x, 2);
            if shape == GhosttyCursorShape::Block {
                assert!(plan.block);
                assert!(plan.overlays.as_slice().is_empty());
            } else {
                assert!(!plan.block);
                assert!(!plan.overlays.as_slice().is_empty());
                for rect in plan.overlays.as_slice() {
                    assert!(rect.x >= left && rect.x + rect.width <= left + span_w + 0.001);
                    assert!(rect.y >= top && rect.y + rect.height <= top + ch + 0.001);
                }
            }
        }
    }

    #[test]
    fn ghostty_cursor_overlay_plan_wide_tail_four_shapes() {
        let frame = wide_pair_frame(2, 3);
        let left = 12.0 * 8.0;
        let top = 5.0 * 16.0;
        let span_w = 16.0;
        let ch = 16.0;
        for shape in [
            GhosttyCursorShape::Block,
            GhosttyCursorShape::Bar,
            GhosttyCursorShape::Underline,
            GhosttyCursorShape::HollowBlock,
        ] {
            let plan = ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), shape).unwrap();
            assert_eq!(plan.cursor_x, 2);
            if shape == GhosttyCursorShape::Block {
                assert!(plan.block);
                assert!(plan.overlays.as_slice().is_empty());
            } else {
                assert!(!plan.block);
                assert!(!plan.overlays.as_slice().is_empty());
                for rect in plan.overlays.as_slice() {
                    assert!(rect.x >= left && rect.x + rect.width <= left + span_w + 0.001);
                    assert!(rect.y >= top && rect.y + rect.height <= top + ch + 0.001);
                }
            }
        }
    }

    #[test]
    fn ghostty_cursor_overlay_plan_malformed_tail_fails_safe() {
        // orphan tail without wide partner
        let base = 6;
        let mut cells = vec![
            rich_cell(
                'a',
                &[b'a' as u32],
                GhosttyCellWide::Narrow,
                Rgba::rgb(0.8, 0.8, 0.8),
                None,
                false,
                false
            );
            18
        ];
        cells[base + 3] = rich_cell(
            ' ',
            &[],
            GhosttyCellWide::SpacerTail,
            Rgba::rgb(0.8, 0.8, 0.8),
            None,
            false,
            false,
        );
        let frame = GhosttyRichFrame {
            cols: 6,
            rows: 3,
            cells,
            cursor_x: 3,
            cursor_y: 1,
            cursor_visible: true,
        };
        assert!(
            ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Underline)
                .is_none()
        );

        // wide lead without spacer tail
        let mut cells = vec![
            rich_cell(
                'a',
                &[b'a' as u32],
                GhosttyCellWide::Narrow,
                Rgba::rgb(0.8, 0.8, 0.8),
                None,
                false,
                false
            );
            18
        ];
        cells[base + 2] = rich_cell(
            'W',
            &[b'W' as u32],
            GhosttyCellWide::Wide,
            Rgba::rgb(0.8, 0.8, 0.8),
            None,
            false,
            false,
        );
        let frame = GhosttyRichFrame {
            cols: 6,
            rows: 3,
            cells,
            cursor_x: 2,
            cursor_y: 1,
            cursor_visible: true,
        };
        assert!(
            ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Underline)
                .is_none()
        );

        // column-zero orphan tail cannot underflow
        let base = 6;
        let mut cells = vec![
            rich_cell(
                'a',
                &[b'a' as u32],
                GhosttyCellWide::Narrow,
                Rgba::rgb(0.8, 0.8, 0.8),
                None,
                false,
                false
            );
            18
        ];
        cells[base] = rich_cell(
            ' ',
            &[],
            GhosttyCellWide::SpacerTail,
            Rgba::rgb(0.8, 0.8, 0.8),
            None,
            false,
            false,
        );
        let frame = GhosttyRichFrame {
            cols: 6,
            rows: 3,
            cells,
            cursor_x: 0,
            cursor_y: 1,
            cursor_visible: true,
        };
        assert!(
            ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Underline)
                .is_none()
        );
    }

    #[test]
    fn ghostty_cursor_overlay_plan_clipping_last_cell_wide() {
        let frame = wide_pair_frame(4, 4);
        let plan =
            ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Underline)
                .unwrap();
        assert_eq!(plan.overlays.as_slice()[0].width, 16.0);

        // viewport clipped so the tail cell is not visible
        let clipped_vp = Viewport {
            x: 10,
            y: 4,
            cols: 5,
            rows: 3,
        };
        assert!(ghostty_cursor_overlay_plan(
            &wide_pair_frame(4, 4),
            clipped_vp,
            (8, 16),
            GhosttyCursorShape::Underline
        )
        .is_none());
    }

    #[test]
    fn ghostty_cursor_overlay_plan_hidden_and_missing() {
        let mut frame = wide_pair_frame(2, 2);
        frame.cursor_visible = false;
        assert!(
            ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Bar).is_none()
        );

        frame.cursor_visible = true;
        frame.cursor_x = 99;
        assert!(
            ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Bar).is_none()
        );

        let short_frame = GhosttyRichFrame {
            cols: 6,
            rows: 3,
            cells: Vec::new(),
            cursor_x: 2,
            cursor_y: 1,
            cursor_visible: true,
        };
        assert!(
            ghostty_cursor_overlay_plan(&short_frame, vp(), (8, 16), GhosttyCursorShape::Bar)
                .is_none()
        );
    }

    #[test]
    fn ghostty_cursor_overlay_plan_preserves_search_selection_layers() {
        let frame = cursor_plan_frame(2, 1, GhosttyCellWide::Narrow);
        let plan =
            ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Bar).unwrap();
        assert!(!plan.block);
        assert_eq!(plan.overlays.as_slice().len(), 1);
    }

    #[test]
    fn ghostty_cursor_overlay_plan_matches_all_pinned_shapes() {
        let frame = cursor_plan_frame(2, 1, GhosttyCellWide::Narrow);
        let left = 96.0;
        let top = 80.0;
        let cw = 8.0;
        let ch = 16.0;

        let block = ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Block)
            .expect("block cursor plan");
        assert_eq!(
            block,
            GhosttyCursorOverlayPlan {
                cursor_x: 2,
                cursor_y: 1,
                block: true,
                overlays: GhosttyCursorRects::EMPTY,
            }
        );

        let bar = ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Bar)
            .expect("bar cursor plan");
        assert!(!bar.block, "bar cursor must not invert the cell");
        assert_eq!(
            bar.overlays.as_slice(),
            &[GhosttyCursorRect {
                x: left,
                y: top,
                width: 1.0,
                height: ch,
            }][..]
        );

        let underline =
            ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Underline)
                .expect("underline cursor plan");
        assert!(
            !underline.block,
            "underline cursor must not invert the cell"
        );
        assert_eq!(
            underline.overlays.as_slice(),
            &[GhosttyCursorRect {
                x: left,
                y: top + ch - 2.0,
                width: cw,
                height: 2.0,
            }][..]
        );

        let hollow =
            ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::HollowBlock)
                .expect("hollow block cursor plan");
        assert!(!hollow.block, "hollow block must not invert the cell");
        assert_eq!(
            hollow.overlays.as_slice(),
            &[
                GhosttyCursorRect {
                    x: left,
                    y: top,
                    width: cw,
                    height: 1.0,
                },
                GhosttyCursorRect {
                    x: left,
                    y: top + ch - 1.0,
                    width: cw,
                    height: 1.0,
                },
                GhosttyCursorRect {
                    x: left,
                    y: top + 1.0,
                    width: 1.0,
                    height: ch - 2.0,
                },
                GhosttyCursorRect {
                    x: left + cw - 1.0,
                    y: top + 1.0,
                    width: 1.0,
                    height: ch - 2.0,
                },
            ][..]
        );
    }

    #[test]
    fn ghostty_cursor_overlay_plan_fixed_capacity_counts_and_rects() {
        assert_eq!(
            std::mem::size_of::<GhosttyCursorRects>(),
            std::mem::size_of::<[GhosttyCursorRect; GHOSTTY_CURSOR_MAX_RECTS]>()
                + std::mem::size_of::<usize>(),
            "cursor rectangles must stay inline; a Vec or other heap container changes this size"
        );

        let frame = cursor_plan_frame(2, 1, GhosttyCellWide::Narrow);
        let left = 96.0;
        let top = 80.0;
        let cw = 8.0;
        let ch = 16.0;

        let block = ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Block)
            .expect("block cursor plan");
        assert_eq!(block.overlays.as_slice().len(), 0);

        let bar = ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Bar)
            .expect("bar cursor plan");
        assert_eq!(
            bar.overlays.as_slice(),
            &[GhosttyCursorRect {
                x: left,
                y: top,
                width: 1.0,
                height: ch,
            }][..]
        );
        assert_eq!(bar.overlays.as_slice().len(), 1);

        let underline =
            ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Underline)
                .expect("underline cursor plan");
        assert_eq!(
            underline.overlays.as_slice(),
            &[GhosttyCursorRect {
                x: left,
                y: top + ch - 2.0,
                width: cw,
                height: 2.0,
            }][..]
        );
        assert_eq!(underline.overlays.as_slice().len(), 1);

        let hollow =
            ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::HollowBlock)
                .expect("hollow block cursor plan");
        assert_eq!(
            hollow.overlays.as_slice(),
            &[
                GhosttyCursorRect {
                    x: left,
                    y: top,
                    width: cw,
                    height: 1.0,
                },
                GhosttyCursorRect {
                    x: left,
                    y: top + ch - 1.0,
                    width: cw,
                    height: 1.0,
                },
                GhosttyCursorRect {
                    x: left,
                    y: top + 1.0,
                    width: 1.0,
                    height: ch - 2.0,
                },
                GhosttyCursorRect {
                    x: left + cw - 1.0,
                    y: top + 1.0,
                    width: 1.0,
                    height: ch - 2.0,
                },
            ][..]
        );
        assert_eq!(hollow.overlays.as_slice().len(), GHOSTTY_CURSOR_MAX_RECTS);

        let tiny =
            ghostty_cursor_overlay_plan(&frame, vp(), (2, 2), GhosttyCursorShape::HollowBlock)
                .expect("tiny hollow block cursor plan");
        assert_eq!(
            tiny.overlays.as_slice(),
            &[GhosttyCursorRect {
                x: 12.0 * 2.0,
                y: 5.0 * 2.0,
                width: 2.0,
                height: 2.0,
            }][..]
        );
        assert_eq!(tiny.overlays.as_slice().len(), 1);
    }

    #[test]
    fn ghostty_cursor_overlay_plan_tiny_cells_keep_minimum_nonzero_strokes() {
        for (cell_w, cell_h) in [(1, 1), (1, 2), (2, 1), (2, 2), (3, 3)] {
            let frame = cursor_plan_frame(2, 1, GhosttyCellWide::Narrow);
            let left = 12.0 * cell_w as f32;
            let top = 5.0 * cell_h as f32;
            for shape in [
                GhosttyCursorShape::Bar,
                GhosttyCursorShape::Underline,
                GhosttyCursorShape::HollowBlock,
            ] {
                let plan = ghostty_cursor_overlay_plan(&frame, vp(), (cell_w, cell_h), shape)
                    .unwrap_or_else(|| panic!("{shape:?} plan for {cell_w}x{cell_h}"));
                assert!(!plan.block, "{shape:?} must use an overlay");
                assert!(
                    !plan.overlays.as_slice().is_empty(),
                    "{shape:?} must draw at least one stroke"
                );
                assert!(
                    plan.overlays.as_slice().len() <= 4,
                    "{shape:?} overlay count must stay bounded"
                );
                for rect in plan.overlays.as_slice() {
                    assert!(rect.width > 0.0, "{shape:?} {:?} width", rect);
                    assert!(rect.height > 0.0, "{shape:?} {:?} height", rect);
                    assert!(
                        rect.x >= left && rect.x + rect.width <= left + cell_w as f32 + 0.001,
                        "{shape:?} {:?} clipped horizontally",
                        rect
                    );
                    assert!(
                        rect.y >= top && rect.y + rect.height <= top + cell_h as f32 + 0.001,
                        "{shape:?} {:?} clipped vertically",
                        rect
                    );
                }
            }
        }
    }

    #[test]
    fn ghostty_cursor_overlay_plan_clips_to_viewport_and_handles_hidden_or_missing_cursor() {
        let mut frame = cursor_plan_frame(2, 1, GhosttyCellWide::Narrow);
        frame.cursor_visible = false;
        assert!(
            ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Bar).is_none(),
            "hidden cursor must not draw an overlay"
        );

        frame.cursor_visible = true;
        frame.cursor_x = 6;
        assert!(
            ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Bar).is_none(),
            "out-of-frame cursor must not draw an overlay"
        );
        frame.cursor_x = 2;
        frame.cursor_y = 3;
        assert!(
            ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Bar).is_none(),
            "out-of-frame row must not draw an overlay"
        );

        frame.cursor_y = 1;
        let clipped_vp = Viewport {
            x: 10,
            y: 4,
            cols: 2,
            rows: 2,
        };
        assert!(
            ghostty_cursor_overlay_plan(&frame, clipped_vp, (8, 16), GhosttyCursorShape::Bar)
                .is_none(),
            "cursor outside the clipped viewport columns must not draw"
        );
        let clipped_rows = Viewport {
            x: 10,
            y: 4,
            cols: 6,
            rows: 1,
        };
        assert!(
            ghostty_cursor_overlay_plan(&frame, clipped_rows, (8, 16), GhosttyCursorShape::Bar)
                .is_none(),
            "cursor outside the clipped viewport rows must not draw"
        );

        let zero_vp = Viewport {
            x: 10,
            y: 4,
            cols: 0,
            rows: 3,
        };
        assert!(
            ghostty_cursor_overlay_plan(&frame, zero_vp, (8, 16), GhosttyCursorShape::Bar)
                .is_none()
        );
        assert!(
            ghostty_cursor_overlay_plan(&frame, vp(), (0, 16), GhosttyCursorShape::Bar).is_none()
        );

        frame.cursor_x = 5;
        frame.cursor_y = 2;
        let last = ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Bar)
            .expect("cursor at the last visible cell");
        assert_eq!(
            last.overlays.as_slice(),
            &[GhosttyCursorRect {
                x: 15.0 * 8.0,
                y: 6.0 * 16.0,
                width: 1.0,
                height: 16.0,
            }][..]
        );

        let short_frame = GhosttyRichFrame {
            cols: 6,
            rows: 3,
            cells: Vec::new(),
            cursor_x: 2,
            cursor_y: 1,
            cursor_visible: true,
        };
        assert!(
            ghostty_cursor_overlay_plan(&short_frame, vp(), (8, 16), GhosttyCursorShape::Bar)
                .is_none(),
            "a missing physical cursor cell must not draw an overlay"
        );
    }

    #[test]
    fn ghostty_cursor_overlay_plan_preserves_normal_ink_and_selection_search_precedence() {
        let default_bg = Rgba::from_hex(0x080C14);
        let fg = Rgba::from_srgb8(0x12, 0x34, 0x56);
        let bg = Rgba::from_srgb8(0x65, 0x43, 0x21);
        let frame = cursor_plan_frame(2, 1, GhosttyCellWide::Narrow);

        for shape in [
            GhosttyCursorShape::Bar,
            GhosttyCursorShape::Underline,
            GhosttyCursorShape::HollowBlock,
        ] {
            let plan = ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), shape).unwrap();
            assert!(!plan.block, "{shape:?} keeps the cell's normal background");
            let normal = rich_cell(
                'x',
                &[b'x' as u32],
                GhosttyCellWide::Narrow,
                fg,
                None,
                false,
                false,
            );
            let cell_plan = ghostty_rich_cell_plan(&normal, 2, 6, false, None, default_bg);
            assert_eq!(cell_plan.fill, None);
            assert_eq!(cell_plan.ink, fg, "normal glyph ink must be preserved");

            let searched =
                ghostty_rich_cell_plan(&normal, 2, 6, false, Some(SearchMark::Match), default_bg);
            assert_eq!(searched.fill, Some(SEARCH_RGBA));
            assert_eq!(searched.ink, Rgba::WHITE);
            let current = ghostty_rich_cell_plan(
                &normal,
                2,
                6,
                false,
                Some(SearchMark::Selected),
                default_bg,
            );
            assert_eq!(current.fill, Some(SEARCH_CUR_RGBA));
            assert_eq!(current.ink, Rgba::WHITE);

            let selected = rich_cell(
                'x',
                &[b'x' as u32],
                GhosttyCellWide::Narrow,
                fg,
                Some(bg),
                false,
                true,
            );
            let selection = ghostty_rich_cell_plan(
                &selected,
                2,
                6,
                false,
                Some(SearchMark::Selected),
                default_bg,
            );
            assert_eq!(
                selection.fill,
                Some(GHOSTTY_SELECTION_BG),
                "native selection wins over search"
            );
            assert_eq!(selection.ink, APERTURE_INSTRUMENT.space);

            let block =
                ghostty_cursor_overlay_plan(&frame, vp(), (8, 16), GhosttyCursorShape::Block)
                    .unwrap();
            assert!(block.block);
            let block_plan =
                ghostty_rich_cell_plan(&normal, 2, 6, true, Some(SearchMark::Selected), default_bg);
            assert_eq!(block_plan.fill, Some(GHOSTTY_CURSOR_RGBA));
            assert_eq!(block_plan.ink, default_bg);
        }
    }

    #[test]
    fn ghostty_cursor_overlay_queue_minimum_capacity_is_preallocated_and_cleared_in_place() {
        let minimum_vertices = GHOSTTY_CURSOR_MAX_RECTS * 6;
        let mut ui_quads = new_ui_quads();
        let initial_capacity = ui_quads.capacity();
        let initial_ptr = ui_quads.as_ptr();
        assert!(
            initial_capacity >= minimum_vertices,
            "cursor overlay queue must start with at least {minimum_vertices} vertex slots"
        );

        // The existing per-frame clear must retain the reserved capacity.
        ui_quads.clear();
        assert_eq!(ui_quads.capacity(), initial_capacity);
        assert_eq!(ui_quads.as_ptr(), initial_ptr);

        // The largest cursor shape (four stroke rects) appends 24 vertices.
        for index in 0..GHOSTTY_CURSOR_MAX_RECTS {
            let offset = index as f32;
            ui_quads.extend(solid_rect_px(
                10.0 + offset,
                20.0 + offset,
                11.0 + offset,
                21.0 + offset,
                [0.5, 0.5],
                Rgba::WHITE,
            ));
        }
        assert_eq!(ui_quads.len(), minimum_vertices);
        assert_eq!(ui_quads.capacity(), initial_capacity);
        assert_eq!(ui_quads.as_ptr(), initial_ptr);

        ui_quads.clear();
        assert_eq!(ui_quads.capacity(), initial_capacity);
    }
}

#[cfg(test)]
mod search_overlay_tests {
    use super::*;
    use crate::quad::Rgba;

    fn span(row: u16, start_col: u16, end_col: u16) -> ViewportSearchSpan {
        ViewportSearchSpan {
            row,
            start_col,
            end_col,
        }
    }

    fn overlay(
        matches: Vec<ViewportSearchSpan>,
        selected: Vec<ViewportSearchSpan>,
    ) -> ViewportSearchOverlay {
        ViewportSearchOverlay { matches, selected }
    }

    fn cell(ch: char, fg: Rgba, bg: Option<Rgba>) -> GhosttyCell {
        GhosttyCell {
            ch,
            fg,
            bg,
            bold: false,
            inverse: false,
            selected: false,
        }
    }

    #[test]
    fn default_background_is_the_theme_srgb_linear_color() {
        assert_eq!(GHOSTTY_DEFAULT_BG, Rgba::from_hex(0x080C14));
    }

    #[test]
    fn search_overlay_plan_clips_spans_to_viewport_and_preserves_inclusive_edges() {
        let vp = Viewport {
            x: 24,
            y: 3,
            cols: 6,
            rows: 3,
        };
        let ov = overlay(
            vec![
                span(0, 2, 4),
                span(1, 0, 5),
                span(2, 4, 99), // right edge clips to 5
                span(2, 6, 6),  // completely outside viewport columns
                span(3, 0, 0),  // outside viewport rows
                span(1, 4, 2),  // invalid reversed span is ignored
            ],
            vec![span(2, 5, 5)],
        );
        let plan = SearchOverlayPlan::new(Some(&ov), vp);
        assert_eq!(plan.mark_at(0, 0), None);
        assert_eq!(plan.mark_at(0, 1), None);
        assert_eq!(plan.mark_at(0, 2), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(0, 4), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(0, 5), None);
        assert_eq!(plan.mark_at(1, 0), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(1, 5), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(2, 2), None);
        assert_eq!(plan.mark_at(2, 4), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(2, 5), Some(SearchMark::Selected));
        assert_eq!(plan.mark_at(3, 0), None);

        // Nonzero viewport origin is applied exactly once when emitting cells.
        assert_eq!(viewport_cell_origin(vp, 2, 0), Some((26, 3)));
        assert_eq!(viewport_cell_origin(vp, 5, 2), Some((29, 5)));
    }

    #[test]
    fn search_overlay_plan_gives_the_selected_match_precedence_and_handles_wrapped_rows() {
        let vp = Viewport {
            x: 12,
            y: 1,
            cols: 8,
            rows: 3,
        };
        let ov = overlay(
            vec![
                span(0, 0, 7),
                span(1, 1, 4),
                span(1, 1, 4), // duplicate range merges
            ],
            vec![span(0, 3, 5), span(1, 2, 2)],
        );
        let plan = SearchOverlayPlan::new(Some(&ov), vp);
        assert_eq!(plan.mark_at(0, 0), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(0, 2), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(0, 3), Some(SearchMark::Selected));
        assert_eq!(plan.mark_at(0, 5), Some(SearchMark::Selected));
        assert_eq!(plan.mark_at(0, 6), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(1, 0), None);
        assert_eq!(plan.mark_at(1, 1), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(1, 2), Some(SearchMark::Selected));
        assert_eq!(plan.mark_at(1, 4), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(2, 0), None);
    }

    #[test]
    fn search_overlay_plan_rejects_oversized_and_near_overflow_inputs_safely() {
        let vp = Viewport {
            x: u32::MAX - 1,
            y: u32::MAX - 1,
            cols: 3,
            rows: 2,
        };
        let mut too_many = Vec::with_capacity(MAX_SEARCH_OVERLAY_SPANS + 1);
        for i in 0..=MAX_SEARCH_OVERLAY_SPANS {
            too_many.push(span((i % 2) as u16, 0, 0));
        }
        let rejected = overlay(too_many, Vec::new());
        let plan = SearchOverlayPlan::new(Some(&rejected), vp);
        assert_eq!(plan.mark_at(0, 0), None);
        assert_eq!(plan.mark_at(1, 0), None);

        let ov = overlay(vec![span(0, 1, 2), span(1, 0, u16::MAX)], Vec::new());
        let plan = SearchOverlayPlan::new(Some(&ov), vp);
        assert_eq!(plan.mark_at(0, 0), None);
        assert_eq!(plan.mark_at(0, 1), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(0, 2), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(1, 0), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(1, 2), Some(SearchMark::Match));
        assert_eq!(viewport_cell_origin(vp, 2, 0), None);
        assert_eq!(
            viewport_cell_origin(vp, 1, 0),
            Some((u32::MAX, u32::MAX - 1))
        );

        let zero = SearchOverlayPlan::new(
            Some(&overlay(vec![span(0, 0, 0)], Vec::new())),
            Viewport {
                x: 0,
                y: 0,
                cols: 0,
                rows: 4,
            },
        );
        assert_eq!(zero.mark_at(0, 0), None);
    }

    #[test]
    fn search_overlay_plan_handles_a_dense_viewport_deterministically() {
        let vp = Viewport {
            x: 30,
            y: 4,
            cols: 1000,
            rows: 1000,
        };
        let mut matches = Vec::new();
        let mut selected = Vec::new();
        for row in (0..1000u16).step_by(7) {
            for col in (0..1000u16).step_by(120) {
                matches.push(span(row, col, col + 9));
            }
        }
        selected.push(span(500, 600, 609));
        let ov = overlay(matches, selected);
        let plan = SearchOverlayPlan::new(Some(&ov), vp);
        assert_eq!(plan.mark_at(0, 0), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(0, 9), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(0, 10), None);
        assert_eq!(plan.mark_at(500, 600), Some(SearchMark::Selected));
        assert_eq!(plan.mark_at(500, 609), Some(SearchMark::Selected));
        assert_eq!(plan.mark_at(500, 610), None);
        assert_eq!(plan.mark_at(994, 960), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(994, 969), Some(SearchMark::Match));
        assert_eq!(plan.mark_at(994, 970), None);
        assert_eq!(plan.mark_at(999, 999), None);
    }

    #[test]
    fn cell_layers_keep_glyphs_cursor_and_selection_above_search() {
        let default_bg = GHOSTTY_DEFAULT_BG;
        let fg = Rgba::rgb(0.85, 0.85, 0.85);
        let normal = cell('x', fg, None);

        let matched = ghostty_cell_layers(&normal, false, Some(SearchMark::Match), default_bg);
        assert_eq!(matched.fill, Some(SEARCH_RGBA));
        assert_eq!(matched.ink, Rgba::WHITE);
        assert!(matched.draw_glyph, "search fill must not hide the glyph");

        let current = ghostty_cell_layers(&normal, false, Some(SearchMark::Selected), default_bg);
        assert_eq!(current.fill, Some(SEARCH_CUR_RGBA));
        assert_eq!(current.ink, Rgba::WHITE);
        assert!(current.draw_glyph);

        let cursored = ghostty_cell_layers(&normal, true, Some(SearchMark::Selected), default_bg);
        assert_eq!(cursored.fill, Some(Rgba::rgb(0.8, 0.8, 0.8)));
        assert_eq!(cursored.ink, default_bg);
        assert!(cursored.draw_glyph, "cursor must keep its cell readable");

        let selection_bg = GHOSTTY_SELECTION_BG;
        let selected_cell = GhosttyCell {
            ch: 'q',
            fg: Rgba::WHITE,
            bg: Some(selection_bg),
            bold: false,
            inverse: false,
            selected: true,
        };
        let selected_layers = ghostty_cell_layers(
            &selected_cell,
            false,
            Some(SearchMark::Selected),
            default_bg,
        );
        assert_eq!(selected_layers.fill, Some(selection_bg));
        assert_eq!(selected_layers.ink, APERTURE_INSTRUMENT.space);
        assert!(
            selected_layers.fill != Some(SEARCH_CUR_RGBA),
            "native selection must win over the current search match"
        );
        assert!(selected_layers.draw_glyph);

        let selected_without_bg = GhosttyCell {
            bg: None,
            ..selected_cell
        };
        let marker_layers = ghostty_cell_layers(
            &selected_without_bg,
            false,
            Some(SearchMark::Match),
            default_bg,
        );
        assert_eq!(marker_layers.fill, Some(GHOSTTY_SELECTION_BG));
        assert_eq!(marker_layers.ink, APERTURE_INSTRUMENT.space);

        let inverse = GhosttyCell {
            ch: 'v',
            fg,
            bg: None,
            bold: false,
            inverse: true,
            selected: false,
        };
        let inverse_layers = ghostty_cell_layers(&inverse, false, None, default_bg);
        assert_eq!(inverse_layers.fill, Some(fg));
        assert_eq!(inverse_layers.ink, default_bg);
        assert!(inverse_layers.draw_glyph);

        let blank = cell(' ', fg, None);
        assert!(
            !ghostty_cell_layers(&blank, false, Some(SearchMark::Match), default_bg).draw_glyph
        );
    }

    #[test]
    fn renderer_converts_ghostty_srgb8_background_bytes_to_linear_exactly() {
        let expected = Rgba {
            r: 0.00242822,
            g: 0.00367651,
            b: 0.00699541,
            a: 1.0,
        };
        assert_eq!(Rgba::from_srgb8(0x08, 0x0c, 0x14), expected);
        assert_eq!(GHOSTTY_DEFAULT_BG, expected);
        assert_eq!(GHOSTTY_DEFAULT_BG, APERTURE_INSTRUMENT.terminal);
        assert_eq!(GHOSTTY_DEFAULT_BG, Rgba::from_hex(0x080C14));
        assert_ne!(GHOSTTY_DEFAULT_BG, Rgba::rgb(0.05, 0.05, 0.08));
    }

    #[test]
    fn ghostty_background_fill_uses_supplied_background_and_preserves_clipping() {
        let background = Rgba::from_hex(0x112233);
        assert_ne!(background, GHOSTTY_DEFAULT_BG);
        let vp = Viewport {
            x: 24,
            y: 3,
            cols: 40,
            rows: 20,
        };
        assert_eq!(
            ghostty_background_fill_plan(vp, 80, 24, background),
            Some((vp, background))
        );
        let clipped = ghostty_background_fill_plan(
            Viewport {
                x: 5,
                y: 3,
                cols: 20,
                rows: 10,
            },
            10,
            5,
            background,
        );
        assert_eq!(
            clipped,
            Some((
                Viewport {
                    x: 5,
                    y: 3,
                    cols: 5,
                    rows: 2,
                },
                background
            ))
        );
        assert_eq!(ghostty_background_fill_plan(vp, 24, 24, background), None);
        assert_eq!(
            ghostty_background_fill_plan(
                Viewport {
                    x: 0,
                    y: 0,
                    cols: 0,
                    rows: 4,
                },
                80,
                24,
                background
            ),
            None
        );
    }

    #[test]
    fn cell_layers_use_supplied_background_for_cursor_and_inverse_ink() {
        let background_a = Rgba::from_hex(0x112233);
        let background_b = Rgba::from_hex(0x445566);
        let fg = Rgba::rgb(0.85, 0.85, 0.85);
        let normal = cell('x', fg, None);
        let inverse = GhosttyCell {
            ch: 'v',
            fg,
            bg: None,
            bold: false,
            inverse: true,
            selected: false,
        };
        for background in [background_a, background_b] {
            let cursor = ghostty_cell_layers(&normal, true, None, background);
            assert_eq!(cursor.fill, Some(Rgba::rgb(0.8, 0.8, 0.8)));
            assert_eq!(cursor.ink, background);

            let inverse_layers = ghostty_cell_layers(&inverse, false, None, background);
            assert_eq!(inverse_layers.fill, Some(fg));
            assert_eq!(inverse_layers.ink, background);

            // Search and native selection keep precedence with any supplied
            // frame background; only cursor/inverse default ink follows it.
            let search = ghostty_cell_layers(&normal, false, Some(SearchMark::Match), background);
            assert_eq!(search.fill, Some(SEARCH_RGBA));
            assert_eq!(search.ink, Rgba::WHITE);

            let selected = GhosttyCell {
                ch: 'q',
                fg: APERTURE_INSTRUMENT.space,
                bg: Some(GHOSTTY_SELECTION_BG),
                bold: false,
                inverse: false,
                selected: true,
            };
            let selection =
                ghostty_cell_layers(&selected, false, Some(SearchMark::Selected), background);
            assert_eq!(selection.fill, Some(GHOSTTY_SELECTION_BG));
            assert_eq!(selection.ink, APERTURE_INSTRUMENT.space);

            let cursored_selection =
                ghostty_cell_layers(&selected, true, Some(SearchMark::Selected), background);
            assert_eq!(cursored_selection.fill, Some(GHOSTTY_CURSOR_RGBA));
            assert_eq!(cursored_selection.ink, background);
        }
    }

    #[test]
    fn inverse_cell_uses_explicit_background_as_ink_without_changing_precedence() {
        let default_bg = Rgba::from_hex(0x080C14);
        let fg = Rgba::from_hex(0x123456);
        let explicit_bg = Rgba::from_hex(0x654321);

        let inverse_with_bg = GhosttyCell {
            ch: 'i',
            fg,
            bg: Some(explicit_bg),
            bold: false,
            inverse: true,
            selected: false,
        };
        let layers = ghostty_cell_layers(&inverse_with_bg, false, None, default_bg);
        assert_eq!(layers.fill, Some(fg));
        assert_eq!(
            layers.ink, explicit_bg,
            "SGR inverse ink must use the explicit cell background"
        );

        let inverse_without_bg = GhosttyCell {
            bg: None,
            ..inverse_with_bg
        };
        let layers = ghostty_cell_layers(&inverse_without_bg, false, None, default_bg);
        assert_eq!(layers.fill, Some(fg));
        assert_eq!(
            layers.ink, default_bg,
            "absent cell background falls back to the frame background"
        );

        // Cursor > native selection > search remain above inverse; selection
        // is not composed as SGR inverse.
        let cursor =
            ghostty_cell_layers(&inverse_with_bg, true, Some(SearchMark::Match), default_bg);
        assert_eq!(cursor.fill, Some(GHOSTTY_CURSOR_RGBA));
        assert_eq!(cursor.ink, default_bg);
        assert!(cursor.draw_glyph);

        let selected = GhosttyCell {
            selected: true,
            ..inverse_with_bg
        };
        let selection =
            ghostty_cell_layers(&selected, false, Some(SearchMark::Selected), default_bg);
        assert_eq!(selection.fill, Some(GHOSTTY_SELECTION_BG));
        assert_eq!(selection.ink, APERTURE_INSTRUMENT.space);
        assert_ne!(
            selection.fill,
            Some(fg),
            "selection is not composed as SGR inverse"
        );

        let search =
            ghostty_cell_layers(&inverse_with_bg, false, Some(SearchMark::Match), default_bg);
        assert_eq!(search.fill, Some(SEARCH_RGBA));
        assert_eq!(search.ink, Rgba::WHITE);
    }

    #[test]
    fn search_status_viewport_anchors_to_the_bottom_visible_row_and_clips() {
        let vp = Viewport {
            x: 24,
            y: 2,
            cols: 20,
            rows: 10,
        };
        assert_eq!(
            search_status_viewport(vp, 80, 24),
            Some(Viewport {
                x: 24,
                y: 11,
                cols: 20,
                rows: 1,
            })
        );
        // Window clipping trims the viewport and anchors to the visible bottom row.
        assert_eq!(
            search_status_viewport(vp, 35, 8),
            Some(Viewport {
                x: 24,
                y: 7,
                cols: 11,
                rows: 1,
            })
        );
        assert_eq!(search_status_viewport(vp, 24, 24), None);
        assert_eq!(search_status_viewport(vp, 80, 2), None);
        assert_eq!(
            search_status_viewport(
                Viewport {
                    x: 0,
                    y: 0,
                    cols: 5,
                    rows: 0,
                },
                80,
                24
            ),
            None
        );
    }
}

#[cfg(test)]
mod perf_cache_tests {
    use super::{
        persist_ui_cluster_glyph, persist_ui_glyph, UiAtlasState, UiClusterKey, UiGlyphKey,
    };
    use crate::atlas::Slot;
    use crate::perf::{lookup_cached, CacheKind, PerfAccount};
    use crate::presentation::UiFontFamily;
    use crate::text::UiGlyphRaster;
    use std::collections::HashMap;

    fn scalar_key(character: char) -> UiGlyphKey {
        UiGlyphKey {
            character,
            size_bits: 15.5f32.to_bits(),
            line_height_bits: 20.0f32.to_bits(),
            weight: 400,
            family: UiFontFamily::Monospace,
        }
    }

    fn cluster_key(cluster: &str) -> UiClusterKey {
        UiClusterKey {
            cluster: cluster.into(),
            size_bits: 15.5f32.to_bits(),
            line_height_bits: 20.0f32.to_bits(),
            weight: 400,
            family: UiFontFamily::Monospace,
        }
    }

    fn empty_raster() -> UiGlyphRaster {
        UiGlyphRaster {
            pixels: Vec::new(),
            width: 4,
            height: 4,
            offset_x: 1,
            offset_y: -2,
            advance: 8.0,
        }
    }

    #[test]
    fn slotless_ui_scalar_and_cluster_failures_stay_misses() {
        let mut perf = PerfAccount::new();
        let mut atlas = UiAtlasState::new(10, 10);

        let scalar = scalar_key('X');
        assert!(
            lookup_cached(&atlas.glyphs, &scalar, Some(&mut perf), CacheKind::UiScalar).is_none()
        );
        let staged = atlas.stage_raster(&empty_raster());
        assert!(staged.slot.is_none());
        persist_ui_glyph(&mut atlas.glyphs, scalar, staged);
        assert!(
            lookup_cached(&atlas.glyphs, &scalar, Some(&mut perf), CacheKind::UiScalar).is_none()
        );

        let cluster = cluster_key("failed-cluster");
        assert!(lookup_cached(
            &atlas.clusters,
            &cluster,
            Some(&mut perf),
            CacheKind::UiCluster
        )
        .is_none());
        let staged = atlas.stage_raster(&empty_raster());
        assert!(staged.slot.is_none());
        persist_ui_cluster_glyph(&mut atlas.clusters, cluster.clone(), staged);
        assert!(lookup_cached(
            &atlas.clusters,
            &cluster,
            Some(&mut perf),
            CacheKind::UiCluster
        )
        .is_none());

        let counts = perf.counts();
        assert_eq!(counts.ui_scalar_hits, 0);
        assert_eq!(counts.ui_scalar_misses, 2);
        assert_eq!(counts.ui_cluster_hits, 0);
        assert_eq!(counts.ui_cluster_misses, 2);
        assert_eq!(counts.term_glyph_hits, 0);
        assert_eq!(counts.term_glyph_misses, 0);
    }

    #[test]
    fn terminal_slot_miss_is_counted_until_a_slot_is_cached_then_hits() {
        let mut perf = PerfAccount::new();
        let mut slots: HashMap<char, Slot> = HashMap::new();

        assert!(
            lookup_cached(&slots, &'x', Some(&mut perf), CacheKind::TerminalGlyphSlot).is_none()
        );
        // A slotless/failed glyph is never inserted, so the next lookup misses too.
        assert!(
            lookup_cached(&slots, &'x', Some(&mut perf), CacheKind::TerminalGlyphSlot).is_none()
        );

        let slot = Slot {
            x: 0,
            y: 0,
            w: 8,
            h: 16,
        };
        slots.insert('a', slot);
        assert_eq!(
            lookup_cached(&slots, &'a', Some(&mut perf), CacheKind::TerminalGlyphSlot),
            Some(slot)
        );

        let counts = perf.counts();
        assert_eq!(counts.term_glyph_hits, 1);
        assert_eq!(counts.term_glyph_misses, 2);
        assert_eq!(counts.ui_scalar_hits, 0);
        assert_eq!(counts.ui_scalar_misses, 0);
        assert_eq!(counts.ui_cluster_hits, 0);
        assert_eq!(counts.ui_cluster_misses, 0);
    }
}

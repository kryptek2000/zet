//! Experimental `libghostty-vt` terminal engine.
//!
//! This module is compiled only with `--features ghostty-vt`. It is not the
//! production terminal engine and is selected only by
//! `ZET_TERMINAL_ENGINE=ghostty` (see [`crate::terminal_engine`], which owns
//! the one-authority boundary).
//!
//! ## Contract with the pinned headers
//!
//! Every ABI declaration below is mirrored from the pinned libghostty-vt
//! headers, and every call that can fail is checked: constructors,
//! allocations, render-state update/get, row iterator, row/cell accessors,
//! selection and formatter results, cell decoding, resize, viewport scrolling,
//! callback installation, and free. A frame is either a fully populated
//! `cols * rows` grid with a cursor inside it, or an error — never a
//! partially filled surface.
//!
//! Selection and clipboard copy are Ghostty-authoritative: selection ranges
//! are written to `GHOSTTY_TERMINAL_OPT_SELECTION`, read back as fresh
//! snapshots from `GHOSTTY_TERMINAL_DATA_SELECTION`, and copied only through
//! the pinned plain/unwrapped/trimmed formatter with a fixed 16 MiB
//! preflight cap. Gesture events are serialized with terminal mutation by the
//! adapter's `&mut self` API and never retain snapshot grid references across
//! mutating calls. A private, lazily-owned Ghostty-native search adapter exists
//! behind this feature (S2C4), with bounded feed/tick steps, counts,
//! navigation, stale-snapshot/epoch checks and owned clipped viewport spans.
//! Search UI and renderer highlights remain suppressed until a separately
//! approved integration slice; observer-backed search is never presented as
//! Ghostty state. Viewport scrolling is authoritative here via
//! `ghostty_terminal_scroll_viewport`.
//!
//! Query responses (device status reports, mode reports, and the rest) are
//! delivered through the header's `GHOSTTY_TERMINAL_OPT_WRITE_PTY` callback
//! during the `ghostty_terminal_vt_write` call. They are collected and handed
//! back to the caller so they can be written to the PTY: this module never
//! invents an answer and never drives a PTY itself.

use std::cell::RefCell;
use std::ffi::c_void;
use std::fmt;

use zet_gpu::quad::Rgba;
use zet_gpu::renderer::GhosttyCursorShape;
use zet_gpu::theme::APERTURE_INSTRUMENT;
pub type GhosttyCell = zet_gpu::renderer::GhosttyCell;
pub type GhosttyFrame = zet_gpu::renderer::GhosttyFrame;
pub type GhosttyCellWide = zet_gpu::renderer::GhosttyCellWide;
pub type GhosttyGrapheme = zet_gpu::renderer::GhosttyGrapheme;
pub type GhosttyRichCell = zet_gpu::renderer::GhosttyRichCell;
pub type GhosttyRichFrame = zet_gpu::renderer::GhosttyRichFrame;

/// `GHOSTTY_SUCCESS`: every other `GhosttyResult` is an error (all negative).
const RESULT_SUCCESS: i32 = 0;
/// `GHOSTTY_NO_VALUE`: the key has no value for this cell (not a failure).
const RESULT_NO_VALUE: i32 = -4;

// Key values from the pinned headers. Names are kept next to the Rust
// constant so the mapping stays auditable:
// `GhosttyRenderStateData`: COLS=1, ROWS=2, ROW_ITERATOR=4, CURSOR=18.
const RENDER_STATE_COLS: i32 = 1;
const RENDER_STATE_ROWS: i32 = 2;
const RENDER_STATE_ROW_ITERATOR: i32 = 4;
const RENDER_STATE_CURSOR: i32 = 18;
// `GhosttyRenderStateRowData`: CELLS=3, SELECTION=4.
const ROW_CELLS: i32 = 3;
const ROW_SELECTION: i32 = 4;
// `GhosttyRenderStateRowCellsData`: RAW=1, STYLE=2, GRAPHEMES_LEN=3,
// GRAPHEMES_BUF=4, BG_COLOR=5, FG_COLOR=6.
const ROW_CELL_RAW: i32 = 1;
const ROW_CELL_STYLE: i32 = 2;
const ROW_CELL_GRAPHEMES_BUF: i32 = 4;
const ROW_CELL_BG_COLOR: i32 = 5;
const ROW_CELL_FG_COLOR: i32 = 6;
// `GhosttyCellData::CODEPOINT = 1`, `WIDE = 3`.
const CELL_CODEPOINT: i32 = 1;
const CELL_DATA_WIDE: i32 = 3;
// `GhosttyCellWide`: NARROW=0, WIDE=1, SPACER_TAIL=2, SPACER_HEAD=3.
const CELL_WIDE_NARROW: i32 = 0;
const CELL_WIDE_WIDE: i32 = 1;
const CELL_WIDE_SPACER_TAIL: i32 = 2;
const CELL_WIDE_SPACER_HEAD: i32 = 3;
// `GhosttyTerminalOption`: USERDATA=1, COLOR_BACKGROUND=13, WRITE_PTY=2,
// SELECTION=22.
const TERMINAL_OPT_USERDATA: i32 = 1;
const TERMINAL_OPT_WRITE_PTY: i32 = 2;
const TERMINAL_OPT_COLOR_BACKGROUND: i32 = 13;
const TERMINAL_OPT_SELECTION: i32 = 22;
// `GhosttyTerminalData`: COLOR_FOREGROUND=18, COLOR_BACKGROUND=19, SELECTION=31.
const TERMINAL_DATA_COLOR_FOREGROUND: i32 = 18;
const TERMINAL_DATA_COLOR_BACKGROUND: i32 = 19;
const TERMINAL_DATA_SELECTION: i32 = 31;
// `GhosttyPointTag`: VIEWPORT=1.
const GHOSTTY_POINT_TAG_VIEWPORT: i32 = 1;
// `GhosttySelectionGestureEventType`: PRESS=0, RELEASE=1, DRAG=2.
const SELECTION_EVENT_PRESS: i32 = 0;
const SELECTION_EVENT_RELEASE: i32 = 1;
const SELECTION_EVENT_DRAG: i32 = 2;
// `GhosttySelectionGestureEventOption`: REF=1, POSITION=2, GEOMETRY=9.
const SELECTION_EVENT_OPT_REF: i32 = 1;
const SELECTION_EVENT_OPT_POSITION: i32 = 2;
const SELECTION_EVENT_OPT_GEOMETRY: i32 = 9;
// `GhosttyFormatterOption`: EMIT=1, UNWRAP=2, TRIM=3, SELECTION=4.
const FORMATTER_OPT_EMIT: i32 = 1;
const FORMATTER_OPT_UNWRAP: i32 = 2;
const FORMATTER_OPT_TRIM: i32 = 3;
const FORMATTER_OPT_SELECTION: i32 = 4;
// `GhosttyFormatterFormat`: PLAIN=0.
const FORMATTER_FORMAT_PLAIN: i32 = 0;
// `GhosttyTerminalScrollViewportTag` (`terminal.h`): DELTA = 2.
// A negative delta moves up into scrollback; positive moves down toward live.
const GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA: i32 = 2;

// `GhosttyCursorStyle` (`types.h`): BAR = 0, BLOCK = 1, UNDERLINE = 2,
// BLOCK_HOLLOW = 3. `visual_style` is the C enum value itself; mapping is a
// safe integer match with solid block as the fallback for unknown values.
const GHOSTTY_CURSOR_STYLE_BAR: i32 = 0;
const GHOSTTY_CURSOR_STYLE_BLOCK: i32 = 1;
const GHOSTTY_CURSOR_STYLE_UNDERLINE: i32 = 2;
const GHOSTTY_CURSOR_STYLE_BLOCK_HOLLOW: i32 = 3;
// `GhosttyTerminalOption`: DEFAULT_CURSOR_STYLE = 23 (terminal.h).
#[cfg(test)]
const TERMINAL_OPT_DEFAULT_CURSOR_STYLE: i32 = 23;

// `GhosttySearchStatus` (`search.h`): RUNNING=0, FEED_REQUIRED=1, COMPLETE=2.
const SEARCH_STATUS_RUNNING: i32 = 0;
const SEARCH_STATUS_FEED_REQUIRED: i32 = 1;
const SEARCH_STATUS_COMPLETE: i32 = 2;
// `GhosttySearchScroll` (`search.h`): IF_NEEDED=0, NONE=1.
#[allow(dead_code)]
const SEARCH_SCROLL_IF_NEEDED: i32 = 0;
#[allow(dead_code)]
const SEARCH_SCROLL_NONE: i32 = 1;
// `GhosttySearchData` (`search.h`).
const SEARCH_DATA_STATUS: i32 = 1;
#[allow(dead_code)]
const SEARCH_DATA_NEEDLE: i32 = 2;
const SEARCH_DATA_TOTAL_MATCHES: i32 = 3;
const SEARCH_DATA_SELECTED_INDEX: i32 = 4;
const SEARCH_DATA_SELECTED_MATCH: i32 = 5;
#[allow(dead_code)]
const SEARCH_DATA_MATCHES: i32 = 6;
const SEARCH_DATA_VIEWPORT_MATCHES: i32 = 7;
#[allow(dead_code)]
const SEARCH_DATA_SELECT_SCROLL: i32 = 8;
// `GhosttySearchOption` (`search.h`): NEEDLE=1, SELECT_SCROLL=4.
const SEARCH_OPT_NEEDLE: i32 = 1;
#[allow(dead_code)]
const SEARCH_OPT_SELECT_SCROLL: i32 = 4;
// `GhosttyPointTag` (`point.h`): SCREEN=2 includes scrollback.
const GHOSTTY_POINT_TAG_SCREEN: i32 = 2;

/// Fixed cap for a user-supplied search needle before Ghostty copies it or
/// allocates search state proportional to it.
pub(crate) const MAX_SEARCH_NEEDLE_BYTES: usize = 16 * 1024;
/// Fixed cap for one viewport-match transfer from Ghostty. The header exposes
/// only a caller-sized `GhosttySelectionBuffer`; this bounds preflight
/// allocation and refuses larger lists explicitly.
const MAX_SEARCH_VIEWPORT_MATCHES: usize = 65_536;
/// Fixed cap for total clipped row spans produced from one match list.
const MAX_SEARCH_HIGHLIGHT_SPANS: usize = 65_536;
/// Fixed attempt bound for `OUT_OF_SPACE` buffer growth races.
const MAX_SEARCH_BUFFER_ATTEMPTS: usize = 3;

// `GhosttyTerminalData`: ACTIVE_SCREEN=6, MOUSE_TRACKING=11.
const TERMINAL_DATA_ACTIVE_SCREEN: i32 = 6;
const TERMINAL_DATA_MOUSE_TRACKING: i32 = 11;

// `GhosttyMouseAction` (`mouse/event.h`): PRESS=0, RELEASE=1, MOTION=2.
const GHOSTTY_MOUSE_ACTION_PRESS: i32 = 0;
const GHOSTTY_MOUSE_ACTION_RELEASE: i32 = 1;
const GHOSTTY_MOUSE_ACTION_MOTION: i32 = 2;

// `GhosttyMouseButton` (`mouse/event.h`).
const GHOSTTY_MOUSE_BUTTON_LEFT: i32 = 1;
const GHOSTTY_MOUSE_BUTTON_RIGHT: i32 = 2;
const GHOSTTY_MOUSE_BUTTON_MIDDLE: i32 = 3;
const GHOSTTY_MOUSE_BUTTON_FOUR: i32 = 4;
const GHOSTTY_MOUSE_BUTTON_FIVE: i32 = 5;
const GHOSTTY_MOUSE_BUTTON_SIX: i32 = 6;
const GHOSTTY_MOUSE_BUTTON_SEVEN: i32 = 7;
const GHOSTTY_MOUSE_BUTTON_EIGHT: i32 = 8;
const GHOSTTY_MOUSE_BUTTON_NINE: i32 = 9;
const GHOSTTY_MOUSE_BUTTON_TEN: i32 = 10;
const GHOSTTY_MOUSE_BUTTON_ELEVEN: i32 = 11;

// `GhosttyMouseEncoderOption` (`mouse/encoder.h`).
const MOUSE_ENCODER_OPT_SIZE: i32 = 3;
const MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED: i32 = 4;
const MOUSE_ENCODER_OPT_TRACK_LAST_CELL: i32 = 5;

// `GhosttyResult` codes used by the mouse encoder.
const RESULT_OUT_OF_SPACE: i32 = -3;

/// Maximum bytes accepted for one encoded mouse report. The pinned header
/// documents 128 bytes as enough for typical events; this bound is generous
/// while still refusing an ABI-broken size request instead of allocating it.
const MAX_MOUSE_REPORT_BYTES: usize = 1024;

/// Hard cap for one Ghostty formatted selection clipboard copy. The project
/// has no shared selection/copy limit; 16 MiB is a fixed, explicit ceiling
/// that bounds preflight allocation while still handling large scrollback
/// selections without silently truncating them.
const MAX_GHOSTTY_COPY_BYTES: usize = 16 * 1024 * 1024;

// `GhosttyTerminalScreen` (`terminal.h`): PRIMARY=0, ALTERNATE=1.
const GHOSTTY_TERMINAL_SCREEN_PRIMARY: i32 = 0;
const GHOSTTY_TERMINAL_SCREEN_ALTERNATE: i32 = 1;

// `GhosttyStyleFlags` bits (`style.h`): BOLD=1<<0, INVERSE=1<<4.
const STYLE_FLAG_BOLD: u16 = 1 << 0;
const STYLE_FLAG_INVERSE: u16 = 1 << 4;

// `GhosttyTerminalOption`: DATA_MODE = 37 (terminal.h).
const TERMINAL_DATA_MODE: i32 = 37;
// `GHOSTTY_MODE_REVERSE_COLORS = ghostty_mode_new(5, false)` (modes.h).
const GHOSTTY_MODE_REVERSE_COLORS: u16 = 5;
// `GHOSTTY_MODE_BRACKETED_PASTE = ghostty_mode_new(2004, false)` (modes.h).
const GHOSTTY_MODE_BRACKETED_PASTE: u16 = 2004;

// `GhosttyKeyAction` (`key/event.h`).
const GHOSTTY_KEY_ACTION_RELEASE: i32 = 0;
const GHOSTTY_KEY_ACTION_PRESS: i32 = 1;
const GHOSTTY_KEY_ACTION_REPEAT: i32 = 2;

// `GhosttyMods` (`key/event.h`). Only the four modifier bits winit's
// `ModifiersState` exposes are ever set; lock, consumed and side bits are not
// available from that type and are never fabricated.
const GHOSTTY_MODS_SHIFT: u16 = 1 << 0;
const GHOSTTY_MODS_CTRL: u16 = 1 << 1;
const GHOSTTY_MODS_ALT: u16 = 1 << 2;
const GHOSTTY_MODS_SUPER: u16 = 1 << 3;

// `GhosttyKey` physical key codes (`key/event.h`). Names and values are the
// header enum's own so the mapping can be audited against the pinned header.
const GHOSTTY_KEY_UNIDENTIFIED: i32 = 0;
const GHOSTTY_KEY_BACKQUOTE: i32 = 1;
const GHOSTTY_KEY_BACKSLASH: i32 = 2;
const GHOSTTY_KEY_BRACKET_LEFT: i32 = 3;
const GHOSTTY_KEY_BRACKET_RIGHT: i32 = 4;
const GHOSTTY_KEY_COMMA: i32 = 5;
const GHOSTTY_KEY_DIGIT_0: i32 = 6;
const GHOSTTY_KEY_DIGIT_1: i32 = 7;
const GHOSTTY_KEY_DIGIT_2: i32 = 8;
const GHOSTTY_KEY_DIGIT_3: i32 = 9;
const GHOSTTY_KEY_DIGIT_4: i32 = 10;
const GHOSTTY_KEY_DIGIT_5: i32 = 11;
const GHOSTTY_KEY_DIGIT_6: i32 = 12;
const GHOSTTY_KEY_DIGIT_7: i32 = 13;
const GHOSTTY_KEY_DIGIT_8: i32 = 14;
const GHOSTTY_KEY_DIGIT_9: i32 = 15;
const GHOSTTY_KEY_EQUAL: i32 = 16;
const GHOSTTY_KEY_INTL_BACKSLASH: i32 = 17;
const GHOSTTY_KEY_INTL_RO: i32 = 18;
const GHOSTTY_KEY_INTL_YEN: i32 = 19;
const GHOSTTY_KEY_A: i32 = 20;
const GHOSTTY_KEY_B: i32 = 21;
const GHOSTTY_KEY_C: i32 = 22;
const GHOSTTY_KEY_D: i32 = 23;
const GHOSTTY_KEY_E: i32 = 24;
const GHOSTTY_KEY_F: i32 = 25;
const GHOSTTY_KEY_G: i32 = 26;
const GHOSTTY_KEY_H: i32 = 27;
const GHOSTTY_KEY_I: i32 = 28;
const GHOSTTY_KEY_J: i32 = 29;
const GHOSTTY_KEY_K: i32 = 30;
const GHOSTTY_KEY_L: i32 = 31;
const GHOSTTY_KEY_M: i32 = 32;
const GHOSTTY_KEY_N: i32 = 33;
const GHOSTTY_KEY_O: i32 = 34;
const GHOSTTY_KEY_P: i32 = 35;
const GHOSTTY_KEY_Q: i32 = 36;
const GHOSTTY_KEY_R: i32 = 37;
const GHOSTTY_KEY_S: i32 = 38;
const GHOSTTY_KEY_T: i32 = 39;
const GHOSTTY_KEY_U: i32 = 40;
const GHOSTTY_KEY_V: i32 = 41;
const GHOSTTY_KEY_W: i32 = 42;
const GHOSTTY_KEY_X: i32 = 43;
const GHOSTTY_KEY_Y: i32 = 44;
const GHOSTTY_KEY_Z: i32 = 45;
const GHOSTTY_KEY_MINUS: i32 = 46;
const GHOSTTY_KEY_PERIOD: i32 = 47;
const GHOSTTY_KEY_QUOTE: i32 = 48;
const GHOSTTY_KEY_SEMICOLON: i32 = 49;
const GHOSTTY_KEY_SLASH: i32 = 50;
const GHOSTTY_KEY_ALT_LEFT: i32 = 51;
const GHOSTTY_KEY_ALT_RIGHT: i32 = 52;
const GHOSTTY_KEY_BACKSPACE: i32 = 53;
const GHOSTTY_KEY_CAPS_LOCK: i32 = 54;
const GHOSTTY_KEY_CONTEXT_MENU: i32 = 55;
const GHOSTTY_KEY_CONTROL_LEFT: i32 = 56;
const GHOSTTY_KEY_CONTROL_RIGHT: i32 = 57;
const GHOSTTY_KEY_ENTER: i32 = 58;
const GHOSTTY_KEY_META_LEFT: i32 = 59;
const GHOSTTY_KEY_META_RIGHT: i32 = 60;
const GHOSTTY_KEY_SHIFT_LEFT: i32 = 61;
const GHOSTTY_KEY_SHIFT_RIGHT: i32 = 62;
const GHOSTTY_KEY_SPACE: i32 = 63;
const GHOSTTY_KEY_TAB: i32 = 64;
const GHOSTTY_KEY_CONVERT: i32 = 65;
const GHOSTTY_KEY_KANA_MODE: i32 = 66;
const GHOSTTY_KEY_NON_CONVERT: i32 = 67;
const GHOSTTY_KEY_DELETE: i32 = 68;
const GHOSTTY_KEY_END: i32 = 69;
const GHOSTTY_KEY_HELP: i32 = 70;
const GHOSTTY_KEY_HOME: i32 = 71;
const GHOSTTY_KEY_INSERT: i32 = 72;
const GHOSTTY_KEY_PAGE_DOWN: i32 = 73;
const GHOSTTY_KEY_PAGE_UP: i32 = 74;
const GHOSTTY_KEY_ARROW_DOWN: i32 = 75;
const GHOSTTY_KEY_ARROW_LEFT: i32 = 76;
const GHOSTTY_KEY_ARROW_RIGHT: i32 = 77;
const GHOSTTY_KEY_ARROW_UP: i32 = 78;
const GHOSTTY_KEY_NUM_LOCK: i32 = 79;
const GHOSTTY_KEY_NUMPAD_0: i32 = 80;
const GHOSTTY_KEY_NUMPAD_1: i32 = 81;
const GHOSTTY_KEY_NUMPAD_2: i32 = 82;
const GHOSTTY_KEY_NUMPAD_3: i32 = 83;
const GHOSTTY_KEY_NUMPAD_4: i32 = 84;
const GHOSTTY_KEY_NUMPAD_5: i32 = 85;
const GHOSTTY_KEY_NUMPAD_6: i32 = 86;
const GHOSTTY_KEY_NUMPAD_7: i32 = 87;
const GHOSTTY_KEY_NUMPAD_8: i32 = 88;
const GHOSTTY_KEY_NUMPAD_9: i32 = 89;
const GHOSTTY_KEY_NUMPAD_ADD: i32 = 90;
const GHOSTTY_KEY_NUMPAD_BACKSPACE: i32 = 91;
const GHOSTTY_KEY_NUMPAD_CLEAR: i32 = 92;
const GHOSTTY_KEY_NUMPAD_CLEAR_ENTRY: i32 = 93;
const GHOSTTY_KEY_NUMPAD_COMMA: i32 = 94;
const GHOSTTY_KEY_NUMPAD_DECIMAL: i32 = 95;
const GHOSTTY_KEY_NUMPAD_DIVIDE: i32 = 96;
const GHOSTTY_KEY_NUMPAD_ENTER: i32 = 97;
const GHOSTTY_KEY_NUMPAD_EQUAL: i32 = 98;
const GHOSTTY_KEY_NUMPAD_MEMORY_ADD: i32 = 99;
const GHOSTTY_KEY_NUMPAD_MEMORY_CLEAR: i32 = 100;
const GHOSTTY_KEY_NUMPAD_MEMORY_RECALL: i32 = 101;
const GHOSTTY_KEY_NUMPAD_MEMORY_STORE: i32 = 102;
const GHOSTTY_KEY_NUMPAD_MEMORY_SUBTRACT: i32 = 103;
const GHOSTTY_KEY_NUMPAD_MULTIPLY: i32 = 104;
const GHOSTTY_KEY_NUMPAD_PAREN_LEFT: i32 = 105;
const GHOSTTY_KEY_NUMPAD_PAREN_RIGHT: i32 = 106;
const GHOSTTY_KEY_NUMPAD_SUBTRACT: i32 = 107;
const GHOSTTY_KEY_ESCAPE: i32 = 120;
const GHOSTTY_KEY_F1: i32 = 121;
const GHOSTTY_KEY_F2: i32 = 122;
const GHOSTTY_KEY_F3: i32 = 123;
const GHOSTTY_KEY_F4: i32 = 124;
const GHOSTTY_KEY_F5: i32 = 125;
const GHOSTTY_KEY_F6: i32 = 126;
const GHOSTTY_KEY_F7: i32 = 127;
const GHOSTTY_KEY_F8: i32 = 128;
const GHOSTTY_KEY_F9: i32 = 129;
const GHOSTTY_KEY_F10: i32 = 130;
const GHOSTTY_KEY_F11: i32 = 131;
const GHOSTTY_KEY_F12: i32 = 132;
const GHOSTTY_KEY_F13: i32 = 133;
const GHOSTTY_KEY_F14: i32 = 134;
const GHOSTTY_KEY_F15: i32 = 135;
const GHOSTTY_KEY_F16: i32 = 136;
const GHOSTTY_KEY_F17: i32 = 137;
const GHOSTTY_KEY_F18: i32 = 138;
const GHOSTTY_KEY_F19: i32 = 139;
const GHOSTTY_KEY_F20: i32 = 140;
const GHOSTTY_KEY_F21: i32 = 141;
const GHOSTTY_KEY_F22: i32 = 142;
const GHOSTTY_KEY_F23: i32 = 143;
const GHOSTTY_KEY_F24: i32 = 144;
const GHOSTTY_KEY_F25: i32 = 145;
const GHOSTTY_KEY_FN: i32 = 146;
const GHOSTTY_KEY_FN_LOCK: i32 = 147;
const GHOSTTY_KEY_PRINT_SCREEN: i32 = 148;
const GHOSTTY_KEY_SCROLL_LOCK: i32 = 149;
const GHOSTTY_KEY_PAUSE: i32 = 150;
const GHOSTTY_KEY_BROWSER_BACK: i32 = 151;
const GHOSTTY_KEY_BROWSER_FAVORITES: i32 = 152;
const GHOSTTY_KEY_BROWSER_FORWARD: i32 = 153;
const GHOSTTY_KEY_BROWSER_HOME: i32 = 154;
const GHOSTTY_KEY_BROWSER_REFRESH: i32 = 155;
const GHOSTTY_KEY_BROWSER_SEARCH: i32 = 156;
const GHOSTTY_KEY_BROWSER_STOP: i32 = 157;
const GHOSTTY_KEY_EJECT: i32 = 158;
const GHOSTTY_KEY_LAUNCH_APP_1: i32 = 159;
const GHOSTTY_KEY_LAUNCH_APP_2: i32 = 160;
const GHOSTTY_KEY_LAUNCH_MAIL: i32 = 161;
const GHOSTTY_KEY_MEDIA_PLAY_PAUSE: i32 = 162;
const GHOSTTY_KEY_MEDIA_SELECT: i32 = 163;
const GHOSTTY_KEY_MEDIA_STOP: i32 = 164;
const GHOSTTY_KEY_MEDIA_TRACK_NEXT: i32 = 165;
const GHOSTTY_KEY_MEDIA_TRACK_PREVIOUS: i32 = 166;
const GHOSTTY_KEY_POWER: i32 = 167;
const GHOSTTY_KEY_SLEEP: i32 = 168;
const GHOSTTY_KEY_AUDIO_VOLUME_DOWN: i32 = 169;
const GHOSTTY_KEY_AUDIO_VOLUME_MUTE: i32 = 170;
const GHOSTTY_KEY_AUDIO_VOLUME_UP: i32 = 171;
const GHOSTTY_KEY_WAKE_UP: i32 = 172;
const GHOSTTY_KEY_COPY: i32 = 173;
const GHOSTTY_KEY_CUT: i32 = 174;
const GHOSTTY_KEY_PASTE: i32 = 175;

/// Result of an authoritative Ghostty key encode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyEncodeOutcome {
    /// Bytes to write to the PTY.
    Encoded(Vec<u8>),
    /// The encoder intentionally produced no bytes.
    NoOutput,
}

/// Normalized mouse action for the pinned Ghostty mouse encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}

impl MouseAction {
    fn native(self) -> i32 {
        match self {
            MouseAction::Press => GHOSTTY_MOUSE_ACTION_PRESS,
            MouseAction::Release => GHOSTTY_MOUSE_ACTION_RELEASE,
            MouseAction::Motion => GHOSTTY_MOUSE_ACTION_MOTION,
        }
    }
}

/// Mouse button identity in the pinned Ghostty enum.
///
/// `Unknown` deliberately fails closed in the encoder (no report) instead of
/// guessing which extended button a host event meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Unknown,
    Left,
    Right,
    Middle,
    Four,
    Five,
    Six,
    Seven,
    Eight,
    Nine,
    Ten,
    Eleven,
}

impl MouseButton {
    fn native(self) -> i32 {
        match self {
            MouseButton::Unknown => 0,
            MouseButton::Left => GHOSTTY_MOUSE_BUTTON_LEFT,
            MouseButton::Right => GHOSTTY_MOUSE_BUTTON_RIGHT,
            MouseButton::Middle => GHOSTTY_MOUSE_BUTTON_MIDDLE,
            MouseButton::Four => GHOSTTY_MOUSE_BUTTON_FOUR,
            MouseButton::Five => GHOSTTY_MOUSE_BUTTON_FIVE,
            MouseButton::Six => GHOSTTY_MOUSE_BUTTON_SIX,
            MouseButton::Seven => GHOSTTY_MOUSE_BUTTON_SEVEN,
            MouseButton::Eight => GHOSTTY_MOUSE_BUTTON_EIGHT,
            MouseButton::Nine => GHOSTTY_MOUSE_BUTTON_NINE,
            MouseButton::Ten => GHOSTTY_MOUSE_BUTTON_TEN,
            MouseButton::Eleven => GHOSTTY_MOUSE_BUTTON_ELEVEN,
        }
    }
}

/// Pixel geometry of the rendered terminal viewport.
///
/// Coordinates originate at the window's top-left in physical pixels, while
/// the Ghostty mouse encoder expects surface-space pixels for its own
/// viewport-sized screen. `origin_x`/`origin_y` are the terminal viewport's
/// pixel offset (rail/tab-bar/panel chrome) and are translated exactly once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseGeometry {
    pub origin_x: u32,
    pub origin_y: u32,
    pub cols: u32,
    pub rows: u32,
    pub cell_width: u32,
    pub cell_height: u32,
}

impl MouseGeometry {
    /// Build geometry from cell-space layout coordinates and the actual
    /// renderer cell size. Returns `None` for zero dimensions or overflow so
    /// callers fail closed without inventing coordinates.
    pub fn from_cell_viewport(
        vp_x: u32,
        vp_y: u32,
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
    ) -> Option<Self> {
        if cols == 0 || rows == 0 || cell_width == 0 || cell_height == 0 {
            return None;
        }
        vp_x.checked_mul(cell_width)?;
        vp_y.checked_mul(cell_height)?;
        cols.checked_mul(cell_width)?;
        rows.checked_mul(cell_height)?;
        Some(Self {
            origin_x: vp_x * cell_width,
            origin_y: vp_y * cell_height,
            cols,
            rows,
            cell_width,
            cell_height,
        })
    }

    pub fn width_px(self) -> Option<u32> {
        self.cols.checked_mul(self.cell_width)
    }

    pub fn height_px(self) -> Option<u32> {
        self.rows.checked_mul(self.cell_height)
    }

    /// Translate a window-space pixel position into viewport-local pixels.
    /// Non-finite or overflowing positions return `None`.
    ///
    /// Out-of-viewport coordinates are preserved as signed local pixels so the
    /// pinned Ghostty mouse encoder can apply its own semantics: when the
    /// authoritative tracking query succeeds and tracking remains active,
    /// capture forwards a release to the encoder, while protocol bytes are
    /// emitted only when the active mode/format permits them (outside
    /// position alone does not suppress a mode-eligible release). On a query
    /// error or disabled tracking, the captured button is cleared without
    /// protocol output. Out-of-viewport motion is reported only for
    /// motion-capable modes while a button is held.
    pub fn local_position(self, x: f64, y: f64) -> Option<(f64, f64)> {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let width = self.width_px()?;
        let height = self.height_px()?;
        if width == 0 || height == 0 {
            return None;
        }
        let local_x = x - self.origin_x as f64;
        let local_y = y - self.origin_y as f64;
        if !local_x.is_finite()
            || !local_y.is_finite()
            || !(local_x as f32).is_finite()
            || !(local_y as f32).is_finite()
        {
            return None;
        }
        Some((local_x, local_y))
    }

    /// Translate a window-space pixel position into viewport-local pixels
    /// only when it lies inside the terminal viewport (`[0, width)` by
    /// `[0, height)`). Non-finite or out-of-viewport positions return `None`.
    pub fn local_point(self, x: f64, y: f64) -> Option<(f64, f64)> {
        let width = self.width_px()?;
        let height = self.height_px()?;
        if width == 0 || height == 0 {
            return None;
        }
        let (local_x, local_y) = self.local_position(x, y)?;
        if local_x < 0.0 || local_y < 0.0 || local_x >= width as f64 || local_y >= height as f64 {
            return None;
        }
        Some((local_x, local_y))
    }

    fn encoder_size(self) -> Result<GhosttyMouseEncoderSize, GhosttyError> {
        let width = self.width_px();
        let height = self.height_px();
        let (Some(width), Some(height)) = (width, height) else {
            return Err(GhosttyError::InvalidMouseGeometry {
                cols: self.cols,
                rows: self.rows,
                cell_width: self.cell_width,
                cell_height: self.cell_height,
            });
        };
        if width == 0
            || height == 0
            || self.cell_width == 0
            || self.cell_height == 0
            || self.cols == 0
            || self.rows == 0
        {
            return Err(GhosttyError::InvalidMouseGeometry {
                cols: self.cols,
                rows: self.rows,
                cell_width: self.cell_width,
                cell_height: self.cell_height,
            });
        }
        Ok(GhosttyMouseEncoderSize {
            size: std::mem::size_of::<GhosttyMouseEncoderSize>(),
            screen_width: width,
            screen_height: height,
            cell_width: self.cell_width,
            cell_height: self.cell_height,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        })
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GhosttyMouseEncoderSize {
    size: usize,
    screen_width: u32,
    screen_height: u32,
    cell_width: u32,
    cell_height: u32,
    padding_top: u32,
    padding_bottom: u32,
    padding_right: u32,
    padding_left: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct GhosttyMousePosition {
    x: f32,
    y: f32,
}

/// Normalized host mouse input for the Ghostty encoder.
#[derive(Debug, Clone, Copy)]
pub struct MouseInput {
    pub action: MouseAction,
    pub button: Option<MouseButton>,
    pub mods: winit::keyboard::ModifiersState,
    pub x: f64,
    pub y: f64,
    pub geometry: MouseGeometry,
    pub any_button_pressed: bool,
}

/// Cell geometry handed to the library's pixel math. ZET draws with the GPU
/// cell size; the library only needs this for size reports and image layout.
const CELL_WIDTH_PX: u32 = 8;
const CELL_HEIGHT_PX: u32 = 16;

#[repr(C)]
struct GhosttyStyleColor {
    tag: u8,
    value: GhosttyStyleColorValue,
}

#[repr(C)]
union GhosttyStyleColorValue {
    palette: u8,
    rgb: GhosttyColorRgb,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GhosttyColorRgb {
    r: u8,
    g: u8,
    b: u8,
}

/// The ZET terminal default background in Ghostty's sRGB byte format,
/// derived from the single theme authority in `zet-gpu`.
fn theme_background_rgb() -> GhosttyColorRgb {
    let [r, g, b] = zet_gpu::theme::TERMINAL_BACKGROUND_SRGB;
    GhosttyColorRgb { r, g, b }
}

/// Shared sRGB-byte to linear-light conversion for Ghostty-resolved colors.
fn linear_ghostty_color(color: GhosttyColorRgb) -> Rgba {
    Rgba::from_srgb8(color.r, color.g, color.b)
}

/// Local visual fallback for an unset terminal foreground. This is never
/// registered with Ghostty: the pinned OSC 10/110 no-value semantics stay
/// unchanged.
fn unset_foreground_fallback() -> Rgba {
    Rgba::rgb(0.85, 0.85, 0.85)
}

/// Drawing defaults snapped once from the terminal for a resolved-color
/// frame. They are already swapped when DEC private mode 5 is enabled.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ResolvedDefaults {
    foreground: Rgba,
    background: Rgba,
}

#[repr(C)]
struct GhosttyTerminalModeConfig {
    mode: u16,
    value: bool,
}

/// `GhosttyTerminalScrollViewportValue` from `terminal.h`: a union whose
/// active arm is `intptr_t delta` for `GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA`.
/// The two padding words keep the pinned 16-byte union layout.
#[repr(C)]
#[derive(Clone, Copy)]
union GhosttyTerminalScrollViewportValue {
    delta: isize,
    #[allow(dead_code)]
    row: usize,
    #[allow(dead_code)]
    delta_prompt: isize,
    #[allow(dead_code)]
    _padding: [u64; 2],
}

/// `GhosttyTerminalScrollViewport` from `terminal.h`: tagged union by value.
#[repr(C)]
struct GhosttyTerminalScrollViewport {
    tag: i32,
    value: GhosttyTerminalScrollViewportValue,
}

/// `GhosttyGridRef` from `grid_ref.h`: untracked snapshot cell reference.
#[repr(C)]
#[derive(Clone, Copy)]
struct GhosttyGridRef {
    node: *mut c_void,
    x: u16,
    y: u16,
}

impl GhosttyGridRef {
    fn zeroed() -> Self {
        Self {
            node: std::ptr::null_mut(),
            x: 0,
            y: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GhosttyPointCoordinate {
    x: u16,
    y: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
union GhosttyPointValue {
    coordinate: GhosttyPointCoordinate,
    #[allow(dead_code)]
    padding: [u64; 2],
}

/// `GhosttyPoint` from `point.h`: tagged union of grid coordinate systems.
#[repr(C)]
struct GhosttyPoint {
    tag: i32,
    value: GhosttyPointValue,
}

/// `GhosttySelection` from `selection.h`: snapshot range between two cells.
#[repr(C)]
#[derive(Clone, Copy)]
struct GhosttySelection {
    start: GhosttyGridRef,
    end: GhosttyGridRef,
    rectangle: bool,
}

impl GhosttySelection {
    fn zeroed() -> Self {
        Self {
            start: GhosttyGridRef::zeroed(),
            end: GhosttyGridRef::zeroed(),
            rectangle: false,
        }
    }
}

/// `GhosttySelectionBuffer` from `selection.h`: caller-sized selection array.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct GhosttySelectionBuffer {
    ptr: *mut GhosttySelection,
    cap: usize,
    len: usize,
}

/// `GhosttySurfacePosition` from `types.h`.
#[repr(C)]
#[derive(Clone, Copy)]
struct GhosttySurfacePosition {
    x: f64,
    y: f64,
}

/// `GhosttySelectionGestureGeometry` from `selection.h`.
#[repr(C)]
#[derive(Clone, Copy)]
struct GhosttySelectionGestureGeometry {
    columns: u32,
    cell_width: u32,
    padding_left: u32,
    screen_height: u32,
}

/// `GhosttyRenderStateRowSelection` from `render.h`.
#[repr(C)]
struct GhosttyRenderStateRowSelection {
    size: usize,
    start_x: u16,
    end_x: u16,
}

#[repr(C)]
struct GhosttyStyle {
    fg_color: GhosttyStyleColor,
    bg_color: GhosttyStyleColor,
    underline_color: GhosttyStyleColor,
    flags: u16,
    reserved: u16,
}

/// `GhosttyRenderStateCursor` from `render.h`: a sized struct
/// (`size_t size`, then the fields below).
#[repr(C)]
struct GhosttyRenderStateCursor {
    size: usize,
    viewport_has_value: bool,
    viewport_x: u16,
    viewport_y: u16,
    wide_tail: bool,
    visible: bool,
    blinking: bool,
    password_input: bool,
    /// Pinned `GhosttyCursorStyle` from the same render-state cursor snapshot.
    visual_style: i32,
}

// The C ABI promises these layouts. If a header mirror drifts, fail the build
// instead of reading garbage through a mismatched struct.
const _: () = {
    assert!(std::mem::size_of::<GhosttyTerminalModeConfig>() == 4);
    assert!(std::mem::align_of::<GhosttyTerminalModeConfig>() == 2);
    assert!(std::mem::size_of::<GhosttyStyleColor>() == 4);
    assert!(std::mem::align_of::<GhosttyStyleColor>() == 1);
    assert!(std::mem::size_of::<GhosttyStyle>() == 16);
    assert!(std::mem::align_of::<GhosttyStyle>() == 2);
    assert!(std::mem::size_of::<GhosttyRenderStateCursor>() == 24);
    assert!(std::mem::align_of::<GhosttyRenderStateCursor>() == 8);
    assert!(std::mem::size_of::<GhosttyMouseEncoderSize>() == 40);
    assert!(std::mem::align_of::<GhosttyMouseEncoderSize>() == 8);
    assert!(std::mem::size_of::<GhosttyMousePosition>() == 8);
    assert!(std::mem::align_of::<GhosttyMousePosition>() == 4);
    assert!(std::mem::size_of::<GhosttyTerminalScrollViewportValue>() == 16);
    assert!(std::mem::align_of::<GhosttyTerminalScrollViewportValue>() == 8);
    assert!(std::mem::size_of::<GhosttyTerminalScrollViewport>() == 24);
    assert!(std::mem::align_of::<GhosttyTerminalScrollViewport>() == 8);
    assert!(std::mem::size_of::<GhosttyGridRef>() == 16);
    assert!(std::mem::align_of::<GhosttyGridRef>() == 8);
    assert!(std::mem::size_of::<GhosttyPointCoordinate>() == 8);
    assert!(std::mem::align_of::<GhosttyPointCoordinate>() == 4);
    assert!(std::mem::size_of::<GhosttyPointValue>() == 16);
    assert!(std::mem::align_of::<GhosttyPointValue>() == 8);
    assert!(std::mem::size_of::<GhosttyPoint>() == 24);
    assert!(std::mem::align_of::<GhosttyPoint>() == 8);
    assert!(std::mem::size_of::<GhosttySelection>() == 40);
    assert!(std::mem::align_of::<GhosttySelection>() == 8);
    assert!(std::mem::size_of::<GhosttySelectionBuffer>() == 24);
    assert!(std::mem::align_of::<GhosttySelectionBuffer>() == 8);
    assert!(std::mem::size_of::<GhosttySurfacePosition>() == 16);
    assert!(std::mem::align_of::<GhosttySurfacePosition>() == 8);
    assert!(std::mem::size_of::<GhosttySelectionGestureGeometry>() == 16);
    assert!(std::mem::align_of::<GhosttySelectionGestureGeometry>() == 4);
    assert!(std::mem::size_of::<GhosttyRenderStateRowSelection>() == 16);
    assert!(std::mem::align_of::<GhosttyRenderStateRowSelection>() == 8);
    assert!(std::mem::size_of::<GhosttyCodepointBuffer>() == 24);
    assert!(std::mem::align_of::<GhosttyCodepointBuffer>() == 8);
};

type GhosttyTerminalHandle = *mut c_void;
type GhosttyRenderState = *mut c_void;
type GhosttyRenderStateRowIterator = *mut c_void;
type GhosttyRenderStateRowCells = *mut c_void;
type GhosttyResult = i32;

/// `GHOSTTY_TERMINAL_OPT_WRITE_PTY` callback (`GhosttyTerminalWritePtyFn`).
///
/// Called synchronously from inside `ghostty_terminal_vt_write`; the data is
/// borrowed for the call only, so it is copied before returning.
type GhosttyTerminalWritePtyFn = extern "C" fn(
    terminal: GhosttyTerminalHandle,
    userdata: *mut c_void,
    data: *const u8,
    len: usize,
);

#[link(name = "ghostty-vt")]
extern "C" {
    fn ghostty_terminal_new(
        allocator: *const c_void,
        terminal: *mut GhosttyTerminalHandle,
        cols: u16,
        rows: u16,
    ) -> GhosttyResult;
    fn ghostty_terminal_free(terminal: GhosttyTerminalHandle);
    fn ghostty_terminal_set(
        terminal: GhosttyTerminalHandle,
        option: i32,
        value: *const c_void,
    ) -> GhosttyResult;
    fn ghostty_terminal_vt_write(terminal: GhosttyTerminalHandle, data: *const u8, len: usize);
    fn ghostty_terminal_scroll_viewport(
        terminal: GhosttyTerminalHandle,
        behavior: GhosttyTerminalScrollViewport,
    ) -> GhosttyResult;
    fn ghostty_terminal_resize(
        terminal: GhosttyTerminalHandle,
        cols: u16,
        rows: u16,
        cw: u32,
        ch: u32,
    ) -> GhosttyResult;
    fn ghostty_render_state_new(
        allocator: *const c_void,
        state: *mut GhosttyRenderState,
    ) -> GhosttyResult;
    fn ghostty_render_state_free(state: GhosttyRenderState);
    fn ghostty_render_state_update(
        state: GhosttyRenderState,
        terminal: GhosttyTerminalHandle,
    ) -> GhosttyResult;
    fn ghostty_render_state_get(
        state: GhosttyRenderState,
        key: i32,
        out: *mut c_void,
    ) -> GhosttyResult;
    fn ghostty_render_state_row_iterator_new(
        allocator: *const c_void,
        out: *mut GhosttyRenderStateRowIterator,
    ) -> GhosttyResult;
    fn ghostty_render_state_row_iterator_free(it: GhosttyRenderStateRowIterator);
    fn ghostty_render_state_row_iterator_next(it: GhosttyRenderStateRowIterator) -> bool;
    fn ghostty_render_state_row_get(
        it: GhosttyRenderStateRowIterator,
        key: i32,
        out: *mut c_void,
    ) -> GhosttyResult;
    fn ghostty_render_state_row_cells_new(
        allocator: *const c_void,
        out: *mut GhosttyRenderStateRowCells,
    ) -> GhosttyResult;
    fn ghostty_render_state_row_cells_free(cells: GhosttyRenderStateRowCells);
    fn ghostty_render_state_row_cells_next(cells: GhosttyRenderStateRowCells) -> bool;
    fn ghostty_render_state_row_cells_get(
        cells: GhosttyRenderStateRowCells,
        key: i32,
        out: *mut c_void,
    ) -> GhosttyResult;
    fn ghostty_cell_get(cell: u64, key: i32, out: *mut c_void) -> GhosttyResult;
    fn ghostty_paste_encode(
        data: *mut u8,
        data_len: usize,
        bracketed: bool,
        buf: *mut u8,
        buf_len: usize,
        out_written: *mut usize,
    ) -> GhosttyResult;
    fn ghostty_terminal_get(
        terminal: GhosttyTerminalHandle,
        key: i32,
        out: *mut c_void,
    ) -> GhosttyResult;
    fn ghostty_key_event_new(
        allocator: *const c_void,
        event: *mut GhosttyKeyEventHandle,
    ) -> GhosttyResult;
    fn ghostty_key_event_free(event: GhosttyKeyEventHandle);
    fn ghostty_key_event_set_action(event: GhosttyKeyEventHandle, action: i32) -> GhosttyResult;
    fn ghostty_key_event_set_key(event: GhosttyKeyEventHandle, key: i32) -> GhosttyResult;
    fn ghostty_key_event_set_mods(event: GhosttyKeyEventHandle, mods: u16) -> GhosttyResult;
    fn ghostty_key_event_set_utf8(
        event: GhosttyKeyEventHandle,
        utf8: GhosttyString,
    ) -> GhosttyResult;
    fn ghostty_key_encoder_new(
        allocator: *const c_void,
        encoder: *mut GhosttyKeyEncoderHandle,
    ) -> GhosttyResult;
    fn ghostty_key_encoder_free(encoder: GhosttyKeyEncoderHandle);
    fn ghostty_key_encoder_set_from_terminal(
        encoder: GhosttyKeyEncoderHandle,
        terminal: GhosttyTerminalHandle,
    ) -> GhosttyResult;
    fn ghostty_key_encoder_encode(
        encoder: GhosttyKeyEncoderHandle,
        event: GhosttyKeyEventHandle,
        buf: *mut u8,
        buf_len: usize,
        out_written: *mut usize,
    ) -> GhosttyResult;
    fn ghostty_mouse_event_new(
        allocator: *const c_void,
        event: *mut GhosttyMouseEventHandle,
    ) -> GhosttyResult;
    fn ghostty_mouse_event_free(event: GhosttyMouseEventHandle);
    fn ghostty_mouse_event_set_action(event: GhosttyMouseEventHandle, action: i32)
        -> GhosttyResult;
    fn ghostty_mouse_event_set_button(event: GhosttyMouseEventHandle, button: i32)
        -> GhosttyResult;
    fn ghostty_mouse_event_clear_button(event: GhosttyMouseEventHandle) -> GhosttyResult;
    fn ghostty_mouse_event_set_mods(event: GhosttyMouseEventHandle, mods: u16) -> GhosttyResult;
    fn ghostty_mouse_event_set_position(
        event: GhosttyMouseEventHandle,
        position: GhosttyMousePosition,
    ) -> GhosttyResult;
    fn ghostty_mouse_encoder_new(
        allocator: *const c_void,
        encoder: *mut GhosttyMouseEncoderHandle,
    ) -> GhosttyResult;
    fn ghostty_mouse_encoder_free(encoder: GhosttyMouseEncoderHandle);
    fn ghostty_mouse_encoder_set(
        encoder: GhosttyMouseEncoderHandle,
        option: i32,
        value: *const c_void,
    ) -> GhosttyResult;
    fn ghostty_mouse_encoder_set_from_terminal(
        encoder: GhosttyMouseEncoderHandle,
        terminal: GhosttyTerminalHandle,
    ) -> GhosttyResult;
    fn ghostty_mouse_encoder_encode(
        encoder: GhosttyMouseEncoderHandle,
        event: GhosttyMouseEventHandle,
        buf: *mut u8,
        buf_len: usize,
        out_written: *mut usize,
    ) -> GhosttyResult;
    fn ghostty_terminal_grid_ref(
        terminal: GhosttyTerminalHandle,
        point: GhosttyPoint,
        out_ref: *mut GhosttyGridRef,
    ) -> GhosttyResult;
    fn ghostty_terminal_point_from_grid_ref(
        terminal: GhosttyTerminalHandle,
        grid_ref: *const GhosttyGridRef,
        tag: i32,
        out: *mut GhosttyPointCoordinate,
    ) -> GhosttyResult;
    fn ghostty_search_new(
        allocator: *const c_void,
        out_search: *mut GhosttySearchHandle,
        terminal: GhosttyTerminalHandle,
    ) -> GhosttyResult;
    fn ghostty_search_free(search: GhosttySearchHandle);
    fn ghostty_search_tick(search: GhosttySearchHandle, out_status: *mut i32) -> GhosttyResult;
    fn ghostty_search_feed(search: GhosttySearchHandle) -> GhosttyResult;
    fn ghostty_search_select_next(search: GhosttySearchHandle) -> GhosttyResult;
    fn ghostty_search_select_prev(search: GhosttySearchHandle) -> GhosttyResult;
    fn ghostty_search_set(
        search: GhosttySearchHandle,
        option: i32,
        value: *const c_void,
    ) -> GhosttyResult;
    fn ghostty_search_get(
        search: GhosttySearchHandle,
        data: i32,
        value: *mut c_void,
    ) -> GhosttyResult;
    fn ghostty_terminal_select_all(
        terminal: GhosttyTerminalHandle,
        out_selection: *mut GhosttySelection,
    ) -> GhosttyResult;
    fn ghostty_selection_gesture_new(
        allocator: *const c_void,
        out_gesture: *mut GhosttySelectionGestureHandle,
    ) -> GhosttyResult;
    fn ghostty_selection_gesture_free(
        gesture: GhosttySelectionGestureHandle,
        terminal: GhosttyTerminalHandle,
    );
    fn ghostty_selection_gesture_reset(
        gesture: GhosttySelectionGestureHandle,
        terminal: GhosttyTerminalHandle,
    );
    fn ghostty_selection_gesture_event_new(
        allocator: *const c_void,
        out_event: *mut GhosttySelectionGestureEventHandle,
        event_type: i32,
    ) -> GhosttyResult;
    fn ghostty_selection_gesture_event_free(event: GhosttySelectionGestureEventHandle);
    fn ghostty_selection_gesture_event_set(
        event: GhosttySelectionGestureEventHandle,
        option: i32,
        value: *const c_void,
    ) -> GhosttyResult;
    fn ghostty_selection_gesture_event(
        gesture: GhosttySelectionGestureHandle,
        terminal: GhosttyTerminalHandle,
        event: GhosttySelectionGestureEventHandle,
        out_selection: *mut GhosttySelection,
    ) -> GhosttyResult;
    fn ghostty_formatter_terminal_new(
        allocator: *const c_void,
        formatter: *mut GhosttyFormatterHandle,
        terminal: GhosttyTerminalHandle,
    ) -> GhosttyResult;
    fn ghostty_formatter_set(
        formatter: GhosttyFormatterHandle,
        option: i32,
        value: *const c_void,
    ) -> GhosttyResult;
    fn ghostty_formatter_format_buf(
        formatter: GhosttyFormatterHandle,
        buf: *mut u8,
        buf_len: usize,
        out_written: *mut usize,
    ) -> GhosttyResult;
    fn ghostty_formatter_free(formatter: GhosttyFormatterHandle);
}

type GhosttyKeyEventHandle = *mut c_void;
type GhosttyKeyEncoderHandle = *mut c_void;
type GhosttyMouseEventHandle = *mut c_void;
type GhosttyMouseEncoderHandle = *mut c_void;
type GhosttySelectionGestureHandle = *mut c_void;
type GhosttySelectionGestureEventHandle = *mut c_void;
type GhosttyFormatterHandle = *mut c_void;
type GhosttySearchHandle = *mut c_void;

/// Progress state of an authoritative Ghostty search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchStatus {
    Running,
    FeedRequired,
    Complete,
}

impl SearchStatus {
    fn from_raw(raw: i32) -> Result<Self, GhosttyError> {
        match raw {
            SEARCH_STATUS_RUNNING => Ok(SearchStatus::Running),
            SEARCH_STATUS_FEED_REQUIRED => Ok(SearchStatus::FeedRequired),
            SEARCH_STATUS_COMPLETE => Ok(SearchStatus::Complete),
            code => Err(GhosttyError::Result {
                op: "ghostty_search_get(status)",
                code,
            }),
        }
    }
}

/// Snapshot of the search's scalar progress.
///
/// `Complete` means caught up with the terminal **as of the last feed**, not
/// forever: later terminal mutations mark `stale` until another feed/update.
/// `total_matches` while incomplete is progress, never proof of no matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SearchProgress {
    pub status: SearchStatus,
    pub total_matches: usize,
    pub selected_index: Option<usize>,
    pub stale: bool,
}

/// A match snapshot is either freshly converted into owned data for the
/// current terminal epoch, or stale because the terminal mutated afterwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SearchSnapshot<T> {
    Fresh(T),
    Stale,
}

/// One inclusive viewport-row span owned by the adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SearchSpan {
    pub row: u16,
    pub start_col: u16,
    pub end_col: u16,
}

/// Owned clipped row spans for one search match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SearchMatchSpans {
    pub spans: Vec<SearchSpan>,
}

/// Owned RAII wrapper for one pinned `GhosttySearch` handle.
struct Search {
    handle: GhosttySearchHandle,
}

impl Search {
    fn new(terminal: GhosttyTerminalHandle) -> Result<Self, GhosttyError> {
        let mut handle: GhosttySearchHandle = std::ptr::null_mut();
        #[cfg(test)]
        SEARCH_NEWS.with(|count| count.set(count.get() + 1));
        unsafe {
            check_result(
                "ghostty_search_new",
                ghostty_search_new(std::ptr::null(), &mut handle, terminal),
            )?;
        }
        let handle = check_handle("ghostty_search_new", handle)?;
        Ok(Self { handle })
    }

    fn handle(&self) -> GhosttySearchHandle {
        self.handle
    }
}

#[cfg(test)]
std::thread_local! {
    static SEARCH_NEWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SEARCH_FREES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn free_search(handle: GhosttySearchHandle) {
    #[cfg(test)]
    SEARCH_FREES.with(|count| count.set(count.get() + 1));
    unsafe { ghostty_search_free(handle) }
}

impl Drop for Search {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            free_search(self.handle);
            self.handle = std::ptr::null_mut();
        }
    }
}

/// RAII owner for one `GhosttyKeyEvent` handle.
///
/// Constructed only after a nonzero handle is returned; `Drop` is the single
/// free path, so every error return and unwind frees exactly once.
struct KeyEvent {
    handle: GhosttyKeyEventHandle,
}

impl KeyEvent {
    fn new() -> Result<Self, GhosttyError> {
        let mut handle: GhosttyKeyEventHandle = std::ptr::null_mut();
        unsafe {
            check_result(
                "ghostty_key_event_new",
                ghostty_key_event_new(std::ptr::null(), &mut handle),
            )?;
        }
        let handle = check_handle("ghostty_key_event_new", handle)?;
        Ok(Self { handle })
    }

    fn handle(&self) -> GhosttyKeyEventHandle {
        self.handle
    }
}

#[cfg(test)]
std::thread_local! {
    static KEY_EVENT_FREES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn free_key_event(handle: GhosttyKeyEventHandle) {
    #[cfg(test)]
    KEY_EVENT_FREES.with(|count| count.set(count.get() + 1));
    unsafe { ghostty_key_event_free(handle) }
}

impl Drop for KeyEvent {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            free_key_event(self.handle);
            self.handle = std::ptr::null_mut();
        }
    }
}

/// RAII owner for one `GhosttyMouseEvent` handle.
///
/// Like [`KeyEvent`], `Drop` is the single free path so every setter/encode
/// error and unwind releases the event exactly once.
struct MouseEvent {
    handle: GhosttyMouseEventHandle,
}

impl MouseEvent {
    fn new() -> Result<Self, GhosttyError> {
        let mut handle: GhosttyMouseEventHandle = std::ptr::null_mut();
        unsafe {
            check_result(
                "ghostty_mouse_event_new",
                ghostty_mouse_event_new(std::ptr::null(), &mut handle),
            )?;
        }
        let handle = check_handle("ghostty_mouse_event_new", handle)?;
        Ok(Self { handle })
    }

    fn handle(&self) -> GhosttyMouseEventHandle {
        self.handle
    }
}

#[cfg(test)]
std::thread_local! {
    static MOUSE_EVENT_FREES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn free_mouse_event(handle: GhosttyMouseEventHandle) {
    #[cfg(test)]
    MOUSE_EVENT_FREES.with(|count| count.set(count.get() + 1));
    unsafe { ghostty_mouse_event_free(handle) }
}

impl Drop for MouseEvent {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            free_mouse_event(self.handle);
            self.handle = std::ptr::null_mut();
        }
    }
}

/// RAII owner for one `GhosttyFormatter` handle.
struct Formatter {
    handle: GhosttyFormatterHandle,
}

impl Formatter {
    fn new(terminal: GhosttyTerminalHandle) -> Result<Self, GhosttyError> {
        let mut handle: GhosttyFormatterHandle = std::ptr::null_mut();
        unsafe {
            check_result(
                "ghostty_formatter_terminal_new",
                ghostty_formatter_terminal_new(std::ptr::null(), &mut handle, terminal),
            )?;
        }
        let handle = check_handle("ghostty_formatter_terminal_new", handle)?;
        Ok(Self { handle })
    }

    fn handle(&self) -> GhosttyFormatterHandle {
        self.handle
    }
}

impl Drop for Formatter {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { ghostty_formatter_free(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

fn new_selection_gesture_event(
    kind: i32,
) -> Result<GhosttySelectionGestureEventHandle, GhosttyError> {
    let mut event: GhosttySelectionGestureEventHandle = std::ptr::null_mut();
    unsafe {
        check_result(
            "ghostty_selection_gesture_event_new",
            ghostty_selection_gesture_event_new(std::ptr::null(), &mut event, kind),
        )?;
    }
    check_handle("ghostty_selection_gesture_event_new", event)
}

/// Valid winit key text for `ghostty_key_event_set_utf8`.
///
/// The pinned header forbids C0 controls (U+0000–U+001F), DEL (U+007F), and
/// platform function-key PUA text (U+F700–U+F8FF); those events pass an empty
/// string and the encoder uses the physical key. Everything else is returned
/// as a borrow with its original Unicode bytes.
fn valid_key_text(text: Option<&str>) -> Option<&str> {
    text.filter(|t| {
        !t.is_empty()
            && !t
                .chars()
                .any(|c| c <= '\u{1f}' || c == '\u{7f}' || ('\u{f700}'..='\u{f8ff}').contains(&c))
    })
}

#[repr(C)]
struct GhosttyString {
    ptr: *const u8,
    len: usize,
}

/// `GhosttyCodepointBuffer` from `types.h`: caller-sized grapheme output.
#[repr(C)]
struct GhosttyCodepointBuffer {
    ptr: *mut u32,
    cap: usize,
    len: usize,
}

/// Everything this adapter can refuse to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GhosttyError {
    /// A libghostty-vt call returned a non-success result code.
    Result { op: &'static str, code: i32 },
    /// A call reported success but produced no handle.
    NullHandle { op: &'static str },
    /// A grid size the ABI rejects (`cols`/`rows` must be nonzero).
    InvalidDimensions { cols: u16, rows: u16 },
    /// The library reported geometry that cannot be laid out.
    InvalidFrame { cols: u16, rows: u16 },
    /// The library reported a cursor outside the frame it described.
    CursorOutOfBounds {
        x: u16,
        y: u16,
        cols: u16,
        rows: u16,
    },
    /// The render-state iterator ended before the complete frame was read.
    IncompleteFrame {
        expected_rows: u16,
        actual_rows: u16,
        expected_cols: u16,
        actual_cols: u16,
    },
    /// Mouse geometry was empty or could not be converted to pixel bounds.
    InvalidMouseGeometry {
        cols: u32,
        rows: u32,
        cell_width: u32,
        cell_height: u32,
    },
    /// A library-reported encoded output exceeded the adapter's safety bound.
    OutputLimitExceeded { op: &'static str, needed: usize },
    /// User-provided input exceeded a fixed adapter safety bound.
    InputLimitExceeded {
        op: &'static str,
        provided: usize,
        limit: usize,
    },
    /// A library-reported frame or cluster exceeded a fixed adapter bound.
    LimitExceeded {
        op: &'static str,
        needed: usize,
        limit: usize,
    },
}
impl fmt::Display for GhosttyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GhosttyError::Result { op, code } => write!(f, "{op} failed: {code}"),
            GhosttyError::NullHandle { op } => write!(f, "{op} returned no handle"),
            GhosttyError::InvalidDimensions { cols, rows } => {
                write!(f, "invalid terminal size {cols}x{rows}")
            }
            GhosttyError::InvalidFrame { cols, rows } => {
                write!(f, "render state reported {cols}x{rows} cells")
            }
            GhosttyError::CursorOutOfBounds { x, y, cols, rows } => {
                write!(f, "cursor {x},{y} outside the {cols}x{rows} frame")
            }
            GhosttyError::IncompleteFrame {
                expected_rows,
                actual_rows,
                expected_cols,
                actual_cols,
            } => write!(
                f,
                "incomplete frame: expected {expected_cols}x{expected_rows}, got {actual_cols}x{actual_rows}"
            ),
            GhosttyError::InvalidMouseGeometry {
                cols,
                rows,
                cell_width,
                cell_height,
            } => write!(
                f,
                "invalid mouse geometry: {cols}x{rows} cells at {cell_width}x{cell_height} px"
            ),
            GhosttyError::OutputLimitExceeded { op, needed } => {
                write!(f, "{op} requires {needed} bytes, above safety limit")
            }
            GhosttyError::InputLimitExceeded {
                op,
                provided,
                limit,
            } => write!(
                f,
                "{op} input is {provided} bytes, above {limit}-byte safety limit"
            ),
            GhosttyError::LimitExceeded { op, needed, limit } => write!(
                f,
                "{op} needs {needed} elements, above the {limit}-element safety limit"
            ),
        }
    }
}

impl std::error::Error for GhosttyError {}

fn check_result(op: &'static str, code: i32) -> Result<(), GhosttyError> {
    if code == RESULT_SUCCESS {
        Ok(())
    } else {
        Err(GhosttyError::Result { op, code })
    }
}

fn check_handle<T>(op: &'static str, handle: *mut T) -> Result<*mut T, GhosttyError> {
    if handle.is_null() {
        Err(GhosttyError::NullHandle { op })
    } else {
        Ok(handle)
    }
}

/// Validate an entry count for a pinned Ghostty selection buffer before
/// allocation. Multiplication is checked first; the documented entry cap is
/// then enforced, and the error reports the required byte size.
fn search_buffer_bytes(
    entries: usize,
    max_entries: usize,
    op: &'static str,
) -> Result<usize, GhosttyError> {
    let bytes = entries
        .checked_mul(std::mem::size_of::<GhosttySelection>())
        .ok_or(GhosttyError::OutputLimitExceeded {
            op,
            needed: usize::MAX,
        })?;
    if entries > max_entries {
        return Err(GhosttyError::OutputLimitExceeded { op, needed: bytes });
    }
    Ok(bytes)
}

/// Lazily-created search ownership plus epoch/snapshot bookkeeping.
#[derive(Default)]
struct SearchState {
    handle: Option<Search>,
    terminal_epoch: u64,
    feed_epoch: Option<u64>,
    snapshot_epoch: Option<u64>,
    #[cfg(test)]
    fail_after_handle_new: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_set: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_feed: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_tick: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_get: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_select: std::cell::Cell<bool>,
    #[cfg(test)]
    out_of_space_failures: std::cell::Cell<usize>,
    #[cfg(test)]
    buffer_fill_calls: std::cell::Cell<usize>,
    #[cfg(test)]
    feed_calls: std::cell::Cell<usize>,
    #[cfg(test)]
    tick_calls: std::cell::Cell<usize>,
    #[cfg(test)]
    select_calls: std::cell::Cell<usize>,
}

/// Responses the library wants written back to the PTY, in order, plus the
/// adapter's owned search state.
///
/// Boxed inside [`GhosttyTerminal`] so the `userdata` pointer handed to the
/// library stays valid even if the terminal itself moves, and so adding the
/// private search adapter does not enlarge the terminal enum variant.
#[derive(Default)]
struct PtyReplySink {
    replies: RefCell<Vec<Vec<u8>>>,
    /// Bytes contributed by replies generated during the current feed.
    feed_bytes: RefCell<usize>,
    /// Callbacks (replies) generated during the current feed.
    feed_callbacks: RefCell<usize>,
    /// Set when the current feed exceeded the per-feed reply budget.
    overflowed: RefCell<bool>,
    search: SearchState,
}

extern "C" fn on_write_pty(
    _terminal: GhosttyTerminalHandle,
    userdata: *mut c_void,
    data: *const u8,
    len: usize,
) {
    if userdata.is_null() || len == 0 {
        return;
    }
    // SAFETY: `userdata` is the address of the sink owned by the terminal that
    // registered it, and the library invokes this callback synchronously from
    // `ghostty_terminal_vt_write`, while no Rust borrow of the sink is held.
    let sink = unsafe { &*(userdata as *const PtyReplySink) };

    // Per-feed reply budget: 64 KiB of bytes and 4,096 callbacks. A single
    // excess rejects the whole pending batch (including any retained earlier
    // replies) instead of truncating or keeping a prefix.
    const REPLY_BYTE_LIMIT: usize = 64 * 1024;
    const REPLY_CALLBACK_LIMIT: usize = 4096;

    // Reject an invalid pointer or oversized callback before touching the
    // pointer: `slice::from_raw_parts` must never see a null pointer or a
    // length above the per-feed byte limit.
    if data.is_null() || len > REPLY_BYTE_LIMIT {
        sink.replies.borrow_mut().clear();
        *sink.feed_bytes.borrow_mut() = 0;
        *sink.feed_callbacks.borrow_mut() = 0;
        *sink.overflowed.borrow_mut() = true;
        return;
    }

    // If this feed already overflowed, stay empty for the rest of the feed.
    if *sink.overflowed.borrow() {
        sink.replies.borrow_mut().clear();
        *sink.feed_bytes.borrow_mut() = 0;
        *sink.feed_callbacks.borrow_mut() = 0;
        return;
    }

    let current_callbacks = *sink.feed_callbacks.borrow();
    let current_bytes = *sink.feed_bytes.borrow();

    // Checked arithmetic: a wrapped accumulator must fail closed instead of
    // wrapping to zero and retaining a reply.
    let next_callbacks = match current_callbacks.checked_add(1) {
        Some(v) => v,
        None => {
            sink.replies.borrow_mut().clear();
            *sink.feed_bytes.borrow_mut() = 0;
            *sink.feed_callbacks.borrow_mut() = 0;
            *sink.overflowed.borrow_mut() = true;
            return;
        }
    };
    let next_bytes = match current_bytes.checked_add(len) {
        Some(v) => v,
        None => {
            sink.replies.borrow_mut().clear();
            *sink.feed_bytes.borrow_mut() = 0;
            *sink.feed_callbacks.borrow_mut() = 0;
            *sink.overflowed.borrow_mut() = true;
            return;
        }
    };

    if next_callbacks > REPLY_CALLBACK_LIMIT || next_bytes > REPLY_BYTE_LIMIT {
        // Reject the whole pending batch.
        sink.replies.borrow_mut().clear();
        *sink.feed_bytes.borrow_mut() = 0;
        *sink.feed_callbacks.borrow_mut() = 0;
        *sink.overflowed.borrow_mut() = true;
        return;
    }

    // Only construct the slice once all guards have passed.
    let bytes = if len == 0 {
        &[] as &[u8]
    } else {
        unsafe { std::slice::from_raw_parts(data, len) }
    };

    sink.replies.borrow_mut().push(bytes.to_vec());
    *sink.feed_bytes.borrow_mut() = next_bytes;
    *sink.feed_callbacks.borrow_mut() = next_callbacks;
}

pub struct GhosttyTerminal {
    term: GhosttyTerminalHandle,
    render_state: GhosttyRenderState,
    replies: Box<PtyReplySink>,
    key_encoder: GhosttyKeyEncoderHandle,
    mouse_encoder: GhosttyMouseEncoderHandle,
    selection_gesture: GhosttySelectionGestureHandle,
    selection_press_event: GhosttySelectionGestureEventHandle,
    selection_drag_event: GhosttySelectionGestureEventHandle,
    selection_release_event: GhosttySelectionGestureEventHandle,
    /// Set whenever the terminal stream may have changed mouse modes or
    /// alternate screen state; next mouse encode syncs from the terminal.
    mouse_dirty: bool,
    /// Last encoder geometry installed so unchanged geometry does not reset
    /// the encoder's motion-deduplication cell.
    mouse_size: Option<GhosttyMouseEncoderSize>,
    #[cfg(test)]
    fail_key_after_new: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_mode_query: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_paste_encode: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_mouse_after_new: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_mouse_sync: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_mouse_encode: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_mouse_tracking_query: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_active_screen_query: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_scroll_viewport: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_selection_get: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_formatter_format: std::cell::Cell<bool>,
    #[cfg(test)]
    formatter_format_calls: std::cell::Cell<usize>,
    #[cfg(test)]
    fail_terminal_background: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_terminal_foreground: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_row_cell_fg_color: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_row_cell_bg_color: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_row_cell_graphemes_out_of_space: std::cell::Cell<bool>,
}

/// Map the pinned `GhosttyCursorStyle` integer to the renderer shape. Unknown
/// values fall back to the existing solid block cursor.
fn cursor_shape_from_ghostty(visual_style: i32) -> GhosttyCursorShape {
    match visual_style {
        GHOSTTY_CURSOR_STYLE_BAR => GhosttyCursorShape::Bar,
        GHOSTTY_CURSOR_STYLE_BLOCK => GhosttyCursorShape::Block,
        GHOSTTY_CURSOR_STYLE_UNDERLINE => GhosttyCursorShape::Underline,
        GHOSTTY_CURSOR_STYLE_BLOCK_HOLLOW => GhosttyCursorShape::HollowBlock,
        _ => GhosttyCursorShape::Block,
    }
}

impl GhosttyTerminal {
    pub fn new(cols: u16, rows: u16) -> Result<Self, GhosttyError> {
        if cols == 0 || rows == 0 {
            return Err(GhosttyError::InvalidDimensions { cols, rows });
        }
        unsafe {
            let mut term: GhosttyTerminalHandle = std::ptr::null_mut();
            check_result(
                "ghostty_terminal_new",
                ghostty_terminal_new(std::ptr::null(), &mut term, cols, rows),
            )?;
            let term = check_handle("ghostty_terminal_new", term)?;
            let mut render_state: GhosttyRenderState = std::ptr::null_mut();
            let render_state = match check_result(
                "ghostty_render_state_new",
                ghostty_render_state_new(std::ptr::null(), &mut render_state),
            )
            .and_then(|()| check_handle("ghostty_render_state_new", render_state))
            {
                Ok(state) => state,
                Err(e) => {
                    ghostty_terminal_free(term);
                    return Err(e);
                }
            };
            let mut this = Self {
                term,
                render_state,
                replies: Box::new(PtyReplySink::default()),
                key_encoder: std::ptr::null_mut(),
                mouse_encoder: std::ptr::null_mut(),
                selection_gesture: std::ptr::null_mut(),
                selection_press_event: std::ptr::null_mut(),
                selection_drag_event: std::ptr::null_mut(),
                selection_release_event: std::ptr::null_mut(),
                mouse_dirty: true,
                mouse_size: None,
                #[cfg(test)]
                fail_key_after_new: std::cell::Cell::new(false),
                #[cfg(test)]
                fail_mode_query: std::cell::Cell::new(false),
                #[cfg(test)]
                fail_paste_encode: std::cell::Cell::new(false),
                #[cfg(test)]
                fail_mouse_after_new: std::cell::Cell::new(false),
                #[cfg(test)]
                fail_mouse_sync: std::cell::Cell::new(false),
                #[cfg(test)]
                fail_mouse_encode: std::cell::Cell::new(false),
                #[cfg(test)]
                fail_mouse_tracking_query: std::cell::Cell::new(false),
                #[cfg(test)]
                fail_active_screen_query: std::cell::Cell::new(false),
                #[cfg(test)]
                fail_scroll_viewport: std::cell::Cell::new(false),
                #[cfg(test)]
                fail_selection_get: std::cell::Cell::new(false),
                #[cfg(test)]
                fail_formatter_format: std::cell::Cell::new(false),
                #[cfg(test)]
                formatter_format_calls: std::cell::Cell::new(0),
                #[cfg(test)]
                fail_terminal_background: std::cell::Cell::new(false),
                #[cfg(test)]
                fail_terminal_foreground: std::cell::Cell::new(false),
                #[cfg(test)]
                fail_row_cell_fg_color: std::cell::Cell::new(false),
                #[cfg(test)]
                fail_row_cell_bg_color: std::cell::Cell::new(false),
                #[cfg(test)]
                fail_row_cell_graphemes_out_of_space: std::cell::Cell::new(false),
            };
            // Responses are only truthful if the callback is installed before
            // the first byte arrives; a failure here fails construction.
            this.install_reply_callback()?;
            this.configure_default_background()?;
            // Key encoder is configured from terminal state before each encode.
            let mut encoder: GhosttyKeyEncoderHandle = std::ptr::null_mut();
            check_result(
                "ghostty_key_encoder_new",
                ghostty_key_encoder_new(std::ptr::null(), &mut encoder),
            )?;
            let encoder = check_handle("ghostty_key_encoder_new", encoder)?;
            this.key_encoder = encoder;
            // Mouse encoder is configured from authoritative terminal state
            // and the renderer's actual viewport geometry before each encode.
            let mut mouse_encoder: GhosttyMouseEncoderHandle = std::ptr::null_mut();
            check_result(
                "ghostty_mouse_encoder_new",
                ghostty_mouse_encoder_new(std::ptr::null(), &mut mouse_encoder),
            )?;
            let mouse_encoder = check_handle("ghostty_mouse_encoder_new", mouse_encoder)?;
            this.mouse_encoder = mouse_encoder;
            let track_last_cell = true;
            check_result(
                "ghostty_mouse_encoder_set(track_last_cell)",
                ghostty_mouse_encoder_set(
                    this.mouse_encoder,
                    MOUSE_ENCODER_OPT_TRACK_LAST_CELL,
                    &track_last_cell as *const bool as *const c_void,
                ),
            )?;
            // Selection gestures are serialized with all terminal mutations
            // through this adapter's `&mut self`; their events are reusable.
            let mut gesture: GhosttySelectionGestureHandle = std::ptr::null_mut();
            check_result(
                "ghostty_selection_gesture_new",
                ghostty_selection_gesture_new(std::ptr::null(), &mut gesture),
            )?;
            this.selection_gesture = check_handle("ghostty_selection_gesture_new", gesture)?;
            this.selection_press_event = new_selection_gesture_event(SELECTION_EVENT_PRESS)?;
            this.selection_drag_event = new_selection_gesture_event(SELECTION_EVENT_DRAG)?;
            this.selection_release_event = new_selection_gesture_event(SELECTION_EVENT_RELEASE)?;
            Ok(this)
        }
    }

    /// Register ZET's single terminal-background authority with Ghostty.
    /// Leave the default foreground unset: the pinned terminal's OSC 10/110
    /// no-value semantics are part of the compatibility contract. A failure
    /// fails construction cleanly (the partially built value is dropped).
    unsafe fn configure_default_background(&mut self) -> Result<(), GhosttyError> {
        let rgb = theme_background_rgb();
        check_result(
            "ghostty_terminal_set(color_background)",
            ghostty_terminal_set(
                self.term,
                TERMINAL_OPT_COLOR_BACKGROUND,
                &rgb as *const GhosttyColorRgb as *const c_void,
            ),
        )
    }

    /// Register the write-PTY callback and its userdata.
    unsafe fn install_reply_callback(&mut self) -> Result<(), GhosttyError> {
        let sink = self.replies.as_mut() as *mut PtyReplySink as *const c_void;
        check_result(
            "ghostty_terminal_set(userdata)",
            ghostty_terminal_set(self.term, TERMINAL_OPT_USERDATA, sink),
        )?;
        let callback: GhosttyTerminalWritePtyFn = on_write_pty;
        check_result(
            "ghostty_terminal_set(write_pty)",
            ghostty_terminal_set(self.term, TERMINAL_OPT_WRITE_PTY, callback as *const c_void),
        )
    }

    /// Write VT bytes into the terminal.
    ///
    /// `ghostty_terminal_vt_write` returns nothing by contract: input is
    /// untrusted program output and the library logs malformed input instead
    /// of failing. Everything that can fail is checked at the call sites that
    /// actually report a result (construction, resize, render state).
    pub fn feed(&mut self, bytes: &[u8]) {
        // Reset the per-feed reply budget for this feed. Retained (previously
        // unconsumed) replies stay in the sink; their bytes are not counted
        // against this feed's budget, but an overflow still rejects the whole
        // pending batch.
        *self.replies.feed_bytes.borrow_mut() = 0;
        *self.replies.feed_callbacks.borrow_mut() = 0;
        *self.replies.overflowed.borrow_mut() = false;
        unsafe { ghostty_terminal_vt_write(self.term, bytes.as_ptr(), bytes.len()) }
        self.mouse_dirty = true;
        self.note_terminal_mutation();
    }

    /// Whether the most recent feed exceeded the per-feed reply budget.
    pub fn reply_overflowed(&self) -> bool {
        *self.replies.overflowed.borrow()
    }

    /// Take the responses produced since the last call, in program order.
    pub fn take_replies(&mut self) -> Vec<Vec<u8>> {
        let out = std::mem::take(&mut *self.replies.replies.borrow_mut());
        *self.replies.feed_bytes.borrow_mut() = 0;
        *self.replies.feed_callbacks.borrow_mut() = 0;
        *self.replies.overflowed.borrow_mut() = false;
        out
    }

    fn note_terminal_mutation(&mut self) {
        self.replies.search.terminal_epoch = self.replies.search.terminal_epoch.wrapping_add(1);
    }

    /// Create the single lazily-owned search handle on first use.
    ///
    /// The raw handle never escapes this module; every search operation is
    /// serialized through `&mut self` with terminal mutation, and `Drop`
    /// frees it before the terminal it borrows.
    fn ensure_search(&mut self) -> Result<GhosttySearchHandle, GhosttyError> {
        if self.replies.search.handle.is_none() {
            let search = Search::new(self.term)?;
            #[cfg(test)]
            if self.replies.search.fail_after_handle_new.replace(false) {
                // The local guard frees the newly-created handle exactly once.
                return Err(GhosttyError::Result {
                    op: "ghostty_search_new",
                    code: -2,
                });
            }
            self.replies.search.handle = Some(search);
            self.replies.search.feed_epoch = Some(self.replies.search.terminal_epoch);
            self.replies.search.snapshot_epoch = Some(self.replies.search.terminal_epoch);
        }
        self.replies
            .search
            .handle
            .as_ref()
            .map(Search::handle)
            .ok_or(GhosttyError::NullHandle {
                op: "ghostty_search_new",
            })
    }

    fn call_search_get(
        &mut self,
        handle: GhosttySearchHandle,
        data: i32,
        out: *mut c_void,
    ) -> GhosttyResult {
        #[cfg(test)]
        if self.replies.search.fail_get.replace(false) {
            return -2;
        }
        unsafe { ghostty_search_get(handle, data, out) }
    }

    fn call_search_set(
        &mut self,
        handle: GhosttySearchHandle,
        option: i32,
        value: *const c_void,
    ) -> GhosttyResult {
        #[cfg(test)]
        if self.replies.search.fail_set.replace(false) {
            return -2;
        }
        unsafe { ghostty_search_set(handle, option, value) }
    }

    fn call_search_feed(&mut self, handle: GhosttySearchHandle) -> GhosttyResult {
        #[cfg(test)]
        if self.replies.search.fail_feed.replace(false) {
            return -2;
        }
        #[cfg(test)]
        self.replies
            .search
            .feed_calls
            .set(self.replies.search.feed_calls.get() + 1);
        unsafe { ghostty_search_feed(handle) }
    }

    fn call_search_tick(
        &mut self,
        handle: GhosttySearchHandle,
        out_status: *mut i32,
    ) -> GhosttyResult {
        #[cfg(test)]
        if self.replies.search.fail_tick.replace(false) {
            return -2;
        }
        #[cfg(test)]
        self.replies
            .search
            .tick_calls
            .set(self.replies.search.tick_calls.get() + 1);
        unsafe { ghostty_search_tick(handle, out_status) }
    }

    fn call_search_select(&mut self, handle: GhosttySearchHandle, next: bool) -> GhosttyResult {
        #[cfg(test)]
        self.replies
            .search
            .select_calls
            .set(self.replies.search.select_calls.get() + 1);
        #[cfg(test)]
        if self.replies.search.fail_select.replace(false) {
            return -2;
        }
        unsafe {
            if next {
                ghostty_search_select_next(handle)
            } else {
                ghostty_search_select_prev(handle)
            }
        }
    }

    fn read_selected_index(
        &mut self,
        handle: GhosttySearchHandle,
    ) -> Result<Option<usize>, GhosttyError> {
        let mut raw_index: usize = 0;
        match self.call_search_get(
            handle,
            SEARCH_DATA_SELECTED_INDEX,
            &mut raw_index as *mut usize as *mut c_void,
        ) {
            RESULT_SUCCESS => Ok(Some(raw_index)),
            RESULT_NO_VALUE => Ok(None),
            code => Err(GhosttyError::Result {
                op: "ghostty_search_get(selected_index)",
                code,
            }),
        }
    }

    fn read_search_status(&mut self) -> Result<SearchStatus, GhosttyError> {
        let handle = self.ensure_search()?;
        let mut raw: i32 = -1;
        check_result(
            "ghostty_search_get(status)",
            self.call_search_get(
                handle,
                SEARCH_DATA_STATUS,
                &mut raw as *mut i32 as *mut c_void,
            ),
        )?;
        SearchStatus::from_raw(raw)
    }

    /// Read the authoritative search's scalar progress.
    ///
    /// Counts and status reflect the terminal as of the search's last feed;
    /// `stale` becomes true as soon as the terminal mutates afterwards so a
    /// caller can clear displayed results instead of presenting old data.
    pub(crate) fn search_progress(&mut self) -> Result<SearchProgress, GhosttyError> {
        let handle = self.ensure_search()?;
        let mut raw_status: i32 = -1;
        check_result(
            "ghostty_search_get(status)",
            self.call_search_get(
                handle,
                SEARCH_DATA_STATUS,
                &mut raw_status as *mut i32 as *mut c_void,
            ),
        )?;
        let status = SearchStatus::from_raw(raw_status)?;
        let mut total_matches: usize = 0;
        check_result(
            "ghostty_search_get(total_matches)",
            self.call_search_get(
                handle,
                SEARCH_DATA_TOTAL_MATCHES,
                &mut total_matches as *mut usize as *mut c_void,
            ),
        )?;
        let selected_index = self.read_selected_index(handle)?;
        Ok(SearchProgress {
            status,
            total_matches,
            selected_index,
            stale: self.replies.search.feed_epoch != Some(self.replies.search.terminal_epoch),
        })
    }

    /// Set (or, for an empty needle, clear) the search query.
    pub(crate) fn search_set_needle(&mut self, needle: &str) -> Result<(), GhosttyError> {
        if needle.len() > MAX_SEARCH_NEEDLE_BYTES {
            return Err(GhosttyError::InputLimitExceeded {
                op: "ghostty_search_set(needle)",
                provided: needle.len(),
                limit: MAX_SEARCH_NEEDLE_BYTES,
            });
        }
        let handle = self.ensure_search()?;
        let result = if needle.is_empty() {
            self.call_search_set(handle, SEARCH_OPT_NEEDLE, std::ptr::null())
        } else {
            let string = GhosttyString {
                ptr: needle.as_ptr(),
                len: needle.len(),
            };
            self.call_search_set(
                handle,
                SEARCH_OPT_NEEDLE,
                &string as *const GhosttyString as *const c_void,
            )
        };
        check_result("ghostty_search_set(needle)", result)?;
        if needle.is_empty() {
            self.replies.search.feed_epoch = Some(self.replies.search.terminal_epoch);
            self.replies.search.snapshot_epoch = Some(self.replies.search.terminal_epoch);
        } else {
            // Invalidate before the fallible status read. If it fails, a
            // successful setter may already have replaced the search state,
            // so the prior snapshot cannot be presented as fresh.
            let previous_feed_epoch = self.replies.search.feed_epoch;
            let previous_snapshot_epoch = self.replies.search.snapshot_epoch;
            self.replies.search.feed_epoch = None;
            self.replies.search.snapshot_epoch = None;

            // Re-setting an identical needle keeps existing results per the
            // pinned convention. Restore their prior freshness only when the
            // status read proves the setter preserved that state.
            let status = self.read_search_status()?;
            if status != SearchStatus::FeedRequired {
                self.replies.search.feed_epoch = previous_feed_epoch;
                self.replies.search.snapshot_epoch = previous_snapshot_epoch;
            }
        }
        Ok(())
    }

    /// One bounded Ghostty search feed step.
    pub(crate) fn search_feed(&mut self) -> Result<SearchStatus, GhosttyError> {
        let handle = self.ensure_search()?;
        check_result("ghostty_search_feed", self.call_search_feed(handle))?;
        self.replies.search.feed_epoch = Some(self.replies.search.terminal_epoch);
        self.replies.search.snapshot_epoch = Some(self.replies.search.terminal_epoch);
        self.read_search_status()
    }

    /// One bounded Ghostty search tick step (never reads the terminal).
    pub(crate) fn search_tick(&mut self) -> Result<SearchStatus, GhosttyError> {
        let handle = self.ensure_search()?;
        let mut raw_status: i32 = -1;
        check_result(
            "ghostty_search_tick",
            self.call_search_tick(handle, &mut raw_status),
        )?;
        SearchStatus::from_raw(raw_status)
    }

    /// Advance the search with a fixed per-turn budget of feed/tick calls.
    ///
    /// Never calls the blocking `ghostty_search_run`; stops when caught up or
    /// when the budget is spent, returning the authoritative progress so the
    /// caller can schedule a continuation. `budget` counts feed/tick FFI
    /// operations, not scalar status reads.
    pub(crate) fn search_step(&mut self, budget: usize) -> Result<SearchProgress, GhosttyError> {
        let mut used = 0usize;
        loop {
            let status = self.read_search_status()?;
            let needs_feed = self.replies.search.feed_epoch
                != Some(self.replies.search.terminal_epoch)
                || status == SearchStatus::FeedRequired;
            if used >= budget || (!needs_feed && status == SearchStatus::Complete) {
                break;
            }
            if needs_feed {
                self.search_feed()?;
            } else if status == SearchStatus::Running {
                self.search_tick()?;
            } else {
                break;
            }
            used += 1;
        }
        self.search_progress()
    }

    fn search_select(&mut self, next: bool) -> Result<Option<usize>, GhosttyError> {
        let handle = self.ensure_search()?;
        let op = if next {
            "ghostty_search_select_next"
        } else {
            "ghostty_search_select_prev"
        };
        match self.call_search_select(handle, next) {
            RESULT_SUCCESS => {
                // Navigation may scroll the authoritative viewport. Record
                // that mutation and feed once more so the API's page-scoped
                // viewport match cache is recomputed for the new viewport.
                self.note_terminal_mutation();
                self.search_feed()?;
                self.read_selected_index(handle)
            }
            RESULT_NO_VALUE => {
                self.replies.search.feed_epoch = Some(self.replies.search.terminal_epoch);
                self.replies.search.snapshot_epoch = Some(self.replies.search.terminal_epoch);
                Ok(None)
            }
            code => Err(GhosttyError::Result { op, code }),
        }
    }

    /// Select the next (older) match, wrapping from oldest to newest.
    pub(crate) fn search_select_next(&mut self) -> Result<Option<usize>, GhosttyError> {
        self.search_select(true)
    }

    /// Select the previous (newer) match, wrapping from newest to oldest.
    pub(crate) fn search_select_prev(&mut self) -> Result<Option<usize>, GhosttyError> {
        self.search_select(false)
    }

    fn search_selected_match_raw(
        &mut self,
        handle: GhosttySearchHandle,
    ) -> Result<Option<GhosttySelection>, GhosttyError> {
        let mut selection = GhosttySelection::zeroed();
        match self.call_search_get(
            handle,
            SEARCH_DATA_SELECTED_MATCH,
            &mut selection as *mut GhosttySelection as *mut c_void,
        ) {
            RESULT_SUCCESS => Ok(Some(selection)),
            RESULT_NO_VALUE => Ok(None),
            code => Err(GhosttyError::Result {
                op: "ghostty_search_get(selected_match)",
                code,
            }),
        }
    }

    fn search_viewport_matches_raw(
        &mut self,
        handle: GhosttySearchHandle,
        max_entries: usize,
    ) -> Result<Vec<GhosttySelection>, GhosttyError> {
        let mut query = GhosttySelectionBuffer {
            ptr: std::ptr::null_mut(),
            cap: 0,
            len: 0,
        };
        let preflight = self.call_search_get(
            handle,
            SEARCH_DATA_VIEWPORT_MATCHES,
            &mut query as *mut GhosttySelectionBuffer as *mut c_void,
        );
        match preflight {
            RESULT_SUCCESS => {
                if query.len != 0 {
                    return Err(GhosttyError::Result {
                        op: "ghostty_search_get(viewport_matches)",
                        code: RESULT_OUT_OF_SPACE,
                    });
                }
                return Ok(Vec::new());
            }
            RESULT_OUT_OF_SPACE => {}
            code => {
                return Err(GhosttyError::Result {
                    op: "ghostty_search_get(viewport_matches)",
                    code,
                })
            }
        }
        let mut needed = query.len;
        if needed == 0 {
            return Ok(Vec::new());
        }
        let mut attempts = 0usize;
        loop {
            attempts += 1;
            let _bytes =
                search_buffer_bytes(needed, max_entries, "ghostty_search_get(viewport_matches)")?;
            let mut buffer: Vec<GhosttySelection> = Vec::new();
            buffer
                .try_reserve_exact(needed)
                .map_err(|_| GhosttyError::Result {
                    op: "ghostty_search_get(viewport_matches)",
                    code: -1,
                })?;
            buffer.resize(needed, GhosttySelection::zeroed());
            let mut fill = GhosttySelectionBuffer {
                ptr: buffer.as_mut_ptr(),
                cap: buffer.len(),
                len: 0,
            };
            #[cfg(test)]
            self.replies
                .search
                .buffer_fill_calls
                .set(self.replies.search.buffer_fill_calls.get() + 1);
            let real = self.call_search_get(
                handle,
                SEARCH_DATA_VIEWPORT_MATCHES,
                &mut fill as *mut GhosttySelectionBuffer as *mut c_void,
            );
            #[cfg(test)]
            let result =
                if real == RESULT_SUCCESS && self.replies.search.out_of_space_failures.get() > 0 {
                    self.replies
                        .search
                        .out_of_space_failures
                        .set(self.replies.search.out_of_space_failures.get() - 1);
                    fill.len = needed.saturating_add(1);
                    RESULT_OUT_OF_SPACE
                } else {
                    real
                };
            #[cfg(not(test))]
            let result = real;
            match result {
                RESULT_SUCCESS => {
                    if fill.len > buffer.len() {
                        return Err(GhosttyError::Result {
                            op: "ghostty_search_get(viewport_matches)",
                            code: -1,
                        });
                    }
                    buffer.truncate(fill.len);
                    return Ok(buffer);
                }
                RESULT_OUT_OF_SPACE => {
                    if fill.len == 0 || attempts >= MAX_SEARCH_BUFFER_ATTEMPTS {
                        return Err(GhosttyError::Result {
                            op: "ghostty_search_get(viewport_matches)",
                            code: RESULT_OUT_OF_SPACE,
                        });
                    }
                    needed = fill.len;
                }
                code => {
                    return Err(GhosttyError::Result {
                        op: "ghostty_search_get(viewport_matches)",
                        code,
                    })
                }
            }
        }
    }

    fn grid_ref_screen_coordinate(
        &self,
        grid_ref: &GhosttyGridRef,
    ) -> Result<GhosttyPointCoordinate, GhosttyError> {
        let mut coordinate = GhosttyPointCoordinate { x: 0, y: 0 };
        let result = unsafe {
            ghostty_terminal_point_from_grid_ref(
                self.term,
                grid_ref,
                GHOSTTY_POINT_TAG_SCREEN,
                &mut coordinate,
            )
        };
        check_result("ghostty_terminal_point_from_grid_ref", result)?;
        Ok(coordinate)
    }

    fn viewport_top_screen_row(&self) -> Result<u32, GhosttyError> {
        let point = GhosttyPoint {
            tag: GHOSTTY_POINT_TAG_VIEWPORT,
            value: GhosttyPointValue {
                coordinate: GhosttyPointCoordinate { x: 0, y: 0 },
            },
        };
        let mut grid_ref = GhosttyGridRef::zeroed();
        let result = unsafe { ghostty_terminal_grid_ref(self.term, point, &mut grid_ref) };
        check_result("ghostty_terminal_grid_ref(viewport_origin)", result)?;
        Ok(self.grid_ref_screen_coordinate(&grid_ref)?.y)
    }

    fn selection_to_spans(
        &self,
        selection: &GhosttySelection,
        cols: u16,
        rows: u16,
        viewport_top: u32,
    ) -> Result<SearchMatchSpans, GhosttyError> {
        let mut start = self.grid_ref_screen_coordinate(&selection.start)?;
        let mut end = self.grid_ref_screen_coordinate(&selection.end)?;
        if (start.y, start.x) > (end.y, end.x) {
            std::mem::swap(&mut start, &mut end);
        }
        let mut spans = Vec::new();
        let viewport_end = viewport_top
            .checked_add(rows as u32)
            .ok_or(GhosttyError::Result {
                op: "ghostty_search_viewport_span",
                code: -2,
            })?;
        let viewport_last = viewport_end - 1;
        let first_row = start.y.max(viewport_top);
        let last_row = end.y.min(viewport_last);
        if first_row > last_row {
            return Ok(SearchMatchSpans { spans });
        }
        let count = (last_row - first_row + 1) as usize;
        spans.try_reserve(count).map_err(|_| GhosttyError::Result {
            op: "ghostty_search_viewport_span",
            code: -1,
        })?;
        let max_col = cols - 1;
        for row in first_row..=last_row {
            let start_col = if selection.rectangle || row == start.y {
                start.x
            } else {
                0
            };
            let end_col = if selection.rectangle || row == end.y {
                end.x
            } else {
                max_col
            };
            let start_col = start_col.min(max_col);
            let end_col = end_col.min(max_col);
            if start_col <= end_col {
                spans.push(SearchSpan {
                    row: (row - viewport_top) as u16,
                    start_col,
                    end_col,
                });
            }
        }
        Ok(SearchMatchSpans { spans })
    }

    /// Convert the cached viewport match list into owned, clipped viewport
    /// row spans. Stale snapshots are refused before touching library-owned
    /// untracked selections.
    pub(crate) fn search_viewport_spans(
        &mut self,
        cols: u16,
        rows: u16,
    ) -> Result<SearchSnapshot<Vec<SearchMatchSpans>>, GhosttyError> {
        self.search_viewport_spans_bounded(cols, rows, MAX_SEARCH_VIEWPORT_MATCHES)
    }

    fn search_viewport_spans_bounded(
        &mut self,
        cols: u16,
        rows: u16,
        max_matches: usize,
    ) -> Result<SearchSnapshot<Vec<SearchMatchSpans>>, GhosttyError> {
        if cols == 0 || rows == 0 {
            return Err(GhosttyError::InvalidDimensions { cols, rows });
        }
        let handle = self.ensure_search()?;
        if self.replies.search.snapshot_epoch != Some(self.replies.search.terminal_epoch) {
            return Ok(SearchSnapshot::Stale);
        }
        let raw = self.search_viewport_matches_raw(handle, max_matches)?;
        if raw.is_empty() {
            return Ok(SearchSnapshot::Fresh(Vec::new()));
        }
        let viewport_top = self.viewport_top_screen_row()?;
        let mut matches: Vec<SearchMatchSpans> = Vec::new();
        matches
            .try_reserve(raw.len())
            .map_err(|_| GhosttyError::Result {
                op: "ghostty_search_viewport_spans",
                code: -1,
            })?;
        let mut total_spans = 0usize;
        for selection in &raw {
            let match_spans = self.selection_to_spans(selection, cols, rows, viewport_top)?;
            if match_spans.spans.is_empty() {
                continue;
            }
            let next_total = total_spans.checked_add(match_spans.spans.len()).ok_or(
                GhosttyError::OutputLimitExceeded {
                    op: "ghostty_search_highlight_spans",
                    needed: usize::MAX,
                },
            )?;
            if next_total > MAX_SEARCH_HIGHLIGHT_SPANS {
                let needed = next_total.saturating_mul(std::mem::size_of::<SearchSpan>());
                return Err(GhosttyError::OutputLimitExceeded {
                    op: "ghostty_search_highlight_spans",
                    needed,
                });
            }
            total_spans = next_total;
            matches.push(match_spans);
        }
        Ok(SearchSnapshot::Fresh(matches))
    }

    /// Convert the selected search match into owned, clipped viewport spans.
    /// Returns `Fresh(None)` when nothing is selected and `Stale` after a
    /// terminal mutation until a fresh feed/selection.
    pub(crate) fn search_selected_span(
        &mut self,
        cols: u16,
        rows: u16,
    ) -> Result<SearchSnapshot<Option<SearchMatchSpans>>, GhosttyError> {
        if cols == 0 || rows == 0 {
            return Err(GhosttyError::InvalidDimensions { cols, rows });
        }
        let handle = self.ensure_search()?;
        if self.replies.search.snapshot_epoch != Some(self.replies.search.terminal_epoch) {
            return Ok(SearchSnapshot::Stale);
        }
        let Some(selection) = self.search_selected_match_raw(handle)? else {
            return Ok(SearchSnapshot::Fresh(None));
        };
        let viewport_top = self.viewport_top_screen_row()?;
        let spans = self.selection_to_spans(&selection, cols, rows, viewport_top)?;
        Ok(SearchSnapshot::Fresh(Some(spans)))
    }

    /// Test seam: fail after `ghostty_search_new` returned a live handle.
    #[cfg(test)]
    pub(crate) fn fail_next_search_after_handle_new(&self) {
        self.replies.search.fail_after_handle_new.set(true);
    }

    /// Test seam: fail the next needle set.
    #[cfg(test)]
    pub(crate) fn fail_next_search_set(&self) {
        self.replies.search.fail_set.set(true);
    }

    /// Test seam: fail the next search feed.
    #[cfg(test)]
    pub(crate) fn fail_next_search_feed(&self) {
        self.replies.search.fail_feed.set(true);
    }

    /// Test seam: fail the next search tick.
    #[cfg(test)]
    pub(crate) fn fail_next_search_tick(&self) {
        self.replies.search.fail_tick.set(true);
    }

    /// Test seam: fail the next search scalar/data read.
    #[cfg(test)]
    pub(crate) fn fail_next_search_get(&self) {
        self.replies.search.fail_get.set(true);
    }

    /// Test seam: fail the next search selection navigation.
    #[cfg(test)]
    pub(crate) fn fail_next_search_select(&self) {
        self.replies.search.fail_select.set(true);
    }

    /// Test seam: `(feed_calls, tick_calls)` made through the adapter.
    #[cfg(test)]
    pub(crate) fn search_ffi_call_counts(&self) -> (usize, usize) {
        (
            self.replies.search.feed_calls.get(),
            self.replies.search.tick_calls.get(),
        )
    }

    /// Test seam: number of select-next/prev FFI attempts made.
    #[cfg(test)]
    pub(crate) fn search_select_calls(&self) -> usize {
        self.replies.search.select_calls.get()
    }

    /// Test seam: force the next `times` viewport-buffer fills to report
    /// `GHOSTTY_OUT_OF_SPACE` with a slightly larger requirement.
    #[cfg(test)]
    pub(crate) fn fail_search_buffer_out_of_space(&self, times: usize) {
        self.replies.search.out_of_space_failures.set(times);
    }

    /// Test seam: number of viewport-buffer fill calls attempted.
    #[cfg(test)]
    pub(crate) fn search_buffer_fill_calls(&self) -> usize {
        self.replies.search.buffer_fill_calls.get()
    }

    /// Scroll the authoritative Ghostty viewport by a signed row delta.
    ///
    /// Positive deltas move down toward live output; negative deltas move up
    /// into scrollback. The pinned library clamps at both ends and leaves the
    /// viewport untouched on failure; every FFI result code is checked here.
    pub fn scroll_viewport(&mut self, delta: isize) -> Result<(), GhosttyError> {
        #[cfg(test)]
        if self.fail_scroll_viewport.replace(false) {
            return Err(GhosttyError::Result {
                op: "ghostty_terminal_scroll_viewport",
                code: -2,
            });
        }
        let behavior = GhosttyTerminalScrollViewport {
            tag: GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA,
            value: GhosttyTerminalScrollViewportValue { delta },
        };
        let result = unsafe {
            check_result(
                "ghostty_terminal_scroll_viewport",
                ghostty_terminal_scroll_viewport(self.term, behavior),
            )
        };
        if result.is_ok() {
            self.note_terminal_mutation();
        }
        result
    }

    /// Query an authoritative terminal mode.
    pub fn mode_enabled(&self, mode_value: u16, ansi: bool) -> Result<bool, GhosttyError> {
        #[cfg(test)]
        if self.fail_mode_query.replace(false) {
            return Err(GhosttyError::Result {
                op: "ghostty_terminal_get(mode)",
                code: -2,
            });
        }
        let mode = if ansi {
            mode_value | (1 << 15)
        } else {
            mode_value
        };
        let mut cfg = GhosttyTerminalModeConfig { mode, value: false };
        unsafe {
            check_result(
                "ghostty_terminal_get(mode)",
                ghostty_terminal_get(
                    self.term,
                    TERMINAL_DATA_MODE,
                    &mut cfg as *mut _ as *mut c_void,
                ),
            )?;
        }
        Ok(cfg.value)
    }

    /// Query mode 2004, propagating any FFI/query error.
    pub fn try_bracketed_paste_mode(&self) -> Result<bool, GhosttyError> {
        self.mode_enabled(GHOSTTY_MODE_BRACKETED_PASTE, false)
    }

    /// Non-fallible convenience query: an error is treated as "mode off"
    /// (fail closed for multiline paste).
    pub fn bracketed_paste_mode(&self) -> bool {
        self.try_bracketed_paste_mode().unwrap_or(false)
    }

    /// Query the authoritative active screen from Ghostty.
    pub fn active_screen_alternate(&self) -> Result<bool, GhosttyError> {
        #[cfg(test)]
        if self.fail_active_screen_query.replace(false) {
            return Err(GhosttyError::Result {
                op: "ghostty_terminal_get(active_screen)",
                code: -2,
            });
        }
        let mut screen: i32 = -1;
        unsafe {
            check_result(
                "ghostty_terminal_get(active_screen)",
                ghostty_terminal_get(
                    self.term,
                    TERMINAL_DATA_ACTIVE_SCREEN,
                    &mut screen as *mut i32 as *mut c_void,
                ),
            )?;
        }
        match screen {
            GHOSTTY_TERMINAL_SCREEN_PRIMARY => Ok(false),
            GHOSTTY_TERMINAL_SCREEN_ALTERNATE => Ok(true),
            _ => Err(GhosttyError::Result {
                op: "ghostty_terminal_get(active_screen)",
                code: -1,
            }),
        }
    }

    /// Query whether Ghostty has any mouse tracking mode enabled.
    pub fn mouse_tracking_active(&self) -> Result<bool, GhosttyError> {
        #[cfg(test)]
        if self.fail_mouse_tracking_query.replace(false) {
            return Err(GhosttyError::Result {
                op: "ghostty_terminal_get(mouse_tracking)",
                code: -2,
            });
        }
        let mut tracking = false;
        unsafe {
            check_result(
                "ghostty_terminal_get(mouse_tracking)",
                ghostty_terminal_get(
                    self.term,
                    TERMINAL_DATA_MOUSE_TRACKING,
                    &mut tracking as *mut bool as *mut c_void,
                ),
            )?;
        }
        Ok(tracking)
    }

    /// Sync the mouse encoder options from authoritative terminal state and
    /// the renderer's actual viewport geometry.
    fn sync_mouse_encoder(&mut self, size: &GhosttyMouseEncoderSize) -> Result<(), GhosttyError> {
        #[cfg(test)]
        if self.fail_mouse_sync.replace(false) {
            return Err(GhosttyError::Result {
                op: "ghostty_mouse_encoder_set_from_terminal",
                code: -2,
            });
        }
        unsafe {
            if self.mouse_dirty {
                check_result(
                    "ghostty_mouse_encoder_set_from_terminal",
                    ghostty_mouse_encoder_set_from_terminal(self.mouse_encoder, self.term),
                )?;
                self.mouse_dirty = false;
            }
            if self.mouse_size.as_ref() != Some(size) {
                check_result(
                    "ghostty_mouse_encoder_set(size)",
                    ghostty_mouse_encoder_set(
                        self.mouse_encoder,
                        MOUSE_ENCODER_OPT_SIZE,
                        size as *const GhosttyMouseEncoderSize as *const c_void,
                    ),
                )?;
                self.mouse_size = Some(*size);
            }
        }
        Ok(())
    }

    /// Encode one mouse event through Ghostty's authoritative event+encoder
    /// APIs. Positions outside the terminal viewport are passed to the pinned
    /// encoder with signed local coordinates: the window forwards a captured
    /// release here only after the authoritative tracking query succeeds and
    /// tracking remains active, while protocol bytes are emitted only when the
    /// active mode/format permits them (outside position alone does not suppress
    /// a mode-eligible release). On a tracking-query error or disabled tracking
    /// the captured button is cleared without protocol output. Out-of-viewport
    /// motion is reported only in motion-capable modes while a button is held.
    /// Non-finite coordinates, disabled tracking, unsupported buttons and FFI
    /// errors yield no fallback bytes (or an error the caller fails closed on);
    /// no legacy translator participates.
    pub fn encode_mouse(&mut self, input: MouseInput) -> Result<Option<Vec<u8>>, GhosttyError> {
        let MouseInput {
            action,
            button,
            mods,
            x,
            y,
            geometry,
            any_button_pressed,
        } = input;
        let size = geometry.encoder_size()?;
        let Some((local_x, local_y)) = geometry.local_position(x, y) else {
            return Ok(None);
        };
        unsafe {
            let ev = MouseEvent::new()?;
            #[cfg(test)]
            if self.fail_mouse_after_new.replace(false) {
                return Err(GhosttyError::Result {
                    op: "ghostty_mouse_event_set_action",
                    code: -2,
                });
            }
            let handle = ev.handle();
            check_result(
                "ghostty_mouse_event_set_action",
                ghostty_mouse_event_set_action(handle, action.native()),
            )?;
            match button {
                Some(button) => check_result(
                    "ghostty_mouse_event_set_button",
                    ghostty_mouse_event_set_button(handle, button.native()),
                )?,
                None => check_result(
                    "ghostty_mouse_event_clear_button",
                    ghostty_mouse_event_clear_button(handle),
                )?,
            }
            let gmods = map_mouse_mods(&mods);
            check_result(
                "ghostty_mouse_event_set_mods",
                ghostty_mouse_event_set_mods(handle, gmods),
            )?;
            check_result(
                "ghostty_mouse_event_set_position",
                ghostty_mouse_event_set_position(
                    handle,
                    GhosttyMousePosition {
                        x: local_x as f32,
                        y: local_y as f32,
                    },
                ),
            )?;
            self.sync_mouse_encoder(&size)?;
            check_result(
                "ghostty_mouse_encoder_set(any_button_pressed)",
                ghostty_mouse_encoder_set(
                    self.mouse_encoder,
                    MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED,
                    &any_button_pressed as *const bool as *const c_void,
                ),
            )?;
            #[cfg(test)]
            if self.fail_mouse_encode.replace(false) {
                return Err(GhosttyError::Result {
                    op: "ghostty_mouse_encoder_encode",
                    code: -2,
                });
            }
            let mut needed = 0usize;
            let r = ghostty_mouse_encoder_encode(
                self.mouse_encoder,
                handle,
                std::ptr::null_mut(),
                0,
                &mut needed,
            );
            if r == RESULT_SUCCESS {
                return Ok(None);
            }
            if r != RESULT_OUT_OF_SPACE {
                return Err(GhosttyError::Result {
                    op: "ghostty_mouse_encoder_encode",
                    code: r,
                });
            }
            if needed == 0 {
                return Ok(None);
            }
            if needed > MAX_MOUSE_REPORT_BYTES {
                return Err(GhosttyError::OutputLimitExceeded {
                    op: "ghostty_mouse_encoder_encode",
                    needed,
                });
            }
            let mut buf = vec![0u8; needed];
            let mut written = 0usize;
            let r = ghostty_mouse_encoder_encode(
                self.mouse_encoder,
                handle,
                buf.as_mut_ptr(),
                buf.len(),
                &mut written,
            );
            if r != RESULT_SUCCESS {
                return Err(GhosttyError::Result {
                    op: "ghostty_mouse_encoder_encode",
                    code: r,
                });
            }
            if written > buf.len() {
                return Err(GhosttyError::Result {
                    op: "ghostty_mouse_encoder_encode",
                    code: -1,
                });
            }
            if written == 0 {
                return Ok(None);
            }
            Ok(Some(buf[..written].to_vec()))
        }
    }

    /// Encode a winit key event using Ghostty's authoritative keyboard
    /// encoding. Physical key identity and winit's UTF-8 text are the only
    /// inputs to the encoder; the event handles and every setter/sync result
    /// are checked and the event is freed exactly once by RAII.
    pub fn encode_key(
        &mut self,
        physical: &winit::keyboard::PhysicalKey,
        text: Option<&str>,
        pressed: bool,
        repeat: bool,
        mods: &winit::keyboard::ModifiersState,
    ) -> Result<KeyEncodeOutcome, GhosttyError> {
        unsafe {
            const RESULT_OUT_OF_SPACE: i32 = -3;
            let ev = KeyEvent::new()?;
            #[cfg(test)]
            if self.fail_key_after_new.replace(false) {
                return Err(GhosttyError::Result {
                    op: "ghostty_key_event_set_key",
                    code: -2,
                });
            }
            let handle = ev.handle();
            let action = if !pressed {
                GHOSTTY_KEY_ACTION_RELEASE
            } else if repeat {
                GHOSTTY_KEY_ACTION_REPEAT
            } else {
                GHOSTTY_KEY_ACTION_PRESS
            };
            check_result(
                "ghostty_key_event_set_action",
                ghostty_key_event_set_action(handle, action),
            )?;
            let key_code = map_physical_key(physical);
            check_result(
                "ghostty_key_event_set_key",
                ghostty_key_event_set_key(handle, key_code),
            )?;
            let mut gmods: u16 = 0;
            if mods.contains(winit::keyboard::ModifiersState::SHIFT) {
                gmods |= GHOSTTY_MODS_SHIFT;
            }
            if mods.contains(winit::keyboard::ModifiersState::CONTROL) {
                gmods |= GHOSTTY_MODS_CTRL;
            }
            if mods.contains(winit::keyboard::ModifiersState::ALT) {
                gmods |= GHOSTTY_MODS_ALT;
            }
            if mods.contains(winit::keyboard::ModifiersState::SUPER) {
                gmods |= GHOSTTY_MODS_SUPER;
            }
            check_result(
                "ghostty_key_event_set_mods",
                ghostty_key_event_set_mods(handle, gmods),
            )?;
            // The pinned header requires omitting C0/DEL text; valid Unicode
            // stays borrowed from the winit event for the whole encode call.
            if let Some(t) = valid_key_text(text) {
                let s = GhosttyString {
                    ptr: t.as_ptr(),
                    len: t.len(),
                };
                check_result(
                    "ghostty_key_event_set_utf8",
                    ghostty_key_event_set_utf8(handle, s),
                )?;
            }
            check_result(
                "ghostty_key_encoder_set_from_terminal",
                ghostty_key_encoder_set_from_terminal(self.key_encoder, self.term),
            )?;
            let mut needed = 0usize;
            let r = ghostty_key_encoder_encode(
                self.key_encoder,
                handle,
                std::ptr::null_mut(),
                0,
                &mut needed,
            );
            if r == RESULT_SUCCESS {
                return Ok(KeyEncodeOutcome::NoOutput);
            }
            if r != RESULT_OUT_OF_SPACE {
                return Err(GhosttyError::Result {
                    op: "ghostty_key_encoder_encode",
                    code: r,
                });
            }
            if needed == 0 {
                return Ok(KeyEncodeOutcome::NoOutput);
            }
            let mut buf = vec![0u8; needed];
            let mut written = 0usize;
            let r = ghostty_key_encoder_encode(
                self.key_encoder,
                handle,
                buf.as_mut_ptr(),
                buf.len(),
                &mut written,
            );
            if r != RESULT_SUCCESS {
                return Err(GhosttyError::Result {
                    op: "ghostty_key_encoder_encode",
                    code: r,
                });
            }
            if written > buf.len() {
                return Err(GhosttyError::Result {
                    op: "ghostty_key_encoder_encode",
                    code: -1,
                });
            }
            if written == 0 {
                return Ok(KeyEncodeOutcome::NoOutput);
            }
            Ok(KeyEncodeOutcome::Encoded(buf[..written].to_vec()))
        }
    }

    /// Test seam: fail the next mode query.
    #[cfg(test)]
    pub(crate) fn fail_next_mode_query(&self) {
        self.fail_mode_query.set(true);
    }

    /// Test seam: fail the next key encode after the event handle exists.
    #[cfg(test)]
    pub(crate) fn fail_next_key_after_new(&self) {
        self.fail_key_after_new.set(true);
    }

    /// Test seam: fail the next paste encode call.
    #[cfg(test)]
    pub(crate) fn fail_next_paste_encode(&self) {
        self.fail_paste_encode.set(true);
    }

    /// Test seam: fail the next mouse encode after its event exists.
    #[cfg(test)]
    pub(crate) fn fail_next_mouse_after_new(&self) {
        self.fail_mouse_after_new.set(true);
    }

    /// Test seam: fail the next mouse encoder sync.
    #[cfg(test)]
    pub(crate) fn fail_next_mouse_sync(&self) {
        self.fail_mouse_sync.set(true);
    }

    /// Test seam: fail the next mouse encode call.
    #[cfg(test)]
    pub(crate) fn fail_next_mouse_encode(&self) {
        self.fail_mouse_encode.set(true);
    }

    /// Test seam: fail the next mouse tracking query.
    #[cfg(test)]
    pub(crate) fn fail_next_mouse_tracking_query(&self) {
        self.fail_mouse_tracking_query.set(true);
    }

    /// Test seam: fail the next active-screen query.
    #[cfg(test)]
    pub(crate) fn fail_next_active_screen_query(&self) {
        self.fail_active_screen_query.set(true);
    }

    /// Test seam: fail the next viewport scroll.
    #[cfg(test)]
    pub(crate) fn fail_next_scroll_viewport(&self) {
        self.fail_scroll_viewport.set(true);
    }

    /// Test seam: fail the next active-selection query.
    #[cfg(test)]
    pub(crate) fn fail_next_selection_get(&self) {
        self.fail_selection_get.set(true);
    }

    /// Test seam: fail the next formatter format-buffer call.
    #[cfg(test)]
    pub(crate) fn fail_next_formatter_format(&self) {
        self.fail_formatter_format.set(true);
    }

    /// Test seam: fail the next terminal-background color read.
    #[cfg(test)]
    pub(crate) fn fail_next_terminal_background(&self) {
        self.fail_terminal_background.set(true);
    }

    /// Test seam: fail the next terminal-foreground color read.
    #[cfg(test)]
    pub(crate) fn fail_next_terminal_foreground(&self) {
        self.fail_terminal_foreground.set(true);
    }

    /// Test seam: fail the next resolved row-cell foreground getter.
    #[cfg(test)]
    pub(crate) fn fail_next_row_cell_fg_color(&self) {
        self.fail_row_cell_fg_color.set(true);
    }

    /// Test seam: fail the next resolved row-cell background getter.
    #[cfg(test)]
    pub(crate) fn fail_next_row_cell_bg_color(&self) {
        self.fail_row_cell_bg_color.set(true);
    }

    #[cfg(test)]
    pub(crate) fn fail_next_rich_grapheme_out_of_space(&self) {
        self.fail_row_cell_graphemes_out_of_space.set(true);
    }

    /// Test seam: how many formatter format-buffer FFI calls were made.
    #[cfg(test)]
    pub(crate) fn formatter_format_calls(&self) -> usize {
        self.formatter_format_calls.get()
    }

    /// Authoritative paste encoding/sanitization via libghostty-vt.
    pub fn paste_encode(&self, text: &str, bracketed: bool) -> Result<Vec<u8>, GhosttyError> {
        #[cfg(test)]
        if self.fail_paste_encode.replace(false) {
            return Err(GhosttyError::Result {
                op: "ghostty_paste_encode",
                code: -2,
            });
        }
        unsafe {
            const RESULT_OUT_OF_SPACE: i32 = -3;
            let mut data = text.as_bytes().to_vec();
            // First size query.
            let mut needed = 0usize;
            let r = ghostty_paste_encode(
                data.as_mut_ptr(),
                data.len(),
                bracketed,
                std::ptr::null_mut(),
                0,
                &mut needed,
            );
            if r != RESULT_SUCCESS && r != RESULT_OUT_OF_SPACE {
                return Err(GhosttyError::Result {
                    op: "ghostty_paste_encode",
                    code: r,
                });
            }
            if needed == 0 {
                return Ok(Vec::new());
            }
            // Re-encode with buffer; data may have been modified, but function
            // is idempotent per docs.
            let mut buf = vec![0u8; needed];
            let mut written = 0usize;
            let r = ghostty_paste_encode(
                data.as_mut_ptr(),
                data.len(),
                bracketed,
                buf.as_mut_ptr(),
                buf.len(),
                &mut written,
            );
            if r != RESULT_SUCCESS {
                return Err(GhosttyError::Result {
                    op: "ghostty_paste_encode",
                    code: r,
                });
            }
            if written > buf.len() {
                return Err(GhosttyError::Result {
                    op: "ghostty_paste_encode",
                    code: -1,
                });
            }
            Ok(buf[..written].to_vec())
        }
    }

    /// Select the active screen's terminal-owned range using the pinned
    /// selection gesture. Coordinates are viewport-local pixels derived from
    /// the same renderer geometry as mouse routing. Returns `true` only when a
    /// gesture actually started; an invalid/outside position clears any stale
    /// terminal selection and returns `false`.
    pub(crate) fn begin_selection(
        &mut self,
        x: f64,
        y: f64,
        geometry: MouseGeometry,
    ) -> Result<bool, GhosttyError> {
        let Some((local_x, local_y)) = geometry.local_point(x, y) else {
            self.clear_selection()?;
            return Ok(false);
        };
        let Some(grid_ref) = self.viewport_grid_ref(local_x, local_y, geometry)? else {
            self.clear_selection()?;
            return Ok(false);
        };
        let position = GhosttySurfacePosition {
            x: local_x,
            y: local_y,
        };
        self.set_selection_event_value(
            self.selection_press_event,
            SELECTION_EVENT_OPT_REF,
            Some(&grid_ref),
        )?;
        self.set_selection_event_value(
            self.selection_press_event,
            SELECTION_EVENT_OPT_POSITION,
            Some(&position),
        )?;
        let selection = self.apply_selection_gesture_event(
            self.selection_press_event,
            "ghostty_selection_gesture_event(press)",
            true,
        )?;
        self.install_selection(selection.as_ref())?;
        Ok(true)
    }

    /// Extend the active Ghostty-owned selection gesture to a new pointer
    /// position. Out-of-viewport positions do not create stale grid refs.
    pub(crate) fn update_selection(
        &mut self,
        x: f64,
        y: f64,
        geometry: MouseGeometry,
    ) -> Result<(), GhosttyError> {
        let Some((local_x, local_y)) = geometry.local_position(x, y) else {
            return Ok(());
        };
        let Some(grid_ref) = self.viewport_grid_ref(local_x, local_y, geometry)? else {
            return Ok(());
        };
        let gesture_geometry = selection_gesture_geometry(geometry)?;
        let position = GhosttySurfacePosition {
            x: local_x,
            y: local_y,
        };
        self.set_selection_event_value(
            self.selection_drag_event,
            SELECTION_EVENT_OPT_REF,
            Some(&grid_ref),
        )?;
        self.set_selection_event_value(
            self.selection_drag_event,
            SELECTION_EVENT_OPT_POSITION,
            Some(&position),
        )?;
        self.set_selection_event_value(
            self.selection_drag_event,
            SELECTION_EVENT_OPT_GEOMETRY,
            Some(&gesture_geometry),
        )?;
        let selection = self.apply_selection_gesture_event(
            self.selection_drag_event,
            "ghostty_selection_gesture_event(drag)",
            true,
        )?;
        if let Some(selection) = selection.as_ref() {
            self.install_selection(Some(selection))?;
        }
        Ok(())
    }

    /// Finish the active Ghostty selection gesture. The release endpoint is
    /// optional, matching the pinned event option contract.
    pub(crate) fn end_selection(
        &mut self,
        position: Option<(f64, f64)>,
        geometry: Option<MouseGeometry>,
    ) -> Result<(), GhosttyError> {
        let release_ref = match (position, geometry) {
            (Some((x, y)), Some(geometry)) => match geometry.local_point(x, y) {
                Some((local_x, local_y)) => self.viewport_grid_ref(local_x, local_y, geometry)?,
                None => None,
            },
            _ => None,
        };
        self.set_selection_event_value(
            self.selection_release_event,
            SELECTION_EVENT_OPT_REF,
            release_ref.as_ref(),
        )?;
        let _ = self.apply_selection_gesture_event(
            self.selection_release_event,
            "ghostty_selection_gesture_event(release)",
            false,
        )?;
        Ok(())
    }

    /// Select all selectable content on the active Ghostty screen, including
    /// its scrollback according to the pinned terminal API.
    pub(crate) fn select_all(&mut self) -> Result<(), GhosttyError> {
        let mut selection = GhosttySelection::zeroed();
        let result = unsafe { ghostty_terminal_select_all(self.term, &mut selection) };
        match result {
            RESULT_SUCCESS => {
                if !self.selection_gesture.is_null() {
                    unsafe {
                        ghostty_selection_gesture_reset(self.selection_gesture, self.term);
                    }
                }
                self.install_selection(Some(&selection))
            }
            RESULT_NO_VALUE => {
                if !self.selection_gesture.is_null() {
                    unsafe {
                        ghostty_selection_gesture_reset(self.selection_gesture, self.term);
                    }
                }
                self.install_selection(None)
            }
            code => Err(GhosttyError::Result {
                op: "ghostty_terminal_select_all",
                code,
            }),
        }
    }

    /// Clear the terminal-owned selection and abandon any active gesture.
    pub(crate) fn clear_selection(&mut self) -> Result<(), GhosttyError> {
        if !self.selection_gesture.is_null() {
            unsafe {
                ghostty_selection_gesture_reset(self.selection_gesture, self.term);
            }
        }
        self.install_selection(None)
    }

    /// Format only the active terminal-owned selection as clipboard plain text.
    pub(crate) fn copy_selection_text(&mut self) -> Result<Option<String>, GhosttyError> {
        #[cfg(test)]
        if self.fail_selection_get.replace(false) {
            return Err(GhosttyError::Result {
                op: "ghostty_terminal_get(selection)",
                code: -2,
            });
        }
        let mut selection = GhosttySelection::zeroed();
        let result = unsafe {
            ghostty_terminal_get(
                self.term,
                TERMINAL_DATA_SELECTION,
                &mut selection as *mut GhosttySelection as *mut c_void,
            )
        };
        match result {
            RESULT_SUCCESS => {}
            RESULT_NO_VALUE => return Ok(None),
            code => {
                return Err(GhosttyError::Result {
                    op: "ghostty_terminal_get(selection)",
                    code,
                })
            }
        }
        let formatter = Formatter::new(self.term)?;
        let emit = FORMATTER_FORMAT_PLAIN;
        let unwrap = true;
        let trim = true;
        unsafe {
            check_result(
                "ghostty_formatter_set(emit)",
                ghostty_formatter_set(
                    formatter.handle(),
                    FORMATTER_OPT_EMIT,
                    &emit as *const i32 as *const c_void,
                ),
            )?;
            check_result(
                "ghostty_formatter_set(unwrap)",
                ghostty_formatter_set(
                    formatter.handle(),
                    FORMATTER_OPT_UNWRAP,
                    &unwrap as *const bool as *const c_void,
                ),
            )?;
            check_result(
                "ghostty_formatter_set(trim)",
                ghostty_formatter_set(
                    formatter.handle(),
                    FORMATTER_OPT_TRIM,
                    &trim as *const bool as *const c_void,
                ),
            )?;
            check_result(
                "ghostty_formatter_set(selection)",
                ghostty_formatter_set(
                    formatter.handle(),
                    FORMATTER_OPT_SELECTION,
                    &selection as *const GhosttySelection as *const c_void,
                ),
            )?;
        }
        let bytes = self.format_selection_bounded(formatter.handle(), MAX_GHOSTTY_COPY_BYTES)?;
        if bytes.is_empty() {
            return Ok(None);
        }
        match String::from_utf8(bytes) {
            Ok(text) => Ok(Some(text)),
            Err(_) => Err(GhosttyError::Result {
                op: "ghostty_formatter_format_buf(utf8)",
                code: -2,
            }),
        }
    }

    fn format_selection_bounded(
        &self,
        formatter: GhosttyFormatterHandle,
        limit: usize,
    ) -> Result<Vec<u8>, GhosttyError> {
        #[cfg(test)]
        if self.fail_formatter_format.replace(false) {
            return Err(GhosttyError::Result {
                op: "ghostty_formatter_format_buf",
                code: -2,
            });
        }
        let mut needed = 0usize;
        #[cfg(test)]
        self.formatter_format_calls
            .set(self.formatter_format_calls.get() + 1);
        let result = unsafe {
            ghostty_formatter_format_buf(formatter, std::ptr::null_mut(), 0, &mut needed)
        };
        match result {
            RESULT_SUCCESS => return Ok(Vec::new()),
            RESULT_OUT_OF_SPACE => {}
            code => {
                return Err(GhosttyError::Result {
                    op: "ghostty_formatter_format_buf",
                    code,
                })
            }
        }
        if needed == 0 {
            return Ok(Vec::new());
        }
        if needed > limit {
            return Err(GhosttyError::OutputLimitExceeded {
                op: "ghostty_formatter_format_buf",
                needed,
            });
        }
        let mut buf = vec![0u8; needed];
        let mut written = 0usize;
        #[cfg(test)]
        self.formatter_format_calls
            .set(self.formatter_format_calls.get() + 1);
        let result = unsafe {
            ghostty_formatter_format_buf(formatter, buf.as_mut_ptr(), buf.len(), &mut written)
        };
        if result != RESULT_SUCCESS {
            return Err(GhosttyError::Result {
                op: "ghostty_formatter_format_buf",
                code: result,
            });
        }
        if written > buf.len() {
            return Err(GhosttyError::Result {
                op: "ghostty_formatter_format_buf",
                code: -1,
            });
        }
        buf.truncate(written);
        Ok(buf)
    }

    fn install_selection(
        &mut self,
        selection: Option<&GhosttySelection>,
    ) -> Result<(), GhosttyError> {
        let value = selection
            .map(|selection| selection as *const GhosttySelection as *const c_void)
            .unwrap_or(std::ptr::null());
        unsafe {
            check_result(
                "ghostty_terminal_set(selection)",
                ghostty_terminal_set(self.term, TERMINAL_OPT_SELECTION, value),
            )
        }
    }

    fn set_selection_event_value<T>(
        &self,
        event: GhosttySelectionGestureEventHandle,
        option: i32,
        value: Option<&T>,
    ) -> Result<(), GhosttyError> {
        let value = value
            .map(|value| value as *const T as *const c_void)
            .unwrap_or(std::ptr::null());
        unsafe {
            check_result(
                "ghostty_selection_gesture_event_set",
                ghostty_selection_gesture_event_set(event, option, value),
            )
        }
    }

    fn apply_selection_gesture_event(
        &mut self,
        event: GhosttySelectionGestureEventHandle,
        op: &'static str,
        out_selection: bool,
    ) -> Result<Option<GhosttySelection>, GhosttyError> {
        let mut selection = GhosttySelection::zeroed();
        let out = if out_selection {
            &mut selection as *mut GhosttySelection
        } else {
            std::ptr::null_mut()
        };
        let result = unsafe {
            ghostty_selection_gesture_event(self.selection_gesture, self.term, event, out)
        };
        match result {
            RESULT_SUCCESS => Ok(out_selection.then_some(selection)),
            RESULT_NO_VALUE => Ok(None),
            code => Err(GhosttyError::Result { op, code }),
        }
    }

    fn viewport_grid_ref(
        &self,
        local_x: f64,
        local_y: f64,
        geometry: MouseGeometry,
    ) -> Result<Option<GhosttyGridRef>, GhosttyError> {
        if !local_x.is_finite() || !local_y.is_finite() || local_x < 0.0 || local_y < 0.0 {
            return Ok(None);
        }
        let width = geometry
            .width_px()
            .ok_or(GhosttyError::InvalidMouseGeometry {
                cols: geometry.cols,
                rows: geometry.rows,
                cell_width: geometry.cell_width,
                cell_height: geometry.cell_height,
            })?;
        let height = geometry
            .height_px()
            .ok_or(GhosttyError::InvalidMouseGeometry {
                cols: geometry.cols,
                rows: geometry.rows,
                cell_width: geometry.cell_width,
                cell_height: geometry.cell_height,
            })?;
        if width == 0
            || height == 0
            || geometry.cell_width == 0
            || geometry.cell_height == 0
            || geometry.cols == 0
            || geometry.rows == 0
            || local_x >= width as f64
            || local_y >= height as f64
        {
            return Ok(None);
        }
        let col = (local_x / geometry.cell_width as f64).floor() as u32;
        let row = (local_y / geometry.cell_height as f64).floor() as u32;
        if col >= geometry.cols || row >= geometry.rows {
            return Ok(None);
        }
        let Ok(x) = u16::try_from(col) else {
            return Ok(None);
        };
        let point = GhosttyPoint {
            tag: GHOSTTY_POINT_TAG_VIEWPORT,
            value: GhosttyPointValue {
                coordinate: GhosttyPointCoordinate { x, y: row },
            },
        };
        let mut grid_ref = GhosttyGridRef::zeroed();
        let result = unsafe { ghostty_terminal_grid_ref(self.term, point, &mut grid_ref) };
        if result == RESULT_SUCCESS {
            Ok(Some(grid_ref))
        } else {
            Err(GhosttyError::Result {
                op: "ghostty_terminal_grid_ref",
                code: result,
            })
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), GhosttyError> {
        if cols == 0 || rows == 0 {
            return Err(GhosttyError::InvalidDimensions { cols, rows });
        }
        let result = unsafe {
            check_result(
                "ghostty_terminal_resize",
                ghostty_terminal_resize(self.term, cols, rows, CELL_WIDTH_PX, CELL_HEIGHT_PX),
            )
        };
        if result.is_ok() {
            self.note_terminal_mutation();
        }
        result
    }

    pub fn frame(&mut self) -> Result<GhosttyFrame, GhosttyError> {
        self.frame_internal(None)
    }

    /// Update the render state and return the frame together with its current
    /// drawing background, decoded from Ghostty's sRGB bytes to linear light.
    /// The background-aware path resolves terminal defaults, global reverse
    /// and per-cell colors; OSC 11 overrides and OSC 111 resets are reflected
    /// by the next snapshot; the configured default is ZET's `#080C14`.
    pub fn frame_with_background(&mut self) -> Result<(GhosttyFrame, Rgba), GhosttyError> {
        let theme_background = theme_background_rgb();
        let mut background =
            Rgba::from_srgb8(theme_background.r, theme_background.g, theme_background.b);
        let frame = self.frame_internal(Some(&mut background))?;
        Ok((frame, background))
    }

    /// Update the render state and return a rich physical-cell snapshot with
    /// each cell's full grapheme cluster and wide classification. The legacy
    /// [`Self::frame`] and [`Self::frame_with_background`] APIs remain
    /// unchanged; this separate path is used only by experimental Ghostty
    /// rendering.
    pub fn frame_rich_with_background(&mut self) -> Result<(GhosttyRichFrame, Rgba), GhosttyError> {
        let (frame, background, _shape) = self.frame_rich_snapshot_with_background()?;
        Ok((frame, background))
    }

    /// Additive rich snapshot carrying the cursor shape from the same
    /// render-state update as the frame and background. The legacy
    /// [`Self::frame_rich_with_background`] wrapper remains block-default.
    pub fn frame_rich_snapshot_with_background(
        &mut self,
    ) -> Result<(GhosttyRichFrame, Rgba, GhosttyCursorShape), GhosttyError> {
        let theme_background = theme_background_rgb();
        let mut background =
            Rgba::from_srgb8(theme_background.r, theme_background.g, theme_background.b);
        let (frame, cursor_shape) = self.frame_rich_internal(&mut background)?;
        Ok((frame, background, cursor_shape))
    }

    /// Build a rich frame with the same resolved-color defaults and cursor
    /// validation as [`Self::frame_internal`], while decoding clusters and
    /// physical-cell width tags before the render-state snapshot is reused.
    fn frame_rich_internal(
        &mut self,
        background_out: &mut Rgba,
    ) -> Result<(GhosttyRichFrame, GhosttyCursorShape), GhosttyError> {
        unsafe {
            check_result(
                "ghostty_render_state_update",
                ghostty_render_state_update(self.render_state, self.term),
            )?;
            let defaults = self.resolved_defaults()?;
            *background_out = defaults.background;

            let mut cols: u16 = 0;
            check_result(
                "ghostty_render_state_get(cols)",
                ghostty_render_state_get(
                    self.render_state,
                    RENDER_STATE_COLS,
                    &mut cols as *mut u16 as *mut c_void,
                ),
            )?;
            let mut rows: u16 = 0;
            check_result(
                "ghostty_render_state_get(rows)",
                ghostty_render_state_get(
                    self.render_state,
                    RENDER_STATE_ROWS,
                    &mut rows as *mut u16 as *mut c_void,
                ),
            )?;
            let cell_count = rich_frame_cell_count(cols, rows)?;

            let mut cursor = GhosttyRenderStateCursor {
                size: std::mem::size_of::<GhosttyRenderStateCursor>(),
                viewport_has_value: false,
                viewport_x: 0,
                viewport_y: 0,
                wide_tail: false,
                visible: false,
                blinking: false,
                password_input: false,
                visual_style: 0,
            };
            check_result(
                "ghostty_render_state_get(cursor)",
                ghostty_render_state_get(
                    self.render_state,
                    RENDER_STATE_CURSOR,
                    &mut cursor as *mut GhosttyRenderStateCursor as *mut c_void,
                ),
            )?;

            let mut frame_cells = vec![blank_rich_cell(); cell_count];
            let mut cells: GhosttyRenderStateRowCells = std::ptr::null_mut();
            check_result(
                "ghostty_render_state_row_cells_new",
                ghostty_render_state_row_cells_new(std::ptr::null(), &mut cells),
            )?;
            let cells = check_handle("ghostty_render_state_row_cells_new", cells)?;
            let filled = self.fill_rows_rich(&mut frame_cells, cols, rows, cells, defaults);
            ghostty_render_state_row_cells_free(cells);
            filled?;

            let cursor_shape = cursor_shape_from_ghostty(cursor.visual_style);
            let (cursor_x, cursor_y, cursor_visible) = if cursor.viewport_has_value {
                let (x, y) = (cursor.viewport_x, cursor.viewport_y);
                if x >= cols || y >= rows {
                    return Err(GhosttyError::CursorOutOfBounds { x, y, cols, rows });
                }
                let mut cursor_x = x as usize;
                let cursor_y = y as usize;
                // Normalize a validated wide-tail cursor to its lead cell using
                // the same decoded frame cells. An invalid/orphan pair is left
                // untouched so the renderer can fail safe.
                if cursor.wide_tail && x > 0 {
                    let lead = (x - 1) as usize;
                    let cols_usize = cols as usize;
                    let row_base = cursor_y.saturating_mul(cols_usize);
                    if let (Some(lead_cell), Some(tail_cell)) = (
                        frame_cells.get(row_base.saturating_add(lead)),
                        frame_cells.get(row_base.saturating_add(x as usize)),
                    ) {
                        if lead_cell.wide == GhosttyCellWide::Wide
                            && tail_cell.wide == GhosttyCellWide::SpacerTail
                        {
                            cursor_x = lead;
                        }
                    }
                }
                (cursor_x, cursor_y, cursor.visible)
            } else {
                (0, 0, false)
            };

            Ok((
                GhosttyRichFrame {
                    cols: cols as usize,
                    rows: rows as usize,
                    cells: frame_cells,
                    cursor_x,
                    cursor_y,
                    cursor_visible,
                },
                cursor_shape,
            ))
        }
    }

    /// Build a frame, optionally taking the resolved-color background-aware
    /// path. The legacy `frame()` path deliberately skips the default and
    /// per-cell resolved-color getters.
    fn frame_internal(
        &mut self,
        background_out: Option<&mut Rgba>,
    ) -> Result<GhosttyFrame, GhosttyError> {
        unsafe {
            check_result(
                "ghostty_render_state_update",
                ghostty_render_state_update(self.render_state, self.term),
            )?;
            let resolved_defaults = if let Some(background_out) = background_out {
                let defaults = self.resolved_defaults()?;
                *background_out = defaults.background;
                Some(defaults)
            } else {
                None
            };

            let mut cols: u16 = 0;
            check_result(
                "ghostty_render_state_get(cols)",
                ghostty_render_state_get(
                    self.render_state,
                    RENDER_STATE_COLS,
                    &mut cols as *mut u16 as *mut c_void,
                ),
            )?;
            let mut rows: u16 = 0;
            check_result(
                "ghostty_render_state_get(rows)",
                ghostty_render_state_get(
                    self.render_state,
                    RENDER_STATE_ROWS,
                    &mut rows as *mut u16 as *mut c_void,
                ),
            )?;
            let cell_count = match (cols as usize).checked_mul(rows as usize) {
                Some(n) if cols > 0 && rows > 0 => n,
                _ => return Err(GhosttyError::InvalidFrame { cols, rows }),
            };

            let mut cursor = GhosttyRenderStateCursor {
                size: std::mem::size_of::<GhosttyRenderStateCursor>(),
                viewport_has_value: false,
                viewport_x: 0,
                viewport_y: 0,
                wide_tail: false,
                visible: false,
                blinking: false,
                password_input: false,
                visual_style: 0,
            };
            check_result(
                "ghostty_render_state_get(cursor)",
                ghostty_render_state_get(
                    self.render_state,
                    RENDER_STATE_CURSOR,
                    &mut cursor as *mut GhosttyRenderStateCursor as *mut c_void,
                ),
            )?;

            let mut frame_cells = vec![blank_cell(); cell_count];

            let mut cells: GhosttyRenderStateRowCells = std::ptr::null_mut();
            check_result(
                "ghostty_render_state_row_cells_new",
                ghostty_render_state_row_cells_new(std::ptr::null(), &mut cells),
            )?;
            let cells = check_handle("ghostty_render_state_row_cells_new", cells)?;
            let filled = self.fill_rows(&mut frame_cells, cols, rows, cells, resolved_defaults);
            ghostty_render_state_row_cells_free(cells);
            filled?;

            let (cursor_x, cursor_y, cursor_visible) = if cursor.viewport_has_value {
                let (x, y) = (cursor.viewport_x, cursor.viewport_y);
                if x >= cols || y >= rows {
                    return Err(GhosttyError::CursorOutOfBounds { x, y, cols, rows });
                }
                (x as usize, y as usize, cursor.visible)
            } else {
                // The ABI declares viewport coordinates undefined in this
                // state; never invent a visible cursor at (0, 0).
                (0, 0, false)
            };

            Ok(GhosttyFrame {
                cols: cols as usize,
                rows: rows as usize,
                cells: frame_cells,
                cursor_x,
                cursor_y,
                cursor_visible,
            })
        }
    }

    /// Snapshot the drawing defaults once for a background-aware frame.
    ///
    /// Effective terminal foreground/background are read from Ghostty before
    /// any row decode. An unset foreground is only a local visual fallback;
    /// the terminal default remains unset so OSC 10/110 compatibility holds.
    fn resolved_defaults(&self) -> Result<ResolvedDefaults, GhosttyError> {
        let foreground = match self.terminal_foreground()? {
            Some(color) => linear_ghostty_color(color),
            None => unset_foreground_fallback(),
        };
        let background = linear_ghostty_color(self.terminal_background()?);
        let reverse = self.mode_enabled(GHOSTTY_MODE_REVERSE_COLORS, false)?;
        Ok(if reverse {
            ResolvedDefaults {
                foreground: background,
                background: foreground,
            }
        } else {
            ResolvedDefaults {
                foreground,
                background,
            }
        })
    }

    /// Read the current effective terminal foreground (`COLOR_FOREGROUND`).
    ///
    /// `GHOSTTY_NO_VALUE` means no foreground default/override is set; any
    /// other non-success result is an error.
    fn terminal_foreground(&self) -> Result<Option<GhosttyColorRgb>, GhosttyError> {
        #[cfg(test)]
        if self.fail_terminal_foreground.replace(false) {
            return Err(GhosttyError::Result {
                op: "ghostty_terminal_get(color_foreground)",
                code: -2,
            });
        }
        let mut foreground = GhosttyColorRgb { r: 0, g: 0, b: 0 };
        let result = unsafe {
            ghostty_terminal_get(
                self.term,
                TERMINAL_DATA_COLOR_FOREGROUND,
                &mut foreground as *mut GhosttyColorRgb as *mut c_void,
            )
        };
        match result {
            RESULT_SUCCESS => Ok(Some(foreground)),
            RESULT_NO_VALUE => Ok(None),
            code => Err(GhosttyError::Result {
                op: "ghostty_terminal_get(color_foreground)",
                code,
            }),
        }
    }

    /// Read the current terminal background directly. Unlike the render-state
    /// color snapshot, this does not require configuring a default foreground,
    /// so OSC 10/110 retain their pinned no-value semantics.
    fn terminal_background(&self) -> Result<GhosttyColorRgb, GhosttyError> {
        #[cfg(test)]
        if self.fail_terminal_background.replace(false) {
            return Err(GhosttyError::Result {
                op: "ghostty_terminal_get(color_background)",
                code: -2,
            });
        }
        let mut background = GhosttyColorRgb { r: 0, g: 0, b: 0 };
        let result = unsafe {
            ghostty_terminal_get(
                self.term,
                TERMINAL_DATA_COLOR_BACKGROUND,
                &mut background as *mut GhosttyColorRgb as *mut c_void,
            )
        };
        check_result("ghostty_terminal_get(color_background)", result)?;
        Ok(background)
    }

    /// Populate `frame_cells` from the render state's row cursor.
    ///
    /// The caller owns `cells` and frees it; this owns the row iterator and
    /// frees it on every path, including errors.
    unsafe fn fill_rows(
        &self,
        frame_cells: &mut [GhosttyCell],
        cols: u16,
        rows: u16,
        cells: GhosttyRenderStateRowCells,
        resolved_defaults: Option<ResolvedDefaults>,
    ) -> Result<(), GhosttyError> {
        self.fill_rows_with(frame_cells, cols, rows, cells, |cells, selected| {
            match resolved_defaults {
                Some(defaults) => self.read_cell_resolved(cells, selected, defaults),
                None => Self::read_cell_legacy(cells, selected),
            }
        })
    }

    unsafe fn fill_rows_rich(
        &self,
        frame_cells: &mut [GhosttyRichCell],
        cols: u16,
        rows: u16,
        cells: GhosttyRenderStateRowCells,
        defaults: ResolvedDefaults,
    ) -> Result<(), GhosttyError> {
        self.fill_rows_with(frame_cells, cols, rows, cells, |cells, selected| {
            self.read_cell_rich(cells, selected, defaults)
        })
    }

    /// Shared row-iterator driver for legacy and rich frame cell decoding.
    unsafe fn fill_rows_with<T, F>(
        &self,
        frame_cells: &mut [T],
        cols: u16,
        rows: u16,
        mut cells: GhosttyRenderStateRowCells,
        mut read_cell: F,
    ) -> Result<(), GhosttyError>
    where
        F: FnMut(GhosttyRenderStateRowCells, bool) -> Result<T, GhosttyError>,
    {
        let mut it: GhosttyRenderStateRowIterator = std::ptr::null_mut();
        check_result(
            "ghostty_render_state_row_iterator_new",
            ghostty_render_state_row_iterator_new(std::ptr::null(), &mut it),
        )?;
        let mut it = check_handle("ghostty_render_state_row_iterator_new", it)?;
        let result = (|| {
            check_result(
                "ghostty_render_state_get(row_iterator)",
                ghostty_render_state_get(
                    self.render_state,
                    RENDER_STATE_ROW_ITERATOR,
                    &mut it as *mut GhosttyRenderStateRowIterator as *mut c_void,
                ),
            )?;
            let mut row_idx = 0usize;
            let mut actual_cols = 0usize;
            while row_idx < rows as usize && ghostty_render_state_row_iterator_next(it) {
                check_result(
                    "ghostty_render_state_row_get(cells)",
                    ghostty_render_state_row_get(
                        it,
                        ROW_CELLS,
                        &mut cells as *mut GhosttyRenderStateRowCells as *mut c_void,
                    ),
                )?;
                cells = check_handle("ghostty_render_state_row_get(cells)", cells)?;
                let row_selection = read_row_selection(it)?;
                let mut col_idx = 0usize;
                while col_idx < cols as usize && ghostty_render_state_row_cells_next(cells) {
                    let selected = row_selection.is_some_and(|(start_x, end_x)| {
                        let x = col_idx as u16;
                        x >= start_x && x <= end_x
                    });
                    frame_cells[row_idx * cols as usize + col_idx] = read_cell(cells, selected)?;
                    col_idx += 1;
                }
                actual_cols = col_idx;
                if col_idx != cols as usize {
                    return Err(GhosttyError::IncompleteFrame {
                        expected_rows: rows,
                        actual_rows: row_idx as u16 + 1,
                        expected_cols: cols,
                        actual_cols: col_idx as u16,
                    });
                }
                row_idx += 1;
            }
            if row_idx != rows as usize {
                return Err(GhosttyError::IncompleteFrame {
                    expected_rows: rows,
                    actual_rows: row_idx as u16,
                    expected_cols: cols,
                    actual_cols: actual_cols as u16,
                });
            }
            Ok(())
        })();
        ghostty_render_state_row_iterator_free(it);
        result
    }
}

impl fmt::Debug for GhosttyTerminal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GhosttyTerminal")
            .field("term", &self.term)
            .field("render_state", &self.render_state)
            .finish()
    }
}

/// Read the current render-state row's selection range. The pinned header
/// returns GHOSTTY_NO_VALUE when the row does not intersect the active
/// selection; any other non-success result is an FFI error.
unsafe fn read_row_selection(
    iterator: GhosttyRenderStateRowIterator,
) -> Result<Option<(u16, u16)>, GhosttyError> {
    let mut selection = GhosttyRenderStateRowSelection {
        size: std::mem::size_of::<GhosttyRenderStateRowSelection>(),
        start_x: 0,
        end_x: 0,
    };
    match ghostty_render_state_row_get(
        iterator,
        ROW_SELECTION,
        &mut selection as *mut GhosttyRenderStateRowSelection as *mut c_void,
    ) {
        RESULT_SUCCESS => Ok(Some((selection.start_x, selection.end_x))),
        RESULT_NO_VALUE => Ok(None),
        code => Err(GhosttyError::Result {
            op: "ghostty_render_state_row_get(selection)",
            code,
        }),
    }
}

impl GhosttyTerminal {
    /// Read the render-state cell's raw value and decoded style.
    unsafe fn read_cell_style(
        cells: GhosttyRenderStateRowCells,
    ) -> Result<(u64, GhosttyStyle), GhosttyError> {
        let mut raw: u64 = 0;
        check_result(
            "ghostty_render_state_row_cells_get(raw)",
            ghostty_render_state_row_cells_get(
                cells,
                ROW_CELL_RAW,
                &mut raw as *mut u64 as *mut c_void,
            ),
        )?;

        let mut style = GhosttyStyle {
            fg_color: GhosttyStyleColor {
                tag: 0,
                value: GhosttyStyleColorValue { palette: 0 },
            },
            bg_color: GhosttyStyleColor {
                tag: 0,
                value: GhosttyStyleColorValue { palette: 0 },
            },
            underline_color: GhosttyStyleColor {
                tag: 0,
                value: GhosttyStyleColorValue { palette: 0 },
            },
            flags: 0,
            reserved: 0,
        };
        match ghostty_render_state_row_cells_get(
            cells,
            ROW_CELL_STYLE,
            &mut style as *mut GhosttyStyle as *mut c_void,
        ) {
            RESULT_SUCCESS | RESULT_NO_VALUE => {}
            code => {
                return Err(GhosttyError::Result {
                    op: "ghostty_render_state_row_cells_get(style)",
                    code,
                })
            }
        }
        Ok((raw, style))
    }

    /// Decode one cell's text. A zero raw value is an empty cell: the library
    /// has no text to decode, and codepoint 0 draws as a blank.
    unsafe fn read_cell_char(raw: u64) -> Result<char, GhosttyError> {
        let mut cp: u32 = 0;
        if raw != 0 {
            check_result(
                "ghostty_cell_get(codepoint)",
                ghostty_cell_get(raw, CELL_CODEPOINT, &mut cp as *mut u32 as *mut c_void),
            )?;
        }
        Ok(match char::from_u32(cp) {
            Some('\0') | None => ' ',
            Some(ch) => ch,
        })
    }

    /// Legacy style-based cell decode. `frame()` keeps this path so its
    /// getter/error semantics do not gain resolved-color FFI calls.
    unsafe fn read_cell_legacy(
        cells: GhosttyRenderStateRowCells,
        selected: bool,
    ) -> Result<GhosttyCell, GhosttyError> {
        let (raw, style) = Self::read_cell_style(cells)?;
        let ch = Self::read_cell_char(raw)?;
        let fg = resolve_color(style.fg_color, unset_foreground_fallback());
        let bg = if style.bg_color.tag != 0 {
            Some(resolve_color(style.bg_color, Rgba::rgb(0.0, 0.0, 0.0)))
        } else {
            None
        };
        Ok(GhosttyCell {
            ch,
            fg: if selected {
                APERTURE_INSTRUMENT.space
            } else {
                fg
            },
            bg: if selected {
                Some(APERTURE_INSTRUMENT.cyan)
            } else {
                bg
            },
            bold: style.flags & STYLE_FLAG_BOLD != 0,
            inverse: if selected {
                false
            } else {
                style.flags & STYLE_FLAG_INVERSE != 0
            },
            selected,
        })
    }

    /// Read one resolved cell color from Ghostty's row-cell getters.
    ///
    /// Only `GHOSTTY_NO_VALUE` means the cell has no explicit color of its
    /// own; every other non-success result is propagated as an FFI error.
    unsafe fn read_cell_color(
        &self,
        cells: GhosttyRenderStateRowCells,
        key: i32,
        op: &'static str,
    ) -> Result<Option<GhosttyColorRgb>, GhosttyError> {
        #[cfg(test)]
        {
            let fail = match key {
                ROW_CELL_FG_COLOR => self.fail_row_cell_fg_color.replace(false),
                ROW_CELL_BG_COLOR => self.fail_row_cell_bg_color.replace(false),
                _ => false,
            };
            if fail {
                return Err(GhosttyError::Result { op, code: -2 });
            }
        }
        let mut color = GhosttyColorRgb { r: 0, g: 0, b: 0 };
        let result = ghostty_render_state_row_cells_get(
            cells,
            key,
            &mut color as *mut GhosttyColorRgb as *mut c_void,
        );
        match result {
            RESULT_SUCCESS => Ok(Some(color)),
            RESULT_NO_VALUE => Ok(None),
            code => Err(GhosttyError::Result { op, code }),
        }
    }

    /// Background-aware cell decode using Ghostty's resolved explicit colors.
    ///
    /// Explicit colors are not affected by global reverse or bold policy.
    /// Missing foreground uses the drawing default; an absent background stays
    /// `None` so the renderer draws the frame's drawing background, preserving
    /// selection/search layering. SGR inverse is preserved as the cell's flag
    /// (applied once by the renderer), and native selection overrides cell
    /// styling without becoming SGR inverse.
    unsafe fn read_cell_resolved(
        &self,
        cells: GhosttyRenderStateRowCells,
        selected: bool,
        defaults: ResolvedDefaults,
    ) -> Result<GhosttyCell, GhosttyError> {
        let (raw, style) = Self::read_cell_style(cells)?;
        let ch = Self::read_cell_char(raw)?;
        let fg_color = self.read_cell_color(
            cells,
            ROW_CELL_FG_COLOR,
            "ghostty_render_state_row_cells_get(fg_color)",
        )?;
        let bg_color = self.read_cell_color(
            cells,
            ROW_CELL_BG_COLOR,
            "ghostty_render_state_row_cells_get(bg_color)",
        )?;
        let fg = fg_color
            .map(linear_ghostty_color)
            .unwrap_or(defaults.foreground);
        let bg = bg_color.map(linear_ghostty_color);
        let (fg, bg, inverse) = if selected {
            (
                APERTURE_INSTRUMENT.space,
                Some(APERTURE_INSTRUMENT.cyan),
                false,
            )
        } else {
            (fg, bg, style.flags & STYLE_FLAG_INVERSE != 0)
        };
        Ok(GhosttyCell {
            ch,
            fg,
            bg,
            bold: style.flags & STYLE_FLAG_BOLD != 0,
            inverse,
            selected,
        })
    }

    /// Decode one physical cell with its full Ghostty grapheme cluster and
    /// `CELL_DATA_WIDE` classification while the render-state snapshot is
    /// still valid. Resolved colors and native selection override semantics
    /// match [`Self::read_cell_resolved`] exactly.
    unsafe fn read_cell_rich(
        &self,
        cells: GhosttyRenderStateRowCells,
        selected: bool,
        defaults: ResolvedDefaults,
    ) -> Result<GhosttyRichCell, GhosttyError> {
        let (raw, style) = Self::read_cell_style(cells)?;
        let grapheme = self.read_cell_grapheme(cells, raw)?;
        let wide = Self::read_cell_wide(raw)?;
        let ch = grapheme
            .codepoints()
            .next()
            .and_then(char::from_u32)
            .filter(|ch| *ch != '\0')
            .unwrap_or(' ');
        let fg_color = self.read_cell_color(
            cells,
            ROW_CELL_FG_COLOR,
            "ghostty_render_state_row_cells_get(fg_color)",
        )?;
        let bg_color = self.read_cell_color(
            cells,
            ROW_CELL_BG_COLOR,
            "ghostty_render_state_row_cells_get(bg_color)",
        )?;
        let fg = fg_color
            .map(linear_ghostty_color)
            .unwrap_or(defaults.foreground);
        let bg = bg_color.map(linear_ghostty_color);
        let (fg, bg, inverse) = if selected {
            (
                APERTURE_INSTRUMENT.space,
                Some(APERTURE_INSTRUMENT.cyan),
                false,
            )
        } else {
            (fg, bg, style.flags & STYLE_FLAG_INVERSE != 0)
        };
        Ok(GhosttyRichCell {
            ch,
            grapheme,
            wide,
            fg,
            bg,
            bold: style.flags & STYLE_FLAG_BOLD != 0,
            inverse,
            selected,
        })
    }

    /// Copy the full cluster through the pinned `GRAPHEMES_BUF` getter using
    /// a fixed stack buffer. The library reports the required length on
    /// `OUT_OF_SPACE`; anything above the adapter cap fails closed without
    /// truncating or allocating.
    unsafe fn read_cell_grapheme(
        &self,
        cells: GhosttyRenderStateRowCells,
        raw: u64,
    ) -> Result<GhosttyGrapheme, GhosttyError> {
        if raw == 0 {
            return Ok(GhosttyGrapheme::default());
        }
        const MAX: usize = zet_gpu::renderer::MAX_GHOSTTY_GRAPHEME_CODEPOINTS;
        let mut buffer = [0u32; MAX];
        let mut graphemes = GhosttyCodepointBuffer {
            ptr: buffer.as_mut_ptr(),
            cap: buffer.len(),
            len: 0,
        };
        let result = {
            #[cfg(test)]
            if self.fail_row_cell_graphemes_out_of_space.replace(false) {
                graphemes.len = MAX + 1;
                RESULT_OUT_OF_SPACE
            } else {
                ghostty_render_state_row_cells_get(
                    cells,
                    ROW_CELL_GRAPHEMES_BUF,
                    &mut graphemes as *mut GhosttyCodepointBuffer as *mut c_void,
                )
            }
            #[cfg(not(test))]
            {
                ghostty_render_state_row_cells_get(
                    cells,
                    ROW_CELL_GRAPHEMES_BUF,
                    &mut graphemes as *mut GhosttyCodepointBuffer as *mut c_void,
                )
            }
        };
        match result {
            RESULT_SUCCESS => {
                if graphemes.len > buffer.len() {
                    return Err(GhosttyError::LimitExceeded {
                        op: "ghostty_render_state_row_cells_get(graphemes_buf)",
                        needed: graphemes.len,
                        limit: MAX,
                    });
                }
                GhosttyGrapheme::from_codepoints(&buffer[..graphemes.len]).ok_or(
                    GhosttyError::LimitExceeded {
                        op: "ghostty_render_state_row_cells_get(graphemes_buf)",
                        needed: graphemes.len,
                        limit: MAX,
                    },
                )
            }
            RESULT_OUT_OF_SPACE => Err(GhosttyError::LimitExceeded {
                op: "ghostty_render_state_row_cells_get(graphemes_buf)",
                needed: graphemes.len,
                limit: MAX,
            }),
            code => Err(GhosttyError::Result {
                op: "ghostty_render_state_row_cells_get(graphemes_buf)",
                code,
            }),
        }
    }

    /// Decode `GHOSTTY_CELL_DATA_WIDE` from the raw cell. A zero raw cell is
    /// empty/narrow; unknown enum values fail closed instead of guessing.
    unsafe fn read_cell_wide(raw: u64) -> Result<GhosttyCellWide, GhosttyError> {
        if raw == 0 {
            return Ok(GhosttyCellWide::Narrow);
        }
        let mut wide: i32 = CELL_WIDE_NARROW;
        check_result(
            "ghostty_cell_get(wide)",
            ghostty_cell_get(raw, CELL_DATA_WIDE, &mut wide as *mut i32 as *mut c_void),
        )?;
        match wide {
            CELL_WIDE_NARROW => Ok(GhosttyCellWide::Narrow),
            CELL_WIDE_WIDE => Ok(GhosttyCellWide::Wide),
            CELL_WIDE_SPACER_TAIL => Ok(GhosttyCellWide::SpacerTail),
            CELL_WIDE_SPACER_HEAD => Ok(GhosttyCellWide::SpacerHead),
            code => Err(GhosttyError::Result {
                op: "ghostty_cell_get(wide)",
                code,
            }),
        }
    }
}

impl Drop for GhosttyTerminal {
    fn drop(&mut self) {
        // The search borrows the terminal; release it before the terminal.
        drop(self.replies.search.handle.take());
        unsafe {
            if !self.selection_release_event.is_null() {
                ghostty_selection_gesture_event_free(self.selection_release_event);
                self.selection_release_event = std::ptr::null_mut();
            }
            if !self.selection_drag_event.is_null() {
                ghostty_selection_gesture_event_free(self.selection_drag_event);
                self.selection_drag_event = std::ptr::null_mut();
            }
            if !self.selection_press_event.is_null() {
                ghostty_selection_gesture_event_free(self.selection_press_event);
                self.selection_press_event = std::ptr::null_mut();
            }
            if !self.selection_gesture.is_null() {
                ghostty_selection_gesture_free(self.selection_gesture, self.term);
                self.selection_gesture = std::ptr::null_mut();
            }
            if !self.mouse_encoder.is_null() {
                ghostty_mouse_encoder_free(self.mouse_encoder);
                self.mouse_encoder = std::ptr::null_mut();
            }
            if !self.key_encoder.is_null() {
                ghostty_key_encoder_free(self.key_encoder);
                self.key_encoder = std::ptr::null_mut();
            }
            if !self.render_state.is_null() {
                ghostty_render_state_free(self.render_state);
                self.render_state = std::ptr::null_mut();
            }
            if !self.term.is_null() {
                ghostty_terminal_free(self.term);
                self.term = std::ptr::null_mut();
            }
        }
    }
}

fn selection_gesture_geometry(
    geometry: MouseGeometry,
) -> Result<GhosttySelectionGestureGeometry, GhosttyError> {
    let invalid = GhosttyError::InvalidMouseGeometry {
        cols: geometry.cols,
        rows: geometry.rows,
        cell_width: geometry.cell_width,
        cell_height: geometry.cell_height,
    };
    let height = geometry.height_px().ok_or_else(|| invalid.clone())?;
    if geometry.cols == 0
        || geometry.rows == 0
        || geometry.cell_width == 0
        || geometry.cell_height == 0
        || height == 0
    {
        return Err(invalid);
    }
    Ok(GhosttySelectionGestureGeometry {
        columns: geometry.cols,
        cell_width: geometry.cell_width,
        padding_left: 0,
        screen_height: height,
    })
}

fn map_mouse_mods(mods: &winit::keyboard::ModifiersState) -> u16 {
    let mut gmods = 0u16;
    if mods.contains(winit::keyboard::ModifiersState::SHIFT) {
        gmods |= GHOSTTY_MODS_SHIFT;
    }
    if mods.contains(winit::keyboard::ModifiersState::CONTROL) {
        gmods |= GHOSTTY_MODS_CTRL;
    }
    if mods.contains(winit::keyboard::ModifiersState::ALT) {
        gmods |= GHOSTTY_MODS_ALT;
    }
    if mods.contains(winit::keyboard::ModifiersState::SUPER) {
        gmods |= GHOSTTY_MODS_SUPER;
    }
    gmods
}

/// Map a winit physical key to the pinned Ghostty physical key enum.
///
/// Only direct W3C-key-code correspondences are mapped. Winit 0.30 exposes
/// no distinct physical codes for Ghostty's keypad navigation keys
/// (`NUMPAD_UP`/`DOWN`/`LEFT`/`RIGHT`/`BEGIN`/`HOME`/`END`/`INSERT`/`DELETE`/
/// `PAGE_UP`/`PAGE_DOWN`/`SEPARATOR`), so those stay `UNIDENTIFIED`; any
/// unknown physical key also maps to `UNIDENTIFIED`, never inferred from the
/// logical key.
fn map_physical_key(physical: &winit::keyboard::PhysicalKey) -> i32 {
    use winit::keyboard::{KeyCode, PhysicalKey};
    match physical {
        PhysicalKey::Code(code) => match code {
            KeyCode::Backquote => GHOSTTY_KEY_BACKQUOTE,
            KeyCode::Backslash => GHOSTTY_KEY_BACKSLASH,
            KeyCode::BracketLeft => GHOSTTY_KEY_BRACKET_LEFT,
            KeyCode::BracketRight => GHOSTTY_KEY_BRACKET_RIGHT,
            KeyCode::Comma => GHOSTTY_KEY_COMMA,
            KeyCode::Digit0 => GHOSTTY_KEY_DIGIT_0,
            KeyCode::Digit1 => GHOSTTY_KEY_DIGIT_1,
            KeyCode::Digit2 => GHOSTTY_KEY_DIGIT_2,
            KeyCode::Digit3 => GHOSTTY_KEY_DIGIT_3,
            KeyCode::Digit4 => GHOSTTY_KEY_DIGIT_4,
            KeyCode::Digit5 => GHOSTTY_KEY_DIGIT_5,
            KeyCode::Digit6 => GHOSTTY_KEY_DIGIT_6,
            KeyCode::Digit7 => GHOSTTY_KEY_DIGIT_7,
            KeyCode::Digit8 => GHOSTTY_KEY_DIGIT_8,
            KeyCode::Digit9 => GHOSTTY_KEY_DIGIT_9,
            KeyCode::Equal => GHOSTTY_KEY_EQUAL,
            KeyCode::IntlBackslash => GHOSTTY_KEY_INTL_BACKSLASH,
            KeyCode::IntlRo => GHOSTTY_KEY_INTL_RO,
            KeyCode::IntlYen => GHOSTTY_KEY_INTL_YEN,
            KeyCode::KeyA => GHOSTTY_KEY_A,
            KeyCode::KeyB => GHOSTTY_KEY_B,
            KeyCode::KeyC => GHOSTTY_KEY_C,
            KeyCode::KeyD => GHOSTTY_KEY_D,
            KeyCode::KeyE => GHOSTTY_KEY_E,
            KeyCode::KeyF => GHOSTTY_KEY_F,
            KeyCode::KeyG => GHOSTTY_KEY_G,
            KeyCode::KeyH => GHOSTTY_KEY_H,
            KeyCode::KeyI => GHOSTTY_KEY_I,
            KeyCode::KeyJ => GHOSTTY_KEY_J,
            KeyCode::KeyK => GHOSTTY_KEY_K,
            KeyCode::KeyL => GHOSTTY_KEY_L,
            KeyCode::KeyM => GHOSTTY_KEY_M,
            KeyCode::KeyN => GHOSTTY_KEY_N,
            KeyCode::KeyO => GHOSTTY_KEY_O,
            KeyCode::KeyP => GHOSTTY_KEY_P,
            KeyCode::KeyQ => GHOSTTY_KEY_Q,
            KeyCode::KeyR => GHOSTTY_KEY_R,
            KeyCode::KeyS => GHOSTTY_KEY_S,
            KeyCode::KeyT => GHOSTTY_KEY_T,
            KeyCode::KeyU => GHOSTTY_KEY_U,
            KeyCode::KeyV => GHOSTTY_KEY_V,
            KeyCode::KeyW => GHOSTTY_KEY_W,
            KeyCode::KeyX => GHOSTTY_KEY_X,
            KeyCode::KeyY => GHOSTTY_KEY_Y,
            KeyCode::KeyZ => GHOSTTY_KEY_Z,
            KeyCode::Minus => GHOSTTY_KEY_MINUS,
            KeyCode::Period => GHOSTTY_KEY_PERIOD,
            KeyCode::Quote => GHOSTTY_KEY_QUOTE,
            KeyCode::Semicolon => GHOSTTY_KEY_SEMICOLON,
            KeyCode::Slash => GHOSTTY_KEY_SLASH,
            KeyCode::AltLeft => GHOSTTY_KEY_ALT_LEFT,
            KeyCode::AltRight => GHOSTTY_KEY_ALT_RIGHT,
            KeyCode::Backspace => GHOSTTY_KEY_BACKSPACE,
            KeyCode::CapsLock => GHOSTTY_KEY_CAPS_LOCK,
            KeyCode::ContextMenu => GHOSTTY_KEY_CONTEXT_MENU,
            KeyCode::ControlLeft => GHOSTTY_KEY_CONTROL_LEFT,
            KeyCode::ControlRight => GHOSTTY_KEY_CONTROL_RIGHT,
            KeyCode::Enter => GHOSTTY_KEY_ENTER,
            KeyCode::SuperLeft => GHOSTTY_KEY_META_LEFT,
            KeyCode::SuperRight => GHOSTTY_KEY_META_RIGHT,
            KeyCode::ShiftLeft => GHOSTTY_KEY_SHIFT_LEFT,
            KeyCode::ShiftRight => GHOSTTY_KEY_SHIFT_RIGHT,
            KeyCode::Space => GHOSTTY_KEY_SPACE,
            KeyCode::Tab => GHOSTTY_KEY_TAB,
            KeyCode::Convert => GHOSTTY_KEY_CONVERT,
            KeyCode::KanaMode => GHOSTTY_KEY_KANA_MODE,
            KeyCode::NonConvert => GHOSTTY_KEY_NON_CONVERT,
            KeyCode::Delete => GHOSTTY_KEY_DELETE,
            KeyCode::End => GHOSTTY_KEY_END,
            KeyCode::Help => GHOSTTY_KEY_HELP,
            KeyCode::Home => GHOSTTY_KEY_HOME,
            KeyCode::Insert => GHOSTTY_KEY_INSERT,
            KeyCode::PageDown => GHOSTTY_KEY_PAGE_DOWN,
            KeyCode::PageUp => GHOSTTY_KEY_PAGE_UP,
            KeyCode::ArrowDown => GHOSTTY_KEY_ARROW_DOWN,
            KeyCode::ArrowLeft => GHOSTTY_KEY_ARROW_LEFT,
            KeyCode::ArrowRight => GHOSTTY_KEY_ARROW_RIGHT,
            KeyCode::ArrowUp => GHOSTTY_KEY_ARROW_UP,
            KeyCode::NumLock => GHOSTTY_KEY_NUM_LOCK,
            KeyCode::Numpad0 => GHOSTTY_KEY_NUMPAD_0,
            KeyCode::Numpad1 => GHOSTTY_KEY_NUMPAD_1,
            KeyCode::Numpad2 => GHOSTTY_KEY_NUMPAD_2,
            KeyCode::Numpad3 => GHOSTTY_KEY_NUMPAD_3,
            KeyCode::Numpad4 => GHOSTTY_KEY_NUMPAD_4,
            KeyCode::Numpad5 => GHOSTTY_KEY_NUMPAD_5,
            KeyCode::Numpad6 => GHOSTTY_KEY_NUMPAD_6,
            KeyCode::Numpad7 => GHOSTTY_KEY_NUMPAD_7,
            KeyCode::Numpad8 => GHOSTTY_KEY_NUMPAD_8,
            KeyCode::Numpad9 => GHOSTTY_KEY_NUMPAD_9,
            KeyCode::NumpadAdd => GHOSTTY_KEY_NUMPAD_ADD,
            KeyCode::NumpadBackspace => GHOSTTY_KEY_NUMPAD_BACKSPACE,
            KeyCode::NumpadClear => GHOSTTY_KEY_NUMPAD_CLEAR,
            KeyCode::NumpadClearEntry => GHOSTTY_KEY_NUMPAD_CLEAR_ENTRY,
            KeyCode::NumpadComma => GHOSTTY_KEY_NUMPAD_COMMA,
            KeyCode::NumpadDecimal => GHOSTTY_KEY_NUMPAD_DECIMAL,
            KeyCode::NumpadDivide => GHOSTTY_KEY_NUMPAD_DIVIDE,
            KeyCode::NumpadEnter => GHOSTTY_KEY_NUMPAD_ENTER,
            KeyCode::NumpadEqual => GHOSTTY_KEY_NUMPAD_EQUAL,
            KeyCode::NumpadMemoryAdd => GHOSTTY_KEY_NUMPAD_MEMORY_ADD,
            KeyCode::NumpadMemoryClear => GHOSTTY_KEY_NUMPAD_MEMORY_CLEAR,
            KeyCode::NumpadMemoryRecall => GHOSTTY_KEY_NUMPAD_MEMORY_RECALL,
            KeyCode::NumpadMemoryStore => GHOSTTY_KEY_NUMPAD_MEMORY_STORE,
            KeyCode::NumpadMemorySubtract => GHOSTTY_KEY_NUMPAD_MEMORY_SUBTRACT,
            KeyCode::NumpadMultiply => GHOSTTY_KEY_NUMPAD_MULTIPLY,
            KeyCode::NumpadParenLeft => GHOSTTY_KEY_NUMPAD_PAREN_LEFT,
            KeyCode::NumpadParenRight => GHOSTTY_KEY_NUMPAD_PAREN_RIGHT,
            KeyCode::NumpadSubtract => GHOSTTY_KEY_NUMPAD_SUBTRACT,
            KeyCode::Escape => GHOSTTY_KEY_ESCAPE,
            KeyCode::F1 => GHOSTTY_KEY_F1,
            KeyCode::F2 => GHOSTTY_KEY_F2,
            KeyCode::F3 => GHOSTTY_KEY_F3,
            KeyCode::F4 => GHOSTTY_KEY_F4,
            KeyCode::F5 => GHOSTTY_KEY_F5,
            KeyCode::F6 => GHOSTTY_KEY_F6,
            KeyCode::F7 => GHOSTTY_KEY_F7,
            KeyCode::F8 => GHOSTTY_KEY_F8,
            KeyCode::F9 => GHOSTTY_KEY_F9,
            KeyCode::F10 => GHOSTTY_KEY_F10,
            KeyCode::F11 => GHOSTTY_KEY_F11,
            KeyCode::F12 => GHOSTTY_KEY_F12,
            KeyCode::F13 => GHOSTTY_KEY_F13,
            KeyCode::F14 => GHOSTTY_KEY_F14,
            KeyCode::F15 => GHOSTTY_KEY_F15,
            KeyCode::F16 => GHOSTTY_KEY_F16,
            KeyCode::F17 => GHOSTTY_KEY_F17,
            KeyCode::F18 => GHOSTTY_KEY_F18,
            KeyCode::F19 => GHOSTTY_KEY_F19,
            KeyCode::F20 => GHOSTTY_KEY_F20,
            KeyCode::F21 => GHOSTTY_KEY_F21,
            KeyCode::F22 => GHOSTTY_KEY_F22,
            KeyCode::F23 => GHOSTTY_KEY_F23,
            KeyCode::F24 => GHOSTTY_KEY_F24,
            KeyCode::F25 => GHOSTTY_KEY_F25,
            KeyCode::Fn => GHOSTTY_KEY_FN,
            KeyCode::FnLock => GHOSTTY_KEY_FN_LOCK,
            KeyCode::PrintScreen => GHOSTTY_KEY_PRINT_SCREEN,
            KeyCode::ScrollLock => GHOSTTY_KEY_SCROLL_LOCK,
            KeyCode::Pause => GHOSTTY_KEY_PAUSE,
            KeyCode::BrowserBack => GHOSTTY_KEY_BROWSER_BACK,
            KeyCode::BrowserFavorites => GHOSTTY_KEY_BROWSER_FAVORITES,
            KeyCode::BrowserForward => GHOSTTY_KEY_BROWSER_FORWARD,
            KeyCode::BrowserHome => GHOSTTY_KEY_BROWSER_HOME,
            KeyCode::BrowserRefresh => GHOSTTY_KEY_BROWSER_REFRESH,
            KeyCode::BrowserSearch => GHOSTTY_KEY_BROWSER_SEARCH,
            KeyCode::BrowserStop => GHOSTTY_KEY_BROWSER_STOP,
            KeyCode::Eject => GHOSTTY_KEY_EJECT,
            KeyCode::LaunchApp1 => GHOSTTY_KEY_LAUNCH_APP_1,
            KeyCode::LaunchApp2 => GHOSTTY_KEY_LAUNCH_APP_2,
            KeyCode::LaunchMail => GHOSTTY_KEY_LAUNCH_MAIL,
            KeyCode::MediaPlayPause => GHOSTTY_KEY_MEDIA_PLAY_PAUSE,
            KeyCode::MediaSelect => GHOSTTY_KEY_MEDIA_SELECT,
            KeyCode::MediaStop => GHOSTTY_KEY_MEDIA_STOP,
            KeyCode::MediaTrackNext => GHOSTTY_KEY_MEDIA_TRACK_NEXT,
            KeyCode::MediaTrackPrevious => GHOSTTY_KEY_MEDIA_TRACK_PREVIOUS,
            KeyCode::Power => GHOSTTY_KEY_POWER,
            KeyCode::Sleep => GHOSTTY_KEY_SLEEP,
            KeyCode::AudioVolumeDown => GHOSTTY_KEY_AUDIO_VOLUME_DOWN,
            KeyCode::AudioVolumeMute => GHOSTTY_KEY_AUDIO_VOLUME_MUTE,
            KeyCode::AudioVolumeUp => GHOSTTY_KEY_AUDIO_VOLUME_UP,
            KeyCode::WakeUp => GHOSTTY_KEY_WAKE_UP,
            KeyCode::Copy => GHOSTTY_KEY_COPY,
            KeyCode::Cut => GHOSTTY_KEY_CUT,
            KeyCode::Paste => GHOSTTY_KEY_PASTE,
            // Ghostty has no direct enum values for these winit codes
            // (F26-F35, NumpadHash/NumpadStar, Lang1-5, Meta/Hyper/etc.).
            _ => GHOSTTY_KEY_UNIDENTIFIED,
        },
        PhysicalKey::Unidentified(_) => GHOSTTY_KEY_UNIDENTIFIED,
    }
}

fn rich_frame_cell_count(cols: u16, rows: u16) -> Result<usize, GhosttyError> {
    let count = (cols as usize)
        .checked_mul(rows as usize)
        .filter(|_| cols > 0 && rows > 0)
        .ok_or(GhosttyError::InvalidFrame { cols, rows })?;
    let limit = zet_gpu::renderer::MAX_RENDERABLE_VIEWPORT_CELLS;
    if count > limit {
        return Err(GhosttyError::LimitExceeded {
            op: "rich Ghostty frame",
            needed: count,
            limit,
        });
    }
    Ok(count)
}

fn blank_rich_cell() -> GhosttyRichCell {
    GhosttyRichCell {
        ch: ' ',
        grapheme: GhosttyGrapheme::default(),
        wide: GhosttyCellWide::Narrow,
        fg: Rgba::rgb(0.85, 0.85, 0.85),
        bg: None,
        bold: false,
        inverse: false,
        selected: false,
    }
}

fn blank_cell() -> GhosttyCell {
    GhosttyCell {
        ch: ' ',
        fg: Rgba::rgb(0.85, 0.85, 0.85),
        bg: None,
        bold: false,
        inverse: false,
        selected: false,
    }
}

fn palette_color(idx: u8) -> Rgba {
    let table: [Rgba; 16] = [
        Rgba::rgb(0.0, 0.0, 0.0),
        Rgba::rgb(0.8, 0.0, 0.0),
        Rgba::rgb(0.0, 0.8, 0.0),
        Rgba::rgb(0.8, 0.8, 0.0),
        Rgba::rgb(0.0, 0.0, 0.8),
        Rgba::rgb(0.8, 0.0, 0.8),
        Rgba::rgb(0.0, 0.8, 0.8),
        Rgba::rgb(0.8, 0.8, 0.8),
        Rgba::rgb(0.3, 0.3, 0.3),
        Rgba::rgb(1.0, 0.3, 0.3),
        Rgba::rgb(0.3, 1.0, 0.3),
        Rgba::rgb(1.0, 1.0, 0.3),
        Rgba::rgb(0.3, 0.3, 1.0),
        Rgba::rgb(1.0, 0.3, 1.0),
        Rgba::rgb(0.3, 1.0, 1.0),
        Rgba::rgb(1.0, 1.0, 1.0),
    ];
    if (idx as usize) < table.len() {
        table[idx as usize]
    } else if idx >= 232 {
        let v = (idx as f32 - 232.0) / 23.0;
        Rgba::rgb(v, v, v)
    } else {
        let i = idx as usize - 16;
        let r = (i / 36) as f32 / 5.0;
        let g = ((i / 6) % 6) as f32 / 5.0;
        let b = (i % 6) as f32 / 5.0;
        Rgba::rgb(r, g, b)
    }
}

fn resolve_color(c: GhosttyStyleColor, fallback: Rgba) -> Rgba {
    match c.tag {
        0 => fallback,
        1 => palette_color(unsafe { c.value.palette }),
        2 => {
            let v = unsafe { c.value.rgb };
            Rgba::rgb(v.r as f32 / 255.0, v.g as f32 / 255.0, v.b as f32 / 255.0)
        }
        _ => fallback,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal() -> GhosttyTerminal {
        GhosttyTerminal::new(80, 24).unwrap()
    }

    /// The pinned header requires nonzero dimensions.
    #[test]
    fn construction_rejects_zero_dimensions() {
        assert_eq!(
            GhosttyTerminal::new(0, 24).err(),
            Some(GhosttyError::InvalidDimensions { cols: 0, rows: 24 })
        );
        assert_eq!(
            GhosttyTerminal::new(80, 0).err(),
            Some(GhosttyError::InvalidDimensions { cols: 80, rows: 0 })
        );
    }

    /// The `#[repr(C)]` mirrors must match the sizes the ABI promises.
    #[test]
    fn abi_layouts_match_the_pinned_header() {
        assert_eq!(std::mem::size_of::<GhosttyTerminalModeConfig>(), 4);
        assert_eq!(std::mem::align_of::<GhosttyTerminalModeConfig>(), 2);
        assert_eq!(std::mem::size_of::<GhosttyStyleColor>(), 4);
        assert_eq!(std::mem::align_of::<GhosttyStyleColor>(), 1);
        assert_eq!(std::mem::size_of::<GhosttyStyle>(), 16);
        assert_eq!(std::mem::align_of::<GhosttyStyle>(), 2);
        assert_eq!(std::mem::size_of::<GhosttyRenderStateCursor>(), 24);
        assert_eq!(std::mem::align_of::<GhosttyRenderStateCursor>(), 8);
    }

    /// Every documented result code is classified, not ignored.
    #[test]
    fn result_codes_are_classified() {
        assert!(check_result("op", 0).is_ok());
        for code in [-1i32, -2, -3, -4, -5, -6, -7, -8] {
            assert_eq!(
                check_result("op", code).unwrap_err(),
                GhosttyError::Result { op: "op", code }
            );
        }
    }

    /// A success code with a null handle is still a failure.
    #[test]
    fn null_handles_are_rejected() {
        assert_eq!(
            check_handle("ghostty_render_state_new", std::ptr::null_mut::<c_void>()).unwrap_err(),
            GhosttyError::NullHandle {
                op: "ghostty_render_state_new"
            }
        );
    }

    /// A zero-size resize is refused, and it does not disturb the geometry
    /// the terminal already had.
    #[test]
    fn resize_rejects_zero_dimensions() {
        let mut term = terminal();
        assert_eq!(
            term.resize(0, 24).unwrap_err(),
            GhosttyError::InvalidDimensions { cols: 0, rows: 24 }
        );
        let frame = term.frame().unwrap();
        assert_eq!((frame.cols, frame.rows), (80, 24));
    }

    /// A real resize reaches the library and is reflected in the next frame.
    #[test]
    fn resize_applies_and_bounds_the_frame() {
        let mut term = terminal();
        term.resize(100, 40).unwrap();
        let frame = term.frame().unwrap();
        assert_eq!((frame.cols, frame.rows), (100, 40));
        assert_eq!(frame.cells.len(), 100 * 40);
        assert!(frame.cursor_x < frame.cols && frame.cursor_y < frame.rows);
    }

    /// Written text is readable back through the render state and every cell
    /// stays inside the declared grid.
    #[test]
    fn written_text_lands_inside_the_frame() {
        let mut term = terminal();
        term.feed(b"Hi");
        let frame = term.frame().unwrap();
        assert_eq!(frame.cells.len(), frame.cols * frame.rows);
        assert_eq!(frame.cells[0].ch, 'H');
        assert_eq!(frame.cells[1].ch, 'i');
        assert_eq!(frame.cells[2].ch, ' ');
        assert!(frame.cursor_x < frame.cols && frame.cursor_y < frame.rows);
    }

    /// Bold and palette colors survive the style decode.
    #[test]
    fn styles_decode_without_guessing() {
        let mut term = terminal();
        term.feed(b"\x1b[1;31mB");
        let frame = term.frame().unwrap();
        assert!(frame.cells[0].bold, "SGR bold was not decoded");
        // Palette 1 in the adapter's table is the bright red entry.
        assert_eq!(frame.cells[0].fg, palette_color(1));
    }

    /// A 1x1 terminal cannot report a cursor outside its own frame.
    #[test]
    fn cursor_cannot_escape_a_tiny_frame() {
        let mut term = GhosttyTerminal::new(1, 1).unwrap();
        term.feed(b"abcdef");
        let frame = term.frame().unwrap();
        assert_eq!((frame.cols, frame.rows), (1, 1));
        assert!(frame.cursor_x < 1 && frame.cursor_y < 1, "{frame:?}");
    }

    /// Query answers are handed to the caller (to reach the PTY) exactly
    /// once, in the order the program asked.
    #[test]
    fn query_replies_are_routed_once_in_order() {
        let mut term = terminal();
        term.feed(b"\x1b[c");
        let first = term.take_replies();
        assert!(!first.is_empty(), "no DA1 reply");
        assert!(first[0].starts_with(b"\x1b[?"), "{:?}", first[0]);
        assert!(term.take_replies().is_empty(), "replies must drain once");

        term.feed(b"\x1b[6n");
        let second = term.take_replies();
        assert!(!second.is_empty(), "no cursor position reply");
        assert!(second.last().unwrap().ends_with(b"R"), "{second:?}");
    }

    /// With only a background default configured, an OSC 10 query must keep
    /// the pinned terminal's existing no-value/no-reply behavior.
    #[test]
    fn default_foreground_query_without_config_remains_unanswered() {
        let mut term = terminal();
        term.feed(b"\x1b]10;?\x1b\\");
        assert!(term.take_replies().is_empty());
    }

    /// Resetting an unset foreground must not turn it into an explicit white
    /// default that subsequent OSC 10 queries report.
    #[test]
    fn osc110_reset_keeps_unset_foreground_unreported() {
        let mut term = terminal();
        term.feed(b"\x1b]110\x1b\\");
        assert!(term.take_replies().is_empty());
        term.feed(b"\x1b]10;?\x1b\\");
        assert!(term.take_replies().is_empty());
    }

    /// The configured terminal default background is ZET's #080C14 theme
    /// color and Ghostty can report it through the pinned color query protocol.
    #[test]
    fn configured_default_background_is_reported_by_color_query() {
        let mut term = terminal();
        term.feed(b"\x1b]11;?\x1b\\");
        assert_eq!(
            term.take_replies(),
            vec![b"\x1b]11;rgb:0808/0c0c/1414\x1b\\".to_vec()]
        );
    }

    #[test]
    fn initial_frame_background_is_the_configured_theme_color() {
        let mut term = terminal();
        let (frame, background) = term.frame_with_background().unwrap();
        assert_eq!((frame.cols, frame.rows), (80, 24));
        assert_eq!(background, Rgba::from_hex(0x080C14));
        assert_eq!(background, Rgba::from_srgb8(0x08, 0x0C, 0x14));
        // The pre-existing signature stays available and still renders.
        let legacy = term.frame().unwrap();
        assert_eq!((legacy.cols, legacy.rows), (80, 24));
    }

    #[test]
    fn osc11_current_background_updates_snapshots_and_osc111_restores_default() {
        let mut term = terminal();
        assert_eq!(
            term.frame_with_background().unwrap().1,
            Rgba::from_hex(0x080C14)
        );

        term.feed(b"\x1b]11;rgb:11/22/33\x1b\\");
        assert_eq!(
            term.frame_with_background().unwrap().1,
            Rgba::from_hex(0x112233)
        );

        term.feed(b"\x1b]11;rgb:aa/bb/cc\x07");
        assert_eq!(
            term.frame_with_background().unwrap().1,
            Rgba::from_hex(0xAABBCC)
        );

        term.feed(b"\x1b]111\x1b\\");
        assert_eq!(
            term.frame_with_background().unwrap().1,
            Rgba::from_hex(0x080C14)
        );
    }

    #[test]
    fn background_query_response_tracks_override_and_reset() {
        let mut term = terminal();
        term.feed(b"\x1b]11;rgb:12/34/56\x1b\\");
        let _ = term.take_replies();
        term.feed(b"\x1b]11;?\x1b\\");
        assert_eq!(
            term.take_replies(),
            vec![b"\x1b]11;rgb:1212/3434/5656\x1b\\".to_vec()]
        );
        term.feed(b"\x1b]111\x1b\\");
        let _ = term.take_replies();
        term.feed(b"\x1b]11;?\x1b\\");
        assert_eq!(
            term.take_replies(),
            vec![b"\x1b]11;rgb:0808/0c0c/1414\x1b\\".to_vec()]
        );
    }

    #[test]
    fn legacy_frame_does_not_depend_on_background_query() {
        let mut term = terminal();
        term.fail_next_terminal_background();
        let frame = term.frame().unwrap();
        assert_eq!((frame.cols, frame.rows), (80, 24));
        assert_eq!(
            term.frame_with_background().unwrap_err(),
            GhosttyError::Result {
                op: "ghostty_terminal_get(color_background)",
                code: -2,
            }
        );
    }

    #[test]
    fn terminal_background_query_failure_is_an_error_and_recovers() {
        let mut term = terminal();
        term.fail_next_terminal_background();
        assert_eq!(
            term.frame_with_background().unwrap_err(),
            GhosttyError::Result {
                op: "ghostty_terminal_get(color_background)",
                code: -2,
            }
        );
        let (frame, background) = term.frame_with_background().unwrap();
        assert_eq!((frame.cols, frame.rows), (80, 24));
        assert_eq!(background, Rgba::from_hex(0x080C14));
        drop(term);
    }

    #[test]
    fn resolved_frame_reads_indexed_and_truecolor_cell_colors() {
        let mut term = terminal();
        term.feed(b"\x1b[38;5;196mA\x1b[0;48;5;46mB\x1b[0;38;2;18;52;86;48;2;170;187;204mC");
        let (frame, background) = term.frame_with_background().unwrap();
        assert_eq!(background, Rgba::from_hex(0x080C14));

        let a = frame.cell(0, 0).unwrap();
        assert_eq!(a.ch, 'A');
        assert_eq!(a.fg, Rgba::from_srgb8(255, 0, 0));
        assert_eq!(a.bg, None);
        assert!(!a.inverse);

        let b = frame.cell(1, 0).unwrap();
        assert_eq!(b.ch, 'B');
        assert_eq!(b.fg, Rgba::rgb(0.85, 0.85, 0.85));
        assert_eq!(b.bg, Some(Rgba::from_srgb8(0, 255, 0)));
        assert!(!b.inverse);

        let c = frame.cell(2, 0).unwrap();
        assert_eq!(c.ch, 'C');
        assert_eq!(c.fg, Rgba::from_srgb8(0x12, 0x34, 0x56));
        assert_eq!(c.bg, Some(Rgba::from_srgb8(0xAA, 0xBB, 0xCC)));
        assert!(!c.inverse);
    }

    #[test]
    fn rich_frame_extracts_full_grapheme_clusters_and_wide_physical_cells() {
        let mut term = GhosttyTerminal::new(8, 3).unwrap();
        term.feed("e\u{301}\x1b[48;2;17;34;51m界".as_bytes());
        let (frame, background) = term.frame_rich_with_background().unwrap();
        assert_eq!(background, Rgba::from_hex(0x080C14));
        assert_eq!((frame.cols, frame.rows), (8, 3));
        assert_eq!(frame.cells.len(), 8 * 3);

        let combined = frame.cell(0, 0).unwrap();
        assert_eq!(combined.ch, 'e');
        assert_eq!(
            combined.grapheme.codepoints().collect::<Vec<_>>(),
            vec!['e' as u32, 0x301]
        );
        assert_eq!(combined.wide, GhosttyCellWide::Narrow);
        assert_eq!(combined.bg, None);

        let expected_bg = Rgba::from_srgb8(17, 34, 51);
        let lead = frame.cell(1, 0).unwrap();
        assert_eq!(lead.ch, '界');
        assert_eq!(lead.grapheme.codepoints().collect::<Vec<_>>(), vec![0x754c]);
        assert_eq!(lead.wide, GhosttyCellWide::Wide);
        assert_eq!(lead.bg, Some(expected_bg));

        let tail = frame.cell(2, 0).unwrap();
        assert_eq!(tail.ch, ' ');
        assert!(tail.grapheme.is_empty());
        assert_eq!(tail.wide, GhosttyCellWide::SpacerTail);
        assert_eq!(
            tail.bg,
            Some(expected_bg),
            "spacer tails keep their physical cell fill"
        );

        let blank = frame.cell(3, 0).unwrap();
        assert_eq!(blank.ch, ' ');
        assert!(blank.grapheme.is_empty());
        assert_eq!(blank.wide, GhosttyCellWide::Narrow);
        assert_eq!(blank.bg, None);

        // The legacy frame API remains available and unchanged.
        let legacy = term.frame().unwrap();
        assert_eq!(legacy.cell(0, 0).unwrap().ch, 'e');
    }

    #[test]
    fn rich_frame_classifies_soft_wrap_spacer_head_and_wide_tail() {
        // Width 4: "abc界" puts a spacer-head at row 0 col 3 and the wide
        // glyph at row 1 cols 0-1.
        let mut term = GhosttyTerminal::new(4, 4).unwrap();
        term.feed("abc界".as_bytes());
        let frame = term.frame_rich_with_background().unwrap().0;

        let head = frame.cell(3, 0).unwrap();
        assert_eq!(head.ch, ' ');
        assert!(head.grapheme.is_empty());
        assert_eq!(head.wide, GhosttyCellWide::SpacerHead);

        let lead = frame.cell(0, 1).unwrap();
        assert_eq!(lead.ch, '界');
        assert_eq!(lead.grapheme.codepoints().collect::<Vec<_>>(), vec![0x754c]);
        assert_eq!(lead.wide, GhosttyCellWide::Wide);

        let tail = frame.cell(1, 1).unwrap();
        assert_eq!(tail.ch, ' ');
        assert!(tail.grapheme.is_empty());
        assert_eq!(tail.wide, GhosttyCellWide::SpacerTail);

        let blank = frame.cell(2, 1).unwrap();
        assert!(blank.grapheme.is_empty());
        assert_eq!(blank.wide, GhosttyCellWide::Narrow);
    }

    #[test]
    fn rich_frame_grapheme_limit_exceeded_fails_closed_and_recovers() {
        let mut term = GhosttyTerminal::new(4, 2).unwrap();
        term.feed(b"abc");
        let limit = zet_gpu::renderer::MAX_GHOSTTY_GRAPHEME_CODEPOINTS;
        term.fail_next_rich_grapheme_out_of_space();
        assert_eq!(
            term.frame_rich_with_background().unwrap_err(),
            GhosttyError::LimitExceeded {
                op: "ghostty_render_state_row_cells_get(graphemes_buf)",
                needed: limit + 1,
                limit,
            }
        );
        let frame = term.frame_rich_with_background().unwrap().0;
        assert_eq!(frame.cell(0, 0).unwrap().ch, 'a');
        assert_eq!(frame.cell(1, 0).unwrap().ch, 'b');
    }

    #[test]
    fn rich_frame_preserves_s2c7_resolved_colors_inverse_and_selection_contract() {
        let mut term = terminal();
        term.feed(b"\x1b[7;38;2;18;52;86;48;2;101;67;33mX\x1b[0mQ");
        let (frame, background) = term.frame_rich_with_background().unwrap();
        assert_eq!(background, Rgba::from_hex(0x080C14));
        let inverse = frame.cell(0, 0).unwrap();
        assert_eq!(inverse.ch, 'X');
        assert_eq!(inverse.fg, Rgba::from_srgb8(0x12, 0x34, 0x56));
        assert_eq!(inverse.bg, Some(Rgba::from_srgb8(0x65, 0x43, 0x21)));
        assert!(inverse.inverse);
        assert!(!inverse.selected);
        let normal = frame.cell(1, 0).unwrap();
        assert_eq!(normal.ch, 'Q');
        assert_eq!(normal.fg, Rgba::rgb(0.85, 0.85, 0.85));
        assert_eq!(normal.bg, None);
        assert!(!normal.inverse);

        term.select_all().unwrap();
        let selected_frame = term.frame_rich_with_background().unwrap().0;
        let selected = selected_frame.cell(0, 0).unwrap();
        assert!(selected.selected);
        assert_eq!(selected.fg, Rgba::from_hex(0x05080E));
        assert_eq!(selected.bg, Some(Rgba::from_hex(0x38D9FA)));
        assert!(
            !selected.inverse,
            "native selection is never composed as SGR inverse"
        );
    }

    #[test]
    fn cursor_shape_mapping_follows_pinned_header_enum_and_unknown_falls_back() {
        assert_eq!(
            cursor_shape_from_ghostty(GHOSTTY_CURSOR_STYLE_BAR),
            GhosttyCursorShape::Bar
        );
        assert_eq!(
            cursor_shape_from_ghostty(GHOSTTY_CURSOR_STYLE_BLOCK),
            GhosttyCursorShape::Block
        );
        assert_eq!(
            cursor_shape_from_ghostty(GHOSTTY_CURSOR_STYLE_UNDERLINE),
            GhosttyCursorShape::Underline
        );
        assert_eq!(
            cursor_shape_from_ghostty(GHOSTTY_CURSOR_STYLE_BLOCK_HOLLOW),
            GhosttyCursorShape::HollowBlock
        );
        for unknown in [-1, 4, 7, 99, i32::MIN, i32::MAX] {
            assert_eq!(
                cursor_shape_from_ghostty(unknown),
                GhosttyCursorShape::Block,
                "unknown GhosttyCursorStyle {unknown} must keep the solid block fallback"
            );
        }
    }

    #[test]
    fn rich_snapshot_transports_pinned_decscusr_shapes_with_default_reset() {
        let mut term = GhosttyTerminal::new(8, 3).unwrap();
        assert_eq!(
            term.frame_rich_snapshot_with_background().unwrap().2,
            GhosttyCursorShape::Block,
            "pinned default cursor style is block"
        );

        let cases = [
            (b"\x1b[1 q".as_slice(), GhosttyCursorShape::Block),
            (b"\x1b[2 q".as_slice(), GhosttyCursorShape::Block),
            (b"\x1b[3 q".as_slice(), GhosttyCursorShape::Underline),
            (b"\x1b[4 q".as_slice(), GhosttyCursorShape::Underline),
            (b"\x1b[5 q".as_slice(), GhosttyCursorShape::Bar),
            (b"\x1b[6 q".as_slice(), GhosttyCursorShape::Bar),
        ];
        for (bytes, expected) in cases {
            term.feed(bytes);
            let shape = term.frame_rich_snapshot_with_background().unwrap().2;
            assert_eq!(
                shape,
                expected,
                "DECSCUSR {:?} mapped incorrectly",
                String::from_utf8_lossy(bytes)
            );
        }

        term.feed(b"\x1b[0 q");
        assert_eq!(
            term.frame_rich_snapshot_with_background().unwrap().2,
            GhosttyCursorShape::Block,
            "DECSCUSR 0 restores the pinned default block style"
        );
        term.feed(b"\x1b[4 q");
        assert_eq!(
            term.frame_rich_snapshot_with_background().unwrap().2,
            GhosttyCursorShape::Underline
        );
        term.feed(b"\x1b[ q");
        assert_eq!(
            term.frame_rich_snapshot_with_background().unwrap().2,
            GhosttyCursorShape::Block,
            "parameterless DECSCUSR reset restores the pinned default block style"
        );
    }

    #[test]
    fn hollow_default_cursor_style_is_reported_and_reset_restores_it() {
        let mut term = GhosttyTerminal::new(8, 3).unwrap();
        let hollow: i32 = GHOSTTY_CURSOR_STYLE_BLOCK_HOLLOW;
        let result = unsafe {
            ghostty_terminal_set(
                term.term,
                TERMINAL_OPT_DEFAULT_CURSOR_STYLE,
                &hollow as *const i32 as *const c_void,
            )
        };
        assert_eq!(result, RESULT_SUCCESS);
        assert_eq!(
            term.frame_rich_snapshot_with_background().unwrap().2,
            GhosttyCursorShape::HollowBlock
        );

        term.feed(b"\x1b[2 q");
        assert_eq!(
            term.frame_rich_snapshot_with_background().unwrap().2,
            GhosttyCursorShape::Block
        );
        term.feed(b"\x1b[0 q");
        assert_eq!(
            term.frame_rich_snapshot_with_background().unwrap().2,
            GhosttyCursorShape::HollowBlock,
            "DECSCUSR reset restores the configured hollow default"
        );
    }

    #[test]
    fn rich_snapshot_shape_frame_and_background_share_one_snapshot_with_hidden_cursor() {
        let mut term = GhosttyTerminal::new(8, 3).unwrap();
        term.feed(b"\x1b]11;rgb:11/22/33\x1b\\\x1b[4 qHi");
        let (frame, background, shape) = term.frame_rich_snapshot_with_background().unwrap();
        assert_eq!(background, Rgba::from_hex(0x112233));
        assert_eq!(shape, GhosttyCursorShape::Underline);
        assert_eq!(frame.cell(0, 0).unwrap().ch, 'H');
        assert_eq!(frame.cell(1, 0).unwrap().ch, 'i');
        assert!(frame.cursor_visible);

        term.feed(b"\x1b[?25l");
        let (hidden, hidden_background, hidden_shape) =
            term.frame_rich_snapshot_with_background().unwrap();
        assert!(
            !hidden.cursor_visible,
            "hidden cursor state must stay hidden"
        );
        assert_eq!(hidden_background, background);
        assert_eq!(hidden_shape, GhosttyCursorShape::Underline);
    }

    #[test]
    fn rich_snapshot_normalizes_wide_tail_cursor_to_lead() {
        let mut term = GhosttyTerminal::new(8, 3).unwrap();
        term.feed("中".as_bytes());
        term.feed(b"\x1b[D");
        let frame = term.frame_rich_snapshot_with_background().unwrap().0;
        assert_eq!(frame.cursor_x, 0);
        assert!(frame.cursor_visible);
        assert_eq!(frame.cell(0, 0).unwrap().wide, GhosttyCellWide::Wide);
        assert_eq!(frame.cell(1, 0).unwrap().wide, GhosttyCellWide::SpacerTail);
    }

    #[test]
    fn rich_snapshot_scrolled_no_viewport_cursor_stays_hidden_and_keeps_shape() {
        let mut term = GhosttyTerminal::new(4, 2).unwrap();
        term.feed(b"\x1b[4 qa\r\nb\r\nc\r\nd\r\ne\r\nf");
        term.scroll_viewport(-4).unwrap();
        let (frame, _background, shape) = term.frame_rich_snapshot_with_background().unwrap();
        assert!(
            !frame.cursor_visible,
            "cursor outside the scrolled viewport must stay hidden"
        );
        assert_eq!(shape, GhosttyCursorShape::Underline);
    }

    #[test]
    fn rich_frame_cell_count_is_bounded_before_allocation() {
        assert_eq!(rich_frame_cell_count(10, 20).unwrap(), 200);
        assert_eq!(
            rich_frame_cell_count(0, 20).unwrap_err(),
            GhosttyError::InvalidFrame { cols: 0, rows: 20 }
        );
        let limit = zet_gpu::renderer::MAX_RENDERABLE_VIEWPORT_CELLS;
        assert_eq!(
            rich_frame_cell_count(1000, 1001).unwrap_err(),
            GhosttyError::LimitExceeded {
                op: "rich Ghostty frame",
                needed: 1_001_000,
                limit,
            }
        );
        assert_eq!(rich_frame_cell_count(1000, 1000).unwrap(), limit);
    }

    #[test]
    fn resolved_frame_tracks_osc4_palette_change_and_reset_for_content_backgrounds() {
        let mut term = terminal();
        term.feed(b"\x1b[31mA\x1b[48;5;1m\x1b[K");
        let default_red = Rgba::from_srgb8(0xCC, 0x66, 0x66);

        let frame = term.frame_with_background().unwrap().0;
        assert_eq!(frame.cell(0, 0).unwrap().fg, default_red);
        let blank = frame.cell(1, 0).unwrap();
        assert_eq!(blank.ch, ' ');
        assert_eq!(blank.bg, Some(default_red));
        assert_eq!(blank.fg, Rgba::rgb(0.85, 0.85, 0.85));
        assert!(!blank.inverse);

        term.feed(b"\x1b]4;1;rgb:12/34/56\x1b\\");
        let changed = Rgba::from_srgb8(0x12, 0x34, 0x56);
        let frame = term.frame_with_background().unwrap().0;
        assert_eq!(frame.cell(0, 0).unwrap().fg, changed);
        assert_eq!(frame.cell(1, 0).unwrap().bg, Some(changed));

        term.feed(b"\x1b]104;1\x1b\\");
        let frame = term.frame_with_background().unwrap().0;
        assert_eq!(frame.cell(0, 0).unwrap().fg, default_red);
        assert_eq!(frame.cell(1, 0).unwrap().bg, Some(default_red));

        term.feed(b"\x1b]4;1;rgb:aa/bb/cc\x1b\\");
        let frame = term.frame_with_background().unwrap().0;
        assert_eq!(
            frame.cell(0, 0).unwrap().fg,
            Rgba::from_srgb8(0xAA, 0xBB, 0xCC)
        );
        term.feed(b"\x1b]104\x1b\\");
        let frame = term.frame_with_background().unwrap().0;
        assert_eq!(frame.cell(0, 0).unwrap().fg, default_red);
        assert_eq!(frame.cell(1, 0).unwrap().bg, Some(default_red));
    }

    #[test]
    fn resolved_frame_global_reverse_swaps_defaults_with_unset_foreground_fallback() {
        let mut term = terminal();
        let fallback = Rgba::rgb(0.85, 0.85, 0.85);
        let theme_bg = Rgba::from_srgb8(0x08, 0x0C, 0x14);

        let (frame, background) = term.frame_with_background().unwrap();
        assert_eq!(background, theme_bg);
        assert_eq!(frame.cell(0, 0).unwrap().fg, fallback);

        term.feed(b"\x1b[?5h");
        let (frame, background) = term.frame_with_background().unwrap();
        assert_eq!(
            background, fallback,
            "global reverse draws the unset-foreground fallback as the default background"
        );
        assert_eq!(
            frame.cell(0, 0).unwrap().fg,
            theme_bg,
            "global reverse draws the configured default background as foreground"
        );
        assert_eq!(frame.cell(0, 0).unwrap().bg, None);

        term.feed(b"\x1b[?5l");
        let (frame, background) = term.frame_with_background().unwrap();
        assert_eq!(background, theme_bg);
        assert_eq!(frame.cell(0, 0).unwrap().fg, fallback);
    }

    #[test]
    fn resolved_frame_global_reverse_swaps_overrides_and_preserves_explicit_sgr_colors() {
        let mut term = terminal();
        term.feed(b"\x1b]10;rgb:aa/bb/cc\x1b\\\x1b]11;rgb:11/22/33\x1b\\");
        let default_fg = Rgba::from_srgb8(0xAA, 0xBB, 0xCC);
        let default_bg = Rgba::from_srgb8(0x11, 0x22, 0x33);
        let explicit_fg = Rgba::from_srgb8(0x12, 0x34, 0x56);
        let explicit_bg = Rgba::from_srgb8(0x65, 0x43, 0x21);

        term.feed(
            b"D\x1b[38;2;18;52;86mF\x1b[0;48;2;101;67;33mB\x1b[0;38;2;18;52;86;48;2;101;67;33mX\x1b[0;7mI\x1b[0;7;38;2;18;52;86;48;2;101;67;33mJ",
        );

        let assert_cells = |frame: &GhosttyFrame, drawing_fg: Rgba| {
            let cases = [
                (0usize, 'D', drawing_fg, None, false),
                (1, 'F', explicit_fg, None, false),
                (2, 'B', drawing_fg, Some(explicit_bg), false),
                (3, 'X', explicit_fg, Some(explicit_bg), false),
                (4, 'I', drawing_fg, None, true),
                (5, 'J', explicit_fg, Some(explicit_bg), true),
            ];
            for (x, ch, fg, bg, inverse) in cases {
                let cell = frame.cell(x, 0).unwrap();
                assert_eq!(cell.ch, ch);
                assert_eq!(cell.fg, fg, "cell {x} fg");
                assert_eq!(cell.bg, bg, "cell {x} bg");
                assert_eq!(cell.inverse, inverse, "cell {x} inverse");
            }
        };

        let (frame, background) = term.frame_with_background().unwrap();
        assert_eq!(background, default_bg);
        assert_cells(&frame, default_fg);

        term.feed(b"\x1b[?5h");
        let (frame, background) = term.frame_with_background().unwrap();
        assert_eq!(
            background, default_fg,
            "global reverse swaps default background with effective foreground"
        );
        assert_cells(&frame, default_bg);

        term.feed(b"\x1b[?5l");
        let (frame, background) = term.frame_with_background().unwrap();
        assert_eq!(background, default_bg);
        assert_cells(&frame, default_fg);
    }

    #[test]
    fn resolved_frame_fallback_keeps_osc10_and_osc110_unset_semantics() {
        let mut term = terminal();
        let fallback = Rgba::rgb(0.85, 0.85, 0.85);
        let (frame, background) = term.frame_with_background().unwrap();
        assert_eq!(background, Rgba::from_hex(0x080C14));
        assert_eq!(frame.cell(0, 0).unwrap().fg, fallback);
        assert_eq!(frame.cell(0, 0).unwrap().bg, None);
        assert!(term.take_replies().is_empty());

        term.feed(b"\x1b]10;?\x1b\\");
        assert!(term.take_replies().is_empty());
        let frame = term.frame_with_background().unwrap().0;
        assert_eq!(frame.cell(0, 0).unwrap().fg, fallback);
        assert!(
            term.take_replies().is_empty(),
            "frame reads must not answer an unset OSC 10 query"
        );

        term.feed(b"\x1b]10;rgb:aa/bb/cc\x1b\\");
        let frame = term.frame_with_background().unwrap().0;
        assert_eq!(
            frame.cell(0, 0).unwrap().fg,
            Rgba::from_srgb8(0xAA, 0xBB, 0xCC)
        );
        assert!(term.take_replies().is_empty());

        term.feed(b"\x1b]110\x1b\\");
        assert!(term.take_replies().is_empty());
        let frame = term.frame_with_background().unwrap().0;
        assert_eq!(frame.cell(0, 0).unwrap().fg, fallback);
        assert!(
            term.take_replies().is_empty(),
            "reset and frame reads must not synthesize a reply"
        );
        term.feed(b"\x1b]10;?\x1b\\");
        assert!(
            term.take_replies().is_empty(),
            "foreground remains unset after OSC 110"
        );
    }

    #[test]
    fn resolved_frame_preserves_explicit_sgr_inverse_matrix_without_swapping_colors() {
        let mut term = terminal();
        term.feed(b"\x1b]10;rgb:aa/bb/cc\x1b\\\x1b]11;rgb:11/22/33\x1b\\");
        let default_fg = Rgba::from_srgb8(0xAA, 0xBB, 0xCC);
        let default_bg = Rgba::from_srgb8(0x11, 0x22, 0x33);
        let fg = Rgba::from_srgb8(0x12, 0x34, 0x56);
        let bg = Rgba::from_srgb8(0x65, 0x43, 0x21);

        term.feed(
            b"D\x1b[7mI\x1b[38;2;18;52;86mF\x1b[0;7;48;2;101;67;33mB\x1b[0;7;38;2;18;52;86;48;2;101;67;33mX\x1b[0;38;2;18;52;86;48;2;101;67;33mN",
        );
        let (frame, background) = term.frame_with_background().unwrap();
        assert_eq!(background, default_bg);

        let cases = [
            (0usize, 'D', default_fg, None, false),
            (1, 'I', default_fg, None, true),
            (2, 'F', fg, None, true),
            (3, 'B', default_fg, Some(bg), true),
            (4, 'X', fg, Some(bg), true),
            (5, 'N', fg, Some(bg), false),
        ];
        for (x, ch, expected_fg, expected_bg, inverse) in cases {
            let cell = frame.cell(x, 0).unwrap();
            assert_eq!(cell.ch, ch);
            assert_eq!(cell.fg, expected_fg, "cell {x} fg");
            assert_eq!(cell.bg, expected_bg, "cell {x} bg");
            assert_eq!(cell.inverse, inverse, "cell {x} inverse");
        }
    }

    #[test]
    fn resolved_frame_native_selection_is_not_sgr_inverse() {
        let mut term = terminal();
        term.feed(b"\x1b[7;38;2;18;52;86;48;2;101;67;33mQ");
        term.select_all().unwrap();
        let (frame, _) = term.frame_with_background().unwrap();
        let cell = frame.cell(0, 0).unwrap();
        assert_eq!(cell.ch, 'Q');
        assert!(cell.selected);
        assert_eq!(cell.fg, Rgba::from_hex(0x05080E));
        assert_eq!(cell.bg, Some(Rgba::from_hex(0x38D9FA)));
        assert!(
            !cell.inverse,
            "native selection must not be composed as SGR inverse"
        );
    }

    #[test]
    fn resolved_frame_propagates_non_no_value_ffi_failures_and_recovers() {
        let mut term = terminal();
        let good_background = Rgba::from_srgb8(0x08, 0x0C, 0x14);

        let failures = [
            (
                "foreground",
                "ghostty_terminal_get(color_foreground)",
                GhosttyTerminal::fail_next_terminal_foreground as fn(&GhosttyTerminal),
            ),
            (
                "background",
                "ghostty_terminal_get(color_background)",
                GhosttyTerminal::fail_next_terminal_background,
            ),
            (
                "reverse mode",
                "ghostty_terminal_get(mode)",
                GhosttyTerminal::fail_next_mode_query,
            ),
            (
                "row cell fg",
                "ghostty_render_state_row_cells_get(fg_color)",
                GhosttyTerminal::fail_next_row_cell_fg_color,
            ),
            (
                "row cell bg",
                "ghostty_render_state_row_cells_get(bg_color)",
                GhosttyTerminal::fail_next_row_cell_bg_color,
            ),
        ];
        for (label, expected_op, fail) in failures {
            fail(&term);
            assert_eq!(
                term.frame_with_background().unwrap_err(),
                GhosttyError::Result {
                    op: expected_op,
                    code: -2,
                },
                "{label} must propagate the non-NO_VALUE FFI failure"
            );
            let (frame, background) = term.frame_with_background().unwrap();
            assert_eq!((frame.cols, frame.rows), (80, 24), "{label} recovery");
            assert_eq!(background, good_background, "{label} recovery");
        }
    }

    #[test]
    fn legacy_frame_skips_resolved_defaults_and_row_cell_getters() {
        let mut term = terminal();
        term.feed(b"\x1b[31mA");
        let legacy_local_red = Rgba::rgb(0.8, 0.0, 0.0);
        let resolved_red = Rgba::from_srgb8(0xCC, 0x66, 0x66);
        let expected_errors = [
            (
                "foreground",
                "ghostty_terminal_get(color_foreground)",
                GhosttyTerminal::fail_next_terminal_foreground as fn(&GhosttyTerminal),
            ),
            (
                "background",
                "ghostty_terminal_get(color_background)",
                GhosttyTerminal::fail_next_terminal_background,
            ),
            (
                "reverse mode",
                "ghostty_terminal_get(mode)",
                GhosttyTerminal::fail_next_mode_query,
            ),
            (
                "row cell fg",
                "ghostty_render_state_row_cells_get(fg_color)",
                GhosttyTerminal::fail_next_row_cell_fg_color,
            ),
            (
                "row cell bg",
                "ghostty_render_state_row_cells_get(bg_color)",
                GhosttyTerminal::fail_next_row_cell_bg_color,
            ),
        ];
        for (label, expected_op, fail) in expected_errors {
            fail(&term);

            let legacy = term.frame().unwrap();
            let legacy_cell = legacy.cell(0, 0).unwrap();
            assert_eq!(legacy_cell.ch, 'A', "{label} legacy frame");
            assert_eq!(
                legacy_cell.fg, legacy_local_red,
                "{label} legacy decode must keep the local palette path"
            );

            assert_eq!(
                term.frame_with_background().unwrap_err(),
                GhosttyError::Result {
                    op: expected_op,
                    code: -2,
                },
                "{label} resolved path must still use the new getter"
            );
            let resolved = term.frame_with_background().unwrap().0;
            assert_eq!(
                resolved.cell(0, 0).unwrap().fg,
                resolved_red,
                "{label} resolved decode recovers with Ghostty's actual palette"
            );
        }
    }

    /// No reply is invented for ordinary output.
    #[test]
    fn plain_output_produces_no_replies() {
        let mut term = terminal();
        term.feed(b"hello");
        assert!(term.take_replies().is_empty());
    }

    /// Cleanup runs for engines that were used and for ones that were not.
    #[test]
    fn drop_is_safe_and_repeatable() {
        for _ in 0..32 {
            let mut term = GhosttyTerminal::new(4, 2).unwrap();
            term.feed(b"\x1b[c");
            let _ = term.take_replies();
            drop(term);
        }
    }

    use winit::keyboard::{KeyCode, ModifiersState, NativeKeyCode, PhysicalKey};

    fn encode_outcome(
        term: &mut GhosttyTerminal,
        physical: PhysicalKey,
        text: Option<&str>,
        pressed: bool,
        repeat: bool,
        mods: ModifiersState,
    ) -> Result<KeyEncodeOutcome, GhosttyError> {
        term.encode_key(&physical, text, pressed, repeat, &mods)
    }

    fn encode_bytes(
        term: &mut GhosttyTerminal,
        physical: PhysicalKey,
        text: Option<&str>,
        mods: ModifiersState,
    ) -> Vec<u8> {
        match encode_outcome(term, physical, text, true, false, mods).unwrap() {
            KeyEncodeOutcome::Encoded(bytes) => bytes,
            KeyEncodeOutcome::NoOutput => Vec::new(),
        }
    }

    fn assert_map(code: KeyCode, expected: i32) {
        assert_eq!(
            map_physical_key(&PhysicalKey::Code(code)),
            expected,
            "map {code:?}"
        );
    }

    #[test]
    fn physical_key_mapping_covers_direct_pinned_codes() {
        assert_map(KeyCode::Backquote, 1);
        assert_map(KeyCode::Backslash, 2);
        assert_map(KeyCode::BracketLeft, 3);
        assert_map(KeyCode::BracketRight, 4);
        assert_map(KeyCode::Comma, 5);
        assert_map(KeyCode::Digit0, 6);
        assert_map(KeyCode::Digit1, 7);
        assert_map(KeyCode::Digit2, 8);
        assert_map(KeyCode::Digit3, 9);
        assert_map(KeyCode::Digit4, 10);
        assert_map(KeyCode::Digit5, 11);
        assert_map(KeyCode::Digit6, 12);
        assert_map(KeyCode::Digit7, 13);
        assert_map(KeyCode::Digit8, 14);
        assert_map(KeyCode::Digit9, 15);
        assert_map(KeyCode::Equal, 16);
        assert_map(KeyCode::IntlBackslash, 17);
        assert_map(KeyCode::IntlRo, 18);
        assert_map(KeyCode::IntlYen, 19);
        assert_map(KeyCode::KeyA, 20);
        assert_map(KeyCode::KeyB, 21);
        assert_map(KeyCode::KeyC, 22);
        assert_map(KeyCode::KeyD, 23);
        assert_map(KeyCode::KeyE, 24);
        assert_map(KeyCode::KeyF, 25);
        assert_map(KeyCode::KeyG, 26);
        assert_map(KeyCode::KeyH, 27);
        assert_map(KeyCode::KeyI, 28);
        assert_map(KeyCode::KeyJ, 29);
        assert_map(KeyCode::KeyK, 30);
        assert_map(KeyCode::KeyL, 31);
        assert_map(KeyCode::KeyM, 32);
        assert_map(KeyCode::KeyN, 33);
        assert_map(KeyCode::KeyO, 34);
        assert_map(KeyCode::KeyP, 35);
        assert_map(KeyCode::KeyQ, 36);
        assert_map(KeyCode::KeyR, 37);
        assert_map(KeyCode::KeyS, 38);
        assert_map(KeyCode::KeyT, 39);
        assert_map(KeyCode::KeyU, 40);
        assert_map(KeyCode::KeyV, 41);
        assert_map(KeyCode::KeyW, 42);
        assert_map(KeyCode::KeyX, 43);
        assert_map(KeyCode::KeyY, 44);
        assert_map(KeyCode::KeyZ, 45);
        assert_map(KeyCode::Minus, 46);
        assert_map(KeyCode::Period, 47);
        assert_map(KeyCode::Quote, 48);
        assert_map(KeyCode::Semicolon, 49);
        assert_map(KeyCode::Slash, 50);
        assert_map(KeyCode::AltLeft, 51);
        assert_map(KeyCode::AltRight, 52);
        assert_map(KeyCode::Backspace, 53);
        assert_map(KeyCode::CapsLock, 54);
        assert_map(KeyCode::ContextMenu, 55);
        assert_map(KeyCode::ControlLeft, 56);
        assert_map(KeyCode::ControlRight, 57);
        assert_map(KeyCode::Enter, 58);
        assert_map(KeyCode::SuperLeft, 59);
        assert_map(KeyCode::SuperRight, 60);
        assert_map(KeyCode::ShiftLeft, 61);
        assert_map(KeyCode::ShiftRight, 62);
        assert_map(KeyCode::Space, 63);
        assert_map(KeyCode::Tab, 64);
        assert_map(KeyCode::Convert, 65);
        assert_map(KeyCode::KanaMode, 66);
        assert_map(KeyCode::NonConvert, 67);
        assert_map(KeyCode::Delete, 68);
        assert_map(KeyCode::End, 69);
        assert_map(KeyCode::Help, 70);
        assert_map(KeyCode::Home, 71);
        assert_map(KeyCode::Insert, 72);
        assert_map(KeyCode::PageDown, 73);
        assert_map(KeyCode::PageUp, 74);
        assert_map(KeyCode::ArrowDown, 75);
        assert_map(KeyCode::ArrowLeft, 76);
        assert_map(KeyCode::ArrowRight, 77);
        assert_map(KeyCode::ArrowUp, 78);
        assert_map(KeyCode::NumLock, 79);
        assert_map(KeyCode::Numpad0, 80);
        assert_map(KeyCode::Numpad1, 81);
        assert_map(KeyCode::Numpad2, 82);
        assert_map(KeyCode::Numpad3, 83);
        assert_map(KeyCode::Numpad4, 84);
        assert_map(KeyCode::Numpad5, 85);
        assert_map(KeyCode::Numpad6, 86);
        assert_map(KeyCode::Numpad7, 87);
        assert_map(KeyCode::Numpad8, 88);
        assert_map(KeyCode::Numpad9, 89);
        assert_map(KeyCode::NumpadAdd, 90);
        assert_map(KeyCode::NumpadBackspace, 91);
        assert_map(KeyCode::NumpadClear, 92);
        assert_map(KeyCode::NumpadClearEntry, 93);
        assert_map(KeyCode::NumpadComma, 94);
        assert_map(KeyCode::NumpadDecimal, 95);
        assert_map(KeyCode::NumpadDivide, 96);
        assert_map(KeyCode::NumpadEnter, 97);
        assert_map(KeyCode::NumpadEqual, 98);
        assert_map(KeyCode::NumpadMemoryAdd, 99);
        assert_map(KeyCode::NumpadMemoryClear, 100);
        assert_map(KeyCode::NumpadMemoryRecall, 101);
        assert_map(KeyCode::NumpadMemoryStore, 102);
        assert_map(KeyCode::NumpadMemorySubtract, 103);
        assert_map(KeyCode::NumpadMultiply, 104);
        assert_map(KeyCode::NumpadParenLeft, 105);
        assert_map(KeyCode::NumpadParenRight, 106);
        assert_map(KeyCode::NumpadSubtract, 107);
        assert_map(KeyCode::Escape, 120);
        assert_map(KeyCode::F1, 121);
        assert_map(KeyCode::F2, 122);
        assert_map(KeyCode::F3, 123);
        assert_map(KeyCode::F4, 124);
        assert_map(KeyCode::F5, 125);
        assert_map(KeyCode::F6, 126);
        assert_map(KeyCode::F7, 127);
        assert_map(KeyCode::F8, 128);
        assert_map(KeyCode::F9, 129);
        assert_map(KeyCode::F10, 130);
        assert_map(KeyCode::F11, 131);
        assert_map(KeyCode::F12, 132);
        assert_map(KeyCode::F13, 133);
        assert_map(KeyCode::F14, 134);
        assert_map(KeyCode::F15, 135);
        assert_map(KeyCode::F16, 136);
        assert_map(KeyCode::F17, 137);
        assert_map(KeyCode::F18, 138);
        assert_map(KeyCode::F19, 139);
        assert_map(KeyCode::F20, 140);
        assert_map(KeyCode::F21, 141);
        assert_map(KeyCode::F22, 142);
        assert_map(KeyCode::F23, 143);
        assert_map(KeyCode::F24, 144);
        assert_map(KeyCode::F25, 145);
        assert_map(KeyCode::Fn, 146);
        assert_map(KeyCode::FnLock, 147);
        assert_map(KeyCode::PrintScreen, 148);
        assert_map(KeyCode::ScrollLock, 149);
        assert_map(KeyCode::Pause, 150);
        assert_map(KeyCode::BrowserBack, 151);
        assert_map(KeyCode::BrowserFavorites, 152);
        assert_map(KeyCode::BrowserForward, 153);
        assert_map(KeyCode::BrowserHome, 154);
        assert_map(KeyCode::BrowserRefresh, 155);
        assert_map(KeyCode::BrowserSearch, 156);
        assert_map(KeyCode::BrowserStop, 157);
        assert_map(KeyCode::Eject, 158);
        assert_map(KeyCode::LaunchApp1, 159);
        assert_map(KeyCode::LaunchApp2, 160);
        assert_map(KeyCode::LaunchMail, 161);
        assert_map(KeyCode::MediaPlayPause, 162);
        assert_map(KeyCode::MediaSelect, 163);
        assert_map(KeyCode::MediaStop, 164);
        assert_map(KeyCode::MediaTrackNext, 165);
        assert_map(KeyCode::MediaTrackPrevious, 166);
        assert_map(KeyCode::Power, 167);
        assert_map(KeyCode::Sleep, 168);
        assert_map(KeyCode::AudioVolumeDown, 169);
        assert_map(KeyCode::AudioVolumeMute, 170);
        assert_map(KeyCode::AudioVolumeUp, 171);
        assert_map(KeyCode::WakeUp, 172);
        assert_map(KeyCode::Copy, 173);
        assert_map(KeyCode::Cut, 174);
        assert_map(KeyCode::Paste, 175);
    }

    #[test]
    fn unmapped_or_unknown_physical_keys_are_unidentified() {
        for code in [
            KeyCode::NumpadHash,
            KeyCode::NumpadStar,
            KeyCode::Lang1,
            KeyCode::Lang2,
            KeyCode::Lang3,
            KeyCode::Lang4,
            KeyCode::Lang5,
            KeyCode::Hiragana,
            KeyCode::Katakana,
            KeyCode::Meta,
            KeyCode::Hyper,
            KeyCode::Turbo,
            KeyCode::Abort,
            KeyCode::Resume,
            KeyCode::Suspend,
            KeyCode::Again,
            KeyCode::Find,
            KeyCode::Open,
            KeyCode::Props,
            KeyCode::Select,
            KeyCode::Undo,
            KeyCode::F26,
            KeyCode::F35,
        ] {
            assert_map(code, GHOSTTY_KEY_UNIDENTIFIED);
        }
        assert_eq!(
            map_physical_key(&PhysicalKey::Unidentified(NativeKeyCode::Xkb(7))),
            GHOSTTY_KEY_UNIDENTIFIED
        );
    }

    #[test]
    fn exact_keyboard_protocol_bytes() {
        let mut term = terminal();
        let empty = ModifiersState::empty();
        let code = |c| PhysicalKey::Code(c);

        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::ArrowUp), None, empty),
            vec![0x1b, b'[', b'A']
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::F1), None, empty),
            vec![0x1b, b'O', b'P']
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::PageUp), None, empty),
            vec![0x1b, b'[', b'5', b'~']
        );
        // F13/F25 and keypad keys are mapped by physical identity.
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::F13), None, empty),
            vec![0x1b, b'[', b'2', b'5', b'~']
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::F25), None, empty),
            vec![0x1b, b'[', b'4', b'6', b'~']
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::Numpad5), Some("5"), empty),
            b"5".to_vec()
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::NumpadEnter), None, empty),
            b"\r".to_vec()
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::NumpadAdd), None, empty),
            b"+".to_vec()
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::NumpadMultiply), None, empty),
            b"*".to_vec()
        );
    }

    #[test]
    fn modifiers_repeat_release_unicode_enter_and_control_bytes() {
        let mut term = terminal();
        let empty = ModifiersState::empty();
        let code = |c| PhysicalKey::Code(c);

        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::KeyA), Some("a"), empty),
            b"a".to_vec()
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::KeyA), Some("é"), empty),
            "é".as_bytes().to_vec()
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::Enter), Some("\r"), empty),
            b"\r".to_vec()
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::Tab), Some("\t"), empty),
            b"\t".to_vec()
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::Backspace), Some("\x7f"), empty),
            vec![0x7f]
        );
        // C0/DEL text is dropped per the pinned header; Ctrl+C still encodes
        // from physical key + modifiers instead of taking a C0 text path.
        assert_eq!(
            encode_bytes(
                &mut term,
                code(KeyCode::KeyC),
                Some("c"),
                ModifiersState::CONTROL
            ),
            vec![0x03]
        );
        assert_eq!(
            encode_bytes(
                &mut term,
                code(KeyCode::KeyC),
                Some("\x03"),
                ModifiersState::CONTROL
            ),
            vec![0x03]
        );
        assert_eq!(
            encode_bytes(
                &mut term,
                code(KeyCode::KeyC),
                None,
                ModifiersState::CONTROL
            ),
            vec![0x03]
        );
        assert_eq!(
            encode_bytes(
                &mut term,
                code(KeyCode::KeyA),
                Some("a"),
                ModifiersState::ALT
            ),
            vec![0x1b, b'a']
        );
        assert_eq!(
            encode_bytes(
                &mut term,
                code(KeyCode::ArrowUp),
                None,
                ModifiersState::SHIFT
            ),
            vec![0x1b, b'[', b'1', b';', b'2', b'A']
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::Tab), None, ModifiersState::SHIFT),
            vec![0x1b, b'[', b'Z']
        );
        // Unknown physical key: valid Unicode only, never logical fallback.
        let unknown = PhysicalKey::Unidentified(NativeKeyCode::Unidentified);
        assert_eq!(
            encode_bytes(&mut term, unknown, Some("é"), empty),
            "é".as_bytes().to_vec()
        );
        assert!(encode_bytes(&mut term, unknown, None, empty).is_empty());
        assert!(encode_bytes(&mut term, unknown, Some("\r"), empty).is_empty());
        assert!(encode_bytes(&mut term, unknown, Some("\x7f"), empty).is_empty());

        // Action/repeat are forwarded; release produces no bytes in legacy mode.
        let press = encode_outcome(
            &mut term,
            code(KeyCode::KeyA),
            Some("a"),
            true,
            false,
            empty,
        )
        .unwrap();
        assert_eq!(press, KeyEncodeOutcome::Encoded(b"a".to_vec()));
        let repeat =
            encode_outcome(&mut term, code(KeyCode::KeyA), Some("a"), true, true, empty).unwrap();
        assert_eq!(repeat, KeyEncodeOutcome::Encoded(b"a".to_vec()));
        let release = encode_outcome(
            &mut term,
            code(KeyCode::KeyA),
            Some("a"),
            false,
            false,
            empty,
        )
        .unwrap();
        assert_eq!(release, KeyEncodeOutcome::NoOutput);
    }

    #[test]
    fn valid_key_text_filters_c0_and_del_without_copying() {
        assert_eq!(valid_key_text(Some("a")), Some("a"));
        assert_eq!(valid_key_text(Some("é")), Some("é"));
        assert_eq!(valid_key_text(Some("")), None);
        assert_eq!(valid_key_text(None), None);
        assert_eq!(valid_key_text(Some("\r")), None);
        assert_eq!(valid_key_text(Some("\t")), None);
        assert_eq!(valid_key_text(Some("\x1b[201~")), None);
        assert_eq!(valid_key_text(Some("\x7f")), None);
    }

    #[test]
    fn valid_key_text_filters_pua_function_key_range_at_inclusive_boundaries() {
        // Pinned key/event.h: U+F700-U+F8FF is macOS PUA function-key text.
        assert_eq!(valid_key_text(Some("\u{f6ff}")), Some("\u{f6ff}"));
        assert_eq!(valid_key_text(Some("\u{f700}")), None);
        assert_eq!(valid_key_text(Some("\u{f8ff}")), None);
        assert_eq!(valid_key_text(Some("\u{f900}")), Some("\u{f900}"));
        // Any string containing a PUA code unit is rejected as a whole.
        assert_eq!(valid_key_text(Some("a\u{f700}b")), None);
        assert_eq!(valid_key_text(Some("é\u{f8ff}✓")), None);
        // Ordinary Unicode outside the range stays valid.
        for text in ["é", "✓", "漢字", "🙂", "\u{f6ff}", "\u{f900}"] {
            assert_eq!(valid_key_text(Some(text)), Some(text), "{text:?}");
        }
    }

    #[test]
    fn negotiated_terminal_modes_change_encoding() {
        let mut term = terminal();
        let empty = ModifiersState::empty();
        let up = PhysicalKey::Code(KeyCode::ArrowUp);

        assert!(!term.mode_enabled(1, false).unwrap());
        assert_eq!(
            encode_bytes(&mut term, up, None, empty),
            vec![0x1b, b'[', b'A']
        );
        term.feed(b"\x1b[?1h");
        assert!(term.mode_enabled(1, false).unwrap());
        assert_eq!(
            encode_bytes(&mut term, up, None, empty),
            vec![0x1b, b'O', b'A']
        );
        term.feed(b"\x1b[?1l");
        assert_eq!(
            encode_bytes(&mut term, up, None, empty),
            vec![0x1b, b'[', b'A']
        );

        let backspace = PhysicalKey::Code(KeyCode::Backspace);
        assert_eq!(encode_bytes(&mut term, backspace, None, empty), vec![0x7f]);
        term.feed(b"\x1b[?67h");
        assert!(term.mode_enabled(67, false).unwrap());
        assert_eq!(encode_bytes(&mut term, backspace, None, empty), vec![0x08]);
        term.feed(b"\x1b[?67l");
        assert_eq!(encode_bytes(&mut term, backspace, None, empty), vec![0x7f]);

        assert!(!term.mode_enabled(2004, false).unwrap());
        term.feed(b"\x1b[?2004h");
        assert!(term.mode_enabled(2004, false).unwrap());
        assert!(term.try_bracketed_paste_mode().unwrap());

        // Kitty keyboard protocol flags from the terminal state.
        term.feed(b"\x1b[>3u");
        let arrow = PhysicalKey::Code(KeyCode::ArrowUp);
        assert_eq!(
            encode_outcome(&mut term, arrow, None, true, false, empty).unwrap(),
            KeyEncodeOutcome::Encoded(vec![0x1b, b'[', b'1', b';', b'1', b':', b'1', b'A'])
        );
        assert_eq!(
            encode_outcome(&mut term, arrow, None, true, true, empty).unwrap(),
            KeyEncodeOutcome::Encoded(vec![0x1b, b'[', b'1', b';', b'1', b':', b'2', b'A'])
        );
        assert_eq!(
            encode_outcome(&mut term, arrow, None, false, false, empty).unwrap(),
            KeyEncodeOutcome::Encoded(vec![0x1b, b'[', b'1', b';', b'1', b':', b'3', b'A'])
        );
        assert_eq!(
            encode_bytes(&mut term, PhysicalKey::Code(KeyCode::F13), None, empty),
            vec![0x1b, b'[', b'5', b'7', b'3', b'7', b'6', b'u']
        );
    }

    #[test]
    fn paste_encoding_frames_sanitizes_and_preserves_multiline_rules() {
        let term = terminal();

        assert_eq!(
            term.paste_encode("one\ntwo", false).unwrap(),
            vec![b'o', b'n', b'e', b'\r', b't', b'w', b'o']
        );
        assert_eq!(
            term.paste_encode("one\ntwo", true).unwrap(),
            vec![
                0x1b, b'[', b'2', b'0', b'0', b'~', b'o', b'n', b'e', b'\n', b't', b'w', b'o',
                0x1b, b'[', b'2', b'0', b'1', b'~'
            ]
        );

        // Exact input: a NUL b ESC DEL c BEL BS TAB LF CR d
        let controls = "a\0b\x1b\x7fc\x07\x08\t\n\rd";
        assert_eq!(controls.len(), 12);
        assert_eq!(
            term.paste_encode(controls, false).unwrap(),
            vec![b'a', b' ', b'b', b' ', b' ', b'c', 0x07, b' ', b'\t', b'\r', b'\r', b'd']
        );
        assert_eq!(
            term.paste_encode(controls, true).unwrap(),
            vec![
                0x1b, b'[', b'2', b'0', b'0', b'~', b'a', b' ', b'b', b' ', b' ', b'c', 0x07, b' ',
                b'\t', b'\n', b'\r', b'd', 0x1b, b'[', b'2', b'0', b'1', b'~'
            ]
        );

        let terminator = "a\x1b[201~b";
        assert_eq!(
            term.paste_encode(terminator, false).unwrap(),
            vec![b'a', b' ', b'[', b'2', b'0', b'1', b'~', b'b']
        );
        let framed = term.paste_encode(terminator, true).unwrap();
        assert_eq!(
            framed,
            vec![
                0x1b, b'[', b'2', b'0', b'0', b'~', b'a', b' ', b'[', b'2', b'0', b'1', b'~', b'b',
                0x1b, b'[', b'2', b'0', b'1', b'~'
            ]
        );
        assert!(term.paste_encode("", false).unwrap().is_empty());
        assert_eq!(
            term.paste_encode("", true).unwrap(),
            vec![0x1b, b'[', b'2', b'0', b'0', b'~', 0x1b, b'[', b'2', b'0', b'1', b'~']
        );
    }

    #[test]
    fn paste_and_mode_query_failure_seams_are_fail_closed() {
        let term = terminal();

        term.fail_next_paste_encode();
        let err = term.paste_encode("a", false).unwrap_err();
        assert!(
            matches!(
                err,
                GhosttyError::Result {
                    op: "ghostty_paste_encode",
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(term.paste_encode("a", false).unwrap(), b"a".to_vec());

        term.fail_next_mode_query();
        assert!(term.try_bracketed_paste_mode().is_err());
        assert!(!term.bracketed_paste_mode());
        assert!(!term.try_bracketed_paste_mode().unwrap());
    }

    #[test]
    fn key_event_raii_frees_exactly_once_on_success_and_failure() {
        let mut term = terminal();
        let up = PhysicalKey::Code(KeyCode::ArrowUp);
        let empty = ModifiersState::empty();

        KEY_EVENT_FREES.with(|count| count.set(0));
        assert_eq!(
            encode_outcome(&mut term, up, None, true, false, empty).unwrap(),
            KeyEncodeOutcome::Encoded(vec![0x1b, b'[', b'A'])
        );
        assert_eq!(KEY_EVENT_FREES.with(|c| c.get()), 1);

        term.fail_next_key_after_new();
        let err = encode_outcome(&mut term, up, None, true, false, empty).unwrap_err();
        assert!(
            matches!(
                err,
                GhosttyError::Result {
                    op: "ghostty_key_event_set_key",
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(KEY_EVENT_FREES.with(|c| c.get()), 2);
    }

    fn mouse_geom() -> MouseGeometry {
        MouseGeometry::from_cell_viewport(0, 0, 80, 24, 10, 20).unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_mouse_result(
        term: &mut GhosttyTerminal,
        action: MouseAction,
        button: Option<MouseButton>,
        mods: ModifiersState,
        x: f64,
        y: f64,
        geometry: MouseGeometry,
        any_button_pressed: bool,
    ) -> Result<Option<Vec<u8>>, GhosttyError> {
        term.encode_mouse(MouseInput {
            action,
            button,
            mods,
            x,
            y,
            geometry,
            any_button_pressed,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_mouse_bytes(
        term: &mut GhosttyTerminal,
        geom: MouseGeometry,
        action: MouseAction,
        button: Option<MouseButton>,
        mods: ModifiersState,
        x: f64,
        y: f64,
        any_button_pressed: bool,
    ) -> Option<Vec<u8>> {
        encode_mouse_result(term, action, button, mods, x, y, geom, any_button_pressed).unwrap()
    }

    #[test]
    fn mouse_geometry_layouts_match_pinned_header() {
        assert_eq!(std::mem::size_of::<GhosttyMouseEncoderSize>(), 40);
        assert_eq!(std::mem::align_of::<GhosttyMouseEncoderSize>(), 8);
        assert_eq!(std::mem::size_of::<GhosttyMousePosition>(), 8);
        assert_eq!(std::mem::align_of::<GhosttyMousePosition>(), 4);
        assert!(MouseGeometry::from_cell_viewport(0, 0, 0, 24, 10, 20).is_none());
        assert!(MouseGeometry::from_cell_viewport(0, 0, 80, 0, 10, 20).is_none());
        assert!(MouseGeometry::from_cell_viewport(0, 0, 80, 24, 0, 20).is_none());
        assert!(MouseGeometry::from_cell_viewport(0, 0, 80, 24, 10, 0).is_none());
        assert!(MouseGeometry::from_cell_viewport(u32::MAX, 0, 80, 24, 10, 20).is_none());
    }

    #[test]
    fn mouse_tracking_modes_and_sgr_protocol_bytes_are_exact() {
        let mut term = terminal();
        let geom = mouse_geom();
        let empty = ModifiersState::empty();
        let press = |t: &mut GhosttyTerminal, b, x, y, any| {
            encode_mouse_bytes(t, geom, MouseAction::Press, Some(b), empty, x, y, any)
        };
        let release = |t: &mut GhosttyTerminal, b, x, y| {
            encode_mouse_bytes(t, geom, MouseAction::Release, Some(b), empty, x, y, false)
        };

        // Disabled: no output for any action/button.
        assert_eq!(press(&mut term, MouseButton::Left, 0.0, 0.0, true), None);
        assert_eq!(release(&mut term, MouseButton::Left, 0.0, 0.0), None);
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Motion,
                None,
                empty,
                0.0,
                0.0,
                false
            ),
            None
        );

        // Normal (1000) + SGR (1006).
        term.feed(b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(
            press(&mut term, MouseButton::Left, 0.0, 0.0, true),
            Some(b"\x1b[<0;1;1M".to_vec())
        );
        assert_eq!(
            release(&mut term, MouseButton::Left, 0.0, 0.0),
            Some(b"\x1b[<0;1;1m".to_vec())
        );
        assert_eq!(
            press(&mut term, MouseButton::Middle, 0.0, 0.0, true),
            Some(b"\x1b[<1;1;1M".to_vec())
        );
        assert_eq!(
            release(&mut term, MouseButton::Right, 10.0, 20.0),
            Some(b"\x1b[<2;2;2m".to_vec())
        );
        assert_eq!(
            press(&mut term, MouseButton::Four, 0.0, 0.0, true),
            Some(b"\x1b[<64;1;1M".to_vec())
        );
        assert_eq!(
            press(&mut term, MouseButton::Five, 0.0, 0.0, true),
            Some(b"\x1b[<65;1;1M".to_vec())
        );
        // Normal mode ignores motion even while a button is held.
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Motion,
                Some(MouseButton::Left),
                empty,
                10.0,
                20.0,
                true
            ),
            None
        );

        // Button-event (1002): motion requires a held button; drag reports it.
        term.feed(b"\x1b[?1000l\x1b[?1002h");
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Motion,
                None,
                empty,
                0.0,
                0.0,
                false
            ),
            None
        );
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Motion,
                Some(MouseButton::Left),
                empty,
                10.0,
                20.0,
                true
            ),
            Some(b"\x1b[<32;2;2M".to_vec())
        );
        assert_eq!(
            release(&mut term, MouseButton::Right, 20.0, 40.0),
            Some(b"\x1b[<2;3;3m".to_vec())
        );

        // Any-event (1003): buttonless and dragged motion are reported.
        term.feed(b"\x1b[?1002l\x1b[?1003h");
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Motion,
                None,
                empty,
                0.0,
                0.0,
                false
            ),
            Some(b"\x1b[<35;1;1M".to_vec())
        );
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Motion,
                Some(MouseButton::Left),
                empty,
                10.0,
                20.0,
                true
            ),
            Some(b"\x1b[<32;2;2M".to_vec())
        );

        // Disabling returns to no output (no observer mode involved).
        term.feed(b"\x1b[?1003l");
        assert_eq!(press(&mut term, MouseButton::Left, 0.0, 0.0, true), None);
        assert!(!term.mouse_tracking_active().unwrap());
    }

    #[test]
    fn mouse_modifiers_x10_and_supported_format_modes_bytes() {
        let mut term = terminal();
        let geom = mouse_geom();
        let empty = ModifiersState::empty();
        let all = ModifiersState::SHIFT | ModifiersState::CONTROL | ModifiersState::ALT;

        term.feed(b"\x1b[?9h");
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Press,
                Some(MouseButton::Left),
                all,
                0.0,
                0.0,
                true
            ),
            Some(vec![0x1b, b'[', b'M', 32, 33, 33])
        );
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Release,
                Some(MouseButton::Left),
                empty,
                0.0,
                0.0,
                false
            ),
            None
        );
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Press,
                Some(MouseButton::Four),
                empty,
                0.0,
                0.0,
                true
            ),
            None
        );

        term.feed(b"\x1b[?9l\x1b[?1000h\x1b[?1006h");
        let sgr_mod = encode_mouse_bytes(
            &mut term,
            geom,
            MouseAction::Press,
            Some(MouseButton::Left),
            all,
            0.0,
            0.0,
            true,
        );
        // SGR button code 0 + shift(4) + alt(8) + ctrl(16) = 28.
        assert_eq!(sgr_mod, Some(b"\x1b[<28;1;1M".to_vec()));
        let super_only = encode_mouse_bytes(
            &mut term,
            geom,
            MouseAction::Press,
            Some(MouseButton::Left),
            ModifiersState::SUPER,
            0.0,
            0.0,
            true,
        );
        assert_eq!(super_only, Some(b"\x1b[<0;1;1M".to_vec()));

        term.feed(b"\x1b[?1006l\x1b[?1005h");
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Press,
                Some(MouseButton::Left),
                empty,
                0.0,
                0.0,
                true
            ),
            Some(b"\x1b[M !!".to_vec())
        );

        term.feed(b"\x1b[?1005l\x1b[?1015h");
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Press,
                Some(MouseButton::Left),
                empty,
                10.0,
                20.0,
                true
            ),
            Some(b"\x1b[32;2;2M".to_vec())
        );
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Release,
                Some(MouseButton::Left),
                empty,
                10.0,
                20.0,
                false
            ),
            Some(b"\x1b[35;2;2M".to_vec())
        );

        term.feed(b"\x1b[?1015l\x1b[?1016h");
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Press,
                Some(MouseButton::Left),
                empty,
                10.0,
                20.0,
                true
            ),
            Some(b"\x1b[<0;10;20M".to_vec())
        );
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Release,
                Some(MouseButton::Left),
                empty,
                10.0,
                20.0,
                false
            ),
            Some(b"\x1b[<0;10;20m".to_vec())
        );
    }

    #[test]
    fn mouse_out_of_viewport_follows_pinned_release_and_motion_rules() {
        let mut term = terminal();
        let geom = mouse_geom();
        let empty = ModifiersState::empty();
        term.feed(b"\x1b[?1003h\x1b[?1006h");

        // Any-event motion without a held button is dropped outside.
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Motion,
                None,
                empty,
                -5.0,
                0.0,
                false
            ),
            None
        );
        // Captured motion outside reports with the pinned clamped cell.
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Motion,
                Some(MouseButton::Left),
                empty,
                -5.0,
                0.0,
                true
            ),
            Some(b"\x1b[<32;1;1M".to_vec())
        );
        // This fixture's negotiated any-event SGR mode emits its
        // outside-viewport release.
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Release,
                Some(MouseButton::Right),
                empty,
                900.0,
                500.0,
                false
            ),
            Some(b"\x1b[<2;80;24m".to_vec())
        );
        // Non-finite positions fail closed.
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Release,
                Some(MouseButton::Left),
                empty,
                f64::INFINITY,
                0.0,
                false
            ),
            None
        );

        // Normal mode suppresses outside press/motion but keeps the release.
        term.feed(b"\x1b[?1003l\x1b[?1000h");
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Press,
                Some(MouseButton::Left),
                empty,
                -5.0,
                0.0,
                true
            ),
            None
        );
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Release,
                Some(MouseButton::Left),
                empty,
                900.0,
                500.0,
                false
            ),
            Some(b"\x1b[<0;80;24m".to_vec())
        );
    }

    #[test]
    fn mouse_viewport_translation_boundaries_resize_and_nondefault_cells() {
        let mut term = terminal();
        term.feed(b"\x1b[?1000h\x1b[?1006h");
        let empty = ModifiersState::empty();
        let press = |t: &mut GhosttyTerminal, geom: MouseGeometry, x: f64, y: f64| {
            encode_mouse_bytes(
                t,
                geom,
                MouseAction::Press,
                Some(MouseButton::Left),
                empty,
                x,
                y,
                true,
            )
        };

        // Nonzero viewport origin from rail + bar; cell 10x20, 80x24 cells.
        let geom = MouseGeometry::from_cell_viewport(22, 3, 80, 24, 10, 20).unwrap();
        assert_eq!((geom.origin_x, geom.origin_y), (220, 60));
        assert_eq!((geom.width_px(), geom.height_px()), (Some(800), Some(480)));
        // First cell, origin translated exactly once.
        assert_eq!(
            press(&mut term, geom, 220.0, 60.0),
            Some(b"\x1b[<0;1;1M".to_vec())
        );
        // Offset by one full cell inside the viewport.
        assert_eq!(
            press(&mut term, geom, 230.0, 80.0),
            Some(b"\x1b[<0;2;2M".to_vec())
        );
        // Last cell interior.
        assert_eq!(
            press(
                &mut term,
                geom,
                220.0 + 79.0 * 10.0 + 9.0,
                60.0 + 23.0 * 20.0 + 19.0
            ),
            Some(b"\x1b[<0;80;24M".to_vec())
        );
        // Pinned encoder boundary at exactly width/height maps to last cell.
        assert_eq!(
            press(&mut term, geom, 220.0 + 800.0, 60.0),
            Some(b"\x1b[<0;80;1M".to_vec())
        );
        // Out of viewport on every side: no output.
        for (x, y) in [
            (219.0, 60.0),
            (220.0, 59.0),
            (220.0 + 801.0, 60.0),
            (220.0, 60.0 + 481.0),
            (10.0, 100.0),
        ] {
            assert_eq!(press(&mut term, geom, x, y), None, "point ({x},{y})");
        }
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Press,
                Some(MouseButton::Left),
                empty,
                f64::NAN,
                60.0,
                true
            ),
            None
        );

        // Non-default cell geometry (17x29) with a new viewport origin.
        let odd = MouseGeometry::from_cell_viewport(4, 2, 5, 4, 17, 29).unwrap();
        assert_eq!((odd.origin_x, odd.origin_y), (68, 58));
        assert_eq!(
            press(
                &mut term,
                odd,
                68.0 + 4.0 * 17.0 + 16.0,
                58.0 + 3.0 * 29.0 + 28.0
            ),
            Some(b"\x1b[<0;5;4M".to_vec())
        );
        assert_eq!(press(&mut term, odd, 68.0 + 5.0 * 17.0 + 1.0, 58.0), None);

        // Resize changes viewport cell count and geometry immediately.
        let resized = MouseGeometry::from_cell_viewport(0, 0, 40, 10, 10, 20).unwrap();
        assert_eq!(press(&mut term, resized, 799.0, 199.0), None);
        assert_eq!(
            press(&mut term, resized, 399.0, 199.0),
            Some(b"\x1b[<0;40;10M".to_vec())
        );
        let moved = MouseGeometry::from_cell_viewport(22, 3, 40, 10, 10, 20).unwrap();
        assert_eq!(
            press(&mut term, moved, 220.0 + 399.0, 60.0 + 199.0),
            Some(b"\x1b[<0;40;10M".to_vec())
        );

        // SGR-Pixels uses the same translated local pixel position.
        term.feed(b"\x1b[?1006l\x1b[?1016h");
        assert_eq!(
            press(&mut term, geom, 220.0 + 10.0, 60.0 + 20.0),
            Some(b"\x1b[<0;10;20M".to_vec())
        );
    }

    #[test]
    fn mouse_uses_actual_shaper_renderer_geometry() {
        let (cw, ch) = zet_gpu::text::Shaper::new(16.0).cell_px();
        assert!(cw > 0 && ch > 0);
        let mut term = terminal();
        term.feed(b"\x1b[?1000h\x1b[?1006h");
        let geom = MouseGeometry::from_cell_viewport(22, 3, 80, 24, cw, ch).unwrap();
        let last_x = geom.origin_x as f64 + 79.0 * cw as f64 + (cw - 1) as f64;
        let last_y = geom.origin_y as f64 + 23.0 * ch as f64 + (ch - 1) as f64;
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Press,
                Some(MouseButton::Left),
                ModifiersState::empty(),
                last_x,
                last_y,
                true
            ),
            Some(b"\x1b[<0;80;24M".to_vec())
        );
        // A coordinate inside the rail (left of viewport origin) is rejected.
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Press,
                Some(MouseButton::Left),
                ModifiersState::empty(),
                geom.origin_x as f64 - 1.0,
                last_y,
                true
            ),
            None
        );
    }

    #[test]
    fn mouse_alternate_screen_and_tracking_queries_track_authority() {
        let mut term = terminal();
        assert!(!term.active_screen_alternate().unwrap());
        assert!(!term.mouse_tracking_active().unwrap());

        term.feed(b"\x1b[?1049h");
        assert!(term.active_screen_alternate().unwrap());
        assert!(!term.mouse_tracking_active().unwrap());

        term.feed(b"\x1b[?1000h\x1b[?1006h");
        assert!(term.mouse_tracking_active().unwrap());
        assert!(term.active_screen_alternate().unwrap());
        let geom = mouse_geom();
        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Press,
                Some(MouseButton::Left),
                ModifiersState::empty(),
                10.0,
                20.0,
                true
            ),
            Some(b"\x1b[<0;2;2M".to_vec())
        );

        term.feed(b"\x1b[?1000l\x1b[?1006l\x1b[?1049l");
        assert!(!term.active_screen_alternate().unwrap());
        assert!(!term.mouse_tracking_active().unwrap());
    }

    #[test]
    fn mouse_unsupported_buttons_and_error_paths_fail_closed() {
        let mut term = terminal();
        let geom = mouse_geom();
        term.feed(b"\x1b[?1003h\x1b[?1006h");
        let empty = ModifiersState::empty();

        // Encoder does not support ten/eleven; unknown also fails closed.
        for button in [MouseButton::Unknown, MouseButton::Ten, MouseButton::Eleven] {
            assert_eq!(
                encode_mouse_bytes(
                    &mut term,
                    geom,
                    MouseAction::Press,
                    Some(button),
                    empty,
                    0.0,
                    0.0,
                    true
                ),
                None,
                "{button:?}"
            );
        }

        // Invalid geometry returns an error (no output).
        let invalid = MouseGeometry {
            origin_x: 0,
            origin_y: 0,
            cols: 0,
            rows: 24,
            cell_width: 10,
            cell_height: 20,
        };
        assert!(matches!(
            encode_mouse_result(
                &mut term,
                MouseAction::Press,
                Some(MouseButton::Left),
                empty,
                0.0,
                0.0,
                invalid,
                true
            ),
            Err(GhosttyError::InvalidMouseGeometry { .. })
        ));

        // Every FFI failure seam returns an error and emits no fallback bytes.
        term.fail_next_mouse_after_new();
        assert!(matches!(
            encode_mouse_result(
                &mut term,
                MouseAction::Press,
                Some(MouseButton::Left),
                empty,
                0.0,
                0.0,
                geom,
                true
            ),
            Err(GhosttyError::Result { .. })
        ));
        term.fail_next_mouse_sync();
        assert!(matches!(
            encode_mouse_result(
                &mut term,
                MouseAction::Press,
                Some(MouseButton::Left),
                empty,
                0.0,
                0.0,
                geom,
                true
            ),
            Err(GhosttyError::Result {
                op: "ghostty_mouse_encoder_set_from_terminal",
                ..
            })
        ));
        term.fail_next_mouse_encode();
        assert!(matches!(
            encode_mouse_result(
                &mut term,
                MouseAction::Press,
                Some(MouseButton::Left),
                empty,
                0.0,
                0.0,
                geom,
                true
            ),
            Err(GhosttyError::Result {
                op: "ghostty_mouse_encoder_encode",
                ..
            })
        ));
        // A successful encode still works after the failure seams.
        assert!(encode_mouse_bytes(
            &mut term,
            geom,
            MouseAction::Press,
            Some(MouseButton::Left),
            empty,
            0.0,
            0.0,
            true
        )
        .is_some());

        term.fail_next_mouse_tracking_query();
        assert!(term.mouse_tracking_active().is_err());
        assert!(term.mouse_tracking_active().unwrap());
        term.fail_next_active_screen_query();
        assert!(term.active_screen_alternate().is_err());
        assert!(!term.active_screen_alternate().unwrap());
    }

    #[test]
    fn mouse_motion_dedupes_within_a_cell_and_resets_on_feed_or_resize() {
        let mut term = terminal();
        let geom = mouse_geom();
        let empty = ModifiersState::empty();
        term.feed(b"\x1b[?1003h\x1b[?1006h");
        let motion = |t: &mut GhosttyTerminal, geom, x, y| {
            encode_mouse_bytes(
                t,
                geom,
                MouseAction::Motion,
                Some(MouseButton::Left),
                empty,
                x,
                y,
                true,
            )
        };
        assert_eq!(
            motion(&mut term, geom, 10.0, 20.0),
            Some(b"\x1b[<32;2;2M".to_vec())
        );
        // Same cell -> encoder dedupes without another write.
        assert_eq!(motion(&mut term, geom, 19.0, 39.0), None);
        // New cell -> reports.
        assert_eq!(
            motion(&mut term, geom, 20.0, 20.0),
            Some(b"\x1b[<32;3;2M".to_vec())
        );

        // A feed invalidates and resyncs the encoder (clears last cell).
        term.feed(b"");
        assert_eq!(
            motion(&mut term, geom, 20.0, 20.0),
            Some(b"\x1b[<32;3;2M".to_vec())
        );

        // Geometry change resets last-cell state too.
        let resized = MouseGeometry::from_cell_viewport(0, 0, 40, 10, 10, 20).unwrap();
        assert_eq!(
            motion(&mut term, resized, 20.0, 20.0),
            Some(b"\x1b[<32;3;2M".to_vec())
        );
    }

    #[test]
    fn mouse_event_raii_frees_exactly_once_on_success_and_failure() {
        let mut term = terminal();
        let geom = mouse_geom();
        term.feed(b"\x1b[?1000h\x1b[?1006h");
        let empty = ModifiersState::empty();
        MOUSE_EVENT_FREES.with(|c| c.set(0));

        assert_eq!(
            encode_mouse_bytes(
                &mut term,
                geom,
                MouseAction::Press,
                Some(MouseButton::Left),
                empty,
                0.0,
                0.0,
                true
            ),
            Some(b"\x1b[<0;1;1M".to_vec())
        );
        assert_eq!(MOUSE_EVENT_FREES.with(|c| c.get()), 1);

        term.fail_next_mouse_after_new();
        assert!(encode_mouse_result(
            &mut term,
            MouseAction::Press,
            Some(MouseButton::Left),
            empty,
            0.0,
            0.0,
            geom,
            true
        )
        .is_err());
        assert_eq!(MOUSE_EVENT_FREES.with(|c| c.get()), 2);
    }

    fn scroll_test_terminal() -> GhosttyTerminal {
        let mut term = GhosttyTerminal::new(20, 4).unwrap();
        let lines = (0..8)
            .map(|i| format!("RL{i}"))
            .collect::<Vec<_>>()
            .join("\r\n");
        term.feed(lines.as_bytes());
        term
    }

    fn scroll_visible_rows(term: &mut GhosttyTerminal) -> Vec<String> {
        let frame = term.frame().unwrap();
        (0..frame.rows)
            .map(|y| {
                (0..frame.cols)
                    .map(|x| frame.cell(x, y).map(|cell| cell.ch).unwrap_or(' '))
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn scroll_viewport_abi_matches_pinned_header() {
        assert_eq!(std::mem::size_of::<GhosttyTerminalScrollViewport>(), 24);
        assert_eq!(std::mem::align_of::<GhosttyTerminalScrollViewport>(), 8);
        assert_eq!(
            std::mem::size_of::<GhosttyTerminalScrollViewportValue>(),
            16
        );
        assert_eq!(
            std::mem::align_of::<GhosttyTerminalScrollViewportValue>(),
            8
        );
        assert_eq!(GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA, 2);
    }

    #[test]
    fn scroll_viewport_moves_up_down_clamps_and_returns_to_active() {
        let mut term = scroll_test_terminal();
        assert_eq!(
            scroll_visible_rows(&mut term),
            vec!["RL4", "RL5", "RL6", "RL7"]
        );

        term.scroll_viewport(-1).unwrap();
        assert_eq!(
            scroll_visible_rows(&mut term),
            vec!["RL3", "RL4", "RL5", "RL6"]
        );
        term.scroll_viewport(1).unwrap();
        assert_eq!(
            scroll_visible_rows(&mut term),
            vec!["RL4", "RL5", "RL6", "RL7"]
        );
        term.scroll_viewport(0).unwrap();
        assert_eq!(
            scroll_visible_rows(&mut term),
            vec!["RL4", "RL5", "RL6", "RL7"]
        );

        term.scroll_viewport(-999).unwrap();
        assert_eq!(
            scroll_visible_rows(&mut term),
            vec!["RL0", "RL1", "RL2", "RL3"]
        );
        term.scroll_viewport(-1).unwrap();
        assert_eq!(
            scroll_visible_rows(&mut term),
            vec!["RL0", "RL1", "RL2", "RL3"]
        );

        term.scroll_viewport(999).unwrap();
        assert_eq!(
            scroll_visible_rows(&mut term),
            vec!["RL4", "RL5", "RL6", "RL7"]
        );
        term.scroll_viewport(1).unwrap();
        assert_eq!(
            scroll_visible_rows(&mut term),
            vec!["RL4", "RL5", "RL6", "RL7"]
        );
        // Extreme signed deltas must not panic; the pinned library clamps.
        term.scroll_viewport(isize::MIN).unwrap();
        assert_eq!(
            scroll_visible_rows(&mut term),
            vec!["RL0", "RL1", "RL2", "RL3"]
        );
        term.scroll_viewport(isize::MAX).unwrap();
        assert_eq!(
            scroll_visible_rows(&mut term),
            vec!["RL4", "RL5", "RL6", "RL7"]
        );
    }

    #[test]
    fn scroll_viewport_ffi_failure_is_checked_and_does_not_move_viewport() {
        let mut term = scroll_test_terminal();
        let before = scroll_visible_rows(&mut term);

        // Call the pinned library with an unknown tag: it must reject the
        // behavior and leave the viewport untouched.
        let invalid = GhosttyTerminalScrollViewport {
            tag: 9999,
            value: GhosttyTerminalScrollViewportValue { delta: -1 },
        };
        let code = unsafe { ghostty_terminal_scroll_viewport(term.term, invalid) };
        assert_ne!(code, RESULT_SUCCESS);
        assert_eq!(
            check_result("ghostty_terminal_scroll_viewport", code).unwrap_err(),
            GhosttyError::Result {
                op: "ghostty_terminal_scroll_viewport",
                code
            }
        );
        assert_eq!(scroll_visible_rows(&mut term), before);

        // The adapter's failure seam propagates the error with no move; the
        // next call succeeds.
        term.fail_next_scroll_viewport();
        let err = term.scroll_viewport(-1).unwrap_err();
        assert!(
            matches!(
                err,
                GhosttyError::Result {
                    op: "ghostty_terminal_scroll_viewport",
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(scroll_visible_rows(&mut term), before);
        term.scroll_viewport(-1).unwrap();
        assert_eq!(
            scroll_visible_rows(&mut term),
            vec!["RL3", "RL4", "RL5", "RL6"]
        );
    }

    fn selection_drag(
        term: &mut GhosttyTerminal,
        cols: u32,
        rows: u32,
        from: (usize, usize, f64),
        to: (usize, usize, f64),
    ) {
        let geometry = MouseGeometry {
            origin_x: 0,
            origin_y: 0,
            cols,
            rows,
            cell_width: 10,
            cell_height: 20,
        };
        let (from_col, from_row, from_frac) = from;
        let (to_col, to_row, to_frac) = to;
        let press_x = (from_col as f64 + from_frac) * geometry.cell_width as f64;
        let press_y = (from_row as f64 + 0.5) * geometry.cell_height as f64;
        let drag_x = (to_col as f64 + to_frac) * geometry.cell_width as f64;
        let drag_y = (to_row as f64 + 0.5) * geometry.cell_height as f64;
        assert!(term.begin_selection(press_x, press_y, geometry).unwrap());
        term.update_selection(drag_x, drag_y, geometry).unwrap();
        term.end_selection(Some((drag_x, drag_y)), Some(geometry))
            .unwrap();
    }

    #[test]
    fn selection_copy_preserves_wide_cjk_emoji_and_combining_text() {
        // Cells: 0='A', 1-2='界', 3='e' + U+0301, 4-5='😀', 6='Z'.
        let text = "A界e\u{0301}😀Z";
        let mut term = GhosttyTerminal::new(16, 4).unwrap();
        term.feed(text.as_bytes());
        selection_drag(&mut term, 16, 4, (0, 0, 0.2), (6, 0, 0.8));
        let copied = term
            .copy_selection_text()
            .unwrap()
            .expect("selection copy text");
        assert_eq!(copied, text);
        assert_eq!(copied.as_bytes(), text.as_bytes());
        assert!(std::str::from_utf8(copied.as_bytes()).is_ok());
    }

    #[test]
    fn selection_copy_unwraps_soft_wrapped_lines_and_preserves_explicit_breaks() {
        let mut wrapped = GhosttyTerminal::new(8, 4).unwrap();
        wrapped.feed(b"abcdefghijkl");
        selection_drag(&mut wrapped, 8, 4, (0, 0, 0.2), (3, 1, 0.8));
        assert_eq!(
            wrapped.copy_selection_text().unwrap(),
            Some("abcdefghijkl".to_string()),
            "soft wrap must unwrap without inserting a newline"
        );

        selection_drag(&mut wrapped, 8, 4, (3, 0, 0.2), (1, 1, 0.8));
        assert_eq!(
            wrapped.copy_selection_text().unwrap(),
            Some("defghij".to_string()),
            "partial soft-wrapped selection must unwrap across rows"
        );
        selection_drag(&mut wrapped, 8, 4, (1, 1, 0.8), (3, 0, 0.2));
        assert_eq!(
            wrapped.copy_selection_text().unwrap(),
            Some("defghij".to_string()),
            "reverse partial soft-wrapped selection must match forward"
        );

        let mut explicit = GhosttyTerminal::new(8, 4).unwrap();
        explicit.feed(b"abcdefgh\r\nijkl");
        selection_drag(&mut explicit, 8, 4, (0, 0, 0.2), (3, 1, 0.8));
        assert_eq!(
            explicit.copy_selection_text().unwrap(),
            Some("abcdefgh\nijkl".to_string()),
            "an explicit line break must remain a newline"
        );

        selection_drag(&mut explicit, 8, 4, (3, 0, 0.2), (1, 1, 0.8));
        assert_eq!(
            explicit.copy_selection_text().unwrap(),
            Some("defgh\nij".to_string()),
            "partial explicit-break selection must preserve the newline"
        );
        selection_drag(&mut explicit, 8, 4, (1, 1, 0.8), (3, 0, 0.2));
        assert_eq!(
            explicit.copy_selection_text().unwrap(),
            Some("defgh\nij".to_string()),
            "reverse partial explicit-break selection must match forward"
        );
    }

    #[test]
    fn selection_inclusive_end_cells_and_reverse_direction_handle_wide_glyphs() {
        // Cells: 0='A', 1='界' head, 2='界' tail, 3='B'.
        let mut term = GhosttyTerminal::new(16, 4).unwrap();
        term.feed("A界B".as_bytes());

        selection_drag(&mut term, 16, 4, (0, 0, 0.2), (1, 0, 0.8));
        assert_eq!(term.copy_selection_text().unwrap(), Some("A界".to_string()));

        selection_drag(&mut term, 16, 4, (0, 0, 0.2), (2, 0, 0.8));
        assert_eq!(
            term.copy_selection_text().unwrap(),
            Some("A界".to_string()),
            "ending on the wide-glyph tail cell must include the whole glyph"
        );
        let frame = term.frame().unwrap();
        assert!(
            frame.cell(0, 0).unwrap().bg.is_some()
                && frame.cell(1, 0).unwrap().bg.is_some()
                && frame.cell(2, 0).unwrap().bg.is_some(),
            "selection highlight must cover both cells of a wide glyph"
        );
        assert!(
            frame.cell(3, 0).unwrap().bg.is_none(),
            "selection highlight must stop after a wide glyph's tail"
        );

        selection_drag(&mut term, 16, 4, (2, 0, 0.2), (3, 0, 0.8));
        assert_eq!(
            term.copy_selection_text().unwrap(),
            Some("界B".to_string()),
            "starting on the wide-glyph tail cell must include the whole glyph"
        );

        selection_drag(&mut term, 16, 4, (3, 0, 0.8), (2, 0, 0.2));
        assert_eq!(
            term.copy_selection_text().unwrap(),
            Some("界B".to_string()),
            "reverse drag ending on the wide-glyph tail must include the whole glyph"
        );

        selection_drag(&mut term, 16, 4, (3, 0, 0.8), (0, 0, 0.2));
        assert_eq!(
            term.copy_selection_text().unwrap(),
            Some("A界B".to_string()),
            "reverse drag must preserve the full wide-glyph range"
        );

        selection_drag(&mut term, 16, 4, (3, 0, 0.8), (1, 0, 0.2));
        assert_eq!(
            term.copy_selection_text().unwrap(),
            Some("界B".to_string()),
            "reverse drag ending on the wide-glyph head must include the glyph"
        );

        selection_drag(&mut term, 16, 4, (2, 0, 0.8), (0, 0, 0.2));
        assert_eq!(
            term.copy_selection_text().unwrap(),
            Some("A界".to_string()),
            "reverse drag ending before the wide glyph must be inclusive"
        );

        selection_drag(&mut term, 16, 4, (1, 0, 0.2), (1, 0, 0.8));
        assert_eq!(
            term.copy_selection_text().unwrap(),
            Some("界".to_string()),
            "dragging within the wide-glyph head cell must select the whole glyph"
        );

        selection_drag(&mut term, 16, 4, (2, 0, 0.2), (2, 0, 0.8));
        assert_eq!(
            term.copy_selection_text().unwrap(),
            Some("界".to_string()),
            "dragging within the wide-glyph tail cell must select the whole glyph"
        );
    }

    #[test]
    fn selection_copy_handles_wide_glyph_soft_wrap_boundaries() {
        // Width 4: "abc界" puts a spacer-head at row 0 col 3 and the wide
        // glyph at row 1 cols 0-1.
        let mut term = GhosttyTerminal::new(4, 4).unwrap();
        term.feed("abc界".as_bytes());
        term.select_all().unwrap();
        assert_eq!(
            term.copy_selection_text().unwrap(),
            Some("abc界".to_string()),
            "select-all must preserve a wide glyph wrapped to the next row"
        );

        selection_drag(&mut term, 4, 4, (0, 0, 0.2), (3, 0, 0.8));
        assert_eq!(
            term.copy_selection_text().unwrap(),
            Some("abc界".to_string()),
            "ending on the wrapped wide glyph spacer-head must include the glyph"
        );

        selection_drag(&mut term, 4, 4, (1, 1, 0.8), (0, 0, 0.2));
        assert_eq!(
            term.copy_selection_text().unwrap(),
            Some("abc界".to_string()),
            "reverse drag across the wrap must include the full line"
        );

        // Width 4 with alternating wide glyphs: row 0 = "A界B", row 1 = "界C".
        let mut mixed = GhosttyTerminal::new(4, 4).unwrap();
        mixed.feed("A界B界C".as_bytes());
        selection_drag(&mut mixed, 4, 4, (0, 0, 0.2), (2, 1, 0.8));
        assert_eq!(
            mixed.copy_selection_text().unwrap(),
            Some("A界B界C".to_string())
        );
        selection_drag(&mut mixed, 4, 4, (2, 1, 0.8), (0, 0, 0.2));
        assert_eq!(
            mixed.copy_selection_text().unwrap(),
            Some("A界B界C".to_string()),
            "reverse drag across wide-glyph wrapped rows must match forward"
        );
    }

    #[test]
    fn selection_copy_in_scrolled_viewport_preserves_wide_wrapped_text() {
        let mut term = GhosttyTerminal::new(4, 4).unwrap();
        // Create scrollback with wrapped wide lines: each logical line is
        // "A界B" then "C界D", wrapping at width 4.
        let mut data = Vec::new();
        for i in 0..4 {
            data.extend_from_slice("A界B界C\r\n".as_bytes());
            data.extend_from_slice(format!("L{i}\r\n").as_bytes());
        }
        term.feed(&data);
        // Scroll back so visible viewport contains earlier wrapped lines.
        term.scroll_viewport(-100).unwrap();
        let frame = term.frame().unwrap();
        let rows: Vec<String> = (0..frame.rows)
            .map(|y| {
                (0..frame.cols)
                    .map(|x| frame.cell(x, y).map(|c| c.ch).unwrap_or(' '))
                    .collect()
            })
            .collect();
        assert!(
            rows.iter().any(|r| r.contains('界')),
            "scrolled viewport should expose wide wrapped content: {rows:?}"
        );
        // Select the first two visible rows that form one wrapped line.
        let first_wide_row = rows
            .iter()
            .position(|r| r.contains('A') && r.contains('界'))
            .expect("wrapped wide line visible");
        // The row after starts with the continued wide glyph.
        let next = rows
            .get(first_wide_row + 1)
            .expect("continuation row visible");
        assert!(next.contains('界'), "wrap continuation: {rows:?}");
        selection_drag(
            &mut term,
            4,
            4,
            (0, first_wide_row, 0.2),
            (2, first_wide_row + 1, 0.8),
        );
        assert_eq!(
            term.copy_selection_text().unwrap(),
            Some("A界B界C".to_string())
        );
    }

    #[test]
    fn selection_copy_is_bounded_at_exact_cap_and_refuses_over_cap_before_allocating() {
        let mut term = terminal();
        term.feed(b"hello world");
        term.select_all().unwrap();
        let expected = term
            .copy_selection_text()
            .unwrap()
            .expect("select-all copy text");
        assert_eq!(expected, "hello world");
        assert_eq!(MAX_GHOSTTY_COPY_BYTES, 16 * 1024 * 1024);

        let mut selection = GhosttySelection::zeroed();
        let result = unsafe {
            ghostty_terminal_get(
                term.term,
                TERMINAL_DATA_SELECTION,
                &mut selection as *mut GhosttySelection as *mut c_void,
            )
        };
        assert_eq!(result, RESULT_SUCCESS);
        let formatter = Formatter::new(term.term).unwrap();
        unsafe {
            check_result(
                "ghostty_formatter_set(selection)",
                ghostty_formatter_set(
                    formatter.handle(),
                    FORMATTER_OPT_SELECTION,
                    &selection as *const GhosttySelection as *const c_void,
                ),
            )
            .unwrap();
        }

        let base = term.formatter_format_calls();
        let exact = term
            .format_selection_bounded(formatter.handle(), expected.len())
            .unwrap();
        assert_eq!(exact, expected.as_bytes());
        assert_eq!(
            term.formatter_format_calls(),
            base + 2,
            "exact-cap copy runs preflight plus one bounded fill"
        );

        let over = term
            .format_selection_bounded(formatter.handle(), expected.len() - 1)
            .unwrap_err();
        assert!(
            matches!(
                over,
                GhosttyError::OutputLimitExceeded {
                    op: "ghostty_formatter_format_buf",
                    needed
                } if needed == expected.len()
            ),
            "{over:?}"
        );
        assert_eq!(
            term.formatter_format_calls(),
            base + 3,
            "over-cap copy stops after preflight without allocation or truncation"
        );
    }

    // ---- S2C4 Ghostty-native search adapter (adapter-only slice) ----

    #[test]
    fn s2c4_search_abi_matches_pinned_header() {
        assert_eq!(std::mem::size_of::<GhosttySelectionBuffer>(), 24);
        assert_eq!(std::mem::align_of::<GhosttySelectionBuffer>(), 8);
        assert_eq!(std::mem::offset_of!(GhosttySelectionBuffer, ptr), 0);
        assert_eq!(std::mem::offset_of!(GhosttySelectionBuffer, cap), 8);
        assert_eq!(std::mem::offset_of!(GhosttySelectionBuffer, len), 16);
        assert_eq!(std::mem::size_of::<GhosttyGridRef>(), 16);
        assert_eq!(std::mem::align_of::<GhosttyGridRef>(), 8);
        assert_eq!(std::mem::offset_of!(GhosttyGridRef, node), 0);
        assert_eq!(std::mem::offset_of!(GhosttyGridRef, x), 8);
        assert_eq!(std::mem::offset_of!(GhosttyGridRef, y), 10);
        assert_eq!(std::mem::size_of::<GhosttySelection>(), 40);
        assert_eq!(std::mem::align_of::<GhosttySelection>(), 8);
        assert_eq!(std::mem::offset_of!(GhosttySelection, start), 0);
        assert_eq!(std::mem::offset_of!(GhosttySelection, end), 16);
        assert_eq!(std::mem::offset_of!(GhosttySelection, rectangle), 32);
        assert_eq!(
            (
                SEARCH_STATUS_RUNNING,
                SEARCH_STATUS_FEED_REQUIRED,
                SEARCH_STATUS_COMPLETE
            ),
            (0, 1, 2)
        );
        assert_eq!(
            (
                SEARCH_DATA_STATUS,
                SEARCH_DATA_NEEDLE,
                SEARCH_DATA_TOTAL_MATCHES,
                SEARCH_DATA_SELECTED_INDEX,
                SEARCH_DATA_SELECTED_MATCH,
                SEARCH_DATA_MATCHES,
                SEARCH_DATA_VIEWPORT_MATCHES,
                SEARCH_DATA_SELECT_SCROLL
            ),
            (1, 2, 3, 4, 5, 6, 7, 8)
        );
        assert_eq!(
            (
                SEARCH_OPT_NEEDLE,
                SEARCH_OPT_SELECT_SCROLL,
                SEARCH_SCROLL_IF_NEEDED,
                SEARCH_SCROLL_NONE
            ),
            (1, 4, 0, 1)
        );
        assert_eq!(GHOSTTY_POINT_TAG_SCREEN, 2);
    }

    #[test]
    fn s2c4_search_idle_needle_clear_lifecycle_and_lazy_handle() {
        let mut term = terminal();
        term.feed(b"alpha one\r\nalpha two\r\nalpha three");
        SEARCH_NEWS.with(|c| c.set(0));
        SEARCH_FREES.with(|c| c.set(0));

        let idle = term.search_progress().unwrap();
        assert_eq!(idle.status, SearchStatus::Complete);
        assert_eq!(idle.total_matches, 0);
        assert_eq!(idle.selected_index, None);
        assert!(!idle.stale);
        assert_eq!(SEARCH_NEWS.with(|c| c.get()), 1);

        term.search_set_needle("alpha").unwrap();
        assert_eq!(
            SEARCH_NEWS.with(|c| c.get()),
            1,
            "one lazily-created search handle per terminal"
        );
        let pending = term.search_progress().unwrap();
        assert_eq!(pending.status, SearchStatus::FeedRequired);
        assert_eq!(pending.total_matches, 0);
        assert_eq!(pending.selected_index, None);
        assert!(pending.stale);

        term.search_set_needle("").unwrap();
        let cleared = term.search_progress().unwrap();
        assert_eq!(cleared.status, SearchStatus::Complete);
        assert_eq!(cleared.total_matches, 0);
        assert_eq!(cleared.selected_index, None);
        assert!(!cleared.stale);
        term.search_set_needle("").unwrap();
        assert_eq!(
            term.search_progress().unwrap().status,
            SearchStatus::Complete
        );

        drop(term);
        assert_eq!(SEARCH_FREES.with(|c| c.get()), 1);
    }

    #[test]
    fn s2c4_search_failure_after_handle_new_frees_once_and_retries() {
        let mut term = terminal();
        term.feed(b"alpha");
        SEARCH_NEWS.with(|c| c.set(0));
        SEARCH_FREES.with(|c| c.set(0));

        term.fail_next_search_after_handle_new();
        let err = term.search_progress().unwrap_err();
        assert!(
            matches!(
                err,
                GhosttyError::Result {
                    op: "ghostty_search_new",
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(SEARCH_NEWS.with(|c| c.get()), 1);
        assert_eq!(
            SEARCH_FREES.with(|c| c.get()),
            1,
            "the partially constructed handle must be freed exactly once"
        );

        assert_eq!(
            term.search_progress().unwrap().status,
            SearchStatus::Complete
        );
        assert_eq!(SEARCH_NEWS.with(|c| c.get()), 2);
        assert_eq!(SEARCH_FREES.with(|c| c.get()), 1);
        drop(term);
        assert_eq!(SEARCH_FREES.with(|c| c.get()), 2);
    }

    fn s2c4_search_terminal() -> GhosttyTerminal {
        let mut term = GhosttyTerminal::new(20, 4).unwrap();
        term.feed(b"alpha one\r\nalpha two\r\nbeta\r\ngamma alpha\r\nlast");
        term
    }

    #[test]
    fn s2c4_search_needle_limit_is_enforced_before_the_ffi_setter() {
        const LIMIT: usize = 16 * 1024;
        let mut term = s2c4_search_terminal();
        let oversized = "x".repeat(LIMIT + 1);

        // The seam remains pending if the byte limit rejects the needle before
        // a call to ghostty_search_set.
        term.fail_next_search_set();
        let err = term.search_set_needle(&oversized).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "ghostty_search_set(needle) input is {} bytes, above {LIMIT}-byte safety limit",
                LIMIT + 1
            )
        );
        let ffi_err = term.search_set_needle("alpha").unwrap_err();
        assert!(
            matches!(
                ffi_err,
                GhosttyError::Result {
                    op: "ghostty_search_set(needle)",
                    ..
                }
            ),
            "oversized input must not consume the setter failure seam: {ffi_err:?}"
        );
        term.search_set_needle("alpha").unwrap();

        // The cap is inclusive in UTF-8 bytes; the exact boundary is accepted.
        let at_limit = "x".repeat(LIMIT);
        term.search_set_needle(&at_limit).unwrap();
    }

    #[test]
    fn s2c4_search_bounded_steps_report_partial_then_complete_without_run() {
        let mut term = s2c4_search_terminal();
        term.search_set_needle("alpha").unwrap();
        let pending = term.search_progress().unwrap();
        assert_eq!(pending.status, SearchStatus::FeedRequired);
        assert_eq!(pending.total_matches, 0);
        assert!(pending.stale);

        let before_feed = term.search_ffi_call_counts();
        let zero = term.search_step(0).unwrap();
        assert_eq!(zero.status, SearchStatus::FeedRequired);
        assert_eq!(zero.total_matches, 0);
        assert!(zero.stale);
        assert_eq!(term.search_ffi_call_counts(), before_feed);

        let first = term.search_step(1).unwrap();
        assert_eq!(first.status, SearchStatus::Running);
        assert!(
            first.total_matches <= 3,
            "counts while incomplete are progress so far, got {}",
            first.total_matches
        );
        assert!(!first.stale, "feed caught up to the current terminal epoch");
        let calls = term.search_ffi_call_counts();
        assert_eq!(calls, (1, 0), "one feed, no tick after a one-op budget");

        let second = term.search_step(1).unwrap();
        assert_eq!(second.status, SearchStatus::FeedRequired);
        assert!(
            second.total_matches <= 3,
            "partial count is whatever the bounded step found so far, got {}",
            second.total_matches
        );
        assert!(!second.stale);
        assert_eq!(term.search_ffi_call_counts(), (1, 1));

        let third = term.search_step(1).unwrap();
        assert_eq!(third.status, SearchStatus::Complete);
        assert_eq!(third.total_matches, 3);
        assert_eq!(third.selected_index, None);
        assert!(!third.stale);
        assert_eq!(term.search_ffi_call_counts(), (2, 1));

        // Extra budget does no work once caught up.
        let settled = term.search_step(16).unwrap();
        assert_eq!(settled.status, SearchStatus::Complete);
        assert_eq!(settled.total_matches, 3);
        assert_eq!(term.search_ffi_call_counts(), (2, 1));
    }

    #[test]
    fn s2c4_search_terminal_mutation_marks_progress_stale_until_feed() {
        let mut term = s2c4_search_terminal();
        term.search_set_needle("alpha").unwrap();
        let complete = term.search_step(8).unwrap();
        assert_eq!(complete.status, SearchStatus::Complete);
        assert_eq!(complete.total_matches, 3);
        assert!(!complete.stale);

        term.feed(b"\r\nalpha four");
        let stale = term.search_progress().unwrap();
        assert!(
            stale.stale,
            "a terminal mutation invalidates displayed search progress"
        );
        assert_eq!(
            stale.total_matches, 3,
            "last-fed counts remain identifiable"
        );
        assert_eq!(stale.status, SearchStatus::Complete);

        let refreshed = term.search_step(8).unwrap();
        assert!(!refreshed.stale);
        assert_eq!(refreshed.status, SearchStatus::Complete);
        assert_eq!(refreshed.total_matches, 4);

        // Resize also invalidates until the next feed.
        term.resize(24, 4).unwrap();
        assert!(term.search_progress().unwrap().stale);
        assert_eq!(term.search_step(8).unwrap().total_matches, 4);

        // Failed scroll leaves the epoch untouched; successful scroll does not.
        let before = term.search_progress().unwrap();
        assert!(!before.stale);
        term.fail_next_scroll_viewport();
        assert!(term.scroll_viewport(-1).is_err());
        assert!(!term.search_progress().unwrap().stale);
        term.scroll_viewport(-1).unwrap();
        assert!(term.search_progress().unwrap().stale);
    }

    #[test]
    fn s2c4_search_ffi_failure_seams_are_checked_and_recoverable() {
        let mut term = s2c4_search_terminal();
        term.fail_next_search_set();
        let err = term.search_set_needle("alpha").unwrap_err();
        assert!(
            matches!(
                err,
                GhosttyError::Result {
                    op: "ghostty_search_set(needle)",
                    ..
                }
            ),
            "{err:?}"
        );
        term.search_set_needle("alpha").unwrap();

        term.fail_next_search_feed();
        let err = term.search_step(1).unwrap_err();
        assert!(
            matches!(
                err,
                GhosttyError::Result {
                    op: "ghostty_search_feed",
                    ..
                }
            ),
            "{err:?}"
        );
        let still_pending = term.search_progress().unwrap();
        assert_eq!(still_pending.status, SearchStatus::FeedRequired);
        assert!(still_pending.stale);

        let fed = term.search_feed().unwrap();
        assert_eq!(fed, SearchStatus::Running);
        term.fail_next_search_tick();
        let err = term.search_tick().unwrap_err();
        assert!(
            matches!(
                err,
                GhosttyError::Result {
                    op: "ghostty_search_tick",
                    ..
                }
            ),
            "{err:?}"
        );
        let still_running = term.search_progress().unwrap();
        assert_eq!(still_running.status, SearchStatus::Running);
        assert!(!still_running.stale);

        term.fail_next_search_get();
        let err = term.search_progress().unwrap_err();
        assert!(
            matches!(
                err,
                GhosttyError::Result {
                    op: "ghostty_search_get(status)",
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(term.search_step(8).unwrap().status, SearchStatus::Complete);
    }

    #[test]
    fn s2c4_search_set_status_read_failure_invalidates_old_snapshots() {
        let mut term = s2c4_search_terminal();
        term.search_set_needle("alpha").unwrap();
        assert_eq!(term.search_step(8).unwrap().status, SearchStatus::Complete);
        term.search_set_needle("alpha").unwrap();
        let unchanged = term.search_progress().unwrap();
        assert_eq!(unchanged.status, SearchStatus::Complete);
        assert!(
            !unchanged.stale,
            "the identical-needle convention preserves results"
        );
        assert!(matches!(
            term.search_viewport_spans(20, 4).unwrap(),
            SearchSnapshot::Fresh(ref matches) if !matches.is_empty()
        ));

        term.fail_next_search_get();
        let err = term.search_set_needle("beta").unwrap_err();
        assert!(
            matches!(
                err,
                GhosttyError::Result {
                    op: "ghostty_search_get(status)",
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(
            term.search_viewport_spans(20, 4).unwrap(),
            SearchSnapshot::Stale,
            "a successfully changed query is stale even if status readback fails"
        );
        assert!(term.search_progress().unwrap().stale);
    }

    #[test]
    fn s2c4_search_navigation_orders_newest_to_oldest_and_wraps() {
        let mut term = s2c4_search_terminal();
        term.search_set_needle("alpha").unwrap();
        let complete = term.search_step(8).unwrap();
        assert_eq!(complete.status, SearchStatus::Complete);
        assert_eq!(complete.total_matches, 3);
        assert_eq!(complete.selected_index, None);

        // Newest match first (index 0), then older, then wrap both ways.
        assert_eq!(term.search_select_next().unwrap(), Some(0));
        assert_eq!(term.search_progress().unwrap().selected_index, Some(0));
        assert_eq!(term.search_select_next().unwrap(), Some(1));
        assert_eq!(term.search_select_next().unwrap(), Some(2));
        assert_eq!(term.search_select_next().unwrap(), Some(0));
        assert_eq!(term.search_progress().unwrap().selected_index, Some(0));
        assert_eq!(term.search_select_prev().unwrap(), Some(2));
        assert_eq!(term.search_select_prev().unwrap(), Some(1));
        assert_eq!(term.search_select_prev().unwrap(), Some(0));
        assert_eq!(term.search_progress().unwrap().selected_index, Some(0));
        assert!(!term.search_progress().unwrap().stale);
    }

    #[test]
    fn s2c4_search_without_matches_reports_no_value_and_recovers() {
        let mut term = s2c4_search_terminal();
        term.search_set_needle("does-not-exist").unwrap();
        let complete = term.search_step(8).unwrap();
        assert_eq!(complete.status, SearchStatus::Complete);
        assert_eq!(complete.total_matches, 0);
        assert_eq!(complete.selected_index, None);
        assert_eq!(term.search_select_next().unwrap(), None);
        assert_eq!(term.search_select_prev().unwrap(), None);
        assert_eq!(term.search_progress().unwrap().selected_index, None);

        // A new needle restarts from scratch and recovers matches.
        term.search_set_needle("alpha").unwrap();
        assert_eq!(
            term.search_progress().unwrap().status,
            SearchStatus::FeedRequired
        );
        let recovered = term.search_step(8).unwrap();
        assert_eq!(recovered.status, SearchStatus::Complete);
        assert_eq!(recovered.total_matches, 3);
        assert_eq!(term.search_select_next().unwrap(), Some(0));

        // Clearing the needle returns to idle and clears selected state.
        term.search_set_needle("").unwrap();
        assert_eq!(term.search_select_next().unwrap(), None);
        assert_eq!(term.search_select_prev().unwrap(), None);
        let cleared = term.search_progress().unwrap();
        assert_eq!(cleared.status, SearchStatus::Complete);
        assert_eq!(cleared.total_matches, 0);
        assert_eq!(cleared.selected_index, None);
    }

    #[test]
    fn s2c4_search_select_failure_seam_is_checked_and_recoverable() {
        let mut term = s2c4_search_terminal();
        term.search_set_needle("alpha").unwrap();
        term.search_step(8).unwrap();
        term.fail_next_search_select();
        let err = term.search_select_next().unwrap_err();
        assert!(
            matches!(
                err,
                GhosttyError::Result {
                    op: "ghostty_search_select_next",
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(term.search_progress().unwrap().selected_index, None);
        assert_eq!(term.search_select_next().unwrap(), Some(0));
        term.fail_next_search_select();
        let err = term.search_select_prev().unwrap_err();
        assert!(
            matches!(
                err,
                GhosttyError::Result {
                    op: "ghostty_search_select_prev",
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(term.search_select_prev().unwrap(), Some(2));
    }

    #[test]
    fn s2c4_search_preserves_terminal_user_selection_and_copy() {
        let mut term = GhosttyTerminal::new(20, 4).unwrap();
        term.feed(b"alpha one\r\nalpha two\r\nalpha three");
        term.select_all().unwrap();
        let before = term.copy_selection_text().unwrap();
        assert_eq!(before.as_deref(), Some("alpha one\nalpha two\nalpha three"));

        term.search_set_needle("alpha").unwrap();
        assert_eq!(term.search_step(8).unwrap().total_matches, 3);
        assert_eq!(term.search_select_next().unwrap(), Some(0));
        assert_eq!(term.search_select_next().unwrap(), Some(1));
        assert!(term.clear_selection().is_ok());

        // Re-create a user selection, then navigate search and verify the
        // search never overwrites the terminal-owned selection used by copy.
        term.select_all().unwrap();
        let before_nav = term.copy_selection_text().unwrap();
        assert_eq!(before_nav, before);
        assert_eq!(term.search_select_prev().unwrap(), Some(0));
        assert_eq!(
            term.copy_selection_text().unwrap(),
            before_nav,
            "search navigation must not replace the user's terminal selection"
        );
    }

    #[test]
    fn s2c4_search_uses_active_screen_counts_and_restores_primary() {
        let mut term = GhosttyTerminal::new(10, 4).unwrap();
        term.feed(b"alpha\r\nalpha\r\nalpha");
        term.search_set_needle("alpha").unwrap();
        let primary = term.search_step(8).unwrap();
        assert_eq!(primary.status, SearchStatus::Complete);
        assert_eq!(primary.total_matches, 3);
        assert!(!primary.stale);

        term.feed(b"\x1b[?1049hALT alpha\r\nalpha");
        let stale = term.search_progress().unwrap();
        assert!(stale.stale);
        assert_eq!(
            stale.total_matches, 3,
            "before feeding, the old screen's result is identifiable as stale"
        );
        let alt = term.search_step(8).unwrap();
        assert_eq!(alt.status, SearchStatus::Complete);
        assert_eq!(alt.total_matches, 2, "only alternate-screen matches count");
        assert!(!alt.stale);
        assert_eq!(term.search_select_next().unwrap(), Some(0));

        term.feed(b"\x1b[?1049l");
        assert!(term.search_progress().unwrap().stale);
        let restored = term.search_step(8).unwrap();
        assert_eq!(restored.status, SearchStatus::Complete);
        assert_eq!(
            restored.total_matches, 3,
            "primary-screen results are retained and restored"
        );
        assert!(!restored.stale);
    }

    #[test]
    fn s2c4_search_selected_span_is_owned_and_invalidated_by_mutation() {
        let mut term = s2c4_search_terminal();
        term.search_set_needle("alpha").unwrap();
        term.search_step(8).unwrap();
        assert_eq!(
            term.search_selected_span(20, 4).unwrap(),
            SearchSnapshot::Fresh(None)
        );

        assert_eq!(term.search_select_next().unwrap(), Some(0));
        let first = term.search_selected_span(20, 4).unwrap();
        let spans = match first {
            SearchSnapshot::Fresh(Some(match_spans)) => match_spans,
            other => panic!("expected an owned selected match snapshot, got {other:?}"),
        };
        assert!(!spans.spans.is_empty());
        for span in &spans.spans {
            assert!(span.row < 4, "{span:?}");
            assert!(span.start_col <= span.end_col, "{span:?}");
            assert!(span.end_col < 20, "{span:?}");
        }

        // Manual output invalidates the stored untracked snapshot; the adapter
        // refuses to read or convert it until a fresh feed/selection.
        term.feed(b"\r\nalpha four");
        assert_eq!(
            term.search_selected_span(20, 4).unwrap(),
            SearchSnapshot::Stale
        );
        assert_eq!(
            term.search_viewport_spans(20, 4).unwrap(),
            SearchSnapshot::Stale
        );
        term.search_step(8).unwrap();
        assert!(matches!(
            term.search_viewport_spans(20, 4).unwrap(),
            SearchSnapshot::Fresh(_)
        ));
        assert!(
            term.search_select_next().unwrap().is_some(),
            "navigation still works after refreshing the search"
        );
        assert!(matches!(
            term.search_selected_span(20, 4).unwrap(),
            SearchSnapshot::Fresh(Some(_))
        ));
    }

    #[test]
    fn s2c4_search_navigation_refreshes_viewport_matches_after_scroll() {
        let mut term = GhosttyTerminal::new(10, 4).unwrap();
        let content = (0..5_000)
            .map(|row| match row {
                0 | 4_999 => format!("alpha {row}"),
                _ => format!("line {row}"),
            })
            .collect::<Vec<_>>()
            .join("\r\n");
        term.feed(content.as_bytes());
        term.search_set_needle("alpha").unwrap();
        let complete = term.search_step(64).unwrap();
        assert_eq!(complete.status, SearchStatus::Complete);
        assert_eq!(complete.total_matches, 2);

        let initial = term.search_viewport_spans(10, 4).unwrap();
        assert!(matches!(initial, SearchSnapshot::Fresh(ref matches) if matches.len() == 1));
        let initial_top = term.viewport_top_screen_row().unwrap();

        // The first match is already visible; the second is on a distant
        // older page and requires scrolling the authoritative viewport.
        assert_eq!(term.search_select_next().unwrap(), Some(0));
        assert_eq!(term.search_select_next().unwrap(), Some(1));
        assert_ne!(
            term.viewport_top_screen_row().unwrap(),
            initial_top,
            "the selected older match must actually move the viewport"
        );
        let selected = match term.search_selected_span(10, 4).unwrap() {
            SearchSnapshot::Fresh(Some(selected)) => selected,
            other => panic!("expected selected match in scrolled viewport, got {other:?}"),
        };
        let viewport = match term.search_viewport_spans(10, 4).unwrap() {
            SearchSnapshot::Fresh(matches) => matches,
            other => panic!("expected fresh viewport matches after navigation, got {other:?}"),
        };
        assert!(
            viewport.iter().any(|visible| visible == &selected),
            "viewport match cache must be refreshed after navigation scroll: selected={selected:?}, viewport={viewport:?}"
        );
    }

    #[test]
    fn s2c4_search_viewport_spans_skip_page_scoped_offscreen_matches() {
        let mut term = GhosttyTerminal::new(10, 4).unwrap();
        let content = "L0 alpha\r\nL1 x\r\nL2 alpha\r\nL3 y\r\nL4 z\r\nL5 alpha\r\nL6 w\r\nL7 q";
        term.feed(content.as_bytes());
        term.search_set_needle("alpha").unwrap();
        let complete = term.search_step(8).unwrap();
        assert_eq!(complete.status, SearchStatus::Complete);
        assert_eq!(complete.total_matches, 3);

        let spans = match term.search_viewport_spans(10, 4).unwrap() {
            SearchSnapshot::Fresh(matches) => matches,
            other => panic!("expected fresh viewport spans, got {other:?}"),
        };
        assert_eq!(
            spans,
            vec![SearchMatchSpans {
                spans: vec![SearchSpan {
                    row: 1,
                    start_col: 3,
                    end_col: 7,
                }],
            }],
            "only the visible match is presented; page-scoped offscreen matches are clipped away"
        );

        // No matches: fresh empty list, distinct from stale/error.
        term.search_set_needle("absent").unwrap();
        term.search_step(8).unwrap();
        assert_eq!(
            term.search_viewport_spans(10, 4).unwrap(),
            SearchSnapshot::Fresh(Vec::new())
        );
    }

    #[test]
    fn s2c4_search_wrapped_match_clips_to_visible_viewport_rows() {
        // Width 5, height 2; content wraps into 3 rows: "abcde",
        // "fghij", "klmno". The viewport shows the last two rows, so the
        // match begins one row above the viewport.
        let mut term = GhosttyTerminal::new(5, 2).unwrap();
        term.feed(b"abcdefghijklmno");
        term.search_set_needle("cdefghijklmno").unwrap();
        let complete = term.search_step(8).unwrap();
        assert_eq!(complete.status, SearchStatus::Complete);
        assert_eq!(complete.total_matches, 1);

        let spans = match term.search_viewport_spans(5, 2).unwrap() {
            SearchSnapshot::Fresh(matches) => matches,
            other => panic!("expected fresh clipped spans, got {other:?}"),
        };
        assert_eq!(
            spans,
            vec![SearchMatchSpans {
                spans: vec![
                    SearchSpan {
                        row: 0,
                        start_col: 0,
                        end_col: 4,
                    },
                    SearchSpan {
                        row: 1,
                        start_col: 0,
                        end_col: 4,
                    },
                ],
            }],
            "a multi-row match whose start endpoint is outside the viewport must keep visible cells"
        );
    }

    #[test]
    fn s2c4_search_span_allocation_cap_and_buffer_retry_are_bounded() {
        let mut term = s2c4_search_terminal();
        term.search_set_needle("alpha").unwrap();
        term.search_step(8).unwrap();

        let before = term.search_buffer_fill_calls();
        let capped = term.search_viewport_spans_bounded(20, 4, 0).unwrap_err();
        assert!(
            matches!(
                capped,
                GhosttyError::OutputLimitExceeded {
                    op: "ghostty_search_get(viewport_matches)",
                    needed
                } if needed > 0
                    && needed % std::mem::size_of::<GhosttySelection>() == 0
            ),
            "{capped:?}"
        );
        assert_eq!(
            term.search_buffer_fill_calls(),
            before,
            "over-cap preflight must not allocate or fill a buffer"
        );

        // Checked entry-to-byte multiplication rejects an impossible buffer
        // size even before the cap comparison.
        let overflow = search_buffer_bytes(usize::MAX, usize::MAX, "op").unwrap_err();
        assert!(
            matches!(
                overflow,
                GhosttyError::OutputLimitExceeded {
                    op: "op",
                    needed: usize::MAX
                }
            ),
            "{overflow:?}"
        );

        // One synthetic OUT_OF_SPACE retry succeeds with the real library.
        term.fail_search_buffer_out_of_space(1);
        let retried = term.search_viewport_spans(20, 4).unwrap();
        assert!(matches!(retried, SearchSnapshot::Fresh(ref matches) if !matches.is_empty()));
        assert!(term.search_buffer_fill_calls() > before);

        // Repeated OUT_OF_SPACE stops at the fixed attempt bound.
        let before_bounded = term.search_buffer_fill_calls();
        term.fail_search_buffer_out_of_space(32);
        let exhausted = term.search_viewport_spans(20, 4).unwrap_err();
        assert!(
            matches!(
                exhausted,
                GhosttyError::Result {
                    op: "ghostty_search_get(viewport_matches)",
                    code: RESULT_OUT_OF_SPACE
                }
            ),
            "{exhausted:?}"
        );
        assert_eq!(
            term.search_buffer_fill_calls() - before_bounded,
            MAX_SEARCH_BUFFER_ATTEMPTS,
            "buffer filling retries only within the fixed bound"
        );
    }

    #[test]
    fn s2c4_search_span_errors_and_invalid_dimensions_fail_closed() {
        let mut term = s2c4_search_terminal();
        term.search_set_needle("alpha").unwrap();
        term.search_step(8).unwrap();

        for (cols, rows) in [(0, 4), (20, 0)] {
            assert!(matches!(
                term.search_viewport_spans(cols, rows),
                Err(GhosttyError::InvalidDimensions { .. })
            ));
            assert!(matches!(
                term.search_selected_span(cols, rows),
                Err(GhosttyError::InvalidDimensions { .. })
            ));
        }

        term.fail_next_search_get();
        let err = term.search_viewport_spans(20, 4).unwrap_err();
        assert!(
            matches!(
                err,
                GhosttyError::Result {
                    op: "ghostty_search_get(viewport_matches)",
                    ..
                }
            ),
            "{err:?}"
        );
        // Failure is not cached: the next call still succeeds.
        assert!(matches!(
            term.search_viewport_spans(20, 4).unwrap(),
            SearchSnapshot::Fresh(_)
        ));
    }

    /// A reply batch that exceeds the 64 KiB per-feed byte limit is rejected
    /// in full: no earlier accepted reply survives in the pending batch.
    #[test]
    fn pty_reply_batch_rejects_byte_overflow_without_prefix() {
        let mut sink = PtyReplySink::default();
        // An earlier, otherwise-acceptable reply.
        let accepted = [b'x'; 128];
        super::on_write_pty(
            std::ptr::null_mut(),
            &mut sink as *mut PtyReplySink as *mut std::ffi::c_void,
            accepted.as_ptr(),
            accepted.len(),
        );
        // A single reply that pushes the batch over the 64 KiB limit while the
        // callback count stays far below 4,096.
        let overflowing = [b'y'; 64 * 1024 + 1];
        super::on_write_pty(
            std::ptr::null_mut(),
            &mut sink as *mut PtyReplySink as *mut std::ffi::c_void,
            overflowing.as_ptr(),
            overflowing.len(),
        );
        assert!(
            sink.replies.borrow().is_empty(),
            "overflowed byte batch must be rejected in full, but retained {:?} replies",
            sink.replies.borrow().len()
        );
        assert!(*sink.overflowed.borrow());
    }

    /// A reply batch that exceeds the 4,096 per-feed callback limit is
    /// rejected in full: no earlier accepted reply survives in the pending
    /// batch.
    #[test]
    fn pty_reply_batch_rejects_callback_overflow_without_prefix() {
        let mut sink = PtyReplySink::default();
        // Fill up to the accepted limit.
        for _ in 0..4096 {
            let byte = b"z";
            super::on_write_pty(
                std::ptr::null_mut(),
                &mut sink as *mut PtyReplySink as *mut std::ffi::c_void,
                byte.as_ptr(),
                byte.len(),
            );
        }
        // One more callback pushes the batch over the limit while total bytes
        // stay far below 64 KiB.
        let byte = b"w";
        super::on_write_pty(
            std::ptr::null_mut(),
            &mut sink as *mut PtyReplySink as *mut std::ffi::c_void,
            byte.as_ptr(),
            byte.len(),
        );
        assert!(
            sink.replies.borrow().is_empty(),
            "overflowed callback batch must be rejected in full, but retained {:?} replies",
            sink.replies.borrow().len()
        );
        assert!(*sink.overflowed.borrow());
    }

    /// Exactly 64 KiB across multiple callbacks is accepted in full, in
    /// callback order, without overflow.
    #[test]
    fn pty_reply_batch_accepts_exact_byte_limit_in_order() {
        let mut sink = PtyReplySink::default();
        let chunk_count = 64usize;
        for i in 0..chunk_count {
            let chunk = [b'a' + (i as u8 % 26); 1024];
            super::on_write_pty(
                std::ptr::null_mut(),
                &mut sink as *mut PtyReplySink as *mut std::ffi::c_void,
                chunk.as_ptr(),
                chunk.len(),
            );
        }
        let replies = sink.replies.borrow();
        assert_eq!(replies.len(), chunk_count);
        assert_eq!(replies.iter().map(|r| r.len()).sum::<usize>(), 64 * 1024);
        assert!(!*sink.overflowed.borrow());
        for (i, reply) in replies.iter().enumerate() {
            assert!(reply.iter().all(|&b| b == b'a' + (i as u8 % 26)));
        }
    }

    /// Exactly 4,096 callbacks with aggregate bytes below 64 KiB are accepted
    /// in full, in callback order, without overflow.
    #[test]
    fn pty_reply_batch_accepts_exact_callback_limit_in_order() {
        let mut sink = PtyReplySink::default();
        for i in 0..4096usize {
            let byte = [b'a' + (i as u8 % 26)];
            super::on_write_pty(
                std::ptr::null_mut(),
                &mut sink as *mut PtyReplySink as *mut std::ffi::c_void,
                byte.as_ptr(),
                byte.len(),
            );
        }
        let replies = sink.replies.borrow();
        assert_eq!(replies.len(), 4096);
        assert_eq!(replies.iter().map(|r| r.len()).sum::<usize>(), 4096);
        assert!(!*sink.overflowed.borrow());
        for (i, reply) in replies.iter().enumerate() {
            assert_eq!(reply, &[b'a' + (i as u8 % 26)]);
        }
    }

    /// A fresh sink (drained/reset) accepts a full batch again after an
    /// overflow rejected the previous one.
    #[test]
    fn pty_reply_batch_fresh_sink_accepts_after_overflow() {
        let mut sink = PtyReplySink::default();
        let overflowing = [b'y'; 64 * 1024 + 1];
        super::on_write_pty(
            std::ptr::null_mut(),
            &mut sink as *mut PtyReplySink as *mut std::ffi::c_void,
            overflowing.as_ptr(),
            overflowing.len(),
        );
        assert!(sink.replies.borrow().is_empty());
        assert!(*sink.overflowed.borrow());

        // Fresh feed/sink resets the per-feed budget.
        let mut fresh = PtyReplySink::default();
        let chunk = [b'q'; 1024];
        for _ in 0..64 {
            super::on_write_pty(
                std::ptr::null_mut(),
                &mut fresh as *mut PtyReplySink as *mut std::ffi::c_void,
                chunk.as_ptr(),
                chunk.len(),
            );
        }
        assert_eq!(fresh.replies.borrow().len(), 64);
        assert_eq!(
            fresh
                .replies
                .borrow()
                .iter()
                .map(|r| r.len())
                .sum::<usize>(),
            64 * 1024
        );
        assert!(!*fresh.overflowed.borrow());
    }

    /// Arithmetic in the reply budget must fail closed: when an accumulator is
    /// already at `usize::MAX`, adding a valid one-byte reply must be treated
    /// as overflow rather than wrapping to zero and retaining the reply.
    #[test]
    fn pty_reply_budget_byte_arithmetic_overflow_fails_closed() {
        let mut sink = PtyReplySink::default();
        *sink.feed_bytes.borrow_mut() = usize::MAX;
        let byte = *b"q";
        super::on_write_pty(
            std::ptr::null_mut(),
            &mut sink as *mut PtyReplySink as *mut std::ffi::c_void,
            byte.as_ptr(),
            byte.len(),
        );
        assert!(
            sink.replies.borrow().is_empty(),
            "wrapped byte arithmetic must not retain a reply, but retained {:?}",
            sink.replies.borrow().len()
        );
        assert!(*sink.overflowed.borrow());
    }

    #[test]
    fn pty_reply_sink_rejects_null_data_without_silently_retaining_prefix() {
        let mut sink = PtyReplySink::default();
        let byte = *b"p";
        let userdata = &mut sink as *mut PtyReplySink as *mut std::ffi::c_void;
        super::on_write_pty(std::ptr::null_mut(), userdata, byte.as_ptr(), byte.len());
        super::on_write_pty(std::ptr::null_mut(), userdata, std::ptr::null(), 1);

        assert!(
            *sink.overflowed.borrow(),
            "invalid nonempty callback must fail the whole feed"
        );
        assert!(
            sink.replies.borrow().is_empty(),
            "invalid callback must reject the already retained prefix"
        );
    }

    /// Same invariant for the callback counter.
    #[test]
    fn pty_reply_budget_callback_arithmetic_overflow_fails_closed() {
        let mut sink = PtyReplySink::default();
        *sink.feed_callbacks.borrow_mut() = usize::MAX;
        let byte = *b"q";
        super::on_write_pty(
            std::ptr::null_mut(),
            &mut sink as *mut PtyReplySink as *mut std::ffi::c_void,
            byte.as_ptr(),
            byte.len(),
        );
        assert!(
            sink.replies.borrow().is_empty(),
            "wrapped callback arithmetic must not retain a reply, but retained {:?}",
            sink.replies.borrow().len()
        );
        assert!(*sink.overflowed.borrow());
    }
}

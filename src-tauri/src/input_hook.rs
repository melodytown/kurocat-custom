use serde::Serialize;
#[cfg(windows)]
use std::sync::atomic::AtomicI32;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum InputEvent {
    KeyDown {
        vk: u32,
        scan: u32,
        repeat: bool,
    },
    KeyUp {
        vk: u32,
        scan: u32,
    },
    #[cfg(target_os = "macos")]
    Trackpad {
        points: Vec<crate::trackpad::PadPoint>,
    },
    MouseDown {
        button: String,
        #[cfg(target_os = "macos")]
        #[serde(skip_serializing_if = "Option::is_none")]
        point: Option<crate::trackpad::PadPoint>,
    },
    MouseUp {
        button: String,
    },
    MouseWheel {
        delta: i16,
    },
    MouseMove {
        x: i32,
        y: i32,
        nx: f64,
        ny: f64,
    },
    PrivacyTyping,
}

#[allow(dead_code)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
enum KeySource {
    Primary = 0, // Windows WH_KEYBOARD_LL or macOS CGEventTap
    Hid = 1,     // macOS IOHIDManager (Karabiner VirtualHIDKeyboard / external BT keyboards)
    AppKit = 2,  // macOS NSEvent global monitor (Accessibility-backed passive fallback, #63)
}

enum RawHookMsg {
    KeyDown {
        vk: u32,
        scan: u32,
        source: KeySource,
    },
    KeyUp {
        vk: u32,
        scan: u32,
        source: KeySource,
    },
    MouseDown(&'static str),
    MouseUp(&'static str),
    MouseWheel(i16),
    MouseMove {
        x: i32,
        y: i32,
    },
}

static HOOK_TX: OnceLock<mpsc::SyncSender<RawHookMsg>> = OnceLock::new();
static KEY_EVENTS_RECEIVED: AtomicU64 = AtomicU64::new(0);
static ALT_HELD: AtomicBool = AtomicBool::new(false);
static HOOKS_PAUSED: AtomicBool = AtomicBool::new(false);
static PASSWORD_PRIVACY_ACTIVE: AtomicBool = AtomicBool::new(false);
static EXPRESSION_HOTKEYS_ENABLED: AtomicBool = AtomicBool::new(true);
static PAUSE_HOTKEY_SPEC: OnceLock<std::sync::Mutex<String>> = OnceLock::new();
/// 0 = disabled, 1 = active/registered, 2 = conflict/unavailable
static PAUSE_HOTKEY_STATE: AtomicU32 = AtomicU32::new(0);
#[cfg(windows)]
static PASSIVE_RAW_INPUT_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Switches Windows global capture between normal low-level hooks (`WH_MOUSE_LL`/`WH_KEYBOARD_LL`)
/// and zero-blocking passive Raw Input (`RIDEV_INPUTSINK`) when heavy CAD/GPU/game apps are
/// foreground so Windows `RawInputThread` is never blocked synchronously on mouse/key events.
pub fn set_passive_raw_input_mode(enabled: bool) {
    #[cfg(windows)]
    {
        let prev = PASSIVE_RAW_INPUT_REQUESTED.swap(enabled, Ordering::SeqCst);
        if prev != enabled {
            let tid = WIN_HOOK_TID.load(Ordering::SeqCst);
            if tid != 0 {
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                        tid,
                        WM_KURO_SET_PASSIVE_RAW_INPUT,
                        enabled as usize,
                        0,
                    );
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = enabled;
    }
}

#[cfg(target_os = "macos")]
pub fn trackpad_suspended() -> bool {
    HOOKS_PAUSED.load(Ordering::Relaxed) || PASSWORD_PRIVACY_ACTIVE.load(Ordering::Relaxed)
}

pub fn set_password_privacy_active(active: bool) {
    PASSWORD_PRIVACY_ACTIVE.store(active, Ordering::SeqCst);
}

pub fn set_expression_hotkeys_enabled(enabled: bool) {
    EXPRESSION_HOTKEYS_ENABLED.store(enabled, Ordering::Relaxed);
}

fn pause_hotkey_store() -> &'static std::sync::Mutex<String> {
    PAUSE_HOTKEY_SPEC.get_or_init(|| std::sync::Mutex::new(crate::config::default_pause_hotkey()))
}

pub fn pause_hotkey_status() -> &'static str {
    match PAUSE_HOTKEY_STATE.load(Ordering::SeqCst) {
        1 => "active",
        2 => "conflict",
        _ => "disabled",
    }
}

pub fn set_pause_hotkey(spec: &str) {
    let normalized = crate::config::normalize_pause_hotkey(spec);
    if let Ok(mut guard) = pause_hotkey_store().lock() {
        *guard = normalized.clone();
    }
    #[cfg(windows)]
    {
        let tid = WIN_HOOK_TID.load(Ordering::SeqCst);
        if tid != 0 {
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                    tid,
                    WM_KURO_SET_PAUSE_HOTKEY,
                    0,
                    0,
                );
            }
        } else if normalized.is_empty() {
            PAUSE_HOTKEY_STATE.store(0, Ordering::SeqCst);
        }
    }
    #[cfg(not(windows))]
    {
        let state = if crate::config::parse_pause_hotkey_vk(&normalized).is_some() {
            1
        } else {
            0
        };
        PAUSE_HOTKEY_STATE.store(state, Ordering::SeqCst);
    }
}
#[cfg(windows)]
static WIN_HOOK_TID: AtomicU32 = AtomicU32::new(0);
#[cfg(windows)]
static LAST_HOOK_MOUSE_MS: AtomicU32 = AtomicU32::new(0);
#[cfg(windows)]
static LAST_HOOK_MOUSE_X: AtomicI32 = AtomicI32::new(i32::MIN);
#[cfg(windows)]
static LAST_HOOK_MOUSE_Y: AtomicI32 = AtomicI32::new(i32::MIN);
#[cfg(windows)]
static WIN_HOOK_LEFT_DOWN: AtomicBool = AtomicBool::new(false);
static PEN_EPOCH: OnceLock<Instant> = OnceLock::new();
static PEN_LAST_SEEN_MS: AtomicU64 = AtomicU64::new(0);
static MOUSE_LAST_SEEN_MS: AtomicU64 = AtomicU64::new(0);
static FOCUS_TRIGGER_INPUT_MS: AtomicU64 = AtomicU64::new(0);

#[inline]
fn monotonic_ms() -> u64 {
    let base = PEN_EPOCH.get_or_init(Instant::now);
    (base.elapsed().as_millis() as u64).saturating_add(1)
}

#[inline]
pub(crate) fn record_focus_trigger_input() {
    FOCUS_TRIGGER_INPUT_MS.store(monotonic_ms(), Ordering::Relaxed);
}

/// Returns `true` when any keyboard key press or mouse button click happened within `window_ms`.
/// Lets the background privacy watcher back off cross-process UIA queries while the user is only
/// moving the cursor/reading, yet react instantly the moment they click or press Tab/type.
pub fn has_recent_key_or_click(window_ms: u64) -> bool {
    let ts = FOCUS_TRIGGER_INPUT_MS.load(Ordering::Relaxed);
    if ts == 0 {
        return false;
    }
    monotonic_ms().saturating_sub(ts) <= window_ms
}

/// Official Microsoft Windows Ink / Pen signature carried in `MSLLHOOKSTRUCT.dwExtraInfo`:
/// `(extra_info & 0xFFFFFF00) == 0xFF515700` marks pen/touch synthesis; bit `0x80` marks touch,
/// while bit `0x80 == 0` marks a stylus / drawing-tablet pen!
#[inline]
pub fn is_windows_pen_extra_info(extra_info: usize) -> bool {
    const MI_WP_SIGNATURE: usize = 0xFF51_5700;
    const SIGNATURE_MASK: usize = 0xFFFF_FF00;
    const TOUCH_MASK: usize = 0x0000_0080;
    (extra_info & SIGNATURE_MASK) == MI_WP_SIGNATURE && (extra_info & TOUCH_MASK) == 0
}

#[inline]
pub(crate) fn record_pen_input() {
    PEN_LAST_SEEN_MS.store(monotonic_ms(), Ordering::Relaxed);
}

#[inline]
pub(crate) fn record_regular_mouse_input() {
    MOUSE_LAST_SEEN_MS.store(monotonic_ms(), Ordering::Relaxed);
}

/// Returns `true` when live stylus/pen input was observed recently and the user has not
/// switched back to a regular mouse for >= 900 ms afterwards.
pub fn is_live_pen_active() -> bool {
    let pen = PEN_LAST_SEEN_MS.load(Ordering::Relaxed);
    if pen == 0 {
        return false;
    }
    let now = monotonic_ms();
    if now.saturating_sub(pen) > 6_000 {
        return false;
    }
    let mouse = MOUSE_LAST_SEEN_MS.load(Ordering::Relaxed);
    if mouse > pen.saturating_add(900) {
        return false;
    }
    true
}

#[cfg(windows)]
const WM_KURO_PAUSE_TOGGLE: u32 = 0x8007; // WM_APP + 7
#[cfg(windows)]
const WM_KURO_SET_PAUSE_HOTKEY: u32 = 0x8008; // WM_APP + 8
#[cfg(windows)]
const WM_KURO_SET_PASSIVE_RAW_INPUT: u32 = 0x8009; // WM_APP + 9
#[cfg(windows)]
const HOTKEY_ID_PAUSE_GUARD: i32 = 0x4B50; // 'KP'

/// Queries Windows logical primary mouse button state via `GetAsyncKeyState`, properly
/// honoring left-handed swapped mouse buttons (`SM_SWAPBUTTON`).
#[cfg(windows)]
pub fn win_async_primary_button_down() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SWAPBUTTON};
    unsafe {
        let primary_vk = if GetSystemMetrics(SM_SWAPBUTTON) != 0 {
            VK_RBUTTON as i32
        } else {
            VK_LBUTTON as i32
        };
        (GetAsyncKeyState(primary_vk) as u16 & 0x8000) != 0
    }
}

/// Returns the latest logical left-button state observed by `WH_MOUSE_LL` (already post-swap,
/// and also catches precision touchpad tap-drag / virtual mouse drivers).
#[cfg(windows)]
pub fn win_hook_left_button_down() -> bool {
    WIN_HOOK_LEFT_DOWN.load(Ordering::Acquire)
}

fn is_alt_vk(vk: u32) -> bool {
    matches!(vk, 0x12 | 0xA4 | 0xA5)
}

fn resolve_expression_hotkey(vk: u32) -> Option<&'static str> {
    match vk {
        0x31 | 0x61 => Some("happy"), // 1 / Num1
        0x32 | 0x62 => Some("angry"), // 2 / Num2
        0x33 | 0x63 => Some("boop"),  // 3 / Num3
        0x34 | 0x64 => Some("chin"),  // 4 / Num4
        0x35 | 0x65 => Some("dizzy"), // 5 / Num5
        0x36 | 0x66 => Some("sleep"), // 6 / Num6
        0x30 | 0x60 => Some("wake"),  // 0 / Num0
        _ => None,
    }
}

fn modifiers_match_expression_hotkey(logical_pressed: &[bool; 512], alt_flag: bool) -> bool {
    let alt = alt_flag || logical_pressed[0x12] || logical_pressed[0xA4] || logical_pressed[0xA5];
    let shift = logical_pressed[0x10] || logical_pressed[0xA0] || logical_pressed[0xA1];
    let ctrl = logical_pressed[0x11] || logical_pressed[0xA2] || logical_pressed[0xA3];
    alt && shift && !ctrl
}

/// Cross-platform modifier & trigger tracker used on macOS and Linux so the user's custom
/// global Pause/Resume hotkey works both to pause AND to resume while `HOOKS_PAUSED` is active
/// (without forwarding any keystrokes while paused or during password privacy mode).
#[cfg(any(not(windows), test))]
#[derive(Default)]
struct PauseHotkeyMatcher {
    ctrl_mask: u8,
    alt_mask: u8,
    shift_mask: u8,
    meta_mask: u8,
    active_trigger_vk: Option<u32>,
}

#[cfg(any(not(windows), test))]
impl PauseHotkeyMatcher {
    fn new() -> Self {
        Self::default()
    }

    fn update_modifier(&mut self, vk: u32, down: bool) -> bool {
        let apply = |mask: &mut u8, bit: u8| {
            if down {
                *mask |= bit;
            } else {
                *mask &= !bit;
            }
        };
        match vk {
            0x11 => apply(&mut self.ctrl_mask, 1),
            0xA2 => apply(&mut self.ctrl_mask, 2),
            0xA3 => apply(&mut self.ctrl_mask, 4),
            0x12 => apply(&mut self.alt_mask, 1),
            0xA4 => apply(&mut self.alt_mask, 2),
            0xA5 => apply(&mut self.alt_mask, 4),
            0x10 => apply(&mut self.shift_mask, 1),
            0xA0 => apply(&mut self.shift_mask, 2),
            0xA1 => apply(&mut self.shift_mask, 4),
            0x5B => apply(&mut self.meta_mask, 1),
            0x5C => apply(&mut self.meta_mask, 2),
            _ => return false,
        }
        true
    }

    fn on_key_down(&mut self, vk: u32, spec: &str, treat_meta_as_ctrl: bool) -> bool {
        if self.update_modifier(vk, true) {
            return false;
        }
        let Some((req_ctrl, req_alt, req_shift, req_vk)) = crate::config::parse_pause_hotkey_vk(spec)
        else {
            return false;
        };
        if vk != req_vk {
            return false;
        }
        let ctrl = self.ctrl_mask != 0;
        let alt = self.alt_mask != 0;
        let shift = self.shift_mask != 0;
        let meta = self.meta_mask != 0;
        let effective_ctrl = ctrl || (treat_meta_as_ctrl && meta);
        let extra_meta = !treat_meta_as_ctrl && meta;
        if effective_ctrl == req_ctrl && alt == req_alt && shift == req_shift && !extra_meta {
            if self.active_trigger_vk == Some(vk) {
                return false;
            }
            self.active_trigger_vk = Some(vk);
            return true;
        }
        false
    }

    fn on_key_up(&mut self, vk: u32) {
        let _ = self.update_modifier(vk, false);
        if self.active_trigger_vk == Some(vk) {
            self.active_trigger_vk = None;
        }
    }
}

pub fn is_alt_pressed() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_MENU};
        let async_down = unsafe { (GetAsyncKeyState(VK_MENU as i32) as u16 & 0x8000) != 0 };
        if async_down {
            return true;
        }
    }
    #[cfg(target_os = "macos")]
    {
        if macos_hook::is_alt_pressed() {
            return true;
        }
    }
    #[cfg(target_os = "linux")]
    {
        if linux_hook::is_alt_pressed() {
            return true;
        }
    }
    ALT_HELD.load(Ordering::Relaxed)
}

pub fn set_hooks_paused(paused: bool) {
    HOOKS_PAUSED.store(paused, Ordering::SeqCst);
    if paused {
        ALT_HELD.store(false, Ordering::Relaxed);
        #[cfg(windows)]
        WIN_HOOK_LEFT_DOWN.store(false, Ordering::Release);
    }
    #[cfg(windows)]
    {
        let tid = WIN_HOOK_TID.load(Ordering::SeqCst);
        if tid != 0 {
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                    tid,
                    WM_KURO_PAUSE_TOGGLE,
                    paused as usize,
                    0,
                );
            }
        }
    }
}

/// Deduplicates held key repeats AND cross-source duplicates when macOS CGEventTap
/// and IOHIDManager both report the same physical or Karabiner-synthesized keystroke.
struct KeyDeduplicator {
    logical_pressed: [bool; 512],
    last_down: [Option<(Instant, KeySource)>; 512],
}

impl KeyDeduplicator {
    fn new() -> Self {
        Self {
            logical_pressed: [false; 512],
            last_down: [None; 512],
        }
    }

    /// Returns `Some(repeat)` if a `KeyDown` should be emitted, or `None` if suppressed
    /// as a cross-source duplicate.
    fn on_key_down(&mut self, vk: u32, source: KeySource, now: Instant) -> Option<bool> {
        let idx = vk as usize;
        if idx >= 512 {
            return Some(false);
        }
        if self.logical_pressed[idx] {
            if let Some((_, prev_src)) = self.last_down[idx] {
                if prev_src != source {
                    // Shadow event from the parallel capture channel while key is already held.
                    return None;
                }
            }
            return Some(true);
        }
        // Guard against micro-tap race: channel A delivered Down+Up, then channel B delivers
        // the same keystroke's Down a few ms later.
        if let Some((prev_at, prev_src)) = self.last_down[idx] {
            if prev_src != source && now.duration_since(prev_at) < Duration::from_millis(40) {
                return None;
            }
        }
        self.logical_pressed[idx] = true;
        self.last_down[idx] = Some((now, source));
        Some(false)
    }

    /// Returns `true` if a `KeyUp` should be emitted.
    fn on_key_up(&mut self, vk: u32, _source: KeySource) -> bool {
        let idx = vk as usize;
        if idx >= 512 {
            return true;
        }
        if !self.logical_pressed[idx] {
            return false;
        }
        self.logical_pressed[idx] = false;
        true
    }
}

/// Maps USB HID Usage ID (Usage Page 0x07: Keyboard/Keypad) to Windows VK codes
/// used by the KuroCat frontend keyboard layout.
#[allow(dead_code)]
pub fn hid_usage_to_vk(usage: u32) -> Option<u32> {
    let vk = match usage {
        // Letters A..Z (0x04..=0x1D)
        0x04..=0x1D => 0x41 + (usage - 0x04),
        // Digits 1..9 (0x1E..=0x26), 0 (0x27)
        0x1E..=0x26 => 0x31 + (usage - 0x1E),
        0x27 => 0x30,
        // Control & editing
        0x28 => 0x0D, // Return / Enter
        0x29 => 0x1B, // Escape
        0x2A => 0x08, // Backspace (Delete)
        0x2B => 0x09, // Tab
        0x2C => 0x20, // Space
        // Punctuation
        0x2D => 0xBD, // -
        0x2E => 0xBB, // =
        0x2F => 0xDB, // [
        0x30 => 0xDD, // ]
        0x31 | 0x32 => 0xDC, // \ and Non-US #
        0x33 => 0xBA, // ;
        0x34 => 0xDE, // '
        0x35 => 0xC0, // `
        0x36 => 0xBC, // ,
        0x37 => 0xBE, // .
        0x38 => 0xBF, // /
        0x39 => 0x14, // CapsLock
        // Function keys F1..F12 (0x3A..=0x45)
        0x3A..=0x45 => 0x70 + (usage - 0x3A),
        // Navigation
        0x49 => 0x2D, // Insert
        0x4A => 0x24, // Home
        0x4B => 0x21, // PageUp
        0x4C => 0x2E, // Forward Delete
        0x4D => 0x23, // End
        0x4E => 0x22, // PageDown
        0x4F => 0x27, // Right
        0x50 => 0x25, // Left
        0x51 => 0x28, // Down
        0x52 => 0x26, // Up
        // Numpad
        0x53 => 0x90,  // NumLock / Clear
        0x54 => 0x6F,  // Numpad /
        0x55 => 0x6A,  // Numpad *
        0x56 => 0x6D,  // Numpad -
        0x57 => 0x6B,  // Numpad +
        0x58 => 0x10D, // Numpad Enter
        0x59..=0x61 => 0x61 + (usage - 0x59), // Numpad 1..9
        0x62 => 0x60,  // Numpad 0
        0x63 => 0x6E,  // Numpad .
        // Modifiers
        0xE0 => 0xA2, // Left Control
        0xE1 => 0xA0, // Left Shift
        0xE2 => 0xA4, // Left Option / Alt
        0xE3 => 0x5B, // Left Command / GUI
        0xE4 => 0xA3, // Right Control
        0xE5 => 0xA1, // Right Shift
        0xE6 => 0xA5, // Right Option / Alt
        0xE7 => 0x5C, // Right Command / GUI
        _ => return None,
    };
    Some(vk)
}

/// Maps Linux evdev keycodes (`<linux/input-event-codes.h>`, also X11 evdev keycode - 8)
/// to Windows VK codes used by the KuroCat frontend keyboard layout.
#[allow(dead_code)]
pub fn linux_evdev_to_vk(code: u16) -> Option<u32> {
    let vk = match code {
        1 => 0x1B,   // KEY_ESC
        2..=10 => 0x31 + (code as u32 - 2), // KEY_1..KEY_9
        11 => 0x30,  // KEY_0
        12 => 0xBD,  // KEY_MINUS
        13 => 0xBB,  // KEY_EQUAL
        14 => 0x08,  // KEY_BACKSPACE
        15 => 0x09,  // KEY_TAB
        16 => 0x51,  // Q
        17 => 0x57,  // W
        18 => 0x45,  // E
        19 => 0x52,  // R
        20 => 0x54,  // T
        21 => 0x59,  // Y
        22 => 0x55,  // U
        23 => 0x49,  // I
        24 => 0x4F,  // O
        25 => 0x50,  // P
        26 => 0xDB,  // KEY_LEFTBRACE [
        27 => 0xDD,  // KEY_RIGHTBRACE ]
        28 => 0x0D,  // KEY_ENTER
        29 => 0xA2,  // KEY_LEFTCTRL
        30 => 0x41,  // A
        31 => 0x53,  // S
        32 => 0x44,  // D
        33 => 0x46,  // F
        34 => 0x47,  // G
        35 => 0x48,  // H
        36 => 0x4A,  // J
        37 => 0x4B,  // K
        38 => 0x4C,  // L
        39 => 0xBA,  // KEY_SEMICOLON ;
        40 => 0xDE,  // KEY_APOSTROPHE '
        41 => 0xC0,  // KEY_GRAVE `
        42 => 0xA0,  // KEY_LEFTSHIFT
        43 => 0xDC,  // KEY_BACKSLASH \
        44 => 0x5A,  // Z
        45 => 0x58,  // X
        46 => 0x43,  // C
        47 => 0x56,  // V
        48 => 0x42,  // B
        49 => 0x4E,  // N
        50 => 0x4D,  // M
        51 => 0xBC,  // KEY_COMMA ,
        52 => 0xBE,  // KEY_DOT .
        53 => 0xBF,  // KEY_SLASH /
        54 => 0xA1,  // KEY_RIGHTSHIFT
        55 => 0x6A,  // KEY_KPASTERISK
        56 => 0xA4,  // KEY_LEFTALT
        57 => 0x20,  // KEY_SPACE
        58 => 0x14,  // KEY_CAPSLOCK
        59..=68 => 0x70 + (code as u32 - 59), // KEY_F1..KEY_F10
        69 => 0x90,  // KEY_NUMLOCK
        70 => 0x91,  // KEY_SCROLLLOCK
        71 => 0x67,  // KEY_KP7
        72 => 0x68,  // KEY_KP8
        73 => 0x69,  // KEY_KP9
        74 => 0x6D,  // KEY_KPMINUS
        75 => 0x64,  // KEY_KP4
        76 => 0x65,  // KEY_KP5
        77 => 0x66,  // KEY_KP6
        78 => 0x6B,  // KEY_KPPLUS
        79 => 0x61,  // KEY_KP1
        80 => 0x62,  // KEY_KP2
        81 => 0x63,  // KEY_KP3
        82 => 0x60,  // KEY_KP0
        83 => 0x6E,  // KEY_KPDOT
        87 => 0x7A,  // KEY_F11
        88 => 0x7B,  // KEY_F12
        96 => 0x10D, // KEY_KPENTER (distinguished Numpad Enter)
        97 => 0xA3,  // KEY_RIGHTCTRL
        98 => 0x6F,  // KEY_KPSLASH
        99 => 0x2C,  // KEY_SYSRQ (PrintScreen)
        100 => 0xA5, // KEY_RIGHTALT
        102 => 0x24, // KEY_HOME
        103 => 0x26, // KEY_UP
        104 => 0x21, // KEY_PAGEUP
        105 => 0x25, // KEY_LEFT
        106 => 0x27, // KEY_RIGHT
        107 => 0x23, // KEY_END
        108 => 0x28, // KEY_DOWN
        109 => 0x22, // KEY_PAGEDOWN
        110 => 0x2D, // KEY_INSERT
        111 => 0x2E, // KEY_DELETE
        119 => 0x13, // KEY_PAUSE
        125 => 0x5B, // KEY_LEFTMETA (Super/Win)
        126 => 0x5C, // KEY_RIGHTMETA
        127 => 0x5D, // KEY_COMPOSE (Menu)
        _ => return None,
    };
    Some(vk)
}

pub fn start_global_hooks(app: AppHandle) {
    let (tx, rx) = mpsc::sync_channel::<RawHookMsg>(512);
    let _ = HOOK_TX.set(tx);
    #[cfg(windows)]
    let app_for_win = app.clone();
    #[cfg(target_os = "macos")]
    let app_for_mac = app.clone();

    // Dispatcher thread: deduplicates held key repeats & multi-channel macOS events,
    // throttles mouse moves to ~60Hz, and reconciles lost KeyUp/MouseUp events (Fixes #3 & #4).
    std::thread::spawn(move || {
        let mut dedup = KeyDeduplicator::new();
        let mut suppressed_hotkey_vks = [false; 256];
        let mut last_emotion_hotkey_at = Instant::now() - Duration::from_secs(1);
        #[cfg(not(windows))]
        let mut pause_matcher = PauseHotkeyMatcher::new();
        #[cfg(not(windows))]
        let mut last_pause_hotkey_at = Instant::now() - Duration::from_secs(1);
        let mut was_paused = false;
        let mut last_mouse_emit = Instant::now() - Duration::from_secs(1);
        let mut last_mouse_xy: Option<(i32, i32)> = None;
        let mut mouse_down = [false; 3]; // 0: left, 1: right, 2: middle
        let mut last_reconcile = Instant::now();

        let btn_index = |btn: &str| -> Option<usize> {
            match btn {
                "left" => Some(0),
                "right" => Some(1),
                "middle" => Some(2),
                _ => None,
            }
        };

        let emit_input = |app: &AppHandle, ev: InputEvent| {
            crate::obs::broadcast_input(&ev);
            let _ = app.emit("kuro-input", ev);
        };

        let release_all_held =
            |app: &AppHandle, dedup: &mut KeyDeduplicator, mouse_down: &mut [bool; 3]| {
                for (i, name) in [(0usize, "left"), (1, "right"), (2, "middle")] {
                    if mouse_down[i] {
                        mouse_down[i] = false;
                        emit_input(
                            app,
                            InputEvent::MouseUp {
                                button: name.to_string(),
                            },
                        );
                    }
                }
                for vk in 0..dedup.logical_pressed.len() {
                    if dedup.logical_pressed[vk] {
                        dedup.logical_pressed[vk] = false;
                        emit_input(
                            app,
                            InputEvent::KeyUp {
                                vk: vk as u32,
                                scan: 0,
                            },
                        );
                    }
                }
            };

        #[cfg(windows)]
        let reconcile_windows_held_state =
            |app: &AppHandle, dedup: &mut KeyDeduplicator, mouse_down: &mut [bool; 3]| {
                use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
                    GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
                };
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    GetSystemMetrics, SM_SWAPBUTTON,
                };

                let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) != 0 };
                let (left_vk, right_vk) = if swapped {
                    (VK_RBUTTON as i32, VK_LBUTTON as i32)
                } else {
                    (VK_LBUTTON as i32, VK_RBUTTON as i32)
                };
                let checks = [
                    (0usize, left_vk, "left"),
                    (1usize, right_vk, "right"),
                    (2usize, VK_MBUTTON as i32, "middle"),
                ];
                for (idx, os_vk, name) in checks {
                    if mouse_down[idx] {
                        let physically_down =
                            unsafe { (GetAsyncKeyState(os_vk) as u16 & 0x8000) != 0 };
                        if !physically_down {
                            mouse_down[idx] = false;
                            if idx == 0 {
                                WIN_HOOK_LEFT_DOWN.store(false, Ordering::Release);
                            }
                            emit_input(
                                app,
                                InputEvent::MouseUp {
                                    button: name.to_string(),
                                },
                            );
                        }
                    }
                }

                for vk in 1..dedup.logical_pressed.len() {
                    if !dedup.logical_pressed[vk] {
                        continue;
                    }
                    let os_vk = if vk == 0x10D {
                        0x0D // Numpad Enter maps to VK_RETURN in GetAsyncKeyState
                    } else if vk < 256 {
                        vk as i32
                    } else {
                        continue;
                    };
                    let physically_down =
                        unsafe { (GetAsyncKeyState(os_vk) as u16 & 0x8000) != 0 };
                    if !physically_down {
                        dedup.logical_pressed[vk] = false;
                        if is_alt_vk(vk as u32) {
                            ALT_HELD.store(false, Ordering::Relaxed);
                        }
                        emit_input(
                            app,
                            InputEvent::KeyUp {
                                vk: vk as u32,
                                scan: 0,
                            },
                        );
                    }
                }
            };

        loop {
            let msg = match rx.recv_timeout(Duration::from_millis(450)) {
                Ok(m) => Some(m),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };

            #[cfg(not(windows))]
            if let Some(ref m) = msg {
                match *m {
                    RawHookMsg::KeyDown { vk, .. } => {
                        let spec = pause_hotkey_store()
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_default();
                        if pause_matcher.on_key_down(vk, &spec, cfg!(target_os = "macos")) {
                            if (vk as usize) < suppressed_hotkey_vks.len() {
                                suppressed_hotkey_vks[vk as usize] = true;
                            }
                            let now = Instant::now();
                            if now.duration_since(last_pause_hotkey_at) >= Duration::from_millis(240)
                            {
                                last_pause_hotkey_at = now;
                                let app_toggle = app.clone();
                                std::thread::spawn(move || {
                                    let _ = crate::tray::toggle_pause_guard(&app_toggle);
                                });
                            }
                            continue;
                        }
                    }
                    RawHookMsg::KeyUp { vk, .. } => {
                        pause_matcher.on_key_up(vk);
                    }
                    _ => {}
                }
            }

            if HOOKS_PAUSED.load(Ordering::Relaxed) {
                if !was_paused {
                    suppressed_hotkey_vks.fill(false);
                    was_paused = true;
                }
                release_all_held(&app, &mut dedup, &mut mouse_down);
                continue;
            }
            was_paused = false;

            if let Some(msg) = msg {
                match msg {
                    RawHookMsg::KeyDown { vk, scan, source } => {
                        record_focus_trigger_input();
                        if is_alt_vk(vk) {
                            ALT_HELD.store(true, Ordering::Relaxed);
                        }
                        if PASSWORD_PRIVACY_ACTIVE.load(Ordering::Relaxed) {
                            // Zero password keystrokes leave Rust — only emit a content-less privacy pulse!
                            if let Some(repeat) = dedup.on_key_down(vk, source, Instant::now()) {
                                if !repeat {
                                    emit_input(&app, InputEvent::PrivacyTyping);
                                }
                            }
                            continue;
                        }
                        let now = Instant::now();
                        if let Some(repeat) = dedup.on_key_down(vk, source, now) {
                            if EXPRESSION_HOTKEYS_ENABLED.load(Ordering::Relaxed)
                                && modifiers_match_expression_hotkey(
                                    &dedup.logical_pressed,
                                    ALT_HELD.load(Ordering::Relaxed),
                                )
                            {
                                if let Some(emotion) = resolve_expression_hotkey(vk) {
                                    if (vk as usize) < suppressed_hotkey_vks.len() {
                                        suppressed_hotkey_vks[vk as usize] = true;
                                    }
                                    if !repeat
                                        && now.duration_since(last_emotion_hotkey_at)
                                            >= Duration::from_millis(160)
                                    {
                                        last_emotion_hotkey_at = now;
                                        let payload = serde_json::json!({
                                            "kind": "emotion",
                                            "emotion": emotion,
                                            "source": "hotkey",
                                        });
                                        crate::obs::broadcast_pet_interaction(&payload);
                                        let _ = app.emit("kuro-pet-interaction", payload);
                                    }
                                    continue;
                                }
                            }
                            if !repeat {
                                KEY_EVENTS_RECEIVED.fetch_add(1, Ordering::Relaxed);
                            }
                            emit_input(&app, InputEvent::KeyDown { vk, scan, repeat });
                        }
                    }
                    RawHookMsg::KeyUp { vk, scan, source } => {
                        let idx = vk as usize;
                        if PASSWORD_PRIVACY_ACTIVE.load(Ordering::Relaxed) {
                            if idx < suppressed_hotkey_vks.len() {
                                suppressed_hotkey_vks[idx] = false;
                            }
                            let _ = dedup.on_key_up(vk, source);
                            if is_alt_vk(vk)
                                && !(dedup.logical_pressed[0x12]
                                    || dedup.logical_pressed[0xA4]
                                    || dedup.logical_pressed[0xA5])
                            {
                                ALT_HELD.store(false, Ordering::Relaxed);
                            }
                            continue;
                        }
                        if idx < suppressed_hotkey_vks.len() && suppressed_hotkey_vks[idx] {
                            suppressed_hotkey_vks[idx] = false;
                            let _ = dedup.on_key_up(vk, source);
                            continue;
                        }
                        let emitted = dedup.on_key_up(vk, source);
                        if is_alt_vk(vk)
                            && !(dedup.logical_pressed[0x12]
                                || dedup.logical_pressed[0xA4]
                                || dedup.logical_pressed[0xA5])
                        {
                            ALT_HELD.store(false, Ordering::Relaxed);
                        }
                        if emitted {
                            emit_input(&app, InputEvent::KeyUp { vk, scan });
                        }
                    }
                    RawHookMsg::MouseDown(btn) => {
                        record_focus_trigger_input();
                        if let Some(i) = btn_index(btn) {
                            mouse_down[i] = true;
                        }
                        emit_input(
                            &app,
                            InputEvent::MouseDown {
                                #[cfg(target_os = "macos")]
                                point: crate::trackpad::click_point(),
                                button: btn.to_string(),
                            },
                        );
                    }
                    RawHookMsg::MouseUp(btn) => {
                        if let Some(i) = btn_index(btn) {
                            mouse_down[i] = false;
                        }
                        emit_input(
                            &app,
                            InputEvent::MouseUp {
                                button: btn.to_string(),
                            },
                        );
                    }
                    RawHookMsg::MouseWheel(delta) => {
                        emit_input(&app, InputEvent::MouseWheel { delta });
                    }
                    RawHookMsg::MouseMove { x, y } => {
                        // Drop synthetic 0px repeats and 1px optical sensor desk vibration so sleeping cats are never falsely woken!
                        if let Some((lx, ly)) = last_mouse_xy {
                            if (x - lx).abs() <= 1 && (y - ly).abs() <= 1 {
                                continue;
                            }
                        }
                        let now = Instant::now();
                        // Cat eye-tracking & mouse springs smoothly interpolate 30Hz (20Hz in PC games
                        // and heavy DirectX CAD/3D viewport apps), cutting 1000Hz-8000Hz IPC storms.
                        let min_gap = if crate::game_detect::is_heavy_gpu_app_active() {
                            Duration::from_millis(50)
                        } else {
                            Duration::from_millis(33)
                        };
                        if now.duration_since(last_mouse_emit) >= min_gap {
                            last_mouse_emit = now;
                            last_mouse_xy = Some((x, y));
                            let (nx, ny) = normalize_screen_point(x, y);
                            emit_input(&app, InputEvent::MouseMove { x, y, nx, ny });
                        }
                    }
                }
            }

            #[cfg(windows)]
            {
                let now = Instant::now();
                if now.duration_since(last_reconcile) >= Duration::from_millis(450) {
                    last_reconcile = now;
                    reconcile_windows_held_state(&app, &mut dedup, &mut mouse_down);
                }
            }
            #[cfg(not(windows))]
            let _ = &mut last_reconcile;
        }
    });

    #[cfg(windows)]
    std::thread::spawn(move || {
        run_windows_hook_loop(app_for_win);
    });

    #[cfg(target_os = "macos")]
    macos_hook::start_input_listeners(app_for_mac);

    #[cfg(target_os = "linux")]
    std::thread::spawn(|| {
        linux_hook::run_linux_hook_loop();
    });
}

#[cfg(windows)]
fn normalize_screen_point(x: i32, y: i32) -> (f64, f64) {
    use std::cell::Cell;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };

    thread_local! {
        static CACHE: Cell<(Instant, f64, f64, f64, f64)> =
            Cell::new((Instant::now() - Duration::from_secs(10), 0.0, 0.0, 1920.0, 1080.0));
    }

    let (vx, vy, vw, vh) = CACHE.with(|c| {
        let (ts, vx, vy, vw, vh) = c.get();
        if ts.elapsed() >= Duration::from_secs(2) {
            let (nvx, nvy, nvw, nvh) = unsafe {
                (
                    GetSystemMetrics(SM_XVIRTUALSCREEN) as f64,
                    GetSystemMetrics(SM_YVIRTUALSCREEN) as f64,
                    GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as f64,
                    GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as f64,
                )
            };
            c.set((Instant::now(), nvx, nvy, nvw, nvh));
            (nvx, nvy, nvw, nvh)
        } else {
            (vx, vy, vw, vh)
        }
    });

    let nx = ((x as f64 - vx) / vw).clamp(0.0, 1.0);
    let ny = ((y as f64 - vy) / vh).clamp(0.0, 1.0);
    (nx, ny)
}

#[cfg(target_os = "macos")]
fn normalize_screen_point(x: i32, y: i32) -> (f64, f64) {
    let (w, h) = macos_hook::main_display_size();
    let nx = (x as f64 / w.max(1.0)).clamp(0.0, 1.0);
    let ny = (y as f64 / h.max(1.0)).clamp(0.0, 1.0);
    (nx, ny)
}

#[cfg(target_os = "linux")]
fn normalize_screen_point(x: i32, y: i32) -> (f64, f64) {
    let (w, h) = linux_hook::primary_screen_size();
    let nx = (x as f64 / (w.max(1) as f64)).clamp(0.0, 1.0);
    let ny = (y as f64 / (h.max(1) as f64)).clamp(0.0, 1.0);
    (nx, ny)
}

#[cfg(all(not(windows), not(target_os = "macos"), not(target_os = "linux")))]
fn normalize_screen_point(_x: i32, _y: i32) -> (f64, f64) {
    (0.5, 0.5)
}

#[cfg(any(windows, test))]
const RAW_RI_KEY_BREAK: u16 = 0x0001;
#[cfg(any(windows, test))]
const RAW_RI_KEY_E0: u16 = 0x0002;
#[cfg(any(windows, test))]
const RAW_RI_KEY_E1: u16 = 0x0004;

/// Translates a Win32 `RAWKEYBOARD` event into `(mapped_vk, scan, is_down)` matching
/// `WH_KEYBOARD_LL`'s extended-key and left/right modifier conventions.
#[cfg(any(windows, test))]
pub(crate) fn map_raw_keyboard_event(
    vkey: u16,
    make_code: u16,
    flags: u16,
    map_vsc_to_vk_ex: impl Fn(u32) -> u32,
) -> Option<(u32, u32, bool)> {
    // Ignore fake-shift / overrun sentinel (0xFF) and unassigned zero VKey.
    if vkey == 0 || vkey == 0xFF {
        return None;
    }
    let is_down = (flags & RAW_RI_KEY_BREAK) == 0;
    let is_e0 = (flags & RAW_RI_KEY_E0) != 0;
    let is_e1 = (flags & RAW_RI_KEY_E1) != 0;

    // Pause/Break sends an E1 lead packet with make_code 0x1D (vkey 0x13 or 0x11)
    // followed by a 0xFF packet; map directly to VK_PAUSE (0x13) so Ctrl never sticks.
    if is_e1 && make_code == 0x1D && (vkey == 0x11 || vkey == 0x13) {
        return Some((0x13, make_code as u32, is_down));
    }

    let mapped_vk = match vkey {
        0x0D if is_e0 => 0x10d, // Numpad Enter (matches keyboard_hook_proc)
        0x10 => {
            let resolved = map_vsc_to_vk_ex(make_code as u32);
            if resolved == 0xA0 || resolved == 0xA1 {
                resolved
            } else if make_code == 0x36 {
                0xA1
            } else {
                0xA0
            }
        }
        0x11 => {
            if is_e0 {
                0xA3 // VK_RCONTROL
            } else {
                0xA2 // VK_LCONTROL
            }
        }
        0x12 => {
            if is_e0 {
                0xA5 // VK_RMENU
            } else {
                0xA4 // VK_LMENU
            }
        }
        _ => vkey as u32,
    };

    Some((mapped_vk, make_code as u32, is_down))
}

#[cfg(windows)]
mod win_raw_input {
    use super::{
        is_windows_pen_extra_info, map_raw_keyboard_event, record_pen_input,
        record_regular_mouse_input, KeySource, RawHookMsg, HOOKS_PAUSED, HOOK_TX,
        LAST_HOOK_MOUSE_MS, LAST_HOOK_MOUSE_X, LAST_HOOK_MOUSE_Y, WIN_HOOK_LEFT_DOWN,
    };
    use std::cell::Cell;
    use std::ffi::c_void;
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::{
        GetModuleHandleW, GetProcAddress, LoadLibraryW,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        MapVirtualKeyW, MAPVK_VSC_TO_VK_EX,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, GetCursorPos, GetSystemMetrics, RI_MOUSE_LEFT_BUTTON_DOWN,
        RI_MOUSE_LEFT_BUTTON_UP, RI_MOUSE_MIDDLE_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_UP,
        RI_MOUSE_RIGHT_BUTTON_DOWN, RI_MOUSE_RIGHT_BUTTON_UP, RI_MOUSE_WHEEL, SM_SWAPBUTTON,
        WM_INPUT,
    };

    #[link(name = "kernel32")]
    extern "system" {
        fn GetTickCount() -> u32;
    }

    const RID_INPUT: u32 = 0x1000_0003;
    const RIM_TYPEMOUSE: u32 = 0;
    const RIM_TYPEKEYBOARD: u32 = 1;
    const RIDEV_REMOVE: u32 = 0x0000_0001;
    const RIDEV_INPUTSINK: u32 = 0x0000_0100;
    const MOUSE_MOVE_ABSOLUTE: u16 = 0x0001;

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct RawInputDevice {
        pub us_usage_page: u16,
        pub us_usage: u16,
        pub dw_flags: u32,
        pub hwnd_target: HWND,
    }

    #[allow(dead_code)]
    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct RawInputHeader {
        pub dw_type: u32,
        pub dw_size: u32,
        pub h_device: HANDLE,
        pub w_param: WPARAM,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct RawMouseButtons {
        pub us_button_flags: u16,
        pub us_button_data: u16,
    }

    #[allow(dead_code)]
    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) union RawMouseUnion {
        pub ul_buttons: u32,
        pub buttons: RawMouseButtons,
    }

    #[allow(dead_code)]
    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct RawMouse {
        pub us_flags: u16,
        pub anon: RawMouseUnion,
        pub ul_raw_buttons: u32,
        pub l_last_x: i32,
        pub l_last_y: i32,
        pub ul_extra_information: u32,
    }

    #[allow(dead_code)]
    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct RawKeyboard {
        pub make_code: u16,
        pub flags: u16,
        pub reserved: u16,
        pub vkey: u16,
        pub message: u32,
        pub extra_information: u32,
    }

    #[allow(dead_code)]
    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) union RawInputData {
        pub mouse: RawMouse,
        pub keyboard: RawKeyboard,
        pub _pad: [u8; 40],
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct RawInput {
        pub header: RawInputHeader,
        pub data: RawInputData,
    }

    type RegisterRawInputDevicesFn =
        unsafe extern "system" fn(*const RawInputDevice, u32, u32) -> i32;
    type GetRawInputDataFn =
        unsafe extern "system" fn(isize, u32, *mut c_void, *mut u32, u32) -> u32;

    #[derive(Copy, Clone)]
    pub(super) struct User32RawInputApi {
        register: RegisterRawInputDevicesFn,
        get_data: GetRawInputDataFn,
    }

    thread_local! {
        static RAW_INPUT_API: Cell<Option<User32RawInputApi>> = const { Cell::new(None) };
    }

    pub(super) fn set_thread_api(api: Option<User32RawInputApi>) {
        RAW_INPUT_API.with(|c| c.set(api));
    }

    pub(super) fn load_user32_raw_input_api() -> Option<User32RawInputApi> {
        const USER32_DLL: [u16; 11] = [
            b'u' as u16, b's' as u16, b'e' as u16, b'r' as u16, b'3' as u16, b'2' as u16,
            b'.' as u16, b'd' as u16, b'l' as u16, b'l' as u16, 0,
        ];
        unsafe {
            let mut hmod = GetModuleHandleW(USER32_DLL.as_ptr());
            if hmod.is_null() {
                hmod = LoadLibraryW(USER32_DLL.as_ptr());
            }
            if hmod.is_null() {
                return None;
            }
            let reg = GetProcAddress(hmod, b"RegisterRawInputDevices\0".as_ptr())?;
            let get = GetProcAddress(hmod, b"GetRawInputData\0".as_ptr())?;
            Some(User32RawInputApi {
                register: std::mem::transmute(reg as *const c_void),
                get_data: std::mem::transmute(get as *const c_void),
            })
        }
    }

    pub(super) unsafe fn register_passive_devices(
        api: &User32RawInputApi,
        hwnd: HWND,
    ) -> bool {
        let devs = [
            RawInputDevice {
                us_usage_page: 0x01, // Generic Desktop
                us_usage: 0x02,      // Mouse
                dw_flags: RIDEV_INPUTSINK,
                hwnd_target: hwnd,
            },
            RawInputDevice {
                us_usage_page: 0x01, // Generic Desktop
                us_usage: 0x06,      // Keyboard
                dw_flags: RIDEV_INPUTSINK,
                hwnd_target: hwnd,
            },
        ];
        (api.register)(
            devs.as_ptr(),
            devs.len() as u32,
            std::mem::size_of::<RawInputDevice>() as u32,
        ) != 0
    }

    pub(super) unsafe fn unregister_passive_devices(api: &User32RawInputApi) {
        let devs = [
            RawInputDevice {
                us_usage_page: 0x01,
                us_usage: 0x02,
                dw_flags: RIDEV_REMOVE,
                hwnd_target: std::ptr::null_mut(),
            },
            RawInputDevice {
                us_usage_page: 0x01,
                us_usage: 0x06,
                dw_flags: RIDEV_REMOVE,
                hwnd_target: std::ptr::null_mut(),
            },
        ];
        let _ = (api.register)(
            devs.as_ptr(),
            devs.len() as u32,
            std::mem::size_of::<RawInputDevice>() as u32,
        );
    }

    pub(super) unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_INPUT && !HOOKS_PAUSED.load(Ordering::Relaxed) {
            if let Some(api) = RAW_INPUT_API.with(|c| c.get()) {
                let mut raw: RawInput = std::mem::zeroed();
                let mut size = std::mem::size_of::<RawInput>() as u32;
                let hdr_size = std::mem::size_of::<RawInputHeader>() as u32;
                let copied = (api.get_data)(
                    lparam,
                    RID_INPUT,
                    &mut raw as *mut RawInput as *mut c_void,
                    &mut size,
                    hdr_size,
                );
                if copied != u32::MAX && (copied as usize) >= hdr_size as usize {
                    if let Some(tx) = HOOK_TX.get() {
                        match raw.header.dw_type {
                            RIM_TYPEKEYBOARD => {
                                if (copied as usize)
                                    >= std::mem::size_of::<RawInputHeader>()
                                        + std::mem::size_of::<RawKeyboard>()
                                {
                                    let kb = raw.data.keyboard;
                                    if let Some((vk, scan, is_down)) = map_raw_keyboard_event(
                                        kb.vkey,
                                        kb.make_code,
                                        kb.flags,
                                        |sc| MapVirtualKeyW(sc, MAPVK_VSC_TO_VK_EX),
                                    ) {
                                        if is_down {
                                            let _ = tx.try_send(RawHookMsg::KeyDown {
                                                vk,
                                                scan,
                                                source: KeySource::Primary,
                                            });
                                        } else {
                                            let _ = tx.try_send(RawHookMsg::KeyUp {
                                                vk,
                                                scan,
                                                source: KeySource::Primary,
                                            });
                                        }
                                    }
                                }
                            }
                            RIM_TYPEMOUSE => {
                                if (copied as usize)
                                    >= std::mem::size_of::<RawInputHeader>()
                                        + std::mem::size_of::<RawMouse>()
                                {
                                    let mouse = raw.data.mouse;
                                    let extra_info = mouse.ul_extra_information as usize;
                                    let is_pen =
                                        extra_info != 0 && is_windows_pen_extra_info(extra_info);

                                    let btn_flags = mouse.anon.buttons.us_button_flags as u32;
                                    if btn_flags != 0 {
                                        let has_lr = (btn_flags
                                            & (RI_MOUSE_LEFT_BUTTON_DOWN
                                                | RI_MOUSE_LEFT_BUTTON_UP
                                                | RI_MOUSE_RIGHT_BUTTON_DOWN
                                                | RI_MOUSE_RIGHT_BUTTON_UP))
                                            != 0;
                                        let swapped =
                                            has_lr && GetSystemMetrics(SM_SWAPBUTTON) != 0;

                                        if is_pen {
                                            record_pen_input();
                                        } else if (btn_flags
                                            & (RI_MOUSE_LEFT_BUTTON_DOWN
                                                | RI_MOUSE_RIGHT_BUTTON_DOWN
                                                | RI_MOUSE_MIDDLE_BUTTON_DOWN
                                                | RI_MOUSE_WHEEL))
                                            != 0
                                        {
                                            record_regular_mouse_input();
                                        }

                                        if (btn_flags & RI_MOUSE_LEFT_BUTTON_DOWN) != 0 {
                                            if swapped {
                                                let _ = tx.try_send(RawHookMsg::MouseDown("right"));
                                            } else {
                                                WIN_HOOK_LEFT_DOWN.store(true, Ordering::Release);
                                                let _ = tx.try_send(RawHookMsg::MouseDown("left"));
                                            }
                                        }
                                        if (btn_flags & RI_MOUSE_LEFT_BUTTON_UP) != 0 {
                                            if swapped {
                                                let _ = tx.try_send(RawHookMsg::MouseUp("right"));
                                            } else {
                                                WIN_HOOK_LEFT_DOWN.store(false, Ordering::Release);
                                                let _ = tx.try_send(RawHookMsg::MouseUp("left"));
                                            }
                                        }
                                        if (btn_flags & RI_MOUSE_RIGHT_BUTTON_DOWN) != 0 {
                                            if swapped {
                                                WIN_HOOK_LEFT_DOWN.store(true, Ordering::Release);
                                                let _ = tx.try_send(RawHookMsg::MouseDown("left"));
                                            } else {
                                                let _ = tx.try_send(RawHookMsg::MouseDown("right"));
                                            }
                                        }
                                        if (btn_flags & RI_MOUSE_RIGHT_BUTTON_UP) != 0 {
                                            if swapped {
                                                WIN_HOOK_LEFT_DOWN.store(false, Ordering::Release);
                                                let _ = tx.try_send(RawHookMsg::MouseUp("left"));
                                            } else {
                                                let _ = tx.try_send(RawHookMsg::MouseUp("right"));
                                            }
                                        }
                                        if (btn_flags & RI_MOUSE_MIDDLE_BUTTON_DOWN) != 0 {
                                            let _ = tx.try_send(RawHookMsg::MouseDown("middle"));
                                        }
                                        if (btn_flags & RI_MOUSE_MIDDLE_BUTTON_UP) != 0 {
                                            let _ = tx.try_send(RawHookMsg::MouseUp("middle"));
                                        }
                                        if (btn_flags & RI_MOUSE_WHEEL) != 0 {
                                            let delta = mouse.anon.buttons.us_button_data as i16;
                                            let _ = tx.try_send(RawHookMsg::MouseWheel(delta));
                                        }
                                    }

                                    if mouse.l_last_x != 0
                                        || mouse.l_last_y != 0
                                        || (mouse.us_flags & MOUSE_MOVE_ABSOLUTE) != 0
                                    {
                                        // Zero-syscall GetTickCount() pre-throttle (>= 32ms) so
                                        // 1000Hz-8000Hz CAD/gaming mice only query GetCursorPos ~30Hz.
                                        let now_ms = GetTickCount();
                                        let prev_ms = LAST_HOOK_MOUSE_MS.load(Ordering::Relaxed);
                                        let lx = LAST_HOOK_MOUSE_X.load(Ordering::Relaxed);
                                        if lx == i32::MIN || now_ms.wrapping_sub(prev_ms) >= 32 {
                                            LAST_HOOK_MOUSE_MS.store(now_ms, Ordering::Relaxed);
                                            let mut pt = POINT { x: 0, y: 0 };
                                            if GetCursorPos(&mut pt) != 0 {
                                                let ly = LAST_HOOK_MOUSE_Y.load(Ordering::Relaxed);
                                                if lx == i32::MIN
                                                    || (pt.x as i64 - lx as i64).abs() > 1
                                                    || (pt.y as i64 - ly as i64).abs() > 1
                                                {
                                                    LAST_HOOK_MOUSE_X
                                                        .store(pt.x, Ordering::Relaxed);
                                                    LAST_HOOK_MOUSE_Y
                                                        .store(pt.y, Ordering::Relaxed);
                                                    if is_pen {
                                                        record_pen_input();
                                                    } else {
                                                        record_regular_mouse_input();
                                                    }
                                                    let _ = tx.try_send(RawHookMsg::MouseMove {
                                                        x: pt.x,
                                                        y: pt.y,
                                                    });
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

#[cfg(windows)]
unsafe fn boost_hook_thread_scheduling() {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, ThreadPowerThrottling,
        THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        THREAD_POWER_THROTTLING_STATE, THREAD_PRIORITY_HIGHEST,
    };

    let cur = GetCurrentThread();
    let _ = SetThreadPriority(cur, THREAD_PRIORITY_HIGHEST);

    // Dynamically resolve SetThreadInformation from kernel32.dll (Win8+/Win11 EcoQoS opt-out)
    // so Windows 7 SP1 compatibility is preserved without static Win8+ imports.
    const KERNEL32_DLL: [u16; 13] = [
        b'k' as u16, b'e' as u16, b'r' as u16, b'n' as u16, b'e' as u16, b'l' as u16, b'3' as u16,
        b'2' as u16, b'.' as u16, b'd' as u16, b'l' as u16, b'l' as u16, 0,
    ];
    let h_k32 = GetModuleHandleW(KERNEL32_DLL.as_ptr());
    if !h_k32.is_null() {
        if let Some(proc) = GetProcAddress(h_k32, b"SetThreadInformation\0".as_ptr()) {
            type SetThreadInfoFn =
                unsafe extern "system" fn(HANDLE, i32, *const core::ffi::c_void, u32) -> i32;
            let set_thread_info: SetThreadInfoFn =
                std::mem::transmute(proc as *const core::ffi::c_void);
            let state = THREAD_POWER_THROTTLING_STATE {
                Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
                StateMask: 0, // Disable EcoQoS execution-speed throttling on the input thread
            };
            let _ = set_thread_info(
                cur,
                ThreadPowerThrottling,
                &state as *const THREAD_POWER_THROTTLING_STATE as *const core::ffi::c_void,
                std::mem::size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
            );
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: usize, lparam: isize) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, KBDLLHOOKSTRUCT, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    if code >= 0 {
        let kb = &*(lparam as *const KBDLLHOOKSTRUCT);
        let msg = wparam as u32;
        // Distinguish Numpad Enter (VK_RETURN with LLKHF_EXTENDED=0x01) from main Enter for 108-key layouts
        let mapped_vk = if kb.vkCode == 0x0d && (kb.flags & 0x01) != 0 {
            0x10d
        } else {
            kb.vkCode
        };
        if let Some(tx) = HOOK_TX.get() {
            match msg {
                WM_KEYDOWN | WM_SYSKEYDOWN => {
                    let _ = tx.try_send(RawHookMsg::KeyDown {
                        vk: mapped_vk,
                        scan: kb.scanCode,
                        source: KeySource::Primary,
                    });
                }
                WM_KEYUP | WM_SYSKEYUP => {
                    let _ = tx.try_send(RawHookMsg::KeyUp {
                        vk: mapped_vk,
                        scan: kb.scanCode,
                        source: KeySource::Primary,
                    });
                }
                _ => {}
            }
        }
    }
    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

#[cfg(windows)]
unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: usize, lparam: isize) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, MSLLHOOKSTRUCT, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
        WM_MBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP,
    };

    if code >= 0 {
        let ms = &*(lparam as *const MSLLHOOKSTRUCT);
        let msg = wparam as u32;
        let is_pen = ms.dwExtraInfo != 0 && is_windows_pen_extra_info(ms.dwExtraInfo);
        if let Some(tx) = HOOK_TX.get() {
            match msg {
                WM_MOUSEMOVE => {
                    // Ultra-fast in-hook pre-filter (zero syscalls!) so 1000Hz-8000Hz gaming mice
                    // never flood the Rust channel or stall WH_MOUSE_LL!
                    let px = ms.pt.x;
                    let py = ms.pt.y;
                    let lx = LAST_HOOK_MOUSE_X.load(Ordering::Relaxed);
                    let ly = LAST_HOOK_MOUSE_Y.load(Ordering::Relaxed);
                    let now_ms = ms.time;
                    let prev_ms = LAST_HOOK_MOUSE_MS.load(Ordering::Relaxed);
                    if ((px as i64 - lx as i64).abs() > 1 || (py as i64 - ly as i64).abs() > 1)
                        && (lx == i32::MIN || now_ms.wrapping_sub(prev_ms) >= 24)
                    {
                        LAST_HOOK_MOUSE_X.store(px, Ordering::Relaxed);
                        LAST_HOOK_MOUSE_Y.store(py, Ordering::Relaxed);
                        LAST_HOOK_MOUSE_MS.store(now_ms, Ordering::Relaxed);
                        if is_pen {
                            record_pen_input();
                        } else {
                            record_regular_mouse_input();
                        }
                        let _ = tx.try_send(RawHookMsg::MouseMove { x: px, y: py });
                    }
                }
                WM_LBUTTONDOWN => {
                    if is_pen {
                        record_pen_input();
                    } else {
                        record_regular_mouse_input();
                    }
                    WIN_HOOK_LEFT_DOWN.store(true, Ordering::Release);
                    let _ = tx.try_send(RawHookMsg::MouseDown("left"));
                }
                WM_LBUTTONUP => {
                    if is_pen {
                        record_pen_input();
                    }
                    WIN_HOOK_LEFT_DOWN.store(false, Ordering::Release);
                    let _ = tx.try_send(RawHookMsg::MouseUp("left"));
                }
                WM_RBUTTONDOWN => {
                    if is_pen {
                        record_pen_input();
                    } else {
                        record_regular_mouse_input();
                    }
                    let _ = tx.try_send(RawHookMsg::MouseDown("right"));
                }
                WM_RBUTTONUP => {
                    if is_pen {
                        record_pen_input();
                    }
                    let _ = tx.try_send(RawHookMsg::MouseUp("right"));
                }
                WM_MBUTTONDOWN => {
                    if is_pen {
                        record_pen_input();
                    } else {
                        record_regular_mouse_input();
                    }
                    let _ = tx.try_send(RawHookMsg::MouseDown("middle"));
                }
                WM_MBUTTONUP => {
                    if is_pen {
                        record_pen_input();
                    }
                    let _ = tx.try_send(RawHookMsg::MouseUp("middle"));
                }
                WM_MOUSEWHEEL => {
                    if is_pen {
                        record_pen_input();
                    } else {
                        record_regular_mouse_input();
                    }
                    let delta = ((ms.mouseData >> 16) & 0xffff) as i16;
                    let _ = tx.try_send(RawHookMsg::MouseWheel(delta));
                }
                _ => {}
            }
        }
    }
    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

#[cfg(windows)]
fn run_windows_hook_loop(app: AppHandle) {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, PeekMessageW,
        RegisterClassExW, SetWindowsHookExW, UnhookWindowsHookEx, UnregisterClassW, HHOOK,
        HWND_MESSAGE, MSG, PM_NOREMOVE, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_HOTKEY, WNDCLASSEXW,
    };

    unsafe {
        boost_hook_thread_scheduling();

        // Ensure the thread message queue exists before publishing WIN_HOOK_TID
        let mut init_msg: MSG = std::mem::zeroed();
        PeekMessageW(&mut init_msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
        WIN_HOOK_TID.store(GetCurrentThreadId(), Ordering::SeqCst);

        let mut hotkey_registered = false;
        let apply_pause_hotkey = |registered: &mut bool, app: &AppHandle| {
            if *registered {
                let _ = UnregisterHotKey(std::ptr::null_mut(), HOTKEY_ID_PAUSE_GUARD);
                *registered = false;
            }
            let spec = pause_hotkey_store()
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            if spec.is_empty() {
                PAUSE_HOTKEY_STATE.store(0, Ordering::SeqCst);
                let _ = app.emit("kuro-pause-hotkey-status", "disabled");
                return;
            }
            if let Some((ctrl, alt, shift, vk)) = crate::config::parse_pause_hotkey_vk(&spec) {
                let mut mods = MOD_NOREPEAT;
                if ctrl {
                    mods |= MOD_CONTROL;
                }
                if alt {
                    mods |= MOD_ALT;
                }
                if shift {
                    mods |= MOD_SHIFT;
                }
                if RegisterHotKey(std::ptr::null_mut(), HOTKEY_ID_PAUSE_GUARD, mods, vk) != 0 {
                    *registered = true;
                    PAUSE_HOTKEY_STATE.store(1, Ordering::SeqCst);
                    let _ = app.emit("kuro-pause-hotkey-status", "active");
                } else {
                    PAUSE_HOTKEY_STATE.store(2, Ordering::SeqCst);
                    let _ = app.emit("kuro-pause-hotkey-status", "conflict");
                }
            } else {
                PAUSE_HOTKEY_STATE.store(0, Ordering::SeqCst);
                let _ = app.emit("kuro-pause-hotkey-status", "disabled");
            }
        };
        apply_pause_hotkey(&mut hotkey_registered, &app);

        let hmod = GetModuleHandleW(std::ptr::null());
        let raw_api = win_raw_input::load_user32_raw_input_api();
        win_raw_input::set_thread_api(raw_api);

        // Create a lightweight hidden message-only window (`HWND_MESSAGE`) to receive passive
        // Raw Input (`RIDEV_INPUTSINK`) while heavy CAD/GPU/game apps are foreground (#152).
        let raw_class_name: Vec<u16> = "KuroCatRawInputMsgWin\0".encode_utf16().collect();
        let mut raw_class_registered = false;
        let msg_hwnd = if raw_api.is_some() {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(win_raw_input::wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hmod,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: raw_class_name.as_ptr(),
                hIconSm: std::ptr::null_mut(),
            };
            if RegisterClassExW(&wc) != 0 {
                raw_class_registered = true;
            }
            CreateWindowExW(
                0,
                raw_class_name.as_ptr(),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                hmod,
                std::ptr::null(),
            )
        } else {
            std::ptr::null_mut()
        };

        let mut kb_hook: HHOOK = std::ptr::null_mut();
        let mut ms_hook: HHOOK = std::ptr::null_mut();
        let mut raw_input_active = false;

        let reconcile_capture_mode = |kb_hook: &mut HHOOK,
                                      ms_hook: &mut HHOOK,
                                      raw_input_active: &mut bool| {
            let paused = HOOKS_PAUSED.load(Ordering::SeqCst);
            let want_passive = PASSIVE_RAW_INPUT_REQUESTED.load(Ordering::SeqCst);

            if paused {
                if *raw_input_active {
                    if let Some(ref api) = raw_api {
                        win_raw_input::unregister_passive_devices(api);
                    }
                    *raw_input_active = false;
                }
                if !kb_hook.is_null() {
                    UnhookWindowsHookEx(*kb_hook);
                    *kb_hook = std::ptr::null_mut();
                }
                if !ms_hook.is_null() {
                    UnhookWindowsHookEx(*ms_hook);
                    *ms_hook = std::ptr::null_mut();
                }
                return;
            }

            if want_passive {
                if !*raw_input_active && !msg_hwnd.is_null() {
                    if let Some(ref api) = raw_api {
                        if win_raw_input::register_passive_devices(api, msg_hwnd) {
                            *raw_input_active = true;
                        }
                    }
                }
                if *raw_input_active {
                    // Passive Raw Input succeeded: unhook synchronous WH_*_LL hooks so Windows
                    // RawInputThread has ZERO kernel hook blocking during CAD panning/zooming.
                    if !kb_hook.is_null() {
                        UnhookWindowsHookEx(*kb_hook);
                        *kb_hook = std::ptr::null_mut();
                    }
                    if !ms_hook.is_null() {
                        UnhookWindowsHookEx(*ms_hook);
                        *ms_hook = std::ptr::null_mut();
                    }
                    return;
                }
                // Registration failed: gracefully fall back to WH_KEYBOARD_LL + WH_MOUSE_LL.
            } else if *raw_input_active {
                if let Some(ref api) = raw_api {
                    win_raw_input::unregister_passive_devices(api);
                }
                *raw_input_active = false;
            }

            if kb_hook.is_null() {
                *kb_hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), hmod, 0);
            }
            if ms_hook.is_null() {
                *ms_hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), hmod, 0);
            }
        };

        // Honor both HOOKS_PAUSED and PASSIVE_RAW_INPUT_REQUESTED right from startup
        // (e.g. if AutoCAD was already foreground when KuroCat launched).
        reconcile_capture_mode(&mut kb_hook, &mut ms_hook, &mut raw_input_active);

        let mut last_pause_hotkey_at = Instant::now() - Duration::from_secs(1);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if !msg.hwnd.is_null() {
                DispatchMessageW(&msg);
                continue;
            }
            if msg.message == WM_KURO_PAUSE_TOGGLE
                || msg.message == WM_KURO_SET_PASSIVE_RAW_INPUT
            {
                reconcile_capture_mode(&mut kb_hook, &mut ms_hook, &mut raw_input_active);
            } else if msg.message == WM_KURO_SET_PAUSE_HOTKEY {
                apply_pause_hotkey(&mut hotkey_registered, &app);
            } else if msg.message == WM_HOTKEY && msg.wParam == HOTKEY_ID_PAUSE_GUARD as usize {
                let now = Instant::now();
                if now.duration_since(last_pause_hotkey_at) >= Duration::from_millis(240) {
                    last_pause_hotkey_at = now;
                    let app_toggle = app.clone();
                    std::thread::spawn(move || {
                        let _ = crate::tray::toggle_pause_guard(&app_toggle);
                    });
                }
            }
        }

        if raw_input_active {
            if let Some(ref api) = raw_api {
                win_raw_input::unregister_passive_devices(api);
            }
        }
        if !msg_hwnd.is_null() {
            let _ = DestroyWindow(msg_hwnd);
        }
        if raw_class_registered {
            let _ = UnregisterClassW(raw_class_name.as_ptr(), hmod);
        }
        win_raw_input::set_thread_api(None);
        if hotkey_registered {
            let _ = UnregisterHotKey(std::ptr::null_mut(), HOTKEY_ID_PAUSE_GUARD);
        }
        if !kb_hook.is_null() {
            UnhookWindowsHookEx(kb_hook);
        }
        if !ms_hook.is_null() {
            UnhookWindowsHookEx(ms_hook);
        }
    }
}

/// Parses `codesign -d -r- <app>` output into a canonical macOS TCC signing identity fingerprint:
/// - Ad-hoc builds: `cdhash:<sorted-hashes>` (changes on every build)
/// - Stable self-signed leaf certificate builds (`scripts/macos-codesign.sh`): `cert:<sha1>`
/// - Apple Developer ID / CA-signed builds: `dr:<normalized-designated-requirement>`
///
/// Tracking all three forms lets startup detect identity transitions (especially upgrading from
/// legacy ad-hoc builds <= v5.1.2 to the fixed certificate builds >= v5.1.3) and auto-purge
/// stale macOS TCC "ghost toggles" once without ever disturbing working or unchanged certs.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_macos_signing_identity(codesign_output: &str) -> Option<String> {
    let req_line = codesign_output
        .lines()
        .find_map(|line| {
            let trimmed = line.trim();
            trimmed
                .split_once("designated =>")
                .map(|(_, rhs)| rhs.trim())
        })
        .unwrap_or(codesign_output.trim());

    if req_line.is_empty() {
        return None;
    }

    let lower = req_line.to_ascii_lowercase();

    // 1. Fixed self-signed certificate leaf hash (e.g. `certificate leaf = H"fca9bb6e..."`)
    if let Some(leaf_idx) = lower.find("certificate leaf") {
        let after_leaf = lower[leaf_idx + "certificate leaf".len()..].trim_start();
        if let Some(after_eq) = after_leaf.strip_prefix('=') {
            let after_eq = after_eq.trim_start();
            if let Some(after_h) = after_eq.strip_prefix("h\"") {
                if let Some(end) = after_h.find('"') {
                    let hex = after_h[..end].trim();
                    if hex.len() >= 16 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
                        return Some(format!("cert:{}", hex));
                    }
                }
            }
        }
    }

    // 2. Apple Developer ID / CA-signed designated requirement
    if lower.contains("anchor apple") || lower.contains("certificate ") {
        let normalized = req_line
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !normalized.is_empty() {
            return Some(format!("dr:{}", normalized));
        }
        return None;
    }

    // 3. Ad-hoc signature pinned to per-binary cdhash(es)
    let mut hashes: Vec<String> = Vec::new();
    let mut rest = req_line;
    while let Some(idx) = rest.find("cdhash H\"") {
        let after = &rest[idx + "cdhash H\"".len()..];
        let Some(end) = after.find('"') else {
            break;
        };
        let hex = after[..end].trim().to_ascii_lowercase();
        if hex.len() >= 16 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            hashes.push(hex);
        }
        rest = &after[end + 1..];
    }

    if hashes.is_empty() {
        return None;
    }
    hashes.sort();
    hashes.dedup();
    Some(format!("cdhash:{}", hashes.join("|")))
}

/// Decides whether startup should run `tccutil reset` once to purge broken macOS "ghost toggles"
/// left behind after a code-signing identity change (ad-hoc rebuild OR ad-hoc -> certificate migration).
#[cfg(any(target_os = "macos", test))]
pub(crate) fn should_auto_reset_stale_macos_tcc(
    current_sig: Option<&str>,
    prev_recorded_sig: Option<&str>,
    has_existing_settings: bool,
    ax_trusted: bool,
    listen_trusted: bool,
) -> bool {
    let Some(curr) = current_sig.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    // Never disturb already-working permissions
    if ax_trusted && listen_trusted {
        return false;
    }
    match prev_recorded_sig.map(str::trim).filter(|s| !s.is_empty()) {
        // Already checked/reset once for this exact signing identity — never loop!
        Some(prev) if prev == curr => false,
        // Upgraded across different signing identities (e.g. ad-hoc -> fixed cert) -> stale ghost entry!
        Some(_) => true,
        // Upgraded from an older version (<= v5.1.0 / v5.1.3 cert without marker) that already saved settings.json
        None => has_existing_settings,
    }
}

/// Returns ONLY the macOS TCC services that are currently untrusted when an identity transition
/// requires purging stale ghost toggles, ensuring an already-working grant is never wiped.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn stale_macos_tcc_services_to_reset(
    current_sig: Option<&str>,
    prev_recorded_sig: Option<&str>,
    has_existing_settings: bool,
    ax_trusted: bool,
    listen_trusted: bool,
) -> Vec<&'static str> {
    if !should_auto_reset_stale_macos_tcc(
        current_sig,
        prev_recorded_sig,
        has_existing_settings,
        ax_trusted,
        listen_trusted,
    ) {
        return Vec::new();
    }
    let mut services = Vec::with_capacity(2);
    if !ax_trusted {
        services.push("Accessibility");
    }
    if !listen_trusted {
        services.push("ListenEvent");
    }
    services
}

/// Extracts `kCGSSessionSecureInputPID = <pid>` from `ioreg -l -w 0` output when another macOS
/// app has enabled Secure Keyboard Input (which silently blocks global keyboard capture).
#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_macos_secure_input_pid(ioreg_output: &str) -> Option<u32> {
    for line in ioreg_output.lines() {
        let Some((_, rhs)) = line.split_once("kCGSSessionSecureInputPID") else {
            continue;
        };
        let digits: String = rhs
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let Ok(pid) = digits.parse::<u32>() {
            if pid > 0 {
                return Some(pid);
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
pub mod macos_hook {
    use super::{
        hid_usage_to_vk, parse_macos_secure_input_pid, parse_macos_signing_identity,
        stale_macos_tcc_services_to_reset, KeySource, RawHookMsg, HOOK_TX, KEY_EVENTS_RECEIVED,
    };
    use crate::mac_keycodes::{keyboard_action_vk, macos_keycode_to_vk, modifier_down};
    use block2::{Block, RcBlock};
    use objc2_app_kit::{
        NSEvent, NSEventMask, NSEventType, NSWorkspace, NSWorkspaceDidWakeNotification,
        NSWorkspaceScreensDidWakeNotification, NSWorkspaceSessionDidBecomeActiveNotification,
    };
    use objc2_foundation::NSNotification;
    use std::ffi::c_void;
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
    use std::sync::{Once, OnceLock};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tauri::AppHandle;

    type CGEventTapProxy = *mut c_void;
    type CGEventRef = *mut c_void;
    type CFMachPortRef = *mut c_void;
    type CFRunLoopSourceRef = *mut c_void;
    type CFRunLoopTimerRef = *mut c_void;
    type CFRunLoopRef = *mut c_void;
    type CFStringRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFArrayRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type CFBooleanRef = *const c_void;
    type CGEventType = u32;
    type CGEventMask = u64;
    type CGDirectDisplayID = u32;

    type IOHIDManagerRef = *mut c_void;
    type IOHIDDeviceRef = *mut c_void;
    type IOHIDValueRef = *mut c_void;
    type IOHIDElementRef = *mut c_void;
    type IOReturn = i32;
    type IOOptionBits = u32;

    #[repr(C)]
    #[derive(Copy, Clone, Debug)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Copy, Clone, Debug)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Copy, Clone, Debug)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
    const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
    const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
    const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
    const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
    const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
    const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
    const K_CG_EVENT_KEY_DOWN: u32 = 10;
    const K_CG_EVENT_KEY_UP: u32 = 11;
    const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
    const K_CG_EVENT_SCROLL_WHEEL: u32 = 22;
    const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
    const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
    const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFFFFFE;
    const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFFFFFF;
    const K_CF_RUN_LOOP_RUN_FINISHED: i32 = 1;

    const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
    const K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_1: u32 = 11;

    const K_CG_HID_EVENT_TAP: u32 = 0;
    const K_CG_SESSION_EVENT_TAP: u32 = 1;
    const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
    const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;
    const K_CG_EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x08000100;
    const K_CF_NUMBER_SINT32_TYPE: isize = 3;

    const K_IO_HID_OPTIONS_TYPE_NONE: IOOptionBits = 0;
    const K_IO_RETURN_SUCCESS: IOReturn = 0;
    const K_HID_PAGE_GENERIC_DESKTOP: i32 = 0x01;
    const K_HID_USAGE_GD_KEYBOARD: i32 = 0x06;
    const K_HID_USAGE_GD_KEYPAD: i32 = 0x07;
    const K_HID_PAGE_KEYBOARD_OR_KEYPAD: u32 = 0x07;

    // CGEventFlags modifier masks
    const FLAG_OPTION: u64 = 0x00080000;

    type CGEventTapCallBack = extern "C" fn(
        proxy: CGEventTapProxy,
        event_type: CGEventType,
        event: CGEventRef,
        user_info: *mut c_void,
    ) -> CGEventRef;

    type CFRunLoopTimerCallBack = extern "C" fn(timer: CFRunLoopTimerRef, info: *mut c_void);

    type IOHIDValueCallback = extern "C" fn(
        context: *mut c_void,
        result: IOReturn,
        sender: *mut c_void,
        value: IOHIDValueRef,
    );

    type IOHIDDeviceCallback = extern "C" fn(
        context: *mut c_void,
        result: IOReturn,
        sender: *mut c_void,
        device: IOHIDDeviceRef,
    );

    #[link(name = "Carbon", kind = "framework")]
    extern "C" {
        fn IsSecureEventInputEnabled() -> u8;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGPreflightListenEventAccess() -> bool;
        fn CGRequestListenEventAccess() -> bool;
        fn CGEventSourceFlagsState(state_id: i32) -> u64;
        fn CGEventSourceButtonState(state_id: i32, button: u32) -> bool;
        fn CGEventTapCreate(
            tap: u32,
            place: u32,
            options: u32,
            events_of_interest: CGEventMask,
            callback: CGEventTapCallBack,
            user_info: *mut c_void,
        ) -> CFMachPortRef;
        fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
        fn CGEventTapIsEnabled(tap: CFMachPortRef) -> bool;
        fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
        fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
        fn CGEventGetFlags(event: CGEventRef) -> u64;
        fn CGMainDisplayID() -> CGDirectDisplayID;
        fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
        fn CGEventCreate(source: *const c_void) -> CGEventRef;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFRunLoopCommonModes: CFStringRef;
        static kCFRunLoopDefaultMode: CFStringRef;
        static kCFBooleanTrue: CFBooleanRef;
        static kCFTypeDictionaryKeyCallBacks: u8;
        static kCFTypeDictionaryValueCallBacks: u8;
        static kCFTypeArrayCallBacks: u8;

        fn CFStringCreateWithBytes(
            alloc: CFAllocatorRef,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> CFStringRef;
        fn CFNumberCreate(
            allocator: CFAllocatorRef,
            the_type: isize,
            value_ptr: *const c_void,
        ) -> *const c_void;
        fn CFArrayCreate(
            allocator: CFAllocatorRef,
            values: *const *const c_void,
            num_values: isize,
            call_backs: *const c_void,
        ) -> CFArrayRef;
        fn CFDictionaryCreate(
            allocator: CFAllocatorRef,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFDictionaryRef;
        fn CFMachPortCreateRunLoopSource(
            allocator: CFAllocatorRef,
            port: CFMachPortRef,
            order: isize,
        ) -> CFRunLoopSourceRef;
        fn CFMachPortInvalidate(port: CFMachPortRef);
        fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRemoveSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRun();
        fn CFRunLoopRunInMode(mode: CFStringRef, seconds: f64, return_after_source: u8) -> i32;
        fn CFRunLoopStop(rl: CFRunLoopRef);
        fn CFRunLoopPerformBlock(rl: CFRunLoopRef, mode: CFStringRef, block: &Block<dyn Fn()>);
        fn CFRunLoopWakeUp(rl: CFRunLoopRef);
        fn CFAbsoluteTimeGetCurrent() -> f64;
        fn CFRunLoopTimerCreate(
            allocator: CFAllocatorRef,
            fire_date: f64,
            interval: f64,
            flags: usize,
            order: isize,
            callout: CFRunLoopTimerCallBack,
            context: *mut c_void,
        ) -> CFRunLoopTimerRef;
        fn CFRunLoopAddTimer(rl: CFRunLoopRef, timer: CFRunLoopTimerRef, mode: CFStringRef);
        fn CFRunLoopTimerInvalidate(timer: CFRunLoopTimerRef);
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOHIDManagerCreate(allocator: CFAllocatorRef, options: IOOptionBits) -> IOHIDManagerRef;
        fn IOHIDManagerSetDeviceMatchingMultiple(manager: IOHIDManagerRef, multiple: CFArrayRef);
        fn IOHIDManagerRegisterInputValueCallback(
            manager: IOHIDManagerRef,
            callback: Option<IOHIDValueCallback>,
            context: *mut c_void,
        );
        fn IOHIDManagerRegisterDeviceMatchingCallback(
            manager: IOHIDManagerRef,
            callback: Option<IOHIDDeviceCallback>,
            context: *mut c_void,
        );
        fn IOHIDManagerRegisterDeviceRemovalCallback(
            manager: IOHIDManagerRef,
            callback: Option<IOHIDDeviceCallback>,
            context: *mut c_void,
        );
        fn IOHIDManagerScheduleWithRunLoop(
            manager: IOHIDManagerRef,
            run_loop: CFRunLoopRef,
            run_loop_mode: CFStringRef,
        );
        fn IOHIDManagerUnscheduleFromRunLoop(
            manager: IOHIDManagerRef,
            run_loop: CFRunLoopRef,
            run_loop_mode: CFStringRef,
        );
        fn IOHIDManagerOpen(manager: IOHIDManagerRef, options: IOOptionBits) -> IOReturn;
        fn IOHIDManagerClose(manager: IOHIDManagerRef, options: IOOptionBits) -> IOReturn;
        fn IOHIDValueGetElement(value: IOHIDValueRef) -> IOHIDElementRef;
        fn IOHIDValueGetLength(value: IOHIDValueRef) -> isize;
        fn IOHIDValueGetIntegerValue(value: IOHIDValueRef) -> isize;
        fn IOHIDElementGetUsagePage(element: IOHIDElementRef) -> u32;
        fn IOHIDElementGetUsage(element: IOHIDElementRef) -> u32;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        static kAXTrustedCheckOptionPrompt: CFStringRef;
        fn AXIsProcessTrusted() -> bool;
        fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
    }

    static MAC_APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();
    static HOOK_RUN_LOOP: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    static TAP_PORT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    static TAP_ACTIVE: AtomicBool = AtomicBool::new(false);
    static TAP_HAS_KEYBOARD: AtomicBool = AtomicBool::new(false);
    static HID_ACTIVE: AtomicBool = AtomicBool::new(false);
    static APPKIT_MONITOR_ACTIVE: AtomicBool = AtomicBool::new(false);
    static TAP_KEY_EVENTS: AtomicU64 = AtomicU64::new(0);
    static HID_KEY_EVENTS: AtomicU64 = AtomicU64::new(0);
    static APPKIT_KEY_EVENTS: AtomicU64 = AtomicU64::new(0);
    static HID_DEVICE_COUNT: AtomicU64 = AtomicU64::new(0);
    static SNAPSHOT_AX: AtomicBool = AtomicBool::new(false);
    static SNAPSHOT_LISTEN: AtomicBool = AtomicBool::new(false);
    static RECONNECT_REQUESTED: AtomicBool = AtomicBool::new(false);
    static HID_RECONNECT_REQUESTED: AtomicBool = AtomicBool::new(false);
    static LAST_TICK_WALL_MS: AtomicU64 = AtomicU64::new(0);

    /// Channel 3 (#63): Passive AppKit `NSEvent` global keyboard monitor backed purely by
    /// Accessibility (`AXIsProcessTrusted`), rescuing keyboard capture on macOS 15/26 when
    /// `ListenEvent` TCC lags behind or external Bluetooth keyboards bypass `IOHIDManager`.
    fn ensure_appkit_keyboard_monitor() {
        if !unsafe { AXIsProcessTrusted() } {
            return;
        }
        if APPKIT_MONITOR_ACTIVE.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(app) = MAC_APP_HANDLE.get() else {
            APPKIT_MONITOR_ACTIVE.store(false, Ordering::Release);
            return;
        };
        let queued = app.run_on_main_thread(|| {
            let mask = NSEventMask::KeyDown | NSEventMask::KeyUp | NSEventMask::FlagsChanged;
            let handler = RcBlock::new(|ev: NonNull<NSEvent>| {
                let ev_ref = unsafe { ev.as_ref() };
                let kc = ev_ref.keyCode();
                let Some(vk) = macos_keycode_to_vk(kc) else {
                    return;
                };
                let Some(tx) = HOOK_TX.get() else {
                    return;
                };
                match ev_ref.r#type() {
                    NSEventType::KeyDown => {
                        APPKIT_KEY_EVENTS.fetch_add(1, Ordering::Relaxed);
                        let _ = tx.try_send(RawHookMsg::KeyDown {
                            vk,
                            scan: kc as u32,
                            source: KeySource::AppKit,
                        });
                    }
                    NSEventType::KeyUp => {
                        let _ = tx.try_send(RawHookMsg::KeyUp {
                            vk,
                            scan: kc as u32,
                            source: KeySource::AppKit,
                        });
                    }
                    NSEventType::FlagsChanged => {
                        let flags = ev_ref.modifierFlags().0 as u64;
                        let Some(is_down) = modifier_down(kc, flags) else {
                            return;
                        };
                        if is_down {
                            APPKIT_KEY_EVENTS.fetch_add(1, Ordering::Relaxed);
                            let _ = tx.try_send(RawHookMsg::KeyDown {
                                vk,
                                scan: kc as u32,
                                source: KeySource::AppKit,
                            });
                        } else {
                            let _ = tx.try_send(RawHookMsg::KeyUp {
                                vk,
                                scan: kc as u32,
                                source: KeySource::AppKit,
                            });
                        }
                    }
                    _ => {}
                }
            });
            if let Some(monitor) =
                NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mask, &handler)
            {
                std::mem::forget(monitor);
            } else {
                APPKIT_MONITOR_ACTIVE.store(false, Ordering::Release);
            }
        });
        if queued.is_err() {
            APPKIT_MONITOR_ACTIVE.store(false, Ordering::Release);
        }
    }

    pub(super) fn start_input_listeners(app: AppHandle) {
        let _ = MAC_APP_HANDLE.set(app);
        install_wake_observers();
        ensure_appkit_keyboard_monitor();
        spawn_input_workers(run_event_tap_loop, run_hid_loop);
    }

    fn spawn_input_workers(
        event_tap: impl FnOnce() + Send + 'static,
        hid: impl FnOnce() + Send + 'static,
    ) -> (JoinHandle<()>, JoinHandle<()>) {
        // IOHIDManagerOpen/Close can block in a device driver. Keep that work off
        // the run loop that delivers CGEventTap keyboard and mouse events.
        (thread::spawn(event_tap), thread::spawn(hid))
    }

    fn install_wake_observers() {
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        let observer = RcBlock::new(|_: NonNull<NSNotification>| request_reconnect());
        // NSWorkspace retains these capture-free callbacks for the lifetime of the app.
        unsafe {
            for name in [
                NSWorkspaceDidWakeNotification,
                NSWorkspaceScreensDidWakeNotification,
                NSWorkspaceSessionDidBecomeActiveNotification,
            ] {
                center.addObserverForName_object_queue_usingBlock(
                    Some(name),
                    None,
                    None,
                    &observer,
                );
            }
        }
    }

    fn request_reconnect() {
        HID_RECONNECT_REQUESTED.store(true, Ordering::Release);
        if RECONNECT_REQUESTED.swap(true, Ordering::AcqRel) {
            return;
        }
        let rl = HOOK_RUN_LOOP.load(Ordering::Acquire);
        if !rl.is_null() {
            let stop = RcBlock::new(|| unsafe {
                if RECONNECT_REQUESTED.swap(false, Ordering::AcqRel) {
                    CFRunLoopStop(CFRunLoopGetCurrent());
                }
            });
            // The worker owns this run loop for the lifetime of the app. Schedule cleanup
            // on that same thread and wake it even when the watchdog has not fired.
            unsafe {
                CFRunLoopPerformBlock(rl, kCFRunLoopDefaultMode, &stop);
                CFRunLoopWakeUp(rl);
            }
        }
    }

    #[derive(Debug, Clone)]
    pub struct MacInputStatus {
        pub accessibility: bool,
        pub input_monitoring: bool,
        pub tap_active: bool,
        pub tap_has_keyboard: bool,
        pub hid_active: bool,
        pub hid_device_count: u64,
        pub appkit_active: bool,
        pub secure_input_enabled: bool,
        pub tap_key_events: u64,
        pub hid_key_events: u64,
        pub appkit_key_events: u64,
        pub key_events_received: u64,
    }

    fn wall_clock_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn detect_secure_input_owner() -> Option<String> {
        let out = std::process::Command::new("/usr/sbin/ioreg")
            .args(["-l", "-w", "0"])
            .output()
            .ok()?;
        let pid = parse_macos_secure_input_pid(&String::from_utf8_lossy(&out.stdout))?;
        let proc_name = std::process::Command::new("/bin/ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty());
        Some(match proc_name {
            Some(name) => format!("{} (PID {})", name, pid),
            None => format!("PID {}", pid),
        })
    }

    pub fn get_macos_input_status() -> MacInputStatus {
        MacInputStatus {
            accessibility: unsafe { AXIsProcessTrusted() },
            input_monitoring: unsafe { CGPreflightListenEventAccess() },
            tap_active: TAP_ACTIVE.load(Ordering::Acquire),
            tap_has_keyboard: TAP_HAS_KEYBOARD.load(Ordering::Acquire),
            hid_active: HID_ACTIVE.load(Ordering::Acquire),
            hid_device_count: HID_DEVICE_COUNT.load(Ordering::Acquire),
            appkit_active: APPKIT_MONITOR_ACTIVE.load(Ordering::Acquire),
            secure_input_enabled: unsafe { IsSecureEventInputEnabled() != 0 },
            tap_key_events: TAP_KEY_EVENTS.load(Ordering::Relaxed),
            hid_key_events: HID_KEY_EVENTS.load(Ordering::Relaxed),
            appkit_key_events: APPKIT_KEY_EVENTS.load(Ordering::Relaxed),
            key_events_received: KEY_EVENTS_RECEIVED.load(Ordering::Relaxed),
        }
    }

    pub fn trigger_macos_reconnect() {
        unsafe {
            if !CGPreflightListenEventAccess() {
                let _ = CGRequestListenEventAccess();
            }
        }
        ensure_appkit_keyboard_monitor();
        request_reconnect();
    }

    pub fn open_macos_privacy_pane(pane: &str) {
        let url = match pane {
            "input_monitoring" => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent"
            }
            _ => "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
        };
        let _ = std::process::Command::new("open").arg(url).spawn();
    }

    pub fn show_macos_diagnostics_dialog() {
        std::thread::spawn(|| {
            let st = get_macos_input_status();
            let ax_txt = if st.accessibility {
                "已授权"
            } else {
                "未生效"
            };
            let listen_txt = if st.input_monitoring {
                "已授权"
            } else {
                "未生效"
            };
            let tap_txt = if st.tap_active && st.tap_has_keyboard {
                format!("运行中（已收 {} 次按键）", st.tap_key_events)
            } else if st.tap_active {
                "仅鼠标（缺少键盘权限）".to_string()
            } else {
                "未运行".to_string()
            };
            let hid_txt = if st.hid_active {
                format!(
                    "运行中（已识别 {} 台键盘，已收 {} 次按键）",
                    st.hid_device_count, st.hid_key_events
                )
            } else {
                "未运行（需输入监控权限）".to_string()
            };
            let appkit_txt = if st.appkit_active {
                format!("运行中（已收 {} 次按键）", st.appkit_key_events)
            } else {
                "未运行（需辅助功能权限）".to_string()
            };
            let secure_txt = if st.secure_input_enabled {
                match detect_secure_input_owner() {
                    Some(owner) => format!("已锁定（被 {} 占用）", owner),
                    None => "已锁定（其他应用开启了安全键盘输入）".to_string(),
                }
            } else {
                "未锁定（正常）".to_string()
            };
            let tip = if !st.accessibility || !st.input_monitoring {
                "若系统设置里开关亮着但这里显示「未生效」，说明更新版本后系统权限缓存过期：请直接点击托盘「重置旧权限并重新授权」，或在系统设置中先点「-」删除旧 KuroCat 再点「+」重新添加，然后完全退出并重开 KuroCat。"
            } else if st.secure_input_enabled {
                "检测到系统当前处于「安全键盘输入」锁定状态，macOS 会临时拦截所有全局键盘监听（常见于终端菜单开启了「安全键盘输入」、密码管理器或网银控件）。关闭对应应用或取消勾选后即可立即恢复。"
            } else if st.key_events_received == 0 {
                "权限均已生效！请先随便敲几下键盘测试；若刚刚才打开权限或使用外置蓝牙键盘/Karabiner 仍无响应，请先完全退出 KuroCat（托盘「退出」）再重新打开，以刷新 macOS 15/26 进程级输入监控令牌。"
            } else {
                "键盘监听工作正常！"
            };

            let msg = format!(
                "辅助功能权限：{}\n输入监控权限：{}\nCGEventTap 通道：{}\nIOHIDManager 通道：{}\nAppKit 备用通道：{}\n安全键盘输入状态：{}\n累计全局按键：{} 次\n\n{}",
                ax_txt,
                listen_txt,
                tap_txt,
                hid_txt,
                appkit_txt,
                secure_txt,
                st.key_events_received,
                tip
            );
            let escaped = msg
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n");
            let script = format!(
                "display dialog \"{}\" with title \"KuroCat 键盘监听诊断\" buttons {{\"确定\"}} default button \"确定\"",
                escaped
            );
            let _ = std::process::Command::new("osascript")
                .args(["-e", &script])
                .spawn();
        });
    }

    pub fn main_display_size() -> (f64, f64) {
        unsafe {
            let bounds = CGDisplayBounds(CGMainDisplayID());
            (bounds.size.width.max(1.0), bounds.size.height.max(1.0))
        }
    }

    pub fn cursor_pos_points() -> Option<(f64, f64)> {
        unsafe {
            let ev = CGEventCreate(std::ptr::null());
            if ev.is_null() {
                return None;
            }
            let pt = CGEventGetLocation(ev);
            CFRelease(ev as *const c_void);
            Some((pt.x, pt.y))
        }
    }

    const MACOS_BUNDLE_ID: &str = "com.kurocat.pet";

    fn current_macos_app_bundle() -> Option<std::path::PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let mut cur = exe.as_path();
        while let Some(parent) = cur.parent() {
            if parent.extension().and_then(|s| s.to_str()) == Some("app") {
                return Some(parent.to_path_buf());
            }
            cur = parent;
        }
        None
    }

    fn read_current_signing_identity() -> Option<String> {
        let bundle = current_macos_app_bundle()?;
        let out = std::process::Command::new("/usr/bin/codesign")
            .args(["-d", "-r-", bundle.to_str()?])
            .output()
            .ok()?;
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        parse_macos_signing_identity(&combined)
    }

    fn run_tccutil_reset_services(services: &[&str]) {
        if services.is_empty() {
            return;
        }
        for service in services {
            let _ = std::process::Command::new("/usr/bin/tccutil")
                .args(["reset", service, MACOS_BUNDLE_ID])
                .status();
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    fn run_tccutil_reset_all() {
        run_tccutil_reset_services(&["Accessibility", "ListenEvent"]);
    }

    /// Automatically purges stale broken TCC "ghost toggles" once after a signing identity change
    /// (covers ad-hoc rebuilds AND migrating from legacy ad-hoc <= v5.1.2 to fixed certificate >= v5.1.3).
    /// Only resets the specific service(s) that are currently untrusted so working grants are never wiped.
    fn cleanup_stale_tcc_on_signature_change() {
        let curr_sig = read_current_signing_identity();
        let Some(ref sig_str) = curr_sig else {
            return;
        };

        // Keep legacy filename `macos-adhoc-sig.txt` for seamless upgrade detection from <= v5.1.2
        let marker_path = crate::config::app_data_dir().join("macos-adhoc-sig.txt");
        let prev_sig = std::fs::read_to_string(&marker_path).ok();
        let has_existing_settings = crate::config::config_path().is_file();
        let (ax_trusted, listen_trusted) =
            unsafe { (AXIsProcessTrusted(), CGPreflightListenEventAccess()) };

        let to_reset = stale_macos_tcc_services_to_reset(
            Some(sig_str.as_str()),
            prev_sig.as_deref(),
            has_existing_settings,
            ax_trusted,
            listen_trusted,
        );
        if !to_reset.is_empty() {
            run_tccutil_reset_services(&to_reset);
        }

        if prev_sig.as_deref().map(str::trim) != Some(sig_str.as_str()) {
            if let Some(parent) = marker_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&marker_path, sig_str);
        }
    }

    /// Manual 1-click tray escape hatch: purges stale TCC entries and triggers fresh OS prompts.
    pub fn reset_and_request_macos_permissions() {
        std::thread::spawn(|| {
            run_tccutil_reset_all();
            request_permissions_once();
            open_macos_privacy_pane("accessibility");
            request_reconnect();
        });
    }

    fn initialize_input_permissions() {
        static INITIALIZED: Once = Once::new();
        INITIALIZED.call_once(|| {
            cleanup_stale_tcc_on_signature_change();
            request_permissions_once();
        });
    }

    fn request_permissions_once() {
        unsafe {
            if !AXIsProcessTrusted() {
                let keys = [kAXTrustedCheckOptionPrompt as *const c_void];
                let vals = [kCFBooleanTrue as *const c_void];
                let opts = CFDictionaryCreate(
                    std::ptr::null(),
                    keys.as_ptr(),
                    vals.as_ptr(),
                    1,
                    std::ptr::null(),
                    std::ptr::null(),
                );
                let _ = AXIsProcessTrustedWithOptions(opts);
                if !opts.is_null() {
                    CFRelease(opts as *const c_void);
                }
            }
            if !CGPreflightListenEventAccess() {
                let _ = CGRequestListenEventAccess();
            }
        }
    }

    extern "C" fn tap_callback(
        _proxy: CGEventTapProxy,
        event_type: CGEventType,
        event: CGEventRef,
        _user_info: *mut c_void,
    ) -> CGEventRef {
        if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
            || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
        {
            let tap = TAP_PORT.load(Ordering::Acquire);
            if !tap.is_null() {
                unsafe { CGEventTapEnable(tap, true) };
            }
            return event;
        }

        if let Some(tx) = HOOK_TX.get() {
            unsafe {
                match event_type {
                    K_CG_EVENT_KEY_DOWN => {
                        let kc =
                            CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) as u16;
                        if let Some(vk) = macos_keycode_to_vk(kc) {
                            TAP_KEY_EVENTS.fetch_add(1, Ordering::Relaxed);
                            let _ = tx.try_send(RawHookMsg::KeyDown {
                                vk,
                                scan: kc as u32,
                                source: KeySource::Primary,
                            });
                        }
                    }
                    K_CG_EVENT_KEY_UP => {
                        let kc =
                            CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) as u16;
                        if let Some(vk) = macos_keycode_to_vk(kc) {
                            let _ = tx.try_send(RawHookMsg::KeyUp {
                                vk,
                                scan: kc as u32,
                                source: KeySource::Primary,
                            });
                        }
                    }
                    K_CG_EVENT_FLAGS_CHANGED => {
                        let kc =
                            CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) as u16;
                        let flags = CGEventGetFlags(event);
                        let Some(is_down) = modifier_down(kc, flags) else {
                            return event;
                        };
                        if let Some(vk) = macos_keycode_to_vk(kc) {
                            if is_down {
                                TAP_KEY_EVENTS.fetch_add(1, Ordering::Relaxed);
                                let _ = tx.try_send(RawHookMsg::KeyDown {
                                    vk,
                                    scan: kc as u32,
                                    source: KeySource::Primary,
                                });
                            } else {
                                let _ = tx.try_send(RawHookMsg::KeyUp {
                                    vk,
                                    scan: kc as u32,
                                    source: KeySource::Primary,
                                });
                            }
                        }
                    }
                    K_CG_EVENT_MOUSE_MOVED
                    | K_CG_EVENT_LEFT_MOUSE_DRAGGED
                    | K_CG_EVENT_RIGHT_MOUSE_DRAGGED => {
                        // kCGMouseEventSubtype (3): 1 = TabletPoint, 2 = TabletProximity
                        let subtype = CGEventGetIntegerValueField(event, 3);
                        if subtype == 1 || subtype == 2 {
                            crate::input_hook::record_pen_input();
                        } else {
                            crate::input_hook::record_regular_mouse_input();
                        }
                        let pt = CGEventGetLocation(event);
                        let _ = tx.try_send(RawHookMsg::MouseMove {
                            x: pt.x.round() as i32,
                            y: pt.y.round() as i32,
                        });
                    }
                    K_CG_EVENT_LEFT_MOUSE_DOWN => {
                        let subtype = CGEventGetIntegerValueField(event, 3);
                        if subtype == 1 || subtype == 2 {
                            crate::input_hook::record_pen_input();
                        } else {
                            crate::input_hook::record_regular_mouse_input();
                        }
                        let _ = tx.try_send(RawHookMsg::MouseDown("left"));
                    }
                    K_CG_EVENT_LEFT_MOUSE_UP => {
                        let _ = tx.try_send(RawHookMsg::MouseUp("left"));
                    }
                    K_CG_EVENT_RIGHT_MOUSE_DOWN => {
                        let _ = tx.try_send(RawHookMsg::MouseDown("right"));
                    }
                    K_CG_EVENT_RIGHT_MOUSE_UP => {
                        let _ = tx.try_send(RawHookMsg::MouseUp("right"));
                    }
                    K_CG_EVENT_OTHER_MOUSE_DOWN => {
                        let _ = tx.try_send(RawHookMsg::MouseDown("middle"));
                    }
                    K_CG_EVENT_OTHER_MOUSE_UP => {
                        let _ = tx.try_send(RawHookMsg::MouseUp("middle"));
                    }
                    K_CG_EVENT_SCROLL_WHEEL => {
                        let delta = CGEventGetIntegerValueField(
                            event,
                            K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_1,
                        ) as i16;
                        let _ = tx.try_send(RawHookMsg::MouseWheel(delta));
                    }
                    _ => {}
                }
            }
        }
        event
    }

    extern "C" fn hid_device_matched_callback(
        _context: *mut c_void,
        _result: IOReturn,
        _sender: *mut c_void,
        _device: IOHIDDeviceRef,
    ) {
        HID_DEVICE_COUNT.fetch_add(1, Ordering::AcqRel);
    }

    extern "C" fn hid_device_removed_callback(
        _context: *mut c_void,
        _result: IOReturn,
        _sender: *mut c_void,
        _device: IOHIDDeviceRef,
    ) {
        let _ = HID_DEVICE_COUNT.fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
            Some(cur.saturating_sub(1))
        });
    }

    extern "C" fn hid_input_callback(
        _context: *mut c_void,
        _result: IOReturn,
        _sender: *mut c_void,
        value: IOHIDValueRef,
    ) {
        if value.is_null() {
            return;
        }
        unsafe {
            // Apple IOKit requirement: never call IOHIDValueGetIntegerValue on multi-byte NKRO /
            // vendor HID reports (> sizeof(CFIndex)), which external Bluetooth MK keyboards emit!
            let len = IOHIDValueGetLength(value);
            if len <= 0 || len > 8 {
                return;
            }
            let elem = IOHIDValueGetElement(value);
            if elem.is_null() {
                return;
            }
            let page = IOHIDElementGetUsagePage(elem);
            let usage = IOHIDElementGetUsage(elem);
            let mapped = if page == K_HID_PAGE_KEYBOARD_OR_KEYPAD {
                hid_usage_to_vk(usage)
            } else {
                keyboard_action_vk(page, usage)
            };
            let Some(vk) = mapped else {
                return;
            };
            let pressed = IOHIDValueGetIntegerValue(value) != 0;
            if let Some(tx) = HOOK_TX.get() {
                if pressed {
                    HID_KEY_EVENTS.fetch_add(1, Ordering::Relaxed);
                    let _ = tx.try_send(RawHookMsg::KeyDown {
                        vk,
                        scan: usage,
                        source: KeySource::Hid,
                    });
                } else {
                    let _ = tx.try_send(RawHookMsg::KeyUp {
                        vk,
                        scan: usage,
                        source: KeySource::Hid,
                    });
                }
            }
        }
    }

    unsafe fn cf_string_from_str(s: &str) -> CFStringRef {
        CFStringCreateWithBytes(
            std::ptr::null(),
            s.as_ptr(),
            s.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
            0,
        )
    }

    unsafe fn make_hid_matching_dict(
        page_key: &str,
        usage_key: &str,
        usage_page: i32,
        usage: i32,
    ) -> CFDictionaryRef {
        let k_page = cf_string_from_str(page_key);
        let k_usage = cf_string_from_str(usage_key);
        let v_page = CFNumberCreate(
            std::ptr::null(),
            K_CF_NUMBER_SINT32_TYPE,
            &usage_page as *const i32 as *const c_void,
        );
        let v_usage = CFNumberCreate(
            std::ptr::null(),
            K_CF_NUMBER_SINT32_TYPE,
            &usage as *const i32 as *const c_void,
        );
        let keys = [k_page as *const c_void, k_usage as *const c_void];
        let vals = [v_page, v_usage];
        let dict = CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            2,
            &kCFTypeDictionaryKeyCallBacks as *const u8 as *const c_void,
            &kCFTypeDictionaryValueCallBacks as *const u8 as *const c_void,
        );
        if !k_page.is_null() {
            CFRelease(k_page);
        }
        if !k_usage.is_null() {
            CFRelease(k_usage);
        }
        if !v_page.is_null() {
            CFRelease(v_page);
        }
        if !v_usage.is_null() {
            CFRelease(v_usage);
        }
        dict
    }

    /// Creates a non-exclusive read-only IOHIDManager subscribed to all Keyboard & Keypad
    /// devices — matching BOTH DeviceUsage* and PrimaryUsage* so composite USB/Bluetooth
    /// mechanical keyboards (#63) and Karabiner VirtualHIDKeyboard all attach cleanly.
    unsafe fn start_hid_keyboard_listener(rl: CFRunLoopRef) -> IOHIDManagerRef {
        let mgr = IOHIDManagerCreate(std::ptr::null(), K_IO_HID_OPTIONS_TYPE_NONE);
        if mgr.is_null() {
            return std::ptr::null_mut();
        }
        let d_kb = make_hid_matching_dict(
            "DeviceUsagePage",
            "DeviceUsage",
            K_HID_PAGE_GENERIC_DESKTOP,
            K_HID_USAGE_GD_KEYBOARD,
        );
        let d_kp = make_hid_matching_dict(
            "DeviceUsagePage",
            "DeviceUsage",
            K_HID_PAGE_GENERIC_DESKTOP,
            K_HID_USAGE_GD_KEYPAD,
        );
        let p_kb = make_hid_matching_dict(
            "PrimaryUsagePage",
            "PrimaryUsage",
            K_HID_PAGE_GENERIC_DESKTOP,
            K_HID_USAGE_GD_KEYBOARD,
        );
        let p_kp = make_hid_matching_dict(
            "PrimaryUsagePage",
            "PrimaryUsage",
            K_HID_PAGE_GENERIC_DESKTOP,
            K_HID_USAGE_GD_KEYPAD,
        );
        if !d_kb.is_null() && !d_kp.is_null() && !p_kb.is_null() && !p_kp.is_null() {
            let dicts = [
                d_kb as *const c_void,
                d_kp as *const c_void,
                p_kb as *const c_void,
                p_kp as *const c_void,
            ];
            let arr = CFArrayCreate(
                std::ptr::null(),
                dicts.as_ptr(),
                dicts.len() as isize,
                &kCFTypeArrayCallBacks as *const u8 as *const c_void,
            );
            if !arr.is_null() {
                IOHIDManagerSetDeviceMatchingMultiple(mgr, arr);
                CFRelease(arr);
            }
        }
        for d in [d_kb, d_kp, p_kb, p_kp] {
            if !d.is_null() {
                CFRelease(d);
            }
        }

        HID_DEVICE_COUNT.store(0, Ordering::Release);
        IOHIDManagerRegisterDeviceMatchingCallback(
            mgr,
            Some(hid_device_matched_callback),
            std::ptr::null_mut(),
        );
        IOHIDManagerRegisterDeviceRemovalCallback(
            mgr,
            Some(hid_device_removed_callback),
            std::ptr::null_mut(),
        );
        IOHIDManagerRegisterInputValueCallback(mgr, Some(hid_input_callback), std::ptr::null_mut());
        IOHIDManagerScheduleWithRunLoop(mgr, rl, kCFRunLoopCommonModes);

        let ret = IOHIDManagerOpen(mgr, K_IO_HID_OPTIONS_TYPE_NONE);
        if ret != K_IO_RETURN_SUCCESS {
            IOHIDManagerRegisterDeviceMatchingCallback(mgr, None, std::ptr::null_mut());
            IOHIDManagerRegisterDeviceRemovalCallback(mgr, None, std::ptr::null_mut());
            IOHIDManagerRegisterInputValueCallback(mgr, None, std::ptr::null_mut());
            IOHIDManagerUnscheduleFromRunLoop(mgr, rl, kCFRunLoopCommonModes);
            CFRelease(mgr as *const c_void);
            return std::ptr::null_mut();
        }
        mgr
    }

    fn run_hid_loop() {
        initialize_input_permissions();
        // A single worker owns the HID manager, even if opening a device is slow.
        // Other notifications can request a reconnect without spawning more workers.
        unsafe {
            let rl = CFRunLoopGetCurrent();
            loop {
                HID_RECONNECT_REQUESTED.store(false, Ordering::Release);
                if !CGPreflightListenEventAccess() {
                    thread::sleep(Duration::from_secs(2));
                    continue;
                }

                let mgr = start_hid_keyboard_listener(rl);
                if mgr.is_null() {
                    thread::sleep(Duration::from_secs(2));
                    continue;
                }
                HID_ACTIVE.store(true, Ordering::Release);
                while !HID_RECONNECT_REQUESTED.swap(false, Ordering::AcqRel)
                    && CGPreflightListenEventAccess()
                {
                    if CFRunLoopRunInMode(kCFRunLoopDefaultMode, 2.0, 0)
                        == K_CF_RUN_LOOP_RUN_FINISHED
                    {
                        break;
                    }
                }
                HID_ACTIVE.store(false, Ordering::Release);
                HID_DEVICE_COUNT.store(0, Ordering::Release);
                IOHIDManagerRegisterDeviceMatchingCallback(mgr, None, std::ptr::null_mut());
                IOHIDManagerRegisterDeviceRemovalCallback(mgr, None, std::ptr::null_mut());
                IOHIDManagerRegisterInputValueCallback(mgr, None, std::ptr::null_mut());
                IOHIDManagerUnscheduleFromRunLoop(mgr, rl, kCFRunLoopCommonModes);
                IOHIDManagerClose(mgr, K_IO_HID_OPTIONS_TYPE_NONE);
                CFRelease(mgr);
                thread::sleep(Duration::from_millis(500));
            }
        }
    }

    /// Periodic self-healing watchdog running on the exact same CFRunLoop thread.
    /// Automatically tears down & rebuilds listeners when:
    /// 1. The user grants Input Monitoring or Accessibility after launch (no restart needed!)
    /// 2. A long gap suggests sleep, as a fallback for missed workspace notifications
    /// 3. The CGEventTap gets disabled and cannot be re-enabled in place
    /// 4. The user clicks "重新连接键盘监听" in the menu bar
    extern "C" fn health_timer_callback(_timer: CFRunLoopTimerRef, _info: *mut c_void) {
        unsafe {
            let now_ms = wall_clock_ms();
            let prev_ms = LAST_TICK_WALL_MS.swap(now_ms, Ordering::AcqRel);
            let woke_from_sleep = prev_ms > 0 && now_ms.saturating_sub(prev_ms) > 12_000;
            if woke_from_sleep {
                HID_RECONNECT_REQUESTED.store(true, Ordering::Release);
            }

            let ax_now = AXIsProcessTrusted();
            let listen_now = CGPreflightListenEventAccess();
            let ax_upgraded = !SNAPSHOT_AX.load(Ordering::Acquire) && ax_now;
            let listen_upgraded = !SNAPSHOT_LISTEN.load(Ordering::Acquire) && listen_now;
            let reconnect_requested = RECONNECT_REQUESTED.swap(false, Ordering::AcqRel);

            let tap = TAP_PORT.load(Ordering::Acquire);
            let mut tap_dead = false;
            if !tap.is_null() {
                if !CGEventTapIsEnabled(tap) {
                    CGEventTapEnable(tap, true);
                    if !CGEventTapIsEnabled(tap) {
                        tap_dead = true;
                    }
                }
            } else if ax_now || listen_now {
                tap_dead = true;
            }
            TAP_ACTIVE.store(!tap.is_null() && !tap_dead, Ordering::Release);

            if ax_now && !APPKIT_MONITOR_ACTIVE.load(Ordering::Acquire) {
                ensure_appkit_keyboard_monitor();
            }
            if ax_upgraded || listen_upgraded {
                HID_RECONNECT_REQUESTED.store(true, Ordering::Release);
            }
            if reconnect_requested || ax_upgraded || listen_upgraded || woke_from_sleep || tap_dead {
                CFRunLoopStop(CFRunLoopGetCurrent());
            }
        }
    }

    // kCGEventSourceStateCombinedSessionState = 0; works without Accessibility / Input Monitoring
    // permissions so macOS users can always hold Option or drag the pet reliably.
    const K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE: i32 = 0;
    const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;

    pub fn is_alt_pressed() -> bool {
        let flags = unsafe { CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE) };
        (flags & FLAG_OPTION) != 0
    }

    pub fn is_left_mouse_down() -> bool {
        unsafe {
            CGEventSourceButtonState(
                K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE,
                K_CG_MOUSE_BUTTON_LEFT,
            )
        }
    }

    fn run_event_tap_loop() {
        let rl = unsafe { CFRunLoopGetCurrent() };
        HOOK_RUN_LOOP.store(rl, Ordering::Release);
        initialize_input_permissions();

        let mouse_mask: CGEventMask = (1u64 << K_CG_EVENT_LEFT_MOUSE_DOWN)
            | (1u64 << K_CG_EVENT_LEFT_MOUSE_UP)
            | (1u64 << K_CG_EVENT_RIGHT_MOUSE_DOWN)
            | (1u64 << K_CG_EVENT_RIGHT_MOUSE_UP)
            | (1u64 << K_CG_EVENT_MOUSE_MOVED)
            | (1u64 << K_CG_EVENT_LEFT_MOUSE_DRAGGED)
            | (1u64 << K_CG_EVENT_RIGHT_MOUSE_DRAGGED)
            | (1u64 << K_CG_EVENT_SCROLL_WHEEL)
            | (1u64 << K_CG_EVENT_OTHER_MOUSE_DOWN)
            | (1u64 << K_CG_EVENT_OTHER_MOUSE_UP);

        let full_mask: CGEventMask = mouse_mask
            | (1u64 << K_CG_EVENT_KEY_DOWN)
            | (1u64 << K_CG_EVENT_KEY_UP)
            | (1u64 << K_CG_EVENT_FLAGS_CHANGED);

        loop {
            unsafe {
                let ax_ok = AXIsProcessTrusted();
                let listen_ok = CGPreflightListenEventAccess();
                if !ax_ok && !listen_ok {
                    TAP_PORT.store(std::ptr::null_mut(), Ordering::Release);
                    TAP_HAS_KEYBOARD.store(false, Ordering::Release);
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }

                SNAPSHOT_AX.store(ax_ok, Ordering::Release);
                SNAPSHOT_LISTEN.store(listen_ok, Ordering::Release);
                LAST_TICK_WALL_MS.store(wall_clock_ms(), Ordering::Release);
                if ax_ok {
                    ensure_appkit_keyboard_monitor();
                }

                // Channel 1 (#63): CGEventTap (mouse + keyboard).
                // On macOS 15/26, a LISTEN_ONLY tap can succeed for mouse events while silently
                // dropping keyboard events when ListenEvent TCC lags behind Accessibility or on
                // external Bluetooth keyboards. When Accessibility is granted, prefer an
                // Accessibility-backed HID-level pass-through tap (our callback only does an O(1)
                // non-blocking channel send), then fall back to Session / ListenOnly / mouse-only.
                let mut tap_has_kb = true;
                let mut tap: CFMachPortRef = std::ptr::null_mut();
                let attempts: &[(u32, u32)] = if ax_ok {
                    &[
                        (K_CG_HID_EVENT_TAP, K_CG_EVENT_TAP_OPTION_DEFAULT),
                        (K_CG_SESSION_EVENT_TAP, K_CG_EVENT_TAP_OPTION_DEFAULT),
                        (K_CG_HID_EVENT_TAP, K_CG_EVENT_TAP_OPTION_LISTEN_ONLY),
                        (K_CG_SESSION_EVENT_TAP, K_CG_EVENT_TAP_OPTION_LISTEN_ONLY),
                    ]
                } else {
                    &[
                        (K_CG_HID_EVENT_TAP, K_CG_EVENT_TAP_OPTION_LISTEN_ONLY),
                        (K_CG_SESSION_EVENT_TAP, K_CG_EVENT_TAP_OPTION_LISTEN_ONLY),
                        (K_CG_SESSION_EVENT_TAP, K_CG_EVENT_TAP_OPTION_DEFAULT),
                    ]
                };
                for &(loc, opt) in attempts {
                    tap = CGEventTapCreate(
                        loc,
                        K_CG_HEAD_INSERT_EVENT_TAP,
                        opt,
                        full_mask,
                        tap_callback,
                        std::ptr::null_mut(),
                    );
                    if !tap.is_null() {
                        break;
                    }
                }
                if tap.is_null() {
                    tap_has_kb = false;
                    tap = CGEventTapCreate(
                        K_CG_SESSION_EVENT_TAP,
                        K_CG_HEAD_INSERT_EVENT_TAP,
                        K_CG_EVENT_TAP_OPTION_LISTEN_ONLY,
                        mouse_mask,
                        tap_callback,
                        std::ptr::null_mut(),
                    );
                }

                let mut tap_src: CFRunLoopSourceRef = std::ptr::null_mut();
                if !tap.is_null() {
                    tap_src = CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0);
                    if !tap_src.is_null() {
                        TAP_PORT.store(tap, Ordering::Release);
                        TAP_HAS_KEYBOARD.store(tap_has_kb, Ordering::Release);
                        CFRunLoopAddSource(rl, tap_src, kCFRunLoopCommonModes);
                        CGEventTapEnable(tap, true);
                        TAP_ACTIVE.store(CGEventTapIsEnabled(tap), Ordering::Release);
                    } else {
                        CFMachPortInvalidate(tap);
                        CFRelease(tap as *const c_void);
                        tap = std::ptr::null_mut();
                        TAP_PORT.store(std::ptr::null_mut(), Ordering::Release);
                        TAP_HAS_KEYBOARD.store(false, Ordering::Release);
                    }
                } else {
                    TAP_PORT.store(std::ptr::null_mut(), Ordering::Release);
                    TAP_HAS_KEYBOARD.store(false, Ordering::Release);
                }

                if tap.is_null() {
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }

                // 2-second watchdog timer on the same RunLoop for zero-restart permission upgrades & sleep recovery
                let timer = CFRunLoopTimerCreate(
                    std::ptr::null(),
                    CFAbsoluteTimeGetCurrent() + 2.0,
                    2.0,
                    0,
                    0,
                    health_timer_callback,
                    std::ptr::null_mut(),
                );
                if !timer.is_null() {
                    CFRunLoopAddTimer(rl, timer, kCFRunLoopCommonModes);
                }

                CFRunLoopRun();

                // Clean teardown before re-initializing
                if !timer.is_null() {
                    CFRunLoopTimerInvalidate(timer);
                    CFRelease(timer as *const c_void);
                }
                if !tap.is_null() {
                    TAP_ACTIVE.store(false, Ordering::Release);
                    TAP_PORT.store(std::ptr::null_mut(), Ordering::Release);
                    TAP_HAS_KEYBOARD.store(false, Ordering::Release);
                    if !tap_src.is_null() {
                        CFRunLoopRemoveSource(rl, tap_src, kCFRunLoopCommonModes);
                        CFRelease(tap_src as *const c_void);
                    }
                    CFMachPortInvalidate(tap);
                    CFRelease(tap as *const c_void);
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    #[cfg(test)]
    mod wake_tests {
        use super::*;
        use std::sync::mpsc;

        extern "C" fn keep_run_loop_open(_: CFRunLoopTimerRef, _: *mut c_void) {}

        #[test]
        fn workspace_resume_reconnects_event_tap_while_hid_open_is_blocked() {
            install_wake_observers();
            let center = NSWorkspace::sharedWorkspace().notificationCenter();
            for name in unsafe {
                [
                    NSWorkspaceDidWakeNotification,
                    NSWorkspaceScreensDidWakeNotification,
                    NSWorkspaceSessionDidBecomeActiveNotification,
                ]
            } {
                unsafe { center.postNotificationName_object(name, None) };
                assert!(RECONNECT_REQUESTED.swap(false, Ordering::AcqRel), "{name}");
                assert!(HID_RECONNECT_REQUESTED.swap(false, Ordering::AcqRel), "{name}");
            }

            let (tap_ready, wait_for_tap) = mpsc::channel();
            let (tap_result, wait_for_result) = mpsc::channel();
            let (hid_opening, wait_for_hid) = mpsc::channel();
            let (unblock_hid, wait_to_unblock) = mpsc::channel();
            let (tap, hid) = spawn_input_workers(
                move || unsafe {
                    let rl = CFRunLoopGetCurrent();
                    let timer = CFRunLoopTimerCreate(
                        std::ptr::null(),
                        CFAbsoluteTimeGetCurrent() + 10.0,
                        0.0,
                        0,
                        0,
                        keep_run_loop_open,
                        std::ptr::null_mut(),
                    );
                    assert!(!timer.is_null());
                    CFRunLoopAddTimer(rl, timer, kCFRunLoopDefaultMode);
                    HOOK_RUN_LOOP.store(rl, Ordering::Release);
                    tap_ready.send(()).unwrap();
                    let result = CFRunLoopRunInMode(kCFRunLoopDefaultMode, 3.0, 0);
                    HOOK_RUN_LOOP.store(std::ptr::null_mut(), Ordering::Release);
                    CFRunLoopTimerInvalidate(timer);
                    CFRelease(timer);
                    tap_result.send(result).unwrap();
                },
                move || {
                    hid_opening.send(()).unwrap();
                    let _ = wait_to_unblock.recv();
                },
            );
            wait_for_hid.recv_timeout(Duration::from_secs(3)).unwrap();
            wait_for_tap.recv_timeout(Duration::from_secs(3)).unwrap();
            unsafe { center.postNotificationName_object(NSWorkspaceDidWakeNotification, None) };
            let result = wait_for_result.recv_timeout(Duration::from_secs(2));
            unblock_hid.send(()).unwrap();
            tap.join().unwrap();
            hid.join().unwrap();
            const K_CF_RUN_LOOP_RUN_STOPPED: i32 = 2;
            assert_eq!(result.unwrap(), K_CF_RUN_LOOP_RUN_STOPPED);
            assert!(HID_RECONNECT_REQUESTED.swap(false, Ordering::AcqRel));
        }
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn is_wayland_session_env(
    wayland_display: Option<&str>,
    xdg_session_type: Option<&str>,
) -> bool {
    if wayland_display.is_some_and(|v| !v.trim().is_empty()) {
        return true;
    }
    xdg_session_type.is_some_and(|v| v.trim().eq_ignore_ascii_case("wayland"))
}

/// Parses Linux `/sys/class/input/eventN/device/capabilities/key` (space-separated hex
/// `unsigned long` words, MSB word first) and returns `true` only when core keyboard keys
/// (`KEY_ENTER = 28`, `KEY_A = 30`, `KEY_SPACE = 57`) are all present.
/// Prevents uaccess-readable gamepads, power buttons, or headset knobs from falsely
/// triggering the Wayland evdev path when the user has not granted keyboard access.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn sysfs_key_cap_has_keyboard(raw: &str, bits_per_long: usize) -> bool {
    if bits_per_long != 32 && bits_per_long != 64 {
        return false;
    }
    let words: Vec<u64> = raw
        .split_whitespace()
        .rev()
        .filter_map(|w| u64::from_str_radix(w, 16).ok())
        .collect();
    if words.is_empty() {
        return false;
    }
    let has_key = |code: usize| -> bool {
        let word_idx = code / bits_per_long;
        let bit_idx = code % bits_per_long;
        words
            .get(word_idx)
            .is_some_and(|&w| (w & (1u64 << bit_idx)) != 0)
    };
    has_key(28) && has_key(30) && has_key(57)
}

#[cfg(target_os = "linux")]
pub mod linux_hook {
    use super::{
        is_wayland_session_env, linux_evdev_to_vk, sysfs_key_cap_has_keyboard, KeySource,
        RawHookMsg, HOOK_TX,
    };
    use std::cell::RefCell;
    use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void, CStr, CString};
    use std::fs::OpenOptions;
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::sync::{Once, OnceLock};
    use std::time::{Duration, Instant};

    const RTLD_LAZY: c_int = 0x00001;
    const RTLD_LOCAL: c_int = 0x00000;
    const X_RECORD_ALL_CLIENTS: c_ulong = 3;
    const X_RECORD_FROM_SERVER: c_int = 0;
    const MOD1_MASK: c_uint = 1 << 3; // Alt key in X11 modifier mask

    #[link(name = "dl")]
    extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    #[repr(C)]
    struct XRecordRange8 {
        first: u8,
        last: u8,
    }

    #[repr(C)]
    struct XRecordRange16 {
        first: u16,
        last: u16,
    }

    #[repr(C)]
    struct XRecordExtRange {
        ext_major: XRecordRange8,
        ext_minor: XRecordRange16,
    }

    #[repr(C)]
    struct XRecordRange {
        core_requests: XRecordRange8,
        core_replies: XRecordRange8,
        ext_requests: XRecordExtRange,
        ext_replies: XRecordExtRange,
        delivered_events: XRecordRange8,
        device_events: XRecordRange8,
        errors: XRecordRange8,
        client_started: c_int,
        client_died: c_int,
    }

    #[repr(C)]
    struct XRecordInterceptData {
        id_base: c_ulong,
        server_time: c_ulong,
        client_seq: c_ulong,
        category: c_int,
        client_swapped: c_int,
        data: *const u8,
        data_len: c_ulong,
    }

    type XOpenDisplayFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
    type XCloseDisplayFn = unsafe extern "C" fn(*mut c_void) -> c_int;
    type XDefaultScreenFn = unsafe extern "C" fn(*mut c_void) -> c_int;
    type XDefaultRootWindowFn = unsafe extern "C" fn(*mut c_void) -> c_ulong;
    type XDisplayWidthFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
    type XDisplayHeightFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
    type XSyncFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
    type XFreeFn = unsafe extern "C" fn(*mut c_void) -> c_int;
    type XQueryPointerFn = unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        *mut c_ulong,
        *mut c_ulong,
        *mut c_int,
        *mut c_int,
        *mut c_int,
        *mut c_int,
        *mut c_uint,
    ) -> c_int;

    type XRecordQueryVersionFn =
        unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_int;
    type XRecordAllocRangeFn = unsafe extern "C" fn() -> *mut XRecordRange;
    type XRecordCreateContextFn = unsafe extern "C" fn(
        *mut c_void,
        c_int,
        *mut c_ulong,
        c_int,
        *mut *mut XRecordRange,
        c_int,
    ) -> c_ulong;
    type XRecordInterceptProc =
        unsafe extern "C" fn(*mut c_void, *mut XRecordInterceptData);
    type XRecordEnableContextFn = unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        XRecordInterceptProc,
        *mut c_void,
    ) -> c_int;
    type XRecordFreeContextFn = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int;
    type XRecordFreeDataFn = unsafe extern "C" fn(*mut XRecordInterceptData);

    type XInternAtomFn = unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_ulong;
    type XGetWindowPropertyFn = unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        c_ulong,
        c_long,
        c_long,
        c_int,
        c_ulong,
        *mut c_ulong,
        *mut c_int,
        *mut c_ulong,
        *mut c_ulong,
        *mut *mut u8,
    ) -> c_int;

    struct X11Api {
        open_display: XOpenDisplayFn,
        close_display: XCloseDisplayFn,
        default_screen: XDefaultScreenFn,
        default_root_window: XDefaultRootWindowFn,
        display_width: XDisplayWidthFn,
        display_height: XDisplayHeightFn,
        sync: XSyncFn,
        xfree: XFreeFn,
        query_pointer: XQueryPointerFn,
        intern_atom: Option<XInternAtomFn>,
        get_window_property: Option<XGetWindowPropertyFn>,
    }

    struct XRecordApi {
        query_version: XRecordQueryVersionFn,
        alloc_range: XRecordAllocRangeFn,
        create_context: XRecordCreateContextFn,
        enable_context: XRecordEnableContextFn,
        free_context: XRecordFreeContextFn,
        free_data: XRecordFreeDataFn,
    }

    static X11_API: OnceLock<Option<X11Api>> = OnceLock::new();
    static XRECORD_API: OnceLock<Option<XRecordApi>> = OnceLock::new();
    static XRECORD_FREE_DATA: OnceLock<XRecordFreeDataFn> = OnceLock::new();

    static SCREEN_W: AtomicI32 = AtomicI32::new(0);
    static SCREEN_H: AtomicI32 = AtomicI32::new(0);
    static LAST_CURSOR_X: AtomicI32 = AtomicI32::new(0);
    static LAST_CURSOR_Y: AtomicI32 = AtomicI32::new(0);
    static HAS_CURSOR: AtomicBool = AtomicBool::new(false);
    static X11_ALT_HELD: AtomicBool = AtomicBool::new(false);

    unsafe fn load_sym<T>(lib: *mut c_void, name: &'static [u8]) -> Option<T> {
        let ptr = dlsym(lib, name.as_ptr() as *const c_char);
        if ptr.is_null() {
            None
        } else {
            Some(std::mem::transmute_copy(&ptr))
        }
    }

    fn x11_api() -> Option<&'static X11Api> {
        X11_API
            .get_or_init(|| unsafe {
                let lib = dlopen(b"libX11.so.6\0".as_ptr() as *const c_char, RTLD_LAZY | RTLD_LOCAL);
                if lib.is_null() {
                    return None;
                }
                Some(X11Api {
                    open_display: load_sym(lib, b"XOpenDisplay\0")?,
                    close_display: load_sym(lib, b"XCloseDisplay\0")?,
                    default_screen: load_sym(lib, b"XDefaultScreen\0")?,
                    default_root_window: load_sym(lib, b"XDefaultRootWindow\0")?,
                    display_width: load_sym(lib, b"XDisplayWidth\0")?,
                    display_height: load_sym(lib, b"XDisplayHeight\0")?,
                    sync: load_sym(lib, b"XSync\0")?,
                    xfree: load_sym(lib, b"XFree\0")?,
                    query_pointer: load_sym(lib, b"XQueryPointer\0")?,
                    intern_atom: load_sym(lib, b"XInternAtom\0"),
                    get_window_property: load_sym(lib, b"XGetWindowProperty\0"),
                })
            })
            .as_ref()
    }

    fn xrecord_api() -> Option<&'static XRecordApi> {
        XRECORD_API
            .get_or_init(|| unsafe {
                let lib = dlopen(b"libXtst.so.6\0".as_ptr() as *const c_char, RTLD_LAZY | RTLD_LOCAL);
                if lib.is_null() {
                    return None;
                }
                Some(XRecordApi {
                    query_version: load_sym(lib, b"XRecordQueryVersion\0")?,
                    alloc_range: load_sym(lib, b"XRecordAllocRange\0")?,
                    create_context: load_sym(lib, b"XRecordCreateContext\0")?,
                    enable_context: load_sym(lib, b"XRecordEnableContext\0")?,
                    free_context: load_sym(lib, b"XRecordFreeContext\0")?,
                    free_data: load_sym(lib, b"XRecordFreeData\0")?,
                })
            })
            .as_ref()
    }

    fn update_screen_size_from_display(api: &X11Api, dpy: *mut c_void) -> (i32, i32) {
        unsafe {
            let scr = (api.default_screen)(dpy);
            let w = (api.display_width)(dpy, scr);
            let h = (api.display_height)(dpy, scr);
            if w > 0 && h > 0 {
                SCREEN_W.store(w, Ordering::Relaxed);
                SCREEN_H.store(h, Ordering::Relaxed);
                (w, h)
            } else {
                (1920, 1080)
            }
        }
    }

    pub fn primary_screen_size() -> (i32, i32) {
        let cw = SCREEN_W.load(Ordering::Relaxed);
        let ch = SCREEN_H.load(Ordering::Relaxed);
        if cw > 0 && ch > 0 {
            return (cw, ch);
        }
        if let Some(api) = x11_api() {
            unsafe {
                let dpy = (api.open_display)(std::ptr::null());
                if !dpy.is_null() {
                    let size = update_screen_size_from_display(api, dpy);
                    (api.close_display)(dpy);
                    return size;
                }
            }
        }
        (1920, 1080)
    }

    struct X11QueryConn {
        dpy: *mut c_void,
        root: c_ulong,
        close_fn: XCloseDisplayFn,
    }

    impl Drop for X11QueryConn {
        fn drop(&mut self) {
            if !self.dpy.is_null() {
                unsafe {
                    (self.close_fn)(self.dpy);
                }
            }
        }
    }

    thread_local! {
        static QUERY_CONN: RefCell<Option<Option<X11QueryConn>>> = const { RefCell::new(None) };
    }

    /// Queries X11 root pointer coordinates and live left-mouse-button state (`Button1Mask`).
    /// Returns `None` on pure Wayland sessions where X11 display connection is unavailable.
    pub fn query_pointer_state() -> Option<(i32, i32, bool)> {
        const BUTTON1_MASK: c_uint = 1 << 8;
        if let Some(api) = x11_api() {
            return QUERY_CONN.with(|cell| {
                let mut borrow = cell.borrow_mut();
                if borrow.is_none() {
                    let conn = unsafe {
                        let dpy = (api.open_display)(std::ptr::null());
                        if dpy.is_null() {
                            None
                        } else {
                            let root = (api.default_root_window)(dpy);
                            update_screen_size_from_display(api, dpy);
                            Some(X11QueryConn {
                                dpy,
                                root,
                                close_fn: api.close_display,
                            })
                        }
                    };
                    *borrow = Some(conn);
                }
                if let Some(Some(conn)) = borrow.as_ref() {
                    let mut root_ret: c_ulong = 0;
                    let mut child_ret: c_ulong = 0;
                    let mut root_x: c_int = 0;
                    let mut root_y: c_int = 0;
                    let mut win_x: c_int = 0;
                    let mut win_y: c_int = 0;
                    let mut mask: c_uint = 0;
                    let ok = unsafe {
                        (api.query_pointer)(
                            conn.dpy,
                            conn.root,
                            &mut root_ret,
                            &mut child_ret,
                            &mut root_x,
                            &mut root_y,
                            &mut win_x,
                            &mut win_y,
                            &mut mask,
                        )
                    };
                    if ok != 0 {
                        X11_ALT_HELD.store((mask & MOD1_MASK) != 0, Ordering::Relaxed);
                        LAST_CURSOR_X.store(root_x, Ordering::Relaxed);
                        LAST_CURSOR_Y.store(root_y, Ordering::Relaxed);
                        HAS_CURSOR.store(true, Ordering::Relaxed);
                        return Some((root_x, root_y, (mask & BUTTON1_MASK) != 0));
                    }
                }
                None
            });
        }
        None
    }

    /// Active X11 window metadata queried read-only via the already-`dlopen`ed `libX11.so.6`.
    #[derive(Clone, Debug)]
    pub struct LinuxActiveWindowInfo {
        pub wm_class: String,
        pub wm_name: String,
        pub pid: Option<u32>,
        pub is_fullscreen: bool,
    }

    /// Queries `_NET_ACTIVE_WINDOW`'s `WM_CLASS`, `_NET_WM_NAME`/`WM_NAME`, `_NET_WM_PID`,
    /// and `_NET_WM_STATE_FULLSCREEN` on Linux X11 / XWayland with zero extra link dependencies.
    pub fn query_active_window_info() -> Option<LinuxActiveWindowInfo> {
        const XA_ATOM: c_ulong = 4;
        const XA_CARDINAL: c_ulong = 6;
        const XA_STRING: c_ulong = 31;
        const XA_WINDOW: c_ulong = 33;

        let api = x11_api()?;
        let intern_atom = api.intern_atom?;
        let get_prop = api.get_window_property?;

        QUERY_CONN.with(|cell| {
            let mut borrow = cell.borrow_mut();
            if borrow.is_none() {
                let conn = unsafe {
                    let dpy = (api.open_display)(std::ptr::null());
                    if dpy.is_null() {
                        None
                    } else {
                        let root = (api.default_root_window)(dpy);
                        update_screen_size_from_display(api, dpy);
                        Some(X11QueryConn {
                            dpy,
                            root,
                            close_fn: api.close_display,
                        })
                    }
                };
                *borrow = Some(conn);
            }
            let conn = borrow.as_ref()?.as_ref()?;
            unsafe {
                let atom_active =
                    intern_atom(conn.dpy, b"_NET_ACTIVE_WINDOW\0".as_ptr() as *const c_char, 1);
                let atom_wm_class =
                    intern_atom(conn.dpy, b"WM_CLASS\0".as_ptr() as *const c_char, 1);
                let atom_wm_state =
                    intern_atom(conn.dpy, b"_NET_WM_STATE\0".as_ptr() as *const c_char, 1);
                let atom_fullscreen = intern_atom(
                    conn.dpy,
                    b"_NET_WM_STATE_FULLSCREEN\0".as_ptr() as *const c_char,
                    1,
                );
                let atom_wm_pid =
                    intern_atom(conn.dpy, b"_NET_WM_PID\0".as_ptr() as *const c_char, 1);
                let atom_net_wm_name =
                    intern_atom(conn.dpy, b"_NET_WM_NAME\0".as_ptr() as *const c_char, 1);
                let atom_wm_name =
                    intern_atom(conn.dpy, b"WM_NAME\0".as_ptr() as *const c_char, 1);
                let atom_utf8 =
                    intern_atom(conn.dpy, b"UTF8_STRING\0".as_ptr() as *const c_char, 1);
                if atom_active == 0 || atom_wm_class == 0 {
                    return None;
                }

                let mut actual_type: c_ulong = 0;
                let mut actual_format: c_int = 0;
                let mut nitems: c_ulong = 0;
                let mut bytes_after: c_ulong = 0;
                let mut prop: *mut u8 = std::ptr::null_mut();
                let rc = get_prop(
                    conn.dpy,
                    conn.root,
                    atom_active,
                    0,
                    1,
                    0,
                    XA_WINDOW,
                    &mut actual_type,
                    &mut actual_format,
                    &mut nitems,
                    &mut bytes_after,
                    &mut prop,
                );
                if rc != 0 || prop.is_null() || actual_format != 32 || nitems == 0 {
                    if !prop.is_null() {
                        (api.xfree)(prop as *mut c_void);
                    }
                    return None;
                }
                let active_win = *(prop as *const c_ulong);
                (api.xfree)(prop as *mut c_void);
                if active_win == 0 {
                    return None;
                }

                let mut prop_cls: *mut u8 = std::ptr::null_mut();
                let mut cls_nitems: c_ulong = 0;
                let mut cls_fmt: c_int = 0;
                let rc_cls = get_prop(
                    conn.dpy,
                    active_win,
                    atom_wm_class,
                    0,
                    64,
                    0,
                    XA_STRING,
                    &mut actual_type,
                    &mut cls_fmt,
                    &mut cls_nitems,
                    &mut bytes_after,
                    &mut prop_cls,
                );
                let wm_class = if rc_cls == 0 && !prop_cls.is_null() && cls_fmt == 8 && cls_nitems > 0 {
                    let bytes = std::slice::from_raw_parts(prop_cls, cls_nitems as usize);
                    let text: String = bytes
                        .iter()
                        .map(|&b| if b == 0 { b' ' } else { b })
                        .map(char::from)
                        .collect();
                    (api.xfree)(prop_cls as *mut c_void);
                    text.trim().to_string()
                } else {
                    if !prop_cls.is_null() {
                        (api.xfree)(prop_cls as *mut c_void);
                    }
                    String::new()
                };

                let mut wm_name = String::new();
                for &(name_atom, req_type) in &[
                    (atom_net_wm_name, if atom_utf8 != 0 { atom_utf8 } else { XA_STRING }),
                    (atom_wm_name, XA_STRING),
                ] {
                    if name_atom == 0 {
                        continue;
                    }
                    let mut prop_name: *mut u8 = std::ptr::null_mut();
                    let mut name_nitems: c_ulong = 0;
                    let mut name_fmt: c_int = 0;
                    let rc_name = get_prop(
                        conn.dpy,
                        active_win,
                        name_atom,
                        0,
                        64,
                        0,
                        req_type,
                        &mut actual_type,
                        &mut name_fmt,
                        &mut name_nitems,
                        &mut bytes_after,
                        &mut prop_name,
                    );
                    if rc_name == 0 && !prop_name.is_null() && name_fmt == 8 && name_nitems > 0 {
                        let bytes = std::slice::from_raw_parts(prop_name, name_nitems as usize);
                        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
                        wm_name = String::from_utf8_lossy(&bytes[..end]).trim().to_string();
                        (api.xfree)(prop_name as *mut c_void);
                        if !wm_name.is_empty() {
                            break;
                        }
                    } else if !prop_name.is_null() {
                        (api.xfree)(prop_name as *mut c_void);
                    }
                }

                let mut pid: Option<u32> = None;
                if atom_wm_pid != 0 {
                    let mut prop_pid: *mut u8 = std::ptr::null_mut();
                    let mut pid_nitems: c_ulong = 0;
                    let mut pid_fmt: c_int = 0;
                    let rc_pid = get_prop(
                        conn.dpy,
                        active_win,
                        atom_wm_pid,
                        0,
                        1,
                        0,
                        XA_CARDINAL,
                        &mut actual_type,
                        &mut pid_fmt,
                        &mut pid_nitems,
                        &mut bytes_after,
                        &mut prop_pid,
                    );
                    if rc_pid == 0 && !prop_pid.is_null() && pid_fmt == 32 && pid_nitems > 0 {
                        let raw_pid = *(prop_pid as *const c_ulong) as u32;
                        if raw_pid > 0 {
                            pid = Some(raw_pid);
                        }
                    }
                    if !prop_pid.is_null() {
                        (api.xfree)(prop_pid as *mut c_void);
                    }
                }

                let mut is_fullscreen = false;
                if atom_wm_state != 0 && atom_fullscreen != 0 {
                    let mut prop_st: *mut u8 = std::ptr::null_mut();
                    let mut st_nitems: c_ulong = 0;
                    let mut st_fmt: c_int = 0;
                    let rc_st = get_prop(
                        conn.dpy,
                        active_win,
                        atom_wm_state,
                        0,
                        16,
                        0,
                        XA_ATOM,
                        &mut actual_type,
                        &mut st_fmt,
                        &mut st_nitems,
                        &mut bytes_after,
                        &mut prop_st,
                    );
                    if rc_st == 0 && !prop_st.is_null() && st_fmt == 32 && st_nitems > 0 {
                        let atoms =
                            std::slice::from_raw_parts(prop_st as *const c_ulong, st_nitems as usize);
                        is_fullscreen = atoms.iter().any(|&a| a == atom_fullscreen);
                    }
                    if !prop_st.is_null() {
                        (api.xfree)(prop_st as *mut c_void);
                    }
                }

                if wm_class.is_empty() && wm_name.is_empty() && pid.is_none() {
                    return None;
                }

                Some(LinuxActiveWindowInfo {
                    wm_class,
                    wm_name,
                    pid,
                    is_fullscreen,
                })
            }
        })
    }

    /// Queries the X11 `_NET_ACTIVE_WINDOW`'s `WM_CLASS` and whether `_NET_WM_STATE_FULLSCREEN`
    /// is active, so Linux X11 sessions can yield below fullscreen Remote Desktop clients (#40)
    /// using the already-`dlopen`ed `libX11.so.6` without adding any link dependencies.
    pub fn query_active_window_fullscreen_wm_class() -> Option<(String, bool)> {
        let info = query_active_window_info()?;
        if info.wm_class.is_empty() {
            return None;
        }
        Some((info.wm_class, info.is_fullscreen))
    }

    pub fn cursor_pos() -> Option<(i32, i32)> {
        if let Some((x, y, _)) = query_pointer_state() {
            return Some((x, y));
        }
        if HAS_CURSOR.load(Ordering::Relaxed) {
            Some((
                LAST_CURSOR_X.load(Ordering::Relaxed),
                LAST_CURSOR_Y.load(Ordering::Relaxed),
            ))
        } else {
            None
        }
    }

    pub fn is_alt_pressed() -> bool {
        X11_ALT_HELD.load(Ordering::Relaxed)
    }

    unsafe extern "C" fn record_callback(
        _closure: *mut c_void,
        intercept: *mut XRecordInterceptData,
    ) {
        if intercept.is_null() {
            return;
        }
        let data_ref = &*intercept;
        if data_ref.category == X_RECORD_FROM_SERVER
            && !data_ref.data.is_null()
            && data_ref.data_len >= 8
        {
            let byte_len = (data_ref.data_len as usize).saturating_mul(4);
            let full = std::slice::from_raw_parts(data_ref.data, byte_len);
            let swapped = data_ref.client_swapped != 0;

            if let Some(tx) = HOOK_TX.get() {
                let mut off = 0usize;
                while off + 32 <= full.len() {
                    let raw = &full[off..off + 32];
                    off += 32;
                    let ev_type = raw[0] & 0x7F;
                    let detail = raw[1];
                    match ev_type {
                        2 => {
                            // X11 KeyPress (Xorg evdev keycodes are offset by +8)
                            if detail >= 8 {
                                if let Some(vk) = linux_evdev_to_vk((detail - 8) as u16) {
                                    let _ = tx.try_send(RawHookMsg::KeyDown {
                                        vk,
                                        scan: detail as u32,
                                        source: KeySource::Primary,
                                    });
                                }
                            }
                        }
                        3 => {
                            // X11 KeyRelease
                            if detail >= 8 {
                                if let Some(vk) = linux_evdev_to_vk((detail - 8) as u16) {
                                    let _ = tx.try_send(RawHookMsg::KeyUp {
                                        vk,
                                        scan: detail as u32,
                                        source: KeySource::Primary,
                                    });
                                }
                            }
                        }
                        4 => {
                            // X11 ButtonPress
                            match detail {
                                1 => {
                                    let _ = tx.try_send(RawHookMsg::MouseDown("left"));
                                }
                                2 => {
                                    let _ = tx.try_send(RawHookMsg::MouseDown("middle"));
                                }
                                3 => {
                                    let _ = tx.try_send(RawHookMsg::MouseDown("right"));
                                }
                                4 => {
                                    let _ = tx.try_send(RawHookMsg::MouseWheel(120));
                                }
                                5 => {
                                    let _ = tx.try_send(RawHookMsg::MouseWheel(-120));
                                }
                                _ => {}
                            }
                        }
                        5 => {
                            // X11 ButtonRelease
                            match detail {
                                1 => {
                                    let _ = tx.try_send(RawHookMsg::MouseUp("left"));
                                }
                                2 => {
                                    let _ = tx.try_send(RawHookMsg::MouseUp("middle"));
                                }
                                3 => {
                                    let _ = tx.try_send(RawHookMsg::MouseUp("right"));
                                }
                                _ => {}
                            }
                        }
                        6 => {
                            // X11 MotionNotify
                            let mut rx = i16::from_ne_bytes([raw[20], raw[21]]);
                            let mut ry = i16::from_ne_bytes([raw[22], raw[23]]);
                            let mut state = u16::from_ne_bytes([raw[28], raw[29]]);
                            if swapped {
                                rx = rx.swap_bytes();
                                ry = ry.swap_bytes();
                                state = state.swap_bytes();
                            }
                            let x = rx as i32;
                            let y = ry as i32;
                            LAST_CURSOR_X.store(x, Ordering::Relaxed);
                            LAST_CURSOR_Y.store(y, Ordering::Relaxed);
                            HAS_CURSOR.store(true, Ordering::Relaxed);
                            X11_ALT_HELD
                                .store((state & (MOD1_MASK as u16)) != 0, Ordering::Relaxed);
                            let _ = tx.try_send(RawHookMsg::MouseMove { x, y });
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Some(free_fn) = XRECORD_FREE_DATA.get() {
            free_fn(intercept);
        }
    }

    fn try_run_xrecord_loop() -> bool {
        let (Some(x11), Some(xrec)) = (x11_api(), xrecord_api()) else {
            return false;
        };
        let _ = XRECORD_FREE_DATA.set(xrec.free_data);

        unsafe {
            let ctrl_dpy = (x11.open_display)(std::ptr::null());
            if ctrl_dpy.is_null() {
                return false;
            }
            let data_dpy = (x11.open_display)(std::ptr::null());
            if data_dpy.is_null() {
                (x11.close_display)(ctrl_dpy);
                return false;
            }

            let mut major: c_int = 0;
            let mut minor: c_int = 0;
            if (xrec.query_version)(ctrl_dpy, &mut major, &mut minor) == 0 {
                (x11.close_display)(data_dpy);
                (x11.close_display)(ctrl_dpy);
                return false;
            }

            update_screen_size_from_display(x11, ctrl_dpy);

            let range = (xrec.alloc_range)();
            if range.is_null() {
                (x11.close_display)(data_dpy);
                (x11.close_display)(ctrl_dpy);
                return false;
            }
            // Capture KeyPress(2), KeyRelease(3), ButtonPress(4), ButtonRelease(5), MotionNotify(6)
            (*range).device_events.first = 2;
            (*range).device_events.last = 6;

            let mut clients: c_ulong = X_RECORD_ALL_CLIENTS;
            let mut range_ptr = range;
            let ctx = (xrec.create_context)(ctrl_dpy, 0, &mut clients, 1, &mut range_ptr, 1);
            (x11.xfree)(range as *mut c_void);

            if ctx == 0 {
                (x11.close_display)(data_dpy);
                (x11.close_display)(ctrl_dpy);
                return false;
            }

            // Flush context creation on control connection before enabling on data connection
            (x11.sync)(ctrl_dpy, 0);

            // Blocks until context is disabled or display disconnects
            let ok = (xrec.enable_context)(data_dpy, ctx, record_callback, std::ptr::null_mut());

            (xrec.free_context)(ctrl_dpy, ctx);
            (x11.close_display)(data_dpy);
            (x11.close_display)(ctrl_dpy);
            ok != 0
        }
    }

    static LINUX_SESSION_LOCKED: AtomicBool = AtomicBool::new(false);
    static LINUX_LOCK_WATCHER_INIT: Once = Once::new();

    /// Zero-dependency D-Bus screen-lock watcher for the Linux `evdev` path (Issue #147).
    /// Monitors `org.freedesktop.ScreenSaver` (KDE KScreenLocker / XFCE / Cinnamon / MATE),
    /// `org.gnome.ScreenSaver` (GNOME Shell), and `systemd-logind` (`Lock`/`Unlock`/`LockedHint`
    /// for Hyprland/Sway/swaylock/hyprlock) so kernel-level `evdev` immediately drops all input
    /// while the session is locked.
    fn ensure_linux_lock_watcher_started() {
        LINUX_LOCK_WATCHER_INIT.call_once(|| {
            std::thread::spawn(|| unsafe {
                const G_BUS_TYPE_SYSTEM: c_int = 1;
                const G_BUS_TYPE_SESSION: c_int = 2;
                const G_DBUS_CALL_FLAGS_NONE: u32 = 0;
                const G_DBUS_SIGNAL_FLAGS_NONE: u32 = 0;

                type SignalCb = unsafe extern "C" fn(
                    *mut c_void,
                    *const c_char,
                    *const c_char,
                    *const c_char,
                    *const c_char,
                    *mut c_void,
                    *mut c_void,
                );
                type CtxNewFn = unsafe extern "C" fn() -> *mut c_void;
                type CtxPushFn = unsafe extern "C" fn(*mut c_void);
                type LoopNewFn = unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_void;
                type LoopRunFn = unsafe extern "C" fn(*mut c_void);
                type BusGetFn = unsafe extern "C" fn(c_int, *mut c_void, *mut *mut c_void) -> *mut c_void;
                type CallSyncFn = unsafe extern "C" fn(
                    *mut c_void,
                    *const c_char,
                    *const c_char,
                    *const c_char,
                    *const c_char,
                    *mut c_void,
                    *const c_void,
                    u32,
                    c_int,
                    *mut c_void,
                    *mut *mut c_void,
                ) -> *mut c_void;
                type SubFn = unsafe extern "C" fn(
                    *mut c_void,
                    *const c_char,
                    *const c_char,
                    *const c_char,
                    *const c_char,
                    *const c_char,
                    u32,
                    SignalCb,
                    *mut c_void,
                    *const c_void,
                ) -> u32;
                type VarNewStrFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
                type VarNewU32Fn = unsafe extern "C" fn(u32) -> *mut c_void;
                type VarNewTupleFn = unsafe extern "C" fn(*const *mut c_void, usize) -> *mut c_void;
                type VarNChildrenFn = unsafe extern "C" fn(*mut c_void) -> usize;
                type VarGetChildFn = unsafe extern "C" fn(*mut c_void, usize) -> *mut c_void;
                type VarGetBoolFn = unsafe extern "C" fn(*mut c_void) -> c_int;
                type VarGetStrFn = unsafe extern "C" fn(*mut c_void, *mut usize) -> *const c_char;
                type VarGetVarFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
                type VarIsTypeFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int;
                type UnrefFn = unsafe extern "C" fn(*mut c_void);

                struct LockGioApi {
                    ctx_new: CtxNewFn,
                    ctx_push: CtxPushFn,
                    loop_new: LoopNewFn,
                    loop_run: LoopRunFn,
                    bus_get: BusGetFn,
                    call_sync: CallSyncFn,
                    subscribe: SubFn,
                    var_new_str: VarNewStrFn,
                    var_new_u32: VarNewU32Fn,
                    var_new_tuple: VarNewTupleFn,
                    var_n_children: VarNChildrenFn,
                    var_get_child: VarGetChildFn,
                    var_get_bool: VarGetBoolFn,
                    var_get_str: VarGetStrFn,
                    var_get_var: VarGetVarFn,
                    var_is_type: VarIsTypeFn,
                    var_unref: UnrefFn,
                    err_free: UnrefFn,
                    logind_session_path: Option<CString>,
                }

                unsafe fn load_sym<T>(libs: &[*mut c_void], name: &'static [u8]) -> Option<T> {
                    for &lib in libs {
                        if lib.is_null() {
                            continue;
                        }
                        let ptr = dlsym(lib, name.as_ptr() as *const c_char);
                        if !ptr.is_null() {
                            return Some(std::mem::transmute_copy(&ptr));
                        }
                    }
                    None
                }

                unsafe fn query_screensaver_active(
                    api: &LockGioApi,
                    conn: *mut c_void,
                    dest: &'static [u8],
                    path: &'static [u8],
                    iface: &'static [u8],
                ) -> Option<bool> {
                    let mut err: *mut c_void = std::ptr::null_mut();
                    let reply = (api.call_sync)(
                        conn,
                        dest.as_ptr() as *const c_char,
                        path.as_ptr() as *const c_char,
                        iface.as_ptr() as *const c_char,
                        b"GetActive\0".as_ptr() as *const c_char,
                        std::ptr::null_mut(),
                        std::ptr::null(),
                        G_DBUS_CALL_FLAGS_NONE,
                        250,
                        std::ptr::null_mut(),
                        &mut err,
                    );
                    if !err.is_null() {
                        (api.err_free)(err);
                    }
                    if reply.is_null() {
                        return None;
                    }
                    let out = if (api.var_n_children)(reply) >= 1 {
                        let c0 = (api.var_get_child)(reply, 0);
                        let res = if !c0.is_null()
                            && (api.var_is_type)(c0, b"b\0".as_ptr() as *const c_char) != 0
                        {
                            Some((api.var_get_bool)(c0) != 0)
                        } else {
                            None
                        };
                        if !c0.is_null() {
                            (api.var_unref)(c0);
                        }
                        res
                    } else {
                        None
                    };
                    (api.var_unref)(reply);
                    out
                }

                unsafe fn query_logind_locked_hint(
                    api: &LockGioApi,
                    sys_conn: *mut c_void,
                    session_path: &CStr,
                ) -> Option<bool> {
                    let iface = (api.var_new_str)(
                        b"org.freedesktop.login1.Session\0".as_ptr() as *const c_char,
                    );
                    let prop = (api.var_new_str)(b"LockedHint\0".as_ptr() as *const c_char);
                    let items = [iface, prop];
                    let params = (api.var_new_tuple)(items.as_ptr(), 2);
                    let mut err: *mut c_void = std::ptr::null_mut();
                    let reply = (api.call_sync)(
                        sys_conn,
                        b"org.freedesktop.login1\0".as_ptr() as *const c_char,
                        session_path.as_ptr(),
                        b"org.freedesktop.DBus.Properties\0".as_ptr() as *const c_char,
                        b"Get\0".as_ptr() as *const c_char,
                        params,
                        std::ptr::null(),
                        G_DBUS_CALL_FLAGS_NONE,
                        250,
                        std::ptr::null_mut(),
                        &mut err,
                    );
                    if !err.is_null() {
                        (api.err_free)(err);
                    }
                    if reply.is_null() {
                        return None;
                    }
                    let out = if (api.var_n_children)(reply) >= 1 {
                        let v_wrap = (api.var_get_child)(reply, 0);
                        let res = if !v_wrap.is_null()
                            && (api.var_is_type)(v_wrap, b"v\0".as_ptr() as *const c_char) != 0
                        {
                            let inner = (api.var_get_var)(v_wrap);
                            let b = if !inner.is_null()
                                && (api.var_is_type)(inner, b"b\0".as_ptr() as *const c_char) != 0
                            {
                                Some((api.var_get_bool)(inner) != 0)
                            } else {
                                None
                            };
                            if !inner.is_null() {
                                (api.var_unref)(inner);
                            }
                            b
                        } else {
                            None
                        };
                        if !v_wrap.is_null() {
                            (api.var_unref)(v_wrap);
                        }
                        res
                    } else {
                        None
                    };
                    (api.var_unref)(reply);
                    out
                }

                unsafe extern "C" fn on_screensaver_active_changed(
                    _conn: *mut c_void,
                    _sender: *const c_char,
                    _path: *const c_char,
                    _iface: *const c_char,
                    _signal: *const c_char,
                    parameters: *mut c_void,
                    user_data: *mut c_void,
                ) {
                    if parameters.is_null() || user_data.is_null() {
                        return;
                    }
                    let api = &*(user_data as *const LockGioApi);
                    if (api.var_n_children)(parameters) < 1 {
                        return;
                    }
                    let c0 = (api.var_get_child)(parameters, 0);
                    if !c0.is_null() {
                        if (api.var_is_type)(c0, b"b\0".as_ptr() as *const c_char) != 0 {
                            let active = (api.var_get_bool)(c0) != 0;
                            LINUX_SESSION_LOCKED.store(active, Ordering::Relaxed);
                        }
                        (api.var_unref)(c0);
                    }
                }

                unsafe extern "C" fn on_logind_lock(
                    _conn: *mut c_void,
                    _sender: *const c_char,
                    _path: *const c_char,
                    _iface: *const c_char,
                    _signal: *const c_char,
                    _parameters: *mut c_void,
                    _user_data: *mut c_void,
                ) {
                    LINUX_SESSION_LOCKED.store(true, Ordering::Relaxed);
                }

                unsafe extern "C" fn on_logind_unlock(
                    _conn: *mut c_void,
                    _sender: *const c_char,
                    _path: *const c_char,
                    _iface: *const c_char,
                    _signal: *const c_char,
                    _parameters: *mut c_void,
                    _user_data: *mut c_void,
                ) {
                    LINUX_SESSION_LOCKED.store(false, Ordering::Relaxed);
                }

                unsafe extern "C" fn on_logind_props_changed(
                    conn: *mut c_void,
                    _sender: *const c_char,
                    _path: *const c_char,
                    _iface: *const c_char,
                    _signal: *const c_char,
                    _parameters: *mut c_void,
                    user_data: *mut c_void,
                ) {
                    if conn.is_null() || user_data.is_null() {
                        return;
                    }
                    let api = &*(user_data as *const LockGioApi);
                    if let Some(ref spath) = api.logind_session_path {
                        if let Some(locked) = query_logind_locked_hint(api, conn, spath) {
                            LINUX_SESSION_LOCKED.store(locked, Ordering::Relaxed);
                        }
                    }
                }

                let lib_gio =
                    dlopen(b"libgio-2.0.so.0\0".as_ptr() as *const c_char, RTLD_LAZY | RTLD_LOCAL);
                let lib_glib =
                    dlopen(b"libglib-2.0.so.0\0".as_ptr() as *const c_char, RTLD_LAZY | RTLD_LOCAL);
                let lib_gobj = dlopen(
                    b"libgobject-2.0.so.0\0".as_ptr() as *const c_char,
                    RTLD_LAZY | RTLD_LOCAL,
                );
                let libs = [lib_gio, lib_glib, lib_gobj];
                if lib_gio.is_null() {
                    return;
                }
                let Some(mut api) = (|| -> Option<LockGioApi> {
                    Some(LockGioApi {
                        ctx_new: load_sym(&libs, b"g_main_context_new\0")?,
                        ctx_push: load_sym(&libs, b"g_main_context_push_thread_default\0")?,
                        loop_new: load_sym(&libs, b"g_main_loop_new\0")?,
                        loop_run: load_sym(&libs, b"g_main_loop_run\0")?,
                        bus_get: load_sym(&libs, b"g_bus_get_sync\0")?,
                        call_sync: load_sym(&libs, b"g_dbus_connection_call_sync\0")?,
                        subscribe: load_sym(&libs, b"g_dbus_connection_signal_subscribe\0")?,
                        var_new_str: load_sym(&libs, b"g_variant_new_string\0")?,
                        var_new_u32: load_sym(&libs, b"g_variant_new_uint32\0")?,
                        var_new_tuple: load_sym(&libs, b"g_variant_new_tuple\0")?,
                        var_n_children: load_sym(&libs, b"g_variant_n_children\0")?,
                        var_get_child: load_sym(&libs, b"g_variant_get_child_value\0")?,
                        var_get_bool: load_sym(&libs, b"g_variant_get_boolean\0")?,
                        var_get_str: load_sym(&libs, b"g_variant_get_string\0")?,
                        var_get_var: load_sym(&libs, b"g_variant_get_variant\0")?,
                        var_is_type: load_sym(&libs, b"g_variant_is_of_type\0")?,
                        var_unref: load_sym(&libs, b"g_variant_unref\0")?,
                        err_free: load_sym(&libs, b"g_error_free\0")?,
                        logind_session_path: None,
                    })
                })() else {
                    return;
                };

                let ctx = (api.ctx_new)();
                if ctx.is_null() {
                    return;
                }
                (api.ctx_push)(ctx);

                let mut err: *mut c_void = std::ptr::null_mut();
                let session_bus = (api.bus_get)(G_BUS_TYPE_SESSION, std::ptr::null_mut(), &mut err);
                if !err.is_null() {
                    (api.err_free)(err);
                    err = std::ptr::null_mut();
                }
                let system_bus = (api.bus_get)(G_BUS_TYPE_SYSTEM, std::ptr::null_mut(), &mut err);
                if !err.is_null() {
                    (api.err_free)(err);
                    err = std::ptr::null_mut();
                }
                if session_bus.is_null() && system_bus.is_null() {
                    return;
                }

                // Resolve current systemd-logind session path for LockedHint + Lock/Unlock signals.
                if !system_bus.is_null() {
                    let pid_var = (api.var_new_u32)(std::process::id());
                    let params = (api.var_new_tuple)(&pid_var as *const *mut c_void, 1);
                    let reply = (api.call_sync)(
                        system_bus,
                        b"org.freedesktop.login1\0".as_ptr() as *const c_char,
                        b"/org/freedesktop/login1\0".as_ptr() as *const c_char,
                        b"org.freedesktop.login1.Manager\0".as_ptr() as *const c_char,
                        b"GetSessionByPID\0".as_ptr() as *const c_char,
                        params,
                        std::ptr::null(),
                        G_DBUS_CALL_FLAGS_NONE,
                        400,
                        std::ptr::null_mut(),
                        &mut err,
                    );
                    if !err.is_null() {
                        (api.err_free)(err);
                    }
                    let resolved_path = if !reply.is_null() {
                        let p = if (api.var_n_children)(reply) >= 1 {
                            let c0 = (api.var_get_child)(reply, 0);
                            let s = if !c0.is_null()
                                && ((api.var_is_type)(c0, b"o\0".as_ptr() as *const c_char) != 0
                                    || (api.var_is_type)(c0, b"s\0".as_ptr() as *const c_char) != 0)
                            {
                                let ptr = (api.var_get_str)(c0, std::ptr::null_mut());
                                if !ptr.is_null() {
                                    CString::new(CStr::from_ptr(ptr).to_bytes()).ok()
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            if !c0.is_null() {
                                (api.var_unref)(c0);
                            }
                            s
                        } else {
                            None
                        };
                        (api.var_unref)(reply);
                        p
                    } else {
                        None
                    };
                    api.logind_session_path = resolved_path
                        .or_else(|| CString::new("/org/freedesktop/login1/session/auto").ok());
                }

                // Query initial lock state across freedesktop ScreenSaver, GNOME ScreenSaver, and logind.
                let mut initially_locked = false;
                if !session_bus.is_null() {
                    if query_screensaver_active(
                        &api,
                        session_bus,
                        b"org.freedesktop.ScreenSaver\0",
                        b"/org/freedesktop/ScreenSaver\0",
                        b"org.freedesktop.ScreenSaver\0",
                    ) == Some(true)
                        || query_screensaver_active(
                            &api,
                            session_bus,
                            b"org.gnome.ScreenSaver\0",
                            b"/org/gnome/ScreenSaver\0",
                            b"org.gnome.ScreenSaver\0",
                        ) == Some(true)
                    {
                        initially_locked = true;
                    }
                }
                if !initially_locked && !system_bus.is_null() {
                    if let Some(ref spath) = api.logind_session_path {
                        if query_logind_locked_hint(&api, system_bus, spath) == Some(true) {
                            initially_locked = true;
                        }
                    }
                }
                LINUX_SESSION_LOCKED.store(initially_locked, Ordering::Relaxed);

                let api_box = Box::into_raw(Box::new(api));
                if !session_bus.is_null() {
                    ((*api_box).subscribe)(
                        session_bus,
                        std::ptr::null(),
                        b"org.freedesktop.ScreenSaver\0".as_ptr() as *const c_char,
                        b"ActiveChanged\0".as_ptr() as *const c_char,
                        std::ptr::null(),
                        std::ptr::null(),
                        G_DBUS_SIGNAL_FLAGS_NONE,
                        on_screensaver_active_changed,
                        api_box as *mut c_void,
                        std::ptr::null(),
                    );
                    ((*api_box).subscribe)(
                        session_bus,
                        std::ptr::null(),
                        b"org.gnome.ScreenSaver\0".as_ptr() as *const c_char,
                        b"ActiveChanged\0".as_ptr() as *const c_char,
                        std::ptr::null(),
                        std::ptr::null(),
                        G_DBUS_SIGNAL_FLAGS_NONE,
                        on_screensaver_active_changed,
                        api_box as *mut c_void,
                        std::ptr::null(),
                    );
                }
                if !system_bus.is_null() {
                    if let Some(ref spath) = (*api_box).logind_session_path {
                        ((*api_box).subscribe)(
                            system_bus,
                            b"org.freedesktop.login1\0".as_ptr() as *const c_char,
                            b"org.freedesktop.login1.Session\0".as_ptr() as *const c_char,
                            b"Lock\0".as_ptr() as *const c_char,
                            spath.as_ptr(),
                            std::ptr::null(),
                            G_DBUS_SIGNAL_FLAGS_NONE,
                            on_logind_lock,
                            api_box as *mut c_void,
                            std::ptr::null(),
                        );
                        ((*api_box).subscribe)(
                            system_bus,
                            b"org.freedesktop.login1\0".as_ptr() as *const c_char,
                            b"org.freedesktop.login1.Session\0".as_ptr() as *const c_char,
                            b"Unlock\0".as_ptr() as *const c_char,
                            spath.as_ptr(),
                            std::ptr::null(),
                            G_DBUS_SIGNAL_FLAGS_NONE,
                            on_logind_unlock,
                            api_box as *mut c_void,
                            std::ptr::null(),
                        );
                        ((*api_box).subscribe)(
                            system_bus,
                            b"org.freedesktop.login1\0".as_ptr() as *const c_char,
                            b"org.freedesktop.DBus.Properties\0".as_ptr() as *const c_char,
                            b"PropertiesChanged\0".as_ptr() as *const c_char,
                            spath.as_ptr(),
                            b"org.freedesktop.login1.Session\0".as_ptr() as *const c_char,
                            G_DBUS_SIGNAL_FLAGS_NONE,
                            on_logind_props_changed,
                            api_box as *mut c_void,
                            std::ptr::null(),
                        );
                    }
                }

                let main_loop = ((*api_box).loop_new)(ctx, 0);
                if !main_loop.is_null() {
                    ((*api_box).loop_run)(main_loop);
                }
            });
        });
    }

    /// Returns `true` when at least one real keyboard `/dev/input/event*` device is readable
    /// (read-only) by the current user, verified via sysfs `capabilities/key`.
    fn has_readable_evdev_keyboard() -> bool {
        const O_NONBLOCK: c_int = 0x800;
        let bits = usize::BITS as usize;
        for i in 0..64 {
            let cap_path = format!("/sys/class/input/event{}/device/capabilities/key", i);
            let Ok(caps) = std::fs::read_to_string(&cap_path) else {
                continue;
            };
            if !sysfs_key_cap_has_keyboard(&caps, bits) {
                continue;
            }
            let dev_path = format!("/dev/input/event{}", i);
            if OpenOptions::new()
                .read(true)
                .custom_flags(O_NONBLOCK)
                .open(&dev_path)
                .is_ok()
            {
                return true;
            }
        }
        false
    }

    /// Non-blocking `evdev` capture for Wayland sessions when the user has explicitly granted
    /// read access to `/dev/input/event*` (e.g. via the `input` group). Never requests root,
    /// drains and drops all kernel events while the screen is locked, and also translates
    /// relative mouse motion (`REL_X`/`REL_Y`) so mouse paw & eye gaze work across native
    /// Wayland windows.
    fn run_evdev_fallback_loop() {
        const O_NONBLOCK: c_int = 0x800; // Identical on Linux x86_64 and aarch64
        const EV_KEY: u16 = 1;
        const EV_REL: u16 = 2;
        const REL_X: u16 = 0;
        const REL_Y: u16 = 1;
        const REL_WHEEL: u16 = 8;
        const BTN_LEFT: u16 = 272;
        const BTN_RIGHT: u16 = 273;
        const BTN_MIDDLE: u16 = 274;
        const BTN_TOOL_PEN: u16 = 320;
        const BTN_TOUCH: u16 = 330;
        const BTN_STYLUS: u16 = 331;

        ensure_linux_lock_watcher_started();
        let (init_w, init_h) = primary_screen_size();
        if !HAS_CURSOR.load(Ordering::Relaxed) {
            LAST_CURSOR_X.store(init_w / 2, Ordering::Relaxed);
            LAST_CURSOR_Y.store(init_h / 2, Ordering::Relaxed);
        }

        let mut files: Vec<std::fs::File> = Vec::new();
        let mut last_scan = Instant::now() - Duration::from_secs(10);
        let mut last_move_emit = Instant::now() - Duration::from_secs(1);
        let mut buf = [0u8; 24 * 16];

        loop {
            if files.is_empty() || last_scan.elapsed() >= Duration::from_secs(10) {
                last_scan = Instant::now();
                let mut opened = Vec::new();
                for i in 0..64 {
                    let path = format!("/dev/input/event{}", i);
                    if let Ok(f) = OpenOptions::new()
                        .read(true)
                        .custom_flags(O_NONBLOCK)
                        .open(&path)
                    {
                        opened.push(f);
                    }
                }
                if !opened.is_empty() {
                    files = opened;
                }
            }

            if files.is_empty() {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }

            let session_locked = LINUX_SESSION_LOCKED.load(Ordering::Relaxed);
            let mut any_read = false;
            let mut rel_dx: i32 = 0;
            let mut rel_dy: i32 = 0;

            for f in &mut files {
                match f.read(&mut buf) {
                    Ok(n) if n >= 24 => {
                        any_read = true;
                        // Drain kernel ring buffer while locked so lock-screen password keystrokes
                        // are discarded immediately and never replay after unlock.
                        if session_locked {
                            continue;
                        }
                        let count = n / 24;
                        if let Some(tx) = HOOK_TX.get() {
                            for idx in 0..count {
                                let off = idx * 24;
                                // 64-bit Linux struct input_event: tv_sec(8), tv_usec(8), type(2), code(2), value(4)
                                let ev_type = u16::from_ne_bytes([buf[off + 16], buf[off + 17]]);
                                let code = u16::from_ne_bytes([buf[off + 18], buf[off + 19]]);
                                let val = i32::from_ne_bytes([
                                    buf[off + 20],
                                    buf[off + 21],
                                    buf[off + 22],
                                    buf[off + 23],
                                ]);
                                if ev_type == EV_KEY {
                                    match code {
                                        BTN_LEFT => {
                                            if val == 1 {
                                                let _ = tx.try_send(RawHookMsg::MouseDown("left"));
                                            } else if val == 0 {
                                                let _ = tx.try_send(RawHookMsg::MouseUp("left"));
                                            }
                                        }
                                        BTN_RIGHT => {
                                            if val == 1 {
                                                let _ = tx.try_send(RawHookMsg::MouseDown("right"));
                                            } else if val == 0 {
                                                let _ = tx.try_send(RawHookMsg::MouseUp("right"));
                                            }
                                        }
                                        BTN_TOOL_PEN | BTN_STYLUS => {
                                            if val == 1 {
                                                crate::input_hook::record_pen_input();
                                            }
                                        }
                                        BTN_TOUCH => {
                                            if val == 1 {
                                                crate::input_hook::record_pen_input();
                                                let _ = tx.try_send(RawHookMsg::MouseDown("left"));
                                            } else if val == 0 {
                                                let _ = tx.try_send(RawHookMsg::MouseUp("left"));
                                            }
                                        }
                                        BTN_MIDDLE => {
                                            if val == 1 {
                                                let _ =
                                                    tx.try_send(RawHookMsg::MouseDown("middle"));
                                            } else if val == 0 {
                                                let _ = tx.try_send(RawHookMsg::MouseUp("middle"));
                                            }
                                        }
                                        _ => {
                                            if let Some(vk) = linux_evdev_to_vk(code) {
                                                if val == 1 || val == 2 {
                                                    let _ = tx.try_send(RawHookMsg::KeyDown {
                                                        vk,
                                                        scan: code as u32,
                                                        source: KeySource::Primary,
                                                    });
                                                } else if val == 0 {
                                                    let _ = tx.try_send(RawHookMsg::KeyUp {
                                                        vk,
                                                        scan: code as u32,
                                                        source: KeySource::Primary,
                                                    });
                                                }
                                            }
                                        }
                                    }
                                } else if ev_type == EV_REL && val != 0 {
                                    match code {
                                        REL_WHEEL => {
                                            let delta = if val > 0 { 120 } else { -120 };
                                            let _ = tx.try_send(RawHookMsg::MouseWheel(delta));
                                        }
                                        REL_X => rel_dx = rel_dx.saturating_add(val),
                                        REL_Y => rel_dy = rel_dy.saturating_add(val),
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }

            if !session_locked && (rel_dx != 0 || rel_dy != 0) {
                let (sw, sh) = primary_screen_size();
                let next_x = (LAST_CURSOR_X.load(Ordering::Relaxed) + rel_dx).clamp(0, sw.max(1));
                let next_y = (LAST_CURSOR_Y.load(Ordering::Relaxed) + rel_dy).clamp(0, sh.max(1));
                LAST_CURSOR_X.store(next_x, Ordering::Relaxed);
                LAST_CURSOR_Y.store(next_y, Ordering::Relaxed);
                HAS_CURSOR.store(true, Ordering::Relaxed);
                if last_move_emit.elapsed() >= Duration::from_millis(16) {
                    last_move_emit = Instant::now();
                    if let Some(tx) = HOOK_TX.get() {
                        let _ = tx.try_send(RawHookMsg::MouseMove {
                            x: next_x,
                            y: next_y,
                        });
                    }
                }
            }

            if !any_read {
                std::thread::sleep(Duration::from_millis(if session_locked { 120 } else { 8 }));
            }
        }
    }

    pub fn run_linux_hook_loop() {
        // On Wayland sessions, XWayland's XRecord connects cleanly yet only receives events for
        // X11/XWayland clients (Issue #147). If the user has explicitly granted read access to a
        // real keyboard `/dev/input/event*` node (e.g. via the `input` group), prefer evdev
        // directly while keeping `DISPLAY` intact and honoring screen-lock privacy.
        let on_wayland = is_wayland_session_env(
            std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
            std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
        );
        if on_wayland && has_readable_evdev_keyboard() {
            run_evdev_fallback_loop();
            return;
        }

        // Primary: X11 XRecord (zero-root global keyboard + mouse + wheel + motion on Xorg/UKUI/XWayland)
        let mut retries = 0u8;
        while retries < 3 {
            if try_run_xrecord_loop() {
                // XRecord ran and exited cleanly (e.g. display reset); brief pause before re-attaching
                std::thread::sleep(Duration::from_secs(1));
                retries = 0;
            } else {
                retries = retries.saturating_add(1);
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        // Fallback: non-blocking evdev capture (for pure Wayland users with readable `/dev/input/event*`)
        run_evdev_fallback_loop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_evdev_maps_letters_digits_modifiers_and_numpad() {
        assert_eq!(linux_evdev_to_vk(1), Some(0x1B)); // Esc
        assert_eq!(linux_evdev_to_vk(2), Some(0x31)); // 1
        assert_eq!(linux_evdev_to_vk(11), Some(0x30)); // 0
        assert_eq!(linux_evdev_to_vk(16), Some(0x51)); // Q
        assert_eq!(linux_evdev_to_vk(30), Some(0x41)); // A
        assert_eq!(linux_evdev_to_vk(44), Some(0x5A)); // Z
        assert_eq!(linux_evdev_to_vk(28), Some(0x0D)); // Enter
        assert_eq!(linux_evdev_to_vk(57), Some(0x20)); // Space
        assert_eq!(linux_evdev_to_vk(96), Some(0x10D)); // Numpad Enter
        assert_eq!(linux_evdev_to_vk(29), Some(0xA2)); // LCtrl
        assert_eq!(linux_evdev_to_vk(56), Some(0xA4)); // LAlt
        assert_eq!(linux_evdev_to_vk(100), Some(0xA5)); // RAlt
        assert_eq!(linux_evdev_to_vk(125), Some(0x5B)); // Super/Meta
        assert_eq!(linux_evdev_to_vk(87), Some(0x7A)); // F11
        assert_eq!(linux_evdev_to_vk(88), Some(0x7B)); // F12
        assert_eq!(linux_evdev_to_vk(0), None);

        // Wayland session detection & sysfs capabilities/key keyboard classifier (Issue #147)
        assert!(is_wayland_session_env(Some("wayland-0"), None));
        assert!(is_wayland_session_env(None, Some("wayland")));
        assert!(is_wayland_session_env(Some(""), Some("Wayland")));
        assert!(!is_wayland_session_env(None, Some("x11")));
        assert!(!is_wayland_session_env(Some("   "), Some("x11")));
        assert!(!is_wayland_session_env(None, None));

        // Real 64-bit PC keyboard capabilities/key (lowest 64-bit word has bits 28, 30, 57 set)
        assert!(sysfs_key_cap_has_keyboard(
            "120273 3ff 0 0 0 0 0 10000 7ff9f207ac14057f febeffdffefffff fffffffffffffffe",
            64
        ));
        // Real 32-bit PC keyboard capabilities/key (bits 28 & 30 in word 0, bit 57 -> bit 25 in word 1)
        assert!(sysfs_key_cap_has_keyboard("02000000 50000000", 32));
        // Power button (KEY_POWER = 116 only), mouse (BTN_LEFT = 272), or gamepad must NOT match
        assert!(!sysfs_key_cap_has_keyboard("10000000000000 0", 64));
        assert!(!sysfs_key_cap_has_keyboard("70000 0 0 0 0", 64));
        assert!(!sysfs_key_cap_has_keyboard("", 64));
    }

    #[test]
    fn hid_usage_maps_letters_digits_modifiers_and_numpad() {
        assert_eq!(hid_usage_to_vk(0x04), Some(0x41)); // A
        assert_eq!(hid_usage_to_vk(0x1D), Some(0x5A)); // Z
        assert_eq!(hid_usage_to_vk(0x1E), Some(0x31)); // 1
        assert_eq!(hid_usage_to_vk(0x27), Some(0x30)); // 0
        assert_eq!(hid_usage_to_vk(0x28), Some(0x0D)); // Enter
        assert_eq!(hid_usage_to_vk(0x29), Some(0x1B)); // Esc
        assert_eq!(hid_usage_to_vk(0x2C), Some(0x20)); // Space
        assert_eq!(hid_usage_to_vk(0x58), Some(0x10D)); // Numpad Enter
        assert_eq!(hid_usage_to_vk(0xE0), Some(0xA2)); // LCtrl
        assert_eq!(hid_usage_to_vk(0xE3), Some(0x5B)); // LCommand
        assert_eq!(hid_usage_to_vk(0xE7), Some(0x5C)); // RCommand
        assert_eq!(hid_usage_to_vk(0x00), None);
        assert_eq!(hid_usage_to_vk(0x01), None);
    }

    #[test]
    fn dedup_suppresses_parallel_hid_and_cgtap_events_without_blocking_fast_repress() {
        let mut dedup = KeyDeduplicator::new();
        let t0 = Instant::now();

        // Key pressed: HID arrives first, CGEventTap arrives 2ms later -> only 1 non-repeat KeyDown
        assert_eq!(dedup.on_key_down(0x41, KeySource::Hid, t0), Some(false));
        assert_eq!(
            dedup.on_key_down(0x41, KeySource::Primary, t0 + Duration::from_millis(2)),
            None
        );

        // Held key repeat from the active source still reports repeat=true
        assert_eq!(
            dedup.on_key_down(0x41, KeySource::Hid, t0 + Duration::from_millis(350)),
            Some(true)
        );

        // Key released: HID Up emits once, trailing CGEventTap Up is suppressed
        assert!(dedup.on_key_up(0x41, KeySource::Hid));
        assert!(!dedup.on_key_up(0x41, KeySource::Primary));

        // Micro-tap race: HID Down+Up in 5ms, delayed CGEventTap Down arrives at +10ms -> suppressed
        let t1 = t0 + Duration::from_millis(500);
        assert_eq!(dedup.on_key_down(0x42, KeySource::Hid, t1), Some(false));
        assert!(dedup.on_key_up(0x42, KeySource::Hid));
        assert_eq!(
            dedup.on_key_down(0x42, KeySource::Primary, t1 + Duration::from_millis(10)),
            None
        );

        // Same-source rapid double-tap (even 20ms apart) is NEVER blocked
        let t2 = t1 + Duration::from_millis(200);
        assert_eq!(dedup.on_key_down(0x43, KeySource::Hid, t2), Some(false));
        assert!(dedup.on_key_up(0x43, KeySource::Hid));
        assert_eq!(
            dedup.on_key_down(0x43, KeySource::Hid, t2 + Duration::from_millis(20)),
            Some(false)
        );

        // 3-channel deduplication (#63): Primary + Hid + AppKit all fire for one physical keypress
        let t3 = t2 + Duration::from_millis(200);
        assert_eq!(dedup.on_key_down(0x44, KeySource::AppKit, t3), Some(false));
        assert_eq!(
            dedup.on_key_down(0x44, KeySource::Primary, t3 + Duration::from_millis(2)),
            None
        );
        assert_eq!(
            dedup.on_key_down(0x44, KeySource::Hid, t3 + Duration::from_millis(4)),
            None
        );
        assert!(dedup.on_key_up(0x44, KeySource::AppKit));
        assert!(!dedup.on_key_up(0x44, KeySource::Primary));
        assert!(!dedup.on_key_up(0x44, KeySource::Hid));
    }

    #[test]
    fn parses_macos_secure_input_pid_from_ioreg_output() {
        let sample = r#"
          | "IOConsoleUsers" = ({"kCGSSessionUserNameKey"="alice","kCGSSessionSecureInputPID"=4821,"kCGSSessionOnConsoleKey"=Yes})
        "#;
        assert_eq!(parse_macos_secure_input_pid(sample), Some(4821));
        assert_eq!(parse_macos_secure_input_pid("no secure input here"), None);
        assert_eq!(parse_macos_secure_input_pid("kCGSSessionSecureInputPID = 0"), None);
    }

    #[test]
    fn parses_macos_signing_identities_across_adhoc_self_signed_and_dev_id() {
        let universal_adhoc = "Executable=/Applications/KuroCat.app/Contents/MacOS/KuroCat\n\
            designated => cdhash H\"c5869ec4f5a71deee3cb204dc12605e18d490ce6\" or cdhash H\"263fe7dab4d157a259f8eded6c69135e7c1658ac\"";
        assert_eq!(
            parse_macos_signing_identity(universal_adhoc).as_deref(),
            Some("cdhash:263fe7dab4d157a259f8eded6c69135e7c1658ac|c5869ec4f5a71deee3cb204dc12605e18d490ce6")
        );

        let self_signed = "Executable=/Applications/KuroCat.app/Contents/MacOS/KuroCat\n\
            designated => identifier \"com.kurocat.pet\" and certificate leaf = H\"fca9bb6eaaea21c57d42d91e14540d7f576682a3\"";
        assert_eq!(
            parse_macos_signing_identity(self_signed).as_deref(),
            Some("cert:fca9bb6eaaea21c57d42d91e14540d7f576682a3")
        );

        let dev_id = "Executable=/Applications/KuroCat.app/Contents/MacOS/KuroCat\n\
            designated => identifier \"com.kurocat.pet\" and anchor apple generic and certificate leaf[subject.OU] = \"ABCDE12345\"";
        assert_eq!(
            parse_macos_signing_identity(dev_id).as_deref(),
            Some("dr:identifier \"com.kurocat.pet\" and anchor apple generic and certificate leaf[subject.OU] = \"ABCDE12345\"")
        );

        assert_eq!(parse_macos_signing_identity("code object is not signed at all"), None);
    }

    #[test]
    fn stale_macos_tcc_auto_reset_handles_adhoc_to_cert_and_preserves_working_grants() {
        let adhoc_old = "cdhash:1111111111111111";
        let adhoc_new = "cdhash:2222222222222222";
        let fixed_cert = "cert:fca9bb6eaaea21c57d42d91e14540d7f576682a3";

        // Unknown / unsigned -> NEVER reset
        assert!(stale_macos_tcc_services_to_reset(None, Some(adhoc_old), true, false, false).is_empty());
        // Both permissions already working -> NEVER reset
        assert!(stale_macos_tcc_services_to_reset(Some(fixed_cert), Some(adhoc_old), true, true, true).is_empty());
        // Same cert upgrade (e.g. v5.1.4 -> v5.2.0) -> NEVER reset even if user declined
        assert!(stale_macos_tcc_services_to_reset(Some(fixed_cert), Some(fixed_cert), true, false, false).is_empty());
        // Ad-hoc -> fixed cert migration with both ghost-toggled -> resets BOTH once
        assert_eq!(
            stale_macos_tcc_services_to_reset(Some(fixed_cert), Some(adhoc_old), true, false, false),
            vec!["Accessibility", "ListenEvent"]
        );
        // Partial working grant (e.g. v5.1.3 user already re-granted Accessibility, not ListenEvent)
        // -> resets ONLY ListenEvent and NEVER wipes working Accessibility!
        assert_eq!(
            stale_macos_tcc_services_to_reset(Some(fixed_cert), None, true, true, false),
            vec!["ListenEvent"]
        );
        // Ad-hoc rebuild with only ListenEvent working -> resets ONLY Accessibility
        assert_eq!(
            stale_macos_tcc_services_to_reset(Some(adhoc_new), Some(adhoc_old), true, false, true),
            vec!["Accessibility"]
        );
        // Brand-new fresh install (no settings.json, no marker) -> no stale entries to reset
        assert!(stale_macos_tcc_services_to_reset(Some(fixed_cert), None, false, false, false).is_empty());
    }

    #[test]
    fn resolves_expression_hotkeys_and_guards_modifier_combinations() {
        assert_eq!(resolve_expression_hotkey(0x31), Some("happy"));
        assert_eq!(resolve_expression_hotkey(0x61), Some("happy"));
        assert_eq!(resolve_expression_hotkey(0x32), Some("angry"));
        assert_eq!(resolve_expression_hotkey(0x33), Some("boop"));
        assert_eq!(resolve_expression_hotkey(0x34), Some("chin"));
        assert_eq!(resolve_expression_hotkey(0x35), Some("dizzy"));
        assert_eq!(resolve_expression_hotkey(0x36), Some("sleep"));
        assert_eq!(resolve_expression_hotkey(0x30), Some("wake"));
        assert_eq!(resolve_expression_hotkey(0x41), None);

        let mut pressed = [false; 512];
        assert!(!modifiers_match_expression_hotkey(&pressed, false));
        pressed[0xA4] = true; // Left Alt only
        assert!(!modifiers_match_expression_hotkey(&pressed, true));
        pressed[0xA0] = true; // Left Alt + Left Shift
        assert!(modifiers_match_expression_hotkey(&pressed, true));
        pressed[0xA2] = true; // Ctrl+Alt+Shift should NOT hijack unrelated shortcuts
        assert!(!modifiers_match_expression_hotkey(&pressed, true));
    }

    #[test]
    fn pause_hotkey_matcher_handles_macos_linux_combos_repeats_and_isolation() {
        let mut m = PauseHotkeyMatcher::new();
        // macOS default Alt+Shift+P: Option + Shift + P triggers once until released
        assert!(!m.on_key_down(0xA4, "Alt+Shift+P", true));
        assert!(!m.on_key_down(0xA0, "Alt+Shift+P", true));
        assert!(m.on_key_down(0x50, "Alt+Shift+P", true));
        assert!(!m.on_key_down(0x50, "Alt+Shift+P", true)); // held repeat suppressed
        m.on_key_up(0x50);
        // Cmd+Option+Shift+P must NOT hijack Option+Shift+P
        assert!(!m.on_key_down(0x5B, "Alt+Shift+P", true));
        assert!(!m.on_key_down(0x50, "Alt+Shift+P", true));
        m.on_key_up(0x50);
        m.on_key_up(0x5B);
        m.on_key_up(0xA0);
        m.on_key_up(0xA4);

        // macOS Cmd+Shift+K matches normalized Ctrl+Shift+K
        assert!(!m.on_key_down(0x5B, "Ctrl+Shift+K", true));
        assert!(!m.on_key_down(0xA0, "Ctrl+Shift+K", true));
        assert!(m.on_key_down(0x4B, "Ctrl+Shift+K", true));
        m.on_key_up(0x4B);
        m.on_key_up(0xA0);
        m.on_key_up(0x5B);

        // Linux standalone F9 works bare, rejected when Super is held
        assert!(m.on_key_down(0x78, "F9", false));
        m.on_key_up(0x78);
        assert!(!m.on_key_down(0x5B, "F9", false));
        assert!(!m.on_key_down(0x78, "F9", false));
        m.on_key_up(0x78);
        m.on_key_up(0x5B);

        // Disabled hotkey never triggers
        assert!(!m.on_key_down(0x78, "", false));
    }

    #[test]
    fn map_raw_keyboard_event_handles_modifiers_numpad_enter_pause_and_sentinel() {
        let mock_map_vsc = |sc: u32| match sc {
            0x2A => 0xA0, // VK_LSHIFT
            0x36 => 0xA1, // VK_RSHIFT
            _ => 0,
        };

        // Regular key make / break
        assert_eq!(
            map_raw_keyboard_event(0x41, 0x1E, 0, mock_map_vsc),
            Some((0x41, 0x1E, true))
        );
        assert_eq!(
            map_raw_keyboard_event(0x41, 0x1E, RAW_RI_KEY_BREAK, mock_map_vsc),
            Some((0x41, 0x1E, false))
        );

        // Main Enter vs Extended Numpad Enter
        assert_eq!(
            map_raw_keyboard_event(0x0D, 0x1C, 0, mock_map_vsc),
            Some((0x0D, 0x1C, true))
        );
        assert_eq!(
            map_raw_keyboard_event(0x0D, 0x1C, RAW_RI_KEY_E0, mock_map_vsc),
            Some((0x10d, 0x1C, true))
        );
        assert_eq!(
            map_raw_keyboard_event(0x0D, 0x1C, RAW_RI_KEY_E0 | RAW_RI_KEY_BREAK, mock_map_vsc),
            Some((0x10d, 0x1C, false))
        );

        // Left / Right Shift via MAPVK_VSC_TO_VK_EX + fallback to VK_LSHIFT (0xA0)
        assert_eq!(
            map_raw_keyboard_event(0x10, 0x2A, 0, mock_map_vsc),
            Some((0xA0, 0x2A, true))
        );
        assert_eq!(
            map_raw_keyboard_event(0x10, 0x36, RAW_RI_KEY_BREAK, mock_map_vsc),
            Some((0xA1, 0x36, false))
        );
        assert_eq!(
            map_raw_keyboard_event(0x10, 0x99, 0, mock_map_vsc),
            Some((0xA0, 0x99, true))
        );
        // Even if MapVirtualKeyW returns 0 for 0x36, scan-code fallback still identifies RSHIFT
        assert_eq!(
            map_raw_keyboard_event(0x10, 0x36, 0, |_| 0),
            Some((0xA1, 0x36, true))
        );

        // Left / Right Ctrl
        assert_eq!(
            map_raw_keyboard_event(0x11, 0x1D, 0, mock_map_vsc),
            Some((0xA2, 0x1D, true))
        );
        assert_eq!(
            map_raw_keyboard_event(0x11, 0x1D, RAW_RI_KEY_E0, mock_map_vsc),
            Some((0xA3, 0x1D, true))
        );
        assert_eq!(
            map_raw_keyboard_event(0x11, 0x1D, RAW_RI_KEY_E0 | RAW_RI_KEY_BREAK, mock_map_vsc),
            Some((0xA3, 0x1D, false))
        );

        // Left / Right Alt (VK_MENU)
        assert_eq!(
            map_raw_keyboard_event(0x12, 0x38, 0, mock_map_vsc),
            Some((0xA4, 0x38, true))
        );
        assert_eq!(
            map_raw_keyboard_event(0x12, 0x38, RAW_RI_KEY_E0, mock_map_vsc),
            Some((0xA5, 0x38, true))
        );
        assert_eq!(
            map_raw_keyboard_event(0x12, 0x38, RAW_RI_KEY_E0 | RAW_RI_KEY_BREAK, mock_map_vsc),
            Some((0xA5, 0x38, false))
        );

        // Pause E1 sequence (make_code 0x1D with vkey 0x11 or 0x13) -> VK_PAUSE (0x13), never sticks Ctrl
        assert_eq!(
            map_raw_keyboard_event(0x11, 0x1D, RAW_RI_KEY_E1, mock_map_vsc),
            Some((0x13, 0x1D, true))
        );
        assert_eq!(
            map_raw_keyboard_event(0x13, 0x1D, RAW_RI_KEY_E1 | RAW_RI_KEY_BREAK, mock_map_vsc),
            Some((0x13, 0x1D, false))
        );

        // 0xFF fake-shift / overrun sentinel & unassigned 0x00 ignored
        assert_eq!(map_raw_keyboard_event(0xFF, 0x45, 0, mock_map_vsc), None);
        assert_eq!(
            map_raw_keyboard_event(0xFF, 0x2A, RAW_RI_KEY_BREAK, mock_map_vsc),
            None
        );
        assert_eq!(map_raw_keyboard_event(0x00, 0x00, 0, mock_map_vsc), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_raw_input_abi_layouts_match_win32_spec() {
        use std::mem::size_of;
        assert_eq!(size_of::<win_raw_input::RawMouse>(), 24);
        assert_eq!(size_of::<win_raw_input::RawKeyboard>(), 16);
        if cfg!(target_pointer_width = "64") {
            assert_eq!(size_of::<win_raw_input::RawInputHeader>(), 24);
            assert_eq!(size_of::<win_raw_input::RawInputDevice>(), 16);
            assert_eq!(size_of::<win_raw_input::RawInput>(), 64);
        } else {
            assert_eq!(size_of::<win_raw_input::RawInputHeader>(), 16);
            assert_eq!(size_of::<win_raw_input::RawInputDevice>(), 12);
            assert_eq!(size_of::<win_raw_input::RawInput>(), 56);
        }
    }
}

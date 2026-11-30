//! KuroCat KylinOS V10 SP1 application runtime: AppState, full frontend IPC dispatcher,
//! side menu & live capture window management, XShape hit-test loop, Edge-Peek, MCP & OBS.

use crate::bridge_server::{BridgeServer, IpcReply};
use crate::bubble_headroom::{self, BubbleHeadroom};
use crate::cats::{all_cats, cat_exists, cats_path, sanitize_cat_id};
use crate::config::{
    self, config_path, load_settings, normalize_keyboard_layout, normalize_keyboard_orientation,
    normalize_tail_key_ids, normalize_tail_key_mode, save_settings, set_windows_autostart,
    try_save_settings, AppSettings,
};
use crate::gtk_shell::{self, GtkWindowManager, WindowCreateOptions};
use crate::handover_stage::{self, HandoverStage};
use crate::linux_webview::{build_linux_input_region_shape, LinuxInputRegionSpec};
use crate::{game_detect, gamepad, input_hook, mcp, obs, privacy, tray, updater};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tauri::{
    AppHandle, Emitter, Listener, LogicalSize, Manager, PhysicalPosition, WebviewWindow,
};

pub const BASE_WIDTH: f64 = 420.0;
pub const BASE_HEIGHT: f64 = 440.0;
pub const BASE_WIDTH_98: f64 = 480.0;
pub const BASE_HEIGHT_98: f64 = 450.0;
pub const BASE_WIDTH_108: f64 = 540.0;
pub const BASE_HEIGHT_108: f64 = 456.0;
pub const MIN_WINDOW_WIDTH: f64 = 100.0;
pub const MIN_WINDOW_HEIGHT: f64 = 100.0;
const SIDE_MENU_LOGICAL_W: f64 = 298.0;
const SIDE_MENU_IDLE_DESTROY_SECS: u64 = 15;

pub fn base_dimensions(layout: &str) -> (f64, f64) {
    match layout {
        "108" => (BASE_WIDTH_108, BASE_HEIGHT_108),
        "98" => (BASE_WIDTH_98, BASE_HEIGHT_98),
        _ => (BASE_WIDTH, BASE_HEIGHT),
    }
}

pub fn window_dimensions(layout: &str, scale: f64) -> (f64, f64) {
    let (bw, bh) = base_dimensions(layout);
    let s = scale.clamp(0.20, 1.50);
    (
        (bw * s).round().max(MIN_WINDOW_WIDTH),
        (bh * s).round().max(MIN_WINDOW_HEIGHT),
    )
}

pub fn banner_hit_ry_limit(win_log_h: f64) -> f64 {
    (54.0 / win_log_h.max(1.0)).clamp(0.19, 0.55)
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct WindowCursorInfo {
    rel_x: f64,
    rel_y: f64,
    inside_window: bool,
    over_cat: bool,
    alt_override: bool,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TailPickerBounds {
    pub toolbar: [f64; 4],
    pub keyboard: [f64; 4],
    pub close_button: [f64; 4],
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AdminStatus {
    supported: bool,
    elevated: bool,
    mac_input_diag: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PetRuntimeStatus {
    visible: bool,
    paused_guard: bool,
}

pub struct AppState {
    pub settings: Arc<Mutex<AppSettings>>,
    pub menu_open: Arc<AtomicBool>,
    pub menu_anchor_tray: Arc<AtomicBool>,
    pub tail_picker_bounds: Arc<Mutex<Option<TailPickerBounds>>>,
    pub menu_creating: Arc<AtomicBool>,
    pub live_creating: Arc<AtomicBool>,
    pub menu_close_gen: Arc<AtomicU64>,
    pub menu_opened_at: Arc<Mutex<Instant>>,
    pub dragging: Arc<AtomicBool>,
    pub mcp_enabled: Arc<AtomicBool>,
    pub update_banner_open: Arc<AtomicBool>,
    pub treat_active: Arc<AtomicBool>,
    pub paused_guard: Arc<AtomicBool>,
    pub peek_edge: Arc<Mutex<String>>,
    pub peek_preview_edge: Arc<Mutex<String>>,
    pub bridge: Arc<BridgeServer>,
    pub win_mgr: Arc<GtkWindowManager>,
    pub icon_path: String,
}

static LINUX_LIVE_PREVIEW_RAN: AtomicBool = AtomicBool::new(false);

pub fn linux_window_client_rect(win: &WebviewWindow) -> Option<(i32, i32, u32, u32)> {
    let pos = win.inner_position().or_else(|_| win.outer_position()).ok()?;
    let size = win.inner_size().or_else(|_| win.outer_size()).ok()?;
    Some((pos.x, pos.y, size.width, size.height))
}

pub fn should_hide_desktop_pet(s: &AppSettings) -> bool {
    (s.obs_enabled && s.obs_hide_pet) || (s.live_capture_enabled && s.live_hide_pet)
}

pub fn is_pet_visible(app: &AppHandle) -> bool {
    app.get_webview_window("main")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false)
}

fn current_pet_runtime_status(app: &AppHandle) -> PetRuntimeStatus {
    PetRuntimeStatus {
        visible: is_pet_visible(app),
        paused_guard: app.state::<AppState>().paused_guard.load(Ordering::SeqCst),
    }
}

pub fn set_pet_visible(app: &AppHandle, visible: bool) {
    let state = app.state::<AppState>();
    let saved_position = {
        let settings = state.settings.lock().unwrap();
        settings.x.zip(settings.y)
    };
    if let Some(win) = app.get_webview_window("main") {
        if visible {
            let was_visible = win.is_visible().unwrap_or(false);
            let menu_was_open = state.menu_open.load(Ordering::Acquire);
            if menu_was_open {
                *state.menu_opened_at.lock().unwrap() = Instant::now();
            }
            let _ = win.show();
            if !was_visible {
                if let Some((x, y)) = saved_position {
                    let ins = bubble_headroom::insets_phys(app);
                    let _ = win.set_position(PhysicalPosition::new(x - ins.left, y - ins.top));
                }
            }
            if menu_was_open {
                *state.menu_opened_at.lock().unwrap() = Instant::now();
                if let Some(menu_win) = app.get_webview_window("menu") {
                    if menu_win.is_visible().unwrap_or(false) {
                        let _ = menu_win.set_always_on_top(true);
                        let _ = menu_win.set_focus();
                    }
                }
            }
        } else {
            if win.is_visible().unwrap_or(false) {
                if let Some((x, y, _, _)) = linux_window_client_rect(&win) {
                    let ins = bubble_headroom::insets_phys(app);
                    let mut settings = state.settings.lock().unwrap();
                    settings.x = Some(x + ins.left);
                    settings.y = Some(y + ins.top);
                    save_settings(&settings);
                }
            }
            let _ = win.hide();
        }
    }
    let _ = app.emit("kuro-pet-visibility", visible);
}

pub fn set_pet_always_on_top_with_yield(app: &AppHandle, on_top: bool, _yield_fullscreen: bool) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.set_always_on_top(on_top);
    }
}

fn compute_anchored_resize_pos(
    peek_edge: &str,
    old_x: i32,
    old_y: i32,
    old_w: i32,
    old_h: i32,
    new_w: i32,
    new_h: i32,
) -> (i32, i32) {
    match peek_edge {
        "left" => (old_x, old_y + (old_h - new_h) / 2),
        "right" => (old_x + old_w - new_w, old_y + (old_h - new_h) / 2),
        _ => (old_x + old_w - new_w, old_y + old_h - new_h),
    }
}

fn resize_window_anchored_bottom_right(
    win: &WebviewWindow,
    layout: &str,
    scale: f64,
) -> Option<(i32, i32)> {
    handover_stage::cancel(win.app_handle());
    bubble_headroom::collapse_for_resize(win.app_handle());
    let (new_w, new_h) = window_dimensions(layout, scale);
    let sf = win.scale_factor().unwrap_or(1.0);
    let result = if let Some((old_x, old_y, old_w, old_h)) = linux_window_client_rect(win) {
        let new_phys_w = (new_w * sf).round() as i32;
        let new_phys_h = (new_h * sf).round() as i32;
        let peek_edge = win
            .app_handle()
            .state::<AppState>()
            .peek_edge
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "none".to_string());
        let (nx, ny) = compute_anchored_resize_pos(
            &peek_edge,
            old_x,
            old_y,
            old_w as i32,
            old_h as i32,
            new_phys_w,
            new_phys_h,
        );
        let (nx, ny) = (nx.max(0), ny.max(0));
        let _ = win.set_logical_size(LogicalSize::new(new_w, new_h));
        let _ = win.set_position(PhysicalPosition::new(nx, ny));
        Some((nx, ny))
    } else {
        None
    };
    bubble_headroom::notify_resize_settled(win.app_handle());
    result
}

fn default_bottom_right_position(app: &AppHandle, win_w: i32, win_h: i32) -> (i32, i32) {
    if let Some(win) = app.get_webview_window("main") {
        if let Ok(Some(mon)) = win.primary_monitor() {
            let work = mon.work_area();
            let wx = work.position.x;
            let wy = work.position.y;
            let ww = work.size.width as i32;
            let wh = work.size.height as i32;
            if ww >= 320 && wh >= 240 {
                let sf = mon.scale_factor().max(1.0);
                let margin = (24.0 * sf).round() as i32;
                return (
                    (wx + ww - win_w - margin).max(wx),
                    (wy + wh - win_h - margin).max(wy),
                );
            }
        }
    }
    let (sw, sh) = input_hook::linux_hook::primary_screen_size();
    ((sw - win_w - 24).max(0), (sh - win_h - 68).max(0))
}

pub fn reset_window_position(app: &AppHandle) {
    handover_stage::cancel(app);
    bubble_headroom::collapse_for_resize(app);
    clear_peek_state(app);
    if let Some(win) = app.get_webview_window("main") {
        let state = app.state::<AppState>();
        let (layout, scale) = {
            let s = state.settings.lock().unwrap();
            (s.keyboard_layout.clone(), s.scale)
        };
        let sf = win.scale_factor().unwrap_or(1.0);
        let (lw, lh) = window_dimensions(&layout, scale);
        let pw = (lw * sf).round() as i32;
        let ph = (lh * sf).round() as i32;
        let (nx, ny) = default_bottom_right_position(app, pw, ph);
        let _ = win.set_logical_size(LogicalSize::new(lw, lh));
        let _ = win.set_position(PhysicalPosition::new(nx, ny));
        let updated = {
            let mut s = state.settings.lock().unwrap();
            s.x = Some(nx);
            s.y = Some(ny);
            save_settings(&s);
            s.clone()
        };
        bubble_headroom::notify_resize_settled(app);
        let _ = app.emit("kuro-settings", updated);
        reposition_context_menu_if_open(app);
    } else {
        bubble_headroom::notify_resize_settled(app);
    }
}

fn compute_side_menu_pos(
    pet_rect: (i32, i32, i32, i32),
    work_area: (i32, i32, i32, i32),
    menu_size: (i32, i32),
    gap: i32,
    pad: i32,
) -> (i32, i32) {
    let (px, py, pw, ph) = pet_rect;
    let (wx, wy, ww, wh) = work_area;
    let (mw, mh) = menu_size;

    let min_x = wx + pad;
    let max_x = (wx + ww - mw - pad).max(min_x);
    let min_y = wy + pad;
    let max_y = (wy + wh - mh - pad).max(min_y);

    let space_left = (px - gap) - min_x;
    let space_right = (wx + ww - pad) - (px + pw + gap);

    if space_left >= mw {
        return (
            (px - mw - gap).clamp(min_x, max_x),
            (py + ph - mh).clamp(min_y, max_y),
        );
    }
    if space_right >= mw {
        return (
            (px + pw + gap).clamp(min_x, max_x),
            (py + ph - mh).clamp(min_y, max_y),
        );
    }
    let space_above = (py - gap) - min_y;
    if space_above >= mh {
        return (
            (px + (pw - mw) / 2).clamp(min_x, max_x),
            (py - mh - gap).clamp(min_y, max_y),
        );
    }
    let mx = if space_left >= space_right { min_x } else { max_x };
    (mx, (py + ph - mh).clamp(min_y, max_y))
}

fn side_menu_geometry(app: &AppHandle) -> Option<(i32, i32, f64, f64)> {
    let main_win = app.get_webview_window("main")?;
    let sf = main_win.scale_factor().unwrap_or(1.0);
    let (raw_x, raw_y, raw_w, raw_h) = linux_window_client_rect(&main_win)?;
    let (px, py, pw, ph) =
        bubble_headroom::strip_headroom_rect(app, raw_x, raw_y, raw_w as i32, raw_h as i32);
    let pet_w = handover_stage::hit_width(app, sf, f64::from(pw)).round() as i32;
    let pet_rect = (px, py, pet_w, ph);

    let mon = main_win
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| main_win.primary_monitor().ok().flatten());
    let work_area = if let Some(m) = mon {
        let w = m.work_area();
        if w.size.width > 0 && w.size.height > 0 {
            (
                w.position.x,
                w.position.y,
                w.size.width as i32,
                w.size.height as i32,
            )
        } else {
            let mp = m.position();
            let ms = m.size();
            let bar = (46.0 * sf).round() as i32;
            (mp.x, mp.y, ms.width as i32, (ms.height as i32 - bar).max(320))
        }
    } else {
        let (sw, sh) = input_hook::linux_hook::primary_screen_size();
        (0, 0, sw, (sh - 48).max(320))
    };

    let mon_logical_h = work_area.3 as f64 / sf.max(0.5);
    let menu_logical_h = (mon_logical_h - 24.0).clamp(360.0, 608.0);
    let mw = (SIDE_MENU_LOGICAL_W * sf).round() as i32;
    let mh = (menu_logical_h * sf).round() as i32;
    let gap = (10.0 * sf).round() as i32;
    let pad = (10.0 * sf).round() as i32;
    let (mx, my) = compute_side_menu_pos(pet_rect, work_area, (mw, mh), gap, pad);
    Some((mx, my, SIDE_MENU_LOGICAL_W, menu_logical_h))
}

fn compute_tray_menu_pos(
    anchor: (i32, i32),
    full_mon: (i32, i32, i32, i32),
    work_area: (i32, i32, i32, i32),
    menu_size: (i32, i32),
    pad: i32,
) -> (i32, i32) {
    let (ax, ay) = anchor;
    let (mx0, my0, mw0, _mh0) = full_mon;
    let (wx, wy, ww, wh) = work_area;
    let (mw, mh) = menu_size;

    let min_x = wx + pad;
    let max_x = (wx + ww - mw - pad).max(min_x);
    let min_y = wy + pad;
    let max_y = (wy + wh - mh - pad).max(min_y);

    // Left vertical panel
    if wx > mx0 && ax < wx {
        let my = (ay - mh / 2).clamp(min_y, max_y);
        return (min_x, my);
    }
    // Right vertical panel
    if wx + ww < mx0 + mw0 && ax >= wx + ww {
        let my = (ay - mh / 2).clamp(min_y, max_y);
        return (max_x, my);
    }
    // Top panel
    if (wy > my0 && ay < wy) || ay < wy + wh / 3 {
        let mx = (ax - mw / 2).clamp(min_x, max_x);
        return (mx, min_y);
    }
    // Bottom panel (default on UKUI / KylinOS V10)
    let mx = (ax - mw / 2).clamp(min_x, max_x);
    (mx, max_y)
}

fn tray_menu_geometry(app: &AppHandle, anchor: (i32, i32)) -> Option<(i32, i32, f64, f64)> {
    let main_win = app.get_webview_window("main")?;
    let monitors = main_win.available_monitors().unwrap_or_default();
    let (ax, ay) = anchor;

    let matched = monitors
        .iter()
        .find(|m| {
            let p = m.position();
            let s = m.size();
            ax >= p.x && ax < p.x + s.width as i32 && ay >= p.y && ay < p.y + s.height as i32
        })
        .cloned()
        .or_else(|| {
            monitors.into_iter().min_by_key(|m| {
                let p = m.position();
                let s = m.size();
                let cx = p.x + (s.width as i32) / 2;
                let cy = p.y + (s.height as i32) / 2;
                let dx = i64::from(ax - cx);
                let dy = i64::from(ay - cy);
                dx * dx + dy * dy
            })
        })
        .or_else(|| main_win.primary_monitor().ok().flatten());

    let (sf, full_mon, work_area) = if let Some(mon) = matched {
        let sf = mon.scale_factor().max(0.5);
        let mp = mon.position();
        let ms = mon.size();
        let full = (mp.x, mp.y, ms.width as i32, ms.height as i32);
        let wa = mon.work_area();
        let work = if wa.size.width > 0 && wa.size.height > 0 {
            (
                wa.position.x,
                wa.position.y,
                wa.size.width as i32,
                wa.size.height as i32,
            )
        } else {
            let taskbar_margin = (48.0 * sf).round() as i32;
            (
                mp.x,
                mp.y,
                ms.width as i32,
                (ms.height as i32 - taskbar_margin).max(320),
            )
        };
        (sf, full, work)
    } else {
        let sf = main_win.scale_factor().unwrap_or(1.0).max(0.5);
        let (sw, sh) = input_hook::linux_hook::primary_screen_size();
        let full = (0, 0, sw, sh);
        let work = (0, 0, sw, (sh - 48).max(320));
        (sf, full, work)
    };

    let mon_logical_h = work_area.3 as f64 / sf;
    let menu_logical_h = (mon_logical_h - 24.0).clamp(360.0, 608.0);
    let mw = (SIDE_MENU_LOGICAL_W * sf).round() as i32;
    let mh = (menu_logical_h * sf).round() as i32;
    let pad = (10.0 * sf).round() as i32;
    let (mx, my) = compute_tray_menu_pos(anchor, full_mon, work_area, (mw, mh), pad);
    Some((mx, my, SIDE_MENU_LOGICAL_W, menu_logical_h))
}

fn reposition_context_menu_if_open(app: &AppHandle) {
    if app.state::<AppState>().menu_anchor_tray.load(Ordering::Acquire) {
        return;
    }
    let Some(menu_win) = app.get_webview_window("menu") else {
        return;
    };
    if !menu_win.is_visible().unwrap_or(false) {
        return;
    }
    if let Some((mx, my, lw, lh)) = side_menu_geometry(app) {
        let _ = menu_win.set_logical_size(LogicalSize::new(lw, lh));
        let _ = menu_win.set_position(PhysicalPosition::new(mx, my));
    }
}

fn schedule_side_menu_idle_destroy(app: AppHandle) {
    let gen = app
        .state::<AppState>()
        .menu_close_gen
        .fetch_add(1, Ordering::AcqRel)
        + 1;
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(SIDE_MENU_IDLE_DESTROY_SECS));
        let state = app.state::<AppState>();
        if state.menu_close_gen.load(Ordering::Acquire) != gen {
            return;
        }
        if state.menu_open.load(Ordering::Acquire) {
            return;
        }
        if let Some(w) = app.get_webview_window("menu") {
            if !w.is_visible().unwrap_or(false) {
                let _ = w.destroy();
            }
        }
    });
}

fn open_context_menu_with_anchor(
    app: &AppHandle,
    tray_anchor: Option<(i32, i32)>,
) -> Result<(), String> {
    let (geom, anchored_to_tray) = match tray_anchor {
        Some(anchor) => match tray_menu_geometry(app, anchor) {
            Some(g) => (Some(g), true),
            None => (side_menu_geometry(app), false),
        },
        None => (side_menu_geometry(app), false),
    };
    let Some((mx, my, lw, lh)) = geom else {
        return Err("menu_geometry returned None".into());
    };
    let state = app.state::<AppState>();
    state.menu_close_gen.fetch_add(1, Ordering::AcqRel);

    if app.get_webview_window("menu").is_none() {
        if state
            .menu_creating
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(());
        }
        let url = state.bridge.page_url("menu.html");
        let init_script = state.bridge.build_init_script("menu");
        let res = state.win_mgr.create_window(WindowCreateOptions {
            label: "menu".to_string(),
            title: "KuroCat Menu".to_string(),
            url,
            init_script,
            icon_path: state.icon_path.clone(),
            width: lw.round() as i32,
            height: lh.round() as i32,
            decorated: false,
            resizable: false,
            transparent: true,
            always_on_top: true,
            skip_taskbar: true,
            accept_focus: true,
            initial_visible: false,
        });
        state.menu_creating.store(false, Ordering::Release);
        res.map_err(|e| e.to_string())?;
    }

    *state.menu_opened_at.lock().unwrap() = Instant::now();
    state
        .menu_anchor_tray
        .store(anchored_to_tray, Ordering::Release);
    state.menu_open.store(true, Ordering::Release);

    if let Some(menu_win) = app.get_webview_window("menu") {
        let _ = menu_win.set_position(PhysicalPosition::new(mx, my));
        let _ = menu_win.set_logical_size(LogicalSize::new(lw, lh));
        let _ = menu_win.set_always_on_top(true);
        let _ = menu_win.show();
        let _ = menu_win.set_position(PhysicalPosition::new(mx, my));
        let _ = menu_win.set_focus();
    }
    let _ = app.emit("kuro-menu-opened", ());
    Ok(())
}

pub fn open_context_menu(app: &AppHandle) -> Result<(), String> {
    open_context_menu_with_anchor(app, None)
}

pub fn open_context_menu_from_tray(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    let paused = state.paused_guard.load(Ordering::SeqCst);
    let visible = is_pet_visible(app);
    let tray_anchor = if paused || !visible {
        input_hook::linux_hook::cursor_pos()
            .or_else(|| input_hook::linux_hook::query_pointer_state().map(|(x, y, _)| (x, y)))
    } else {
        None
    };
    open_context_menu_with_anchor(app, tray_anchor)
}

pub fn close_context_menu(app: &AppHandle) {
    if let Some(menu_win) = app.get_webview_window("menu") {
        let _ = menu_win.hide();
    }
    app.state::<AppState>()
        .menu_open
        .store(false, Ordering::Relaxed);
    schedule_side_menu_idle_destroy(app.clone());
}

pub fn sync_live_capture_window(app: &AppHandle, enabled: bool, layout: &str) {
    let state = app.state::<AppState>();
    if !enabled {
        if let Some(w) = app.get_webview_window("live") {
            let _ = w.destroy();
        }
        return;
    }

    let (bw, bh) = base_dimensions(layout);
    let lw = (bw * 1.15).round();
    let lh = (bh * 1.15).round();

    if let Some(existing) = app.get_webview_window("live") {
        let _ = existing.set_logical_size(LogicalSize::new(lw, lh));
        let _ = existing.show();
        return;
    }

    if state
        .live_creating
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    let url = state.bridge.page_url("obs.html?live=1");
    let init_script = state.bridge.build_init_script("live");
    let _ = state.win_mgr.create_window(WindowCreateOptions {
        label: "live".to_string(),
        title: "KuroCat Live".to_string(),
        url,
        init_script,
        icon_path: state.icon_path.clone(),
        width: lw as i32,
        height: lh as i32,
        decorated: true,
        resizable: true,
        transparent: false,
        always_on_top: false,
        skip_taskbar: false,
        accept_focus: true,
        initial_visible: true,
    });
    state.live_creating.store(false, Ordering::Release);
}

fn close_live_capture_window(app: &AppHandle) {
    let state = app.state::<AppState>();
    if let Some(w) = app.get_webview_window("live") {
        let _ = w.destroy();
    }
    let updated = {
        let mut s = state.settings.lock().unwrap();
        if !s.live_capture_enabled && !s.live_hide_pet {
            return;
        }
        s.live_capture_enabled = false;
        s.live_hide_pet = false;
        save_settings(&s);
        s.clone()
    };
    if !state.paused_guard.load(Ordering::Relaxed) && !should_hide_desktop_pet(&updated) {
        set_pet_visible(app, true);
    }
    tray::sync_tray_from_app(app);
    let _ = app.emit("kuro-settings", updated);
}

pub fn trigger_treat_feed_internal(app: &AppHandle, flavor: Option<String>) {
    close_context_menu(app);
    let state = app.state::<AppState>();
    let resolved_flavor = {
        let mut s = state.settings.lock().unwrap();
        if s.cat_breed == "dafeiyu" {
            state.treat_active.store(false, Ordering::Relaxed);
            return;
        }
        if let Some(raw) = flavor {
            let norm = config::normalize_treat_flavor(&raw);
            if s.treat_flavor != norm {
                s.treat_flavor = norm.clone();
                save_settings(&s);
                let _ = app.emit("kuro-settings", s.clone());
            }
            norm
        } else {
            config::normalize_treat_flavor(&s.treat_flavor)
        }
    };
    if !state.paused_guard.load(Ordering::Relaxed) {
        set_pet_visible(app, true);
    }
    handover_stage::cancel(app);
    state.treat_active.store(true, Ordering::Relaxed);
    let _ = app.emit(
        "kuro-treat-feed",
        json!({ "action": "start", "flavor": resolved_flavor }),
    );
}

pub fn update_settings(app: &AppHandle, mut patch: AppSettings) -> AppSettings {
    let state = app.state::<AppState>();
    if *state.settings.lock().unwrap() != patch {
        handover_stage::cancel(app);
    }
    patch.scale = patch.scale.clamp(0.20, 1.50);
    patch.opacity = config::normalize_opacity(patch.opacity);
    patch.sound_volume = config::normalize_sound_volume(patch.sound_volume);
    let clean_breed = sanitize_cat_id(&patch.cat_breed);
    patch.cat_breed = if cat_exists(&clean_breed) {
        clean_breed
    } else {
        "black".to_string()
    };
    if patch.mcp_port == 0 {
        patch.mcp_port = 27420;
    }
    if patch.obs_port == 0 {
        patch.obs_port = 27421;
    }
    if !patch.obs_enabled {
        patch.obs_hide_pet = false;
    }
    if !patch.live_capture_enabled {
        patch.live_hide_pet = false;
    }
    patch.live_chroma_color = config::normalize_live_chroma_color(&patch.live_chroma_color);
    patch.keyboard_layout = normalize_keyboard_layout(&patch.keyboard_layout);
    patch.keyboard_orientation = normalize_keyboard_orientation(&patch.keyboard_orientation);
    patch.tail_key_mode = normalize_tail_key_mode(&patch.tail_key_mode);
    patch.tail_key_ids = normalize_tail_key_ids(&patch.tail_key_ids);
    patch.render_mode = config::normalize_render_mode(&patch.render_mode);
    patch.collar_color = config::normalize_collar_color(&patch.collar_color);
    patch.cat_name_tags = config::normalize_cat_name_tags(patch.cat_name_tags);
    patch.headphone_mode = config::normalize_headphone_mode(&patch.headphone_mode);
    patch.tablet_mode = config::normalize_tablet_mode(&patch.tablet_mode);
    patch.gamepad_mode = config::normalize_gamepad_mode(&patch.gamepad_mode);
    patch.eye_gaze_mode = config::normalize_eye_gaze_mode(&patch.eye_gaze_mode);
    patch.fps_cap = config::normalize_fps_cap(patch.fps_cap);
    patch.language = config::normalize_language(&patch.language);
    patch.pause_hotkey = config::normalize_pause_hotkey(&patch.pause_hotkey);
    patch.treat_flavor = config::normalize_treat_flavor(&patch.treat_flavor);
    patch.autostart_admin = false;

    let (
        prev_autostart,
        prev_scale,
        prev_layout,
        prev_hide_pet,
        prev_live_enabled,
        prev_pause_hotkey,
    ) = {
        let s = state.settings.lock().unwrap();
        (
            s.autostart,
            s.scale,
            s.keyboard_layout.clone(),
            should_hide_desktop_pet(&s),
            s.live_capture_enabled,
            s.pause_hotkey.clone(),
        )
    };

    if patch.autostart != prev_autostart {
        if set_windows_autostart(patch.autostart).is_err() {
            patch.autostart = prev_autostart;
        }
    }

    state.mcp_enabled.store(patch.mcp_enabled, Ordering::Relaxed);
    input_hook::set_expression_hotkeys_enabled(patch.expression_hotkeys);
    if patch.pause_hotkey != prev_pause_hotkey {
        input_hook::set_pause_hotkey(&patch.pause_hotkey);
    }
    obs::sync_obs_server(app, patch.obs_enabled, patch.obs_port);

    let next_hide_pet = should_hide_desktop_pet(&patch);
    if next_hide_pet != prev_hide_pet && !state.paused_guard.load(Ordering::Relaxed) {
        set_pet_visible(app, !next_hide_pet);
    }

    let size_changed =
        (patch.scale - prev_scale).abs() > 0.005 || patch.keyboard_layout != prev_layout;
    set_pet_always_on_top_with_yield(app, patch.always_on_top, patch.yield_on_fullscreen);
    if let Some(win) = app.get_webview_window("main") {
        if size_changed {
            if let Some((nx, ny)) =
                resize_window_anchored_bottom_right(&win, &patch.keyboard_layout, patch.scale)
            {
                patch.x = Some(nx);
                patch.y = Some(ny);
            }
        }
    }

    {
        let mut s = state.settings.lock().unwrap();
        if !size_changed {
            patch.x = s.x;
            patch.y = s.y;
        }
        *s = patch.clone();
        save_settings(&s);
    }

    let live_needs_sync = patch.live_capture_enabled != prev_live_enabled
        || (patch.live_capture_enabled && patch.keyboard_layout != prev_layout)
        || (patch.live_capture_enabled && app.get_webview_window("live").is_none());
    if live_needs_sync {
        sync_live_capture_window(app, patch.live_capture_enabled, &patch.keyboard_layout);
    }

    tray::sync_tray_from_app(app);
    let _ = app.emit("kuro-settings", patch.clone());
    if size_changed {
        reposition_context_menu_if_open(app);
    }
    patch
}

fn clear_peek_state(app: &AppHandle) {
    let state = app.state::<AppState>();
    if let Ok(mut g) = state.peek_preview_edge.lock() {
        *g = "none".to_string();
    }
    if let Ok(mut g) = state.peek_edge.lock() {
        *g = "none".to_string();
    }
    let _ = app.emit("kuro-peek-preview", "none");
    let _ = app.emit("kuro-peek-edge", "none");
}

#[allow(clippy::too_many_arguments)]
fn detect_corner_safe_peek_edge(
    cursor_x: i32,
    cursor_y: i32,
    win_x: i32,
    _win_y: i32,
    win_w: i32,
    _win_h: i32,
    wx: i32,
    wy: i32,
    ww: i32,
    wh: i32,
) -> &'static str {
    let wr = wx + ww;
    let wb = wy + wh;
    let left_push = wx - win_x;
    let right_push = (win_x + win_w) - wr;
    let deep_side = ((win_w as f64) * 0.24).round() as i32;
    let mild_side = ((win_w as f64) * 0.08).round() as i32;
    let cursor_at_left = cursor_x <= wx + 8;
    let cursor_at_right = cursor_x >= wr - 8;

    let corner_guard = 120;
    let near_left = cursor_x - wx < corner_guard;
    let near_right = wr - cursor_x < corner_guard;
    let near_top = cursor_y - wy < corner_guard;
    let near_bottom = wb - cursor_y < corner_guard;
    if (near_left || near_right) && (near_top || near_bottom) {
        return "none";
    }
    if (cursor_at_left && left_push >= mild_side) || left_push >= deep_side {
        return "left";
    }
    if (cursor_at_right && right_push >= mild_side) || right_push >= deep_side {
        return "right";
    }
    "none"
}

#[allow(clippy::too_many_arguments)]
fn detect_linux_edge_peek_after_drag(
    cursor_x: i32,
    cursor_y: i32,
    win_x: i32,
    win_y: i32,
    win_w: i32,
    win_h: i32,
    wx: i32,
    wy: i32,
    ww: i32,
    wh: i32,
) -> &'static str {
    let direct = detect_corner_safe_peek_edge(
        cursor_x, cursor_y, win_x, win_y, win_w, win_h, wx, wy, ww, wh,
    );
    if direct != "none" {
        return direct;
    }
    let wr = wx + ww;
    let wb = wy + wh;
    if cursor_y < wy + 120 || cursor_y > wb - 120 {
        return "none";
    }
    if cursor_x <= wx + 12 && win_x <= wx + 8 {
        return "left";
    }
    if cursor_x >= wr - 12 && win_x + win_w >= wr - 8 {
        return "right";
    }
    "none"
}

#[allow(clippy::too_many_arguments)]
fn compute_edge_peek_snap_pos(
    edge: &str,
    pos_y: i32,
    win_w: i32,
    win_h: i32,
    wx: i32,
    wy: i32,
    ww: i32,
    wh: i32,
) -> Option<(i32, i32)> {
    let clamped_y = pos_y.clamp(wy, (wy + wh - win_h).max(wy));
    match edge {
        "left" => Some((wx, clamped_y)),
        "right" => Some((wx + ww - win_w, clamped_y)),
        _ => None,
    }
}

fn wait_linux_drag_end(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    let pulled_from_edge = state
        .peek_edge
        .lock()
        .map(|mut g| {
            let prev = g.clone();
            *g = "none".to_string();
            prev
        })
        .unwrap_or_else(|_| "none".to_string());
    if pulled_from_edge != "none" {
        let _ = app.emit("kuro-peek-edge", "none");
    }
    if let Ok(mut g) = state.peek_preview_edge.lock() {
        *g = "none".to_string();
    }
    if input_hook::linux_hook::query_pointer_state().is_none() {
        LINUX_LIVE_PREVIEW_RAN.store(false, Ordering::Release);
        return false;
    }
    LINUX_LIVE_PREVIEW_RAN.store(true, Ordering::Release);

    let started = Instant::now();
    let mut suppress_edge: Option<String> =
        if pulled_from_edge == "left" || pulled_from_edge == "right" {
            Some(pulled_from_edge)
        } else {
            None
        };
    let mut candidate_edge: &'static str = "none";
    let mut candidate_since = Instant::now();
    let mut emitted_preview: &'static str = "none";
    let start_cursor = input_hook::linux_hook::query_pointer_state().map(|(x, y, _)| (x, y));
    let start_pos = app
        .get_webview_window("main")
        .and_then(|w| w.inner_position().ok())
        .map(|p| (p.x, p.y));
    let mut wm_moving = false;
    let mut manual_drag = false;
    let mut last_manual_pos: Option<(i32, i32)> = None;

    while started.elapsed() < Duration::from_secs(60) {
        let Some((cur_x, cur_y, left_down)) = input_hook::linux_hook::query_pointer_state() else {
            break;
        };
        if !left_down {
            break;
        }
        if let Some(win) = app.get_webview_window("main") {
            if let (Ok(pos), Ok(sz)) = (win.inner_position(), win.inner_size()) {
                let win_w = sz.width as i32;
                let win_h = sz.height as i32;
                let mut eff_x = pos.x;
                let mut eff_y = pos.y;

                if let (Some((scx, scy)), Some((spx, spy))) = (start_cursor, start_pos) {
                    if !manual_drag && ((pos.x - spx).abs() >= 2 || (pos.y - spy).abs() >= 2) {
                        wm_moving = true;
                    }
                    if !wm_moving && !manual_drag {
                        let moved = ((cur_x - scx) as f64).hypot((cur_y - scy) as f64);
                        if moved >= 4.0 && started.elapsed() >= Duration::from_millis(45) {
                            manual_drag = true;
                        }
                    }
                    if manual_drag {
                        let tx = spx + (cur_x - scx);
                        let ty = spy + (cur_y - scy);
                        eff_x = tx;
                        eff_y = ty;
                        if last_manual_pos != Some((tx, ty)) {
                            last_manual_pos = Some((tx, ty));
                            let _ = win.set_position(PhysicalPosition::new(tx, ty));
                        }
                    }
                }

                let mon = win
                    .available_monitors()
                    .ok()
                    .and_then(|mons| {
                        mons.into_iter().find(|m| {
                            let mp = m.position();
                            let ms = m.size();
                            cur_x >= mp.x
                                && cur_x <= mp.x + ms.width as i32
                                && cur_y >= mp.y
                                && cur_y <= mp.y + ms.height as i32
                        })
                    })
                    .or_else(|| win.current_monitor().ok().flatten())
                    .or_else(|| win.primary_monitor().ok().flatten());

                if let Some(mon) = mon {
                    let work = mon.work_area();
                    let (wx, wy, ww, wh) = (
                        work.position.x,
                        work.position.y,
                        work.size.width as i32,
                        work.size.height as i32,
                    );
                    let ins = bubble_headroom::insets_phys(app);
                    let detected_edge = detect_linux_edge_peek_after_drag(
                        cur_x,
                        cur_y,
                        eff_x + ins.left,
                        eff_y + ins.top,
                        (win_w - ins.left - ins.right).max(1),
                        (win_h - ins.top).max(1),
                        wx,
                        wy,
                        ww,
                        wh,
                    );
                    if detected_edge == "none" {
                        suppress_edge = None;
                    }
                    let raw_edge = if suppress_edge.as_deref() == Some(detected_edge) {
                        "none"
                    } else {
                        detected_edge
                    };
                    if raw_edge == "none" {
                        candidate_edge = "none";
                        if emitted_preview != "none" {
                            emitted_preview = "none";
                            if let Ok(mut g) = state.peek_preview_edge.lock() {
                                *g = "none".to_string();
                            }
                            let _ = app.emit("kuro-peek-preview", "none");
                        }
                    } else {
                        if raw_edge != candidate_edge {
                            candidate_edge = raw_edge;
                            candidate_since = Instant::now();
                        }
                        if emitted_preview != raw_edge
                            && candidate_since.elapsed() >= Duration::from_millis(200)
                        {
                            emitted_preview = raw_edge;
                            if let Ok(mut g) = state.peek_preview_edge.lock() {
                                *g = raw_edge.to_string();
                            }
                            let _ = app.emit("kuro-peek-preview", raw_edge);
                        }
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(if manual_drag { 8 } else { 16 }));
    }
    true
}

fn finalize_peek_edge_for_app(app: &AppHandle) -> String {
    let state = app.state::<AppState>();
    let previewed = state
        .peek_preview_edge
        .lock()
        .map(|mut g| {
            let v = g.clone();
            *g = "none".to_string();
            v
        })
        .unwrap_or_else(|_| "none".to_string());
    let _ = app.emit("kuro-peek-preview", "none");

    let mut detected = previewed;
    if let Some(win) = app.get_webview_window("main") {
        if let Some((raw_x, raw_y, raw_w, raw_h)) = linux_window_client_rect(&win) {
            let ins = bubble_headroom::insets_phys(app);
            let (win_x, win_y, win_w, win_h) = (
                raw_x + ins.left,
                raw_y + ins.top,
                (raw_w as i32 - ins.left - ins.right).max(1),
                (raw_h as i32 - ins.top).max(1),
            );
            let mon = win
                .current_monitor()
                .ok()
                .flatten()
                .or_else(|| win.primary_monitor().ok().flatten());
            if let Some(mon) = mon {
                let work = mon.work_area();
                let (wx, wy, ww, wh) = (
                    work.position.x,
                    work.position.y,
                    work.size.width as i32,
                    work.size.height as i32,
                );
                let live_ran = LINUX_LIVE_PREVIEW_RAN.swap(false, Ordering::AcqRel);
                if detected == "none" && !live_ran {
                    if let Some((cx, cy, _)) = input_hook::linux_hook::query_pointer_state() {
                        detected = detect_linux_edge_peek_after_drag(
                            cx, cy, win_x, win_y, win_w, win_h, wx, wy, ww, wh,
                        )
                        .to_string();
                    }
                }
                if let Some((sx_pet, sy_pet)) =
                    compute_edge_peek_snap_pos(&detected, win_y, win_w, win_h, wx, wy, ww, wh)
                {
                    let _ = win.set_position(PhysicalPosition::new(
                        sx_pet - ins.left,
                        sy_pet - ins.top,
                    ));
                }
            }
        }
    }

    if let Ok(mut g) = state.peek_edge.lock() {
        *g = detected.clone();
    }
    let _ = app.emit("kuro-peek-edge", detected.clone());
    detected
}

fn save_window_pos(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        if let Some((x, y, _, _)) = linux_window_client_rect(&win) {
            let ins = bubble_headroom::insets_phys(app);
            {
                let state = app.state::<AppState>();
                let mut s = state.settings.lock().unwrap();
                s.x = Some(x + ins.left);
                s.y = Some(y + ins.top);
                save_settings(&s);
            }
            if ins.is_active() {
                bubble_headroom::collapse(app);
            }
        }
    }
}

fn get_mcp_config() -> String {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "/usr/bin/KuroCat".to_string());
    serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "kurocat": {
                "command": exe,
                "args": ["--mcp"]
            }
        }
    }))
    .unwrap_or_default()
}

fn get_agent_hooks_config(app: &AppHandle) -> String {
    let state = app.state::<AppState>();
    let (port, lang) = {
        let s = state.settings.lock().unwrap();
        (if s.mcp_port == 0 { 27420 } else { s.mcp_port }, s.language.clone())
    };
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "/usr/bin/KuroCat".to_string());
    let claude_cmd = format!("\"{}\" --hook --source Claude", exe);
    let config_json = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "kurocat": {
                "command": exe,
                "args": ["--mcp"]
            }
        },
        "http_streamable_mcp_url": format!("http://127.0.0.1:{}/mcp", port),
        "http_hook_url": format!("http://127.0.0.1:{}/hook", port),
        "claude_code_hooks": {
            "target_file": "~/.claude/settings.json",
            "hooks": {
                "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": claude_cmd, "timeout": 3 }] }],
                "PreToolUse": [{ "matcher": ".*", "hooks": [{ "type": "command", "command": claude_cmd, "timeout": 3 }] }],
                "Stop": [{ "hooks": [{ "type": "command", "command": claude_cmd, "timeout": 3 }] }]
            }
        },
        "cursor_hooks_json": crate::companion_hooks::cursor_config(&exe),
        "antigravity_hooks_json": crate::companion_hooks::antigravity_config(&exe),
        "copilot_hooks_json": crate::companion_hooks::copilot_config(&exe)
    }))
    .unwrap_or_default();

    let resolved = crate::i18n::effective_locale(&lang);
    let chinese = resolved == "zh-CN" || resolved == "zh-TW";
    let upgrade = crate::companion_hooks::upgrade_instructions(chinese);
    if chinese {
        format!(
            "请帮我将 KuroCat 桌面宠物的任务状态联动接入当前 AI 客户端（优先使用原生 hooks，或通过 HTTP POST `http://127.0.0.1:{port}/hook` 发送 `working / waiting / error / done`）。\n\
             只配置当前客户端。用对应模板的 `target_file` 定位文件，只合并模板中的配置字段，保留已有项。\n\
             {upgrade}\n配置完成后发一条 `done` 通知验收。\n\n```json\n{config_json}\n```"
        )
    } else {
        format!(
            "Please configure live task-status sync for the KuroCat desktop pet in the current AI client using native hooks or POST `http://127.0.0.1:{port}/hook` with `working / waiting / error / done`.\n\
             Configure only the current client. Use its template's `target_file` to locate the file and merge only the configuration fields, preserving existing entries.\n\
             {upgrade}\nThen send a `done` test notification.\n\n```json\n{config_json}\n```"
        )
    }
}

pub fn shutdown_pet_windows() {
    obs::shutdown_obs_server();
}

pub fn quit_app(app: &AppHandle) {
    input_hook::set_hooks_paused(true);
    shutdown_pet_windows();
    let state = app.state::<AppState>();
    state.bridge.shutdown();
    state.win_mgr.destroy_all();
    crate::release_single_instance_lock();
    gtk_shell::quit_main_loop();
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(200));
        std::process::exit(0);
    });
}

fn reload_and_emit_all(app: &AppHandle) {
    let cats = all_cats();
    let disk_settings = load_settings();
    {
        let state = app.state::<AppState>();
        let mut s = state.settings.lock().unwrap();
        *s = disk_settings.clone();
    }
    tray::sync_tray_from_app(app);
    let _ = app.emit("kuro-cats", cats);
    let _ = app.emit("kuro-settings", disk_settings);
}

fn file_mtime(path: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

fn start_storage_watcher(app: AppHandle) {
    std::thread::Builder::new()
        .name("kuro-storage-watch".to_string())
        .spawn(move || {
            let c_path = cats_path();
            let s_path = config_path();
            let mut last_cats = file_mtime(&c_path);
            let mut last_settings = file_mtime(&s_path);
            loop {
                std::thread::sleep(Duration::from_millis(900));
                let cur_cats = file_mtime(&c_path);
                let cur_settings = file_mtime(&s_path);
                if cur_cats != last_cats || cur_settings != last_settings {
                    last_cats = cur_cats;
                    last_settings = cur_settings;
                    reload_and_emit_all(&app);
                }
            }
        })
        .ok();
}

fn is_over_interactive_silhouette(rx: f64, ry: f64, layout: &str, peek_edge: &str) -> (bool, bool) {
    if peek_edge == "left" {
        let dx = (rx - 0.16) / 0.28;
        let dy = (ry - 0.50) / 0.34;
        let over_cat = dx * dx + dy * dy <= 1.0;
        return (over_cat, over_cat);
    }
    if peek_edge == "right" {
        let dx = (rx - 0.84) / 0.28;
        let dy = (ry - 0.50) / 0.34;
        let over_cat = dx * dx + dy * dy <= 1.0;
        return (over_cat, over_cat);
    }
    let (cat_cx, cat_rx, tail_max_x, desk_min_x, desk_max_x, desk_max_y) = match layout {
        "108" => (0.51, 0.21, 0.85, 0.04, 0.96, 0.95),
        "98" => (0.495, 0.23, 0.875, 0.05, 0.96, 0.94),
        _ => (0.48, 0.25, 0.90, 0.06, 0.95, 0.94),
    };
    let dx = (rx - cat_cx) / cat_rx;
    let dy = (ry - 0.49) / 0.27;
    let in_cat_body = dx * dx + dy * dy <= 1.0;
    let in_tail = rx >= 0.64 && rx <= tail_max_x && ry >= 0.48 && ry <= 0.72;
    let over_cat = in_cat_body || in_tail;
    let in_desk = rx >= desk_min_x && rx <= desk_max_x && ry >= 0.65 && ry <= desk_max_y;
    (over_cat, over_cat || in_desk)
}

fn start_hit_test_loop(app: AppHandle) {
    std::thread::Builder::new()
        .name("kuro-kylin-hittest".to_string())
        .spawn(move || {
            let mut last_cursor: (i32, i32) = (i32::MIN, i32::MIN);
            let mut last_over_cat = false;
            let mut last_inside_pet = false;
            let mut last_alt_override = false;
            let mut last_effective_locked = false;
            let mut last_cursor_emit = Instant::now() - Duration::from_secs(1);
            let mut last_region_spec: Option<LinuxInputRegionSpec> = None;
            let mut sleep_ms: u64 = 25;

            loop {
                std::thread::sleep(Duration::from_millis(sleep_ms));
                let state = app.state::<AppState>();
                if state.paused_guard.load(Ordering::Relaxed) {
                    sleep_ms = 120;
                    continue;
                }
                let Some(win) = app.get_webview_window("main") else {
                    sleep_ms = 120;
                    continue;
                };
                if !win.is_visible().unwrap_or(false) {
                    sleep_ms = 120;
                    continue;
                }

                let sf = win.scale_factor().unwrap_or(1.0);
                let Some((win_x, win_y, raw_w, raw_h)) = linux_window_client_rect(&win) else {
                    continue;
                };
                let win_w = raw_w.max(1) as f64;
                let win_h = raw_h.max(1) as f64;
                let win_log_w = (win_w / sf).round().max(1.0) as i32;
                let win_log_h = (win_h / sf).round().max(1.0) as i32;

                let (locked, layout_str, scale, is_2d_stage) = {
                    let s = state.settings.lock().unwrap();
                    (
                        s.click_through_locked,
                        s.keyboard_layout.clone(),
                        s.scale,
                        s.render_mode == "2d" || s.cat_breed == "dafeiyu",
                    )
                };
                let layout_static: &'static str = match layout_str.as_str() {
                    "108" => "108",
                    "98" => "98",
                    "macbook" => "macbook",
                    _ => "65",
                };
                let peek_str = state
                    .peek_edge
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_else(|_| "none".to_string());
                let peek_static: &'static str = match peek_str.as_str() {
                    "left" => "left",
                    "right" => "right",
                    _ => "none",
                };
                let is_drag = state.dragging.load(Ordering::Acquire);
                let is_menu = state.menu_open.load(Ordering::Acquire);
                let is_banner = state.update_banner_open.load(Ordering::Acquire);
                let is_treat = state.treat_active.load(Ordering::Acquire);
                let picker_bounds = *state.tail_picker_bounds.lock().unwrap();

                let alt_override = locked && input_hook::linux_hook::is_alt_pressed();
                let effective_locked = locked && !alt_override;

                let ins_log = bubble_headroom::sanitize_log_insets_for_window(
                    bubble_headroom::insets_log(&app),
                    f64::from(win_log_w),
                    f64::from(win_log_h),
                );
                let top_offset_log = ins_log
                    .top
                    .round()
                    .clamp(0.0, f64::from((win_log_h - 1).max(0)))
                    as i32;
                let left_offset_log = ins_log
                    .left
                    .round()
                    .clamp(0.0, f64::from((win_log_w - 1).max(0)))
                    as i32;
                let right_offset_log = ins_log
                    .right
                    .round()
                    .clamp(0.0, f64::from((win_log_w - 1 - left_offset_log).max(0)))
                    as i32;
                let stage_log_w = (win_log_w - left_offset_log - right_offset_log).max(1);
                let stage_log_h = (win_log_h - top_offset_log).max(1);
                let shift_rect = |r: (i32, i32, i32, i32)| {
                    (r.0 + left_offset_log, r.1 + top_offset_log, r.2, r.3)
                };
                let picker_rects = picker_bounds.map(|b| {
                    [
                        shift_rect(crate::linux_webview::norm_box_to_logical_rect(
                            b.toolbar,
                            stage_log_w,
                            stage_log_h,
                        )),
                        shift_rect(crate::linux_webview::norm_box_to_logical_rect(
                            b.keyboard,
                            stage_log_w,
                            stage_log_h,
                        )),
                        shift_rect(crate::linux_webview::norm_box_to_logical_rect(
                            b.close_button,
                            stage_log_w,
                            stage_log_h,
                        )),
                    ]
                });

                let spec = LinuxInputRegionSpec {
                    win_log_w,
                    win_log_h,
                    full_capture: is_drag || is_treat,
                    locked: effective_locked && !is_treat,
                    layout: layout_static,
                    scale_millis: (scale.clamp(0.20, 1.50) * 1000.0).round() as u16,
                    peek_edge: peek_static,
                    banner_open: is_banner,
                    top_offset_log,
                    left_offset_log,
                    right_offset_log,
                    is_2d_stage,
                    picker_rects,
                };
                if last_region_spec.as_ref() != Some(&spec) {
                    let shape = build_linux_input_region_shape(&spec);
                    state.win_mgr.apply_input_region("main", &shape);
                    last_region_spec = Some(spec);
                }

                let Some((cx, cy, _)) = input_hook::linux_hook::query_pointer_state() else {
                    sleep_ms = 60;
                    continue;
                };

                let ins = bubble_headroom::sanitize_insets_for_window(
                    bubble_headroom::insets_phys(&app),
                    win_w,
                    win_h,
                );
                let pet_x = win_x + ins.left;
                let pet_y = win_y + ins.top;
                let stage_w = handover_stage::hit_width(
                    &app,
                    sf,
                    (win_w - f64::from(ins.left + ins.right)).max(1.0),
                );
                let stage_h = (win_h - f64::from(ins.top)).max(1.0);
                let rx = (cx - pet_x) as f64 / stage_w;
                let ry = (cy - pet_y) as f64 / stage_h;
                let inside = (0.0..=1.0).contains(&rx) && (0.0..=1.0).contains(&ry);

                let (bw, bh) = base_dimensions(layout_static);
                let stage_log_w_f = (stage_w / sf).max(1.0);
                let stage_log_h_f = (stage_h / sf).max(1.0);
                let (pet_rx, pet_ry) = if is_2d_stage {
                    let cur_scale = scale.clamp(0.20, 1.50);
                    let pet_w_frac = ((bw * cur_scale) / stage_log_w_f).clamp(0.05, 1.0);
                    let pet_h_frac = ((bh * cur_scale) / stage_log_h_f).clamp(0.05, 1.0);
                    let pet_x0 = 1.0 - pet_w_frac;
                    let pet_y0 = 1.0 - pet_h_frac;
                    ((rx - pet_x0) / pet_w_frac, (ry - pet_y0) / pet_h_frac)
                } else {
                    (rx, ry)
                };
                let inside_pet = (0.0..=1.0).contains(&pet_rx) && (0.0..=1.0).contains(&pet_ry);

                let (raw_over_cat, _) = if peek_static == "left" || peek_static == "right" {
                    if inside {
                        is_over_interactive_silhouette(rx, ry, layout_static, peek_static)
                    } else {
                        (false, false)
                    }
                } else if inside_pet {
                    is_over_interactive_silhouette(pet_rx, pet_ry, layout_static, peek_static)
                } else {
                    (false, false)
                };
                let over_cat = if effective_locked { false } else { raw_over_cat };

                let state_changed = over_cat != last_over_cat
                    || inside_pet != last_inside_pet
                    || alt_override != last_alt_override
                    || effective_locked != last_effective_locked;
                let cursor_moved = last_cursor.0 == i32::MIN
                    || (cx - last_cursor.0).abs() > 1
                    || (cy - last_cursor.1).abs() > 1;
                let game_now = game_detect::is_heavy_gpu_app_active();
                let min_emit_gap = if inside_pet {
                    Duration::from_millis(30)
                } else if game_now {
                    Duration::from_millis(65)
                } else {
                    Duration::from_millis(45)
                };

                if state_changed || (cursor_moved && last_cursor_emit.elapsed() >= min_emit_gap) {
                    last_cursor = (cx, cy);
                    last_over_cat = over_cat;
                    last_inside_pet = inside_pet;
                    last_alt_override = alt_override;
                    last_effective_locked = effective_locked;
                    last_cursor_emit = Instant::now();
                    let _ = app.emit(
                        "kuro-cursor",
                        WindowCursorInfo {
                            rel_x: pet_rx,
                            rel_y: pet_ry,
                            inside_window: inside_pet,
                            over_cat,
                            alt_override,
                        },
                    );
                }

                let near = (-0.15..=1.15).contains(&rx) && (-0.15..=1.15).contains(&ry);
                sleep_ms = if near || is_drag || is_menu || picker_bounds.is_some() || alt_override
                {
                    25
                } else if game_now {
                    65
                } else {
                    50
                };
            }
        })
        .ok();
}

pub fn dispatch_ipc_command(app: &AppHandle, label: &str, cmd: &str, args: Value) -> IpcReply {
    let json_ok = |v: Value| IpcReply::Json(v.to_string());
    let state = app.state::<AppState>();

    match cmd {
        "plugin:window|start_dragging" => {
            let target = args
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or(label);
            if let Some(w) = app.get_webview_window(target) {
                let _ = w.start_dragging();
            }
            json_ok(Value::Null)
        }
        "plugin:window|close" => {
            let target = args
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or(label);
            if target == "live" {
                close_live_capture_window(app);
            } else if target == "menu" {
                close_context_menu(app);
            } else if target == "main" {
                quit_app(app);
            }
            json_ok(Value::Null)
        }
        "plugin:event|emit" => {
            if let Some(ev) = args.get("event").and_then(|v| v.as_str()) {
                let payload = args.get("payload").cloned().unwrap_or(Value::Null);
                let _ = app.emit(ev, payload);
            }
            json_ok(Value::Null)
        }
        "plugin:event|emit_to" => {
            if let Some(ev) = args.get("event").and_then(|v| v.as_str()) {
                let payload = args.get("payload").cloned().unwrap_or(Value::Null);
                if let Some(target_label) = args
                    .get("target")
                    .and_then(|t| t.get("label").or_else(|| t.as_str().map(|_| t)))
                    .and_then(|v| v.as_str())
                {
                    let _ = app.emit_to(target_label, ev, payload);
                } else {
                    let _ = app.emit(ev, payload);
                }
            }
            json_ok(Value::Null)
        }

        // Core KuroCat commands
        "get_settings" => {
            let s = state.settings.lock().unwrap().clone();
            IpcReply::Json(serde_json::to_string(&s).unwrap_or_else(|_| "{}".into()))
        }
        "get_cats" => {
            let cats = all_cats();
            IpcReply::Json(serde_json::to_string(&cats).unwrap_or_else(|_| "[]".into()))
        }
        "get_app_version" => json_ok(json!(updater::CURRENT_VERSION)),
        "get_resolved_locale" => json_ok(json!(crate::i18n::detect_system_locale())),
        "get_admin_status" => IpcReply::Json(
            serde_json::to_string(&AdminStatus {
                supported: false,
                elevated: false,
                mac_input_diag: false,
            })
            .unwrap_or_else(|_| "{}".into()),
        ),
        "get_pet_runtime_status" => {
            let status = current_pet_runtime_status(app);
            IpcReply::Json(serde_json::to_string(&status).unwrap_or_else(|_| "{}".into()))
        }
        "set_pet_visible_from_menu" => {
            let visible = args
                .get("visible")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            if visible {
                if state.paused_guard.load(Ordering::SeqCst) {
                    tray::set_pause_guard(app, false);
                }
                let updated = {
                    let mut s = state.settings.lock().unwrap();
                    if s.obs_hide_pet || s.live_hide_pet {
                        s.obs_hide_pet = false;
                        s.live_hide_pet = false;
                        save_settings(&s);
                        Some(s.clone())
                    } else {
                        None
                    }
                };
                if let Some(updated) = updated {
                    tray::sync_tray_from_app(app);
                    let _ = app.emit("kuro-settings", updated);
                }
                set_pet_visible(app, true);
            } else {
                set_pet_visible(app, false);
            }
            let status = current_pet_runtime_status(app);
            IpcReply::Json(serde_json::to_string(&status).unwrap_or_else(|_| "{}".into()))
        }
        "toggle_pause_guard_from_menu" => {
            let _ = tray::toggle_pause_guard(app);
            let status = current_pet_runtime_status(app);
            IpcReply::Json(serde_json::to_string(&status).unwrap_or_else(|_| "{}".into()))
        }
        "get_display_selector_state" | "select_display_from_menu" => json_ok(json!({
            "supported": false,
            "selectedId": Value::Null,
            "displays": []
        })),
        "trackpad_unavailable" => json_ok(json!(true)),
        "is_win7_ulw_mode" => json_ok(json!(false)),
        "trim_idle_memory" | "win7_present_frame" | "win7_sync_overlay" | "restart_as_admin"
        | "diagnose_macos_input" => json_ok(Value::Null),
        "get_game_active" => json_ok(json!(game_detect::is_game_active())),
        "get_gpu_eco_active" => json_ok(json!(game_detect::is_heavy_gpu_app_active())),
        "get_tablet_active" => json_ok(json!(game_detect::is_tablet_active())),
        "get_gamepad_active" => json_ok(json!(gamepad::is_gamepad_active())),
        "get_pause_hotkey_status" => json_ok(json!(input_hook::pause_hotkey_status())),
        "get_mcp_config" => json_ok(json!(get_mcp_config())),
        "get_agent_hooks_config" => json_ok(json!(get_agent_hooks_config(app))),
        "get_obs_url" => {
            let port = state.settings.lock().unwrap().obs_port;
            json_ok(json!(obs::obs_url(port)))
        }
        "load_local_whale_avatar" => {
            let resp = tauri::async_runtime::block_on(obs::load_local_whale_avatar(app.clone()));
            IpcReply::Binary(resp.into_bytes())
        }
        "update_settings" => {
            let raw_patch = args.get("patch").cloned().unwrap_or(Value::Null);
            match serde_json::from_value::<AppSettings>(raw_patch) {
                Ok(patch) => {
                    let updated = update_settings(app, patch);
                    IpcReply::Json(serde_json::to_string(&updated).unwrap_or_else(|_| "{}".into()))
                }
                Err(e) => IpcReply::Error(format!("Invalid settings payload: {}", e)),
            }
        }
        "set_autostart_mode" => {
            let autostart = args
                .get("autostart")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut patch = state.settings.lock().unwrap().clone();
            if let Err(e) = set_windows_autostart(autostart) {
                return IpcReply::Error(e);
            }
            patch.autostart = autostart;
            patch.autostart_admin = false;
            let _ = try_save_settings(&patch);
            let updated = update_settings(app, patch);
            IpcReply::Json(serde_json::to_string(&updated).unwrap_or_else(|_| "{}".into()))
        }
        "open_context_menu" => match open_context_menu(app) {
            Ok(()) => json_ok(Value::Null),
            Err(e) => IpcReply::Error(e),
        },
        "close_context_menu" => {
            close_context_menu(app);
            json_ok(Value::Null)
        }
        "close_live_capture_window" => {
            close_live_capture_window(app);
            json_ok(Value::Null)
        }
        "open_tail_picker_from_menu" => {
            close_context_menu(app);
            set_pet_visible(app, true);
            let _ = app.emit("kuro-open-tail-picker", ());
            json_ok(Value::Null)
        }
        "start_treat_feed_from_menu" => {
            let flavor = args
                .get("flavor")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            trigger_treat_feed_internal(app, flavor);
            json_ok(Value::Null)
        }
        "set_treat_active" => {
            let active = args
                .get("active")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            state.treat_active.store(active, Ordering::Relaxed);
            json_ok(Value::Null)
        }
        "record_treat_fed" => {
            let flavor = args
                .get("flavor")
                .and_then(|v| v.as_str())
                .map(config::normalize_treat_flavor);
            let updated = {
                let mut s = state.settings.lock().unwrap();
                s.treat_fed_count = s.treat_fed_count.saturating_add(1);
                if let Some(fl) = flavor {
                    s.treat_flavor = fl;
                }
                save_settings(&s);
                s.clone()
            };
            let _ = app.emit("kuro-settings", updated.clone());
            IpcReply::Json(serde_json::to_string(&updated).unwrap_or_else(|_| "{}".into()))
        }
        "preview_scale" => {
            if let Some(scale) = args.get("scale").and_then(|v| v.as_f64()) {
                let clamped = scale.clamp(0.20, 1.50);
                let _ = app.emit("kuro-scale-preview", clamped);
            }
            json_ok(Value::Null)
        }
        "preview_opacity" => {
            if let Some(op) = args.get("opacity").and_then(|v| v.as_f64()) {
                let clamped = config::normalize_opacity(op);
                let _ = app.emit("kuro-opacity-preview", clamped);
            }
            json_ok(Value::Null)
        }
        "preview_sound_volume" => {
            let vol = args
                .get("volume")
                .and_then(|v| v.as_f64())
                .map(config::normalize_sound_volume)
                .unwrap_or(1.0);
            let muted = args.get("muted").and_then(|v| v.as_bool()).unwrap_or(false);
            let _ = app.emit(
                "kuro-volume-preview",
                json!({ "volume": vol, "muted": muted }),
            );
            json_ok(Value::Null)
        }
        "broadcast_pet_interaction" => {
            let payload = args.get("payload").cloned().unwrap_or(Value::Null);
            let exclude_main = args
                .get("excludeMain")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            obs::broadcast_pet_interaction(&payload);
            if exclude_main {
                if let Some(live) = app.get_webview_window("live") {
                    let _ = live.emit("kuro-pet-interaction", &payload);
                }
            } else {
                let _ = app.emit("kuro-pet-interaction", &payload);
            }
            json_ok(Value::Null)
        }
        "trigger_pet_emotion" => {
            let emotion = args
                .get("emotion")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let clean = match emotion.as_str() {
                "happy" | "pet" => "happy",
                "angry" | "cross" => "angry",
                "boop" | "sneeze" => "boop",
                "chin" | "heart" | "hearts" => "chin",
                "dizzy" => "dizzy",
                "sleep" | "nap" => "sleep",
                "curious" => "curious",
                "wake" | "reset" => "wake",
                _ => return json_ok(Value::Null),
            };
            let payload = json!({
                "kind": "emotion",
                "emotion": clean,
                "source": "menu",
            });
            obs::broadcast_pet_interaction(&payload);
            let _ = app.emit("kuro-pet-interaction", payload);
            json_ok(Value::Null)
        }
        "set_menu_open" => {
            let open = args.get("open").and_then(|v| v.as_bool()).unwrap_or(false);
            state.menu_open.store(open, Ordering::Relaxed);
            json_ok(Value::Null)
        }
        "set_tail_picker_bounds" => {
            let bounds = args
                .get("bounds")
                .cloned()
                .and_then(|v| serde_json::from_value::<Option<TailPickerBounds>>(v).ok())
                .flatten();
            *state.tail_picker_bounds.lock().unwrap() = bounds;
            json_ok(Value::Null)
        }
        "save_tail_picker_selection" => {
            let key_ids: Vec<String> = args
                .get("keyIds")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let mut updated = {
                let s = state.settings.lock().unwrap();
                s.clone()
            };
            updated.tail_key_mode = "custom".to_string();
            updated.tail_key_ids = normalize_tail_key_ids(&key_ids);
            if let Err(error) = try_save_settings(&updated) {
                return IpcReply::Error(format!("保存自定义尾巴按键失败: {error}"));
            }
            {
                let mut s = state.settings.lock().unwrap();
                s.tail_key_mode = updated.tail_key_mode.clone();
                s.tail_key_ids = updated.tail_key_ids.clone();
                updated = s.clone();
            }
            tray::sync_tray_from_app(app);
            let _ = app.emit("kuro-settings", updated.clone());
            IpcReply::Json(serde_json::to_string(&updated).unwrap_or_else(|_| "{}".into()))
        }
        "set_dragging" => {
            let dragging = args
                .get("dragging")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if dragging {
                handover_stage::cancel(app);
                close_context_menu(app);
            }
            state.dragging.store(dragging, Ordering::Release);
            json_ok(Value::Null)
        }
        "set_peek_edge" => {
            handover_stage::cancel(app);
            let raw = args.get("edge").and_then(|v| v.as_str()).unwrap_or("none");
            let clean = match raw {
                "left" => "left",
                "right" => "right",
                _ => "none",
            };
            if let Ok(mut g) = state.peek_preview_edge.lock() {
                *g = "none".to_string();
            }
            if let Ok(mut g) = state.peek_edge.lock() {
                *g = clean.to_string();
            }
            let _ = app.emit("kuro-peek-preview", "none");
            let _ = app.emit("kuro-peek-edge", clean);
            json_ok(Value::Null)
        }
        "start_pet_drag" => {
            handover_stage::cancel(app);
            json_ok(json!(false))
        }
        "wait_linux_drag_end" => json_ok(json!(wait_linux_drag_end(app))),
        "sync_peek_edge_after_drag" => json_ok(json!(finalize_peek_edge_for_app(app))),
        "save_window_pos" => {
            save_window_pos(app);
            json_ok(Value::Null)
        }
        "reset_position" => {
            reset_window_position(app);
            json_ok(Value::Null)
        }
        "create_desktop_shortcut" => match config::create_desktop_shortcut() {
            Ok(msg) => json_ok(json!(msg)),
            Err(e) => IpcReply::Error(e),
        },
        "set_update_banner_open" => {
            let open = args.get("open").and_then(|v| v.as_bool()).unwrap_or(false);
            state.update_banner_open.store(open, Ordering::Relaxed);
            json_ok(Value::Null)
        }
        "get_cached_update_info" => {
            let info = updater::get_cached_update_info();
            IpcReply::Json(serde_json::to_string(&info).unwrap_or_else(|_| "null".into()))
        }
        "check_for_update" => match updater::check_latest_update() {
            Ok(info) => IpcReply::Json(serde_json::to_string(&info).unwrap_or_else(|_| "{}".into())),
            Err(e) => IpcReply::Error(e),
        },
        "install_update" => {
            let raw = args.get("info").cloned().unwrap_or(Value::Null);
            match serde_json::from_value::<updater::UpdateInfo>(raw) {
                Ok(info) => match updater::perform_update_install(app, info) {
                    Ok(()) => json_ok(Value::Null),
                    Err(e) => IpcReply::Error(e),
                },
                Err(e) => IpcReply::Error(format!("Invalid UpdateInfo: {}", e)),
            }
        }
        "open_release_page" => {
            if let Some(url) = args.get("url").and_then(|v| v.as_str()) {
                updater::open_url_in_browser(url);
            }
            json_ok(Value::Null)
        }
        "begin_handover_stage" => {
            let stage_id = args.get("stageId").and_then(|v| v.as_u64()).unwrap_or(0);
            match tauri::async_runtime::block_on(handover_stage::begin_handover_stage(
                app.clone(),
                stage_id,
            )) {
                Ok(b) => IpcReply::Json(serde_json::to_string(&b).unwrap_or_else(|_| "{}".into())),
                Err(e) => IpcReply::Error(e),
            }
        }
        "end_handover_stage" => {
            let stage_id = args.get("stageId").and_then(|v| v.as_u64()).unwrap_or(0);
            match tauri::async_runtime::block_on(handover_stage::end_handover_stage(
                app.clone(),
                stage_id,
            )) {
                Ok(()) => json_ok(Value::Null),
                Err(e) => IpcReply::Error(e),
            }
        }
        "set_agent_bubble_headroom" => {
            let requested_log = args
                .get("requestedLog")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let requested_horiz_log = args.get("requestedHorizLog").and_then(|v| v.as_f64());
            let expected_epoch = args.get("expectedEpoch").and_then(|v| v.as_u64());
            match tauri::async_runtime::block_on(bubble_headroom::set_agent_bubble_headroom(
                app.clone(),
                requested_log,
                requested_horiz_log,
                expected_epoch,
            )) {
                Ok(insets) => {
                    IpcReply::Json(serde_json::to_string(&insets).unwrap_or_else(|_| "{}".into()))
                }
                Err(e) => IpcReply::Error(e),
            }
        }
        "quit_app" => {
            quit_app(app);
            json_ok(Value::Null)
        }
        _ => {
            eprintln!("[kurocat-kylin] unhandled IPC command: {}", cmd);
            IpcReply::Error(format!("unhandled IPC command: {}", cmd))
        }
    }
}

pub fn handle_window_event(app: &AppHandle, label: &str, kind: i32) -> bool {
    match (label, kind) {
        ("menu", gtk_shell::WIN_EVENT_FOCUS_OUT) => {
            let state = app.state::<AppState>();
            let elapsed = state.menu_opened_at.lock().unwrap().elapsed();
            if state.menu_open.load(Ordering::Acquire) && elapsed >= Duration::from_millis(360) {
                close_context_menu(app);
            }
            false
        }
        ("menu", gtk_shell::WIN_EVENT_CLOSE_REQUESTED) => {
            close_context_menu(app);
            true
        }
        ("live", gtk_shell::WIN_EVENT_CLOSE_REQUESTED) => {
            close_live_capture_window(app);
            true
        }
        ("main", gtk_shell::WIN_EVENT_CLOSE_REQUESTED) => {
            quit_app(app);
            true
        }
        _ => false,
    }
}

pub fn run_kylin_app() -> Result<(), String> {
    let app = AppHandle::new();
    let app_for_win_ev = app.clone();
    let app_for_tray = app.clone();

    gtk_shell::init_gtk(
        move |label, kind| handle_window_event(&app_for_win_ev, label, kind),
        move |item_id| tray::handle_tray_action(&app_for_tray, item_id),
    )?;
    handover_stage::init_main_thread();
    bubble_headroom::init_main_thread();

    let (maj, min, mic) = gtk_shell::webkit_version();
    eprintln!(
        "[kurocat-kylin] GTK3 + WebKitGTK-4.0 initialized (WebKit {}.{}.{})",
        maj, min, mic
    );

    let win_mgr = Arc::new(GtkWindowManager::new());
    app.set_window_driver(win_mgr.clone());
    app.set_asset_lookup(crate::assets::load_dist_asset);
    app.set_main_thread_runner(|task| gtk_shell::dispatch_main_async(task));
    let app_for_exit = app.clone();
    app.set_exit_hook(move |_code| quit_app(&app_for_exit));

    let app_for_ipc = app.clone();
    let bridge = BridgeServer::start(Arc::new(move |label, cmd, args| {
        dispatch_ipc_command(&app_for_ipc, label, cmd, args)
    }))?;
    eprintln!(
        "[kurocat-kylin] local bridge listening on http://127.0.0.1:{}",
        bridge.port()
    );

    let bridge_for_emit = bridge.clone();
    app.set_emit_hook(move |target, event, payload_json| {
        bridge_for_emit.broadcast_event(target, event, payload_json);
    });

    let initial_settings = load_settings();
    let (_, icon_png) = crate::assets::materialize_tray_icons();
    let icon_path = icon_png.to_string_lossy().into_owned();

    let settings_arc = Arc::new(Mutex::new(initial_settings.clone()));
    let mcp_enabled_arc = Arc::new(AtomicBool::new(initial_settings.mcp_enabled));
    let paused_arc = Arc::new(AtomicBool::new(false));

    app.manage(HandoverStage::default());
    app.manage(BubbleHeadroom::default());
    app.manage(AppState {
        settings: settings_arc.clone(),
        menu_open: Arc::new(AtomicBool::new(false)),
        menu_anchor_tray: Arc::new(AtomicBool::new(false)),
        tail_picker_bounds: Arc::new(Mutex::new(None)),
        menu_creating: Arc::new(AtomicBool::new(false)),
        live_creating: Arc::new(AtomicBool::new(false)),
        menu_close_gen: Arc::new(AtomicU64::new(0)),
        menu_opened_at: Arc::new(Mutex::new(Instant::now())),
        dragging: Arc::new(AtomicBool::new(false)),
        mcp_enabled: mcp_enabled_arc.clone(),
        update_banner_open: Arc::new(AtomicBool::new(false)),
        treat_active: Arc::new(AtomicBool::new(false)),
        paused_guard: paused_arc.clone(),
        peek_edge: Arc::new(Mutex::new("none".to_string())),
        peek_preview_edge: Arc::new(Mutex::new("none".to_string())),
        bridge: bridge.clone(),
        win_mgr: win_mgr.clone(),
        icon_path: icon_path.clone(),
    });

    // Create the main transparent frameless pet window
    let (lw, lh) = window_dimensions(&initial_settings.keyboard_layout, initial_settings.scale);
    let initial_visible = !should_hide_desktop_pet(&initial_settings);
    win_mgr
        .create_window(WindowCreateOptions {
            label: "main".to_string(),
            title: "KuroCat".to_string(),
            url: bridge.page_url("index.html"),
            init_script: bridge.build_init_script("main"),
            icon_path,
            width: lw.round() as i32,
            height: lh.round() as i32,
            decorated: false,
            resizable: true,
            transparent: true,
            always_on_top: initial_settings.always_on_top,
            skip_taskbar: true,
            accept_focus: false,
            initial_visible,
        })
        .map_err(|e| e.to_string())?;

    if let Some(main_win) = app.get_webview_window("main") {
        let sf = main_win.scale_factor().unwrap_or(1.0);
        let pw = (lw * sf).round() as i32;
        let ph = (lh * sf).round() as i32;
        let (tx, ty) = match (initial_settings.x, initial_settings.y) {
            (Some(x), Some(y)) => (x, y),
            _ => default_bottom_right_position(&app, pw, ph),
        };
        let _ = main_win.set_position(PhysicalPosition::new(tx, ty));
    }

    tray::setup_tray(&app, &initial_settings);

    // Start shared Linux native background watchers
    input_hook::set_expression_hotkeys_enabled(initial_settings.expression_hotkeys);
    input_hook::set_pause_hotkey(&initial_settings.pause_hotkey);
    input_hook::start_global_hooks(app.clone());
    privacy::start_password_privacy_watcher(app.clone(), settings_arc.clone(), paused_arc.clone());
    game_detect::start_game_detection_watcher(app.clone(), settings_arc, paused_arc.clone());
    gamepad::start_gamepad_watcher(app.clone(), paused_arc);
    start_hit_test_loop(app.clone());
    start_storage_watcher(app.clone());
    updater::start_background_update_checker(app.clone());

    // Start local HTTP MCP + Hook server
    let http_handle = app.clone();
    let agent_handle = app.clone();
    let mcp_port = if initial_settings.mcp_port == 0 {
        27420
    } else {
        initial_settings.mcp_port
    };
    if initial_settings.mcp_enabled {
        let _ = mcp::ensure_dsh_bridge_plugin(mcp_port);
    }
    mcp::start_http_mcp_server(
        mcp_port,
        mcp_enabled_arc,
        move || reload_and_emit_all(&http_handle),
        move |ev| {
            let _ = agent_handle.emit("kuro-agent-event", &ev);
            if let Ok(raw) = serde_json::to_string(&ev) {
                obs::broadcast_raw("agentEvent", &raw);
            }
        },
    );

    // Forward state broadcasts to OBS SSE clients
    app.listen("kuro-settings", |ev| {
        obs::broadcast_raw("settings", ev.payload());
    });
    app.listen("kuro-cats", |ev| {
        obs::broadcast_raw("cats", ev.payload());
    });
    app.listen("kuro-privacy", |ev| {
        obs::set_privacy_active(ev.payload().trim() == "true");
    });
    app.listen("kuro-game-active", |ev| {
        let raw = ev.payload();
        let active = serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|v| v.get("active").and_then(|a| a.as_bool()))
            .unwrap_or(false);
        obs::set_game_active(active, raw);
    });
    app.listen("kuro-tablet-active", |ev| {
        let raw = ev.payload();
        let active = serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|v| v.get("active").and_then(|a| a.as_bool()))
            .unwrap_or(false);
        obs::set_tablet_active(active, raw);
    });
    app.listen("kuro-gamepad", |ev| {
        let raw = ev.payload();
        let active = serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|v| v.get("active").and_then(|a| a.as_bool()))
            .unwrap_or(false);
        obs::set_gamepad_state(active, raw);
    });

    obs::sync_obs_server(&app, initial_settings.obs_enabled, initial_settings.obs_port);
    if initial_settings.live_capture_enabled {
        sync_live_capture_window(&app, true, &initial_settings.keyboard_layout);
    }

    // Enter GTK3 main loop (blocks until quit_app)
    gtk_shell::run_main_loop();
    Ok(())
}

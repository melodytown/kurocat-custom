use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSApplication, NSApplicationDidChangeScreenParametersNotification, NSEvent,
    NSNormalWindowLevel, NSScreen, NSStatusWindowLevel, NSWindow,
    NSWindowCollectionBehavior as Behavior,
};
use objc2_core_foundation::{CFRetained, CFUUID};
use objc2_foundation::{
    NSNotification, NSNotificationCenter, NSNumber, NSOperationQueue, NSPoint, NSRect, NSSize,
    NSString,
};
use tauri::menu::{CheckMenuItem, Submenu};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

use crate::config::save_settings;
use crate::AppState;

const DISPLAY_ITEM_PREFIX: &str = "mac_display:";
const FREE_PLACEMENT_ITEM: &str = "mac_display_free";

#[link(name = "ColorSync", kind = "framework")]
extern "C" {
    fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> Option<NonNull<CFUUID>>;
}

struct Display {
    id: String,
    name: String,
    visible_frame: NSRect,
}

struct DisplayMenu(Submenu<tauri::Wry>);

fn displays(mtm: MainThreadMarker) -> Vec<Display> {
    // AppKit returns the primary display first.
    NSScreen::screens(mtm)
        .iter()
        .filter_map(|screen| {
            let number = screen
                .deviceDescription()
                .objectForKey(&NSString::from_str("NSScreenNumber"))?
                .downcast::<NSNumber>()
                .ok()?
                .unsignedIntValue();
            let id = unsafe { CGDisplayCreateUUIDFromDisplayID(number) }
                .map(|uuid| unsafe { CFRetained::from_raw(uuid) })
                .and_then(|uuid| CFUUID::new_string(None, Some(&uuid)))
                .map(|uuid| uuid.to_string())
                .unwrap_or_else(|| number.to_string());
            Some(Display {
                id,
                name: screen.localizedName().to_string(),
                visible_frame: screen.visibleFrame(),
            })
        })
        .collect()
}

fn target_display<'a>(displays: &'a [Display], preferred: Option<&str>) -> Option<&'a Display> {
    preferred
        .and_then(|id| displays.iter().find(|display| display.id == id))
        .or_else(|| displays.first())
}

fn with_native_window<T>(
    window: &WebviewWindow,
    action: impl FnOnce(MainThreadMarker, &NSWindow) -> T,
) -> Option<T> {
    let mtm = MainThreadMarker::new()?;
    let native = window.ns_window().ok()?.cast::<NSWindow>();
    // Tauri owns the NSWindow, and the reference stays on the main thread for this call.
    let native = unsafe { native.as_ref()? };
    Some(action(mtm, native))
}

fn run_on_main_sync<T: Send + 'static>(
    app: &AppHandle,
    f: impl FnOnce(MainThreadMarker) -> T + Send + 'static,
) -> Option<T> {
    if let Some(mtm) = MainThreadMarker::new() {
        return Some(f(mtm));
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    if app
        .run_on_main_thread(move || {
            if let Some(mtm) = MainThreadMarker::new() {
                let _ = tx.send(f(mtm));
            }
        })
        .is_err()
    {
        return None;
    }
    rx.recv_timeout(Duration::from_millis(500)).ok()
}

fn screen_metrics_for_point(
    mtm: MainThreadMarker,
    px: f64,
    py: f64,
) -> Option<(NSRect, NSRect, f64)> {
    let screens = NSScreen::screens(mtm);
    let matched = screens
        .iter()
        .find(|s| {
            let f = s.frame();
            px >= f.origin.x
                && px < f.origin.x + f.size.width
                && py >= f.origin.y
                && py < f.origin.y + f.size.height
        })
        .or_else(|| {
            screens.iter().find(|s| {
                let f = s.frame();
                px >= f.origin.x
                    && px <= f.origin.x + f.size.width
                    && py >= f.origin.y
                    && py <= f.origin.y + f.size.height
            })
        })
        .or_else(|| {
            screens.iter().min_by(|a, b| {
                let fa = a.frame();
                let fb = b.frame();
                let da = (px - (fa.origin.x + fa.size.width * 0.5))
                    .hypot(py - (fa.origin.y + fa.size.height * 0.5));
                let db = (px - (fb.origin.x + fb.size.width * 0.5))
                    .hypot(py - (fb.origin.y + fb.size.height * 0.5));
                da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
            })
        })
        .or_else(|| screens.firstObject())?;
    Some((
        matched.frame(),
        matched.visibleFrame(),
        matched.backingScaleFactor().max(1.0),
    ))
}

fn bottom_right_frame(visible: NSRect, size: NSSize) -> NSRect {
    const RIGHT_MARGIN: f64 = 28.0;
    const BOTTOM_MARGIN: f64 = 16.0;
    NSRect::new(
        NSPoint::new(
            (visible.origin.x + visible.size.width - size.width - RIGHT_MARGIN)
                .max(visible.origin.x),
            visible.origin.y + BOTTOM_MARGIN,
        ),
        size,
    )
}

pub fn place(window: &WebviewWindow, preferred: Option<&str>) -> bool {
    crate::bubble_headroom::collapse_for_resize_on_main_thread(window.app_handle());
    let placed = with_native_window(window, |mtm, native| {
        let connected = displays(mtm);
        let Some(display) = target_display(&connected, preferred) else {
            return false;
        };
        native
            .setFrameOrigin(bottom_right_frame(display.visible_frame, native.frame().size).origin);
        crate::invalidate_macos_window_geom_cache();
        true
    })
    .unwrap_or(false);
    crate::bubble_headroom::notify_resize_settled(window.app_handle());
    placed
}

/// Atomically adjusts top/left/right bubble aprons in AppKit Y-up coordinates while locking
/// `frame.origin.y` (the visual bottom of the pet) and the pet's visual X anchor so the cat
/// never shifts on screen.
pub fn set_window_bubble_insets(
    window: &WebviewWindow,
    current_log: (f64, f64, f64),
    requested_top_log: f64,
    requested_horiz_log: f64,
) -> Option<(f64, f64, f64)> {
    with_native_window(window, |mtm, native| {
        let mut frame = native.frame();
        let safe_cur = crate::bubble_headroom::sanitize_log_insets_for_window(
            crate::bubble_headroom::BubbleInsetsLog {
                top: current_log.0,
                left: current_log.1,
                right: current_log.2,
                epoch: 0,
                stale: false,
            },
            frame.size.width,
            frame.size.height,
        );
        let (cur_top, cur_left, cur_right) = (safe_cur.top, safe_cur.left, safe_cur.right);
        let base_x = frame.origin.x + cur_left;
        let base_w = (frame.size.width - cur_left - cur_right).max(1.0);
        let base_h = (frame.size.height - cur_top).max(1.0);

        let vis_opt = native
            .screen()
            .or_else(|| NSScreen::screens(mtm).firstObject())
            .map(|screen| screen.visibleFrame());

        let (max_up, avail_left, avail_right) = if let Some(vis) = vis_opt {
            (
                ((vis.origin.y + vis.size.height) - (frame.origin.y + base_h)).max(0.0),
                (base_x - vis.origin.x).max(0.0),
                ((vis.origin.x + vis.size.width) - (base_x + base_w)).max(0.0),
            )
        } else {
            (0.0, 0.0, 0.0)
        };

        let target_top = requested_top_log.clamp(0.0, max_up).round();
        let total_horiz = requested_horiz_log
            .max(0.0)
            .min(avail_left + avail_right)
            .round();
        let (target_left, target_right) = if total_horiz <= 0.0 {
            (0.0, 0.0)
        } else {
            let ideal_left = (total_horiz * 0.5).floor();
            let ideal_right = total_horiz - ideal_left;
            if ideal_left > avail_left {
                let l = avail_left.floor();
                let r = (total_horiz - l).min(avail_right.floor()).max(0.0);
                (l, r)
            } else if ideal_right > avail_right {
                let r = avail_right.floor();
                let l = (total_horiz - r).min(avail_left.floor()).max(0.0);
                (l, r)
            } else {
                (ideal_left, ideal_right)
            }
        };

        if (target_top - current_log.0).abs() < 0.5
            && (target_left - current_log.1).abs() < 0.5
            && (target_right - current_log.2).abs() < 0.5
            && (cur_top - current_log.0).abs() < 0.5
            && (cur_left - current_log.1).abs() < 0.5
            && (cur_right - current_log.2).abs() < 0.5
        {
            return (cur_top, cur_left, cur_right);
        }

        let target_w = base_w + target_left + target_right;
        let target_h = base_h + target_top;
        frame.origin.x = base_x - target_left;
        frame.size.width = target_w;
        frame.size.height = target_h;
        native.setFrame_display(frame, true);
        crate::invalidate_macos_window_geom_cache();

        if target_top <= 0.0 && target_left <= 0.0 && target_right <= 0.0 {
            return (0.0, 0.0, 0.0);
        }
        // Read back the actual AppKit frame so OS min-size or screen-edge clamping never
        // desyncs stored insets from real window bounds.
        let actual = native.frame();
        if (actual.size.width - target_w).abs() < 0.5 && (actual.size.height - target_h).abs() < 0.5
        {
            (target_top, target_left, target_right)
        } else {
            let extra_w = (actual.size.width - base_w).max(0.0);
            let extra_h = (actual.size.height - base_h).max(0.0);
            let left = (base_x - actual.origin.x).clamp(0.0, extra_w);
            let right = (extra_w - left).max(0.0);
            let top = extra_h;
            let safe_actual = crate::bubble_headroom::sanitize_log_insets_for_window(
                crate::bubble_headroom::BubbleInsetsLog {
                    top,
                    left,
                    right,
                    epoch: 0,
                    stale: false,
                },
                actual.size.width,
                actual.size.height,
            );
            (safe_actual.top, safe_actual.left, safe_actual.right)
        }
    })
}

pub fn resize_pinned(window: &WebviewWindow, width: f64, height: f64) {
    let window = window.clone();
    let _ = window.clone().run_on_main_thread(move || {
        crate::bubble_headroom::collapse_for_resize_on_main_thread(window.app_handle());
        let preferred = window
            .state::<AppState>()
            .settings
            .lock()
            .unwrap()
            .display_id
            .clone();
        let _ = with_native_window(&window, |mtm, native| {
            let size = NSSize::new(width, height);
            let mut frame = native.frame();
            let connected = displays(mtm);
            if let Some(display) = preferred
                .as_deref()
                .and_then(|id| target_display(&connected, Some(id)))
            {
                frame = bottom_right_frame(display.visible_frame, size);
            } else {
                frame.origin.x += frame.size.width - size.width;
                frame.size = size;
            }
            native.setFrame_display(frame, true);
            crate::invalidate_macos_window_geom_cache();
        });
        crate::bubble_headroom::notify_resize_settled(window.app_handle());
    });
}

pub fn is_at_display_corner(window: &WebviewWindow, preferred: &str) -> bool {
    let raw_ins = crate::bubble_headroom::insets_log(window.app_handle());
    with_native_window(window, |mtm, native| {
        let connected = displays(mtm);
        let Some(display) = target_display(&connected, Some(preferred)) else {
            return true;
        };
        let frame = native.frame();
        let ins = crate::bubble_headroom::sanitize_log_insets_for_window(
            raw_ins,
            frame.size.width,
            frame.size.height,
        );
        let pet_size = NSSize::new(
            (frame.size.width - ins.left - ins.right).max(1.0),
            (frame.size.height - ins.top).max(1.0),
        );
        let pet_origin_x = frame.origin.x + ins.left;
        let expected = bottom_right_frame(display.visible_frame, pet_size).origin;
        (pet_origin_x - expected.x).abs() <= 1.0 && (frame.origin.y - expected.y).abs() <= 1.0
    })
    .unwrap_or(true)
}

pub fn configure_fullscreen(window: &WebviewWindow, always_on_top: bool, yield_on_fullscreen: bool) {
    let window = window.clone();
    let _ = window.clone().run_on_main_thread(move || {
        let _ = with_native_window(&window, |_, native| {
            let mut behavior = native.collectionBehavior();
            behavior.remove(Behavior::MoveToActiveSpace | Behavior::Managed | Behavior::Transient);
            behavior.insert(Behavior::CanJoinAllSpaces | Behavior::Stationary);
            behavior.remove(
                Behavior::FullScreenPrimary
                    | Behavior::FullScreenAuxiliary
                    | Behavior::FullScreenNone,
            );

            if yield_on_fullscreen {
                if objc2::available!(macos = 13.0) {
                    behavior.remove(
                        Behavior::Primary | Behavior::Auxiliary | Behavior::CanJoinAllApplications,
                    );
                }
                behavior.insert(Behavior::FullScreenNone);
            } else if objc2::available!(macos = 13.0) {
                behavior.remove(Behavior::Primary | Behavior::Auxiliary);
                behavior.insert(Behavior::CanJoinAllApplications);
            } else {
                behavior.insert(Behavior::FullScreenAuxiliary);
            }

            native.setCollectionBehavior(behavior);
            native.setLevel(if always_on_top {
                NSStatusWindowLevel
            } else {
                NSNormalWindowLevel
            });
        });
    });
}

/// Checks whether the frontmost macOS application is a Remote Desktop / screen-sharing client
/// so KuroCat can temporarily yield beneath it without hiding (#40 cross-platform parity).
pub fn frontmost_is_remote_desktop() -> bool {
    use objc2::msg_send;
    use objc2::rc::autoreleasepool;
    use objc2::runtime::{AnyClass, AnyObject};

    autoreleasepool(|_| unsafe {
        let Some(cls) = AnyClass::get(c"NSWorkspace") else {
            return false;
        };
        let ws: *mut AnyObject = msg_send![cls, sharedWorkspace];
        if ws.is_null() {
            return false;
        }
        let app: *mut AnyObject = msg_send![ws, frontmostApplication];
        if app.is_null() {
            return false;
        }
        let bid_obj: *const NSString = msg_send![app, bundleIdentifier];
        let name_obj: *const NSString = msg_send![app, localizedName];
        let bid = if !bid_obj.is_null() {
            (*bid_obj).to_string()
        } else {
            String::new()
        };
        let name = if !name_obj.is_null() {
            (*name_obj).to_string()
        } else {
            String::new()
        };
        crate::macos_is_remote_desktop_app(&bid, &name)
    })
}

/// Smoothly yields KuroCat from `NSStatusWindowLevel` down to `NSNormalWindowLevel` while a
/// Remote Desktop app is active, then restores `NSStatusWindowLevel` when switching away (#40).
pub fn set_yielded_below_remote_desktop(window: &WebviewWindow, yielded: bool) {
    let window = window.clone();
    let _ = window.clone().run_on_main_thread(move || {
        let _ = with_native_window(&window, |_, native| {
            native.setLevel(if yielded {
                NSNormalWindowLevel
            } else {
                NSStatusWindowLevel
            });
        });
    });
}

static DISPLAY_WATCHER_STARTED: AtomicBool = AtomicBool::new(false);

pub fn ensure_display_watcher(app: &AppHandle) {
    if DISPLAY_WATCHER_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let handle = app.clone();
    let observer = RcBlock::new(move |_: NonNull<NSNotification>| {
        restore_pinned_position(&handle);
        let _ = refresh_menu(&handle);
    });
    // The notification center retains the observer for the lifetime of the app.
    unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(NSApplicationDidChangeScreenParametersNotification),
            None,
            Some(&NSOperationQueue::mainQueue()),
            &observer,
        );
    }
}

pub fn create_display_menu(app: &AppHandle) -> tauri::Result<Submenu<tauri::Wry>> {
    let menu = Submenu::with_id(app, "mac_display_menu", "选择显示器", true)?;
    app.manage(DisplayMenu(menu.clone()));
    refresh_menu(app)?;
    ensure_display_watcher(app);
    Ok(menu)
}

pub fn refresh_menu(app: &AppHandle) -> tauri::Result<()> {
    let Some(menu) = app.try_state::<DisplayMenu>() else {
        return Ok(());
    };
    let Some(mtm) = MainThreadMarker::new() else {
        return Ok(());
    };
    let preferred = app
        .state::<AppState>()
        .settings
        .lock()
        .unwrap()
        .display_id
        .clone();
    let connected = displays(mtm);
    let selected = preferred
        .as_deref()
        .and_then(|id| target_display(&connected, Some(id)));

    for index in (0..menu.0.items()?.len()).rev() {
        menu.0.remove_at(index)?;
    }
    for (index, display) in connected.iter().enumerate() {
        let label = if index == 0 {
            format!("{}（主显示器）", display.name)
        } else {
            format!("{}（显示器 {}）", display.name, index + 1)
        };
        let item = CheckMenuItem::with_id(
            app,
            format!("{DISPLAY_ITEM_PREFIX}{}", display.id),
            label,
            true,
            selected.is_some_and(|selected| selected.id == display.id),
            None::<&str>,
        )?;
        menu.0.append(&item)?;
    }
    let free = CheckMenuItem::with_id(
        app,
        FREE_PLACEMENT_ITEM,
        "自由摆放",
        true,
        preferred.is_none(),
        None::<&str>,
    )?;
    menu.0.append(&free)
}

pub fn restore_pinned_position(app: &AppHandle) {
    let preferred = app
        .state::<AppState>()
        .settings
        .lock()
        .unwrap()
        .display_id
        .clone();
    if let Some(id) = preferred.as_deref() {
        if let Some(window) = app.get_webview_window("main") {
            place(&window, Some(id));
        }
    }
}

fn selector_state_on_main(app: &AppHandle, mtm: MainThreadMarker) -> crate::DisplaySelectorState {
    let preferred = app
        .state::<AppState>()
        .settings
        .lock()
        .unwrap()
        .display_id
        .clone();
    let connected = displays(mtm);
    let selected_id = preferred
        .as_deref()
        .and_then(|id| target_display(&connected, Some(id)).map(|d| d.id.clone()));
    let options = connected
        .into_iter()
        .enumerate()
        .map(|(idx, d)| crate::DisplayOption {
            id: d.id,
            name: d.name,
            index: idx + 1,
            primary: idx == 0,
        })
        .collect();
    crate::DisplaySelectorState {
        supported: true,
        selected_id,
        displays: options,
    }
}

pub fn selector_state(app: &AppHandle) -> crate::DisplaySelectorState {
    let handle = app.clone();
    run_on_main_sync(app, move |mtm| selector_state_on_main(&handle, mtm)).unwrap_or_else(|| {
        let preferred = app
            .state::<AppState>()
            .settings
            .lock()
            .unwrap()
            .display_id
            .clone();
        crate::DisplaySelectorState {
            supported: true,
            selected_id: preferred,
            displays: Vec::new(),
        }
    })
}

fn apply_display_selection_on_main(app: &AppHandle, preferred: Option<String>) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    if let Some(id) = preferred.as_deref() {
        crate::handover_stage::cancel(app);
        if !place(&window, Some(id)) {
            return;
        }
    }
    let position = window.outer_position().ok();
    let state = app.state::<AppState>();
    let updated = {
        let mut settings = state.settings.lock().unwrap();
        settings.display_id = preferred;
        if let Some(position) = position {
            settings.x = Some(position.x);
            settings.y = Some(position.y);
        }
        save_settings(&settings);
        settings.clone()
    };
    let _ = refresh_menu(app);
    let _ = app.emit("kuro-settings", updated);
}

pub fn select_display(app: &AppHandle, preferred: Option<String>) -> crate::DisplaySelectorState {
    let handle = app.clone();
    run_on_main_sync(app, move |mtm| {
        apply_display_selection_on_main(&handle, preferred);
        selector_state_on_main(&handle, mtm)
    })
    .unwrap_or_else(|| {
        let current = app
            .state::<AppState>()
            .settings
            .lock()
            .unwrap()
            .display_id
            .clone();
        crate::DisplaySelectorState {
            supported: true,
            selected_id: current,
            displays: Vec::new(),
        }
    })
}

pub fn handle_display_menu(app: &AppHandle, item_id: &str) {
    let preferred = match item_id.strip_prefix(DISPLAY_ITEM_PREFIX) {
        Some(id) => Some(id.to_owned()),
        None if item_id == FREE_PLACEMENT_ITEM => None,
        None => return,
    };
    apply_display_selection_on_main(app, preferred);
}

fn configure_menu_native_window(native: &NSWindow) {
    let mut behavior = native.collectionBehavior();
    behavior.remove(Behavior::MoveToActiveSpace | Behavior::Managed | Behavior::Transient);
    behavior.insert(Behavior::CanJoinAllSpaces | Behavior::Stationary);
    behavior.remove(
        Behavior::FullScreenPrimary | Behavior::FullScreenAuxiliary | Behavior::FullScreenNone,
    );
    if objc2::available!(macos = 13.0) {
        behavior.remove(Behavior::Primary | Behavior::Auxiliary);
        behavior.insert(Behavior::CanJoinAllApplications);
    } else {
        behavior.insert(Behavior::FullScreenAuxiliary);
    }
    native.setCollectionBehavior(behavior);
    // Level 26: strictly above `"main"` (`NSStatusWindowLevel` = 25) and menu bar (24),
    // strictly below native `<select>` popups (`NSPopUpMenuWindowLevel` = 101).
    native.setLevel(NSStatusWindowLevel + 1);
}

fn activate_menu_native(mtm: MainThreadMarker, native: &NSWindow) {
    configure_menu_native_window(native);
    #[allow(deprecated)]
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
    native.makeKeyAndOrderFront(None);
    native.orderFrontRegardless();
}

pub fn extract_tray_click_anchor_points(rect: &tauri::Rect) -> Option<(i32, i32)> {
    let mtm = MainThreadMarker::new()?;
    let mouse = NSEvent::mouseLocation();
    if !mouse.x.is_finite() || !mouse.y.is_finite() {
        return None;
    }
    let screens = NSScreen::screens(mtm);
    let primary_h = screens
        .firstObject()
        .map(|s| s.frame().size.height)
        .unwrap_or(900.0);
    let sf = screen_metrics_for_point(mtm, mouse.x, mouse.y)
        .map(|(_, _, sf)| sf)
        .unwrap_or(1.0);

    if let (tauri::Position::Physical(pos), tauri::Size::Physical(sz)) = (rect.position, rect.size)
    {
        if sz.width > 0 && sz.height > 0 {
            let rcx = pos.x as f64 / sf + sz.width as f64 / (2.0 * sf);
            let r_bottom = primary_h - (pos.y as f64 / sf + sz.height as f64 / sf);
            if rcx.is_finite()
                && r_bottom.is_finite()
                && (rcx - mouse.x).abs() <= 96.0
                && (r_bottom - mouse.y).abs() <= 96.0
            {
                return Some((rcx.round() as i32, r_bottom.round() as i32));
            }
        }
    }
    Some((mouse.x.round() as i32, mouse.y.round() as i32))
}

pub fn present_menu_window(
    app: &AppHandle,
    window: &WebviewWindow,
    tray_anchor_pt: Option<(i32, i32)>,
) {
    let app = app.clone();
    let window = window.clone();
    let _ = window.clone().run_on_main_thread(move || {
        let _ = with_native_window(&window, |mtm, native| {
            configure_menu_native_window(native);
            if let Some((ax, ay)) = tray_anchor_pt {
                if let Some((frame, vis, _sf)) =
                    screen_metrics_for_point(mtm, ax as f64, ay as f64)
                {
                    let full = (
                        frame.origin.x,
                        frame.origin.y,
                        frame.size.width,
                        frame.size.height,
                    );
                    let visible = (
                        vis.origin.x,
                        vis.origin.y,
                        vis.size.width,
                        vis.size.height,
                    );
                    let (ox, oy, mw, mh) = crate::compute_macos_tray_menu_frame_appkit(
                        (ax as f64, ay as f64),
                        full,
                        visible,
                        crate::SIDE_MENU_LOGICAL_W,
                        608.0,
                        10.0,
                    );
                    native.setFrame_display(
                        NSRect::new(NSPoint::new(ox, oy), NSSize::new(mw, mh)),
                        true,
                    );
                }
            }
            activate_menu_native(mtm, native);
            *app.state::<AppState>().menu_opened_at.lock().unwrap() = std::time::Instant::now();
        });
    });
}

pub fn activate_menu_window(window: &WebviewWindow) {
    let window = window.clone();
    let _ = window.clone().run_on_main_thread(move || {
        let _ = with_native_window(&window, |mtm, native| {
            activate_menu_native(mtm, native);
        });
    });
}

pub fn is_menu_still_focused(window: &WebviewWindow) -> bool {
    with_native_window(window, |_, native| native.isKeyWindow()).unwrap_or(false)
}

/// Clears AppKit's stuck blue highlight on `NSStatusBarButton` / `NSStatusBarWindow`
/// after a right-click when `tray-icon` has no native menu attached.
pub fn clear_status_item_highlight() {
    use objc2::rc::autoreleasepool;
    use objc2::runtime::AnyObject;
    use objc2::{msg_send, sel};

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let highlight_sel = sel!(highlight:);
    let windows = NSApplication::sharedApplication(mtm).windows();
    autoreleasepool(|_| {
        for win in windows.iter() {
            let cls_name = win.class().name().to_string_lossy();
            if !cls_name.contains("StatusBar") {
                continue;
            }
            unsafe {
                let cv: *mut AnyObject = msg_send![&*win, contentView];
                if cv.is_null() {
                    continue;
                }
                let cv_responds: bool = msg_send![cv, respondsToSelector: highlight_sel];
                if cv_responds {
                    let _: () = msg_send![cv, highlight: false];
                }
                let subviews: *mut AnyObject = msg_send![cv, subviews];
                if !subviews.is_null() {
                    let count: usize = msg_send![subviews, count];
                    for idx in 0..count {
                        let sub: *mut AnyObject = msg_send![subviews, objectAtIndex: idx];
                        if !sub.is_null() {
                            let responds: bool =
                                msg_send![sub, respondsToSelector: highlight_sel];
                            if responds {
                                let _: () = msg_send![sub, highlight: false];
                            }
                        }
                    }
                }
            }
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenRects {
    /// Full `NSScreen::frame()` in AppKit logical points (Y-up): `(x, y, w, h)`.
    pub frame: (f64, f64, f64, f64),
    /// Usable `NSScreen::visibleFrame()` (excluding menu bar & Dock) in AppKit logical points (Y-up).
    pub visible_frame: (f64, f64, f64, f64),
}

#[derive(Debug, Clone)]
pub struct DragSnapshot {
    pub origin_x: f64,
    pub origin_y: f64,
    pub width: f64,
    pub height: f64,
    pub min_x: f64,
    pub max_x: f64,
    pub min_y: f64,
    pub max_y: f64,
    /// Height of the primary `NSScreen` (origin `(0, 0)`) in AppKit logical points,
    /// used to convert Quartz Y-down cursor coordinates into AppKit Y-up points.
    pub primary_height: f64,
    /// Per-screen `(frame, visibleFrame)` rectangles in AppKit logical points (Y-up).
    pub screens: Vec<ScreenRects>,
}

#[allow(dead_code)]
pub fn clamp_drag_origin(
    x: f64,
    y: f64,
    win_w: f64,
    win_h: f64,
    bounds: NSRect,
) -> (f64, f64) {
    let (min_x, max_x, min_y, max_y) = crate::macos_drag_bounds(
        win_w,
        win_h,
        bounds.origin.x,
        bounds.origin.y,
        bounds.origin.x + bounds.size.width,
        bounds.origin.y + bounds.size.height,
    );
    (x.clamp(min_x, max_x), y.clamp(min_y, max_y))
}

fn query_drag_snapshot_on_main(app: &AppHandle) -> Option<DragSnapshot> {
    let window = app.get_webview_window("main")?;
    with_native_window(&window, |mtm, native| {
        let frame = native.frame();
        let screens: Vec<ScreenRects> = NSScreen::screens(mtm)
            .iter()
            .map(|screen| {
                let rect = screen.frame();
                let vis = screen.visibleFrame();
                ScreenRects {
                    frame: (
                        rect.origin.x,
                        rect.origin.y,
                        rect.size.width,
                        rect.size.height,
                    ),
                    visible_frame: (vis.origin.x, vis.origin.y, vis.size.width, vis.size.height),
                }
            })
            .collect();
        let screen_frames: Vec<(f64, f64, f64, f64)> = screens.iter().map(|s| s.frame).collect();
        let primary_height = screens
            .iter()
            .find(|s| s.frame.0.abs() < 0.5 && s.frame.1.abs() < 0.5)
            .or_else(|| screens.first())
            .map(|s| s.frame.3)
            .unwrap_or(900.0);
        let (u_min_x, u_min_y, u_max_x, u_max_y) = crate::macos_screens_union(&screen_frames)?;
        let (min_x, max_x, min_y, max_y) = crate::macos_drag_bounds(
            frame.size.width,
            frame.size.height,
            u_min_x,
            u_min_y,
            u_max_x,
            u_max_y,
        );
        Some(DragSnapshot {
            origin_x: frame.origin.x,
            origin_y: frame.origin.y,
            width: frame.size.width,
            height: frame.size.height,
            min_x,
            max_x,
            min_y,
            max_y,
            primary_height,
            screens,
        })
    })
    .flatten()
}

pub fn drag_snapshot(app: &AppHandle) -> Option<DragSnapshot> {
    if MainThreadMarker::new().is_some() {
        return query_drag_snapshot_on_main(app);
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let handle = app.clone();
    if app
        .run_on_main_thread(move || {
            let _ = tx.send(query_drag_snapshot_on_main(&handle));
        })
        .is_err()
    {
        return None;
    }
    rx.recv_timeout(std::time::Duration::from_millis(250))
        .ok()
        .flatten()
}

pub fn set_window_origin(app: &AppHandle, x: f64, y: f64) {
    if !x.is_finite() || !y.is_finite() {
        return;
    }
    if MainThreadMarker::new().is_some() {
        if let Some(window) = app.get_webview_window("main") {
            let _ = with_native_window(&window, |_, native| {
                native.setFrameOrigin(NSPoint::new(x, y));
                crate::invalidate_macos_window_geom_cache();
            });
        }
        return;
    }
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(window) = handle.get_webview_window("main") {
            let _ = with_native_window(&window, |_, native| {
                native.setFrameOrigin(NSPoint::new(x, y));
                crate::invalidate_macos_window_geom_cache();
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corners_use_global_appkit_coordinates() {
        let visible = NSRect::new(NSPoint::new(-2304.0, 120.0), NSSize::new(2304.0, 1250.0));
        let frame = bottom_right_frame(visible, NSSize::new(260.0, 410.0));
        assert_eq!(frame.origin, NSPoint::new(-288.0, 136.0));
    }

    #[test]
    fn drag_origin_clamp_respects_appkit_y_up_headroom_and_margins() {
        let union = NSRect::new(NSPoint::new(-2304.0, 0.0), NSSize::new(3816.0, 1416.0));
        let (x, y_top) = clamp_drag_origin(200.0, 2000.0, 420.0, 440.0, union);
        assert_eq!(x, 200.0);
        // 1416 - 440 + round(440 * 0.17) = 1051
        assert_eq!(y_top, 1051.0);

        let (x_left, y_bottom) = clamp_drag_origin(-5000.0, -900.0, 420.0, 440.0, union);
        // -2304 - round(420 * 0.28) = -2422 (allows >=24% deliberate Edge-Peek push)
        assert_eq!(x_left, -2422.0);
        // 0 + round(440 * 0.68) - 440 = -141
        assert_eq!(y_bottom, -141.0);
    }

    #[test]
    fn disconnected_preference_falls_back_to_primary() {
        let screen = |id: &str| Display {
            id: id.to_owned(),
            name: id.to_owned(),
            visible_frame: NSRect::default(),
        };
        let connected = [screen("main"), screen("external")];
        assert_eq!(
            target_display(&connected, Some("external")).unwrap().id,
            "external"
        );
        assert_eq!(
            target_display(&connected, Some("absent")).unwrap().id,
            "main"
        );
    }
}

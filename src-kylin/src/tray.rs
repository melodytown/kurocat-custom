//! Native Kylin V10 / Linux system tray menu (AppIndicator3 -> Ayatana -> GtkStatusIcon)
//! powered by KuroCat's shared 9-locale i18n catalog.

use crate::cats::{all_cats, CatSkinConfig};
use crate::config::{save_settings, set_windows_autostart, AppSettings};
use crate::gtk_shell::{init_tray, set_tray_menu, TrayItemSpec};
use crate::i18n::{platform_click_through_key, t, tf};
use crate::updater::CURRENT_VERSION;
use crate::AppState;
use std::sync::atomic::Ordering;
use tauri::{AppHandle, Emitter, Manager};

fn tray_tooltip(lang: &str, paused: bool) -> String {
    if paused {
        format!("KuroCat ({})", t(lang, "tray.pause_guard"))
    } else {
        t(lang, "tray.tooltip")
    }
}

fn format_tray_breed_label(lang: &str, cat: &CatSkinConfig) -> String {
    let display_name = if cat.builtin {
        let key = format!("breeds.{}", cat.id);
        let localized = t(lang, &key);
        if localized == key {
            cat.name.clone()
        } else {
            localized
        }
    } else {
        cat.name.clone()
    };
    if let Some(emoji) = cat
        .emoji
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        if display_name.starts_with(emoji) {
            display_name
        } else {
            format!("{} {}", emoji, display_name)
        }
    } else {
        format!("🐱 {}", display_name)
    }
}

fn pause_guard_label(lang: &str, pause_hotkey: &str) -> String {
    let base = t(lang, "tray.pause_guard");
    if pause_hotkey.trim().is_empty() {
        base
    } else {
        format!("{} ({})", base, pause_hotkey.trim())
    }
}

pub fn build_tray_items(s: &AppSettings, paused: bool) -> Vec<TrayItemSpec> {
    let lang = &s.language;
    let mut items = Vec::with_capacity(64);

    items.push(TrayItemSpec::item("open_menu", t(lang, "tray.open_menu"), true));
    items.push(TrayItemSpec::item(
        "toggle_visible",
        t(lang, "tray.toggle_show"),
        true,
    ));
    items.push(TrayItemSpec::check(
        "pause_guard",
        pause_guard_label(lang, &s.pause_hotkey),
        paused,
    ));
    items.push(TrayItemSpec::item(
        "feed_treat",
        t(lang, "tray.feed_treat"),
        s.cat_breed != "dafeiyu",
    ));
    items.push(TrayItemSpec::separator());

    // Breeds submenu
    items.push(TrayItemSpec::submenu_start(t(lang, "tray.breed_menu")));
    for cat in all_cats() {
        items.push(TrayItemSpec::check(
            format!("breed:{}", cat.id),
            format_tray_breed_label(lang, &cat),
            s.cat_breed == cat.id,
        ));
    }
    items.push(TrayItemSpec::submenu_end());

    // Scale submenu
    items.push(TrayItemSpec::submenu_start(t(lang, "tray.scale_menu")));
    for (key, val) in [
        ("tray.scale_25", 0.25_f64),
        ("tray.scale_50", 0.50),
        ("tray.scale_75", 0.75),
        ("tray.scale_100", 1.00),
        ("tray.scale_125", 1.25),
        ("tray.scale_150", 1.50),
    ] {
        let pct = (val * 100.0).round() as u32;
        items.push(TrayItemSpec::check(
            format!("scale:{}", pct),
            t(lang, key),
            (s.scale - val).abs() < 0.04,
        ));
    }
    items.push(TrayItemSpec::submenu_end());

    // Keyboard layout submenu
    items.push(TrayItemSpec::submenu_start(t(lang, "tray.kb_menu")));
    items.push(TrayItemSpec::check(
        "kb:65",
        t(lang, "tray.kb_65"),
        s.keyboard_layout == "65",
    ));
    items.push(TrayItemSpec::check(
        "kb:98",
        t(lang, "tray.kb_98"),
        s.keyboard_layout == "98",
    ));
    items.push(TrayItemSpec::check(
        "kb:108",
        t(lang, "tray.kb_108"),
        s.keyboard_layout == "108",
    ));
    items.push(TrayItemSpec::check(
        "kb:macbook",
        t(lang, "tray.kb_macbook"),
        s.keyboard_layout == "macbook",
    ));
    items.push(TrayItemSpec::separator());
    items.push(TrayItemSpec::check(
        "orient:cat",
        t(lang, "tray.kb_cat"),
        s.keyboard_orientation != "viewer",
    ));
    items.push(TrayItemSpec::check(
        "orient:viewer",
        t(lang, "tray.kb_viewer"),
        s.keyboard_orientation == "viewer",
    ));
    items.push(TrayItemSpec::submenu_end());

    // Appearance & Interaction submenu
    items.push(TrayItemSpec::submenu_start(t(lang, "tray.interact_menu")));
    items.push(TrayItemSpec::check(
        "render:3d",
        t(lang, "menu.render_3d"),
        s.render_mode != "2d",
    ));
    items.push(TrayItemSpec::check(
        "render:2d",
        t(lang, "menu.render_2d"),
        s.render_mode == "2d",
    ));
    items.push(TrayItemSpec::separator());
    items.push(TrayItemSpec::check(
        "toggle_lock",
        t(lang, platform_click_through_key()),
        s.click_through_locked,
    ));
    items.push(TrayItemSpec::check(
        "toggle_privacy",
        t(lang, "tray.privacy_guard"),
        s.privacy_password_guard,
    ));
    items.push(TrayItemSpec::check(
        "toggle_bubbles",
        t(lang, "tray.key_bubbles"),
        s.show_key_bubbles,
    ));
    items.push(TrayItemSpec::check(
        "toggle_sound",
        t(lang, "tray.sound_toggle"),
        s.sound_enabled,
    ));
    items.push(TrayItemSpec::check(
        "toggle_typing_sound",
        t(lang, "tray.typing_sound_toggle"),
        s.typing_sound_enabled,
    ));
    items.push(TrayItemSpec::check(
        "toggle_mute",
        t(lang, "tray.sound_muted"),
        s.sound_muted,
    ));
    items.push(TrayItemSpec::submenu_end());

    // System submenu
    items.push(TrayItemSpec::submenu_start(t(lang, "tray.system_menu")));
    items.push(TrayItemSpec::check(
        "toggle_top",
        t(lang, "tray.always_on_top"),
        s.always_on_top,
    ));
    items.push(TrayItemSpec::check(
        "toggle_yield_fullscreen",
        t(lang, "tray.yield_on_fullscreen"),
        s.yield_on_fullscreen,
    ));
    items.push(TrayItemSpec::check(
        "toggle_autostart",
        t(lang, "tray.autostart"),
        s.autostart,
    ));
    items.push(TrayItemSpec::check(
        "toggle_mcp",
        t(lang, "tray.mcp_toggle"),
        s.mcp_enabled,
    ));
    items.push(TrayItemSpec::separator());
    let obs_port = if s.obs_port == 0 { 27421 } else { s.obs_port };
    items.push(TrayItemSpec::check(
        "toggle_obs",
        tf(lang, "tray.obs_toggle", &[("port", obs_port.to_string())]),
        s.obs_enabled,
    ));
    items.push(TrayItemSpec::check(
        "toggle_live",
        t(lang, "tray.live_capture_toggle"),
        s.live_capture_enabled,
    ));
    items.push(TrayItemSpec::separator());
    items.push(TrayItemSpec::item(
        "desktop_shortcut",
        t(lang, "tray.desktop_shortcut"),
        true,
    ));
    items.push(TrayItemSpec::item(
        "reset_pos",
        t(lang, "tray.reset_pos"),
        true,
    ));
    items.push(TrayItemSpec::submenu_end());

    // Language submenu
    items.push(TrayItemSpec::submenu_start(t(lang, "tray.lang_menu")));
    for (code, label) in [
        ("auto", t(lang, "tray.lang_auto")),
        ("zh-CN", "简体中文".to_string()),
        ("zh-TW", "繁體中文".to_string()),
        ("en-US", "English".to_string()),
        ("ja-JP", "日本語".to_string()),
        ("ko-KR", "한국어".to_string()),
        ("es-ES", "Español".to_string()),
        ("pt-BR", "Português".to_string()),
        ("ru-RU", "Русский".to_string()),
        ("de-DE", "Deutsch".to_string()),
    ] {
        items.push(TrayItemSpec::check(
            format!("lang:{}", code),
            label,
            s.language == code,
        ));
    }
    items.push(TrayItemSpec::submenu_end());

    items.push(TrayItemSpec::separator());
    items.push(TrayItemSpec::item(
        "check_update",
        tf(lang, "tray.check_update", &[("ver", CURRENT_VERSION.to_string())]),
        true,
    ));
    items.push(TrayItemSpec::item("quit", t(lang, "tray.quit"), true));

    items
}

pub fn setup_tray(app: &AppHandle, initial: &AppSettings) {
    let (icon_dir, tray_png) = crate::assets::materialize_tray_icons();
    let paused = app.state::<AppState>().paused_guard.load(Ordering::SeqCst);
    let tip = tray_tooltip(&initial.language, paused);
    let _ = init_tray(
        &icon_dir.to_string_lossy(),
        "kurocat-tray",
        &tray_png.to_string_lossy(),
        &tip,
    );
    set_tray_menu(build_tray_items(initial, paused), tip);
}

pub fn sync_tray_from_app(app: &AppHandle) {
    let state = app.state::<AppState>();
    let s = state.settings.lock().unwrap().clone();
    let paused = state.paused_guard.load(Ordering::SeqCst);
    let tip = tray_tooltip(&s.language, paused);
    set_tray_menu(build_tray_items(&s, paused), tip);
}

pub fn set_pause_guard(app: &AppHandle, paused: bool) -> bool {
    let state = app.state::<AppState>();
    state.paused_guard.store(paused, Ordering::SeqCst);
    crate::input_hook::set_hooks_paused(paused);

    let should_hide = {
        let s = state.settings.lock().unwrap();
        crate::app::should_hide_desktop_pet(&s)
    };
    crate::app::set_pet_visible(app, !paused && !should_hide);
    let _ = app.emit("kuro-pause-guard", paused);
    sync_tray_from_app(app);
    paused
}

pub fn toggle_pause_guard(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    let next = !state.paused_guard.load(Ordering::SeqCst);
    set_pause_guard(app, next)
}

pub fn handle_tray_action(app: &AppHandle, id: &str) {
    match id {
        "open_menu" => {
            let _ = crate::app::open_context_menu_from_tray(app);
        }
        "toggle_visible" => {
            let state = app.state::<AppState>();
            if state.paused_guard.load(Ordering::SeqCst) {
                set_pause_guard(app, false);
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
                    sync_tray_from_app(app);
                    let _ = app.emit("kuro-settings", updated);
                }
                crate::app::set_pet_visible(app, true);
            } else {
                let next_vis = !crate::app::is_pet_visible(app);
                if next_vis {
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
                        sync_tray_from_app(app);
                        let _ = app.emit("kuro-settings", updated);
                    }
                }
                crate::app::set_pet_visible(app, next_vis);
            }
        }
        "pause_guard" => {
            toggle_pause_guard(app);
        }
        "feed_treat" => {
            crate::app::trigger_treat_feed_internal(app, None);
        }
        "reset_pos" => {
            crate::app::reset_window_position(app);
        }
        "desktop_shortcut" => {
            let _ = crate::config::create_desktop_shortcut();
        }
        "check_update" => {
            let app_clone = app.clone();
            let lang = app
                .state::<AppState>()
                .settings
                .lock()
                .unwrap()
                .language
                .clone();
            crate::app::set_pet_visible(app, true);
            let _ = app_clone.emit(
                "kuro-update-status",
                crate::updater::UpdateProgressEvent {
                    stage: "checking".to_string(),
                    message: t(&lang, "toast.checking"),
                    info: None,
                },
            );
            std::thread::spawn(move || match crate::updater::check_latest_update() {
                Ok(info) => {
                    let (stage, msg) = if info.has_update {
                        (
                            "available",
                            tf(
                                &lang,
                                "toast.available",
                                &[("ver", info.latest_version.clone())],
                            ),
                        )
                    } else {
                        (
                            "up_to_date",
                            tf(
                                &lang,
                                "toast.up_to_date",
                                &[("ver", info.current_version.clone())],
                            ),
                        )
                    };
                    let _ = app_clone.emit(
                        "kuro-update-status",
                        crate::updater::UpdateProgressEvent {
                            stage: stage.to_string(),
                            message: msg,
                            info: Some(info),
                        },
                    );
                }
                Err(err) => {
                    let _ = app_clone.emit(
                        "kuro-update-status",
                        crate::updater::UpdateProgressEvent {
                            stage: "error".to_string(),
                            message: err,
                            info: None,
                        },
                    );
                }
            });
        }
        "quit" => {
            crate::app::quit_app(app);
        }
        _ => {
            let mut patch = app.state::<AppState>().settings.lock().unwrap().clone();
            let mut changed = true;
            if let Some(breed) = id.strip_prefix("breed:") {
                patch.cat_breed = breed.to_string();
            } else if let Some(pct_s) = id.strip_prefix("scale:") {
                if let Ok(pct) = pct_s.parse::<f64>() {
                    patch.scale = (pct / 100.0).clamp(0.20, 1.50);
                } else {
                    changed = false;
                }
            } else if let Some(kb) = id.strip_prefix("kb:") {
                patch.keyboard_layout = kb.to_string();
            } else if let Some(orient) = id.strip_prefix("orient:") {
                patch.keyboard_orientation = orient.to_string();
            } else if let Some(rm) = id.strip_prefix("render:") {
                patch.render_mode = rm.to_string();
            } else if let Some(lang) = id.strip_prefix("lang:") {
                patch.language = lang.to_string();
            } else {
                match id {
                    "toggle_lock" => patch.click_through_locked = !patch.click_through_locked,
                    "toggle_privacy" => {
                        patch.privacy_password_guard = !patch.privacy_password_guard
                    }
                    "toggle_bubbles" => patch.show_key_bubbles = !patch.show_key_bubbles,
                    "toggle_sound" => patch.sound_enabled = !patch.sound_enabled,
                    "toggle_typing_sound" => {
                        patch.typing_sound_enabled = !patch.typing_sound_enabled
                    }
                    "toggle_mute" => patch.sound_muted = !patch.sound_muted,
                    "toggle_top" => patch.always_on_top = !patch.always_on_top,
                    "toggle_yield_fullscreen" => {
                        patch.yield_on_fullscreen = !patch.yield_on_fullscreen
                    }
                    "toggle_autostart" => {
                        let next = !patch.autostart;
                        if set_windows_autostart(next).is_ok() {
                            patch.autostart = next;
                            save_settings(&patch);
                        } else {
                            changed = false;
                        }
                    }
                    "toggle_mcp" => patch.mcp_enabled = !patch.mcp_enabled,
                    "toggle_obs" => patch.obs_enabled = !patch.obs_enabled,
                    "toggle_live" => patch.live_capture_enabled = !patch.live_capture_enabled,
                    _ => changed = false,
                }
            }
            if changed {
                let _ = crate::app::update_settings(app, patch);
            }
        }
    }
}

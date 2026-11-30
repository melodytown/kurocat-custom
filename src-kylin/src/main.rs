#![recursion_limit = "256"]

//! KuroCat for KylinOS V10 SP1 / Ubuntu 20.04 (glibc 2.31 + GTK3 + WebKitGTK-4.0).

#[allow(dead_code)]
#[path = "../../src-tauri/src/bubble_headroom.rs"]
pub mod bubble_headroom;
#[path = "../../src-tauri/src/cats.rs"]
pub mod cats;
#[path = "../../src-tauri/src/companion_hooks.rs"]
mod companion_hooks;
#[path = "../../src-tauri/src/config.rs"]
pub mod config;
#[path = "../../src-tauri/src/game_detect.rs"]
pub mod game_detect;
#[path = "../../src-tauri/src/gamepad.rs"]
pub mod gamepad;
#[allow(dead_code)]
#[path = "../../src-tauri/src/handover_stage.rs"]
pub mod handover_stage;
#[path = "../../src-tauri/src/i18n.rs"]
pub mod i18n;
#[path = "../../src-tauri/src/input_hook.rs"]
pub mod input_hook;
#[path = "../../src-tauri/src/mcp.rs"]
pub mod mcp;
#[path = "../../src-tauri/src/obs.rs"]
pub mod obs;
#[path = "../../src-tauri/src/privacy.rs"]
pub mod privacy;
#[path = "../../src-tauri/src/updater.rs"]
pub mod updater;

pub mod app;
pub mod assets;
pub mod bridge_server;
pub mod gtk_shell;
pub mod linux_webview;
pub mod tray;

pub use app::{
    banner_hit_ry_limit, base_dimensions, linux_window_client_rect, shutdown_pet_windows, AppState,
};

use std::sync::{Mutex, OnceLock};

static SINGLE_INSTANCE_LOCK: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();

#[cfg(unix)]
fn acquire_single_instance_lock() -> bool {
    use std::fs::OpenOptions;
    use std::os::unix::io::AsRawFd;

    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }

    let dir = config::app_data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let lock_path = dir.join("kurocat.lock");
    let Ok(file) = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)
    else {
        return true;
    };

    if unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0 {
        if let Ok(mut guard) = SINGLE_INSTANCE_LOCK.get_or_init(|| Mutex::new(None)).lock() {
            *guard = Some(file);
        }
        true
    } else {
        false
    }
}

#[cfg(not(unix))]
fn acquire_single_instance_lock() -> bool {
    true
}

pub fn release_single_instance_lock() {
    if let Some(slot) = SINGLE_INSTANCE_LOCK.get() {
        if let Ok(mut guard) = slot.lock() {
            guard.take();
        }
    }
}

#[cfg(target_os = "linux")]
fn probe_linux_kylin_or_software_gl() -> bool {
    use std::path::Path;
    if Path::new("/etc/kylin-release").exists() {
        return true;
    }
    if std::env::var("LIBGL_ALWAYS_SOFTWARE")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
    {
        return true;
    }
    let has_dri_node = std::fs::read_dir("/dev/dri")
        .ok()
        .map(|entries| {
            entries.flatten().any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with("renderD") || name.starts_with("card")
            })
        })
        .unwrap_or(false);
    !has_dri_node
}

#[cfg(target_os = "linux")]
fn configure_kylin_display_env() {
    let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let has_x11 = std::env::var("DISPLAY")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    if has_wayland
        && has_x11
        && std::env::var_os("GDK_BACKEND").is_none()
        && std::env::var_os("KUROCAT_WAYLAND").is_none()
    {
        std::env::set_var("GDK_BACKEND", "x11");
    }

    let has_explicit_webkit = [
        "WEBKIT_DISABLE_DMABUF_RENDERER",
        "WEBKIT_DMABUF_RENDERER_FORCE_SHM",
        "WEBKIT_FORCE_DMABUF_RENDERER",
        "WEBKIT_DISABLE_COMPOSITING_MODE",
    ]
    .iter()
    .any(|k| std::env::var_os(k).is_some());

    let kylin_or_sw = probe_linux_kylin_or_software_gl();
    if kylin_or_sw && !has_explicit_webkit {
        // Safe no-op on WebKitGTK 2.28-2.38; prevents transparent blank windows on 2.42+ VMs/Kylin.
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!(
            "KuroCat {} (kylin-v10 gtk3+webkit2gtk-4.0)",
            updater::CURRENT_VERSION
        );
        return;
    }

    if args.iter().any(|a| a == "--mcp") {
        mcp::run_stdio_mcp();
        return;
    }

    if args.iter().any(|a| a == "--hook") {
        mcp::run_hook_cli(&args);
        return;
    }

    #[cfg(target_os = "linux")]
    configure_kylin_display_env();

    if !acquire_single_instance_lock() {
        eprintln!("[kurocat-kylin] another KuroCat instance is already running.");
        return;
    }

    let _ = std::thread::Builder::new()
        .name("kurocat-hook-heal".into())
        .spawn(companion_hooks::repair_legacy_companion_hooks_on_startup);

    if let Err(err) = app::run_kylin_app() {
        eprintln!("[kurocat-kylin] fatal: {}", err);
        release_single_instance_lock();
        std::process::exit(1);
    }
    release_single_instance_lock();
}

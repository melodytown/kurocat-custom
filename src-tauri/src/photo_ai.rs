//! 照片 → 皮肤 的自动执行器。
//!
//! 为什么需要它：MCP 是「客户端拉、服务端应」，KuroCat 作为 server 无法把提示语推给一个
//! 闲置的 AI 客户端。想让「上传完就自动生成」成立，只能由 App 自己拉起一个无头 agent，
//! 让它回头调我们自己的 MCP 工具（`get_pet_photo_request` + `upsert_cat`）。
//!
//! 执行器默认选 **Pi Agent**（`pi -p … --mode json`）：它已经装了、支持 `--tools`
//! 白名单收敛到 MCP 工具、并且能以 JSON 流吐 `tool_execution_start` 事件，
//! 进度条因此可以「按真实调用」推进而不是假装动。

use serde::Serialize;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter};

pub const TASK_EVENT: &str = "kuro-photo-task";
/// 单个任务的硬上限：超时直接杀掉，避免挂死。
const TASK_TIMEOUT: Duration = Duration::from_secs(300);
/// 只放行这三个 MCP 工具，agent 拿不到 bash / 写文件等能力。
const TOOL_ALLOWLIST: &str = "mcp__kurocat__get_pet_photo_request,mcp__kurocat__get_cat_schema,mcp__kurocat__upsert_cat";

static RUNNING: AtomicBool = AtomicBool::new(false);
static CHILD: Mutex<Option<u32>> = Mutex::new(None);

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhotoTaskEvent {
    /// start | agent | photo | schema | apply | done | error | cancelled
    pub stage: String,
    pub percent: u32,
    pub message: String,
    pub ok: bool,
}

fn emit(app: &AppHandle, stage: &str, percent: u32, message: impl Into<String>, ok: bool) {
    let _ = app.emit(
        TASK_EVENT,
        PhotoTaskEvent {
            stage: stage.to_string(),
            percent,
            message: message.into(),
            ok,
        },
    );
}

/// 把 pi `--mode json` 的一行事件映射成进度阶段。抽成纯函数是为了能单测：
/// 进度条的百分比完全取决于 pi 实际吐的事件名，不能靠猜。
fn map_agent_line(line: &str) -> Option<(&'static str, u32, &'static str)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || !trimmed.starts_with('{') {
        return None;
    }
    let event: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let kind = event.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let tool = event
        .get("toolName")
        .and_then(|n| n.as_str())
        .unwrap_or_default();
    match kind {
        "agent_start" => Some(("agent", 16, "Pi Agent 就绪，正在理解任务…")),
        "tool_execution_start" if tool.ends_with("get_pet_photo_request") => {
            Some(("photo", 36, "正在读取你上传的照片…"))
        }
        "tool_execution_start" if tool.ends_with("get_cat_schema") => {
            Some(("schema", 56, "正在对照参数规范…"))
        }
        "tool_execution_start" if tool.ends_with("upsert_cat") => {
            Some(("apply", 82, "正在生成皮肤并切到桌面…"))
        }
        "tool_execution_end" if tool.ends_with("upsert_cat") => {
            Some(("apply", 92, "皮肤已上屏"))
        }
        _ => None,
    }
}

/// 找出可以无 shell 直接执行的 pi 启动方式：优先 `node.exe cli.js`（Windows 上避开
/// `cmd /C` 的引号地狱），退化到 PATH 上的 `pi` / `pi.cmd` 垫片。
fn pi_launch_spec() -> Option<(PathBuf, Vec<PathBuf>)> {
    let mut roots: Vec<PathBuf> = Vec::new();

    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            for shim in ["pi.cmd", "pi.exe", "pi"] {
                let candidate = dir.join(shim);
                if candidate.is_file() {
                    if let Some(parent) = candidate.parent() {
                        roots.push(parent.to_path_buf());
                    }
                }
            }
        }
    }
    // PATH 里没找到时的兼底：pi 的常见安装位置（便携安装 / PATH 未刷新）
    for env in ["LOCALAPPDATA", "APPDATA"] {
        let Some(base) = std::env::var_os(env) else { continue };
        let base = PathBuf::from(base);
        roots.push(base.join("pi-node/current"));
        roots.push(base.join("npm"));
    }
    if let Ok(explicit) = std::env::var("KUROCAT_PI_CMD") {
        let p = PathBuf::from(explicit);
        if let Some(parent) = p.parent() {
            roots.push(parent.to_path_buf());
        }
    }

    for root in roots {
        let node = root.join(if cfg!(windows) { "node.exe" } else { "node" });
        let cli = root.join("node_modules/@earendil-works/pi-coding-agent/dist/cli.js");
        if node.is_file() && cli.is_file() {
            return Some((node, vec![cli]));
        }
    }
    None
}

pub fn pi_available() -> bool {
    pi_launch_spec().is_some()
}

pub fn is_running() -> bool {
    RUNNING.load(Ordering::SeqCst)
}

/// 取消当前任务（杀掉子进程）。返回是否真的取消了一个任务。
pub fn cancel() -> bool {
    let pid = CHILD.lock().ok().and_then(|mut guard| guard.take());
    let Some(pid) = pid else {
        return false;
    };
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    }
    true
}

pub fn prompt_for(name: &str) -> String {
    format!(
        "用 KuroCat MCP 的 get_pet_photo_request 读取我刚上传的宠物照片，观察它的毛色、花纹、耳型和眼色，\
         再用 upsert_cat 生成皮肤「{}」（name 用这个名字，id 用 get_pet_photo_request 返回的 id）并激活上屏。\
         参数可以先用 get_cat_schema 确认。只做这一件事，不要写文件、不要执行命令；完成后用一句话说明你看到的特征。",
        name
    )
}

/// 启动一个后台 Pi Agent 任务。`app` 用于把进度事件发给菜单窗口。
pub fn start(app: AppHandle, name: String) -> Result<(), String> {
    if is_running() {
        return Err("已有任务在执行中".to_string());
    }
    let Some((exe, prefix)) = pi_launch_spec() else {
        return Err(
            "未找到 Pi Agent（pi）。请先安装 pi 或设置 KUROCAT_PI_CMD 指向 pi 可执行文件。"
                .to_string(),
        );
    };

    let mut cmd = Command::new(&exe);
    cmd.args(&prefix)
        .arg("-p")
        .arg(prompt_for(&name))
        .args(["--mode", "json", "--no-session", "--tools", TOOL_ALLOWLIST])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        // 别弹出控制台窗口
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 Pi Agent 失败: {e}"))?;
    let pid = child.id();
    RUNNING.store(true, Ordering::SeqCst);
    if let Ok(mut guard) = CHILD.lock() {
        *guard = Some(pid);
    }

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let app_for_thread = app.clone();

    std::thread::spawn(move || {
        emit(&app_for_thread, "start", 8, "已启动 Pi Agent", true);
        let started = std::time::Instant::now();

        // stderr 单独收集，出错时给用户看最后几行
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        if let Some(err) = stderr {
            let sink = Arc::clone(&stderr_buf);
            std::thread::spawn(move || {
                let mut text = String::new();
                let mut reader = BufReader::new(err);
                let _ = reader.read_to_string(&mut text);
                if let Ok(mut guard) = sink.lock() {
                    *guard = text;
                }
            });
        }

        let mut settled = false;
        if let Some(out) = stdout {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if started.elapsed() > TASK_TIMEOUT {
                    cancel();
                    emit(&app_for_thread, "error", 100, "任务超时（超过 5 分钟）", false);
                    return;
                }
                let trimmed = line.trim();
                if trimmed.is_empty() || !trimmed.starts_with('{') {
                    continue;
                }
                let Ok(event) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    continue;
                };
                if let Some((stage, percent, message)) = map_agent_line(trimmed) {
                    emit(&app_for_thread, stage, percent, message, true);
                }
                if event
                    .get("type")
                    .and_then(|t| t.as_str())
                    .is_some_and(|kind| kind == "agent_settled")
                {
                    settled = true;
                }
            }
        }

        // 等进程收尾
        let status = child.wait();
        if let Ok(mut guard) = CHILD.lock() {
            *guard = None;
        }
        let still_running_after_kill = RUNNING.swap(false, Ordering::SeqCst);

        match status {
            Ok(s) if s.success() && settled => {
                emit(&app_for_thread, "done", 100, "完成：新皮肤已切到桌面", true)
            }
            Ok(s) if s.success() => {
                emit(&app_for_thread, "done", 100, "完成（未收到收尾事件，按退出码判定）", true)
            }
            _ => {
                let tail = stderr_buf
                    .lock()
                    .map(|t| t.trim().lines().rev().take(3).collect::<Vec<_>>().join(" / "))
                    .unwrap_or_default();
                let msg = if still_running_after_kill {
                    "任务被取消".to_string()
                } else if tail.is_empty() {
                    "Pi Agent 退出异常（无 stderr 输出）".to_string()
                } else {
                    format!("Pi Agent 执行失败：{tail}")
                };
                let stage = if still_running_after_kill { "cancelled" } else { "error" };
                emit(&app_for_thread, stage, 100, msg, false);
            }
        }
    });

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // 真实取样自 `pi -p … --mode json` 的输出（一次成功的照片 → 皮肤运行）。
    const AGENT_START: &str = r#"{"type":"agent_start"}"#;
    const PHOTO_TOOL: &str = r#"{"type":"tool_execution_start","toolCallId":"c1","toolName":"mcp__kurocat__get_pet_photo_request","args":{}}"#;
    const SCHEMA_TOOL: &str = r#"{"type":"tool_execution_start","toolCallId":"c2","toolName":"mcp__kurocat__get_cat_schema","args":{}}"#;
    const UPSERT_START: &str = r#"{"type":"tool_execution_start","toolCallId":"c3","toolName":"mcp__kurocat__upsert_cat","args":{}}"#;
    const UPSERT_END: &str = r#"{"type":"tool_execution_end","toolCallId":"c3","toolName":"mcp__kurocat__upsert_cat","result":{}}"#;
    const UNRELATED: &str = r#"{"type":"message_update","message":{"role":"assistant"}}"#;

    #[test]
    fn maps_agent_events_to_progress_stages() {
        assert_eq!(map_agent_line(AGENT_START).map(|m| m.0), Some("agent"));
        assert_eq!(map_agent_line(PHOTO_TOOL).map(|m| (m.0, m.1)), Some(("photo", 36)));
        assert_eq!(map_agent_line(SCHEMA_TOOL).map(|m| (m.0, m.1)), Some(("schema", 56)));
        assert_eq!(map_agent_line(UPSERT_START).map(|m| (m.0, m.1)), Some(("apply", 82)));
        assert_eq!(map_agent_line(UPSERT_END).map(|m| (m.0, m.1)), Some(("apply", 92)));
        // 进度只能前进：各阶段的百分比必须严格递增。
        let seq = [AGENT_START, PHOTO_TOOL, SCHEMA_TOOL, UPSERT_START, UPSERT_END];
        let pcts: Vec<u32> = seq.iter().filter_map(|l| map_agent_line(l)).map(|m| m.1).collect();
        assert_eq!(pcts, vec![16, 36, 56, 82, 92]);
    }

    #[test]
    fn ignores_noise_and_stderr() {
        assert!(map_agent_line("").is_none());
        assert!(map_agent_line("Warning: Extension package ...").is_none());
        assert!(map_agent_line("{not json").is_none());
        assert!(map_agent_line(UNRELATED).is_none());
        // 别的工具不该推进进度条
        assert!(map_agent_line(
            r#"{"type":"tool_execution_start","toolName":"mcp__kurocat__list_cats","args":{}}"#
        )
        .is_none());
    }
}

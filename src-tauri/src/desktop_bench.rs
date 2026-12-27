//! Single-run adapter. No listener, free-form commands or stored credentials.
use crate::{lifecycle, selection, win_native};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};
use tauri::AppHandle;

struct Run {
    dir: PathBuf,
    hwnd: isize,
    case: String,
}
static RUN: OnceLock<Run> = OnceLock::new();

pub fn directory() -> Option<&'static Path> {
    RUN.get().map(|r| r.dir.as_path())
}

fn instruction(case: &str) -> Option<&'static str> {
    match case {
        "direct" => Some("在当前工作台点击「导出预览」，看到“预览已生成”就完成。"),
        "switch" | "animated" => {
            Some("在当前工作台先选中「青岚」，再点击「确认选择」。看到“已确认 青岚”就完成。")
        }
        "delay" => Some(
            "在当前工作台点击「准备数据」，等待「生成摘要」可用后点击它。看到“摘要已生成”就完成。",
        ),
        "modal" => Some("在当前工作台关闭提示卡片，然后点击「导出预览」。看到“预览已生成”就完成。"),
        "sequence" => Some("在当前工作台依次点击「校验」「整理」「归档」。看到“归档完成”就完成。"),
        _ => None,
    }
}

pub fn prepare() -> bool {
    let Some(root) = std::env::var_os("LS_BENCH_RUN") else {
        return false;
    };
    let dir = PathBuf::from(root);
    let Ok(case) = std::env::var("LS_BENCH_CASE") else {
        return false;
    };
    let Some(hwnd) = std::env::var("LS_BENCH_HWND")
        .ok()
        .and_then(|s| s.parse::<isize>().ok())
    else {
        return false;
    };
    if !dir.is_absolute()
        || !dir.join("ready").is_file()
        || dir.join("agent.log").exists()
        || hwnd == 0
        || instruction(&case).is_none()
    {
        return false;
    }
    RUN.set(Run { dir, hwnd, case }).is_ok()
}

fn focused() -> bool {
    RUN.get()
        .is_some_and(|r| selection::foreground() == (r.hwnd, "LiteSkydive Bench".to_owned()))
}

pub fn check_action(action: &str) -> Result<(), String> {
    if matches!(
        action,
        "click" | "left_click" | "leftclick" | "wait" | "hover" | "inspect" | "highlight" | "done"
    ) && focused()
    {
        Ok(())
    } else {
        if RUN.get().is_some() {
            crate::agent::append_agent_log("[bench] action_denied");
        }
        Err("评测窗口失焦或操作超出范围".into())
    }
}

pub fn check_click(x: i32, y: i32, modified: bool) -> Result<(), String> {
    if !modified
        && focused()
        && RUN
            .get()
            .is_some_and(|r| win_native::point_in_window(r.hwnd, x, y))
    {
        Ok(())
    } else {
        crate::agent::append_agent_log("[bench] click_denied");
        Err("评测点击超出范围".into())
    }
}

pub fn start(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let r = RUN.get().unwrap();
        tokio::time::sleep(Duration::from_millis(900)).await;
        let _ = fs::write(r.dir.join("focus"), b"1");
        for _ in 0..150 {
            if r.dir.join("stop").exists() { break; }
            tokio::time::sleep(Duration::from_millis(100)).await;
            if focused() && r.dir.join("armed").is_file() {
                break;
            }
        }
        if !focused() || !r.dir.join("armed").is_file() || r.dir.join("stop").exists() {
            app.exit(3);
            return;
        }
        if win_native::input_access_blocked(r.hwnd, true) {
            app.exit(8);
            return;
        }
        let hooks = serde_json::to_value(win_native::hook_status()).unwrap_or_default();
        if hooks["keyboardRegistered"] != true || hooks["mouseRegistered"] != true {
            app.exit(7);
            return;
        }
        if std::env::var_os("LS_BENCH_PROBE").is_some() {
            let _ = fs::write(r.dir.join("probe-ok"), b"1");
            app.exit(0);
            return;
        }
        if !focused() || r.dir.join("stop").exists() {
            app.exit(3);
            return;
        }
        let task = format!(
            "{} 仅用鼠标左键在该窗口操作，不要打开其他应用。",
            instruction(&r.case).unwrap()
        );
        let Ok(job) = lifecycle::submit(app.clone(), task, lifecycle::Source::Keyboard(None))
        else {
            app.exit(4);
            return;
        };
        let monitor = async {
            let start = std::time::Instant::now();
            loop {
                tokio::time::sleep(Duration::from_millis(80)).await;
                if !focused()
                    || r.dir.join("stop").exists()
                    || start.elapsed() >= Duration::from_secs(90)
                {
                    break;
                }
            }
        };
        tokio::pin!(job);
        let code = tokio::select! {
            result = &mut job => if result.is_ok() {0} else {5},
            _ = monitor => {
                crate::trigger_emergency_stop(&app,"评测失焦、超时或取消");
                let _ = tokio::time::timeout(Duration::from_secs(2), &mut job).await;
                6
            }
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        app.exit(code);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_free_form_tasks_or_unbound_input() {
        assert!(instruction("run arbitrary text").is_none());
        assert!(check_action("open_app").is_err());
        assert!(!focused());
    }
}

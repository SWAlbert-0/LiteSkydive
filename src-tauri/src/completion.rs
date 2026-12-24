//! `done` is a claim about the current task, never an input permission.
use crate::{
    config::AppConfig,
    interaction::labels,
    lifecycle::{scene_change, Decision, Job},
    playbook::{consult_vision_supervisor, known_app},
    selection::{classify_window, effective_goal, CompletionGoal, WindowRole},
    win_native::{capture_primary_screen, CaptureResult},
};

pub(crate) enum Verdict {
    Verified,
    Reobserve,
    Unverified(String),
}

pub(crate) fn launcher_only(task: &str, notes: &[String]) -> bool {
    let goal = notes
        .iter()
        .rev()
        .find(|note| {
            [
                "启动器",
                "开始游戏",
                "进入游戏",
                "启动游戏",
                "换成",
                "改成",
                "我说的是",
            ]
            .iter()
            .any(|s| note.contains(s))
        })
        .map(String::as_str)
        .unwrap_or(task);
    let goal = goal.trim_end_matches(['。', '！', ' ', '.', '!']);
    let Some((before, after)) = goal.rsplit_once("启动器") else {
        return false;
    };
    ["", "即可", "就行", "后停止", "就可以了"].contains(&after)
        && ["打开", "启动", "只开", "激活", "切换到"]
            .iter()
            .any(|s| before.contains(s))
        && ![
            "进入游戏",
            "开始游戏",
            "启动游戏",
            "登录",
            "日常",
            "然后",
            "不要打开",
        ]
        .iter()
        .any(|s| before.contains(s))
}

fn incompatible(task: &str, notes: &[String], title: &str, anchors: &str) -> bool {
    let text = anchors.replace(' ', "");
    if [
        "启动失败",
        "网络错误",
        "连接失败",
        "加载失败",
        "发生错误",
        "未响应",
        "重试",
        "权限不足",
        "无法启动",
    ]
    .iter()
    .any(|word| text.contains(word))
    {
        return true;
    }
    let role = classify_window(title, &text, task, notes);
    if matches!(role, WindowRole::WrongApp | WindowRole::Updater) {
        return true;
    }
    if launcher_only(task, notes) {
        return role != WindowRole::Launcher && !named_launcher(task, notes, title, anchors);
    }
    if known_app(task).is_none() && !notes.iter().any(|s| known_app(s).is_some()) {
        return false;
    }
    let goal = effective_goal(task, notes);
    match goal {
        CompletionGoal::ReachLogin => role != WindowRole::LoginScreen,
        CompletionGoal::ReachMainScreen => role != WindowRole::TargetApp,
        CompletionGoal::OpenWindow => {
            !matches!(role, WindowRole::TargetApp | WindowRole::LoginScreen)
        }
    }
}

// A local shortcut is used only for an unambiguous, explicitly named launcher.
// A button elsewhere on the desktop or a generic launcher title is insufficient.
fn named_launcher(task: &str, notes: &[String], title: &str, anchors: &str) -> bool {
    if !notes.is_empty() || !launcher_only(task, notes) {
        return false;
    }
    let title = title.trim();
    let name = title
        .strip_suffix("启动器")
        .unwrap_or(title)
        .trim_end_matches([' ', '-', '的']);
    if name.chars().count() < 2 || !task.contains(name) {
        return false;
    }
    crate::app_launch::direct_name(task).is_some_and(|requested| {
        requested.strip_suffix("启动器").unwrap_or(requested).trim() == name
    }) && labels(anchors)
        .iter()
        .any(|s| matches!(s.replace(' ', "").as_str(), "开始游戏" | "启动游戏"))
}

pub(crate) fn launch_button(anchors: &str) -> Option<(i32, i32)> {
    let mut found = None;
    for part in anchors.split('「').skip(1) {
        let (name, coords) = part.split_once("」(")?;
        if !matches!(name.replace(' ', "").as_str(), "开始游戏" | "启动游戏") {
            continue;
        }
        let (x, y) = coords.split_once(')')?.0.split_once(',')?;
        let (x, y) = (x.parse().ok()?, y.parse().ok()?);
        if found.is_some() || !(1..1000).contains(&x) || !(1..1000).contains(&y) {
            return None;
        }
        found = Some((x, y));
    }
    found
}

fn launcher_still_ready(old: &str, new: &str, old_fp: &[u8], new_fp: &[u8]) -> Option<(i32, i32)> {
    let (x, y) = launch_button(old)?;
    let (nx, ny) = launch_button(new)?;
    if x.abs_diff(nx) > 8 || y.abs_diff(ny) > 8 || labels(old) != labels(new) {
        return None;
    }
    if [
        "确定", "取消", "关闭", "登录", "确认", "更新", "错误", "失败",
    ]
    .iter()
    .any(|s| new.contains(s))
    {
        return None;
    }
    match scene_change(old_fp, new_fp, Some((nx as f64, ny as f64)), &[]) {
        None => Some((nx, ny)),
        // Only tolerate a broad background change. A compact central modal is ambiguous.
        Some("center_changed")
            if crate::win_native::frame_diff_ratio(old_fp, new_fp) > 0.18
                && crate::lifecycle::classify_change(
                    old_fp,
                    new_fp,
                    Some((nx as f64, ny as f64)),
                    &[],
                    false,
                )
                .is_none() =>
        {
            Some((nx, ny))
        }
        _ => None,
    }
}

fn same_outcome(old: &str, new: &str, old_fp: &[u8], new_fp: &[u8]) -> bool {
    let delta = scene_change(old_fp, new_fp, None, &[]);
    if delta.is_some() {
        return false;
    }
    // Reject small but semantically significant page changes missed by the coarse fingerprint.
    let (a, b) = (labels(old), labels(new));
    if a.is_empty() || b.is_empty() {
        return old_fp == new_fp && a == b;
    }
    let same = a.iter().filter(|label| b.contains(label)).count();
    same * 4 >= a.len().max(b.len()) * 3
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn verify(
    cfg: &AppConfig,
    job: &Job,
    decision: &Decision,
    cap: &CaptureResult,
    title: &str,
    task: &str,
    notes: &[String],
    history: &[String],
    ocr: &str,
) -> Verdict {
    if !decision.current(job) {
        return Verdict::Reobserve;
    }
    if incompatible(task, notes, title, ocr) {
        return Verdict::Unverified("当前窗口、错误提示或登录状态与目标不符".into());
    }
    let local = named_launcher(task, notes, title, ocr)
        && launch_button(ocr).is_some()
        && ![
            "确定", "取消", "关闭", "登录", "确认", "更新", "错误", "失败",
        ]
        .iter()
        .any(|s| ocr.contains(s));
    if !local {
        let Some(review) = decision.while_current(job,consult_vision_supervisor(
            cfg, &cap.data_url, task, notes, history, ocr,
            "仅核实任务要求的终态，必须有独立画面证据。只要求打开启动器时无需进入游戏。错误页或遮挡不得判完成。输出 completed 布尔值和 nextAction。", &[],
        )).await else {return Verdict::Reobserve;};
        if !decision.current(job) {
            return Verdict::Reobserve;
        }
        match review {
            Some(a) if a.completed && a.action.as_ref().is_some_and(|p| p.action == "done") => (),
            Some(a) => return Verdict::Unverified(a.diagnosis),
            None => return Verdict::Unverified("视觉复核不可用".into()),
        }
    }
    // Read live pixels, even if the stream has only a stale static frame after a long review.
    let width = cfg.capture_max_width;
    let Ok(Ok((live, text))) = tokio::task::spawn_blocking(move || {
        let live = capture_primary_screen(width)?;
        let text = live.ocr_summary().0;
        Ok::<_, String>((live, text))
    })
    .await
    else {
        return Verdict::Unverified("无法重新读取终态画面".into());
    };
    if !decision.current(job)
        || (live.screen_width, live.screen_height) != (cap.screen_width, cap.screen_height)
    {
        return Verdict::Reobserve;
    }
    if incompatible(task, notes, title, &text) {
        return Verdict::Unverified("复核期间出现错误或目标界面发生变化".into());
    }
    let still_valid = if local {
        let hwnd = crate::selection::foreground().0;
        named_launcher(task, notes, title, &text)
            && launcher_still_ready(ocr, &text, &cap.fingerprint, &live.fingerprint).is_some_and(
                |(x, y)| {
                    crate::win_native::point_in_window(
                        hwnd,
                        x * live.screen_width as i32 / 1000,
                        y * live.screen_height as i32 / 1000,
                    )
                },
            )
    } else {
        same_outcome(ocr, &text, &cap.fingerprint, &live.fingerprint)
    };
    if !still_valid || !decision.current(job) {
        decision.trace(job, cap.frame_id, "discard=terminal_evidence_changed");
        return Verdict::Reobserve;
    }
    Verdict::Verified
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn launcher_goal_is_distinct_from_starting_game() {
        let task = "找到银翼工坊的快捷方式，启动该游戏的启动器";
        let text = "「开始游戏」(700,800)";
        assert!(named_launcher(task, &[], "银翼工坊启动器", text));
        assert!(named_launcher(task, &[], "银翼工坊", text));
        assert!(launcher_still_ready(text, text, &[0; 2560], &[0; 2560]).is_some());
        assert!(launcher_still_ready(
            text,
            "「开始游戏」(700,800) 「确认」(150,150)",
            &[0; 2560],
            &[0; 2560]
        )
        .is_none());
        assert!(
            launcher_still_ready(text, "「开始游戏」(64,190)", &[0; 2560], &[0; 2560]).is_none()
        );
        assert!(!named_launcher(task, &[], "其他启动器", text));
        assert!(!launcher_only("打开启动器，启动星海纪元", &[]));
        assert!(!launcher_only(task, &["改成进入游戏".into()]));
        assert!(incompatible("启动星海纪元", &[], "通用游戏启动器", text));
        assert!(incompatible(
            "进入星海纪元主界面",
            &["别再点那个图标".into()],
            "星海纪元",
            "扫码登录"
        ));
        let base = vec![0; 2560];
        let mut animated = base.clone();
        for y in 12..25 {
            animated[y * 64 + 10..y * 64 + 54].fill(230);
        }
        assert_eq!(
            launcher_still_ready(text, text, &base, &animated),
            Some((700, 800))
        );
        let mut modal = base.clone();
        for y in 17..24 {
            modal[y * 64 + 25..y * 64 + 40].fill(230);
        }
        assert_eq!(launcher_still_ready(text, text, &base, &modal), None);
        assert!(incompatible("进入星海纪元主界面", &[], "星海纪元", "扫码登录"));
        assert!(incompatible(task, &[], "银翼工坊启动器", "启动失败"));
        assert!(!incompatible(task, &[], "银翼工坊启动器", text));
    }
    #[test]
    fn same_window_error_or_modal_cannot_inherit_success() {
        let a = vec![0; 2560];
        let mut b = a.clone();
        let ok = "「已打开」(22,88)";
        assert!(same_outcome(ok, ok, &a, &b));
        assert!(!same_outcome(ok, "「错误」(22,88)", &a, &b));
        for y in 15..26 {
            b[y * 64 + 25..y * 64 + 41].fill(200);
        }
        assert!(!same_outcome(ok, ok, &a, &b));
    }
}

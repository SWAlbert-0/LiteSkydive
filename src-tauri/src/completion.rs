//! `done` is a claim about the current task, never an input permission.
use crate::{
    config::AppConfig,
    interaction::labels,
    lifecycle::{scene_change, Decision, Job},
    playbook::{consult_vision_supervisor, known_app},
    selection::{classify_window, effective_goal, CompletionGoal, WindowRole},
    win_native::{capture_screen_for_monitor, CaptureResult},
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

#[cfg(test)]
fn launcher_still_ready(old: &str, new: &str, old_fp: &[u8], new_fp: &[u8]) -> Option<(i32, i32)> {
    launcher_still_ready_with_options(old, new, old_fp, new_fp, false)
}

fn launcher_still_ready_with_options(
    old: &str,
    new: &str,
    old_fp: &[u8],
    new_fp: &[u8],
    mask_overlay_rim: bool,
) -> Option<(i32, i32)> {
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
    let masked;
    let cmp_fp = if mask_overlay_rim {
        masked = crate::lifecycle::mask_overlay_edge_rim(old_fp, new_fp);
        masked.as_slice()
    } else {
        new_fp
    };
    match scene_change(old_fp, cmp_fp, Some((nx as f64, ny as f64)), &[]) {
        None => Some((nx, ny)),
        // Only tolerate a broad background change. A compact central modal is ambiguous.
        Some("center_changed")
            if crate::win_native::frame_diff_ratio(old_fp, cmp_fp) > 0.18
                && crate::lifecycle::classify_change(
                    old_fp,
                    cmp_fp,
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

#[cfg(test)]
fn same_outcome(old: &str, new: &str, old_fp: &[u8], new_fp: &[u8]) -> bool {
    same_outcome_with_options(old, new, old_fp, new_fp, false).is_ok()
}

fn same_outcome_with_options(
    old: &str,
    new: &str,
    old_fp: &[u8],
    new_fp: &[u8],
    mask_overlay_rim: bool,
) -> Result<(), &'static str> {
    let masked;
    let cmp_fp = if mask_overlay_rim {
        masked = crate::lifecycle::mask_overlay_edge_rim(old_fp, new_fp);
        masked.as_slice()
    } else {
        new_fp
    };
    if let Some(delta) = scene_change(old_fp, cmp_fp, None, &[]) {
        return Err(delta);
    }
    // Reject small but semantically significant page changes missed by the coarse fingerprint.
    let (a, b) = (labels(old), labels(new));
    if a.is_empty() || b.is_empty() {
        return if old_fp == cmp_fp && a == b {
            Ok(())
        } else {
            Err("empty_ocr_fp_changed")
        };
    }
    let same = a.iter().filter(|label| b.contains(label)).count();
    if same * 4 >= a.len().max(b.len()) * 3 {
        Ok(())
    } else {
        Err("ocr_labels_changed")
    }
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
    // Read live pixels on the same monitor, even if the stream has only a stale static frame after a long review.
    let width = cfg.capture_max_width;
    let mon = cap.monitor_rect();
    let Ok(Ok((live, text))) = tokio::task::spawn_blocking(move || {
        let live = capture_screen_for_monitor(mon, width)?;
        let text = live.ocr_summary().0;
        Ok::<_, String>((live, text))
    })
    .await
    else {
        return Verdict::Unverified("无法重新读取终态画面".into());
    };
    if !decision.current(job) || live.monitor_rect() != cap.monitor_rect() {
        return Verdict::Reobserve;
    }
    if incompatible(task, notes, title, &text) {
        return Verdict::Unverified("复核期间出现错误或目标界面发生变化".into());
    }
    let mask_overlay_rim = !cfg.exclude_overlay_from_capture && cfg.show_edge_glow;
    let outcome_check: Result<(), &'static str> = if local {
        let hwnd = crate::selection::foreground().0;
        let ok = named_launcher(task, notes, title, &text)
            && launcher_still_ready_with_options(
                ocr,
                &text,
                &cap.fingerprint,
                &live.fingerprint,
                mask_overlay_rim,
            )
            .is_some_and(|(x, y)| {
                let (px, py) = live.monitor_rect().norm_to_physical(x as f64, y as f64);
                crate::win_native::point_in_window(hwnd, px, py)
            });
        if ok { Ok(()) } else { Err("launcher_not_ready") }
    } else {
        same_outcome_with_options(ocr, &text, &cap.fingerprint, &live.fingerprint, mask_overlay_rim)
    };
    if let Err(why) = outcome_check {
        decision.trace(
            job,
            cap.frame_id,
            &format!("discard=terminal_evidence_changed reason={why}"),
        );
        return Verdict::Reobserve;
    }
    if !decision.current(job) {
        decision.trace(job, cap.frame_id, "discard=terminal_evidence_changed reason=context");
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

    #[test]
    fn visible_overlay_edge_glow_does_not_invalidate_stable_terminal_outcome() {
        let a = vec![24u8; 2560];
        let mut rim_pulsed = a.clone();
        // Simulate OverlayApp breathing blue glow along the 1-cell outer border
        for y in 0..40 {
            for x in 0..64 {
                if x == 0 || x == 63 || y == 0 || y == 39 {
                    rim_pulsed[y * 64 + x] = 140;
                }
            }
        }
        // Empty-OCR case: strict mode rejects rim diff; masked mode accepts stable interior
        assert!(same_outcome_with_options("", "", &a, &rim_pulsed, false).is_err());
        assert!(same_outcome_with_options("", "", &a, &rim_pulsed, true).is_ok());
        // Labeled page case: pulsing rim passes with mask enabled
        let ok = "「Issues」(180,190) 「New issue」(820,250)";
        assert!(same_outcome_with_options(ok, ok, &a, &rim_pulsed, true).is_ok());

        // Real corner toast/popup touching the edge MUST still fail even with rim mask enabled
        let mut corner_toast = rim_pulsed.clone();
        for y in 30..39 {
            for x in 48..63 {
                corner_toast[y * 64 + x] = 220;
            }
        }
        assert!(same_outcome_with_options(ok, ok, &a, &corner_toast, true).is_err());

        // Real center dialog MUST still fail even with rim mask enabled
        let mut center_dialog = rim_pulsed.clone();
        for y in 15..25 {
            for x in 24..40 {
                center_dialog[y * 64 + x] = 220;
            }
        }
        assert!(same_outcome_with_options(ok, ok, &a, &center_dialog, true).is_err());

        // OCR drift MUST still fail even with rim mask enabled
        assert!(same_outcome_with_options(ok, "「404 Not Found」(400,300)", &a, &rim_pulsed, true).is_err());
    }
}

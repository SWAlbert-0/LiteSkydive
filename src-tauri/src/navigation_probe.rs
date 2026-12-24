//! Bounded, hover-only local exploration. Selection::check remains the only launch gate.
use super::*;
use crate::{
    interaction::cursor_restricted,
    lifecycle::{Decision, Job},
    observation::inspect,
    usage::{Stage, TurnGuard},
    win_native::{get_cursor_pos, is_target_point_uipi_blocked, send_mouse_move, CaptureResult},
};
use std::time::Duration;

impl Selection {
    pub fn progress(&self) -> String {
        let phase = match &self.stage {
            SelectionStage::Idle => return String::new(),
            SelectionStage::DiscoveredCandidates => "目标归属未核实",
            SelectionStage::NameConfirmed(_) => "名称已确认，尚须核实选中框",
            SelectionStage::SwitchRequested(_) => "已请求切换，等待新帧选中证据",
            SelectionStage::SelectionVerified(_) => "曾核对选中，执行前需重新验证",
            SelectionStage::LaunchPending { .. } => "尚未发送启动输入",
            SelectionStage::LaunchDispatched { .. } => "启动已发送，等待目标窗口，勿重复",
            SelectionStage::OutcomeVerified { .. } => "窗口身份已确认，核对剩余任务",
        };
        let candidate = self
            .candidate
            .map(|(_, x, y)| format!("，候选({x:.0},{y:.0})"))
            .unwrap_or_default();
        format!(
            "\n本地任务状态：{phase}{candidate}，已查{}项，连续拒绝{}次。",
            self.scan.len(),
            self.refusals
        )
    }

    pub(super) fn record_label(
        &mut self,
        id: isize,
        x: f64,
        y: f64,
        name: Option<&str>,
        target: bool,
    ) {
        let known = self
            .scan
            .iter()
            .position(|&(w, a, b, _)| w == id && (a - x).hypot(b - y) < 18.);
        let label = name.unwrap_or("未确认目标").to_owned();
        if let Some(i) = known {
            if name.is_some() {
                self.scan[i].3 = label;
            }
        } else {
            self.scan.push((id, x, y, label));
            if self.scan.len() > 20 {
                self.scan.remove(0);
            }
        }
        if !target {
            return;
        }
        if self.candidate != Some((id, x, y)) {
            self.refusals = 0;
        }
        self.candidate = Some((id, x, y));
        let ev = CandidateEvidence {
            revision: self.context_revision,
            hwnd: id,
            bounds: self.layout.and_then(|(lid, r)| (lid == id).then_some(r)),
            frame_id: self.context_frame_id,
            point: (x, y),
            name: name.map(str::to_owned),
            source: EvidenceKind::HoverTooltip,
        };
        self.candidate_evidence = Some(ev.clone());
        self.stage = SelectionStage::NameConfirmed(ev);
        self.hint = "\n已通过新增提示核对目标名称。尚未点击，切换后须核对选中框。".into();
    }

    /// Only the proposed point may receive a move. A later point needs its own
    /// model proposal and a fresh pre-input check.
    #[allow(clippy::too_many_arguments)]
    pub async fn hover(
        &mut self,
        job: &Job,
        decision: &Decision,
        cap: &CaptureResult,
        plan: &AgentActionPlan,
        window: &(isize, String),
        task: &str,
        notes: &[String],
        launches: &mut crate::app_launch::LaunchState,
        turn: &mut TurnGuard,
    ) -> Result<usize, String> {
        let (x, y) = plan.x.zip(plan.y).ok_or("悬停缺少位置")?;
        let id = window.0;
        let _probe = turn.stage(Stage::Probe);
        let point = (
            (x * cap.screen_width as f64 / 1000.).round() as i32,
            (y * cap.screen_height as f64 / 1000.).round() as i32,
        );
        let untouched = |expected: (i32, i32)| {
            let actual = get_cursor_pos();
            actual.0.abs_diff(expected.0) <= 3 && actual.1.abs_diff(expected.1) <= 3
        };
        let cursor = get_cursor_pos();
        if cursor_restricted()
            || is_target_point_uipi_blocked(point.0, point.1)
            || !crate::win_native::point_in_window(id, point.0, point.1)
            || !decision.validate_input(job, cap, plan)
            || !decision.current(job)
            || !untouched(cursor)
        {
            return Err("stale_input".into());
        }
        send_mouse_move(point.0, point.1)?;
        turn.input_succeeded();
        decision.trace(job, cap.frame_id, "hover_input=1");
        self.commit_input();
        if !self.pending || self.hover.is_none() {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if !decision.current(job) || !untouched(point) {
                return Err("stale_input".into());
            }
            launches.record_probe(id, x, y, None, false);
            return Ok(1);
        }
        let base = &self.hover.as_ref().unwrap().3;
        let mut previous = None;
        let mut stable = None;
        // Slow tooltips may first appear after the old single 700ms sample.
        for delay in [280, 140, 200, 240, 160] {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            if !untouched(point) || !decision.current(job) || cursor_restricted() {
                return Err("stale_input".into());
            }
            let Some(after) = inspect(id, x, y).await else {
                break;
            };
            let mut added = Self::near(&after.anchors, x, y, 95.);
            added.retain(|s| {
                !base.contains(s) && !launch_intent(s) && !s.contains(['×', '联', '+', '/'])
            });
            added.sort();
            added.dedup();
            if added.len() != 1 {
                previous = None;
                continue;
            }
            let next = added.pop();
            if previous == next {
                stable = next;
                break;
            }
            previous = next;
        }
        if !decision.current(job) || !untouched(point) {
            return Err("stale_input".into());
        }
        let target = stable
            .as_deref()
            .is_some_and(|s| Self::exact_name(task, notes, s));
        // A stable, bounded label is an observation even for completely new apps.
        // Its presence alone never grants permission to click or launch.
        let label = stable.as_deref().filter(|s| {
            !s.is_empty() && s.chars().count() <= 48 && !s.chars().any(char::is_control)
        });
        let target = target && label.is_some();
        self.record_label(id, x, y, label, target);
        launches.record_probe(id, x, y, label, target);
        decision.trace(
            job,
            cap.frame_id,
            &format!(
                "local_hover=1 target={target} recognized={}",
                label.is_some()
            ),
        );
        Ok(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn round17_switch_reobserve_revalidate_and_launch_once() {
        let win = (7, "通用游戏启动器".to_string());
        let mut gate = Selection::default();
        let rail = vec![
            (142, 467),
            (142, 520),
            (142, 572),
            (142, 625),
            (142, 677),
            (862, 191),
        ];
        gate.eval_seed(true, Some((7, (0, 0, 1280, 800))), rail, vec![], None, None);
        gate.refusals = 2;
        gate.bind_context(0, 1);
        // Each point comes from a separate simulated proposal, not a generated sweep.
        let probes = [(142., 467.), (142., 520.), (142., 572.), (142., 625.)];
        for (i, (x, y)) in probes.into_iter().enumerate() {
            gate.record_label(
                7,
                x,
                y,
                Some(["风起之境", "潮汐边界", "苍穹旅人", "星海纪元"][i]),
                i == 3,
            );
        }
        assert_eq!(gate.refusals, 0);
        gate.hover = Some((7, 142., 625., vec![]));
        let switch = crate::agent::parse_actions_from_raw(
            r#"{"action":"click","x":142,"y":625,"reason":"切换图标"}"#,
        )
        .unwrap()
        .remove(0);
        assert!(
            gate.check_with(
                &switch,
                "启动星海纪元",
                &[],
                &[],
                "「星海纪元」(174,625)",
                &win,
                false,
                || win.clone(),
                |_, _, _| async { None },
                |_| async { Err("不应调用视觉复核".into()) },
                false
            )
            .await
        );
        gate.commit_input();
        gate.record_effect("click", 7, "「星海纪元」(174,625)");
        gate.record_effect("wait", 7, "");
        assert!(gate
            .last_effect
            .as_ref()
            .unwrap()
            .summary(7, 1, "")
            .contains("还没有新帧"));
        assert!(gate
            .last_effect
            .as_ref()
            .unwrap()
            .summary(7, 2, "「星海纪元」(174,625)")
            .contains("文字未变"));
        assert!(gate.progress().contains("等待新帧"));
        gate.bind_context(0, 2);
        gate.reobserve(true, &[0; 2560]);
        gate.check_retained_frame(&[0; 2560]);
        let mut moved = gate.clone();
        moved.reobserve(true, &[0; 2560]);
        moved.check_retained_frame(&[255; 2560]);
        assert!(moved.candidate.is_none() && moved.scan.is_empty());
        assert!(gate.progress().contains("142,625"));
        assert_eq!(gate.scan.len(), 4);
        let launch = crate::agent::parse_actions_from_raw(
            r#"{"action":"click","x":756,"y":706,"reason":"开始游戏"}"#,
        )
        .unwrap()
        .remove(0);
        for (y, ok) in [(520, false), (625, true), (625, false)] {
            let approved=gate.check_with(&launch,"启动星海纪元",&[],&[],"「开始游戏」(756,706)",&win,false,||win.clone(),|_,_,_|async{None},|_|async move{Ok(serde_json::json!({"kind":"execute","selectedName":"","evidenceSource":"selectedTab","evidence":"侧边框选中状态","x":142,"y":y}))},false).await;
            assert_eq!(approved, ok);
            if approved {
                gate.commit_input();
            }
        }
        assert_eq!(gate.awaiting, Some(7));
        gate.steer("改成风起之境");
        assert!(gate.candidate.is_none() && gate.scan.is_empty() && gate.awaiting.is_none());
    }
}

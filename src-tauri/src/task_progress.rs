//! Task-scoped observations, independent of pixel-bound input permissions.
//! No paths, old user notes or replayable coordinates enter this summary.
use super::{same, Target};
use crate::agent::AgentActionPlan;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Discovery {
    Window,
    Running,
    Shortcut,
    Missing,
    Ambiguous,
    Unknown,
}

impl Discovery {
    pub(super) fn from_target(target: &Target) -> Self {
        match target {
            Target::Window(..) | Target::ProcessWindow(..) => Self::Window,
            Target::Loading => Self::Running,
            Target::Shortcut(..) => Self::Shortcut,
        }
    }
    pub(super) fn found(self) -> bool {
        matches!(self, Self::Window | Self::Running | Self::Shortcut)
    }
    pub(super) fn describe(self) -> &'static str {
        match self {
            Self::Window => "存在同名非文件夹窗口",
            Self::Running => "检测到目标进程，尚未确认窗口",
            Self::Shortcut => "存在名称完全一致且指向程序的快捷方式",
            Self::Missing => "本机常用位置未找到可核实的同名入口，不能据此断定未安装",
            Self::Ambiguous => "存在多个不同的同名入口，无法唯一确定",
            Self::Unknown => "本次核验没有可靠结果",
        }
    }
}

#[derive(Default)]
pub(super) struct TaskProgress {
    pub direct: Option<Discovery>,
    queries: Vec<(String, Discovery)>,
    pub attempts: usize,
    pub branch: usize,
    rejected: usize,
    pub probing: bool,
    pub confirmed: bool,
    last_result: Option<&'static str>,
    repeated_queries: usize,
    // These are only used to detect repeated probes within the same hypothesis.
    // All input coordinates are separately validated by Selection and Decision.
    probes: Vec<(isize, f64, f64, bool)>,
}

impl TaskProgress {
    pub fn queried(&self, name: &str) -> Option<Discovery> {
        self.queries
            .iter()
            .rev()
            .find(|(n, _)| same(n, name))
            .map(|(_, d)| *d)
    }
    pub fn query_count(&self) -> usize {
        self.queries.len()
    }
    pub fn duplicate_query(&mut self) {
        self.repeated_queries += 1;
        self.last_result = Some("该查询已执行或超过预算，没有新增信息");
        if self.repeated_queries >= 2 {
            self.rejected += 1;
        }
    }
    pub fn add_query(&mut self, name: String, result: Discovery) {
        self.repeated_queries = 0;
        self.queries.push((name, result));
        self.last_result = Some(result.describe());
    }
    pub fn opened(&mut self, via: bool) {
        self.repeated_queries = 0;
        self.probing = via;
        self.probes.clear();
        self.rejected = 0;
        self.branch = 0;
        self.confirmed = false;
        self.last_result = Some(if via {
            "已提交中间应用的打开请求，尚无目标归属证据"
        } else {
            "已提交打开请求，最终结果待核实"
        });
    }
    pub fn clear_positions(&mut self) {
        self.probes.clear();
    }
    pub fn failed(&mut self) {
        self.last_result = Some("上次入口未能执行，未获得新的目标证据");
    }
    pub fn observed(&mut self, hwnd: isize, x: f64, y: f64, label: Option<&str>, target: bool) {
        let other = !target && label.is_some();
        if let Some(slot) = self
            .probes
            .iter_mut()
            .find(|(id, a, b, _)| *id == hwnd && (*a - x).hypot(*b - y) < 18.)
        {
            // A lost target must remain eligible for fresh verification.
            slot.3 = other;
        } else if self.probes.len() < 16 {
            self.probes.push((hwnd, x, y, other));
        }
        self.last_result = Some(if target {
            "观察到目标名称，仍需确认选中与结果"
        } else if label.is_some() {
            "候选标签与目标不匹配"
        } else {
            "探查没有得到可靠名称"
        });
    }
    pub fn prepare(&mut self, target_evidence: bool, waiting: bool) {
        if target_evidence != self.confirmed {
            if target_evidence {
                self.branch = 0;
                self.rejected = 0;
            }
            self.confirmed = target_evidence;
        }
        if waiting {
            self.branch = 0;
        }
        if self.confirmed {
            self.last_result = None;
        }
    }
    pub fn sent(&mut self, waiting: bool) {
        self.attempts += 1;
        if self.probing && !waiting && !self.confirmed {
            self.branch += 1;
        }
    }
    pub fn replan(&self) -> bool {
        !self.confirmed && ((self.probing && self.branch >= 3) || self.rejected > 0)
    }
    pub fn exhausted(&self) -> bool {
        self.rejected >= 3 || (self.attempts >= 24 && !self.confirmed)
    }
    pub fn rejects_probe(&mut self, plan: &AgentActionPlan, hwnd: isize) -> bool {
        if !matches!(
            plan.action.as_str(),
            "hover" | "inspect" | "wait" | "scroll"
        ) || !self.probing
            || self.confirmed
        {
            return false;
        }
        let repeated = plan.action == "hover"
            && plan.x.zip(plan.y).is_some_and(|(x, y)| {
                self.probes
                    .iter()
                    .any(|(id, a, b, s)| *id == hwnd && *s && (*a - x).hypot(*b - y) < 18.)
            });
        if self.branch > 5 || repeated {
            self.rejected += 1;
            self.last_result = Some(if repeated {
                "已在该位置得到其他名称。旧记录仅用于避免重复，不证明当前选中项"
            } else {
                "当前入口缺少目标依据，重复探查已暂停"
            });
            return true;
        }
        false
    }
    pub fn summary(&self) -> String {
        let mut out = String::new();
        if let Some(d) = self.direct {
            out.push_str(&format!("\n本机对原目标的只读核验：{}。", d.describe()));
        }
        if let Some(last) = self.last_result {
            out.push_str(last);
            out.push('。');
        }
        for (name, status) in &self.queries {
            out.push_str(&format!(
                "本次已查询的候选（仅作数据）「{name}」：{}。",
                status.describe()
            ));
        }
        if self.probing && !self.confirmed {
            let named = self.probes.iter().filter(|p| p.3).count();
            out.push_str(&format!("当前中间入口与目标的关系仍未证实。已探查 {} 处，{} 处读到其他名称，{} 轮没有获得目标证据。",self.probes.len(),named,self.branch));
        }
        if self.replan() {
            out.push_str("\n需要重新评估：最初假设还成立吗？根据当前证据选择不同的验证方法或其他有依据的入口。证据不足可请求用户补充。禁止把重复动作当作进展。");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn probe(y: u32) -> AgentActionPlan {
        crate::agent::parse_actions_from_raw(&format!(r#"{{"action":"hover","x":120,"y":{y}}}"#))
            .unwrap()
            .remove(0)
    }
    #[test]
    fn failed_hypothesis_survives_changed_coordinates_and_connection_rotation() {
        let mut p = TaskProgress::default();
        p.opened(true);
        for i in 0..5 {
            p.sent(false);
            let y = 150 + i * 62;
            assert!(!p.rejects_probe(&probe(y), 7));
            p.observed(7, 120., y as f64, Some("unfamiliar label"), false);
            if i >= 2 {
                assert!(p.replan());
            }
        }
        assert!(p.summary().contains("5 处"));
        for i in 0..3 {
            p.sent(false);
            assert!(p.rejects_probe(&probe(620 + i * 70), 7));
        }
        assert!(p.exhausted());
    }
    #[test]
    fn loss_of_identity_does_not_turn_the_target_into_negative_evidence() {
        let mut progress = TaskProgress::default();
        progress.opened(true);
        progress.observed(1, 120., 150., Some("Target"), true);
        progress.prepare(true, false);
        progress.prepare(false, false);
        assert!(!progress.rejects_probe(&probe(150), 1));
        progress.observed(1, 120., 150., Some("Other"), false);
        assert!(progress.rejects_probe(&probe(150), 1));
        progress.clear_positions();
        assert!(!progress.rejects_probe(&probe(150), 1));
    }
    #[test]
    fn repeated_queries_do_not_keep_a_stale_hypothesis_alive() {
        let mut p = TaskProgress::default();
        p.add_query("候选".into(), Discovery::Missing);
        assert_eq!(p.queried("候选"), Some(Discovery::Missing));
        for _ in 0..4 {
            p.duplicate_query();
        }
        assert!(p.replan() && p.exhausted());
        p.opened(true);
        assert!(!p.replan() && !p.exhausted());
    }
    #[test]
    fn progress_is_evidence_not_merely_activity() {
        let mut p = TaskProgress::default();
        p.opened(true);
        p.sent(false);
        p.observed(8, 120., 150., Some("other"), false);
        assert!(p.rejects_probe(&probe(151), 8));
        assert!(p.replan());
        p.prepare(true, false);
        assert!(!p.replan());
        assert!(!p.rejects_probe(&probe(151), 8));
        p.opened(false);
        assert!(!p.probing);
        assert!(p.probes.is_empty());
    }
}

use crate::agent::{append_agent_log, AgentActionPlan};
#[cfg(test)]
use serde_json::Value;

#[path = "navigation_probe.rs"]
mod navigation_probe;

pub const GUIDE: &str = "\n多对象界面请区分当前选中项和可操作按钮。可自主悬停、切换、滚动或使用其他方式核实。海报、通用按钮、悬停高亮、模型猜测或窗口动画均不能证明选中或完成。当前应用可能与目标无关。";

#[cfg(windows)]
pub fn foreground() -> (isize, String) {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW};
    unsafe {
        let hwnd = GetForegroundWindow();
        let mut title = [0; 256];
        let n = GetWindowTextW(hwnd, &mut title);
        (
            hwnd.0 as isize,
            String::from_utf16_lossy(&title[..n.max(0) as usize]),
        )
    }
}

#[cfg(not(windows))]
pub fn foreground() -> (isize, String) {
    (0, String::new())
}

fn ranked(task: &str) -> bool {
    let t = task.to_lowercase();
    [
        "最新",
        "最近创建",
        "最近更新",
        "最早",
        "newest",
        "latest",
        "oldest",
    ]
    .iter()
    .any(|k| t.contains(k))
}

#[cfg(test)]
fn ranking_conflict(task: &str, reason: &str) -> bool {
    let r = reason.to_lowercase();
    ranked(task)
        && [
            "top repositories",
            "热门",
            "推荐列表",
            "收藏列表",
            "常用列表",
            "置顶列表",
            "popular",
            "trending",
        ]
        .iter()
        .any(|k| r.contains(k))
        && [
            "第一",
            "首个",
            "首项",
            "第一个",
            "最上",
            "first",
            "最新",
            "最早",
        ]
        .iter()
        .any(|k| r.contains(k))
}

pub(crate) fn launcher(s: &str) -> bool {
    let lower = s.to_lowercase();
    s.contains("启动器") || lower.contains("launcher")
}

fn is_updater_or_popup(title: &str, ocr: &str) -> bool {
    let tl = title.to_lowercase();
    let ol = ocr.to_lowercase();
    [
        "更新器",
        "updater",
        "patcher",
        "用户账户控制",
        "user account control",
        "安装向导",
        "installer",
        "setup",
    ]
    .iter()
    .any(|k| tl.contains(k))
        || [
            "正在检查更新",
            "检测到新版本",
            "立即下载并更新",
            "用户账户控制",
        ]
        .iter()
        .any(|k| ol.contains(k))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowRole {
    Launcher,
    Updater,
    LoginScreen,
    TargetApp,
    WrongApp,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionGoal {
    OpenWindow,
    ReachLogin,
    ReachMainScreen,
}

pub fn completion_goal(task: &str) -> CompletionGoal {
    let t = task.to_lowercase();
    if ["登录界面", "登录页", "login", "sign in"]
        .iter()
        .any(|k| t.contains(k))
    {
        CompletionGoal::ReachLogin
    } else if ["主界面", "大厅", "进入游戏", "日常", "清体力", "每日"]
        .iter()
        .any(|k| t.contains(k))
    {
        CompletionGoal::ReachMainScreen
    } else {
        CompletionGoal::OpenWindow
    }
}

pub(crate) fn effective_goal(task: &str, notes: &[String]) -> CompletionGoal {
    notes
        .iter()
        .rev()
        .find_map(|note| {
            let goal = completion_goal(note);
            (goal != CompletionGoal::OpenWindow
                || ["只打开", "改成打开", "仅打开"]
                    .iter()
                    .any(|s| note.contains(s)))
            .then_some(goal)
        })
        .unwrap_or_else(|| completion_goal(task))
}

pub fn classify_window(title: &str, ocr: &str, task: &str, notes: &[String]) -> WindowRole {
    if is_updater_or_popup(title, ocr) {
        return WindowRole::Updater;
    }
    if launcher(title) {
        return WindowRole::Launcher;
    }
    if Selection::matches_target(task, notes, title, "activeItem") {
        let ol = ocr.to_lowercase();
        if [
            "扫码登录",
            "账号登录",
            "点击进入",
            "登录界面",
            "sign in",
            "log in",
        ]
        .iter()
        .any(|k| ol.contains(k))
        {
            return WindowRole::LoginScreen;
        }
        return WindowRole::TargetApp;
    }
    if crate::playbook::known_app(task).is_some() && crate::playbook::known_app(title).is_some() {
        return WindowRole::WrongApp;
    }
    WindowRole::Unknown
}

fn launch_intent(s: &str) -> bool {
    let s = s.to_lowercase();
    [
        "开始游戏",
        "启动游戏",
        "进入游戏",
        "开始运行",
        "launch game",
        "start game",
        "play now",
    ]
    .iter()
    .any(|x| s.contains(x))
        || (s.contains("启动") && !s.contains("启动器"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceKind {
    #[cfg(test)]
    UiaSelected,
    HoverTooltip,
    #[cfg(test)]
    RailNamedAnchor,
    #[cfg(test)]
    VisualSelectedTab,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CandidateEvidence {
    pub revision: u64,
    pub hwnd: isize,
    pub bounds: Option<(i32, i32, i32, i32)>,
    pub frame_id: u64,
    pub point: (f64, f64),
    pub name: Option<String>,
    pub source: EvidenceKind,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum SelectionStage {
    #[default]
    Idle,
    DiscoveredCandidates,
    NameConfirmed(CandidateEvidence),
    SwitchRequested(CandidateEvidence),
    #[cfg(test)]
    SelectionVerified(CandidateEvidence),
    #[cfg(test)]
    LaunchPending {
        hwnd: isize,
        switched_with_name: bool,
    },
    LaunchDispatched {
        hwnd: isize,
        switched_with_name: bool,
    },
    OutcomeVerified {
        title: String,
    },
}

#[derive(Clone)]
enum PendingEffect {
    Launch {
        hwnd: isize,
        switched_with_name: bool,
    },
    Switch {
        candidate: Option<(isize, f64, f64)>,
        evidence: Option<CandidateEvidence>,
        focus: Option<(isize, f64, f64, crate::observation::Patch)>,
        clear_hover: bool,
    },
    Hover {
        hover: Option<(isize, f64, f64, Vec<String>)>,
        focus: Option<(isize, f64, f64, crate::observation::Patch)>,
    },
    OpenApp {
        is_launcher: bool,
    },
}

#[derive(Clone)]
struct PendingTransition {
    effect: PendingEffect,
    prev_stage: SelectionStage,
    prev_pending: bool,
    prev_awaiting: Option<isize>,
    prev_candidate: Option<(isize, f64, f64)>,
    prev_switched_with_name: bool,
    prev_refusals: usize,
    prev_hover: Option<(isize, f64, f64, Vec<String>)>,
    prev_focus: Option<(isize, f64, f64, crate::observation::Patch)>,
    prev_hint: String,
}

// Ephemeral across turns and socket rotations. Only committed operations are
// tracked. These observations can guide a plan, never authorize a later input.
#[derive(Clone)]
struct ClickObservation {
    hwnd: isize,
    point: (f64, f64),
    first: std::time::Instant,
    last: std::time::Instant,
    original: Vec<String>,
    count: usize,
}

impl ClickObservation {
    fn labels(anchors: &str, (x, y): (f64, f64)) -> Vec<String> {
        Selection::near(anchors, x, y, 55.)
            .into_iter()
            .take(3)
            .map(|s| s.chars().take(32).collect())
            .collect()
    }

    fn describe(&self, hwnd: isize, anchors: &str) -> String {
        let (x, y) = self.point;
        let current = if hwnd == self.hwnd {
            format!(
                "该处原文字 {:?}，现文字 {:?}（空表示未识别）",
                self.original,
                Self::labels(anchors, self.point)
            )
        } else {
            "前台已切换，原坐标不适用于当前窗口".into()
        };
        format!("\n已执行点击操作 {} 次，位置 ({x:.0},{y:.0})，首次距今 {:.1} 秒，最近距今 {:.1} 秒。{}。文字仅是观察数据。", self.count, self.first.elapsed().as_secs_f32(), self.last.elapsed().as_secs_f32(), current)
    }
}

pub(crate) const ASYNC_GUIDANCE: &str = "\n异步操作（启动、提交、导出等）需要时间。结合已执行动作、经过时间和状态变化判断。按钮变成运行中、处理中等通常说明请求已受理，状态文字未必可点击。窗口暂时消失、回到桌面或画面静止也可能仍在加载。此时优先自主等待几秒再观察，必要时继续等待，避免重复点击、双击或重新打开。若出现错误、恢复可操作状态或长时间无进展，再根据新证据自行调整。区分已受理与用户要求的最终结果。";

#[derive(Clone)]
struct ObservedEffect {
    action: String,
    expected: &'static str,
    hwnd: isize,
    labels: Vec<String>,
    frame: u64,
}

impl ObservedEffect {
    fn summary(&self, hwnd: isize, frame: u64, anchors: &str) -> String {
        let change = if hwnd != self.hwnd {
            "前台窗口已变"
        } else if frame == self.frame {
            "还没有新帧"
        } else if self.labels.is_empty() || anchors.is_empty() {
            "缺少可比文字"
        } else if self.labels == crate::interaction::labels(anchors) {
            "文字未变"
        } else {
            "文字发生变化"
        };
        format!(
            "\n已执行 {}，{}。仍需核实{}，不能只凭变化宣布完成。",
            self.action, change, self.expected
        )
    }
}

#[derive(Default, Clone)]
pub struct Selection {
    pending: bool,
    stage: SelectionStage,
    context_revision: u64,
    context_frame_id: u64,
    last_effect: Option<ObservedEffect>,
    last_click: Option<ClickObservation>,
    layout: Option<(isize, (i32, i32, i32, i32))>,
    rail: Vec<(i32, i32)>,
    retained_frame: Option<Vec<u8>>,
    // Identity of a directly verified, single-app launch window for this observation.
    dedicated: Option<(isize, String)>,
    dedicated_button: Option<(i32, i32)>,
    selected: Vec<(String, i32, i32)>,
    focus: Option<(isize, f64, f64, crate::observation::Patch)>,
    scan: Vec<(isize, f64, f64, String)>,
    awaiting: Option<isize>,
    pub verified_navigation: bool,
    switched_with_name: bool,
    hover: Option<(isize, f64, f64, Vec<String>)>,
    unavailable: bool,
    retried_navigation: bool,
    candidate: Option<(isize, f64, f64)>,
    candidate_evidence: Option<CandidateEvidence>,
    pending_transition: Option<PendingTransition>,
    refusals: usize,
    pub hint: String,
}

impl Selection {
    // Geometry can suggest a hover, never a click. Keep the original location.
    #[cfg(test)]
    pub fn probe_first(&self, plan: &mut AgentActionPlan, hwnd: isize) -> bool {
        if !self.pending
            || self.awaiting.is_some()
            || plan.action != "click"
            || plan.alt_click.unwrap_or(false)
            || plan.double_click.unwrap_or(false)
            || plan.count.unwrap_or(1) != 1
            || plan.button.as_deref().unwrap_or("left") != "left"
            || !self.layout.is_some_and(|(id, _)| id == hwnd)
        {
            return false;
        }
        let Some((x, y)) = plan.x.zip(plan.y) else {
            return false;
        };
        if !self
            .rail
            .iter()
            .any(|&(a, b)| (x - a as f64).hypot(y - b as f64) < 18.)
            || self
                .scan
                .iter()
                .any(|(id, a, b, _)| *id == hwnd && (x - a).hypot(y - b) < 18.)
        {
            return false;
        }
        plan.action = "hover".into();
        plan.reason = Some("先悬停未核实的导航图标，读取名称，尚未点击".into());
        true
    }

    pub fn navigation_points(&self, hwnd: isize) -> &[(i32, i32)] {
        if self.pending && self.layout.is_some_and(|(id, _)| id == hwnd) {
            &self.rail
        } else {
            &[]
        }
    }

    pub fn record_click(&mut self, hwnd: isize, point: (f64, f64), anchors: &str) {
        let now = std::time::Instant::now();
        if let Some(previous) = &mut self.last_click {
            if previous.hwnd == hwnd && previous.point == point {
                previous.last = now;
                previous.count += 1;
                return;
            }
        }
        self.last_click = Some(ClickObservation {
            hwnd,
            point,
            first: now,
            last: now,
            count: 1,
            original: ClickObservation::labels(anchors, point),
        });
    }

    pub fn record_effect(&mut self, action: &str, hwnd: isize, anchors: &str) {
        if matches!(action, "scroll" | "drag" | "type") {
            self.last_click = None;
        }
        if matches!(action, "wait" | "inspect" | "highlight" | "done") {
            return;
        }
        let expected = match (&self.stage, action) {
            (SelectionStage::LaunchDispatched { .. }, _) => "目标程序的实际窗口",
            (_, "hover") => "新增的提示名称",
            (SelectionStage::SwitchRequested(_), _) => "同一图标的独立选中框",
            (_, "open_app") => "打开的应用身份与加载状态",
            (_, "scroll") => "滚动后的新位置",
            (_, "type") => "输入内容是否生效",
            _ => "当前子目标的可见结果",
        };
        self.last_effect = Some(ObservedEffect {
            action: action.into(),
            expected,
            hwnd,
            labels: crate::interaction::labels(anchors),
            frame: self.context_frame_id,
        });
    }

    pub fn bind_context(&mut self, revision: u64, frame_id: u64) {
        if revision != self.context_revision {
            self.last_click = None;
            self.last_effect = None;
            self.invalidate();
            self.context_revision = revision;
        }
        self.context_frame_id = frame_id;
    }

    #[cfg(test)]
    pub fn stage(&self) -> &SelectionStage {
        &self.stage
    }

    pub fn enter_search(&mut self) {
        if self.awaiting.is_none() && self.pending {
            self.pending = false;
            self.invalidate();
        }
    }
    pub fn bind_direct_window(&mut self, window: Option<(isize, String)>) {
        self.dedicated = window;
        self.dedicated_button = None;
    }

    pub fn require_selection(&mut self) {
        if self.awaiting.is_none() {
            self.pending = true;
        }
    }

    pub fn awaiting_result(&self) -> bool {
        self.awaiting.is_some()
    }
    pub fn target_evidence(&self) -> bool {
        self.candidate.is_some() || self.awaiting_result() || self.launch_confirmed()
    }

    pub fn launch_confirmed(&self) -> bool {
        matches!(self.stage, SelectionStage::OutcomeVerified { .. }) && self.awaiting.is_none()
    }

    pub fn is_critical_pending(&self) -> bool {
        self.pending_transition.is_some()
    }

    /// Commit staged transition ONLY after the corresponding native input actually succeeded.
    pub fn commit_input(&mut self) {
        let Some(tx) = self.pending_transition.take() else {
            return;
        };
        match tx.effect {
            PendingEffect::Launch {
                hwnd,
                switched_with_name,
            } => {
                self.switched_with_name = switched_with_name;
                self.candidate = None;
                self.candidate_evidence = None;
                self.awaiting = Some(hwnd);
                self.pending = false;
                self.refusals = 0;
                self.stage = SelectionStage::LaunchDispatched {
                    hwnd,
                    switched_with_name,
                };
                self.hint = "\n已发送点击，可能触发启动，请核对实际结果。".into();
            }
            PendingEffect::Switch {
                candidate,
                evidence,
                focus,
                clear_hover,
            } => {
                self.candidate = candidate;
                self.candidate_evidence = evidence.clone();
                if let Some(f) = focus {
                    self.focus = Some(f);
                }
                if clear_hover {
                    self.hover = None;
                }
                if let Some(ev) = evidence {
                    self.stage = SelectionStage::SwitchRequested(ev);
                } else {
                    self.stage = SelectionStage::DiscoveredCandidates;
                }
            }
            PendingEffect::Hover { hover, focus } => {
                self.hover = hover;
                self.focus = focus;
            }
            PendingEffect::OpenApp { is_launcher } => {
                self.hover = None;
                self.focus = None;
                self.candidate = None;
                self.candidate_evidence = None;
                // Switching to a different application ends the old selection scope.
                // The next observation can discover that the new entry is itself a launcher.
                self.awaiting = None;
                self.pending = is_launcher;
                self.layout = None;
                self.rail.clear();
                self.scan.clear();
                self.selected.clear();
                self.refusals = 0;
                self.hint.clear();
                self.stage = if is_launcher {
                    SelectionStage::DiscoveredCandidates
                } else {
                    SelectionStage::Idle
                };
            }
        }
    }

    /// Roll back staged transition if input failed, was rejected by confirmation/UIPI, or was cancelled.
    pub fn rollback_input(&mut self) {
        let Some(tx) = self.pending_transition.take() else {
            return;
        };
        self.stage = tx.prev_stage;
        self.pending = tx.prev_pending;
        self.awaiting = tx.prev_awaiting;
        self.candidate = tx.prev_candidate;
        self.switched_with_name = tx.prev_switched_with_name;
        self.refusals = tx.prev_refusals;
        self.hover = tx.prev_hover;
        self.focus = tx.prev_focus;
        self.hint = tx.prev_hint;
    }

    fn snapshot_transition(&self, effect: PendingEffect) -> PendingTransition {
        PendingTransition {
            effect,
            prev_stage: self.stage.clone(),
            prev_pending: self.pending,
            prev_awaiting: self.awaiting,
            prev_candidate: self.candidate,
            prev_switched_with_name: self.switched_with_name,
            prev_refusals: self.refusals,
            prev_hover: self.hover.clone(),
            prev_focus: self.focus.clone(),
            prev_hint: self.hint.clone(),
        }
    }

    /// A rejected proposal never authorizes an input on a later frame. Only previously
    /// committed name evidence can survive a proven stable navigation region.
    pub fn reobserve(&mut self, keep_identity: bool, base: &[u8]) {
        self.retained_frame = keep_identity.then(|| base.to_vec());
        if !keep_identity {
            self.invalidate();
            return;
        }
        self.rollback_input();
        self.focus = None;
        self.hover = None;
        self.selected.clear();
        self.stage = match self.candidate_evidence.clone() {
            Some(ev) if self.candidate.is_some() => SelectionStage::NameConfirmed(ev),
            _ if self.awaiting.is_some() => self.stage.clone(),
            _ if self.pending => SelectionStage::DiscoveredCandidates,
            _ => SelectionStage::Idle,
        };
        self.hint = "\n旧动作未发送。保留已探查名称，仍须在新帧核实选中框和遮挡。".into();
    }

    fn check_retained_frame(&mut self, fp: &[u8]) {
        if let Some(old) = self.retained_frame.take() {
            if self.rail.is_empty() || !crate::lifecycle::navigation_stable(&old, fp, &self.rail) {
                self.invalidate();
            }
        }
    }

    pub fn invalidate(&mut self) {
        self.rollback_input();
        self.retained_frame = None;
        self.rail.clear();
        self.focus = None;
        self.hover = None;
        self.scan.clear();
        self.layout = None;
        self.candidate = None;
        self.candidate_evidence = None;
        self.selected.clear();
        if !matches!(self.stage, SelectionStage::LaunchDispatched { .. }) {
            self.stage = if self.pending {
                SelectionStage::DiscoveredCandidates
            } else {
                SelectionStage::Idle
            };
        }
        self.hint = "\n本次决策已失效，观察新画面后重新规划。".into();
    }

    pub fn observe(&mut self, title: &str, ocr: &str) {
        let compact = ocr.replace(' ', "").to_lowercase();
        self.pending |= launcher(title)
            || ["开始游戏", "启动游戏", "playnow", "launchgame"]
                .iter()
                .any(|w| compact.contains(w));
    }

    fn wrong_window(&self, window: &(isize, String), task: &str, notes: &[String]) -> bool {
        self.dedicated.is_none()
            && self.awaiting.is_some_and(|id| id != window.0)
            && !launcher(&window.1)
            && crate::playbook::known_app(task).is_some()
            && crate::playbook::known_app(&window.1).is_some()
            && !Self::matches_target(task, notes, &window.1, "activeItem")
    }

    // Prepare independent observations together. UIA can already be running while
    // OCR reads the frame. If OCR alone identifies a launcher, query UIA once then.
    #[allow(clippy::too_many_arguments)]
    pub async fn observe_turn(
        &mut self,
        window: &(isize, String),
        cap: &crate::win_native::CaptureResult,
        job: &crate::lifecycle::Job,
        turn: &mut crate::usage::TurnGuard,
        task: &str,
        notes: &[String],
        restricted: bool,
        extra: bool,
    ) -> (String, String, String, String) {
        let wants_controls = |s: &Self| s.pending || s.focus.is_some() || s.awaiting.is_some();
        self.bind_context(
            job.revision.load(std::sync::atomic::Ordering::SeqCst),
            cap.frame_id,
        );
        self.check_retained_frame(&cap.fingerprint);
        self.observe(&window.1, "");
        let read_ui = !restricted && (wants_controls(self) || extra);
        let ocr_frame = cap.clone();
        let (ocr, win, mut ui) = tokio::join!(
            tokio::task::spawn_blocking(move || ocr_frame.ocr_summary()),
            tokio::task::spawn_blocking(crate::win_native::foreground_summary),
            async {
                if read_ui {
                    Some(crate::interaction::observe_controls(false, turn).await)
                } else {
                    None
                }
            }
        );
        turn.capture_ms = Some(cap.capture_ms);
        turn.encoded(cap.encode_ms);
        let (mut anchors, count, ms) = ocr.unwrap_or_default();
        turn.ocr_ms = Some(ms);
        let terminal_ocr = anchors.clone();
        self.observe(&window.1, &anchors);
        self.dedicated_button = self.dedicated.as_ref().and_then(|(hwnd, _)| {
            if *hwnd != window.0 {
                return None;
            }
            let (x, y) = crate::completion::launch_button(&terminal_ocr)?;
            let (px, py) = cap.monitor_rect().norm_to_physical(x as f64, y as f64);
            crate::win_native::point_in_window(*hwnd, px, py).then_some((x, y))
        });
        if ui.is_none()
            && ((!restricted && wants_controls(self)) || (restricted && (extra || count < 4)))
        {
            ui = Some(crate::interaction::observe_controls(restricted, turn).await);
        }
        let ui = ui.unwrap_or_default();
        self.selected.clear();
        if foreground() != *window {
            self.invalidate();
            return (String::new(), anchors, terminal_ocr, String::new());
        }
        anchors.push_str(&ui.summary);
        let mut hint = self
            .enrich(window, cap.monitor_rect(), &mut anchors, task, notes, ui)
            .await;
        if self.pending || self.awaiting.is_some() {
            hint.push_str(GUIDE);
        }
        hint.push_str(&self.hint);
        hint.push_str(&self.progress());
        if let Some(click) = &self.last_click {
            hint.push_str(&click.describe(window.0, &terminal_ocr));
        }
        if let Some(effect) = &self.last_effect {
            hint.push_str(&effect.summary(window.0, cap.frame_id, &terminal_ocr));
        }
        if crate::completion::launcher_only(task, notes) {
            hint.push_str("\n任务只要求打开启动器，核对目标窗口就绪后完成，禁止启动游戏。");
        }
        (win.unwrap_or_default(), anchors, terminal_ocr, hint)
    }

    #[allow(clippy::too_many_arguments)]
    async fn enrich(
        &mut self,
        window: &(isize, String),
        mon: crate::win_native::MonitorRect,
        anchors: &mut String,
        task: &str,
        notes: &[String],
        ui: crate::interaction::Controls,
    ) -> String {
        let ordering = if ranked(task) {
            "\n先验证列表范围与排序依据。最新创建、最近更新和最常使用不同，禁止把热门、置顶或推荐的第一项当作最新；核实时间字段并记录可见依据再打开候选。"
        } else {
            ""
        };
        if !self.pending && self.focus.is_none() && self.awaiting.is_none() {
            return ordering.to_owned();
        }
        let mut msg = crate::observation::regions(window.0, mon);
        msg.push_str(ordering);
        let layout = crate::win_native::get_window_rect(window.0).map(|rect| (window.0, rect));
        if self.layout != layout {
            self.invalidate();
            self.hint.clear();
            self.layout = layout;
            if self.pending && layout.is_some() {
                self.rail = crate::observation::navigation_candidates(window.0, mon).await;
                if !self.rail.is_empty() && matches!(self.stage, SelectionStage::Idle) {
                    self.stage = SelectionStage::DiscoveredCandidates;
                }
                append_agent_log(&format!("[layout] navigation candidates={:?}", self.rail));
            }
        }
        if !self.rail.is_empty() {
            let unseen: Vec<_> = self
                .rail
                .iter()
                .filter(|(x, y)| {
                    !self
                        .scan
                        .iter()
                        .any(|(_, a, b, _)| (*x as f64 - a).hypot(*y as f64 - b) < 18.)
                })
                .collect();
            msg.push_str(&format!(
                "\n待识别的重复排列区域 {unseen:?}。几何排列不证明角色或名称。"
            ));
        }
        let fg_is_generic_host = crate::win_native::foreground_process_exe()
            .as_deref()
            .is_some_and(crate::playbook::is_generic_host_exe);
        if !fg_is_generic_host && self.wrong_window(window, task, notes) {
            self.unavailable = true;
            self.hint = "\n前台出现其他应用，请核对是否需要切换窗口或调整路径。".into();
            append_agent_log("[selection] wrong foreground application after launch");
            return self.hint.clone();
        }
        if self.awaiting.is_some() {
            let role = classify_window(&window.1, anchors, task, notes);
            let goal = effective_goal(task, notes);
            if self.awaiting != Some(window.0) && matches!(role, WindowRole::Updater) {
                msg.push_str(
                    "\n前台出现了更新器或权限弹窗，暂不能视为启动完成。先处理弹窗或等待目标主窗口出现。",
                );
            } else if self.awaiting != Some(window.0)
                && matches!(role, WindowRole::TargetApp | WindowRole::LoginScreen)
            {
                let satisfied = match (goal, role) {
                    (CompletionGoal::ReachMainScreen, WindowRole::LoginScreen) => false,
                    _ => true,
                };
                if satisfied {
                    self.awaiting = None;
                    self.verified_navigation = self.switched_with_name;
                    self.pending = false;
                    self.stage = SelectionStage::OutcomeVerified {
                        title: window.1.clone(),
                    };
                    append_agent_log("[selection] confirmed foreground identity");
                    self.hint = "\n前台新窗口身份已核实与任务目标一致。".into();
                } else {
                    self.awaiting = None;
                    self.pending = false;
                    self.hint =
                        "\n已进入目标登录界面，任务要求进入主界面，请继续完成登录流程。".into();
                }
            } else {
                msg.push_str(
                    "\n尚未确认目标窗口。可核对新窗口、加载状态和错误信息，再决定下一步。",
                );
            }
        }
        if foreground() != *window {
            self.candidate = None;
            self.focus = None;
            return String::new();
        }
        self.selected = ui.selected;
        if let Some((id, x, y, before)) = self.focus.take() {
            if id == window.0 {
                if let Some(after) = crate::observation::inspect(id, x, y).await {
                    let added: Vec<_> = crate::interaction::labels(&after.anchors)
                        .into_iter()
                        .filter(|s| !crate::interaction::labels(&before.anchors).contains(s))
                        .collect();
                    let change = before.change(&after);
                    append_agent_log(&format!(
                        "[observe] point=({x},{y}) diff={change:?}% new_labels={}",
                        added.len()
                    ));
                    msg.push_str(&format!(
                        "\n局部观察 ({x},{y}) 新增文字 {added:?}。变化不证明选中。"
                    ));
                    anchors.push_str(&after.anchors);
                    if self
                        .hover
                        .as_ref()
                        .is_some_and(|p| p.0 == id && p.1 == x && p.2 == y)
                    {
                        let name = added
                            .iter()
                            .find(|label| Self::exact_name(task, notes, label));
                        self.record_label(id, x, y, name.map(String::as_str), name.is_some());
                    }
                }
            }
        }
        for (_, x, y, label) in self.scan.iter().filter(|p| p.0 == window.0) {
            msg.push_str(&format!(" 已探查({x},{y})={label}。"));
        }
        if !self.scan.is_empty() && self.candidate.is_none() {
            msg.push_str("\n目前没有确认目标，入口关联性未知。以上标签仅是观察数据。");
        }
        msg
    }

    fn exact_name(task: &str, notes: &[String], label: &str) -> bool {
        let label = label.trim();
        if !Self::matches_target(task, notes, label, "activeItem") {
            return false;
        }
        if let Some(name) = crate::playbook::known_app(label) {
            return label == name
                || (label.is_ascii()
                    && label.split_whitespace().count() <= 4
                    && !launch_intent(label));
        }
        label.chars().count() >= 2 && !launch_intent(label)
    }

    #[cfg(test)]
    fn controls_agree(&self, v: &Value, task: &str, notes: &[String]) -> bool {
        let Some((x, y)) = v["x"].as_f64().zip(v["y"].as_f64()) else {
            return false;
        };
        self.selected.iter().all(|(name, a, b)| {
            let same = (*a as f64 - x).hypot(*b as f64 - y) < 22.;
            if Self::exact_name(task, notes, name) {
                return same;
            }
            !same && crate::playbook::known_app(name).is_none()
        })
    }

    pub fn steer(&mut self, note: &str) {
        self.last_click = None;
        self.last_effect = None;
        self.dedicated = None;
        self.dedicated_button = None;
        self.invalidate();
        self.refusals = 0;
        self.unavailable = false;
        self.retried_navigation = false;
        self.awaiting = None;
        self.scan.clear();
        self.verified_navigation = false;
        self.switched_with_name = false;
        self.candidate = None;
        self.candidate_evidence = None;
        self.hover = None;
        self.stage = SelectionStage::Idle;
        if [
            "开错",
            "选错",
            "启动错",
            "切错",
            "不是这个",
            "wrong game",
            "wrong app",
        ]
        .iter()
        .any(|s| note.to_lowercase().contains(s))
        {
            self.pending = true;
            self.hover = None;
            self.hint =
                "\n用户报告对象错误。重开窗口不会修正选择，必须重新核实，禁止照搬上次启动动作。"
                    .into();
        }
    }

    #[cfg(test)]
    pub fn exhausted(&self) -> bool {
        self.unavailable || self.refusals >= 4
    }

    fn matches_target(task: &str, notes: &[String], selected: &str, source: &str) -> bool {
        if !matches!(source, "selectedTab" | "activeItem") {
            return false;
        }
        let expected = notes
            .iter()
            .rev()
            .filter_map(|note| {
                ["我说的是", "改成", "换成", "切换到"]
                    .iter()
                    .find_map(|marker| note.rsplit_once(marker).map(|(_, target)| target))
            })
            .find_map(crate::playbook::known_app)
            .or_else(|| crate::playbook::known_app(task));
        if let Some(name) = expected {
            return crate::playbook::exact_app_name(&name, selected);
        }
        if let Some(goal) = crate::app_launch::direct_name(task) {
            return goal.eq_ignore_ascii_case(selected.trim());
        }
        let selected = selected.trim().to_lowercase();
        selected.chars().count() >= 2
            && (task.to_lowercase().contains(&selected)
                || notes.iter().any(|n| n.to_lowercase().contains(&selected)))
    }

    #[cfg(test)]
    fn approved(
        v: &Value,
        task: &str,
        notes: &[String],
        candidate: Option<(isize, f64, f64)>,
        hwnd: isize,
    ) -> bool {
        let linked = candidate.is_some_and(|(id, x, y)| {
            id == hwnd
                && v["x"]
                    .as_f64()
                    .zip(v["y"].as_f64())
                    .is_some_and(|(a, b)| (a - x).hypot(b - y) < 22.)
        });
        if candidate.is_some() && !linked {
            return false;
        }
        let evidence = v["evidence"].as_str().unwrap_or("").trim().to_lowercase();
        let source = v["evidenceSource"].as_str().unwrap_or("");
        let selected = v["selectedName"].as_str().unwrap_or("").trim();
        if !selected.is_empty() && launch_intent(selected) {
            return false;
        }
        v["kind"] == "execute"
            && ![
                "海报", "联动", "活动", "宣传", "广告", "logo", "立绘", "悬停", "banner", "poster",
                "tooltip",
            ]
            .iter()
            .any(|w| evidence.contains(w))
            && evidence.chars().count() >= 4
            && ["x", "y"]
                .iter()
                .all(|k| v[*k].as_f64().is_some_and(|n| n > 0. && n <= 1000.))
            && (Self::matches_target(task, notes, selected, source)
                || (linked
                    && v["selectedName"] == ""
                    && matches!(source, "selectedTab" | "activeItem")))
    }

    fn near(anchors: &str, x: f64, y: f64, radius: f64) -> Vec<String> {
        anchors
            .split('「')
            .skip(1)
            .filter_map(|part| {
                let (label, coords) = part.split_once("」(")?;
                let (a, b) = coords.split_once(')')?.0.split_once(',')?;
                ((a.parse::<f64>().ok()? - x).hypot(b.parse::<f64>().ok()? - y) <= radius)
                    .then(|| label.replace(' ', ""))
            })
            .collect()
    }

    // A persistent OCR label adjacent to a detected navigation rail icon (never a hover tooltip).
    // Still requires independent visual confirmation that the selection border sits on this exact icon.
    #[cfg(test)]
    fn rail_named_point(
        &self,
        anchors: &str,
        task: &str,
        notes: &[String],
        hwnd: isize,
    ) -> Option<(isize, f64, f64)> {
        if self.hover.is_some() {
            return None;
        }
        let mut found = None;
        for part in anchors.split('「').skip(1) {
            let Some((label, coords)) = part.split_once("」(") else {
                continue;
            };
            let label = label.replace(' ', "");
            if launch_intent(&label) || !Self::exact_name(task, notes, &label) {
                continue;
            }
            let (a, b) = coords.split_once(')')?.0.split_once(',')?;
            let (x, y) = (a.parse::<f64>().ok()?, b.parse::<f64>().ok()?);
            let mut near: Vec<_> = self
                .rail
                .iter()
                .map(|&(rx, ry)| ((x - rx as f64).hypot(y - ry as f64), rx, ry))
                .filter(|p| p.0 <= 85.)
                .collect();
            near.sort_by(|a, b| a.0.total_cmp(&b.0));
            let Some(&(distance, rx, ry)) = near.first() else {
                continue;
            };
            if near.get(1).is_some_and(|p| p.0 - distance < 8.) {
                return None;
            }
            let anchor = (hwnd, rx as f64, ry as f64);
            if found.is_some_and(|previous| previous != anchor) {
                return None;
            }
            found = Some(anchor);
        }
        found
    }

    // A tooltip identifies a navigation candidate, never proof of selection.
    #[cfg(test)]
    fn navigation(
        &self,
        plan: &AgentActionPlan,
        anchors: &str,
        task: &str,
        notes: &[String],
        hwnd: isize,
    ) -> bool {
        let Some((id, hx, hy, before)) = self.hover.as_ref() else {
            return false;
        };
        let (Some(x), Some(y)) = (plan.x, plan.y) else {
            return false;
        };
        if *id != hwnd || (hx - x).hypot(hy - y) > 12. {
            return false;
        }
        Self::near(anchors, x, y, 95.).iter().any(|label| {
            !before.contains(label) && !launch_intent(label) && Self::exact_name(task, notes, label)
        })
    }

    // A direct shortcut can lead to a dedicated launch window without a tab strip.
    // The executable, exact window name, local button and independent visual read
    // must all agree. No model-provided rationale can establish this identity.
    fn single_window_candidate(
        &self,
        window: &(isize, String),
        plan: &AgentActionPlan,
        anchors: &str,
    ) -> bool {
        let (Some((id, goal)), Some((bx, by)), Some((x, y))) =
            (&self.dedicated, self.dedicated_button, plan.x.zip(plan.y))
        else {
            return false;
        };
        *id == window.0
            && self.pending
            && self.awaiting.is_none()
            && self.rail.is_empty()
            && self.selected.is_empty()
            && self.candidate.is_none()
            && !is_updater_or_popup(&window.1, anchors)
            && (window.1.eq_ignore_ascii_case(goal)
                || window
                    .1
                    .strip_suffix("启动器")
                    .is_some_and(|s| s.trim_end_matches([' ', '-']).eq_ignore_ascii_case(goal)))
            && plan.action == "click"
            && plan.button.as_deref().unwrap_or("left") == "left"
            && !plan.double_click.unwrap_or(false)
            && !plan.alt_click.unwrap_or(false)
            && plan.count.unwrap_or(1) == 1
            && (x - bx as f64).hypot(y - by as f64) < 38.
    }
    #[cfg(test)]
    fn single_window_agrees(&self, v: &Value) -> bool {
        let (Some((_, goal)), Some((bx, by))) = (&self.dedicated, self.dedicated_button) else {
            return false;
        };
        let name_ok = match v["selectedName"].as_str().map(str::trim) {
            // Frameless/custom-drawn single-app launchers often lack a native OS titlebar text;
            // when OS HWND title + shortcut install tree + local OCR button already match,
            // accept an explicit empty name while still rejecting any conflicting app name.
            Some("") | None => true,
            Some(s) => s.eq_ignore_ascii_case(goal),
        };
        v["kind"] == "execute"
            && v["singleTarget"] == true
            && v["evidenceSource"] == "singleWindow"
            && name_ok
            && v["evidence"]
                .as_str()
                .is_some_and(|s| s.trim().chars().count() >= 4)
            && v["x"]
                .as_f64()
                .zip(v["y"].as_f64())
                .is_some_and(|(x, y)| (x - bx as f64).hypot(y - by as f64) < 38.)
    }

    #[cfg(test)]
    pub(crate) fn is_os_taskbar_switch_click(
        &self,
        plan: &AgentActionPlan,
        task: &str,
        notes: &[String],
        point_on_taskbar: bool,
    ) -> bool {
        point_on_taskbar
            && self.awaiting.is_none()
            && !crate::completion::launcher_only(task, notes)
            && matches!(plan.action.as_str(), "click" | "left_click" | "leftclick")
            && plan.button.as_deref().unwrap_or("left") == "left"
            && !plan.double_click.unwrap_or(false)
            && !plan.alt_click.unwrap_or(false)
    }

    // Observations describe expected effects. They never rewrite or veto model input.
    pub async fn stage_observation(
        &mut self,
        plan: &AgentActionPlan,
        anchors: &str,
        window: &(isize, String),
    ) {
        self.rollback_input();
        let hwnd = window.0;
        let effect = match plan.action.as_str() {
            "hover" | "inspect" => {
                let Some((x, y)) = plan.x.zip(plan.y) else {
                    return;
                };
                let before = crate::observation::inspect(hwnd, x, y).await;
                let hover = (plan.action == "hover").then(|| {
                    let mut labels = Self::near(anchors, x, y, 95.);
                    if let Some(patch) = &before {
                        labels.extend(crate::interaction::labels(&patch.anchors));
                    }
                    (hwnd, x, y, labels)
                });
                PendingEffect::Hover {
                    hover,
                    focus: before.map(|p| (hwnd, x, y, p)),
                }
            }
            "open_app" | "open_launcher" => PendingEffect::OpenApp {
                is_launcher: plan.action == "open_launcher"
                    || launcher(plan.text.as_deref().unwrap_or_default()),
            },
            "click" | "left_click" | "leftclick" | "double_click" | "doubleclick" => {
                let Some((x, y)) = plan.x.zip(plan.y) else {
                    return;
                };
                if self.single_window_candidate(window, plan, anchors)
                    || (self.pending
                        && Self::near(anchors, x, y, 55.)
                            .iter()
                            .any(|s| launch_intent(s)))
                {
                    PendingEffect::Launch {
                        hwnd,
                        switched_with_name: self.candidate.is_some(),
                    }
                } else if self.pending {
                    // An unrelated click cannot inherit the previously hovered identity.
                    let candidate = self
                        .candidate
                        .filter(|(id, a, b)| *id == hwnd && (a - x).hypot(b - y) < 18.);
                    PendingEffect::Switch {
                        candidate,
                        evidence: candidate.and(self.candidate_evidence.clone()),
                        focus: None,
                        clear_hover: true,
                    }
                } else {
                    return;
                }
            }
            _ => return,
        };
        self.pending_transition = Some(self.snapshot_transition(effect));
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    pub(crate) async fn check_with<Ffg, Finspect, FutInspect, Fvision, FutVision>(
        &mut self,
        plan: &AgentActionPlan,
        task: &str,
        notes: &[String],
        history: &[String],
        anchors: &str,
        window: &(isize, String),
        stale: bool,
        foreground_fn: Ffg,
        local_inspect_fn: Finspect,
        vision_inspect_fn: Fvision,
        emit_log: bool,
    ) -> bool
    where
        Ffg: Fn() -> (isize, String),
        Finspect: Fn(isize, f64, f64) -> FutInspect,
        FutInspect: std::future::Future<Output = Option<crate::observation::Patch>>,
        Fvision: Fn(&str) -> FutVision,
        FutVision: std::future::Future<Output = Result<Value, String>>,
    {
        self.check_with_taskbar(
            plan,
            task,
            notes,
            history,
            anchors,
            window,
            stale,
            false,
            foreground_fn,
            local_inspect_fn,
            vision_inspect_fn,
            emit_log,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    pub(crate) async fn check_with_taskbar<Ffg, Finspect, FutInspect, Fvision, FutVision>(
        &mut self,
        plan: &AgentActionPlan,
        task: &str,
        notes: &[String],
        _history: &[String],
        anchors: &str,
        window: &(isize, String),
        stale: bool,
        point_on_taskbar: bool,
        foreground_fn: Ffg,
        local_inspect_fn: Finspect,
        vision_inspect_fn: Fvision,
        emit_log: bool,
    ) -> bool
    where
        Ffg: Fn() -> (isize, String),
        Finspect: Fn(isize, f64, f64) -> FutInspect,
        FutInspect: std::future::Future<Output = Option<crate::observation::Patch>>,
        Fvision: Fn(&str) -> FutVision,
        FutVision: std::future::Future<Output = Result<Value, String>>,
    {
        self.pending_transition = None;
        let log = |msg: &str| {
            if emit_log {
                append_agent_log(msg);
            }
        };
        if self.unavailable || self.wrong_window(window, task, notes) {
            return false;
        }
        let reason = plan.reason.as_deref().unwrap_or_default();
        if matches!(
            plan.action.as_str(),
            "click" | "left_click" | "double_click" | "leftclick" | "doubleclick" | "done"
        ) && ranking_conflict(task, reason)
        {
            self.refusals += 1;
            self.hint =
                "\n排序依据冲突。进入完整列表，按任务所指日期排序并核实时间，勿从热门栏猜测。"
                    .into();
            log("[selection] incompatible ranking criterion");
            return false;
        }
        if crate::completion::launcher_only(task, notes)
            && (launcher(&window.1) || self.pending)
            && !matches!(
                plan.action.as_str(),
                "done" | "wait" | "inspect" | "highlight"
            )
        {
            self.refusals += 1;
            self.hint = "\n用户只要求打开启动器。核对当前窗口，禁止操作游戏或其他入口。".into();
            return false;
        }
        if self.dedicated.is_some()
            && !self.pending
            && self.awaiting.is_none()
            && matches!(
                plan.action.as_str(),
                "click" | "left_click" | "scroll" | "hover"
            )
        {
            self.refusals += 1;
            self.hint = "\n目标窗口已经出现，未发现需要进一步启动的依据。".into();
            return false;
        }
        if plan.action == "done"
            && self.dedicated_button.is_some()
            && self.dedicated.is_some()
            && !crate::completion::launcher_only(task, notes)
        {
            self.refusals += 1;
            self.hint = "\n当前仍在启动界面，目标应用运行情况未核实。".into();
            return false;
        }
        if plan.action == "done"
            && (self.awaiting.is_some()
                || (self.pending
                    && crate::playbook::known_app(task).is_some()
                    && !crate::completion::launcher_only(task, notes)))
        {
            self.refusals += 1;
            self.hint = "\n请先确认目标窗口已打开，不能在启动器上宣布完成。".into();
            return false;
        }
        if matches!(plan.action.as_str(), "hover" | "inspect") {
            let Some((x, y)) = plan.x.zip(plan.y) else {
                return false;
            };
            if stale
                || foreground_fn() != *window
                || !(0.0..=1000.).contains(&x)
                || !(0.0..=1000.).contains(&y)
            {
                return false;
            }
            let before = local_inspect_fn(window.0, x, y).await;
            if foreground_fn() != *window {
                return false;
            }
            let next_hover = before.as_ref().and_then(|patch| {
                (plan.action == "hover").then(|| {
                    let mut labels = Self::near(anchors, x, y, 95.);
                    labels.extend(crate::interaction::labels(&patch.anchors));
                    (window.0, x, y, labels)
                })
            });
            let next_focus = before.map(|p| (window.0, x, y, p));
            self.pending_transition = Some(self.snapshot_transition(PendingEffect::Hover {
                hover: next_hover,
                focus: next_focus,
            }));
            return true;
        }
        if matches!(plan.action.as_str(), "open_app" | "open_launcher") {
            if self.awaiting.is_some() {
                self.refusals += 1;
                self.hint = "\n启动已发送，请先核实目标窗口，禁止再次打开。".into();
                return false;
            }
            let is_launcher =
                plan.action == "open_launcher" || launcher(plan.text.as_deref().unwrap_or(reason));
            self.pending_transition =
                Some(self.snapshot_transition(PendingEffect::OpenApp { is_launcher }));
            return true;
        }
        if !matches!(
            plan.action.as_str(),
            "click"
                | "left_click"
                | "leftclick"
                | "double_click"
                | "doubleclick"
                | "right_click"
                | "rightclick"
                | "hotkey"
                | "key_hold"
                | "type"
        ) {
            return true;
        }
        let on_launch = plan.x.zip(plan.y).is_some_and(|(x, y)| {
            Self::near(anchors, x, y, 55.)
                .iter()
                .any(|s| launch_intent(s))
        });
        let single = self.single_window_candidate(window, plan, anchors);
        let launch = single
            || launch_intent(reason)
            || (on_launch && (self.pending || self.awaiting.is_some()));
        if launch && crate::completion::launcher_only(task, notes) {
            self.refusals += 1;
            self.hint = "\n目标只要求打开启动器，禁止进一步启动游戏。".into();
            return false;
        }
        if launch
            && self
                .candidate_evidence
                .as_ref()
                .is_some_and(|ev| ev.frame_id == self.context_frame_id)
        {
            self.refusals += 1;
            self.hint = "\n刚核实名称或切换入口，需要新帧确认选中框。".into();
            return false;
        }
        if self.awaiting.is_some() && launch {
            self.refusals += 1;
            self.hint = "\n已经发起启动，先验证实际窗口，不能重复点击。".into();
            return false;
        }
        if self.is_os_taskbar_switch_click(plan, task, notes, point_on_taskbar) {
            if stale || foreground_fn() != *window {
                self.hint = "\n画面已过期，重新观察后再点击任务栏。".into();
                self.refusals += 1;
                return false;
            }
            log("[selection] allowed OS taskbar click (bypassing in-app launcher verification)");
            return true;
        }
        if !self.pending && !launch {
            return true;
        }
        if stale || foreground_fn() != *window {
            self.hint = "\n画面已过期，重新观察选中项。".into();
            self.refusals += 1;
            return false;
        }
        let must_verify = launch
            || plan.action != "click"
            || plan.count.unwrap_or(1) != 1
            || plan.double_click.unwrap_or(false)
            || plan.alt_click.unwrap_or(false)
            || plan.button.as_deref().unwrap_or("left") != "left";
        if !must_verify && self.navigation(plan, anchors, task, notes, window.0) {
            let next_candidate = plan.x.zip(plan.y).map(|(x, y)| (window.0, x, y));
            let next_focus = if let Some((id, x, y)) = next_candidate {
                local_inspect_fn(id, x, y).await.map(|p| (id, x, y, p))
            } else {
                None
            };
            if foreground_fn() != *window {
                return false;
            }
            let evidence = next_candidate.map(|(id, x, y)| CandidateEvidence {
                revision: self.context_revision,
                hwnd: id,
                bounds: self.layout.and_then(|(lid, r)| (lid == id).then_some(r)),
                frame_id: self.context_frame_id,
                point: (x, y),
                name: crate::playbook::known_app(task),
                source: EvidenceKind::HoverTooltip,
            });
            self.pending_transition = Some(self.snapshot_transition(PendingEffect::Switch {
                candidate: next_candidate,
                evidence,
                focus: next_focus,
                clear_hover: true,
            }));
            self.hint = "\n准备根据新增悬停提示切换入口，点击完成后核对新帧选中框。".into();
            log(
                "[selection] staged navigation via new tooltip; launch still requires verification",
            );
            return true;
        }
        let native_match = self
            .selected
            .iter()
            .any(|(name, _, _)| Self::exact_name(task, notes, name));
        let rail_named = self.rail_named_point(anchors, task, notes, window.0);
        if launch
            && !single
            && self.pending
            && self.candidate.is_none()
            && !native_match
            && rail_named.is_none()
            && (!self.rail.is_empty() || launcher(&window.1))
        {
            self.refusals += 1;
            self.hint =
                "\n缺少独立的目标名称证据，已阻止启动。当前应用是否包含目标仍未证实。".into();
            log("[selection] launch blocked: no independent navigation evidence");
            return false;
        }
        // General fast-path: when Windows OS process/install-tree identity already verified
        // this dedicated single-target window, there is no multi-item hub/sidebar ambiguity,
        // local OCR confirms no updater/error/login modal, and the click hits the OCR-confirmed
        // primary action button inside this window, skip the redundant 1.8s secondary vision call.
        if single && self.awaiting.is_none() && foreground_fn() == *window {
            self.pending_transition = Some(self.snapshot_transition(PendingEffect::Launch {
                hwnd: window.0,
                switched_with_name: false,
            }));
            self.stage = SelectionStage::LaunchPending {
                hwnd: window.0,
                switched_with_name: false,
            };
            self.hint = "\n已通过独立窗口与本地 OCR 快速核验。".into();
            log("[selection] fast-path allowed verified single-target window (OS process + local OCR matched)");
            return true;
        }
        let action = format!(
            "{} x={:?} y={:?} keys={:?}",
            plan.action, plan.x, plan.y, plan.keys
        );
        let action = if single {
            format!("single_window {action}")
        } else {
            action
        };
        match vision_inspect_fn(&action).await {
            Ok(v) => {
                let navigate = !must_verify && v["kind"] == "navigate";
                let native_point = self
                    .selected
                    .iter()
                    .find(|(name, _, _)| Self::exact_name(task, notes, name))
                    .map(|(_, x, y)| (window.0, *x as f64, *y as f64));
                let anchor_point = self.candidate.or(native_point).or(rail_named);
                let has_independent_anchor = self.candidate.is_some()
                    || native_match
                    || rail_named.is_some()
                    || (!launcher(&window.1) && self.rail.is_empty());
                let matched = if single {
                    self.single_window_agrees(&v)
                } else {
                    Self::approved(&v, task, notes, anchor_point, window.0)
                        && self.controls_agree(&v, task, notes)
                        && self.awaiting.is_none()
                        && has_independent_anchor
                };
                let ok = (navigate || matched) && foreground_fn() == *window;
                log(&format!(
                    "[selection] kind={} allowed={ok} selected={} source={} evidence={}",
                    v["kind"], v["selectedName"], v["evidenceSource"], v["evidence"]
                ));
                if ok {
                    if matched {
                        let switched_with_name = self.candidate.is_some();
                        if let Some((id, px, py)) = anchor_point {
                            self.stage = SelectionStage::SelectionVerified(CandidateEvidence {
                                revision: self.context_revision,
                                hwnd: id,
                                bounds: self.layout.and_then(|(lid, r)| (lid == id).then_some(r)),
                                frame_id: self.context_frame_id,
                                point: (px, py),
                                name: v["selectedName"].as_str().map(str::to_string),
                                source: if native_match {
                                    EvidenceKind::UiaSelected
                                } else if self.candidate.is_some() {
                                    EvidenceKind::HoverTooltip
                                } else if rail_named.is_some() {
                                    EvidenceKind::RailNamedAnchor
                                } else {
                                    EvidenceKind::VisualSelectedTab
                                },
                            });
                        }
                        self.pending_transition =
                            Some(self.snapshot_transition(PendingEffect::Launch {
                                hwnd: window.0,
                                switched_with_name,
                            }));
                        self.stage = SelectionStage::LaunchPending {
                            hwnd: window.0,
                            switched_with_name,
                        };
                        self.hint = "\n已通过启动复核（待实际点击确认后才进入等待窗口态）。".into();
                    } else {
                        let next_focus = if let Some((x, y)) = plan.x.zip(plan.y) {
                            let patch = local_inspect_fn(window.0, x, y)
                                .await
                                .map(|p| (window.0, x, y, p));
                            if foreground_fn() != *window {
                                return false;
                            }
                            patch
                        } else {
                            None
                        };
                        let evidence = plan.x.zip(plan.y).map(|(x, y)| CandidateEvidence {
                            revision: self.context_revision,
                            hwnd: window.0,
                            bounds: self
                                .layout
                                .and_then(|(lid, r)| (lid == window.0).then_some(r)),
                            frame_id: self.context_frame_id,
                            point: (x, y),
                            name: None,
                            source: EvidenceKind::VisualSelectedTab,
                        });
                        self.pending_transition =
                            Some(self.snapshot_transition(PendingEffect::Switch {
                                candidate: None,
                                evidence,
                                focus: next_focus,
                                clear_hover: true,
                            }));
                        self.hint = "\n已通过切换复核，点击后核对下一帧，禁止默认切换成功。".into();
                    }
                    return true;
                }
                self.hover = None;
                self.hint = format!(
                    "\n操作未执行。复核选中项 {}，依据 {}。与任务目标尚未建立可靠关联。",
                    v["selectedName"], v["evidence"]
                );
            }
            Err(e) => {
                self.hover = None;
                if !launch && e == "导航复核超时" && !self.retried_navigation {
                    self.retried_navigation = true;
                    if let Some((x, y)) = plan.x.zip(plan.y) {
                        self.scan
                            .retain(|&(id, a, b, _)| id != window.0 || (a - x).hypot(b - y) >= 18.);
                    }
                    self.hint="\n未执行点击。导航名称仍不明确，重新悬停并读取提示，或改用其他可核实的入口。".into();
                    log("[selection] retry_navigation_hover");
                    self.refusals += 1;
                    return false;
                }
                self.unavailable = true;
                log(&format!("[selection] unavailable: {e}"));
                self.hint =
                    format!("\n视觉复核不可用（{e}），已阻止启动。请在设置中检测视觉能力。");
            }
        }
        self.pending = true;
        self.refusals += 1;
        false
    }

    #[cfg(test)]
    pub(crate) fn eval_seed(
        &mut self,
        pending: bool,
        layout: Option<(isize, (i32, i32, i32, i32))>,
        rail: Vec<(i32, i32)>,
        selected: Vec<(String, i32, i32)>,
        candidate: Option<(isize, f64, f64)>,
        awaiting: Option<isize>,
    ) {
        self.pending = pending;
        self.layout = layout;
        self.rail = rail;
        self.selected = selected;
        self.candidate = candidate;
        self.awaiting = awaiting;
    }

    #[cfg(test)]
    pub(crate) fn eval_set_hover(&mut self, hover: Option<(isize, f64, f64, Vec<String>)>) {
        // A completed hover has already been probed in enrich(). Seed only
        // the visited point. Navigation must still check the new OCR label.
        if let Some((id, x, y, _)) = &hover {
            self.scan.push((*id, *x, *y, "未确认目标".into()));
        }
        self.hover = hover;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn click_evidence_survives_wait_and_refocus_but_not_steering() {
        let mut state = Selection::default();
        state.bind_context(1, 1);
        state.record_click(17, (410., 320.), "「导出」(409,320)");
        state.record_effect("wait", 17, "");
        state.invalidate();
        state.bind_context(1, 2);
        let click = state.last_click.as_ref().unwrap();
        assert!(!click.describe(19, "「无关」(410,320)").contains("无关"));
        let evidence = click.describe(17, "「处理中」(410,320)「无关」(777,888)");
        assert!(
            evidence.contains("导出") && evidence.contains("处理中") && !evidence.contains("无关")
        );
        state.record_click(17, (410., 320.), "「处理中」(410,320)");
        assert_eq!(state.last_click.as_ref().unwrap().count, 2);
        state.bind_context(2, 3);
        assert!(state.last_click.is_none());
    }

    #[tokio::test]
    async fn observation_never_converts_or_requires_prior_exploration() {
        let mut state = Selection::default();
        let win = (7, "Workspace".to_owned());
        state.eval_seed(
            true,
            Some((7, (0, 0, 1280, 800))),
            vec![(140, 610)],
            vec![],
            None,
            None,
        );
        for (x, y) in [(140, 610), (745, 700), (745, 700), (140, 610)] {
            let raw = format!(r#"{{"action":"click","x":{x},"y":{y}}}"#);
            let plan = crate::agent::parse_actions_from_raw(&raw)
                .unwrap()
                .remove(0);
            state.stage_observation(&plan, "", &win).await;
            assert!(state.is_critical_pending());
            assert_eq!(plan.action, "click");
            assert_eq!(plan.x.zip(plan.y), Some((x as f64, y as f64)));
            state.commit_input();
            assert!(!state.launch_confirmed());
        }
        let launch = crate::agent::parse_actions_from_raw(r#"{"action":"click","x":745,"y":700}"#)
            .unwrap()
            .remove(0);
        state
            .stage_observation(&launch, "「开始游戏」(745,700)", &win)
            .await;
        state.rollback_input();
        assert!(!state.awaiting_result());
        state
            .stage_observation(&launch, "「开始游戏」(745,700)", &win)
            .await;
        state.commit_input();
        assert!(state.awaiting_result());
        assert!(!state.launch_confirmed());
    }

    #[tokio::test]
    async fn unresolved_navigation_can_retry_once_without_sending_a_click() {
        let mut gate = Selection::default();
        gate.eval_seed(
            true,
            Some((7, (0, 0, 1280, 800))),
            vec![(142, 625)],
            vec![],
            None,
            None,
        );
        let win = (7, "示例启动器".to_owned());
        let p = crate::agent::parse_actions_from_raw(
            r#"{"action":"click","x":142,"y":625,"reason":"切换图标"}"#,
        )
        .unwrap()
        .remove(0);
        for attempt in 0..2 {
            gate.record_label(7, 142., 625., None, false);
            let ok = gate
                .check_with(
                    &p,
                    "打开纸船",
                    &[],
                    &[],
                    "",
                    &win,
                    false,
                    || win.clone(),
                    |_, _, _| async { None },
                    |_| async { Err("导航复核超时".into()) },
                    false,
                )
                .await;
            assert!(!ok && !gate.is_critical_pending());
            assert_eq!(gate.exhausted(), attempt == 1);
            if attempt == 0 {
                assert!(gate.probe_first(&mut p.clone(), 7));
            }
        }
        assert_ne!(
            classify_window("星海纪元FES", "", "打开星海纪元", &[]),
            WindowRole::TargetApp
        );
    }

    #[tokio::test]
    async fn dedicated_window_requires_independent_button_and_identity() {
        let mut gate = Selection::default();
        let window = (11, "试验应用".to_string());
        gate.pending = true;
        gate.bind_direct_window(Some((11, "试验应用".into())));
        gate.dedicated_button = Some((774, 808));
        let plan = crate::agent::parse_actions_from_raw(
            r#"{"action":"click","x":771,"y":810,"reason":"请求执行"}"#,
        )
        .unwrap()
        .remove(0);
        let anchors = "「开始游戏」(774,808)";
        assert!(gate.single_window_candidate(&window, &plan, anchors));
        assert!(!gate.single_window_candidate(&(12, window.1.clone()), &plan, anchors));
        assert!(!gate.single_window_candidate(&window, &plan, "检测到新版本"));
        gate.rail = vec![(125, 125)];
        assert!(!gate.single_window_candidate(&window, &plan, anchors));
        gate.rail.clear();
        // Verified dedicated single-target window with matching OS HWND + local OCR button
        // takes the fast path without paying a redundant 1.8s secondary vision round-trip.
        let vision_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let vc = vision_calls.clone();
        gate.awaiting = None;
        gate.pending = true;
        let allowed = gate
            .check_with(
                &plan,
                "启动试验应用",
                &[],
                &[],
                anchors,
                &window,
                false,
                || window.clone(),
                |_, _, _| async { None },
                move |_action| {
                    vc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async { Ok(serde_json::json!({})) }
                },
                false,
            )
            .await;
        assert!(allowed);
        assert_eq!(vision_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        gate.commit_input();
        assert!(gate.awaiting_result());

        // Secondary vision agreement helper still rejects mismatched app names if invoked.
        for (name, expected) in [("其他应用", false), ("", true), ("试验应用", true)] {
            let result = serde_json::json!({"kind":"execute","selectedName":name,"singleTarget":true,"evidenceSource":"singleWindow","x":774,"y":808,"evidence":"独立窗口标题及启动按钮"});
            assert_eq!(gate.single_window_agrees(&result), expected);
        }
        // A dedicated single-app launcher minimizing to reveal a pre-existing background window
        // must NOT trigger wrong_window abort while the game itself is still starting up.
        assert!(!gate.wrong_window(&(99, "Chrome".into()), "启动试验应用", &[]));
    }

    #[test]
    fn neighboring_icons_require_a_unique_nearest_name() {
        let mut gate = Selection::default();
        gate.rail = vec![(142, 573), (142, 625), (142, 677)];
        assert_eq!(
            gate.rail_named_point("「星海纪元」(174,625)", "启动星海纪元", &[], 7),
            Some((7, 142., 625.))
        );
        assert_eq!(
            gate.rail_named_point("「星海纪元」(174,599)", "启动星海纪元", &[], 7),
            None
        );
        assert_eq!(
            gate.rail_named_point(
                "「星海纪元」(174,573) 「星海纪元」(174,677)",
                "启动星海纪元",
                &[],
                7
            ),
            None
        );
    }

    #[test]
    fn hovered_name_requires_selected_border_at_same_location() {
        let v = serde_json::json!({"kind":"execute","selectedName":"","evidenceSource":"selectedTab","evidence":"左侧第四个图标有选中框","x":145,"y":688});
        let point = Some((7, 145., 688.));
        assert!(Selection::approved(&v, "打开星海纪元", &[], point, 7));
        assert!(!Selection::approved(&v, "打开星海纪元", &[], point, 8));
        assert!(!Selection::approved(
            &v,
            "打开星海纪元",
            &[],
            Some((7, 145., 630.)),
            7
        ));
        assert!(!Selection::approved(&v, "打开星海纪元", &[], None, 7));
        assert_eq!(
            Selection::near(
                "「星 海 纪 元」(174,688) 「开始游戏」(756,706)",
                145.,
                688.,
                95.
            ),
            vec!["星海纪元"]
        );
    }

    #[test]
    fn native_selection_conflicts_override_model() {
        let mut gate = Selection::default();
        let v = serde_json::json!({"x":145,"y":688});
        gate.selected = vec![("苍穹旅人".into(), 145, 630)];
        assert!(!gate.controls_agree(&v, "打开星海纪元", &[]));
        gate.selected = vec![("星海纪元".into(), 145, 688)];
        assert!(gate.controls_agree(&v, "打开星海纪元", &[]));
        assert!(!gate.controls_agree(&serde_json::json!({"x":145,"y":630}), "打开星海纪元", &[]));
    }

    #[test]
    fn rejects_unrelated_promo_and_mixed_names() {
        assert!(!Selection::exact_name(
            "打开星海纪元",
            &[],
            "星海纪元联动活动"
        ));
        assert!(!Selection::exact_name(
            "打开星海纪元",
            &[],
            "苍穹旅人 × 星海纪元"
        ));
        assert!(Selection::exact_name("打开星海纪元", &[], "星海纪元"));
    }

    #[test]
    fn replay_unconfirmed_launcher_click() {
        let mut gate = Selection {
            pending: true,
            layout: Some((7, (320, 260, 2240, 1340))),
            rail: vec![(142, 467), (142, 520), (142, 572), (142, 625), (142, 677)],
            ..Default::default()
        };
        let mut plan = crate::agent::parse_actions_from_raw(
            r#"{"action":"click","x":142,"y":467,"reason":"点击左侧栏第一个图标以选中风起之境游戏"}"#,
        )
        .unwrap()
        .remove(0);
        assert!(gate.navigation_points(8).is_empty());
        assert_eq!(gate.navigation_points(7).len(), 5);
        assert!(!gate.probe_first(&mut plan, 8));
        assert!(gate.probe_first(&mut plan, 7));
        assert_eq!(plan.action, "hover");
        gate.scan.push((7, 142., 467., "未确认目标".into()));
        plan.action = "click".into();
        assert!(!gate.probe_first(&mut plan, 7));
        plan.x = Some(756.);
        plan.y = Some(706.);
        assert!(!gate.probe_first(&mut plan, 7));
    }

    #[test]
    fn popularity_is_not_recency() {
        let task = "打开github，查看我的最新仓库的issue";
        assert!(ranking_conflict(
            task,
            "点击左侧 Top repositories 列表中的第一个仓库"
        ));
        assert!(!ranking_conflict(
            task,
            "点击按创建时间降序排序的第一个仓库"
        ));
        assert!(!ranking_conflict("查看热门仓库", "点击热门列表第一项"));
    }

    #[test]
    fn wrong_game_is_not_a_loading_screen() {
        let gate = Selection {
            awaiting: Some(7),
            ..Default::default()
        };
        assert!(gate.wrong_window(&(9, "苍穹旅人".into()), "打开星海纪元", &[]));
        assert!(!gate.wrong_window(&(9, "星海纪元".into()), "打开星海纪元", &[]));
        assert!(!gate.wrong_window(&(8, "正在加载".into()), "打开星海纪元", &[]));
    }

    #[test]
    fn launcher_reopened_after_correction() {
        let mut gate = Selection::default();
        gate.observe("通用游戏启动器", "");
        assert!(gate.pending);
        gate.steer("你开错游戏了，我说的是星海纪元");
        gate.observe("", "");
        assert!(gate.pending);
        assert!(launch_intent("点击开始游戏启动星海纪元"));
    }

    #[test]
    fn reject_logged_false_positives() {
        for evidence in [
            "左上角Logo显示星海纪元，且当前展示该游戏专属活动海报「星际远征」",
            "页面显示星海纪元专属活动「星际远征」和角色立绘，左侧图标高亮选中",
        ] {
            let mut v = serde_json::json!({"kind":"execute","selectedName":"星海纪元","evidenceSource":"pageTitle","evidence":evidence,"x":145,"y":688});
            assert!(!Selection::approved(&v, "打开星海纪元", &[], None, 7));
            v["evidenceSource"] = "selectedTab".into();
            assert!(!Selection::approved(&v, "打开星海纪元", &[], None, 7));
            v["evidence"] = "左侧选中框内标签星海纪元".into();
            assert!(Selection::approved(&v, "打开星海纪元", &[], None, 7));
        }
    }

    #[test]
    fn rejects_other_title_and_promotional_logos() {
        let task = "打开星海纪元，帮我做完日常";
        let notes = vec!["你开错游戏了，我说的是星海纪元".to_owned()];
        assert!(!Selection::matches_target(
            task,
            &notes,
            "苍穹旅人",
            "selectedTab"
        ));
        assert!(!Selection::matches_target(
            task,
            &notes,
            "星海纪元",
            "banner"
        ));
        assert!(!Selection::matches_target(
            task,
            &notes,
            "星海纪元",
            "tooltip"
        ));
        assert!(Selection::matches_target(
            task,
            &notes,
            "星海纪元",
            "selectedTab"
        ));
        assert!(Selection::matches_target(
            "open GameAlpha",
            &[],
            "gamealpha",
            "selectedTab"
        ));
        assert!(Selection::matches_target(
            "启动测试项目",
            &[],
            "测试项目",
            "activeItem"
        ));
    }

    #[test]
    fn navigation_is_not_proof_of_selection() {
        assert!(!Selection::approved(
            &serde_json::json!({"kind":"navigate"}),
            "打开星海纪元",
            &[],
            None,
            7
        ));
        let mut gate = Selection::default();
        gate.observe("普通编辑器", "保存");
        assert!(!gate.pending);
        gate.observe("", "开 始 游 戏");
        assert!(gate.pending);
    }

    #[tokio::test]
    async fn launch_commit_and_rollback_prevent_premature_awaiting_and_double_launch() {
        let mut gate = Selection::default();
        let win = (7isize, "通用游戏启动器".to_string());
        gate.eval_seed(
            true,
            Some((7, (160, 120, 1120, 680))),
            vec![(169, 282), (169, 405), (169, 528)],
            vec![("星海纪元".into(), 169, 528)],
            None,
            None,
        );
        gate.bind_context(0, 1);
        let launch_plan = crate::agent::parse_actions_from_raw(
            r#"{"action":"click","x":775,"y":768,"reason":"点击开始游戏启动星海纪元"}"#,
        )
        .unwrap()
        .remove(0);
        let ok_vision = serde_json::json!({
            "kind": "execute",
            "selectedName": "星海纪元",
            "evidenceSource": "selectedTab",
            "evidence": "左侧星海纪元有白色选中框",
            "x": 169,
            "y": 528
        });

        // 1. Check approves launch, stages LaunchPending, does NOT prematurely set awaiting!
        let allowed = gate
            .check_with(
                &launch_plan,
                "打开星海纪元",
                &[],
                &[],
                "「开始游戏」(775,768)",
                &win,
                false,
                || win.clone(),
                |_, _, _| async { None },
                |_| {
                    let v = ok_vision.clone();
                    async move { Ok(v) }
                },
                false,
            )
            .await;
        assert!(allowed);
        assert!(gate.is_critical_pending());
        assert_eq!(
            gate.awaiting, None,
            "awaiting must stay None until input succeeds"
        );
        assert!(matches!(
            gate.stage(),
            SelectionStage::LaunchPending { hwnd: 7, .. }
        ));

        // 2. Simulate click failure / UIPI rejection / cancel -> rollback restores pre-check state!
        gate.rollback_input();
        assert!(!gate.is_critical_pending());
        assert_eq!(gate.awaiting, None);
        assert!(gate.pending);

        // 3. Retry succeeds and commits -> awaiting becomes Some(7), stage becomes LaunchDispatched!
        let allowed2 = gate
            .check_with(
                &launch_plan,
                "打开星海纪元",
                &[],
                &[],
                "「开始游戏」(775,768)",
                &win,
                false,
                || win.clone(),
                |_, _, _| async { None },
                |_| {
                    let v = ok_vision.clone();
                    async move { Ok(v) }
                },
                false,
            )
            .await;
        assert!(allowed2);
        gate.commit_input();
        assert_eq!(gate.awaiting, Some(7));
        assert!(!gate.pending);
        assert!(matches!(
            gate.stage(),
            SelectionStage::LaunchDispatched { hwnd: 7, .. }
        ));

        // 4. Duplicate launch while awaiting must be blocked (launch inputs <= 1)
        let dup = gate
            .check_with(
                &launch_plan,
                "打开星海纪元",
                &[],
                &[],
                "「开始游戏」(775,768)",
                &win,
                false,
                || win.clone(),
                |_, _, _| async { None },
                |_| {
                    let v = ok_vision.clone();
                    async move { Ok(v) }
                },
                false,
            )
            .await;
        assert!(!dup);
        let mut duplicate_open = launch_plan.clone();
        duplicate_open.action = "open_app".into();
        assert!(
            !gate
                .check_with(
                    &duplicate_open,
                    "打开星海纪元",
                    &[],
                    &[],
                    "",
                    &win,
                    false,
                    || win.clone(),
                    |_, _, _| async { None },
                    |_| async { Err("unexpected call".into()) },
                    false
                )
                .await
        );
    }

    #[tokio::test]
    async fn rail_named_double_lock_allows_selected_no_uia_but_blocks_mismatched_border() {
        let win = (103isize, "通用游戏启动器".to_string());
        let launch_plan = crate::agent::parse_actions_from_raw(
            r#"{"action":"click","x":756,"y":706,"reason":"点击开始游戏启动星海纪元"}"#,
        )
        .unwrap()
        .remove(0);

        // Case A: Self-drawn launcher without UIA, target rail label + border BOTH at (172,547) -> ALLOWED
        let mut gate_ok = Selection::default();
        gate_ok.eval_seed(
            true,
            Some((103, (160, 120, 1120, 680))),
            vec![(172, 323), (172, 435), (172, 547)],
            vec![],
            None,
            None,
        );
        let ok = gate_ok
            .check_with(
                &launch_plan,
                "打开星海纪元",
                &[],
                &[],
                "「星海纪元」(210,547) 「开始游戏」(756,706)",
                &win,
                false,
                || win.clone(),
                |_, _, _| async { None },
                |_| async {
                    Ok(serde_json::json!({
                        "kind": "execute",
                        "selectedName": "星海纪元",
                        "evidenceSource": "selectedTab",
                        "evidence": "左侧第3项选中框标明星海纪元",
                        "x": 172,
                        "y": 547
                    }))
                },
                false,
            )
            .await;
        assert!(ok);

        // Case B: Rail has 「星海纪元」 at (172,547), but border is on HSR at (172,435) -> BLOCKED!
        let mut gate_bad = Selection::default();
        gate_bad.eval_seed(
            true,
            Some((103, (160, 120, 1120, 680))),
            vec![(172, 323), (172, 435), (172, 547)],
            vec![],
            None,
            None,
        );
        let bad = gate_bad
            .check_with(
                &launch_plan,
                "打开星海纪元",
                &[],
                &[],
                "「苍穹旅人」(172,435) 「星海纪元」(172,547) 「开始游戏」(756,706)",
                &win,
                false,
                || win.clone(),
                |_, _, _| async { None },
                |_| async {
                    Ok(serde_json::json!({
                        "kind": "execute",
                        "selectedName": "星海纪元",
                        "evidenceSource": "selectedTab",
                        "evidence": "左侧选中框",
                        "x": 172,
                        "y": 435
                    }))
                },
                false,
            )
            .await;
        assert!(!bad, "Border at wrong rail slot must still be blocked");
    }

    #[test]
    fn classifies_launcher_updater_login_target_and_wrong_windows() {
        assert_eq!(
            classify_window("通用游戏启动器", "开始游戏", "打开星海纪元", &[]),
            WindowRole::Launcher
        );
        assert_eq!(
            classify_window("游戏更新器", "检测到新版本", "打开星海纪元", &[]),
            WindowRole::Updater
        );
        assert_eq!(
            classify_window("用户账户控制", "", "打开星海纪元", &[]),
            WindowRole::Updater
        );
        assert_eq!(
            classify_window(
                "星海纪元",
                "点击进入 扫码登录",
                "打开星海纪元，进入登录界面后停止",
                &[]
            ),
            WindowRole::LoginScreen
        );
        assert_eq!(
            classify_window(
                "星海纪元",
                "主城大厅 任务日程",
                "打开星海纪元，进入主界面",
                &[]
            ),
            WindowRole::TargetApp
        );
        assert_eq!(
            classify_window("苍穹旅人", "", "打开星海纪元", &[]),
            WindowRole::WrongApp
        );
        assert_eq!(
            completion_goal("打开星海纪元，进入登录界面后停止"),
            CompletionGoal::ReachLogin
        );
        assert_eq!(
            completion_goal("打开星海纪元，进入主界面做日常"),
            CompletionGoal::ReachMainScreen
        );
        assert_eq!(completion_goal("打开记事本"), CompletionGoal::OpenWindow);
    }

    #[test]
    fn rejects_launch_button_text_leaked_into_selected_name() {
        let v = serde_json::json!({
            "kind": "execute",
            "selectedName": "开始游戏",
            "evidenceSource": "selectedTab",
            "evidence": "点击落在黄色开始游戏按钮上",
            "x": 775,
            "y": 768
        });
        assert!(!Selection::approved(&v, "打开星海纪元", &[], None, 7));
    }

    #[test]
    fn revision_change_clears_stale_candidate_evidence() {
        let mut gate = Selection::default();
        gate.eval_seed(
            true,
            Some((7, (0, 0, 1280, 800))),
            vec![(172, 547)],
            vec![],
            Some((7, 172., 547.)),
            None,
        );
        gate.bind_context(0, 1);
        assert!(gate.candidate.is_some());
        gate.bind_context(1, 2);
        assert!(gate.candidate.is_none());
    }

    #[tokio::test]
    async fn os_taskbar_click_bypasses_in_app_launcher_verification_unless_awaiting_or_launcher_only(
    ) {
        let mut gate = Selection::default();
        let win = (7isize, "LiteSkydive - IDE".to_string());
        let plan = crate::agent::parse_actions_from_raw(
            r#"{"action":"click","x":594,"y":976,"reason":"点击任务栏上的Chrome图标，启动或切换到浏览器"}"#,
        )
        .unwrap()
        .remove(0);

        let vision_called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let vc = vision_called.clone();
        let allowed = gate
            .check_with_taskbar(
                &plan,
                "查看我的订阅额度还剩多少",
                &[],
                &[],
                "",
                &win,
                false,
                true,
                || win.clone(),
                |_, _, _| async { None },
                move |_| {
                    let vc = vc.clone();
                    async move {
                        vc.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(serde_json::json!({"kind":"unknown","evidence":"点击坐标位于底部任务栏"}))
                    }
                },
                false,
            )
            .await;
        assert!(
            allowed,
            "OS taskbar icon click must not be killed by in-app launcher verification"
        );
        assert!(
            !vision_called.load(std::sync::atomic::Ordering::SeqCst),
            "OS taskbar click should bypass in-app vision verification"
        );

        // When NOT on the OS taskbar, the same launch-intent click still goes through vision.
        let non_taskbar_allowed = gate
            .check_with_taskbar(
                &plan,
                "查看我的订阅额度还剩多少",
                &[],
                &[],
                "",
                &win,
                false,
                false,
                || win.clone(),
                |_, _, _| async { None },
                |_| async {
                    Ok(serde_json::json!({"kind":"unknown","evidence":"点击坐标位于非按钮区域"}))
                },
                false,
            )
            .await;
        assert!(!non_taskbar_allowed);

        // When launcher_only is requested, even a taskbar click must still obey launcher_only guard.
        let mut launcher_gate = Selection::default();
        launcher_gate.require_selection();
        let blocked_for_launcher_only = launcher_gate
            .check_with_taskbar(
                &plan,
                "只打开启动器",
                &[],
                &[],
                "",
                &win,
                false,
                true,
                || win.clone(),
                |_, _, _| async { None },
                |_| async { Ok(serde_json::json!({"kind":"unknown"})) },
                false,
            )
            .await;
        assert!(!blocked_for_launcher_only);
    }
}

//! The model chooses an entry. Windows validates that exact candidate. A failed
//! attempt is retained for this task only and never authorizes another input.
use crate::{
    agent::AgentActionPlan,
    lifecycle::{Decision, Job},
    selection::foreground,
    usage::{Stage, TurnGuard},
    win_native::{find_running_target_process, focus_window, open_file_explorer, open_shortcut},
};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

#[path = "windows_catalog.rs"]
mod catalog;

#[path = "task_progress.rs"]
mod task_progress;
use task_progress::{Discovery, TaskProgress};

pub(crate) const GUIDANCE: &str = "\n围绕用户原目标自主选择方法。推测的应用关系需要验证，某入口存在不代表它能达到目标。根据观察判断是否有新证据，若不支持原假设就重新考虑其他解释。gui_query_application 可只读核实一个名称。没有依据时不要猜点、重复搜索或把文件夹当成程序。";

fn valid_name(name: &str) -> bool {
    (2..=64).contains(&name.chars().count())
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
        && ![".lnk", ".url", ".exe", ".cmd", ".bat", ".ps1"]
            .iter()
            .any(|s| name.to_lowercase().ends_with(s))
}

pub(crate) fn direct_name(task: &str) -> Option<&str> {
    let mut t = task.trim().trim_end_matches(['。', '！', '!']);
    for prefix in ["请", "帮我", "给我"] {
        t = t.strip_prefix(prefix).unwrap_or(t).trim();
    }
    let shortcut = t
        .strip_prefix("找到")
        .and_then(|s| s.split_once("的快捷方式"))
        .filter(|(_, rest)| {
            matches!(
                rest.trim_start_matches(['，', ',', ' ']),
                "启动该游戏的启动器"
                    | "打开该游戏的启动器"
                    | "打开启动器"
                    | "启动该应用"
                    | "打开该应用"
            )
        })
        .map(|(name, _)| name);
    let name = shortcut
        .or_else(|| t.strip_prefix("打开"))
        .or_else(|| t.strip_prefix("启动"))?
        .trim();
    if !valid_name(name)
        || name.contains(['，', ',', '。', '；', ';', '？', '、'])
        || [
            "然后",
            "并且",
            "并打开",
            "并查看",
            "删除",
            "发送",
            "支付",
            "转账",
            "命令",
            "终端",
            "关机",
            "脚本",
            "文件夹",
            "目录",
            "文档",
            "文件",
            "网页",
            "网站",
            "网址",
            "链接",
            "搜索",
            "图片",
            "视频",
            ".pdf",
            ".doc",
            ".txt",
            ".com",
            ".cn",
        ]
        .iter()
        .any(|w| name.to_lowercase().contains(w))
    {
        return None;
    }
    Some(name)
}

fn same(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}
fn ready(name: &str, title: &str) -> bool {
    same(name, title)
        || title
            .rsplit_once(" - ")
            .is_some_and(|(_, suffix)| same(name, suffix))
        || title
            .strip_suffix("启动器")
            .is_some_and(|n| same(n.trim_end_matches([' ', '-']), name))
}

/// Returns true when `actual_exe` is the exact same executable as `expected_exe`
/// OR resides inside the same dedicated application install directory tree
/// (e.g. a bootstrapper `D:\Games\AppLauncher\Launcher.exe` spawning a versioned
/// child `D:\Games\AppLauncher\1.2.8\AppLauncher.exe`).
/// Generic OS / shared container directories (`Windows`, `Program Files`, `Desktop`,
/// `Downloads`, `Programs`, etc.) are never treated as a dedicated install tree.
fn same_app_install_tree(expected_exe: &std::path::Path, actual_exe: &std::path::Path) -> bool {
    if expected_exe
        .to_string_lossy()
        .eq_ignore_ascii_case(&actual_exe.to_string_lossy())
    {
        return true;
    }
    let Some(expected_dir) = expected_exe.parent() else {
        return false;
    };
    let expected_parts: Vec<String> = expected_dir
        .components()
        .filter_map(|c| match c {
            std::path::Component::Prefix(p) => {
                Some(p.as_os_str().to_string_lossy().to_ascii_lowercase())
            }
            std::path::Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    // Require at least drive + 2 folders (e.g. `D:\Games\AppName`), rejecting drive roots
    // and shallow system/user directories like `C:\Windows` or `C:\Program Files`.
    if expected_parts.len() < 3 {
        return false;
    }
    let leaf = expected_parts.last().map(String::as_str).unwrap_or("");
    if matches!(
        leaf,
        "windows"
            | "system32"
            | "syswow64"
            | "program files"
            | "program files (x86)"
            | "programs"
            | "desktop"
            | "downloads"
            | "documents"
            | "temp"
            | "tmp"
            | "local"
            | "roaming"
            | "bin"
    ) {
        return false;
    }
    let actual_parts: Vec<String> = actual_exe
        .components()
        .filter_map(|c| match c {
            std::path::Component::Prefix(p) => {
                Some(p.as_os_str().to_string_lossy().to_ascii_lowercase())
            }
            std::path::Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    actual_parts.len() > expected_parts.len()
        && actual_parts[..expected_parts.len()] == expected_parts[..]
}

pub(crate) fn safe_foreground(hwnd: isize) -> bool {
    !catalog::is_shell_window(hwnd)
}

fn is_file_explorer_name(name: &str) -> bool {
    let n = name.trim().to_lowercase();
    matches!(
        n.as_str(),
        "文件资源管理器" | "资源管理器" | "file explorer" | "windows explorer" | "explorer"
    )
}

#[derive(Debug)]
enum Target {
    Window(isize, bool),
    ProcessWindow(isize, bool, String),
    Loading,
    Shortcut(PathBuf, PathBuf, String),
    BuiltinExplorer,
}
fn resolve_shortcuts_from(paths: Vec<PathBuf>) -> Result<Option<Target>, Discovery> {
    let mut result = None;
    for path in paths {
        let Some((exe, args)) = catalog::shortcut_target(&path) else {
            continue;
        };
        if let Some(Target::Shortcut(_, old, old_args)) = &result {
            if *old != exe || *old_args != args {
                return Err(Discovery::Ambiguous);
            }
        } else {
            result = Some(Target::Shortcut(path, exe, args));
        }
    }
    Ok(result)
}
fn resolve_shortcuts(name: &str) -> Result<Option<Target>, Discovery> {
    if let Some(exact) = resolve_shortcuts_from(catalog::shortcut_paths(name))? {
        return Ok(Some(exact));
    }
    resolve_shortcuts_from(catalog::fuzzy_shortcut_paths(name))
}
fn choose_running_target(
    window: Option<(isize, bool)>,
    exe: String,
    shortcut: Option<Target>,
) -> Target {
    if let Some((id, min)) = window {
        Target::ProcessWindow(id, min, exe)
    } else if let Some(sc) = shortcut {
        sc
    } else {
        Target::Loading
    }
}
fn resolve(name: &str) -> Result<Target, Discovery> {
    if !valid_name(name) {
        return Err(Discovery::Unknown);
    }
    if is_file_explorer_name(name) {
        return Ok(Target::BuiltinExplorer);
    }
    if let Some((id, min)) = catalog::exact_window(name).map_err(|_| Discovery::Ambiguous)? {
        return Ok(Target::Window(id, min));
    }
    if let Some(exe) = find_running_target_process(name) {
        let window = catalog::window_for_process(&exe);
        let shortcut = if window.is_none() {
            resolve_shortcuts(name)?
        } else {
            None
        };
        return Ok(choose_running_target(window, exe, shortcut));
    }
    resolve_shortcuts(name)?.ok_or(Discovery::Missing)
}

#[derive(Default, Clone, Copy, PartialEq, Debug)]
enum Search {
    #[default]
    Fresh,
    Open,
    Typed,
    Spent,
}

struct Loading {
    name: String,
    started: Instant,
    process_only: bool,
    expected_exe: Option<String>,
}
#[derive(Default)]
pub(crate) struct LaunchState {
    goal: Option<String>,
    tried: Vec<String>,
    failed_names: Vec<String>,
    loading: Option<Loading>,
    opened: Option<(String, bool)>,
    confirmed_entry: Option<(String, bool)>,
    search: Search,
    misses: u8,
    memory: crate::playbook::LocalLaunchMemory,
    learn: bool,
    progress: TaskProgress,
    user_entry: Option<String>,
    direct_exe: Option<PathBuf>,
    dedicated_hwnd: Option<isize>,
}

impl LaunchState {
    pub fn for_task(task: &str, enabled: bool) -> Self {
        if !enabled {
            return Self::default();
        }
        let Some(name) = direct_name(task) else {
            return Self::default();
        };
        Self {
            goal: Some(name.into()),
            memory: crate::playbook::LocalLaunchMemory::load(name),
            learn: true,
            ..Default::default()
        }
    }
    pub fn active(&self) -> bool {
        self.goal.is_some()
    }
    async fn discover(name: String) -> Discovery {
        if !valid_name(&name) {
            return Discovery::Unknown;
        }
        let lookup = tokio::task::spawn_blocking(move || resolve(&name));
        match tokio::time::timeout(Duration::from_millis(1200), lookup).await {
            Ok(Ok(Ok(target))) => Discovery::from_target(&target),
            Ok(Ok(Err(reason))) => reason,
            _ => Discovery::Unknown,
        }
    }
    /// The first observation gets the exact goal's availability, never the inventory.
    /// Lookup is not an authorization. open() resolves and validates again before dispatch.
    pub async fn prepare(
        &mut self,
        decision: &Decision,
        job: &Job,
        selection: &crate::selection::Selection,
    ) -> Option<String> {
        if !self.tracking() {
            return Some(String::new());
        }
        if let Some(name) = self.goal.clone().filter(|_| self.progress.direct.is_none()) {
            let status = decision.while_current(job, Self::discover(name)).await?;
            decision.trace(job, 0, &format!("goal_lookup={status:?}"));
            self.progress.direct = Some(status);
        }
        self.progress.prepare(
            selection.target_evidence(),
            self.loading.is_some() || selection.awaiting_result(),
        );
        if self.progress.replan() {
            decision.trace(job, 0, "replan=unsupported_hypothesis");
        }
        let mut summary = self.progress.summary();
        if self.search == Search::Spent {
            summary.push_str("已尝试系统搜索，可根据当前画面继续。");
        }
        if self.dedicated_hwnd.is_some() {
            summary.push_str("同名快捷方式的程序路径与前台进程一致。请区分应用启动界面和最终目标窗口，按用户要求判断终态。");
        }
        if self.loading.is_some() {
            summary.push_str("已提交打开请求，仍在等待窗口。");
        }
        if self.memory.preferred.is_some() && self.tried.is_empty() {
            summary.push_str("目标原名有可在本机重新核实的历史入口。");
        }
        Some(summary)
    }
    fn tracking(&self) -> bool {
        self.active() || self.progress.probing
    }
    pub fn requested(&mut self, selection: &crate::selection::Selection) {
        if self.tracking() {
            self.progress
                .sent(self.loading.is_some() || selection.awaiting_result());
        }
    }
    pub fn record_probe(&mut self, id: isize, x: f64, y: f64, label: Option<&str>, target: bool) {
        if self.tracking() {
            self.progress.observed(id, x, y, label, target);
        }
    }
    pub async fn query(
        &mut self,
        name: &str,
        decision: &Decision,
        job: &Job,
    ) -> Option<&'static str> {
        if !self.tracking() || !valid_name(name) {
            return Some("查询需要本次应用任务的有效应用名");
        }
        let prior = if self.goal.as_ref().is_some_and(|g| same(g, name)) {
            self.progress.direct
        } else {
            self.progress.queried(name)
        };
        if let Some(status) = prior {
            self.progress.duplicate_query();
            decision.trace(job, 0, "application_query=cached");
            return Some(status.describe());
        }
        let result = decision
            .while_current(job, Self::discover(name.into()))
            .await?;
        if !decision.current(job) {
            return None;
        }
        self.progress.add_query(name.into(), result);
        decision.trace(job, 0, &format!("application_query={result:?}"));
        Some(result.describe())
    }
    pub fn steer(&mut self, note: &str) {
        if !self.active() {
            self.progress = TaskProgress::default();
            return;
        }
        if let Some(name) = ["改成", "换成", "我说的是", "切换到"]
            .iter()
            .find_map(|m| note.rsplit_once(*m).map(|(_, s)| s.trim()))
        {
            let replacement = direct_name(name).unwrap_or(name);
            *self = Self::default();
            if valid_name(replacement) {
                self.goal = Some(replacement.into());
                self.memory = crate::playbook::LocalLaunchMemory::load(replacement);
            }
            return;
        }
        if direct_name(note).is_some() {
            *self = Self::for_task(note, true);
            self.learn = false;
            return;
        }
        if !crate::playbook::is_route_correction(note) {
            self.learn = false;
        }
        self.user_entry = crate::playbook::route_correction(note)
            .filter(|n| valid_name(n))
            .map(str::to_owned);
        self.memory.preferred = None;
        self.progress = TaskProgress::default();
        self.failed_names.clear();
        self.misses = 0;
    }
    pub fn observe(
        &mut self,
        window: &(isize, String),
        selection: &mut crate::selection::Selection,
    ) {
        self.dedicated_hwnd = None;
        selection.bind_direct_window(None);
        if self.active()
            && catalog::is_search(window.0)
            && matches!(self.search, Search::Open | Search::Typed)
        {
            selection.enter_search();
            return;
        }
        if self.tracking() && safe_foreground(window.0) && !catalog::is_search(window.0) {
            let actual_exe = catalog::image_path(window.0);
            if let (Some(goal), Some(expected)) = (&self.goal, &self.direct_exe) {
                if (same(goal, &window.1)
                    || window
                        .1
                        .strip_suffix("启动器")
                        .is_some_and(|title| same(title.trim_end_matches([' ', '-']), goal)))
                    && actual_exe
                        .as_deref()
                        .is_some_and(|actual| same_app_install_tree(expected, actual))
                {
                    self.dedicated_hwnd = Some(window.0);
                    selection.bind_direct_window(Some((window.0, goal.clone())));
                }
            }
            self.observe_title(&window.1);
            let loading_matched = self
                .loading
                .as_ref()
                .and_then(|l| l.expected_exe.as_deref())
                .is_some_and(|e| catalog::window_matches_process(window.0, e))
                || (self.loading.is_some()
                    && self
                        .direct_exe
                        .as_deref()
                        .zip(actual_exe.as_deref())
                        .is_some_and(|(exp, act)| same_app_install_tree(exp, act)));
            if loading_matched {
                self.confirm_loading_by_exe();
            }
            if self
                .confirmed_entry
                .as_ref()
                .is_some_and(|(name, via)| *via && ready(name, &window.1))
            {
                selection.require_selection();
            }
        }
    }
    // The model requests a concrete application. A previously confirmed route
    // is resolved locally for this exact goal only, never added to the prompt.
    fn entry_name(&self, name: &str, launcher: bool) -> String {
        if !launcher && self.goal.as_deref().is_some_and(|g| same(g, name)) && self.opened.is_none()
        {
            if let Some(local) = self.user_entry.as_ref().or(self.memory.preferred.as_ref()) {
                if valid_name(local) && !self.tried.iter().any(|n| same(n, local)) {
                    return local.clone();
                }
            }
        }
        name.to_owned()
    }
    fn observe_title(&mut self, title: &str) {
        if let Some((name, via)) = &self.opened {
            if ready(name, title) {
                self.confirmed_entry = Some((name.clone(), *via));
                self.loading = None;
            }
        }
    }
    fn confirm_loading_by_exe(&mut self) {
        self.loading = None;
        if let Some((name, via)) = &self.opened {
            self.confirmed_entry = Some((name.clone(), *via));
        }
    }
    #[cfg(test)]
    fn clear_loading_if_exe_matches(&mut self, fg_exe: &str) -> bool {
        let matched = self
            .loading
            .as_ref()
            .and_then(|l| l.expected_exe.as_deref())
            .is_some_and(|e| e.eq_ignore_ascii_case(fg_exe));
        if matched {
            self.confirm_loading_by_exe();
        }
        matched
    }
    pub fn remember(&self, navigation_verified: bool) {
        if !self.learn {
            return;
        }
        if let (Some(goal), Some((entry, via))) = (&self.goal, &self.confirmed_entry) {
            let (id, title) = foreground();
            if safe_foreground(id) && !catalog::is_search(id) && ready(goal, &title) {
                self.memory.save(goal, entry, *via, navigation_verified);
            }
        }
    }
    fn block_at(&mut self, action: &str, title: &str, now: Instant) -> Option<&'static str> {
        let loading = self.loading.as_ref()?;
        if same(&loading.name, title) || (!loading.process_only && ready(&loading.name, title)) {
            self.loading = None;
            return None;
        }
        if now.saturating_duration_since(loading.started) >= Duration::from_secs(15) {
            return Some("未确认启动窗口，已停止重复操作");
        }
        if matches!(action, "wait" | "inspect" | "highlight") {
            return None;
        }
        Some("应用正在加载，请等待目标窗口，禁止重复操作")
    }
    #[cfg(test)]
    fn reject(&mut self) -> Option<&'static str> {
        self.misses += 1;
        if self.misses >= 3 {
            Some("未确认可用的应用入口，已停止。请提供相应的启动器名称或应用全名。")
        } else {
            Some("入口不可用或类型不符。立即换途径，优先依据经验推断对应启动器。禁止重复搜索、打开文件或文件夹。")
        }
    }
    pub(crate) fn is_search_chord(plan: &AgentActionPlan) -> bool {
        plan.action == "hotkey"
            && plan
                .keys
                .as_ref()
                .is_some_and(|k| k.len() == 2 && same(&k[0], "win") && same(&k[1], "s"))
    }
    pub fn record(&mut self, plan: &str) {
        if !self.active() {
            return;
        }
        match plan {
            "scroll" => self.progress.clear_positions(),
            "hotkey" if self.search == Search::Fresh => self.search = Search::Open,
            "type" if self.search == Search::Open => self.search = Search::Typed,
            "click" | "left_click" if self.search == Search::Typed => {
                self.search = Search::Spent;
                // A search click alone does not establish which application opened.
            }
            _ => (),
        }
    }
    // Count successful input, never inference requests, rejected proposals or waits.
    pub fn record_input(
        &mut self,
        action: &str,
        search_chord: bool,
        selection: &crate::selection::Selection,
    ) {
        if !matches!(action, "open_app" | "open_launcher") {
            self.requested(selection);
        }
        if action != "hotkey" || search_chord {
            self.record(action);
        }
    }
    #[cfg(test)]
    fn guard_with(
        &mut self,
        plan: &AgentActionPlan,
        title: &str,
        shell: bool,
        search: bool,
        verified_result: bool,
    ) -> Option<&'static str> {
        if let Some(msg) = self.block_at(
            &plan.action,
            if shell || search { "" } else { title },
            Instant::now(),
        ) {
            return Some(msg);
        }
        let goal = self.goal.as_deref()?;
        if matches!(plan.action.as_str(), "open_app" | "open_launcher") {
            if let Some(candidate) = plan.text.as_deref() {
                let alternative = !same(candidate, goal);
                let supported = self
                    .user_entry
                    .as_ref()
                    .or(self.memory.preferred.as_ref())
                    .is_some_and(|trusted| same(trusted, candidate));
                let untried_exact = self.progress.direct.is_some_and(Discovery::found)
                    && !self.tried.iter().any(|n| same(n, goal));
                if alternative && untried_exact && !supported {
                    self.misses += 1;
                    return Some(if self.misses >= 3 {
                        "未能核实中间应用与目标的关系，已停止。"
                    } else {
                        "本机已有原目标的同名入口。所提中间应用与目标的关系未经核实，未打开。请依据证据重新决策。"
                    });
                }
            }
        }
        let platform = !shell
            && !search
            && (self
                .confirmed_entry
                .as_ref()
                .is_some_and(|(name, via)| *via && ready(name, title))
                || crate::selection::launcher(title)
                || self.dedicated_hwnd.is_some());
        let target = !shell && !search && ready(goal, title);
        let allowed = match plan.action.as_str() {
            "inspect" | "highlight" => true,
            "open_app" | "open_launcher" => plan.text.as_deref().is_some_and(|n| {
                self.tried.len() < 3
                    && !self
                        .opened
                        .as_ref()
                        .is_some_and(|(actual, _)| same(actual, n))
                    && valid_name(n)
                    && !self.tried.iter().any(|t| same(t, n))
                    && (same(n, goal)
                        || plan.action == "open_launcher"
                        || crate::selection::launcher(n))
                    && !(n.starts_with(goal) && !same(n, goal) && !crate::selection::launcher(n))
            }),
            "done" => {
                target
                    || (!shell
                        && !search
                        && !platform
                        && crate::playbook::known_app(goal).is_some_and(|app| {
                            crate::playbook::exact_app_name(&app, goal)
                                && crate::playbook::exact_app_name(&app, title)
                        }))
            }
            "wait" => target || platform || self.opened.is_some(),
            "hotkey" => {
                Self::is_search_chord(plan)
                    && self.search == Search::Fresh
                    && (!platform || self.progress.replan())
                    && !target
            }
            "type" => {
                search
                    && self.search == Search::Open
                    && plan.text.as_deref().is_some_and(|s| same(s, goal))
                    && !plan.press_enter.unwrap_or(false)
                    && plan.x.is_none()
                    && plan.y.is_none()
            }
            "click" | "left_click" => {
                (platform || target || (search && self.search == Search::Typed && verified_result))
                    && !plan.double_click.unwrap_or(false)
                    && plan.count.unwrap_or(1) == 1
                    && !plan.alt_click.unwrap_or(false)
                    && plan.button.as_deref().unwrap_or("left") == "left"
            }
            "hover" | "scroll" => platform || target,
            _ => false,
        };
        if !allowed {
            if search || matches!(self.search, Search::Open | Search::Typed) {
                self.search = Search::Spent;
            }
            return self.reject();
        }
        None
    }
    fn already_missed(&self, name: &str) -> bool {
        self.failed_names.iter().any(|n| same(n, name))
    }
    fn record_miss(&mut self, name: &str) {
        let trimmed = name.trim();
        if !trimmed.is_empty() && !self.already_missed(trimmed) {
            self.failed_names.push(trimmed.to_owned());
        }
    }
    pub async fn open(
        &mut self,
        name: &str,
        launcher: bool,
        decision: &Decision,
        job: &Job,
        turn: &mut TurnGuard,
    ) -> Result<String, String> {
        let requested = name.trim().to_owned();
        if self.already_missed(&requested) {
            self.progress.failed();
            return Err(
                "该应用名称刚已在本机核验未找到，请勿重复或仅改大小写重试 open_app，请改用其他名称或点击任务栏搜索框查找。"
                    .into(),
            );
        }
        let resolved = self.entry_name(&requested, launcher);
        let query = resolved.clone();
        let reused = !same(&query, &requested);
        let lookup = tokio::task::spawn_blocking(move || {
            // A saved intermediate must not override an already running target.
            if reused {
                if let Some((id, min)) = catalog::exact_window(&requested)? {
                    return Ok((requested, Target::Window(id, min)));
                }
                if let Some(exe) = find_running_target_process(&requested) {
                    let window = catalog::window_for_process(&exe);
                    let shortcut = if window.is_none() {
                        resolve_shortcuts(&requested).map_err(|s| s.describe().to_owned())?
                    } else {
                        None
                    };
                    return Ok((requested, choose_running_target(window, exe, shortcut)));
                }
            }
            resolve(&query)
                .map(|target| (query, target))
                .map_err(|status| status.describe().to_owned())
        });
        let result = tokio::time::timeout(Duration::from_millis(1200), lookup).await;
        if !decision.current(job) {
            return Err("启动前上下文已变化".into());
        }
        if self.active() {
            self.tried.push(resolved);
            if self.search != Search::Fresh {
                self.search = Search::Spent;
            }
        }
        let resolved_target = result
            .map_err(|_| "入口核验超时".to_owned())
            .and_then(|r| r.map_err(|_| "入口核验失败".to_owned()))
            .and_then(|r| r);
        let (actual, target) = match resolved_target {
            Ok(pair) => pair,
            Err(e) => {
                self.record_miss(name);
                self.progress.failed();
                return Err(e);
            }
        };
        let name = actual.as_str();
        if reused {
            decision.trace(job, 0, "local_memory_candidate_checked");
        }
        let process_only = matches!(target, Target::Loading);
        let direct_exe = match &target {
            Target::Shortcut(_, exe, _) if self.goal.as_deref().is_some_and(|g| same(g, name)) => {
                Some(exe.clone())
            }
            Target::Window(id, _) | Target::ProcessWindow(id, _, _)
                if self.goal.as_deref().is_some_and(|g| same(g, name)) =>
            {
                catalog::image_path(*id)
            }
            _ => None,
        };
        let loading_exe = match &target {
            Target::ProcessWindow(_, _, exe) => Some(exe.clone()),
            Target::Shortcut(_, exe, _) => {
                exe.file_name().and_then(|s| s.to_str()).map(str::to_owned)
            }
            _ => None,
        };
        let kind = match target {
            Target::Window(id, min) => {
                if catalog::exact_window(name)?.map(|w| w.0) != Some(id) || !decision.current(job) {
                    return Err("窗口身份已变化".into());
                }
                focus_window(id, min)?;
                turn.input_succeeded();
                "window"
            }
            Target::ProcessWindow(id, min, exe) => {
                if !catalog::window_matches_process(id, &exe) || !decision.current(job) {
                    return Err("窗口身份已变化".into());
                }
                focus_window(id, min)?;
                turn.input_succeeded();
                "process_window"
            }
            Target::Shortcut(path, exe, args) => {
                if catalog::shortcut_target(&path) != Some((exe, args)) || !decision.current(job) {
                    return Err("快捷方式目标或任务已变化".into());
                }
                open_shortcut(&path)?;
                turn.input_succeeded();
                "shortcut"
            }
            Target::BuiltinExplorer => {
                open_file_explorer()?;
                turn.input_succeeded();
                "builtin_explorer"
            }
            Target::Loading => "running",
        };
        let via = launcher || self.goal.as_ref().is_some_and(|g| !same(g, name));
        decision.trace(job, 0, &format!("launch_source={kind} intermediate={via}"));
        self.direct_exe = direct_exe;
        self.dedicated_hwnd = None;
        self.progress.opened(via);
        self.opened = Some((name.into(), via));
        self.confirmed_entry = None;
        self.misses = 0;
        let start = Instant::now();
        self.loading = Some(Loading {
            name: name.into(),
            started: start,
            process_only,
            expected_exe: loading_exe.clone(),
        });
        let _wait = turn.stage(Stage::Wait);
        let fresh_launch = matches!(kind, "shortcut" | "builtin_explorer");
        // Cold-starting desktop apps (Electron/IDEs/creative suites/launchers) often need
        // 2.5–4.5s before presenting their main window; exit immediately on arrival.
        while start.elapsed() < Duration::from_millis(4500) && decision.valid_revision(job) {
            let (hwnd, title) = foreground();
            let fg_matches_exe = loading_exe
                .as_deref()
                .is_some_and(|e| catalog::window_matches_process(hwnd, e))
                || self
                    .direct_exe
                    .as_deref()
                    .zip(catalog::image_path(hwnd).as_deref())
                    .is_some_and(|(exp, act)| same_app_install_tree(exp, act));
            if safe_foreground(hwnd)
                && (fg_matches_exe || self.block_at("done", &title, Instant::now()).is_none())
            {
                if fg_matches_exe {
                    self.confirm_loading_by_exe();
                } else {
                    self.observe_title(&title);
                }
                // Brief first-paint settle on fresh launches so GPU/Electron/WebView windows
                // finish rendering their initial UI instead of returning a blank first frame.
                if fresh_launch && decision.valid_revision(job) {
                    tokio::time::sleep(Duration::from_millis(220)).await;
                }
                return Ok(if via {
                    "中间应用已打开，核对导航和目标选中状态，尚未启动目标。"
                } else {
                    "已检测到前台窗口，请核实目标是否就绪。"
                }
                .into());
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        Ok("窗口尚未核实，请等待，不要重复启动".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn plan(raw: &str) -> AgentActionPlan {
        crate::agent::parse_actions_from_raw(raw).unwrap().remove(0)
    }
    fn state() -> LaunchState {
        LaunchState {
            goal: Some("星海纪元".into()),
            learn: true,
            ..Default::default()
        }
    }
    #[test]
    fn only_executed_inputs_advance_exploration_and_hotkeys_keep_their_identity() {
        let mut state = state();
        let selection = crate::selection::Selection::default();
        state.progress.opened(true);
        for _ in 0..12 {
            state.progress.prepare(false, false);
        }
        assert_eq!(state.progress.branch, 0);
        state.record_input("hotkey", false, &selection);
        assert!(state.search == Search::Fresh);
        for _ in 0..10 {
            state.record_input("hover", false, &selection);
        }
        assert_eq!(state.progress.branch, 11);
        assert!(state.progress.replan());
        state.record_input("hotkey", true, &selection);
        assert!(state.search == Search::Open);
    }

    #[test]
    fn mixed_search_rejects_folders_and_allows_new_model_entry() {
        let mut s = state();
        let chord = plan(r#"{"action":"hotkey","keys":["win","s"]}"#);
        assert!(s.guard_with(&chord, "桌面", true, false, false).is_none());
        s.record("hotkey");
        let typed = plan(r#"{"action":"type","text":"星海纪元"}"#);
        assert!(s.guard_with(&typed, "搜索", false, true, false).is_none());
        s.record("type");
        let bad = plan(r#"{"action":"click","x":326,"y":263,"reason":"打开游戏"}"#);
        assert!(s.guard_with(&bad, "搜索", false, true, false).is_some());
        assert_eq!(s.search, Search::Spent);
        assert!(s.guard_with(&chord, "搜索", false, true, false).is_some());
        let via = plan(r#"{"action":"open_launcher","name":"通用游戏启动器"}"#);
        assert!(s.guard_with(&via, "搜索", false, true, false).is_none());
        assert!(s
            .guard_with(&bad, "星海纪元FES", true, false, false)
            .is_some());
        assert!(s
            .guard_with(
                &plan(r#"{"action":"open_app","name":"星海纪元FES"}"#),
                "搜索",
                false,
                true,
                false
            )
            .is_some());
        assert!(s
            .guard_with(
                &plan(r#"{"action":"done"}"#),
                "星海纪元FES",
                true,
                false,
                false
            )
            .is_some());
    }
    #[test]
    fn model_tool_call_changes_strategy_without_enumerating_apps() {
        let mut s = LaunchState {
            goal: Some("纸船".into()),
            learn: true,
            ..Default::default()
        };
        s.tried.push("纸船".into());
        let via = crate::stream_agent::tool_call_to_plan(&crate::stream_agent::StreamToolCall {
            call_id: "1".into(),
            name: "gui_open_launcher".into(),
            arguments: r#"{"name":"帆板中心","reason":"从对应平台打开"}"#.into(),
        })
        .unwrap();
        assert_eq!(via.action, "open_launcher");
        assert!(s.guard_with(&via, "搜索", false, true, false).is_none());
        s.opened = Some((via.text.unwrap(), true));
        s.observe_title("帆板中心");
        let done = crate::stream_agent::tool_call_to_plan(&crate::stream_agent::StreamToolCall {
            call_id: "2".into(),
            name: "gui_done".into(),
            arguments: r#"{"reason":"已就绪","rememberEntry":true}"#.into(),
        })
        .unwrap();
        assert!(done.remember_entry);
        assert!(s
            .guard_with(&done, "帆板中心", false, false, false)
            .is_some());
        assert!(s.guard_with(&done, "纸船", false, false, false).is_none());
        assert!(plan(r#"{"action":"done","rememberEntry":true}"#).remember_entry);
    }
    #[test]
    fn unsupported_intermediate_is_rejected_even_if_its_own_program_exists() {
        let mut state = LaunchState {
            goal: Some("青屿".into()),
            ..Default::default()
        };
        state.progress.direct = Some(Discovery::Shortcut);
        state
            .progress
            .add_query("猜测平台".into(), Discovery::Window);
        let wrong = plan(r#"{"action":"open_launcher","name":"猜测平台"}"#);
        let correct = plan(r#"{"action":"open_app","name":"青屿"}"#);
        assert!(state
            .guard_with(&wrong, "桌面", true, false, false)
            .is_some());
        assert!(state.tried.is_empty() && state.opened.is_none());
        assert!(state
            .guard_with(&correct, "桌面", true, false, false)
            .is_none());
        state.steer("要通过猜测平台");
        state.progress.direct = Some(Discovery::Shortcut);
        assert!(state
            .guard_with(&wrong, "桌面", true, false, false)
            .is_none());
    }

    #[test]
    fn no_progress_survives_frame_invalidation_but_does_not_block_a_new_method() {
        let mut state = LaunchState {
            goal: Some("青屿".into()),
            ..Default::default()
        };
        let mut selection = crate::selection::Selection::default();
        state.progress.direct = Some(Discovery::Missing);
        state.progress.opened(true);
        state.tried.push("候选一".into());
        state.confirmed_entry = Some(("候选一".into(), true));
        for i in 0..5 {
            state.requested(&selection);
            state.record_probe(7, 125., 250. + i as f64 * 55., Some("其他名字"), false);
            selection.invalidate();
        }
        let report = state.progress.summary();
        assert!(report.contains("5 处") && report.contains("重新评估"));
        let next = crate::stream_agent::build_turn_prompt(
            true,
            6,
            "打开青屿",
            &[],
            "",
            "",
            "",
            "",
            &[],
            &report,
        );
        assert!(next.contains("重新评估"));
        let new_route = plan(r#"{"action":"open_launcher","name":"候选二"}"#);
        let wrong = plan(r#"{"action":"open_launcher","name":"候选一"}"#);
        let search = plan(r#"{"action":"hotkey","keys":["win","s"]}"#);
        assert!(state
            .guard_with(&wrong, "候选一", false, false, false)
            .is_some());
        assert!(state
            .guard_with(&search, "候选一", false, false, false)
            .is_none());
        assert!(state
            .guard_with(&new_route, "候选一", false, false, false)
            .is_none());
        assert!(state
            .guard_with(&plan(r#"{"action":"done"}"#), "候选一", false, false, false)
            .is_some());
    }

    #[test]
    fn verified_search_row_only_allows_single_click() {
        let mut s = state();
        s.search = Search::Typed;
        let mut p = plan(r#"{"action":"click","x":320,"y":220}"#);
        assert!(s.guard_with(&p, "搜索", false, true, true).is_none());
        p.double_click = Some(true);
        assert!(s.guard_with(&p, "搜索", false, true, true).is_some());
        assert!(s
            .guard_with(
                &plan(r#"{"action":"type","text":"星海纪元","pressEnter":true}"#),
                "搜索",
                false,
                true,
                true
            )
            .is_some());
    }
    #[test]
    fn receipt_does_not_authorize_an_unrelated_or_already_failed_entry() {
        let mut s = state();
        s.memory.preferred = Some("通用游戏启动器".into());
        assert_eq!(s.entry_name("星海纪元", false), "通用游戏启动器");
        assert_eq!(s.entry_name("其他目标", false), "其他目标");
        s.tried.push("通用游戏启动器".into());
        assert_eq!(s.entry_name("星海纪元", false), "星海纪元");
        s.memory.preferred = Some(r"C:\temp\app.exe".into());
        assert_eq!(s.entry_name("星海纪元", false), "星海纪元");
        s.steer("要通过另一个启动器");
        assert!(s.memory.preferred.is_none());
        assert!(s.learn);
        s.steer("这次不要操作");
        assert!(!s.learn);
    }
    #[test]
    fn loading_holds_duplicate_actions_until_foreground_is_ready() {
        let start = Instant::now();
        let mut s = LaunchState {
            loading: Some(Loading {
                name: "应用".into(),
                started: start,
                process_only: false,
                expected_exe: None,
            }),
            ..Default::default()
        };
        for action in ["click", "double_click", "open_app", "hotkey", "done"] {
            assert!(s.block_at(action, "桌面", start).is_some());
        }
        assert!(s.block_at("wait", "桌面", start).is_none());
        assert!(s
            .block_at("wait", "桌面", start + Duration::from_secs(16))
            .unwrap()
            .contains("已停止"));
        assert!(s
            .block_at("done", "应用启动器", start + Duration::from_secs(17))
            .is_none());
        assert!(s.loading.is_none());
    }
    #[test]
    fn exact_launch_names_never_select_compound_or_file_tasks() {
        assert_eq!(
            direct_name("找到银翼工坊的快捷方式，启动该游戏的启动器"),
            Some("银翼工坊")
        );
        assert_eq!(direct_name("请帮我打开纸船"), Some("纸船"));
        for t in [
            "打开网页，然后登录",
            "打开星海纪元FES文件夹",
            "打开文档",
            "打开我的笔记.txt",
            "打开../tool",
            "打开应用，然后搜索",
        ] {
            assert_eq!(direct_name(t), None, "{t}");
        }
        assert!(!ready("应用", "另一个应用启动器"));
        assert!(ready("应用", "应用启动器"));
        assert!(!ready("星海纪元", "星海纪元FES"));
    }
    #[test]
    #[ignore = "recheck the first proposal of a specified historical launch without executing any input"]
    fn replay_first_proposal_without_input() {
        let timestamp = std::env::var("LITESKYDIVE_REPLAY_TASK_START").unwrap();
        let log = std::path::PathBuf::from(std::env::var_os("APPDATA").unwrap())
            .join("LiteSkydive")
            .join("agent.log");
        let text = std::fs::read_to_string(log).unwrap();
        let mut lines = text
            .lines()
            .skip_while(|s| !s.starts_with(&format!("[{timestamp}] === INCOMING TASK:")));
        let task = lines
            .next()
            .unwrap()
            .split_once("TASK: '")
            .unwrap()
            .1
            .strip_suffix("' ===")
            .unwrap();
        let Some(first) = lines
            .take_while(|line| !line.contains("=== END") && !line.contains("=== INCOMING"))
            .find(|line| line.contains("StreamTurn ("))
        else {
            panic!("no first proposal")
        };
        let (tool, args) = first
            .split_once("): gui_")
            .unwrap()
            .1
            .split_once('(')
            .unwrap();
        let proposal =
            crate::stream_agent::tool_call_to_plan(&crate::stream_agent::StreamToolCall {
                call_id: "fixture".into(),
                name: format!("gui_{tool}"),
                arguments: args.strip_suffix(')').unwrap().into(),
            })
            .unwrap();
        let mut state = LaunchState::for_task(task, true);
        let goal = state.goal.clone().unwrap();
        assert_eq!(proposal.action, "open_launcher");
        let direct = Discovery::from_target(&resolve(&goal).expect("missing direct program"));
        assert!(direct.found());
        state.progress.direct = Some(direct);
        let rejected = state
            .guard_with(&proposal, "", true, false, false)
            .is_some();
        let next = plan(&serde_json::json!({"action":"open_app","name":goal}).to_string());
        let allowed = state.guard_with(&next, "", true, false, false).is_none();
        assert!(rejected && allowed && state.tried.is_empty() && state.opened.is_none());
        eprintln!("first proposal replay: direct={direct:?} unsupported_intermediate_rejected={rejected} simulated_direct_allowed={allowed} native_inputs=0");
    }

    #[test]
    #[ignore = "local read-only, checks one explicitly named shortcut without executing it"]
    fn resolve_one_local_entry_without_input() {
        let name = std::env::var("LITESKYDIVE_LOCAL_ENTRY").unwrap();
        if let Ok(goal) = std::env::var("LITESKYDIVE_LOCAL_GOAL") {
            let task = LaunchState::for_task(&format!("打开{goal}"), true);
            assert!(
                same(&task.entry_name(&goal, false), &name),
                "saved preference did not select the expected name"
            );
        }
        let target = resolve(&name).expect("no verified entry");
        assert!(matches!(
            target,
            Target::Shortcut(..) | Target::Window(..) | Target::ProcessWindow(..)
        ));
        eprintln!("verified one candidate, no launch dispatched");
    }

    #[test]
    fn running_process_prefers_existing_window_or_shortcut_over_loading_deadlock() {
        let win = choose_running_target(Some((42, true)), "chrome.exe".into(), None);
        assert!(matches!(
            win,
            Target::ProcessWindow(42, true, ref exe) if exe == "chrome.exe"
        ));
        assert_eq!(Discovery::from_target(&win), Discovery::Window);

        let sc = Target::Shortcut(
            PathBuf::from(r"C:\Users\Public\Desktop\Chrome.lnk"),
            PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            String::new(),
        );
        let fallback_sc = choose_running_target(None, "chrome.exe".into(), Some(sc));
        assert!(matches!(fallback_sc, Target::Shortcut(..)));

        let loading_only = choose_running_target(None, "chrome.exe".into(), None);
        assert!(matches!(loading_only, Target::Loading));
    }

    #[test]
    fn loading_clears_when_expected_process_reaches_foreground() {
        let mut s = LaunchState {
            opened: Some(("Chrome".into(), false)),
            loading: Some(Loading {
                name: "Chrome".into(),
                started: Instant::now(),
                process_only: false,
                expected_exe: Some("chrome.exe".into()),
            }),
            ..Default::default()
        };
        assert!(!s.clear_loading_if_exe_matches("notepad.exe"));
        assert!(s.loading.is_some());
        assert!(s.clear_loading_if_exe_matches("CHROME.EXE"));
        assert!(s.loading.is_none());
        assert_eq!(s.confirmed_entry, Some(("Chrome".into(), false)));
    }

    #[test]
    fn failed_open_app_names_deduplicate_case_insensitively() {
        let mut s = LaunchState::default();
        assert!(!s.already_missed("Minimax"));
        s.record_miss("Minimax");
        assert!(s.already_missed("MiniMax"));
        assert!(s.already_missed("minimax"));
        assert!(s.already_missed("  MINIMAX "));
        assert!(!s.already_missed("MiniMax Code"));
        assert_eq!(s.failed_names.len(), 1);
    }

    #[test]
    fn same_app_install_tree_allows_versioned_bootstrapper_subdirectories_only() {
        // Bootstrapper in dedicated app dir -> versioned child launcher exe
        assert!(same_app_install_tree(
            std::path::Path::new(r"D:\Games\DemoLauncher\Launcher.exe"),
            std::path::Path::new(r"D:\Games\DemoLauncher\1.2.8.2416\DemoLauncherCN.exe"),
        ));
        assert!(same_app_install_tree(
            std::path::Path::new(r"C:\Users\Dev\AppData\Local\ChatApp\Update.exe"),
            std::path::Path::new(r"C:\Users\Dev\AppData\Local\ChatApp\app-1.0.9\ChatApp.exe"),
        ));
        // Unrelated app directory must NOT match
        assert!(!same_app_install_tree(
            std::path::Path::new(r"D:\Games\DemoLauncher\Launcher.exe"),
            std::path::Path::new(r"D:\Games\OtherGame\Game.exe"),
        ));
        // Generic OS / shared roots must NEVER match sibling/child apps
        assert!(!same_app_install_tree(
            std::path::Path::new(r"C:\Windows\notepad.exe"),
            std::path::Path::new(r"C:\Windows\System32\calc.exe"),
        ));
        assert!(!same_app_install_tree(
            std::path::Path::new(r"C:\Program Files\foo.exe"),
            std::path::Path::new(r"C:\Program Files\OtherApp\bar.exe"),
        ));
        assert!(!same_app_install_tree(
            std::path::Path::new(r"C:\Users\Dev\Desktop\tool.exe"),
            std::path::Path::new(r"C:\Users\Dev\Desktop\Sub\other.exe"),
        ));
    }

    #[test]
    fn verified_target_window_allows_in_window_clicks_while_shell_and_search_stay_blocked() {
        let mut s = LaunchState {
            goal: Some("星海纪元".into()),
            ..Default::default()
        };
        let click = plan(r#"{"action":"click","x":785,"y":686,"reason":"点击开始游戏"}"#);
        // Once the non-shell, non-search target window is foreground, clicking inside it is allowed
        assert!(s
            .guard_with(&click, "星海纪元", false, false, false)
            .is_none());
        // Explorer folder with same name or Start Menu search stays strictly blocked
        assert!(s
            .guard_with(&click, "星海纪元", true, false, false)
            .is_some());
        assert!(s.guard_with(&click, "搜索", false, true, false).is_some());
    }

    #[test]
    fn builtin_file_explorer_names_resolve_without_requiring_shortcuts() {
        assert!(is_file_explorer_name("文件资源管理器"));
        assert!(is_file_explorer_name("资源管理器"));
        assert!(is_file_explorer_name("File Explorer"));
        assert!(!is_file_explorer_name("Visual Studio Code"));
        assert!(matches!(
            resolve("文件资源管理器"),
            Ok(Target::BuiltinExplorer)
        ));
    }
}

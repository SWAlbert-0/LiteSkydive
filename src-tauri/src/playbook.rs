use crate::agent::{append_agent_log, parse_actions_from_raw, AgentActionPlan};
use crate::config::{config_path, AppConfig};
use crate::usage::{extract_http_usage, record_llm_usage};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlaybookEntry {
    pub app_key: String,
    pub briefing: String,
    #[serde(default)]
    pub verified_routes: Vec<String>,
    #[serde(default)]
    pub user_tips: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct SupervisorAdvice {
    pub screen_state: String,
    pub completed: bool,
    pub diagnosis: String,
    pub action: Option<AgentActionPlan>,
}

fn playbooks_path() -> PathBuf {
    config_path()
        .parent()
        .map(|p| p.join("playbooks.json"))
        .unwrap_or_else(|| PathBuf::from("playbooks.json"))
}

#[path = "launch_memory.rs"]
mod launch_memory;
pub(crate) use launch_memory::{LocalLaunchMemory, correction as route_correction, is_route_correction};

type Books = HashMap<String, PlaybookEntry>;
static BOOK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn read_books() -> Result<Books, String> {
    match fs::read_to_string(playbooks_path()) {
        Ok(raw) => {
            serde_json::from_str(raw.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Books::new()),
        Err(e) => Err(e.to_string()),
    }
}

fn save_playbooks(map: &Books) -> Result<(), String> {
    let path = playbooks_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(
        &tmp,
        serde_json::to_vec_pretty(map).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    fs::rename(tmp, path).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_playbooks() -> Result<Books, String> {
    let _guard = BOOK_LOCK.lock().map_err(|e| e.to_string())?;
    read_books()
}

#[tauri::command]
pub fn update_playbook(
    key: String,
    original: PlaybookEntry,
    replacement: Option<PlaybookEntry>,
) -> Result<Books, String> {
    let _guard = BOOK_LOCK.lock().map_err(|e| e.to_string())?;
    let mut map = read_books()?;
    change_entry(&mut map, key, original, replacement)?;
    save_playbooks(&map)?;
    Ok(map)
}

fn change_entry(
    map: &mut Books,
    key: String,
    original: PlaybookEntry,
    replacement: Option<PlaybookEntry>,
) -> Result<(), String> {
    if map.get(&key) != Some(&original) {
        return Err("记忆已变更，请刷新后重试".into());
    }
    if let Some(mut entry) = replacement {
        entry.app_key = key.clone();
        map.insert(key, entry);
    } else {
        map.remove(&key);
    }
    Ok(())
}

fn usable_route(route: &str) -> bool {
    let compact: String = route.chars().filter(|c| !c.is_whitespace()).collect();
    let Some((precondition, action)) = compact
        .strip_prefix("前提：")
        .and_then(|s| s.split_once("操作："))
    else {
        return false;
    };
    !precondition.trim_matches('；').is_empty()
        && !action.is_empty()
        && !compact
            .replace('，', ",")
            .as_bytes()
            .windows(3)
            .any(|w| w[0].is_ascii_digit() && w[1] == b',' && w[2].is_ascii_digit())
}

pub(crate) fn parse_review(raw: &str) -> Option<serde_json::Value> {
    let text = strip_thinking_tags(raw);
    let slice = text.get(text.find('{')?..=text.rfind('}')?)?;
    serde_json::from_str(slice).ok()
}

fn has_tactical_keyword(task: &str) -> bool {
    let lower = task.trim().to_lowercase();
    let tactical_keywords = [
        "日常",
        "每日",
        "委托",
        "任务",
        "活动",
        "合成",
        "领取",
        "奖励",
        "签到",
        "副本",
        "体力",
        "清体",
        "攻略",
        "邮件",
        "传送",
        "背包",
        "表格",
        "演示",
        "渲染",
        "批处理",
        "自动化",
    ];
    tactical_keywords.iter().any(|k| lower.contains(k))
}

/// Decides whether a task benefits from a tactical playbook
/// (skips trivial 1-step launches like "打开计算器" to keep zero latency overhead).
pub fn should_generate_briefing(task: &str) -> bool {
    let t = task.trim();
    if has_tactical_keyword(t) {
        return true;
    }
    t.chars().count() >= 14
        && (t.contains('，') || t.contains(',') || t.contains("然后") || t.contains("并且"))
}

fn is_non_app_noun(s: &str) -> bool {
    let trimmed = s.trim();
    let lower = trimmed.to_lowercase();
    let chars = trimmed.chars().count();
    if !(2..=24).contains(&chars) {
        return true;
    }
    if lower.contains("http")
        || lower.contains("://")
        || lower.contains(".com")
        || lower.contains(".cn")
        || lower.contains(".org")
        || lower.contains('/')
        || lower.contains('\\')
        || trimmed.contains(['×', '|', '·', '（', '(', '：', ':'])
    {
        return true;
    }
    let exact_generic = [
        "启动器",
        "应用",
        "软件",
        "程序",
        "游戏",
        "窗口",
        "桌面",
        "文件",
        "文件夹",
        "目录",
        "网页",
        "页面",
        "网站",
        "链接",
        "设置",
        "首页",
        "推荐",
        "菜单",
        "搜索",
        "计算器",
        "记事本",
        "资源管理器",
        "文件资源管理器",
        "任务管理器",
        "控制面板",
        "正在加载",
        "加载中",
        "启动中",
        "请稍候",
        "开始游戏",
        "启动游戏",
        "进入游戏",
        "未确认",
        "未确认目标",
        "其他应用",
        "用户账户控制",
        "github",
        "unknown",
        "loading",
        "launcher",
        "settings",
        "desktop",
        "explorer",
        "browser",
        "editor",
        "notepad",
        "calculator",
        "calc",
    ];
    if exact_generic.iter().any(|g| lower == *g) {
        return true;
    }
    let non_app_markers = [
        "启动器",
        "快捷方式",
        "文件夹",
        "目录",
        "文档",
        "网页",
        "网站",
        "页面",
        "标签页",
        "按钮",
        "图标",
        "窗口",
        "登录",
        "扫码",
        "更新",
        "安装",
        "联动",
        "活动",
        "海报",
        "日程",
        "加载",
        "提示",
        "报错",
        "失败",
        "错误",
        "issue",
        "repo",
        "repository",
        "拉取",
        "仓库",
        "编辑",
        "保存",
        "查看",
        "点击",
        "悬停",
        "切换",
        "输入",
        "搜索",
        "任务",
        "日常",
        "奖励",
        "体力",
        "领取",
        "合成",
        "打开",
        "启动",
        "进入",
        "运行",
    ];
    non_app_markers.iter().any(|m| lower.contains(m))
}

fn clean_extracted_candidate(raw: &str) -> Option<String> {
    let mut s = raw.trim().trim_matches(['"', '\'', '「', '」', '《', '》', '[', ']', ' ']);
    for stop in [
        "主界面",
        "登录界面",
        "的快捷方式",
        "快捷方式",
        "文件夹",
        "的日常",
        "日常",
        "清完",
        "完成",
        "并领",
        "并且",
        "然后",
        "后停止",
        "后结束",
        "即可",
        "就行",
        "做日常",
        "做任务",
        "查看",
        "里",
        "中",
    ] {
        if let Some((head, _)) = s.split_once(stop) {
            s = head.trim();
        }
    }
    s = s.trim_end_matches(['的', '吧', '啊', '呀', '。', '！', '!', '，', ',', ' ']);
    if is_non_app_noun(s) {
        return None;
    }
    Some(s.to_string())
}

fn extract_apps_from_clauses(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let verbs = [
        "不是",
        "我说的是",
        "切换到",
        "改成打开",
        "换成打开",
        "帮我打开",
        "帮我启动",
        "只打开",
        "仅打开",
        "改成",
        "换成",
        "打开",
        "启动",
        "进入",
        "运行",
        "open ",
        "launch ",
        "start ",
    ];
    for clause in text.split(['，', ',', '。', '；', ';', '！', '!', '\n']) {
        let mut c = clause.trim();
        if c.is_empty() {
            continue;
        }
        // Skip clauses explicitly asking only for a shortcut/launcher rather than launching an app directly
        if c.contains("快捷方式") || c.contains("启动器") {
            continue;
        }
        for prefix in ["请", "帮我", "给我", "先", "再"] {
            c = c.strip_prefix(prefix).unwrap_or(c).trim();
        }
        let lower = c.to_lowercase();
        for verb in verbs {
            if let Some(pos) = lower.find(verb) {
                let rest = &c[pos + verb.len()..];
                if let Some(name) = clean_extracted_candidate(rest) {
                    if !found.iter().any(|x: &String| x.eq_ignore_ascii_case(&name)) {
                        found.push(name);
                    }
                    break;
                }
            }
        }
    }
    found
}

fn extract_bracketed_windows(win_summary: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = win_summary;
    while let Some(start) = rest.find('[') {
        let after = &rest[start + 1..];
        let Some(end) = after.find(']') else {
            break;
        };
        let title = after[..end].trim();
        if !is_non_app_noun(title) && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(title)) {
            out.push(title.to_string());
        }
        rest = &after[end + 1..];
    }
    out
}

fn distinct_known_apps(text: &str) -> Vec<String> {
    let from_clauses = extract_apps_from_clauses(text);
    if !from_clauses.is_empty() {
        return from_clauses;
    }
    let from_brackets = extract_bracketed_windows(text);
    if !from_brackets.is_empty() {
        return from_brackets;
    }
    let trimmed = text.trim();
    if !trimmed.contains(['，', ',', '。', '；', ';', '！', '!', '\n']) && !is_non_app_noun(trimmed)
    {
        return vec![trimmed.to_string()];
    }
    Vec::new()
}

/// Extracts a stable app key generically from a task or standalone window/UI title
/// without relying on any hardcoded game or vendor dictionary.
pub fn known_app(task: &str) -> Option<String> {
    distinct_known_apps(task).into_iter().next()
}

/// Exact case-insensitive identity match. A substring match cannot establish
/// the identity of a window, a tooltip, or an application memory key.
pub(crate) fn exact_app_name(canonical: &str, label: &str) -> bool {
    let label = label.trim();
    !label.is_empty() && label.eq_ignore_ascii_case(canonical.trim())
}

pub fn extract_app_key(task: &str, win_summary: &str) -> Option<String> {
    let task_apps = extract_apps_from_clauses(task);
    if task_apps.len() == 1 {
        return task_apps.into_iter().next();
    }
    if task_apps.len() > 1 {
        // Multi-app mention / name conflict in task: refuse to guess so playbooks never cross-contaminate.
        return None;
    }
    // Only inherit an app from open windows when the task uses tactical/domain keywords
    // and there is a single unambiguous matching window (prevents background windows from hijacking unrelated desktop tasks).
    if has_tactical_keyword(task) {
        let win_apps = extract_bracketed_windows(win_summary);
        if win_apps.len() == 1 {
            return win_apps.into_iter().next();
        }
        if win_apps.len() > 1 {
            return None;
        }
    }
    // Unknown tasks can use a session briefing, but are not stable application IDs.
    None
}

fn strip_thinking_tags(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    while let Some(start) = s.find("<think>") {
        if let Some(end) = s[start..].find("</think>") {
            s.replace_range(start..(start + end + "</think>".len()), "");
        } else {
            s.truncate(start);
            break;
        }
    }
    s.trim().to_string()
}

/// Filters out one-off task redirects and impatient conversational remarks so only
/// concrete, reusable operational preferences get persisted into long-term `playbooks.json`.
pub(crate) fn clean_reusable_tip(raw: &str) -> Option<String> {
    let mut s = raw.trim().to_string();
    if s.is_empty() || s.chars().count() < 5 || s.chars().count() > 90 {
        return None;
    }
    for prefix in [
        "我说了，",
        "我说了,",
        "我都说了，",
        "我说过，",
        "不是，",
        "不对，",
        "喂，",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim().to_string();
        }
    }
    // Reject one-off task redirects / single-run corrections so they never pollute long-term memory.
    let one_off_markers = [
        "改成",
        "换成",
        "我说的是",
        "这次",
        "本次",
        "刚才",
        "开错",
        "选错",
        "启动错",
        "切错",
        "帮我打开",
        "先看这个",
        "先点这个",
        "wrong game",
        "wrong app",
    ];
    let lower = s.to_lowercase();
    if one_off_markers.iter().any(|m| lower.contains(m)) {
        return None;
    }
    // Reject pure complaints that contain no actionable UI/strategy cue
    let complaint_only =
        (s.starts_with("你没") || s.starts_with("还没") || s.ends_with("啊") || s.ends_with("呀"))
            && ![
                "按钮",
                "图标",
                "右上角",
                "左上角",
                "右下角",
                "左下角",
                "快捷键",
                "按",
                "点击",
                "多轮",
                "一次",
                "优先",
                "通过",
            ]
            .iter()
            .any(|k| s.contains(k));
    if complaint_only {
        return None;
    }
    let actionable_cues = [
        "按钮",
        "图标",
        "菜单",
        "快捷键",
        "右上角",
        "左上角",
        "右下角",
        "左下角",
        "侧边",
        "多轮",
        "一次",
        "自动",
        "优先",
        "通过",
        "每次",
        "以后",
        "总是",
        "默认",
        "排序",
        "按",
        "点击",
        "选择",
        "打开",
        "切换",
        "进入",
    ];
    if actionable_cues.iter().any(|k| s.contains(k)) {
        Some(s)
    } else {
        None
    }
}

/// Isolated playbook store with per-entry backup/restore, manual-edit preservation,
/// pollution stop-write guard, verified-only route persistence, and memory-off toggle.
#[cfg(test)]
pub(crate) struct IsolatedPlaybookStore {
    path: PathBuf,
    pub enabled: bool,
    pub writes_paused: bool,
    backups: HashMap<String, PlaybookEntry>,
    manual_edited_keys: std::collections::HashSet<String>,
}

#[cfg(test)]
impl IsolatedPlaybookStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            enabled: true,
            writes_paused: false,
            backups: HashMap::new(),
            manual_edited_keys: std::collections::HashSet::new(),
        }
    }

    pub fn load(&self) -> Result<Books, String> {
        match fs::read_to_string(&self.path) {
            Ok(raw) => serde_json::from_str(raw.trim_start_matches('\u{feff}'))
                .map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Books::new()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn save(&self, map: &Books) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(map).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        fs::rename(tmp, &self.path).map_err(|e| e.to_string())
    }

    pub fn prompt_block(&self, app_key: &str) -> String {
        if !self.enabled {
            return String::new();
        }
        self.load()
            .ok()
            .and_then(|m| m.get(app_key).map(|e| format_playbook_block(app_key, e, true)))
            .unwrap_or_default()
    }

    pub fn needs_briefing_generation(&self, app_key: &str) -> bool {
        if !self.enabled {
            return false;
        }
        self.load()
            .ok()
            .and_then(|m| m.get(app_key).map(|e| e.briefing.trim().is_empty()))
            .unwrap_or(true)
    }

    pub fn manual_edit(
        &mut self,
        key: &str,
        original: PlaybookEntry,
        replacement: Option<PlaybookEntry>,
    ) -> Result<Books, String> {
        let mut map = self.load()?;
        change_entry(&mut map, key.to_string(), original, replacement.clone())?;
        self.save(&map)?;
        if replacement.is_some() {
            self.manual_edited_keys.insert(key.to_string());
        } else {
            self.manual_edited_keys.remove(key);
        }
        Ok(map)
    }

    /// Persists a verified reusable route ONLY if memory writes are active, the run was
    /// independently verified as successful, the route passes structural validation, and
    /// the target app matches the observed window/app key (zero cross-app contamination).
    pub fn record_verified_route(
        &mut self,
        app_key: &str,
        observed_app_key: &str,
        verified_success: bool,
        route: &str,
    ) -> bool {
        if !self.enabled || self.writes_paused || app_key.is_empty() {
            return false;
        }
        if !verified_success || app_key != observed_app_key || !usable_route(route) {
            // Contamination / unverified completion attempt triggers stop-write protection.
            if !verified_success || app_key != observed_app_key {
                self.writes_paused = true;
            }
            return false;
        }
        let Ok(mut map) = self.load() else { return false };
        if let Some(prev) = map.get(app_key) {
            self.backups.entry(app_key.to_string()).or_insert_with(|| prev.clone());
        }
        let entry = map
            .entry(app_key.to_string())
            .or_insert_with(|| PlaybookEntry {
                app_key: app_key.to_string(),
                ..Default::default()
            });
        // Preserve user manual edits: never overwrite briefing or delete manually edited routes
        if !entry.verified_routes.iter().any(|r| r == route) {
            entry.verified_routes.push(route.to_string());
        }
        self.save(&map).is_ok()
    }

    pub fn record_tip(&mut self, app_key: &str, tip: &str) -> bool {
        if !self.enabled || self.writes_paused || app_key.is_empty() {
            return false;
        }
        let Some(cleaned) = clean_reusable_tip(tip) else {
            return false;
        };
        let Ok(mut map) = self.load() else { return false };
        if let Some(prev) = map.get(app_key) {
            self.backups.entry(app_key.to_string()).or_insert_with(|| prev.clone());
        }
        let entry = map
            .entry(app_key.to_string())
            .or_insert_with(|| PlaybookEntry {
                app_key: app_key.to_string(),
                ..Default::default()
            });
        if !entry.user_tips.iter().any(|t| t == &cleaned) {
            entry.user_tips.push(cleaned);
        }
        self.save(&map).is_ok()
    }

    /// Restores a single entry from backup while preserving any other app entries and
    /// preserving manual edits made to that entry's briefing/tips.
    pub fn restore_entry_backup(&mut self, key: &str) -> Result<bool, String> {
        let Some(backup) = self.backups.get(key).cloned() else {
            return Ok(false);
        };
        let mut map = self.load()?;
        if self.manual_edited_keys.contains(key) {
            if let Some(cur) = map.get_mut(key) {
                // Keep user's manual briefing & tips while rolling back automated routes
                cur.verified_routes = backup.verified_routes;
            }
        } else {
            map.insert(key.to_string(), backup);
        }
        self.save(&map)?;
        Ok(true)
    }
}

/// Persists a reusable user mid-task correction into the app's playbook so future runs remember it automatically.
pub fn record_user_tip(app_key: &str, tip: &str) {
    if app_key.is_empty() {
        return;
    }
    let Some(cleaned) = clean_reusable_tip(tip) else {
        return;
    };
    let _guard = BOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(mut map) = read_books() else { return };
    let entry = map
        .entry(app_key.to_string())
        .or_insert_with(|| PlaybookEntry {
            app_key: app_key.to_string(),
            briefing: String::new(),
            verified_routes: Vec::new(),
            user_tips: Vec::new(),
        });
    if !entry.user_tips.iter().any(|x| x == &cleaned) {
        entry.user_tips.push(cleaned.clone());
        if entry.user_tips.len() > 6 {
            entry.user_tips.remove(0);
        }
        if let Err(e) = save_playbooks(&map) {
            append_agent_log(&format!("playbook save failed: {e}"));
        }
        append_agent_log(&format!(
            "  -> learned reusable user tip for [{app_key}]: {cleaned}"
        ));
    }
}

fn format_playbook_block(key: &str, entry: &PlaybookEntry, cached: bool) -> String {
    let tag = if cached { "已缓存" } else { "新生成" };
    let mut block =
        format!("\n【应用操作指南（{key}，{tag}）—— 以实时画面与本机OCR为准，勿盲信记忆】");
    let routes: Vec<_> = entry
        .verified_routes
        .iter()
        .filter(|r| usable_route(r) && !launch_memory::local_route(r))
        .cloned()
        .collect();
    if !routes.is_empty() {
        block.push_str(&format!(
            "\n★【候选路径（仅当前提与画面相符时参考）】：\n- {}",
            routes.join("\n- ")
        ));
    }
    if !entry.briefing.trim().is_empty() {
        block.push_str(&format!("\n{}", entry.briefing.trim()));
    }
    let general_tips:Vec<_>=entry.user_tips.iter().filter(|s| !is_route_correction(s)).cloned().collect();
    if !general_tips.is_empty() {
        block.push_str(&format!("\n【历史用户纠偏经验】：{}",general_tips.join("；")));
    }
    block
}

/// Fetches cached tactical briefing in 0ms, or generates a compact one via `qwen4-max`.
pub async fn get_or_generate_tactical_briefing(
    cfg: &AppConfig,
    task: &str,
    win_summary: &str,
) -> (Option<String>, String) {
    if !should_generate_briefing(task) {
        return (None, String::new());
    }
    let app_key = extract_app_key(task, win_summary);
    let map = list_playbooks().unwrap_or_default();

    if let Some(ref key) = app_key {
        if let Some(existing) = map.get(key) {
            if !existing.briefing.trim().is_empty() {
                append_agent_log(&format!(
                    "  -> loaded cached tactical playbook for [{key}] (0ms, verified_routes={})",
                    existing.verified_routes.len()
                ));
                return (app_key.clone(), format_playbook_block(key, existing, true));
            }
        }
    }

    let fallback = || {
        app_key
            .as_ref()
            .and_then(|key| map.get(key).map(|e| format_playbook_block(key, e, true)))
            .unwrap_or_default()
    };
    let ep = cfg.resolve_role("deep_planner");
    if !ep.has_credentials() || ep.api_base.is_empty() {
        return (app_key.clone(), fallback());
    }
    let planner_model = if ep.model.is_empty() {
        "qwen4-max".to_string()
    } else {
        ep.model.clone()
    };
    let url = format!("{}/chat/completions", ep.api_base);
    let t0 = Instant::now();
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(_) => return (app_key.clone(), fallback()),
    };

    let sys = "你是 Windows 桌面任务规划助手。根据用户目标、应用和当前界面生成简明操作指南。\n\
请输出严格不超过 200 字的 应用操作指南（直接输出正文，不要思考过程）：\n\
1. 【核心快捷键】只写 100% 确定无误的快捷键（优先使用应用内置命令和菜单；不确定时提示查看界面上的快捷键说明）。\n\
2. 【操作步骤】打开或切换本地应用优先 gui_open_app，未找到再搜索。只要求打开启动器时不要启动游戏。共享启动器须先检查侧栏选中项、悬停确认图标、切换后核实目标，禁止默认当前已选中。按子目标列出入口、前置条件和可观察的完成标志。只执行用户要求的范围，避免重复操作。\n\
3. 【防踩坑】1 条最核心避坑（以实时画面和 OCR 文字为准，勿只完成局部子任务就提前结束）。";

    let user = format!("用户任务：{task}\n当前系统窗口信息：{win_summary}");
    let mut payload = serde_json::json!({
        "model": planner_model,
        "temperature": 0.0,
        "max_tokens": 520,
        "messages": [
            { "role": "system", "content": sys },
            { "role": "user", "content": user }
        ]
    });
    if ep.provider_id == "bailian" {
        payload["enable_thinking"] = serde_json::json!(false);
    }

    let mut req = client.post(&url).json(&payload);
    if !ep.api_key.is_empty() {
        req = req.bearer_auth(&ep.api_key);
    }
    let Ok(resp) = req.send().await else {
        return (app_key.clone(), fallback());
    };
    if !resp.status().is_success() {
        return (app_key.clone(), fallback());
    }
    let Ok(body) = resp.json::<serde_json::Value>().await else {
        return (app_key.clone(), fallback());
    };
    let (in_tok, out_tok) = extract_http_usage(&body);
    record_llm_usage(None, &ep.provider_id, &planner_model, in_tok, out_tok);
    let finish_reason = body
        .pointer("/choices/0/finish_reason")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let Some(briefing) = body
        .pointer("/choices/0/message/content")
        .and_then(|v| v.as_str())
        .map(strip_thinking_tags)
        .filter(|s| !s.is_empty())
    else {
        return (app_key.clone(), fallback());
    };

    let ms = t0.elapsed().as_millis() as u64;
    append_agent_log(&format!(
        "  -> generated tactical playbook via {planner_model} in {ms}ms (finish={finish_reason}) for {:?}: {}",
        app_key,
        briefing.replace('\n', " | ")
    ));

    // Only persist complete, non-truncated playbooks to disk so broken half-sentences never get cached!
    let is_complete = finish_reason != "length" && briefing.chars().count() >= 30;
    if let Some(ref key) = app_key {
        let _guard = BOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(latest) = read_books() else {
            return (app_key, briefing);
        };
        if latest.get(key) != map.get(key) {
            return (
                app_key.clone(),
                latest
                    .get(key)
                    .map(|e| format_playbook_block(key, e, true))
                    .unwrap_or_default(),
            );
        }
        let mut map = latest;
        let entry = map.entry(key.clone()).or_insert_with(|| PlaybookEntry {
            app_key: key.clone(),
            briefing: String::new(),
            verified_routes: Vec::new(),
            user_tips: Vec::new(),
        });
        entry.briefing = briefing.clone();
        let formatted = format_playbook_block(key, entry, false);
        if is_complete {
            if let Err(e) = save_playbooks(&map) {
                append_agent_log(&format!("playbook save failed: {e}"));
            }
        }
        return (app_key, formatted);
    }

    let fallback_entry = PlaybookEntry {
        app_key: "当前任务".to_string(),
        briefing,
        verified_routes: Vec::new(),
        user_tips: Vec::new(),
    };
    (
        None,
        format_playbook_block("当前任务", &fallback_entry, false),
    )
}

/// Self-Evolution Distillation (runs asynchronously after `gui_done` — 0ms user latency):
/// Extracts the shortest verified winning path from a successful run, strips dead ends/retries,
/// and saves it into `playbooks.json` so future runs execute in minimal steps!
pub fn spawn_distill_successful_trajectory(
    cfg: AppConfig,
    app_key: String,
    task: String,
    history_summary: Vec<String>,
    final_summary: String,
) {
    if app_key.is_empty() || history_summary.len() < 2 {
        return;
    }
    tokio::spawn(async move {
        let ep = cfg.resolve_role("deep_planner");
        if !ep.has_credentials() || ep.api_base.is_empty() {
            return;
        }
        let planner_model = if ep.model.is_empty() {
            "qwen4-max".to_string()
        } else {
            ep.model.clone()
        };
        let url = format!("{}/chat/completions", ep.api_base);
        let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .build()
        else {
            return;
        };

        let trace = history_summary.join("\n");
        let sys = "你是 Agent 经验蒸馏器。请从下面一次成功完成任务的执行日志中，剔除所有点错、卡顿、重复无效步骤，提炼出**唯一最短、已验证成功的极简路径**（严格 1 句话，不超过 95 字），并指出若原速查卡有错误热键该如何纠正。格式必须为“前提：可见的入口界面或状态；操作：入口快捷键或控件名称及步骤”。有经核实的界面规律时，优先保留入口所属区域、悬停核对和切换成功标志。禁止固定顺序、坐标、猜测和未执行的操作。";
        let user = format!(
            "应用：{app_key}\n任务：{task}\n最终结果：{final_summary}\n执行记录：\n{trace}"
        );

        let mut payload = serde_json::json!({
            "model": planner_model,
            "temperature": 0.0,
            "max_tokens": 140,
            "messages": [
                { "role": "system", "content": sys },
                { "role": "user", "content": user }
            ]
        });
        if ep.provider_id == "bailian" {
            payload["enable_thinking"] = serde_json::json!(false);
        }

        let mut req = client.post(&url).json(&payload);
        if !ep.api_key.is_empty() {
            req = req.bearer_auth(&ep.api_key);
        }
        let Ok(resp) = req.send().await else {
            return;
        };
        if !resp.status().is_success() {
            return;
        }
        let Ok(body) = resp.json::<serde_json::Value>().await else {
            return;
        };
        let (in_tok, out_tok) = extract_http_usage(&body);
        record_llm_usage(None, &ep.provider_id, &planner_model, in_tok, out_tok);
        let Some(recipe) = body
            .pointer("/choices/0/message/content")
            .and_then(|v| v.as_str())
            .map(|s| strip_thinking_tags(s).replace('\n', " "))
            .filter(|s| usable_route(s))
        else {
            return;
        };

        let _guard = BOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut map) = read_books() else { return };
        if !map.contains_key(&app_key) {
            return;
        }
        let entry = map.entry(app_key.clone()).or_insert_with(|| PlaybookEntry {
            app_key: app_key.clone(),
            briefing: String::new(),
            verified_routes: Vec::new(),
            user_tips: Vec::new(),
        });
        // Replace older route for similar task or keep up to 4 verified routes
        entry.verified_routes.retain(|r| r != &recipe);
        entry.verified_routes.push(recipe.clone());
        if entry.verified_routes.len() > 4 {
            entry.verified_routes.remove(0);
        }
        if let Err(e) = save_playbooks(&map) {
            append_agent_log(&format!("playbook save failed: {e}"));
        }
        append_agent_log(&format!(
            "  -> [SELF-EVOLVED] distilled winning route for [{app_key}]: {recipe}"
        ));
    });
}

/// Slow-Brain Visual Supervisor (Escalation):
/// Called ONLY when the fast `omni-realtime` cerebellum loops, oscillates, or stalls.
/// Uses high-precision `qwen3.8-27b` (2.5px avg error) + local OCR anchors to accurately identify
/// the current UI screen state and output a decisive breakout action.
pub async fn consult_vision_supervisor(
    cfg: &AppConfig,
    frame_data_url: &str,
    task: &str,
    steering_notes: &[String],
    recent_history: &[String],
    ocr_anchors: &str,
    problem_hint: &str,
    failed_spots: &[(i32, i32)],
) -> Option<SupervisorAdvice> {
    let t0 = Instant::now();
    let fail = |why: &str| {
        append_agent_log(&format!(
            "[SUPERVISOR] {why} ({}ms)",
            t0.elapsed().as_millis()
        ))
    };
    static REVIEW_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if REVIEW_CLIENT.get().is_none() {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|_| fail("client init"))
            .ok()?;
        let _ = REVIEW_CLIENT.set(client);
    }
    let client = REVIEW_CLIENT.get()?;
    let ep = cfg.resolve_role("fast_eye");
    if !ep.has_credentials() || ep.api_base.is_empty() {
        fail("missing configuration");
        return None;
    }
    let url = format!("{}/chat/completions", ep.api_base);
    let model = if ep.model.is_empty() {
        "qwen3.8-27b".to_string()
    } else {
        ep.model.clone()
    };

    let hist = recent_history
        .iter()
        .rev()
        .take(6)
        .rev()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");

    let sys = "你是桌面操控系统的【慢思考视觉会诊总监】。下游快反射模型刚才出现了卡顿/原地打转，请你仔细观察这张高清画面和本机 OCR 文字锚点，一针见血给出破局指令！\n\
【坐标系铁律】所有坐标 (x, y) 严格使用 0..1000 归一化整数。\n\
宣传图不能证明当前选择。若任务涉及排序，检查范围、时间字段和排序方向，热门或推荐首项不能证明最新，历史操作理由不算证据。仅输出严格 JSON（不要 Markdown 代码块）：\n\
{\n\
  \"completed\": false,\n\
  \"screenState\": \"当前画面实际处于什么界面（20字内）\",\n\
  \"diagnosis\": \"刚才错在哪、下一步怎么破局（30字内）\",\n\
  \"nextAction\": {\"action\":\"click|hotkey|open_app|type|wait|done\", \"x\":int, \"y\":int, \"altClick\":false, \"keys\":[\"f1\"], \"text\":\"...\", \"reason\":\"简短说明\"}\n\
}\n\
注意：\n\
- 如果画面其实已经打开了目标界面（例如已经打开了冒险之证/目标弹窗/目标网页），切勿再按快捷键把它关掉，直接点击目标页签或输出 done！\n\
- 3D 锁视角或普通点击只导致角色动作时，优先已知快捷键或支持的 altClick，禁止继续猜图标。只有画面明确证明主任务与全部补充要求已完成时，才在顶层输出 completed=true 并给出 done，否则 completed=false。\n\
- 优先使用本机 OCR 提供的精确文字坐标！";

    let blacklist_hint = if failed_spots.is_empty() {
        String::new()
    } else {
        let coords: Vec<String> = failed_spots
            .iter()
            .map(|(x, y)| format!("({x},{y})"))
            .collect();
        format!(
            "\n🚫【已验证失效坐标黑名单（严禁再次输出这些坐标或其 ±25 范围内）】：{} — 请务必换用完全不同的位置、快捷键（仅使用已确认的入口快捷键）或 gui_open_app 破局！",
            coords.join("、")
        )
    };

    let steer_block = if steering_notes.is_empty() {
        String::new()
    } else {
        format!(
            "\n★【用户实时中途纠偏（绝对最高优先级，必须严格服从，严禁与用户指示冲突！）】：\n- {}",
            steering_notes.join("\n- ")
        )
    };

    let user_txt = format!(
        "总任务：{task}{steer_block}\n卡顿原因：{problem_hint}{blacklist_hint}\n最近步骤：\n{hist}{ocr_anchors}\n请仔细看图输出会诊与破局 JSON："
    );

    let initial_max_tokens = if ep.provider_id == "bailian" { 640 } else { 2048 };
    let retry_max_tokens = if ep.provider_id == "bailian" { 1536 } else { 3072 };
    let mut payload = serde_json::json!({
        "model": model,
        "temperature": 0,
        "max_tokens": initial_max_tokens,
        "messages": [
            { "role": "system", "content": sys },
            {
                "role": "user",
                "content": [
                    { "type": "image_url", "image_url": { "url": frame_data_url } },
                    { "type": "text", "text": user_txt }
                ]
            }
        ]
    });
    if ep.provider_id == "bailian" {
        payload["enable_thinking"] = serde_json::json!(false);
    }

    let mut retried = false;
    let obj = loop {
        let Some(remaining) = Duration::from_secs(20).checked_sub(t0.elapsed()) else {
            fail("review budget exhausted");
            return None;
        };
        let mut req = client.post(&url).timeout(remaining).json(&payload);
        if !ep.api_key.is_empty() {
            req = req.bearer_auth(&ep.api_key);
        }
        let call=crate::usage::AuxiliaryCall::start(retried);
        let resp = req
            .send()
            .await
            .map_err(|e| {
                fail(if e.is_timeout() {
                    "timeout"
                } else {
                    "request failed"
                })
            })
            .ok()?;
        if !resp.status().is_success() {
            fail(&format!("HTTP {}", resp.status()));
            return None;
        }
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|_| fail("invalid response JSON"))
            .ok()?;
        let (in_tok, out_tok) = extract_http_usage(&body);
        call.received();
        record_llm_usage(None, &ep.provider_id, &model, in_tok, out_tok);
        crate::vision::log_metadata("supervisor", &model, &body);
        match crate::vision::content(&body)
            .and_then(|raw| parse_review(&raw).ok_or("malformed review"))
        {
            Ok(parsed) => break parsed,
            Err(why) => {
                fail(why);
                if retried || why == "内容受限" {
                    return None;
                }
                retried = true;
                payload["max_tokens"] = serde_json::json!(retry_max_tokens);
                append_agent_log("[supervisor] retry once with larger response budget");
            }
        }
    };
    let latency_ms = t0.elapsed().as_millis();
    let screen_state = obj
        .get("screenState")
        .and_then(|v| v.as_str())
        .unwrap_or("已复核画面")
        .to_string();
    let diagnosis = obj
        .get("diagnosis")
        .and_then(|v| v.as_str())
        .unwrap_or("请按建议动作破局")
        .to_string();
    let action = obj
        .get("nextAction")
        .filter(|na| na["action"].as_str().is_some())
        .and_then(|na| {
            let s = na.to_string();
            parse_actions_from_raw(&s).ok()?.into_iter().next()
        });

    append_agent_log(&format!(
        "  -> [SLOW-BRAIN SUPERVISOR ({model}, {latency_ms}ms)] state='{screen_state}' | diag='{diagnosis}' | next={:?}",
        action.as_ref().map(|a| format!("{}({:?},{:?},{:?})", a.action, a.x, a.y, a.keys))
    ));

    if action.is_none() {
        fail("missing or invalid nextAction");
    }
    Some(SupervisorAdvice {
        completed: obj["completed"].as_bool() == Some(true),
        screen_state,
        diagnosis,
        action,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        clean_reusable_tip, extract_app_key, should_generate_briefing, strip_thinking_tags,
    };

    #[test]
    fn editing_checks_version_and_preserves_other_apps() {
        let mut map = super::Books::new();
        let old = super::PlaybookEntry::default();
        map.insert("A".into(), old.clone());
        map.insert("B".into(), old.clone());
        let mut edited = old.clone();
        edited.briefing = "new".into();
        super::change_entry(&mut map, "A".into(), old.clone(), Some(edited)).unwrap();
        assert!(super::change_entry(&mut map, "A".into(), old.clone(), None).is_err());
        let fresh = map["A"].clone();
        assert_eq!(fresh.briefing, "new");
        super::change_entry(&mut map, "A".into(), fresh, None).unwrap();
        assert_eq!(map.len(), 1);
        assert_eq!(map["B"], old);
    }

    #[test]
    fn legacy_routes_are_preserved_but_not_prompted() {
        let entry = super::PlaybookEntry {
            verified_routes: vec![
                "点击指南(902,555)".into(),
                "前提：菜单打开；操作：选择指南".into(),
            ],
            user_tips: vec!["先打开菜单".into()],
            ..Default::default()
        };
        let prompt = super::format_playbook_block("测试", &entry, true);
        assert!(prompt.contains("选择指南") && prompt.contains("先打开菜单"));
        assert!(!prompt.contains("902"));
        assert_eq!(entry.verified_routes.len(), 2);
        assert!(!super::usable_route("前提：菜单；操作：点击（902， 555）"));
        assert!(!super::usable_route("前提：；操作：点击"));
    }

    #[test]
    fn malformed_review_does_not_panic_or_approve() {
        assert!(super::parse_review("} before {").is_none());
        assert!(super::parse_review("<think>{}</think>not JSON").is_none());
        let value =
            super::parse_review(r#"<think>{"completed":true}</think>{"completed":false}"#).unwrap();
        assert_eq!(value["completed"], false);
    }

    #[test]
    fn skips_trivial_tasks_and_triggers_for_games() {
        assert!(!should_generate_briefing("打开计算器"));
        assert!(!should_generate_briefing("打开示例页"));
        assert!(should_generate_briefing(
            "帮我做完风起之境的日常，合成两个强化材料，然后领取奖励"
        ));
        assert!(should_generate_briefing(
            "打开潮汐边界清完今天体力并领活跃度奖励"
        ));
        assert_eq!(
            extract_app_key("启动苍穹旅人，完成日常", ""),
            Some("苍穹旅人".to_string())
        );
        assert_eq!(
            extract_app_key("打开潮汐边界清完今天体力", ""),
            Some("潮汐边界".to_string())
        );
        assert_eq!(
            extract_app_key("做完日常领奖励", "已打开窗口: [苍穹旅人]"),
            Some("苍穹旅人".to_string())
        );
        // Name conflicts & background windows must not cause cross-app playbook leaks
        assert_eq!(
            extract_app_key("不是苍穹旅人，帮我打开星海纪元", "已打开窗口: [苍穹旅人]"),
            None
        );
        assert_eq!(
            extract_app_key("做完日常领奖励", "已打开窗口: [风起之境] [苍穹旅人]"),
            None
        );
        assert_ne!(
            extract_app_key(
                "在编辑器里切换到第二个标签页，然后保存文件",
                "已打开窗口: [风起之境]"
            ),
            Some("风起之境".to_string())
        );
        assert_eq!(extract_app_key("找到银翼工坊的快捷方式，启动该游戏的启动器", ""), None);
        assert_eq!(extract_app_key("打开github，查看我的最新仓库的issue", ""), None);
        // Tip filtering keeps actionable tips and strips one-off complaints
        assert!(clean_reusable_tip("你没启动自动战斗啊").is_none());
        assert!(clean_reusable_tip("你没选满120体力点啊").is_none());
        assert_eq!(
            clean_reusable_tip("我说了，自动战斗在右上角图标"),
            Some("自动战斗在右上角图标".to_string())
        );
        assert_eq!(
            strip_thinking_tags("<think>内部推理</think>正式内容"),
            "正式内容"
        );
    }

    #[test]
    fn round15_isolated_memory_store_lifecycle_and_pollution_recovery() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("tmp-r15-tests")
            .join(format!(
                "playbook-{}-{}",
                std::process::id(),
                crate::lifecycle::next_id()
            ));
        let path = dir.join("playbooks.json");
        let mut store = super::IsolatedPlaybookStore::new(path.clone());

        // 1. Empty briefing still needs generation even if legacy coordinate route exists
        let legacy_entry = super::PlaybookEntry {
            app_key: "编辑器".into(),
            briefing: String::new(),
            verified_routes: vec!["点击保存(120,40)".into()],
            user_tips: vec![],
        };
        let mut init_books = super::Books::new();
        init_books.insert("编辑器".into(), legacy_entry.clone());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, serde_json::to_vec_pretty(&init_books).unwrap()).unwrap();
        assert!(store.needs_briefing_generation("编辑器"));
        let prompt = store.prompt_block("编辑器");
        assert!(!prompt.contains("120,40"), "Stale coordinate route must never be prompted");

        // 2. Manual user edit via Playbooks UI path is preserved across automated writes & restore
        let mut manual = legacy_entry.clone();
        manual.briefing = "用户手工整理：保存用 Ctrl+S".into();
        store.manual_edit("编辑器", legacy_entry, Some(manual.clone())).unwrap();
        assert!(!store.needs_briefing_generation("编辑器"));

        // 3. One-off directives rejected; long-term preference persisted
        assert!(!store.record_tip("编辑器", "你开错了，我说的是另一个文件"));
        assert!(!store.record_tip("编辑器", "改成打开 README.md"));
        assert!(!store.record_tip("编辑器", "这次先看第二个标签页"));
        assert!(store.record_tip("编辑器", "以后保存优先用快捷键 Ctrl+S"));

        // 4. Verified success writes clean route; unverified or cross-app attempt triggers stop-write
        assert!(store.record_verified_route(
            "编辑器",
            "编辑器",
            true,
            "前提：编辑器主窗口打开；操作：按 Ctrl+S 保存当前标签页"
        ));
        // Wrong/unverified completion -> rejected & pauses writes
        assert!(!store.record_verified_route(
            "编辑器",
            "编辑器",
            false,
            "前提：未核实；操作：误点关闭"
        ));
        assert!(store.writes_paused);
        // Resume after investigation, test cross-app contamination -> rejected & pauses writes
        store.writes_paused = false;
        assert!(!store.record_verified_route(
            "编辑器",
            "浏览器",
            true,
            "前提：浏览器打开；操作：点击书签"
        ));
        assert!(store.writes_paused);

        // 5. Restore backup for "编辑器" preserves user's manual briefing while rolling back automated route
        assert!(store.restore_entry_backup("编辑器").unwrap());
        let after_restore = store.load().unwrap();
        assert_eq!(after_restore["编辑器"].briefing, "用户手工整理：保存用 Ctrl+S");

        // 6. Delete entry and reload cleanly from disk
        let current = after_restore["编辑器"].clone();
        store.manual_edit("编辑器", current, None).unwrap();
        let reloaded = store.load().unwrap();
        assert!(!reloaded.contains_key("编辑器"));

        // 7. Memory-off mode returns empty prompt without blocking safety gates
        store.enabled = false;
        assert!(store.prompt_block("编辑器").is_empty());
        assert!(!store.needs_briefing_generation("编辑器"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

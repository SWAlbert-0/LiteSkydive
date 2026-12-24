//! Local-only launch receipts. The action model chooses the entry and whether to
//! retain it at completion. No stored correction or trajectory is sent for summarization.
use super::*;

const VIA: &str = "核实名称与选中框后启动，核对目标窗口";
const DIRECT: &str = "核对目标窗口";

pub(crate) fn correction(note: &str) -> Option<&str> {
    let note = note.trim().trim_end_matches(['。', '！']);
    let name = ["要通过", "通过", "优先用", "使用"]
        .iter()
        .find_map(|p| note.strip_prefix(p))?
        .trim();
    let name = name
        .strip_suffix("打开")
        .or_else(|| name.strip_suffix("启动"))
        .unwrap_or(name)
        .trim();
    (name.chars().count() >= 2
        && name.chars().count() <= 48
        && !name.contains([
            '，', '。', ',', '/', '\\', ':', '；', ';', '「', '」', '\n', '\r',
        ])
        && ![
            "不要",
            "别动",
            "暂停",
            "换成",
            "这次",
            "本次",
            "然后",
            "并且",
            "文件夹",
        ]
        .iter()
        .any(|s| name.contains(s)))
    .then_some(name)
}

pub(crate) fn is_route_correction(note: &str) -> bool {
    correction(note).is_some()
}

fn recipe(goal: &str, entry: &str, via: bool, nav: bool) -> Option<String> {
    if goal.contains(['「', '」'])
        || entry.contains(['「', '」'])
        || (via && !nav)
        || (!via && !goal.eq_ignore_ascii_case(entry))
    {
        return None;
    }
    let kind = if via { VIA } else { DIRECT };
    let line = format!("前提：打开「{goal}」且入口可用；操作：打开「{entry}」，{kind}");
    usable_route(&line).then_some(line)
}

// Only read our narrow, typed receipt format and concrete user preferences.
// Free-form prose from old briefings is never replayed as a tool call.
fn recall(entry: &PlaybookEntry) -> Option<String> {
    if let Some(name) = entry.user_tips.iter().rev().find_map(|s| correction(s)) {
        return Some(name.to_owned());
    }
    let prefix = format!("前提：打开「{}」且入口可用；操作：打开「", entry.app_key);
    entry.verified_routes.iter().rev().find_map(|line| {
        let (name, kind) = line.strip_prefix(&prefix)?.split_once("」，")?;
        let via = match kind {
            VIA => true,
            DIRECT => false,
            _ => return None,
        };
        (recipe(&entry.app_key, name, via, true).as_deref() == Some(line.as_str()))
            .then(|| name.into())
    })
}

#[derive(Default)]
pub(crate) struct LocalLaunchMemory {
    original: Option<PlaybookEntry>,
    pub preferred: Option<String>,
    writable: bool,
}
impl LocalLaunchMemory {
    pub fn load(key: &str) -> Self {
        let Ok(books) = list_playbooks() else {
            return Self::default();
        };
        Self::from_entry(books.get(key).cloned())
    }
    fn from_entry(original: Option<PlaybookEntry>) -> Self {
        let preferred = original.as_ref().and_then(recall);
        Self {
            original,
            preferred,
            writable: true,
        }
    }
    fn merge(&self, books: &mut Books, goal: &str, line: String) -> bool {
        if !self.writable || books.get(goal) != self.original.as_ref() {
            return false;
        }
        let entry = books.entry(goal.into()).or_insert_with(|| PlaybookEntry {
            app_key: goal.into(),
            ..Default::default()
        });
        if entry.verified_routes.last() == Some(&line) {
            return false;
        }
        entry.verified_routes.retain(|v| v != &line);
        entry.verified_routes.push(line);
        true
    }
    pub fn save(&self, goal: &str, entry: &str, via: bool, nav: bool) {
        let Some(line) = recipe(goal, entry, via, nav) else {
            return;
        };
        let _guard = BOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(mut books) = read_books() else {
            return;
        };
        if self.merge(&mut books, goal, line) {
            match save_playbooks(&books) {
                Ok(()) => append_agent_log("[memory] verified launch saved locally"),
                Err(_) => append_agent_log("[memory] failed to save launch receipt"),
            }
        }
    }
}

pub(super) fn local_route(line: &str) -> bool {
    line.starts_with("前提：打开「") && line.contains("」且入口可用；操作：打开「")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn learns_a_novel_launcher_and_recalls_only_after_success() {
        let mut books = Books::default();
        let m = LocalLaunchMemory::from_entry(None);
        assert!(recipe("纸船", "帆板中心", true, false).is_none());
        assert!(recipe("纸船", "帆板中心", false, true).is_none());
        let line = recipe("纸船", "帆板中心", true, true).unwrap();
        assert!(m.merge(&mut books, "纸船", line.clone()));
        let saved = serde_json::to_string(&books).unwrap();
        let mut restored: Books = serde_json::from_str(&saved).unwrap();
        let m = LocalLaunchMemory::from_entry(restored.get("纸船").cloned());
        assert_eq!(m.preferred.as_deref(), Some("帆板中心"));
        let prompt = format_playbook_block("纸船", restored.get("纸船").unwrap(), true);
        assert!(!prompt.contains("帆板中心"));
        assert!(!restored.contains_key("纸船FES"));
        assert!(!m.merge(&mut restored, "纸船", line.clone()));
        restored.remove("纸船");
        assert!(!m.merge(&mut restored, "纸船", line));
    }
    #[test]
    fn newer_verified_direct_entry_supersedes_an_old_intermediate() {
        let mut entry = PlaybookEntry {
            app_key: "Orbit".into(),
            ..Default::default()
        };
        entry
            .verified_routes
            .push(recipe("Orbit", "Hub", true, true).unwrap());
        entry
            .verified_routes
            .push(recipe("Orbit", "Orbit", false, false).unwrap());
        assert_eq!(recall(&entry).as_deref(), Some("Orbit"));
        entry.user_tips.push("优先用我的工作台".into());
        assert_eq!(recall(&entry).as_deref(), Some("我的工作台"));
    }
    #[test]
    fn user_preference_can_override_old_search_advice_without_a_hardcoded_route() {
        let mut entry = PlaybookEntry {
            app_key: "星海纪元".into(),
            user_tips: vec!["要通过通用游戏启动器".into()],
            briefing: "在开始菜单反复搜索".into(),
            ..Default::default()
        };
        assert_eq!(recall(&entry).as_deref(), Some("通用游戏启动器"));
        entry.user_tips.clear();
        assert!(recall(&entry).is_none());
        assert!(!is_route_correction("这次换成另一个启动器"));
        assert!(!is_route_correction("不要动鼠标"));
    }
}

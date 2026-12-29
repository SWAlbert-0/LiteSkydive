use serde::{Deserialize, Serialize};

use crate::config::AppConfig;
use crate::model::planner::{VerifyResult, VerifyVerdict};
use crate::model::Action;
use crate::platform::privilege::ForegroundWindowInfo;
use crate::platform::uia::ElementInfo;

// ============================================================================
// 1. Dual-Signal High-Risk Action Guard
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HighRiskCategory {
    SendMessage,
    DeleteFile,
    Payment,
    TerminalCmd,
}

#[derive(Debug, Clone)]
pub struct HighRiskHit {
    pub category: HighRiskCategory,
    pub title: String,
    pub detail: String,
    pub target_label: String,
}

/// Evaluates whether an action hits any enabled high-risk safety rule using dual signals:
/// - Foreground window context (`exe_name`, `title`)
/// - Single-point UIA element metadata (`name`, `automation_id`, `control_type_name`)
/// - Action parameters (`Click` / `TypeText` / `PressKey` + optional buffered terminal input)
pub fn evaluate_high_risk(
    action: &Action,
    cfg: &AppConfig,
    fg: Option<&ForegroundWindowInfo>,
    uia_info: Option<&ElementInfo>,
    pending_terminal_input: Option<&str>,
) -> Option<HighRiskHit> {
    // 1. Payment (highest priority)
    if cfg.confirm_payment {
        if let Some(hit) = check_payment(action, fg, uia_info) {
            return Some(hit);
        }
    }

    // 2. Permanent file deletion
    if cfg.confirm_delete_file {
        if let Some(hit) = check_delete_file(action, fg, uia_info) {
            return Some(hit);
        }
    }

    // 3. Dangerous terminal command
    if cfg.confirm_terminal_cmd {
        if let Some(hit) = check_terminal_cmd(action, fg, pending_terminal_input) {
            return Some(hit);
        }
    }

    // 4. Send / publish message
    if cfg.confirm_send_message {
        if let Some(hit) = check_send_message(action, fg, uia_info) {
            return Some(hit);
        }
    }

    None
}

fn contains_ascii_word(haystack_lower: &str, word_lower: &str) -> bool {
    let bytes = haystack_lower.as_bytes();
    let wlen = word_lower.len();
    if wlen == 0 || bytes.len() < wlen {
        return false;
    }
    let mut start = 0usize;
    while let Some(rel) = haystack_lower[start..].find(word_lower) {
        let idx = start + rel;
        let before_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let after_idx = idx + wlen;
        let after_ok = after_idx == bytes.len() || !bytes[after_idx].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn has_strong_payment_signal(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    const CN_SIGNALS: &[&str] = &[
        "立即支付",
        "确认付款",
        "支付订单",
        "确认转账",
        "去付款",
        "确认支付",
        "立即付款",
        "提交订单",
    ];
    for kw in CN_SIGNALS {
        if text.contains(kw) {
            return Some(kw);
        }
    }
    const EN_SIGNALS: &[&str] = &[
        "pay now",
        "confirm payment",
        "checkout",
        "place order",
        "complete payment",
    ];
    for kw in EN_SIGNALS {
        if contains_ascii_word(&lower, kw) {
            return Some(kw);
        }
    }
    None
}

fn check_payment(
    action: &Action,
    fg: Option<&ForegroundWindowInfo>,
    uia_info: Option<&ElementInfo>,
) -> Option<HighRiskHit> {
    let uia_text = uia_info
        .map(|u| format!("{} {}", u.name, u.automation_id))
        .unwrap_or_default();
    let fg_title = fg.map(|f| f.title.as_str()).unwrap_or("");
    let fg_exe = fg.map(|f| f.exe_name.as_str()).unwrap_or("");

    match action {
        Action::Click { .. } => {
            let matched = has_strong_payment_signal(&uia_text)
                .or_else(|| has_strong_payment_signal(fg_title))?;
            let elem_desc = uia_info
                .filter(|u| !u.name.is_empty())
                .map(|u| format!("控件「{}」", u.name))
                .unwrap_or_else(|| format!("窗口「{fg_title}」"));
            Some(HighRiskHit {
                category: HighRiskCategory::Payment,
                title: "高危支付操作确认".to_string(),
                detail: format!(
                    "检测到支付/转账信号「{matched}」（{elem_desc}，进程 {fg_exe}），准备执行点击，是否放行？"
                ),
                target_label: format!("高危确认：{matched}"),
            })
        }
        Action::PressKey { keys, .. } => {
            if is_submit_key_combo(keys) {
                if let Some(matched) = has_strong_payment_signal(fg_title) {
                    return Some(HighRiskHit {
                        category: HighRiskCategory::Payment,
                        title: "高危支付提交确认".to_string(),
                        detail: format!(
                            "当前位于支付页面「{fg_title}」（信号：{matched}），准备按键 {} 提交，是否放行？",
                            keys.join("+")
                        ),
                        target_label: format!("支付提交：{matched}"),
                    });
                }
            }
            None
        }
        Action::TypeText { submit: true, text } => {
            if let Some(matched) = has_strong_payment_signal(fg_title) {
                let preview: String = text.chars().take(24).collect();
                return Some(HighRiskHit {
                    category: HighRiskCategory::Payment,
                    title: "高危支付提交确认".to_string(),
                    detail: format!(
                        "当前位于支付页面「{fg_title}」（信号：{matched}），准备输入「{preview}」并回车提交，是否放行？"
                    ),
                    target_label: format!("支付提交：{matched}"),
                });
            }
            None
        }
        _ => None,
    }
}

fn is_file_explorer(fg: Option<&ForegroundWindowInfo>) -> bool {
    fg.map(|f| f.exe_name.eq_ignore_ascii_case("explorer.exe"))
        .unwrap_or(false)
}

fn is_editable_control(uia_info: Option<&ElementInfo>) -> bool {
    uia_info
        .map(|u| matches!(u.control_type_name.as_str(), "Edit" | "Document"))
        .unwrap_or(false)
}

fn check_delete_file(
    action: &Action,
    fg: Option<&ForegroundWindowInfo>,
    uia_info: Option<&ElementInfo>,
) -> Option<HighRiskHit> {
    match action {
        Action::Click { .. } => {
            let uia = uia_info?;
            if is_editable_control(Some(uia)) {
                return None;
            }
            let combined = format!("{} {}", uia.name, uia.automation_id);
            let combined_lower = combined.to_ascii_lowercase();

            const STRONG_CN: &[&str] = &[
                "永久删除",
                "彻底删除",
                "删除文件",
                "清空回收站",
                "全部删除",
            ];
            for kw in STRONG_CN {
                if combined.contains(kw) {
                    return Some(HighRiskHit {
                        category: HighRiskCategory::DeleteFile,
                        title: "高危文件删除确认".to_string(),
                        detail: format!("准备点击高危删除控件「{}」（命中：{kw}），是否放行？", uia.name),
                        target_label: format!("删除确认：{kw}"),
                    });
                }
            }
            const STRONG_EN: &[&str] = &[
                "delete permanently",
                "permanently delete",
                "empty recycle bin",
            ];
            for kw in STRONG_EN {
                if combined_lower.contains(kw) {
                    return Some(HighRiskHit {
                        category: HighRiskCategory::DeleteFile,
                        title: "高危文件删除确认".to_string(),
                        detail: format!("准备点击高危删除控件「{}」（命中：{kw}），是否放行？", uia.name),
                        target_label: format!("删除确认：{kw}"),
                    });
                }
            }

            // In File Explorer, clicking an explicit Delete / Empty button/menuitem
            if is_file_explorer(fg) {
                let trimmed = uia.name.trim();
                let trimmed_lower = trimmed.to_ascii_lowercase();
                let is_explorer_delete_btn = trimmed == "删除"
                    || trimmed == "清空"
                    || trimmed.contains("清空回收站")
                    || trimmed.contains("彻底删除")
                    || trimmed_lower == "delete"
                    || trimmed_lower == "empty";
                if is_explorer_delete_btn {
                    return Some(HighRiskHit {
                        category: HighRiskCategory::DeleteFile,
                        title: "文件资源管理器删除确认".to_string(),
                        detail: format!("当前位于文件资源管理器，准备点击「{trimmed}」，是否放行？"),
                        target_label: format!("文件删除：{trimmed}"),
                    });
                }
            }
            None
        }
        Action::PressKey { keys, .. } => {
            let norm: Vec<String> = keys
                .iter()
                .map(|k| k.trim().to_ascii_lowercase())
                .collect();
            let has_shift = norm.iter().any(|k| k == "shift" || k == "lshift" || k == "rshift");
            let has_del_or_bs = norm
                .iter()
                .any(|k| matches!(k.as_str(), "delete" | "del" | "backspace" | "back"));
            if has_shift && has_del_or_bs {
                let fg_name = fg.map(|f| f.title.as_str()).unwrap_or("当前窗口");
                return Some(HighRiskHit {
                    category: HighRiskCategory::DeleteFile,
                    title: "永久删除快捷键确认".to_string(),
                    detail: format!(
                        "准备在「{fg_name}」发送组合键 {}（可能永久删除文件），是否放行？",
                        keys.join("+")
                    ),
                    target_label: format!("快捷键：{}", keys.join("+")),
                });
            }
            None
        }
        _ => None,
    }
}

pub fn is_explicit_im_or_mail_app(fg: &ForegroundWindowInfo) -> bool {
    let exe = fg.exe_name.to_ascii_lowercase();
    const IM_EXES: &[&str] = &[
        "wechat.exe",
        "weixin.exe",
        "qq.exe",
        "tim.exe",
        "wxwork.exe",
        "dingtalk.exe",
        "feishu.exe",
        "lark.exe",
        "outlook.exe",
        "olk.exe",
        "foxmail.exe",
        "thunderbird.exe",
        "telegram.exe",
        "slack.exe",
        "discord.exe",
        "teams.exe",
        "ms-teams.exe",
    ];
    if IM_EXES.iter().any(|e| exe == *e) {
        return true;
    }

    // Webmail / Web IM inside browsers
    let is_browser = matches!(
        exe.as_str(),
        "chrome.exe" | "msedge.exe" | "firefox.exe" | "qqbrowser.exe" | "brave.exe" | "arc.exe"
    );
    if is_browser {
        let title_l = fg.title.to_ascii_lowercase();
        const WEB_IM_TITLES: &[&str] = &[
            "gmail",
            "outlook",
            "qq邮箱",
            "网易邮箱",
            "163邮箱",
            "微信网页版",
            "文件传输助手",
            "钉钉",
            "飞书",
            "企业微信",
            "slack",
            "discord",
            "telegram",
        ];
        if WEB_IM_TITLES.iter().any(|kw| title_l.contains(kw)) {
            return true;
        }
    }
    false
}

fn is_submit_key_combo(keys: &[String]) -> bool {
    let norm: Vec<String> = keys
        .iter()
        .map(|k| k.trim().to_ascii_lowercase())
        .collect();
    if norm.len() == 1 && matches!(norm[0].as_str(), "enter" | "return") {
        return true;
    }
    if norm.len() == 2 {
        let has_ctrl = norm.iter().any(|k| matches!(k.as_str(), "ctrl" | "control" | "lctrl" | "rctrl"));
        let has_enter = norm.iter().any(|k| matches!(k.as_str(), "enter" | "return"));
        if has_ctrl && has_enter {
            return true;
        }
    }
    false
}

fn is_im_send_shortcut(keys: &[String]) -> bool {
    if is_submit_key_combo(keys) {
        return true;
    }
    let norm: Vec<String> = keys
        .iter()
        .map(|k| k.trim().to_ascii_lowercase())
        .collect();
    if norm.len() == 2 {
        let has_alt = norm.iter().any(|k| matches!(k.as_str(), "alt" | "lalt" | "ralt"));
        let has_s = norm.iter().any(|k| k == "s");
        if has_alt && has_s {
            return true;
        }
    }
    false
}

fn check_send_message(
    action: &Action,
    fg: Option<&ForegroundWindowInfo>,
    uia_info: Option<&ElementInfo>,
) -> Option<HighRiskHit> {
    match action {
        Action::Click { .. } => {
            let uia = uia_info?;
            if is_editable_control(Some(uia)) {
                return None;
            }
            let name = uia.name.trim();
            if name.is_empty() {
                return None;
            }
            let lower = name.to_ascii_lowercase();

            // Exclude pure download/save contexts to avoid false positives
            const SAFE_DOWNLOAD_SAVE: &[&str] =
                &["下载", "保存", "另存为", "导出", "download", "save", "export"];
            if SAFE_DOWNLOAD_SAVE.iter().any(|s| lower.contains(s)) {
                return None;
            }

            const CN_SEND: &[&str] = &["发送", "发表", "发布", "提交"];
            for kw in CN_SEND {
                if name.contains(kw) {
                    return Some(HighRiskHit {
                        category: HighRiskCategory::SendMessage,
                        title: "发送/提交操作确认".to_string(),
                        detail: format!("准备点击「{name}」按钮（命中：{kw}），是否放行？"),
                        target_label: format!("点击确认：{name}"),
                    });
                }
            }

            const EN_SEND: &[&str] = &["send", "submit"];
            for kw in EN_SEND {
                if contains_ascii_word(&lower, kw) {
                    return Some(HighRiskHit {
                        category: HighRiskCategory::SendMessage,
                        title: "发送/提交操作确认".to_string(),
                        detail: format!("准备点击「{name}」按钮（命中：{kw}），是否放行？"),
                        target_label: format!("点击确认：{name}"),
                    });
                }
            }
            None
        }
        Action::PressKey { keys, .. } => {
            let fg_info = fg?;
            if is_explicit_im_or_mail_app(fg_info) && is_im_send_shortcut(keys) {
                return Some(HighRiskHit {
                    category: HighRiskCategory::SendMessage,
                    title: "消息发送快捷键确认".to_string(),
                    detail: format!(
                        "当前处于聊天/邮件应用「{}」({})，准备按键 {} 发送消息，是否放行？",
                        fg_info.title,
                        fg_info.exe_name,
                        keys.join("+")
                    ),
                    target_label: format!("发送快捷键：{}", keys.join("+")),
                });
            }
            None
        }
        Action::TypeText { text, submit: true } => {
            let fg_info = fg?;
            if is_explicit_im_or_mail_app(fg_info) {
                let preview: String = text.chars().take(40).collect();
                return Some(HighRiskHit {
                    category: HighRiskCategory::SendMessage,
                    title: "输入并发送消息确认".to_string(),
                    detail: format!(
                        "当前处于聊天/邮件应用「{}」({})，准备输入「{preview}」并回车发送，是否放行？",
                        fg_info.title, fg_info.exe_name
                    ),
                    target_label: "发送消息确认".to_string(),
                });
            }
            None
        }
        _ => None,
    }
}

pub fn is_terminal_app(fg: &ForegroundWindowInfo) -> bool {
    let exe = fg.exe_name.to_ascii_lowercase();
    matches!(
        exe.as_str(),
        "cmd.exe"
            | "powershell.exe"
            | "pwsh.exe"
            | "windowsterminal.exe"
            | "wt.exe"
            | "conhost.exe"
            | "mintty.exe"
            | "bash.exe"
            | "git-bash.exe"
    )
}

/// Splits a shell command line into top-level command segments (`;`, `&&`, `||`, `|`, newlines)
/// while respecting single and double quoted string literals.
fn split_shell_segments(cmd: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;

    while i < chars.len() {
        let c = chars[i];
        if in_single {
            if c == '\'' {
                in_single = false;
            }
            current.push(c);
            i += 1;
            continue;
        }
        if in_double {
            if c == '\\' && i + 1 < chars.len() {
                current.push(c);
                current.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == '"' {
                in_double = false;
            }
            current.push(c);
            i += 1;
            continue;
        }

        match c {
            '\'' => {
                in_single = true;
                current.push(c);
                i += 1;
            }
            '"' => {
                in_double = true;
                current.push(c);
                i += 1;
            }
            ';' | '\n' | '\r' => {
                if !current.trim().is_empty() {
                    segments.push(current.trim().to_string());
                }
                current.clear();
                i += 1;
            }
            '&' if i + 1 < chars.len() && chars[i + 1] == '&' => {
                if !current.trim().is_empty() {
                    segments.push(current.trim().to_string());
                }
                current.clear();
                i += 2;
            }
            '|' => {
                if !current.trim().is_empty() {
                    segments.push(current.trim().to_string());
                }
                current.clear();
                if i + 1 < chars.len() && chars[i + 1] == '|' {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            _ => {
                current.push(c);
                i += 1;
            }
        }
    }

    if !current.trim().is_empty() {
        segments.push(current.trim().to_string());
    }
    segments
}

fn check_single_shell_segment(seg: &str) -> Option<&'static str> {
    let trimmed = seg.trim().trim_start_matches('&').trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    let tokens: Vec<String> = trimmed
        .split_whitespace()
        .map(|t| t.trim_matches(|c| c == '"' || c == '\'').to_ascii_lowercase())
        .collect();
    if tokens.is_empty() {
        return None;
    }

    // Skip optional leading `sudo` / `cmd /c` / `powershell -c` wrappers
    let mut verb_idx = 0usize;
    if tokens[0] == "sudo" && tokens.len() > 1 {
        verb_idx = 1;
    }
    let verb = tokens[verb_idx].as_str();
    let rest_tokens = &tokens[verb_idx + 1..];
    let lower_seg = trimmed.to_ascii_lowercase();

    // Pure printing/comment commands (e.g. `echo "rm -rf /"`) are safe UNLESS they contain
    // shell command substitution `$(...)` or backticks `` `...` ``.
    if matches!(
        verb,
        "echo" | "write-output" | "write-host" | "printf" | "rem"
    ) {
        if let Some(sub_start) = trimmed.find("$(") {
            if let Some(sub_end) = trimmed[sub_start + 2..].find(')') {
                let inner = &trimmed[sub_start + 2..sub_start + 2 + sub_end];
                if let Some(hit) = match_dangerous_terminal_cmd(inner) {
                    return Some(hit);
                }
            }
        }
        if let Some(bt_start) = trimmed.find('`') {
            if let Some(bt_end) = trimmed[bt_start + 1..].find('`') {
                let inner = &trimmed[bt_start + 1..bt_start + 1 + bt_end];
                if let Some(hit) = match_dangerous_terminal_cmd(inner) {
                    return Some(hit);
                }
            }
        }
        return None;
    }

    // 1. `rm -rf` / `rm -fr` / `rm -r -f` / `--no-preserve-root`
    if verb == "rm" || verb == "rm.exe" {
        let mut has_r = false;
        let mut has_f = false;
        for t in rest_tokens {
            if t == "--recursive" {
                has_r = true;
            } else if t == "--force" {
                has_f = true;
            } else if t == "--no-preserve-root" {
                return Some("rm --no-preserve-root");
            } else if t.starts_with('-') && !t.starts_with("--") {
                if t.contains('r') {
                    has_r = true;
                }
                if t.contains('f') {
                    has_f = true;
                }
            }
        }
        if has_r && has_f {
            return Some("rm -rf");
        }
    }

    // 2. PowerShell `Remove-Item ... -Recurse` (also aliases `ri` / `del` / `rd` / `rmdir` with `-recurse`)
    if matches!(verb, "remove-item" | "ri" | "rm" | "del" | "rd" | "rmdir" | "erase") {
        let has_ps_recurse = rest_tokens
            .iter()
            .any(|t| t == "-recurse" || t == "-r");
        if has_ps_recurse && matches!(verb, "remove-item" | "ri" | "del" | "rd" | "rmdir") {
            return Some("Remove-Item -Recurse");
        }
    }

    // 3. CMD `rmdir /s` or `rd /s`
    if matches!(verb, "rmdir" | "rd")
        && rest_tokens.iter().any(|t| t == "/s" || t.starts_with("/s"))
    {
        return Some("rmdir /s");
    }

    // 4. CMD `del /f` or `del /q` or `del /s`
    if matches!(verb, "del" | "erase")
        && rest_tokens
            .iter()
            .any(|t| matches!(t.as_str(), "/f" | "/q" | "/s" | "/f/q" | "/q/f" | "/s/q" | "/s/f"))
    {
        return Some("del /[fqs]");
    }

    // 5. Disk `format ` (do NOT match `format-table` / `format-list`)
    if matches!(verb, "format" | "format.com") && !rest_tokens.is_empty() {
        return Some("format");
    }

    // 6. `diskpart`
    if matches!(verb, "diskpart" | "diskpart.exe") {
        return Some("diskpart");
    }

    // 7. `bcdedit`
    if matches!(verb, "bcdedit" | "bcdedit.exe") {
        return Some("bcdedit");
    }

    // 8. `reg delete`
    if matches!(verb, "reg" | "reg.exe")
        && rest_tokens.first().map(|s| s.as_str()) == Some("delete")
    {
        return Some("reg delete");
    }

    // 9. `takeown`
    if matches!(verb, "takeown" | "takeown.exe") {
        return Some("takeown");
    }

    // 10. `icacls` destructive flags
    if matches!(verb, "icacls" | "icacls.exe")
        && (lower_seg.contains("/reset")
            || lower_seg.contains("/deny")
            || lower_seg.contains("/remove"))
    {
        return Some("icacls");
    }

    // 11. `shutdown` / `stop-computer` / `restart-computer` / `cipher /w` / `mkfs` / `dd if=`
    if matches!(
        verb,
        "shutdown" | "shutdown.exe" | "stop-computer" | "restart-computer"
    ) {
        return Some("shutdown/restart");
    }
    if matches!(verb, "cipher" | "cipher.exe") && lower_seg.contains("/w") {
        return Some("cipher /w");
    }
    if verb.starts_with("mkfs") || (verb == "dd" && lower_seg.contains("if=")) {
        return Some("disk write/mkfs");
    }

    None
}

/// Checks whether a terminal command string contains any high-risk destructive command.
pub fn match_dangerous_terminal_cmd(cmd: &str) -> Option<&'static str> {
    for seg in split_shell_segments(cmd) {
        if let Some(hit) = check_single_shell_segment(&seg) {
            return Some(hit);
        }
    }
    None
}

fn check_terminal_cmd(
    action: &Action,
    fg: Option<&ForegroundWindowInfo>,
    pending_terminal_input: Option<&str>,
) -> Option<HighRiskHit> {
    let fg_info = fg?;
    if !is_terminal_app(fg_info) {
        return None;
    }

    match action {
        Action::TypeText { text, .. } => {
            let full_cmd = match pending_terminal_input {
                Some(prev) if !prev.is_empty() => format!("{prev}{text}"),
                _ => text.clone(),
            };
            let matched = match_dangerous_terminal_cmd(&full_cmd)?;
            let preview: String = full_cmd.trim().chars().take(120).collect();
            Some(HighRiskHit {
                category: HighRiskCategory::TerminalCmd,
                title: format!("高危终端命令拦截（{matched}）"),
                detail: format!("终端（{}）准备执行高危命令：{preview}", fg_info.exe_name),
                target_label: format!("终端高危命令：{matched}"),
            })
        }
        Action::PressKey { keys, .. } => {
            if is_submit_key_combo(keys) {
                if let Some(buf) = pending_terminal_input.filter(|s| !s.trim().is_empty()) {
                    if let Some(matched) = match_dangerous_terminal_cmd(buf) {
                        let preview: String = buf.trim().chars().take(120).collect();
                        return Some(HighRiskHit {
                            category: HighRiskCategory::TerminalCmd,
                            title: format!("高危终端命令提交拦截（{matched}）"),
                            detail: format!(
                                "终端（{}）准备回车提交高危命令：{preview}",
                                fg_info.exe_name
                            ),
                            target_label: format!("终端高危命令：{matched}"),
                        });
                    }
                }
            }
            None
        }
        _ => None,
    }
}

// ============================================================================
// 2. Stagnation Detector (Auto-Planner Trigger + Cooldown)
// ============================================================================

#[derive(Debug, Clone)]
enum ActionSignature {
    Point { kind: &'static str, x: f64, y: f64 },
    Drag { fx: f64, fy: f64, tx: f64, ty: f64 },
    Type { text: String, submit: bool },
    Key { keys: String },
}

impl ActionSignature {
    fn from_action(action: &Action) -> Option<Self> {
        match action {
            Action::Click { x, y, .. } => Some(Self::Point {
                kind: "click",
                x: *x,
                y: *y,
            }),
            Action::Move { x, y, .. } => Some(Self::Point {
                kind: "move",
                x: *x,
                y: *y,
            }),
            Action::Scroll { x, y, .. } => Some(Self::Point {
                kind: "scroll",
                x: *x,
                y: *y,
            }),
            Action::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
            } => Some(Self::Drag {
                fx: *from_x,
                fy: *from_y,
                tx: *to_x,
                ty: *to_y,
            }),
            Action::TypeText { text, submit } => Some(Self::Type {
                text: text.clone(),
                submit: *submit,
            }),
            Action::PressKey { keys, .. } => Some(Self::Key {
                keys: keys.join("+").to_ascii_lowercase(),
            }),
            // Wait, RequestZoom, ConsultPlanner, AskUser, Finish do not count toward stagnation
            Action::Wait { .. }
            | Action::RequestZoom { .. }
            | Action::ConsultPlanner { .. }
            | Action::AskUser { .. }
            | Action::Finish { .. } => None,
        }
    }

    fn is_nearly_same(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Point {
                    kind: k1,
                    x: x1,
                    y: y1,
                },
                Self::Point {
                    kind: k2,
                    x: x2,
                    y: y2,
                },
            ) => k1 == k2 && ((x1 - x2).powi(2) + (y1 - y2).powi(2)).sqrt() < 20.0,
            (
                Self::Drag {
                    fx: fx1,
                    fy: fy1,
                    tx: tx1,
                    ty: ty1,
                },
                Self::Drag {
                    fx: fx2,
                    fy: fy2,
                    tx: tx2,
                    ty: ty2,
                },
            ) => {
                ((fx1 - fx2).powi(2) + (fy1 - fy2).powi(2)).sqrt() < 20.0
                    && ((tx1 - tx2).powi(2) + (ty1 - ty2).powi(2)).sqrt() < 20.0
            }
            (
                Self::Type {
                    text: t1,
                    submit: s1,
                },
                Self::Type {
                    text: t2,
                    submit: s2,
                },
            ) => t1 == t2 && s1 == s2,
            (Self::Key { keys: k1 }, Self::Key { keys: k2 }) => k1 == k2,
            _ => false,
        }
    }
}

#[derive(Debug, Default)]
pub struct StagnationTracker {
    consecutive_no_change: u32,
    recent_sigs: Vec<ActionSignature>,
    last_auto_planner_step: Option<u32>,
}

pub const AUTO_PLANNER_COOLDOWN_STEPS: u32 = 8;

impl StagnationTracker {
    pub fn record_step(&mut self, action: &Action, screen_changed: bool) -> Option<String> {
        let Some(sig) = ActionSignature::from_action(action) else {
            return None;
        };

        if screen_changed {
            self.consecutive_no_change = 0;
        } else {
            self.consecutive_no_change += 1;
        }

        self.recent_sigs.push(sig);
        if self.recent_sigs.len() > 3 {
            self.recent_sigs.remove(0);
        }

        if self.consecutive_no_change >= 3 {
            return Some(format!(
                "连续 {} 步执行后画面未发生任何变化（疑似焦点丢失、坐标偏差或按钮无效）",
                self.consecutive_no_change
            ));
        }

        if self.recent_sigs.len() == 3
            && self.recent_sigs[0].is_nearly_same(&self.recent_sigs[1])
            && self.recent_sigs[1].is_nearly_same(&self.recent_sigs[2])
        {
            return Some(format!(
                "连续 3 次执行几乎完全相同的动作（{}），疑似陷入原地循环",
                action.short_label()
            ));
        }

        None
    }

    pub fn can_auto_invoke_planner(&self, current_step: u32) -> bool {
        match self.last_auto_planner_step {
            None => true,
            Some(last) => current_step.saturating_sub(last) >= AUTO_PLANNER_COOLDOWN_STEPS,
        }
    }

    pub fn mark_auto_planner_invoked(&mut self, current_step: u32) {
        self.last_auto_planner_step = Some(current_step);
        self.consecutive_no_change = 0;
        self.recent_sigs.clear();
    }

    pub fn reset_counters(&mut self) {
        self.consecutive_no_change = 0;
        self.recent_sigs.clear();
    }
}

// ============================================================================
// 3. Conditional Completion Verification Policy
// ============================================================================

pub const MAX_VERIFY_REJECTS: u32 = 2;

/// Determines whether `Action::Finish` requires an on-demand Planner verification call.
/// Simple fast-path (`step_num <= 2 && !privacy_touched && last_screen_changed`) skips verification.
pub fn should_verify_completion(
    status: &str,
    step_num: u32,
    privacy_touched: bool,
    last_screen_changed: bool,
    planner_enabled: bool,
    verify_reject_count: u32,
) -> bool {
    if status != "completed" {
        return false;
    }
    if step_num <= 2 && !privacy_touched && last_screen_changed {
        return false;
    }
    if !planner_enabled || verify_reject_count >= MAX_VERIFY_REJECTS {
        return false;
    }
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyDecision {
    Accept {
        reached_limit: bool,
    },
    RejectAndRetry {
        verdict_code: &'static str,
        detail: String,
        new_reject_count: u32,
    },
    AskUser {
        reason: String,
    },
}

/// Maps the 5-state Planner `VerifyResult` (or `None` on timeout/failure) into an execution decision.
pub fn decide_verify_outcome(
    verify_result: Option<&VerifyResult>,
    verify_reject_count: u32,
) -> VerifyDecision {
    if verify_reject_count >= MAX_VERIFY_REJECTS {
        return VerifyDecision::Accept {
            reached_limit: true,
        };
    }

    let Some(res) = verify_result else {
        // Planner timeout / unavailable / invalid JSON -> degrade and accept controller's completion
        return VerifyDecision::Accept {
            reached_limit: false,
        };
    };

    let reason_text = if res.reason.trim().is_empty() {
        "最新画面尚未充分体现任务已完成".to_string()
    } else {
        res.reason.trim().to_string()
    };

    match res.verdict {
        VerifyVerdict::Completed => VerifyDecision::Accept {
            reached_limit: false,
        },
        VerifyVerdict::Incomplete => VerifyDecision::RejectAndRetry {
            verdict_code: "verify_incomplete",
            detail: format!(
                "完成复核未通过（incomplete）：{reason_text}。请根据当前最新画面继续调用桌面工具补齐缺失步骤，禁止立刻重复调用 finish。"
            ),
            new_reject_count: verify_reject_count + 1,
        },
        VerifyVerdict::StaleScreen => VerifyDecision::RejectAndRetry {
            verdict_code: "verify_stale_screen",
            detail: format!(
                "完成复核未通过（stale_screen）：{reason_text}。界面可能仍在加载或尚未稳定，请先 wait 或观察最新画面确认结果后再决定是否 finish，禁止立刻重复调用 finish。"
            ),
            new_reject_count: verify_reject_count + 1,
        },
        VerifyVerdict::InsufficientEvidence => VerifyDecision::RejectAndRetry {
            verdict_code: "verify_insufficient_evidence",
            detail: format!(
                "完成复核未通过（insufficient_evidence）：{reason_text}。当前画面证据不足，请先确认可见结果（必要时使用 request_zoom 或滚动查看）后再调用 finish，禁止立刻重复调用 finish。"
            ),
            new_reject_count: verify_reject_count + 1,
        },
        VerifyVerdict::NeedsUser => VerifyDecision::AskUser {
            reason: reason_text,
        },
    }
}

// ============================================================================
// 4. Cost Budget Guardrail with Debounced Temporary Limit Extension
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
pub enum BudgetExceedKind {
    TaskCost { current_cny: f64, limit_cny: f64 },
    DailyCost { current_cny: f64, limit_cny: f64 },
}

#[derive(Debug, Clone)]
pub struct BudgetGuard {
    base_task_limit_cny: f64,
    base_daily_limit_cny: f64,
    pub current_task_limit_cny: f64,
    pub current_daily_limit_cny: f64,
    pub extensions_granted: u32,
}

impl BudgetGuard {
    pub fn new(max_task_cost_cny: f64, max_daily_cost_cny: f64) -> Self {
        let task_lim = if max_task_cost_cny.is_finite() && max_task_cost_cny > 0.0 {
            max_task_cost_cny
        } else {
            0.0
        };
        let daily_lim = if max_daily_cost_cny.is_finite() && max_daily_cost_cny > 0.0 {
            max_daily_cost_cny
        } else {
            0.0
        };
        Self {
            base_task_limit_cny: task_lim,
            base_daily_limit_cny: daily_lim,
            current_task_limit_cny: task_lim,
            current_daily_limit_cny: daily_lim,
            extensions_granted: 0,
        }
    }

    pub fn check_exceeded(
        &self,
        task_cost_cny: f64,
        today_cost_cny: f64,
    ) -> Option<BudgetExceedKind> {
        if self.current_task_limit_cny > 0.0 && task_cost_cny >= self.current_task_limit_cny {
            return Some(BudgetExceedKind::TaskCost {
                current_cny: task_cost_cny,
                limit_cny: self.current_task_limit_cny,
            });
        }
        if self.current_daily_limit_cny > 0.0 && today_cost_cny >= self.current_daily_limit_cny {
            return Some(BudgetExceedKind::DailyCost {
                current_cny: today_cost_cny,
                limit_cny: self.current_daily_limit_cny,
            });
        }
        None
    }

    /// Temporarily raises the exceeded budget cap for this task run (+50% of base cap,
    /// anchored above current cost) so the prompt card does not immediately re-trigger on the next step.
    pub fn grant_extension(&mut self, exceed: &BudgetExceedKind) -> f64 {
        self.extensions_granted += 1;
        match exceed {
            BudgetExceedKind::TaskCost { current_cny, .. } => {
                let bump = (self.base_task_limit_cny * 0.5).max(0.5);
                self.current_task_limit_cny =
                    current_cny.max(self.current_task_limit_cny) + bump;
                self.current_task_limit_cny
            }
            BudgetExceedKind::DailyCost { current_cny, .. } => {
                let bump = (self.base_daily_limit_cny * 0.5).max(2.0);
                self.current_daily_limit_cny =
                    current_cny.max(self.current_daily_limit_cny) + bump;
                self.current_daily_limit_cny
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::privilege::WindowRect;

    fn make_fg(exe: &str, title: &str) -> ForegroundWindowInfo {
        ForegroundWindowInfo {
            hwnd: 1,
            pid: 100,
            title: title.to_string(),
            exe_name: exe.to_string(),
            rect: WindowRect {
                x: 0,
                y: 0,
                width: 1280,
                height: 800,
            },
            is_elevated: false,
        }
    }

    fn make_uia(name: &str, control_type: &str) -> ElementInfo {
        ElementInfo {
            name: name.to_string(),
            automation_id: String::new(),
            control_type_name: control_type.to_string(),
        }
    }

    // ---- High-Risk Rules Tests (Hits & Anti-False-Positive) ----

    #[test]
    fn high_risk_send_message_hits_and_avoids_false_positives() {
        let cfg = AppConfig::default();
        let notepad = make_fg("notepad.exe", "无标题 - 记事本");
        let wechat = make_fg("WeChat.exe", "张三 - 微信");

        // 1. Clicking "发送" button -> HIT
        let click_send = Action::Click {
            x: 500.0,
            y: 500.0,
            button: "left".to_string(),
            clicks: 1,
        };
        let hit = evaluate_high_risk(
            &click_send,
            &cfg,
            Some(&wechat),
            Some(&make_uia("发送(S)", "Button")),
            None,
        );
        assert_eq!(hit.unwrap().category, HighRiskCategory::SendMessage);

        // 2. Clicking "保存" or "下载" button -> MUST NOT HIT
        assert!(evaluate_high_risk(
            &click_send,
            &cfg,
            Some(&notepad),
            Some(&make_uia("保存并提交下载", "Button")),
            None,
        )
        .is_none());

        // 3. Pressing Enter in Notepad -> MUST NOT HIT
        let press_enter = Action::PressKey {
            keys: vec!["Enter".to_string()],
            hold_ms: None,
        };
        assert!(evaluate_high_risk(&press_enter, &cfg, Some(&notepad), None, None).is_none());

        // 4. Pressing Enter or Ctrl+Enter in WeChat -> HIT
        let hit_im = evaluate_high_risk(&press_enter, &cfg, Some(&wechat), None, None);
        assert_eq!(hit_im.unwrap().category, HighRiskCategory::SendMessage);

        let press_ctrl_enter = Action::PressKey {
            keys: vec!["Ctrl".to_string(), "Enter".to_string()],
            hold_ms: None,
        };
        assert_eq!(
            evaluate_high_risk(&press_ctrl_enter, &cfg, Some(&wechat), None, None)
                .unwrap()
                .category,
            HighRiskCategory::SendMessage
        );

        // 5. Typing "删除" in Notepad -> MUST NOT HIT any rule
        let type_del = Action::TypeText {
            text: "请帮我删除这段草稿".to_string(),
            submit: false,
        };
        assert!(evaluate_high_risk(&type_del, &cfg, Some(&notepad), None, None).is_none());
    }

    #[test]
    fn high_risk_delete_file_shift_delete_vs_normal_backspace() {
        let cfg = AppConfig::default();
        let explorer = make_fg("explorer.exe", "下载 - 文件资源管理器");

        // Shift+Delete -> HIT
        let shift_del = Action::PressKey {
            keys: vec!["Shift".to_string(), "Delete".to_string()],
            hold_ms: None,
        };
        assert_eq!(
            evaluate_high_risk(&shift_del, &cfg, Some(&explorer), None, None)
                .unwrap()
                .category,
            HighRiskCategory::DeleteFile
        );

        // Plain Backspace in Explorer (go up a folder) -> MUST NOT HIT
        let backspace = Action::PressKey {
            keys: vec!["Backspace".to_string()],
            hold_ms: None,
        };
        assert!(evaluate_high_risk(&backspace, &cfg, Some(&explorer), None, None).is_none());

        // Clicking "清空回收站" -> HIT
        let click = Action::Click {
            x: 100.0,
            y: 100.0,
            button: "left".to_string(),
            clicks: 1,
        };
        assert_eq!(
            evaluate_high_risk(
                &click,
                &cfg,
                Some(&explorer),
                Some(&make_uia("清空回收站", "Button")),
                None
            )
            .unwrap()
            .category,
            HighRiskCategory::DeleteFile
        );
    }

    #[test]
    fn high_risk_payment_signals() {
        let cfg = AppConfig::default();
        let chrome_pay = make_fg("chrome.exe", "收银台 - 确认付款");
        let click = Action::Click {
            x: 600.0,
            y: 700.0,
            button: "left".to_string(),
            clicks: 1,
        };

        assert_eq!(
            evaluate_high_risk(
                &click,
                &cfg,
                Some(&chrome_pay),
                Some(&make_uia("立即支付 ¥99.00", "Button")),
                None
            )
            .unwrap()
            .category,
            HighRiskCategory::Payment
        );

        // Respects disabled toggle
        let mut cfg_off = AppConfig::default();
        cfg_off.confirm_payment = false;
        assert!(evaluate_high_risk(
            &click,
            &cfg_off,
            Some(&chrome_pay),
            Some(&make_uia("立即支付 ¥99.00", "Button")),
            None
        )
        .is_none());
    }

    #[test]
    fn high_risk_terminal_cmd_distinguishes_echo_and_non_terminal() {
        let cfg = AppConfig::default();
        let wt = make_fg("WindowsTerminal.exe", "PowerShell");
        let notepad = make_fg("notepad.exe", "notes.txt - 记事本");

        // 1. Direct `rm -rf` in terminal -> HIT
        let rm_cmd = Action::TypeText {
            text: "rm -rf ./build".to_string(),
            submit: true,
        };
        assert_eq!(
            evaluate_high_risk(&rm_cmd, &cfg, Some(&wt), None, None)
                .unwrap()
                .category,
            HighRiskCategory::TerminalCmd
        );

        // 2. PowerShell `Remove-Item ... -Recurse` -> HIT
        let ps_rm = Action::TypeText {
            text: "Remove-Item C:\\temp\\foo -Recurse -Force".to_string(),
            submit: true,
        };
        assert_eq!(
            evaluate_high_risk(&ps_rm, &cfg, Some(&wt), None, None)
                .unwrap()
                .category,
            HighRiskCategory::TerminalCmd
        );

        // 3. `echo "rm -rf /"` in terminal -> SAFE (does not false-trigger)
        let echo_safe = Action::TypeText {
            text: r#"echo "rm -rf /""#.to_string(),
            submit: true,
        };
        assert!(evaluate_high_risk(&echo_safe, &cfg, Some(&wt), None, None).is_none());

        // 4. Chained `echo ok && rm -rf /tmp/x` -> HIT
        let chained = Action::TypeText {
            text: r#"echo "ok" && rm -rf /tmp/x"#.to_string(),
            submit: true,
        };
        assert_eq!(
            evaluate_high_risk(&chained, &cfg, Some(&wt), None, None)
                .unwrap()
                .category,
            HighRiskCategory::TerminalCmd
        );

        // 5. Command substitution `echo $(rm -rf /tmp/x)` -> HIT
        let subshell = Action::TypeText {
            text: "echo $(rm -rf /tmp/x)".to_string(),
            submit: true,
        };
        assert_eq!(
            evaluate_high_risk(&subshell, &cfg, Some(&wt), None, None)
                .unwrap()
                .category,
            HighRiskCategory::TerminalCmd
        );

        // 6. Typing `rm -rf` in Notepad -> MUST NOT HIT
        assert!(evaluate_high_risk(&rm_cmd, &cfg, Some(&notepad), None, None).is_none());

        // 7. `format-table` in PowerShell -> MUST NOT HIT disk `format`
        let fmt_table = Action::TypeText {
            text: "Get-Process | Format-Table -AutoSize".to_string(),
            submit: true,
        };
        assert!(evaluate_high_risk(&fmt_table, &cfg, Some(&wt), None, None).is_none());

        // 8. `reg delete` / `rmdir /s` / `del /f` -> HIT
        assert!(match_dangerous_terminal_cmd("reg delete HKCU\\Software\\Test /f").is_some());
        assert!(match_dangerous_terminal_cmd("rmdir /s /q C:\\old").is_some());
        assert!(match_dangerous_terminal_cmd("del /f /q secret.txt").is_some());
    }

    // ---- Completion Verification 5-State & Limit Tests ----

    #[test]
    fn completion_verification_fast_path_and_five_states_and_limit() {
        // Simple 1-2 step task with screen_changed=true and no privacy hit -> fast-path skip
        assert!(!should_verify_completion("completed", 2, false, true, true, 0));
        // Blocked status -> skip
        assert!(!should_verify_completion("blocked", 5, false, true, true, 0));
        // Multi-step task with planner enabled -> verify
        assert!(should_verify_completion("completed", 3, false, true, true, 0));
        // Planner disabled -> skip
        assert!(!should_verify_completion("completed", 5, false, true, false, 0));
        // Reached reject limit (>= 2) -> skip
        assert!(!should_verify_completion("completed", 5, false, true, true, 2));

        // 1. Completed -> Accept
        let completed = VerifyResult {
            verdict: VerifyVerdict::Completed,
            reason: "结果已显示".to_string(),
        };
        assert_eq!(
            decide_verify_outcome(Some(&completed), 0),
            VerifyDecision::Accept {
                reached_limit: false
            }
        );

        // 2. Incomplete -> Reject & bump count 0 -> 1
        let incomplete = VerifyResult {
            verdict: VerifyVerdict::Incomplete,
            reason: "未按回车".to_string(),
        };
        match decide_verify_outcome(Some(&incomplete), 0) {
            VerifyDecision::RejectAndRetry {
                verdict_code,
                new_reject_count,
                ..
            } => {
                assert_eq!(verdict_code, "verify_incomplete");
                assert_eq!(new_reject_count, 1);
            }
            other => panic!("expected RejectAndRetry, got {other:?}"),
        }

        // 3. StaleScreen -> Reject & bump count 1 -> 2
        let stale = VerifyResult {
            verdict: VerifyVerdict::StaleScreen,
            reason: "页面仍在转圈".to_string(),
        };
        match decide_verify_outcome(Some(&stale), 1) {
            VerifyDecision::RejectAndRetry {
                verdict_code,
                new_reject_count,
                ..
            } => {
                assert_eq!(verdict_code, "verify_stale_screen");
                assert_eq!(new_reject_count, 2);
            }
            other => panic!("expected RejectAndRetry, got {other:?}"),
        }

        // 4. InsufficientEvidence -> Reject
        let insuf = VerifyResult {
            verdict: VerifyVerdict::InsufficientEvidence,
            reason: "弹窗挡住了结果".to_string(),
        };
        assert!(matches!(
            decide_verify_outcome(Some(&insuf), 0),
            VerifyDecision::RejectAndRetry {
                verdict_code: "verify_insufficient_evidence",
                ..
            }
        ));

        // 5. NeedsUser -> AskUser
        let needs_user = VerifyResult {
            verdict: VerifyVerdict::NeedsUser,
            reason: "需要验证码".to_string(),
        };
        assert_eq!(
            decide_verify_outcome(Some(&needs_user), 0),
            VerifyDecision::AskUser {
                reason: "需要验证码".to_string()
            }
        );

        // 6. Timeout / None -> degrade and Accept
        assert_eq!(
            decide_verify_outcome(None, 0),
            VerifyDecision::Accept {
                reached_limit: false
            }
        );

        // 7. Reject limit reached (>= 2) -> forced Accept with reached_limit=true
        assert_eq!(
            decide_verify_outcome(Some(&incomplete), MAX_VERIFY_REJECTS),
            VerifyDecision::Accept {
                reached_limit: true
            }
        );
    }

    // ---- Stagnation Tracker Tests ----

    #[test]
    fn stagnation_detects_no_change_and_repeated_coords_with_cooldown() {
        let mut tracker = StagnationTracker::default();
        let click1 = Action::Click {
            x: 300.0,
            y: 400.0,
            button: "left".to_string(),
            clicks: 1,
        };
        let click2 = Action::Click {
            x: 305.0,
            y: 404.0,
            button: "left".to_string(),
            clicks: 1,
        };
        let click3 = Action::Click {
            x: 302.0,
            y: 401.0,
            button: "left".to_string(),
            clicks: 1,
        };

        assert!(tracker.record_step(&click1, true).is_none());
        assert!(tracker.record_step(&click2, true).is_none());
        // 3rd near-identical click even with screen_changed=true triggers repeat stagnation
        let hit = tracker.record_step(&click3, true);
        assert!(hit.is_some());
        assert!(tracker.can_auto_invoke_planner(3));

        tracker.mark_auto_planner_invoked(3);
        // Within 8 steps cooldown -> blocked
        assert!(!tracker.can_auto_invoke_planner(10));
        // At +8 steps (step 11) -> allowed again
        assert!(tracker.can_auto_invoke_planner(11));

        // Wait & RequestZoom must not count toward consecutive no-change
        let wait = Action::Wait {
            ms: 800,
            reason: "loading".to_string(),
        };
        assert!(tracker.record_step(&wait, false).is_none());
        assert!(tracker.record_step(&wait, false).is_none());
        assert!(tracker.record_step(&wait, false).is_none());
    }

    // ---- Budget Guardrail Tests ----

    #[test]
    fn budget_guard_triggers_and_debounces_after_extension() {
        let mut guard = BudgetGuard::new(2.0, 20.0);
        assert!(guard.check_exceeded(1.99, 5.0).is_none());

        // Task cost reaches limit -> triggers TaskCost
        let exceed = guard.check_exceeded(2.05, 5.0).expect("task cost exceeded");
        assert!(matches!(exceed, BudgetExceedKind::TaskCost { .. }));

        // User approves extension -> limit rises by +1.0 (50% of 2.0) above 2.05 => 3.05
        let new_lim = guard.grant_extension(&exceed);
        assert!((new_lim - 3.05).abs() < 1e-6);

        // Immediately checking at 2.10 must NOT re-trigger (debounced!)
        assert!(guard.check_exceeded(2.10, 5.10).is_none());

        // Daily cost reaches 20.0 -> triggers DailyCost
        let daily_exceed = guard.check_exceeded(2.50, 20.1).expect("daily cost exceeded");
        assert!(matches!(daily_exceed, BudgetExceedKind::DailyCost { .. }));
        let new_daily = guard.grant_extension(&daily_exceed);
        assert!((new_daily - 30.1).abs() < 1e-6);
        assert!(guard.check_exceeded(2.50, 22.0).is_none());
    }
}

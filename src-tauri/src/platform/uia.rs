use serde::{Deserialize, Serialize};

use crate::platform::privilege::{self, ForegroundWindowInfo};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElementInfo {
    pub name: String,
    pub automation_id: String,
    pub control_type_name: String,
}

/// Three-state UIA query result separating valid elements, empty elements,
/// and timeouts/unavailability so high-risk contexts fail safe instead of silently bypassing (P0-02).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiaQueryOutcome {
    Found(ElementInfo),
    Empty,
    Unavailable,
}

impl UiaQueryOutcome {
    pub fn as_info(&self) -> Option<&ElementInfo> {
        match self {
            UiaQueryOutcome::Found(info) => Some(info),
            _ => None,
        }
    }
}

/// Returns current foreground window context (`exe_name`, `title`, `rect`, `is_elevated`).
pub fn foreground_context() -> Option<ForegroundWindowInfo> {
    privilege::foreground_window_info()
}

#[cfg(windows)]
struct UiaRequest {
    px: i32,
    py: i32,
    reply: std::sync::mpsc::SyncSender<UiaQueryOutcome>,
}

/// Performs a fast (< 20ms) single-point UI Automation lookup at physical screen coordinates `(px, py)`.
/// Distinguishes `Found`, `Empty`, and `Unavailable` (timeout / worker stalled / COM failure).
#[cfg(windows)]
pub fn query_element_at_point(px: i32, py: i32) -> UiaQueryOutcome {
    use std::sync::mpsc::{self, SyncSender};
    use std::sync::OnceLock;
    use std::time::Duration;

    static UIA_WORKER: OnceLock<SyncSender<UiaRequest>> = OnceLock::new();

    let tx = UIA_WORKER.get_or_init(|| {
        let (req_tx, req_rx) = mpsc::sync_channel::<UiaRequest>(2);
        let _ = std::thread::Builder::new()
            .name("liteskydive-uia-worker".to_string())
            .spawn(move || {
                uia_worker_loop(req_rx);
            });
        req_tx
    });

    let (reply_tx, reply_rx) = mpsc::sync_channel::<UiaQueryOutcome>(1);
    if tx.try_send(UiaRequest { px, py, reply: reply_tx }).is_err() {
        return UiaQueryOutcome::Unavailable;
    }

    match reply_rx.recv_timeout(Duration::from_millis(18)) {
        Ok(outcome) => outcome,
        Err(_) => UiaQueryOutcome::Unavailable,
    }
}

#[cfg(not(windows))]
pub fn query_element_at_point(_px: i32, _py: i32) -> UiaQueryOutcome {
    UiaQueryOutcome::Unavailable
}

pub fn element_info_at_point(px: i32, py: i32) -> Option<ElementInfo> {
    match query_element_at_point(px, py) {
        UiaQueryOutcome::Found(info) => Some(info),
        _ => None,
    }
}

#[cfg(windows)]
fn uia_worker_loop(req_rx: std::sync::mpsc::Receiver<UiaRequest>) {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};

    let com_initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    let uia: Option<IUIAutomation> =
        unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok() };

    while let Ok(req) = req_rx.recv() {
        let outcome = match uia.as_ref() {
            None => UiaQueryOutcome::Unavailable,
            Some(automation) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                let Ok(elem) = automation.ElementFromPoint(POINT { x: req.px, y: req.py }) else {
                    return UiaQueryOutcome::Unavailable;
                };
                let name = elem
                    .CurrentName()
                    .map(|b| b.to_string())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let automation_id = elem
                    .CurrentAutomationId()
                    .map(|b| b.to_string())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let control_type_name = elem
                    .CurrentControlType()
                    .map(|ct| control_type_id_to_name(ct.0))
                    .unwrap_or_else(|_| String::new());

                if name.is_empty() && automation_id.is_empty() && control_type_name.is_empty() {
                    UiaQueryOutcome::Empty
                } else {
                    UiaQueryOutcome::Found(ElementInfo {
                        name,
                        automation_id,
                        control_type_name,
                    })
                }
            }))
            .unwrap_or(UiaQueryOutcome::Unavailable),
        };
        let _ = req.reply.try_send(outcome);
    }

    drop(uia);
    if com_initialized {
        unsafe {
            CoUninitialize();
        }
    }
}

#[cfg(windows)]
fn control_type_id_to_name(id: i32) -> String {
    match id {
        50000 => "Button",
        50001 => "Calendar",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50012 => "ProgressBar",
        50013 => "RadioButton",
        50014 => "ScrollBar",
        50015 => "Slider",
        50016 => "Spinner",
        50017 => "StatusBar",
        50018 => "Tab",
        50019 => "TabItem",
        50020 => "Text",
        50021 => "ToolBar",
        50022 => "ToolTip",
        50023 => "Tree",
        50024 => "TreeItem",
        50025 => "Custom",
        50026 => "Group",
        50027 => "Thumb",
        50028 => "DataGrid",
        50029 => "DataItem",
        50030 => "Document",
        50031 => "SplitButton",
        50032 => "Window",
        50033 => "Pane",
        50034 => "Header",
        50035 => "HeaderItem",
        50036 => "Table",
        50037 => "TitleBar",
        50038 => "Separator",
        _ => "Unknown",
    }
    .to_string()
}

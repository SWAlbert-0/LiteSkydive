//! Verify a single model-proposed Windows entry. No inventory, recursive search or commands.
use std::{
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use windows::{
    core::{Interface, PCWSTR},
    Win32::{
        Foundation::{BOOL, HWND, LPARAM, RECT},
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED, STGM_READ,
        },
        UI::{
            Shell::{IShellLinkW, ShellLink},
            WindowsAndMessaging::{
                EnumWindows, FindWindowExW, GetClassNameW, GetWindowRect, IsIconic,
                IsWindowVisible,
            },
        },
    },
};

struct Apartment;
impl Apartment {
    fn enter() -> Option<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok()?;
        }
        Some(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

pub(super) fn is_shell_window(id: isize) -> bool {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(HWND(id as *mut _), &mut buf) };
    len <= 0
        || matches!(
            String::from_utf16_lossy(&buf[..len as usize]).as_str(),
            "CabinetWClass" | "ExploreWClass" | "Progman" | "WorkerW" | "Shell_TrayWnd"
        )
}

pub(super) fn image_path(id: isize) -> Option<PathBuf> {
    use windows::Win32::{
        Foundation::CloseHandle,
        System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION,
        },
        UI::WindowsAndMessaging::GetWindowThreadProcessId,
    };
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(HWND(id as *mut _), Some(&mut pid));
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        ok.then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
    }
}

pub(super) fn is_search(id: isize) -> bool {
    image_path(id)
        .and_then(|path| {
            path.file_name()
                .and_then(|s| s.to_str())
                .map(str::to_ascii_lowercase)
        })
        .is_some_and(|exe| {
            matches!(
                exe.as_str(),
                "searchhost.exe" | "searchapp.exe" | "searchui.exe" | "startmenuexperiencehost.exe"
            )
        })
}

pub(super) fn exact_window(name: &str) -> Result<Option<(isize, bool)>, String> {
    let name: Vec<_> = name.encode_utf16().chain([0]).collect();
    let mut previous = HWND::default();
    let mut found = None;
    // Ask only for windows with this exact caption. Never focus an Explorer folder.
    while let Ok(hwnd) = unsafe {
        FindWindowExW(
            HWND::default(),
            previous,
            PCWSTR::null(),
            PCWSTR(name.as_ptr()),
        )
    } {
        if hwnd == previous {
            break;
        }
        previous = hwnd;
        if is_shell_window(hwnd.0 as isize)
            || is_search(hwnd.0 as isize)
            || !unsafe { IsWindowVisible(hwnd) }.as_bool()
        {
            continue;
        }
        if found.is_some() {
            return Err("多个同名窗口，无法确定目标".into());
        }
        found = Some((hwnd.0 as isize, unsafe { IsIconic(hwnd) }.as_bool()));
    }
    Ok(found)
}

pub(super) fn window_matches_process(id: isize, exe_name: &str) -> bool {
    if id == 0
        || is_shell_window(id)
        || is_search(id)
        || !unsafe { IsWindowVisible(HWND(id as *mut _)) }.as_bool()
    {
        return false;
    }
    image_path(id)
        .and_then(|p| p.file_name().and_then(|s| s.to_str()).map(str::to_owned))
        .is_some_and(|name| name.eq_ignore_ascii_case(exe_name))
}

/// Finds the top-most (most recently active in Z-order) visible or minimized main window
/// belonging to an already-running process executable name (e.g. `chrome.exe`).
/// Skips shell windows, search windows, and tiny hidden/helper windows.
pub(super) fn window_for_process(exe_name: &str) -> Option<(isize, bool)> {
    struct SearchCtx<'a> {
        exe_name: &'a str,
        found: Option<(isize, bool)>,
    }
    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut SearchCtx<'_>);
        let id = hwnd.0 as isize;
        if !window_matches_process(id, ctx.exe_name) {
            return BOOL(1);
        }
        let iconic = IsIconic(hwnd).as_bool();
        if !iconic {
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_err() {
                return BOOL(1);
            }
            let width = rect.right - rect.left;
            let height = rect.bottom - rect.top;
            if width < 120 || height < 80 {
                return BOOL(1);
            }
        }
        ctx.found = Some((id, iconic));
        BOOL(0)
    }

    let mut ctx = SearchCtx {
        exe_name,
        found: None,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut SearchCtx<'_> as isize));
    }
    ctx.found
}

fn executable_target(path: &Path, args: &str) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    path.is_absolute()
        && name.ends_with(".exe")
        && !name.starts_with("unins")
        && !matches!(
            name.as_str(),
            "explorer.exe"
                | "rundll32.exe"
                | "wscript.exe"
                | "cscript.exe"
                | "mshta.exe"
                | "msiexec.exe"
        )
        && !(matches!(
            name.as_str(),
            "cmd.exe" | "powershell.exe" | "pwsh.exe" | "wt.exe"
        ) && !args.trim().is_empty())
}

// Never invoke IShellLink::Resolve: it can search and display a UI.
pub(super) fn shortcut_target(link_path: &Path) -> Option<(PathBuf, String)> {
    if !link_path.is_file()
        || !link_path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
    {
        return None;
    }
    let _com = Apartment::enter()?;
    let path: Vec<_> = link_path.as_os_str().encode_wide().chain([0]).collect();
    let mut file = vec![0u16; 32768];
    let mut args = vec![0u16; 32768];
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = link.cast().ok()?;
        persist.Load(PCWSTR(path.as_ptr()), STGM_READ).ok()?;
        link.GetPath(&mut file, std::ptr::null_mut(), 0).ok()?;
        link.GetArguments(&mut args).ok()?;
    }
    let file = PathBuf::from(String::from_utf16(&file[..file.iter().position(|c| *c == 0)?]).ok()?);
    let args = String::from_utf16(&args[..args.iter().position(|c| *c == 0)?]).ok()?;
    if !executable_target(&file, &args)
        || file.to_string_lossy().starts_with(r"\\")
        || !file.is_file()
    {
        return None;
    }
    Some((file, args))
}

// Start Menu groups are often named after a publisher. Only test the requested
// leaf name, never follow junctions and never collect or return an app inventory.
fn program_links(root: &Path, filename: &str, paths: &mut Vec<PathBuf>) {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    let Ok(groups) = std::fs::read_dir(root) else {
        return;
    };
    for group in groups.flatten() {
        let Ok(meta) = group.metadata() else { continue };
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            continue;
        }
        let link = group.path().join(filename);
        if link.is_file() {
            paths.push(link);
        }
    }
}

pub(super) fn shortcut_paths(name: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let filename = format!("{name}.lnk");
    for (var, relative, programs) in [
        (
            "APPDATA",
            r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar",
            false,
        ),
        ("USERPROFILE", "Desktop", false),
        ("PUBLIC", "Desktop", false),
        ("APPDATA", r"Microsoft\Windows\Start Menu\Programs", true),
        (
            "ProgramData",
            r"Microsoft\Windows\Start Menu\Programs",
            true,
        ),
    ] {
        if let Some(root) = std::env::var_os(var) {
            let root = PathBuf::from(root).join(relative);
            paths.push(root.join(&filename));
            if programs {
                program_links(&root, &filename, &mut paths);
            }
        }
    }
    paths
}

/// Generic compact / initialism-tail shortcut stem matching used ONLY when exact
/// `<name>.lnk` lookup yields 0 hits (and callers still reject ambiguous multi-target hits).
/// Matches e.g. `"VSCode"` / `"VS Code"` -> `"Visual Studio Code"` without matching
/// unrelated suffixed apps such as `"Paper Boat"` -> `"Paper Boat Festival"`.
pub(super) fn shortcut_alias_match(query: &str, stem: &str) -> bool {
    let compact = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let q = compact(query);
    let s = compact(stem);
    if q.chars().count() < 3 || s.is_empty() {
        return false;
    }
    if q == s {
        return true;
    }
    let words: Vec<String> = stem
        .split(|c: char| !c.is_alphanumeric())
        .map(|w| w.to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    if words.len() >= 2 {
        // All-initials match (only for >= 3 words so 2-letter acronyms don't over-match)
        if words.len() >= 3 {
            let initials: String = words.iter().filter_map(|w| w.chars().next()).collect();
            if q == initials {
                return true;
            }
        }
        // Prefix-word initials + last word (e.g. "Visual Studio Code" -> "v" + "s" + "code" = "vscode")
        let mut init_tail: String = words[..words.len() - 1]
            .iter()
            .filter_map(|w| w.chars().next())
            .collect();
        init_tail.push_str(words.last().unwrap());
        if q == init_tail {
            return true;
        }
    }
    false
}

fn scan_alias_links_in_dir(dir: &Path, query: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
        {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if shortcut_alias_match(query, stem) && path.is_file() {
            out.push(path);
        }
    }
}

pub(super) fn fuzzy_shortcut_paths(name: &str) -> Vec<PathBuf> {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    let mut paths = Vec::new();
    for (var, relative, programs) in [
        (
            "APPDATA",
            r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar",
            false,
        ),
        ("USERPROFILE", "Desktop", false),
        ("PUBLIC", "Desktop", false),
        ("APPDATA", r"Microsoft\Windows\Start Menu\Programs", true),
        (
            "ProgramData",
            r"Microsoft\Windows\Start Menu\Programs",
            true,
        ),
    ] {
        let Some(root) = std::env::var_os(var) else {
            continue;
        };
        let root = PathBuf::from(root).join(relative);
        scan_alias_links_in_dir(&root, name, &mut paths);
        if programs {
            if let Ok(groups) = std::fs::read_dir(&root) {
                for group in groups.flatten() {
                    let Ok(meta) = group.metadata() else { continue };
                    if !meta.is_dir()
                        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
                    {
                        continue;
                    }
                    scan_alias_links_in_dir(&group.path(), name, &mut paths);
                }
            }
        }
    }
    paths
}

// The name AND type must belong to one accessibility node, not unrelated OCR labels.
#[cfg(test)]
fn app_row(label: &str, item_type: &str, expected: &str) -> bool {
    let label = label.trim().to_lowercase();
    let expected = expected.trim().to_lowercase();
    let kind = item_type.trim().to_lowercase();
    let is_app = |t: &str| {
        matches!(
            t.trim(),
            "应用" | "应用程序" | "桌面应用" | "app" | "application" | "desktop app"
        )
    };
    if !kind.is_empty() && !is_app(&kind) {
        return false;
    }
    (label == expected && is_app(&kind))
        || label
            .split_once([',', '，', '\n'])
            .is_some_and(|(name, t)| name.trim() == expected && is_app(t))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn publisher_group_only_returns_the_requested_leaf() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!(
                "liteskydive-catalog-{}-{}",
                std::process::id(),
                crate::lifecycle::next_id()
            ));
        std::fs::create_dir(&root).unwrap();
        let group = root.join("Studio 42");
        std::fs::create_dir(&group).unwrap();
        let expected = group.join("Paper Boat.lnk");
        let unrelated = group.join("Paper Boat Festival.lnk");
        std::fs::write(&expected, []).unwrap();
        std::fs::write(&unrelated, []).unwrap();
        let mut paths = Vec::new();
        program_links(&root, "Paper Boat.lnk", &mut paths);
        assert_eq!(paths, vec![expected.clone()]);
        std::fs::remove_file(expected).unwrap();
        std::fs::remove_file(unrelated).unwrap();
        std::fs::remove_dir(group).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
    #[test]
    fn a_search_hit_needs_exact_application_identity() {
        assert!(app_row("演示工具", "应用", "演示工具"));
        assert!(app_row("Demo, Desktop app", "", "demo"));
        assert!(!app_row("星海纪元FES", "文件夹", "星海纪元"));
        assert!(!app_row("星海纪元FES", "应用", "星海纪元"));
        assert!(!app_row("星海纪元", "文件夹", "星海纪元"));
        assert!(!app_row("星海纪元", "", "星海纪元"));
        assert!(!app_row("星海纪元, 应用", "文件夹", "星海纪元"));
    }
    #[test]
    fn shortcut_to_folder_or_document_is_not_an_app() {
        for path in [
            r"C:\Apps\星海纪元FES",
            r"C:\Windows\explorer.exe",
            r"C:\Apps\星海纪元.pdf",
            r"D:\Game\unins000.exe",
        ] {
            assert!(!executable_target(Path::new(path), ""));
        }
        assert!(!executable_target(
            Path::new(r"C:\Windows\System32\cmd.exe"),
            "/c script"
        ));
        assert!(executable_target(
            Path::new(r"C:\Apps\launcher.exe"),
            "--normal"
        ));
    }
    #[test]
    fn alias_match_handles_initialism_without_confusing_suffixed_apps() {
        assert!(shortcut_alias_match("VSCode", "Visual Studio Code"));
        assert!(shortcut_alias_match("VS Code", "Visual Studio Code"));
        assert!(shortcut_alias_match("vsc", "Visual Studio Code"));
        assert!(shortcut_alias_match("WeChat", "We Chat"));
        assert!(!shortcut_alias_match("Paper Boat", "Paper Boat Festival"));
        assert!(!shortcut_alias_match("星海纪元", "星海纪元启动器"));
    }
}

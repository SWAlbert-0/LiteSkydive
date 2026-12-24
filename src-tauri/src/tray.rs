use crate::win_native::{is_current_process_elevated, relaunch_as_admin};
use crate::{
    open_command_bar, open_settings_window, run_overlay_demo, toggle_command_bar, AppState,
};
use tauri::{
    image::Image,
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager,
};

pub const TRAY_ID: &str = "liteskydive-tray";

pub fn build_tray(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let state = app.state::<AppState>();
    let (active, voice_active, mode, privacy, model_name) = state.snapshot_summary();

    let elevated = is_current_process_elevated();
    let priv_badge = if elevated { " [管理员]" } else { "" };
    let status_text = if privacy {
        format!("🛡 LiteSkydive{priv_badge}（隐私遮蔽中）")
    } else if active {
        format!("▶ LiteSkydive{priv_badge}（正在操控 · {model_name}）")
    } else if voice_active {
        format!("🎤 LiteSkydive{priv_badge}（实时语音 · {model_name}）")
    } else {
        format!("● LiteSkydive{priv_badge}（待机中 · {model_name}）")
    };

    let status_item = MenuItem::with_id(app, "status_header", status_text, false, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let cmd_bar_item = MenuItem::with_id(
        app,
        "open_command_bar",
        "💬 打开指令输入框 (Alt+Space)",
        true,
        None::<&str>,
    )?;

    let mode_agent = CheckMenuItem::with_id(
        app,
        "mode_agent",
        "代理执行模式（自动操控）",
        true,
        mode == "agent",
        None::<&str>,
    )?;
    let mode_guide = CheckMenuItem::with_id(
        app,
        "mode_guide",
        "屏幕引导模式（仅高亮指路）",
        true,
        mode == "guide",
        None::<&str>,
    )?;
    let mode_submenu =
        Submenu::with_id_and_items(app, "mode_sub", "◈ 协作模式", true, &[&mode_agent, &mode_guide])?;

    let privacy_item = CheckMenuItem::with_id(
        app,
        "toggle_privacy",
        "🛡 隐私遮蔽（暂停屏幕采集）",
        true,
        privacy,
        None::<&str>,
    )?;

    let stop_item = MenuItem::with_id(
        app,
        "stop_now",
        "立即停止任务和语音",
        true,
        None::<&str>,
    )?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let settings_item = MenuItem::with_id(app, "open_settings", "⚙ 设置...", true, None::<&str>)?;
    let admin_item = MenuItem::with_id(
        app,
        "restart_admin",
        if elevated {
            "✓ 当前已为管理员权限"
        } else {
            "🛡 以管理员身份重启（可操控提权窗口）"
        },
        !elevated,
        None::<&str>,
    )?;
    let demo_item = MenuItem::with_id(
        app,
        "demo_overlay",
        "✨ 预览透明 Overlay 效果",
        true,
        None::<&str>,
    )?;
    let sep3 = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "quit_app", "✕ 退出 LiteSkydive", true, None::<&str>)?;

    let menu = Menu::with_items(
        app,
        &[
            &status_item,
            &sep1,
            &cmd_bar_item,
            &stop_item,
            &mode_submenu,
            &privacy_item,
            &sep2,
            &settings_item,
            &admin_item,
            &demo_item,
            &sep3,
            &quit_item,
        ],
    )?;

    if let Some(existing) = app.tray_by_id(TRAY_ID) {
        let _ = existing.set_menu(Some(menu));
        let icon = load_status_icon(active || voice_active, privacy);
        let _ = existing.set_icon(Some(icon));
        return Ok(());
    }

    let icon = load_status_icon(active || voice_active, privacy);
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        .tooltip("LiteSkydive — 左键打开任务输入框 / 右键打开菜单")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open_command_bar" => {
                open_command_bar(app);
            }
            "mode_agent" => {
                app.state::<AppState>().set_mode(app, "agent");
            }
            "mode_guide" => {
                app.state::<AppState>().set_mode(app, "guide");
            }
            "stop_now" => crate::trigger_emergency_stop(app, "托盘停止"),
            "toggle_privacy" => {
                app.state::<AppState>().toggle_privacy(app);
            }
            "open_settings" => {
                open_settings_window(app);
            }
            "restart_admin" => {
                if relaunch_as_admin().is_ok() {
                    app.exit(0);
                }
            }
            "demo_overlay" => {
                let app_handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = run_overlay_demo(app_handle).await;
                });
            }
            "quit_app" => {
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_command_bar(tray.app_handle());
            }
        })
        .build(app)?;

    Ok(())
}

fn load_status_icon(active: bool, privacy: bool) -> Image<'static> {
    let bytes: &'static [u8] = if privacy {
        include_bytes!("../icons/tray-paused.png")
    } else if active {
        include_bytes!("../icons/tray-active.png")
    } else {
        include_bytes!("../icons/32x32.png")
    };
    Image::from_bytes(bytes).expect("embedded tray icon PNG must be valid")
}

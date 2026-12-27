#![cfg_attr(
    any(not(debug_assertions), feature = "desktop-bench"),
    windows_subsystem = "windows"
)]

#[cfg(all(windows, feature = "desktop-bench"))]
fn run_board() -> Result<(), Box<dyn std::error::Error>> {
    use std::{env, fs, os::windows::process::CommandExt, process::Command};

    // Use the same executable as the agent so the fixture inherits its integrity level.
    let root = env::current_exe()?
        .parent()
        .ok_or("missing parent")?
        .to_owned();
    let dir = fs::canonicalize(env::var_os("LS_BENCH_RUN").ok_or("missing run")?)?;
    let runs = fs::canonicalize(root.join("runs"))?;
    if dir.parent().and_then(|p| p.parent()) != Some(runs.as_path())
        || !dir.is_dir()
        || fs::read_dir(&dir)?.next().is_some()
    {
        return Err("expected a new run under runs".into());
    }
    let case = env::var("LS_BENCH_CASE")?;
    if !matches!(
        case.as_str(),
        "direct" | "switch" | "animated" | "delay" | "modal" | "sequence"
    ) {
        return Err("invalid case".into());
    }
    let seed = env::var("LS_BENCH_SEED")?.parse::<u32>()?;
    let shell = env::var_os("LS_BENCH_SHELL").ok_or("missing shell")?;
    let status = Command::new(shell)
        .args(["-NoLogo", "-NoProfile", "-STA", "-File"])
        .arg(root.join("Board.ps1"))
        .arg("-Run")
        .arg(env::var_os("LS_BENCH_RUN").unwrap())
        .arg("-Scenario")
        .arg(case)
        .arg("-Seed")
        .arg(seed.to_string())
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .status()?;
    if !status.success() {
        return Err("board exited unsuccessfully".into());
    }
    Ok(())
}

fn main() {
    #[cfg(all(windows, feature = "desktop-bench"))]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--bench-board")) {
        if let Err(err) = run_board() {
            eprintln!("{err}");
            std::process::exit(9);
        }
        return;
    }
    liteskydive_lib::run()
}

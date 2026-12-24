"""Windows-only native input smoke test. Requires Python 3.11+, Tk and Playwright.

Run with --simulate for two synthetic Esc presses, or --manual to press them
on a keyboard. The only click target is the test window. No task, API key,
model, microphone, screen capture or existing WebView profile is used.
"""

import argparse
import ctypes as ct
from ctypes import wintypes as wt
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def target(journal):
    import tkinter as tk

    win = tk.Tk()
    win.title("Desktop input test")
    win.geometry("640x320+180+190")
    win.attributes("-topmost", True)
    win.resizable(False, False)
    label = tk.Label(win, text="Input test · Press Esc twice when prompted", font=("Segoe UI", 15))
    label.pack(pady=25)
    button = tk.Button(win, text="Test click", font=("Segoe UI", 14), width=22, height=3)
    button.pack(pady=10)
    with journal.open("x", encoding="utf-8") as log:
        def record(kind, **fields):
            print(json.dumps(dict(kind=kind, tick=time.monotonic_ns(), **fields)), file=log, flush=True)

        win.bind("<Escape>", lambda _: record("esc"))
        button.bind("<ButtonPress-1>", lambda _: record("down"))
        button.bind("<ButtonRelease-1>", lambda _: record("up"))
        button.configure(command=lambda: (record("activate"), button.configure(text="Received")))
        win.after(45000, win.destroy)
        win.update()
        win.focus_force()
        win.update()
        record("ready", x=button.winfo_rootx() + button.winfo_width() // 2,
               y=button.winfo_rooty() + button.winfo_height() // 2,
               focus_x=label.winfo_rootx() + 8, focus_y=label.winfo_rooty() + 8)
        win.mainloop()


def wait_until(predicate, timeout=5):
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        result = predicate()
        if result:
            return result
        time.sleep(0.025)
    raise TimeoutError("Test window, callback or WebView was not ready in time")


def smoke(exe, manual, folder, report, hold_ms):
    from playwright.sync_api import sync_playwright

    user = ct.WinDLL("user32", use_last_error=True)
    user.GetForegroundWindow.restype = wt.HWND
    user.GetWindowThreadProcessId.argtypes = [wt.HWND, ct.POINTER(wt.DWORD)]
    user.WindowFromPoint.argtypes = [wt.POINT]
    user.WindowFromPoint.restype = wt.HWND
    user.GetAsyncKeyState.restype = wt.SHORT
    profile = folder / "webview"
    roaming = folder / "roaming"
    local = folder / "local"
    for part in (profile, roaming / "LiteSkydive", local):
        part.mkdir(parents=True)
    env = dict(os.environ, APPDATA=str(roaming), LOCALAPPDATA=str(local),
               WEBVIEW2_USER_DATA_FOLDER=str(profile),
               WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS="--remote-debugging-port=0 "
               "--remote-debugging-address=127.0.0.1 --disable-background-networking --no-first-run")
    children = []
    journal = folder / "events.jsonl"

    def start(args):
        child = subprocess.Popen(args, cwd=folder, env=env, stdin=subprocess.DEVNULL)
        children.append(child)
        return child

    def events():
        if not journal.exists():
            return []
        lines = journal.read_text(encoding="utf-8").splitlines(keepends=True)
        return [json.loads(line) for line in lines if line.endswith("\n")]

    def owner(hwnd):
        pid = wt.DWORD()
        user.GetWindowThreadProcessId(hwnd, ct.byref(pid))
        return pid.value

    def guard(point=None, require_focus=True):
        if app.poll() is not None or board.poll() is not None:
            raise RuntimeError("A test process exited")
        if require_focus and owner(user.GetForegroundWindow()) != board.pid:
            raise RuntimeError("Test window lost focus")
        if point and owner(user.WindowFromPoint(wt.POINT(*point))) != board.pid:
            raise RuntimeError("Test target is obscured")
        if any(user.GetAsyncKeyState(key) & 0x8000 for key in (1, 2, 16, 17, 18, 91, 92)):
            raise RuntimeError("Release modifier keys and mouse buttons first")

    try:
        app = start([str(exe)])

        def port_file():
            if app.poll() is not None:
                report["startup_exit"] = app.returncode
                if app.returncode == 0:
                    raise RuntimeError("Isolated instance exited. Check for an existing instance first.")
                raise RuntimeError(f"Isolated app startup failed with exit code {app.returncode}")
            return next((f for f in profile.rglob("DevToolsActivePort") if f.stat().st_size), None)

        port = int(wait_until(port_file, 15).read_text().splitlines()[0])
        with sync_playwright() as pw:
            browser = pw.chromium.connect_over_cdp(f"http://127.0.0.1:{port}", timeout=7000)
            session = browser.new_browser_cdp_session()

            def find_pill():
                session.send("Browser.getVersion")
                return next((p for ctx in browser.contexts for p in ctx.pages
                             if p.url in ("http://tauri.localhost/pill.html", "https://tauri.localhost/pill.html",
                                          "tauri://localhost/pill.html")), None)

            pill = wait_until(find_pill, 8)
            pill.get_by_role("textbox").wait_for(timeout=5000)

            def invoke(command, **args):
                return pill.evaluate("([cmd,args])=>window.__TAURI_INTERNALS__.invoke(cmd,args)", [command, args])

            def runtime():
                return invoke("get_runtime_state")

            def hooks():
                return invoke("get_hook_status")

            report["restricted"] = runtime()["restrictedInput"]
            report["initial"] = hooks()
            if manual:
                print("Focus the test window. Wait for the prompt before pressing Esc.", flush=True)
            board = start([sys.executable, "-I", str(Path(__file__).resolve()), "--target", str(journal)])
            ready = wait_until(events)[0]
            point = ready["x"], ready["y"]
            if owner(user.GetForegroundWindow()) != board.pid and not manual:
                # Activate only the inert label. Never send a blind click at the button.
                pos = ready["focus_x"], ready["focus_y"]
                guard(pos, require_focus=False)
                if not user.SetCursorPos(*pos):
                    raise RuntimeError("Cannot focus test window")
                actual = wt.POINT()
                guard(pos, require_focus=False)
                if not user.GetCursorPos(ct.byref(actual)) or (actual.x, actual.y) != pos:
                    raise RuntimeError("Pointer moved while activating test window")
                user.mouse_event(2, 0, 0, 0, 0)
                user.mouse_event(4, 0, 0, 0, 0)
            wait_until(lambda: owner(user.GetForegroundWindow()) == board.pid)
            guard(point)
            invoke("trigger_demo_confirmation")
            if not runtime()["pendingConfirmation"]:
                raise RuntimeError("Demo confirmation did not open")
            if manual:
                print("Press Esc twice in the test window now.", flush=True)
                wait_until(lambda: sum(r["kind"] == "esc" for r in events()) >= 2, 15)
            else:
                report["hold_ms"] = hold_ms
                time.sleep(0.1)
                for index in range(2):
                    guard(point)
                    user.keybd_event(27, 1, 0, 0)
                    try:
                        if hold_ms:
                            time.sleep(hold_ms / 1000)
                    finally:
                        user.keybd_event(27, 1, 2, 0)
                    if not index:
                        time.sleep(0.09)
                        report["single_preserved"] = bool(runtime()["pendingConfirmation"])
            start_tick = time.monotonic()
            while runtime()["pendingConfirmation"] and time.monotonic() - start_tick < 1:
                time.sleep(0.015)
            state = runtime()
            report["esc_received"] = sum(r["kind"] == "esc" for r in events())
            report["after_esc"] = hooks()
            report["esc_stop"] = not state["pendingConfirmation"] and "Esc" in state["statusMessage"]
            if not report["esc_stop"]:
                invoke("emergency_stop", reason="Test cleanup")
            report["confirmation_cleared"] = not runtime()["pendingConfirmation"]
            guard(point)
            try:
                invoke("test_send_input", action="move", x=point[0], y=point[1])
                pos = wt.POINT()
                report["moved"] = bool(user.GetCursorPos(ct.byref(pos))) and max(
                    abs(pos.x - point[0]), abs(pos.y - point[1])) <= 3
                if report["moved"] and report["esc_stop"]:
                    guard(point)
                    invoke("test_send_input", action="click", x=point[0], y=point[1])
                    time.sleep(0.25)
            except Exception as err:
                report["input_error"] = "integrity" if "权限更高" in str(err) else "unverified"
            report["button_events"] = [r["kind"] for r in events() if r["kind"] in {"down", "up", "activate"}]
            report["final"] = hooks()
            board.terminate()
            board.wait(timeout=5)
            # Exercise the WebView's own handler separately. CDP key events do
            # not pass through the system keyboard hook.
            invoke("trigger_demo_confirmation")
            generation = runtime()["stopGeneration"]
            pill.get_by_text("高危操作确认：发送邮件", exact=False).first.wait_for(timeout=3500)
            pill.keyboard.press("Escape")
            pill.wait_for_timeout(90)
            report["local_single_preserved"] = bool(runtime()["pendingConfirmation"])
            pill.keyboard.press("Escape")
            pill.wait_for_timeout(250)
            report["local_esc_stop"] = not runtime()["pendingConfirmation"] and "窗口内双击 Esc" in runtime()["statusMessage"]
            invoke("trigger_demo_confirmation")
            invoke("window_escape_stop", generation=generation)
            report["stale_stop_ignored"] = bool(runtime()["pendingConfirmation"])
            invoke("emergency_stop", reason="Test cleanup")
            config = invoke("get_config")
            if any(p.get("apiKey") for p in config["providers"]) or config.get("apiKey"):
                raise RuntimeError("Unexpected credentials in test profile")
            config["doubleEscEmergencyStop"] = False
            invoke("save_config", newConfig=config)
            invoke("trigger_demo_confirmation")
            pill.wait_for_timeout(150)
            pill.keyboard.press("Escape")
            pill.keyboard.press("Escape")
            pill.wait_for_timeout(150)
            report["disabled_preserved"] = bool(runtime()["pendingConfirmation"])
            invoke("emergency_stop", reason="Test cleanup")
            report["passed"] = bool(report["disabled_preserved"] and report["local_esc_stop"] and report["local_single_preserved"]
                                    and report["stale_stop_ignored"] and report["esc_stop"] and report.get("single_preserved", True)
                                    and report["esc_received"] == 2 and report.get("moved")
                                    and report["button_events"] == ["down", "up", "activate"]
                                    and not report.get("input_error"))
    finally:
        for proc in children:
            if proc.poll() is None:
                proc.terminate()
                proc.wait(timeout=5)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--simulate", action="store_true")
    mode.add_argument("--manual", action="store_true", help="Press Esc yourself in the test window")
    mode.add_argument("--target", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("--hold-ms", type=int, default=55, help="Simulated Esc duration (0–150 ms)")
    parser.add_argument("--exe", type=Path)
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("Windows only")
    ct.windll.user32.SetProcessDPIAware()
    if args.target:
        return target(args.target)
    if not args.exe or not args.exe.is_file():
        parser.error("Pass --exe with the candidate executable")
    if args.out and args.out.exists():
        parser.error("Choose a new output file")
    report = {"sha256": hashlib.sha256(args.exe.read_bytes()).hexdigest(),
              "esc_source": "manual" if args.manual else "simulated", "passed": False}
    # Keep the isolated WebView2 profile on the same local volume as the build.
    scratch = Path(__file__).resolve().parents[1] / "src-tauri" / "target"
    scratch.mkdir(exist_ok=True)
    try:
        with tempfile.TemporaryDirectory(dir=scratch, prefix="desktop-input-", ignore_cleanup_errors=True) as d:
            if not 0 <= args.hold_ms <= 150:
                parser.error("--hold-ms must be between 0 and 150")
            smoke(args.exe.resolve(), args.manual, Path(d), report, args.hold_ms)
    finally:
        result = json.dumps(report, indent=2)
        print(result)
        if args.out:
            with args.out.open("x", encoding="utf-8") as output:
                output.write(result + "\n")
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())

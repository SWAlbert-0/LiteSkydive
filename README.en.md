<div align="center">

<img src="src-tauri/icons/128x128.png" width="80" height="80" alt="LiteSkydive" />

# LiteSkydive

**An open-source Windows recreation of OpenAI Skydive**  
Built with Rust, Tauri v2, and React 19 — bringing Skydive-style real-time screen perception and low-latency desktop control to Windows via DXGI streaming, offline WinRT OCR, and multimodal LLMs.

[简体中文](README.md) | **English**

[![Platform](https://img.shields.io/badge/Windows-10%20%2F%2011-0078D4?style=flat-square&logo=windows)](docs/QUICKSTART.md)
[![Rust](https://img.shields.io/badge/Rust-Tauri%20v2-DEA584?style=flat-square&logo=rust)](docs/ARCHITECTURE.md)
[![React](https://img.shields.io/badge/React-19%20%2B%20TS-61DAFB?style=flat-square&logo=react)](src/)
[![Version](https://img.shields.io/badge/Version-v0.1.0--alpha-F59E0B?style=flat-square)](#status--roadmap)
[![License](https://img.shields.io/badge/License-MIT-10B981?style=flat-square)](LICENSE)

[Features](#features) · [Architecture](#architecture--workflow) · [Screenshots](#screenshots) · [Providers](#supported-providers) · [Quick Start](#quick-start) · [Safety](#safety)

</div>

---

<div align="center">
  <img src="assets/ls-demo-real.gif" alt="LiteSkydive real Windows screen recording: live desktop control and mid-task steering" width="880" />
  <br />
  <sub>Real Windows capture: type a task in the top bar → click into <code>docs/ARCHITECTURE.md</code> → <b>type mid-task to auto-pause</b> → redirect live to <code>Issues</code></sub>
</div>

---

## Features

- **Fast DXGI Screen Streaming**: Background frame capture via `D3D11 + IDXGIOutputDuplication` with multi-monitor negative-offset support, unified DXGI/GDI box downsampling for consistent static-screen OCR, automatic UAC/fullscreen recovery, and idle resource release.
- **Offline WinRT OCR & UIA**: Dedicated `Windows.Media.Ocr` worker thread extracts screen text and normalized coordinates locally with latest-frame draining and deadline skipping to prevent queue pileups on dense IDE screens, paired with Win32 UIA control discovery and corner HUD OCR fallback when the cursor is restricted.
- **Realtime and HTTP execution**. Realtime uses a persistent WebSocket and waits for `session.updated` before sending task data. Choose HTTP mode for a vision model without Realtime support. A failed proxy connection stops initialization.
- **Mix & Match Multiple LLM Providers**: Credentials stay strictly local on your machine. Assign different providers to the Realtime stream, Vision consultant/check, and Planning roles, and fetch live model lists with one click (supports OpenAI-compatible gateways and local models, with more providers planned).
- **Layered Playbooks & Self-Healing Workflows**: Per-app playbooks (`playbooks.json`) store verified guides, aliases, and non-host process anchors with automatic demotion/quarantine on repeated failures. Standalone cross-app workflows (`workflows.json`) are asynchronously distilled by a background trajectory curator with step-level drift detection and self-healing (failures append caveats only, never poisoning verified steps).
- **Minimal Floating UI & Usage Tracking**: Top floating command bar for input and live steering, click-through transparent overlay for cursor ripples and captions, plus built-in token and estimated cost dashboards.

---

## Architecture & Workflow

### Architecture

<div align="center">
  <img src="assets/ls-arch-en.jpg" alt="LiteSkydive Architecture" width="880" />
</div>

LiteSkydive splits the pipeline into three clean parts: **Screen Input** (DXGI stream, local WinRT OCR, Win32 UIA), **Model Routing** (realtime stream, vision check, local playbooks across multiple providers), and **Checks & Input** (target/frame verification, smooth Win32 input with automatic key release, and user override).

### How a Task Runs

<div align="center">
  <img src="assets/ls-flow-en.jpg" alt="How LiteSkydive Runs a Task" width="880" />
</div>

> For detailed module maps and offline evaluation scripts, see **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)** (Chinese).

---

## Screenshots

Captured directly from the real LiteSkydive frontend (desensitized demo data). Supports both light and dark themes and stays quietly in the system tray when closed.

<table>
  <tr>
    <td width="50%" align="center">
      <img src="assets/ls-ui-pill.png" alt="Floating Command Pill States" />
      <br />
      <b>Floating Command Pill (4 States)</b><br />
      <sub>Idle, active execution, amber typing pause lock, and high-risk confirmation card</sub>
    </td>
    <td width="50%" align="center">
      <img src="assets/ls-ui-providers.png" alt="LLM Providers Vault" />
      <br />
      <b>Multi-Provider Credential Vault</b><br />
      <sub>Manage multiple providers locally with one-click connectivity test &amp; model list sync</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <img src="assets/ls-ui-routing.png" alt="3-Role Cross-Provider Mix and Match" />
      <br />
      <b>3-Role Mix &amp; Match Routing</b><br />
      <sub>Assign different providers and models to Realtime, Vision Check, and Planning</sub>
    </td>
    <td width="50%" align="center">
      <img src="assets/ls-ui-usage.png" alt="Token Usage and Cost Dashboard" />
      <br />
      <b>Token &amp; Cost Dashboard</b><br />
      <sub>Track daily/total tokens, per-model breakdown, and recent task costs locally</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <img src="assets/ls-ui-playbooks.png" alt="Per-App Playbooks and Self-Healing Workflows" />
      <br />
      <b>Playbooks &amp; Self-Healing Workflows</b><br />
      <sub>Manage per-app guides alongside auto-distilled cross-app workflows, versions, and caveats</sub>
    </td>
    <td width="50%" align="center">
      <img src="assets/ls-ui-capture-dark.png" alt="Screen and Performance Settings in Dark Mode" />
      <br />
      <b>Capture &amp; Performance (Dark Theme)</b><br />
      <sub>Configure capture width, idle/active FPS, overlay exclusion, and self-test</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <img src="assets/ls-ui-overlay.png" alt="Overlay Appearance Settings" />
      <br />
      <b>Overlay Appearance</b><br />
      <sub>Customize AI pointer color, opacity, screen edge indicator, and live captions</sub>
    </td>
    <td width="50%" align="center">
      <img src="assets/ls-ui-safety.png" alt="Safety and Privacy Settings" />
      <br />
      <b>Safety &amp; Privacy</b><br />
      <sub>High-risk confirmation toggles, one-click admin relaunch, and privacy blacklist</sub>
    </td>
  </tr>
</table>

---

## Supported Providers

These are the roles available in the app’s presets. Support depends on the selected model, endpoint and account permissions.

| Provider | Realtime WS | Vision Check | Planning | Notes |
| :--- | :---: | :---: | :---: | :--- |
| **Alibaba Cloud Bailian (DashScope)** | ✅ | ✅ | ✅ | Configure the Realtime model and WS host separately |
| **OpenAI** | ✅ | ✅ | ✅ | Realtime uses `api.openai.com`. A custom HTTP base URL applies only to HTTP requests. |
| **MiniMax** | — | ✅ | ✅ | Multimodal vision check &amp; planning |
| **Volcengine Ark (Doubao / UI-TARS)** | — | ✅ | ✅ | GUI grounding vision models |
| **Zhipu AI (GLM)** | — | ✅ | ✅ | `GLM-V` vision and text models |
| **DeepSeek** | — | — | ✅ | Fast, low-cost planning and route distillation |
| **Moonshot (Kimi)** | — | ✅ | ✅ | Vision and long-context planning |
| **Local Ollama** | — | ✅ | ✅ | Zero cloud cost with local vision/text models |

---

## Quick Start

### Prerequisites (Windows 10 / 11)

- **Rust** (`stable`, `x86_64-pc-windows-msvc`)
- **Visual Studio Build Tools 2022** (Desktop development with C++ & Windows 10/11 SDK)
- **Node.js 20+** and **pnpm**

### Build & Run

```powershell
git clone https://github.com/SWAlbert-0/LiteSkydive.git
cd LiteSkydive
pnpm install --frozen-lockfile
pnpm build
cargo build --locked --manifest-path src-tauri/Cargo.toml --release --features custom-protocol
```

Launch `src-tauri/target/release/liteskydive.exe`. Open **Settings → Model & API** from the tray, choose the execution engine and configure its model. Fetching the model list only checks the provider’s listing endpoint. See the [Windows setup guide](docs/QUICKSTART.md) for configuration and emergency-stop checks.

---

## Safety

- **Type-to-Pause & Voice Live Steering**: Typing in the floating bar or speaking (`speech_started`) pauses execution and discards stale pending actions before steering the running task; optional physical mouse takeover is available in Settings.
- **Emergency Stop**: Dedicated stop controls in both the floating bar and system tray, with RAII input guards releasing held keys and mouse buttons on cancellation. Restricted desktops may block global Esc events — verify double-Esc stop before relying on automatic control.
- **Target & Screen-Diff Checks**: Verifies active window, task revision, scroll state, and frame changes before clicking to avoid stale actions or popup misclicks.
- **Indirect Prompt-Injection Defense**: Isolates untrusted on-screen content from user instructions and enforces a deterministic client-side guard that forces confirmation on unsolicited terminal/shell payloads, `Win+R`, or hijacked external URLs/apps.
- **High-Risk Confirmation & Active Privacy Blacklist**: Optional prompts cover sending messages, deletion, payments, and terminal commands; both the tray Privacy Shield and the configurable window/process blacklist actively block screen capture, voice frame pushes, and input dispatch when matched.
- **Single-Instance & Isolated WebView2 Profiles**: Built-in single-instance mutex and separate standard/admin WebView2 folders prevent `0x800700AA` profile lock errors during elevation restarts. The desktop app stores its settings, logs, playbooks and workflows in `%APPDATA%\LiteSkydive\`.

---

## Status & Roadmap

**v0.1.0-alpha · Developer preview.** The repository includes offline Realtime simulations, frame replays and a [12-case evidence analysis tool](scripts/Bench-LiteSkydive.md). Published desktop and multi-monitor results, voice echo cancellation, multi-step guidance and signed installers remain on the roadmap.

---

## Contributing & License

Issues and Pull Requests are welcome. Once dependencies are cached, use `pnpm check` for local changes and `pnpm check:all` before a PR. The Rust suite includes both built-in frame replays. `pnpm check:release` also checks the production Rust configuration. Screen capture, desktop input and cloud calls remain separate, explicit steps.

Licensed under the **[MIT License](LICENSE)**.

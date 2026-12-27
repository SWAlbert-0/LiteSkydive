<div align="center">

<img src="src-tauri/icons/128x128.png" width="80" height="80" alt="LiteSkydive" />

# LiteSkydive

**OpenAI Skydive 的开源 Windows 复刻实现**  
基于 Rust + Tauri v2 + React 19，用 DXGI 实时采帧、离线 WinRT OCR 和多模态大模型，在 Windows 上实现类似 Skydive 的实时看屏与低延迟桌面操控体验。

**简体中文** | [English](README.en.md)

[![Platform](https://img.shields.io/badge/Windows-10%20%2F%2011-0078D4?style=flat-square&logo=windows)](docs/QUICKSTART.md)
[![Rust](https://img.shields.io/badge/Rust-Tauri%20v2-DEA584?style=flat-square&logo=rust)](docs/ARCHITECTURE.md)
[![React](https://img.shields.io/badge/React-19%20%2B%20TS-61DAFB?style=flat-square&logo=react)](src/)
[![Version](https://img.shields.io/badge/Version-v0.1.0--alpha-F59E0B?style=flat-square)](#当前进度与计划)
[![License](https://img.shields.io/badge/License-MIT-10B981?style=flat-square)](LICENSE)

[主要功能](#主要功能) · [架构与流程](#架构与流程) · [界面预览](#界面预览) · [支持的模型](#支持的模型服务商) · [快速开始](#快速开始) · [安全机制](#安全机制)

</div>

---

<div align="center">
  <img src="assets/ls-demo-real.gif" alt="LiteSkydive Windows 实机录屏：实时看屏操作与打字纠偏" width="880" />
  <br />
  <sub>Windows 实机录屏：顶部悬浮条输入任务 → 自动点击打开 <code>docs/ARCHITECTURE.md</code> → <b>执行中打字即刻触发暂停锁</b> → 实时改道打开 <code>Issues</code></sub>
</div>

---

## 主要功能

- **低延迟屏幕采集**：通过 Windows `D3D11 + IDXGIOutputDuplication` 后台采帧，支持多显示器与负坐标虚拟桌面、UAC / 全屏切换自动重连，DXGI 与 GDI 使用相同的缩图算法减少识别差异，空闲时自动释放采集资源。
- **离线 OCR 与控件识别**：内置本机 `Windows.Media.Ocr` 独立线程提取画面文字和归一化坐标，采用最新帧排空与过期跳过机制消除密集界面的队列积压；配合 Win32 UIA 获取窗口状态、重名控件和快捷键信息，光标受限场景自动切换角落 HUD OCR。
- **实时与 HTTP 两种执行模式**。实时连接收到 `session.updated` 后才发送任务数据。不支持 Realtime 的视觉模型可选 HTTP 模式。代理建连失败时会停止初始化。
- **多家模型服务商自由搭配**：凭据全部保存在本机用户目录，实时流、视觉顾问/复核、任务规划三个角色可跨服务商自由组合，并支持一键拉取账号下的可用模型列表（支持 OpenAI 兼容接口与本地模型，后续持续扩展）。
- **分层应用记忆与自愈工作流**：单应用记忆（`playbooks.json`）记录经核实的操作指南、中英文别名与非宿主进程锚点，支持连续失败自动降权/熔断；跨应用工作流（`workflows.json`）支持后台反思器从轨迹自动沉淀复用步骤、执行期步级漂移检测与界面改版自愈（失败仅追加避坑提示，绝不覆写已验证步骤），可在设置界面统一查看、编辑或删除。
- **透明悬浮条与费用统计**：顶部极简悬浮条负责输入和状态提示，全屏透明穿透层负责绘制光标波纹和字幕；内置 Token 与估算费用统计面板。

---

## 架构与流程

### 系统架构

<div align="center">
  <img src="assets/ls-arch-zh.jpg" alt="LiteSkydive 系统架构" width="880" />
</div>

整体分为三部分：左侧负责通过 DXGI、离线 OCR 和 Win32 UIA 采集画面与窗口信息；中间按角色调度实时模型、视觉复核模型以及本地应用记忆；右侧在真正发键鼠前校验目标与画面是否过期，并保证用户随时可以打断。

### 任务执行流程

<div align="center">
  <img src="assets/ls-flow-zh.jpg" alt="LiteSkydive 任务执行流程" width="880" />
</div>

> 模块职责、目录结构和离线评测脚本说明见 **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)**。

---

## 界面预览

以下截图均由项目真实前端界面脱敏渲染，支持浅色与暗色主题切换，关闭设置窗口后自动驻留系统托盘。

<table>
  <tr>
    <td width="50%" align="center">
      <img src="assets/ls-ui-pill.png" alt="悬浮指令条多状态" />
      <br />
      <b>悬浮指令条（多状态）</b><br />
      <sub>待机、执行中、打字自动暂停（琥珀色边框）与高危操作二次确认</sub>
    </td>
    <td width="50%" align="center">
      <img src="assets/ls-ui-providers.png" alt="多家模型服务商凭据库" />
      <br />
      <b>模型服务商凭据库</b><br />
      <sub>独立管理多家服务商 API Key，支持连通测试并自动拉取可用模型</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <img src="assets/ls-ui-routing.png" alt="三角色模型自由混搭" />
      <br />
      <b>三角色跨服务商混搭</b><br />
      <sub>实时视频流、视觉复核、任务规划分别指定不同服务商与模型</sub>
    </td>
    <td width="50%" align="center">
      <img src="assets/ls-ui-usage.png" alt="用量与估算费用统计" />
      <br />
      <b>用量与费用统计</b><br />
      <sub>按今日、累计、分模型与最近任务维度追踪 Token 与参考费用</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <img src="assets/ls-ui-playbooks.png" alt="应用记忆与工作流管理" />
      <br />
      <b>应用记忆与自愈工作流</b><br />
      <sub>分段管理单应用操作卡与自动沉淀的跨应用工作流、版本及避坑提示</sub>
    </td>
    <td width="50%" align="center">
      <img src="assets/ls-ui-capture-dark.png" alt="屏幕与性能设置（暗色主题）" />
      <br />
      <b>屏幕与性能（暗色主题）</b><br />
      <sub>自定义缩放宽度、待机/活跃帧率、隐藏悬浮层自身及本地自检</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <img src="assets/ls-ui-overlay.png" alt="悬浮层外观设置" />
      <br />
      <b>悬浮层外观</b><br />
      <sub>自定义 AI 指针颜色、不透明度、屏幕边缘提示线与操作字幕</sub>
    </td>
    <td width="50%" align="center">
      <img src="assets/ls-ui-safety.png" alt="安全与隐私设置" />
      <br />
      <b>安全与隐私</b><br />
      <sub>高危动作二次确认开关、一键管理员重启与隐私窗口黑名单</sub>
    </td>
  </tr>
</table>

---

## 支持的模型服务商

下表列出应用中的预设用途。可用能力取决于所选模型、服务端点和账户权限。

| 服务商 | 实时流（Realtime WS） | 视觉复核 | 任务规划 | 说明 |
| :--- | :---: | :---: | :---: | :--- |
| **阿里云百炼 (DashScope)** | ✅ | ✅ | ✅ | 实时模型和 WS 主机在设置中单独指定 |
| **OpenAI** | ✅ | ✅ | ✅ | 实时模式连接 `api.openai.com`。自定义 HTTP 兼容地址仅用于 HTTP 路径。 |
| **MiniMax** | — | ✅ | ✅ | 可用于视觉复核与规划 |
| **火山引擎方舟 (豆包 / UI-TARS)** | — | ✅ | ✅ | 支持 GUI 视觉定位模型 |
| **智谱清言 (GLM)** | — | ✅ | ✅ | 支持 `GLM-V` 视觉与文本模型 |
| **DeepSeek** | — | — | ✅ | 高性价比任务规划与步骤整理 |
| **月之暗面 (Kimi)** | — | ✅ | ✅ | 支持视觉与长上下文规划 |
| **本地 Ollama** | — | ✅ | ✅ | 零云端费用接入本机视觉或推理模型 |

---

## 快速开始

### 环境要求（Windows 10 / 11）

- **Rust**（`stable`, `x86_64-pc-windows-msvc`）
- **Visual Studio Build Tools 2022**（含 C++ 桌面开发与 Windows 10/11 SDK）
- **Node.js 20+** 与 **pnpm**

### 构建与运行

```powershell
git clone https://github.com/SWAlbert-0/LiteSkydive.git
cd LiteSkydive
pnpm install --frozen-lockfile
pnpm build
cargo build --locked --manifest-path src-tauri/Cargo.toml --release --features custom-protocol
```

启动 `src-tauri/target/release/liteskydive.exe`，从托盘打开 **设置 → 模型与接口**，选择主执行引擎并配置对应角色。拉取模型列表只能验证列表接口。首次使用请按[快速上手指南](docs/QUICKSTART.md)验证急停。

---

## 安全机制

- **打字与语音实时纠偏**：任务进行中直接在悬浮条打字，或语音检测到 `speech_started` 时，会立刻暂停执行并丢弃旧动作，按回车或口头补充指令后沿用最新要求继续；也支持在设置中开启可选的「移动鼠标接管」。
- **紧急停止**：指令条和托盘均提供停止按钮，长按、拖拽和组合键配备 RAII 释放守卫。受限桌面下全局双击 `Esc` 可能无法送达，首次自动操作前请按[快速上手指南](docs/QUICKSTART.md)验证急停。
- **画面变化与目标校验**：点击前检查窗口焦点、任务修订号、滚动状态和画面帧差，阻止过期响应或突发弹窗导致的误点击。
- **间接提示词注入防御**：在快脑/慢脑系统提示中隔离“用户指令”与“屏幕不可信内容”，并通过客户端确定性门控拦截未授权的终端/脚本载荷、`Win+R` 及疑似劫持外链/应用启动（强制弹人工确认）。
- **高危确认与隐私黑名单**：发送消息、删除文件、支付和终端命令可启用二次确认；托盘「隐私遮蔽」与**隐私窗口黑名单**（按窗口标题与进程名匹配，默认覆盖密码管理器与网银）会在采帧、语音推帧与动作下发前主动拦截，避免敏感画面上传。
- **单实例与目录隔离**：内置单实例互斥锁，普通权限和管理员权限自动使用独立的 WebView2 数据目录，避免提权重启冲突；日常版的配置、日志、应用记忆与工作流保存在 `%APPDATA%\LiteSkydive\`。

---

## 当前进度与计划

**v0.1.0-alpha 预览版**。仓库提供离线 Realtime 模拟、帧差回放和 [12 项用例的日志与证据分析工具](scripts/Bench-LiteSkydive.md)。后续计划包括公开实机与多屏评测结果、语音回声消除、引导模式多步标注和签名安装包。

---

## 参与贡献 & License

欢迎提交 Issue 或 Pull Request。依赖准备好后，日常修改运行 `pnpm check`，提交前运行 `pnpm check:all`。两组内置帧差回放随 Rust 测试执行。真实采屏、键鼠、在线模型需单独验证，详见[分层测试说明](docs/ARCHITECTURE.md#5-离线评测与回归工具)。

本项目采用 **[MIT License](LICENSE)** 开源。

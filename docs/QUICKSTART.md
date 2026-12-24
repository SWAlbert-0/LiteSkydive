# LiteSkydive 快速上手指南（Windows 10 / 11）

本指南帮助你在 5 分钟内完成 LiteSkydive 的本地构建、模型配置与首次桌面任务体验。

---

## 1. 环境准备

- **操作系统**：Windows 10（2004+）或 Windows 11（64 位）
- **WebView2 Runtime**：Windows 11 默认内置，Windows 10 如缺失可安装 Microsoft Edge WebView2 Runtime
- **Rust 工具链**：`rustup` + `stable-x86_64-pc-windows-msvc`
- **C++ 编译工具**：Visual Studio Build Tools 2022（勾选「使用 C++ 的桌面开发」与 Windows 10/11 SDK）
- **前端工具链**：Node.js 20+ 与 pnpm

---

## 2. 克隆与构建

```powershell
# 1. 克隆仓库
git clone https://github.com/SWAlbert-0/LiteSkydive.git
cd LiteSkydive

# 2. 安装前端依赖并构建静态资源（dist/）
pnpm install
pnpm build

# 3. 运行 Rust 单元测试验证环境
cargo test --manifest-path src-tauri\Cargo.toml --lib

# 4. 构建独立免 Node 服务的 Release 可执行文件（必须启用 custom-protocol）
cargo build --manifest-path src-tauri\Cargo.toml --release --features custom-protocol
```

构建完成后，独立可执行文件位于：

```text
src-tauri\target\release\liteskydive.exe
```

可选：创建或刷新桌面快捷方式 `LiteSkydive.lnk`：

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\update-desktop-shortcut.ps1
```

---

## 3. 模型配置（8 家服务商自由混搭）

启动 `liteskydive.exe` 后，右键系统托盘图标 → **设置** → **模型与接口**。

LiteSkydive 支持将 3 个角色自由分配给不同服务商，所有 API Key 仅保存在本机 `%APPDATA%\LiteSkydive\config.json`：

| 角色 | 职责 | 推荐搭配示例 |
| :--- | :--- | :--- |
| **实时视频流大脑（Realtime）** | 低延迟持续看屏、流式输出操控动作 | 阿里云百炼 `qwen3.8-omni-flash-realtime`（原生 WS 实时流）或任意视觉模型（自动走 HTTP 模式） |
| **视觉定位慢大脑（Fast Eye / Supervisor）** | 关键目标独立复核、卡顿会诊破局、终态确认 | 高精度多模态视觉模型（如 Qwen 视觉系列、MiniMax、GLM-V、OpenAI GPT-4o 等） |
| **任务规划与经验总结（Deep Planner）** | 复杂任务前置操作指南与成功路径蒸馏 | 高性价比通用/推理模型（如 DeepSeek、Qwen-Max、Kimi 等） |

支持的 8 家服务商：
- **阿里云百炼（DashScope）**
- **火山引擎方舟（Doubao / UI-TARS）**
- **智谱清言（GLM）**
- **DeepSeek**
- **月之暗面（Kimi）**
- **MiniMax**
- **OpenAI / OpenRouter（及任意 OpenAI 兼容接口）**
- **本地 Ollama**

> 填入任意服务商 API Key 后点击 **测试连通性并拉取模型**，即可自动更新对应下拉菜单中的可用模型列表。

---

## 4. 首次运行与安全操作

1. **下达任务**：点击屏幕顶部居中的悬浮胶囊（或使用全局唤醒快捷键），输入自然语言指令后按回车即可开始执行。
2. **执行中随时纠偏**：任务运行期间直接在胶囊里打字，LiteSkydive 会立刻切换为**琥珀色暂停锁**并丢弃暂停前尚未发出的旧动作；输入补充要求并回车后继续执行。
3. **先验证急停**。在「设置 → 安全与隐私」打开测试弹窗，切到一个空白的测试窗口，快速按两次 `Esc`，每次按下后松开。确认卡应消失并提示已停止。若测试卡没有消失，点击「拒绝」或使用托盘的「立即停止任务和语音」，然后在「设置 → 语音与快捷键 → 读取计数」检查全局事件。任务或语音运行时，指令条也会显示红色停止按钮。受限桌面可能允许钩子注册却无法传递按键，建议先用引导模式。
4. **提权窗口操作**：如果需要操作以管理员权限运行的窗口（受 Windows UIPI 限制），可右键托盘图标选择 **以管理员身份重启**（LiteSkydive 会自动使用独立的管理员 WebView2 数据目录，互不冲突）。

---

## 5. 本机运行期数据目录

运行期数据全部保存在本机用户目录，不包含在代码仓库中：

- `%APPDATA%\LiteSkydive\config.json`：服务商 API Key、模型角色与界面偏好
- `%APPDATA%\LiteSkydive\playbooks.json`：按应用管理的操作指南与已验证路径（可在设置页编辑或删除）
- `%APPDATA%\LiteSkydive\usage_stats.json`：Token 用量与估算费用统计
- `%APPDATA%\LiteSkydive\agent.log`：完整运行日志（排障首选）
- `%LOCALAPPDATA%\com.liteskydive.desktop\webview-standard` / `webview-admin`：按权限隔离的 WebView2 缓存目录

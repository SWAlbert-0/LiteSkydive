# LiteSkydive 快速上手指南（Windows 10 / 11）

已有可执行文件可直接从第 2 节开始。首次使用先验证急停，再运行涉及桌面输入的任务。

## 1. 从源码构建

需要 64 位 Windows、WebView2 Runtime、Rust stable MSVC 工具链、Visual Studio C++ 桌面开发工具与 Windows SDK，以及 Node.js 和 pnpm。依赖安装和首次构建可能需要联网。

```powershell
git clone https://github.com/SWAlbert-0/LiteSkydive.git
cd LiteSkydive
pnpm install --frozen-lockfile
pnpm build
cargo build --locked --manifest-path src-tauri/Cargo.toml --release --features custom-protocol
```

启动 `src-tauri\target\release\liteskydive.exe`。如需创建或更新桌面快捷方式，在允许执行本地脚本的 PowerShell 中运行 `.\scripts\update-desktop-shortcut.ps1`。构建、签名和发布是三个独立步骤。

## 2. 选择执行引擎

右键托盘图标，打开 **设置 → 模型与接口**。配置服务商后点击 **测试并拉取模型**，再选择主执行引擎、各角色使用的模型并保存。模型列表可用并不保证 WebSocket、视觉输入或工具调用可用。

| 使用场景 | 设置 |
|---|---|
| 实时操控或语音 | 第一角色可选百炼或 OpenAI。百炼使用配置的 WS 主机，OpenAI 实时入口固定为 `api.openai.com`。实时操控选择「实时视频流直驱」。 |
| 仅有 HTTP 视觉模型 | 主执行引擎选「HTTP 视觉模型模式」，在第二个角色配置支持图像输入的模型。语音仍需单独配置 Realtime 角色。 |
| 目标复核和视觉定位 | 第二个角色也负责视觉复核。界面里的视觉能力检测会发送两张合成图，可能计费。 |
| 规划与反思 | 为第三个角色配置规划模型。各角色可使用不同服务商。 |

HTTP API 地址与 WS 主机分别设置。若拉取列表成功但实时连接失败，检查所选角色、WS 主机、代理和服务端鉴权。详见[连接与回退规则](ARCHITECTURE.md#realtime-连接与回退)。

## 3. 验证急停与首次任务

1. 在 **设置 → 安全与隐私** 打开测试弹窗。切到空白窗口，快速按两次 Esc，每次按下后松开。确认卡应消失并提示已停止。
2. 若没有停止，点击「拒绝」或使用托盘的「立即停止任务和语音」，到 **语音与快捷键 → 读取计数** 排查。在确认急停有效前暂停自动操作。
3. 关闭敏感窗口和通知。使用云端模型时，画面、语音或任务内容可能发送到相应服务商并产生费用。先用引导模式，在顶部胶囊输入可逆任务。
4. 任务运行中可在胶囊输入补充要求，检查是否暂停，按回车提交纠偏。操作被 Windows 权限隔离拦截时，先确认目标和程序是否处于同一普通用户权限级别。

## 4. 本机数据

日常版使用 `%APPDATA%\LiteSkydive`。其中 `config.json` 可能包含密钥，`agent.log` 可能包含任务与窗口信息。分享问题时只提供脱敏片段。

| 文件 | 用途 |
|---|---|
| `playbooks.json` | 应用指南、别名及已验证路径 |
| `workflows.json` | 跨应用流程、版本与步骤备份 |
| `usage_stats.json` | 用量和费用估算 |

WebView2 缓存位于 `%LOCALAPPDATA%\com.liteskydive.desktop` 下的 `webview-standard` 或 `webview-admin`。离线检查和手动输入验收见[验证说明](ARCHITECTURE.md#5-离线评测与回归工具)。

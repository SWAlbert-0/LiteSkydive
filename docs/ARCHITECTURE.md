# LiteSkydive 系统架构与设计说明

LiteSkydive 是一款面向 **Windows 10 / 11** 的开源实时多模态桌面操控助手，采用 **Rust + Tauri v2 + React 19 / TypeScript + Win32 / DXGI / WinRT OCR** 构建。

本文档介绍 LiteSkydive 的整体分层架构、三窗口原生 UI 模型、核心模块职责及安全门控机制，帮助贡献者快速理解代码组织并参与开发。

---

## 1. 系统架构

![LiteSkydive 系统架构](../assets/ls-arch-zh.jpg)

LiteSkydive 拆分为 **画面采集、模型调度、校验与执行** 三部分，职责边界清晰：

1. **画面采集（Screen Input）**
   - **DXGI GPU 零拷贝屏幕流**（`video_stream.rs`）：基于 `D3D11 + IDXGIOutputDuplication` 后台采帧（支持高分屏缩放至 `1280×800` 与自适应 JPEG 体积压制），处理 UAC / 全屏切换 `DXGI_ERROR_ACCESS_LOST` 自动重连，空闲时自动释放采集资源。
   - **本机离线 WinRT OCR**（`ocr_engine.rs`）：独立多线程单元缓存 `Windows.Media.Ocr::OcrEngine`，毫秒级提取屏幕文字与 `0..1000` 归一化坐标锚点，与视觉模型互补。
   - **Win32 UIA & 窗口状态**（`interaction.rs`、`win_native.rs`）：读取前台窗口身份、边界矩形、DPI、光标受限状态与无障碍控件树（自动识别重名控件与快捷键角标），并在 3D 锁视角等光标受限场景切换至角落 HUD OCR。

2. **模型调度（Model Routing）**
   - **实时流大脑（Omni-Realtime WebSocket）**（`stream_agent.rs`、`realtime.rs`）：长连接流式推帧驱动原生 Function Calling（`gui_click`、`gui_hover`、`gui_type`、`gui_hotkey`、`gui_key_hold`、`gui_drag`、`gui_scroll`、`gui_open_app`、`gui_open_launcher`、`gui_query_application`、`gui_wait`、`gui_highlight`、`gui_done`），按 5 轮静默轮转连接控制上下文体积；断连或不支持实时流时自动回退至标准 HTTP 多模态视觉循环（`agent.rs`）。
   - **视觉复核与卡顿会诊**（`vision.rs`、`playbook.rs`、`completion.rs`）：在关键操作前进行独立视觉核验，在卡顿或震荡时介入会诊破局，并在 `gui_done` 时核验任务终态证据。
   - **本地应用记忆（Playbook & Launch Memory）**（`playbook.rs`、`launch_memory.rs`）：按应用隔离存储操作指南、经核实的可复用路径与用户长期偏好，支持在设置界面查看、手工编辑与删除，不会向模型注入过期坐标对。

3. **校验与执行（Checks & Input）**
   - **候选验证与任务状态**（`selection.rs`、`task_progress.rs`、`navigation_probe.rs`、`app_launch.rs`、`windows_catalog.rs`）：将“候选发现”“只读查询”“假设验证”“输入许可”与“终态确认”分开；多对象界面禁止仅凭宣传海报盲点启动。
   - **任务隔离与画面变化校验**（`lifecycle.rs`、`observation.rs`）：按任务 ID、修订号、窗口句柄、矩形与帧差过滤过期响应和突发弹窗遮挡；滚动后自动使旧坐标失效。
   - **Win32 原生输入与按键释放**（`win_native.rs`）：二次贝塞尔曲线平滑移动光标，支持 `Alt+Click` 与受控长按/拖拽；通过 RAII 守卫确保任何取消或异常退出都不会留下按键/鼠标按住残留；支持单实例互斥锁与普通/管理员权限 WebView2 用户数据目录隔离。

---

## 2. 任务执行流程与人工接管

![LiteSkydive 任务执行流程](../assets/ls-flow-zh.jpg)

每一轮执行按「输入 → 采帧/OCR → 模型规划 → 安全校验 → 键鼠执行 → 结果确认」推进，并随时响应两种人工接管：

- **执行中打字实时纠偏（Human Live Steering）**：在悬浮指令胶囊输入补充说明的瞬间，自动激活琥珀色暂停锁、递增任务修订号并丢弃暂停前尚未执行的旧动作；发送新指令后立即按最新意图续跑。
- **双击 `Esc` 全局急停 & 物理鼠标接管**：通过底层钩子响应全局双击 `Esc`，立即终止任务并触发 RAII 键鼠释放；高危动作支持弹窗确认拦截，隐私遮蔽模式下拒绝采帧与执行。

---

## 3. 三窗口原生桌面 UI 模型

为了兼顾「零打扰悬浮交互」与「全屏视觉标注不拦截鼠标点击」，桌面端拆分为 3 个解耦的窗口/组件：

| 组件 | 前端入口 | 职责与特性 |
| :--- | :--- | :--- |
| **系统托盘（Tray）** | `src-tauri/src/tray.rs` | 常驻右下角，提供打开设置、模式切换、暂停/急停、以管理员身份重启、隐私遮蔽与退出菜单。 |
| **悬浮指令胶囊（Pill）** | `src/pill/PillApp.tsx` | 顶部居中极简透明浮窗，承接文字/语音指令输入、执行状态展示、打字实时纠偏暂停锁与原生拖拽。 |
| **全屏透明标注层（Overlay）** | `src/overlay/OverlayApp.tsx` | 无边框、置顶、全屏鼠标穿透（`WS_EX_TRANSPARENT`）且默认从截屏采集排除，用于渲染光标波纹、高亮框与实时字幕。 |
| **设置与监控中心（Settings）** | `src/settings/SettingsApp.tsx`、`Playbooks.tsx` | 管理 8 家模型服务商凭据与三角色自由混搭、动态拉取模型列表、查看 Token/费用统计看板、编辑应用记忆与安全偏好。 |

---

## 4. 核心代码目录地图

```text
LiteSkydive/
├── src/                        # React 19 + TypeScript 前端
│   ├── pill/                   # 顶部悬浮指令胶囊
│   ├── overlay/                # 全屏鼠标穿透透明标注层
│   └── settings/               # 设置中心、模型混搭、费用看板与应用记忆 UI
├── src-tauri/src/              # Rust + Tauri v2 + Win32 后端
│   ├── video_stream.rs         # DXGI GPU 零拷贝屏幕流
│   ├── ocr_engine.rs           # WinRT 离线 OCR 坐标锚点引擎
│   ├── stream_agent.rs         # Omni-Realtime WebSocket 主循环
│   ├── agent.rs                # 标准 HTTP 多模态视觉回退引擎
│   ├── realtime.rs             # Realtime 语音/WS 协议适配层
│   ├── vision.rs               # 独立视觉定位与复核接口
│   ├── selection.rs            # 目标选择验证与两阶段提交/回滚状态机
│   ├── lifecycle.rs            # 任务隔离、修订校验与画面帧差拦截
│   ├── observation.rs          # 局部采样、导航列发现与节流策略
│   ├── completion.rs           # 独立任务终态核验
│   ├── task_progress.rs        # 任务进度摘要与无进展重规划预算
│   ├── app_launch.rs           # 应用入口核验与防重复启动
│   ├── windows_catalog.rs      # 按指定名称只读查询本地入口
│   ├── navigation_probe.rs     # 受控悬停探查
│   ├── interaction.rs          # UIA 控件摘要、重名/角标识别与滚动失效
│   ├── playbook.rs             # 应用记忆读写、指南生成与慢大脑会诊
│   ├── launch_memory.rs        # 本机按原名隔离的启动路径记忆
│   ├── config.rs               # 8 家服务商配置与角色路由
│   ├── usage.rs                # Token 用量、缓存命中与费用统计
│   ├── win_native.rs           # Win32 键鼠、钩子、单实例锁与 WebView2 隔离
│   ├── tray.rs                 # 系统托盘菜单与图标
│   └── lib.rs                  # Tauri 命令注册与应用生命周期入口
├── scripts/                    # 离线评测、场景回放、日志分析与稳定性压测脚本
├── docs/                       # 对外技术架构与快速上手文档
└── assets/                     # README 架构图、流程图、UI 截图与演示 GIF
```

---

## 5. 离线评测与回归工具

LiteSkydive 内置零原生输入（`native_calls = 0`）的离线评测与场景回放脚本，便于在修改决策、帧差或状态机逻辑后快速验证无回归：

```powershell
# 1. 运行全量 Rust 离线单元测试
cargo test --manifest-path src-tauri\Cargo.toml --lib

# 2. 运行场景帧差回放（基础集 & 多应用双 DPI 扩展集）
node scripts/Replay-LiteSkydive.mjs
node scripts/Replay-LiteSkydive.mjs --expanded

# 3. 统计本机 agent.log 中的分阶段耗时、Token 与拦截明细
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\Measure-LiteSkydive.ps1

# 4. 对运行中的 Release 程序进行内存/CPU/句柄稳定性监测
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\Soak-LiteSkydive.ps1 -DurationMinutes 30
```

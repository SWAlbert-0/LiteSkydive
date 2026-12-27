# LiteSkydive 系统架构与设计说明

LiteSkydive 是一款面向 **Windows 10 / 11** 的开源实时多模态桌面操控助手，采用 **Rust + Tauri v2 + React 19 / TypeScript + Win32 / DXGI / WinRT OCR** 构建。

本文档介绍 LiteSkydive 的整体分层架构、桌面窗口与托盘、核心模块职责及安全门控机制，帮助贡献者快速理解代码组织并参与开发。

---

## 1. 系统架构

![LiteSkydive 系统架构](../assets/ls-arch-zh.jpg)

LiteSkydive 拆分为 **画面采集、模型调度、校验与执行** 三部分，职责边界清晰：

1. **画面采集（Screen Input）**
   - **多显示器 DXGI 屏幕采集**（`video_stream.rs`、`win_native.rs`）：基于 `IDXGIFactory1` + `D3D11 + IDXGIOutputDuplication` 后台采帧，支持主屏、跟随前台窗口或指定扩展屏（含副屏负坐标虚拟桌面映射）；DXGI 与 GDI 统一使用 `downsample_4ch_box_to_rgb` 盒式缩图，减少不同采集路径的缩图差异；按 `active_fps` / `idle_fps` 动态降采样并缓存静态帧 JPEG，处理 UAC / 全屏切换 `DXGI_ERROR_ACCESS_LOST` 自动重连，空闲时释放采集资源。
   - **本机离线 WinRT OCR**（`ocr_engine.rs`）：独立 MTA 线程缓存 `Windows.Media.Ocr::OcrEngine`，引入**最新帧排空（`drain_latest_request`）与过期跳过（`deadline`）**防止密集 IDE/对话框画面引发队列积压，稳定提取屏幕文字与 `0..1000` 归一化坐标锚点。
   - **Win32 UIA、窗口状态与隐私黑名单**（`interaction.rs`、`win_native.rs`、`agent.rs`）：读取前台窗口身份、进程名、边界矩形、DPI、光标受限状态与无障碍控件树；在采帧、语音后台推帧与动作下发前主动检查 `privacy_blacklist`，命中即阻断采集与操作。

2. **模型调度（Model Routing）**
   - **模型决策与动作执行**（`stream_agent.rs`、`agent.rs`）。Realtime 和 HTTP 使用相同的观察逻辑。模型选择操作路径、动作类型和坐标。点击、悬停、滚动、输入和快捷键都可以用于探索。重复操作的结果和界面变化会反馈给模型。
   - **视觉建议与完成核验**。实时引擎遇到重复点击或操作停滞时，可以把视觉顾问的诊断交给主模型参考。顾问无法改写动作或替换坐标。模型报告完成时，`completion.rs` 根据任务与新画面核验实际结果。
   - **分层本地记忆与后台自愈工作流**（`playbook.rs`、`launch_memory.rs`、`workflow_memory.rs`）：单应用记忆支持失败归因自动降权/熔断隔离（瞬态超时与取消不扣分）、中英文别名 + 非宿主进程双锚点精确召回（严禁绑定浏览器/资源管理器等通用宿主）；跨应用工作流独立存储在 `workflows.json`，配备无坐标结构化轨迹记录器 `TrajectoryRecorder`、执行期步级漂移检测 `WorkflowRuntime` 与任务结束异步反思器 `spawn_curate_workflow_from_trajectory`——成功任务自动剪枝沉淀或升级版本（保留 `previous_steps` 备份），失败任务严格反投毒，绝不覆写已验证步骤而仅追加 `caveats` 避坑提醒。

3. **校验与执行（Checks & Input）**
   - **间接提示词注入防御与高危确认**（`agent.rs`、`vision.rs`）：隔离屏幕不可信数据与用户指令，客户端确定性拦截未授权终端/脚本载荷、`Win+R` 及疑似劫持外链/应用启动，强制弹出人工确认卡片。
   - **应用入口与观察反馈**。`app_launch.rs` 解析名称并尝试唤起应用。`selection.rs` 记录下一帧需要观察的效果。OCR、UIA、悬停文字和候选导航区域都作为参考。请求被丢弃、仅等待或查询时不消耗探索次数。
   - **任务隔离与画面变化**。`lifecycle.rs` 区分输入和终态核验。单纯的中央画面变化不使输入过期。用户纠偏、窗口切换、目标变化、遮挡、多处导航变化或大范围场景替换仍可能触发重新观察。滚动后刷新坐标。
   - **Win32 原生输入与按键释放**（`win_native.rs`）：二次贝塞尔曲线平滑移动光标，支持多屏虚拟桌面坐标映射、`Alt+Click` 与受控长按/拖拽；使用 RAII 守卫在正常退出作用域时释放按键或鼠标按钮；支持单实例互斥锁与普通/管理员权限 WebView2 用户数据目录隔离。

---

## 2. 任务执行流程与人工接管

![LiteSkydive 任务执行流程](../assets/ls-flow-zh.jpg)

每一轮依次观察桌面、请求模型、校验动作、执行和核对结果。任务运行时可通过以下方式接管。

- **打字和语音纠偏**。指令条进入编辑状态或语音服务返回 `speech_started` 后，当前任务暂停并使旧决策失效。语音改向须匹配原任务和当前响应。识别失败时保留手动暂停，可在指令条继续或补充指令。
- **鼠标接管**。用户可以在「语音与快捷键」中开启此项。物理鼠标大幅移动时先阻止新输入，移向指令条或拖动指令条时检查窗口实际范围。不同暂停原因分别记录。
- **停止任务和语音**。指令条和托盘都提供独立停止按钮。开启双击 `Esc` 后，任务、语音和确认期间启用全局检测，窗口获得焦点时另有窗口内检测。不同来源的急停按当前任务或会话标识去重。受限桌面下全局按键可能无法送达，须单独验证。
- **输入回执**。绝对移动需核对本次注入事件及实际光标落点。点击按下事件缺少回执时停止，避免重复操作。钩子回执仅表示 Windows 输入路径观察到事件，业务完成仍须通过目标窗口或画面证据核实。

---

## 3. 桌面窗口与托盘

桌面端由三个窗口和一个系统托盘入口组成。

| 组件 | 源码入口 | 职责与特性 |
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
│   ├── video_stream.rs         # DXGI 屏幕采集
│   ├── ocr_engine.rs           # WinRT 离线 OCR 坐标锚点引擎
│   ├── stream_agent.rs         # Omni-Realtime WebSocket 主循环
│   ├── agent.rs                # 标准 HTTP 多模态视觉回退引擎
│   ├── realtime_ws.rs          # 代理选择、HTTP CONNECT、TLS 和会话确认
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
│   ├── playbook.rs             # 应用记忆读写、健康度降权/熔断、双锚点召回与会诊
│   ├── launch_memory.rs        # 本机按原名隔离的启动路径记忆
│   ├── workflow_memory.rs      # 独立跨应用工作流记忆（workflows.json）与组合注入
│   ├── config.rs               # 8 家服务商配置、多显示器与安全路由
│   ├── usage.rs                # Token 用量、缓存命中与费用统计
│   ├── win_native.rs           # Win32 多屏采帧、键鼠、钩子、单实例锁与 WebView2 隔离
│   ├── tray.rs                 # 系统托盘菜单与图标
│   └── lib.rs                  # Tauri 命令注册与应用生命周期入口
├── src-tauri/tests/            # 独立 Realtime 传输及会话模拟测试
├── scripts/                    # 离线评测、场景回放、12 项用例的证据分析与原生输入验收脚本
├── .github/workflows/          # Windows GitHub Actions 自动检查工作流
├── docs/                       # 对外技术架构与快速上手文档
└── assets/                     # README 架构图、流程图、UI 截图与演示 GIF
```

---

### Realtime 连接与回退

桌面任务、语音入口和在线评测共用 `realtime_ws.rs`。WSS 按 `WSS_PROXY`、`HTTPS_PROXY`、`HTTP_PROXY`、`ALL_PROXY` 的顺序选择首个非空值，也识别小写变量。若命中 `NO_PROXY` 或没有代理，则直连目标。当前支持不带内嵌凭据的 HTTP CONNECT 代理。WSS 使用原始主机名执行 TLS 验证。

建连预算为 10 秒。业务会话另用 5 秒发送 `session.update` 并等候 `session.updated`。代理建连或初始化失败时报告错误，不重试直连。桌面任务在部分允许回退的错误下可转到 HTTP 视觉引擎。模型列表、WebSocket 握手和业务会话分别验证。

## 5. 离线评测与回归工具

首次运行先执行 `pnpm install --frozen-lockfile` 和 `cargo fetch --locked --manifest-path src-tauri/Cargo.toml` 准备依赖。以后按改动范围选择一个入口即可。三个入口默认都跳过真实采屏、键鼠注入和付费模型调用。

| 场景 | 命令 | 覆盖范围 |
|---|---|---|
| 边改边测 | `pnpm check` | 根据本地相对 HEAD 的变更选测。纯前端做增量类型检查，纯 Rust 先跑 Realtime 集成测试再跑库测试，混合改动及未知范围并行跑两者。仅匹配文档规则时检查已跟踪差异的空白。 |
| 本轮收尾 | `pnpm check:all` | 类型检查、前端生产打包、Realtime 集成测试、Rust 库测试和检查脚本自测。若存在本地样本，再跑默认离线评测与外部帧对，缺少时显示 `SKIP`。 |
| 候选打包前 | `pnpm check:release` | 包含上一档，并用 `cargo check` 检查 `custom-protocol` 的 Release 配置。生成可执行文件仍用快速上手指南里的构建命令。 |

`pnpm check --dry-run` 可预览命令。工作树累积了跨模块修改时，可用 `pnpm check --ui` 或 `pnpm check --rust` 聚焦当前改动。默认检查比较本地文件和 HEAD，包含未跟踪文件。分支已经提交的差异请使用 `check:all`。两组内置回放随 Rust 套件执行，只有需要逐例输出时才单独运行下列回放脚本。

单独验证代理、TLS 和会话异常可运行 `cargo test --offline --locked --manifest-path src-tauri/Cargo.toml --test realtime_transport`。默认使用内存模拟连接，跳过在线探针。输入或急停改动需在交互桌面另测。在线验证前确认授权、费用和屏幕内容。

```powershell
# 1. 显式运行本机采屏和 OCR 测试，请先准备无敏感内容的桌面
cargo test --offline --locked --manifest-path src-tauri\Cargo.toml --lib video_stream::tests::dxgi_video_stream_captures_frame -- --exact

# 2. 查看场景帧差逐例结果（基础集与扩展集）
node scripts/Replay-LiteSkydive.mjs
node scripts/Replay-LiteSkydive.mjs --expanded

# 3. 统计本机 agent.log 中的分阶段耗时、Token 与拦截明细
powershell -NoProfile -File .\scripts\Measure-LiteSkydive.ps1
```

## 6. Windows 原生输入验收

`Test-LiteSkydiveInput.py` 使用临时应用配置和独立的 Tk 接收窗口。它会移动系统光标，在模拟模式下还会发送两次 Esc。运行前退出已有实例，选择无敏感内容的空闲交互桌面。测试只允许点击自己的测试按钮，接收窗口失焦或被遮挡时会中止。无需模型凭据。需要 Windows、带 Tk 的 Python 3.11 或更新版本、Python Playwright 包和已构建的独立 EXE。

```powershell
python -I scripts/Test-LiteSkydiveInput.py --simulate --exe src-tauri/target/release/liteskydive.exe
python -I scripts/Test-LiteSkydiveInput.py --manual --exe src-tauri/target/release/liteskydive.exe
```

`--manual` 要求测试者在接收窗口按两次真实 Esc。脚本用测试确认卡检查急停，记录全局钩子、备用检测和窗口内按键各自的结果。只有全局急停及光标落点均通过才请求测试点击。接收窗口必须按顺序收到按下、松开和按钮激活各一次。任一关键断言失败时退出码非零。可用 `--out` 指向尚不存在的本地 JSON 文件。手动鼠标抢占、语音纠偏和任务终态仍需另外验证。

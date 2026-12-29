# LiteSkydive 会话交接备忘（Claude Code → Antigravity）

> 本文档由原主开发会话（Claude Code）在交接前编写，供接手会话（Antigravity）快速对齐上下文，避免重复踩坑。  
> 配套文档：`docs/DESIGN.md`（V1 已定稿架构规格书，冻结基线 tag：`design-v1.0-frozen`）。

---

## 一、当前项目进度与 Git 基线

- **M1 已完成**：Git 标签 `milestone-m1`，已合入 `main`。
  - 纯 Tauri v2 + Rust 一体化后端；DPAPI 密钥加密；DXGI + GDI 自动回退多屏采屏；硬件 `ScanCode` 键鼠注入；低级钩子（`WH_KEYBOARD_LL` / `WH_MOUSE_LL`）双击 `Esc` 急停 + 物理接管；系统托盘与三窗口生命周期管理。
- **M2 已完成**：Git 标签 `milestone-m2`（commit `7770ab9`），已合入 `main`。
  - 协议无关 `ModelSession` 抽象与阿里百炼 Qwen-Omni Realtime WebSocket 适配器（Manual 回合模式）；
  - 双通道执行：持续热流感知（动态帧率、静帧跳过、隐私断流）+ 受控单行道执行（Revision 栅栏、10 个标准动作原语、无进展回执提醒）；
  - 回合严格串行写入队列（防 `Turn queue overflow` 与 `active response` 冲突）、未回答 `call_id` 回执补齐、超时/异常自动换干净会话携带进度笔记恢复；
  - 工具结果强制绑定动作后新鲜截图（`post_action_frame_b64`）；
  - 纯文字模式关闭 `input_audio_transcription`（`null`），预留 `set_transcription_enabled` 动态开关接口；
  - 自适应 `wait` 与动作后稳定采样（前景窗口切换快速通道 + 像素稳定检测）；
  - 双光标轨迹模式配置开关（`visual_lead` 视觉先行 / `sync_parallel` 同步双驱动，默认 `visual_lead`，在设置页「悬浮层外观」可调）；
  - 模型无关本地轨迹导出（`traces/<task-id>/{meta.json,trace.jsonl,frames/}`）与 Token/费用统计面板。
- **M3 状态**：Antigravity 接手开发，分支 `feat/m3-safety-planner`（用户已向 Antigravity 提供了完整 M3 开发提示词，包含 Planner、完成核验、双信号高危确认、预算护栏要求）。`main` 当前也在 `7770ab9`。

---

## 二、本阶段关键实测结论（勿走回头路）

1. **Qwen-Omni Realtime 协议铁律**（官方文档 `client-events` 实测确认）：
   - `session.tools` 是嵌套格式 `{type:"function", function:{name, description, parameters}}`，不是 OpenAI 扁平格式；`session.update` 后须等服务端 `session.updated` 再发输入。
   - `input_image_buffer.append` 前必须至少发过一次 `input_audio_buffer.append`；图像随 `input_audio_buffer.commit` 一起提交（Manual 模式）；空音频缓冲区 commit 会报错，所以我们用 **400ms PCM16 静音（12,800 字节）** 作锚点。
   - 单帧 WebSocket 消息上限 **262144 字节**（图片编码后须 ≤190KB 原始字节，`ensure_jpeg_within_limit` 已兜底）。
   - Qwen 未 commit 的图像帧模型看不到；因此热流只刷新本地缓存槽 `push_frame`，在发起回合/回传工具结果时才 commit 最新新鲜帧。
   - `response.cancel` 没有活跃响应时会返回服务端 error（已做良性过滤）；服务端 `response.created` 偶发排队可达 ~4.9s，所以超时预算不能设 5s（现为 10s + 换干净会话恢复）。
   - 纯文字模式 `input_audio_transcription: null` 后，回合耗时实测从 ~2.1s 降到 **0.73–1.0s**，且消除了无打断下的 `Turn queue overflow`。

2. **踩过的状态机 Bug（已修复并加了单测，修改相关代码时别改回去）**：
   - `Revision` / `stopGeneration`：急停、接管、打字暂停都会递增 `revision`。注意未来加「弹窗确认后放行旧动作」时不能拿暂停前的旧 `expected_rev` 直接过 `execute_primitive`（会撞 `stale_revision`）。
   - 询问卡必须**原子写入状态并广播同一快照**（M2 曾因“先广播不含卡片的快照、再写入 `pendingPrompt`”导致前端看不到卡片却报“请先处理当前屏幕询问卡”）。`resolve_prompt` 必须同步清除对应的 `pauseReason`（含 `manual`/`confirmation`/`budget` 等）。
   - 前端 `PillApp.tsx` 提交任务时会抑制输入框失焦引起的多余 `set_user_typing_pause(paused:false)`，避免重复 `Resume` 导致模型并行吐两份响应（`modelMs = 2ms` 的错位根因）。

3. **UI / 视觉边界**：
   - Overlay 窗口：`WS_EX_TRANSPARENT | WS_EX_NOACTIVATE` + Tauri `set_ignore_cursor_events(true)` + `SetWindowPos(..., SWP_NOACTIVATE)`；`pill` 必须总在 `overlay` 之上（否则弹卡按钮点不到）。
   - 三窗口 `CloseRequested`（含 `Alt+F4`）全部拦截改为隐藏，防止窗口销毁后预览/弹卡无法再触发。

---

## 三、环境与运行注意事项

- **Node / 包管理**：使用 `npm`（已生成并提交 `package-lock.json`）。构建命令：`npm run build`（`tsc && vite build`）。
- **Rust 测试与检查**：在 `src-tauri/` 下运行 `cargo test` 和 `cargo check --all-targets`（M2 基线 **22 个测试全过，0 warning**）。
- **开发启动**：推荐用户在**自己的 PowerShell 终端**运行 `npm run tauri dev`。在 Claude Code 后台任务里跑容易因系统内存不足被后台空闲回收机制杀掉。
- **NTFS 权限坑（已清理但需防复发）**：父目录 `D:\Dev\Projects\Personal` 曾被 Codex Windows 沙箱写入 `Low Mandatory Level` 继承标签，导致编译出的 `liteskydive.exe` 被系统强制低完整性运行（WebView2 `os error 5` / `0x8000FFFF`、无法注入输入）。已用管理员 PowerShell `icacls /reset` 清理，当前项目为正常 `Medium` 完整性。**不要再用会改写 ACL 的沙箱跑该项目**；GPT 6.3 只以只读方式审查代码。
- **代理网络**：本机运行 Clash Verge（TUN + fake-IP `198.18.x.x`，系统代理 `127.0.0.1:7897`），已做对照测试确认 `dashscope.aliyuncs.com` 经代理和直连都 ~1s/回合正常，无需绕过。

### 真实协议自测示例（`src-tauri/examples/`）
均从 `%APPDATA%\LiteSkydive\config.json` 读取并解密本机 DPAPI 百炼 Key，直接连接真实 API：
- `cargo run --example qwen_stress`：12 次每 180ms 高频打断压测（验证队列溢出与冲突均为 0）。
- `cargo run --example qwen_runner_sim`：连续 8 轮模拟工具回执（不动鼠标），观察模型延迟与回合衔接。
- `cargo run --example qwen_net_diag`：域名代理连接 vs 直连 IP 对照延迟测试。
- 运行持久日志文件：`%APPDATA%\LiteSkydive\logs\liteskydive.log`（开发者本机查看时建议以 `FileShare.ReadWrite` 方式读取避免文件占用冲突）。

---

## 四、协作模式交接（重要）

- **原协作约定**：模式 A（主写 + GPT 6.3 独立审查官）。本会话原为主写，**现将会话主写职责整体移交给 Antigravity**。
- **接下来请按单一写入者原则推进**：
  1. 用户已把 M2 Code Review 提示词交给 **GPT 6.3**（只读审查 `milestone-m1..milestone-m2`，不会改文件）。Antigravity 继续按 M3 提示词在 `feat/m3-safety-planner` 上开发。
  2. 当 GPT 6.3 返回 M2 审查意见后，由用户决定何时由 **Antigravity 统一核验修复**（建议单独开 `fix/m2-review-followups` 分支基于 `milestone-m2` 修，验证后与 M3 分支合并，避免一边写 M3 一边改主干造成冲突），**全程保持单一时间只有一个写入者改代码**。
  3. 后续里程碑按 `docs/DESIGN.md` 第七节 M3 → M4（三层记忆、异步剪枝蒸馏、UI 改版自愈与健康度降级/隔离、完整用量统计）→ M5（MiniCPM-o `fc_duplex` 全双工接入与对比调优、安装包体验收口）推进。

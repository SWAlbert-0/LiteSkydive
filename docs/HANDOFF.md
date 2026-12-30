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
- **M3 已完成**：Git 标签 `milestone-m3`（commit `f094d00`），已合入 `main`。
  - 按需 Planner（控时 7s 硬超时、自动多模态/纯文本降级、`consult_planner` 原语与停滞自动救场）；
  - 条件式完成核验（1~2 步稳态直通、5 态判定、防死循环上限转人工确认）；
  - Win32 UIA 单点查询（独立 MTA 线程 + 18ms 超时 + 三态结果）与双信号高危确认栅栏（支付/删文件/发消息/终端高危命令，审批绑定不可变 Revision + 目标窗口/标题/UIA + 外部物理活动检测）；
  - 单任务/单日费用预算熔断与回合/咨询次数上限；
  - 完整收口两轮 GPT 6.3 独立 Code Review 意见（严格 `Option<TurnContext>` + `response.id` 绑定、实时隐私断流、Hook 原子取消、统一 `ActivePrompt` 状态机、两段式 + 绝对截止超时、内部 JPEG `≤180KB` / WS 帧 `≤260KB` 硬限制），实机验收通过。
- **M4 已完成**：Git 标签 `milestone-m4`（commit `62067c3`），已合入 `main`。
  - V1.1 轻量三层记忆 + 独立跨应用用户偏好（`preferences.json` / `playbooks.json` / `workflows.json` / `memory_state.json`），纯本地 JSON 零数据库；
  - 三级分层召回（主控 `≤ 600` 字、Planner 深度上下文）、自然语言主动管理（记住/修改/遗忘/查询）、异步 `Learner` 即时学与空闲/手动 `Dreaming` 离线整理；
  - 严格隐私禁学（每任务独立 `Arc<AtomicBool>` + 仅 `finalize` 后才允许 `learning_eligible`）、出站自由文本全量脱敏、Revision + ForgetEpoch 并发防复活；
  - Skydive 紧凑磨砂玻璃悬浮条（`440×42px`，原生窗口动态伸缩 `58/94/196px` 消除点击遮挡）、可配置步骤字幕位置、三标签页极简记忆 UI 与分角色用量明细；两轮 GPT 6.3 复审收口通过（63 tests）。
- **M5 已完成**：Git 标签 `milestone-m5`，已合入 `main`。
  - 接入面壁 `MiniCPM-o` (`fc_duplex`) 全双工实时流适配器（`src-tauri/src/model/minicpm_duplex.rs`，按官方 `o5_5` 规范实现 64KB float32 静音、固定画布 `≤120KB`、`max_slice_nums: 4`、`input_id` 关联、`response.unit.committed` 单次结算、方案 B 隔离同 Revision 预生成工具、严格跨 Revision 栅栏、逐帧隐私检查与 `minicpm_wire` 日志）；
  - 接入通用 OpenAI 兼容 HTTP VLM 适配器（`src-tauri/src/model/http_vlm.rs`，支持 `MiniCPM-V` / `doubao` / `glm-4.6v` / `Ollama` 等，具备 `finish_reason` 截断禁执、事务式 `candidate_history`、无竞态取消与本地回环免代理）；
  - 三路协议自动路由（`qwen-omni-realtime-ws` / `minicpm-o-fc-duplex` / `openai-http-vlm`）、本地 Trace 基准对比工具（`src-tauri/examples/trace_bench.rs`）、脱敏合成图探针（`src-tauri/examples/minicpm_probe.rs`）；
  - 预留 V2 引导模式与实时语音扩展接口（`src-tauri/src/model/extensions.rs`）；完善 Windows NSIS 简体中文单安装包配置；通过 GPT 6.3 终审 **Approve** 与实机验收（84 tests，0 warning）。

---

## 二、本阶段关键实测结论（勿走回头路）

1. **Qwen-Omni Realtime 协议铁律**（官方文档 `client-events` 实测确认）：
   - `session.tools` 是嵌套格式 `{type:"function", function:{name, description, parameters}}`，不是 OpenAI 扁平格式；`session.update` 后须等服务端 `session.updated` 再发输入。
   - `input_image_buffer.append` 前必须至少发过一次 `input_audio_buffer.append`；图像随 `input_audio_buffer.commit` 一起提交（Manual 模式）；空音频缓冲区 commit 会报错，所以我们用 **400ms PCM16 静音（12,800 字节）** 作锚点。
   - 单帧 WebSocket 消息服务端上限 **262,144 字节**（协议侧建议原始图片 ≤190KB；M3 工程内部已收紧为 **`≤180KB` JPEG 原始字节** 与 **`≤260KB` WS 帧**双重硬限制，`ensure_jpeg_within_limit` 已兜底）。
   - Qwen 未 commit 的图像帧模型看不到；因此热流只刷新本地缓存槽 `push_frame`，在发起回合/回传工具结果时才 commit 最新新鲜帧。
   - `response.cancel` 没有活跃响应时会返回服务端 error（已做良性过滤）；服务端 `response.created` 偶发排队可达 ~4.9s，所以超时预算不能设 5s（现为 10s + 换干净会话恢复）。
   - 纯文字模式 `input_audio_transcription: null` 后，回合耗时实测从 ~2.1s 降到 **0.73–1.0s**，且消除了无打断下的 `Turn queue overflow`。

2. **踩过的状态机 Bug（已修复并加了单测，修改相关代码时别改回去）**：
   - `Revision` / `stopGeneration`：急停、接管、打字暂停都会递增 `revision`。注意未来加「弹窗确认后放行旧动作」时不能拿暂停前的旧 `expected_rev` 直接过 `execute_primitive`（会撞 `stale_revision`）。
   - 询问卡必须**原子写入状态并广播同一快照**（M2 曾因“先广播不含卡片的快照、再写入 `pendingPrompt`”导致前端看不到卡片却报“请先处理当前屏幕询问卡”）。`resolve_prompt` 必须同步清除对应的 `pauseReason`（含 `manual`/`confirmation`/`budget` 等）。
   - 前端 `PillApp.tsx` 提交任务时会抑制输入框失焦引起的多余 `set_user_typing_pause(paused:false)`，避免重复 `Resume` 导致模型并行吐两份响应（`modelMs = 2ms` 的错位根因）。

3. **MiniCPM-o (`fc_duplex`) 全双工协议实测结论**（`wss://api.modelbest.cn/v1/realtime?model=MiniCPM-o-5.5&mode=omni` 实测确认）：
   - `session.init` 必须设 `fc_duplex: true`、`generate_audio: false`，且 `tools` **必须**放在 `payload.system.tools` 内（放在顶层 `payload.tools` 会直接触发 `session.closed: backend_error`）。
   - 文字指令与纠偏走 `{"type":"input.standalone_event","content":"..."}`（`content` 在顶层，不要包在 `payload` 里）。
   - `mode=omni` 下每次 `input.append` 必须携带 `1.0s` 16kHz 单声道 **float32 LE** 静音（**64,000 字节**，Base64 85,336 字节）且 `video_frames` 恰好含 1 帧固定画布分辨率（如 `960×600`，`≤120KB`）的 JPEG（会话内严禁变化分辨率，空数组会触发 `input_mode_error`）。
   - `response.unit.committed` 为官方单元完成结算边界，`response.unit.metrics` 仅用于统计；`input_id` 经 `HashMap` 精确关联 `SentUnit`；同一 `Revision` 内因服务端预生成导致的跨本地 `turn_id` 工具由适配器按方案 B 自动回传 `skipped_single_action_per_turn` 并在当前回合续跑，不触发会话重建；跨 `Revision`（真实纠偏/接管）严格拦截不执行。
   - `response.tool_call.done` 须先清理开放调用状态并检查服务端 `error` 字段（有错则按规范既不执行也不回传 `input.tool_result`），再按 `call_id` 去重。

4. **UI / 视觉边界**：
   - Overlay 窗口：`WS_EX_TRANSPARENT | WS_EX_NOACTIVATE` + Tauri `set_ignore_cursor_events(true)` + `SetWindowPos(..., SWP_NOACTIVATE)`；`pill` 必须总在 `overlay` 之上（否则弹卡按钮点不到）。
   - 三窗口 `CloseRequested`（含 `Alt+F4`）全部拦截改为隐藏，防止窗口销毁后预览/弹卡无法再触发。

---

## 三、环境与运行注意事项

- **Node / 包管理**：使用 `npm`（已生成并提交 `package-lock.json`）。构建命令：`npm run build`（`tsc && vite build`）。
- **Rust 测试与检查**：在 `src-tauri/` 下运行 `cargo test` 和 `cargo check --all-targets`（M5 基线为 **84 个测试全过，0 warning**）。
- **开发启动**：推荐用户在**自己的 PowerShell 终端**运行 `npm run tauri dev`。在 Claude Code 后台任务里跑容易因系统内存不足被后台空闲回收机制杀掉。
- **NTFS 权限坑（已清理但需防复发）**：父目录 `D:\Dev\Projects\Personal` 曾被 Codex Windows 沙箱写入 `Low Mandatory Level` 继承标签，导致编译出的 `liteskydive.exe` 被系统强制低完整性运行（WebView2 `os error 5` / `0x8000FFFF`、无法注入输入）。已用管理员 PowerShell `icacls /reset` 清理，当前项目为正常 `Medium` 完整性。**不要再用会改写 ACL 的沙箱跑该项目**；GPT 6.3 只以只读方式审查代码。
- **代理网络**：本机运行 Clash Verge（TUN + fake-IP `198.18.x.x`，系统代理 `127.0.0.1:7897`），已做对照测试确认 `dashscope.aliyuncs.com` 经代理和直连都 ~1s/回合正常，无需绕过。

### 真实协议自测示例（`src-tauri/examples/`）
均从 `%APPDATA%\LiteSkydive\config.json` 读取并解密本机 DPAPI 百炼 Key，直接连接真实 API：
- `cargo run --example qwen_stress`：12 次每 180ms 高频打断压测（验证队列溢出与冲突均为 0）。
- `cargo run --example qwen_runner_sim`：连续 8 轮模拟工具回执（不动鼠标），观察模型延迟与回合衔接。
- `cargo run --example qwen_net_diag`：域名代理连接 vs 直连 IP 对照延迟测试。
- `cargo run --example minicpm_probe`：实机直连面壁 `MiniCPM-o-5.5` 验证 `MiniCpmDuplexSession` 建连、多单元续跑、工具调用与回执闭环（不移动鼠标）。
- `cargo run --example trace_bench`：汇总 `%APPDATA%\LiteSkydive\traces\` 下各协议/模型的成功率、步数、采屏/推理/执行延迟与单任务估算费用。
- 运行持久日志文件：`%APPDATA%\LiteSkydive\logs\liteskydive.log`（开发者本机查看时建议以 `FileShare.ReadWrite` 方式读取避免文件占用冲突）。

---

## 四、协作模式交接（重要）

- **原协作约定**：模式 A（主写 + GPT 6.3 独立审查官）。本会话原为主写，**现将会话主写职责整体移交给 Antigravity**。
- **接下来推进节奏（单一写入者原则）**：
  1. 保持单一写入者（Antigravity 编码实现，GPT 6.3 只读审查 `git diff`）；
  2. **V1 全部里程碑（M1–M5）已开发、独立审查并封板合入 `main`**（`milestone-m1` ~ `milestone-m5`）；后续 V2 扩展（引导模式 Guide Mode、实时语音 / 麦克风 / VAD / TTS）可基于 `src-tauri/src/model/extensions.rs` 预留边界继续演进。

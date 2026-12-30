# LiteSkydive

**LiteSkydive** 是一款面向 **Windows 桌面** 的轻量级、实时多模态通用桌面操控智能体（Desktop GUI Agent），采用纯 **Tauri v2 + Rust** 一体化架构，零外部运行时依赖。

用户通过极简磨砂玻璃悬浮条下达自然语言目标，Agent 直接观察实时桌面画面与系统状态，自主规划并执行跨应用操作，同时全流程保持**低打扰、随时可接管、确定性安全可控与可持续演进**的人机协作体验。

---

## 一、需求背景与核心理念

传统自动化脚本（RPA）严重依赖固定控件树或针对特定软件编写的脆弱规则，一旦面对未知软件、网页改版、复杂多媒体或跨应用流程就会失效。随着多模态视觉模型与推理模型能力快速演进，桌面智能体需要一套更简洁的工程范式：

> **让模型负责理解与决策，让工程层提供精准的环境感知、确定性的系统执行与不可绕过的安全边界。**

- **追求通解**：浏览器、办公软件、开发工具、系统设置、游戏等都是普通桌面场景，架构面向通用 Windows 桌面操作设计，避免针对具体软件写死 RPA 规则。
- **随模型自然变强**：架构低耦合、协议无关，接入更强的实时视觉或规划模型时无需堆积补丁即可自然获得更高的任务成功率与泛化能力。

---

## 二、核心架构与数据流

### 总体系统分层架构

![LiteSkydive 总体系统分层架构图](docs/diagrams/01-system-architecture.png)

### 实时视频流双通道数据流

![LiteSkydive 实时视频流双通道数据流图](docs/diagrams/02-dual-channel-dataflow.png)

<details>
<summary>展开查看：安全栅栏与多模型协作 / 三层记忆、用户偏好与自愈演进流程图</summary>

#### 安全栅栏与多模型协作流程

![LiteSkydive 安全栅栏与多模型协作流程图](docs/diagrams/03-safety-planner-recovery.png)

#### 三层记忆、用户偏好与自愈演进流程

![LiteSkydive 三层记忆、用户偏好与自愈演进流程图](docs/diagrams/04-memory-ui-recovery.png)

</details>

---

## 三、核心功能与技术特性

### 1. 三窗口极简交互（React 19 + TypeScript + Tauri v2）

- **悬浮控制条（`pill.html` / `src/pill/PillApp.tsx`）**：紧凑磨砂玻璃胶囊入口，窗口高度随状态动态自适应（消除不可见点击遮挡）；支持自然语言提交任务、执行中打字自动暂停与中途纠偏、暂停/继续、紧急停止、直接用自然语言记住/修改/遗忘/查询记忆，以及统一屏幕询问与高危确认卡片。
- **全屏透明覆盖层（`overlay.html` / `src/overlay/OverlayApp.tsx`）**：鼠标穿透的视觉反馈层，展示 Minimum-Jerk 贝塞尔光标轨迹（支持「视觉先行」与「同步双驱动」双模式切换）、点击波纹、高危目标标框、可配置位置的步骤字幕与边缘状态光效。
- **设置与管理面板（`index.html` / `src/settings/SettingsApp.tsx`、`Playbooks.tsx`）**：多服务商与角色模型配置、分角色 Token/费用明细统计、三标签页极简记忆管理（我的偏好 / 应用经验 / 常用流程 + 一键整理）、采屏与性能参数、接管/快捷键与 Hook 诊断、外观与安全隐私策略。

### 2. 实时视觉双通道执行与按需多模型协同

- **持续热流感知 + 受控单行道执行**：基于 DXGI（含 GDI 自动回退）的多屏硬件采屏，原生开启 `WDA_EXCLUDEFROMCAPTURE` 排除自身窗口；支持动态帧率、静帧跳过、切窗补高清帧与 `request_zoom` 局部高清特写；物理动作经硬件 `ScanCode` 串行落地并自动避让悬浮条。
- **协议无关的 `ModelSession` 抽象**：已完整打通 **阿里百炼 Qwen-Omni Realtime（WebSocket）**、**面壁 MiniCPM-o（`fc_duplex` 全双工 WebSocket）** 与 **通用 OpenAI 兼容 HTTP VLM**（MiniCPM-V / 豆包 UI-TARS / GLM-4.6V / Ollama 等）三套协议，统一封装 10 个通用桌面正交动作原语与按需规划咨询工具（`consult_planner`）。
- **按需 Planner 与条件式完成核验**：简单任务由视觉主控独立完成（Planner 零调用）；遇到复杂拆解、连续停滞或终态存疑时低延迟唤醒 OpenAI 兼容 Planner（自动适配多模态与纯文本模型，内置硬超时与防死循环上限）。

### 3. 确定性安全边界与无缝人机协同

- **`< 100ms` 急停与物理接管**：独立线程低级钩子（`WH_MOUSE_LL` / `WH_KEYBOARD_LL`）区分 AI 与人类输入，双击 `Esc` 急停并强制释放全键防卡键；人类动键鼠瞬间接管，静止后按 5 条安全底线决定是否自动续跑。
- **四级确定性安全栅栏**：
  1. **Revision 栅栏**：急停、接管或纠偏立即递增修订号，彻底作废在途过期动作；
  2. **隐私栅栏**：命中隐私黑名单或开启一键隐私遮蔽立即停帧断流、清空缓存并弹窗确认；
  3. **物理与权限栅栏**：悬浮条避让 + 管理员窗口 UIPI 权限检测与提权引导；
  4. **双信号高危确认**：结合动作参数与按需 UIA 控件检测，对发消息、删文件、支付、终端高危命令触发人工确认（支持允许 / 拒绝 / 直接打字改口）。
- **凭据安全与成本治理**：API Key 通过 **Windows DPAPI** 绑定当前账户加密保存；支持单任务步数上限与单任务/单日费用预算熔断；内置模型无关的本地轨迹导出（`traces/<task-id>/`）。

### 4. 三层轻量记忆、用户偏好与自愈演进（V1.1）

- **纯本地零数据库存储**：全部以轻量 JSON 原子落盘（零向量库、零 SQLite），包含 L0 本局短期工作笔记、L1 单应用记忆（`playbooks.json`）、L2 跨应用工作流（`workflows.json`）、独立跨应用用户偏好（`preferences.json`）及并发防复活状态（`memory_state.json`）。
- **三级分层召回与两级 Session Bypass**：视觉主控仅注入轻量高置信摘要（`≤ 600` 字），Planner 按职责加载详细上下文；旧经验碰壁时先软屏蔽撤出，反复受阻时干净重建会话按实时画面重新探索。
- **自然语言主动管理 + 双轨学习**：支持直接在悬浮条用自然语言记住、修改、遗忘或查询偏好与经验；任务后异步 `Learner` 即时提炼高价值经验，空闲或手动触发 `Dreaming` 离线整理冲突与冗余（新任务启动或隐私遮蔽开启立即中止让路）。
- **合理归因与隐私防污染**：区分召回与真实采纳，仅对可归因失败计数（连败 2 次降权、3 次隔离），网络/急停/接管/隐私/未登录等外部原因绝不惩罚经验；命中隐私的任务永久禁学，仅向学习模型发送白名单脱敏 `LearningTrace`，用户编辑/删除后历史旧轨迹与在途任务绝不复活覆盖。

### 5. 后续规划（V2 扩展接口已预留）

- **V2 引导模式（Guide Mode）**：已预留 `ExecutionMode::Guide` 与 `GuidePresenter` 接口，未来支持仅高亮控件引导用户操作而不触发 `SendInput`。
- **V2 实时语音对话**：已预留 `VoiceChannelConfig` / `VoiceInputStream` / `AudioOutputSink` 接口与会话动态 ASR 开关，未来可直接挂载麦克风采集、VAD 与低延迟 TTS。

---

## 四、里程碑进度

| 里程碑 | 状态 | 核心交付 |
|---|---|---|
| **M1：桌面骨架与本地底座** (`milestone-m1`) | ✅ 已完成 | Tauri v2 + Rust 工程底座、三窗口与托盘、DPAPI 加密配置、DXGI 采屏、硬件 ScanCode 注入与低级钩子急停/接管 |
| **M2：Qwen-Omni 闭环跑通** (`milestone-m2`) | ✅ 已完成 | `ModelSession` 抽象、阿里百炼 Qwen-Omni Realtime 适配器、双通道热流与单行道执行、双模式光标轨迹与本地轨迹导出 |
| **M3：安全协同与按需 Planner** (`milestone-m3`) | ✅ 已完成 | 按需 Planner（多模态自动降级与硬超时）、条件式完成核验、审核拒绝换会话续跑、隐私断流、双信号高危确认与费用护栏 |
| **M4：应用记忆、用户偏好与用量闭环** (`milestone-m4`) | ✅ 已完成 | V1.1 三层记忆与跨应用偏好、三级分层召回、自然语言主动管理、双轨学习（Learner + Dreaming）、归因自愈、脱敏与防复活、紧凑磨砂玻璃悬浮条与分角色用量明细 |
| **M5：全双工攻坚与收口** (`milestone-m5`) | ✅ 已完成 | MiniCPM-o (`fc_duplex`) 全双工接入、通用 OpenAI HTTP VLM 适配器、本地 Trace 延迟/费用基准工具、V2 引导/语音扩展接口与 Windows NSIS 中文单安装包配置 |

---

## 五、快速开始（Windows）

### 方式 A：直接下载安装包（普通用户推荐）

前往 [GitHub Releases](https://github.com/SWAlbert-0/LiteSkydive/releases) 下载最新 Windows x64 安装包（简体中文 NSIS 安装程序，约 2~3 MiB）或免安装便携单文件 `.exe`，双击即可运行（Windows 10/11 需内置 WebView2 Runtime）。

### 方式 B：从源码运行与构建（开发者）

#### 1. 环境准备

- **操作系统**：Windows 10 / 11（64 位）
- **前端工具链**：Node.js 18+（含 `npm`）
- **Rust 工具链**：Rust stable + Visual Studio C++ Build Tools（MSVC）+ WebView2 Runtime（Windows 11 默认内置）

#### 2. 安装与开发运行

```powershell
# 克隆仓库
git clone https://github.com/SWAlbert-0/LiteSkydive.git
cd LiteSkydive

# 安装前端依赖
npm install

# 启动 Tauri 开发模式（前后端联调）
npm run tauri dev
```

#### 3. 首次配置与自检

1. 启动后打开 **设置管理页 → 模型与服务商**，填入对应服务商 API Key（本地经 Windows DPAPI 加密保存，不落明文）：
   - **实时全双工 / 实时流**：阿里百炼 `Qwen-Omni Realtime`、面壁 `MiniCPM-o`（`fc_duplex`）
   - **通用 HTTP 视觉模型**：任意 OpenAI 兼容多模态接口（如 `MiniCPM-V`、`GLM-4.6V`、豆包 UI-TARS、本地 `Ollama` 等）
2. 选择 **视觉主控模型**（按服务商与模型自动路由协议）与可选的 **按需 Planner 模型**，点击「测试连接」验证；
3. 可在 **采屏与诊断** 页面一键运行「截屏测试 / 移动光标 / 钩子诊断」，确认本机权限与采集链路正常；
4. 呼出悬浮条输入自然语言任务即可开始执行（任意时刻连续双击 `Esc` 急停，或直接移动鼠标/敲击键盘接管控制权）。

#### 4. 构建、测试与多模型轨迹评测

```powershell
# 前端类型检查与打包
npm run build

# Rust 后端单元测试
cd src-tauri
cargo test --lib

# 对比本地历史轨迹中各协议/模型的成功率、延迟与单任务估算费用
cargo run --example trace_bench

# 打包 Windows NSIS 简体中文安装包
cd ..
npm run tauri build
```

#### 5. 本地数据目录

所有配置、记忆、用量与轨迹均保存在本机 `%APPDATA%\LiteSkydive\`，无云端账号依赖：

- `config.json`：应用配置（API Key 经 DPAPI 加密）
- `playbooks.json` / `workflows.json` / `preferences.json` / `memory_state.json`：轻量记忆、偏好与防复活状态
- `usage.jsonl`：分角色 Token 与费用统计明细
- `traces/<task-id>/`：模型无关执行轨迹与关键帧（命中隐私期间严禁落盘截图）

---

## 六、设计文档

完整架构规格、安全边界与 V1.1 记忆体系设计请参阅 [docs/DESIGN.md](docs/DESIGN.md)。

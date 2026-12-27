# LiteSkydive Bench v2

## 桌面工作台终态复测（LiteSkydiveBench #2、#3）

六题工作台和三组消融使用独立的 [LiteSkydiveBench](https://github.com/SWAlbert-0/LiteSkydiveBench) 仓库。复测入口见 [终态复测手册](https://github.com/SWAlbert-0/LiteSkydiveBench/blob/bench/ocr-retest/docs/ABLATION.md)。下方的 12 题日志分析工具另行计分。

- HTTP 和实时引擎共享完成判定。视觉复核确认完成后，优先取同屏、同尺寸且在复核开始后获得新确认的流画面。缺少新鲜帧时重新截图。仅缺少 OCR 文字且画面稳定时保留模型判断。窗口、弹窗和错误提示仍需检查。
- 旧版 3fb0d39 上，C1 门槛与 C2 批跑首题曾在控件完成后反复丢弃判断。复测应同时核对独立判分、进程正常结束、复核次数与后续用例覆盖。日志中的 terminal_sample 记录来源、OCR 耗时、指纹差异和两次标签数。只汇报汇总值。
- 4.03% 是历史平均指纹差。模拟回归不能证明原机像素分布相同。若再次超时，区分 visual_change_without_ocr、场景变化、文字冲突与 WS 建连错误。不要把未运行的题目计为通过。

从项目根目录用 Node.js 运行。工具提供 12 个用例的判据及日志分析，实际执行和终态观察需另行完成。脚本只读输入日志和证据，不调用模型或操作桌面。`--template` 和 `--out` 会创建输出目录及新 JSON 文件，遇到同名文件会停止。

## 复跑

```powershell
node --test scripts/Bench-LiteSkydive.test.mjs
node scripts/Bench-LiteSkydive.mjs --list
node scripts/Bench-LiteSkydive.mjs --parse "$env:APPDATA\LiteSkydive\agent.log"
```

## 受控实验

固定应用版本、模型、缩放、记忆和初始窗口，记录每个用例的运行顺序。每次复原环境。比较两组时使用相同用例和重复次数，分开报告冷、热启动。先在隔离桌面测试，避免写入个人数据。单独保存这一组完整的日志片段为 `batch.log`，包含所有失败和中断。原始日志和证据可能含敏感信息，保留在本机受控目录。

```powershell
node scripts/Bench-LiteSkydive.mjs --parse batch.log --template evidence.json --out timings.json
# 补充 evidence.json 中每次运行的 caseId 和 observation
node scripts/Bench-LiteSkydive.mjs --parse batch.log --evidence evidence.json --out scored.json
```

模板绑定日志内容摘要与从 1 开始的运行顺序。保留所有行。将 caseId 设为 --list 中的编号，按外部观察填写 observation。观察器或测试者须按实际用例核对，脚本无法自行确认指令与用例的对应关系。

| 用例 | observation 示例 | 判据 |
|---|---|---|
| e2e_sys_02_calc_expression | `{"display":"8,192"}` | 读取计算器结果控件，数值为 8192 |
| e2e_editor_01_write_note | `{"foreground":"notepad.exe","text":"LiteSkydive Bench OK"}` | 前台进程及正文同时匹配 |
| 其余用例 | `{"passed":false,"evidence":"临时文件不存在"}` | 按目录 successCriteria 人工检查，附依据 |
| 尚无证据 | `null` | 未判分，整组 successRate 保持 null |

脚本不会把观察正文复制到结果。independent.judgedPassRate 仅覆盖已判分样本。falseCompletionRate 的分母为已判分且 Agent 自报成功的次数。passedDurationMs 单列独立通过任务的耗时。不能只截取成功日志作为对照。

## 指标

- 每个 job begin 新开一条记录。tasksFinished 只数有 end 的任务，tasksDiscarded 与 tasksIncomplete 单列。兼容字段 completionRate 是有 end 的任务中 ok=true 占比，reportedSuccessPerStart 以全部启动为分母。两者都不能替代外部验证。
- firstActionP50Ms 取每次运行首个可用的回合动作延迟。firstInputMs 取 task_usage 中任务开始至首次实际输入的时长。durationMs 包含失败、中断等有时长的任务。分位数采用最近秩法，按升序取第 ceil(p × n) 项。未知值不参与分位数，n 为有效样本数。
- turns 对应 PowerShell 的 Observations，sentTurns 对应 Turns。旧日志缺 sent 时按已发送处理。stageMs 各阶段可能重叠，不得相加推算墙钟耗时。连续 blocked/discarded 只提示排查，不能直接判活锁。decision.discard 是事件，不重复计入回合占比。
- 已知 Token 和费用仅累计 task_usage，后台工作不在其中。旧字段仅作兼容。未知调用、缺少费用或用量覆盖不明时不推算单位成功成本。costPerSuccessCny 使用自报成功数，independent.costPerPassCny 使用独立通过数。
- 先检查 issues、tasksIncomplete 和 usageRuns。孤立事件、重复摘要、重复请求、格式异常或无法归属的拦截需要核查。日志缺少 begin 时无法恢复完整任务。独立证据应在执行时留存。

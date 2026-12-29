import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  BookOpen,
  ChevronRight,
  Plus,
  RefreshCw,
  RotateCcw,
  Sparkles,
  Trash2,
  Workflow,
} from "lucide-react";

type MemoryHealth = "active" | "demoted" | "quarantined";
type RouteStats = {
  successCount: number;
  failCount: number;
  consecutiveFails: number;
  lastUsedAt: number;
  status: MemoryHealth;
};
type MemoryMeta = {
  successCount: number;
  failCount: number;
  consecutiveFails: number;
  updatedAt: number;
  lastUsedAt: number;
  status: MemoryHealth;
  previousBriefing?: string;
};
type Entry = {
  appKey: string;
  aliases?: string[];
  exeNames?: string[];
  briefing: string;
  verifiedRoutes: string[];
  userTips: string[];
  routeStats?: Record<string, RouteStats>;
  briefingMeta?: MemoryMeta;
};
type Books = Record<string, Entry>;

type WorkflowEntry = {
  id: string;
  title: string;
  triggers: string[];
  involvedApps: string[];
  steps: string[];
  caveats?: string[];
  expectedSignals?: string[];
  version?: number;
  previousSteps?: string[];
  autoLearned?: boolean;
  updatedAt?: number;
  successCount?: number;
  driftCount?: number;
  enabled: boolean;
};

const lines = (value: string) => value.split("\n").map((s) => s.trim()).filter(Boolean);
const csvOrLines = (value: string) =>
  value.split(/[\n,，]+/).map((s) => s.trim()).filter(Boolean);

function healthBadge(meta?: MemoryMeta): { label: string; tone: "warn" | "err" } | null {
  const status = meta?.status ?? "active";
  if (status === "quarantined") {
    return {
      label: `疑似过期·已隔离（连败 ${meta?.consecutiveFails ?? 3} 次）`,
      tone: "err",
    };
  }
  if (status === "demoted") {
    return {
      label: `已降权（连败 ${meta?.consecutiveFails ?? 2} 次）`,
      tone: "warn",
    };
  }
  return null;
}

export function Playbooks() {
  const [section, setSection] = useState<"apps" | "workflows">("apps");
  const [books, setBooks] = useState<Books>({});
  const [workflows, setWorkflows] = useState<WorkflowEntry[]>([]);
  const [status, setStatus] = useState("");
  const [busy, setBusy] = useState(true);
  const [deleting, setDeleting] = useState<string | null>(null);
  const [confirmClearAll, setConfirmClearAll] = useState(false);
  const [creatingWf, setCreatingWf] = useState(false);

  async function refreshAll() {
    setBusy(true);
    try {
      const [nextBooks, nextWfs] = await Promise.all([
        invoke<Books>("list_playbooks"),
        invoke<WorkflowEntry[]>("list_workflows").catch(() => [] as WorkflowEntry[]),
      ]);
      setBooks(nextBooks);
      setWorkflows(nextWfs);
      setStatus("");
      setDeleting(null);
      setConfirmClearAll(false);
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  async function requestBook(key: string, replacement?: Entry) {
    setBusy(true);
    try {
      const next = await invoke<Books>("update_playbook", {
        key,
        replacement: replacement ?? null,
      });
      setBooks(next);
      setStatus(replacement ? "已保存，下次任务生效" : "已删除该应用的记忆");
      setDeleting(null);
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  async function resetHealth(key: string) {
    setBusy(true);
    try {
      const next = await invoke<Books>("reset_playbook_health", { key });
      setBooks(next);
      setStatus(`已恢复「${key}」的健康状态并重新启用`);
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  async function saveWorkflow(workflow: WorkflowEntry) {
    setBusy(true);
    try {
      const next = await invoke<WorkflowEntry[]>("save_workflow", { workflow });
      setWorkflows(next);
      setCreatingWf(false);
      setStatus("工作流已保存，下次匹配触发词生效");
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  async function removeWorkflow(wf: WorkflowEntry) {
    setBusy(true);
    try {
      const next = await invoke<WorkflowEntry[]>("delete_workflow", { id: wf.id });
      setWorkflows(next);
      setDeleting(null);
      setStatus(`已删除工作流「${wf.title}」`);
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  async function handleClearAllMemory() {
    setBusy(true);
    try {
      await invoke("clear_all_memory");
      setBooks({});
      setWorkflows([]);
      setConfirmClearAll(false);
      setStatus("已清空全部应用记忆与跨应用工作流");
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  useEffect(() => {
    void refreshAll();
  }, []);

  const appEntries = Object.entries(books);

  return (
    <>
      <div className="page-header">
        <h1 className="page-title">应用记忆与工作流</h1>
        <p className="page-desc">
          单应用记忆支持中英文别名、非宿主进程锚点与连续失败自动降权；工作流保存在 workflows.json，支持后台异步蒸馏、界面改版自动自愈与一键清空。
        </p>
      </div>

      <div className="memory-toolbar">
        <div className="segmented" role="tablist" aria-label="记忆分类">
          <button
            type="button"
            role="tab"
            aria-selected={section === "apps"}
            className={`segmented-btn ${section === "apps" ? "active" : ""}`}
            onClick={() => {
              setSection("apps");
              setDeleting(null);
              setCreatingWf(false);
            }}
          >
            <span>单应用记忆</span>
            <span className="segmented-count">{appEntries.length}</span>
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={section === "workflows"}
            className={`segmented-btn ${section === "workflows" ? "active" : ""}`}
            onClick={() => {
              setSection("workflows");
              setDeleting(null);
            }}
          >
            <span>跨应用工作流</span>
            <span className="segmented-count">{workflows.length}</span>
          </button>
        </div>

        <div className="memory-toolbar-right">
          <button
            type="button"
            className="btn"
            disabled={busy}
            onClick={() => refreshAll()}
            title="刷新记忆列表"
          >
            <RefreshCw size={13} />
            <span>刷新</span>
          </button>
          {(appEntries.length > 0 || workflows.length > 0) &&
            (confirmClearAll ? (
              <>
                <button
                  type="button"
                  className="btn btn-danger"
                  disabled={busy}
                  onClick={handleClearAllMemory}
                >
                  确认清空全部
                </button>
                <button
                  type="button"
                  className="btn"
                  onClick={() => setConfirmClearAll(false)}
                >
                  取消
                </button>
              </>
            ) : (
              <button
                type="button"
                className="btn btn-ghost"
                disabled={busy}
                onClick={() => setConfirmClearAll(true)}
                title="清空全部应用记忆与工作流"
              >
                <Trash2 size={13} />
                <span>一键清空</span>
              </button>
            ))}
          {section === "workflows" && (
            <button
              type="button"
              className={`btn ${creatingWf ? "" : "btn-primary"}`}
              disabled={busy}
              onClick={() => setCreatingWf((v) => !v)}
            >
              <Plus size={14} />
              <span>{creatingWf ? "取消新建" : "新建工作流"}</span>
            </button>
          )}
        </div>
      </div>

      {(busy || status) && (
        <div className="memory-status-bar" role="status">
          <span>{busy ? "正在加载记忆…" : status}</span>
        </div>
      )}

      {section === "apps" && (
        <>
          {!busy && appEntries.length === 0 ? (
            <div className="memory-empty">
              <div className="memory-empty-icon">
                <BookOpen size={20} />
              </div>
              <div className="memory-empty-title">暂无单应用记忆</div>
              <p className="memory-empty-desc">
                完成任意多步桌面任务后，系统会在后台自动总结对应应用的快捷键、操作路径与非宿主进程锚点（命中隐私黑名单的任务绝不学习）。
              </p>
            </div>
          ) : (
            <div className="memory-list">
              {appEntries.map(([key, entry]) => {
                const badge = healthBadge(entry.briefingMeta);
                return (
                  <details className="memory-card" key={key}>
                    <summary>
                      <div className="memory-summary-left">
                        <ChevronRight size={15} className="memory-chevron" />
                        <span className="memory-summary-title">{key}</span>
                        <span className="memory-summary-meta">
                          {entry.verifiedRoutes.length} 条路径
                          {!entry.briefing.trim() ? " · 待补全指南" : ""}
                        </span>
                      </div>
                      <div className="memory-badges">
                        {(entry.exeNames?.length ?? 0) > 0 && (
                          <span className="badge-pill muted">{entry.exeNames![0]}</span>
                        )}
                        {badge && <span className={`badge-pill ${badge.tone}`}>{badge.label}</span>}
                      </div>
                    </summary>

                    <form
                      className="memory-form"
                      key={JSON.stringify(entry)}
                      onSubmit={(e) => {
                        e.preventDefault();
                        const form = new FormData(e.currentTarget);
                        void requestBook(key, {
                          ...entry,
                          appKey: key,
                          aliases: csvOrLines(String(form.get("aliases") ?? "")),
                          exeNames: csvOrLines(String(form.get("exeNames") ?? "")),
                          briefing: String(form.get("briefing") ?? "").trim(),
                          verifiedRoutes: lines(String(form.get("routes") ?? "")),
                          userTips: lines(String(form.get("tips") ?? "")),
                        });
                      }}
                    >
                      <div className="memory-grid-2">
                        <label className="memory-field">
                          <span>中英文别名（逗号或换行分隔）</span>
                          <input
                            name="aliases"
                            type="text"
                            className="input"
                            defaultValue={(entry.aliases ?? []).join(", ")}
                            placeholder="例如：WeChat, VS Code"
                          />
                        </label>
                        <label className="memory-field">
                          <span>专属进程名（自动排除通用宿主）</span>
                          <input
                            name="exeNames"
                            type="text"
                            className="input mono"
                            defaultValue={(entry.exeNames ?? []).join(", ")}
                            placeholder="例如：wechat.exe, code.exe"
                          />
                        </label>
                      </div>
                      <label className="memory-field">
                        <span>操作指南</span>
                        <textarea name="briefing" rows={4} defaultValue={entry.briefing} />
                      </label>
                      <label className="memory-field">
                        <span>已验证路径（每行一条）</span>
                        <textarea
                          name="routes"
                          rows={3}
                          defaultValue={entry.verifiedRoutes.join("\n")}
                        />
                      </label>
                      <label className="memory-field">
                        <span>用户提示（每行一条）</span>
                        <textarea name="tips" rows={2} defaultValue={entry.userTips.join("\n")} />
                      </label>
                      <div className="memory-actions">
                        <div className="memory-actions-group">
                          <button type="submit" className="btn btn-primary" disabled={busy}>
                            保存更改
                          </button>
                          {badge && (
                            <button
                              type="button"
                              className="btn"
                              disabled={busy}
                              onClick={() => resetHealth(key)}
                            >
                              <RotateCcw size={13} />
                              <span>恢复启用</span>
                            </button>
                          )}
                        </div>
                        <div className="memory-actions-group">
                          {deleting === key ? (
                            <>
                              <span style={{ fontSize: 12, color: "var(--err)" }}>
                                删除后无法撤销，确认？
                              </span>
                              <button
                                type="button"
                                className="btn btn-danger"
                                disabled={busy}
                                onClick={() => requestBook(key)}
                              >
                                确认删除
                              </button>
                              <button
                                type="button"
                                className="btn"
                                onClick={() => setDeleting(null)}
                              >
                                取消
                              </button>
                            </>
                          ) : (
                            <button
                              type="button"
                              className="btn btn-ghost"
                              disabled={busy}
                              onClick={() => setDeleting(key)}
                            >
                              <Trash2 size={13} />
                              <span>删除记忆</span>
                            </button>
                          )}
                        </div>
                      </div>
                    </form>
                  </details>
                );
              })}
            </div>
          )}
        </>
      )}

      {section === "workflows" && (
        <>
          {creatingWf && (
            <div className="memory-card" style={{ marginBottom: 14 }}>
              <form
                className="memory-form create-panel"
                onSubmit={(e) => {
                  e.preventDefault();
                  const form = new FormData(e.currentTarget);
                  void saveWorkflow({
                    id: "",
                    title: String(form.get("title") ?? "").trim(),
                    triggers: csvOrLines(String(form.get("triggers") ?? "")),
                    involvedApps: csvOrLines(String(form.get("involvedApps") ?? "")),
                    steps: lines(String(form.get("steps") ?? "")),
                    caveats: lines(String(form.get("caveats") ?? "")),
                    expectedSignals: csvOrLines(String(form.get("expectedSignals") ?? "")),
                    enabled: true,
                  });
                }}
              >
                <div className="memory-create-title">新建跨应用工作流</div>
                <div className="memory-grid-2">
                  <label className="memory-field">
                    <span>工作流名称</span>
                    <input
                      name="title"
                      type="text"
                      className="input"
                      required
                      placeholder="例如：每日仓库动态汇总"
                    />
                  </label>
                  <label className="memory-field">
                    <span>涉及应用（逗号分隔）</span>
                    <input
                      name="involvedApps"
                      type="text"
                      className="input"
                      placeholder="例如：Edge, 记事本"
                    />
                  </label>
                </div>
                <label className="memory-field">
                  <span>触发短语（逗号或换行分隔，至少 3 字）</span>
                  <input
                    name="triggers"
                    type="text"
                    className="input"
                    placeholder="例如：汇总今天仓库动态, 每日动态"
                  />
                </label>
                <label className="memory-field">
                  <span>语义步骤（每行一步，勿填死坐标）</span>
                  <textarea
                    name="steps"
                    rows={4}
                    required
                    placeholder={"在浏览器打开仓库 Issues 页查看今日新增条目\n切换到记事本整理要点并保存"}
                  />
                </label>
                <div className="memory-grid-2">
                  <label className="memory-field">
                    <span>避坑提示（可选，每行一条）</span>
                    <textarea name="caveats" rows={2} placeholder="例如：勿直接点击广告横幅" />
                  </label>
                  <label className="memory-field">
                    <span>预期成功标志（可选，逗号分隔）</span>
                    <input
                      name="expectedSignals"
                      type="text"
                      className="input"
                      placeholder="例如：已保存, 用量与模型"
                    />
                  </label>
                </div>
                <div className="memory-actions">
                  <div className="memory-actions-group">
                    <button type="submit" className="btn btn-primary" disabled={busy}>
                      创建工作流
                    </button>
                    <button
                      type="button"
                      className="btn"
                      onClick={() => setCreatingWf(false)}
                    >
                      取消
                    </button>
                  </div>
                </div>
              </form>
            </div>
          )}

          {!busy && !creatingWf && workflows.length === 0 && (
            <div className="memory-empty">
              <div className="memory-empty-icon">
                <Workflow size={20} />
              </div>
              <div className="memory-empty-title">暂无跨应用工作流</div>
              <p className="memory-empty-desc">
                完成任意多步桌面任务后，后台模型会自动剪枝试错并沉淀为可复用工作流；你也可以点击下方按钮手动创建常用流程。
              </p>
              <button
                type="button"
                className="btn btn-primary"
                style={{ marginTop: 8 }}
                onClick={() => setCreatingWf(true)}
              >
                <Plus size={14} />
                <span>新建工作流</span>
              </button>
            </div>
          )}

          {workflows.length > 0 && (
            <div className="memory-list">
              {workflows.map((wf) => (
                <details className="memory-card" key={wf.id}>
                  <summary>
                    <div className="memory-summary-left">
                      <ChevronRight size={15} className="memory-chevron" />
                      <span className="memory-summary-title">{wf.title}</span>
                      <span className="memory-summary-meta">{wf.steps.length} 步</span>
                    </div>
                    <div className="memory-badges">
                      {!wf.enabled && <span className="badge-pill muted">已停用</span>}
                      {wf.autoLearned && (
                        <span className="badge-pill info">
                          <Sparkles size={11} />
                          自动沉淀 v{wf.version ?? 1}
                          {(wf.successCount ?? 0) > 0 ? ` · ${wf.successCount}次` : ""}
                        </span>
                      )}
                      {(wf.driftCount ?? 0) > 0 && (
                        <span className="badge-pill warn">已自愈 {wf.driftCount} 次</span>
                      )}
                    </div>
                  </summary>

                  <form
                    className="memory-form"
                    key={JSON.stringify(wf)}
                    onSubmit={(e) => {
                      e.preventDefault();
                      const form = new FormData(e.currentTarget);
                      void saveWorkflow({
                        ...wf,
                        id: wf.id,
                        title: String(form.get("title") ?? "").trim(),
                        triggers: csvOrLines(String(form.get("triggers") ?? "")),
                        involvedApps: csvOrLines(String(form.get("involvedApps") ?? "")),
                        steps: lines(String(form.get("steps") ?? "")),
                        caveats: lines(String(form.get("caveats") ?? "")),
                        expectedSignals: csvOrLines(String(form.get("expectedSignals") ?? "")),
                        enabled: Boolean(form.get("enabled")),
                      });
                    }}
                  >
                    <div className="memory-grid-2">
                      <label className="memory-field">
                        <span>工作流名称</span>
                        <input
                          name="title"
                          type="text"
                          className="input"
                          defaultValue={wf.title}
                        />
                      </label>
                      <label className="memory-field">
                        <span>涉及应用（逗号分隔）</span>
                        <input
                          name="involvedApps"
                          type="text"
                          className="input"
                          defaultValue={wf.involvedApps.join(", ")}
                        />
                      </label>
                    </div>
                    <label className="memory-field">
                      <span>触发短语（逗号或换行分隔）</span>
                      <input
                        name="triggers"
                        type="text"
                        className="input"
                        defaultValue={wf.triggers.join(", ")}
                      />
                    </label>
                    <label className="memory-field">
                      <span>语义步骤（每行一步，自动过滤硬编码坐标）</span>
                      <textarea name="steps" rows={4} defaultValue={wf.steps.join("\n")} />
                    </label>
                    <div className="memory-grid-2">
                      <label className="memory-field">
                        <span>避坑提示（每行一条）</span>
                        <textarea
                          name="caveats"
                          rows={2}
                          defaultValue={(wf.caveats ?? []).join("\n")}
                        />
                      </label>
                      <label className="memory-field">
                        <span>预期成功标志（逗号分隔）</span>
                        <input
                          name="expectedSignals"
                          type="text"
                          className="input"
                          defaultValue={(wf.expectedSignals ?? []).join(", ")}
                        />
                      </label>
                    </div>
                    {(wf.previousSteps?.length ?? 0) > 0 && (
                      <div className="memory-prev-box">
                        上一版步骤备份：{wf.previousSteps!.join(" → ")}
                      </div>
                    )}
                    <label className="memory-toggle-row">
                      <span>启用此工作流触发匹配</span>
                      <span className="switch">
                        <input name="enabled" type="checkbox" defaultChecked={wf.enabled} />
                        <span className="slider" />
                      </span>
                    </label>
                    <div className="memory-actions">
                      <div className="memory-actions-group">
                        <button type="submit" className="btn btn-primary" disabled={busy}>
                          保存工作流
                        </button>
                      </div>
                      <div className="memory-actions-group">
                        {deleting === wf.id ? (
                          <>
                            <span style={{ fontSize: 12, color: "var(--err)" }}>
                              确认删除「{wf.title}」？
                            </span>
                            <button
                              type="button"
                              className="btn btn-danger"
                              disabled={busy}
                              onClick={() => removeWorkflow(wf)}
                            >
                              确认删除
                            </button>
                            <button
                              type="button"
                              className="btn"
                              onClick={() => setDeleting(null)}
                            >
                              取消
                            </button>
                          </>
                        ) : (
                          <button
                            type="button"
                            className="btn btn-ghost"
                            disabled={busy}
                            onClick={() => setDeleting(wf.id)}
                          >
                            <Trash2 size={13} />
                            <span>删除</span>
                          </button>
                        )}
                      </div>
                    </div>
                  </form>
                </details>
              ))}
            </div>
          )}
        </>
      )}
    </>
  );
}

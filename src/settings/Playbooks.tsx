import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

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
  enabled: boolean;
};

const lines = (value: string) => value.split("\n").map(s => s.trim()).filter(Boolean);
const csvOrLines = (value: string) =>
  value.split(/[\n,，]+/).map(s => s.trim()).filter(Boolean);

function healthBadge(meta?: MemoryMeta): { label: string; color: string; bg: string } | null {
  const status = meta?.status ?? "active";
  if (status === "quarantined") {
    return {
      label: `疑似过期·已隔离（连败 ${meta?.consecutiveFails ?? 3} 次）`,
      color: "#991b1b",
      bg: "#fee2e2",
    };
  }
  if (status === "demoted") {
    return {
      label: `已降权（连败 ${meta?.consecutiveFails ?? 2} 次）`,
      color: "#92400e",
      bg: "#fef3c7",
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
        original: books[key],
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

  async function saveWorkflow(original: WorkflowEntry | null, workflow: WorkflowEntry) {
    setBusy(true);
    try {
      const next = await invoke<WorkflowEntry[]>("save_workflow", { original, workflow });
      setWorkflows(next);
      setCreatingWf(false);
      setStatus("工作流已保存，下次匹配触发词生效");
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  async function removeWorkflow(original: WorkflowEntry) {
    setBusy(true);
    try {
      const next = await invoke<WorkflowEntry[]>("delete_workflow", { original });
      setWorkflows(next);
      setDeleting(null);
      setStatus("已删除跨应用工作流");
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  useEffect(() => { void refreshAll(); }, []);

  return <>
    <div className="page-header">
      <h1 className="page-title">应用记忆与工作流</h1>
      <p className="page-desc">
        单应用记忆支持中英文别名、非宿主进程锚点与连续失败自动降权/隔离；跨应用工作流独立保存在 workflows.json，执行时自动组合各单应用操作卡。
      </p>
    </div>

    <div className="memory-actions">
      <button
        type="button"
        className={`btn ${section === "apps" ? "primary" : ""}`}
        onClick={() => { setSection("apps"); setDeleting(null); }}
      >
        单应用记忆 ({Object.keys(books).length})
      </button>
      <button
        type="button"
        className={`btn ${section === "workflows" ? "primary" : ""}`}
        onClick={() => { setSection("workflows"); setDeleting(null); }}
      >
        跨应用工作流 ({workflows.length})
      </button>
      <button type="button" className="btn" disabled={busy} onClick={() => refreshAll()}>刷新</button>
      {section === "workflows" && (
        <button type="button" className="btn" disabled={busy} onClick={() => setCreatingWf(v => !v)}>
          {creatingWf ? "取消新建" : "+ 新建工作流"}
        </button>
      )}
      <span role="status">{busy ? "处理中…" : status}</span>
    </div>

    {section === "apps" && (
      <>
        {!busy && !status && !Object.keys(books).length && <p>暂无应用记忆</p>}
        {Object.entries(books).map(([key, entry]) => {
          const badge = healthBadge(entry.briefingMeta);
          return (
            <details className="memory-card" key={key}>
              <summary>
                <span>
                  {key} · {entry.verifiedRoutes.length} 条操作路径
                  {!entry.briefing.trim() && " · 待补全操作指南"}
                </span>
                {badge && (
                  <span
                    style={{
                      marginLeft: 8,
                      padding: "2px 8px",
                      borderRadius: 999,
                      fontSize: 11,
                      fontWeight: 600,
                      color: badge.color,
                      background: badge.bg,
                    }}
                  >
                    {badge.label}
                  </span>
                )}
              </summary>
              <form key={JSON.stringify(entry)} onSubmit={e => {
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
              }}>
                <label>
                  别名（逗号或换行分隔，用于精确匹配中英文名）
                  <input
                    name="aliases"
                    type="text"
                    className="input"
                    defaultValue={(entry.aliases ?? []).join(", ")}
                    placeholder="例如：WeChat, VS Code"
                  />
                </label>
                <label>
                  专属进程名（自动忽略浏览器/资源管理器等通用宿主）
                  <input
                    name="exeNames"
                    type="text"
                    className="input"
                    defaultValue={(entry.exeNames ?? []).join(", ")}
                    placeholder="例如：wechat.exe, code.exe"
                  />
                </label>
                <label>操作指南<textarea name="briefing" rows={5} defaultValue={entry.briefing} /></label>
                <label>参考步骤<textarea name="routes" rows={4} defaultValue={entry.verifiedRoutes.join("\n")} /></label>
                <label>用户提示（每行一条）<textarea name="tips" rows={3} defaultValue={entry.userTips.join("\n")} /></label>
                <div className="memory-actions">
                  {deleting === key ? <>
                    <span>删除此应用的全部记忆？无法撤销。</span>
                    <button type="button" className="btn" disabled={busy} onClick={() => requestBook(key)}>确认删除</button>
                    <button type="button" className="btn" onClick={() => setDeleting(null)}>取消</button>
                  </> : <>
                    <button type="submit" className="btn" disabled={busy}>保存</button>
                    {badge && (
                      <button type="button" className="btn" disabled={busy} onClick={() => resetHealth(key)}>
                        恢复启用
                      </button>
                    )}
                    <button type="button" className="btn" disabled={busy} onClick={() => setDeleting(key)}>删除记忆</button>
                  </>}
                </div>
              </form>
            </details>
          );
        })}
      </>
    )}

    {section === "workflows" && (
      <>
        {creatingWf && (
          <div className="memory-card" style={{ padding: 14 }}>
            <form onSubmit={e => {
              e.preventDefault();
              const form = new FormData(e.currentTarget);
              void saveWorkflow(null, {
                id: "",
                title: String(form.get("title") ?? "").trim(),
                triggers: csvOrLines(String(form.get("triggers") ?? "")),
                involvedApps: csvOrLines(String(form.get("involvedApps") ?? "")),
                steps: lines(String(form.get("steps") ?? "")),
                enabled: true,
              });
            }}>
              <label>工作流名称<input name="title" type="text" className="input" required placeholder="例如：每日仓库动态汇总" /></label>
              <label>触发短语（逗号或换行分隔，至少 3 字）<input name="triggers" type="text" className="input" placeholder="例如：汇总今天仓库动态, 每日动态" /></label>
              <label>涉及应用（逗号分隔，自动联动单应用记忆）<input name="involvedApps" type="text" className="input" placeholder="例如：Edge, 记事本" /></label>
              <label>宏观步骤（每行一步）<textarea name="steps" rows={4} required placeholder={"在浏览器打开仓库 Issues 页查看今日新增条目\n切换到记事本整理要点并保存"} /></label>
              <div className="memory-actions">
                <button type="submit" className="btn primary" disabled={busy}>创建工作流</button>
                <button type="button" className="btn" onClick={() => setCreatingWf(false)}>取消</button>
              </div>
            </form>
          </div>
        )}

        {!busy && !creatingWf && workflows.length === 0 && (
          <p>暂无跨应用工作流。点击「+ 新建工作流」显式保存常用的多软件流程，不会污染单应用记忆。</p>
        )}

        {workflows.map(wf => (
          <details className="memory-card" key={wf.id}>
            <summary>
              {wf.title} · {wf.steps.length} 步{!wf.enabled && " · 已停用"}
            </summary>
            <form key={JSON.stringify(wf)} onSubmit={e => {
              e.preventDefault();
              const form = new FormData(e.currentTarget);
              void saveWorkflow(wf, {
                id: wf.id,
                title: String(form.get("title") ?? "").trim(),
                triggers: csvOrLines(String(form.get("triggers") ?? "")),
                involvedApps: csvOrLines(String(form.get("involvedApps") ?? "")),
                steps: lines(String(form.get("steps") ?? "")),
                enabled: Boolean(form.get("enabled")),
              });
            }}>
              <label>工作流名称<input name="title" type="text" className="input" defaultValue={wf.title} /></label>
              <label>触发短语（逗号或换行分隔）<input name="triggers" type="text" className="input" defaultValue={wf.triggers.join(", ")} /></label>
              <label>涉及应用（逗号分隔）<input name="involvedApps" type="text" className="input" defaultValue={wf.involvedApps.join(", ")} /></label>
              <label>宏观步骤（每行一步）<textarea name="steps" rows={4} defaultValue={wf.steps.join("\n")} /></label>
              <label style={{ display: "flex", alignItems: "center", gap: 8, flexDirection: "row" }}>
                <input name="enabled" type="checkbox" defaultChecked={wf.enabled} />
                <span>启用此工作流触发匹配</span>
              </label>
              <div className="memory-actions">
                {deleting === wf.id ? <>
                  <span>确认删除工作流「{wf.title}」？</span>
                  <button type="button" className="btn" disabled={busy} onClick={() => removeWorkflow(wf)}>确认删除</button>
                  <button type="button" className="btn" onClick={() => setDeleting(null)}>取消</button>
                </> : <>
                  <button type="submit" className="btn" disabled={busy}>保存</button>
                  <button type="button" className="btn" disabled={busy} onClick={() => setDeleting(wf.id)}>删除</button>
                </>}
              </div>
            </form>
          </details>
        ))}
      </>
    )}
  </>;
}

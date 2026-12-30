import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  BookOpen,
  ChevronRight,
  Heart,
  MoreHorizontal,
  Plus,
  RotateCcw,
  Sparkles,
  Trash2,
  Workflow,
} from "lucide-react";
import type {
  ExperienceItem,
  MemoryOverview,
  OrganizeResult,
  UserPreference,
} from "../types";

type PlaybookEntry = {
  id?: string;
  appKey: string;
  aliases?: string[];
  exeNames?: string[];
  briefing: string;
  verifiedRoutes: string[];
  userTips: string[];
  experiences?: ExperienceItem[];
  updatedAt?: number;
};
type Books = Record<string, PlaybookEntry>;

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
  lastVerifiedAt?: number;
  successCount?: number;
  driftCount?: number;
  enabled: boolean;
};

interface PlaybooksProps {
  autoLearning: boolean;
  onToggleAutoLearning: (enabled: boolean) => Promise<void> | void;
}

const lines = (value: string) =>
  value
    .split("\n")
    .map((s) => s.trim())
    .filter(Boolean);

const csvOrLines = (value: string) =>
  value
    .split(/[\n,，]+/)
    .map((s) => s.trim())
    .filter(Boolean);

function fmtDateShort(ts?: number): string {
  if (!ts || ts <= 0) return "";
  const d = new Date(ts);
  return `${d.getMonth() + 1}月${d.getDate()}日`;
}

function fmtDateTimeShort(ts?: number): string {
  if (!ts || ts <= 0) return "";
  const d = new Date(ts);
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  return `${d.getMonth() + 1}月${d.getDate()}日 ${hh}:${mm}`;
}

function gentleStatusTag(exp: ExperienceItem): { label: string; tone: "muted" | "info" | "warn" } | null {
  if (exp.status === "quarantined") {
    return { label: "已暂停使用", tone: "warn" };
  }
  if (exp.status === "candidate") {
    return { label: "待验证", tone: "muted" };
  }
  if (exp.autoUpdatedAt && exp.autoUpdatedAt > 0 && exp.previousContent) {
    return { label: "已自动更新", tone: "info" };
  }
  return null;
}

function formatOriginText(item: {
  source?: string;
  userLocked?: boolean;
  evidenceSummary?: string;
  createdAt?: number;
  lastUsedAt?: number;
  lastVerifiedAt?: number;
}): string {
  const parts: string[] = [];
  if (item.userLocked || item.source === "user_explicit") {
    const d = fmtDateShort(item.createdAt);
    parts.push(d ? `由你在 ${d} 主动记住` : "由你主动添加");
  } else if (item.evidenceSummary?.trim()) {
    const d = fmtDateShort(item.createdAt);
    parts.push(d ? `${item.evidenceSummary.trim()}（${d}）` : item.evidenceSummary.trim());
  } else {
    const d = fmtDateShort(item.createdAt);
    parts.push(d ? `来自 ${d} 完成的一次任务` : "来自历史任务总结");
  }
  const used = fmtDateShort(item.lastVerifiedAt || item.lastUsedAt);
  if (used) {
    parts.push(`最近成功使用于 ${used}`);
  }
  return parts.join(" · ");
}

interface OrganizeProgressEvent {
  seq: number;
  stage: string;
  message: string;
  ok?: boolean | null;
}

// Tracks dismissed terminal organize-event sequence across Settings tab switches (P2-02)
let lastDismissedOrganizeSeq = 0;

export function Playbooks({ autoLearning, onToggleAutoLearning }: PlaybooksProps) {
  const [section, setSection] = useState<"prefs" | "apps" | "workflows">("prefs");
  const [prefs, setPrefs] = useState<UserPreference[]>([]);
  const [books, setBooks] = useState<Books>({});
  const [workflows, setWorkflows] = useState<WorkflowEntry[]>([]);
  const [overview, setOverview] = useState<MemoryOverview | null>(null);

  const [status, setStatus] = useState("");
  const [loadErrors, setLoadErrors] = useState<{
    prefs?: string;
    apps?: string;
    workflows?: string;
  }>({});
  const [busy, setBusy] = useState(true);
  const [organizing, setOrganizing] = useState(false);
  const [organizeProgress, setOrganizeProgress] = useState("");
  const [organizeError, setOrganizeError] = useState<{ seq: number; message: string } | null>(null);
  const lastAppliedSeqRef = useRef(0);

  // Header "..." menu & clear confirmation
  const [headerMenuOpen, setHeaderMenuOpen] = useState(false);
  const [confirmClearAll, setConfirmClearAll] = useState(false);

  // Per-item "..." menu & detail expansion
  const [openMenuId, setOpenMenuId] = useState<string | null>(null);
  const [detailIds, setDetailIds] = useState<Record<string, boolean>>({});

  // Inline preference add / edit
  const [addingPref, setAddingPref] = useState(false);
  const [newPrefText, setNewPrefText] = useState("");
  const [editingPrefId, setEditingPrefId] = useState<string | null>(null);
  const [editingPrefText, setEditingPrefText] = useState("");

  // Inline app experience add / edit
  const [addingExpApp, setAddingExpApp] = useState<string | null>(null);
  const [newExpText, setNewExpText] = useState("");
  const [editingExp, setEditingExp] = useState<{ appKey: string; id: string; text: string } | null>(
    null
  );

  // Inline workflow add / edit
  const [creatingWf, setCreatingWf] = useState(false);
  const [deletingWfId, setDeletingWfId] = useState<string | null>(null);

  async function refreshAll(silentStatus = false) {
    setBusy(true);
    try {
      // P2-03: use Promise.allSettled so corrupted JSON files surface explicit errors instead of showing empty!
      const [prefsRes, booksRes, wfsRes, ovRes] = await Promise.allSettled([
        invoke<UserPreference[]>("list_preferences"),
        invoke<Books>("list_playbooks"),
        invoke<WorkflowEntry[]>("list_workflows"),
        invoke<MemoryOverview>("get_memory_overview"),
      ]);
      const nextErrs: { prefs?: string; apps?: string; workflows?: string } = {};
      if (prefsRes.status === "fulfilled") {
        setPrefs(prefsRes.value);
      } else {
        nextErrs.prefs = String(prefsRes.reason);
      }
      if (booksRes.status === "fulfilled") {
        setBooks(booksRes.value);
      } else {
        nextErrs.apps = String(booksRes.reason);
      }
      if (wfsRes.status === "fulfilled") {
        setWorkflows(wfsRes.value);
      } else {
        nextErrs.workflows = String(wfsRes.reason);
      }
      if (ovRes.status === "fulfilled") {
        setOverview(ovRes.value);
      }
      setLoadErrors(nextErrs);
      if (!silentStatus) {
        setStatus("");
      }
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  useEffect(() => {
    void refreshAll();
    let cancelled = false;
    let unlistenFn: (() => void) | null = null;

    const applyProgressEvent = (payload: OrganizeProgressEvent | null | undefined, fromSnapshot: boolean) => {
      if (cancelled || !payload) return;
      // P2-02: monotonically reject older snapshots/events so an in-flight snapshot arriving
      // after a newer terminal `done` event can NEVER regress UI back to "整理中"
      if (payload.seq < lastAppliedSeqRef.current) return;
      if (fromSnapshot && payload.seq === lastAppliedSeqRef.current) return;
      lastAppliedSeqRef.current = payload.seq;

      if (payload.stage === "done") {
        setOrganizing(false);
        setOrganizeProgress("");
        if (payload.seq > lastDismissedOrganizeSeq) {
          if (payload.ok === false && payload.message) {
            setOrganizeError({ seq: payload.seq, message: payload.message });
            setStatus("");
          } else if (payload.ok === true && payload.message && !fromSnapshot) {
            setStatus(payload.message);
            setOrganizeError(null);
          }
        }
        if (!fromSnapshot) {
          void refreshAll(true);
        }
      } else {
        setOrganizing(true);
        setOrganizeError(null);
        setOrganizeProgress(payload.message || "正在整理记忆…");
      }
    };

    // P2-02: register event listener FIRST, then query current snapshot so no terminal `done`
    // event can slip through the window between snapshot fetch and listener attachment!
    void (async () => {
      try {
        const unlisten = await listen<OrganizeProgressEvent>(
          "memory-organize-progress",
          (e) => applyProgressEvent(e.payload, false)
        );
        if (cancelled) {
          unlisten();
          return;
        }
        unlistenFn = unlisten;
      } catch {
        // ignore listener error
      }
      try {
        const snap = await invoke<OrganizeProgressEvent | null>("get_memory_organize_status");
        applyProgressEvent(snap, true);
      } catch {
        // ignore snapshot query error
      }
    })();

    return () => {
      cancelled = true;
      if (unlistenFn) unlistenFn();
    };
  }, []);

  useEffect(() => {
    if (!openMenuId && !headerMenuOpen) return;
    const close = () => {
      setOpenMenuId(null);
      setHeaderMenuOpen(false);
    };
    window.addEventListener("click", close);
    return () => window.removeEventListener("click", close);
  }, [openMenuId, headerMenuOpen]);

  async function handleOrganizeNow() {
    setOrganizing(true);
    setOrganizeError(null);
    setOrganizeProgress("正在准备整理记忆…");
    setStatus("");
    try {
      const res = await invoke<OrganizeResult>("trigger_memory_organize");
      if (res.ok) {
        setStatus(res.message);
        setOrganizeError(null);
      } else {
        setOrganizeError((prev) => ({
          seq: Math.max(prev?.seq ?? 0, lastAppliedSeqRef.current),
          message: res.message,
        }));
        setStatus("");
      }
      await refreshAll(true);
    } catch (error) {
      setOrganizeError((prev) => ({
        seq: Math.max(prev?.seq ?? 0, lastAppliedSeqRef.current),
        message: `整理失败：${String(error)}（已有记忆已保留，可重试）`,
      }));
      setStatus("");
    } finally {
      setOrganizing(false);
      setOrganizeProgress("");
    }
  }

  async function handleClearAllMemory() {
    setBusy(true);
    try {
      await invoke("clear_all_memory");
      setPrefs([]);
      setBooks({});
      setWorkflows([]);
      setConfirmClearAll(false);
      setStatus("已清空全部个人偏好、应用经验与常用流程（历史执行轨迹已独立保留）");
      await refreshAll(true);
    } catch (error) {
      setStatus(`清空失败：${String(error)}`);
    } finally {
      setBusy(false);
    }
  }

  async function handleAddPref(e: React.FormEvent) {
    e.preventDefault();
    const val = newPrefText.trim();
    if (!val) return;
    setBusy(true);
    try {
      const next = await invoke<UserPreference[]>("save_preference", { id: null, content: val });
      setPrefs(next);
      setNewPrefText("");
      setAddingPref(false);
      setStatus("已记住这条偏好");
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  async function handleUpdatePref(id: string) {
    const val = editingPrefText.trim();
    if (!val) return;
    setBusy(true);
    try {
      const next = await invoke<UserPreference[]>("save_preference", { id, content: val });
      setPrefs(next);
      setEditingPrefId(null);
      setStatus("已更新偏好");
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  async function handleDeletePref(id: string) {
    setBusy(true);
    try {
      const next = await invoke<UserPreference[]>("delete_preference", { id });
      setPrefs(next);
      setOpenMenuId(null);
      setStatus("已忘记该偏好");
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  async function handleAddExp(appKey: string) {
    const val = newExpText.trim();
    if (!val) return;
    setBusy(true);
    try {
      const next = await invoke<Books>("save_experience_item", {
        appKey,
        expId: null,
        content: val,
        precondition: null,
      });
      setBooks(next);
      setNewExpText("");
      setAddingExpApp(null);
      setStatus("已添加到应用经验");
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  async function handleUpdateExp() {
    if (!editingExp || !editingExp.text.trim()) return;
    setBusy(true);
    try {
      const next = await invoke<Books>("save_experience_item", {
        appKey: editingExp.appKey,
        expId: editingExp.id,
        content: editingExp.text.trim(),
        precondition: null,
      });
      setBooks(next);
      setEditingExp(null);
      setStatus("已保存更改");
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  async function handleDeleteExp(appKey: string, expId: string) {
    setBusy(true);
    try {
      const next = await invoke<Books>("delete_experience_item", { appKey, expId });
      setBooks(next);
      setOpenMenuId(null);
      setStatus("已忘记该条经验");
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  async function handleRestoreExp(appKey: string, expId: string) {
    setBusy(true);
    try {
      const next = await invoke<Books>("restore_experience_version", { appKey, expId });
      setBooks(next);
      setOpenMenuId(null);
      setStatus("已恢复为上一版本");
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
      setStatus("常用流程已保存");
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
      setDeletingWfId(null);
      setStatus(`已删除流程「${wf.title}」`);
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  const appEntries = Object.entries(books).filter(
    ([, entry]) => (entry.experiences?.length ?? 0) > 0 || entry.briefing.trim().length > 0
  );
  const totalMemoryCount = prefs.length + appEntries.length + workflows.length;

  return (
    <>
      <div className="page-header">
        <div className="memory-header-row">
          <div>
            <h1 className="page-title">记忆</h1>
            <p className="page-desc">
              {overview && overview.lastDreamAt > 0
                ? `你可以随时修改或让它忘记任何记录 · 上次整理于 ${fmtDateTimeShort(overview.lastDreamAt)}`
                : "你也可以直接对悬浮条说“记住…”或“忘掉…”来管理记忆。"}
            </p>
          </div>
          <div className="memory-toolbar-right">
            <button
              type="button"
              className="btn"
              disabled={busy || organizing || totalMemoryCount === 0}
              onClick={handleOrganizeNow}
            >
              <Sparkles size={13} />
              <span>{organizing ? "整理中…" : "整理记忆"}</span>
            </button>
            <div className="more-menu-wrap" onClick={(e) => e.stopPropagation()}>
              <button
                type="button"
                className="btn btn-icon"
                aria-label="更多记忆操作"
                onClick={() => setHeaderMenuOpen((v) => !v)}
              >
                <MoreHorizontal size={15} />
              </button>
              {headerMenuOpen && (
                <div className="more-menu-popover">
                  <button
                    type="button"
                    className="more-menu-item danger"
                    disabled={totalMemoryCount === 0}
                    onClick={() => {
                      setHeaderMenuOpen(false);
                      setConfirmClearAll(true);
                    }}
                  >
                    <Trash2 size={13} />
                    <span>清空全部记忆</span>
                  </button>
                </div>
              )}
            </div>
          </div>
        </div>
      </div>

      {/* Single Master Toggle */}
      <div className="group" style={{ marginBottom: 16 }}>
        <div className="group-box">
          <div className="row">
            <div className="row-info">
              <div className="row-title">自动记住操作经验与偏好</div>
              <div className="row-sub">
                从任务中学习常用操作和你的偏好，并在电脑空闲时自动整理；关闭后已有记忆仍可正常使用。自动学习与整理会产生少量模型调用费用。
              </div>
            </div>
            <label className="switch">
              <input
                type="checkbox"
                checked={autoLearning}
                onChange={(e) => void onToggleAutoLearning(e.target.checked)}
              />
              <span className="slider" />
            </label>
          </div>
        </div>
      </div>

      {/* Clear All Confirmation Banner */}
      {confirmClearAll && (
        <div className="memory-confirm-banner" role="alertdialog">
          <div className="memory-confirm-text">
            <strong>确认清空全部记忆？</strong>
            <div style={{ marginTop: 2 }}>
              将清除全部「我的偏好」「应用经验」与「常用流程」，且不会从旧记录重新学回；独立的历史执行轨迹（traces）不受影响。
            </div>
          </div>
          <div className="memory-actions-group">
            <button
              type="button"
              className="btn btn-danger"
              disabled={busy}
              onClick={handleClearAllMemory}
            >
              确认清空
            </button>
            <button
              type="button"
              className="btn"
              onClick={() => setConfirmClearAll(false)}
            >
              取消
            </button>
          </div>
        </div>
      )}

      {/* 3 Simple Tabs */}
      <div className="memory-toolbar">
        <div className="segmented" role="tablist" aria-label="记忆分类">
          <button
            type="button"
            role="tab"
            aria-selected={section === "prefs"}
            className={`segmented-btn ${section === "prefs" ? "active" : ""}`}
            onClick={() => {
              setSection("prefs");
              setCreatingWf(false);
              setOpenMenuId(null);
            }}
          >
            <span>我的偏好</span>
            <span className="segmented-count">{prefs.length}</span>
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={section === "apps"}
            className={`segmented-btn ${section === "apps" ? "active" : ""}`}
            onClick={() => {
              setSection("apps");
              setCreatingWf(false);
              setOpenMenuId(null);
            }}
          >
            <span>应用经验</span>
            <span className="segmented-count">{appEntries.length}</span>
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={section === "workflows"}
            className={`segmented-btn ${section === "workflows" ? "active" : ""}`}
            onClick={() => {
              setSection("workflows");
              setOpenMenuId(null);
            }}
          >
            <span>常用流程</span>
            <span className="segmented-count">{workflows.length}</span>
          </button>
        </div>

        {section === "workflows" && (
          <button
            type="button"
            className={`btn ${creatingWf ? "" : "btn-primary"}`}
            disabled={busy}
            onClick={() => setCreatingWf((v) => !v)}
          >
            <Plus size={14} />
            <span>{creatingWf ? "取消" : "新建流程"}</span>
          </button>
        )}
      </div>

      {organizing && organizeProgress && (
        <div className="memory-status-bar" role="status">
          <span>{organizeProgress}</span>
        </div>
      )}

      {organizeError && !organizing && (
        <div
          className="memory-status-bar"
          role="alert"
          style={{
            display: "flex",
            alignItems: "center",
            justifyContent: "space-between",
            gap: 10,
          }}
        >
          <span>{organizeError.message}</span>
          <div style={{ display: "flex", gap: 6, flexShrink: 0 }}>
            <button
              type="button"
              className="btn"
              style={{ height: 24, padding: "0 10px", fontSize: 12 }}
              onClick={handleOrganizeNow}
            >
              重试
            </button>
            <button
              type="button"
              className="btn"
              style={{ height: 24, padding: "0 8px", fontSize: 12 }}
              onClick={() => {
                if (organizeError.seq > lastDismissedOrganizeSeq) {
                  lastDismissedOrganizeSeq = organizeError.seq;
                }
                setOrganizeError(null);
              }}
            >
              关闭
            </button>
          </div>
        </div>
      )}

      {status && (
        <div className="memory-status-bar" role="status">
          <span>{status}</span>
        </div>
      )}

      {(loadErrors.prefs || loadErrors.apps || loadErrors.workflows) && (
        <div className="memory-confirm-banner" role="alert">
          <div className="memory-confirm-text">
            <strong>部分记忆文件读取失败（已拒绝用空库覆盖以保护数据）</strong>
            <div style={{ marginTop: 4, fontSize: 12 }}>
              {[loadErrors.prefs, loadErrors.apps, loadErrors.workflows].filter(Boolean).join("；")}
            </div>
          </div>
          <button type="button" className="btn" onClick={() => void refreshAll()}>
            重试加载
          </button>
        </div>
      )}

      {/* TAB 1: MY PREFERENCES */}
      {section === "prefs" && (
        <div className="group">
          <div className="group-box">
            {loadErrors.prefs ? (
              <div className="memory-empty" style={{ border: "none", borderRadius: 0 }}>
                <div className="memory-empty-title">偏好文件读取异常</div>
                <p className="memory-empty-desc">
                  已锁定该分区的修改以避免覆盖损坏文件，请先修复或备份本地 preferences.json。
                </p>
              </div>
            ) : prefs.length === 0 && !addingPref ? (
              <div className="memory-empty" style={{ border: "none", borderRadius: 0 }}>
                <div className="memory-empty-icon">
                  <Heart size={19} />
                </div>
                <div className="memory-empty-title">还没有记录你的个人偏好</div>
                <p className="memory-empty-desc">
                  添加你的常用习惯（例如“默认使用 Edge 浏览器”“下载的文件优先保存到 D 盘”），也可以直接在悬浮条说“记住，…”。
                </p>
              </div>
            ) : (
              prefs.map((p) => {
                const isEditing = editingPrefId === p.id;
                const showDetail = Boolean(detailIds[p.id]);
                const menuKey = `pref-${p.id}`;
                return (
                  <div className="memory-simple-row" key={p.id}>
                    {isEditing ? (
                      <div className="memory-inline-edit">
                        <input
                          className="input full"
                          value={editingPrefText}
                          onChange={(e) => setEditingPrefText(e.target.value)}
                          onKeyDown={(e) => {
                            if (e.key === "Enter") void handleUpdatePref(p.id);
                            if (e.key === "Escape") setEditingPrefId(null);
                          }}
                          autoFocus
                        />
                        <button
                          type="button"
                          className="btn btn-primary"
                          disabled={busy}
                          onClick={() => void handleUpdatePref(p.id)}
                        >
                          保存
                        </button>
                        <button
                          type="button"
                          className="btn"
                          onClick={() => setEditingPrefId(null)}
                        >
                          取消
                        </button>
                      </div>
                    ) : (
                      <>
                        <div className="memory-simple-body">
                          <div className="memory-simple-text">
                            <span>{p.content}</span>
                            {p.status === "candidate" && !p.userLocked && (
                              <span className="badge-pill muted" style={{ marginLeft: 8 }}>
                                待验证
                              </span>
                            )}
                          </div>
                          {showDetail && (
                            <div className="memory-detail-line">{formatOriginText(p)}</div>
                          )}
                        </div>
                        <div className="more-menu-wrap" onClick={(e) => e.stopPropagation()}>
                          <button
                            type="button"
                            className="btn-dot-icon"
                            aria-label="更多操作"
                            onClick={() =>
                              setOpenMenuId((cur) => (cur === menuKey ? null : menuKey))
                            }
                          >
                            <MoreHorizontal size={15} />
                          </button>
                          {openMenuId === menuKey && (
                            <div className="more-menu-popover">
                              <button
                                type="button"
                                className="more-menu-item"
                                onClick={() => {
                                  setEditingPrefId(p.id);
                                  setEditingPrefText(p.content);
                                  setOpenMenuId(null);
                                }}
                              >
                                编辑
                              </button>
                              <button
                                type="button"
                                className="more-menu-item"
                                onClick={() => {
                                  setDetailIds((d) => ({ ...d, [p.id]: !d[p.id] }));
                                  setOpenMenuId(null);
                                }}
                              >
                                {showDetail ? "收起详情" : "查看详情"}
                              </button>
                              <button
                                type="button"
                                className="more-menu-item danger"
                                onClick={() => void handleDeletePref(p.id)}
                              >
                                忘记
                              </button>
                            </div>
                          )}
                        </div>
                      </>
                    )}
                  </div>
                );
              })
            )}

            {!loadErrors.prefs &&
              (addingPref ? (
              <form className="memory-simple-row" onSubmit={handleAddPref}>
                <div className="memory-inline-edit">
                  <input
                    className="input full"
                    placeholder="例如：下载的文件优先保存到 D 盘"
                    value={newPrefText}
                    onChange={(e) => setNewPrefText(e.target.value)}
                    autoFocus
                  />
                  <button type="submit" className="btn btn-primary" disabled={busy}>
                    保存
                  </button>
                  <button
                    type="button"
                    className="btn"
                    onClick={() => {
                      setAddingPref(false);
                      setNewPrefText("");
                    }}
                  >
                    取消
                  </button>
                </div>
              </form>
            ) : (
              <div className="memory-add-footer">
                <button
                  type="button"
                  className="btn btn-ghost"
                  onClick={() => setAddingPref(true)}
                >
                  <Plus size={14} />
                  <span>添加偏好</span>
                </button>
              </div>
            ))}
          </div>
        </div>
      )}

      {/* TAB 2: APP EXPERIENCES */}
      {section === "apps" && (
        <>
          {!busy && appEntries.length === 0 ? (
            <div className="memory-empty">
              <div className="memory-empty-icon">
                <BookOpen size={20} />
              </div>
              <div className="memory-empty-title">暂无应用经验</div>
              <p className="memory-empty-desc">
                用它完成几次操作后，会自动记住不同软件的快捷操作与避坑经验，下次用同一个软件会更顺手（涉及隐私窗口的任务绝不学习）。
              </p>
            </div>
          ) : (
            <div className="memory-list">
              {appEntries.map(([appKey, entry]) => {
                const items = entry.experiences ?? [];
                return (
                  <details className="memory-card" key={appKey} open={appEntries.length <= 2}>
                    <summary>
                      <div className="memory-summary-left">
                        <ChevronRight size={15} className="memory-chevron" />
                        <span className="memory-summary-title">{appKey}</span>
                        <span className="memory-summary-meta">{items.length} 条经验</span>
                      </div>
                    </summary>

                    <div className="memory-exp-list">
                      {items.length === 0 && entry.briefing.trim() && (
                        <div className="memory-simple-row">
                          <div className="memory-simple-body">
                            <div className="memory-simple-text">{entry.briefing}</div>
                          </div>
                        </div>
                      )}

                      {items.map((exp) => {
                        const isEditing =
                          editingExp?.appKey === appKey && editingExp?.id === exp.id;
                        const tag = gentleStatusTag(exp);
                        const showDetail = Boolean(detailIds[exp.id]);
                        const menuKey = `exp-${exp.id}`;
                        return (
                          <div className="memory-simple-row" key={exp.id}>
                            {isEditing ? (
                              <div className="memory-inline-edit">
                                <input
                                  className="input full"
                                  value={editingExp.text}
                                  onChange={(e) =>
                                    setEditingExp({ ...editingExp, text: e.target.value })
                                  }
                                  onKeyDown={(e) => {
                                    if (e.key === "Enter") void handleUpdateExp();
                                    if (e.key === "Escape") setEditingExp(null);
                                  }}
                                  autoFocus
                                />
                                <button
                                  type="button"
                                  className="btn btn-primary"
                                  disabled={busy}
                                  onClick={() => void handleUpdateExp()}
                                >
                                  保存
                                </button>
                                <button
                                  type="button"
                                  className="btn"
                                  onClick={() => setEditingExp(null)}
                                >
                                  取消
                                </button>
                              </div>
                            ) : (
                              <>
                                <div className="memory-simple-body">
                                  <div className="memory-simple-text">
                                    <span>{exp.content}</span>
                                    {tag && (
                                      <span
                                        className={`badge-pill ${tag.tone}`}
                                        style={{ marginLeft: 8 }}
                                      >
                                        {tag.label}
                                      </span>
                                    )}
                                  </div>
                                  {exp.precondition?.trim() && (
                                    <div className="memory-sub-line">
                                      适用条件：{exp.precondition.trim()}
                                    </div>
                                  )}
                                  {showDetail && (
                                    <div className="memory-detail-line">
                                      {formatOriginText(exp)}
                                    </div>
                                  )}
                                </div>
                                <div
                                  className="more-menu-wrap"
                                  onClick={(e) => e.stopPropagation()}
                                >
                                  <button
                                    type="button"
                                    className="btn-dot-icon"
                                    aria-label="更多操作"
                                    onClick={() =>
                                      setOpenMenuId((cur) => (cur === menuKey ? null : menuKey))
                                    }
                                  >
                                    <MoreHorizontal size={15} />
                                  </button>
                                  {openMenuId === menuKey && (
                                    <div className="more-menu-popover">
                                      <button
                                        type="button"
                                        className="more-menu-item"
                                        onClick={() => {
                                          setEditingExp({
                                            appKey,
                                            id: exp.id,
                                            text: exp.content,
                                          });
                                          setOpenMenuId(null);
                                        }}
                                      >
                                        编辑
                                      </button>
                                      <button
                                        type="button"
                                        className="more-menu-item"
                                        onClick={() => {
                                          setDetailIds((d) => ({ ...d, [exp.id]: !d[exp.id] }));
                                          setOpenMenuId(null);
                                        }}
                                      >
                                        {showDetail ? "收起详情" : "查看详情"}
                                      </button>
                                      {exp.previousContent && (
                                        <button
                                          type="button"
                                          className="more-menu-item"
                                          onClick={() => void handleRestoreExp(appKey, exp.id)}
                                        >
                                          <RotateCcw size={12} />
                                          <span>恢复旧版</span>
                                        </button>
                                      )}
                                      <button
                                        type="button"
                                        className="more-menu-item danger"
                                        onClick={() => void handleDeleteExp(appKey, exp.id)}
                                      >
                                        忘记
                                      </button>
                                    </div>
                                  )}
                                </div>
                              </>
                            )}
                          </div>
                        );
                      })}

                      {addingExpApp === appKey ? (
                        <div className="memory-simple-row">
                          <div className="memory-inline-edit">
                            <input
                              className="input full"
                              placeholder={`添加一条 ${appKey} 的操作技巧…`}
                              value={newExpText}
                              onChange={(e) => setNewExpText(e.target.value)}
                              onKeyDown={(e) => {
                                if (e.key === "Enter") void handleAddExp(appKey);
                                if (e.key === "Escape") {
                                  setAddingExpApp(null);
                                  setNewExpText("");
                                }
                              }}
                              autoFocus
                            />
                            <button
                              type="button"
                              className="btn btn-primary"
                              disabled={busy}
                              onClick={() => void handleAddExp(appKey)}
                            >
                              添加
                            </button>
                            <button
                              type="button"
                              className="btn"
                              onClick={() => {
                                setAddingExpApp(null);
                                setNewExpText("");
                              }}
                            >
                              取消
                            </button>
                          </div>
                        </div>
                      ) : (
                        <div className="memory-add-footer">
                          <button
                            type="button"
                            className="btn btn-ghost"
                            onClick={() => {
                              setAddingExpApp(appKey);
                              setNewExpText("");
                            }}
                          >
                            <Plus size={13} />
                            <span>添加一条经验</span>
                          </button>
                        </div>
                      )}
                    </div>
                  </details>
                );
              })}
            </div>
          )}
        </>
      )}

      {/* TAB 3: COMMON WORKFLOWS */}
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
                    expectedSignals: [],
                    enabled: true,
                  });
                }}
              >
                <div className="memory-create-title">新建常用流程</div>
                <div className="memory-grid-2">
                  <label className="memory-field">
                    <span>流程名称</span>
                    <input
                      name="title"
                      type="text"
                      className="input"
                      required
                      placeholder="例如：将 Excel 表格导出为 PDF"
                    />
                  </label>
                  <label className="memory-field">
                    <span>涉及软件（选填，逗号分隔）</span>
                    <input
                      name="involvedApps"
                      type="text"
                      className="input"
                      placeholder="例如：Excel, 微信"
                    />
                  </label>
                </div>
                <label className="memory-field">
                  <span>常用说法（选填，逗号分隔）</span>
                  <input
                    name="triggers"
                    type="text"
                    className="input"
                    placeholder="例如：导出 PDF, 发周报"
                  />
                </label>
                <label className="memory-field">
                  <span>主要步骤（每行一步）</span>
                  <textarea
                    name="steps"
                    rows={4}
                    required
                    placeholder={"检查打印区域并确认页面方向\n从文件菜单导出为 PDF 并保存到 D 盘"}
                  />
                </label>
                <div className="memory-actions">
                  <div className="memory-actions-group">
                    <button type="submit" className="btn btn-primary" disabled={busy}>
                      保存流程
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
              <div className="memory-empty-title">暂无常用流程</div>
              <p className="memory-empty-desc">
                完成跨软件多步任务后会自动总结为常用流程，下次一句话就能更快完成。
              </p>
              <button
                type="button"
                className="btn btn-primary"
                style={{ marginTop: 8 }}
                onClick={() => setCreatingWf(true)}
              >
                <Plus size={14} />
                <span>新建流程</span>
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
                      {(wf.driftCount ?? 0) > 0 && (
                        <span className="badge-pill info">已自动更新</span>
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
                        enabled: Boolean(form.get("enabled")),
                      });
                    }}
                  >
                    <div className="memory-grid-2">
                      <label className="memory-field">
                        <span>流程名称</span>
                        <input
                          name="title"
                          type="text"
                          className="input"
                          defaultValue={wf.title}
                        />
                      </label>
                      <label className="memory-field">
                        <span>涉及软件</span>
                        <input
                          name="involvedApps"
                          type="text"
                          className="input"
                          defaultValue={wf.involvedApps.join(", ")}
                        />
                      </label>
                    </div>
                    <label className="memory-field">
                      <span>常用说法</span>
                      <input
                        name="triggers"
                        type="text"
                        className="input"
                        defaultValue={wf.triggers.join(", ")}
                      />
                    </label>
                    <label className="memory-field">
                      <span>主要步骤（每行一步）</span>
                      <textarea name="steps" rows={4} defaultValue={wf.steps.join("\n")} />
                    </label>
                    {(wf.previousSteps?.length ?? 0) > 0 && (
                      <div className="memory-prev-box">
                        上一版步骤：{wf.previousSteps!.join(" → ")}
                      </div>
                    )}
                    <label className="memory-toggle-row">
                      <span>启用此流程</span>
                      <span className="switch">
                        <input name="enabled" type="checkbox" defaultChecked={wf.enabled} />
                        <span className="slider" />
                      </span>
                    </label>
                    <div className="memory-actions">
                      <div className="memory-actions-group">
                        <button type="submit" className="btn btn-primary" disabled={busy}>
                          保存修改
                        </button>
                        {(wf.previousSteps?.length ?? 0) > 0 && (
                          <button
                            type="button"
                            className="btn"
                            disabled={busy}
                            onClick={() =>
                              void saveWorkflow({
                                ...wf,
                                steps: wf.previousSteps!,
                                previousSteps: undefined,
                              })
                            }
                          >
                            <RotateCcw size={13} />
                            <span>恢复旧版</span>
                          </button>
                        )}
                      </div>
                      <div className="memory-actions-group">
                        {deletingWfId === wf.id ? (
                          <>
                            <button
                              type="button"
                              className="btn btn-danger"
                              disabled={busy}
                              onClick={() => void removeWorkflow(wf)}
                            >
                              确认忘记
                            </button>
                            <button
                              type="button"
                              className="btn"
                              onClick={() => setDeletingWfId(null)}
                            >
                              取消
                            </button>
                          </>
                        ) : (
                          <button
                            type="button"
                            className="btn btn-ghost"
                            disabled={busy}
                            onClick={() => setDeletingWfId(wf.id)}
                          >
                            <Trash2 size={13} />
                            <span>忘记</span>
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

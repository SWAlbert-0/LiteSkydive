import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

type Entry = { appKey: string; briefing: string; verifiedRoutes: string[]; userTips: string[] };
type Books = Record<string, Entry>;
const lines = (value: string) => value.split("\n").map(s => s.trim()).filter(Boolean);

export function Playbooks() {
  const [books, setBooks] = useState<Books>({});
  const [status, setStatus] = useState("");
  const [busy, setBusy] = useState(true);
  const [deleting, setDeleting] = useState<string | null>(null);

  async function request(key?: string, replacement?: Entry) {
    setBusy(true);
    try {
      const next = key === undefined
        ? await invoke<Books>("list_playbooks")
        : await invoke<Books>("update_playbook", { key, original: books[key], replacement: replacement ?? null });
      setBooks(next);
      setStatus(key === undefined ? "" : replacement ? "已保存，下次任务生效" : "已删除该应用的记忆");
      setDeleting(null);
    } catch (error) {
      setStatus(String(error));
    } finally {
      setBusy(false);
    }
  }

  useEffect(() => { void request(); }, []);

  return <>
    <div className="page-header">
      <h1 className="page-title">应用记忆</h1>
      <p className="page-desc">按应用管理本机记忆。每条操作路径单独一行，使用“前提：所在界面；操作：入口和步骤”。缺少格式或包含坐标对的旧记录会保留，但不参与决策。</p>
    </div>
    <div className="memory-actions">
      <button className="btn" disabled={busy} onClick={() => request()}>刷新</button>
      <span role="status">{busy ? "处理中…" : status}</span>
    </div>
    {!busy && !status && !Object.keys(books).length && <p>暂无应用记忆</p>}
    {Object.entries(books).map(([key, entry]) => (
      <details className="memory-card" key={key}>
        <summary>{key} · {entry.verifiedRoutes.length} 条操作路径{!entry.briefing.trim() && " · 待补全操作指南"}</summary>
        <form key={JSON.stringify(entry)} onSubmit={e => {
          e.preventDefault();
          const form = new FormData(e.currentTarget);
          void request(key, {
            appKey: key, briefing: String(form.get("briefing")).trim(),
            verifiedRoutes: lines(String(form.get("routes"))), userTips: lines(String(form.get("tips"))),
          });
        }}>
          <label>操作指南<textarea name="briefing" rows={6} defaultValue={entry.briefing} /></label>
          <label>参考步骤<textarea name="routes" rows={4} defaultValue={entry.verifiedRoutes.join("\n")} /></label>
          <label>用户提示（每行一条）<textarea name="tips" rows={3} defaultValue={entry.userTips.join("\n")} /></label>
          <div className="memory-actions">
            {deleting === key ? <>
              <span>删除此应用的全部记忆？无法撤销。</span>
              <button type="button" className="btn" disabled={busy} onClick={() => request(key)}>确认删除</button>
              <button type="button" className="btn" onClick={() => setDeleting(null)}>取消</button>
            </> : <>
              <button type="submit" className="btn" disabled={busy}>保存</button>
              <button type="button" className="btn" disabled={busy} onClick={() => setDeleting(key)}>删除记忆</button>
            </>}
          </div>
        </form>
      </details>
    ))}
  </>;
}

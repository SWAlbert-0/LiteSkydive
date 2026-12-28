import React, { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  SlidersHorizontal,
  BookOpen,
  BarChart3,
  Monitor,
  Keyboard,
  Layers,
  Shield,
  Sun,
  Moon,
  Navigation,
  ChevronDown,
  Check,
} from "lucide-react";
import type {
  AppConfig,
  CaptureResult,
  ConnectionTestResult,
  HookSignal,
  MonitorInfo,
  ProviderProfile,
  RuntimeState,
  UsageStatsSnapshot,
} from "../types";

import { Playbooks } from "./Playbooks";
import { useWindowEscape } from "../useWindowEscape";

type TabId = "memory" | "model" | "usage" | "capture" | "voice" | "overlay" | "safety";

const ACCENT_COLORS = ["#2563eb", "#111113", "#059669", "#d97706", "#e11d48"];

const PROVIDER_MODEL_PRESETS: Record<string, { realtime: string[]; vision: string[]; planner: string[] }> = {
  bailian: {
    realtime: ["qwen3.8-omni-flash-realtime", "qwen3.5-omni-flash-realtime", "qwen3.5-omni-plus-realtime"],
    vision: ["qwen3.8-27b", "qwen3.8-flash", "qwen3.7-flash", "gui-plus"],
    planner: ["qwen4-max", "qwen3.8-max", "qwen4-35b-a3b"],
  },
  modelbest: {
    realtime: ["MiniCPM-V-4.7-35B-A3B", "MiniCPM-o-5.5"],
    vision: ["MiniCPM-V-4.7-35B-A3B"],
    planner: [],
  },
  volcengine: {
    realtime: [],
    vision: ["doubao-1-5-ui-tars-250428", "doubao-seed-1-6-vision-250815", "doubao-1-5-vision-pro-32k"],
    planner: ["doubao-seed-1-6-250615", "doubao-1-5-pro-32k"],
  },
  zhipu: {
    realtime: [],
    vision: ["glm-4.6v", "glm-4.5v", "glm-4.1v-thinking-flash"],
    planner: ["glm-4.7", "glm-4.5", "glm-4-plus"],
  },
  deepseek: {
    realtime: [],
    vision: ["deepseek-chat"],
    planner: ["deepseek-chat", "deepseek-reasoner"],
  },
  moonshot: {
    realtime: [],
    vision: ["kimi-k2.5", "moonshot-v1-32k-vision-preview"],
    planner: ["kimi-k2.5", "kimi-k2-0905-preview"],
  },
  minimax: {
    realtime: [],
    vision: ["MiniMax-M4", "MiniMax-M4-Highspeed", "MiniMax-M3.1-Flash", "MiniMax-M3", "MiniMax-M2.5"],
    planner: ["MiniMax-M4", "MiniMax-M4-Highspeed", "MiniMax-M3.1-Flash", "MiniMax-M3", "MiniMax-M2.5"],
  },
  openai: {
    realtime: ["gpt-realtime", "gpt-4o-realtime-preview"],
    vision: ["gpt-4.1", "gpt-4o", "gpt-5.4"],
    planner: ["gpt-5.4", "gpt-4.1", "o4-mini"],
  },
  ollama: {
    realtime: [],
    vision: ["qwen2.5vl:7b", "qwen2.5vl:32b", "llama3.2-vision"],
    planner: ["qwen3:14b", "qwen2.5:14b", "deepseek-r1:14b"],
  },
};

function describeProtocol(cfg: AppConfig): { id: string; label: string } {
  if (cfg.executionEngine === "http_vlm") {
    return { id: "vision-sse", label: "标准视觉流 (HTTP SSE)" };
  }
  const m = (cfg.realtimeModel || "").toLowerCase();
  if (cfg.realtimeProvider === "modelbest") {
    if (m.includes("minicpm-o")) {
      return { id: "omni-fc", label: "MiniCPM-o 全双工 FC (WebSocket)" };
    }
    return { id: "vision-sse", label: "标准视觉流 (ModelBest SSE)" };
  }
  if (cfg.realtimeProvider === "bailian" || cfg.realtimeProvider === "openai") {
    return { id: "qwen-ws", label: "Qwen / OpenAI 实时流 (WebSocket)" };
  }
  return { id: "vision-sse", label: "标准视觉流 (HTTP SSE)" };
}

function detectPresetId(cfg: AppConfig): "standard_vision" | "duplex_omni" | "qwen_realtime" | "custom" {
  const plannerIsM4 =
    Boolean(cfg.plannerEnabled) &&
    cfg.deepPlannerProvider === "minimax" &&
    cfg.deepPlannerModel === "MiniMax-M4";
  const visionOff = !cfg.visionEnabled;
  if (
    cfg.executionEngine !== "http_vlm" &&
    cfg.realtimeProvider === "modelbest" &&
    cfg.realtimeModel === "MiniCPM-V-4.7-35B-A3B" &&
    plannerIsM4 &&
    visionOff
  ) {
    return "standard_vision";
  }
  if (
    cfg.executionEngine !== "http_vlm" &&
    cfg.realtimeProvider === "modelbest" &&
    cfg.realtimeModel === "MiniCPM-o-5.5" &&
    plannerIsM4 &&
    visionOff
  ) {
    return "duplex_omni";
  }
  if (
    cfg.executionEngine !== "http_vlm" &&
    cfg.realtimeProvider === "bailian" &&
    cfg.realtimeModel === "qwen3.8-omni-flash-realtime" &&
    plannerIsM4 &&
    visionOff
  ) {
    return "qwen_realtime";
  }
  return "custom";
}

function fmtNum(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(2)}M`;
  if (n >= 10_000) return `${(n / 1_000).toFixed(1)}K`;
  return n.toLocaleString();
}

function fmtCost(cny: number): string {
  if (cny === 0) return "¥0.00";
  if (cny < 0.01) return `¥${cny.toFixed(4)}`;
  return `¥${cny.toFixed(3)}`;
}

interface ModelComboBoxProps {
  value: string;
  onChange: (next: string) => void;
  fetchedModels: string[];
  presetModels: string[];
  placeholder?: string;
}

function ModelComboBox({
  value,
  onChange,
  fetchedModels,
  presetModels,
  placeholder,
}: ModelComboBoxProps) {
  const [open, setOpen] = useState(false);
  const [searching, setSearching] = useState(false);
  const [menuStyle, setMenuStyle] = useState<React.CSSProperties>({});
  const wrapRef = useRef<HTMLDivElement | null>(null);
  const menuRef = useRef<HTMLDivElement | null>(null);

  function updateMenuPosition() {
    if (!wrapRef.current) return;
    const rect = wrapRef.current.getBoundingClientRect();
    const spaceBelow = window.innerHeight - rect.bottom - 14;
    const spaceAbove = rect.top - 14;
    const openUpward = spaceBelow < 240 && spaceAbove > spaceBelow;
    const maxHeight = Math.max(
      140,
      Math.min(320, openUpward ? spaceAbove : spaceBelow)
    );
    if (openUpward) {
      setMenuStyle({
        position: "fixed",
        left: rect.left,
        width: rect.width,
        bottom: window.innerHeight - rect.top + 4,
        maxHeight,
      });
    } else {
      setMenuStyle({
        position: "fixed",
        left: rect.left,
        width: rect.width,
        top: rect.bottom + 4,
        maxHeight,
      });
    }
  }

  useEffect(() => {
    if (!open) return;
    updateMenuPosition();
    function onDocClick(e: MouseEvent) {
      const target = e.target as Node;
      if (
        wrapRef.current &&
        !wrapRef.current.contains(target) &&
        (!menuRef.current || !menuRef.current.contains(target))
      ) {
        setOpen(false);
        setSearching(false);
      }
    }
    function onReposition(e: Event) {
      if (menuRef.current && e.target instanceof Node && menuRef.current.contains(e.target)) {
        return;
      }
      updateMenuPosition();
    }
    document.addEventListener("mousedown", onDocClick);
    window.addEventListener("resize", onReposition);
    window.addEventListener("scroll", onReposition, true);
    return () => {
      document.removeEventListener("mousedown", onDocClick);
      window.removeEventListener("resize", onReposition);
      window.removeEventListener("scroll", onReposition, true);
    };
  }, [open]);

  const q = searching ? value.trim().toLowerCase() : "";
  const fetchedFiltered = fetchedModels.filter((m) => !q || m.toLowerCase().includes(q));
  const fetchedSet = new Set(fetchedModels);
  const presetFiltered = presetModels
    .filter((m) => !fetchedSet.has(m))
    .filter((m) => !q || m.toLowerCase().includes(q));

  const menuEl = open
    ? createPortal(
        <div ref={menuRef} className="combo-menu" style={menuStyle}>
          {fetchedFiltered.length > 0 && (
            <>
              <div className="combo-section">
                接口实时拉取 ({fetchedFiltered.length})
              </div>
              {fetchedFiltered.map((m) => (
                <button
                  key={`f-${m}`}
                  type="button"
                  className={`combo-option ${m === value ? "selected" : ""}`}
                  onMouseDown={(e) => {
                    e.preventDefault();
                    onChange(m);
                    setOpen(false);
                    setSearching(false);
                  }}
                >
                  <span>{m}</span>
                  {m === value && <Check size={13} />}
                </button>
              ))}
            </>
          )}

          {presetFiltered.length > 0 && (
            <>
              <div className="combo-section">推荐预设 ({presetFiltered.length})</div>
              {presetFiltered.map((m) => (
                <button
                  key={`p-${m}`}
                  type="button"
                  className={`combo-option ${m === value ? "selected" : ""}`}
                  onMouseDown={(e) => {
                    e.preventDefault();
                    onChange(m);
                    setOpen(false);
                    setSearching(false);
                  }}
                >
                  <span>{m}</span>
                  {m === value && <Check size={13} />}
                </button>
              ))}
            </>
          )}

          {fetchedFiltered.length === 0 && presetFiltered.length === 0 && (
            <div style={{ padding: "8px 10px", fontSize: 12, color: "var(--text-muted)" }}>
              未匹配到预设，直接回车或保存即可使用自定义模型「{value}」
            </div>
          )}
        </div>,
        document.body
      )
    : null;

  return (
    <div className="combo-wrap" ref={wrapRef}>
      <div className="combo-input-row">
        <input
          className="input mono full combo-input"
          value={value}
          placeholder={placeholder || "选择或输入任意模型 ID"}
          onFocus={() => {
            setOpen(true);
            setSearching(false);
          }}
          onChange={(e) => {
            onChange(e.target.value);
            setOpen(true);
            setSearching(true);
          }}
          onKeyDown={(e) => {
            if (e.key === "Escape") {
              setOpen(false);
              setSearching(false);
            }
          }}
        />
        <button
          type="button"
          className="combo-toggle"
          onClick={() => {
            setOpen((prev) => !prev);
            setSearching(false);
          }}
          title="展开全部模型列表"
        >
          <ChevronDown size={14} />
        </button>
      </div>
      {menuEl}
    </div>
  );
}

export default function SettingsApp() {
  const [tab, setTab] = useState<TabId>("model");
  const [dark, setDark] = useState<boolean>(() => localStorage.getItem("sd-theme") === "dark");
  const [config, setConfig] = useState<AppConfig | null>(null);
  const [runtime, setRuntime] = useState<RuntimeState | null>(null);
  useWindowEscape(runtime);
  const [dirty, setDirty] = useState(false);
  const [saving, setSaving] = useState(false);
  const [notice, setNotice] = useState("");

  const [csvPath, setCsvPath] = useState("");
  const [selectedProviderId, setSelectedProviderId] = useState<string>("bailian");
  const [probing, setProbing] = useState(false);
  const [probeResult, setProbeResult] = useState("");
  const [testingConn, setTestingConn] = useState(false);
  const [connResult, setConnResult] = useState<ConnectionTestResult | null>(null);
  const [usage, setUsage] = useState<UsageStatsSnapshot | null>(null);

  const [capturing, setCapturing] = useState(false);
  const [captureRes, setCaptureRes] = useState<CaptureResult | null>(null);
  const [monitors, setMonitors] = useState<MonitorInfo[]>([]);
  const [sendMsg, setSendMsg] = useState("");

  const [hookLogs, setHookLogs] = useState<string[]>([]);
  const [hookStatus, setHookStatus] = useState("");

  async function readHookStatus() {
    try {
      const status = await invoke<{
        keyboardRegistered: boolean; mouseRegistered: boolean;
        escPresses: number; escPairs: number; escPolled: number; escHandled: number;
        moveReceipts: number; clickReceipts: number;
      }>("get_hook_status");
      const registered = (v: boolean) => v ? "已注册" : "未注册";
      setHookStatus(`键盘${registered(status.keyboardRegistered)}，鼠标${registered(status.mouseRegistered)}。钩子收到 Esc ${status.escPresses} 次，双击 ${status.escPairs} 次，备用检测 ${status.escPolled} 次，已处理 ${status.escHandled} 次。已核对移动 ${status.moveReceipts} 次，点击事件 ${status.clickReceipts} 次。`);
    } catch (e) {
      setHookStatus(`读取失败：${String(e)}`);
    }
  }
  const [newBlacklistItem, setNewBlacklistItem] = useState("");

  useEffect(() => {
    document.documentElement.setAttribute("data-theme", dark ? "dark" : "light");
    localStorage.setItem("sd-theme", dark ? "dark" : "light");
  }, [dark]);

  useEffect(() => {
    invoke<AppConfig>("get_config").then(setConfig).catch(console.error);
    invoke<RuntimeState>("get_runtime_state").then(setRuntime).catch(console.error);
    invoke<UsageStatsSnapshot>("get_usage_stats").then(setUsage).catch(console.error);
    invoke<MonitorInfo[]>("list_monitors").then(setMonitors).catch(() => {});

    const u1 = listen<RuntimeState>("runtime-state", (e) => setRuntime(e.payload));
    const u2 = listen<HookSignal>("hook-signal", (e) => {
      const ts = new Date().toLocaleTimeString();
      setHookLogs((prev) => [`${ts}  ${e.payload.kind} — ${e.payload.detail}`, ...prev].slice(0, 12));
    });
    const u3 = listen<UsageStatsSnapshot>("usage-updated", (e) => setUsage(e.payload));
    return () => {
      u1.then((f) => f());
      u2.then((f) => f());
      u3.then((f) => f());
    };
  }, []);

  function flash(msg: string) {
    setNotice(msg);
    setTimeout(() => setNotice(""), 2800);
  }

  function setField<K extends keyof AppConfig>(key: K, value: AppConfig[K]) {
    setConfig((prev) => (prev ? { ...prev, [key]: value } : prev));
    setDirty(true);
  }

  function updateProviderField<K extends keyof ProviderProfile>(
    pid: string,
    field: K,
    value: ProviderProfile[K]
  ) {
    setConfig((prev) => {
      if (!prev) return prev;
      const providers = (prev.providers || []).map((p) =>
        p.id === pid ? { ...p, [field]: value } : p
      );
      const next: AppConfig = { ...prev, providers };
      if (pid === "bailian") {
        if (field === "apiKey") next.apiKey = String(value);
        if (field === "apiBase") next.openaiCompatibleBase = String(value);
        if (field === "wsHost") next.apiHost = String(value);
        if (field === "workspaceId") next.workspaceId = String(value);
      }
      return next;
    });
    setDirty(true);
  }

  async function handleResetUsage() {
    try {
      const fresh = await invoke<UsageStatsSnapshot>("reset_usage_stats");
      setUsage(fresh);
      flash("已清空用量统计");
    } catch (e) {
      flash(`清空失败：${String(e)}`);
    }
  }

  async function handleSave() {
    if (!config) return;
    setSaving(true);
    try {
      await invoke("save_config", { newConfig: config });
      setDirty(false);
      flash("更改已保存");
    } catch (e) {
      flash(`保存失败：${String(e)}`);
    } finally {
      setSaving(false);
    }
  }

  async function handleImportCsv() {
    try {
      const updated = await invoke<AppConfig>("import_bailian_csv", { csvPath });
      setConfig(updated);
      setDirty(false);
      flash("已导入凭证并保存");
    } catch (e) {
      flash(`导入失败：${String(e)}`);
    }
  }

  async function handleTestConn(pid: string) {
    if (!config) return;
    setTestingConn(true);
    setConnResult(null);
    try {
      await invoke("save_config", { newConfig: config });
      setDirty(false);
      const res = await invoke<ConnectionTestResult>("test_bailian_connection", {
        providerId: pid,
      });
      setConnResult(res);
      if (res.ok && res.models && res.models.length > 0) {
        setConfig((prev) => {
          if (!prev) return prev;
          return {
            ...prev,
            providers: (prev.providers || []).map((p) =>
              p.id === pid ? { ...p, cachedModels: res.models } : p
            ),
          };
        });
      }
    } catch (e) {
      setConnResult({
        ok: false,
        latencyMs: 0,
        modelsCount: 0,
        models: [],
        hasRealtimeOmni: false,
        hasFastEye: false,
        hasDeepPlanner: false,
        message: String(e),
      });
    } finally {
      setTestingConn(false);
    }
  }

  async function handleCaptureTest() {
    setCapturing(true);
    try {
      const res = await invoke<CaptureResult>("test_capture_screen");
      setCaptureRes(res);
    } catch (e) {
      flash(`截屏失败：${String(e)}`);
    } finally {
      setCapturing(false);
    }
  }

  async function handleSendMove() {
    try {
      const res = await invoke<string>("test_send_input", { action: "move" });
      setSendMsg(res);
    } catch (e) {
      setSendMsg(`失败：${String(e)}`);
    }
  }

  function addBlacklist() {
    if (!config || !newBlacklistItem.trim()) return;
    const v = newBlacklistItem.trim();
    if (!config.privacyBlacklist.includes(v)) {
      setField("privacyBlacklist", [...config.privacyBlacklist, v]);
    }
    setNewBlacklistItem("");
  }

  if (!config || !runtime) {
    return (
      <div style={{ display: "grid", placeItems: "center", height: "100vh", color: "#8a8a93" }}>
        加载中...
      </div>
    );
  }

  return (
    <div className="layout">
      {/* Sidebar */}
      <aside className="sidebar">
        <div className="brand">
          <div className="brand-mark">
            <Navigation size={13} strokeWidth={2.4} />
          </div>
          <span className="brand-name">LiteSkydive</span>
        </div>

        <nav className="nav-list">
          <button
            className={`nav-btn ${tab === "model" ? "active" : ""}`}
            onClick={() => setTab("model")}
          >
            <SlidersHorizontal size={15} /> 模型与接口
          </button>
          <button
            className={`nav-btn ${tab === "usage" ? "active" : ""}`}
            onClick={() => {
              setTab("usage");
              invoke<UsageStatsSnapshot>("get_usage_stats").then(setUsage).catch(() => {});
            }}
          >
            <BarChart3 size={15} /> 用量与费用
          </button>
          <button className={`nav-btn ${tab === "memory" ? "active" : ""}`} onClick={() => setTab("memory")}>
            <BookOpen size={15} /> 应用记忆
          </button>
          <button
            className={`nav-btn ${tab === "capture" ? "active" : ""}`}
            onClick={() => setTab("capture")}
          >
            <Monitor size={15} /> 屏幕与性能
          </button>
          <button
            className={`nav-btn ${tab === "voice" ? "active" : ""}`}
            onClick={() => setTab("voice")}
          >
            <Keyboard size={15} /> 语音与快捷键
          </button>
          <button
            className={`nav-btn ${tab === "overlay" ? "active" : ""}`}
            onClick={() => setTab("overlay")}
          >
            <Layers size={15} /> 悬浮层外观
          </button>
          <button
            className={`nav-btn ${tab === "safety" ? "active" : ""}`}
            onClick={() => setTab("safety")}
          >
            <Shield size={15} /> 安全与隐私
          </button>
        </nav>

        <div className="sidebar-bottom">
          <div className="status-line">
            <span className="status-indicator">
              <span
                className={`dot ${
                  runtime.privacyShield ? "privacy" : runtime.active ? "running" : ""
                }`}
              />
              {runtime.privacyShield ? "隐私遮蔽" : runtime.pauseReason ? "已暂停" : runtime.active ? "运行中" : "待机"}
            </span>
            <button
              className="btn btn-ghost"
              onClick={() => setDark((d) => !d)}
              title="切换浅色 / 深色外观"
            >
              {dark ? <Sun size={14} /> : <Moon size={14} />}
            </button>
          </div>
          <button
            className="btn"
            style={{ width: "100%" }}
            onClick={() => invoke("set_active", { active: true })}
          >
            打开指令输入框
          </button>
        </div>
      </aside>

      {/* Content */}
      <div className="content-pane">
        <div className="scroll-container">
          <div className="inner">
            {/* TAB 1: MODEL & MULTI-PROVIDER MIX-AND-MATCH */}
            {tab === "model" && (() => {
              const providers = config.providers || [];
              const activeProv =
                providers.find((p) => p.id === selectedProviderId) || providers[0];
              const rtProv = providers.find((p) => p.id === (config.realtimeProvider || "bailian"));
              const visionProv = providers.find((p) => p.id === (config.fastEyeProvider || "bailian"));
              const plannerProv = providers.find((p) => p.id === (config.deepPlannerProvider || "bailian"));

              const rtPresets = PROVIDER_MODEL_PRESETS[config.realtimeProvider || "bailian"]?.realtime || [];
              const visionPresets = PROVIDER_MODEL_PRESETS[config.fastEyeProvider || "bailian"]?.vision || [];
              const plannerPresets = PROVIDER_MODEL_PRESETS[config.deepPlannerProvider || "bailian"]?.planner || [];

              const rtFetched =
                config.realtimeProvider === "modelbest"
                  ? rtProv?.cachedModels || []
                  : (rtProv?.cachedModels || []).filter((m) =>
                      m.toLowerCase().includes("realtime")
                    );
              const visionFetched = visionProv?.cachedModels || [];
              const plannerFetched = plannerProv?.cachedModels || [];
              const proto = describeProtocol(config);
              const activePreset = detectPresetId(config);
              const activeControllerProvider =
                config.executionEngine === "http_vlm"
                  ? config.fastEyeProvider
                  : config.realtimeProvider;
              const activeControllerModel =
                config.executionEngine === "http_vlm"
                  ? config.fastEyeModel
                  : config.realtimeModel;
              const controllerCredOk = Boolean(
                providers.find((p) => p.id === activeControllerProvider)?.apiKey?.trim() ||
                  activeControllerProvider === "ollama"
              );

              function applyPreset(preset: "standard_vision" | "duplex_omni" | "qwen_realtime") {
                setConfig((prev) => {
                  if (!prev) return prev;
                  if (preset === "standard_vision") {
                    return {
                      ...prev,
                      executionEngine: "realtime_stream",
                      realtimeProvider: "modelbest",
                      realtimeModel: "MiniCPM-V-4.7-35B-A3B",
                      plannerEnabled: true,
                      deepPlannerProvider: "minimax",
                      deepPlannerModel: "MiniMax-M4",
                      visionEnabled: false,
                      voiceDisabled: true,
                      muteVoice: true,
                    };
                  }
                  if (preset === "duplex_omni") {
                    return {
                      ...prev,
                      executionEngine: "realtime_stream",
                      realtimeProvider: "modelbest",
                      realtimeModel: "MiniCPM-o-5.5",
                      plannerEnabled: true,
                      deepPlannerProvider: "minimax",
                      deepPlannerModel: "MiniMax-M4",
                      visionEnabled: false,
                      voiceDisabled: true,
                      muteVoice: true,
                    };
                  }
                  return {
                    ...prev,
                    executionEngine: "realtime_stream",
                    realtimeProvider: "bailian",
                    realtimeModel: "qwen3.8-omni-flash-realtime",
                    plannerEnabled: true,
                    deepPlannerProvider: "minimax",
                    deepPlannerModel: "MiniMax-M4",
                    visionEnabled: false,
                  };
                });
                setSelectedProviderId(preset === "qwen_realtime" ? "bailian" : "modelbest");
                setDirty(true);
                flash("已应用模型组合预设，请确认对应 API Key 并点击「保存更改」");
              }

              return (
                <>
                  <div className="page-header">
                    <h1 className="page-title">模型与接口</h1>
                    <p className="page-desc">
                      配置执行主控、按需任务规划与可选视觉辅助模型。密钥使用 Windows DPAPI 绑定当前账户保存。
                    </p>
                  </div>

                  {/* Active Runtime Overview */}
                  <div className="status-summary-grid">
                    <div className="status-summary-card">
                      <div className="status-summary-label">当前主控模型</div>
                      <div className="status-summary-val mono">{activeControllerModel || "未配置"}</div>
                      <div className="status-summary-sub">
                        {activeControllerProvider} · {controllerCredOk ? "凭据就绪" : "缺少 API Key"}
                      </div>
                    </div>
                    <div className="status-summary-card">
                      <div className="status-summary-label">交互协议</div>
                      <div className="status-summary-val">{proto.label}</div>
                      <div className="status-summary-sub">
                        {config.voiceDisabled ? "纯文字交互（无麦克风）" : "支持文字与语音"}
                      </div>
                    </div>
                    <div className="status-summary-card">
                      <div className="status-summary-label">任务规划（按需）</div>
                      <div className="status-summary-val">
                        {config.plannerEnabled && config.deepPlannerModel
                          ? config.deepPlannerModel
                          : "已关闭"}
                      </div>
                      <div className="status-summary-sub">
                        {config.plannerEnabled ? `${config.deepPlannerProvider} · 简单任务不触发` : "单模型独立执行"}
                      </div>
                    </div>
                    <div className="status-summary-card">
                      <div className="status-summary-label">独立视觉辅助</div>
                      <div className="status-summary-val">
                        {config.visionEnabled && config.fastEyeModel
                          ? config.fastEyeModel
                          : "已关闭"}
                      </div>
                      <div className="status-summary-sub">
                        {config.visionEnabled ? `${config.fastEyeProvider} · 仅提供建议` : "默认由主控自主判断"}
                      </div>
                    </div>
                  </div>

                  {/* Quick Configuration Presets */}
                  <div className="group">
                    <div className="group-label">快速配置预设（不限制下方自定义组合）</div>
                    <div className="preset-grid">
                      <button
                        type="button"
                        className={`preset-card ${activePreset === "standard_vision" ? "active" : ""}`}
                        onClick={() => applyPreset("standard_vision")}
                      >
                        <div className="preset-title">标准视觉模式</div>
                        <div className="preset-models mono">MiniCPM-V-4.7-35B-A3B + MiniMax-M4</div>
                        <div className="preset-desc">文字下达任务、按需截图与局部高清放大，无需麦克风</div>
                      </button>
                      <button
                        type="button"
                        className={`preset-card ${activePreset === "duplex_omni" ? "active" : ""}`}
                        onClick={() => applyPreset("duplex_omni")}
                      >
                        <div className="preset-title">全双工实时模式</div>
                        <div className="preset-models mono">MiniCPM-o-5.5 + MiniMax-M4</div>
                        <div className="preset-desc">原生 FC 全双工实时视觉，支持静音输入与纯文字纠偏</div>
                      </button>
                      <button
                        type="button"
                        className={`preset-card ${activePreset === "qwen_realtime" ? "active" : ""}`}
                        onClick={() => applyPreset("qwen_realtime")}
                      >
                        <div className="preset-title">Qwen 实时模式</div>
                        <div className="preset-models mono">qwen3.8-omni-flash-realtime + MiniMax-M4</div>
                        <div className="preset-desc">阿里云百炼实时流基线，兼容实时语音与文字任务</div>
                      </button>
                      <div className={`preset-card muted ${activePreset === "custom" ? "active" : ""}`}>
                        <div className="preset-title">自定义模式</div>
                        <div className="preset-models">自由混搭任意兼容模型</div>
                        <div className="preset-desc">可在下方独立切换各角色服务商、模型 ID 与开关</div>
                      </div>
                    </div>
                  </div>

                  <div className="group">
                    <div className="group-label">服务商凭证库（切换互不覆盖）</div>
                    <div className="group-box">
                      <div className="row stack">
                        <div className="provider-pills">
                          {providers.map((p) => {
                            const ready = Boolean(p.apiKey?.trim()) || p.id === "ollama";
                            return (
                              <button
                                key={p.id}
                                type="button"
                                className={`provider-pill ${activeProv?.id === p.id ? "active" : ""}`}
                                onClick={() => {
                                  setSelectedProviderId(p.id);
                                  setConnResult(null);
                                }}
                              >
                                <span className={`provider-dot ${ready ? "ready" : ""}`} />
                                {p.name.split(" ")[0]}
                              </button>
                            );
                          })}
                        </div>
                      </div>

                      {activeProv && (
                        <>
                          {activeProv.id === "bailian" && (
                            <div className="row stack">
                              <div className="row-info">
                                <div className="row-title">从百炼 CSV 一键导入</div>
                                <div className="row-sub">凭证仅保存在本机用户目录，不写入项目文件</div>
                              </div>
                              <div style={{ display: "flex", gap: 8 }}>
                                <input
                                  className="input mono full"
                                  value={csvPath}
                                  onChange={(e) => setCsvPath(e.target.value)}
                                  placeholder="输入 CSV 文件路径"
                                />
                                <button className="btn" onClick={handleImportCsv}>
                                  导入
                                </button>
                              </div>
                            </div>
                          )}

                          <div className="row stack">
                            <div className="row-title">
                              {activeProv.name} — API Key
                              {activeProv.id === "ollama" ? "（本地模型可留空）" : ""}
                            </div>
                            <input
                              className="input mono full"
                              type="password"
                              value={activeProv.apiKey}
                              onChange={(e) =>
                                updateProviderField(activeProv.id, "apiKey", e.target.value)
                              }
                              placeholder={activeProv.id === "ollama" ? "本地服务无需填写" : "sk-..."}
                            />
                          </div>

                          <div className="row stack">
                            <div className="row-title">OpenAI 兼容接口地址 (Base URL)</div>
                            <input
                              className="input mono full"
                              value={activeProv.apiBase}
                              onChange={(e) =>
                                updateProviderField(activeProv.id, "apiBase", e.target.value)
                              }
                            />
                          </div>

                          {(activeProv.id === "bailian" || activeProv.id === "modelbest" || activeProv.id === "openai") && (
                            <div className="row stack">
                              <div className="row-title">Realtime WebSocket 主机</div>
                              <input
                                className="input mono full"
                                value={activeProv.wsHost}
                                onChange={(e) =>
                                  updateProviderField(activeProv.id, "wsHost", e.target.value)
                                }
                              />
                            </div>
                          )}

                          <div className="row">
                            <div className="row-info">
                              <div className="row-title">
                                连通性校验 & 拉取模型列表
                                {activeProv.cachedModels?.length > 0 && (
                                  <span style={{ color: "var(--ok)", fontWeight: 500, marginLeft: 8, fontSize: 11.5 }}>
                                    已缓存 {activeProv.cachedModels.length} 个模型
                                  </span>
                                )}
                              </div>
                              <div className="row-sub">
                                检测 {activeProv.name} 接口并自动拉取账号下全部可用模型到下方下拉菜单
                              </div>
                            </div>
                            <button
                              className="btn"
                              onClick={() => handleTestConn(activeProv.id)}
                              disabled={testingConn}
                            >
                              {testingConn ? "拉取中..." : "测试并拉取模型"}
                            </button>
                          </div>

                          {connResult && (
                            <div className="row stack">
                              <div className={`notice ${connResult.ok ? "ok" : "err"}`}>
                                <div>{connResult.message}</div>
                              </div>
                            </div>
                          )}
                        </>
                      )}
                    </div>
                  </div>

                  <div className="group">
                    <div className="group-label">执行引擎与模型自由混搭</div>
                    <div className="group-box">
                      <div className="row">
                        <div className="row-info">
                          <div className="row-title">主执行引擎</div>
                          <div className="row-sub">
                            实时视频流直驱（DXGI + Omni 长连接）最快；若使用豆包/GLM/本地视觉模型可选 HTTP 模式
                          </div>
                        </div>
                        <select
                          className="select compact"
                          value={config.executionEngine || "realtime_stream"}
                          onChange={(e) => setField("executionEngine", e.target.value)}
                        >
                          <option value="realtime_stream">实时视频流直驱（推荐）</option>
                          <option value="http_vlm">HTTP 视觉模型模式</option>
                        </select>
                      </div>

                      <div className="row stack">
                        <div className="row-info">
                          <div className="row-title">1. 执行主控模型</div>
                          <div className="row-sub">
                            负责观察桌面、规划单步动作、执行工具与判断完成（支持百炼、ModelBest、OpenAI 等）
                          </div>
                        </div>
                        <div className="role-pair">
                          <select
                            className="select"
                            style={{ width: 170, flexShrink: 0 }}
                            value={config.realtimeProvider || "bailian"}
                            onChange={(e) => {
                              const pid = e.target.value;
                              setField("realtimeProvider", pid);
                              const first =
                                PROVIDER_MODEL_PRESETS[pid]?.realtime?.[0] ||
                                PROVIDER_MODEL_PRESETS[pid]?.vision?.[0];
                              if (first) setField("realtimeModel", first);
                            }}
                          >
                            {providers.map((p) => (
                              <option key={p.id} value={p.id}>
                                {p.name.split(" ")[0]}
                              </option>
                            ))}
                          </select>
                          <ModelComboBox
                            value={config.realtimeModel}
                            onChange={(v) => setField("realtimeModel", v)}
                            fetchedModels={rtFetched}
                            presetModels={rtPresets}
                            placeholder="选择或输入主控模型 ID"
                          />
                        </div>
                      </div>

                      <div className="row">
                        <div className="row-info">
                          <div className="row-title">启用按需任务规划模型（推荐 MiniMax-M4）</div>
                          <div className="row-sub">
                            仅在主控模型遇到复杂多阶段任务或异常时自主咨询，不阻塞首步操作，关闭后完全单模型隔离
                          </div>
                        </div>
                        <label className="switch">
                          <input
                            type="checkbox"
                            checked={Boolean(config.plannerEnabled)}
                            onChange={(e) => setField("plannerEnabled", e.target.checked)}
                          />
                          <span className="slider" />
                        </label>
                      </div>

                      <div className="row stack">
                        <div className="row-info">
                          <div className="row-title">2. 任务规划模型</div>
                          <div className="row-sub">复杂任务拆解、重新规划与异常恢复建议（不自动覆盖主控决策）</div>
                        </div>
                        <div className="role-pair">
                          <select
                            className="select"
                            style={{ width: 170, flexShrink: 0 }}
                            value={config.deepPlannerProvider || "minimax"}
                            onChange={(e) => {
                              const pid = e.target.value;
                              setField("deepPlannerProvider", pid);
                              const first = PROVIDER_MODEL_PRESETS[pid]?.planner?.[0];
                              if (first) setField("deepPlannerModel", first);
                            }}
                          >
                            {providers.map((p) => (
                              <option key={p.id} value={p.id}>
                                {p.name.split(" ")[0]}
                              </option>
                            ))}
                          </select>
                          <ModelComboBox
                            value={config.deepPlannerModel}
                            onChange={(v) => setField("deepPlannerModel", v)}
                            fetchedModels={plannerFetched}
                            presetModels={plannerPresets}
                            placeholder="选择或输入规划模型 ID（如 MiniMax-M4）"
                          />
                        </div>
                      </div>

                      <div className="row">
                        <div className="row-info">
                          <div className="row-title">启用独立视觉辅助模型（如 qwen3.8-27b，默认关闭）</div>
                          <div className="row-sub">
                            开启后在操作停滞或终态复核时提供独立视觉建议，不强制替换主控行动
                          </div>
                        </div>
                        <label className="switch">
                          <input
                            type="checkbox"
                            checked={Boolean(config.visionEnabled)}
                            onChange={(e) => setField("visionEnabled", e.target.checked)}
                          />
                          <span className="slider" />
                        </label>
                      </div>

                      <div className="row stack">
                        <div className="row-info">
                          <div className="row-title">3. 可选独立视觉辅助模型</div>
                          <div className="row-sub">用于可选视觉定位与停滞建议；检测使用两张合成图，不上传桌面。</div>
                          <div style={{marginTop: 8}}>
                            <button className="btn btn-ghost" disabled={probing} onClick={async () => {
                              setProbing(true);
                              setProbeResult("");
                              try {
                                setProbeResult(await invoke<string>("probe_vision", { config }));
                              } catch (error) {
                                setProbeResult("检测中止 · " + String(error));
                              } finally {
                                setProbing(false);
                              }
                            }}>{probing ? "正在检测…" : "检测视觉能力"}</button>
                            {probeResult && <div className="row-sub" role="status">{probeResult}</div>}
                          </div>
                        </div>
                        <div className="role-pair">
                          <select
                            className="select"
                            style={{ width: 170, flexShrink: 0 }}
                            value={config.fastEyeProvider || "bailian"}
                            onChange={(e) => {
                              const pid = e.target.value;
                              setField("fastEyeProvider", pid);
                              const first = PROVIDER_MODEL_PRESETS[pid]?.vision?.[0];
                              if (first) setField("fastEyeModel", first);
                            }}
                          >
                            {providers.map((p) => (
                              <option key={p.id} value={p.id}>
                                {p.name.split(" ")[0]}
                              </option>
                            ))}
                          </select>
                          <ModelComboBox
                            value={config.fastEyeModel}
                            onChange={(v) => setField("fastEyeModel", v)}
                            fetchedModels={visionFetched}
                            presetModels={visionPresets}
                            placeholder="选择模型或手填任意模型 ID"
                          />
                        </div>
                      </div>

                      <div className="row">
                        <div className="row-info">
                          <div className="row-title">纯文字交互模式（关闭麦克风语音输入）</div>
                          <div className="row-sub">开启后无需麦克风权限，标准视觉和全双工模型均仅通过文字下达任务</div>
                        </div>
                        <label className="switch">
                          <input
                            type="checkbox"
                            checked={Boolean(config.voiceDisabled)}
                            onChange={(e) => setField("voiceDisabled", e.target.checked)}
                          />
                          <span className="slider" />
                        </label>
                      </div>

                      <div className="row">
                        <div className="row-info">
                          <div className="row-title">关闭模型语音输出</div>
                          <div className="row-sub">静默执行任务，仅通过悬浮字幕与步骤日志反馈进度</div>
                        </div>
                        <label className="switch">
                          <input
                            type="checkbox"
                            checked={Boolean(config.muteVoice)}
                            onChange={(e) => setField("muteVoice", e.target.checked)}
                          />
                          <span className="slider" />
                        </label>
                      </div>

                      <div className="row">
                        <div className="row-info">
                          <div className="row-title">实时语音播报音色</div>
                          <div className="row-sub">实时语音模式使用的默认人声</div>
                        </div>
                        <select
                          className="select compact"
                          value={config.realtimeVoice}
                          onChange={(e) => setField("realtimeVoice", e.target.value)}
                        >
                          <option value="Tina">Tina（百炼默认）</option>
                          <option value="alloy">alloy（OpenAI）</option>
                          <option value="shimmer">shimmer（OpenAI）</option>
                        </select>
                      </div>
                    </div>
                  </div>
                </>
              );
            })()}

            {tab === "memory" && <Playbooks />}
            {/* TAB 1.5: TOKEN USAGE & COST */}
            {tab === "usage" && (
              <>
                <div className="page-header">
                  <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between" }}>
                    <div>
                      <h1 className="page-title">用量与费用</h1>
                      <p className="page-desc">
                        实时统计所有模型调用的输入/输出 Token 与参考估算费用（持久化保存在本机）。
                      </p>
                    </div>
                    <div style={{ display: "flex", gap: 8 }}>
                      <button
                        className="btn"
                        onClick={() =>
                          invoke<UsageStatsSnapshot>("get_usage_stats")
                            .then((u) => {
                              setUsage(u);
                              flash("统计已刷新");
                            })
                            .catch(console.error)
                        }
                      >
                        刷新
                      </button>
                      <button className="btn" onClick={handleResetUsage}>
                        清空统计
                      </button>
                    </div>
                  </div>
                </div>

                <div className="usage-cards">
                  <div className="usage-card">
                    <div className="usage-card-label">今日消耗 ({usage?.todayDate || "-"})</div>
                    <div className="usage-card-val">{fmtNum(usage?.todayTotalTokens || 0)}</div>
                    <div className="usage-card-sub">
                      输入 {fmtNum(usage?.todayInputTokens || 0)} · 输出 {fmtNum(usage?.todayOutputTokens || 0)}
                    </div>
                  </div>
                  <div className="usage-card">
                    <div className="usage-card-label">累计总 Tokens</div>
                    <div className="usage-card-val">{fmtNum(usage?.totalTokens || 0)}</div>
                    <div className="usage-card-sub">
                      累计请求 {(usage?.totalCalls || 0).toLocaleString()} 次
                    </div>
                  </div>
                  <div className="usage-card">
                    <div className="usage-card-label">已知费用估算</div>
                    <div className="usage-card-val">{fmtCost(usage?.totalCostCny || 0)}</div>
                    <div className="usage-card-sub">
                      今日约 {fmtCost(usage?.todayCostCny || 0)}（未计入未知费用）
                    </div>
                  </div>
                </div>

                <div className="group">
                  <div className="group-label">按模型分布</div>
                  <div className="group-box">
                    {usage && usage.byModel.length > 0 ? (
                      <table className="usage-table">
                        <thead>
                          <tr>
                            <th>服务商 / 模型</th>
                            <th className="num">次数</th>
                            <th className="num">输入</th>
                            <th className="num">输出</th>
                            <th className="num">估算费用</th>
                          </tr>
                        </thead>
                        <tbody>
                          {usage.byModel.map((b) => (
                            <tr key={`${b.providerId}-${b.model}`}>
                              <td>
                                <span style={{ fontWeight: 500 }}>{b.model}</span>
                                <span style={{ color: "var(--text-muted)", marginLeft: 6, fontSize: 11 }}>
                                  {b.providerId}
                                </span>
                              </td>
                              <td className="num">{b.calls}</td>
                              <td className="num">{fmtNum(b.inputTokens)}</td>
                              <td className="num">{fmtNum(b.outputTokens)}</td>
                              <td className="num">{b.priceKnown ? fmtCost(b.estimatedCostCny) : "费用未知"}</td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    ) : (
                      <div className="usage-empty">暂无模型调用记录，执行任意任务后会自动实时更新。</div>
                    )}
                  </div>
                </div>

                <div className="group">
                  <div className="group-label">最近任务消耗</div>
                  <div className="group-box">
                    {usage && usage.recentTasks.length > 0 ? (
                      <table className="usage-table">
                        <thead>
                          <tr>
                            <th>任务</th>
                            <th className="num">步数</th>
                            <th className="num">Tokens</th>
                            <th className="num">估算费用</th>
                          </tr>
                        </thead>
                        <tbody>
                          {usage.recentTasks.map((t, idx) => (
                            <tr key={`${t.timestamp}-${idx}`}>
                              <td>
                                <div style={{ fontWeight: 500, maxWidth: 260, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }} title={t.task}>
                                  {t.task}
                                </div>
                                <div style={{ color: "var(--text-muted)", fontSize: 11 }}>
                                  {t.date} · {t.engine}
                                </div>
                              </td>
                              <td className="num">{t.steps}</td>
                              <td className="num">{fmtNum(t.totalTokens)}</td>
                              <td className="num">{t.accounting?.unknownCalls ? "费用未知" : fmtCost(t.estimatedCostCny)}</td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    ) : (
                      <div className="usage-empty">暂无已完成任务记录。</div>
                    )}
                  </div>
                </div>
              </>
            )}

            {/* TAB 2: CAPTURE */}
            {tab === "capture" && (
              <>
                <div className="page-header">
                  <h1 className="page-title">屏幕与性能</h1>
                  <p className="page-desc">调整屏幕采集清晰度与帧率，平衡识别精度与流量消耗。</p>
                </div>

                <div className="group">
                  <div className="group-label">采集参数</div>
                  <div className="group-box">
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">采集显示器</div>
                        <div className="row-sub">支持主屏、跟随当前前台窗口所在屏或指定扩展屏</div>
                      </div>
                      <select
                        className="select compact"
                        value={config.captureMonitor || "primary"}
                        onChange={(e) => setField("captureMonitor", e.target.value)}
                      >
                        <option value="primary">主显示器（默认）</option>
                        <option value="active_window">跟随前台窗口所在显示器</option>
                        {monitors.map((m) => (
                          <option key={m.index} value={`monitor:${m.index}`}>
                            {`显示器 ${m.index + 1}${m.isPrimary ? "（主）" : ""} · ${m.width}×${m.height}`}
                          </option>
                        ))}
                      </select>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">画面缩放宽度</div>
                        <div className="row-sub">越高越清晰，较低宽度可进一步降低响应耗时</div>
                      </div>
                      <select
                        className="select compact"
                        value={config.captureMaxWidth}
                        onChange={(e) => setField("captureMaxWidth", parseInt(e.target.value, 10))}
                      >
                        <option value={1024}>1024 px（省流）</option>
                        <option value={1280}>1280 px（推荐）</option>
                        <option value={1920}>1920 px（原清）</option>
                      </select>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">待机采样帧率</div>
                        <div className="row-sub">无操作时保持较低频率以节省额度</div>
                      </div>
                      <div className="range-wrap">
                        <input
                          type="range"
                          min={0.5}
                          max={3}
                          step={0.5}
                          value={config.idleFps}
                          onChange={(e) => setField("idleFps", parseFloat(e.target.value))}
                        />
                        <span className="range-val">{config.idleFps} fps</span>
                      </div>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">执行采样帧率</div>
                        <div className="row-sub">活跃操作期间的视频刷新频率</div>
                      </div>
                      <div className="range-wrap">
                        <input
                          type="range"
                          min={1}
                          max={15}
                          step={1}
                          value={config.activeFps}
                          onChange={(e) => setField("activeFps", parseFloat(e.target.value))}
                        />
                        <span className="range-val">{config.activeFps} fps</span>
                      </div>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">采集中隐藏悬浮层自身</div>
                        <div className="row-sub">避免 AI 将自己绘制的光标与框选误认为桌面元素</div>
                      </div>
                      <label className="switch">
                        <input
                          type="checkbox"
                          checked={config.excludeOverlayFromCapture}
                          onChange={(e) => setField("excludeOverlayFromCapture", e.target.checked)}
                        />
                        <span className="slider" />
                      </label>
                    </div>
                  </div>
                </div>

                <div className="group">
                  <div className="group-label">本地自检</div>
                  <div className="group-box">
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">屏幕捕获与输入注入</div>
                        <div className="row-sub">验证当前显示器的截屏耗时与光标控制权限</div>
                      </div>
                      <div className="row-control">
                        <button className="btn" onClick={handleCaptureTest} disabled={capturing}>
                          {capturing ? "截屏中..." : "截屏测试"}
                        </button>
                        <button className="btn" onClick={handleSendMove}>
                          移动光标
                        </button>
                      </div>
                    </div>

                    {sendMsg && (
                      <div className="row">
                        <span style={{ fontSize: 12, color: "var(--text-sec)" }}>{sendMsg}</span>
                      </div>
                    )}

                    {captureRes && (
                      <div className="row stack">
                        <div className="preview-frame">
                          <div className="preview-meta">
                            <span>
                              {captureRes.screenWidth}×{captureRes.screenHeight} →{" "}
                              {captureRes.outputWidth}×{captureRes.outputHeight}
                            </span>
                            <span>
                              capture {captureRes.captureMs}ms · jpeg {captureRes.encodeMs}ms
                            </span>
                          </div>
                          <img src={captureRes.dataUrl} alt="屏幕截图预览" />
                        </div>
                      </div>
                    )}
                  </div>
                </div>
              </>
            )}

            {/* TAB 3: VOICE & SHORTCUTS */}
            {tab === "voice" && (
              <>
                <div className="page-header">
                  <h1 className="page-title">语音与快捷键</h1>
                  <p className="page-desc">管理全局唤起、语音轮次检测与紧急接管方式。</p>
                </div>

                <div className="group">
                  <div className="group-label">快捷方式与控制权</div>
                  <div className="group-box">
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">唤起指令输入框</div>
                        <div className="row-sub">随时在任意应用上方呼出或收起指令条</div>
                      </div>
                      <span className="kbd">{config.wakeShortcut}</span>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">语音打断检测</div>
                        <div className="row-sub">semantic_vad 可过滤环境杂音与无意停顿</div>
                      </div>
                      <select
                        className="select compact"
                        value={config.vadMode}
                        onChange={(e) => setField("vadMode", e.target.value)}
                      >
                        <option value="semantic_vad">semantic_vad（推荐）</option>
                        <option value="server_vad">server_vad</option>
                      </select>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">移动鼠标接管</div>
                        <div className="row-sub">开启后，大幅移动鼠标也能接管。自动执行时，手动点击、滚动或按普通键都会暂停任务并显示指令条。</div>
                      </div>
                      <label className="switch">
                        <input
                          type="checkbox"
                          aria-label="移动鼠标接管"
                          checked={config.physicalMouseOverride}
                          onChange={(e) => setField("physicalMouseOverride", e.target.checked)}
                        />
                        <span className="slider" />
                      </label>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">接管后自动继续</div>
                        <div className="row-sub">键鼠停止操作后继续原任务。按住按键、在指令条输入或等待确认时保持暂停。</div>
                      </div>
                      <select
                        className="select compact"
                        aria-label="接管后自动继续"
                        value={config.takeoverIdleMs}
                        onChange={(e) => setField("takeoverIdleMs", Number(e.target.value))}
                      >
                        <option value={500}>0.5 秒</option>
                        <option value={1000}>1 秒（默认）</option>
                        <option value={2000}>2 秒</option>
                        <option value={3000}>3 秒</option>
                        <option value={5000}>5 秒</option>
                        <option value={10000}>10 秒</option>
                        <option value={0}>仅手动继续</option>
                      </select>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">双击 Esc 立即停止</div>
                        <div className="row-sub">单按 Esc 正常透传给当前软件，连按两次立即终止任务和语音会话</div>
                      </div>
                      <label className="switch">
                        <input
                          type="checkbox"
                          checked={config.doubleEscEmergencyStop}
                          onChange={(e) => setField("doubleEscEmergencyStop", e.target.checked)}
                        />
                        <span className="slider" />
                      </label>
                    </div>
                  </div>
                </div>

                <div className="group">
                  <div className="group-label">本次运行的输入诊断</div>
                  <div className="group-box">
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">急停与鼠标事件</div>
                        <div className="row-sub" role="status">{hookStatus || "在安全与隐私中打开测试弹窗，切换到其他窗口双击 Esc，再读取计数。仅统计任务、语音或确认期间的事件。"}</div>
                        {runtime.restrictedInput && <div className="row-sub">权限受限，请优先使用指令条或托盘的停止按钮。</div>}
                      </div>
                      <button className="btn" onClick={readHookStatus}>读取计数</button>
                    </div>
                  </div>
                </div>

                {hookLogs.length > 0 && (
                  <div className="group">
                    <div className="group-label">最近快捷键触发记录</div>
                    <div className="log-box">
                      {hookLogs.map((line, i) => (
                        <div key={i}>{line}</div>
                      ))}
                    </div>
                  </div>
                )}
              </>
            )}

            {/* TAB 4: OVERLAY */}
            {tab === "overlay" && (
              <>
                <div className="page-header">
                  <h1 className="page-title">悬浮层外观</h1>
                  <p className="page-desc">自定义置顶透明覆盖层的指针颜色、边框与字幕提示。</p>
                </div>

                <div className="group">
                  <div className="group-label">显示样式</div>
                  <div className="group-box">
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">指针与高亮色</div>
                        <div className="row-sub">用于区分 AI 光标与系统鼠标</div>
                      </div>
                      <div className="swatches">
                        {ACCENT_COLORS.map((c) => (
                          <button
                            key={c}
                            type="button"
                            className={`swatch ${config.cursorColor === c ? "active" : ""}`}
                            style={{ background: c }}
                            onClick={() => setField("cursorColor", c)}
                          />
                        ))}
                      </div>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">整体不透明度</div>
                      </div>
                      <div className="range-wrap">
                        <input
                          type="range"
                          min={0.4}
                          max={1}
                          step={0.05}
                          value={config.overlayOpacity}
                          onChange={(e) => setField("overlayOpacity", parseFloat(e.target.value))}
                        />
                        <span className="range-val">{Math.round(config.overlayOpacity * 100)}%</span>
                      </div>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">屏幕边缘状态边框</div>
                        <div className="row-sub">执行操作时在屏幕边缘显示柔和指示线</div>
                      </div>
                      <label className="switch">
                        <input
                          type="checkbox"
                          checked={config.showEdgeGlow}
                          onChange={(e) => setField("showEdgeGlow", e.target.checked)}
                        />
                        <span className="slider" />
                      </label>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">底部操作字幕</div>
                        <div className="row-sub">在屏幕底部展示当前步骤与识别意图</div>
                      </div>
                      <label className="switch">
                        <input
                          type="checkbox"
                          checked={config.showSubtitles}
                          onChange={(e) => setField("showSubtitles", e.target.checked)}
                        />
                        <span className="slider" />
                      </label>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">效果预览</div>
                        <div className="row-sub">在当前桌面演示一次完整透明层光标与高亮</div>
                      </div>
                      <button className="btn" onClick={() => invoke("demo_overlay")}>
                        预览效果
                      </button>
                    </div>
                  </div>
                </div>
              </>
            )}

            {/* TAB 5: SAFETY */}
            {tab === "safety" && (
              <>
                <div className="page-header">
                  <h1 className="page-title">安全与隐私</h1>
                  <p className="page-desc">高风险动作执行前自动暂停，等待人工确认后再继续。</p>
                </div>

                <div className="group">
                  <div className="group-label">执行前二次确认</div>
                  <div className="group-box">
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">发送消息或邮件</div>
                        <div className="row-sub">点击发送、提交或对外发布内容前暂停确认</div>
                      </div>
                      <label className="switch">
                        <input
                          type="checkbox"
                          checked={config.confirmSendMessage}
                          onChange={(e) => setField("confirmSendMessage", e.target.checked)}
                        />
                        <span className="slider" />
                      </label>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">永久删除文件</div>
                        <div className="row-sub">拦截删除、清空回收站等不可逆操作</div>
                      </div>
                      <label className="switch">
                        <input
                          type="checkbox"
                          checked={config.confirmDeleteFile}
                          onChange={(e) => setField("confirmDeleteFile", e.target.checked)}
                        />
                        <span className="slider" />
                      </label>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">支付与转账</div>
                        <div className="row-sub">涉及付款或资金确认页面自动暂停</div>
                      </div>
                      <label className="switch">
                        <input
                          type="checkbox"
                          checked={config.confirmPayment}
                          onChange={(e) => setField("confirmPayment", e.target.checked)}
                        />
                        <span className="slider" />
                      </label>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">终端高危命令</div>
                        <div className="row-sub">执行批量删除或系统配置命令前请求放行</div>
                      </div>
                      <label className="switch">
                        <input
                          type="checkbox"
                          checked={config.confirmTerminalCmd}
                          onChange={(e) => setField("confirmTerminalCmd", e.target.checked)}
                        />
                        <span className="slider" />
                      </label>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">运行权限状态</div>
                        <div className="row-sub">
                          {runtime.restrictedInput
                            ? "当前进程权限受限或无法核实。全局急停和鼠标接管可能不可用，请使用引导模式和指令条停止按钮。"
                            : runtime.isElevated
                            ? "当前已以管理员身份运行，可操控提权窗口"
                            : "当前为普通权限，若需操控管理员软件可一键提权重启"}
                        </div>
                      </div>
                      <button
                        className="btn"
                        disabled={runtime.isElevated}
                        onClick={() => invoke("restart_as_admin").catch((e) => flash(String(e)))}
                      >
                        {runtime.isElevated ? "已提权" : "以管理员重启"}
                      </button>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">确认弹窗预览</div>
                      </div>
                      <button className="btn" onClick={() => invoke("trigger_demo_confirmation")}>
                        测试弹窗
                      </button>
                    </div>
                  </div>
                </div>

                <div className="group">
                  <div className="group-label">隐私排除名单</div>
                  <div className="group-box">
                    <div className="row stack">
                      <div className="row-sub">命中以下应用或窗口关键词时自动停止画面采集</div>
                      <div style={{ display: "flex", gap: 8 }}>
                        <input
                          className="input full"
                          value={newBlacklistItem}
                          onChange={(e) => setNewBlacklistItem(e.target.value)}
                          onKeyDown={(e) => e.key === "Enter" && addBlacklist()}
                          placeholder="输入应用名或关键词，回车添加"
                        />
                        <button className="btn" onClick={addBlacklist}>
                          添加
                        </button>
                      </div>
                      <div className="chip-list">
                        {config.privacyBlacklist.map((item) => (
                          <span key={item} className="chip">
                            {item}
                            <button
                              type="button"
                              onClick={() =>
                                setField(
                                  "privacyBlacklist",
                                  config.privacyBlacklist.filter((x) => x !== item)
                                )
                              }
                            >
                              ×
                            </button>
                          </span>
                        ))}
                      </div>
                    </div>
                  </div>
                </div>
              </>
            )}
          </div>
        </div>

        {/* Minimal Footer */}
        <footer className="footer">
          <span className={`footer-msg ${notice ? "active" : ""}`}>
            {notice || (dirty ? "有未保存的更改" : "关闭窗口后程序将继续在右下角托盘运行")}
          </span>
          <button
            className="btn btn-primary"
            onClick={handleSave}
            disabled={saving || !dirty}
          >
            {saving ? "保存中..." : "保存更改"}
          </button>
        </footer>
      </div>
    </div>
  );
}

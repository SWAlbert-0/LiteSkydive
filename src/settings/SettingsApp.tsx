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
  HookStatusSnapshot,
  MonitorInfo,
  ProviderProfile,
  RuntimeState,
  UsageStatsSnapshot,
} from "../types";

import { Playbooks } from "./Playbooks";
import { useWindowEscape } from "../useWindowEscape";

type TabId = "memory" | "model" | "usage" | "capture" | "controls" | "overlay" | "safety";

const ACCENT_COLORS = ["#2563eb", "#111113", "#059669", "#d97706", "#e11d48"];

const ANSWER_FONT_SWATCHES: Array<{ color: string; label: string }> = [
  { color: "#0f172a", label: "墨黑（默认）" },
  { color: "#ffffff", label: "纯白" },
  { color: "#2563eb", label: "科技蓝" },
  { color: "#16a34a", label: "翡翠绿" },
  { color: "#d97706", label: "琥珀黄" },
  { color: "#dc2626", label: "珊瑚红" },
  { color: "#7c3aed", label: "紫罗兰" },
];

const PROVIDER_MODEL_PRESETS: Record<string, { controller: string[]; planner: string[] }> = {
  bailian: {
    controller: [
      "qwen3.8-omni-flash-realtime",
      "qwen3.5-omni-flash-realtime",
      "qwen3.5-omni-plus-realtime",
    ],
    planner: ["qwen4-max", "qwen3.8-max", "qwen4-35b-a3b"],
  },
  modelbest: {
    controller: ["MiniCPM-o-5.5", "MiniCPM-V-4.7-35B-A3B"],
    planner: [],
  },
  minimax: {
    controller: ["MiniMax-M4"],
    planner: ["MiniMax-M4", "MiniMax-M3.1-Flash"],
  },
  volcengine: {
    controller: ["doubao-1-5-ui-tars-250428", "doubao-seed-1-6-vision-250815"],
    planner: ["doubao-seed-1-6-250615", "doubao-1-5-pro-32k"],
  },
  zhipu: {
    controller: ["glm-4.6v", "glm-4.5v"],
    planner: ["glm-4.7", "glm-4.5"],
  },
  deepseek: {
    controller: ["deepseek-chat"],
    planner: ["deepseek-chat", "deepseek-reasoner"],
  },
  moonshot: {
    controller: ["kimi-k2.5"],
    planner: ["kimi-k2.5", "kimi-k2-0905-preview"],
  },
  openai: {
    controller: ["gpt-realtime", "gpt-5.4", "gpt-4.1"],
    planner: ["gpt-5.4", "gpt-4.1", "o4-mini"],
  },
  ollama: {
    controller: ["qwen2.5vl:7b", "qwen2.5vl:32b"],
    planner: ["qwen3:14b", "qwen2.5:14b"],
  },
};

function describeProtocol(cfg: AppConfig): { id: string; label: string } {
  const m = (cfg.controllerModel || "").toLowerCase();
  if (cfg.controllerProvider === "modelbest" && m.includes("minicpm-o")) {
    return { id: "minicpm-duplex", label: "MiniCPM-o 全双工实时流 (WebSocket)" };
  }
  if (
    (cfg.controllerProvider === "bailian" || cfg.controllerProvider === "openai") &&
    (m.includes("realtime") || m.includes("omni"))
  ) {
    return { id: "qwen-realtime", label: "Qwen / OpenAI 实时视频流 (WebSocket)" };
  }
  return { id: "http-vlm", label: "标准视觉流 (OpenAI Compatible HTTP)" };
}

function detectPresetId(cfg: AppConfig): "qwen_realtime" | "duplex_omni" | "custom" {
  const plannerIsM4 =
    Boolean(cfg.plannerEnabled) &&
    cfg.plannerProvider === "minimax" &&
    cfg.plannerModel === "MiniMax-M4";
  if (
    cfg.controllerProvider === "bailian" &&
    cfg.controllerModel === "qwen3.8-omni-flash-realtime" &&
    plannerIsM4
  ) {
    return "qwen_realtime";
  }
  if (
    cfg.controllerProvider === "modelbest" &&
    cfg.controllerModel === "MiniCPM-o-5.5" &&
    plannerIsM4
  ) {
    return "duplex_omni";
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
    const maxHeight = Math.max(140, Math.min(320, openUpward ? spaceAbove : spaceBelow));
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
              <div className="combo-section">接口实时拉取 ({fetchedFiltered.length})</div>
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
              未匹配到预设，直接保存即可使用自定义模型「{value}」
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
  const dirtyFieldsRef = useRef<Set<keyof AppConfig>>(new Set());
  const [saving, setSaving] = useState(false);
  const [notice, setNotice] = useState("");

  const [selectedProviderId, setSelectedProviderId] = useState<string>("bailian");
  const [testingConn, setTestingConn] = useState(false);
  const [connResult, setConnResult] = useState<ConnectionTestResult | null>(null);
  const [usage, setUsage] = useState<UsageStatsSnapshot | null>(null);

  const [capturing, setCapturing] = useState(false);
  const [captureRes, setCaptureRes] = useState<CaptureResult | null>(null);
  const [monitors, setMonitors] = useState<MonitorInfo[]>([]);
  const [sendMsg, setSendMsg] = useState("");

  const [hookLogs, setHookLogs] = useState<string[]>([]);
  const [hookStatus, setHookStatus] = useState("");
  const [newBlacklistItem, setNewBlacklistItem] = useState("");

  async function readHookStatus() {
    try {
      const status = await invoke<HookStatusSnapshot>("get_hook_status");
      const registered = (v: boolean) => (v ? "已注册" : "未注册");
      setHookStatus(
        `键盘${registered(status.keyboardRegistered)}，鼠标${registered(status.mouseRegistered)}。钩子收到 Esc ${status.escPresses} 次，双击 ${status.escPairs} 次，备用检测 ${status.escPolled} 次，已处理 ${status.escHandled} 次。已核对 AI 移动 ${status.moveReceipts} 次，AI 点击 ${status.clickReceipts} 次。`
      );
    } catch (e) {
      setHookStatus(`读取失败：${String(e)}`);
    }
  }

  useEffect(() => {
    document.documentElement.setAttribute("data-theme", dark ? "dark" : "light");
    localStorage.setItem("sd-theme", dark ? "dark" : "light");
    invoke("notify_theme_changed", { dark }).catch(() => {});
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
    const u4 = listen<AppConfig>("config-updated", (e) => {
      // P2-01: Sync only non-dirty live appearance fields modified outside Settings (e.g. AI-driven
      // font color or Answer Card background toggle) so unsaved drafts in Settings are NEVER clobbered.
      const dirtyFields = dirtyFieldsRef.current;
      setConfig((prev) =>
        prev
          ? {
              ...prev,
              answerFontColor: dirtyFields.has("answerFontColor")
                ? prev.answerFontColor
                : e.payload.answerFontColor ?? prev.answerFontColor,
              answerBgMode: dirtyFields.has("answerBgMode")
                ? prev.answerBgMode
                : e.payload.answerBgMode ?? prev.answerBgMode,
            }
          : e.payload
      );
    });
    return () => {
      u1.then((f) => f());
      u2.then((f) => f());
      u3.then((f) => f());
      u4.then((f) => f());
    };
  }, []);

  function flash(msg: string) {
    setNotice(msg);
    setTimeout(() => setNotice(""), 2800);
  }

  function setField<K extends keyof AppConfig>(key: K, value: AppConfig[K]) {
    dirtyFieldsRef.current.add(key);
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
      return { ...prev, providers };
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
      dirtyFieldsRef.current.clear();
      setDirty(false);
      flash("更改已保存（API Key 已使用 DPAPI 加密）");
    } catch (e) {
      flash(`保存失败：${String(e)}`);
    } finally {
      setSaving(false);
    }
  }

  async function handleTestConn(pid: string) {
    if (!config) return;
    setTestingConn(true);
    setConnResult(null);
    try {
      await invoke("save_config", { newConfig: config });
      dirtyFieldsRef.current.clear();
      setDirty(false);
      const res = await invoke<ConnectionTestResult>("test_provider_connection", {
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
        message: String(e),
      });
    } finally {
      setTestingConn(false);
    }
  }

  async function handleCaptureTest() {
    if (config && dirty) {
      await invoke("save_config", { newConfig: config }).catch(() => {});
      setDirty(false);
    }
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
          <button
            className={`nav-btn ${tab === "memory" ? "active" : ""}`}
            onClick={() => setTab("memory")}
          >
            <BookOpen size={15} /> 记忆
          </button>
          <button
            className={`nav-btn ${tab === "capture" ? "active" : ""}`}
            onClick={() => setTab("capture")}
          >
            <Monitor size={15} /> 屏幕与性能
          </button>
          <button
            className={`nav-btn ${tab === "controls" ? "active" : ""}`}
            onClick={() => setTab("controls")}
          >
            <Keyboard size={15} /> 快捷键与接管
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
              {runtime.privacyShield
                ? "隐私遮蔽"
                : runtime.pauseReason
                ? "已暂停"
                : runtime.active
                ? "运行中"
                : "待机"}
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
            onClick={() => invoke("show_command_bar").catch(console.error)}
          >
            打开悬浮指令条
          </button>
        </div>
      </aside>

      {/* Content */}
      <div className="content-pane">
        <div className="scroll-container">
          <div className="inner">
            {/* TAB 1: MODEL & PROVIDERS */}
            {tab === "model" &&
              (() => {
                const providers = config.providers || [];
                const activeProv =
                  providers.find((p) => p.id === selectedProviderId) || providers[0];
                const ctrlProv = providers.find((p) => p.id === config.controllerProvider);
                const plannerProv = providers.find((p) => p.id === config.plannerProvider);

                const ctrlPresets =
                  PROVIDER_MODEL_PRESETS[config.controllerProvider]?.controller || [];
                const plannerPresets =
                  PROVIDER_MODEL_PRESETS[config.plannerProvider]?.planner || [];

                const ctrlFetched = ctrlProv?.cachedModels || [];
                const plannerFetched = plannerProv?.cachedModels || [];
                const proto = describeProtocol(config);
                const activePreset = detectPresetId(config);
                const controllerCredOk = Boolean(
                  ctrlProv?.apiKey?.trim() || config.controllerProvider === "ollama"
                );

                function applyPreset(preset: "qwen_realtime" | "duplex_omni") {
                  setConfig((prev) => {
                    if (!prev) return prev;
                    if (preset === "qwen_realtime") {
                      return {
                        ...prev,
                        controllerProvider: "bailian",
                        controllerModel: "qwen3.8-omni-flash-realtime",
                        plannerEnabled: true,
                        plannerProvider: "minimax",
                        plannerModel: "MiniMax-M4",
                      };
                    }
                    return {
                      ...prev,
                      controllerProvider: "modelbest",
                      controllerModel: "MiniCPM-o-5.5",
                      plannerEnabled: true,
                      plannerProvider: "minimax",
                      plannerModel: "MiniMax-M4",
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
                        配置视觉实时主控与按需规划模型。所有 API Key 均通过 Windows DPAPI 绑定当前账户加密保存。
                      </p>
                    </div>

                    <div className="status-summary-grid">
                      <div className="status-summary-card">
                        <div className="status-summary-label">视觉主控模型</div>
                        <div className="status-summary-val mono">
                          {config.controllerModel || "未配置"}
                        </div>
                        <div className="status-summary-sub">
                          {config.controllerProvider} ·{" "}
                          <span style={{ color: controllerCredOk ? "var(--ok)" : "var(--err)" }}>
                            {controllerCredOk ? "凭据就绪" : "缺少 API Key"}
                          </span>
                        </div>
                      </div>
                      <div className="status-summary-card">
                        <div className="status-summary-label">自动匹配协议</div>
                        <div className="status-summary-val">{proto.label}</div>
                        <div className="status-summary-sub">
                          文字指令 + 实时视频流（切换模型自动适配）
                        </div>
                      </div>
                      <div className="status-summary-card">
                        <div className="status-summary-label">按需规划 (Planner)</div>
                        <div className="status-summary-val">
                          {config.plannerEnabled && config.plannerModel
                            ? config.plannerModel
                            : "已关闭"}
                        </div>
                        <div className="status-summary-sub">
                          {config.plannerEnabled
                            ? `${config.plannerProvider} · 简单任务零调用`
                            : "单模型独立执行"}
                        </div>
                      </div>
                      <div className="status-summary-card">
                        <div className="status-summary-label">经验与偏好记忆</div>
                        <div className="status-summary-val">
                          {config.autoLearning ? "自动学习已开启" : "仅手动维护"}
                        </div>
                        <div className="status-summary-sub">
                          可在左侧「记忆」页管理，隐私任务绝不学习
                        </div>
                      </div>
                    </div>

                    <div className="group">
                      <div className="group-label">快速配置预设（不限制下方自由混搭）</div>
                      <div className="preset-grid">
                        <button
                          type="button"
                          className={`preset-card ${activePreset === "qwen_realtime" ? "active" : ""}`}
                          onClick={() => applyPreset("qwen_realtime")}
                        >
                          <div className="preset-title">Qwen 实时视频流（V1 主力）</div>
                          <div className="preset-models mono">
                            qwen3.8-omni-flash-realtime + MiniMax-M4
                          </div>
                          <div className="preset-desc">
                            阿里云百炼 WebSocket 实时推帧，低延迟闭环首选
                          </div>
                        </button>
                        <button
                          type="button"
                          className={`preset-card ${activePreset === "duplex_omni" ? "active" : ""}`}
                          onClick={() => applyPreset("duplex_omni")}
                        >
                          <div className="preset-title">MiniCPM-o 全双工实时流</div>
                          <div className="preset-models mono">MiniCPM-o-5.5 + MiniMax-M4</div>
                          <div className="preset-desc">
                            面壁原生 fc_duplex 全双工，极速视觉推帧与工具调用
                          </div>
                        </button>
                        <div className={`preset-card muted ${activePreset === "custom" ? "active" : ""}`}>
                          <div className="preset-title">自定义组合</div>
                          <div className="preset-models">自由混搭任意兼容服务商</div>
                          <div className="preset-desc">
                            在下方独立选择主控与规划模型，后端自动匹配协议
                          </div>
                        </div>
                      </div>
                    </div>

                    <div className="group">
                      <div className="group-label">服务商凭证库（切换互不覆盖，DPAPI 加密落盘）</div>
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
                                placeholder={
                                  activeProv.id === "ollama" ? "本地服务无需填写" : "sk-..."
                                }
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

                            {(activeProv.id === "bailian" ||
                              activeProv.id === "modelbest" ||
                              activeProv.id === "openai") && (
                              <div className="row stack">
                                <div className="row-title">Realtime WebSocket 地址</div>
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
                                    <span
                                      style={{
                                        color: "var(--ok)",
                                        fontWeight: 500,
                                        marginLeft: 8,
                                        fontSize: 11.5,
                                      }}
                                    >
                                      已缓存 {activeProv.cachedModels.length} 个模型
                                    </span>
                                  )}
                                </div>
                                <div className="row-sub">
                                  检测 {activeProv.name} 接口连通性并自动拉取可用模型到下方菜单
                                </div>
                              </div>
                              <button
                                className="btn"
                                onClick={() => handleTestConn(activeProv.id)}
                                disabled={testingConn}
                              >
                                {testingConn ? "检测中..." : "测试并拉取模型"}
                              </button>
                            </div>

                            {connResult && (
                              <div className="row stack">
                                <div className={`notice ${connResult.ok ? "ok" : "err"}`}>
                                  <div>
                                    {connResult.message}
                                    {connResult.ok && connResult.modelsCount > 0
                                      ? ` · 拉取到 ${connResult.modelsCount} 个模型`
                                      : ""}
                                  </div>
                                </div>
                              </div>
                            )}
                          </>
                        )}
                      </div>
                    </div>

                    <div className="group">
                      <div className="group-label">模型角色绑定</div>
                      <div className="group-box">
                        <div className="row stack">
                          <div className="row-info">
                            <div className="row-title">1. 视觉执行主控模型</div>
                            <div className="row-sub">
                              负责实时观看屏幕、决策动作原语与汇报进度（待机切换立即生效，运行中则下次任务生效）
                            </div>
                          </div>
                          <div className="role-pair">
                            <select
                              className="select"
                              style={{ width: 170, flexShrink: 0 }}
                              value={config.controllerProvider}
                              onChange={(e) => {
                                const pid = e.target.value;
                                setField("controllerProvider", pid);
                                const first = PROVIDER_MODEL_PRESETS[pid]?.controller?.[0];
                                if (first) setField("controllerModel", first);
                              }}
                            >
                              {providers.map((p) => (
                                <option key={p.id} value={p.id}>
                                  {p.name.split(" ")[0]}
                                </option>
                              ))}
                            </select>
                            <ModelComboBox
                              value={config.controllerModel}
                              onChange={(v) => setField("controllerModel", v)}
                              fetchedModels={ctrlFetched}
                              presetModels={ctrlPresets}
                              placeholder="选择或输入主控模型 ID"
                            />
                          </div>
                        </div>

                        <div className="row">
                          <div className="row-info">
                            <div className="row-title">启用按需规划模型（Planner）</div>
                            <div className="row-sub">
                              启动时待命零开销，仅在复杂拆解、停滞救场或完成复核时唤醒（目标 1.5–3s，硬超时 6–8s）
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
                            <div className="row-title">2. 任务规划模型（自动适配多模态 / 纯文本）</div>
                            <div className="row-sub">
                              多模态模型附带最新 1 张截图，纯文本模型自动降级为窗口与步骤摘要
                            </div>
                          </div>
                          <div className="role-pair">
                            <select
                              className="select"
                              style={{ width: 170, flexShrink: 0 }}
                              value={config.plannerProvider}
                              onChange={(e) => {
                                const pid = e.target.value;
                                setField("plannerProvider", pid);
                                const first = PROVIDER_MODEL_PRESETS[pid]?.planner?.[0];
                                if (first) setField("plannerModel", first);
                              }}
                            >
                              {providers.map((p) => (
                                <option key={p.id} value={p.id}>
                                  {p.name.split(" ")[0]}
                                </option>
                              ))}
                            </select>
                            <ModelComboBox
                              value={config.plannerModel}
                              onChange={(v) => setField("plannerModel", v)}
                              fetchedModels={plannerFetched}
                              presetModels={plannerPresets}
                              placeholder="选择或输入规划模型 ID（如 MiniMax-M4）"
                            />
                          </div>
                        </div>
                      </div>
                    </div>
                  </>
                );
              })()}

            {tab === "memory" && (
              <Playbooks
                autoLearning={Boolean(config.autoLearning)}
                onToggleAutoLearning={async (enabled) => {
                  // P1-09: field-level IPC update only — preserves unsaved drafts & dirty state in other tabs,
                  // and rolls back toggle cleanly on failure.
                  const prevVal = Boolean(config.autoLearning);
                  setConfig((prev) => (prev ? { ...prev, autoLearning: enabled } : prev));
                  try {
                    await invoke("set_auto_learning", { enabled });
                    flash(
                      enabled
                        ? "已开启自动记忆与空闲整理"
                        : "已关闭自动记忆（已有记忆仍可正常使用）"
                    );
                  } catch (e) {
                    setConfig((prev) => (prev ? { ...prev, autoLearning: prevVal } : prev));
                    flash(`保存失败：${String(e)}`);
                  }
                }}
              />
            )}

            {/* TAB: USAGE */}
            {tab === "usage" && (
              <>
                <div className="page-header">
                  <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between" }}>
                    <div>
                      <h1 className="page-title">用量与费用</h1>
                      <p className="page-desc">
                        实时统计所有模型调用的输入/输出 Token 与参考估算费用（保存在本地数据目录）。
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
                      输入 {fmtNum(usage?.todayInputTokens || 0)} · 输出{" "}
                      {fmtNum(usage?.todayOutputTokens || 0)}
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
                      今日约 {fmtCost(usage?.todayCostCny || 0)}（日预算上限 ¥{config.maxDailyCostCny}）
                    </div>
                  </div>
                </div>

                <div className="group">
                  <div className="group-label">按用途分布（主控 / 规划 / 记忆学习）</div>
                  <div className="group-box">
                    {usage && (usage.byCategory?.length ?? 0) > 0 ? (
                      <table className="usage-table">
                        <thead>
                          <tr>
                            <th>用途分类</th>
                            <th className="num">次数</th>
                            <th className="num">输入</th>
                            <th className="num">输出</th>
                            <th className="num">估算费用</th>
                          </tr>
                        </thead>
                        <tbody>
                          {(usage.byCategory ?? []).map((c) => {
                            const label =
                              c.category === "controller"
                                ? "视觉主控执行"
                                : c.category === "planner"
                                ? "规划协助与核验"
                                : c.category === "learning"
                                ? "记忆学习与整理"
                                : c.category;
                            return (
                              <tr key={c.category}>
                                <td style={{ fontWeight: 500 }}>{label}</td>
                                <td className="num">{c.calls}</td>
                                <td className="num">{fmtNum(c.inputTokens)}</td>
                                <td className="num">{fmtNum(c.outputTokens)}</td>
                                <td className="num">{fmtCost(c.estimatedCostCny)}</td>
                              </tr>
                            );
                          })}
                        </tbody>
                      </table>
                    ) : (
                      <div className="usage-empty">
                        暂无分类消耗记录，运行任务或整理记忆后将按用途分别统计。
                      </div>
                    )}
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
                                <span
                                  style={{
                                    color: "var(--text-muted)",
                                    marginLeft: 6,
                                    fontSize: 11,
                                  }}
                                >
                                  {b.providerId}
                                </span>
                              </td>
                              <td className="num">{b.calls}</td>
                              <td className="num">{fmtNum(b.inputTokens)}</td>
                              <td className="num">{fmtNum(b.outputTokens)}</td>
                              <td className="num">
                                {b.priceKnown ? fmtCost(b.estimatedCostCny) : "费用未知"}
                              </td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    ) : (
                      <div className="usage-empty">
                        暂无模型调用记录，执行任意任务后会自动实时更新。
                      </div>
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
                                <div
                                  style={{
                                    fontWeight: 500,
                                    maxWidth: 260,
                                    overflow: "hidden",
                                    textOverflow: "ellipsis",
                                    whiteSpace: "nowrap",
                                  }}
                                  title={t.task}
                                >
                                  {t.task}
                                </div>
                                <div style={{ color: "var(--text-muted)", fontSize: 11 }}>
                                  {t.date} · {t.engine}
                                </div>
                              </td>
                              <td className="num">{t.steps}</td>
                              <td className="num">{fmtNum(t.totalTokens)}</td>
                              <td className="num">
                                {t.accounting?.unknownCalls
                                  ? "费用未知"
                                  : fmtCost(t.estimatedCostCny)}
                              </td>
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

            {/* TAB: CAPTURE */}
            {tab === "capture" && (
              <>
                <div className="page-header">
                  <h1 className="page-title">屏幕与性能</h1>
                  <p className="page-desc">
                    调整硬件采屏清晰度、动态帧率与本地轨迹录制，平衡识别精度与流量消耗。
                  </p>
                </div>

                <div className="group">
                  <div className="group-label">采集与录制参数</div>
                  <div className="group-box">
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">采集显示器</div>
                        <div className="row-sub">支持主屏、跟随前台窗口所在屏或指定扩展屏</div>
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
                        <div className="row-sub">越高越清晰，局部小字可由模型按需高清特写</div>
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
                        <div className="row-sub">静止时降频并跳过无变化帧以节省 Token</div>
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
                        <div className="row-title">动作后提帧率</div>
                        <div className="row-sub">每次动作后 1–2 秒拉高帧率捕获弹窗与动画</div>
                      </div>
                      <div className="range-wrap">
                        <input
                          type="range"
                          min={1}
                          max={12}
                          step={1}
                          value={config.activeFps}
                          onChange={(e) => setField("activeFps", parseFloat(e.target.value))}
                        />
                        <span className="range-val">{config.activeFps} fps</span>
                      </div>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">采集中隐藏悬浮条与覆盖层自身</div>
                        <div className="row-sub">
                          通过系统原生 WDA_EXCLUDEFROMCAPTURE 排除自身窗口，不干扰识别
                        </div>
                      </div>
                      <label className="switch">
                        <input
                          type="checkbox"
                          checked={config.excludeOverlayFromCapture}
                          onChange={(e) =>
                            setField("excludeOverlayFromCapture", e.target.checked)
                          }
                        />
                        <span className="slider" />
                      </label>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">本地任务轨迹录制（排障与评测）</div>
                        <div className="row-sub">
                          保存模型无关的 trace.jsonl 与关键帧（默认滚动保留最近 {config.maxStoredTraces} 条，隐私期间禁落盘）
                        </div>
                      </div>
                      <label className="switch">
                        <input
                          type="checkbox"
                          checked={config.traceRecordingEnabled}
                          onChange={(e) => setField("traceRecordingEnabled", e.target.checked)}
                        />
                        <span className="slider" />
                      </label>
                    </div>
                  </div>
                </div>

                <div className="group">
                  <div className="group-label">本地能力自检</div>
                  <div className="group-box">
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">硬件截屏与平滑键鼠注入</div>
                        <div className="row-sub">
                          验证多屏 DXGI/GDI 截屏耗时、AI 专属注入标记与悬浮条自动避让
                        </div>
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
                              {captureRes.outputWidth}×{captureRes.outputHeight} ({captureRes.backend})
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

            {/* TAB: SHORTCUTS & TAKEOVER */}
            {tab === "controls" && (
              <>
                <div className="page-header">
                  <h1 className="page-title">快捷键与接管</h1>
                  <p className="page-desc">
                    管理全局唤起、物理键鼠接管、空闲自动续跑与双击 Esc 紧急停止（实时语音将在后续版本开放）。
                  </p>
                </div>

                <div className="group">
                  <div className="group-label">快捷方式与控制权</div>
                  <div className="group-box">
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">唤起 / 隐藏悬浮指令条</div>
                        <div className="row-sub">随时在任意应用上方呼出或收起悬浮条</div>
                      </div>
                      <span className="kbd">{config.wakeShortcut}</span>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">移动鼠标接管</div>
                        <div className="row-sub">
                          开启后，大幅移动鼠标即可瞬间接管（带防抖阈值）；手动点击、滚轮或按键始终立刻接管
                        </div>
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
                        <div className="row-title">物理接管后自动继续</div>
                        <div className="row-sub">
                          键鼠静止后自动继续原任务。手动暂停、隐私拦截、高危确认、按住按键或打字时绝不自动恢复
                        </div>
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
                        <div className="row-sub">
                          单按 Esc 原样透传给当前软件/游戏，420ms 内连按两次立即急停并释放所有按键
                        </div>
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
                  <div className="group-label">本次运行的底层钩子诊断</div>
                  <div className="group-box">
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">急停与鼠标事件核对</div>
                        <div className="row-sub" role="status">
                          {hookStatus ||
                            "可在「安全与隐私」中打开测试弹窗，切换到其他窗口双击 Esc，再点此读取钩子计数。"}
                        </div>
                        {runtime.restrictedInput && (
                          <div className="row-sub" style={{ color: "var(--err)" }}>
                            底层钩子权限受限，已启用备用检测；建议优先使用悬浮条或托盘停止按钮。
                          </div>
                        )}
                      </div>
                      <button className="btn" onClick={readHookStatus}>
                        读取计数
                      </button>
                    </div>
                  </div>
                </div>

                {hookLogs.length > 0 && (
                  <div className="group">
                    <div className="group-label">最近钩子事件记录</div>
                    <div className="log-box">
                      {hookLogs.map((line, i) => (
                        <div key={i}>{line}</div>
                      ))}
                    </div>
                  </div>
                )}
              </>
            )}

            {/* TAB: OVERLAY */}
            {tab === "overlay" && (
              <>
                <div className="page-header">
                  <h1 className="page-title">悬浮层外观</h1>
                  <p className="page-desc">
                    自定义悬浮输入框展开上限、屏幕回答框样式，以及置顶覆盖层的指针与步骤字幕。
                  </p>
                </div>

                <div className="group">
                  <div className="group-label">悬浮输入框</div>
                  <div className="group-box">
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">最大展开宽度</div>
                        <div className="row-sub">
                          输入较长指令时先横向变宽至该上限（默认 680px，上限 840px）
                        </div>
                      </div>
                      <div className="range-wrap">
                        <input
                          type="range"
                          min={460}
                          max={840}
                          step={20}
                          value={config.pillMaxWidth ?? 680}
                          onChange={(e) =>
                            setField("pillMaxWidth", parseInt(e.target.value, 10))
                          }
                        />
                        <span className="range-val">{config.pillMaxWidth ?? 680}px</span>
                      </div>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">最大展开行数</div>
                        <div className="row-sub">
                          超过一行宽度后自动纵向增高，超出上限后内部滚动（Shift+Enter 换行）
                        </div>
                      </div>
                      <select
                        className="select compact"
                        value={config.pillMaxLines ?? 2}
                        onChange={(e) =>
                          setField("pillMaxLines", parseInt(e.target.value, 10))
                        }
                      >
                        <option value={1}>1 行（仅横向展开）</option>
                        <option value={2}>2 行（默认）</option>
                        <option value={3}>3 行</option>
                        <option value={4}>4 行（上限）</option>
                      </select>
                    </div>
                  </div>
                </div>

                <div className="group">
                  <div className="group-label">屏幕回答框</div>
                  <div className="group-box">
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">默认背景样式</div>
                        <div className="row-sub">
                          仅在询问类问答时弹出，回答框右上角也支持一键切换
                        </div>
                      </div>
                      <select
                        className="select compact"
                        value={config.answerBgMode || "glass"}
                        onChange={(e) => setField("answerBgMode", e.target.value)}
                      >
                        <option value="glass">磨砂玻璃（随浅/深色主题）</option>
                        <option value="transparent">极简高透明悬浮字</option>
                      </select>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">回答字体颜色</div>
                        <div className="row-sub">
                          默认墨黑；使用中也可直接对悬浮输入框告诉 AI 更改颜色（如“把字体改成白色”）
                        </div>
                      </div>
                      <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
                        <div className="swatches">
                          {ANSWER_FONT_SWATCHES.map((item) => {
                            const active =
                              (config.answerFontColor || "#0f172a").toLowerCase() ===
                              item.color.toLowerCase();
                            return (
                              <button
                                key={item.color}
                                type="button"
                                title={item.label}
                                className={`swatch ${active ? "active" : ""}`}
                                style={{
                                  background: item.color,
                                  border:
                                    item.color === "#ffffff"
                                      ? "1px solid rgba(148, 163, 184, 0.7)"
                                      : undefined,
                                }}
                                onClick={() => setField("answerFontColor", item.color)}
                              />
                            );
                          })}
                        </div>
                        <input
                          type="color"
                          title="自定义字体颜色"
                          value={config.answerFontColor || "#0f172a"}
                          onChange={(e) => setField("answerFontColor", e.target.value)}
                          style={{
                            width: 26,
                            height: 26,
                            padding: 0,
                            border: "1px solid var(--border)",
                            borderRadius: 6,
                            background: "transparent",
                            cursor: "pointer",
                          }}
                        />
                      </div>
                    </div>
                  </div>
                </div>

                <div className="group">
                  <div className="group-label">显示样式</div>
                  <div className="group-box">
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">指针与高亮色</div>
                        <div className="row-sub">用于区分 AI 轨迹光标与系统鼠标</div>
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
                        <div className="row-title">AI 光标轨迹模式</div>
                        <div className="row-sub">
                          {config.cursorPreviewMode === "visual_lead"
                            ? "视觉先行：蓝标先平滑飞到目标，到位起波纹时真实点击才落下（画面零抢跑，每步约多 100–200ms）"
                            : "同步双驱动：蓝标与真实鼠标共用同一轨迹时钟同步移动（零额外延迟，手感极速跟手）"}
                        </div>
                      </div>
                      <select
                        className="select compact"
                        value={config.cursorPreviewMode || "visual_lead"}
                        onChange={(e) => setField("cursorPreviewMode", e.target.value)}
                      >
                        <option value="visual_lead">视觉先行（先轨迹后落点）</option>
                        <option value="sync_parallel">同步双驱动（零延迟同步）</option>
                      </select>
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
                          onChange={(e) =>
                            setField("overlayOpacity", parseFloat(e.target.value))
                          }
                        />
                        <span className="range-val">
                          {Math.round(config.overlayOpacity * 100)}%
                        </span>
                      </div>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">屏幕边缘状态边框</div>
                        <div className="row-sub">执行操作时在屏幕边缘显示柔和呼吸指示光</div>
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
                        <div className="row-title">执行步骤字幕</div>
                        <div className="row-sub">实时展示当前每一步正在执行的操作与意图</div>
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

                    {config.showSubtitles && (
                      <div className="row">
                        <div className="row-info">
                          <div className="row-title">步骤字幕显示位置</div>
                          <div className="row-sub">
                            选择将每一步状态显示在悬浮输入框下方，或固定在屏幕底部
                          </div>
                        </div>
                        <select
                          className="select compact"
                          value={config.subtitlePosition || "below_pill"}
                          onChange={(e) => setField("subtitlePosition", e.target.value)}
                        >
                          <option value="below_pill">输入框下方（默认）</option>
                          <option value="screen_bottom">屏幕底部</option>
                        </select>
                      </div>
                    )}

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">效果预览</div>
                        <div className="row-sub">在当前显示器演示完整轨迹、波纹与目标高亮</div>
                      </div>
                      <button
                        className="btn"
                        onClick={() => invoke("demo_overlay").catch((e) => flash(String(e)))}
                      >
                        预览效果
                      </button>
                    </div>
                  </div>
                </div>
              </>
            )}

            {/* TAB: SAFETY & PRIVACY */}
            {tab === "safety" && (
              <>
                <div className="page-header">
                  <h1 className="page-title">安全、隐私与预算</h1>
                  <p className="page-desc">
                    配置一键隐私遮蔽、高危操作人工确认、隐私黑名单及单任务步数/费用护栏。
                  </p>
                </div>

                <div className="group">
                  <div className="group-label">隐私保护与确认开关</div>
                  <div className="group-box">
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">一键隐私遮蔽（实时生效）</div>
                        <div className="row-sub">
                          开启后全局强制断流停采，确保任何画面都不会离开本机（与托盘菜单同步）
                        </div>
                      </div>
                      <label className="switch">
                        <input
                          type="checkbox"
                          checked={runtime.privacyShield}
                          onChange={(e) =>
                            invoke("set_privacy_shield", { enabled: e.target.checked }).catch(
                              (err) => flash(String(err))
                            )
                          }
                        />
                        <span className="slider" />
                      </label>
                    </div>

                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">发送消息或邮件前确认</div>
                        <div className="row-sub">点击发送、提交或对外发布内容前弹出确认卡</div>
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
                        <div className="row-title">永久删除文件前确认</div>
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
                        <div className="row-title">支付与转账前确认</div>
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
                        <div className="row-title">终端高危命令前确认</div>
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
                            ? "当前进程底层钩子受限，请优先使用悬浮条或托盘停止按钮。"
                            : runtime.isElevated
                            ? "当前已以管理员身份运行，可操控提权窗口"
                            : "当前为普通权限，若需操控管理员软件或游戏可一键提权重启"}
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
                        <div className="row-title">统一屏幕询问卡预览</div>
                        <div className="row-sub">
                          演示悬浮条确认卡与 Overlay 目标标框，并可用于测试全局双击 Esc 急停
                        </div>
                      </div>
                      <button
                        className="btn"
                        onClick={() =>
                          invoke("trigger_demo_prompt").catch((e) => flash(String(e)))
                        }
                      >
                        测试弹窗
                      </button>
                    </div>
                  </div>
                </div>

                <div className="group">
                  <div className="group-label">步数与费用预算护栏</div>
                  <div className="group-box">
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">单任务最大步数上限</div>
                        <div className="row-sub">触达上限时暂停并弹窗询问是否追加继续</div>
                      </div>
                      <input
                        className="input mono"
                        type="number"
                        min={5}
                        max={200}
                        style={{ width: 96 }}
                        value={config.maxStepsPerTask}
                        onChange={(e) =>
                          setField("maxStepsPerTask", Math.max(5, Number(e.target.value) || 35))
                        }
                      />
                    </div>
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">单任务费用预算上限 (CNY)</div>
                        <div className="row-sub">估算费用超出后暂停询问，防止后台失控烧钱</div>
                      </div>
                      <input
                        className="input mono"
                        type="number"
                        step={0.5}
                        min={0.5}
                        max={500}
                        style={{ width: 96 }}
                        value={config.maxTaskCostCny}
                        onChange={(e) =>
                          setField("maxTaskCostCny", Math.max(0.5, Number(e.target.value) || 2.0))
                        }
                      />
                    </div>
                    <div className="row">
                      <div className="row-info">
                        <div className="row-title">单日总费用上限 (CNY)</div>
                        <div className="row-sub">当日累计费用触达阈值时弹出提醒</div>
                      </div>
                      <input
                        className="input mono"
                        type="number"
                        step={1}
                        min={1}
                        max={2000}
                        style={{ width: 96 }}
                        value={config.maxDailyCostCny}
                        onChange={(e) =>
                          setField("maxDailyCostCny", Math.max(1, Number(e.target.value) || 20.0))
                        }
                      />
                    </div>
                  </div>
                </div>

                <div className="group">
                  <div className="group-label">隐私排除名单</div>
                  <div className="group-box">
                    <div className="row stack">
                      <div className="row-sub">
                        按前景进程名或窗口标题关键词匹配，命中时立刻停帧断流、禁止轨迹截图落盘并严禁自动学习
                      </div>
                      <div style={{ display: "flex", gap: 8 }}>
                        <input
                          className="input full"
                          value={newBlacklistItem}
                          onChange={(e) => setNewBlacklistItem(e.target.value)}
                          onKeyDown={(e) => e.key === "Enter" && addBlacklist()}
                          placeholder="输入进程名或窗口关键词，回车添加"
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

import React, { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  Square,
  Play,
  AlertCircle,
  Check,
  X,
  ArrowUp,
  Mic,
  MicOff,
  Eye,
  MousePointer2,
  GripVertical,
} from "lucide-react";
import type { RuntimeState } from "../types";
import { useWindowEscape } from "../useWindowEscape";

export default function PillApp() {
  const [runtime, setRuntime] = useState<RuntimeState | null>(null);
  useWindowEscape(runtime);
  const [input, setInput] = useState("");
  const [inputFocused, setInputFocused] = useState(false);
  const [plannerWait, setPlannerWait] = useState<[number, string] | null>(null);
  const [voiceLine, setVoiceLine] = useState("");
  const [errMsg, setErrMsg] = useState("");
  const inputRef = useRef<HTMLInputElement | null>(null);

  useEffect(() => {
    invoke<RuntimeState>("get_runtime_state").then(setRuntime).catch(console.error);
    const u1 = listen<RuntimeState>("runtime-state", (e) => {
      setRuntime(e.payload);
      if (
        e.payload.lastOutcome === "failed" ||
        (e.payload.lastOutcome == null && e.payload.statusMessage?.startsWith("执行失败"))
      ) {
        setErrMsg(e.payload.statusMessage);
      } else if (e.payload.active || e.payload.lastOutcome === "completed") {
        setErrMsg("");
      }
    });
    const waiting = listen<[number, string]>("planner-wait", (e) => setPlannerWait(e.payload));
    const u2 = listen<string>("voice-transcript", (e) => setVoiceLine(e.payload));
    const u3 = listen<boolean>("focus-command-input", () => {
      setTimeout(() => inputRef.current?.focus(), 40);
    });
    return () => {
      waiting.then((f) => f());
      u1.then((f) => f());
      u2.then((f) => f());
      u3.then((f) => f());
    };
  }, []);

  const taskId = runtime?.taskId;
  const typingPaused = Boolean(runtime?.active && (inputFocused || input.trim().length > 0));
  useEffect(() => {
    if (taskId == null) return;
    invoke("set_user_typing_pause", { taskId, paused: typingPaused }).catch((e) => setErrMsg(String(e)));
  }, [taskId, typingPaused]);

  useEffect(() => {
    if (!runtime?.voiceActive) setVoiceLine("");
  }, [runtime?.voiceActive]);

  function handleStartDrag(e: React.MouseEvent) {
    if (e.button !== 0) return;
    invoke("start_pill_drag").catch(console.error);
  }

  async function handleSubmit(e?: React.FormEvent) {
    e?.preventDefault();
    const task = input.trim();
    if (!task) return;
    setErrMsg("");
    try {
      // The backend queues the correction and releases the pause together.
      await invoke("submit_task", { task, taskId: taskId ?? null });
      setInput("");
      setInputFocused(false);
      inputRef.current?.blur();
    } catch (err) {
      setErrMsg(String(err));
    }
  }

  async function handleToggleVoice() {
    setErrMsg("");
    try {
      await invoke("toggle_voice");
    } catch (err) {
      setErrMsg(String(err));
    }
  }

  if (!runtime) return null;

  const confirm = runtime.pendingConfirmation;
  const isGuide = runtime.mode === "guide";
  const busy = runtime.active;
  const manual = runtime.pauseReason === "mouse" || runtime.pauseReason === "manual";
  const paused = typingPaused || Boolean(runtime.pauseReason);
  const pauseText = runtime.pauseReason === "mouse" ? "已手动接管，可输入新指令或点击继续"
    : runtime.pauseReason === "manual" ? (runtime.statusMessage?.startsWith("已暂停：")
      ? runtime.statusMessage : "已暂停，点击继续或输入新指令")
    : runtime.pauseReason === "voice" ? "执行已暂停，正在听取语音指令…"
    : "已暂停，按回车纠偏，按 Esc 取消输入";
  const isDefaultIdle =
    !runtime.statusMessage ||
    runtime.statusMessage.startsWith("就绪") ||
    runtime.statusMessage.startsWith("代理执行模式") ||
    runtime.statusMessage.startsWith("屏幕引导模式");
  const placeholder = errMsg
    ? errMsg
    : paused
    ? pauseText
    : busy
    ? (plannerWait && plannerWait[0] === taskId && plannerWait[1]) || "执行中 — 点此打字将自动暂停，回车继续..."
    : voiceLine
    ? voiceLine
    : !isDefaultIdle
    ? runtime.statusMessage
    : isGuide
    ? "引导模式：问我某个按钮在哪..."
    : runtime.restrictedInput
    ? "权限受限，建议切换引导模式。急停请点停止按钮"
    : "输入任务，回车执行...";

  return (
    <div
      style={{
        width: "100vw",
        height: "100vh",
        display: "flex",
        flexDirection: "column",
        justifyContent: "flex-start",
        margin: 0,
        padding: 0,
        overflow: "hidden",
        background: "transparent",
        fontFamily: '"PingFang SC", "Microsoft YaHei UI", "Segoe UI", system-ui, sans-serif',
        userSelect: "none",
      }}
    >
      {/* Single Ultra-Compact Skydive Floating Pill (anchored at TOP, exact 54px height) */}
      <form
        onSubmit={handleSubmit}
        style={{
          height: 54,
          width: "100%",
          boxSizing: "border-box",
          display: "flex",
          alignItems: "center",
          gap: 6,
          padding: "0 8px 0 4px",
          borderRadius: 27,
          background: "rgba(255, 255, 255, 0.96)",
          border: `1px solid ${
            paused
              ? "#f59e0b"
              : busy
              ? "#16a34a"
              : runtime.voiceActive
              ? "#2563eb"
              : "rgba(0, 0, 0, 0.14)"
          }`,
          color: "#111113",
          flexShrink: 0,
        }}
      >
        {/* Reliable Native Win32 Drag Handle (works on first grab even when unfocused) */}
        <div
          onMouseDown={handleStartDrag}
          style={{
            display: "grid",
            placeItems: "center",
            width: 32,
            height: 48,
            cursor: "grab",
            color: "#a1a1aa",
            flexShrink: 0,
          }}
          title="按住拖动指令条（Alt+Space 隐藏/唤起）"
        >
          <GripVertical size={15} style={{ pointerEvents: "none" }} />
        </div>

        {/* Mic Toggle */}
        <button
          type="button"
          onClick={handleToggleVoice}
          style={{
            display: "grid",
            placeItems: "center",
            width: 34,
            height: 34,
            borderRadius: "50%",
            border: "none",
            background: runtime.voiceActive ? "#e11d48" : "#f4f4f5",
            color: runtime.voiceActive ? "#fff" : "#27272a",
            cursor: "pointer",
            flexShrink: 0,
          }}
          title={runtime.voiceActive ? "关闭实时语音" : "开启实时语音"}
        >
          {runtime.voiceActive ? <MicOff size={15} /> : <Mic size={15} />}
        </button>

        {/* Minimal Single-Line Input (stays enabled while busy for live mid-task steering!) */}
        <input
          ref={inputRef}
          value={input}
          onFocus={() => setInputFocused(true)}
          onBlur={() => setInputFocused(false)}
          onChange={(e) => {
            setErrMsg("");
            setInput(e.target.value);
          }}
          onKeyDown={(e) => {
            if (e.key === "Escape") {
              if (busy) {
                setInput("");
                setInputFocused(false);
                inputRef.current?.blur();
              } else if (!runtime.voiceActive) {
                invoke("hide_command_bar");
              }
            }
          }}
          placeholder={placeholder}
          title={paused ? pauseText : runtime.statusMessage || placeholder}
          aria-label={paused ? pauseText : "桌面任务或纠偏指令"}
          style={{
            flex: 1,
            minWidth: 0,
            height: 36,
            border: "none",
            background: "transparent",
            color: "#111113",
            fontSize: 13.5,
            outline: "none",
            padding: "0 4px",
            userSelect: "text",
          }}
        />

        {/* Compact Mode Icon Toggle */}
        <button
          type="button"
          onClick={() => invoke("set_mode", { mode: isGuide ? "agent" : "guide" })}
          style={{
            display: "grid",
            placeItems: "center",
            width: 32,
            height: 32,
            borderRadius: "50%",
            border: "none",
            background: isGuide ? "#f4f4f5" : "transparent",
            color: isGuide ? "#111113" : "#71717a",
            cursor: "pointer",
            flexShrink: 0,
          }}
          title={isGuide ? "当前：仅高亮引导（点击切换自动执行）" : "当前：自动执行（点击切换仅高亮引导）"}
        >
          {isGuide ? <Eye size={15} /> : <MousePointer2 size={15} />}
        </button>

        {manual && !input.trim() && (
          <button
            type="button"
            title="继续原任务并重新观察桌面"
            aria-label="继续原任务"
            onClick={() => invoke("resume_task", { taskId }).catch((e) => setErrMsg(String(e)))}
            style={{ display: "grid", placeItems: "center", width: 34, height: 34, borderRadius: "50%", border: "none", background: "#fef3c7", color: "#92400e", cursor: "pointer", flexShrink: 0 }}
          >
            <Play size={15} fill="currentColor" />
          </button>
        )}
        {/* Primary Action: Send (or Steer when typing mid-task) / Stop */}
        {(busy || runtime.voiceActive) && (
          <button
            type="button"
            aria-label="立即停止任务和语音"
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => invoke("emergency_stop", { reason: "用户停止" }).catch((e) => setErrMsg(String(e)))}
            style={{
              display: "grid",
              placeItems: "center",
              width: 36,
              height: 36,
              borderRadius: "50%",
              border: "none",
              background: "#e11d48",
              color: "#fff",
              cursor: "pointer",
              flexShrink: 0,
            }}
            title="立即停止任务和语音"
          >
            <Square size={12} fill="#fff" />
          </button>
        )}
        {((!busy && !runtime.voiceActive) || input.trim().length > 0) && (
          <button
            type="submit"
            disabled={!input.trim()}
            style={{
              display: "grid",
              placeItems: "center",
              width: 36,
              height: 36,
              borderRadius: "50%",
              border: "none",
              background: input.trim() ? (busy ? "#2563eb" : "#111113") : "#e4e4e7",
              color: input.trim() ? "#fff" : "#a1a1aa",
              cursor: input.trim() ? "pointer" : "not-allowed",
              flexShrink: 0,
            }}
            title={busy ? "中途纠偏并注入当前任务（回车）" : "发送执行（回车）"}
          >
            <ArrowUp size={17} strokeWidth={2.3} />
          </button>
        )}
      </form>

      {/* High-Risk Confirmation Card (drops smoothly BELOW the top pill when triggered) */}
      {confirm && (
        <div
          style={{
            height: 94,
            marginTop: 8,
            padding: "10px 14px",
            borderRadius: 14,
            background: "rgba(255, 255, 255, 0.98)",
            border: "1px solid #fda4af",
            color: "#111113",
            display: "flex",
            flexDirection: "column",
            justifyContent: "space-between",
            boxSizing: "border-box",
          }}
        >
          <div
            style={{
              display: "flex",
              alignItems: "center",
              gap: 6,
              fontSize: 12.5,
              fontWeight: 600,
              color: "#be123c",
            }}
          >
            <AlertCircle size={14} /> {confirm.title}
          </div>
          <div
            style={{
              fontSize: 11.5,
              color: "#52525b",
              whiteSpace: "nowrap",
              overflow: "hidden",
              textOverflow: "ellipsis",
            }}
            title={confirm.detail}
          >
            {confirm.detail}
          </div>
          <div style={{ display: "flex", justifyContent: "flex-end", gap: 6 }}>
            <button
              onClick={() => invoke("resolve_confirmation", { id: confirm.id, approved: false })}
              style={{
                display: "inline-flex",
                alignItems: "center",
                gap: 4,
                height: 26,
                padding: "0 10px",
                borderRadius: 7,
                border: "1px solid #e4e4e7",
                background: "#fff",
                color: "#27272a",
                fontSize: 12,
                fontWeight: 500,
                cursor: "pointer",
              }}
            >
              <X size={12} /> 拒绝
            </button>
            <button
              onClick={() => invoke("resolve_confirmation", { id: confirm.id, approved: true })}
              style={{
                display: "inline-flex",
                alignItems: "center",
                gap: 4,
                height: 26,
                padding: "0 10px",
                borderRadius: 7,
                border: "none",
                background: "#111113",
                color: "#fff",
                fontSize: 12,
                fontWeight: 500,
                cursor: "pointer",
              }}
            >
              <Check size={12} /> 允许
            </button>
          </div>
        </div>
      )}
    </div>
  );
}

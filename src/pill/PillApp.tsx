import React, { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  Square,
  Play,
  AlertCircle,
  ArrowUp,
  MicOff,
  MousePointer2,
  GripVertical,
  ShieldAlert,
} from "lucide-react";
import type { RuntimeState } from "../types";
import { useWindowEscape } from "../useWindowEscape";

export default function PillApp() {
  const [runtime, setRuntime] = useState<RuntimeState | null>(null);
  useWindowEscape(runtime);
  const [input, setInput] = useState("");
  const [inputFocused, setInputFocused] = useState(false);
  const [errMsg, setErrMsg] = useState("");
  const inputRef = useRef<HTMLInputElement | null>(null);
  const prevTypingRef = useRef<{ taskId: number | null; paused: boolean }>({ taskId: null, paused: false });
  const suppressNextTypingEffect = useRef(false);

  useEffect(() => {
    invoke<RuntimeState>("get_runtime_state").then(setRuntime).catch(console.error);
    const u1 = listen<RuntimeState>("runtime-state", (e) => {
      setRuntime(e.payload);
      if (e.payload.lastOutcome === "failed") {
        setErrMsg(e.payload.statusMessage);
      } else if (e.payload.active || e.payload.lastOutcome === "completed") {
        setErrMsg("");
      }
    });
    const u2 = listen<boolean>("focus-command-input", () => {
      setTimeout(() => inputRef.current?.focus(), 40);
    });
    // P0-04: lightweight dedicated memory-hint event (never touches hook arming or newer tasks)
    const u3 = listen<{ taskId: number; revision: number; statusMessage: string }>(
      "memory-hint",
      (e) => {
        setRuntime((prev) => {
          if (!prev || prev.active || prev.revision !== e.payload.revision) {
            return prev;
          }
          return { ...prev, statusMessage: e.payload.statusMessage };
        });
      }
    );
    return () => {
      u1.then((f) => f());
      u2.then((f) => f());
      u3.then((f) => f());
    };
  }, []);

  const taskId = runtime?.taskId;
  const typingPaused = Boolean(runtime?.active && (inputFocused || input.trim().length > 0));
  useEffect(() => {
    if (suppressNextTypingEffect.current) {
      suppressNextTypingEffect.current = false;
      prevTypingRef.current = { taskId: taskId ?? null, paused: typingPaused };
      return;
    }
    if (taskId == null) {
      prevTypingRef.current = { taskId: null, paused: false };
      return;
    }
    const prev = prevTypingRef.current;
    if (prev.taskId === taskId && prev.paused === typingPaused) return;
    prevTypingRef.current = { taskId, paused: typingPaused };
    // P2-01: always sync real typingPaused transitions to backend so fast focus->blur before
    // runtime-state broadcast never leaves backend stuck paused; backend guards pauseReason=="typing".
    invoke("set_user_typing_pause", { taskId, paused: typingPaused }).catch((e) =>
      setErrMsg(String(e))
    );
  }, [taskId, typingPaused]);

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
      suppressNextTypingEffect.current = true;
      await invoke("submit_task", { task });
      setInput("");
      setInputFocused(false);
      inputRef.current?.blur();
    } catch (err) {
      suppressNextTypingEffect.current = false;
      setErrMsg(String(err));
    }
  }

  if (!runtime) return null;

  const prompt = runtime.pendingPrompt;
  const busy = runtime.active;
  const manual =
    runtime.pauseReason === "mouse" ||
    runtime.pauseReason === "manual" ||
    runtime.pauseReason === "content_filter";
  const paused = typingPaused || Boolean(runtime.pauseReason);
  const pauseText =
    runtime.pauseReason === "mouse"
      ? "已手动接管，静止后自动继续或点此纠偏"
      : runtime.pauseReason === "privacy"
      ? "隐私保护已暂停画面共享"
      : runtime.pauseReason === "manual"
      ? runtime.statusMessage || "已暂停，点击继续或输入新指令"
      : runtime.pauseReason === "confirmation"
      ? "等待下方确认操作…"
      : runtime.pauseReason === "budget"
      ? "费用/步数预算已触发，请处理下方确认卡…"
      : "已暂停，按回车纠偏，按 Esc 取消输入";

  const isDefaultIdle = !runtime.statusMessage || runtime.statusMessage === "就绪";
  const placeholder = errMsg
    ? errMsg
    : runtime.privacyShield
    ? "一键隐私遮蔽已开启（全局停采）"
    : paused
    ? pauseText
    : busy
    ? runtime.plannerWaitMessage || "执行中 — 点此打字将自动暂停，回车继续..."
    : !isDefaultIdle
    ? runtime.statusMessage
    : runtime.restrictedInput
    ? "输入任务，回车执行（权限受限，急停请点右侧停止按钮）"
    : "输入桌面任务，回车执行...";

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
            runtime.privacyShield
              ? "#e11d48"
              : paused
              ? "#f59e0b"
              : busy
              ? "#16a34a"
              : "rgba(0, 0, 0, 0.14)"
          }`,
          color: "#111113",
          flexShrink: 0,
        }}
      >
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

        <button
          type="button"
          disabled
          style={{
            display: "grid",
            placeItems: "center",
            width: 34,
            height: 34,
            borderRadius: "50%",
            border: "none",
            background: "#f4f4f5",
            color: "#a1a1aa",
            cursor: "not-allowed",
            flexShrink: 0,
          }}
          title="实时语音将在后续版本开放（V1 聚焦文字指令 + 实时视频流）"
        >
          <MicOff size={15} />
        </button>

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
              } else {
                invoke("hide_command_bar").catch(console.error);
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

        <div
          style={{
            display: "grid",
            placeItems: "center",
            width: 32,
            height: 32,
            borderRadius: "50%",
            color: "#71717a",
            flexShrink: 0,
          }}
          title="当前：自动代理操控模式（引导模式将在后续版本开放）"
        >
          <MousePointer2 size={15} />
        </div>

        {manual && !input.trim() && (
          <button
            type="button"
            title="继续原任务并重新观察桌面"
            aria-label="继续原任务"
            onClick={() => invoke("resume_task", { taskId }).catch((e) => setErrMsg(String(e)))}
            style={{
              display: "grid",
              placeItems: "center",
              width: 34,
              height: 34,
              borderRadius: "50%",
              border: "none",
              background: "#fef3c7",
              color: "#92400e",
              cursor: "pointer",
              flexShrink: 0,
            }}
          >
            <Play size={15} fill="currentColor" />
          </button>
        )}

        {(busy || prompt) && (
          <button
            type="button"
            aria-label="立即停止任务"
            onMouseDown={(e) => e.preventDefault()}
            onClick={() =>
              invoke("emergency_stop", { reason: "用户停止" }).catch((e) => setErrMsg(String(e)))
            }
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
            title="立即停止任务（或全局双击 Esc）"
          >
            <Square size={12} fill="#fff" />
          </button>
        )}

        {(!busy || input.trim().length > 0) && (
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

      {prompt && (
        <div
          style={{
            minHeight: 98,
            marginTop: 8,
            padding: "10px 14px",
            borderRadius: 14,
            background: "rgba(255, 255, 255, 0.98)",
            border: `1px solid ${prompt.riskLevel === "high" ? "#fda4af" : "#bfdbfe"}`,
            color: "#111113",
            display: "flex",
            flexDirection: "column",
            justifyContent: "space-between",
            gap: 6,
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
              color: prompt.riskLevel === "high" ? "#be123c" : "#1d4ed8",
            }}
          >
            {prompt.kind === "privacy" ? <ShieldAlert size={14} /> : <AlertCircle size={14} />}
            <span>{prompt.title}</span>
          </div>
          <div
            style={{
              fontSize: 11.5,
              color: "#52525b",
              whiteSpace: "nowrap",
              overflow: "hidden",
              textOverflow: "ellipsis",
            }}
            title={prompt.detail}
          >
            {prompt.detail}
          </div>
          <div style={{ display: "flex", justifyContent: "flex-end", gap: 6 }}>
            {prompt.options.map((opt) => {
              const isPrimary = opt.style === "primary";
              const isDanger = opt.style === "danger";
              return (
                <button
                  key={opt.id}
                  type="button"
                  onClick={() =>
                    invoke("resolve_prompt", { id: prompt.id, choice: opt.id }).catch((e) =>
                      setErrMsg(String(e))
                    )
                  }
                  style={{
                    display: "inline-flex",
                    alignItems: "center",
                    gap: 4,
                    height: 26,
                    padding: "0 10px",
                    borderRadius: 7,
                    border: isPrimary || isDanger ? "none" : "1px solid #e4e4e7",
                    background: isDanger ? "#e11d48" : isPrimary ? "#111113" : "#fff",
                    color: isPrimary || isDanger ? "#fff" : "#27272a",
                    fontSize: 12,
                    fontWeight: 500,
                    cursor: "pointer",
                  }}
                >
                  {opt.label}
                </button>
              );
            })}
          </div>
        </div>
      )}
    </div>
  );
}

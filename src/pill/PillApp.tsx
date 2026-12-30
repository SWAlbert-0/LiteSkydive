import React, { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  Square,
  Play,
  AlertCircle,
  ArrowUp,
  GripVertical,
  ShieldAlert,
} from "lucide-react";
import type { OverlayDirective, RuntimeState } from "../types";
import { useWindowEscape } from "../useWindowEscape";

export default function PillApp() {
  const [runtime, setRuntime] = useState<RuntimeState | null>(null);
  const [stepDirective, setStepDirective] = useState<OverlayDirective | null>(null);
  useWindowEscape(runtime);
  const [input, setInput] = useState("");
  const [inputFocused, setInputFocused] = useState(false);
  const [errMsg, setErrMsg] = useState("");
  const inputRef = useRef<HTMLInputElement | null>(null);
  const prevTypingRef = useRef<{ taskId: number | null; paused: boolean }>({
    taskId: null,
    paused: false,
  });
  const suppressNextTypingEffect = useRef(false);

  useEffect(() => {
    invoke<RuntimeState>("get_runtime_state").then(setRuntime).catch(console.error);
    const u1 = listen<RuntimeState>("runtime-state", (e) => {
      setRuntime(e.payload);
      if (!e.payload.active) {
        setStepDirective(null);
      }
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
    const u4 = listen<OverlayDirective>("overlay-directive", (e) => {
      if (!e.payload.active) {
        setStepDirective(null);
      } else {
        setStepDirective(e.payload);
      }
    });
    return () => {
      u1.then((f) => f());
      u2.then((f) => f());
      u3.then((f) => f());
      u4.then((f) => f());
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

  const prompt = runtime?.pendingPrompt ?? null;
  const showStepBelowPill =
    !prompt &&
    Boolean(
      stepDirective &&
        stepDirective.active &&
        stepDirective.showSubtitles &&
        stepDirective.subtitle &&
        stepDirective.subtitlePosition !== "screen_bottom"
    );

  // Dynamically shrink/expand the native Pill window to fit visible content so transparent
  // space below the pill never blocks mouse clicks on underlying desktop apps.
  const targetPillHeight = prompt ? 196 : showStepBelowPill ? 94 : 58;
  useEffect(() => {
    invoke("set_pill_height", { height: targetPillHeight }).catch(() => {});
  }, [targetPillHeight]);

  if (!runtime) return null;

  const busy = runtime.active;
  const manual =
    runtime.pauseReason === "mouse" ||
    runtime.pauseReason === "manual" ||
    runtime.pauseReason === "content_filter";
  const paused = typingPaused || Boolean(runtime.pauseReason);
  const pauseText =
    runtime.pauseReason === "mouse"
      ? "已接管，静止自动继续或打字纠偏"
      : runtime.pauseReason === "privacy"
      ? "隐私保护已暂停画面共享"
      : runtime.pauseReason === "manual"
      ? runtime.statusMessage || "已暂停，点击继续或输入纠偏"
      : runtime.pauseReason === "confirmation"
      ? "等待下方确认操作…"
      : runtime.pauseReason === "budget"
      ? "预算上限已触发，请处理确认卡…"
      : "已暂停，回车纠偏 · Esc 取消";

  const isDefaultIdle = !runtime.statusMessage || runtime.statusMessage === "就绪";
  const placeholder = errMsg
    ? errMsg
    : runtime.privacyShield
    ? "一键隐私遮蔽已开启"
    : paused
    ? pauseText
    : busy
    ? runtime.plannerWaitMessage || "执行中 · 点此打字随时纠偏..."
    : !isDefaultIdle
    ? runtime.statusMessage
    : runtime.restrictedInput
    ? "输入任务，回车执行（权限受限）"
    : "输入桌面任务，回车执行...";

  const accent = stepDirective?.cursorColor || "#2563eb";
  const borderColor = runtime.privacyShield
    ? "rgba(225, 29, 72, 0.55)"
    : paused
    ? "rgba(245, 158, 11, 0.55)"
    : busy
    ? "rgba(37, 99, 235, 0.42)"
    : "rgba(255, 255, 255, 0.62)";

  return (
    <div
      style={{
        width: "100vw",
        height: "100vh",
        display: "flex",
        flexDirection: "column",
        alignItems: "center",
        justifyContent: "flex-start",
        margin: 0,
        padding: "6px 10px 10px",
        boxSizing: "border-box",
        overflow: "hidden",
        background: "transparent",
        fontFamily: '"PingFang SC", "Microsoft YaHei UI", "Segoe UI", system-ui, sans-serif',
        userSelect: "none",
      }}
    >
      <style>{`
        @keyframes pillDotPulse {
          0%, 100% { transform: scale(1); opacity: 0.95; }
          50% { transform: scale(0.76); opacity: 0.5; }
        }
      `}</style>

      {/* Compact Skydive-style Translucent Frosted-Glass Pill */}
      <form
        onSubmit={handleSubmit}
        style={{
          height: 42,
          width: "100%",
          boxSizing: "border-box",
          display: "flex",
          alignItems: "center",
          gap: 4,
          padding: "0 5px 0 4px",
          borderRadius: 21,
          background:
            "linear-gradient(180deg, rgba(255, 255, 255, 0.74) 0%, rgba(244, 247, 252, 0.62) 100%)",
          backdropFilter: "blur(22px) saturate(185%)",
          WebkitBackdropFilter: "blur(22px) saturate(185%)",
          border: `1px solid ${borderColor}`,
          boxShadow:
            "0 8px 24px rgba(15, 23, 42, 0.14), 0 1px 3px rgba(15, 23, 42, 0.08), inset 0 1px 0 rgba(255, 255, 255, 0.88)",
          color: "#0f172a",
          flexShrink: 0,
        }}
      >
        <div
          onMouseDown={handleStartDrag}
          style={{
            display: "flex",
            alignItems: "center",
            justifyContent: "center",
            gap: 4,
            paddingLeft: 4,
            paddingRight: 2,
            height: 36,
            cursor: "grab",
            color: "rgba(71, 85, 105, 0.68)",
            flexShrink: 0,
          }}
          title="按住拖动指令条（Alt+Space 隐藏/唤起）"
        >
          <GripVertical size={13} style={{ pointerEvents: "none" }} />
          <span
            style={{
              width: 6,
              height: 6,
              borderRadius: "50%",
              background: runtime.privacyShield
                ? "#e11d48"
                : paused
                ? "#f59e0b"
                : busy
                ? "#22c55e"
                : "rgba(100, 116, 139, 0.45)",
              animation: busy && !paused ? "pillDotPulse 1.6s ease-in-out infinite" : "none",
              pointerEvents: "none",
            }}
          />
        </div>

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
            height: 30,
            border: "none",
            background: "transparent",
            color: "#0f172a",
            fontSize: 12.5,
            fontWeight: 450,
            outline: "none",
            padding: "0 4px",
            userSelect: "text",
          }}
        />

        {manual && !input.trim() && (
          <button
            type="button"
            title="继续原任务并重新观察桌面"
            aria-label="继续原任务"
            onClick={() => invoke("resume_task", { taskId }).catch((e) => setErrMsg(String(e)))}
            style={{
              display: "grid",
              placeItems: "center",
              width: 28,
              height: 28,
              borderRadius: "50%",
              border: "1px solid rgba(245, 158, 11, 0.35)",
              background: "rgba(254, 243, 199, 0.88)",
              color: "#92400e",
              cursor: "pointer",
              flexShrink: 0,
            }}
          >
            <Play size={12} fill="currentColor" />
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
              width: 30,
              height: 30,
              borderRadius: "50%",
              border: "none",
              background: "rgba(225, 29, 72, 0.92)",
              color: "#fff",
              cursor: "pointer",
              flexShrink: 0,
              boxShadow: "0 2px 6px rgba(225, 29, 72, 0.28)",
            }}
            title="立即停止任务（或全局双击 Esc）"
          >
            <Square size={10} fill="#fff" />
          </button>
        )}

        {(!busy || input.trim().length > 0) && (
          <button
            type="submit"
            disabled={!input.trim()}
            style={{
              display: "grid",
              placeItems: "center",
              width: 30,
              height: 30,
              borderRadius: "50%",
              border: "none",
              background: input.trim()
                ? busy
                  ? "rgba(37, 99, 235, 0.92)"
                  : "rgba(15, 23, 42, 0.88)"
                : "rgba(148, 163, 184, 0.28)",
              color: input.trim() ? "#fff" : "rgba(100, 116, 139, 0.65)",
              cursor: input.trim() ? "pointer" : "not-allowed",
              flexShrink: 0,
            }}
            title={busy ? "中途纠偏并注入当前任务（回车）" : "发送执行（回车）"}
          >
            <ArrowUp size={15} strokeWidth={2.3} />
          </button>
        )}
      </form>

      {/* Step Subtitle Capsule right below the pill (configurable in Settings -> 悬浮层外观) */}
      {showStepBelowPill && stepDirective?.subtitle && (
        <div
          title={stepDirective.subtitle}
          style={{
            marginTop: 6,
            maxWidth: "96%",
            padding: "5px 12px",
            borderRadius: 999,
            background:
              "linear-gradient(180deg, rgba(255, 255, 255, 0.72) 0%, rgba(244, 247, 252, 0.6) 100%)",
            backdropFilter: "blur(18px) saturate(175%)",
            WebkitBackdropFilter: "blur(18px) saturate(175%)",
            border: "1px solid rgba(255, 255, 255, 0.65)",
            boxShadow:
              "0 4px 16px rgba(15, 23, 42, 0.11), inset 0 1px 0 rgba(255, 255, 255, 0.8)",
            color: "#1e293b",
            fontSize: 11.5,
            fontWeight: 500,
            display: "inline-flex",
            alignItems: "center",
            gap: 6,
            whiteSpace: "nowrap",
            overflow: "hidden",
            textOverflow: "ellipsis",
          }}
        >
          <span
            style={{
              width: 6,
              height: 6,
              borderRadius: "50%",
              background: accent,
              flexShrink: 0,
            }}
          />
          <span
            style={{
              overflow: "hidden",
              textOverflow: "ellipsis",
              whiteSpace: "nowrap",
            }}
          >
            {stepDirective.subtitle}
          </span>
        </div>
      )}

      {prompt && (
        <div
          style={{
            width: "100%",
            minHeight: 96,
            marginTop: 7,
            padding: "9px 13px",
            borderRadius: 14,
            background:
              "linear-gradient(180deg, rgba(255, 255, 255, 0.86) 0%, rgba(248, 250, 252, 0.78) 100%)",
            backdropFilter: "blur(22px) saturate(180%)",
            WebkitBackdropFilter: "blur(22px) saturate(180%)",
            border: `1px solid ${
              prompt.riskLevel === "high"
                ? "rgba(253, 164, 175, 0.9)"
                : "rgba(191, 219, 254, 0.9)"
            }`,
            boxShadow:
              "0 10px 28px rgba(15, 23, 42, 0.16), inset 0 1px 0 rgba(255, 255, 255, 0.88)",
            color: "#0f172a",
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
              fontSize: 12,
              fontWeight: 600,
              color: prompt.riskLevel === "high" ? "#be123c" : "#1d4ed8",
            }}
          >
            {prompt.kind === "privacy" ? <ShieldAlert size={13} /> : <AlertCircle size={13} />}
            <span>{prompt.title}</span>
          </div>
          <div
            style={{
              fontSize: 11.5,
              color: "#475569",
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
                    height: 25,
                    padding: "0 10px",
                    borderRadius: 7,
                    border:
                      isPrimary || isDanger ? "none" : "1px solid rgba(148, 163, 184, 0.35)",
                    background: isDanger
                      ? "#e11d48"
                      : isPrimary
                      ? "#0f172a"
                      : "rgba(255, 255, 255, 0.85)",
                    color: isPrimary || isDanger ? "#fff" : "#1e293b",
                    fontSize: 11.5,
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

import React, { useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { Check, Copy, Eye, GripHorizontal, Sparkles, X } from "lucide-react";
import type { AnswerCardPayload } from "../types";

/** Computes perceived luminance (0..1) of a #rrggbb hex color to pick a clean contrast shadow. */
function hexLuminance(hex: string): number {
  const clean = hex.replace("#", "").trim();
  if (clean.length !== 6) return 0.1;
  const r = parseInt(clean.slice(0, 2), 16) / 255;
  const g = parseInt(clean.slice(2, 4), 16) / 255;
  const b = parseInt(clean.slice(4, 6), 16) / 255;
  if ([r, g, b].some(Number.isNaN)) return 0.1;
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

/** Renders inline bold (**text**) and inline code (`code`) safely without dangerouslySetInnerHTML. */
function renderInline(text: string, isDarkSurface: boolean): React.ReactNode[] {
  const nodes: React.ReactNode[] = [];
  const regex = /(\*\*[^*]+\*\*|`[^`]+`)/g;
  let lastIdx = 0;
  let match: RegExpExecArray | null;
  let key = 0;

  while ((match = regex.exec(text)) !== null) {
    if (match.index > lastIdx) {
      nodes.push(text.slice(lastIdx, match.index));
    }
    const token = match[0];
    if (token.startsWith("**") && token.endsWith("**")) {
      nodes.push(
        <strong key={key++} style={{ fontWeight: 650 }}>
          {token.slice(2, -2)}
        </strong>
      );
    } else if (token.startsWith("`") && token.endsWith("`")) {
      nodes.push(
        <code
          key={key++}
          style={{
            fontFamily: '"Cascadia Code", "JetBrains Mono", Consolas, monospace',
            fontSize: "0.9em",
            padding: "1px 5px",
            borderRadius: 5,
            background: isDarkSurface
              ? "rgba(255, 255, 255, 0.12)"
              : "rgba(15, 23, 42, 0.07)",
          }}
        >
          {token.slice(1, -1)}
        </code>
      );
    }
    lastIdx = match.index + token.length;
  }
  if (lastIdx < text.length) {
    nodes.push(text.slice(lastIdx));
  }
  return nodes;
}

/** Lightweight, safe Markdown block renderer for crisp inquiry answers. */
function MarkdownAnswer({
  content,
  isDarkSurface,
}: {
  content: string;
  isDarkSurface: boolean;
}) {
  const blocks = useMemo(() => {
    const parts: Array<{ type: "code" | "text"; value: string }> = [];
    const fenceRe = /```[^\n]*\n?([\s\S]*?)```/g;
    let last = 0;
    let m: RegExpExecArray | null;
    while ((m = fenceRe.exec(content)) !== null) {
      if (m.index > last) {
        parts.push({ type: "text", value: content.slice(last, m.index) });
      }
      parts.push({ type: "code", value: m[1].replace(/\n$/, "") });
      last = m.index + m[0].length;
    }
    if (last < content.length) {
      parts.push({ type: "text", value: content.slice(last) });
    }
    return parts;
  }, [content]);

  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
      {blocks.map((block, bi) => {
        if (block.type === "code") {
          return (
            <pre
              key={bi}
              style={{
                margin: "2px 0",
                padding: "8px 10px",
                borderRadius: 8,
                overflowX: "auto",
                fontFamily: '"Cascadia Code", "JetBrains Mono", Consolas, monospace',
                fontSize: 12,
                lineHeight: 1.5,
                background: isDarkSurface
                  ? "rgba(15, 23, 42, 0.55)"
                  : "rgba(15, 23, 42, 0.06)",
                border: isDarkSurface
                  ? "1px solid rgba(255, 255, 255, 0.1)"
                  : "1px solid rgba(15, 23, 42, 0.08)",
              }}
            >
              <code>{block.value}</code>
            </pre>
          );
        }

        const lines = block.value.split(/\r?\n/);
        return (
          <React.Fragment key={bi}>
            {lines.map((rawLine, li) => {
              const trimmed = rawLine.trim();
              if (!trimmed) {
                return <div key={li} style={{ height: 4 }} />;
              }
              const heading = trimmed.match(/^#{1,3}\s+(.*)$/);
              if (heading) {
                return (
                  <div
                    key={li}
                    style={{
                      fontSize: 14,
                      fontWeight: 650,
                      marginTop: li === 0 ? 0 : 4,
                      lineHeight: 1.45,
                    }}
                  >
                    {renderInline(heading[1], isDarkSurface)}
                  </div>
                );
              }
              const bullet = trimmed.match(/^([-*•]|\d+\.)\s+(.*)$/);
              if (bullet) {
                return (
                  <div
                    key={li}
                    style={{
                      display: "flex",
                      alignItems: "flex-start",
                      gap: 6,
                      paddingLeft: 2,
                      lineHeight: 1.6,
                    }}
                  >
                    <span style={{ opacity: 0.72, flexShrink: 0 }}>
                      {bullet[1].endsWith(".") ? bullet[1] : "•"}
                    </span>
                    <span style={{ flex: 1 }}>
                      {renderInline(bullet[2], isDarkSurface)}
                    </span>
                  </div>
                );
              }
              return (
                <div key={li} style={{ lineHeight: 1.62, wordBreak: "break-word" }}>
                  {renderInline(rawLine, isDarkSurface)}
                </div>
              );
            })}
          </React.Fragment>
        );
      })}
    </div>
  );
}

// Keep resize hit-zones strictly within the outer 5px transparent gutter so they NEVER
// overlap the inner card header buttons (especially the top-right close button).
const RESIZE_EDGES: Array<{
  dir: string;
  cursor: string;
  style: React.CSSProperties;
}> = [
  { dir: "n", cursor: "ns-resize", style: { top: 0, left: 8, right: 8, height: 5 } },
  { dir: "s", cursor: "ns-resize", style: { bottom: 0, left: 8, right: 8, height: 5 } },
  { dir: "w", cursor: "ew-resize", style: { left: 0, top: 8, bottom: 8, width: 5 } },
  { dir: "e", cursor: "ew-resize", style: { right: 0, top: 8, bottom: 8, width: 5 } },
  { dir: "nw", cursor: "nwse-resize", style: { top: 0, left: 0, width: 8, height: 8 } },
  { dir: "ne", cursor: "nesw-resize", style: { top: 0, right: 0, width: 8, height: 8 } },
  { dir: "sw", cursor: "nesw-resize", style: { bottom: 0, left: 0, width: 8, height: 8 } },
  { dir: "se", cursor: "nwse-resize", style: { bottom: 0, right: 0, width: 10, height: 10 } },
];

export default function AnswerApp() {
  const [card, setCard] = useState<AnswerCardPayload>({
    visible: false,
    title: "",
    content: "",
    fontColor: "#0f172a",
    bgMode: "glass",
    updatedAt: 0,
  });
  const [dark, setDark] = useState<boolean>(
    () => localStorage.getItem("sd-theme") === "dark"
  );
  const [hovered, setHovered] = useState(false);
  const [copied, setCopied] = useState(false);

  useEffect(() => {
    invoke<AnswerCardPayload>("get_answer_card")
      .then(setCard)
      .catch(console.error);

    const u1 = listen<AnswerCardPayload>("answer-card", (e) => {
      setCard(e.payload);
      setCopied(false);
    });
    const u2 = listen<string>("theme-changed", (e) => {
      setDark(e.payload === "dark");
    });
    const onStorage = (e: StorageEvent) => {
      if (e.key === "sd-theme") {
        setDark(e.newValue === "dark");
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        invoke("hide_answer_card").catch(() => {
          getCurrentWindow().hide().catch(() => {});
        });
      }
    };
    window.addEventListener("storage", onStorage);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      u1.then((f) => f());
      u2.then((f) => f());
      window.removeEventListener("storage", onStorage);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, []);

  const isTransparent = card.bgMode === "transparent";
  const fontColor = card.fontColor || "#0f172a";
  const lum = hexLuminance(fontColor);
  const isLightText = lum > 0.55;

  // Adaptive legibility shadow for ultra-minimal floating-text mode (and dark-text-on-dark-glass safeguard)
  const textShadow = isTransparent
    ? isLightText
      ? "0 1px 4px rgba(0, 0, 0, 0.72), 0 0 12px rgba(0, 0, 0, 0.42)"
      : "0 1px 3px rgba(255, 255, 255, 0.92), 0 0 10px rgba(255, 255, 255, 0.72)"
    : dark && !isLightText
    ? "0 0 8px rgba(255, 255, 255, 0.52)"
    : "none";

  function handleClose(e?: React.MouseEvent) {
    if (e) {
      e.preventDefault();
      e.stopPropagation();
    }
    setCard((prev) => ({ ...prev, visible: false }));
    invoke("hide_answer_card").catch(() => {
      getCurrentWindow().hide().catch(() => {});
    });
  }

  function handleDrag(e: React.MouseEvent) {
    if (e.button !== 0) return;
    if ((e.target as HTMLElement | null)?.closest("button")) return;
    invoke("start_answer_drag").catch(console.error);
  }

  function handleResize(dir: string) {
    return (e: React.MouseEvent) => {
      if (e.button !== 0) return;
      e.preventDefault();
      e.stopPropagation();
      invoke("start_answer_resize", { direction: dir }).catch(console.error);
    };
  }

  function toggleBgMode(e: React.MouseEvent) {
    e.stopPropagation();
    const next = isTransparent ? "glass" : "transparent";
    invoke<AnswerCardPayload>("set_answer_bg_mode", { mode: next })
      .then(setCard)
      .catch(console.error);
  }

  async function handleCopy(e: React.MouseEvent) {
    e.stopPropagation();
    if (!card.content) return;
    try {
      await navigator.clipboard.writeText(card.content);
      setCopied(true);
      setTimeout(() => setCopied(false), 1600);
    } catch {
      // Fallback ignored silently
    }
  }

  if (!card.visible) {
    return null;
  }

  const glassStyle: React.CSSProperties = dark
    ? {
        background:
          "linear-gradient(180deg, rgba(24, 30, 42, 0.80) 0%, rgba(17, 24, 39, 0.74) 100%)",
        backdropFilter: "blur(24px) saturate(175%)",
        WebkitBackdropFilter: "blur(24px) saturate(175%)",
        border: "1px solid rgba(255, 255, 255, 0.14)",
        boxShadow:
          "0 12px 34px rgba(0, 0, 0, 0.36), inset 0 1px 0 rgba(255, 255, 255, 0.12)",
      }
    : {
        background:
          "linear-gradient(180deg, rgba(255, 255, 255, 0.82) 0%, rgba(244, 247, 252, 0.72) 100%)",
        backdropFilter: "blur(24px) saturate(185%)",
        WebkitBackdropFilter: "blur(24px) saturate(185%)",
        border: "1px solid rgba(255, 255, 255, 0.72)",
        boxShadow:
          "0 12px 32px rgba(15, 23, 42, 0.15), 0 2px 6px rgba(15, 23, 42, 0.06), inset 0 1px 0 rgba(255, 255, 255, 0.9)",
      };

  const transparentStyle: React.CSSProperties = {
    background: hovered ? "rgba(148, 163, 184, 0.08)" : "rgba(255, 255, 255, 0.01)",
    border: hovered
      ? "1px dashed rgba(148, 163, 184, 0.38)"
      : "1px solid transparent",
    boxShadow: "none",
    transition: "background 140ms ease, border-color 140ms ease",
  };

  const ctrlBg =
    dark || (isTransparent && isLightText)
      ? "rgba(15, 23, 42, 0.62)"
      : "rgba(255, 255, 255, 0.78)";
  const ctrlFg =
    dark || (isTransparent && isLightText) ? "#f1f5f9" : "#334155";
  const ctrlBorder =
    dark || (isTransparent && isLightText)
      ? "rgba(255, 255, 255, 0.16)"
      : "rgba(148, 163, 184, 0.32)";

  const iconBtnStyle: React.CSSProperties = {
    display: "grid",
    placeItems: "center",
    width: 24,
    height: 24,
    borderRadius: 7,
    border: `1px solid ${ctrlBorder}`,
    background: ctrlBg,
    color: ctrlFg,
    cursor: "pointer",
    padding: 0,
    backdropFilter: "blur(10px)",
    WebkitBackdropFilter: "blur(10px)",
  };

  return (
    <div
      onMouseEnter={() => setHovered(true)}
      onMouseLeave={() => setHovered(false)}
      style={{
        position: "relative",
        width: "100vw",
        height: "100vh",
        padding: 6,
        boxSizing: "border-box",
        background: "transparent",
        fontFamily:
          '"PingFang SC", "Microsoft YaHei UI", "Segoe UI", system-ui, sans-serif',
        overflow: "hidden",
      }}
    >
      <style>{`
        .sd-ans-scroll::-webkit-scrollbar { width: 5px; height: 5px; }
        .sd-ans-scroll::-webkit-scrollbar-track { background: transparent; }
        .sd-ans-scroll::-webkit-scrollbar-thumb {
          background: rgba(148, 163, 184, 0.36);
          border-radius: 999px;
        }
        .sd-ans-scroll::-webkit-scrollbar-thumb:hover {
          background: rgba(148, 163, 184, 0.6);
        }
      `}</style>

      {/* Main Answer Container */}
      <div
        style={{
          position: "relative",
          width: "100%",
          height: "100%",
          borderRadius: 16,
          boxSizing: "border-box",
          display: "flex",
          flexDirection: "column",
          overflow: "hidden",
          ...(isTransparent ? transparentStyle : glassStyle),
        }}
      >
        {/* Ultra-minimal hover header: drag area + glass/transparent toggle + copy + close */}
        <div
          onMouseDown={handleDrag}
          style={{
            height: 30,
            padding: "4px 8px 0 10px",
            display: "flex",
            alignItems: "center",
            justifyContent: "space-between",
            cursor: "grab",
            flexShrink: 0,
            userSelect: "none",
            opacity: hovered ? 1 : isTransparent ? 0 : 0.45,
            transition: "opacity 150ms ease",
          }}
        >
          <div
            style={{
              display: "flex",
              alignItems: "center",
              gap: 5,
              color: ctrlFg,
              opacity: 0.72,
              fontSize: 11,
              minWidth: 0,
              overflow: "hidden",
              pointerEvents: "none",
            }}
          >
            <GripHorizontal size={13} />
          </div>

          <div
            onMouseDown={(e) => e.stopPropagation()}
            style={{
              position: "relative",
              zIndex: 30,
              display: "flex",
              alignItems: "center",
              gap: 4,
              flexShrink: 0,
            }}
          >
            <button
              type="button"
              onMouseDown={(e) => e.stopPropagation()}
              onClick={toggleBgMode}
              title={
                isTransparent
                  ? "切换为磨砂玻璃背景"
                  : "切换为极简高透明悬浮字"
              }
              aria-label="切换背景模式"
              style={iconBtnStyle}
            >
              {isTransparent ? <Sparkles size={12} /> : <Eye size={12} />}
            </button>

            <button
              type="button"
              onMouseDown={(e) => e.stopPropagation()}
              onClick={handleCopy}
              title={copied ? "已复制回答" : "复制回答"}
              aria-label="复制回答"
              style={iconBtnStyle}
            >
              {copied ? <Check size={12} /> : <Copy size={12} />}
            </button>

            <button
              type="button"
              onMouseDown={(e) => e.stopPropagation()}
              onClick={handleClose}
              title="关闭回答框 (Esc)"
              aria-label="关闭回答框"
              style={iconBtnStyle}
            >
              <X size={13} />
            </button>
          </div>
        </div>

        {/* Clean Answer Body (no color picker or extra UI clutter) */}
        <div
          className="sd-ans-scroll"
          style={{
            flex: 1,
            minHeight: 0,
            overflowY: "auto",
            padding: "4px 16px 14px",
            color: fontColor,
            fontSize: 13.5,
            fontWeight: isTransparent ? 520 : 460,
            textShadow,
            transition: "color 180ms ease, text-shadow 180ms ease",
            userSelect: "text",
          }}
        >
          {card.content ? (
            <MarkdownAnswer
              content={card.content}
              isDarkSurface={dark && !isTransparent}
            />
          ) : (
            <div style={{ opacity: 0.55, fontSize: 12.5 }}>暂无回答内容</div>
          )}
        </div>

        {/* Subtle bottom-right resize indicator (visible only on hover) */}
        <div
          onMouseDown={handleResize("se")}
          title="拖动调整回答框大小"
          style={{
            position: "absolute",
            right: 4,
            bottom: 4,
            width: 14,
            height: 14,
            cursor: "nwse-resize",
            opacity: hovered ? 0.55 : 0,
            transition: "opacity 140ms ease",
            display: "grid",
            placeItems: "center",
          }}
        >
          <svg width="10" height="10" viewBox="0 0 10 10" fill="none">
            <path
              d="M9 3L3 9M9 6.5L6.5 9"
              stroke={ctrlFg}
              strokeWidth="1.3"
              strokeLinecap="round"
            />
          </svg>
        </div>
      </div>

      {/* 8 invisible edge & corner hit-zones strictly in the outer 5px gutter */}
      {RESIZE_EDGES.map((edge) => (
        <div
          key={edge.dir}
          onMouseDown={handleResize(edge.dir)}
          style={{
            position: "absolute",
            cursor: edge.cursor,
            zIndex: 20,
            ...edge.style,
          }}
        />
      ))}
    </div>
  );
}

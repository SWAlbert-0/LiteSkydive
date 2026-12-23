import React, { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import type { OverlayDirective } from "../types";

export default function OverlayApp() {
  const [directive, setDirective] = useState<OverlayDirective>({
    active: false,
    mode: "agent",
    cursorX: null,
    cursorY: null,
    clickRipple: false,
    highlightBox: null,
    subtitle: null,
    cursorColor: "#3b82f6",
    showEdgeGlow: true,
    showSubtitles: true,
    opacity: 0.92,
  });

  useEffect(() => {
    const unlisten = listen<OverlayDirective>("overlay-directive", (e) => {
      setDirective(e.payload);
    });
    return () => {
      unlisten.then((f) => f());
    };
  }, []);

  if (!directive.active) return null;

  const accent = directive.cursorColor || "#3b82f6";
  const dpr = window.devicePixelRatio || 1;
  // Convert physical coordinates from Rust Win32 APIs into CSS logical pixels
  const cx = directive.cursorX !== null ? directive.cursorX / dpr : null;
  const cy = directive.cursorY !== null ? directive.cursorY / dpr : null;
  const hb = directive.highlightBox
    ? {
        x: directive.highlightBox.x / dpr,
        y: directive.highlightBox.y / dpr,
        width: directive.highlightBox.width / dpr,
        height: directive.highlightBox.height / dpr,
        label: directive.highlightBox.label,
      }
    : null;

  return (
    <div
      style={{
        position: "fixed",
        inset: 0,
        pointerEvents: "none",
        userSelect: "none",
        opacity: directive.opacity,
        fontFamily: '"PingFang SC", "Microsoft YaHei", system-ui, sans-serif',
      }}
    >
      <style>{`
        @keyframes skydiveRipple {
          0% { transform: translate(-50%, -50%) scale(0.35); opacity: 0.95; }
          100% { transform: translate(-50%, -50%) scale(2.4); opacity: 0; }
        }
        @keyframes skydivePulse {
          0%, 100% { box-shadow: inset 0 0 0 3px ${accent}bb, inset 0 0 28px ${accent}55; }
          50% { box-shadow: inset 0 0 0 3px ${accent}55, inset 0 0 12px ${accent}22; }
        }
        @keyframes boxBreath {
          0%, 100% { box-shadow: 0 0 0 2px ${accent}, 0 0 18px ${accent}88; }
          50% { box-shadow: 0 0 0 3px ${accent}, 0 0 30px ${accent}cc; }
        }
      `}</style>

      {/* Screen Edge Breathing Glow */}
      {directive.showEdgeGlow && (
        <div
          style={{
            position: "fixed",
            inset: 0,
            animation: "skydivePulse 2.4s ease-in-out infinite",
            borderRadius: 4,
          }}
        />
      )}

      {/* Highlight Target Box (Guide Mode / Pre-Click Visual) */}
      {hb && (
        <div
          style={{
            position: "fixed",
            left: hb.x,
            top: hb.y,
            width: hb.width,
            height: hb.height,
            borderRadius: 10,
            background: `${accent}1c`,
            animation: "boxBreath 1.5s ease-in-out infinite",
            transition: "all 0.22s cubic-bezier(0.22, 1, 0.36, 1)",
          }}
        >
          {hb.label && (
            <div
              style={{
                position: "absolute",
                top: -30,
                left: 0,
                padding: "3px 10px",
                borderRadius: 999,
                background: accent,
                color: "#fff",
                fontSize: 12,
                fontWeight: 700,
                whiteSpace: "nowrap",
                boxShadow: "0 4px 12px rgba(0,0,0,0.35)",
              }}
            >
              {hb.label}
            </div>
          )}
        </div>
      )}

      {/* Custom AI Visual Cursor */}
      {cx !== null && cy !== null && (
        <div
          style={{
            position: "fixed",
            left: cx,
            top: cy,
            transition: "left 0.24s cubic-bezier(0.22, 1, 0.36, 1), top 0.24s cubic-bezier(0.22, 1, 0.36, 1)",
            zIndex: 10,
          }}
        >
          {directive.clickRipple && (
            <div
              key={`${cx}-${cy}-ripple`}
              style={{
                position: "absolute",
                left: 2,
                top: 2,
                width: 34,
                height: 34,
                borderRadius: "50%",
                border: `3px solid ${accent}`,
                background: `${accent}33`,
                animation: "skydiveRipple 0.75s ease-out forwards",
              }}
            />
          )}

          <svg
            width="28"
            height="28"
            viewBox="0 0 28 28"
            style={{ filter: "drop-shadow(0 3px 8px rgba(0,0,0,0.45))" }}
          >
            <path
              d="M3 2 L23 12 L14.5 14.8 L11.5 23.5 Z"
              fill={accent}
              stroke="#ffffff"
              strokeWidth="2"
              strokeLinejoin="round"
            />
          </svg>

          <div
            style={{
              position: "absolute",
              left: 20,
              top: 18,
              padding: "2px 8px",
              borderRadius: 999,
              background: accent,
              color: "#fff",
              fontSize: 11,
              fontWeight: 700,
              whiteSpace: "nowrap",
              boxShadow: "0 2px 10px rgba(0,0,0,0.35)",
            }}
          >
            LiteSkydive
          </div>
        </div>
      )}

      {/* Bottom Live Subtitle Capsule (above Windows taskbar, minimalist light style) */}
      {directive.showSubtitles && directive.subtitle && (
        <div
          style={{
            position: "fixed",
            bottom: 68,
            left: "50%",
            transform: "translateX(-50%)",
            padding: "8px 16px",
            borderRadius: 999,
            background: "rgba(255, 255, 255, 0.94)",
            border: "1px solid rgba(0, 0, 0, 0.12)",
            color: "#111113",
            fontSize: 13,
            fontWeight: 500,
            boxShadow: "0 8px 24px rgba(0, 0, 0, 0.14)",
            display: "flex",
            alignItems: "center",
            gap: 8,
            maxWidth: "70vw",
            whiteSpace: "nowrap",
            overflow: "hidden",
            textOverflow: "ellipsis",
          }}
        >
          <span
            style={{
              width: 7,
              height: 7,
              borderRadius: "50%",
              background: accent,
              flexShrink: 0,
            }}
          />
          <span>{directive.subtitle}</span>
        </div>
      )}
    </div>
  );
}

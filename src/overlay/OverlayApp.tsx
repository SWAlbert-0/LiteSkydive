import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import type { CursorTrail, OverlayDirective } from "../types";

function minimumJerk(u: number): number {
  const c = Math.max(0, Math.min(1, u));
  return c * c * c * (10 + c * (-15 + 6 * c));
}

function evalBezier(trail: CursorTrail, dpr: number, u: number): { x: number; y: number } {
  const t = minimumJerk(u);
  const mt = 1 - t;
  const x = (mt * mt * trail.fromX + 2 * mt * t * trail.ctrlX + t * t * trail.toX) / dpr;
  const y = (mt * mt * trail.fromY + 2 * mt * t * trail.ctrlY + t * t * trail.toY) / dpr;
  return { x, y };
}

interface ActiveTrailRender {
  points: { x: number; y: number }[];
  head: { x: number; y: number };
  origin: { x: number; y: number };
  trailOpacity: number;
  ripple: boolean;
  id: number;
}

export default function OverlayApp() {
  const [directive, setDirective] = useState<OverlayDirective>({
    active: false,
    mode: "agent",
    cursorX: null,
    cursorY: null,
    cursorTrail: null,
    clickRipple: false,
    highlightBox: null,
    subtitle: null,
    cursorColor: "#3b82f6",
    showEdgeGlow: true,
    showSubtitles: true,
    opacity: 0.92,
  });
  const [trailRender, setTrailRender] = useState<ActiveTrailRender | null>(null);
  useEffect(() => {
    let frame: number | undefined;
    let active = false;
    let disposed = false;

    function clear() {
      if (frame !== undefined) cancelAnimationFrame(frame);
      frame = undefined;
      setTrailRender(null);
    }

    function play(trail: CursorTrail, ripple: boolean) {
      if (disposed || !active) return;
      clear();
      const dpr = window.devicePixelRatio || 1;
      const started = performance.now();
      const moveMs = trail.durationMs > 0 ? Math.max(80, trail.durationMs) : 0;
      const origin = { x: trail.fromX / dpr, y: trail.fromY / dpr };
      const tick = (now: number) => {
        const elapsed = Math.max(0, now - started);
        const fade = Math.max(0, elapsed - moveMs) / 420;
        if (fade >= 1) {
          clear();
          return;
        }
        const u = moveMs ? Math.min(1, elapsed / moveMs) : 1;
        const start = Math.max(0, u - 0.68 * (1 - fade));
        const points = moveMs
          ? Array.from({ length: 23 }, (_, i) => evalBezier(trail, dpr, start + (u - start) * i / 22))
          : [];
        setTrailRender({
          points, origin, head: evalBezier(trail, dpr, u),
          trailOpacity: 1 - fade * fade, ripple: ripple && u === 1, id: trail.id,
        });
        frame = requestAnimationFrame(tick);
      };
      frame = requestAnimationFrame(tick);
    }

    // Status updates and observation frames must not freeze a partially faded trail.
    const directives = listen<OverlayDirective>("overlay-directive", ({ payload }) => {
      if (disposed) return;
      active = payload.active;
      setDirective(payload);
      if (!active) clear();
      else if (payload.mode === "guide" && payload.cursorTrail) {
        play(payload.cursorTrail, payload.clickRipple);
      }
    });
    const completed = listen<[CursorTrail, boolean]>("overlay-pointer-completed", ({ payload }) => {
      play(...payload);
    });
    return () => {
      disposed = true;
      if (frame !== undefined) cancelAnimationFrame(frame);
      for (const listener of [directives, completed]) void listener.then((stop) => stop());
    };
  }, []);

  if (!directive.active) return null;

  const accent = directive.cursorColor || "#3b82f6";
  const dpr = window.devicePixelRatio || 1;
  const guideCursor =
    directive.mode === "guide" && directive.cursorX !== null && directive.cursorY !== null
      ? { x: directive.cursorX / dpr, y: directive.cursorY / dpr }
      : null;
  const cursorPos = trailRender?.head ?? guideCursor;
  const hb = directive.highlightBox
    ? {
        x: directive.highlightBox.x / dpr,
        y: directive.highlightBox.y / dpr,
        width: directive.highlightBox.width / dpr,
        height: directive.highlightBox.height / dpr,
        label: directive.highlightBox.label,
      }
    : null;

  const trailPathD =
    trailRender && trailRender.points.length >= 2
      ? trailRender.points
          .map((p, idx) => `${idx === 0 ? "M" : "L"} ${p.x.toFixed(1)} ${p.y.toFixed(1)}`)
          .join(" ")
      : null;
  const trailStartPt = trailRender?.points[0];
  const trailEndPt = trailRender?.points[trailRender.points.length - 1];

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

      {/* Skydive-Style Real-Time Glowing Cursor Trajectory */}
      {trailPathD && trailStartPt && trailEndPt && trailRender && (
        <svg
          style={{
            position: "fixed",
            inset: 0,
            width: "100vw",
            height: "100vh",
            overflow: "visible",
            zIndex: 9,
          }}
        >
          <defs>
            <linearGradient
              id="skydiveTrailGrad"
              gradientUnits="userSpaceOnUse"
              x1={trailStartPt.x}
              y1={trailStartPt.y}
              x2={trailEndPt.x}
              y2={trailEndPt.y}
            >
              <stop offset="0%" stopColor={accent} stopOpacity="0" />
              <stop offset="55%" stopColor={accent} stopOpacity={0.48 * trailRender.trailOpacity} />
              <stop offset="100%" stopColor={accent} stopOpacity={0.95 * trailRender.trailOpacity} />
            </linearGradient>
          </defs>
          {/* Origin subtle anchor dot */}
          <circle
            cx={trailRender.origin.x}
            cy={trailRender.origin.y}
            r="3.5"
            fill={accent}
            opacity={0.38 * trailRender.trailOpacity}
          />
          {/* Soft outer luminous aura */}
          <path
            d={trailPathD}
            fill="none"
            stroke="url(#skydiveTrailGrad)"
            strokeWidth="10"
            strokeLinecap="round"
            strokeLinejoin="round"
            opacity={0.28 * trailRender.trailOpacity}
          />
          {/* Crisp core comet ribbon */}
          <path
            d={trailPathD}
            fill="none"
            stroke="url(#skydiveTrailGrad)"
            strokeWidth="3.2"
            strokeLinecap="round"
            strokeLinejoin="round"
          />
        </svg>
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
            transition: "all 0.18s cubic-bezier(0.22, 1, 0.36, 1)",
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
      {cursorPos && (
        <div
          style={{
            position: "fixed",
            left: cursorPos.x,
            top: cursorPos.y,
            opacity: trailRender?.trailOpacity ?? 1,
            zIndex: 10,
          }}
        >
          {(trailRender?.ripple ?? (guideCursor && directive.clickRipple)) && (
            <div
              key={trailRender?.id ?? "guide-ripple"}
              style={{
                position: "absolute",
                left: 2,
                top: 2,
                width: 34,
                height: 34,
                borderRadius: "50%",
                border: `3px solid ${accent}`,
                background: `${accent}33`,
                animation: "skydiveRipple 0.72s ease-out forwards",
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

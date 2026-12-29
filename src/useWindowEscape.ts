import { useEffect } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { RuntimeState } from "./types";

// WebView-local fallback when the desktop hook cannot observe keyboard events.
// Native and local delivery can race; Rust rejects a late pair from an old generation.
export function useWindowEscape(runtime: RuntimeState | null) {
  const generation =
    runtime && (runtime.active || runtime.pendingPrompt)
      ? runtime.stopGeneration
      : null;

  useEffect(() => {
    if (generation == null) return;
    let first: number | null = null;
    const reset = () => {
      first = null;
    };
    function onKey(event: KeyboardEvent) {
      if (event.key !== "Escape" || event.repeat || event.isComposing || !event.isTrusted) {
        return;
      }
      const now = performance.now();
      if (first !== null && now - first <= 420) {
        reset();
        void invoke("window_escape_stop", { generation }).catch(console.error);
      } else {
        first = now;
      }
    }
    window.addEventListener("keydown", onKey, true);
    window.addEventListener("blur", reset);
    return () => {
      window.removeEventListener("keydown", onKey, true);
      window.removeEventListener("blur", reset);
    };
  }, [generation]);
}

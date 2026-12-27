import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import ts from "typescript";

// Exercise the real overlay with a deterministic animation clock, without a desktop window.
function mount() {
  const source = readFileSync(new URL("../src/overlay/OverlayApp.tsx", import.meta.url), "utf8");
  const { outputText } = ts.transpileModule(source, { compilerOptions: {
    jsx: ts.JsxEmit.ReactJSX, module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022,
  } });
  const states = [], listeners = new Map(), frames = new Map();
  let index = 0, now = 0, counter = 0, cleanup;
  const element = (type, props) => ({type, props});
  const modules = {
    react: {
      useState(initial) {
        const i = index++;
        if (i >= states.length) states.push(initial);
        return [states[i], value => { states[i] = value; }];
      },
      useEffect(effect) { cleanup ??= effect(); },
    },
    "react/jsx-runtime": { jsx: element, jsxs: element },
    "@tauri-apps/api/event": {
      async listen(name, callback) {
        listeners.set(name, callback);
        return () => listeners.delete(name);
      },
    },
  };
  const exports = {};
  runInNewContext(outputText, {
    exports, require: name => modules[name], window: {devicePixelRatio: 2},
    performance: {now: () => now},
    requestAnimationFrame(fn) { frames.set(++counter, fn); return counter; },
    cancelAnimationFrame(id) { frames.delete(id); },
  });
  function render() { index = 0; return JSON.stringify(exports.default()); }
  render();
  return {
    status(payload = {}) {
      listeners.get("overlay-directive")({payload: {active: true, mode: "agent", cursorX: null, cursorY: null, ...payload}});
    },
    complete(id, durationMs = 120) {
      listeners.get("overlay-pointer-completed")({payload: [
        {id, fromX: 100, fromY: 120, ctrlX: 160, ctrlY: 240, toX: 400, toY: 300, durationMs}, true,
      ]});
    },
    tick(ms) {
      now += ms;
      const current = Array.from(frames.values());
      frames.clear();
      current.forEach(fn => fn(now));
    },
    render, cleanup, frames,
  };
}

test("a completed action fades through status updates, without a pinned cursor", () => {
  const view = mount();
  view.status({cursorX: 400, cursorY: 300});
  assert.doesNotMatch(view.render(), /LiteSkydive|skydiveTrailGrad/);
  view.complete(1);
  view.tick(60);
  assert.match(view.render(), /skydiveTrailGrad/);
  view.status({subtitle: "observing"});
  view.tick(60);
  assert.match(view.render(), /"left":200,"top":150/);
  view.tick(421);
  assert.doesNotMatch(view.render(), /LiteSkydive|skydiveTrailGrad/);
  assert.equal(view.frames.size, 0);
  view.cleanup();
});

test("stationary clicks, replacement, stop and guide mode", () => {
  const view = mount();
  view.status();
  view.complete(1);
  view.tick(20);
  view.complete(2, 0);
  view.tick(10);
  assert.match(view.render(), /LiteSkydive/);
  assert.doesNotMatch(view.render(), /skydiveTrailGrad/);
  view.tick(420);
  assert.doesNotMatch(view.render(), /LiteSkydive/);
  view.complete(3);
  view.tick(30);
  view.status({active:false});
  assert.equal(view.frames.size, 0);
  view.status();
  assert.doesNotMatch(view.render(), /LiteSkydive/);
  view.status({mode:"guide", cursorX:400, cursorY:300});
  assert.match(view.render(), /LiteSkydive/);
  view.cleanup();
});

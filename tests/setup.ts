// tests/setup.ts
// (jsdom suites need no storage shim: probed under vitest's jsdom environment on
// Node 26, globalThis.localStorage/sessionStorage are ALREADY jsdom's
// window-backed Storage objects — vitest's populateGlobal defines them
// (accessor descriptors delegating to window) — and both work. The old
// `if (!g[key])` re-exposure loop here never fired for either key: in
// jsdom suites both are truthy jsdom Storage objects before setup runs,
// and in node suites `g.jsdom` does not exist at all. Node's own
// sessionStorage global is unflagged only on Node 25+; on the supported
// Node 22 it exists only behind --experimental-webstorage, which the test
// command does not set — so no suite may rely on a standalone Node
// sessionStorage global (the old sessionStorage arm was dead for this
// reason on Node 22, and merely redundant under jsdom).
// tests/setup.test.tsx pins the actual globals so a future
// vitest/Node change that breaks this fails loudly instead of silently
// stranding suites on undefined storage.)
//
// Round-40 #44: guarded sessionStorage stub for NODE-env suites only.
// Verified current behavior first: this file runs in EVERY suite —
// jsdom suites get vitest-populated window-backed storages (window
// present at setup time; pinned by tests/setup.test.tsx, untouched
// here), while node-env suites (mockTauri/photoLinks/propertyInspector/
// updates/wallpaperStage/webWallpaperPlayback + the node pin suite)
// have NO window: on the supported Node 22 `sessionStorage` is absent
// (undefined), on Node 25+ a native in-memory Storage exists instead.
// No src code reads sessionStorage, so the stub changes no production
// path — it only guarantees the global is a functional Storage-shaped
// object in node suites (`'sessionStorage' in globalThis` is checked
// WITHOUT invoking any getter, so Node 26's warning-emitting
// localStorage accessor is never touched here). localStorage is
// deliberately NOT stubbed: src guards it (`typeof localStorage !==
// 'undefined'`), and inventing one in node suites could flip guarded
// module-load paths that today correctly take the no-storage branch.
// tests/setupNode.test.ts (node env, no pragma) pins the per-env
// typeof behavior so a future Node/vitest change fails loudly.
const g = globalThis as unknown as Record<string, unknown>;
if (typeof (g as { window?: unknown }).window === 'undefined' && !('sessionStorage' in g)) {
  const data = new Map<string, string>();
  const sessionStorageStub = {
    getItem: (key: string) => (data.has(key) ? (data.get(key) as string) : null),
    setItem: (key: string, value: string) => { data.set(String(key), String(value)); },
    removeItem: (key: string) => { data.delete(key); },
    clear: () => { data.clear(); },
    key: (index: number) => ([...data.keys()][index] ?? null),
    get length() { return data.size; },
  };
  Object.defineProperty(g, 'sessionStorage', {
    configurable: true,
    enumerable: true,
    writable: true,
    value: sessionStorageStub,
  });
}

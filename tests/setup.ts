// tests/setup.ts
// (No storage shim needed: probed under vitest's jsdom environment on
// Node 26, globalThis.localStorage/sessionStorage are ALREADY jsdom's
// window-backed Storage objects — vitest's populateGlobal defines them
// (accessor descriptors delegating to window) — and both work. The old
// `if (!g[key])` re-exposure loop here never fired for either key: in
// jsdom suites both are truthy jsdom Storage objects before setup runs,
// and in node suites `g.jsdom` does not exist at all. Node's own
// experimental sessionStorage global also works standalone (unlike its
// localStorage getter), so the sessionStorage arm was doubly dead.
// tests/setup.test.tsx pins the actual globals so a future
// vitest/Node change that breaks this fails loudly instead of silently
// stranding suites on undefined storage.)

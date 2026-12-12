// tests/setup.ts
// (No storage shim needed: probed under vitest's jsdom environment on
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

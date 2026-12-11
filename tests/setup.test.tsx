// @vitest-environment jsdom
// tests/setup.test.tsx — pins the actual vitest jsdom globals for storage
// (see tests/setup.ts: the old re-exposure shim was dead code because
// vitest already populates both from the jsdom window).
import { afterEach, describe, expect, it } from 'vitest';

afterEach(() => {
  localStorage.clear();
  sessionStorage.clear();
});

describe('vitest jsdom storage globals', () => {
  it('global localStorage IS the jsdom window localStorage and works', () => {
    expect(globalThis.localStorage).toBe(window.localStorage);
    localStorage.setItem('probe-key', 'probe-value');
    expect(window.localStorage.getItem('probe-key')).toBe('probe-value');
    expect(localStorage.getItem('probe-key')).toBe('probe-value');
  });

  it('global sessionStorage IS the jsdom window sessionStorage and works', () => {
    expect(globalThis.sessionStorage).toBe(window.sessionStorage);
    sessionStorage.setItem('probe-key', 'probe-value');
    expect(window.sessionStorage.getItem('probe-key')).toBe('probe-value');
    expect(sessionStorage.getItem('probe-key')).toBe('probe-value');
  });
});

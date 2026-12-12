// vitest.config.ts
import { defineConfig } from 'vitest/config';

export default defineConfig({
  test: {
    // Pure-logic suites run in node; component/store suites opt into
    // jsdom with a `// @vitest-environment jsdom` pragma at the top of the file.
    environment: 'node',
    // Several suites poll with waitFor/findBy at up to 10s; the 5s default
    // test timeout would cap those polls mid-flight on a slow runner.
    testTimeout: 15000,
    include: ['tests/**/*.test.ts', 'tests/**/*.test.tsx'],
    setupFiles: ['tests/setup.ts'],
  },
});

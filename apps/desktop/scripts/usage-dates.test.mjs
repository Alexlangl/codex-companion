import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import ts from "typescript";

const source = await readFile(new URL("../src/lib/usage-dates.ts", import.meta.url), "utf8");
const output = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2022 } }).outputText;
const { isCompleteUsageDateTime, localUsageBoundary } = await import(`data:text/javascript;base64,${Buffer.from(output).toString("base64")}`);

test("partial typed years and far-away dates do not commit", () => {
  for (const draft of ["", "2", "0002-11-18T12:00", "0020-11-18T12:00", "0202-11-18T12:00", "2026-1-18T12:00", "9999-01-01T00:00", "2026-02-30T12:00"]) assert.equal(isCompleteUsageDateTime(draft), false, draft);
  assert.equal(isCompleteUsageDateTime("2026-12-11T12:30"), true);
  assert.equal(isCompleteUsageDateTime("2028-02-29T23:59:59"), true);
});

test("moving ranges follow local midnight and preserve calendar-day arithmetic", () => {
  const before = new Date(2026, 11, 31, 23, 59);
  const after = new Date(2027, 0, 1, 0, 1);
  assert.equal(localUsageBoundary(before, 0, "start"), "2026-12-31T00:00:00");
  assert.equal(localUsageBoundary(after, 0, "start"), "2027-01-01T00:00:00");
  assert.equal(localUsageBoundary(after, -6, "start"), "2026-12-26T00:00:00");
  assert.equal(localUsageBoundary(after, 0, "end"), "2027-01-01T23:59:59");
  assert.equal(localUsageBoundary(new Date(2026, 2, 9, 12), -1, "start"), "2026-03-08T00:00:00");
});

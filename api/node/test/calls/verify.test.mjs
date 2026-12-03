import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { client, close } from "../../src/index.js";

test("both audits report and an AbortSignal is scoped to one call", async () => {
  const root = mkdtempSync(join(tmpdir(), "layerfs-node-verify-"));
  try {
    const source = join(root, "source");
    mkdirSync(source);
    writeFileSync(join(source, "a"), "data");
    const lfs = client({ root });
    await lfs.home.init();
    await lfs.store.create("shop");
    await lfs.project.init("shop/app", source);
    const aborted = new AbortController();
    aborted.abort();
    const stages = [];
    const [partial, store] = await Promise.all([
      lfs.project.verify("shop/app", { signal: aborted.signal }),
      lfs.store.verify("shop", { on_progress: (p) => stages.push(p.phase) }),
    ]);
    assert.equal(partial.status, "not_checked");
    assert.equal(partial.layers.find((l) => l.layer === "content").reason, "cancelled");
    assert.equal(store.status, "ok");
    assert.deepEqual([...new Set(stages)], ["physical", "structural", "content"]);
    assert.equal((await lfs.project.verify("shop/app")).status, "ok");
  } finally {
    close();
    rmSync(root, { recursive: true, force: true });
  }
});

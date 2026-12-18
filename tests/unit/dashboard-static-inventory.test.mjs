import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { inventory } from "../../scripts/check/dashboard-static-inventory.mjs";

test("inventory distinguishes client directives, dynamic params, type imports and runtime DB reads", () => {
  const root = mkdtempSync(join(tmpdir(), "omniroute-source-inventory-"));
  try {
    const files = {
      "src/app/(dashboard)/home/page.tsx": "/* banner */\n'use client';\nimport type { A } from '@/lib/db';",
      "src/app/(dashboard)/providers/[id]/page.tsx": "import { read } from '@/lib/db/providers';\nexport const dynamic = 'force-dynamic';",
      "src/app/api/settings/home/route.ts": "// deliberately only a fixture; not a running endpoint",
    };
    for (const [name, content] of Object.entries(files)) {
      const target = join(root, name);
      mkdirSync(dirname(target), { recursive: true });
      writeFileSync(target, content);
    }
    const result = inventory(root);
    assert.equal(result.pageCount, 2);
    assert.equal(result.directlyClientMarkedPageCount, 1);
    const providerPage = ["src/app/(dashboard)/providers/[id]/page.tsx"];
    assert.deepEqual(result.dynamicParamPages, providerPage);
    assert.deepEqual(result.forceDynamicPages, providerPage);
    assert.deepEqual(result.directRuntimeDbImportPages, providerPage);
    assert.deepEqual(result.apiRoutes, ["/api/settings/home"]);
    assert.equal(result.apiRouteCount, 1);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

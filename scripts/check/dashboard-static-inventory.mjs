#!/usr/bin/env node
/**
 * Source inventory only; never loads app modules, reads a live DB, or contacts providers.
 * Run from the repo root with --json for stable paths and management/API parity planning.
 * This is not proof that a client page, any of its parents, or a TS route is served by Rust.
 */
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { dirname, join, relative, resolve, sep } from "node:path";
import { pathToFileURL } from "node:url";
import { collectApiRouteUrlPaths } from "./lib/apiRoutes.mjs";

function* leaves(dir) {
  for (const ent of readdirSync(dir, { withFileTypes: true })) {
    const file = join(dir, ent.name);
    if (ent.isDirectory()) yield* leaves(file);
    else if (ent.isFile() && /^page\.[jt]sx?$/.test(ent.name)) yield file;
  }
}

export function inventory(root = process.cwd()) {
  const app = join(root, "src/app");
  const dashboard = join(app, "(dashboard)");
  if (!existsSync(dashboard) || !existsSync(join(app, "api"))) {
    throw new Error("Run against a checkout containing src/app/(dashboard) and src/app/api");
  }
  const p = (file) => relative(root, file).split(sep).join("/");
  const pages = [...leaves(dashboard)].sort();
  const client = [], dynamicSegments = [], hardDynamic = [], dbImports = [];
  for (const file of pages) {
    const src = readFileSync(file, "utf8");
    const noLeadingComments = src.replace(/^(?:\s+|\/\/[^\n]*(?:\n|$)|\/\*[\s\S]*?\*\/)+/, "");
    const name = p(file);
    if (/^["']use client["']\s*;?/.test(noLeadingComments)) client.push(name);
    if (dirname(name).split("/").some((segment) => segment.startsWith("["))) dynamicSegments.push(name);
    if (/^\s*export\s+const\s+dynamic\s*=\s*["']force-dynamic["']/m.test(src)) hardDynamic.push(name);
    // Report direct runtime DB imports only, excluding 'import type'.
    if (/^\s*import\s+(?!type\s)[^;]*?\sfrom\s*["']@\/lib\/db(?:\/|["'])/m.test(src)) dbImports.push(name);
  }
  const apiRoutes = collectApiRouteUrlPaths(root).sort();
  return {
    pageCount: pages.length,
    directlyClientMarkedPageCount: client.length,
    dynamicParamPages: dynamicSegments,
    forceDynamicPages: hardDynamic,
    directRuntimeDbImportPages: dbImports,
    apiRouteCount: apiRoutes.length,
    apiRoutes,
  };
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const report = inventory();
  if (process.argv.includes("--json")) console.log(JSON.stringify(report, null, 2));
  else {
    console.log("Dashboard source inventory (not a build or a parity result)");
    console.log("Pages:", report.pageCount, "| directly client-marked:", report.directlyClientMarkedPageCount);
    console.log("File-based API paths (includes inference):", report.apiRouteCount);
    console.log("Pages with dynamic URL parameters:", report.dynamicParamPages.length);
    for (const file of report.dynamicParamPages) console.log("  " + file);
    console.log("Pages forcing dynamic rendering:", report.forceDynamicPages.length);
    console.log("Pages with a direct runtime DB import:", report.directRuntimeDbImportPages.length);
    for (const file of report.directRuntimeDbImportPages) console.log("  " + file);
    console.log("Also review layouts, locale cookies/headers, redirects, rewrites, auth and deep links.");
  }
}

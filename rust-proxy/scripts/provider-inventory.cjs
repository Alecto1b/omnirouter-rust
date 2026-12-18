#!/usr/bin/env node
/* Read Node's actual declarations, without importing any provider, reading env
 * credentials, opening SQLite, or sending a request. Uses the repository's TS dev
 * dependency. From the repository root: node rust-proxy/scripts/provider-inventory.cjs .
 * Add --json for every entry. Counts are static evidence, not verified upstream calls. */
"use strict";
const fs = require("node:fs");
const path = require("node:path");
const ts = require("typescript");

function inventory(root) {
  root = path.resolve(root);
  const cache = new Map();
  const reference = (file, node) => ({ file, node });
  const invalid = (r, msg) => {
    const src = r.node.getSourceFile();
    const line = src.getLineAndCharacterOfPosition(r.node.getStart()).line + 1;
    throw new Error(path.relative(root, r.file) + ":" + line + ": " + msg);
  };
  function moduleAt(file) {
    if (cache.has(file)) return cache.get(file);
    const src = ts.createSourceFile(file, fs.readFileSync(file, "utf8"), ts.ScriptTarget.ESNext, true, ts.ScriptKind.TS);
    if (src.parseDiagnostics.length) throw new Error("Cannot parse " + file);
    const bindings = new Map();
    for (const st of src.statements) {
      if (ts.isVariableStatement(st)) {
        for (const d of st.declarationList.declarations) {
          if (ts.isIdentifier(d.name) && d.initializer) bindings.set(d.name.text, {node:d.initializer});
        }
      } else if (ts.isFunctionDeclaration(st) && st.name) {
        bindings.set(st.name.text, {node:st});
      } else if (ts.isImportDeclaration(st)) {
        const named = st.importClause?.namedBindings;
        if (named && ts.isNamedImports(named)) for (const e of named.elements) {
          bindings.set(e.name.text, {from:st.moduleSpecifier.text, name:(e.propertyName || e.name).text});
        }
      }
    }
    cache.set(file, bindings);
    return bindings;
  }
  function symbol(file, name) {
    const binding = moduleAt(file).get(name);
    if (!binding) throw new Error("Cannot resolve " + name + " in " + path.relative(root,file));
    if (binding.node) return reference(file,binding.node);
    if (!binding.from.startsWith(".")) throw new Error("Nonlocal provider table " + binding.from);
    const stem = path.resolve(path.dirname(file),binding.from);
    const dest = [stem,stem+".ts",path.join(stem,"index.ts")].find(p=>fs.existsSync(p)&&fs.statSync(p).isFile());
    if (!dest) throw new Error("Cannot find " + binding.from + " from " + path.relative(root,file));
    return symbol(dest,binding.name);
  }
  function unwrap(r) {
    const n=r.node;
    if (ts.isIdentifier(n)) return unwrap(symbol(r.file,n.text));
    if (ts.isAsExpression(n)||ts.isParenthesizedExpression(n)||ts.isSatisfiesExpression(n)||ts.isTypeAssertionExpression(n)) {
      return unwrap(reference(r.file,n.expression));
    }
    return r;
  }
  function fields(initial) {
    const r=unwrap(initial), n=r.node, out=new Map();
    if (ts.isCallExpression(n) && ts.isIdentifier(n.expression) && n.expression.text==="buildOpenAiCompatibleRegistryEntry") {
      const fn=unwrap(symbol(r.file,n.expression.text));
      const body=fn.node.body.statements.find(ts.isReturnStatement);
      if (!body || n.arguments.length!==1 || fn.node.parameters.length!==1) invalid(r,"unrecognized registry helper");
      const ret=unwrap(reference(fn.file,body.expression)), param=fn.node.parameters[0].name.text;
      fill(ret, param, reference(r.file,n.arguments[0])); return out;
    }
    fill(r); return out;
    function fill(obj, overrideName, overrides) {
      if (!ts.isObjectLiteralExpression(obj.node)) invalid(obj,"expected object literal/table");
      const merge = (map) => { for (const [k,v] of map) out.set(k,v); };
      for (const p of obj.node.properties) {
        if (ts.isSpreadAssignment(p)) {
          merge(fields(overrideName && ts.isIdentifier(p.expression) && p.expression.text===overrideName
            ? overrides : reference(obj.file,p.expression))); continue;
        }
        if (!p.name || (!ts.isIdentifier(p.name) && !ts.isStringLiteral(p.name))) invalid(reference(obj.file,p),"unknown key shape");
        if (ts.isPropertyAssignment(p)) out.set(p.name.text,reference(obj.file,p.initializer));
        else if (ts.isShorthandPropertyAssignment(p)) out.set(p.name.text,reference(obj.file,p.name));
        else if (ts.isMethodDeclaration(p) || ts.isGetAccessorDeclaration(p)) out.set(p.name.text,reference(obj.file,p));
        else invalid(reference(obj.file,p),"unknown property shape");
      }
    }
  }
  function literal(r) {
    r=unwrap(r);
    if (ts.isStringLiteralLike(r.node)) return r.node.text;
    if (ts.isPropertyAccessExpression(r.node)) {
      const prop=fields(reference(r.file,r.node.expression)).get(r.node.name.text);
      if (prop) return literal(prop);
    }
    invalid(r,"expected string literal or a reference to one");
  }
  function elements(r) {
    r=unwrap(r);
    if (!ts.isArrayLiteralExpression(r.node)) invalid(r,"expected array");
    return r.node.elements.map(n=>reference(r.file,n));
  }
  const table=(p,k)=>symbol(path.join(root,p),k);
  const direct=(p,k)=>fields(table(p,k));
  const strings=(r)=>elements(r).map(literal);
  function setFrom(p,k) {
    const r=unwrap(table(p,k));
    if (!ts.isNewExpression(r.node) || r.node.expression.getText()!=="Set" || r.node.arguments?.length!==1) invalid(r,"expected Set literal");
    return strings(reference(r.file,r.node.arguments[0]));
  }
  const catalog=new Map(), sections={};
  for (const s of elements(table("src/shared/constants/providers.ts","_PROVIDER_SECTIONS"))) {
    const records=fields(s); sections[s.node.getText()]=records.size;
    for (const [id,v] of records) {
      const f=fields(v);
      if(literal(f.get("id"))!==id) invalid(v,"dashboard id/key mismatch");
      catalog.set(id,{id,alias:f.has("alias")&&f.get("alias").node.getText()!=="undefined"?literal(f.get("alias")):id,services:strings(f.get("serviceKinds")),section:s.node.getText()});
    }
  }
  const execPath="open-sse/executors/index.ts";
  const lazy=direct(execPath,"lazyExecutors"), reg=direct("open-sse/config/providers/index.ts","REGISTRY");
  const retired=[
    ...setFrom("src/shared/constants/providerRetirement.ts","RUNTIME_RETIRED_PROVIDER_IDS"),
    ...setFrom("src/shared/constants/chatgptWebRetirement.ts","RETIRED_COMMON_CHATGPT_WEB_PROVIDER_IDS"),
    ...setFrom("src/shared/constants/designerWebRetirement.ts","RETIRED_MICROSOFT_DESIGNER_WEB_PROVIDER_IDS")
  ].sort();
  const blockedTask=setFrom(execPath,"CHAT_UNSUPPORTED_CLOUD_AGENT_PROVIDERS").sort();
  const search=[...direct("open-sse/config/searchRegistry.ts","SEARCH_PROVIDERS").keys()].sort();
  const rows=[];
  for(const [id,def] of reg) {
    const f=fields(def), get=(k)=>literal(f.get(k)), c=catalog.get(id);
    if(get("id")!==id) invalid(def,"registry id/key mismatch");
    rows.push({id,format:get("format"),declaredExecutor:get("executor"),authType:get("authType"),authHeader:get("authHeader"),
      exactLazy:lazy.has(id), dashboardLlm:c?.services.includes("llm")??null,section:c?.section??null});
  }
  rows.sort((a,b)=>a.id<b.id?-1:a.id>b.id?1:0);
  const count=(vals)=>Object.fromEntries([...vals.reduce((m,k)=>m.set(k,(m.get(k)||0)+1),new Map())].sort(([a],[b])=>a<b?-1:a>b?1:0));
  const cs=[...catalog.values()];
  const shared=rows.filter(v=>v.dashboardLlm && !v.exactLazy && v.format==="openai" && v.authType==="apikey" && v.authHeader==="bearer");
  const summary={
    catalog:cs.length, catalogSections:sections, catalogTaggedLlm:cs.filter(c=>c.services.includes("llm")).length,
    sseRegistry:rows.length, sseWithLlmCard:rows.filter(v=>v.dashboardLlm===true).length,
    sseWithoutLlmTag:rows.filter(v=>v.dashboardLlm===false).map(v=>v.id),sseNoCard:rows.filter(v=>v.dashboardLlm===null).map(v=>v.id),
    formats:count(rows.map(v=>v.format)),authTypes:count(rows.map(v=>v.authType)),
    lazyNames:lazy.size, lazyNamesMatchingRegistry:rows.filter(v=>v.exactLazy).length,
    sseWithoutExactLazyName:rows.filter(v=>!v.exactLazy).length,
    sharedOpenAiBearerChatCandidates:shared.length, retiredRuntimeNames:retired, explicitlyBlockedCloudAgentChat:blockedTask, searchGuardIds:search
  };
  return {summary,registry:rows,sharedCandidateIds:shared.map(v=>v.id),
    dashboard:cs.sort((a,b)=>a.id<b.id?-1:a.id>b.id?1:0),specializedNames:[...lazy.keys()].sort()};
}
if(require.main===module) {
  const args=process.argv.slice(2), root=args.find(a=>!a.startsWith("--"))||".";
  const result=inventory(root);
  process.stdout.write(JSON.stringify(args.includes("--json")?result:result.summary,null,2)+"\n");
}
module.exports={inventory};

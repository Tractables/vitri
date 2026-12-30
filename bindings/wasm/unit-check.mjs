// Unit checks for the browser page's pure ES modules, with no Wasm build or
// browser needed: zipStore/crc32, tree layout, vtree/DIMACS readers, TextView
// line indexing, Runner state transitions, and syntax checks on every JS file
// in this directory.
//
//   node unit-check.mjs

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const ESM_UNDER_TEST = ["layout.js", "runner.js", "text-view.js", "vtree.js", "zip.js"];

// Load the browser ES modules directly on Node 22+ (which detects ESM in `.js`
// by default). On older Node (e.g. Node 18/20), copy the modules beside a
// temporary `{"type":"module"}` package.json (Node resolves `package.json`
// after realpath, so copies rather than symlinks are required) without adding
// a package.json to this directory that would break CJS `require("./abi.js")`
// in `smoke.mjs`.
async function loadModules() {
  const loadFromTemp = async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "vitri-wasm-unit-"));
    try {
      fs.writeFileSync(path.join(dir, "package.json"), '{"type":"module"}\n');
      for (const name of ESM_UNDER_TEST) {
        fs.copyFileSync(path.join(here, name), path.join(dir, name));
      }
      const base = pathToFileURL(dir).href + "/";
      const [layout, runner, textView, vtree, zip] = await Promise.all(
        ESM_UNDER_TEST.map((name) => import(`${base}${name}`)),
      );
      return {
        layout,
        runner,
        textView,
        vtree,
        zip,
        cleanup: () => fs.rmSync(dir, { recursive: true, force: true }),
      };
    } catch (inner) {
      fs.rmSync(dir, { recursive: true, force: true });
      throw inner;
    }
  };

  if (Number(process.versions.node.split(".")[0]) < 22) {
    return loadFromTemp();
  }
  try {
    const [layout, runner, textView, vtree, zip] = await Promise.all(
      ESM_UNDER_TEST.map((name) => import(`./${name}`)),
    );
    return { layout, runner, textView, vtree, zip, cleanup: () => {} };
  } catch (error) {
    if (error?.name !== "SyntaxError") throw error;
    return loadFromTemp();
  }
}

const { layout, runner: runnerMod, textView, vtree, zip, cleanup } = await loadModules();
const { ROW, expandBelow, initialExpansion, layoutTree, nodeAt, sizesFor } = layout;
const { Runner } = runnerMod;
const { TextView } = textView;
const { dimacsHeader, isLeaf, isUnder, leafVariables, occurrences, parseVtree } = vtree;
const { crc32, zipStore } = zip;

let passed = 0;
function test(name, fn) {
  try {
    fn();
    passed += 1;
  } catch (error) {
    console.error(`FAIL: ${name}`);
    console.error(error);
    process.exitCode = 1;
  }
}

// Parse a store-only ZIP archive written by zipStore back into its entries,
// verifying signatures, flags, offsets, sizes, and CRCs.
function readStoredZip(bytes) {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const decoder = new TextDecoder();
  const eocdAt = bytes.length - 22;
  assert.equal(view.getUint32(eocdAt, true), 0x06054b50, "EOCD signature");
  const count = view.getUint16(eocdAt + 8, true);
  assert.equal(view.getUint16(eocdAt + 10, true), count, "total entry count matches");
  const dirSize = view.getUint32(eocdAt + 12, true);
  const dirOffset = view.getUint32(eocdAt + 16, true);
  assert.equal(dirOffset + dirSize, eocdAt, "central directory ends at EOCD");

  const entries = [];
  let cd = dirOffset;
  for (let i = 0; i < count; i++) {
    assert.equal(view.getUint32(cd, true), 0x02014b50, "central directory signature");
    const flags = view.getUint16(cd + 8, true);
    const method = view.getUint16(cd + 10, true);
    const crc = view.getUint32(cd + 16, true);
    const compSize = view.getUint32(cd + 20, true);
    const rawSize = view.getUint32(cd + 24, true);
    const nameLen = view.getUint16(cd + 28, true);
    const localOffset = view.getUint32(cd + 42, true);
    const cdName = decoder.decode(bytes.subarray(cd + 46, cd + 46 + nameLen));
    cd += 46 + nameLen;

    assert.equal(flags, 0x0800, "UTF-8 flag bit 11");
    assert.equal(method, 0, "stored without compression");
    assert.equal(compSize, rawSize, "compressed size equals raw size");

    assert.equal(view.getUint32(localOffset, true), 0x04034b50, "local header signature");
    assert.equal(view.getUint16(localOffset + 6, true), 0x0800, "local UTF-8 flag");
    assert.equal(view.getUint32(localOffset + 14, true), crc, "local CRC matches central");
    assert.equal(view.getUint32(localOffset + 18, true), rawSize, "local size matches central");
    assert.equal(view.getUint16(localOffset + 26, true), nameLen, "local name length matches");
    const localName = decoder.decode(bytes.subarray(localOffset + 30, localOffset + 30 + nameLen));
    assert.equal(localName, cdName, "local and central names match");
    const dataStart = localOffset + 30 + nameLen;
    const data = bytes.subarray(dataStart, dataStart + rawSize);
    assert.equal(crc32(data), crc, "payload CRC matches header");
    entries.push({ name: cdName, data, crc });
  }
  assert.equal(cd, eocdAt, "central directory cursor reached EOCD");
  return entries;
}

try {
  test("zip: crc32 matches IEEE 802.3 vectors", () => {
    const encoder = new TextEncoder();
    assert.equal(crc32(new Uint8Array(0)), 0x00000000);
    assert.equal(crc32(encoder.encode("123456789")), 0xcbf43926);
  });

  test("zip: zipStore round-trips ASCII, binary, and UTF-8 entries", () => {
    const fixedDate = new Date(2026, 11, 30, 12, 34, 56);
    const raw = new Uint8Array([0, 1, 2, 255]);
    const archive = zipStore(
      [
        { name: "bundle/reduced.cnf", data: "p cnf 2 1\n1 -2 0\n" },
        { name: "résumé/λ.bin", data: raw },
        { name: "empty.txt", data: "" },
      ],
      fixedDate,
    );
    const entries = readStoredZip(archive);
    assert.equal(entries.length, 3);
    assert.equal(entries[0].name, "bundle/reduced.cnf");
    assert.equal(new TextDecoder().decode(entries[0].data), "p cnf 2 1\n1 -2 0\n");
    assert.equal(entries[1].name, "résumé/λ.bin");
    assert.deepEqual(entries[1].data, raw);
    assert.equal(entries[2].name, "empty.txt");
    assert.equal(entries[2].data.length, 0);
  });

  test("zip: zipStore rejects >64 KiB file names and >=65535 files", () => {
    assert.throws(
      () => zipStore([{ name: "a".repeat(0x10000), data: "" }]),
      /longer than a zip header/,
    );
    // Multi-byte UTF-8 name under 65535 code units but over 65535 UTF-8 bytes.
    assert.throws(
      () => zipStore([{ name: "é".repeat(0x8000), data: "" }]),
      /longer than a zip header/,
    );
    const empty = new Uint8Array(0);
    const tooMany = Array.from({ length: 0xffff }, () => ({ name: "a", data: empty }));
    assert.throws(() => zipStore(tooMany), /Zip64/);
  });

  test("vtree: parseVtree accepts leading/interleaved comments and blank lines", () => {
    const text =
      [
        "",
        "c SDD vtree comment before header",
        "   c indented comment",
        "vtree 7",
        "c leaf definitions",
        "L 0 1",
        "L 1 2",
        "",
        "I 2 0 1",
        "L 3 3",
        "L 4 4",
        "c comment between nodes",
        "I 5 3 4",
        "I 6 2 5",
        "c trailing comment",
      ].join("\r\n") + "\r\n";

    const tree = parseVtree(text);
    assert.equal(tree.error, undefined, `unexpected error: ${tree.error}`);
    assert.equal(tree.count, 7);
    assert.equal(tree.root, 6);
    assert.equal(tree.height, 2);
    assert.equal(tree.maxVariable, 4);
    assert.equal(tree.leaves[6], 4);
    assert.equal(isLeaf(tree, 0), true);
    assert.equal(isLeaf(tree, 6), false);
    assert.equal(isUnder(tree, 0, 2), true);
    assert.equal(isUnder(tree, 3, 2), false);
    assert.deepEqual(leafVariables(tree, 6, 2), { variables: [1, 2], all: false });
    assert.deepEqual(leafVariables(tree, 6, 4), { variables: [1, 2, 3, 4], all: true });
  });

  test("vtree: parseVtree rejects duplicate node IDs and malformed trees", () => {
    const dupLeaf = parseVtree("vtree 3\nL 0 1\nL 0 2\nL 1 3\nI 2 0 1\n");
    assert.match(dupLeaf.error ?? "", /given twice/);

    const leafOverwrittenByInternal = parseVtree("vtree 3\nL 0 1\nL 1 2\nI 2 0 1\nI 0 1 2\n");
    assert.match(leafOverwrittenByInternal.error ?? "", /given twice/);

    const dupInternal = parseVtree("vtree 3\nL 0 1\nL 1 2\nI 2 0 1\nI 2 1 0\n");
    assert.match(dupInternal.error ?? "", /given twice/);

    const commentsOnly = parseVtree("c just a comment\n\n");
    assert.match(commentsOnly.error ?? "", /empty/);

    const dupVar = parseVtree("vtree 3\nL 0 1\nL 1 1\nI 2 0 1\n");
    assert.match(dupVar.error ?? "", /both name variable 1/);

    const dag = parseVtree("vtree 3\nL 0 1\nL 1 2\nI 2 0 0\n");
    assert.match(dag.error ?? "", /reachable twice/);
  });

  test("vtree: occurrences trims indented headers and stops at SATLIB EOF %", () => {
    const dimacs = [
      "  c indented comment 1 2 0",
      "\tp cnf 4 3",
      "   w 1 0.5 0",
      "1 -2 1 0",
      "2 3",
      "0",
      "  %",
      "4 1 2 3 0",
      "0",
    ].join("\n");

    assert.deepEqual(dimacsHeader("p cnf 4 3\n1 0\n"), { variables: 4, clauses: 3 });
    const counts = occurrences(dimacs, 4);
    assert.deepEqual(Array.from(counts), [0, 1, 2, 1, 0]);

    const unindentedEof = "p cnf 2 1\n1 0\n%\n2 0\n";
    assert.deepEqual(Array.from(occurrences(unindentedEof, 2)), [0, 1, 0]);
  });

  test("layout: sizesFor, expansion, layoutTree, and nodeAt", () => {
    const tree = parseVtree("vtree 7\nL 0 1\nL 1 2\nI 2 0 1\nL 3 3\nL 4 4\nI 5 3 4\nI 6 2 5\n");
    assert.equal(tree.error, undefined);

    const sizes = sizesFor(tree);
    assert.ok(sizes.leaf > 0 && sizes.slot > sizes.leaf && sizes.stub >= sizes.slot);

    const collapsed = initialExpansion(tree, 1);
    assert.equal(collapsed[tree.root], 0);

    const topOnly = initialExpansion(tree, 3);
    assert.equal(topOnly[6], 1);
    assert.equal(topOnly[2], 0);
    assert.equal(topOnly[5], 0);

    const x = new Float64Array(tree.count);
    const partial = layoutTree(tree, topOnly, sizes, x);
    assert.equal(partial.drawn, 3);
    assert.equal(partial.collapsed, 2);
    assert.equal(partial.deepest, 1);
    assert.equal(x[6], (x[2] + x[5]) / 2);

    const hitRoot = nodeAt(tree, partial, x, x[6], 0, 4);
    assert.equal(hitRoot, 6);
    const hitLeft = nodeAt(tree, partial, x, x[2], ROW, 4);
    assert.equal(hitLeft, 2);
    assert.equal(nodeAt(tree, partial, x, x[6] + 10000, 0, 4), -1);

    const expanded = expandBelow(tree, topOnly, 6, 2);
    assert.deepEqual(expanded, { added: 2, stopped: true });
    const rest = expandBelow(tree, topOnly, 6, 10);
    assert.deepEqual(rest, { added: 2, stopped: false });

    const full = layoutTree(tree, topOnly, sizes, x);
    assert.equal(full.drawn, 7);
    assert.equal(full.collapsed, 0);
    assert.equal(full.deepest, 2);
    assert.ok(x[0] < x[1] && x[1] < x[3] && x[3] < x[4]);
    assert.equal(x[2], (x[0] + x[1]) / 2);
    assert.equal(x[5], (x[3] + x[4]) / 2);
    assert.equal(x[6], (x[2] + x[5]) / 2);
  });

  // Minimal DOM harness to test TextView line indexing and rendering without a browser.
  function withMockDom(fn) {
    const prevDocument = globalThis.document;
    const prevResizeObserver = globalThis.ResizeObserver;
    const prevRaf = globalThis.requestAnimationFrame;

    class MockNode {
      constructor(tag) {
        this.tag = tag;
        this.className = "";
        this.textContent = "";
        this.children = [];
        this.style = {};
        this.clientHeight = 200;
        this.scrollTop = 0;
        this.scrollLeft = 0;
      }
      addEventListener() {}
      append(...nodes) {
        for (const node of nodes) this.children.push(node);
      }
      replaceChildren(...nodes) {
        this.children = [...nodes];
      }
    }

    globalThis.document = {
      createElement: (tag) => new MockNode(tag),
      createTextNode: (text) => ({ tag: "#text", textContent: text }),
    };
    globalThis.ResizeObserver = class {
      observe() {}
    };
    globalThis.requestAnimationFrame = (cb) => cb();

    try {
      return fn(() => new MockNode("div"));
    } finally {
      globalThis.document = prevDocument;
      globalThis.ResizeObserver = prevResizeObserver;
      globalThis.requestAnimationFrame = prevRaf;
    }
  }

  function rowText(row) {
    // Child 0 is the line-number <span>; remaining children are line text / truncation note.
    return row.children
      .slice(1)
      .map((child) => child.textContent)
      .join("");
  }

  test("text-view: strips trailing newline and CRLF on the last line", () => {
    withMockDom((makeDiv) => {
      const view = makeDiv();
      const spacer = makeDiv();
      const holder = makeDiv();
      const tv = new TextView(view, spacer, holder);

      assert.equal(tv.show("alpha\nbeta\n"), 2);
      assert.deepEqual(holder.children.map(rowText), ["alpha", "beta"]);

      assert.equal(tv.show("alpha\r\nbeta\r\n"), 2);
      assert.deepEqual(holder.children.map(rowText), ["alpha", "beta"]);

      assert.equal(tv.show("alpha\r\nbeta\r"), 2);
      assert.deepEqual(holder.children.map(rowText), ["alpha", "beta"]);

      assert.equal(tv.show("single"), 1);
      assert.deepEqual(holder.children.map(rowText), ["single"]);

      assert.equal(tv.show(""), 0);
      assert.equal(holder.children.length, 1);
      assert.equal(holder.children[0].textContent, "(empty file)");

      // Exact overflow count on a newline-terminated >2000-character last line.
      const longLine = "x".repeat(2005);
      assert.equal(tv.show(`${longLine}\n`), 1);
      assert.equal(holder.children[0].children[1].textContent.length, 2000);
      assert.match(holder.children[0].children[2].textContent, /5 more characters/);
    });
  });

  test("runner: ignores stale worker events and cancels queued restarts cleanly", () => {
    const prevWorker = globalThis.Worker;
    const workers = [];

    class MockWorker {
      constructor(url) {
        this.url = url;
        this.onmessage = null;
        this.onerror = null;
        this.posted = [];
        this.terminated = false;
        workers.push(this);
      }
      postMessage(msg) {
        this.posted.push(msg);
      }
      terminate() {
        this.terminated = true;
      }
    }

    globalThis.Worker = MockWorker;
    try {
      const events = [];
      const runner = new Runner("worker.js", {
        loading: () => events.push(["loading"]),
        ready: (caps) => events.push(["ready", caps]),
        started: () => events.push(["started"]),
        done: (result, elapsed) => events.push(["done", result, elapsed]),
        failed: (error) => events.push(["failed", error]),
        notLoaded: (message) => events.push(["notLoaded", message]),
      });

      assert.equal(workers.length, 1);
      assert.equal(runner.ready, false);
      assert.equal(runner.running, false);

      // First worker becomes ready and starts a run.
      const w0 = workers[0];
      const savedOnMessage0 = w0.onmessage;
      const savedOnError0 = w0.onerror;
      w0.onmessage({ data: { ready: true, capabilities: { ok: true } } });
      assert.equal(runner.ready, true);

      runner.run("p cnf 1 1\n1 0\n", { mode: "mc" });
      assert.equal(runner.running, true);
      assert.equal(w0.posted.length, 1);

      // Queue a second run while running: old worker is terminated and detached.
      runner.run("p cnf 2 1\n1 2 0\n", { mode: "mc" });
      assert.equal(workers.length, 2);
      assert.equal(w0.terminated, true);
      assert.equal(w0.onmessage, null);
      assert.equal(w0.onerror, null);
      assert.equal(runner.running, false);
      assert.equal(runner.ready, false);

      // Even if a queued stale callback from w0 still fires, it must be ignored.
      const beforeStale = events.length;
      savedOnMessage0({ data: { error: { message: "stale crash" } } });
      savedOnError0({ preventDefault() {}, message: "stale error" });
      assert.equal(events.length, beforeStale, "stale worker emitted events");

      // Cancel the queued run while w1 is still loading: returns true without spawning w2.
      assert.equal(runner.cancel(), true);
      assert.equal(
        workers.length,
        2,
        "cancelling a queued run must not restart an already-loading worker",
      );
      assert.equal(runner.cancel(), false);

      // When w1 becomes ready, the cancelled job must NOT start.
      const w1 = workers[1];
      w1.onmessage({ data: { ready: true, capabilities: { ok: true } } });
      assert.equal(runner.ready, true);
      assert.equal(runner.running, false);
      assert.equal(w1.posted.length, 0);

      // Normal completion on w1.
      runner.run("p cnf 1 1\n1 0\n", {});
      assert.equal(runner.running, true);
      w1.onmessage({ data: { result: { summary: {} }, elapsed: 12 } });
      assert.equal(runner.running, false);
      assert.deepEqual(events.at(-1), ["done", { summary: {} }, 12]);

      // Queue a run while w2 is loading, then fail load via notLoaded: clears queue.
      runner.run("p cnf 1 1\n1 0\n", {});
      assert.equal(runner.cancel(), true);
      const w2 = workers[2];
      runner.run("p cnf 1 1\n1 0\n", {});
      w2.onmessage({ data: { error: { message: "load failed" } } });
      assert.deepEqual(events.at(-1), ["notLoaded", "load failed"]);
      assert.equal(runner.cancel(), false, "notLoaded must clear any queued run");
    } finally {
      globalThis.Worker = prevWorker;
    }
  });

  test("syntax: node --check passes on every .js and .mjs file in bindings/wasm", () => {
    const files = fs
      .readdirSync(here)
      .filter((name) => name.endsWith(".js") || name.endsWith(".mjs"))
      .sort();
    assert.ok(files.length >= 10, `expected at least 10 JS modules, found ${files.length}`);
    const classic = new Set(["abi.js", "worker.js"]);
    for (const name of files) {
      const full = path.join(here, name);
      if (name.endsWith(".mjs") || classic.has(name)) {
        execFileSync(process.execPath, ["--check", full], { stdio: "pipe" });
      } else {
        // Parse ES module `.js` files as modules even on Node <20 without type detection.
        execFileSync(process.execPath, ["--input-type=module", "--check"], {
          input: fs.readFileSync(full),
          stdio: ["pipe", "pipe", "pipe"],
        });
      }
    }
  });
} finally {
  cleanup();
}

if (process.exitCode) {
  process.exit(process.exitCode);
}
console.log(`unit-check: ${passed} checks passed`);

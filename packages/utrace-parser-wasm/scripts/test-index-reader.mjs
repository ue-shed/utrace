import assert from "node:assert/strict";
import { once } from "node:events";
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import {
  RangeSourceError, UtraceIndexClient, UtraceIndexSession, bufferBackend, fileBackend,
  initIndexReader, openUtraceIndex, urlBackend,
} from "@ue-shed/utrace-parser-wasm/index-reader";

const [indexPath, deepIndexPath] = process.argv.slice(2);
const bytes = await readFile(indexPath);
const fetch = globalThis.fetch;
globalThis.fetch = () => { throw new Error("Index reader attempted fetch(file://)"); };
await initIndexReader();
const raw = new UtraceIndexSession("comparison.utidx", bytes.length);
try {
  const step = JSON.parse(raw.run('{"kind":"manifest"}'));
  assert.equal(step.type, "need");
  assert.ok(step.ranges.length > 0);
  assert.throws(() => raw.run('{"kind":"call_tree","start_cycle":100,"end_cycle":200}'), /missing field .*thread/);
  assert.throws(() => raw.run('{"kind":"call_tree","start_cycle":100,"end_cycle":200,"thread":65536}'), /invalid value/);
  assert.throws(() => raw.run('{"kind":"call_tree","start_cycle":100,"end_cycle":200,"thread":2,"max_nodes":4294967296}'), /invalid value/);
} finally {
  raw.free();
}

await assert.rejects(
  openUtraceIndex(bufferBackend(bytes), { maxBytes: 0 }),
  (error) => error instanceof RangeSourceError && error.kind === "budget" && error.neededBytes > 0,
);
const client = await openUtraceIndex(bufferBackend(bytes), { cacheBytes: 0 });
assert.ok(client instanceof UtraceIndexClient);
try {
  const manifest = await client.manifest();
  assert.equal(manifest.format_version, 3);
  assert.deepEqual(manifest.kept_windows, []);
  assert.equal(manifest.completed_scope_count, 3);
  assert.match(manifest.source_fingerprint, /^fnv1a64:[a-f0-9]{16}$/);
  const thread = manifest.threads.find((entry) => entry.name === "GameThread");
  assert.ok(thread);
  const range = { start_cycle: thread.begin_cycle, end_cycle: thread.end_cycle, thread: thread.thread_id };
  const before = client.io();
  await assert.rejects(client.frames({ maxBytes: 0 }), { kind: "budget" });
  assert.equal(client.io().requests, before.requests);
  const [frames, tree, intervals] = await Promise.all([client.frames(), client.callTree(range), client.intervals(range)]);
  assert.equal(frames.filter((frame) => frame.frame_type === "game").length, 3);
  assert.equal(tree.roots[0].name, "Work");
  assert.equal(intervals.interval_count, 3);
  for (const option of ["max_depth", "max_children", "max_nodes"]) {
    const bounded = await client.callTree({ ...range, [option]: 0 });
    assert.equal(bounded.returned_nodes, 0);
    assert.equal(bounded.truncated, true);
  }
  assert.equal((await client.timerStats(range)).interval_count, 3);
  assert.equal((await client.overview(range)).timeline.interval_count, 3);
  const overview = await client.overview({ ...range, limit: 1 });
  const approximate = await client.overview({ ...range, limit: 1, approximate_count: true });
  assert.deepEqual(approximate.timeline.intervals, overview.timeline.intervals);
  assert.ok(approximate.timeline.interval_count >= overview.timeline.interval_count);
  assert.equal(approximate.timeline.truncated, true);
  assert.equal((await client.instances({ ...range, scope: { name: "Work" } })).instance_count, 3);
  assert.equal((await client.butterfly({ ...range, scope: { name: "Work" } })).instance_count, 3);
  assert.deepEqual((await client.bookmarks()).bookmarks, []);
  assert.deepEqual((await client.logs()).messages, []);
  assert.deepEqual((await client.gpuIntervals()).intervals, []);
  assert.deepEqual((await client.gpuFrame({ frame_number: 17 })).intervals, []);
  for (const method of ["digest", "dashboard", "inventory"]) {
    assert.ok(await client[method](), `missing embedded ${method}`);
  }
  await assert.rejects(client.callTree({ ...range, end_cycle: range.start_cycle }), /end must be after/);
  const reason = new Error("stop index query");
  await assert.rejects(client.frames({ signal: AbortSignal.abort(reason) }), (error) => error === reason);
  assert.ok(client.io().bytes > 0);
} finally {
  client.release();
}
await assert.rejects(client.frames(), /released/);

const memory = bufferBackend(bytes);
let readStarted;
const started = new Promise((resolve) => { readStarted = resolve; });
let stall = false;
const cancellable = await openUtraceIndex({
  ...memory,
  async read(offset, len, signal) {
    if (!stall) return memory.read(offset, len, signal);
    readStarted();
    return new Promise((_, reject) => {
      signal.addEventListener("abort", () => reject(signal.reason), { once: true });
    });
  },
}, { cacheBytes: 0 });
stall = true;
const active = cancellable.frames();
const queued = cancellable.intervals();
await started;
cancellable.release();
await Promise.all([
  assert.rejects(active, /released/),
  assert.rejects(queued, /released/),
]);

const nested = await openUtraceIndex(fileBackend(new File([await readFile(deepIndexPath)], "deep.utidx")));
try {
  const { threads: [thread] } = await nested.manifest();
  const range = { start_cycle: thread.begin_cycle, end_cycle: thread.end_cycle, thread: thread.thread_id };
  const defaults = await nested.callTree(range);
  assert.equal(defaults.node_count, 72);
  assert.equal(defaults.returned_nodes, 8);
  const capped = await nested.callTree({ ...range, max_depth: 4294967295, max_children: 4294967295, max_nodes: 4294967295 });
  assert.equal(capped.returned_nodes, 64);
  assert.equal(capped.truncated, true);
} finally {
  nested.release();
}

const requested = [];
const server = createServer((request, response) => {
  const range = request.headers.range;
  requested.push(range);
  const [start, end] = range.startsWith("bytes=-")
    ? [Math.max(0, bytes.length - Number(range.slice(7))), bytes.length - 1]
    : range.slice(6).split("-").map(Number);
  response.writeHead(206, {
    "Content-Range": `bytes ${start}-${end}/${bytes.length}`,
    "Content-Length": end - start + 1,
    ETag: '"fixture-v1"',
  });
  response.end(bytes.subarray(start, end + 1));
});
server.listen(0, "127.0.0.1");
await once(server, "listening");
globalThis.fetch = fetch;
try {
  const url = `http://127.0.0.1:${server.address().port}/comparison.utidx`;
  const backend = urlBackend(url);
  await assert.rejects(openUtraceIndex(backend, { maxBytes: 16 }), { kind: "budget", neededBytes: 32 });
  assert.deepEqual(requested, ["bytes=-16"]);
  const remote = await openUtraceIndex(backend, { cacheBytes: 0 });
  try {
    assert.equal((await remote.frames()).length, 3);
    assert.equal(requested[1], "bytes=-16384");
    assert.ok(requested.slice(2).every((range) => /^bytes=\d+-\d+$/.test(range)));
    assert.ok(requested.length > 2);
  } finally {
    remote.release();
  }
} finally {
  server.close();
}

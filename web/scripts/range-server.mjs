#!/usr/bin/env node
/**
 * Test-only static file server that honours HTTP Range requests, for the
 * index end-to-end tests. Not for production use.
 *
 *   node scripts/range-server.mjs --port 4175 --mount /fixtures=e2e/fixtures [--mount /local=D:/captures]
 *
 * - `Range: bytes=a-b` and `bytes=-n` answer 206 with Content-Range; no Range
 *   answers 200 with the whole file. `?norange` makes a file ignore Range
 *   (200, whole body) to test clients against such servers.
 * - CORS is open, and Content-Range is exposed, because the app runs on
 *   another port.
 * - `GET /__log` returns every file request since the last `POST /__reset`:
 *   `{ requests: [{ path, range, status, bytes }] }`, with `bytes` the body
 *   bytes actually written.
 */
import { createReadStream, statSync } from "node:fs";
import { createServer } from "node:http";
import { resolve, sep } from "node:path";

const args = process.argv.slice(2);
let port = 4175;
const mounts = [];
for (let index = 0; index < args.length; index += 1) {
  if (args[index] === "--port") port = Number(args[++index]);
  else if (args[index] === "--mount") {
    const [prefix, directory] = args[++index].split(/=(.*)/s);
    mounts.push({ prefix: prefix.replace(/\/?$/, "/"), root: resolve(directory) });
  }
}
if (process.env.UTRACE_RANGE_LOCAL_ROOT) {
  mounts.push({ prefix: "/local/", root: resolve(process.env.UTRACE_RANGE_LOCAL_ROOT) });
}

let log = [];

function cors(response) {
  response.setHeader("Access-Control-Allow-Origin", "*");
  response.setHeader("Access-Control-Allow-Headers", "Range");
  response.setHeader("Access-Control-Allow-Methods", "GET, HEAD, OPTIONS");
  response.setHeader("Access-Control-Expose-Headers", "Content-Range, Content-Length, ETag, Accept-Ranges");
}

function locate(pathname) {
  for (const mount of mounts) {
    if (!pathname.startsWith(mount.prefix)) continue;
    const file = resolve(mount.root, decodeURIComponent(pathname.slice(mount.prefix.length)));
    if (file !== mount.root && !file.startsWith(mount.root + sep)) return undefined;
    return file;
  }
  return undefined;
}

createServer((request, response) => {
  cors(response);
  const url = new URL(request.url ?? "/", "http://localhost");
  if (request.method === "OPTIONS") {
    response.writeHead(204).end();
    return;
  }
  if (url.pathname === "/__reset") {
    log = [];
    response.writeHead(204).end();
    return;
  }
  if (url.pathname === "/__log") {
    response.writeHead(200, { "Content-Type": "application/json" }).end(JSON.stringify({ requests: log }));
    return;
  }
  const file = locate(url.pathname);
  let stat;
  try {
    stat = file ? statSync(file) : undefined;
  } catch {
    stat = undefined;
  }
  if (!file || !stat?.isFile()) {
    response.writeHead(404, { "Content-Type": "text/plain" }).end("not found");
    return;
  }
  const size = stat.size;
  const header = url.searchParams.has("norange") ? undefined : request.headers.range;
  let start = 0;
  let end = size - 1;
  let status = 200;
  if (header) {
    const suffix = header.match(/^bytes=-(\d+)$/);
    const explicit = header.match(/^bytes=(\d+)-(\d*)$/);
    if (suffix) start = Math.max(0, size - Number(suffix[1]));
    else if (explicit) {
      start = Number(explicit[1]);
      end = explicit[2] ? Math.min(size - 1, Number(explicit[2])) : size - 1;
    }
    if ((!suffix && !explicit) || start > end) {
      response.writeHead(416, { "Content-Range": `bytes */${size}` }).end();
      return;
    }
    status = 206;
  }
  const entry = { path: url.pathname, range: header ?? null, status, bytes: 0 };
  log.push(entry);
  const headers = {
    "Content-Type": "application/octet-stream",
    "Content-Length": String(end - start + 1),
    "Accept-Ranges": "bytes",
    ETag: `"${size}-${Math.round(stat.mtimeMs)}"`,
    "Cache-Control": "no-store",
  };
  if (status === 206) headers["Content-Range"] = `bytes ${start}-${end}/${size}`;
  response.writeHead(status, headers);
  if (request.method === "HEAD") {
    response.end();
    return;
  }
  const stream = createReadStream(file, { start, end });
  stream.on("data", (chunk) => {
    entry.bytes += chunk.length;
  });
  // A client that stops reading (a server ignoring Range) closes the socket.
  response.on("close", () => stream.destroy());
  stream.pipe(response);
}).listen(port, "127.0.0.1", () => {
  console.log(`range server on http://127.0.0.1:${port} ${mounts.map((mount) => `${mount.prefix}=${mount.root}`).join(" ")}`);
});

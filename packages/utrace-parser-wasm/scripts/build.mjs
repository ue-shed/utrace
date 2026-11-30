import { cpSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import { dirname, resolve, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";
import { spawnSync } from "node:child_process";
import {
  createParserManifest,
  readParserBuildConfig,
  writeParserManifest,
} from "./manifest.mjs";

const scriptDirectory = dirname(fileURLToPath(import.meta.url));
const packageRoot = resolve(scriptDirectory, "..");
const repositoryRoot = resolve(packageRoot, "..", "..");
const sourceDirectory = resolve(packageRoot, "src");
const distDirectory = resolve(packageRoot, "dist");
const parserConfig = await readParserBuildConfig({ packageRoot, repositoryRoot });

assertChildPath(packageRoot, distDirectory);
rmSync(distDirectory, { recursive: true, force: true });
mkdirSync(distDirectory, { recursive: true });

buildWasm("wasm", "utrace_parser_wasm", "utrace-wasm");
buildWasm("wasm-index", "utrace_index_wasm", "wasm-index");

const rangeSource = resolve(repositoryRoot, "web", "src", "lib", "utrace-index", "range-source.ts");
writeFileSync(resolve(distDirectory, "range-source.js"), stripTypeScriptTypes(readFileSync(rangeSource, "utf8")));

for (const file of [
  "cli.js",
  "index-reader.js",
  "index-reader.d.ts",
  "index-reader-node.js",
  "index.js",
  "index.d.ts",
  "node.js",
  "node.d.ts",
  "worker.js",
  "worker.d.ts",
  "worker-client.js",
  "worker-operations.js",
]) {
  cpSync(resolve(sourceDirectory, file), resolve(distDirectory, file));
}

writeParserManifest({
  packageRoot,
  manifest: createParserManifest({
    packageRoot,
    repositoryRoot,
    config: parserConfig,
  }),
});

function buildWasm(directory, name, feature) {
  const outDirectory = resolve(distDirectory, directory);
  const build = spawnSync(
    "wasm-pack",
    [
      "build",
      repositoryRoot,
      "--release",
      "--target", "web",
      "--out-dir", outDirectory,
      "--out-name", name,
      "--",
      "--no-default-features",
      "--features", feature,
    ],
    { cwd: repositoryRoot, stdio: "inherit" },
  );
  if (build.error) throw build.error;
  if (build.status !== 0) process.exit(build.status ?? 1);
  for (const metadata of ["package.json", "README.md", "LICENSE", ".gitignore"]) {
    rmSync(resolve(outDirectory, metadata), { force: true });
  }
}

function assertChildPath(parent, child) {
  const relation = relative(parent, child);
  if (relation === "" || relation === ".." || relation.startsWith(`..${sep}`)) {
    throw new Error(`Refusing to clear a path outside the package directory: ${child}`);
  }
}

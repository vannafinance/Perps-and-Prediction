#!/usr/bin/env node
/**
 * `npm run flatten -- [program]`: one Rust file with every module of `programs/<program>/src` written in place of its
 * `mod` declaration, as `forge flatten` does for a Solidity contract, to read or hand to an auditor in one piece. Unit
 * tests (`#[cfg(test)] mod tests`, always last in a file) are left out. Writes `flattened/<program>.rs`, formatted with
 * the workspace's rustfmt.toml. The program builds from its sources, never from this file.
 */
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";

const REPO_DIR = path.resolve(__dirname, "..", "..", "..");
/** `mod name;` or `pub mod name;` (any visibility) on a line of its own. */
const MOD = /^(\s*)((?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+))\s*;\s*$/;

/** `file` with its unit tests cut and each `mod name;` replaced by `mod name { <name.rs or name/mod.rs> }`. */
function inline(file: string, childDir: string, sources: string[]): string {
  sources.push(file);
  let text = fs.readFileSync(file, "utf8");
  const tests = text.search(/^#\[cfg\(test\)\]\s*\nmod tests \{/m);
  if (tests >= 0) text = text.slice(0, tests).trimEnd() + "\n";
  return text
    .split("\n")
    .map((line) => {
      const m = MOD.exec(line);
      if (!m) return line;
      const [, indent, declaration, name] = m;
      const candidates = [path.join(childDir, `${name}.rs`), path.join(childDir, name, "mod.rs")];
      const child = candidates.find((c) => fs.existsSync(c));
      if (!child) throw new Error(`${path.relative(REPO_DIR, file)}: \`${line.trim()}\` has no ${candidates.map((c) => path.relative(REPO_DIR, c)).join(" or ")}`);
      return `${indent}${declaration} {\n${inline(child, path.join(childDir, name), sources)}}`;
    })
    .join("\n");
}

function main(): void {
  const program = process.argv[2] ?? "outcome_yield_pool";
  const src = path.join(REPO_DIR, "programs", program, "src");
  if (!fs.existsSync(path.join(src, "lib.rs"))) throw new Error(`programs/${program}/src/lib.rs does not exist`);

  const sources: string[] = [];
  const body = inline(path.join(src, "lib.rs"), src, sources);
  const hash = createHash("sha256");
  for (const file of sources) hash.update(fs.readFileSync(file));
  const header = [
    `// Flattened from programs/${program}/src by \`npm run flatten -- ${program}\` (scripts/src/tools/flatten.ts), for review.`,
    "// The program builds from its sources, not from this file. Unit tests are left out.",
    `// Sources (sha256 ${hash.digest("hex").slice(0, 16)}), in order:`,
    ...sources.map((file) => `//   ${path.relative(REPO_DIR, file)}`),
    "",
  ].join("\n");

  const out = path.join(REPO_DIR, "flattened", `${program}.rs`);
  fs.mkdirSync(path.dirname(out), { recursive: true });
  fs.writeFileSync(out, `${header}\n${body}`);
  const fmt = spawnSync("rustfmt", ["--edition", "2021", "--config-path", path.join(REPO_DIR, "rustfmt.toml"), out], { stdio: "inherit" });
  if (fmt.status !== 0) throw new Error("rustfmt failed on the flattened file");
  console.log(`✔ ${path.relative(REPO_DIR, out)}: ${sources.length} files, ${fs.readFileSync(out, "utf8").split("\n").length} lines`);
}

try {
  main();
} catch (error) {
  console.error(error instanceof Error ? error.message : error);
  process.exit(1);
}

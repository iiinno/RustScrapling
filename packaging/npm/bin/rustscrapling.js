#!/usr/bin/env node
const { spawnSync } = require("child_process");
const path = require("path");
const fs = require("fs");

const exe = process.platform === "win32" ? "rustscrapling.exe" : "rustscrapling";
const candidates = [
  process.env.RUSTSCRAPLING_BIN,
  path.join(__dirname, exe),
  exe,
].filter(Boolean);

const bin = candidates.find((p) => p === exe || fs.existsSync(p));
const res = spawnSync(bin, process.argv.slice(2), { stdio: "inherit" });
if (res.error) {
  console.error(`rustscrapling launcher error: ${res.error.message}`);
  process.exit(1);
}
process.exit(res.status ?? 0);

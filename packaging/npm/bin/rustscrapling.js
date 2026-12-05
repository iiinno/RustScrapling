#!/usr/bin/env node
const { spawnSync } = require("child_process");
const path = require("path");
const fs = require("fs");

// Set on the child so a PATH lookup that lands on another copy of this
// launcher fails instead of re-launching launchers forever.
const GUARD = "RUSTSCRAPLING_WRAPPER_ACTIVE";
const exe = process.platform === "win32" ? "rustscrapling.exe" : "rustscrapling";

function onPath(name) {
  for (const dir of (process.env.PATH || "").split(path.delimiter)) {
    const candidate = path.join(dir, name);
    if (dir && fs.existsSync(candidate)) return candidate;
  }
  return undefined;
}

function isSelf(candidate) {
  try {
    return fs.realpathSync(candidate) === fs.realpathSync(__filename);
  } catch {
    return false;
  }
}

function findBinary() {
  const env = process.env.RUSTSCRAPLING_BIN;
  if (env && fs.existsSync(env)) return env;
  const bundled = path.join(__dirname, exe);
  if (fs.existsSync(bundled) && !isSelf(bundled)) return bundled;
  // npm installs this launcher as `rustscrapling` too, so PATH may return it.
  const found = onPath(exe);
  if (found && !isSelf(found) && !process.env[GUARD]) return found;
  return undefined;
}

const bin = findBinary();
if (!bin) {
  console.error(
    "rustscrapling: binary not found.\n" +
      "Install via:\n" +
      "  Linux/macOS: curl -fsSL https://raw.githubusercontent.com/iiinno/RustScrapling/main/scripts/install.sh | sh\n" +
      "  Windows:     irm https://raw.githubusercontent.com/iiinno/RustScrapling/main/scripts/install.ps1 | iex\n" +
      "Or set RUSTSCRAPLING_BIN=/path/to/rustscrapling."
  );
  process.exit(127);
}
const res = spawnSync(bin, process.argv.slice(2), {
  stdio: "inherit",
  env: { ...process.env, [GUARD]: "1" },
});
if (res.error) {
  console.error(`rustscrapling launcher error: ${res.error.message}`);
  process.exit(1);
}
if (res.signal) process.kill(process.pid, res.signal);
process.exit(res.status ?? 1);

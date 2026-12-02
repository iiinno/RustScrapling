import os
import pathlib
import shutil
import subprocess
import sys


def _find_binary() -> str:
    env_bin = os.environ.get("RUSTSCRAPLING_BIN")
    if env_bin and pathlib.Path(env_bin).is_file():
        return env_bin
    bundled = pathlib.Path(__file__).resolve().parent / "bin" / ("rustscrapling.exe" if os.name == "nt" else "rustscrapling")
    if bundled.is_file():
        return str(bundled)
    found = shutil.which("rustscrapling")
    if found:
        return found
    raise FileNotFoundError("rustscrapling binary not found; set RUSTSCRAPLING_BIN or install the platform wheel")


def main() -> int:
    binary = _find_binary()
    return subprocess.call([binary, *sys.argv[1:]])


if __name__ == "__main__":
    raise SystemExit(main())

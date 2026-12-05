import os
import pathlib
import shutil
import subprocess
import sys

# Set on the child so a PATH lookup that lands on another copy of this wrapper
# fails instead of re-launching wrappers forever.
_GUARD = "RUSTSCRAPLING_WRAPPER_ACTIVE"


def _is_self(candidate: str) -> bool:
    try:
        return pathlib.Path(candidate).resolve() == pathlib.Path(sys.argv[0]).resolve()
    except OSError:
        return False


def _find_binary() -> str:
    env_bin = os.environ.get("RUSTSCRAPLING_BIN")
    if env_bin and pathlib.Path(env_bin).is_file():
        return env_bin
    bundled = pathlib.Path(__file__).resolve().parent / "bin" / ("rustscrapling.exe" if os.name == "nt" else "rustscrapling")
    if bundled.is_file():
        return str(bundled)
    found = shutil.which("rustscrapling")
    # The console script this package installs is also called `rustscrapling`,
    # so PATH may return this wrapper itself.
    if found and not _is_self(found) and _GUARD not in os.environ:
        return found
    raise FileNotFoundError(
        "rustscrapling binary not found. Install via:\n"
        "  Linux/macOS: curl -fsSL https://raw.githubusercontent.com/iiinno/RustScrapling/main/scripts/install.sh | sh\n"
        "  Windows:     irm https://raw.githubusercontent.com/iiinno/RustScrapling/main/scripts/install.ps1 | iex\n"
        "Or set RUSTSCRAPLING_BIN=/path/to/rustscrapling."
    )


def main() -> int:
    try:
        binary = _find_binary()
    except FileNotFoundError as error:
        print(f"rustscrapling: {error}", file=sys.stderr)
        return 127
    env = dict(os.environ, **{_GUARD: "1"})
    argv = [binary, *sys.argv[1:]]
    if os.name != "nt":
        # Replace this process so signals and the exit status reach the binary directly.
        os.execve(binary, argv, env)
    return subprocess.call(argv, env=env)


if __name__ == "__main__":
    raise SystemExit(main())

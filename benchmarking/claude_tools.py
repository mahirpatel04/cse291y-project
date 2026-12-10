"""Replay of Claude Code tool calls inside a workspace. All paths are workspace-relative."""

import ctypes
import fcntl
import json
import os
import struct
import subprocess
from pathlib import Path


class ReplayError(Exception):
    pass


def read(ws: Path, file_path: str, offset: int | None = None, limit: int | None = None) -> str:
    lines = (ws / file_path).read_text().splitlines(keepends=True)
    start = (offset or 1) - 1
    end = None if limit is None else start + limit
    return "".join(lines[start:end])


def edit(ws: Path, file_path: str, old_string: str, new_string: str, replace_all: bool = False) -> None:
    path = ws / file_path
    text = path.read_text()
    count = text.count(old_string)
    match (count, replace_all):
        case (0, _):
            raise ReplayError(f"Edit {file_path}: old_string not found")
        case (n, False) if n > 1:
            raise ReplayError(f"Edit {file_path}: old_string matches {n} times")
        case _:
            path.write_text(text.replace(old_string, new_string))


def write(ws: Path, file_path: str, content: str) -> None:
    path = ws / file_path
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content)


def _rg(ws: Path, args: list[str]) -> str:
    proc = subprocess.run(["rg", *args], cwd=ws, capture_output=True, text=True)
    match proc.returncode:
        case 0:
            return proc.stdout
        case 1:
            return ""
        case code:
            raise ReplayError(f"rg {args}: exit {code}: {proc.stderr.strip()}")


def glob(ws: Path, pattern: str, path: str | None = None) -> list[str]:
    out = _rg(ws, ["--files", "--glob", pattern, *([path] if path else [])])
    return sorted(out.split())


GREP_MODES = {"files_with_matches": ["-l"], "content": [], "count": ["-c"]}


def grep(ws: Path, input: dict) -> str:
    args = list(GREP_MODES[input.get("output_mode", "files_with_matches")])
    args += [flag for flag in ("-i", "-n") if input.get(flag)]
    args += [arg for flag in ("-A", "-B", "-C") if flag in input for arg in (flag, str(input[flag]))]
    args += ["-U", "--multiline-dotall"] if input.get("multiline") else []
    args += ["--glob", input["glob"]] if input.get("glob") else []
    args += ["--type", input["type"]] if input.get("type") else []
    args += ["-e", input["pattern"]]
    args += [input["path"]] if input.get("path") else []
    return _rg(ws, args)


def shell(ws: Path, command: str, env: dict[str, str] | None = None, expect_ok: bool | None = True) -> None:
    env = {**os.environ, **(env or {}), "WS": str(ws)}
    # bash, like the Bash tool the commands were recorded from (they use bashisms such as <(...)).
    proc = subprocess.run(["bash", "-c", command], cwd=ws, env=env)
    if expect_ok is not None and (proc.returncode == 0) != expect_ok:
        expected = "success" if expect_ok else "failure, as recorded"
        raise ReplayError(f"{command!r} exited {proc.returncode}, expected {expected}")


def apply(ws: Path, step: dict, build: str, env: dict[str, str]) -> None:
    input = step.get("input", {})
    match step["tool"]:
        case "Read":
            read(ws, input["file_path"], input.get("offset"), input.get("limit"))
        case "Edit":
            edit(ws, input["file_path"], input["old_string"], input["new_string"], input.get("replace_all", False))
        case "Write":
            write(ws, input["file_path"], input["content"])
        case "Glob":
            glob(ws, input["pattern"], input.get("path"))
        case "Grep":
            grep(ws, input)
        case "build":
            shell(ws, build, env, step.get("ok", True))
        case "git" | "run" | "bash" | "cargo":
            shell(ws, step["command"], env, expect_ok=None)
        case tool:
            raise ReplayError(f"unknown tool {tool}")


FORK_REQUEST = struct.Struct("<Q256s")
TREES_FORK = (3 << 30) | (FORK_REQUEST.size << 16) | (ord("t") << 8) | 1


LIBC = ctypes.CDLL(None, use_errno=True)
STATS_REQUEST = struct.Struct("256s")
TREES_STATS = (1 << 30) | (STATS_REQUEST.size << 16) | (ord("t") << 8) | 2


def dump_stats(mount: Path, out: Path) -> dict:
    fd = os.open(mount, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.ioctl(fd, TREES_STATS, STATS_REQUEST.pack(str(out).encode()))
    finally:
        os.close(fd)
    return json.loads(out.read_text())


def fork(mount: Path, name: str, parent: int = 0) -> int:
    buf = bytearray(FORK_REQUEST.pack(parent, name.encode()))
    fd = os.open(mount, os.O_RDONLY | os.O_DIRECTORY)
    try:
        # With writeback caching, the kernel may still hold data treesfs hasn't seen.
        if LIBC.syncfs(fd) != 0:
            raise OSError(ctypes.get_errno(), "syncfs failed", str(mount))
        fcntl.ioctl(fd, TREES_FORK, buf)
    finally:
        os.close(fd)
    return struct.unpack_from("<Q", buf)[0]

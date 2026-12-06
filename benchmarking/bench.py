"""Benchmark harness: extract traces from Claude Code transcripts, replay them per arm, report."""

import argparse
import json
import multiprocessing
import os
import re
import signal
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path

from claude_tools import ReplayError, apply, dump_stats, fork, shell

FILE_TOOLS = {"Read", "Edit", "Write", "Glob", "Grep"}
GIT_READ = re.compile(r"\bgit\s+(?:status|diff|log)\b[^;&|]*")


def _relative(path: str, cwd: str) -> str | None:
    if SCRATCH.match(path):
        return SCRATCH.sub("/tmp/", path)
    match Path(path).is_absolute(), Path(path).is_relative_to(cwd):
        case (False, _):
            return path
        case (True, True):
            return str(Path(path).relative_to(cwd))
        case _:
            return None


WAIT_LOOP = re.compile(r"^\s*(?:until|while)\b[^\n]*\bsleep\b")
SCRATCH = re.compile(r"/(?:private/)?tmp/claude-[\w-]+/(?:[\w-]+/)*scratchpad/?")
TASK_OUTPUT = re.compile(r"/(?:private/)?tmp/claude-\S*/tasks/")
REFUSED = re.compile(r"Refusing to run|doesn't want to proceed|Permission to use \S+ (?:was|has been) denied")
FOREIGN = ("/Users/", "/home/")
RUNS = ("cargo run", "rust-analyzer analysis-stats", "target/debug/rust-analyzer")


def _rewrite(command: str, cwd: str, fixture: str | None) -> str:
    command = re.sub(rf"^cd {re.escape(cwd)}/? *&& *", "", command)
    command = command.replace(cwd, "$WS")
    if fixture:
        for variant in {fixture, fixture.replace(str(Path.home()), "~")}:
            command = command.replace(variant, "/work/fixture")
    return SCRATCH.sub("/tmp/", command)


def classify_bash(command: str, cwd: str, fixture: str | None = None) -> dict | None:
    command = _rewrite(command, cwd, fixture)
    if WAIT_LOOP.search(command) or TASK_OUTPUT.search(command) or any(p in command for p in FOREIGN):
        return None
    if any(run in command for run in RUNS):
        return {"tool": "run", "command": command}
    if "cargo build" in command or "cargo check" in command:
        return {"tool": "build"}
    if git := GIT_READ.search(command):
        return {"tool": "git", "command": git.group(0).strip()}
    if "cargo " in command:
        return {"tool": "cargo", "command": command}
    return {"tool": "bash", "command": command}


def _step(name: str, input: dict, cwd: str, failed: bool, fixture: str | None) -> dict | None:
    if name == "Bash":
        step = classify_bash(input["command"], cwd, fixture)
        if step is None:
            print(f"dropped Bash: {input['command']}", file=sys.stderr)
            return None
        return {**step, "ok": not failed}
    if name not in FILE_TOOLS or failed:
        return None
    input = dict(input)
    for key in ("file_path", "path"):
        if key in input:
            rel = _relative(input[key], cwd)
            if rel is None:
                return None
            input[key] = rel
    return {"tool": name, "input": input}


def extract_subagent(jsonl: Path, fixture: str | None = None) -> list[dict]:
    entries = [json.loads(line) for line in jsonl.read_text().splitlines() if line.strip()]
    cwd = next(e["cwd"] for e in entries if "cwd" in e)
    blocks = [
        block
        for e in entries
        if isinstance(content := e.get("message", {}).get("content"), list)
        for block in content
    ]
    errors = {
        b["tool_use_id"]: json.dumps(b.get("content"))
        for b in blocks
        if b.get("type") == "tool_result" and b.get("is_error")
    }
    failed = {tid for tid, text in errors.items() if not REFUSED.search(text)}
    refused = errors.keys() - failed
    uses = [b for b in {b["id"]: b for b in blocks if b.get("type") == "tool_use"}.values() if b["id"] not in refused]
    return [step for b in uses if (step := _step(b["name"], b["input"], cwd, b["id"] in failed, fixture))]


def extract(
    session_dir: Path, out: Path, build: str = "cargo build -p rust-analyzer", fixture: str | None = None
) -> None:
    files = sorted((session_dir / "subagents").glob("*.jsonl"))
    subagents = [{"name": f"agent-{i}", "steps": extract_subagent(f, fixture)} for i, f in enumerate(files, 1)]
    out.write_text(json.dumps({"build": build, "subagents": subagents}, indent=1))


ARMS = {
    "git": {"sccache": False, "fuse": False},
    "git-sccache": {"sccache": True, "fuse": False},
    # sccache refuses incremental compiles, so this is git with every crate cacheable.
    "git-sccache-noinc": {"sccache": True, "fuse": False, "env": {"CARGO_INCREMENTAL": "0"}},
    "fuse": {"sccache": True, "fuse": True},
}
WT = Path("/work/wt")
STORE = Path("/work/store")
MOUNT = Path("/mnt/trees")
SCCACHE = Path("/work/sccache")
TREESFS = ["treesfs"]
MOUNT_TIMEOUT = 30
FILE_OPS = FILE_TOOLS | {"git", "bash"}

_treesfs: subprocess.Popen | None = None


def du_bytes(path: Path) -> int:
    if not path.exists():
        return 0
    out = subprocess.run(["du", "-sk", str(path)], capture_output=True, text=True).stdout
    return int(out.split()[0]) * 1024


def store_bytes() -> int:
    return os.stat(STORE).st_blocks * 512


def mount() -> None:
    global _treesfs
    MOUNT.mkdir(parents=True, exist_ok=True)
    _treesfs = subprocess.Popen(
        [*TREESFS, str(STORE), str(MOUNT)], stderr=subprocess.PIPE, text=True, start_new_session=True
    )
    deadline = time.monotonic() + MOUNT_TIMEOUT
    while not os.path.ismount(MOUNT):
        if _treesfs.poll() is not None or time.monotonic() > deadline:
            try:
                os.killpg(_treesfs.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            _, err = _treesfs.communicate()
            raise ReplayError(f"treesfs did not mount {MOUNT}: {err.strip()}")
        time.sleep(0.05)


def unmount() -> None:
    global _treesfs
    if _treesfs is None:
        return
    subprocess.run(["fusermount3", "-u", str(MOUNT)])
    _treesfs.terminate()
    _treesfs.wait()
    _treesfs = None


def setup(arm: str, repo: Path, build: str, names: list[str] = ()) -> tuple[Path, dict[str, str]]:
    root = MOUNT if ARMS[arm]["fuse"] else repo
    workspaces = [root / name if ARMS[arm]["fuse"] else WT / name for name in names]
    env = {}
    if ARMS[arm]["sccache"]:
        env = {
            "RUSTC_WRAPPER": "sccache",
            "SCCACHE_DIR": str(SCCACHE),
            "SCCACHE_BASEDIRS": ":".join(map(str, [*workspaces, root])),
            **ARMS[arm].get("env", {}),
        }
    if not ARMS[arm]["fuse"]:
        shell(repo, build, env)
        return repo, env
    mount()
    subprocess.run(["cp", "-a", f"{repo}/.", f"{MOUNT}/"], check=True)
    shell(MOUNT, build, env)
    return MOUNT, env


def create_workspace(arm: str, root: Path, name: str) -> Path:
    if ARMS[arm]["fuse"]:
        fork(root, name)
        return root / name
    WT.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "-C", str(root), "worktree", "add", "-q", "-b", name, str(WT / name)], check=True)
    return WT / name


def run_subagent(arm: str, root: Path, sub: dict, build: str, env: dict, barrier, queue) -> None:
    try:
        barrier.wait()
        start = time.perf_counter()
        ws = create_workspace(arm, root, sub["name"])
        created = time.perf_counter()
        ops = []
        for step in sub["steps"]:
            t = time.perf_counter()
            apply(ws, step, build, env)
            ops.append({"tool": step["tool"], "s": time.perf_counter() - t})
        end = time.perf_counter()
        by_tool = lambda tool: [op["s"] for op in ops if op["tool"] == tool]
        queue.put({
            "name": sub["name"],
            "start": start,
            "end": end,
            "create_s": created - start,
            "edit_s": sum(op["s"] for op in ops if op["tool"] in FILE_OPS),
            "build_s": by_tool("build") + by_tool("cargo"),
            "run_s": by_tool("run"),
            "git_s": by_tool("git"),
            "total_s": end - start,
            "ops": ops,
        })
    except Exception as err:
        queue.put({"name": sub["name"], "error": f"{type(err).__name__}: {err}"})


def _cgroup(name: str) -> str | None:
    path = Path("/sys/fs/cgroup") / name
    return path.read_text().strip() if path.exists() else None


def _hide_forks(root: Path, names: list[str]) -> None:
    exclude = root / ".git" / "info" / "exclude"
    exclude.parent.mkdir(parents=True, exist_ok=True)
    with exclude.open("a") as f:
        f.writelines(f"/{name}/\n" for name in names)


def _anon_bytes() -> int:
    stat = _cgroup("memory.stat") or ""
    return next((int(line.split()[1]) for line in stat.splitlines() if line.startswith("anon ")), 0)


def _sample_peak(stop: threading.Event, peak: dict[str, int], disk: bool) -> None:
    while not stop.wait(2):
        peak["anon"] = max(peak["anon"], _anon_bytes())
        if disk:
            peak["disk"] = max(peak["disk"], du_bytes(WT))


def sccache_stats(env: dict, zero: bool = False) -> dict:
    """The sccache server's counters (hits, misses, uncacheable calls by reason); zero them after."""
    run = lambda *args: subprocess.run(["sccache", *args], env={**os.environ, **env}, capture_output=True, text=True, check=True)
    stats = json.loads(run("--show-stats", "--stats-format", "json").stdout)["stats"]
    if zero:
        run("--zero-stats")
    return stats


def replay(arm: str, trace: Path, out: Path, repo: Path = Path("/work/ra")) -> dict:
    spec = json.loads(trace.read_text())
    fuse, sccache = ARMS[arm]["fuse"], ARMS[arm]["sccache"]
    try:
        subs = spec["subagents"]
        setup_start = time.perf_counter()
        root, env = setup(arm, repo, spec["build"], [sub["name"] for sub in subs])
        setup_s = time.perf_counter() - setup_start
        if fuse:
            _hide_forks(root, [sub["name"] for sub in subs])
            ops_setup = dump_stats(root, Path("/tmp/treesfs-ops-setup.json"))
        sccache_setup = sccache_stats(env, zero=True) if sccache else None
        store_before = store_bytes() if fuse else 0
        sccache_before = du_bytes(SCCACHE)
        memory_peak_setup = _cgroup("memory.peak")
        stop, peak = threading.Event(), {"disk": 0, "anon": _anon_bytes()}
        sampler = threading.Thread(target=_sample_peak, args=(stop, peak, not fuse), daemon=True)
        barrier, queue = multiprocessing.Barrier(len(subs)), multiprocessing.Queue()
        procs = [
            multiprocessing.Process(target=run_subagent, args=(arm, root, sub, spec["build"], env, barrier, queue))
            for sub in subs
        ]
        for p in procs:
            p.start()
        sampler.start()
        results = [queue.get() for _ in procs]
        for p in procs:
            p.join()
        stop.set()
        sampler.join()
        ops_timed = dump_stats(root, Path("/tmp/treesfs-ops-timed.json")) if fuse else None
        sccache_timed = sccache_stats(env) if sccache else None
        errors = [f"{r['name']}: {r['error']}" for r in results if "error" in r]
        if errors:
            raise ReplayError("; ".join(errors))
        final = du_bytes(WT) if not fuse else None
        result = {
            "arm": arm,
            "trace": str(trace),
            "cpus": os.cpu_count(),
            "mem_bytes": os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES"),
            "cpu_max": _cgroup("cpu.max"),
            "memory_max": _cgroup("memory.max"),
            "setup_s": setup_s,
            "total_s": max(r["end"] for r in results) - min(r["start"] for r in results),
            "subagents": sorted(results, key=lambda r: r["name"]),
            "disk": {
                "workspaces_final": final,
                "workspaces_peak": None if fuse else max(peak["disk"], final),
                "store_growth": store_bytes() - store_before if fuse else None,
                "sccache_growth": du_bytes(SCCACHE) - sccache_before if sccache else None,
            },
            "treesfs_ops": {"setup": ops_setup, "timed": ops_timed} if fuse else None,
            "sccache_stats": {"setup": sccache_setup, "timed": sccache_timed} if sccache else None,
            "memory": {
                "anon_peak": max(peak["anon"], _anon_bytes()),
                "cgroup_peak_setup": None if memory_peak_setup is None else int(memory_peak_setup),
                "cgroup_peak": None if (end_peak := _cgroup("memory.peak")) is None else int(end_peak),
            },
        }
        out.write_text(json.dumps(result, indent=1))
        return result
    finally:
        unmount()


GB = 2**30


def _stat(values: list[float], digits: int = 1) -> str:
    if not values:
        return "–"
    return f"{statistics.median(values):.{digits}f} [{min(values):.{digits}f}–{max(values):.{digits}f}]"


def _per_sub(runs: list[dict], key: str) -> list[float]:
    return [v for r in runs for sub in r["subagents"] for v in (sub[key] if isinstance(sub[key], list) else [sub[key]])]


def _disk(r: dict, key: str) -> float | None:
    d = r["disk"]
    value = d["store_growth"] if d[key] is None else d[key]
    return None if value is None else value / GB


def _gb(rs: list[dict], get) -> str:
    return _stat([v / GB for r in rs if (v := get(r)) is not None], 2)


def summarize(results: Path) -> str:
    runs: dict[str, list[dict]] = {}
    for f in sorted(results.glob("*.json")):
        r = json.loads(f.read_text())
        runs.setdefault(r["arm"], []).append(r)
    arms = [a for a in ARMS if a in runs]
    limits = sorted({(r.get("cpu_max"), r.get("memory_max")) for rs in runs.values() for r in rs}, key=str)
    lines = [
        f"Limits (cpu.max, memory.max): {limits}",
        "",
        "Times in seconds (build/run/edit/create are per subagent), sizes in GB. Median [min–max].",
        "Disk is worktree size for git arms and store growth for fuse. Memory is the container's",
        "peak anonymous memory (RAM needed) and peak total including page cache.",
        "",
        "| arm | runs | setup (untimed root build) | total | build | run | edit | create | disk peak | disk final | sccache | mem peak | mem+cache peak |",
        "|---|---|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    for arm in arms:
        rs = runs[arm]
        cells = [
            _stat([r["setup_s"] for r in rs if "setup_s" in r]),
            _stat([r["total_s"] for r in rs]),
            *(_stat(_per_sub(rs, k)) for k in ("build_s", "run_s", "edit_s", "create_s")),
            _gb(rs, lambda r: None if (d := _disk(r, "workspaces_peak")) is None else d * GB),
            _gb(rs, lambda r: None if (d := _disk(r, "workspaces_final")) is None else d * GB),
            _gb(rs, lambda r: r["disk"]["sccache_growth"]),
            _gb(rs, lambda r: r.get("memory", {}).get("anon_peak")),
            _gb(rs, lambda r: r.get("memory", {}).get("cgroup_peak")),
        ]
        lines.append(f"| {arm} | {len(rs)} | " + " | ".join(cells) + " |")
    fuse_runs = [r for r in runs.get("fuse", []) if r.get("treesfs_ops")]
    if fuse_runs:
        lines += ["", "treesfs operations, timed phase (median over runs; times in seconds, summed over calls)", "",
                  "| op | calls | held | lock wait | held per call (µs) |", "|---|---|---|---|---|"]
        names = sorted({op for r in fuse_runs for op in r["treesfs_ops"]["timed"]},
                       key=lambda op: -statistics.median(r["treesfs_ops"]["timed"].get(op, {}).get("held_ns", 0) for r in fuse_runs))
        for op in names:
            get = lambda key: statistics.median(r["treesfs_ops"]["timed"].get(op, {}).get(key, 0) for r in fuse_runs)
            calls = get("calls")
            lines.append(f"| {op} | {calls:.0f} | {get('held_ns') / 1e9:.2f} | {get('wait_ns') / 1e9:.2f} | "
                         f"{get('held_ns') / 1e3 / calls if calls else 0:.1f} |")
    cached = [(arm, r) for arm, rs in runs.items() for r in rs if r.get("sccache_stats")]
    if cached:
        lines += ["", "sccache (per run; setup = untimed root build, timed = the subagents)", "",
                  "| arm | phase | compile requests | hits | misses | not cacheable (reasons) |", "|---|---|---|---|---|---|"]
        for arm, r in cached:
            for phase, st in r["sccache_stats"].items():
                reasons = ", ".join(f"{k}: {v}" for k, v in sorted(st["not_cached"].items(), key=lambda kv: -kv[1]))
                lines.append(f"| {arm} | {phase} | {st['compile_requests']} | {sum(st['cache_hits']['counts'].values())} | "
                             f"{sum(st['cache_misses']['counts'].values())} | {st['requests_not_cacheable']} ({reasons or '–'}) |")
    tools = sorted({op["tool"] for rs in runs.values() for r in rs for sub in r["subagents"] for op in sub["ops"]})
    lines += ["", "Median per-call latency (ms)", "", "| tool | " + " | ".join(arms) + " |", "|---|" + "---|" * len(arms)]
    for tool in tools:
        cells = []
        for arm in arms:
            ms = [op["s"] * 1000 for r in runs[arm] for sub in r["subagents"] for op in sub["ops"] if op["tool"] == tool]
            cells.append(f"{statistics.median(ms):.2f}" if ms else "–")
        lines.append(f"| {tool} | " + " | ".join(cells) + " |")
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("extract")
    p.add_argument("session_dir", type=Path)
    p.add_argument("out", type=Path)
    p.add_argument("--fixture", default=str(Path.home() / "ra-fixture"))
    p = sub.add_parser("replay")
    p.add_argument("--arm", choices=ARMS, required=True)
    p.add_argument("--trace", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--repo", type=Path, default=Path("/work/ra"))
    p = sub.add_parser("report")
    p.add_argument("results", type=Path, nargs="?", default=Path(__file__).parent / "results")
    args = parser.parse_args()
    match args.cmd:
        case "extract":
            extract(args.session_dir, args.out, fixture=args.fixture)
        case "replay":
            try:
                replay(args.arm, args.trace, args.out, args.repo)
            except ReplayError as err:
                sys.exit(f"replay failed: {err}")
        case "report":
            print(summarize(args.results))


if __name__ == "__main__":
    main()

"""Benchmark harness: extract traces from Claude Code transcripts, replay them per arm, report."""

import argparse
import json
import multiprocessing
import os
import re
import shutil
import signal
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path
from queue import Empty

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


# Waiting on a background build: replay builds synchronously, so these would only add idle time.
WAIT_LOOP = re.compile(r"^\s*(?:(?:until|while)\b[^\n]*\bsleep\b|sleep\b)")
SCRATCH = re.compile(r"/(?:private/)?tmp/claude-[\w-]+/(?:[\w-]+/)*scratchpad/?")
TASK_OUTPUT = re.compile(r"/(?:private/)?tmp/claude-\S*/tasks/")
REFUSED = re.compile(r"Refusing to run|doesn't want to proceed|Permission to use \S+ (?:was|has been) denied")
FOREIGN = ("/Users/", "/home/")

# How to read the shell commands.
#   BUILD:  the command replay runs for every build step (the recorded variants are just how it was invoked)
#   BUILDS: commands that count as a build      RUNS: commands that run what was built
#   TOOL:   commands that count as build time without being the canonical build (cargo test, cargo fmt…)
BUILD = "cargo build -p rust-analyzer"
BUILDS = ("cargo build", "cargo check")
RUNS = ("cargo run", "rust-analyzer analysis-stats", "target/debug/rust-analyzer")
TOOL = "cargo "


def _rewrite(command: str, cwd: str, fixture: str | None) -> str:
    command = re.sub(rf"^cd {re.escape(cwd)}/? *&& *", "", command)
    command = command.replace(cwd, "$WS")
    if fixture:
        for variant in {fixture, fixture.replace(str(Path.home()), "~")}:
            command = command.replace(variant, "/work/fixture")
    return SCRATCH.sub("/tmp/", command)


def classify_bash(command: str, cwd: str, fixture: str | None = None) -> dict | None:
    command = _rewrite(command, cwd, fixture)
    if WAIT_LOOP.search(command) or TASK_OUTPUT.search(command) or any(f in command for f in FOREIGN):
        return None
    if any(run in command for run in RUNS):
        return {"tool": "run", "command": command}
    if any(build in command for build in BUILDS):
        return {"tool": "build"}
    if git := GIT_READ.search(command):
        return {"tool": "git", "command": git.group(0).strip()}
    if TOOL in command:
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


def extract(session_dir: Path, out: Path, fixture: str | None = None) -> None:
    files = sorted((session_dir / "subagents").glob("*.jsonl"))
    subagents = [{"name": f"agent-{i}", "steps": extract_subagent(f, fixture)} for i, f in enumerate(files, 1)]
    spec = {"build": BUILD, "subagents": subagents}
    out.write_text(json.dumps(spec, indent=1))


def derive(trace: Path, out: Path, drop: list[str]) -> None:
    """A smaller-diff copy of a trace: the same steps minus every Edit/Write in the dropped crates."""
    spec = json.loads(trace.read_text())
    prefixes = [f"crates/{d}/" for d in drop]
    dropped = lambda step: step["tool"] in ("Edit", "Write") and step["input"]["file_path"].startswith(tuple(prefixes))
    for sub in spec["subagents"]:
        sub["steps"] = [step for step in sub["steps"] if not dropped(step)]
    out.write_text(json.dumps(spec, indent=1))


ARMS = {
    # The root is built, but target/ is gitignored, so each worktree starts with an empty one.
    "git": {"sccache": False, "fuse": False},
    # sccache refuses incremental compiles, so incremental is off to make every crate cacheable.
    "git-sccache": {"sccache": True, "fuse": False, "env": {"CARGO_INCREMENTAL": "0"}},
    # Forks inherit the root's target/, so sccache never gets a hit here.
    "fuse": {"sccache": False, "fuse": True},
    # The same with incremental compilation off, as in git-sccache: no incremental caches to write.
    "fuse-noinc": {"sccache": False, "fuse": True, "env": {"CARGO_INCREMENTAL": "0"}},
}
WT = Path("/work/wt")
STORE = Path("/work/store")
MOUNT = Path("/mnt/trees")
SCCACHE = Path("/work/sccache")
TREESFS = ["treesfs"]
MOUNT_TIMEOUT = 30
FILE_OPS = FILE_TOOLS | {"bash"}
RUSTC_COUNT = Path(__file__).resolve().parent / "rustc-count"
RUSTC_LOGS = Path("/tmp/rustc-count")


def rustc_log(phase: str) -> Path:
    """Where rustc-count logs one crate name per compile: one file for setup, one per subagent."""
    return RUSTC_LOGS / f"{phase}.log"


def rustc_calls(phase: str) -> int:
    log = rustc_log(phase)
    return len(log.read_text().splitlines()) if log.exists() else 0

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
    """Prepare the root, untimed: build it."""
    root = MOUNT if ARMS[arm]["fuse"] else repo
    workspaces = [root / name if ARMS[arm]["fuse"] else WT / name for name in names]
    env = {"RUSTC_WRAPPER": str(RUSTC_COUNT), "RUSTC_COUNT_LOG": str(rustc_log("setup")), **ARMS[arm].get("env", {})}
    if ARMS[arm]["sccache"]:
        env |= {
            "RUSTC_COUNT_INNER": "sccache",
            "SCCACHE_DIR": str(SCCACHE),
            "SCCACHE_BASEDIRS": ":".join(map(str, [*workspaces, root])),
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
        env = {**env, "RUSTC_COUNT_LOG": str(rustc_log(sub["name"]))}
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
            "rustc_calls": rustc_calls(sub["name"]),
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


def _cgroup_counters() -> dict[str, int]:
    """Container CPU (µs) and block I/O (bytes) counters; diff two of these to get one phase's usage.
    Flushes dirty pages first, so writes still in the page cache are counted in the phase that made them."""
    os.sync()
    cpu = dict(line.split() for line in (_cgroup("cpu.stat") or "").splitlines())
    io = {"rbytes": 0, "wbytes": 0}
    for line in (_cgroup("io.stat") or "").splitlines():
        for field in line.split()[1:]:
            key, _, value = field.partition("=")
            if key in io:
                io[key] += int(value)
    return {**{k: int(cpu[k]) for k in ("usage_usec", "user_usec", "system_usec") if k in cpu}, **io}


def _treesfs_usage() -> dict[str, float] | None:
    """CPU seconds and peak RSS of the treesfs daemon (FUSE overhead, apart from rustc's)."""
    if _treesfs is None:
        return None
    proc = Path(f"/proc/{_treesfs.pid}")
    fields = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    tick = os.sysconf("SC_CLK_TCK")
    hwm = next(line.split()[1] for line in (proc / "status").read_text().splitlines() if line.startswith("VmHWM:"))
    return {"user_s": int(fields[11]) / tick, "system_s": int(fields[12]) / tick, "rss_peak": int(hwm) * 1024}


def _delta(after: dict, before: dict) -> dict:
    return {k: after[k] - before[k] for k in after if k in before}


def _anon_bytes() -> int:
    stat = _cgroup("memory.stat") or ""
    return next((int(line.split()[1]) for line in stat.splitlines() if line.startswith("anon ")), 0)


def _sample_peak(stop: threading.Event, peak: dict[str, int]) -> None:
    while not stop.wait(2):
        peak["anon"] = max(peak["anon"], _anon_bytes())


def sccache_stats(env: dict, zero: bool = False) -> dict:
    """The sccache server's counters (hits, misses, uncacheable calls by reason); zero them after."""
    run = lambda *args: subprocess.run(["sccache", *args], env={**os.environ, **env}, capture_output=True, text=True, check=True)
    stats = json.loads(run("--show-stats", "--stats-format", "json").stdout)["stats"]
    if zero:
        run("--zero-stats")
    return stats


def _collect(procs: list, queue) -> list[dict]:
    """One result per subagent process; an error entry for any that exits without one."""
    results, pending = [], {p.name: p for p in procs}
    while len(results) < len(procs):
        try:
            result = queue.get(timeout=5)
            results.append(result)
            pending.pop(result["name"], None)
        except Empty:
            for name, p in list(pending.items()):
                if not p.is_alive() and queue.empty():
                    results.append({"name": name, "error": f"exited with code {p.exitcode} and no result"})
                    pending.pop(name)
    return results


def replay(arm: str, trace: Path, out: Path, repo: Path = Path("/work/ra")) -> dict:
    spec = json.loads(trace.read_text())
    fuse, sccache = ARMS[arm]["fuse"], ARMS[arm]["sccache"]
    try:
        subs = spec["subagents"]
        shutil.rmtree(RUSTC_LOGS, ignore_errors=True)
        RUSTC_LOGS.mkdir(parents=True)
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
        stop, peak = threading.Event(), {"anon": _anon_bytes()}
        sampler = threading.Thread(target=_sample_peak, args=(stop, peak), daemon=True)
        counters_before, treesfs_before = _cgroup_counters(), _treesfs_usage()
        barrier, queue = multiprocessing.Barrier(len(subs), timeout=600), multiprocessing.Queue()
        procs = [
            multiprocessing.Process(target=run_subagent, args=(arm, root, sub, spec["build"], env, barrier, queue), name=sub["name"])
            for sub in subs
        ]
        for p in procs:
            p.start()
        sampler.start()
        results = _collect(procs, queue)
        for p in procs:
            p.join()
        stop.set()
        sampler.join()
        counters_timed = _delta(_cgroup_counters(), counters_before)
        treesfs_after = _treesfs_usage()
        ops_timed = dump_stats(root, Path("/tmp/treesfs-ops-timed.json")) if fuse else None
        sccache_timed = sccache_stats(env) if sccache else None
        errors = [f"{r['name']}: {r['error']}" for r in results if "error" in r]
        if errors:
            raise ReplayError("; ".join(errors))
        final = du_bytes(WT) if not fuse else None
        result = {
            "arm": arm,
            "treesfs_block_size": int(os.environ.get("TREES_BLOCK_SIZE", 32768)) if fuse else None,
            "trace": str(trace),
            "cpus": os.cpu_count(),
            "mem_bytes": os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES"),
            "cpu_max": _cgroup("cpu.max"),
            "memory_max": _cgroup("memory.max"),
            "setup_s": setup_s,
            "total_s": max(r["end"] for r in results) - min(r["start"] for r in results),
            "subagents": sorted(results, key=lambda r: r["name"]),
            "rustc_calls": {"setup": rustc_calls("setup"), "timed": sum(r["rustc_calls"] for r in results)},
            "disk": {
                "workspaces_final": final,
                "store_growth": store_bytes() - store_before if fuse else None,
                "sccache_growth": du_bytes(SCCACHE) - sccache_before if sccache else None,
            },
            "treesfs_ops": {"setup": ops_setup, "timed": ops_timed} if fuse else None,
            "sccache_stats": {"setup": sccache_setup, "timed": sccache_timed} if sccache else None,
            "cgroup_timed": counters_timed,
            "treesfs_process": None if not fuse else {
                **_delta(treesfs_after, treesfs_before),
                "rss_peak": treesfs_after["rss_peak"],
            },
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
    values = lambda sub: sub.get(key, [])
    return [v for r in runs for sub in r["subagents"] for v in (values(sub) if isinstance(values(sub), list) else [values(sub)])]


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
        "Times in seconds (build/run/edit/git/create are per subagent), sizes in GB. Median [min–max].",
        "The rest cover the timed phase, all agents together: rustc is crates compiled (rustc-count",
        "wrapper); CPU is container CPU time; written is block I/O written; disk is worktree size",
        "for git arms and store growth for fuse; mem peak is peak anonymous memory (RAM needed).",
        "",
        "| arm | runs | setup (untimed root build) | total | build | run | edit | git | create | rustc | CPU (s) | written | disk | sccache | mem peak |",
        "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    for arm in arms:
        rs = runs[arm]
        cells = [
            _stat([r["setup_s"] for r in rs if "setup_s" in r]),
            _stat([r["total_s"] for r in rs]),
            *(_stat(_per_sub(rs, k)) for k in ("build_s", "run_s", "edit_s", "git_s", "create_s")),
            _stat([r["rustc_calls"]["timed"] for r in rs if "rustc_calls" in r], 0),
            _stat([r["cgroup_timed"]["usage_usec"] / 1e6 for r in rs if "usage_usec" in r.get("cgroup_timed", {})], 0),
            _gb(rs, lambda r: r.get("cgroup_timed", {}).get("wbytes")),
            _gb(rs, lambda r: None if (d := _disk(r, "workspaces_final")) is None else d * GB),
            _gb(rs, lambda r: r["disk"]["sccache_growth"]),
            _gb(rs, lambda r: r.get("memory", {}).get("anon_peak")),
        ]
        lines.append(f"| {arm} | {len(rs)} | " + " | ".join(cells) + " |")
    fuse_runs = [r for r in runs.get("fuse", []) if r.get("treesfs_ops")]
    daemon = [r["treesfs_process"] for r in fuse_runs if r.get("treesfs_process")]
    if daemon:
        lines += ["", f"treesfs daemon, timed phase: CPU {_stat([d['user_s'] + d['system_s'] for d in daemon])} s "
                      f"(system {_stat([d['system_s'] for d in daemon])} s), peak RSS {_stat([d['rss_peak'] / GB for d in daemon], 2)} GB"]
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
    p = sub.add_parser("derive")
    p.add_argument("trace", type=Path)
    p.add_argument("out", type=Path)
    p.add_argument("--drop", nargs="+", required=True, metavar="PATH",
                   help="crates (syntax) whose edits to remove")
    p = sub.add_parser("replay")
    p.add_argument("--arm", choices=ARMS, required=True)
    p.add_argument("--trace", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--repo", type=Path, default=Path("/work/ra"))
    p = sub.add_parser("report")
    p.add_argument("results", type=Path, nargs="?", default=Path(__file__).parent / "results" / "24g-32k")
    args = parser.parse_args()
    match args.cmd:
        case "extract":
            extract(args.session_dir, args.out, fixture=args.fixture)
        case "derive":
            derive(args.trace, args.out, args.drop)
        case "replay":
            try:
                replay(args.arm, args.trace, args.out, args.repo)
            except ReplayError as err:
                sys.exit(f"replay failed: {err}")
        case "report":
            report = summarize(args.results)
            (args.results / "report.txt").write_text(report + "\n")
            print(report)


if __name__ == "__main__":
    main()

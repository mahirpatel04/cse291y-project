"""Cross-trace charts: workspace creation, disk, rustc work, and treesfs op counters."""

import argparse
import json
import statistics
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt

from plot import ARMS, arm_label, pick, title, GRID, INK, MUTED, TRACE_NAMES, colors, disk, load, seconds, style

TRACES = list(TRACE_NAMES.items())
HELD, WAIT = "#257de0", "#f47230"


def traces(root: Path) -> list[tuple[str, str]]:
    """The traces with results under root, smallest first."""
    return [(t, name) for t, name in TRACES if any((root / t).glob("*.json"))]


# No figure titles or captions: those go in the paper. Panel titles name the trace.
# Arms added from other results roots (--add).
ADD: list[tuple[str, Path]] = []


def panels(root: Path, value, fmt, heading: str, xlabel: str, out: Path, arms=ARMS) -> None:
    present_traces = traces(root)
    fig, axes = plt.subplots(1, len(present_traces), figsize=(5.5 * len(present_traces), 4.8), sharey=True, squeeze=False)
    axes = axes[0]
    for ax, (trace, name) in zip(axes, present_traces):
        runs = load(root / trace)
        for arm, folder in ADD:
            runs[arm] = pick(load(folder / trace), arm)
        present = [a for a in arms if a in runs]
        values = [statistics.median(value(r) for r in runs[a]) for a in present]
        bars = ax.barh([arm_label(a, runs[a]) for a in present], values, color=colors(present), height=0.6)
        for bar, v in zip(bars, values):
            ax.text(bar.get_width(), bar.get_y() + bar.get_height() / 2, "  " + fmt(v),
                    va="center", ha="left", fontsize=10, color=INK)
        ax.set_xlim(0, max(values) * 1.35)
        ax.set_title(name, loc="left", fontsize=11, fontweight="bold", color=INK)
        style(ax, xlabel)
    axes[0].invert_yaxis()
    title(fig, heading)
    fig.tight_layout(rect=(0, 0, 1, 0.93))
    fig.savefig(out, dpi=160)
    plt.close(fig)


def size(gb: float) -> str:
    return f"{gb * 1024:.0f} MB" if gb < 1 else f"{gb:.2f} GB"


def ops_chart(root: Path, out: Path) -> None:
    trace, name = traces(root)[-1]
    runs = load(root / trace)["fuse"]
    median = lambda op, key: statistics.median(r["treesfs_ops"]["timed"].get(op, {}).get(key, 0) for r in runs)
    all_ops = {op for r in runs for op in r["treesfs_ops"]["timed"]}
    names = sorted(all_ops, key=lambda op: -(median(op, "held_ns") + median(op, "wait_ns")))[:10]
    held = [median(op, "held_ns") / 1e9 for op in names]
    wait = [median(op, "wait_ns") / 1e9 for op in names]
    calls = [median(op, "calls") for op in names]
    fmt = lambda v: f"{v * 1000:.1f} ms" if v < 1 else f"{v:.1f} s"
    fig, ax = plt.subplots(figsize=(11, 5.6))
    ys = range(len(names))
    ax.barh([y - 0.18 for y in ys], held, height=0.34, color=HELD, label="time holding the treesfs state lock (doing the work)")
    ax.barh([y + 0.18 for y in ys], wait, height=0.34, color=WAIT, label="time waiting to get the lock")
    longest = max(held + wait)
    for y, h, w, n in zip(ys, held, wait, calls):
        ax.text(h, y - 0.18, "  " + fmt(h), va="center", fontsize=9, color=INK)
        ax.text(w, y + 0.18, "  " + fmt(w), va="center", fontsize=9, color=INK)
        ax.text(longest * 1.32, y, f"{n:,.0f} calls", va="center", ha="right", fontsize=9, color=MUTED)
    ax.set_yticks(list(ys), names)
    ax.invert_yaxis()
    ax.set_xlim(0, longest * 1.33)
    style(ax, "Seconds, summed over all calls and FUSE threads during the agents' work")
    ax.legend(loc="upper center", bbox_to_anchor=(0.5, -0.12), ncol=2, frameon=False, fontsize=9, labelcolor=INK)
    title(fig, f"{name}: treesfs time per FUSE operation (top 10, {arm_label('fuse', runs).replace(chr(10), ', ')})")
    fig.tight_layout(rect=(0, 0, 1, 0.94))
    fig.savefig(out, dpi=160)
    plt.close(fig)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("root", type=Path, nargs="?", default=Path(__file__).resolve().parent.parent / "results" / "24g-32k")
    parser.add_argument("--add", action="append", default=[], metavar="ARM=ROOT",
                        help="also chart ARM from ROOT/<trace> (e.g. fuse-24g=results/24g-32k)")
    parser.add_argument("--out", type=Path, help="where to write the PNGs; default: the root")
    args = parser.parse_args()
    ADD.extend((a, Path(f)) for a, f in (spec.split("=", 1) for spec in args.add))
    plt.rcParams["font.family"] = "DejaVu Sans"
    root = args.root
    dest = args.out or root
    dest.mkdir(parents=True, exist_ok=True)
    out = {name: dest / f"{name}.png" for name in ("total", "build", "create", "disk", "rustc", "ops")}
    panels(root, lambda r: r["total_s"], seconds, "Total time for 3 agents working in parallel (lower is better)",
           "Seconds, first agent start to last agent finish", out["total"])
    panels(root, lambda r: statistics.median(b for s in r["subagents"] for b in s["build_s"]), seconds,
           "cargo build time per agent (lower is better)", "Seconds (median agent)", out["build"])
    panels(root, lambda r: statistics.median(s["create_s"] for s in r["subagents"]),
           lambda v: f"{v * 1000:.0f} ms", "Time to create one agent's workspace (lower is better)",
           "Seconds (median agent)", out["create"])
    panels(root, disk, size, "Disk used by the agents' workspaces (lower is better)",
           "GB (git: worktree size; treesfs: store file growth)", out["disk"])
    # Skip the rustc chart when no run recorded rustc calls.
    rust = any(load(root / t)[a][0].get("rustc_calls", {}).get("timed") for t, _ in traces(root) for a in load(root / t))
    if rust:
        panels(root, lambda r: r["rustc_calls"]["timed"], lambda v: f"{v:.0f}",
               "Crates the agents' builds compiled (all 3 agents)", "rustc invocations (sccache hits included)", out["rustc"])
    else:
        del out["rustc"]
    ops_chart(root, out["ops"])
    print("\n".join(map(str, out.values())))


if __name__ == "__main__":
    main()

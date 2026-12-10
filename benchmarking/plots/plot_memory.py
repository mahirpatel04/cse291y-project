"""The fuse arm under two configurations, side by side (median; whisker: fastest to slowest run).

    python3 plot_memory.py OLD NEW [--labels "9 GiB limit" "16 GiB limit"] [--out NEW/memory.png]

OLD and NEW are results folders (one subfolder per trace with fuse-*.json).
"""
import argparse
import json
import statistics as st
import sys
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt

from plot import ACCENT, title, GB, GRID, INK, MUTED, NEUTRAL, TRACE_NAMES, seconds, style

METRICS = [
    # key, panel title, value label, axis tick label
    ("total", "Total time, 3 agents in parallel", seconds, lambda v: f"{v:g} s"),
    ("build", "Build time per agent", seconds, lambda v: f"{v:g} s"),
    ("read_us", "treesfs time per FUSE read request", lambda v: f"{v / 1000:.2f} ms" if v >= 1000 else f"{v:.0f} µs",
     lambda v: f"{v / 1000:g} ms"),
    ("disk_read", "Read from disk during the agents' work", lambda v: f"{v:.2f} GB", lambda v: f"{v:g} GB"),
]


def measures(path: Path) -> dict[str, float]:
    r = json.loads(path.read_text())
    read = r["treesfs_ops"]["timed"]["read"]
    return {
        "total": r["total_s"],
        "build": st.median(b for s in r["subagents"] for b in s["build_s"]),
        "read_us": read["held_ns"] / read["calls"] / 1e3,
        "disk_read": r["cgroup_timed"]["rbytes"] / GB,
    }


def pct(new: float, old: float) -> str:
    p = round(100 * (new - old) / old)
    return f"{p:+d}%" if p else "0%"


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("old", type=Path, nargs="?", default=Path(__file__).resolve().parent.parent / "results" / "9g-4k")
    parser.add_argument("new", type=Path, nargs="?", default=Path(__file__).resolve().parent.parent / "results" / "16g-4k")
    parser.add_argument("--labels", nargs=2, default=["9 GiB limit", "16 GiB limit"])
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    runs = lambda root, t: [measures(p) for p in sorted((root / t).glob("fuse-*.json"))]
    traces = [t for t in TRACE_NAMES if runs(args.old, t) and runs(args.new, t)]
    small = {t: runs(args.old, t) for t in traces}
    large = {t: runs(args.new, t) for t in traces}

    plt.rcParams["font.family"] = "DejaVu Sans"
    fig, axes = plt.subplots(2, 2, figsize=(13, 7.6))
    for ax, (key, name, fmt, tick) in zip(axes.flat, METRICS):
        style(ax, "")
        top = 0
        for i, t in enumerate(traces):
            before, after = [m[key] for m in small[t]], [m[key] for m in large[t]]
            mid, new = st.median(before), st.median(after)
            y = (len(traces) - 1 - i) * 3
            ax.barh(y + 0.5, mid, height=0.9, color=NEUTRAL)
            ax.barh(y - 0.5, new, height=0.9, color=ACCENT)
            for vals, yy in ((before, y + 0.5), (after, y - 0.5)):
                if len(vals) > 1:
                    ax.plot([min(vals), max(vals)], [yy] * 2, color=INK, linewidth=1)
            ax.text(max(max(before), mid), y + 0.5, "  " + fmt(mid), va="center", fontsize=9.5, color=INK)
            ax.text(max(max(after), new), y - 0.5, f"  {fmt(new)}   {pct(new, mid)}", va="center",
                    fontsize=9.5, color=INK, fontweight="bold")
            top = max(top, max(before), max(after))
        ax.set_yticks([(len(traces) - 1 - i) * 3 for i in range(len(traces))], [TRACE_NAMES[t] for t in traces])
        ax.set_xlim(0, top * 1.45)
        ax.set_title(name, loc="left", fontsize=11, fontweight="bold", color=INK)
        ax.xaxis.set_major_formatter(matplotlib.ticker.FuncFormatter(lambda v, _, f=tick: f(v) if v else "0"))

    title(fig, f"treesfs fork: {args.labels[0]} vs {args.labels[1]} (median per trace; lower is better)")
    handles = [plt.Rectangle((0, 0), 1, 1, color=c) for c in (NEUTRAL, ACCENT)]
    fig.legend(handles, args.labels, loc="lower center", ncol=2, frameon=False,
               fontsize=10, labelcolor=INK)
    fig.tight_layout(rect=(0, 0.05, 1, 0.95), h_pad=2.5, w_pad=3)
    out = args.out or args.new / "memory.png"
    fig.savefig(out, dpi=130, facecolor="white")
    print(out)


if __name__ == "__main__":
    main()

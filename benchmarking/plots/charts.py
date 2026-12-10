"""The paper's charts, written to charts/.

    python3 benchmarking/plots/charts.py

Comparison charts: git worktree, git worktree + sccache and treesfs fork, all at 24 GiB RAM and
8 CPUs (results/24g-32k/; treesfs is the fuse-noinc arm). Evolution charts (evolution_*.png): the
treesfs fork arm across the configurations it was run in. Every value is the median of 3 runs.
"""

import json
import statistics as st
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt

from plot import ACCENT, GB, GRID, INK, MUTED, NEUTRAL, PHASES, TRACE_NAMES, phases, seconds, style

BENCH = Path(__file__).resolve().parent.parent
OUT = BENCH / "charts"
RESULTS = BENCH / "results"
FINAL = RESULTS / "24g-32k"
TRACES = list(TRACE_NAMES)

# (label, folder, arm) in chart order, top to bottom.
ARMS = [
    ("git worktree", FINAL, "git"),
    ("git worktree + sccache", FINAL, "git-sccache"),
    ("treesfs fork", FINAL, "fuse-noinc"),
]
VERSIONS = [
    ("4 KB blocks, 9 GiB RAM", RESULTS / "9g-4k", "fuse"),
    ("4 KB blocks, 16 GiB RAM", RESULTS / "16g-4k", "fuse"),
    ("32 KB blocks, 24 GiB RAM", FINAL, "fuse"),
    ("32 KB blocks, 24 GiB RAM,\nincremental off", FINAL, "fuse-noinc"),
]
# One hue, light to dark: later configurations are darker.
VERSION_COLORS = ["#c3d9f3", "#86b4e8", "#4a8fdc", "#1c5fb0"]


def runs(folder: Path, trace: str, arm: str) -> list[dict]:
    return [json.loads(p.read_text()) for p in sorted((folder / trace).glob(f"{arm}-[0-9]*.json"))
            if json.loads(p.read_text())["arm"] == arm]


def median(rs: list[dict], value) -> float:
    return st.median(value(r) for r in rs)


def per_agent(key):
    return lambda r: st.median(v for s in r["subagents"] for v in (s[key] if isinstance(s[key], list) else [s[key]]))


def read_us(r: dict) -> float:
    read = r["treesfs_ops"]["timed"]["read"]
    return read["held_ns"] / read["calls"] / 1e3


def disk_gb(r: dict) -> float:
    d = r["disk"]
    return (d["store_growth"] if d["workspaces_final"] is None else d["workspaces_final"]) / GB


def size(gb: float) -> str:
    return f"{gb * 1024:.0f} MB" if gb < 1 else f"{gb:.1f} GB"


def micro(us: float) -> str:
    return f"{us / 1000:.2f} ms" if us >= 1000 else f"{us:.0f} µs"


def bars(name: str, title: str, xlabel: str, value, fmt, series, colors) -> None:
    """One panel per trace, one horizontal bar per series."""
    height = 0.75 * len(series) + 1.9
    fig, axes = plt.subplots(1, len(TRACES), figsize=(5.2 * len(TRACES), height), sharey=True)
    for ax, trace in zip(axes, TRACES):
        values = [median(runs(folder, trace, arm), value) for _, folder, arm in series]
        ys = range(len(series))
        ax.barh(ys, values, color=colors, height=0.62)
        for y, v in zip(ys, values):
            ax.text(v, y, "  " + fmt(v), va="center", ha="left", fontsize=10, color=INK)
        ax.set_yticks(list(ys), [label for label, _, _ in series])
        ax.set_xlim(0, max(values) * 1.32)
        ax.set_title(TRACE_NAMES[trace], loc="left", fontsize=11, fontweight="bold", color=INK)
        style(ax, xlabel)
    axes[0].invert_yaxis()
    fig.suptitle(title, x=0.01, y=1 - 0.05 / height, ha="left", va="top", fontsize=12, fontweight="bold", color=INK)
    fig.tight_layout(rect=(0, 0, 1, 1 - 0.3 / height))
    fig.savefig(OUT / f"{name}.png", dpi=180, facecolor="white")
    plt.close(fig)


def breakdown(trace: str) -> None:
    """Each arm's median agent, split into the phases of its work."""
    medians = [{key: median(runs(folder, trace, arm), lambda r, k=key: st.median(phases(s)[k] for s in r["subagents"]))
                for key, _, _ in PHASES} for _, folder, arm in ARMS]
    longest = max(sum(m.values()) for m in medians)
    # Phases too short to see (under 1% of the longest bar) stay in the totals but not the legend.
    shown = [ph for ph in PHASES if any(m[ph[0]] >= longest * 0.01 for m in medians)]
    fig, ax = plt.subplots(figsize=(11, 3.9))
    left = [0.0] * len(ARMS)
    ys = range(len(ARMS))
    for key, name, color in shown:
        widths = [m[key] for m in medians]
        ax.barh(ys, widths, left=left, color=color, height=0.62, label=name, edgecolor="white", linewidth=1.5)
        for y, l, w in zip(ys, left, widths):
            if w >= longest * 0.06:
                ax.text(l + w / 2, y, f"{w:.0f}", ha="center", va="center", fontsize=9.5, color=INK)
        left = [l + w for l, w in zip(left, widths)]
    hidden = [key for key, _, _ in PHASES if key not in {k for k, _, _ in shown}]
    left = [l + sum(m[k] for k in hidden) for l, m in zip(left, medians)]
    for y, total in zip(ys, left):
        ax.text(total, y, "  " + seconds(total), va="center", ha="left", fontsize=10, fontweight="bold", color=INK)
    ax.set_yticks(list(ys), [label for label, _, _ in ARMS])
    ax.invert_yaxis()
    ax.set_xlim(0, longest * 1.13)
    style(ax, "Seconds per agent (median agent)")
    ax.legend(loc="upper center", bbox_to_anchor=(0.45, -0.22), ncol=len(shown), frameon=False, fontsize=9.5, labelcolor=INK)
    fig.suptitle(f"{TRACE_NAMES[trace]}: time per agent, by phase", x=0.01, y=0.985, ha="left", va="top",
                 fontsize=12, fontweight="bold", color=INK)
    fig.tight_layout(rect=(0, 0, 1, 0.95))
    fig.savefig(OUT / f"breakdown_{trace}.png", dpi=180, facecolor="white")
    plt.close(fig)


def main() -> None:
    OUT.mkdir(exist_ok=True)
    plt.rcParams["font.family"] = "DejaVu Sans"
    arm_colors = [NEUTRAL, NEUTRAL, ACCENT]
    compare = [
        ("total_time", "Total time, 3 agents in parallel", "Seconds (lower is better)",
         lambda r: r["total_s"], seconds),
        ("build_time", "cargo build time per agent", "Seconds (lower is better)",
         per_agent("build_s"), seconds),
        ("create_time", "Time to create an agent's workspace", "Seconds (lower is better)",
         per_agent("create_s"), lambda v: f"{v * 1000:.0f} ms"),
        ("crates_compiled", "Crates compiled by the 3 agents' builds", "rustc invocations",
         lambda r: r["rustc_calls"]["timed"], lambda v: f"{v:.0f}"),
        ("data_written", "Data written by the 3 agents", "GB written to disk (lower is better)",
         lambda r: r["cgroup_timed"]["wbytes"] / GB, size),
        ("disk_used", "Disk used by the 3 agents' workspaces", "GB (lower is better)", disk_gb, size),
        ("peak_memory", "Peak memory", "GB of anonymous memory, excluding page cache",
         lambda r: r["memory"]["anon_peak"] / GB, size),
    ]
    for name, title, xlabel, value, fmt in compare:
        bars(name, title, xlabel, value, fmt, ARMS, arm_colors)
    for trace in TRACES:
        breakdown(trace)

    evolution = [
        ("evolution_total_time", "treesfs fork: total time, 3 agents in parallel", "Seconds (lower is better)",
         lambda r: r["total_s"], seconds),
        ("evolution_build_time", "treesfs fork: cargo build time per agent", "Seconds (lower is better)",
         per_agent("build_s"), seconds),
        ("evolution_read_time", "treesfs fork: time to serve one read request", "Microseconds per request (lower is better)",
         read_us, micro),
        ("evolution_disk_read", "treesfs fork: data read from disk by the 3 agents", "GB (lower is better)",
         lambda r: r["cgroup_timed"]["rbytes"] / GB, size),
        ("evolution_disk_used", "treesfs fork: disk used by the 3 agents' workspaces", "GB (lower is better)",
         disk_gb, size),
        ("evolution_data_written", "treesfs fork: data written by the 3 agents", "GB (lower is better)",
         lambda r: r["cgroup_timed"]["wbytes"] / GB, size),
    ]
    for name, title, xlabel, value, fmt in evolution:
        bars(name, title, xlabel, value, fmt, VERSIONS, VERSION_COLORS)
    print("\n".join(sorted(str(p) for p in OUT.glob("*.png"))))


if __name__ == "__main__":
    main()

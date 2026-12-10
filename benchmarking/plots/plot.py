"""Charts for one results directory (one trace): writes PNGs next to the JSON results."""

import argparse
import json
import statistics
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt

ARMS = ["git", "git-sccache", "fuse", "fuse-16g", "fuse-24g", "fuse-noinc"]
# fuse-16g / fuse-24g are fuse runs from another folder, added with --add.
ARM_NAMES = {"git": "git worktree", "git-sccache": "git worktree + sccache", "fuse": "treesfs fork"}
PHASES = [
    ("create", "Create workspace (worktree add / fork)", "#257de0"),
    ("files", "File tools + shell (Read, Edit, Grep, ...)", "#f47230"),
    ("git", "git status / diff / log", "#00b894"),
    ("build", "cargo build", "#f2a600"),
    ("run", "Run rust-analyzer (analysis-stats)", "#ee7fac"),
]
TRACE_NAMES = {"minimal": "Minimal edits", "minor": "Minor edits", "major": "Major edits"}
FILE_STEPS = {"Read", "Edit", "Write", "Glob", "Grep", "bash"}
BUILD_STEPS = {"build", "cargo"}
INK, MUTED, GRID = "#191919", "#666666", "#e5e5e5"
ACCENT, NEUTRAL = "#257de0", "#a3a3a3"
GB = 2**30


def load(results: Path) -> dict[str, list[dict]]:
    runs: dict[str, list[dict]] = {}
    for f in sorted(results.glob("*.json")):
        r = json.loads(f.read_text())
        runs.setdefault(r["arm"], []).append(r)
    return runs


def pick(runs: dict[str, list[dict]], arm: str) -> list[dict]:
    """An arm added from another folder: its own runs if the folder has that arm (fuse-noinc),
    otherwise the fuse runs, with the suffix only naming the condition (fuse-24g)."""
    return runs.get(arm) or runs.get(arm.rsplit("-", 1)[0], [])


def phases(sub: dict) -> dict[str, float]:
    total = lambda kinds: sum(op["s"] for op in sub["ops"] if op["tool"] in kinds)
    return {"create": sub["create_s"], "files": total(FILE_STEPS), "git": total({"git"}), "build": total(BUILD_STEPS), "run": total({"run"})}


def arm_label(arm: str, rs: list[dict]) -> str:
    """The arm's name, then the conditions it ran under, read from its own results."""
    name = ARM_NAMES[arm.split("-")[0] if arm.startswith("fuse") else arm]
    detail = f"{int(rs[0]['memory_max']) / GB:.0f} GiB RAM"
    if arm.startswith("fuse"):
        detail += f", {rs[0].get('treesfs_block_size') or 4096:,} B blocks".replace("4,096 B", "4 KB").replace("32,768 B", "32 KB")
    if arm == "fuse-noinc":
        detail += ",\nincremental off"
    return f"{name}\n{detail}"


def title(fig, text: str) -> None:
    fig.suptitle(text, x=0.01, y=0.98, ha="left", fontsize=12, fontweight="bold", color=INK)


def style(ax, xlabel: str) -> None:
    ax.spines[["top", "right", "left"]].set_visible(False)
    ax.spines["bottom"].set_color(GRID)
    ax.tick_params(colors=MUTED, length=0)
    ax.tick_params(axis="y", colors=INK, labelsize=10)
    ax.xaxis.grid(True, color=GRID, linewidth=0.8)
    ax.set_axisbelow(True)
    ax.set_xlabel(xlabel, color=MUTED)


def bar_labels(ax, bars, values, fmt) -> None:
    for bar, v in zip(bars, values):
        ax.text(bar.get_width(), bar.get_y() + bar.get_height() / 2, "  " + fmt(v),
                va="center", ha="left", fontsize=10, color=INK)


def seconds(v: float) -> str:
    """One format for every time label: 2 decimals under 10 s, 1 under 100 s, whole seconds above."""
    return f"{v:.2f} s" if v < 10 else f"{v:.1f} s" if v < 100 else f"{v:.0f} s"


def colors(arms):
    return [ACCENT if arm.startswith("fuse") else NEUTRAL for arm in arms]


def wall_time(runs, arms, trace, out: Path) -> None:
    values = [statistics.median(r["total_s"] for r in runs[a]) for a in arms]
    fig, ax = plt.subplots(figsize=(9, 4.4))
    bars = ax.barh([arm_label(a, runs[a]) for a in arms], values, color=colors(arms), height=0.6)
    bar_labels(ax, bars, values, seconds)
    ax.invert_yaxis()
    ax.set_xlim(0, max(values) * 1.18)
    style(ax, "Seconds from first agent start to last agent finish (lower is better)")
    title(fig, f"{trace}: total time for 3 agents working in parallel")
    fig.tight_layout(rect=(0, 0, 1, 0.94))
    fig.savefig(out, dpi=160)
    plt.close(fig)


def breakdown(runs, arms, trace, out: Path) -> None:
    medians = {a: {key: statistics.median(phases(s)[key] for r in runs[a] for s in r["subagents"])
                   for key, _, _ in PHASES} for a in arms}
    labels = [arm_label(a, runs[a]) for a in arms]
    fig, ax = plt.subplots(figsize=(11, 5.2))
    left = [0.0] * len(arms)
    longest = max(sum(medians[a].values()) for a in arms)
    # Only phases this trace has.
    shown = [ph for ph in PHASES if any(medians[a][ph[0]] for a in arms)]
    for key, name, color in shown:
        widths = [medians[a][key] for a in arms]
        ax.barh(labels, widths, left=left, color=color, height=0.6, label=name, edgecolor="white", linewidth=1.5)
        for i, w in enumerate(widths):
            if w >= longest * 0.06:
                ax.text(left[i] + w / 2, i, seconds(w).removesuffix(" s"), ha="center", va="center", fontsize=9, color=INK)
        left = [l + w for l, w in zip(left, widths)]
    for i, total in enumerate(left):
        ax.text(total, i, "  " + seconds(total), va="center", ha="left", fontsize=10, fontweight="bold", color=INK)
    ax.invert_yaxis()
    ax.set_xlim(0, longest * 1.15)
    style(ax, "Seconds per agent, by phase (median agent; numbers inside bars are seconds)")
    ax.legend(loc="upper center", bbox_to_anchor=(0.45, -0.17), ncol=3, frameon=False, fontsize=9, labelcolor=INK)
    title(fig, f"{trace}: where each agent's time goes")
    fig.tight_layout(rect=(0, 0, 1, 0.94))
    fig.savefig(out, dpi=160)
    plt.close(fig)


def disk(r: dict) -> float:
    d = r["disk"]
    return (d["store_growth"] if d["workspaces_final"] is None else d["workspaces_final"]) / GB


def resources(runs, arms, trace, out: Path) -> None:
    panels = [
        ("Disk used by the agents' workspaces", "GB (git: worktree size; treesfs: store file growth)",
         [statistics.median(disk(r) for r in runs[a]) for a in arms]),
        ("Peak memory", "GB (anonymous memory, excluding page cache)",
         [statistics.median(r["memory"]["anon_peak"] / GB for r in runs[a]) for a in arms]),
    ]
    fig, axes = plt.subplots(1, 2, figsize=(13, 4.8), sharey=True)
    for ax, (name, xlabel, values) in zip(axes, panels):
        bars = ax.barh([arm_label(a, runs[a]) for a in arms], values, color=colors(arms), height=0.6)
        bar_labels(ax, bars, values, lambda v: f"{v * 1024:.0f} MB" if v < 1 else f"{v:.2f} GB")
        ax.set_xlim(0, max(values) * 1.3)
        ax.set_title(name, loc="left", fontsize=11, fontweight="bold", color=INK)
        style(ax, xlabel)
    axes[0].invert_yaxis()
    title(fig, f"{trace}: disk and memory (lower is better)")
    fig.tight_layout(rect=(0, 0, 1, 0.93))
    fig.savefig(out, dpi=160)
    plt.close(fig)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("results", type=Path)
    parser.add_argument("--add", action="append", default=[], metavar="ARM=DIR",
                        help="also chart the runs in DIR, as arm ARM (e.g. fuse-16g=results/16g-4k/minor)")
    parser.add_argument("--out", type=Path, help="where to write the PNGs; default: the results directory")
    args = parser.parse_args()
    runs = load(args.results)
    for spec in args.add:
        arm, folder = spec.split("=", 1)
        # fuse-16g takes the fuse runs from DIR; the suffix only names the condition.
        runs[arm] = pick(load(Path(folder)), arm)
    arms = [a for a in ARMS if a in runs]
    out = args.out or args.results
    out.mkdir(parents=True, exist_ok=True)
    plt.rcParams["font.family"] = "DejaVu Sans"
    trace = TRACE_NAMES.get(args.results.name, args.results.name)
    wall_time(runs, arms, trace, out / "wall_time.png")
    breakdown(runs, arms, trace, out / "breakdown.png")
    resources(runs, arms, trace, out / "resources.png")
    print("\n".join(str(out / f) for f in ("wall_time.png", "breakdown.png", "resources.png")))


if __name__ == "__main__":
    main()

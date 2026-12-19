#!/usr/bin/env python3
"""Render Figures 2–4 from the same primary runs as the numerical tables."""

from __future__ import annotations

import json
from bisect import bisect_right
from pathlib import Path

import matplotlib as mpl
import matplotlib.pyplot as plt
from matplotlib.lines import Line2D
from matplotlib.patches import Patch

from cor_data import DATA, OPEN_METHODS, gap, interval

RESULTS = json.loads(DATA.read_text())
CUTOFF = 2400
TIME_TICKS = [60, 120, 300, 600, 1200, CUTOFF]
INK, GRAY, GRID = "#161616", "#505050", "#E1E1E1"
ACCENT = "#151515"
COLORS = {"INC-Bin": "#343434", "INC-Coarse": "#676767", "INC-Mod": ACCENT}


def extract_time_trace(run):
    """Use measured RC2 and query durations, excluding inter-query overhead."""
    w = run["warmup"]
    ts, lbs, ubs = [w["seconds"]], [w["lb"]], [w["ub"]]
    for query in run["trace"]:
        lb, ub = lbs[-1], ubs[-1]
        if query["outcome"] == "sat":
            ub = query["cost"]
        elif query["outcome"] == "unsat":
            lb = query["target"] + 1
        elif query["outcome"] != "unknown":
            raise ValueError(query["outcome"])
        assert query["seconds"] >= 0 and lbs[-1] <= lb <= ub <= ubs[-1]
        ts.append(ts[-1] + query["seconds"])
        lbs.append(lb)
        ubs.append(ub)
    assert [lbs[-1], ubs[-1]] == [run["lb"], run["ub"]]
    assert (lbs[-1] == ubs[-1]) == run["proven"]
    return ts, lbs, ubs


def setup_serif_style():
    mpl.rcParams.update({
        "text.usetex": True, "text.latex.preamble": r"\usepackage[T1]{fontenc}",
        "font.family": "serif", "font.serif": ["Computer Modern Roman"],
        "font.size": 9, "axes.labelsize": 9, "axes.titlesize": 10,
        "xtick.labelsize": 8, "ytick.labelsize": 8, "legend.fontsize": 8.5,
        "text.color": INK, "axes.labelcolor": INK, "axes.edgecolor": GRAY,
        "xtick.color": INK, "ytick.color": INK, "axes.linewidth": .65,
        "axes.spines.top": False, "axes.spines.right": False,
        "axes.axisbelow": True, "legend.frameon": False,
        "xtick.major.width": .6, "ytick.major.width": .6,
        "xtick.major.size": 2.5, "ytick.major.size": 2.5,
        "grid.color": GRID, "grid.linewidth": .5, "pdf.fonttype": 42, "svg.fonttype": "none",
    })


def time_axis(ax):
    assert min(TIME_TICKS) > 0
    ax.set_xscale("log")
    ax.set_xlim(55, 2570)
    ax.set_xticks(TIME_TICKS, [f"{t:,}" for t in TIME_TICKS])
    ax.minorticks_off()


def panel(ax, letter, title):
    ax.text(0, 1.06, r"\textbf{(" + letter + r")}\enspace " + title,
            transform=ax.transAxes, ha="left", va="baseline", fontsize=10)


def legend(fig, handles):
    fig.legend(handles=handles, loc="upper center", bbox_to_anchor=(.5, .997),
               ncols=len(handles), handlelength=2.2, columnspacing=1.6,
               handletextpad=.55, borderaxespad=0)


def save(fig, filename):
    fig.savefig(filename, facecolor="white")
    plt.close(fig)
    print("Wrote", filename.name)


def solved_times(method, objective):
    return sorted(r["seconds"] for r in RESULTS["runs"][method].values()
                  if r["proven"] and (objective is None or r["objective"] == objective))


def plot_figure2_survival(out_dir):
    """Start at 60 s, counting every case solved on or before that instant."""
    styles = {
        "INC-Bin": dict(ls=(0, (1.2, 1.6)), lw=1.5),
        "INC-Coarse": dict(ls=(0, (4, 2)), lw=1.5),
        "INC-Mod": dict(ls="-", lw=1.9),
    }
    ref = dict(color="#828282", ls=(0, (3, 2, 1, 2)), lw=.85)
    fig, axes = plt.subplots(1, 2, figsize=(6.5, 2.67))
    fig.subplots_adjust(left=.09, right=.951, bottom=.18, top=.775, wspace=.27)
    legend(fig, [Line2D([], [], color=COLORS[m], label=m, **s) for m, s in styles.items()]
           + [Line2D([], [], label=r"MIP totals at 2,400\,s", **ref)])
    mip = RESULTS["coverage"][str(CUTOFF)]
    for ax, letter, title, obj, ticks, milestone in [
        (axes[0], "a", "All 216 cases", None, range(200, 217, 2), 300),
        (axes[1], "b", "Linear delay (72 cases)", "cont", range(60, 73, 2), 600),
    ]:
        time_axis(ax)
        panel(ax, letter, title)
        ax.set_yticks(ticks)
        ax.set_ylim(ticks[0]-.4, ticks[-1]+.15)
        levels = {mip[m]["proven"] if obj is None else mip[m]["coverage"][obj]
                  for m in ("BigM-CPLEX", "BigM-Gurobi")}
        for value in sorted(levels):
            ax.hlines(value, 60, CUTOFF, **ref)
        endpoints = {}
        for method, style in styles.items():
            ts = solved_times(method, obj)
            start, end = bisect_right(ts, 60), bisect_right(ts, CUTOFF)
            assert end == len(ts)
            ax.step([60, *ts[start:end], CUTOFF], [start, *range(start+1, end+1), end],
                    where="post", color=COLORS[method], **style)
            endpoints.setdefault(end, []).append(method)
            if method == "INC-Mod":
                count = bisect_right(ts, milestone)
                ax.plot(milestone, count, "o", color=ACCENT, ms=4.5)
                ax.annotate(rf"{count} by {milestone}\,s", (milestone, count),
                            xytext=(0, 8), textcoords="offset points", color=ACCENT,
                            va="bottom", ha="center", fontsize=8.5)
        for count, methods in endpoints.items():
            color = COLORS[methods[0]] if len(methods) == 1 else INK
            ax.text(1.01, count, str(count), transform=ax.get_yaxis_transform(),
                    va="center", ha="left", fontsize=8.5, color=color)
    axes[0].set_ylabel("Cases solved")
    fig.supxlabel("Elapsed time (s, log scale)", y=.012, fontsize=9)
    save(fig, out_dir/"fig_survival.pdf")


def plot_figure3_convergence(out_dir):
    """Compare four primary bound traces on a common clock and common axes."""
    key = "cont/trackA8"
    optimum, upper = interval(RESULTS, "INC-Mod", key)
    assert optimum == upper
    fig, axes = plt.subplots(2, 2, figsize=(6.5, 3.85), sharex=True, sharey=True)
    fig.subplots_adjust(left=.099, right=.979, bottom=.135, top=.832,
                        hspace=.39, wspace=.135)
    legend(fig, [
        Line2D([], [], color=INK, lw=1.65, label=r"Upper bound $U$"),
        Line2D([], [], color=INK, lw=1.45, ls="--", label=r"Lower bound $L$"),
        Patch(facecolor="#E2E2E2", label=r"Interval $[L,U]$"),
        Line2D([], [], color=GRAY, lw=.95, ls=":", label=rf"Optimum {optimum:,}"),
    ])
    methods = ["INC-Bin", "INC-Coarse", "INC-Radix3", "INC-Mod"]
    for ax, letter, method in zip(axes.flat, "abcd", methods):
        run = RESULTS["runs"][method][key]
        ts, lbs, ubs = extract_time_trace(run)
        assert max(lbs) <= optimum <= min(ubs) and run["cutoff"] == CUTOFF
        color = ACCENT
        time_axis(ax)
        panel(ax, letter, method)
        status = rf"Proved in {run['seconds']:.1f}\,s" if run["proven"] else r"Timeout at 2,400\,s"
        ax.text(1, 1.06, status, transform=ax.transAxes, fontsize=9, ha="right", color=INK)
        ax.set_ylim(20100, 31200)
        ax.set_yticks([21000, 24000, 27000, 30000], ["21,000", "24,000", "27,000", "30,000"])
        ax.axhline(optimum, color=GRAY, lw=.95, ls=":")
        ax.fill_between(ts, lbs, ubs, step="post", color="#E2E2E2")
        ax.step(ts, ubs, where="post", color=color, lw=1.65)
        ax.step(ts, lbs, where="post", color=color, lw=1.45, ls="--")
        if run["proven"]:
            ax.plot(ts[-1], optimum, "o", ms=4.6, color=color)
        # All four solvers eventually find this cost, but only two prove it.
        first = ts[ubs.index(optimum)]
        ax.text(.69, .76, rf"$U$ reaches {optimum:,}" + "\n" + rf"at {first:,.1f}\,s",
                transform=ax.transAxes, ha="center", va="center", fontsize=8.5)
    fig.supylabel("Delay cost (s)", x=.004, y=.48, fontsize=9)
    fig.supxlabel("Cumulative RC2 and query time (s, log scale)", y=.008, fontsize=9)
    save(fig, out_dir/"fig_convergence.pdf")


def plot_figure4_open_bounds(out_dir):
    """Display all endpoint values at their true positions in Table 5 order."""
    names = OPEN_METHODS
    fig, axes = plt.subplots(1, 2, figsize=(6.5, 2.80), sharey=True)
    fig.subplots_adjust(left=.158, right=.905, top=.783, bottom=.17, wspace=.35)
    legend(fig, [
        Line2D([], [], color=INK, ls="none", marker="|", ms=7, mew=1.5, label=r"Lower bound $L$"),
        Line2D([], [], color=INK, ls="none", marker="o", ms=4, label=r"Upper bound $U$"),
        Line2D([], [], color=GRAY, lw=.9, ls="--", label="Best MIP lower bound"),
    ])
    for ax, letter, instance in zip(axes, "ab", ["stationA11", "stationA12"]):
        panel(ax, letter, r"\texttt{" + instance + "}")
        ax.text(1.22, 1.06, r"Gap (\%)", transform=ax.transAxes, ha="right", fontsize=8.5)
        bounds = {m: interval(RESULTS, m, "cont/"+instance) for m in names}
        best_mip = max(bounds[m][0] for m in ("Gurobi-MIP", "CPLEX-MIP"))
        min_gap = min(map(gap, bounds.values()))
        ax.axvline(best_mip/1000, color=GRAY, lw=.9, ls="--")
        ax.set_xlim(5, 26)
        ax.set_xticks([5, 10, 15, 20, 25])
        ax.set_ylim(len(names)-.5, -.5)
        ax.set_yticks(range(len(names)), names)
        ax.tick_params(axis="y", length=0, labelsize=8.5, pad=6)
        ax.spines["left"].set_visible(False)
        ax.grid(axis="x")
        for i, (name, (lb, ub)) in enumerate(bounds.items()):
            assert 5000 < lb <= ub < 26000
            col = ACCENT
            ax.plot([lb/1000, ub/1000], [i, i], lw=1.65, solid_capstyle="butt", color=col)
            ax.plot(lb/1000, i, marker="|", ms=6, mew=1.35, color=col)
            ax.plot(ub/1000, i, marker="o", ms=3.7, color=col)
            pct = gap((lb, ub))
            label = f"{pct:.2f}"
            if pct == min_gap:
                label = r"\textbf{" + label + "}"
            ax.text(1.22, i, label, transform=ax.get_yaxis_transform(),
                    fontsize=8.5, ha="right", va="center")
    fig.supxlabel("Delay cost (thousands of seconds)", y=.008, fontsize=9)
    save(fig, out_dir/"fig_open_bounds.pdf")


def main():
    setup_serif_style()
    for plot in (plot_figure2_survival, plot_figure3_convergence, plot_figure4_open_bounds):
        plot(Path(__file__).resolve().parent)


if __name__ == "__main__":
    main()

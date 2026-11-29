import argparse
import json
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt
from matplotlib.ticker import NullFormatter


ROOT = Path(__file__).resolve().parent
BLUE = "#2668a7"
GREEN = "#26806e"
ORANGE = "#b85b24"
GRAY = "#576273"


def save(fig, destination, name):
    for suffix in ("svg", "png"):
        fig.savefig(destination / f"{name}.{suffix}", dpi=160, bbox_inches="tight")
    plt.close(fig)


def intervals(ax, points, label, color):
    if not points:
        return
    x, data = zip(*points)
    medians = [v["median"] for v in data]
    ax.errorbar(
        x, medians,
        yerr=[[m - v["min"] for m, v in zip(medians, data)],
              [v["max"] - m for m, v in zip(medians, data)]],
        label=label, color=color, marker="o", capsize=3,
    )


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--summary", type=Path, default=ROOT / "results" / "summary.json")
    parser.add_argument("--out", type=Path, default=ROOT / "results" / "figures")
    args = parser.parse_args()
    data = json.loads(args.summary.read_text(encoding="utf-8"))
    args.out.mkdir(parents=True, exist_ok=True)
    plt.rcParams.update({"font.family": "DejaVu Sans", "axes.spines.top": False, "axes.spines.right": False})

    local = data["local_batched"] if data["local_batched"]["n"] > data["local_pilot"]["n"] else data["local_pilot"]
    if local["n"]:
        groups = sorted(local["by_category"].items(), key=lambda item: (item[1]["success_pct"], item[0]))
        fig, ax = plt.subplots(figsize=(8, 5.8), layout="constrained")
        bars = ax.barh([name for name, _ in groups], [r["success_pct"] for _, r in groups], color=BLUE)
        ax.bar_label(bars, labels=[f'{r["accepted"]}/{r["n"]}' for _, r in groups], padding=4, fontsize=9)
        ax.set(xlim=(0, 112), xlabel="Runs passing fixture checks (%)", title="MEASURED • Local-only fixture checks on MSI")
        ax.grid(axis="x", alpha=.2)
        fig.text(.99, -.01, "Substring assertions on generated answers. Counts include repetitions.",
                 ha="right", fontsize=8, color=GRAY)
        save(fig, args.out, "hybrid-local-quality")

    inference = data["inference"]
    if any(inference[key] for key in ("gpu", "cpu", "repeated_prompt_gpu")):
        fig, axes = plt.subplots(1, 2, figsize=(10, 4.3), layout="constrained")
        for ax, metric, title in zip(axes, ("prompt_tps", "generation_tps"), ("Prefill", "Decode")):
            for key, label, color in (
                ("gpu", "GPU, changing prompt", BLUE), ("cpu", "CPU request, changing prompt", ORANGE),
                ("repeated_prompt_gpu", "GPU, repeated prompt", GREEN),
            ):
                if metric == "prompt_tps" and key == "repeated_prompt_gpu":
                    continue
                points = sorted((int(k), v[metric]) for k, v in inference[key].items() if v[metric]["n"])
                intervals(ax, points, label, color)
            ax.set(xscale="log", xlabel="Nominal input context (tokens)", ylabel="Tokens per second", title=title)
            ax.set_xticks([128, 512, 2048, 4096, 8192], labels=[128, 512, 2048, 4096, 8192])
            ax.xaxis.set_minor_formatter(NullFormatter())
            ax.grid(alpha=.2)
            if ax.lines:
                ax.legend(fontsize=8)
        fig.suptitle("MEASURED • Ministral 3B / Ollama on MSI")
        fig.text(.99, -.03, "Resident model, 128-token output cap. Markers show median and min–max.",
                 ha="right", fontsize=8, color=GRAY)
        save(fig, args.out, "msi-ollama-inference")

    transfer = data["loopback"]["transfer"]
    if transfer:
        fig, ax = plt.subplots(figsize=(7, 4), layout="constrained")
        for direction, color in (("upload", BLUE), ("download", GREEN)):
            intervals(ax, sorted((int(k.split("_")[1]) / 2**20, v["mbps"]) for k, v in transfer.items()
                                 if k.startswith(direction)), direction.title(), color)
        ax.set(xscale="log", xlabel="Transfer size (MiB)", ylabel="Application throughput (Mbit/s)",
               title="MEASURED • HTTP over MSI loopback")
        ax.set_xticks([1, 4, 16], labels=[1, 4, 16])
        ax.xaxis.set_minor_formatter(NullFormatter())
        ax.grid(alpha=.2)
        ax.legend()
        save(fig, args.out, "network-loopback")

    simulated = data["simulation"]
    if simulated["rtt"]:
        fig, ax = plt.subplots(figsize=(7, 4), layout="constrained")
        ax.plot([r["value"] for r in simulated["rtt"]], [r["generation_tps"] for r in simulated["rtt"]],
                marker="o", color=BLUE, label="Three equal layer shares")
        base = simulated["base"]
        slow = min(base["standalone_tps"])
        ax.axhline(slow, linestyle="--", color=GRAY, label="Assumed slowest node")
        ax.axvline(base["rtt_break_even_ms"], linestyle=":", color=ORANGE, label="Illustrative break-even")
        ax.set(xscale="log", xlabel="RTT (ms)", ylabel="Decode throughput (tokens/s)",
               title="SIMULATED • Serial decoding sensitivity")
        ax.legend()
        ax.grid(alpha=.2)
        save(fig, args.out, "network-rtt-model")


if __name__ == "__main__":
    main()

# SPDX-License-Identifier: Apache-2.0
"""MES-19, summary: reads the outputs of the campaign and prints the tables of the report.

Inputs, all under ``--out`` (the ``mes19-out`` directory of the Spark):

- ``encode.json`` from ``encode_bench.py``;
- ``load-*.jsonl`` from ``load_indexes.py`` and ``job-cpu110-bench.json``;
- ``memory.csv`` and ``mem-cpu110.csv`` from ``sample_memory.sh``;
- one directory per ``crible eval`` campaign, ``<label>-<index>-n<depth>``.

Recall@5 is recomputed from the ordered ``doc_ids`` of each query (the report of
``crible eval`` carries recall and MRR at its own ``k``, here 10). Means are taken
over every query of the five games that carries an ``expected`` list, so the large
``decisions`` game weighs by its number of queries.

    python3 summarize.py --out ~/crible-dev/mes19-out --data ~/crible-dev/data/mes19
"""

from __future__ import annotations

import argparse
import csv
import json
import re
import statistics
from collections import defaultdict
from pathlib import Path

INDEXES = ("decisions", "dole", "jorf", "sarde", "titres")
MODES = ("dense", "lexical", "hybrid")


def mib(value: str) -> float:
    """``1.94GiB`` or ``358.2MiB`` in MiB."""
    match = re.match(r"([0-9.]+)\s*([KMG]i?B)", value.strip())
    if not match:
        return 0.0
    number, unit = float(match.group(1)), match.group(2)
    return number * {"KiB": 1 / 1024, "MiB": 1, "GiB": 1024, "KB": 1 / 1000, "MB": 1, "GB": 1000}[unit]


def memory(path: Path) -> dict[str, dict[str, float]]:
    """Max and median GPU and host memory per label."""
    by_label: dict[str, dict[str, list[float]]] = defaultdict(lambda: {"gpu": [], "host": []})
    if not path.exists():
        return {}
    with path.open(encoding="utf-8") as handle:
        for row in csv.DictReader(handle):
            label = re.sub(r"-(decisions|dole|jorf|sarde|titres)-n", "-n", row["label"])
            by_label[label]["gpu"].append(float(row["gpu_mib"] or 0))
            by_label[label]["host"].append(mib(row["host_mem"] or "0MiB"))
    return {
        label: {
            "samples": len(values["gpu"]),
            "gpu_max": max(values["gpu"]),
            "gpu_median": statistics.median(values["gpu"]),
            "host_max": max(values["host"]),
            "host_median": statistics.median(values["host"]),
        }
        for label, values in by_label.items()
    }


def expected_of(data: Path) -> dict[tuple[str, str], list[str]]:
    games = {}
    for index in INDEXES:
        for line in (data / f"queries-{index}.jsonl").read_text(encoding="utf-8").splitlines():
            query = json.loads(line)
            if query.get("expected"):
                games[(index, query["id"])] = query["expected"]
    return games


def quality(doc_ids: list[str], expected: list[str], k: int) -> tuple[float, float]:
    top = doc_ids[:k]
    recall = sum(1 for document in expected if document in top) / len(expected)
    reciprocal = next((1 / (rank + 1) for rank, document in enumerate(top) if document in expected), 0.0)
    return recall, reciprocal


def campaigns(out: Path, data: Path) -> dict:
    expected = expected_of(data)
    table: dict = {}
    for directory in sorted(out.iterdir()):
        match = re.fullmatch(r"(.+)-(decisions|dole|jorf|sarde|titres)-n(\d+)", directory.name)
        if not match or not directory.is_dir():
            continue
        reports = sorted(directory.glob("eval-*.json"))
        if not reports:
            continue
        label, index, depth = match.group(1), match.group(2), int(match.group(3))
        report = json.loads(reports[-1].read_text(encoding="utf-8"))
        for mode in MODES:
            entry = report["modes"].get(mode)
            if entry is None:
                continue
            key = (label, depth, mode)
            bucket = table.setdefault(key, {"r5": [], "r10": [], "mrr": [], "latency": {}})
            for row in entry["queries"]:
                wanted = expected.get((index, row["id"]))
                if not wanted:
                    continue
                r5, _ = quality(row["doc_ids"], wanted, 5)
                r10, mrr = quality(row["doc_ids"], wanted, 10)
                bucket["r5"].append(r5)
                bucket["r10"].append(r10)
                bucket["mrr"].append(mrr)
            total = entry["latency"].get("total") or {}
            bucket["latency"][index] = (total.get("p50"), total.get("p95"))
    return table


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--data", type=Path, required=True)
    parser.add_argument("--json", type=Path, help="also write the summary as JSON here")
    args = parser.parse_args()

    encode = json.loads((args.out / "encode.json").read_text(encoding="utf-8"))
    print("## Encodage (encode_bench.py)\n")
    print(f"{encode['passages']} passages, {encode['tokens']} jetons, médiane {encode['tokens_median']}, max {encode['tokens_max']}, {encode['batches']} paquets\n")
    print("| Run | s | passages/s | ms/passage | ms/jeton | cos min | cos moyen | < 0,999 |")
    print("|---|---|---|---|---|---|---|---|")
    for name, run in encode["runs"].items():
        cosine = run.get("cosine_vs_fp32", {})
        print(f"| {name} | {run.get('seconds')} | {run.get('passages_per_second')} | {run.get('ms_per_passage')} | {run.get('ms_per_token')} | {cosine.get('min', '')} | {cosine.get('mean', '')} | {cosine.get('below_0_999', '')} |")

    print("\n## Ingestion par le serveur\n")
    for path in sorted(args.out.glob("load-*.jsonl")):
        for line in path.read_text(encoding="utf-8").splitlines():
            row = json.loads(line)
            print(f"- {path.stem} {row['index']} {row['lot']}: {row['passages']} passages, {row['seconds']} s, {row['passages_per_second']} p/s, {row['state']}, durations {row['durations']}")
    job = args.out / "job-cpu110-bench.json"
    if job.exists():
        for entry in json.loads(job.read_text(encoding="utf-8"))["jobs"]:
            print(f"- 1.1.0 job: created {entry['created_at']} finished {entry['finished_at']} durations {entry['durations']}")

    print("\n## Mémoire\n")
    for name in ("mem-cpu110.csv", "memory.csv"):
        for label, values in memory(args.out / name).items():
            print(f"- {name} {label}: {values}")

    table = campaigns(args.out, args.data)
    if args.json:
        summary = {
            "encode": encode,
            "load": {
                path.stem: [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]
                for path in sorted(args.out.glob("load-*.jsonl"))
            },
            "memory": {name: memory(args.out / name) for name in ("mem-cpu110.csv", "memory.csv")},
            "search": [
                {
                    "reranker": label,
                    "candidates": depth,
                    "mode": mode,
                    "n": len(bucket["r10"]),
                    "recall_at_5": statistics.mean(bucket["r5"]),
                    "recall_at_10": statistics.mean(bucket["r10"]),
                    "mrr_at_10": statistics.mean(bucket["mrr"]),
                    "latency_ms": {index: {"p50": p50, "p95": p95} for index, (p50, p95) in sorted(bucket["latency"].items())},
                }
                for (label, depth, mode), bucket in sorted(table.items())
                if bucket["r10"]
            ],
        }
        job = args.out / "job-cpu110-bench.json"
        if job.exists():
            summary["cpu110_job"] = json.loads(job.read_text(encoding="utf-8"))["jobs"]
        args.json.write_text(json.dumps(summary, indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
    print("\n## Qualité et latence\n")
    print("| Reranker | N | Mode | rappel@5 | rappel@10 | MRR@10 | n | p50 decisions | p95 decisions | p50/p95 par index |")
    print("|---|---|---|---|---|---|---|---|---|---|")
    for (label, depth, mode), bucket in sorted(table.items()):
        n = len(bucket["r10"])
        if n == 0:
            continue
        decisions = bucket["latency"].get("decisions", (None, None))
        others = ", ".join(f"{index} {p50}/{p95}" for index, (p50, p95) in sorted(bucket["latency"].items()))
        print(
            f"| {label} | {depth} | {mode} | {statistics.mean(bucket['r5']):.3f} | {statistics.mean(bucket['r10']):.3f} | "
            f"{statistics.mean(bucket['mrr']):.3f} | {n} | {decisions[0]} | {decisions[1]} | {others} |"
        )


if __name__ == "__main__":
    main()

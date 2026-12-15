# SPDX-License-Identifier: Apache-2.0

"""MES-19 — data of the CUDA campaign (ADR-0162 to ADR-0166).

Builds, from the Legifacile sample of `data/legifacile-sample`, the extract the
MES-19 campaign loads on the DGX Spark:

- five indexes (`decisions`, `dole`, `jorf`, `sarde`, `titres`), each holding
  every document that an in-sample query of the sample expects, then
  distractor documents in a fixed order (blake3 of `mes19:<doc_id>`) until the
  passage budget of the index; documents are taken whole;
- for each index, the online lots of `POST /v1/indexes/{index}/documents`,
  **without vectors**, so the server encodes every passage (ADR-0163), in
  bodies of at most `--lot-passages` passages;
- for each index, the queries of `crible eval`: `id`, `query`, `expected`;
- a comparison lot of `--bench-passages` passages of `decisions`, the same
  bytes for the CPU image 1.1.0 and the CUDA image, in its own index.

The sample stays the only source: nothing else goes to the Spark. The output is
deterministic: the same sample gives the same files.

Usage:
    uv run --no-sync python bench/mes19/prepare_mes19.py \\
        --sample ../data/legifacile-sample --out ../data/mes19
"""

from __future__ import annotations

import argparse
import json
import shutil
from pathlib import Path

import blake3
import pyarrow.parquet as pq

STRUCTURES = ("decisions", "dole", "jorf", "sarde", "titres")
DEFAULT_BUDGETS = {
    "decisions": 20_000,
    "dole": 5_000,
    "jorf": 5_000,
    "sarde": 5_000,
    "titres": 5_000,
}
BENCH_INDEX = "bench"


def draw_key(doc_id: str) -> bytes:
    """Fixed order of the distractors, independent of the parquet order."""
    return blake3.blake3(f"mes19:{doc_id}".encode()).digest()


def clean(value):
    """Drops the nulls of a field map, which the online lot does not need."""
    return {key: item for key, item in value.items() if item is not None}


def read_batch(batch: Path) -> tuple[dict[str, dict], dict[str, list[dict]]]:
    """Reads the documents and the passages of one sample batch, vectors left out."""
    documents = {}
    for row in pq.read_table(batch / "documents.parquet").to_pylist():
        doc_id = row.pop("doc_id")
        row.pop("doc_hash", None)
        documents[doc_id] = clean(row)
    passages: dict[str, list[dict]] = {}
    for path in sorted(batch.glob("passages-*.parquet")):
        table = pq.read_table(path)
        columns = [name for name in table.column_names if name != "vector"]
        for row in table.select(columns).to_pylist():
            doc_id = row.pop("doc_id")
            order = row.pop("ord")
            text = row.pop("text")
            passages.setdefault(doc_id, []).append(
                {"ord": order, "text": text, "fields": clean(row)}
            )
    for rows in passages.values():
        rows.sort(key=lambda row: row["ord"])
    return documents, passages


def online_document(doc_id: str, fields: dict, rows: list[dict]) -> dict:
    return {
        "doc_id": doc_id,
        "fields": fields,
        "passages": [{"text": row["text"], "fields": row["fields"]} for row in rows],
    }


def select(
    expected: list[str],
    documents: dict[str, dict],
    passages: dict[str, list[dict]],
    budget: int,
) -> list[str]:
    """Expected documents first, then distractors in the fixed order."""
    chosen = [doc_id for doc_id in dict.fromkeys(expected) if doc_id in passages]
    total = sum(len(passages[doc_id]) for doc_id in chosen)
    taken = set(chosen)
    for doc_id in sorted(passages, key=draw_key):
        if total >= budget:
            break
        if doc_id in taken or doc_id not in documents:
            continue
        chosen.append(doc_id)
        taken.add(doc_id)
        total += len(passages[doc_id])
    return chosen


def write_lots(
    directory: Path,
    prefix: str,
    docs: list[dict],
    lot_passages: int,
) -> list[dict]:
    """Writes the bodies of `POST .../documents`, at most `lot_passages` each."""
    directory.mkdir(parents=True, exist_ok=True)
    lots, current, count = [], [], 0
    for document in docs:
        size = len(document["passages"])
        if current and count + size > lot_passages:
            lots.append(current)
            current, count = [], 0
        current.append(document)
        count += size
    if current:
        lots.append(current)
    summary = []
    for number, lot in enumerate(lots, start=1):
        batch_id = f"{prefix}-{number:03d}"
        path = directory / f"{batch_id}.json"
        path.write_text(
            json.dumps({"batch_id": batch_id, "documents": lot}, ensure_ascii=False),
            encoding="utf-8",
        )
        summary.append(
            {
                "file": path.name,
                "documents": len(lot),
                "passages": sum(len(document["passages"]) for document in lot),
            }
        )
    return summary


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--sample", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--lot-passages", type=int, default=2_000)
    parser.add_argument("--bench-passages", type=int, default=2_000)
    parser.add_argument("--overwrite", action="store_true")
    args = parser.parse_args()

    if args.out.exists():
        if not args.overwrite:
            raise SystemExit(f"{args.out} exists; pass --overwrite to replace it")
        shutil.rmtree(args.out)
    args.out.mkdir(parents=True)

    queries = [
        json.loads(line)
        for line in (args.sample / "queries.jsonl").read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]
    manifest = {"source": str(args.sample.name), "indexes": {}}
    for structure in STRUCTURES:
        batch = args.sample / "batches" / f"legifacile-sample-{structure}-v1"
        documents, passages = read_batch(batch)
        game = [
            query
            for query in queries
            if query["expected_in_sample"] and query["structure"] == structure
        ]
        expected = [item["src_id"] for query in game for item in query["expected"]]
        missing = [doc_id for doc_id in expected if doc_id not in passages]
        if missing:
            raise SystemExit(f"{structure}: expected documents missing: {missing[:5]}")
        chosen = select(expected, documents, passages, DEFAULT_BUDGETS[structure])
        docs = [online_document(d, documents[d], passages[d]) for d in chosen]
        lots = write_lots(args.out / structure, f"mes19-{structure}", docs, args.lot_passages)
        config = json.loads((args.sample / "configs" / f"{structure}.json").read_text())
        (args.out / structure / "index.json").write_text(
            json.dumps(config, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
        )
        with (args.out / f"queries-{structure}.jsonl").open("w", encoding="utf-8") as out:
            for query in game:
                line = {
                    "id": query["id"],
                    "query": query["question"],
                    "expected": [item["src_id"] for item in query["expected"]],
                }
                out.write(json.dumps(line, ensure_ascii=False) + "\n")
        manifest["indexes"][structure] = {
            "documents": len(docs),
            "passages": sum(lot["passages"] for lot in lots),
            "queries": len(game),
            "lots": lots,
        }
        if structure == "decisions":
            # The comparison lot: distractors only, outside the five indexes'
            # expected documents, in the same fixed order.
            spare = [d for d in sorted(passages, key=draw_key) if d not in set(chosen)]
            bench, count = [], 0
            for doc_id in spare:
                if count >= args.bench_passages:
                    break
                rows = passages[doc_id]
                if count + len(rows) > args.bench_passages:
                    continue
                bench.append(online_document(doc_id, documents[doc_id], rows))
                count += len(rows)
            bench_lots = write_lots(
                args.out / BENCH_INDEX, "mes19-bench", bench, args.bench_passages
            )
            bench_config = dict(config, name=BENCH_INDEX)
            (args.out / BENCH_INDEX / "index.json").write_text(
                json.dumps(bench_config, indent=2, ensure_ascii=False) + "\n",
                encoding="utf-8",
            )
            manifest["bench"] = {"documents": len(bench), "passages": count, "lots": bench_lots}
    (args.out / "manifest.json").write_text(
        json.dumps(manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    for name, entry in manifest["indexes"].items():
        print(f"{name}: {entry['documents']} documents, {entry['passages']} passages, "
              f"{entry['queries']} queries, {len(entry['lots'])} lots")
    print(f"bench: {manifest['bench']['documents']} documents, {manifest['bench']['passages']} passages")


if __name__ == "__main__":
    main()

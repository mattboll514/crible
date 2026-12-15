# SPDX-License-Identifier: Apache-2.0
"""MES-19, ingestion: creates the indexes of ``data/mes19`` and posts their lots.

Each lot is an online batch (``POST /v1/indexes/{index}/documents?wait=true``): the
server encodes its passages, so the wall time of a lot is the encoding throughput of
the instance, validation and commit included. The script writes one line per lot, with
the passages, the seconds and the ``durations`` the job reports.

Standard library only, so it runs on the host that publishes the instance:

    CRIBLE_KEY=… python3 load_indexes.py --url http://127.0.0.1:18080 \\
        --data ~/crible-dev/data/mes19 --indexes bench --out bench-gpu.jsonl
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path


def call(url: str, key: str, method: str, path: str, body: object | None) -> tuple[int, dict]:
    """One request; returns the status and the decoded body."""
    data = None if body is None else json.dumps(body).encode("utf-8")
    request = urllib.request.Request(url + path, data=data, method=method)
    request.add_header("Authorization", f"Bearer {key}")
    if data is not None:
        request.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(request, timeout=900) as answer:
            return answer.status, json.loads(answer.read() or b"{}")
    except urllib.error.HTTPError as error:
        return error.code, json.loads(error.read() or b"{}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--url", required=True)
    parser.add_argument("--data", type=Path, required=True)
    parser.add_argument("--indexes", required=True, help="comma-separated names")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    key = os.environ["CRIBLE_KEY"]
    with args.out.open("a", encoding="utf-8") as out:
        for name in args.indexes.split(","):
            directory = args.data / name
            config = json.loads((directory / "index.json").read_text(encoding="utf-8"))
            status, body = call(args.url, key, "POST", "/v1/indexes", config)
            if status != 201:
                print(f"{name}: creation {status} {body}", file=sys.stderr)
                return 1
            for lot in sorted(directory.glob(f"mes19-{name}-*.json")):
                payload = json.loads(lot.read_text(encoding="utf-8"))
                passages = sum(len(document["passages"]) for document in payload["documents"])
                started = time.perf_counter()
                status, job = call(
                    args.url, key, "POST", f"/v1/indexes/{name}/documents?wait=true", payload
                )
                seconds = time.perf_counter() - started
                line = {
                    "index": name,
                    "lot": lot.name,
                    "documents": len(payload["documents"]),
                    "passages": passages,
                    "status": status,
                    "state": job.get("state"),
                    "seconds": round(seconds, 3),
                    "passages_per_second": round(passages / seconds, 2),
                    "durations": job.get("durations"),
                    "error": job.get("error"),
                }
                out.write(json.dumps(line) + "\n")
                out.flush()
                print(json.dumps(line), file=sys.stderr)
                if status != 200 or job.get("state") != "succeeded":
                    return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

# SPDX-License-Identifier: Apache-2.0

"""Export of a LightOn-rerank PW model to the reranker directory of Crible (ADR-0164).

The graph is written by the model builder of `onnxruntime-genai` 0.19.0, in fp16
for the CUDA provider, without the output head (`exclude_lm_head=true`) and
without the multi-token prediction head (`exclude_mtp=true`, which the builder
requires with the first option). Crible computes the score itself:
`h . (W[Yes] - W[No])`, where `h` is the final hidden state of the last real
token and `W` the output matrix, tied to the input embeddings.

The directory holds:

- `model.onnx` and `model.onnx.data`, the graph and its weights;
- `tokenizer.json`;
- `score_vector.f32`, `W[Yes] - W[No]` in fp32 little-endian;
- `model.json`, of kind `reranker`: the files and their blake3, the prompt
  rendered into three fixed strings around the query and the passage, the
  padding token, and the versions of the export;
- `parity.json` when `--pairs` is given: for each pair, the tokens Crible must
  produce, the score of the reference (`transformers`, fp32, CPU, left padding
  as on the model card) and, when `CRIBLE_CUDA_EP_PATH` names the CUDA Plugin
  EP, the score of the exported graph on the GPU (right padding, as Crible).

The fidelity criterion of ADR-0164, decision 6: a Spearman correlation of at
least 0.99 between the two scores, and the same top-1 for every query, over at
least 50 pairs. The tool fails when it is not met.

Pinned environment (the trial of 2026-12-14, `nvidia/cuda:13.0.2-runtime-ubuntu24.04`,
aarch64, Python 3.12): torch 2.15.0+cpu, transformers 5.27.1, onnx 1.23.2,
onnx-ir 1.2.0, onnxscript 0.7.2, onnxruntime 1.31.0, numpy 2.5.5, safetensors
0.8.0, tokenizers 0.23.3, huggingface_hub 2.7.0, scipy, blake3, and a clone of
`onnxruntime-genai` at the tag v0.19.0 (`--genai-dir`). The tool checks these
versions before it starts.

Usage:
    python export_reranker.py --genai-dir genai --out /models/lighton-rerank-pw-0.8b \\
        [--hf-id lightonai/LightOn-rerank-PW-0.8B] [--revision <sha>] [--pairs pairs.json]
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

DEFAULT_HF_ID = "lightonai/LightOn-rerank-PW-0.8B"
# Revision of the trial of 2026-12-14 (ADR-0164).
DEFAULT_REVISION = "e2459c2554b95969a68cba3aa6f0bd696723934f"
GENAI_TAG = "v0.19.0"
PINNED = {
    "transformers": "5.27.1",
    "onnxruntime": "1.31.0",
    "torch": "2.15.0",
}
# Tokens of the two answers on the model card.
YES_ID = 9175
NO_ID = 2665
SYSTEM = "Judge whether the document is relevant to the query. Answer Yes or No."
USER = "Given a query, determine if the document is relevant. The query is: {query}\n\nDocument: {doc}"
QUERY_SENTINEL = "QUERYSENTINEL7Q"
DOC_SENTINEL = "DOCUMENTSENTINEL7D"
# The truncations of `crates/crible-encode/src/rerank.rs` (ADR-0164, decision 5).
MAX_QUERY_TOKENS = 128
MAX_PASSAGE_TOKENS = 512
FORMAT_VERSION = 1
MIN_SPEARMAN = 0.99
MIN_PAIRS = 50


def check_versions() -> dict:
    """Refuses an environment other than the pinned one, and returns it."""
    import importlib.metadata as metadata

    found = {}
    for package, wanted in PINNED.items():
        version = metadata.version(package)
        if not version.split("+")[0] == wanted:
            raise SystemExit(f"{package} {version} is installed, the export pins {wanted}")
        found[package] = version
    for package in ("onnx", "onnx-ir", "onnxscript", "numpy", "safetensors", "tokenizers"):
        found[package] = metadata.version(package)
    return found


def genai_version(genai_dir: Path) -> str:
    tag = subprocess.run(
        ["git", "-c", "safe.directory=*", "-C", str(genai_dir), "describe", "--tags", "--exact-match"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    if tag != GENAI_TAG:
        raise SystemExit(f"{genai_dir} is at {tag}, the export pins {GENAI_TAG}")
    return tag


def blake3_file(path: Path) -> str:
    import blake3

    digest = blake3.blake3()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def render_template(tokenizer) -> dict:
    """Renders the chat template around two sentinels and cuts it in three."""
    rendered = tokenizer.apply_chat_template(
        [
            {"role": "system", "content": SYSTEM},
            {"role": "user", "content": USER.format(query=QUERY_SENTINEL, doc=DOC_SENTINEL)},
        ],
        tokenize=False,
        add_generation_prompt=True,
    )
    before, rest = rendered.split(QUERY_SENTINEL)
    between, after = rest.split(DOC_SENTINEL)
    # The space before each segment goes with the segment (see `Template` in
    # `rerank.rs`): the pre-tokenizer attaches it to the word that follows.
    if not before.endswith(" ") or not between.endswith(" "):
        raise SystemExit(f"unexpected template around the sentinels: {rendered!r}")
    return {"prefix": before[:-1], "middle": between[:-1], "suffix": after}


def crible_tokens(tokenizer, template: dict, query: str, doc: str) -> list[int]:
    """The tokens `Prompt::tokens` of `rerank.rs` produces, from the same
    `tokenizer.json`."""

    def ids(text: str) -> list[int]:
        return tokenizer.encode(text, add_special_tokens=False).ids

    return (
        ids(template["prefix"])
        + ids(" " + query)[:MAX_QUERY_TOKENS]
        + ids(template["middle"])
        + ids(" " + doc)[:MAX_PASSAGE_TOKENS]
        + ids(template["suffix"])
    )


def build_graph(genai_dir: Path, hf_id: str, snapshot: Path, work: Path) -> Path:
    builder = genai_dir / "src" / "python" / "py" / "models" / "builder.py"
    output = work / "build"
    cache = work / "cache"
    command = [
        sys.executable,
        str(builder.name),
        "-m", hf_id,
        "-i", str(snapshot),
        "-o", str(output),
        "-p", "fp16",
        "-e", "cuda",
        "-c", str(cache),
        "--extra_options", "exclude_lm_head=true", "exclude_mtp=true",
    ]
    subprocess.run(command, check=True, cwd=builder.parent)
    return output


def score_vector(snapshot: Path):
    """`W[Yes] - W[No]` from the tied embedding matrix, in fp32."""
    import numpy as np
    import torch
    from safetensors import safe_open

    rows = {}
    for path in sorted(snapshot.glob("*.safetensors")):
        with safe_open(str(path), framework="pt") as handle:
            for key in handle.keys():
                if key.endswith("embed_tokens.weight"):
                    matrix = handle.get_slice(key)
                    rows[key] = (
                        matrix[YES_ID : YES_ID + 1].to(torch.float32).numpy()[0],
                        matrix[NO_ID : NO_ID + 1].to(torch.float32).numpy()[0],
                    )
    if len(rows) != 1:
        raise SystemExit(f"expected one embedding matrix, found {sorted(rows)}")
    yes, no = next(iter(rows.values()))
    return (yes - no).astype(np.float32)


def reference_scores(snapshot: Path, sequences: list[list[int]], pad_id: int) -> list[float]:
    """Scores of `transformers` in fp32 on the CPU, left padding as on the card."""
    import torch
    from transformers import AutoModelForImageTextToText

    model = AutoModelForImageTextToText.from_pretrained(str(snapshot), dtype=torch.float32).eval()
    scores = []
    with torch.inference_mode():
        for start in range(0, len(sequences), 8):
            batch = sequences[start : start + 8]
            width = max(len(sequence) for sequence in batch)
            ids = torch.full((len(batch), width), pad_id, dtype=torch.long)
            mask = torch.zeros((len(batch), width), dtype=torch.long)
            for row, sequence in enumerate(batch):
                ids[row, width - len(sequence) :] = torch.tensor(sequence)
                mask[row, width - len(sequence) :] = 1
            logits = model(input_ids=ids, attention_mask=mask).logits[:, -1].float()
            scores += (logits[:, YES_ID] - logits[:, NO_ID]).tolist()
    return scores


def onnx_scores(
    graph: Path, vector, sequences: list[list[int]], pad_id: int, dimensions: dict
) -> list[float] | None:
    """Scores of the exported graph on the GPU, right padding, as Crible."""
    import numpy as np
    import onnxruntime as ort

    plugin = os.environ.get("CRIBLE_CUDA_EP_PATH")
    if not plugin:
        print("CRIBLE_CUDA_EP_PATH is not set: the scores of the graph are skipped")
        return None
    ort.register_execution_provider_library("CUDAExecutionProvider", plugin)
    devices = [device for device in ort.get_ep_devices() if device.ep_name == "CUDAExecutionProvider"]
    options = ort.SessionOptions()
    options.add_provider_for_devices(devices, {"arena_extend_strategy": "kSameAsRequested"})
    options.log_severity_level = 3
    session = ort.InferenceSession(str(graph), options)
    inputs = session.get_inputs()
    scores = []
    for start in range(0, len(sequences), 8):
        batch = sequences[start : start + 8]
        width = max(len(sequence) for sequence in batch)
        ids = np.full((len(batch), width), pad_id, np.int64)
        mask = np.zeros((len(batch), width), np.int64)
        for row, sequence in enumerate(batch):
            ids[row, : len(sequence)] = sequence
            mask[row, : len(sequence)] = 1
        positions = np.broadcast_to(np.arange(width, dtype=np.int64), (3, len(batch), width)).copy()
        feed = {"input_ids": ids, "attention_mask": mask, "position_ids": positions}
        for item in inputs:
            if item.name in feed:
                continue
            shape = [
                len(batch) if dim == "batch_size"
                else 0 if dim == "past_sequence_length"
                else dimensions[dim] if isinstance(dim, str)
                else dim
                for dim in item.shape
            ]
            feed[item.name] = np.zeros(shape, np.float16 if "float16" in item.type else np.float32)
        hidden = session.run(["hidden_states"], feed)[0].astype(np.float32)
        last = mask.sum(1) - 1
        scores += [float(hidden[row, last[row]] @ vector) for row in range(len(batch))]
    return scores


def check_parity(pairs: list[dict], reference: list[float], exported: list[float] | None) -> dict:
    from scipy.stats import spearmanr
    import numpy as np

    summary = {"pairs": len(pairs)}
    if exported is None:
        return summary
    reference_array, exported_array = np.array(reference), np.array(exported)
    summary["spearman"] = float(spearmanr(reference_array, exported_array).statistic)
    summary["max_abs_diff"] = float(np.abs(reference_array - exported_array).max())
    queries = sorted({pair["qid"] for pair in pairs})
    agree = 0
    for query in queries:
        rows = [index for index, pair in enumerate(pairs) if pair["qid"] == query]
        agree += int(
            rows[int(np.argmax(reference_array[rows]))] == rows[int(np.argmax(exported_array[rows]))]
        )
    summary["queries"] = len(queries)
    summary["top1_agreement"] = agree
    passed = (
        len(pairs) >= MIN_PAIRS
        and summary["spearman"] >= MIN_SPEARMAN
        and agree == len(queries)
    )
    summary["passed"] = passed
    return summary


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--hf-id", default=DEFAULT_HF_ID)
    parser.add_argument("--revision", default=DEFAULT_REVISION)
    parser.add_argument("--name", help="name of the model, the directory name by default")
    parser.add_argument("--genai-dir", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--pairs", type=Path, help="JSON list of {qid, q, d} pairs")
    parser.add_argument("--overwrite", action="store_true")
    args = parser.parse_args()

    versions = check_versions()
    versions["onnxruntime-genai"] = genai_version(args.genai_dir)
    if args.out.exists():
        if not args.overwrite:
            raise SystemExit(f"{args.out} exists; pass --overwrite to replace it")
        shutil.rmtree(args.out)

    from huggingface_hub import snapshot_download
    from tokenizers import Tokenizer
    from transformers import AutoTokenizer

    snapshot = Path(snapshot_download(args.hf_id, revision=args.revision, token=False))
    template = render_template(AutoTokenizer.from_pretrained(str(snapshot)))

    with tempfile.TemporaryDirectory(prefix="export-reranker-") as work:
        built = build_graph(args.genai_dir, args.hf_id, snapshot, Path(work))
        args.out.mkdir(parents=True)
        for name in ("model.onnx", "model.onnx.data", "tokenizer.json"):
            shutil.copy2(built / name, args.out / name)
        genai_config = json.loads((built / "genai_config.json").read_text())
    pad_id = int(genai_config["model"]["pad_token_id"])
    # Fixed sizes of the symbolic dimensions of the cache states that are not
    # the batch nor the past length (ADR-0164, decision 5).
    dimensions = {"kv_cache_dim": int(genai_config["model"]["decoder"]["head_size"])}

    vector = score_vector(snapshot)
    (args.out / "score_vector.f32").write_bytes(vector.astype("<f4").tobytes())

    files = {
        "graph": "model.onnx",
        "graph_data": "model.onnx.data",
        "tokenizer": "tokenizer.json",
        "score_vector": "score_vector.f32",
    }
    model_json = {
        "format_version": FORMAT_VERSION,
        "kind": "reranker",
        "name": args.name or args.out.name,
        "hf_id": args.hf_id,
        "revision": args.revision,
        "files": {
            key: {"path": path, "blake3": blake3_file(args.out / path)}
            for key, path in files.items()
        },
        "template": template,
        "pad_token_id": pad_id,
        "dimensions": dimensions,
        "export": {
            "builder": "onnxruntime-genai",
            "precision": "fp16",
            "execution_provider": "cuda",
            "extra_options": ["exclude_lm_head=true", "exclude_mtp=true"],
            "versions": versions,
        },
    }
    (args.out / "model.json").write_text(json.dumps(model_json, indent=2, ensure_ascii=False) + "\n")
    print(f"wrote {args.out}")

    if args.pairs:
        pairs = json.loads(args.pairs.read_text())
        tokenizer = Tokenizer.from_file(str(args.out / "tokenizer.json"))
        sequences = [crible_tokens(tokenizer, template, pair["q"], pair["d"]) for pair in pairs]
        reference = reference_scores(snapshot, sequences, pad_id)
        exported = onnx_scores(args.out / "model.onnx", vector, sequences, pad_id, dimensions)
        summary = check_parity(pairs, reference, exported)
        parity = {
            "summary": summary,
            "pairs": [
                {
                    "qid": pair["qid"],
                    "query": pair["q"],
                    "passage": pair["d"],
                    "tokens": tokens,
                    "reference_score": reference[index],
                    "onnx_score": None if exported is None else exported[index],
                }
                for index, (pair, tokens) in enumerate(zip(pairs, sequences))
            ],
        }
        (args.out / "parity.json").write_text(json.dumps(parity, ensure_ascii=False) + "\n")
        print(json.dumps(summary))
        if exported is not None and not summary["passed"]:
            raise SystemExit("the export does not meet the fidelity criterion of ADR-0164")


if __name__ == "__main__":
    main()

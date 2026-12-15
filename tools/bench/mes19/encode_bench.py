# SPDX-License-Identifier: Apache-2.0
"""MES-19, encoding precisions: the passages of the bench lot in fp32, int8 and fp16.

The server measures the product path, fp32 only (ADR-0163, decision 4). This script
measures the precisions the product does not ship, on the same passages and with the
same batches as the server (ADR-0163, decision 2: at most 32 texts and 16,384 padded
tokens, sorted by decreasing length, padded on the right):

- ``cpu-fp32`` and ``cpu-int8``: the two graphs of ``model.json`` on the processor;
- ``gpu-fp32``: the fp32 graph on the CUDA plugin of ONNX Runtime;
- ``gpu-fp16``: the fp32 graph converted to fp16 with fp32 inputs and outputs, on the
  CUDA plugin (ADR-0163, decision 5);
- ``cpu-fp32-single``: one text per call, the path of the 1.1.0 image.

For each run it writes the throughput (passages per second, milliseconds per real
token) and, for every run but fp32, the cosine of each vector against the fp32 vector
of the same run device (min, p1, mean): the fidelity threshold of MES-04 is 0.999.

Usage, inside the ``crible-dev-py`` image (ONNX Runtime 1.31.0 and its CUDA plugin):

    python encode_bench.py --model-dir /models/mdenseon \\
        --lot /data/mes19/bench/mes19-bench-001.json --out /out/encode.json \\
        --runs cpu-fp32,cpu-int8,gpu-fp32,gpu-fp16
"""

from __future__ import annotations

import argparse
import json
import os
import statistics
import sys
import time
from pathlib import Path

import numpy as np
import onnxruntime as ort
from tokenizers import Tokenizer

MAX_BATCH_TEXTS = 32
MAX_BATCH_TOKENS = 16_384
_REGISTERED = False
RUNS = ("cpu-fp32", "cpu-int8", "gpu-fp32", "gpu-fp16", "cpu-fp32-single")


def batches(lengths: list[int], max_texts: int, max_tokens: int) -> list[list[int]]:
    """The batches of ``crible_encode::model::batches``, position for position."""
    order = sorted(range(len(lengths)), key=lambda position: -lengths[position])
    result: list[list[int]] = []
    current: list[int] = []
    longest = 0
    for position in order:
        length = lengths[position]
        padded = max(longest, length) * (len(current) + 1)
        if current and (len(current) >= max_texts or padded > max_tokens):
            result.append(current)
            current = []
            longest = 0
        longest = max(longest, length)
        current.append(position)
    if current:
        result.append(current)
    return result


def passages_of(lot: Path, limit: int | None) -> list[str]:
    """The passage texts of a lot, in file order."""
    texts = [
        passage["text"]
        for document in json.loads(lot.read_text(encoding="utf-8"))["documents"]
        for passage in document["passages"]
    ]
    return texts[:limit] if limit else texts


def session(path: Path, device: str) -> ort.InferenceSession:
    """A session on the processor, or on the CUDA plugin of ONNX Runtime."""
    options = ort.SessionOptions()
    if device == "cpu":
        return ort.InferenceSession(str(path), options, providers=["CPUExecutionProvider"])
    global _REGISTERED
    if not _REGISTERED:
        ort.register_execution_provider_library("CUDAExecutionProvider", os.environ["CRIBLE_CUDA_EP_PATH"])
        _REGISTERED = True
    devices = [
        device
        for device in ort.get_ep_devices()
        if device.ep_name == "CUDAExecutionProvider"
    ]
    if not devices:
        raise SystemExit("the CUDA plugin found no device")
    options.add_provider_for_devices(devices[:1], {"arena_extend_strategy": "kSameAsRequested"})
    options.log_severity_level = 3
    return ort.InferenceSession(str(path), options)


def fp16_graph(fp32: Path, out: Path) -> Path:
    """Converts the fp32 graph to fp16, keeping fp32 inputs and outputs."""
    if out.exists():
        return out
    import onnx
    from onnxconverter_common import float16

    model = onnx.load(str(fp32))
    converted = float16.convert_float_to_float16(model, keep_io_types=True)
    # The exported graph casts to fp32 itself (`torch.onnx.export` writes `Cast`
    # nodes for `_to_copy`); the converter retypes their outputs to fp16 but not
    # their `to` attribute. Only the casts the converter added for the fp32
    # outputs keep `to = FLOAT`.
    outputs = {output.name for output in converted.graph.output}
    for node in converted.graph.node:
        if node.op_type != "Cast" or any(name in outputs for name in node.output):
            continue
        for attribute in node.attribute:
            if attribute.name == "to" and attribute.i == onnx.TensorProto.FLOAT:
                attribute.i = onnx.TensorProto.FLOAT16
    onnx.save(converted, str(out))
    return out


def encode(
    runner: ort.InferenceSession, ids: list[list[int]], pad: int, single: bool
) -> tuple[np.ndarray, float]:
    """Encodes every text, returns the normalized CLS vectors and the seconds."""
    output = runner.get_outputs()[0].name
    lengths = [len(row) for row in ids]
    plan = (
        [[position] for position in range(len(ids))]
        if single
        else batches(lengths, MAX_BATCH_TEXTS, MAX_BATCH_TOKENS)
    )
    vectors: list[np.ndarray | None] = [None] * len(ids)
    started = time.perf_counter()
    for batch in plan:
        width = max(lengths[position] for position in batch)
        input_ids = np.full((len(batch), width), pad, dtype=np.int64)
        mask = np.zeros((len(batch), width), dtype=np.int64)
        for row, position in enumerate(batch):
            input_ids[row, : lengths[position]] = ids[position]
            mask[row, : lengths[position]] = 1
        hidden = runner.run([output], {"input_ids": input_ids, "attention_mask": mask})[0]
        for row, position in enumerate(batch):
            vector = hidden[row, 0, :].astype(np.float64)
            vectors[position] = vector / np.linalg.norm(vector)
    seconds = time.perf_counter() - started
    return np.stack([vector for vector in vectors if vector is not None]), seconds


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--model-dir", type=Path, required=True)
    parser.add_argument("--lot", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--runs", default=",".join(RUNS[:4]))
    parser.add_argument("--limit", type=int)
    parser.add_argument("--fp16-path", type=Path, default=Path("/work/model.fp16.onnx"))
    args = parser.parse_args()

    config = json.loads((args.model_dir / "model.json").read_text(encoding="utf-8"))
    tokenizer = Tokenizer.from_file(str(args.model_dir / config["files"]["tokenizer"]["path"]))
    tokenizer.no_truncation()
    tokenizer.no_padding()
    pad = tokenizer.token_to_id("[PAD]") or 0
    prompt = config["prompts"]["document"]
    texts = passages_of(args.lot, args.limit)
    ids = [encoding.ids for encoding in tokenizer.encode_batch([prompt + text for text in texts])]
    tokens = sum(len(row) for row in ids)
    lengths = [len(row) for row in ids]
    print(
        f"{len(texts)} passages, {tokens} tokens, median {statistics.median(lengths)}, "
        f"max {max(lengths)}",
        file=sys.stderr,
    )

    fp32 = args.model_dir / config["files"]["fp32"]["path"]
    int8 = args.model_dir / config["files"]["int8"]["path"]
    report: dict = {
        "passages": len(texts),
        "tokens": tokens,
        "tokens_median": statistics.median(lengths),
        "tokens_max": max(lengths),
        "batches": len(batches(lengths, MAX_BATCH_TEXTS, MAX_BATCH_TOKENS)),
        "onnxruntime": ort.__version__,
        "runs": {},
    }
    references: dict[str, np.ndarray] = {}
    for name in args.runs.split(","):
        device, _, rest = name.partition("-")
        precision, _, mode = rest.partition("-")
        graph = {"fp32": fp32, "int8": int8}.get(precision)
        if precision == "fp16":
            graph = fp16_graph(fp32, args.fp16_path)
        if graph is None:
            raise SystemExit(f"unknown run {name}")
        try:
            runner = session(graph, device)
            # One warm-up batch: the first call allocates the arena and the kernels.
            encode(runner, ids[:MAX_BATCH_TEXTS], pad, single=False)
            vectors, seconds = encode(runner, ids, pad, single=mode == "single")
        except Exception as error:  # noqa: BLE001 - a failed run is reported, not fatal
            report["runs"][name] = {"error": str(error)[:500]}
            print(name, "failed:", str(error)[:500], file=sys.stderr)
            continue
        entry = {
            "seconds": round(seconds, 3),
            "passages_per_second": round(len(texts) / seconds, 2),
            "ms_per_passage": round(seconds * 1000 / len(texts), 3),
            "ms_per_token": round(seconds * 1000 / tokens, 4),
        }
        reference = references.get(device) if precision != "fp32" else None
        if reference is None and precision != "fp32":
            reference = references.get("cpu")
        if precision == "fp32" and mode != "single":
            references[device] = vectors
        if reference is not None:
            cosines = np.sum(vectors * reference, axis=1)
            entry["cosine_vs_fp32"] = {
                "min": float(cosines.min()),
                "p1": float(np.percentile(cosines, 1)),
                "mean": float(cosines.mean()),
                "below_0_999": int((cosines < 0.999).sum()),
            }
        if precision == "fp32" and device == "gpu" and "cpu" in references:
            cosines = np.sum(vectors * references["cpu"], axis=1)
            entry["cosine_vs_cpu_fp32"] = {"min": float(cosines.min()), "mean": float(cosines.mean())}
        report["runs"][name] = entry
        print(name, json.dumps(entry), file=sys.stderr)
        del runner
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())

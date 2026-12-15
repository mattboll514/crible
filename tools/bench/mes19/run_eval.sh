#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# MES-19, latency and quality: one `crible eval --url` campaign per index and per
# reranking depth, the three modes in each.
#
#   run_eval.sh <label> <image> <url> <data> <out> [depths]
#
# <label> names the reranker of the instance (for example pw-0.8b); <depths> is a
# space-separated list, `0` meaning no `rerank` member (default "0 20 50 100").
# The read key comes from CRIBLE_EVAL_API_KEY, as `crible eval` expects. The
# campaign runs in the image of the instance, on the host network, so it reaches
# the port the instance publishes on 127.0.0.1. Each campaign writes the label in
# the `.label` file read by sample_memory.sh. REPEAT (default 3) is the number of
# counted repetitions of a campaign with `rerank`; a campaign without it keeps 3.
set -eu
label=$1
image=$2
url=$3
data=$4
out=$5
depths=${6:-"0 20 50 100"}
for index in decisions dole jorf sarde titres; do
    for depth in $depths; do
        name="$label-$index-n$depth"
        target="$out/$name"
        [ -d "$target" ] && continue
        mkdir -p "$target"
        echo "$name" > "$out/memory.label"
        rerank="--repeat 3"
        [ "$depth" != 0 ] && rerank="--rerank $depth --repeat ${REPEAT:-3}"
        started=$(date +%s)
        # shellcheck disable=SC2086
        docker run --rm --name "crible-dev-eval" --network host \
            -e CRIBLE_EVAL_API_KEY \
            -v "$data:/mes19:ro" -v "$target:/out" \
            --entrypoint crible "$image" eval \
            --url "$url" --index "$index" --queries "/mes19/queries-$index.jsonl" \
            --modes dense,lexical,hybrid --k 10 --out /out $rerank \
            > "$target/stdout.txt" 2> "$target/stderr.txt" || {
                echo "$name failed, see $target/stderr.txt"
                exit 1
            }
        echo "$name done in $(( $(date +%s) - started )) s"
    done
done
echo idle > "$out/memory.label"

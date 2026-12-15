#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# MES-19, memory: samples the GPU memory of a container's processes and the host
# memory of the container, every INTERVAL seconds, until the file STOP exists.
#
#   sample_memory.sh <container> <out.csv> [interval]
#
# The GB10 shares one memory between the processor and the GPU, so nvidia-smi gives
# no device total: the GPU memory is read per process, for the host PIDs of the
# container (`docker top`). Columns: time, label, gpu_mib, host_mem, cpu.
set -eu
container=$1
out=$2
interval=${3:-2}
label_file=${out%.csv}.label
[ -f "$out" ] || echo "time,label,gpu_mib,host_mem,cpu" > "$out"
while [ ! -f "${out%.csv}.stop" ]; do
    pids=$(docker top "$container" -eo pid 2>/dev/null | tail -n +2 | tr '\n' '|' | sed 's/|$//')
    gpu=0
    if [ -n "$pids" ]; then
        gpu=$(nvidia-smi --query-compute-apps=pid,used_memory --format=csv,noheader,nounits 2>/dev/null \
            | awk -F', ' -v pids="^($pids)$" '$1 ~ pids { sum += $2 } END { print sum + 0 }')
    fi
    stats=$(docker stats --no-stream --format '{{.MemUsage}},{{.CPUPerc}}' "$container" 2>/dev/null \
        | sed 's| / [^,]*||')
    label=$(cat "$label_file" 2>/dev/null || echo "-")
    echo "$(date +%H:%M:%S),$label,$gpu,$stats" >> "$out"
    sleep "$interval"
done

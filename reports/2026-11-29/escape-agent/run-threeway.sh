#!/usr/bin/env bash
# Real oc-bench three-way comparison for /root/escape-agent.
# Interleaved reps, rotating variant order. One `all` run per (rep, variant).
set -u
OUT=/root/yimalloc/reports/2026-11-29/escape-agent
mkdir -p "$OUT"
declare -A DIR=( [mimalloc]=/tmp/oc-bin-mimalloc [yim010]=/tmp/oc-bin-yim010 [yim011]=/tmp/oc-bin-yim011 )
# rotation: rep1 mimalloc,yim010,yim011 | rep2 yim010,yim011,mimalloc | rep3 yim011,mimalloc,yim010
ORDER_R1=(mimalloc yim010 yim011)
ORDER_R2=(yim010 yim011 mimalloc)
ORDER_R3=(yim011 mimalloc yim010)
for rep in 1 2 3; do
  varname="ORDER_R${rep}[@]"
  for v in "${!varname}"; do
    d="${DIR[$v]}"
    log="$OUT/$v.r$rep.log"
    echo "### $(date -Is) rep=$rep variant=$v dir=$d" | tee "$log"
    ( cd "$d" && timeout 900 taskset -c 0-7 ./oc-bench all --iterations 20 --idle-seconds 60 --messages 5000 ) >> "$log" 2>&1
    rc=$?
    echo "### exit=$rc" | tee -a "$log"
    echo "done $v rep$rep exit=$rc"
  done
done

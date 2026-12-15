#!/usr/bin/env bash
# Markdown table from bench/results/*.jsonl: one row per bench/case/runtime. Where a case was run
# several times (R), each figure is the median over those runs; "runs" says how many, "load1 before" the
# 1-minute load when the bench began (older results without it: the load right after the measurement).
set -euo pipefail
cd "$(dirname "$0")/results"
cat ./*.jsonl | jq -rs '
  def med: sort | .[(length - 1) / 2 | floor];
  def ms: . / 1000 | . * 100 | round / 100;
  ["| bench | case | runtime | result | runs | load1 before |", "|---|---|---|---|---|---|"][],
  (group_by([.bench, .case, .runtime])[] |
    (if .[0].bench == "conform" then (if all(.pass) then "pass" else "FAIL (got: \(map(select(.pass | not))[0].got))" end)
     elif .[0].rps then "\(map(.rps) | med | floor) req/s, p50 \(map(.p50_us) | med | ms) ms, p99 \(map(.p99_us) | med | ms) ms, \(map(.errors) | add) errors"
     elif .[0].rss_kb then "RSS \(map(.rss_kb) | med / 1024 | . * 10 | round / 10) MiB, anon \(map(.anon_kb) | med / 1024 | . * 10 | round / 10) MiB (\(.[0].procs) procs)"
     elif .[0].mbps then "\(map(.mbps) | med) MB/s"
     elif .[0].ms then "median \(map(.ms) | med) ms, max \(map(.ms) | max) ms"
     elif .[0].bench == "c2c" then "p50 \(map(.p50_us) | med) us, p99 \(map(.p99_us) | med) us"
     else "p50 \(map(.p50_us) | med | ms) ms, p95 \(map(.p95_us) | med | ms) ms (n=\(map(.n) | add))" end) as $r |
    "| \(.[0].bench) | \(.[0].case) | \(.[0].runtime) | \($r) | \(length) | \(map(.load1_before_bench // .load1) | max // "") |")
'

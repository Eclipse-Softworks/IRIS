#!/usr/bin/env bash
# One command: run the evolution loop and show the events as they happen.
set -e

p="projects/evolution_demo"
audit="target/evolution_demo"
mkdir -p "$audit"
rm -f "$audit/audit.jsonl" "$audit/audit.head.json"

h=$(sha256sum "$p/constitution.txt" | cut -d' ' -f1)

target/release/iris evolve-live \
    --plant "$p/plant.iris" \
    --baseline "$p/baseline.iris" \
    --candidate "$p/candidates/pd_law.iris" \
    --cases "$p/cases.json" \
    --constitution "$p/constitution.txt" \
    --constitution-sha256 "$h" \
    --audit "$audit/audit.jsonl" \
    --audit-head "$audit/audit.head.json" \
    --min-output=-10 --max-output 10 \
    --setpoints 1,5,-2,3 --hold 4 --offer-every 4 \
    --require-allocation-free

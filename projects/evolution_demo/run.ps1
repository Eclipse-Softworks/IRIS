#!/usr/bin/env pwsh
# One command: run the evolution loop and show the events as they happen.

$p = "projects/evolution_demo"
$audit = "target/evolution_demo"
New-Item -ItemType Directory -Force $audit | Out-Null
Remove-Item "$audit/audit.jsonl" -Force -ErrorAction SilentlyContinue
Remove-Item "$audit/audit.head.json" -Force -ErrorAction SilentlyContinue

$h = (Get-FileHash "$p/constitution.txt" -Algorithm SHA256).Hash.ToLower()

target/release/iris.exe evolve-live `
    --plant "$p/plant.iris" `
    --baseline "$p/baseline.iris" `
    --candidate "$p/candidates/pd_law.iris" `
    --cases "$p/cases.json" `
    --constitution "$p/constitution.txt" `
    --constitution-sha256 $h `
    --audit "$audit/audit.jsonl" `
    --audit-head "$audit/audit.head.json" `
    --min-output=-10 --max-output 10 `
    --setpoints 1,5,-2,3 --hold 4 --offer-every 4 `
    --require-allocation-free

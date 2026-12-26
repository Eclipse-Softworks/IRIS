# Atlas

Atlas decides how long to cache images or other files you can regenerate. It runs a local cache, advises another storage service from request metadata, or replays a workload offline. The IRIS library predicts lifetimes, measures competing policies on the same requests and decides when to stage or reverse a change. Python hosts the HTTP API, image renderer and SQLite ledger.

## Start on Windows x64

Extract the **entire** Windows archive into a writable directory and run **Atlas.cmd**. It opens [127.0.0.1:8765](http://127.0.0.1:8765/). Leave the terminal open. Ctrl+C stops the service. The archive includes the IRIS DLL, a private Python runtime and Pillow. For command examples below, replace `python` with `.\runtime\python.exe` in the extracted archive. Skip the install and build commands.

- **Live cache** opens first. Select **Add image**, choose a file, then **Request again**. The local service receives the source bytes, renders a JPEG and stores only the derivative and metadata. The preview shows the response status and elapsed time. Use **Save JPEG** to keep a copy. Choose the Browser renderer if the original must stay in the browser.
- **Replay** runs alongside the live store. Click **Play** or drag the review slider. In the first dataset, review 15 admits Lean for 10% of keys. Review 16 reverses that decision. The text and chart marker follow the slider. Summary cards and policy totals cover the whole run.
- **Pin to 90 days** controls future assignments. **Resume learning** starts a fresh review window. Existing commitments are honored across policy changes and restarts. **Activity** and **Export JSON** expose the last 100 journal entries.

For source builds, use Python 3.11+ and set `IRIS_BIN` if the compiler is outside the repository target directories and PATH. Only Windows x64 was exercised here. The service compiles a missing or outdated library on first use. Stop it before rebuilding a loaded DLL. Run commands in this folder.

```powershell
python -m pip install -r requirements.txt
python atlas.py build
python atlas.py serve --open --report reports/wikimedia.json --report reports/holdout.json --report reports/later.json --report reports/cold.json
```

## Use a real workload

Only give Atlas regenerable data. The server binds to IPv4 loopback and trusts local clients. It has no authentication or TLS. Keep it off public interfaces. Cache entries use immutable keys, up to 160 characters, beginning with an ASCII letter or digit and continuing with letters, digits, dots, underscores or hyphens. Use a new key when content changes.

**Render from an application.** POST raw JPEG, PNG or WebP bytes, up to 16 MiB and 32 megapixels. The endpoint returns a JPEG bounded to the requested width and twice that height, without upscaling. Use 160, 320, 640 or 1280. For repeated reads save the response's `X-Atlas-Key` and GET `/v1/cache/{key}`. Re-submit the source on 404. A matching `If-None-Match` on GET returns 304.

```powershell
curl.exe --fail-with-body -D - -H "X-Atlas: 1" --data-binary "@photo.jpg" http://127.0.0.1:8765/v1/thumb/320 -o thumb.jpg
```

`X-Atlas-Status` indicates stored, hit, restored or bypass. An oversized derivative or a budget occupied by protected uploads can prevent admission. A bypass still delivers the JPEG. Repeated requests for the same retained content share the first render. Up to eight HTTP workers can process requests. The host serializes matching image decodes using 64 locks. Content hashes include the source bytes in the digest, with width and Pillow version in the key.

**Store and retrieve a derivative** with a known refill cost in milliseconds. The service rejects a conflicting write with HTTP 409. A miss returns 404. Have the caller regenerate and PUT on a miss.

```powershell
curl.exe -X PUT -H "X-Atlas: 1" -H "X-Render-Ms: 18" --data-binary "@thumb.jpg" http://127.0.0.1:8765/v1/cache/photo-v1
curl.exe http://127.0.0.1:8765/v1/cache/photo-v1 -o retrieved.jpg
```

**Render on demand** from an existing folder of trusted originals. For a source file named `photo.jpg`, request [the 320px thumbnail](http://127.0.0.1:8766/v1/thumb/320/photo.jpg). The renderer reads the source to compute its content key, measures JPEG generation on a miss and leaves the source untouched. Both server rendering routes require Pillow. Use a dedicated directory containing files you are comfortable exposing to local clients.

```powershell
python atlas.py serve --port 8766 --db data/photos.sqlite --source "C:\Pictures"
```

**Get advice without transferring files.** Start a separate process with `python atlas.py serve --port 8767 --advisor`. In another PowerShell window send a batch of 1–512 observations. Use pseudonymous versioned keys. Send every access once, including hits. Retries count again. The batch commits atomically at the server's arrival time.

```powershell
$body = '[{"key":"photo-v1","bytes":32768,"cost_ms":18}]'
Invoke-RestMethod -Method Post -Uri http://127.0.0.1:8767/v1/observe -Headers @{"X-Atlas"="1"} -ContentType application/json -Body $body
```

Use `decisions[].ttl_seconds` for the remaining recommended lifetime. `lean_days` and `reserve_days` show alternatives. Atlas does not write to your external store. Log recommendations alongside actual misses and cost before applying them. Internal `expires` and journal `day` values are fractional UTC days since the Unix epoch. Replay CSV timestamps use seconds.

| HTTP endpoint | Purpose |
| --- | --- |
| GET /health, /metrics | Engine status and Prometheus text metrics |
| GET /v1/status, /v1/reports | Live snapshot and configured offline reports |
| GET /v1/objects?prefix=photo&offset=0 | Up to 50 inventory records |
| POST /v1/hold, /v1/resume | Manual control, requires X-Atlas header set to 1 |

## How a decision is made

1. The kernel in [core/engine.iris](core/engine.iris) forecasts reuse from decaying 7-day and 60-day activity, request spacing, refill time, object size and live cache pressure. Lean and Reserve use different cold and warm lifetimes, bounded to 7–365 days. Hits can extend an adaptive lease. Five fixed-duration policies renew only on a miss.
2. Each policy has independent expiry dates. **Deployed** follows the controller's actual sequence of decisions. During replay this is also simulated. Each fill incurs the supplied cost. Byte-days integrate logical bytes retained through the observation cutoff. Grace time, metadata and SQLite allocation are excluded. A logical fill can be served from grace without an actual render.
3. Reviews happen on incoming traffic after at least seven days and 128 observations. Promotion requires at least 30 days of history and 32 baseline fills in the review window. A candidate must save at least 5% of byte-days or object-days without increasing either measure, fills or modeled work.
4. Two consecutive qualifying windows for one candidate admit a stable hash cohort of about 10% of keys. Full activation requires three original trial deadlines to have elapsed, another qualifying review and deployed totals within budget. A review exceeding baseline by more than 5% on any of the four measures for either the candidate or deployed policy rolls back future decisions and starts a two-window cooldown. These are operational heuristics, not statistical guarantees.

## Start with history

The default starts at 90 days. With prior access logs, `calibrate` partitions immutable keys into two deterministic groups. Each must span at least 120 days, 12 reviews and 1,000 baseline fills. Both groups must agree on the same qualifying policy. Set the cutoff after the last request by at most one day. Failure produces no profile. The profile contains aggregate scores. Its checksum detects accidental changes. Only use profiles from a trusted source.

```powershell
python atlas.py calibrate reports/earlier.csv.gz --until 1785542400 -o check-profile.json
python atlas.py replay reports/later.csv.gz --until 1797811200 --profile check-profile.json
python atlas.py replay reports/later.csv.gz --until 1797811200
```

For your own service, pass `--profile your-profile.json` to `serve` with a **fresh database** only after verifying performance on later requests. This explicitly approves starting at full traffic without a canary. Never apply the bundled workload's profile to unrelated data. Each review checks whether extra fills or work exceed 5% of all requests or all potential render work, respectively, or storage exceeds 105% of baseline. After 120 days it also checks relative increases above 5% over whole reviews covering the last 90 days. A breach returns new decisions to standard shadow mode with a two-review cooldown. A restart preserves this decision. An operator hold also retires the profile.

On prefix 05–08, calibration used 12 March–31 July 2026 and chose Lean. Evaluation used a separate empty cache from 1 August–20 December with 203,521 requests. No key state carried forward. These dates overlap the earlier development study on other keys. [Calibrated](reports/later.json) usage fell 2.54% versus 90 days, with 29,584 fills versus 29,283 (+1.03%). The first rollback occurred at review 7. [Cold start](reports/cold.json) saved 0.08% with 29,260 fills. Calibration traded extra work for storage here. It remains opt-in.

## Reproduce the evidence

[Wikimedia's retention discussion](https://phabricator.wikimedia.org/T446604) motivated the 90-day comparison. Both traces derive from [public daily Mediacounts](https://dumps.wikimedia.org/other/mediacounts/daily/2026/) using [the dataset format](https://wikitech.wikimedia.org/wiki/Analytics/Data/Mediacounts). They cover 1 August through 20 December 2026, with a cutoff at midnight UTC on 21 December. No network is required to replay either file.

```powershell
python atlas.py replay reports/requests.csv.gz --until 1797811200
python atlas.py replay reports/holdout.csv.gz --until 1797811200
```

The first trace (prefix 00) informed development. The second trace (01–04) uses 25,584 disjoint keys and the same dates, with no changes to the policies. This checks generalization across keys within one workload. Both trials admitted Lean at review 15 and rolled back at review 16.

| Dataset | Requests | 90-day fills | Controller fills | Controller byte-days saved | Reserve fills | Reserve byte-days saved |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| [Development](reports/wikimedia.json) | 48,351 | 7,345 | 7,343 | 0.05% | 6,886 | 7.83% |
| [Held-out keys](reports/holdout.json) | 222,888 | 29,856 | 29,845 | 0.08% | 27,970 | 7.38% |

Reserve's figures assume it made every decision from the start. It never took control. The controller captured very little of that potential benefit. A useful next evaluation would compare the same frozen policies on timestamped thumbnail requests with measured refill costs across a longer period. Check results separately for peak load, costly renders and new keys.

For your own ordered CSV or CSV.gz use the header `timestamp,key,bytes,cost_ms,count`. The count column is optional. Supply a positive size and refill time for each access. Use `--until` for an explicit end timestamp and `-o new.json` for a new report file. Replays run in memory, without cache capacity pressure, starting empty.

The collector selects rendered math PNG paths. Each daily count becomes one batch at 00:00 UTC. Size is the first observed day's average transferred bytes per request, rounded to the nearest byte. Refill cost is assumed to be 1 ms. These are aggregate demand proxies. They cannot establish real thumbnail sizes, request timing, CPU cost or disk savings at Wikimedia. The observation period is shorter than both of the longest fixed policies.

To retrieve the source data again, run the following commands once per new output file. Intermediate snapshots under build are reused.

```powershell
python tools/mediacounts.py --start 2026-08-01 --days 142 --output build/sample.csv
python tools/mediacounts.py --start 2026-08-01 --days 142 --prefix 01-04 --output build/validation.csv
python tools/mediacounts.py --start 2026-03-12 --days 142 --prefix 05-08 --output build/earlier.csv
python tools/mediacounts.py --start 2026-08-01 --days 142 --prefix 05-08 --output build/later.csv
```

## Operating limits and verification

The default payload budget is 512 MiB with a 16 MiB limit per object. Adjust it with `--capacity-mib`. Expired data is eligible for restoration for 48 hours by default (`--grace-hours`). Sweeps clear expired payloads on startup and roughly every minute. SQLite can reuse the space. The database file can remain large. Key history and audit rows persist without a size cap.

PUT entries are protected from pressure eviction. A PUT that cannot fit returns 507. Generated thumbnails can leave before logical expiry, first from grace, then by lowest GreedyDual-Size priority. IRIS ranks measured refill cost and recent frequency per byte with a 1 KiB allowance. Evictions advance a persistent offset so stale entries age out. Reclaim and admission share a transaction. An existing logical lease can survive physical eviction. The live counters report physical operations separately from simulated policy fills. Estimated render time avoided sums prior measured render durations on reuse.

### Measure real render traffic

```powershell
python benchmark.py photo1.jpg photo2.png photo3.webp --rounds 10 --capacity-bytes 32768
```

The benchmark makes local HTTP requests against disposable databases and checks that every JPEG matches an uncached response. It models a byte-limited least recently used cache with the same key order and observed output sizes. This is a sequential microbenchmark. Timings vary with hardware, decoding cost and competing traffic. The bypass run includes Atlas overhead and runs first.

On one Windows run with 10 passes over four repository PNGs at 320 px, a 32 KiB budget caused 30 renders versus 40 modeled for LRU. With enough space both needed just four renders. The inputs were `../../ui_studio_snapshot.png`, `../../ais_sentinel_snapshot.png`, `../navier_stokes/cavity_flow_streamlines.png` and `../chaotic_discovery/discovered_attractor_3d.png`. Source images are excluded from the archive.

Use one process per database. Cache and advisor default to separate files under data. The service serializes updates, and status and review queries scan key history. There is no distributed coordination, remote deletion, high-availability failover or validated production throughput. Benchmark your workload before scaling.

```powershell
iris fmt --check core/engine.iris
iris --strict-ownership --strict-effects check core/engine.iris
iris --strict-ownership test core/engine.iris
python -m unittest discover -s tests -v
node tests/console.mjs http://127.0.0.1:8765/
python tools/package.py
```

The Node test checks the renderer with stub elements and a running server loaded with the bundled reports. The packaging script uses a file allowlist and digest-pinned Windows Python and Pillow distributions. It tests the extracted runtime, rebuilds the profile and validates four reports without invoking the compiler. Building the archive requires internet access on the first run. Using it is offline.

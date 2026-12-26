# Self-evolving port scanner (experimental)

An adaptive TCP connect scanner in IRIS whose **scan policy evolves through
IRIS's governed evolution gates**, with a reconnaissance phase for version
fingerprinting, OS heuristics, DNS enumeration, and declarative probe scripts.
It is a demonstration of self-evolution plus practical recon in a network
tool — not a drop-in replacement for nmap or Amass (see Limits).

**Authorised use only.** It defaults to loopback (`127.0.0.1`). Only scan hosts
you own or have written permission to assess. The script engine and DNS sweeps
are read-only and never send credentials.

## How it works

1. **Adaptive scan.** `scanner.iris` probes each port and times the connect.
   When a port is open, it grabs a banner with a timeout returned by
   `policy.iris`, feeding the observed round-trip time and banner-hit ratio
   back into the policy for the next probe. This phase alone produces
   `elapsed_ms`, `mean_rtt_ms`, and `hit_ratio`.
2. **Reconnaissance, on open ports only.** A second phase fingerprints each
   discovered service, combines banner/port/ICMP-TTL hints into an OS guess,
   runs the rules in `scripts.conf`, and (optionally) enumerates DNS records.
   It uses its own fixed timeout, so its extra round-trips never feed the
   policy loop and never distort `elapsed_ms`.
3. **Evolution between scans.** `evolve.py` turns live telemetry into canary
   cases (how long a banner read *should* take at the observed RTT/hit ratio),
   runs `iris evolve-search --abi f64:2` to breed a better law, then validates
   it with `iris evolve` through **all seven gates**: parser/type/borrow/
   effect/SSA checks, resource/ABI + allocation-free proof, deterministic
   tests, transactional rollback probe, SHA-256-pinned constitution, shadow
   canary against the baseline, and verified ORC activation. Every decision
   lands in a hash-chained audit log.
4. **Promote or converge.** A candidate that passes all gates is promoted into
   `policy.iris`; the scanner is re-run with the new law. If the deployed law
   is already within 0.01 ms per case of the canary target, the gate correctly
   refuses a non-improving candidate and the harness reports convergence
   instead of forcing a change. Any other gate failure is fatal.

## Run

```powershell
python projects/self_evolving_scanner/evolve.py
```

The harness starts and stops its own loopback banner server (HTTP mode, port
19500), so no second terminal is needed. It defaults to ports 19500..19502 on
`127.0.0.1`; override with `SCAN_HOST`, `SCAN_FROM`, `SCAN_TO`. The `evolve.ps1`
wrapper calls the same script.

To run just the recon tests against a live banner server:

```powershell
python projects/self_evolving_scanner/verify.py
```

Both tests can also be run by hand:

```powershell
$env:BANNER_MODE="http"
.\target\release\iris.exe run projects/self_evolving_scanner/test_banner_server.iris
# other terminal:
.\target\release\iris.exe run projects/self_evolving_scanner/test_recon.iris
.\target\release\iris.exe run projects/self_evolving_scanner/test_recon_live.iris
```

## What to look for

- `iris evolve-search` prints the best law it found.
- `iris evolve` reports `7/7 gates` and the canary error improvement, or the
  harness prints `gate refused promotion` with the measured convergence gap.
- The last lines show `telemetry.before.json` and `telemetry.after.json`,
  including `fingerprints`, `os`, `dns`, `dns_subdomains`, and `findings`.

## What was observed (verified runs, Windows)

Promotion run:

```text
scanned 3 ports on 127.0.0.1: 1 open, 1 banners, 4102 ms; policy timeout 1000 ms
  19500/tcp http nginx 1.24.0 (high)
script findings: 1
  [info] http_server on 19500: HTTP server advertises a Server header -- HTTP/1.1 200 OK
== telemetry: mean RTT 1367.333 ms, banner-hit ratio 1.00
== derived 12 canary cases from live telemetry
promoted policy generation 2 after 7/7 gates
  safety_constitution: pinned constitution accepted 12 cases
  shadow_canary: exact 0/12 vs baseline 0/12; absolute error 1087961 vs 1622731
  verified_activation: generation 2 materialized and installed in the verified dispatch slot
== promoted evolved law into policy.iris ==
```

Next run, with the promoted law already installed:

```text
scanned 3 ports on 127.0.0.1: 1 open, 1 banners, 4086 ms; policy timeout 1000 ms
  19500/tcp http nginx 1.24.0 (high)
os guess: Windows (low) -- ICMP TTL 128 suggests Windows
script findings: 1
  [info] http_server on 19500: HTTP server advertises a Server header -- HTTP/1.1 200 OK
== gate refused promotion: the deployed law is already within 0.000091 ms/case of the canary target
== treating this as convergence; keeping policy.iris (candidate error 1087961 vs baseline 1087961)
```

The installed law is a piecewise timeout controller:

```iris
(((-199.99905955644084088) * (if x0 > 0.0 { (-3.75002023038718812) } else { x1 })) + 249.99949289825610776)
```

i.e. for any measured RTT above zero it asks for the full (trusted-clamped)
1000 ms banner timeout; at zero RTT it scales the timeout by banner-hit ratio.
The constitution is pinned by SHA-256 and enforced again at the point of use in
`scanner.iris`, so even an out-of-range evolved output is clamped to 0..1000 ms.

DNS was verified separately against `example.com`:

```text
queries=7 errors=1 wildcard=0
records: A/AAAA for example.com, MX (root), NS elliott/hera.ns.cloudflare.com,
         SOA elliott.ns.cloudflare.com / dns.cloudflare.com
subdomains: www.example.com -> 2 IPv6 + 2 IPv4
```

The one error is the local resolver timing out on TXT; the other six queries
succeeded. The subdomain sweep correctly refused to treat IPv6 answers as A.

## Test coverage

- `test_recon.iris` — offline assertions for target validation, header and
  product parsing, banner classification, TTL parsing, DNS answer parsing
  against captured `nslookup` output, script-config validation, OS hint rules,
  and JSON shape.
- `test_recon_live.iris` — loopback assertions for fingerprinting
  (`nginx 1.24.0`), OS detection, injection-shaped target rejection,
  matching/negative/closed-port script rules, and JSON round-trip.
- `verify.py` — starts the banner server, runs both test files, and kills the
  whole process tree (`iris run` compiles a child executable, so terminating
  only the `iris` parent would orphan the listener).

## Limits (honest comparison)

- **Not "better than nmap/Amass" in breadth.** This remains a TCP connect
  scanner with banner grabs and a small heuristic recon layer.
- **Version fingerprinting is shallow.** Rules exist for HTTP `Server:` headers,
  SSH banners, vsFTPd, SMTP `ESMTP` greetings, Redis `INFO`, and port-only
  guesses for MySQL/Telnet. There is no signature database, no SMB/RPC/SNMP
  decoding, no TLS certificate parsing, and no retry/probe ordering like nmap's
  service scan. Ports 443/8443/9443 are labelled `tls` **by convention only**;
  no TLS handshake is performed.
- **OS detection is three weak heuristics, not stack fingerprinting.** IRIS has
  no raw sockets, so there is no TCP/IP option fingerprinting and no crafted
  packet probing. Banner strings are build hints (a Linux package string can
  appear on any host), common ports are conventions, and ICMP TTL is decremented
  per hop and broken by tunnels/NAT. Confidence is capped at `medium`; when the
  signals disagree the result is downgraded to `low` with the conflict recorded.
  Reliable results require a LAN or loopback and are still only a guess.
- **The script engine is NSE-inspired, not NSE-compatible.** It runs a fixed set
  of read-only request templates (`banner`, `http_head`, `http_get`,
  `redis_info`, `smtp_ehlo`, `ftp_greeting`, `memcached_stats`) matched by
  case-insensitive substring. There is no Lua, no vulnerability library, no
  brute force, and no write action. Multiple rules on one port re-probe it.
- **DNS enumeration shells out to `nslookup`.** It supports A/AAAA, MX, NS, TXT
  and SOA, plus an optional single-label wordlist with a wildcard check and a
  500-label cap. It does not attempt zone transfers, DNSSEC validation, or
  resolver selection. The parser was verified against English Windows
  `nslookup` output; localized output may not parse. DNS is opt-in
  (`SCAN_DNS`) and is **not** part of the loopback default run.
- **`shell()` does not quote arguments.** Every path that interpolates a target
  into a shell command goes through `safe_target` first, which accepts only
  hostname/IP characters and rejects a leading `-`. Without that check, the
  target would be a command-injection vector.
- **IRIS's `tcp_connect` is a blocking OS connect with no connect timeout**, so
  unresponsive hosts can stall a probe for seconds; nmap's parallel,
  timeout-controlled scans are much faster on large ranges. Recon runs
  sequentially, one port at a time.
- Evolution here happens **between scans** (measure → evolve → promote →
  rescan), not mid-scan hot-swap like `iris evolve-live`. The recon phase is not
  evolved; only the banner timeout policy is.

Use `projects/evolving_cart_controller` for a demonstration of hot-swapping
code while a running loop continues.

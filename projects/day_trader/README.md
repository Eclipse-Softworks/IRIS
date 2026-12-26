# IRIS Wall Street Multi-Asset Autonomous Trading Desk (`projects/day_trader`)

A continuous, persistent, bidirectional (**LONG & SHORT**) Wall Street autonomous trading system in IRIS covering **Crypto (`BTCZAR`, `ETHZAR`, `SOLZAR`)**, **Forex (`USDZAR`, `EURUSD`, `GBPUSD`)**, and **US & JSE Equities (`NVDA`, `SPY`, `NPN.JO`)**, accounted in **South African Rands (`R10,000.00` paper default)**.

It continuously polls live market quotes (`VALR`, `Luno`, `Binance`, `Yahoo Finance v8`), forms/resyncs live OHLCV candles, queries and updates a **persistent 12D Market Regime Vector Database (`regime_vectors.vdb`)** via cosine k-NN, persists every asset's balance, open positions, and evolved weights (`brain_<SYM>.db` + `trade_journal.jsonl`), self-evolves live every 12 ticks (or on loss streaks) across **32 Wall Street strategy archetypes**, and gates every trade through `std.evolve`'s SHA-256-pinned Risk Constitution.

## Start with a simulated session

On Windows, run these commands from the repository root. Build the compiler from this checkout so the app includes the runtime fix for concurrent chart rendering and training. The simulation uses generated prices and paper balances.

```powershell
cargo build --release --locked --bin iris
cargo build --release --locked -p iris_ui_host -p iris_evolve_host -p iris_net_tls
$env:Path = "$PWD\target\release;$env:Path"
iris run projects/day_trader/main.iris -- --sim --panel risk
iris run projects/day_trader/main.iris -- --sim --desk
```

To package Windows builds, run `projects\day_trader\package-windows.ps1` from PowerShell. Extract `dist\IRIS-Day-Trader.zip` to a writable directory, keep its contents together and run **Start simulation.cmd**. It sets the working directory so the app can find its strategy policy, data folder and audit directory. Running the EXE directly opens the network-backed paper desk by default.

**The desktop UI uses paper balances.** Selecting **Live feed** requests public quotes. The separate VALR broker CLI includes a real-order mode. Keep broker credentials and real-cash flags out of simulations. The program rejects `--sim` combined with broker execution or real-cash arming.

The desktop opens paper accounts first, then fetches history and trains in the background. A waiting chart means price data has not arrived. The side panel shows longer updates. You can switch tabs, inspect the chart and pause while a request runs. Pause stops new automatic refreshes and lets the current update finish. If the desk is busy, it declines manual orders and resets so they cannot execute later against a changed price. Wait for the update to finish and try again.

### Deriv MT5 demo on Windows

The MT5 runner is a separate console program. The paper desk and the VALR CLI never route orders to MT5. Install the [Deriv terminal](https://deriv.com/trading-platforms/mt5/download), log in to **Deriv-Demo** there, then use the same login and server on your phone. Keep passwords in MT5. The runner uses the terminal's current session and never asks for the password.

With IRIS on PATH and 64-bit Python 3.13 installed, run the following from the repository root. Setup reuses the dedicated Python runtime on this computer or creates a virtual environment with the official MetaTrader5 package.

```powershell
.\projects\day_trader\setup-mt5.ps1
& "$env:LOCALAPPDATA\IRIS\DayTrader\MT5 Preview.cmd"
```

Preview is read-only for orders. It reports account equity change, account floating P/L and open IRIS trades. Balance changes may include other activity. The phone's **Trade** tab lists open positions and **History** lists completed deals. The Windows terminal must remain running and connected for the local strategy to monitor prices. If installed elsewhere, supply `--terminal` with the full path to `terminal64.exe` when running `mt5_demo.py`.

**MT5 Demo Trial.cmd** in the same folder can open one demo position. It requires Algo Trading enabled in MT5, external Python trading permitted, a verified Deriv-Demo login and a matching login number entered for the run. Never enable automated trading on a different account for this project. The trial refuses any existing position or pending order. Each launcher monitors for 15 minutes. Ctrl+C ends monitoring and disarms new entries. Closing the runner does not close an open position. Manage it in MT5.

The launchers select GBPUSD. The Python runner also accepts `--symbol EURUSD`, `--minutes 0` for a single check, and `check`, `preview` or `demo` as the mode. The IRIS helper scores the last 120 closed five-minute candles with the learner's fixed fast momentum candidate. It checks trend direction, rate of change and efficiency. This is a separate demo strategy with no promise of profit. It does not use saved paper balances or paper model promotions.

Each entry is 0.01 lot. Quotes must be at most 20 seconds old and the spread at most 2 basis points. The requested stop distance accounts for volatility, broker minimums and spread. The requested target distance is twice the stop distance. Estimated loss at the stop must be at most 0.25% of the lower of balance and equity. Execution prices, gaps and costs can change outcomes. The runner checks both protective levels after a fill. If it reports an unconfirmed fill or missing protection, inspect the position and history in MT5 immediately. It never retries automatically. After reconciling the position and history, archive the corresponding `.pending` file in `%LOCALAPPDATA%\IRIS\DayTrader\attempts` before another trial. Keep the per-candle JSON records to prevent repeat orders.

### Review a paper session

- Choose **40**, **80** or **160 bars** by cycling the range button. Hover over a candle to read its bar number, open, high, low, close and volume. Toggle the fast and slow EMA lines together and show or hide volume bars.
- Click **Equity** to switch to drawdown. Each plotted sample uses the highest equity seen up to that point in the retained history of up to 240 samples. Changing chart range only changes what is visible. The account's maximum drawdown statistic covers its own longer history.
- Open **Risk** to see the active sleeve's session equity, remaining room to its 2.5% loss limit, cash, collateral, exposure, fees and realized results. At the limit, new paper entries are blocked and closing remains available. The reference is local to the session and resets with the paper account.
- Open **Ledger** to cycle between all fills, entries and exits. Use **Older** and **Newer** to page through up to 120 recent fills. **Export CSV** saves all matching retained fills, newest first, as `paper-fills-N.csv` in the active data directory. It selects an unused filename. The full persisted journal is separate.
- Choose the initial view with `--panel trade|desk|model|ledger|risk`. Use `--sim --desk` for a six-asset simulation. The plain `--desk` CLI mode runs the existing portfolio analysis. In a six-sleeve session the chart preferences follow each asset.

Create a PNG without opening a window with `iris run projects/day_trader/main.iris -- --sim --panel risk --headless-snapshot paper-risk.png`.

---

## Architecture

```mermaid
flowchart LR
    FEEDS["Live Multi-Asset Feeds\nVALR/Luno + Binance ZAR (Crypto)\nYahoo v8 Live OHLCV (Forex, US & JSE Stocks)"] --> FEAT["Wall Street Feature Engine\nEMA-8/21/55, RSI-14, BB Z, VWAP,\nATR-14, Kaufman ER, Donchian Channel"]
    FEAT --> VDB["Persistent 12D Vector DB\n(regime_vectors.vdb — Cosine k-NN)\nRecalls Outcomes + Winning Strategies"]
    FEAT --> LRN["32-Archetype Live Learner\n720-Bar History + 3-Fold Purged Walk-Forward\nSmall-Profit Archetypes & Fee-Safe Profit Lock"]
    VDB -- "Alpha Bias + Strategy Seed" --> LRN
    LRN -- "Synthesizes Bidirectional IRIS Code" --> EVO["std.evolve 7-Gate Coordinator\nLONG & SHORT Constitution (risk_gov.iris)"]
    CONST["SHA-256 Pinned Risk Constitution\n(strategy_policy/constitution.iris)"] --> EVO
    EVO -- "Verified BUY/SELL/SHORT/COVER + HMAC" --> BROKER["Asset-Cost Paper Broker\nCrypto 10bp | US Eq 2bp | FX 0.5-1bp | JSE 10bp\nPersists brain_<SYM>.db & trade_journal.jsonl"]
    BROKER --> UI["Native paper desk\nPrice, volume, equity, risk and fill history"]
```

---

## Persistent Storage & Vector DB

All runtime state persists across restarts inside `projects/day_trader/data/` (or a custom `--data-dir <path>`):

- **`regime_vectors.vdb`**: Native 12D L2-normalized market regime vector database (`ema_spread`, `macro_trend`, `rsi`, `bb_z`, `roc_5`, `atr`, `vwap_dev`, `efficiency_ratio`, `donchian_pos`, `vol`, `asset_class`, `trend_sign`). Stores two entry kinds:
  - `kind = 0` (**Trade Outcomes**): Every closed `SELL` / `COVER` / stop fill records entry embedding, direction, realized ZAR PnL, and basis-point reward. Before every decision, cosine k-NN (`sim >= 0.50`, weighted toward same symbol & asset class) computes an `alpha_bias` adjustment (`[-22, +22]`).
  - `kind = 1` (**Promoted Regime Strategies**): Winning walk-forward strategies store their regime embedding + all 19 learned `StrategyParams`. When a similar regime returns (`sim >= 0.72`), `evolve_params_with_seed_asset` seeds the search directly from the recalled winner.
- **`brain_<SYM>.db` / `desk_brain_<SYM>.db`**: Per-asset snapshot of `Account` (cash, LONG/SHORT open `pos_qty`, `short_collateral`, trailing stop/TP, Profit Factor, fees, drawdown) and evolved `LearnerState` (`params`, `best_params`, `best_oos_pnl`, `episodes_trained`). Multi-asset `--auto-trade` isolates its 6 equal sleeves under `desk_brain_<SYM>.db` so single-asset desktop balances (`brain_<SYM>.db`) never mix with desk sleeves; pass `--reset-brains` to reset sleeve balances cleanly while keeping `regime_vectors.vdb`.
- **`audit_<SYM>.jsonl`**: Independent per-sleeve SHA-256 hash-chained `std.evolve` audit log so one asset's promotion or rollback never affects other sleeves.
- **`trade_journal.jsonl`**: Append-only JSONL ledger of every executed fill with Rand equity and Vector DB recall metrics (`vdb_sim`, `vdb_bias`).

---

## Measured Results & Honest Limits

| Capability | Grade | Observed Result | Bounds & Limits |
|---|---|---|---|
| **Continuous Multi-Asset Auto-Trading, Market-Hours Guard & Per-Sleeve Governance (`--auto-trade`)** | **Verified** | Verified across 3 sequential live runs (`--balance 10000`, `sleeve_cap=R1,666.67`, `desk_brain_*` isolation, per-sleeve `audit_*.jsonl`): Cold Run 1 connected **6/6 live feeds**, marked closed equity markets (`NVDA`, `SPY`, `NPN.JO`) `[CLOSED]` with **0.0 signal drift** across cycles, tracked live VALR midpoint on `BTCZAR` (`R826,655.50` -> `R827,196.50`), opened a `Gen v2` `BTCZAR` `BUY`, and verified `54` audit recs (`promoted=3/6`). Warm Run 2 resumed `6/6` brains (`vdb_loaded=3 -> 7`, `promoted=4/6`, `eq=R9,999.52`, `96` audit recs) without downgrading promoted sleeves to `Gen v1`. Run 3 with `--reset-brains` cleanly reset all 6 sleeves to `R1,666.67` while preserving `vdb_loaded=7 -> 11` (`138` audit recs). | Pure exact cosine scan over `.vdb` (compacts from `>2000` down to newest `1500` vectors). Closed equity sessions re-check Yahoo Finance every 12 cycles; live FX/Stock spreads use `asset_cost_bps` rather than L2 book depth. |
| **Multi-Asset Wall Street Portfolio Desk (`--desk`, Real-Cash Cost-Gated Engine + 1.25x Stress Gate)** | **Verified** | Using `720` live candles (`504` dev with 3 purged rolling validation folds + **1.25x real-cash friction stress gate**, **`216` untouched blind holdout**, unpromoted sleeves stand down in cash): **`1h` 9-day crash holdout** (`6/6` live): **`R10,000.00 -> R10,030.09` (`+R30.09`, `0` losing sleeves, `BTCZAR` `8/14` wins, `PF=1.6`, `1.7%` DD)** while Buy-and-Hold crashed **`-R1,173.12` (`-11.7%`)** (`BTCZAR -R348.98`, `NVDA -R641.51`); **`15m` holdout**: **`R10,000.00 -> R10,003.23` (`+R3.23`, `0` losing sleeves, `BTCZAR` `9/14` wins, `PF=1.1`, `1.5%` DD)** vs Buy-and-Hold **`-R37.27`**. Verified `36` SHA-256 audit records with zero compiler warnings. | Strict 3-fold + 1.25x friction stress gating intentionally keeps sleeves without validated edge in cash (`5/6` stood down on choppy dev windows); live FX/Stock spreads use `asset_cost_bps` rather than full L2 orderbook depth; historical blind gains never guarantee future live cash returns. |
| **Individual Live Walk-Forward (`NVDA`, `BTCZAR`, 720-Bar Purged Split)** | **Verified** | Standalone `--train --interval 15m --balance 10000` (4 eps, `504` dev / `216` blind) with small-profit compounding & fee-safe profit-lock stop ratchet: `NVDA` promoted `Gen v2` **`val_pnl=R103.77` -> `blind_test_pnl=+R3.09`** (`PF=1.0`, `26` trades, `9/26` wins, `1.4%` dd vs B&H **`-R1,423.19`**); `BTCZAR` promoted `Gen v2` **`val_pnl=R85.49` -> `blind_test_pnl=-R24.06`** (`PF=0.8`, `9` trades, `3/9` wins, `0.7%` dd vs B&H `+R1,102.32`). | `--auto-trade --cycles 3 --poll-ms 1500 --balance 10000 --data-dir target\day_trader_wf_auto` connected `6/6` sleeves (`vdb_end=1`, `50` audit recs, `R9,998.96`, open `BTCZAR`/`NVDA`/`SPY` `SHORT`s). Positive blind alpha remains regime-dependent under live fees (`BTCZAR` shifted `-R24.06` vs earlier `+R26.17` at a different market snapshot). |
| **5-Window 1,000-Bar Rolling Quant Audit (`--quant-audit`, Gap-Through Stops + Short Carry + Monte Carlo)** | **Verified** | Across 1,000 live `1h` bars (`5` non-overlapping strictly-blind rolling windows = `509–575` unseen hours, gap-through stop fills, short borrow/funding carry, `1.25x` stress check): **6-Asset Desk** (`R10,000` -> **`R10,070.20`, `+R70.20`**, `stress1.25x=+R54.29`, **`115` blind trades**, `PF=1.2`, `Payoff=1.6`, **`Sharpe=2.7`**, **`Sortino=5.6`**, **`Calmar=3.3`**, **`MC P(profit)=77.3%`**, **`MC p95 DD=1.5%`**) while Buy-and-Hold crashed **`-R1,430.26` (`-14.3%`)**. **`NVDA` sleeve alone passed all 7 quant graduation gates** (`35` blind trades, `57.1%` WR, `PF=2.6`, `Sharpe=8.3`, `t=2.0`, `DD=1.8%`, `MC P=99.3%`, `+R161.88` vs `-R620.76` B&H), while `NPN.JO` (`-R54.76`, `7.7%` WR) and `USDZAR` (`-R24.79`) kept the 6-asset portfolio verdict honestly at **`PAPER_ONLY_NOT_READY`**. RSA Spot-Only+Maker `BTCZAR` (`--spot-only --maker`) stood down on 4/5 crash folds (`-R29.03` / `-0.3%` vs `-R2,979.87` / `-29.8%` B&H). | `quant_metrics.iris` enforces 7 strict gates (`trades>=30`, `pnl>0`, `stress1.25x>0`, `PF>=1.25`, `Sharpe>=0.80`, `t>=1.65`, `MC_P>=75%`, `DD<5%`, `p95DD<9%`). Historical blind audits do not guarantee future live cash returns, and no broker API order routing is connected yet. |
| **VALR RSA Spot Live-Ready Broker Bridge (`broker_valr.iris`, `--broker-check`, `--live-broker valr`, `--audit-journal`)** | **Verified** | Pure-IRIS RFC-6234 SHA-512 & RFC-2104 HMAC-SHA512 verified bit-for-bit against NIST FIPS 180-4, RFC 4231, and .NET VALR signatures. Live `--broker-check --symbol BTCZAR --max-live-zar 200` verified real VALR `/v1/public/pairs` rules (`active=YES`, `min_zar=R10.00`, `tick=R1.00`, `dec=8`), live VALR orderbook (`spread=2.9bp`), dry-run post-only Maker order rounding & HMAC-SHA512 signing (`notional=R70.00`), and live `--audit-journal` graduation check. 2-cycle `--live-broker valr` dry-run loop verified `std.evolve` audit (`6` recs) and fail-closed standby (`DRY_RUN_SAFE`). | Defaults to `DRY_RUN` always; live order transmission requires `--arm-real-cash`, `VALR_API_KEY` + `VALR_API_SECRET` env vars, live balance reconciliation, `--max-live-zar`, and either a 7/7 graduated paper journal or explicit `--force-pilot`. Live real-money order placement on VALR (`POST /v1/orders/limit` with live API keys) has not been executed with real funds. |
| **Paper desk regression tests** | **Offline** | The 19 tests cover startup before the first quote, input during training, desktop updates, paper execution, session continuity, drawdown, ledger filtering and CSV escaping, the UI, governance and the existing broker fixtures. | These tests do not place real orders or validate returns on live markets. |

---

## Quickstart Commands (Windows PowerShell)

```powershell
$env:IRIS_EVOLVE_LIB = "$PWD\target\debug\iris_evolve_host.dll"
$env:IRIS_TLS_LIB    = "$PWD\target\debug\iris_net_tls.dll"

# 1. Run all 16 offline tests
.\target\debug\iris.exe test projects\day_trader\main.iris

# 2. Run pre-flight VALR exchange doctor, live paper journal graduation audit, and dry-run VALR Maker loop
.\target\debug\iris.exe run projects\day_trader\main.iris -- --audit-journal
.\target\debug\iris.exe run projects\day_trader\main.iris -- --broker-check --symbol BTCZAR --max-live-zar 200
.\target\debug\iris.exe run projects\day_trader\main.iris -- --live-broker valr --symbol BTCZAR --max-live-zar 200 --interval 1h --poll-ms 5000

#    To arm real VALR Spot Maker orders (only after setting VALR_API_KEY & VALR_API_SECRET and verifying --broker-check):
#    $env:VALR_API_KEY    = "<your-valr-key>"
#    $env:VALR_API_SECRET = "<your-valr-secret>"
#    .\target\debug\iris.exe run projects\day_trader\main.iris -- --live-broker valr --arm-real-cash --max-live-zar 200 --symbol BTCZAR --interval 1h --poll-ms 5000

# 3. Run the 1,000-bar 5-window institutional quant audit (Sharpe/Sortino/t-stat/Monte Carlo + Graduation Verdict)
.\target\debug\iris.exe run projects\day_trader\main.iris -- --quant-audit --interval 1h --balance 10000
.\target\debug\iris.exe run projects\day_trader\main.iris -- --quant-audit --single --symbol BTCZAR --spot-only --maker --interval 1h --balance 10000
.\target\debug\iris.exe run projects\day_trader\main.iris -- --quant-audit --single --symbol NVDA --interval 1h --balance 10000

# 2. Launch the interactive 60 FPS 6-Sleeve Live Multi-Asset Desk GUI (trades BTCZAR, EURUSD, USDZAR, NVDA, SPY, NPN.JO live + Desk (6) switcher + CLOSED badge)
.\target\debug\iris.exe run projects\day_trader\main.iris -- --balance 10000 --interval 15m

#    Optional: fresh equal R1,666.67 sleeves (keeps regime_vectors.vdb!) or single-asset GUI
.\target\debug\iris.exe run projects\day_trader\main.iris -- --reset-brains --balance 10000 --interval 15m
.\target\debug\iris.exe run projects\day_trader\main.iris -- --single --symbol BTCZAR --balance 10000

# 3. Run headless continuous multi-asset auto-trading daemon with isolated desk sleeves & Vector DB
.\target\debug\iris.exe run projects\day_trader\main.iris -- --auto-trade --balance 10000 --poll-ms 3000 --interval 15m

#    Optional: reset sleeve balances cleanly (keeps regime_vectors.vdb!) / bounded cycles / single ticker
.\target\debug\iris.exe run projects\day_trader\main.iris -- --auto-trade --reset-brains --balance 10000 --poll-ms 3000 --interval 15m
.\target\debug\iris.exe run projects\day_trader\main.iris -- --auto-trade --cycles 10 --poll-ms 2000 --data-dir projects\day_trader\data
.\target\debug\iris.exe run projects\day_trader\main.iris -- --auto-trade --single --symbol NVDA --balance 10000

# 4. Walk-forward evaluate & promote on a single asset (BTCZAR, EURUSD, USDZAR, NVDA, SPY, NPN.JO)
.\target\debug\iris.exe run projects\day_trader\main.iris -- --train --symbol NVDA --interval 15m --balance 10000
```

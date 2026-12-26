"""Local Deriv MT5 demo runner. No password input, remote bridge or real mode."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

HOME = Path(os.environ.get("LOCALAPPDATA", Path.home())) / "IRIS" / "DayTrader"
TERMINAL = Path(os.environ.get("ProgramFiles", r"C:\Program Files")) / "MetaTrader 5 Terminal" / "terminal64.exe"
SYMBOL = "EURUSD"
LOTS = 0.01
MAGIC = 491705
PERIOD = 300
MAX_SPREAD_BP = 2.0


class Blocked(Exception):
    pass


class WaitForQuote(Blocked):
    """Transient market conditions. No order has been attempted."""


def require(condition, message):
    if not condition:
        raise Blocked(message)


def identity(mt, expected=None, trading=False):
    t = mt.terminal_info()
    a = mt.account_info()
    require(t and t.connected and a, "Sign in to your Deriv demo in the terminal first.")
    require(a.trade_mode == mt.ACCOUNT_TRADE_MODE_DEMO and a.login > 0
            and a.server.casefold() == "deriv-demo"
            and a.company.casefold().startswith("deriv"),
            "Only a verified Deriv-Demo account is allowed.")
    key = (a.login, a.server, a.company, a.currency)
    require(expected is None or key == expected, "Account changed. Stopping.")
    require(math.isfinite(a.equity) and math.isfinite(a.balance)
            and min(a.balance, a.equity) > 0, "Invalid account funds.")
    if trading:
        require(t.trade_allowed and not t.tradeapi_disabled and a.trade_allowed
                and a.trade_expert, "Automated orders disabled in MT5 or by the broker.")
    return key, a


def flat(mt):
    orders, positions = mt.orders_get(), mt.positions_get()
    require(orders is not None and positions is not None, "Cannot verify existing exposure.")
    require(not orders and not positions, "Account has open positions or pending orders. Monitoring only.")


def history(mt, now):
    # MT5 bar zero is still forming. Use the last 120 completed five-minute bars.
    rows = mt.copy_rates_from_pos(SYMBOL, mt.TIMEFRAME_M5, 1, 120)
    require(rows is not None and len(rows) == 120, f"Waiting for 120 closed {SYMBOL} M5 candles.")
    data = []
    for row in rows:
        stamp = int(row["time"])
        o, h, low, c = (float(row[k]) for k in ("open", "high", "low", "close"))
        vol = int(row["tick_volume"])
        require(all(math.isfinite(v) and v > 0 for v in (o, h, low, c))
                and low <= min(o, c) <= max(o, c) <= h and vol >= 0
                and (not data or stamp > data[-1][0]), "Invalid candle data.")
        data.append([stamp, o, h, low, c, vol])
    require(PERIOD <= now - data[-1][0] < 2 * PERIOD, "Stale or unfinished candle.")
    return data


def signal(rows, exe):
    with tempfile.TemporaryDirectory(prefix="iris-mt5-") as wd:
        Path(wd, "candles.json").write_text(json.dumps(rows, separators=(",", ":"),
                                                     allow_nan=False), encoding="ascii")
        proc = subprocess.run([str(exe.resolve())], cwd=wd, capture_output=True, text=True,
                              timeout=10, check=False)
    parts = proc.stdout.split()
    require(proc.returncode == 0 and len(parts) == 3 and parts[0] in ("BUY", "SELL", "HOLD"),
            "IRIS returned no valid signal.")
    score, atr = map(float, parts[1:])
    require(-100 <= score <= 100 and 0 <= atr < 10000, "Invalid signal metrics.")
    return parts[0], score, atr


def quote(mt, now):
    tick = mt.symbol_info_tick(SYMBOL)
    if not (tick and 0 <= now - tick.time <= 20 and 0 < tick.bid <= tick.ask
            and math.isfinite(tick.ask)):
        raise WaitForQuote("Waiting for a fresh bid and ask.")
    spread_bp = (tick.ask - tick.bid) / tick.bid * 10000
    if spread_bp > MAX_SPREAD_BP:
        raise WaitForQuote(f"Spread {spread_bp:.2f} bp exceeds {MAX_SPREAD_BP:.2f} bp. Waiting.")
    return tick


def build_request(mt, a, side, atr, now):
    info = mt.symbol_info(SYMBOL)
    tick = quote(mt, now)
    require(info and tick and info.name == SYMBOL and info.trade_mode == mt.SYMBOL_TRADE_MODE_FULL,
            f"{SYMBOL} must allow trading in both directions.")
    require(info.volume_min <= LOTS <= info.volume_max and info.volume_step > 0
            and math.isclose(LOTS / info.volume_step, round(LOTS / info.volume_step)),
            "Broker does not support 0.01 lots.")
    # SYMBOL_ORDER_MARKET, SYMBOL_ORDER_SL and SYMBOL_ORDER_TP.
    require(info.order_mode & 49 == 49, "Market orders with stop and target are required.")
    require(side in ("BUY", "SELL") and atr > 0, "No directional signal.")
    buy = side == "BUY"
    direction = 1 if buy else -1
    kind = mt.ORDER_TYPE_BUY if buy else mt.ORDER_TYPE_SELL
    entry = tick.ask if buy else tick.bid
    spread = tick.ask - tick.bid
    step = info.trade_tick_size
    require(step > 0 and info.point > 0, "Invalid tick size.")
    distance = max(entry * atr * 1.5 / 10000,
                   info.trade_stops_level * info.point + spread + 2 * step, 5 * spread)
    require(0 < distance / entry <= 0.01, "Stop distance outside demo limits.")
    distance = math.ceil(distance / step) * step
    stop = round(entry - direction * distance, info.digits)
    target = round(entry + direction * distance * 2, info.digits)
    loss = mt.order_calc_profit(kind, SYMBOL, LOTS, entry, stop)
    require(loss is not None and 0 < -loss <= 0.0025 * min(a.balance, a.equity),
            "Estimated loss at the stop exceeds 0.25% or is unavailable.")
    if info.filling_mode & 1:
        filling = mt.ORDER_FILLING_FOK
    elif info.filling_mode & 2:
        filling = mt.ORDER_FILLING_IOC
    else:
        require(info.trade_exemode != mt.SYMBOL_TRADE_EXECUTION_MARKET, "Unsupported fill mode.")
        filling = mt.ORDER_FILLING_RETURN
    return dict(action=mt.TRADE_ACTION_DEAL, symbol=SYMBOL, volume=LOTS,
                type=kind, price=entry, sl=stop, tp=target, deviation=10,
                magic=MAGIC, comment="IRIS demo", type_time=mt.ORDER_TIME_GTC,
                type_filling=filling)


def submit_once(mt, key, side, atr, bar, directory, clock=time.time):
    # A durable claim before sending prevents duplicate submissions after a timeout or restart.
    digest = hashlib.sha256(repr(key).encode()).hexdigest()[:24]
    directory.mkdir(parents=True, exist_ok=True)
    pending = directory / (digest + ".pending")
    ticket = directory / f"{digest}-{bar}.json"
    require(not ticket.exists(), "This candle already has an order attempt.")
    try:
        with pending.open("x", encoding="ascii") as f:
            f.write(str(bar))
            f.flush()
            os.fsync(f.fileno())
    except FileExistsError:
        raise Blocked("Unresolved attempt. Inspect MT5 History before clearing the pending file.")
    sent = False
    try:
        _, account = identity(mt, key, trading=True)
        flat(mt)
        order = build_request(mt, account, side, atr, clock())
        check = mt.order_check(order)
        require(check is not None and check.retcode == 0, "MT5 preflight declined this order.")
        flat(mt)
        identity(mt, key, trading=True)
        quote(mt, clock())
        require(PERIOD <= clock() - bar < 2 * PERIOD, "Candle changed during preflight.")
        with ticket.open("x", encoding="ascii") as f:
            json.dump(dict(side=side, bar=bar, stop=order["sl"], target=order["tp"]), f)
            f.flush()
            os.fsync(f.fileno())
        identity(mt, key, trading=True)
        sent = True
        result = mt.order_send(order)
        require(result and result.retcode == mt.TRADE_RETCODE_DONE and result.deal > 0,
                "Fill unconfirmed. Check MT5 History. Automatic retry blocked.")
        positions = mt.positions_get(symbol=SYMBOL)
        require(positions and len(positions) == 1 and positions[0].magic == MAGIC
                and math.isclose(positions[0].sl, order["sl"], abs_tol=1e-8)
                and math.isclose(positions[0].tp, order["tp"], abs_tol=1e-8),
                "Check MT5 immediately. Could not verify the position and both protective levels.")
        pending.unlink()
        return result.deal
    finally:
        if not sent:
            pending.unlink(missing_ok=True)


def monitor(mt, args):
    key, initial = identity(mt)
    print(f"Verified Deriv demo ending {str(key[0])[-4:]} | {initial.currency}")
    print(f"Balance {initial.balance:.2f}   Equity {initial.equity:.2f}")
    t = mt.terminal_info()
    print("Automated orders", "enabled" if t.trade_allowed and not t.tradeapi_disabled
          and initial.trade_allowed and initial.trade_expert else "disabled")
    print("Mode", args.mode, f"| {SYMBOL} five-minute candles | Ctrl+C to stop")
    if args.mode == "check":
        return
    require(mt.symbol_select(SYMBOL, True), f"{SYMBOL} unavailable on this account.")
    armed = args.mode == "demo"
    if armed:
        print("One demo order maximum. Exiting leaves any open position with its broker stops.")
        require(input("Type the demo login number to arm this session: ").strip() == str(key[0]),
                "Login did not match. No order sent.")
        identity(mt, key, trading=True)
        flat(mt)
    last_bar = None
    deadline = time.monotonic() + args.minutes * 60
    while True:
        _, a = identity(mt, key)
        positions = mt.positions_get()
        require(positions is not None, "Could not read open positions.")
        print(time.strftime("%H:%M:%S"), f"balance {a.balance:.2f}  equity {a.equity:.2f}  "
              f"open P/L {a.profit:+.2f}  account equity change {a.equity-initial.equity:+.2f} {a.currency}",
              flush=True)
        for p in positions:
            if p.magic == MAGIC:
                side_label = "BUY" if p.type == mt.POSITION_TYPE_BUY else "SELL"
                print(f"IRIS #{p.ticket} {p.symbol} {side_label} {p.volume:.2f} lots  "
                      f"entry {p.price_open:.5f}  now {p.price_current:.5f}  "
                      f"SL {p.sl:.5f}  TP {p.tp:.5f}  P/L {p.profit:+.2f} {a.currency}", flush=True)
        rows = history(mt, time.time())
        bar = rows[-1][0]
        if last_bar != bar:
            last_bar = bar
            side, score, atr = signal(rows, args.engine)
            print(f"{SYMBOL} M5   {side}   score {score:.2f}   ATR {atr:.2f} bp", flush=True)
        try:
            tick = quote(mt, time.time())
            print(f"Bid {tick.bid:.5f}   Ask {tick.ask:.5f}", flush=True)
            if armed and side != "HOLD" and (args.minutes == 0 or time.monotonic() < deadline):
                deal = submit_once(mt, key, side, atr, bar, HOME / "attempts")
                armed = False
                print(f"Demo deal {deal} confirmed. Monitoring only.", flush=True)
        except WaitForQuote as exc:
            print(exc, flush=True)
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return
        time.sleep(min(15, remaining))


def main():
    global SYMBOL
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", nargs="?", default="check", choices=("check", "preview", "demo"))
    parser.add_argument("--terminal", type=Path, default=TERMINAL)
    parser.add_argument("--symbol", choices=("EURUSD", "GBPUSD"), default="EURUSD")
    parser.add_argument("--engine", type=Path, default=Path(__file__).with_name("mt5_signal.exe"))
    parser.add_argument("--minutes", type=int, choices=range(0, 61), default=15, metavar="0..60",
                        help="Monitoring period in minutes. Zero checks once.")
    args = parser.parse_args()
    SYMBOL = args.symbol
    require(args.terminal.is_file(), "Deriv terminal not found. Install it or set --terminal.")
    import MetaTrader5 as mt
    try:
        require(mt.initialize(str(args.terminal), timeout=15000), "Open MT5 and sign into Deriv-Demo.")
        monitor(mt, args)
    finally:
        mt.shutdown()


if __name__ == "__main__":
    try:
        main()
    except (Blocked, OSError, ValueError, subprocess.TimeoutExpired, EOFError) as exc:
        print(f"Stopped. {exc}", file=sys.stderr)
        sys.exit(1)
    except KeyboardInterrupt:
        print("Stopped. Check the Trade tab for any open demo position.")

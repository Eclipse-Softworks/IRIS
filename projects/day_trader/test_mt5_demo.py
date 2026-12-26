"""Offline fixtures only. No tests call the MetaTrader5 connector."""
from pathlib import Path
from types import SimpleNamespace as Record
import tempfile
import unittest

import mt5_demo as d


class Terminal:
    ACCOUNT_TRADE_MODE_DEMO = 0
    SYMBOL_TRADE_MODE_FULL = 4
    ORDER_TYPE_BUY, ORDER_TYPE_SELL = 0, 1
    ORDER_FILLING_FOK, ORDER_FILLING_IOC = 0, 1
    TRADE_ACTION_DEAL, ORDER_TIME_GTC, TRADE_RETCODE_DONE = 1, 0, 10009
    TIMEFRAME_M5 = 5

    def __init__(self):
        self.account = Record(trade_mode=0, login=123, server="Deriv-Demo", company="Deriv (SVG) LLC",
                              balance=10000, equity=10000, currency="USD",
                              trade_allowed=True, trade_expert=True)
        self.terminal = Record(connected=True, trade_allowed=True, tradeapi_disabled=False)
        self.spec = Record(name="EURUSD", volume_min=.01, volume_step=.01, volume_max=10,
                           trade_mode=4, order_mode=63, trade_tick_size=.00001, point=.00001,
                           digits=5, trade_stops_level=10, filling_mode=1)
        self.tick = Record(bid=1.10001, ask=1.10005, time=36000)
        self.sent = []
        self.positions = []
        self.orders = []
        self.loss = -1.2
        self.answer = Record(retcode=10009, deal=33)
        self.checked = 0

    def account_info(self): return self.account
    def terminal_info(self): return self.terminal
    def orders_get(self): return self.orders
    def positions_get(self, **kw): return self.positions
    def symbol_info(self, symbol): return self.spec
    def symbol_info_tick(self, symbol): return self.tick
    def order_calc_profit(self, *args): return self.loss
    def order_check(self, order): return Record(retcode=self.checked)

    def order_send(self, order):
        self.sent.append(order)
        self.positions.append(Record(magic=order["magic"], sl=order["sl"], tp=order["tp"]))
        return self.answer


class DemoTests(unittest.TestCase):
    def setUp(self):
        self.m = Terminal()
        self.key, _ = d.identity(self.m)
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def trade(self, side="BUY", bar=35700):
        return d.submit_once(self.m, self.key, side, 4, bar, Path(self.tmp.name), lambda: 36005)

    def test_non_demo_and_broker_mismatch(self):
        for field, value in (("trade_mode", 2), ("trade_mode", 1), ("server", "Deriv-Real"),
                             ("company", "Other"), ("login", 999), ("trade_allowed", False),
                             ("trade_expert", False)):
            with self.subTest(field=field):
                self.m = Terminal()
                setattr(self.m.account, field, value)
                with self.assertRaises(d.Blocked):
                    self.trade()
                self.assertFalse(self.m.sent)

    def test_safety_checks(self):
        for obj, field, value in (("terminal", "connected", False), ("terminal", "trade_allowed", False),
                                  ("terminal", "tradeapi_disabled", True), ("spec", "order_mode", 1),
                                  ("spec", "volume_min", 0.1), ("tick", "time", 35000),
                                  ("tick", "ask", 1.12), ("spec", "trade_mode", 0)):
            with self.subTest(field=field):
                self.m = Terminal()
                setattr(getattr(self.m, obj), field, value)
                with self.assertRaises(d.Blocked):
                    self.trade()
                self.assertFalse(self.m.sent)

    def test_exposure_loss_and_rejection(self):
        for field, value in (("positions", [1]), ("orders", [1]), ("orders", None),
                             ("loss", -30), ("checked", 10016)):
            self.m = Terminal()
            setattr(self.m, field, value)
            with self.assertRaises(d.Blocked):
                self.trade()
            self.assertFalse(self.m.sent)

    def test_switched_during_check(self):
        def switch(order):
            self.m.account.trade_mode = 2
            return Record(retcode=0)
        self.m.order_check = switch
        with self.assertRaises(d.Blocked):
            self.trade()
        self.assertFalse(self.m.sent)

    def test_one_attempt(self):
        self.assertEqual(self.trade(), 33)
        self.m.positions.clear()
        with self.assertRaises(d.Blocked):
            self.trade()
        self.assertEqual(len(self.m.sent), 1)
        order = self.m.sent[0]
        self.assertTrue(order["sl"] < order["price"] < order["tp"])
        self.assertEqual(order["volume"], 0.01)

    def test_sell(self):
        self.trade("SELL")
        order = self.m.sent[0]
        self.assertTrue(order["tp"] < order["price"] < order["sl"])

    def test_unknown_fill_blocks_retry(self):
        self.m.answer = None
        with self.assertRaises(d.Blocked):
            self.trade()
        self.m.positions.clear()
        with self.assertRaisesRegex(d.Blocked, "Unresolved"):
            self.trade(bar=36000)
        self.assertEqual(len(self.m.sent), 1)

    def test_expired_signal(self):
        with self.assertRaises(d.Blocked):
            self.trade(bar=35400)
        self.assertFalse(self.m.sent)

    def test_engine(self):
        exe = d.HOME / "mt5_signal.exe"
        for step, wanted in ((0, "HOLD"), (.0002, "BUY"), (-.0002, "SELL")):
            rows = []
            for i in range(120):
                p = 1.1 + step * i
                rows.append([i, p, p + .0002, p - .0002, p, 100])
            self.assertEqual(d.signal(rows, exe)[0], wanted)
        with self.assertRaises(d.Blocked):
            d.signal(rows[:-1], exe)


if __name__ == "__main__":
    unittest.main()

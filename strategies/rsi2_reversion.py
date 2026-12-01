"""RSI(2) mean reversion (Connors and Alvarez, "Short Term Trading Strategies
That Work", 2008; Wilder's RSI, "New Concepts in Technical Trading Systems",
1978).

Buy a liquid name in an uptrend (close above its `trend_bars` average) when
its 2-bar Wilder RSI drops below `entry_rsi`. Sell when the close rises
above its `exit_bars` average, or after `max_hold_bars`. At most `slots`
names; the most oversold go first. Connors uses a 200-day trend filter; the
archive's 13 months make 100 bars the practical choice.
"""

# ---- shared daily-bar helpers (identical in every daily bar strategy) ----
# Bars are [key, open, high, low, close, volume] in paise. A signal on bar t
# fills at the next observed open, so every rule below reads only bars <= t.
from collections import deque


def history(bars, state, params):
    """Append today's bars. Restart a key's history on a bad print or an
    overnight jump beyond `max_gap` (NSE price bands stop ordinary moves
    near 20%, so a bigger jump is usually an unadjusted corporate action)."""
    hist = state.setdefault('hist', {})
    jumped = []
    for key, o, h, l, c, v in bars:
        rows = hist.get(key)
        if rows and (o <= 0 or c <= 0 or abs(o / rows[-1][3] - 1) > params['max_gap']):
            rows = None
            jumped.append(key)
        if rows is None:
            rows = hist[key] = deque(maxlen=params['history_bars'])
        rows.append((o, h, l, c, v))
    return hist, jumped


class Book:
    """The strategy's estimate of the Rust paper book for this split. Rust
    resets the book per split and never reports fills, so this tracks
    intended holdings and estimated cash. Sale proceeds count as cash only
    from the next bar, because same-timestamp fills compete for cash in key
    order and a buy may settle before the sale that funds it."""

    def __init__(self, split, bars, hist, params, state):
        book = state.get('book')
        if book is None or book['split'] != split:
            book = state['book'] = {
                'split': split, 'cash': float(params['capital_rupees']) * 100.0,
                'incoming': 0.0, 'held': {}, 'entry': {}, 'age': {}, 'exits': set(),
                'wanted': [], 'bar': 0,
            }
        else:
            book['cash'] += book['incoming']
            book['incoming'] = 0.0
        execution = state.get('execution')
        if execution is not None:
            book['cash'] = float(execution['cash_paise'])
            book['incoming'] = 0.0
            book['held'] = {key: int(units) for key, units in execution['held'].items()}
            book['entry'] = {key: int(price) for key, price in execution['entry_paise'].items()}
            book['exits'] = {key for key in book.get('exits', ()) if key in book['held']}
            book['age'] = {key: age for key, age in book.get('age', {}).items() if key in book['held']}
        book['bar'] += 1
        self.b = book
        self.hist = hist
        self.cost = params['cost_bps'] / 10000.0
        self.index = {row[0]: i for i, row in enumerate(bars)}
        self.used = set()
        self.out = []
        for key in book['held']:
            if key in self.index:
                book['age'][key] = book['age'].get(key, 0) + 1

    def held(self):
        return self.b['held']

    def close(self, key):
        return self.hist[key][-1][3]

    def equity(self):
        value = self.b['cash'] + self.b['incoming']
        for key, units in self.b['held'].items():
            rows = self.hist.get(key)
            if rows:
                value += units * rows[-1][3]
        return value

    def sell(self, key):
        if key not in self.b['held']:
            return
        row = self.index.get(key)
        if row is None or row in self.used:
            self.b['exits'].add(key)
            return
        units = self.b['held'].pop(key)
        self.b['entry'].pop(key, None)
        self.b['age'].pop(key, None)
        self.b['exits'].discard(key)
        self.b['incoming'] += units * self.close(key) * (1 - self.cost)
        self.used.add(row)
        self.out.append([row, 0])

    def buy(self, key, rupees):
        """Enter `rupees` of `key` at about today's close; False when it cannot."""
        row = self.index.get(key)
        if row is None or row in self.used or key in self.b['held'] or key in self.b['exits']:
            return False
        price = self.close(key) * (1 + self.cost)
        units = int(min(rupees * 100.0, self.b['cash']) // price)
        if units < 1:
            return False
        self.b['cash'] -= units * price
        self.b['held'][key] = units
        self.b['entry'][key] = self.close(key)
        self.b['age'][key] = 0
        self.used.add(row)
        self.out.append([row, units])
        return True

    def retry_exits(self):
        for key in list(self.b['exits']):
            self.b['exits'].discard(key)
            self.sell(key)

    def rebalance(self, desired, slots):
        """Hold exactly `desired` (best first), equal weight over `slots`.
        Buys that cash cannot cover yet are retried on later bars."""
        keep = set(desired)
        for key in list(self.b['held']):
            if key not in keep:
                self.sell(key)
        self.b['wanted'] = list(desired)
        self.top_up(slots)

    def top_up(self, slots):
        per = self.equity() / 100.0 / slots
        for key in self.b['wanted']:
            if len(self.b['held']) >= slots:
                break
            if key not in self.b['held']:
                self.buy(key, per)


def adv_rupees(rows, n):
    tail = list(rows)[-n:]
    return sum(r[3] * r[4] for r in tail) / len(tail) / 100.0


def liquid(rows, params, need):
    return (len(rows) >= need and rows[-1][3] >= params['min_price_rupees'] * 100
            and adv_rupees(rows, 20) >= params['min_adv_rupees'])


def sma(closes, n):
    return sum(closes[-n:]) / n


def stdev_returns(closes, n):
    tail = closes[-n - 1:]
    rets = [tail[i] / tail[i - 1] - 1 for i in range(1, len(tail))]
    mean = sum(rets) / len(rets)
    return (sum((r - mean) ** 2 for r in rets) / max(len(rets) - 1, 1)) ** 0.5
# ---- end shared helpers ----


def rsi(closes, n, warmup):
    tail = closes[-warmup:]
    gain = loss = 0.0
    for i in range(1, len(tail)):
        change = tail[i] - tail[i - 1]
        gain = (gain * (n - 1) + max(change, 0)) / n
        loss = (loss * (n - 1) + max(-change, 0)) / n
    if loss == 0:
        return 100.0
    return 100.0 - 100.0 / (1.0 + gain / loss)


def on_bars(at_ms, split, bars, params, state):
    hist, jumped = history(bars, state, params)
    book = Book(split, bars, hist, params, state)
    for key in jumped:
        book.sell(key)
    book.retry_exits()
    trend = params['trend_bars']
    picks = []
    for key in book.index:
        rows = hist[key]
        if len(rows) < trend + 1:
            continue
        closes = [r[3] for r in rows]
        if key in book.held():
            if closes[-1] > sma(closes, params['exit_bars']) or book.b['age'][key] >= params['max_hold_bars']:
                book.sell(key)
            continue
        if closes[-1] <= sma(closes, trend) or not liquid(rows, params, trend + 1):
            continue
        value = rsi(closes, 2, 30)
        if value < params['entry_rsi']:
            picks.append((value, key))
    per = book.equity() / 100.0 / params['slots']
    for _, key in sorted(picks):
        if len(book.held()) >= params['slots']:
            break
        book.buy(key, per)
    return book.out

"""Nifty option opening range breakout with a session-average filter
(Crabel, "Day Trading with Short Term Price Patterns and Opening Range
Breakout", 1990; Zarattini and Aziz, "Volume Weighted Average Price (VWAP):
The Holy Grail for Day Trading Systems", SSRN 4631351, 2023).

Rule: the first `range_minutes` one-minute spot bars set the range. After it,
when the last completed bar closes `breakout_bps` beyond the range and spot
still holds there, buy a call above the high or a put below the low. Spot must
be on the same side of the session average, have moved `min_momentum_bps` the
same way over `momentum_minutes`, and be no more than `max_chase_bps` past the
level. The contract is at the money, or one strike in the money, with a tight
spread and enough displayed depth.

Exits are fixed at entry: a premium stop, a premium target, and a time exit
after `hold_ms` (time decay) or at `flat_minute` IST, whichever comes first.

The index trades no volume, so the session average is the mean typical price
of the spot bars, not a true VWAP. Bars are sampled from the ticks the host
received. If any bar of the opening range is missing, as after a mid-session
restart, the strategy does not guess the range and stays out. Long premium only.
"""
import math
from decimal import ROUND_CEILING, ROUND_FLOOR, Decimal, InvalidOperation

IST_MS = 19800000
DAY_MS = 86400000
BPS = Decimal(10000)


def dec(value):
    try:
        out = Decimal(str(value))
    except (InvalidOperation, TypeError, ValueError):
        return None
    return out if out.is_finite() else None


def to_tick(price, tick, rounding):
    return ((price / tick).to_integral_value(rounding=rounding) * tick).quantize(tick)


def ist_cutoff_ms(at_ms, minute):
    """Epoch ms of `minute` minutes after IST midnight on at_ms's IST date."""
    day = (at_ms + IST_MS) // DAY_MS * DAY_MS
    return day + minute * 60000 - IST_MS


def ist_minute(at_ms):
    return (at_ms + IST_MS) % DAY_MS // 60000


def oriented(bars, sign):
    """Bars as (minute, open, high, low, close), mirrored for a down move, so
    one long rule reads both directions."""
    out = []
    for bar in bars:
        row = [float(bar[k]) for k in ('open', 'high', 'low', 'close')]
        if not all(math.isfinite(v) and v > 0 for v in row):
            raise ValueError('bar')
        o, h, l, c = (sign * v for v in row)
        out.append((bar['minute'], o, max(h, l), min(h, l), c))
    return out


def buy(obs, p, row, rationale):
    """A buy of one contract with its premium stop, target and time exit, or
    None when a guard refuses it. The runtime sizes it in whole lots."""
    key = row['instrument_key']
    quote, inst = obs['quotes'].get(key), obs['instruments'].get(key)
    if quote is None or inst is None:
        return None
    bid, ask, tick = dec(quote['bid']), dec(quote['ask']), dec(inst['tick'])
    if not bid or not ask or not tick or bid <= 0 or ask < bid or tick <= 0:
        return None
    lot = int(row['lot_size'])
    if (ask - bid) / ((ask + bid) / 2) * BPS > dec(p['max_spread_bps']):
        return None
    if min(quote['bid_units'], quote['ask_units']) < int(p['min_depth_lots']) * lot:
        return None
    if not dec(p['min_premium']) <= ask <= dec(p['max_premium']) or row['affordable_lots'] < 1:
        return None
    cost_bps = dec(row['round_trip_cost_bps'])
    if dec(p['target_bps']) < dec(p['edge_margin']) * cost_bps:
        return None
    max_price = to_tick(ask * (1 + dec(p['headroom_bps']) / BPS), tick, ROUND_CEILING)
    target = to_tick(ask * (1 + dec(p['target_bps']) / BPS), tick, ROUND_FLOOR)
    stop = to_tick(ask * (1 - dec(p['stop_bps']) / BPS), tick, ROUND_FLOOR)
    if not 0 < stop < bid or target <= max_price:
        return None
    # One lot must fit the sleeve's policy, or the gate would refuse every call.
    sizing, equity = obs['sizing'], dec(obs['book']['equity'])
    risk = lot * (max_price - stop) + lot * ask * cost_bps / BPS
    if risk > equity * sizing['risk_per_trade_bps'] / BPS:
        return None
    if lot * max_price > equity * sizing['max_position_bps'] / BPS:
        return None
    at = obs['at_ms']
    exit_ms = min(at + int(p['hold_ms']), ist_cutoff_ms(at, int(p['flat_minute'])))
    return {
        'instrument_key': key, 'side': 'buy',
        'max_price': str(max_price), 'rationale': rationale,
        'exit_intent': {'target': str(target), 'stop': str(stop), 'time': exit_ms},
    }


def pick(obs, p, option, rationale):
    """The first contract, nearest the money first, that passes every guard.
    Moneyness is in strikes: 0 at the money, negative in it, positive out."""
    rows = []
    for row in obs['options']['rows']:
        money = row['offset'] if option == 'call' else -row['offset']
        if row['option'] == option and -p['max_itm_strikes'] <= money <= p['max_otm_strikes']:
            rows.append((abs(money), money, row['instrument_key'], row))
    for _, _, _, row in sorted(rows, key=lambda r: r[:3]):
        action = buy(obs, p, row, rationale)
        if action is not None:
            return action
    return None


RATIONALE = 'nifty opening range breakout'


def signal(view, p, bars, spot, now_minute):
    start = view['open_minute']
    end = start + int(p['range_minutes'])
    opening = [b for b in bars if start <= b[0] < end]
    done = [b for b in bars if start <= b[0] < now_minute]
    if len(opening) != int(p['range_minutes']) or now_minute <= end or done[-1][0] < now_minute - 1:
        return False
    high, low = max(b[2] for b in opening), min(b[3] for b in opening)
    scale = abs(spot) / 10000
    if not p['min_range_bps'] <= (high - low) / scale <= p['max_range_bps']:
        return False
    level = high + p['breakout_bps'] * scale
    if done[-1][0] < end or done[-1][4] < level or spot < level:
        return False
    if spot > high + p['max_chase_bps'] * scale:
        return False
    average = sum((b[2] + b[3] + b[4]) / 3 for b in done) / len(done)
    past = [b for b in done if b[0] <= now_minute - 1 - p['momentum_minutes']]
    return (spot > average and bool(past)
            and (spot - past[-1][4]) / scale >= p['min_momentum_bps'])


def may_enter(obs, p):
    """Time, slot and re-entry limits, checked before any signal."""
    at, view, book = obs['at_ms'], obs['options'], obs['book']
    if not int(p['first_entry_minute']) <= ist_minute(at) < int(p['last_entry_minute']):
        return False
    if view['days_to_expiry'] < int(p['min_days_to_expiry']):
        return False
    if obs['positions'] or int(book['open_positions']) >= int(book['max_positions']):
        return False
    if view['entries_today'] >= int(p['max_entries_per_day']):
        return False
    last = view['last_exit_at_ms']
    return last is None or at - last >= int(p['cooldown_ms'])


def on_observation(obs):
    try:
        # Params are strings or integers, as in every action strategy.
        p = {k: float(v) if isinstance(v, str) else v for k, v in obs['params'].items()}
        if not may_enter(obs, p):
            return {'actions': []}
        view, spot = obs['options'], float(obs['options']['spot'])
        for option, sign in (('call', 1), ('put', -1)):
            if signal(view, p, oriented(view['spot_bars'], sign), sign * spot,
                      ist_minute(obs['at_ms'])):
                action = pick(obs, p, option, RATIONALE + ' ' + option)
                return {'actions': [] if action is None else [action]}
    except (ValueError, KeyError, TypeError, AttributeError, IndexError, ArithmeticError):
        pass
    return {'actions': []}

"""Check every strategy_actions_v1 script in this directory.

Run: python3 strategies/check_actions.py

Each strategy runs as the sandbox runs it (`python3 -I -S -B`). Empty,
malformed and untradable observations must print `{"actions": []}` and exit
0. A trigger observation, built to meet the strategy's own rule, must yield
exactly one well-formed buy whose target is above `max_price`, whose stop
is below the bid and whose time exit is in the future. A buy never names
units: the runtime sizes it from `obs.book` and `obs.sizing`. An options
strategy gets a Nifty chain and spot bars instead of prospects, and must buy
the call on a rise and the put on the mirrored fall.
"""
import json
import pathlib
import subprocess
import sys
import tempfile
from decimal import Decimal

HERE = pathlib.Path(__file__).resolve().parent
KEY = 'NSE_EQ|INE000000001'
AT_MS = 1795066200000  # 2026-11-19 11:00 IST
COSTS = {'per_order': '0.01', 'buy_bps': '5', 'sell_bps': '7', 'slippage_bps': '5',
         'rounding_increment': '0.01'}
BASE = {
    'price': 500.0, 'move_bps': 0.0, 'market_relative_bps': 0.0, 'traded_value': 5e7,
    'circuit_distance_bps': 1000.0, 'volatility_bps': 20.0, 'range_position': 0.5,
    'best_bid': 499.95, 'best_ask': 500.0, 'best_bid_qty': 500.0, 'best_ask_qty': 500.0,
    'spread_fraction': 0.0001, 'book_imbalance': 0.5, 'session_vwap': 500.0,
    'rel_volume_tod': 1.0, 'minutes_since_open': 105.0,
}
# Feature overrides that satisfy each strategy's entry rule at price 500.
TRIGGERS = {
    'opening_range_breakout': {'minutes_since_open': 30.0, 'range_position': 0.95,
                               'move_bps': 80.0, 'session_vwap': 495.0,
                               'rel_volume_tod': 2.0},
    'vwap_reversion': {'session_vwap': 510.0, 'volatility_bps': 5.0},
    'relative_strength': {'market_relative_bps': 120.0, 'move_bps': 150.0,
                          'session_vwap': 495.0, 'rel_volume_tod': 1.5},
    'bollinger_reversion': {'move_bps': -200.0, 'range_position': 0.05,
                            'market_relative_bps': -150.0},
    'order_book_imbalance': {'book_imbalance': 0.8, 'move_bps': 20.0,
                             'session_vwap': 499.0},
    'circuit_magnet': {'move_bps': 300.0, 'range_position': 0.95, 'session_vwap': 490.0,
                       'market_relative_bps': 250.0, 'circuit_distance_bps': 250.0},
    'volume_climax_reversal': {'move_bps': -300.0, 'market_relative_bps': -250.0,
                               'rel_volume_tod': 3.0, 'range_position': 0.05,
                               'session_vwap': 510.0},
    'vwap_trend': {'session_vwap': 498.0, 'move_bps': 60.0, 'market_relative_bps': 30.0,
                   'range_position': 0.7},
}


SIZING = {'risk_per_trade_bps': 50, 'max_position_bps': 4000, 'max_positions': 3,
          'min_order_rupees': '200'}


def book(open_positions=0):
    return {'sleeve': 'cash', 'equity': '5000', 'cash': '5000',
            'open_positions': open_positions, 'max_positions': SIZING['max_positions'],
            'realised_today': '0', 'drawdown_bps': 0}


def observation(params, features, bid='499.95', ask='500.00', bid_units=900):
    return {
        'abi': 'strategy_actions_v1', 'at_ms': AT_MS, 'params': params,
        'prospects': [{'key': KEY, 'rank': 1, 'score': 1.0, 'features': features}],
        'quotes': {KEY: {'bid': bid, 'ask': ask, 'bid_units': bid_units, 'ask_units': 600,
                         'source': 'fixture', 'receipt': AT_MS - 500}},
        'positions': {}, 'instruments': {KEY: {'symbol': 'FIXTURE', 'tick': '0.05'}},
        'book': book(), 'sizing': SIZING, 'costs': COSTS,
    }


SPOT = 25000.0
OPEN = 555
OPTION_SIZING = {'risk_per_trade_bps': 3000, 'max_position_bps': 10000, 'max_positions': 1,
                 'min_order_rupees': '200'}
# One-minute closes as bps from 25000, from 09:15, that satisfy each entry rule.
OPTION_TRIGGERS = {
    # A 15-minute range of 12 bps, then drift under its high, then a breakout.
    'nifty_option_orb_vwap': [0, 3, 6, 8, 9, 10, 8, 6, 4, 2, 0, -2, 0, 2, 4] + [4] * 24
                             + [5, 6, 8, 10, 12, 15],
    # A flat open, a 35 bps impulse, a 12 bps pullback and a first bar back up.
    'nifty_option_momentum_pullback': [0] * 20 + [1.5 * i for i in range(1, 25)]
                                      + [32, 28, 24, 25],
}


def option_observation(params, closes, sign=1, age_ms=500, ask='100.00', **book_edits):
    """The closes end on the last completed minute; spot trades just past it."""
    minute = OPEN + len(closes)
    at = AT_MS + (minute - 660) * 60000 + 5000
    price = [SPOT * (1 + sign * c / 10000) for c in closes]
    bars = [{'minute': OPEN + i, 'open': o, 'high': max(o, c), 'low': min(o, c), 'close': c}
            for i, (o, c) in enumerate(zip([price[0]] + price, price))]
    spot = price[-1] * (1 + sign * 1.5 / 10000)
    bars.append({'minute': minute, 'open': price[-1], 'high': max(spot, price[-1]),
                 'low': min(spot, price[-1]), 'close': spot})
    bid = str(Decimal(ask) - Decimal('0.20'))
    rows, quotes, instruments = [], {}, {}
    for offset in range(-3, 4):
        for option in ('call', 'put'):
            key = f'NSE_FO|{offset}{option}'
            rows.append({'instrument_key': key, 'option': option, 'offset': offset,
                         'strike': str(25000 + 50 * offset), 'lot_size': 65, 'bid': bid, 'ask': ask,
                         'spread_ticks': 4, 'depth_lots': 10, 'quote_age_ms': age_ms,
                         'open_interest': 1000000, 'lot_cash': '6524', 'affordable_lots': 2,
                         'round_trip_cost_bps': 110.0})
            quotes[key] = {'bid': bid, 'ask': ask, 'bid_units': 650, 'ask_units': 650,
                           'source': at - age_ms, 'receipt': at - age_ms}
            instruments[key] = {'key': key, 'symbol': key, 'series': 'CE', 'tick': '0.05'}
    return {
        'abi': 'strategy_actions_v1', 'at_ms': at, 'params': params, 'prospects': [],
        'quotes': quotes, 'positions': {}, 'instruments': instruments,
        'book': {'sleeve': 'options', 'equity': '15000', 'cash': '15000', 'open_positions': 0,
                 'max_positions': 1, 'realised_today': '0', 'drawdown_bps': 0} | book_edits,
        'options': {'underlying_key': 'NSE_INDEX|Nifty 50', 'spot': str(spot), 'spot_age_ms': 100,
                    'expiry': '2026-11-24', 'days_to_expiry': 5, 'expiry_day': False,
                    'atm_strike': '25000', 'rows': rows, 'open_minute': OPEN, 'spot_bars': bars,
                    'entries_today': 0, 'last_exit_at_ms': None},
        'sizing': OPTION_SIZING, 'costs': COSTS,
    }


HARNESS = (
    "import json, sys\n"
    "ns = {'__name__': 'strategy_script'}\n"
    "exec(compile(open(sys.argv[1]).read(), sys.argv[1], 'exec'), ns)\n"
    "raw = sys.stdin.read()\n"
    "try:\n"
    "    obs = json.loads(raw)\n"
    "except ValueError:\n"
    "    obs = None\n"
    "print(json.dumps(ns['on_observation'](obs)))\n"
)


def run(script, payload):
    text = payload if isinstance(payload, str) else json.dumps(payload)
    with tempfile.TemporaryDirectory() as tmp:
        args = [sys.executable, '-I', '-S', '-B', '-c', HARNESS, str(script)]
        done = subprocess.run(args, input=text, capture_output=True, text=True, timeout=10, cwd=tmp)
    if done.returncode != 0:
        raise AssertionError(f'exit {done.returncode}: {done.stderr.strip()[-300:]}')
    return json.loads(done.stdout)['actions']


def check(name):
    script = HERE / f'{name}.py'
    params = json.loads((HERE / f'{name}.params.json').read_text())['params']
    garbage = {k: 'x' for k in BASE} | {'price': float('nan')}
    quiet = {
        'not json': '{"abi":',
        'top-level array': [],
        'empty object': {},
        'params only': {'params': params},
        'no prospects': observation(params, BASE) | {'prospects': []},
        'garbage features': observation(params, garbage | TRIGGERS.get(name, {}) | {'price': 'x'}),
        'crossed quote': observation(params, BASE | TRIGGERS.get(name, {}),
                                     bid='501.00', ask='500.00'),
        'after last entry': observation(params, BASE | TRIGGERS.get(name, {})) | {
            'at_ms': AT_MS + (int(params['last_entry_minute']) - 660) * 60000 + 60000},
        'slots full': observation(params, BASE | TRIGGERS.get(name, {})) | {
            'book': book(open_positions=SIZING['max_positions'])},
        'no book': {k: v for k, v in observation(params, BASE | TRIGGERS.get(name, {})).items()
                    if k != 'book'},
    }
    for label, payload in quiet.items():
        actions = run(script, payload)
        assert actions == [], f'{label}: expected no actions, got {actions}'
    if name not in TRIGGERS:
        return 'no trigger fixture'
    actions = run(script, observation(params, BASE | TRIGGERS[name]))
    assert len(actions) == 1, f'trigger: expected one buy, got {actions}'
    buy = actions[0]
    intent = buy['exit_intent']
    assert buy['side'] == 'buy' and buy['instrument_key'] == KEY
    assert 'units' not in buy and 'rupees' not in buy, 'the runtime sizes every buy'
    assert 0 < Decimal(buy.get('conviction', '1')) <= 1
    max_price, target, stop = (Decimal(buy['max_price']), Decimal(intent['target']),
                               Decimal(intent['stop']))
    assert target > max_price >= Decimal('500.00') and Decimal(0) < stop < Decimal('499.95')
    assert AT_MS < intent['time'], 'time exit must be in the future'
    return f"buy @ <= {max_price}, target {target}, stop {stop}"


def check_option(name):
    script = HERE / f'{name}.py'
    params = json.loads((HERE / f'{name}.params.json').read_text())['params']
    closes = OPTION_TRIGGERS[name]
    good = option_observation(params, closes)

    def view(**edits):
        return good | {'options': good['options'] | edits}

    def rows(**edits):
        return view(rows=[row | edits for row in good['options']['rows']])

    def quotes(**edits):
        return good | {'quotes': {k: q | edits for k, q in good['quotes'].items()}}

    quiet = {
        'not json': '{"abi":',
        'top-level array': [],
        'empty object': {},
        'cash observation': observation(params, BASE),
        'no contracts': view(rows=[]),
        'no spot bars': view(spot_bars=[]),
        'flat spot': option_observation(params, [0] * len(closes)),
        'missed the open': view(spot_bars=good['options']['spot_bars'][25:]),
        'garbage bars': view(spot_bars=[{'minute': 'x'}]),
        'expiry day': view(days_to_expiry=0, expiry_day=True),
        'entries used': view(entries_today=99),
        'cooling down': view(last_exit_at_ms=good['at_ms'] - 1000),
        'wide spread': quotes(bid='95.00'),
        'crossed quote': quotes(bid='101.00'),
        'thin depth': quotes(ask_units=65),
        'unaffordable': rows(affordable_lots=0),
        'costs too high': rows(round_trip_cost_bps=2000.0),
        'risk over budget': option_observation(params, closes, equity='3000'),
        'slots full': option_observation(params, closes, open_positions=1),
        'after last entry': good | {'at_ms': good['at_ms'] + 5 * 3600000},
    }
    for label, payload in quiet.items():
        actions = run(script, payload)
        assert actions == [], f'{label}: expected no actions, got {actions}'
    for option, sign in (('call', 1), ('put', -1)):
        obs = option_observation(params, closes, sign)
        actions = run(script, obs)
        assert len(actions) == 1, f'{option} trigger: expected one buy, got {actions}'
        buy, intent = actions[0], actions[0]['exit_intent']
        assert buy['side'] == 'buy' and buy['instrument_key'] == f'NSE_FO|0{option}'
        assert 'units' not in buy, 'the runtime sizes every buy'
        prices = [Decimal(v) for v in (intent['stop'], buy['max_price'], intent['target'])]
        assert all(v % Decimal('0.05') == 0 for v in prices), 'off the tick grid'
        assert 0 < prices[0] < Decimal('99.80') and Decimal(100) <= prices[1] < prices[2]
        assert obs['at_ms'] < intent['time'], 'time exit must be in the future'
    return f'buy @ <= {prices[1]}, target {prices[2]}, stop {prices[0]}'


def main():
    names = sorted(p.name[:-len('.params.json')] for p in HERE.glob('*.params.json')
                   if json.loads(p.read_text()).get('version') == 1)
    failed = 0
    for name in names:
        try:
            print(f'ok   {name}: {(check_option if name in OPTION_TRIGGERS else check)(name)}')
        except AssertionError as error:
            failed += 1
            print(f'FAIL {name}: {error}')
    print(f'{len(names) - failed}/{len(names)} action strategies pass')
    return 1 if failed else 0


if __name__ == '__main__':
    sys.exit(main())

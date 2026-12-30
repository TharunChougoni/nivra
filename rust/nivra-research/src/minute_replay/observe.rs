use super::*;
use nivra_core::{
    execution::minutes_since_open,
    market::MAX_FINANCIAL_AGE_MS,
    strategy::{Feature, FeatureSettings, median_move},
};
use nivra_luau::luau::action::{
    ActionBook, ActionHeld, ActionInstrument, ActionObservation, ActionProspect, ActionQuote,
    ActionSide,
};
use std::collections::{HashMap, VecDeque};

const LOOKBACK: usize = 20;
const SESSION_START_MINUTE: u32 = 555;
const HISTORY_INTERVAL_MS: i64 = 30_000;
/// Archived minute bars carry no exchange circuit limits. Distance is measured
/// to the standard ±10% band around the previous session close (or the
/// session's first open when no earlier session was replayed).
const CIRCUIT_BAND_FRACTION: f64 = 0.10;

fn paise(value: Amount) -> Result<i64> {
    Ok(i64::try_from(
        value.checked_floor_ratio(Amount::from_paise(1))?,
    )?)
}

#[derive(Clone, Copy, Default)]
struct FastSample {
    seen: i64,
    last: i64,
    len: usize,
    history: [f64; LOOKBACK],
}

impl FastSample {
    #[inline]
    fn observe(&mut self, at: i64, price: f64) {
        self.seen = at;
        if at - self.last >= HISTORY_INTERVAL_MS || self.len == 0 {
            self.last = at;
            if self.len < LOOKBACK {
                self.history[self.len] = price;
                self.len += 1;
            } else {
                self.history.copy_within(1..LOOKBACK, 0);
                self.history[LOOKBACK - 1] = price;
            }
        }
    }

    #[inline]
    fn is_current(&self, now: i64) -> bool {
        self.seen > 0
            && now
                .checked_sub(self.seen)
                .is_some_and(|age| (0..=MAX_FINANCIAL_AGE_MS).contains(&age))
    }

    #[inline]
    fn screening_move(&self, now: i64) -> Option<f64> {
        if !self.is_current(now) || self.len == 0 {
            return None;
        }
        let first = self.history[0];
        let current = self.history[self.len - 1];
        Some((current / first - 1.0) * 10_000.0)
    }
}

#[derive(Clone, Default)]
struct Baseline {
    volume_sum: f64,
    sessions: u32,
    last_close: Option<i64>,
    last_high: Option<i64>,
    last_low: Option<i64>,
    closes: VecDeque<i64>,
    highs: VecDeque<i64>,
    tr_bps: VecDeque<f64>,
}

#[derive(Clone, Copy, Default)]
struct SessionState {
    cum_volume: u64,
    cum_traded_paise: i128,
    cum_typical_paise_volume: i128,
    avg_daily_volume: Option<f64>,
    ref_paise: Option<i64>,
    day_open: Option<i64>,
    day_high: Option<i64>,
    day_low: Option<i64>,
    last_close: Option<i64>,
    prev_close: Option<i64>,
    prev_high: Option<i64>,
    prev_low: Option<i64>,
    atr_20d_bps: Option<f64>,
    ret_5d_bps: Option<f64>,
    high_20d: Option<i64>,
}

fn bar_imbalance(bar: Bar) -> Option<f64> {
    let range = bar.high.checked_sub(bar.low)?;
    if range <= 0 {
        return None;
    }
    let value = (bar.close - bar.low) as f64 / range as f64;
    value.is_finite().then(|| value.clamp(0.0, 1.0))
}

/// Split the bar's volume into two-sided touch depth whose imbalance matches
/// the bar's close-in-range pressure while keeping at least 5% on each side.
fn quote_units(units: u64, imbalance: Option<f64>) -> (u64, u64) {
    let Some(imbalance) = imbalance else {
        return (units, units);
    };
    if units < 2 {
        return (units, units);
    }
    let share = imbalance.clamp(0.05, 0.95);
    let bid = ((units as f64) * share).round() as u64;
    let bid = bid.clamp(1, units - 1);
    (bid, units - bid)
}

/// Reusable per-day observation buffers. A day's selected keys live in the
/// caller's `DayContext`, so clearing these vectors between minutes keeps every
/// allocation out of the per-minute hot loop.
pub(super) struct Scratch<'a> {
    feature_pool: Vec<Vec<(&'a str, f64)>>,
    prospect_map: Vec<usize>,
    prospects: Vec<ActionProspect<'a>>,
    instruments: Vec<ActionInstrument<'a>>,
    quotes: Vec<(&'a str, ActionQuote)>,
    positions: Vec<(&'a str, ActionHeld)>,
}

impl<'a> Scratch<'a> {
    pub(super) fn new() -> Self {
        Self {
            feature_pool: Vec::new(),
            prospect_map: Vec::new(),
            prospects: Vec::new(),
            instruments: Vec::new(),
            quotes: Vec::new(),
            positions: Vec::new(),
        }
    }
}

/// Zero-allocation per-day feature scanner matching `Scanner::observe_price` +
/// `indexed_features` with `fields = None` bit-for-bit, plus the causal
/// bar-derived intraday session proxies.
#[derive(Default)]
pub(super) struct FastScanner {
    samples: Vec<FastSample>,
    moves: Vec<f64>,
    sessions: Vec<SessionState>,
    day_keys: Vec<String>,
    baselines: HashMap<String, Baseline>,
}

impl FastScanner {
    pub(super) fn reset(&mut self) {
        for (key, state) in self.day_keys.iter().zip(self.sessions.iter()) {
            if state.cum_volume == 0 && state.last_close.is_none() {
                continue;
            }
            let entry = self.baselines.entry(key.clone()).or_default();
            if state.cum_volume > 0 {
                entry.volume_sum += state.cum_volume as f64;
                entry.sessions += 1;
            }
            if let Some(close) = state.last_close {
                let prev = entry.last_close;
                if let (Some(hi), Some(lo)) = (state.day_high, state.day_low) {
                    let mut tr = (hi - lo).max(0) as f64;
                    if let Some(pc) = prev {
                        tr = tr.max((hi - pc).abs() as f64).max((lo - pc).abs() as f64);
                    }
                    let denom = prev.unwrap_or(close).max(1) as f64;
                    let tr_b = tr / denom * 10_000.0;
                    if tr_b.is_finite() {
                        if entry.tr_bps.len() == 20 {
                            entry.tr_bps.pop_front();
                        }
                        entry.tr_bps.push_back(tr_b);
                    }
                    if entry.highs.len() == 20 {
                        entry.highs.pop_front();
                    }
                    entry.highs.push_back(hi);
                    entry.last_high = Some(hi);
                    entry.last_low = Some(lo);
                }
                if entry.closes.len() == 20 {
                    entry.closes.pop_front();
                }
                entry.closes.push_back(close);
                entry.last_close = Some(close);
            }
        }
        self.day_keys.clear();
        self.sessions.clear();
        self.samples.clear();
        self.moves.clear();
    }

    fn ensure_len(&mut self, n: usize) {
        if self.samples.len() < n {
            self.samples.resize(n, FastSample::default());
        }
    }

    /// Advance cumulative session OHLCV proxies for every completed bar. Uses
    /// only bars up to this minute; position/history lookahead is impossible.
    pub(super) fn record_bars(&mut self, day: &DayContext<'_>, bars: &[Option<Bar>]) {
        let n = day.selected.len();
        if self.day_keys.is_empty() && n > 0 {
            self.day_keys = day.selected.iter().map(Clone::clone).collect();
            self.sessions.clear();
            self.sessions.resize_with(n, SessionState::default);
            for (idx, key) in day.selected.iter().enumerate() {
                if let Some(baseline) = self.baselines.get(key.as_str()) {
                    if baseline.sessions > 0 && baseline.volume_sum > 0.0 {
                        self.sessions[idx].avg_daily_volume =
                            Some(baseline.volume_sum / f64::from(baseline.sessions));
                    }
                    self.sessions[idx].ref_paise = baseline.last_close;
                    self.sessions[idx].prev_close = baseline.last_close;
                    self.sessions[idx].prev_high = baseline.last_high;
                    self.sessions[idx].prev_low = baseline.last_low;
                    if !baseline.tr_bps.is_empty() {
                        let atr =
                            baseline.tr_bps.iter().sum::<f64>() / baseline.tr_bps.len() as f64;
                        if atr.is_finite() && atr > 0.0 {
                            self.sessions[idx].atr_20d_bps = Some(atr);
                        }
                    }
                    if baseline.closes.len() >= 6 {
                        let old = baseline.closes[baseline.closes.len() - 6];
                        let last = *baseline.closes.back().unwrap_or(&0);
                        if old > 0 && last > 0 {
                            let r5 = (last as f64 / old as f64 - 1.0) * 10_000.0;
                            if r5.is_finite() {
                                self.sessions[idx].ret_5d_bps = Some(r5);
                            }
                        }
                    }
                    if let Some(&h20) = baseline.highs.iter().max()
                        && h20 > 0
                    {
                        self.sessions[idx].high_20d = Some(h20);
                    }
                }
            }
        }
        for (idx, bar) in bars.iter().enumerate() {
            let Some(bar) = bar else { continue };
            let Some(state) = self.sessions.get_mut(idx) else {
                continue;
            };
            if bar.volume > 0 {
                let volume = bar.volume as u64;
                state.cum_volume = state.cum_volume.saturating_add(volume);
                state.cum_traded_paise = state
                    .cum_traded_paise
                    .saturating_add(i128::from(bar.close) * i128::from(bar.volume));
                let typical = i128::from(bar.high) + i128::from(bar.low) + i128::from(bar.close);
                state.cum_typical_paise_volume = state
                    .cum_typical_paise_volume
                    .saturating_add(typical * i128::from(bar.volume));
            }
            state.day_open.get_or_insert(bar.open);
            state.day_high = Some(state.day_high.map_or(bar.high, |h| h.max(bar.high)));
            state.day_low = Some(state.day_low.map_or(bar.low, |l| l.min(bar.low)));
            state.last_close = Some(bar.close);
            state.ref_paise.get_or_insert(bar.open);
        }
    }
}

impl Lane {
    pub(super) fn observe_dense<'a>(
        &mut self,
        r: &'a Request,
        at: i64,
        day: &DayContext<'a>,
        close_buf: &[Option<FastQuote>],
        bars: &[Option<Bar>],
        scratch: &mut Scratch<'a>,
    ) -> Result<()> {
        let n = day.selected.len();
        self.scanner.ensure_len(n);

        // Observe close bids (bid_paise / 100.0 is IEEE-identical to
        // Amount::from_paise(bid_paise).to_f64() for all valid paise < 2^53).
        for &idx in &day.lex_order {
            if let Some(q) = close_buf[idx] {
                let price = q.bid_paise as f64 / 100.0;
                self.scanner.samples[idx].observe(at, price);
            }
        }

        self.scanner.moves.clear();
        for s in &self.scanner.samples[..n] {
            if let Some(m) = s.screening_move(at) {
                self.scanner.moves.push(m);
            }
        }
        let median = median_move(self.scanner.moves.iter().copied());
        let mins = minutes_since_open(at, SESSION_START_MINUTE);
        let settings = FeatureSettings::default();

        let Scratch {
            feature_pool,
            prospect_map,
            prospects,
            instruments,
            quotes,
            positions,
        } = scratch;
        if feature_pool.len() < n {
            feature_pool.resize_with(n, || Vec::with_capacity(12));
        }
        prospect_map.clear();
        prospects.clear();
        instruments.clear();
        quotes.clear();
        positions.clear();

        let selected = day.selected;
        let mut rank = 0u64;
        for (idx, key) in selected.iter().enumerate() {
            if close_buf[idx].is_none() || self.book.positions.contains_key(key.as_str()) {
                continue;
            }
            let s = &self.scanner.samples[idx];
            if !s.is_current(at) || s.len == 0 {
                continue;
            }
            let current = s.history[s.len - 1];
            if !current.is_finite() || current <= 0.0 {
                continue;
            }
            let mut feats = std::mem::take(&mut feature_pool[idx]);
            feats.clear();
            feats.push((Feature::Price.as_str(), current));
            if let Some(m) = mins
                && m.is_finite()
            {
                feats.push((Feature::MinutesSinceOpen.as_str(), m));
            }
            let first = s.history[0];
            let mut abs_move = 0.0;
            if first > 0.0 {
                let change = (current / first - 1.0) * 10_000.0;
                if change.is_finite() {
                    feats.push((Feature::MoveBps.as_str(), change));
                    abs_move = change.abs();
                    feats.push((Feature::AbsoluteMoveBps.as_str(), abs_move));
                    if let Some(med) = median {
                        if med.is_finite() {
                            feats.push((Feature::MarketMoveBps.as_str(), med));
                        }
                        let rel = change - med;
                        if rel.is_finite() {
                            feats.push((Feature::MarketRelativeBps.as_str(), rel));
                            feats.push((Feature::AbsoluteMarketRelativeBps.as_str(), rel.abs()));
                        }
                    }
                }
            }
            if s.len > 1 {
                let prices = &s.history[..s.len];
                let mut lo = current;
                let mut hi = current;
                for &p in prices {
                    lo = lo.min(p);
                    hi = hi.max(p);
                }
                if hi > lo {
                    let rp = (current - lo) / (hi - lo);
                    if rp.is_finite() {
                        feats.push((Feature::RangePosition.as_str(), rp));
                    }
                }
                let mut ret_buf = [0.0f64; LOOKBACK];
                let mut ret_len = 0usize;
                let mut sum = 0.0f64;
                for w in prices.windows(2) {
                    if w[0] > 0.0 {
                        let ret = (w[1] / w[0] - 1.0) * 10_000.0;
                        ret_buf[ret_len] = ret;
                        ret_len += 1;
                        sum += ret;
                    }
                }
                if ret_len > 0 {
                    let mean = sum / ret_len as f64;
                    let mut var = 0.0f64;
                    for &v in &ret_buf[..ret_len] {
                        let d = v - mean;
                        var += d * d;
                    }
                    let vol = (var / ret_len as f64).sqrt();
                    if vol.is_finite() {
                        feats.push((Feature::VolatilityBps.as_str(), vol));
                    }
                }
            }
            if let Some(state) = self.scanner.sessions.get(idx) {
                if state.cum_volume > 0 {
                    let vwap_paise =
                        state.cum_typical_paise_volume as f64 / (3.0 * state.cum_volume as f64);
                    let vwap = vwap_paise / 100.0;
                    if vwap.is_finite() && vwap > 0.0 {
                        feats.push((Feature::SessionVwap.as_str(), vwap));
                    }
                    let traded = state.cum_traded_paise as f64 / 100.0;
                    if traded.is_finite() {
                        feats.push((Feature::TradedValue.as_str(), traded));
                    }
                    if let Some(rvol) =
                        settings.relative_volume(state.cum_volume, state.avg_daily_volume, mins)
                        && rvol.is_finite()
                    {
                        feats.push((Feature::RelVolumeTod.as_str(), rvol));
                    }
                }
                if let Some(bar) = bars[idx]
                    && let Some(imbalance) = bar_imbalance(bar)
                {
                    feats.push((Feature::BookImbalance.as_str(), imbalance));
                }
                if let Some(reference) = state.ref_paise
                    && reference > 0
                {
                    let reference = reference as f64;
                    let lower = reference * (1.0 - CIRCUIT_BAND_FRACTION);
                    let upper = reference * (1.0 + CIRCUIT_BAND_FRACTION);
                    let current_paise = current * 100.0;
                    let distance = ((current_paise - lower).min(upper - current_paise))
                        / current_paise
                        * 10_000.0;
                    if distance.is_finite() {
                        feats.push((Feature::CircuitDistanceBps.as_str(), distance));
                    }
                }
                if let Some(pc) = state.prev_close
                    && pc > 0
                {
                    feats.push((Feature::PrevClose.as_str(), pc as f64 / 100.0));
                    if let Some(open) = state.day_open
                        && open > 0
                    {
                        let gap = (open as f64 / pc as f64 - 1.0) * 10_000.0;
                        if gap.is_finite() {
                            feats.push((Feature::OvernightGapBps.as_str(), gap));
                        }
                    }
                }
                if let Some(ph) = state.prev_high
                    && ph > 0
                {
                    feats.push((Feature::PrevHigh.as_str(), ph as f64 / 100.0));
                }
                if let Some(pl) = state.prev_low
                    && pl > 0
                {
                    feats.push((Feature::PrevLow.as_str(), pl as f64 / 100.0));
                }
                if let Some(atr) = state.atr_20d_bps {
                    feats.push((Feature::Atr20dBps.as_str(), atr));
                }
                if let Some(r5) = state.ret_5d_bps {
                    feats.push((Feature::Ret5dBps.as_str(), r5));
                }
                if let Some(h20) = state.high_20d
                    && h20 > 0
                {
                    let dist = ((current * 100.0) / h20 as f64 - 1.0) * 10_000.0;
                    if dist.is_finite() {
                        feats.push((Feature::DistHigh20dBps.as_str(), dist));
                    }
                }
            }
            rank += 1;
            prospects.push(ActionProspect {
                key: key.as_str(),
                rank,
                score: abs_move,
                features: feats,
            });
            prospect_map.push(idx);
        }

        // Build ActionInstrument and ActionQuote slices directly from the
        // pre-sorted lexicographic index without cloning Instrument structs
        // or round-tripping paise through Decimal.
        for &idx in &day.lex_order {
            if let Some(q) = close_buf[idx] {
                let key = selected[idx].as_str();
                instruments.push(ActionInstrument {
                    key,
                    tick_paise: day.ticks[idx],
                    lot_size: 1,
                });
                let (bid_units, ask_units) =
                    quote_units(q.units, bars[idx].and_then(bar_imbalance));
                quotes.push((
                    key,
                    ActionQuote {
                        bid_paise: Some(q.bid_paise),
                        ask_paise: Some(q.ask_paise),
                        bid_units,
                        ask_units,
                        last_paise: None,
                        at_ms: at,
                    },
                ));
            }
        }
        if !self.book.positions.is_empty() {
            for key in self.book.positions.keys() {
                let in_close = day
                    .key_to_selected
                    .get(key.as_str())
                    .is_some_and(|&idx| close_buf[idx].is_some());
                if !in_close {
                    let request_key = r
                        .instruments
                        .get_key_value(key.as_str())
                        .map(|(key, _)| key.as_str())
                        .ok_or("minute_replay_key_missing")?;
                    instruments.push(ActionInstrument {
                        key: request_key,
                        tick_paise: self.ticks[key],
                        lot_size: 1,
                    });
                }
            }
        }

        let equity = if self.book.positions.is_empty() {
            self.book.cash
        } else {
            self.book.equity()?
        };
        let capital = self.book.allocation()?;
        if self.book.fills.len() != self.realised_fills_len {
            let realised = self
                .book
                .realised_net_pnl()
                .into_iter()
                .flatten()
                .try_fold(Amount::ZERO, |sum, p| sum.checked_add(p))?;
            self.realised_today_paise = paise(realised)?;
            self.realised_fills_len = self.book.fills.len();
        }

        if !self.book.positions.is_empty() {
            for (key, p) in &self.book.positions {
                let held_key = r
                    .instruments
                    .get_key_value(key.as_str())
                    .map(|(key, _)| key.as_str())
                    .ok_or("minute_replay_key_missing")?;
                positions.push((
                    held_key,
                    ActionHeld {
                        units: p.units,
                        entry_paise: paise(p.entry.amount())?,
                        mark_paise: paise(p.mark.amount())?,
                        marked_at_ms: p.marked_at,
                        exit_intent: p
                            .exit_intent
                            .as_ref()
                            .map(crate::option_backtest::exit_paise)
                            .transpose()?
                            .unwrap_or_default(),
                    },
                ));
            }
        }

        let obs = ActionObservation {
            at_ms: at,
            prospects: std::mem::take(prospects),
            options: None,
            instruments: std::mem::take(instruments),
            quotes: std::mem::take(quotes),
            positions: std::mem::take(positions),
            book: ActionBook {
                sleeve: SLEEVE,
                equity_paise: paise(equity)?,
                cash_paise: paise(self.book.sleeve_spendable_cash(SLEEVE, at)?)?,
                open_positions: self.book.positions.len() as u64,
                max_positions: r.sizing.max_positions.into(),
                realised_today_paise: self.realised_today_paise,
                drawdown_bps: u64::try_from(
                    capital
                        .checked_sub(equity)?
                        .max(Amount::ZERO)
                        .checked_mul(Amount::from_integer(10_000))?
                        .checked_floor_ratio(capital)?,
                )?,
            },
            sizing: self.sizing,
            costs: self.costs,
        };
        let mut obs = obs;
        self.diagnostics.calls += 1;
        let result = self.script.call(&obs);
        for (idx, p) in prospect_map.drain(..).zip(obs.prospects.iter_mut()) {
            feature_pool[idx] = std::mem::take(&mut p.features);
        }
        prospect_map.clear();
        obs.prospects.clear();
        *prospects = obs.prospects;
        *instruments = obs.instruments;
        *quotes = obs.quotes;
        *positions = obs.positions;

        match result {
            Ok(outputs) if outputs.is_empty() => (),
            Ok(outputs) => {
                // Only materialize owned Instrument structs when the strategy
                // actually emitted actions.
                let mut shown: Vec<Instrument> =
                    Vec::with_capacity(day.lex_order.len() + self.book.positions.len());
                for &idx in &day.lex_order {
                    if close_buf[idx].is_some() {
                        shown.push(day.instruments[idx].clone());
                    }
                }
                for key in self.book.positions.keys() {
                    let in_close = day
                        .key_to_selected
                        .get(key.as_str())
                        .is_some_and(|&idx| close_buf[idx].is_some());
                    if !in_close {
                        shown.push(r.instruments[key].clone());
                    }
                }
                let meta: Vec<_> = outputs
                    .iter()
                    .map(|o| {
                        (
                            o.side,
                            o.instrument_key.clone(),
                            o.limit_price_paise,
                            o.units,
                            o.exit_intent.stop_paise,
                            o.exit_intent.target_paise,
                        )
                    })
                    .collect();
                match planner_actions(outputs, &shown) {
                    Ok(actions) if !actions.is_empty() => {
                        let mut intents = Vec::with_capacity(actions.len());
                        for ((side, key, limit_paise, units, stop_paise, target_paise), action) in
                            meta.into_iter().zip(actions)
                        {
                            // Match live paper execution: a buy whose max_price
                            // cannot clear observed_ask + slippage_bps is
                            // rejected immediately rather than resting until
                            // the next bar open. Preserve contract errors so
                            // SleeveDecision still counts them as failures.
                            if side == ActionSide::Buy
                                && units.is_none()
                                && let Some(limit_paise) = limit_paise
                                && let Some(&idx) = day.key_to_selected.get(key.as_str())
                                && let Some(q) = close_buf[idx]
                                && stop_paise.is_some_and(|s| s > 0 && s < q.bid_paise)
                                && target_paise.is_none_or(|t| t > limit_paise)
                            {
                                let ask = Price::try_from(Amount::from_paise(q.ask_paise))?;
                                let min_fill = Portfolio::execution_with_costs(
                                    ask,
                                    day.instruments[idx].tick,
                                    true,
                                    &r.fees,
                                )?;
                                let limit = Price::try_from(Amount::from_paise(limit_paise))?;
                                if limit < min_fill {
                                    self.diagnostics.buy_signals += 1;
                                    *self
                                        .diagnostics
                                        .entry_rejections
                                        .entry("price_above_max".into())
                                        .or_default() += 1;
                                    continue;
                                }
                            }
                            intents.push(Intent::from(action));
                        }
                        if !intents.is_empty() {
                            self.pending = Some(Pending {
                                due: at + i64::try_from(r.decision_latency_ms)?,
                                instruments: shown,
                                held_at_signal: self.book.positions.keys().cloned().collect(),
                                intents,
                            });
                        }
                    }
                    Ok(_) => (),
                    Err(code) => self.diagnostics.failure(code),
                }
            }
            Err(error) => self.diagnostics.failure(error.code.as_str()),
        }
        Ok(())
    }
}

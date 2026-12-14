use super::*;
use nivra_core::{
    execution::minutes_since_open,
    market::MAX_FINANCIAL_AGE_MS,
    strategy::{Feature, median_move},
};
use nivra_luau::luau::action::{
    ActionBook, ActionHeld, ActionInstrument, ActionObservation, ActionProspect, ActionQuote,
};

const LOOKBACK: usize = 20;
const SESSION_START_MINUTE: u32 = 555;
const HISTORY_INTERVAL_MS: i64 = 30_000;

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

/// Zero-allocation per-day feature scanner matching `Scanner::observe_price` +
/// `indexed_features` with `fields = None` bit-for-bit.
#[derive(Default)]
pub(super) struct FastScanner {
    samples: Vec<FastSample>,
    moves: Vec<f64>,
    feature_bufs: Vec<Vec<(&'static str, f64)>>,
}

impl FastScanner {
    pub(super) fn reset(&mut self) {
        self.samples.clear();
    }

    fn ensure_len(&mut self, n: usize) {
        if self.samples.len() < n {
            self.samples.resize(n, FastSample::default());
        }
        if self.feature_bufs.len() < n {
            self.feature_bufs.resize_with(n, || Vec::with_capacity(8));
        }
    }
}

impl Lane {
    pub(super) fn observe_dense(
        &mut self,
        r: &Request,
        at: i64,
        day: &DayContext<'_>,
        close_buf: &[Option<FastQuote>],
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

        let mut prospects: Vec<ActionProspect<'_>> = Vec::with_capacity(n);
        let mut rank = 0u64;
        for (idx, key) in day.selected.iter().enumerate() {
            if close_buf[idx].is_none() || self.book.positions.contains_key(key) {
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
            let feats = &mut self.scanner.feature_bufs[idx];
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
            rank += 1;
            prospects.push(ActionProspect {
                key: key.as_str(),
                rank,
                score: abs_move,
                features: feats.clone(),
            });
        }

        // Build ActionInstrument and ActionQuote slices directly from the
        // pre-sorted lexicographic index without cloning Instrument structs
        // or round-tripping paise through Decimal.
        let mut action_instruments =
            Vec::with_capacity(day.lex_order.len() + self.book.positions.len());
        let mut action_quotes = Vec::with_capacity(day.lex_order.len());
        for &idx in &day.lex_order {
            if let Some(q) = close_buf[idx] {
                let key = day.selected[idx].as_str();
                action_instruments.push(ActionInstrument {
                    key,
                    tick_paise: day.ticks[idx],
                    lot_size: 1,
                });
                action_quotes.push((
                    key,
                    ActionQuote {
                        bid_paise: Some(q.bid_paise),
                        ask_paise: Some(q.ask_paise),
                        bid_units: q.units,
                        ask_units: q.units,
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
                    action_instruments.push(ActionInstrument {
                        key: key.as_str(),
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

        let positions: Vec<(&str, ActionHeld)> = if self.book.positions.is_empty() {
            Vec::new()
        } else {
            self.book
                .positions
                .iter()
                .map(|(key, p)| {
                    Ok((
                        key.as_str(),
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
                    ))
                })
                .collect::<Result<_>>()?
        };

        let obs = ActionObservation {
            at_ms: at,
            prospects,
            options: None,
            instruments: action_instruments,
            quotes: action_quotes,
            positions,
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

        match self.script.call(&obs) {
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
                match planner_actions(outputs, &shown) {
                    Ok(actions) if !actions.is_empty() => {
                        self.pending = Some(Pending {
                            due: at + i64::try_from(r.decision_latency_ms)?,
                            instruments: shown,
                            intents: actions.into_iter().map(Intent::from).collect(),
                        });
                    }
                    Ok(_) => (),
                    Err(_) => self.failures += 1,
                }
            }
            Err(_) => self.failures += 1,
        }
        Ok(())
    }
}

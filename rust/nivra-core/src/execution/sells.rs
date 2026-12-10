use super::*;

impl Fill {
    pub(super) fn priced(
        at: i64,
        lot: Lot<'_>,
        expected_price: Price,
        buy: bool,
        units: u64,
        costs: CostStack,
        quote_clock: crate::intraday::Clock,
    ) -> Result<Self> {
        let instrument = lot.instrument;
        let price = Portfolio::execution_with_costs(expected_price, instrument.tick, buy, &costs)?;
        let difference = if buy {
            price.amount().checked_sub(expected_price.amount())?
        } else {
            expected_price.amount().checked_sub(price.amount())?
        };
        let numerator: rust_decimal::Decimal = difference.to_string().parse()?;
        let denominator: rust_decimal::Decimal = expected_price.amount().to_string().parse()?;
        let slippage_bps = numerator
            .checked_mul(rust_decimal::Decimal::from(10_000))
            .and_then(|v| v.checked_div(denominator))
            .map(|v| Amount::parse(&v.round_dp(8).to_string()))
            .transpose()?;
        Ok(Self {
            at,
            instrument: instrument.clone(),
            sleeve: lot.sleeve,
            product: lot.product,
            units,
            buy,
            price,
            fee: Amount::ZERO,
            fee_capped_at_proceeds: false,
            intraday_units: 0,
            sweep: None,
            expected_price,
            quote_clock: Some(quote_clock),
            slippage_bps,
            decision_id: None,
            exit_reason: None,
            costs,
            slot: None,
        })
    }

    /// Charge this fill as an order of its own.
    pub(super) fn charge_alone(&mut self) -> Result<()> {
        let fees = order_fees(std::slice::from_ref(self), &self.costs)?;
        self.fee = fees.fee;
        self.fee_capped_at_proceeds = fees.capped;
        Ok(())
    }

    /// Whether this fill's net proceeds are spendable in `today`'s session.
    /// A sell matched with units bought in the same session settles at once;
    /// a delivered sell settles in a later session.
    pub(super) fn settled(&self, today: crate::time::ExchangeDate) -> Result<bool> {
        if self.intraday_units == self.units {
            return Ok(true);
        }
        Ok(crate::time::Timestamp::from_epoch_millis(self.at)?.ist_date() < today)
    }

    pub(super) fn notional(&self) -> Result<Amount> {
        Ok(self
            .price
            .amount()
            .checked_mul(Amount::from_unsigned(self.units))?)
    }
}

impl Portfolio {
    pub(super) fn sell_planned(
        &mut self,
        now: i64,
        instrument: &Instrument,
        quote: &Quote,
        units: u64,
        minimum: Price,
        decision: &str,
    ) -> Result<std::result::Result<(), Refused>> {
        let facts = RefusalFacts {
            units: Some(units),
            ..RefusalFacts::default()
        };
        let Some(held) = self
            .positions
            .get(&instrument.key)
            .filter(|held| held.instrument == *instrument && held.units >= units)
        else {
            return Ok(Err(Refused {
                reason: Refusal::NoHeldUnits,
                facts: RefusalFacts {
                    held_units: Some(self.positions.get(&instrument.key).map_or(0, |p| p.units)),
                    ..facts
                },
            }));
        };
        if !quote.valid_deeper_bids(held.instrument.tick) {
            return Err("invalid_bid_depth".into());
        }
        let available = displayed(quote);
        if available < units {
            return Ok(Err(Refused {
                reason: Refusal::InsufficientDepth,
                facts: RefusalFacts {
                    depth_units: Some(available),
                    ..facts
                },
            }));
        }
        let held_sleeve = held.sleeve;
        let intraday = self.intraday_units(held, now, units)?;
        let sweep = SellSweep::price(
            now,
            held,
            quote,
            units,
            intraday,
            None,
            Some(decision),
            self.fee_policy(&instrument.key)?,
        )?;
        if let Some(fill) = sweep.fills.iter().find(|fill| fill.price < minimum) {
            return Ok(Err(Refused {
                reason: Refusal::PriceBelowMin,
                facts: RefusalFacts {
                    bid: Some(fill.expected_price.amount().to_string()),
                    price_with_costs: Some(fill.price.amount().to_string()),
                    max_price: Some(minimum.amount().to_string()),
                    ..facts
                },
            }));
        }
        if !sweep.commit(self, &instrument.key)? {
            return Ok(Err(Refused {
                reason: Refusal::SellCashNegative,
                facts: RefusalFacts {
                    cash: Some(self.sleeve_cash(held_sleeve)?.to_string()),
                    ..facts
                },
            }));
        }
        self.model_led = true;
        Ok(Ok(()))
    }

    /// Sell as many units as this receipt allows. The total is a whole
    /// number of lots, even when the order has fills at several prices.
    /// Returns whether the position is flat.
    pub fn sell_protected(
        &mut self,
        now: i64,
        key: &str,
        quote: &Quote,
        reason: ExitReason,
        decision: Option<&str>,
    ) -> Result<bool> {
        let held = self.positions.get(key).ok_or("sell_without_position")?;
        if self.stopped
            || self.closed
            || !quote.fresh(now, MAX_FINANCIAL_AGE_MS)
            || quote.bid > quote.ask
        {
            return Ok(false);
        }
        let lot = if held.sleeve == SleeveId::Options {
            let session = self.option_session(now)?;
            let contract = self.option_contract(key).ok_or("option_contract_unknown")?;
            if contract.validate().is_err()
                || contract.key != held.instrument.key
                || contract.tick != held.instrument.tick
                || contract.expiry < session
            {
                return Err("option_contract_invalid".into());
            }
            contract.lot_size
        } else {
            1
        };
        if !quote.valid_deeper_bids(held.instrument.tick) {
            return Err("invalid_bid_depth".into());
        }
        let units = held.units.min(displayed(quote)) / lot * lot;
        if units == 0 {
            return Ok(false);
        }
        let flat = units == held.units;
        let intraday = self.intraday_units(held, now, units)?;
        let sweep = SellSweep::price(
            now,
            held,
            quote,
            units,
            intraday,
            Some(reason),
            decision,
            self.fee_policy(key)?,
        )?;
        if !sweep.commit(self, key)? {
            return Err("sell_cash_negative".into());
        }
        Ok(flat)
    }
}

fn displayed(quote: &Quote) -> u64 {
    quote
        .bids()
        .fold(0_u64, |sum, level| sum.saturating_add(level.units))
}

struct SellSweep {
    fills: Vec<Fill>,
    units: u64,
}

/// One paper order's fee and how it splits across the fills that make it up.
struct OrderFees {
    turnover: Amount,
    fee: Amount,
    capped: bool,
    shares: Vec<Amount>,
}

/// Price one order's fee and split it across its fills. A buy, or a sell at a
/// single price, is an order of one fill. A sell that fills at several bid
/// levels is still one order: the fixed `per_order` charge and the upward
/// rounding step apply once, to the whole executed turnover. Each fill pays
/// its own bps share and the last fill carries the fixed charge and the
/// rounding residue.
fn order_fees(fills: &[Fill], costs: &CostStack) -> Result<OrderFees> {
    let first = fills.first().ok_or("order_without_fills")?;
    let side = if first.buy { Side::Buy } else { Side::Sell };
    let class = first.instrument.cost_class();
    let turnover = fills.iter().try_fold(Amount::ZERO, |sum, fill| {
        Ok::<Amount, Box<dyn std::error::Error>>(sum.checked_add(fill.notional()?)?)
    })?;
    let (intraday, delivery) = fills.iter().try_fold(
        (Amount::ZERO, Amount::ZERO),
        |(intraday, delivery), fill| {
            let share = fill.notional()?;
            let sold_intraday = fill
                .price
                .amount()
                .checked_mul(Amount::from_unsigned(fill.intraday_units))?;
            let sold_intraday = share.min(sold_intraday);
            Ok::<_, Box<dyn std::error::Error>>((
                intraday.checked_add(sold_intraday)?,
                delivery.checked_add(share.checked_sub(sold_intraday)?)?,
            ))
        },
    )?;
    let order = CostOrder {
        side,
        class,
        intraday: Money::try_from(intraday)?,
        delivery: Money::try_from(delivery)?,
    };
    let fee = costs.charge(order)?.amount();
    let worthless_option =
        side == Side::Sell && first.sleeve == SleeveId::Options && fee > turnover;
    if worthless_option {
        // An option's fee is paid from its proceeds: an order worth less than
        // its own fee returns nothing and charges nothing.
        let shares = fills
            .iter()
            .map(Fill::notional)
            .collect::<Result<Vec<_>>>()?;
        return Ok(OrderFees {
            turnover,
            fee: turnover,
            capped: true,
            shares,
        });
    }
    let mut shares = Vec::with_capacity(fills.len());
    let mut fixed = fee;
    for fill in fills {
        let share = fill
            .price
            .amount()
            .checked_mul(Amount::from_unsigned(fill.intraday_units))?;
        let share = fill.notional()?.min(share);
        let variable = costs
            .variable(CostOrder {
                side,
                class,
                intraday: Money::try_from(share)?,
                delivery: Money::try_from(fill.notional()?.checked_sub(share)?)?,
            })?
            .amount();
        fixed = fixed.checked_sub(variable)?;
        shares.push(variable);
    }
    // The last fill carries the fixed charges and the rounding residue. STT's
    // statutory rounding can make that residue a rebate larger than the last
    // fill's own share, so a negative remainder carries to earlier fills and a
    // fill is never charged a negative fee.
    for share in shares.iter_mut().rev() {
        if fixed >= Amount::ZERO {
            *share = share.checked_add(fixed)?;
            fixed = Amount::ZERO;
            break;
        }
        let absorb = Amount::ZERO.checked_sub(fixed)?.min(*share);
        *share = share.checked_sub(absorb)?;
        fixed = fixed.checked_add(absorb)?;
    }
    if fixed != Amount::ZERO {
        return Err("order_fee_split".into());
    }
    Ok(OrderFees {
        turnover,
        fee,
        capped: false,
        shares,
    })
}

/// What the fee policy charges for one persisted fill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExpectedFee {
    /// The fee this fill pays.
    pub fee: Amount,
    /// This fill is a worthless option's proceeds, charged instead of a fee.
    pub capped: bool,
}

/// What the fee policy charges for every persisted fill, in order. A sweep's
/// fills are checked together, against the one order fee it recorded.
pub fn fee_expectations(fills: &[Fill]) -> Result<Vec<ExpectedFee>> {
    let mut expected = Vec::with_capacity(fills.len());
    let mut index = 0;
    while let Some(fill) = fills.get(index) {
        fill.costs.validate()?;
        let Some(sweep) = fill.sweep else {
            let fees = order_fees(std::slice::from_ref(fill), &fill.costs)?;
            expected.push(ExpectedFee {
                fee: fees.fee,
                capped: fees.capped,
            });
            index += 1;
            continue;
        };
        let levels = usize::try_from(sweep.levels).map_err(|_| "sweep_levels_range")?;
        if sweep.level != 0 || levels < 2 {
            return Err("sweep_fee_shape".into());
        }
        let members = fills
            .get(index..index + levels)
            .ok_or("sweep_fee_truncated")?;
        for (level, member) in members.iter().enumerate() {
            let shared = member.sweep.as_ref().ok_or("sweep_fee_shape")?;
            if usize::try_from(shared.level).ok() != Some(level)
                || shared.levels != sweep.levels
                || shared.turnover != sweep.turnover
                || shared.fee != sweep.fee
                || member.at != fill.at
                || member.quote_clock != fill.quote_clock
                || member.instrument != fill.instrument
                || member.buy
                || member.costs != fill.costs
            {
                return Err("sweep_fee_shape".into());
            }
        }
        let fees = order_fees(members, &fill.costs)?;
        if fees.turnover != sweep.turnover || fees.fee != sweep.fee {
            return Err("fee_reconciliation".into());
        }
        expected.extend(fees.shares.into_iter().map(|share| ExpectedFee {
            fee: share,
            capped: fees.capped,
        }));
        index += levels;
    }
    Ok(expected)
}

impl SellSweep {
    #[allow(clippy::too_many_arguments)]
    fn price(
        now: i64,
        held: &Position,
        quote: &Quote,
        units: u64,
        intraday_units: u64,
        reason: Option<ExitReason>,
        decision: Option<&str>,
        costs: CostStack,
    ) -> Result<Self> {
        let mut fills = Vec::new();
        let mut remaining = units;
        for level in quote.bids() {
            if remaining == 0 {
                break;
            }
            let units = remaining.min(level.units);
            let mut fill = Fill::priced(
                now,
                Lot {
                    instrument: &held.instrument,
                    sleeve: held.sleeve,
                    product: held.product,
                },
                level.price,
                false,
                units,
                costs.clone(),
                quote.clock(),
            )?;
            fill.exit_reason = reason;
            fill.decision_id = decision.map(str::to_owned);
            fill.slot = held.slot;
            fills.push(fill);
            remaining -= units;
        }
        // The order's intraday units pay the intraday STT rate. Assign them to
        // the cheapest fills, so a split order never understates the charge.
        let mut left = intraday_units;
        for fill in fills.iter_mut().rev() {
            let take = left.min(fill.units);
            fill.intraday_units = take;
            left -= take;
        }
        let fees = order_fees(&fills, &costs)?;
        let levels = u32::try_from(fills.len()).map_err(|_| "sweep_levels_range")?;
        for (level, (fill, share)) in fills.iter_mut().zip(fees.shares).enumerate() {
            fill.fee = share;
            fill.fee_capped_at_proceeds = fees.capped;
            if levels > 1 {
                fill.sweep = Some(SweepFee {
                    level: u32::try_from(level).map_err(|_| "sweep_levels_range")?,
                    levels,
                    turnover: fees.turnover,
                    fee: fees.fee,
                });
            }
        }
        Ok(Self { fills, units })
    }

    fn commit(self, book: &mut Portfolio, key: &str) -> Result<bool> {
        let sleeve = self
            .fills
            .first()
            .map(|fill| fill.sleeve)
            .ok_or("order_without_fills")?;
        let mut sleeve_cash = None;
        let mut cash = book.cash;
        for fill in &self.fills {
            let net = fill.notional()?.checked_sub(fill.fee)?;
            cash = cash.checked_add(net)?;
            // Read the sleeve ledger only if a fill needs cash to cover its fees.
            if net < Amount::ZERO && sleeve_cash.is_none() {
                sleeve_cash = Some(
                    book.sleeve_cash(sleeve)?
                        .checked_add(cash.checked_sub(book.cash)?.checked_sub(net)?)?,
                );
            }
            if let Some(balance) = &mut sleeve_cash {
                *balance = balance.checked_add(net)?;
                if *balance < Amount::ZERO {
                    return Ok(false);
                }
            }
            if cash < Amount::ZERO {
                return Ok(false);
            }
        }
        let position = book.positions.get_mut(key).ok_or("sell_without_position")?;
        position.units = position
            .units
            .checked_sub(self.units)
            .ok_or("sell_identity_or_units")?;
        if position.units == 0 {
            book.positions.remove(key);
        }
        book.cash = cash;
        book.fills.extend(self.fills);
        Ok(true)
    }
}

//! Derivative context families: near-the-money index options and index
//! futures read from the session's BOD instrument master. Every key, lot,
//! tick and expiry comes from a BOD row; nothing is derived from a symbol.
//! Families stream on the Full socket as context. They are tradeable only
//! where the paper book already supports the contract (the Nifty chain).
use super::*;
use crate::runtime::options::universe::{
    MAX_BOD_BYTES, MAX_BOD_DECODED, MAX_BOD_ROWS, bod_expiry_date, number, text,
};
use nivra_core::finance::{Amount, Price};
use nivra_core::market::Segment;
use nivra_core::time::ExchangeDate;
use std::io::Read as _;

/// The most contract rows one session keeps for all configured underlyings.
const MAX_CONTRACTS: usize = 40_000;

/// `discovery.market_feed.derivatives`. Off until `underlyings` names an index.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Derivatives {
    /// Index keys whose options and futures stream, highest priority first.
    pub underlyings: Vec<String>,
    /// Strikes kept on each side of the strike nearest the spot.
    pub strikes_each_side: u32,
    /// Option expiries kept per underlying, nearest first.
    pub option_expiries: usize,
    /// Futures expiries kept per underlying, nearest first.
    pub future_expiries: usize,
}

impl Default for Derivatives {
    fn default() -> Self {
        Self {
            underlyings: Vec::new(),
            strikes_each_side: 10,
            option_expiries: 2,
            future_expiries: 2,
        }
    }
}

impl Derivatives {
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The most keys the families can ask for when every window is full.
    pub(crate) fn max_keys(&self) -> usize {
        let chain = (2 * self.strikes_each_side as usize + 1) * 2;
        self.underlyings.len() * (self.option_expiries * chain + self.future_expiries)
    }

    pub(crate) fn validate(&self, shortlist_size: usize) -> Result<()> {
        let unique = self.underlyings.iter().collect::<BTreeSet<_>>().len();
        let valid = self.underlyings.len() <= 8
            && unique == self.underlyings.len()
            && self.underlyings.iter().all(|key| {
                key.strip_prefix("NSE_INDEX|")
                    .is_some_and(|id| !id.is_empty() && id.len() <= 118)
            })
            && (1..=50).contains(&self.strikes_each_side)
            && self.option_expiries <= 4
            && self.future_expiries <= 3
            && self.max_keys() + shortlist_size <= SocketMode::Full.limit();
        if !valid {
            return Err("market_feed_derivatives_invalid".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kind {
    Future,
    Call,
    Put,
}

/// One BOD contract row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Contract {
    pub key: String,
    pub symbol: String,
    pub underlying_key: String,
    pub kind: Kind,
    pub expiry: ExchangeDate,
    /// `None` for a future.
    pub strike: Option<Price>,
    pub lot_size: u64,
    pub tick: Price,
}

fn parse(row: &Value, underlyings: &BTreeSet<&str>, session: ExchangeDate) -> Option<Contract> {
    if row["segment"] != "NSE_FO" || row["exchange"] != "NSE" {
        return None;
    }
    let underlying_key = row["underlying_key"].as_str()?;
    if !underlyings.contains(underlying_key) {
        return None;
    }
    let kind = match row["instrument_type"].as_str()? {
        "FUT" => Kind::Future,
        "CE" => Kind::Call,
        "PE" => Kind::Put,
        _ => return None,
    };
    let key = text(&row["instrument_key"])?;
    if Segment::from_key(key) != Some(Segment::NseFo) || key.len() > 256 {
        return None;
    }
    let expiry = bod_expiry_date(&row["expiry"]).filter(|expiry| *expiry >= session)?;
    let strike = match kind {
        Kind::Future => None,
        Kind::Call | Kind::Put => Some(Price::try_from(number(&row["strike_price"])?).ok()?),
    };
    // Provider masters store tick sizes in paise.
    let tick = number(&row["tick_size"])
        .filter(|tick| *tick > Amount::ZERO)?
        .checked_mul(Amount::parse("0.01").ok()?)
        .ok()
        .and_then(|tick| Price::try_from(tick).ok())?;
    Some(Contract {
        key: key.to_owned(),
        symbol: text(&row["trading_symbol"])?.to_owned(),
        underlying_key: underlying_key.to_owned(),
        kind,
        expiry,
        strike,
        lot_size: row["lot_size"].as_u64().filter(|lot| *lot > 0)?,
        tick,
    })
}

/// Stream the gzipped BOD array and keep only the configured underlyings'
/// unexpired futures and options. The catalog is never held as a Value tree.
pub(crate) fn read_bod(
    bod: &[u8],
    underlyings: &[String],
    session: ExchangeDate,
) -> Result<Vec<Contract>> {
    struct Rows<'a> {
        underlyings: BTreeSet<&'a str>,
        session: ExchangeDate,
    }
    impl<'de> serde::de::Visitor<'de> for Rows<'_> {
        type Value = Vec<Contract>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("BOD instrument array")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut kept = Vec::new();
            let mut seen = 0usize;
            while let Some(row) = seq.next_element::<Value>()? {
                seen += 1;
                if seen > MAX_BOD_ROWS || kept.len() > MAX_CONTRACTS {
                    return Err(serde::de::Error::custom("feed_bod_rows"));
                }
                if let Some(contract) = parse(&row, &self.underlyings, self.session) {
                    kept.push(contract);
                }
            }
            Ok(kept)
        }
    }
    if bod.len() as u64 > MAX_BOD_BYTES {
        return Err("feed_bod_size".into());
    }
    let decoder = flate2::read::MultiGzDecoder::new(bod).take(MAX_BOD_DECODED.saturating_add(1));
    let mut de = serde_json::Deserializer::from_reader(decoder);
    let rows = serde::de::Deserializer::deserialize_seq(
        &mut de,
        Rows {
            underlyings: underlyings.iter().map(String::as_str).collect(),
            session,
        },
    )
    .map_err(|_| "feed_bod_invalid")?;
    de.end().map_err(|_| "feed_bod_invalid")?;
    Ok(rows)
}

/// One underlying's contracts, grouped for selection.
#[derive(Default)]
struct Family {
    futures: Vec<Contract>,
    /// Expiry, then strike, then the call and put at that strike.
    options: BTreeMap<ExchangeDate, BTreeMap<Price, Vec<Contract>>>,
}

/// The configured families and the strike each option window is centred on.
pub(crate) struct Families {
    settings: Derivatives,
    families: BTreeMap<String, Family>,
    by_key: Arc<BTreeMap<String, Contract>>,
    centres: BTreeMap<(String, ExchangeDate), Price>,
}

/// The keys one family streams after a selection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Selected {
    pub underlying: String,
    pub futures: Vec<String>,
    pub options: Vec<String>,
    /// Option windows wait for a spot; futures do not.
    pub spot: Option<Price>,
}

fn distance(a: Price, b: Price) -> Amount {
    if a >= b {
        a.amount().checked_sub(b.amount())
    } else {
        b.amount().checked_sub(a.amount())
    }
    .unwrap_or(Amount::ZERO)
}

impl Families {
    pub(crate) fn new(settings: &Derivatives, contracts: Vec<Contract>) -> Self {
        let mut families: BTreeMap<String, Family> = settings
            .underlyings
            .iter()
            .map(|key| (key.clone(), Family::default()))
            .collect();
        let mut by_key = BTreeMap::new();
        for contract in contracts {
            if by_key.contains_key(&contract.key) {
                continue;
            }
            let Some(family) = families.get_mut(&contract.underlying_key) else {
                continue;
            };
            match contract.strike {
                None => family.futures.push(contract.clone()),
                Some(strike) => family
                    .options
                    .entry(contract.expiry)
                    .or_default()
                    .entry(strike)
                    .or_default()
                    .push(contract.clone()),
            }
            by_key.insert(contract.key.clone(), contract);
        }
        for family in families.values_mut() {
            family
                .futures
                .sort_by(|a, b| a.expiry.cmp(&b.expiry).then_with(|| a.key.cmp(&b.key)));
            for strikes in family.options.values_mut() {
                for pair in strikes.values_mut() {
                    pair.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.key.cmp(&b.key)));
                }
            }
        }
        Self {
            settings: settings.clone(),
            families,
            by_key: Arc::new(by_key),
            centres: BTreeMap::new(),
        }
    }

    /// Read the BOD the universe preparation saved for this session.
    pub(crate) fn load(c: &Config, settings: &Derivatives) -> Result<Self> {
        let bod =
            fs::read(c.directory.join("upstox-NSE.json.gz")).map_err(|_| "feed_bod_unavailable")?;
        let session = ExchangeDate::parse(&c.session.to_string())?;
        Ok(Self::new(
            settings,
            read_bod(&bod, &settings.underlyings, session)?,
        ))
    }

    /// Every kept contract by key, shared with health and the context view.
    pub(crate) fn contracts(&self) -> Arc<BTreeMap<String, Contract>> {
        self.by_key.clone()
    }

    /// Keys per family in configured priority order: the futures, then each
    /// option expiry with the strikes nearest the spot first. A window moves
    /// only after the spot is two strikes past its centre, so a spot sitting
    /// between strikes never churns subscriptions.
    pub(crate) fn select(&mut self, spots: &BTreeMap<String, Price>) -> Vec<Selected> {
        let each_side = self.settings.strikes_each_side as usize;
        let mut selected = Vec::new();
        for underlying in &self.settings.underlyings {
            let family = &self.families[underlying];
            let spot = spots.get(underlying).copied();
            let mut out = Selected {
                underlying: underlying.clone(),
                futures: family
                    .futures
                    .iter()
                    .map(|contract| contract.expiry)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .take(self.settings.future_expiries)
                    .flat_map(|expiry| {
                        family
                            .futures
                            .iter()
                            .filter(move |contract| contract.expiry == expiry)
                            .map(|contract| contract.key.clone())
                    })
                    .collect(),
                options: Vec::new(),
                spot,
            };
            if let Some(spot) = spot {
                for (expiry, strikes) in family.options.iter().take(self.settings.option_expiries) {
                    let ladder: Vec<Price> = strikes.keys().copied().collect();
                    let Some(nearest) = ladder
                        .iter()
                        .enumerate()
                        .min_by(|(_, a), (_, b)| {
                            distance(**a, spot)
                                .cmp(&distance(**b, spot))
                                .then_with(|| a.cmp(b))
                        })
                        .map(|(index, _)| index)
                    else {
                        continue;
                    };
                    let slot = (underlying.clone(), *expiry);
                    let centre = self
                        .centres
                        .get(&slot)
                        .and_then(|centre| ladder.iter().position(|strike| strike == centre))
                        .filter(|centre| centre.abs_diff(nearest) < 2)
                        .unwrap_or(nearest);
                    self.centres.insert(slot, ladder[centre]);
                    let mut window: Vec<usize> = (centre.saturating_sub(each_side)
                        ..(centre + each_side + 1).min(ladder.len()))
                        .collect();
                    window.sort_by_key(|index| index.abs_diff(centre));
                    out.options.extend(window.into_iter().flat_map(|index| {
                        strikes[&ladder[index]]
                            .iter()
                            .map(|contract| contract.key.clone())
                    }));
                }
            }
            selected.push(out);
        }
        selected
    }
}

/// Context rows for models and the dashboard: the streamed touch of each
/// selected contract. `tradeable: false` unless the paper book supports it.
pub(crate) fn context(
    contracts: &BTreeMap<String, Contract>,
    selected: &[Selected],
    points: &BTreeMap<String, Point>,
    now: i64,
) -> Value {
    let row = |key: &String| {
        let contract = contracts.get(key)?;
        let point = points.get(key);
        let touch = point
            .and_then(|point| point.depth.as_ref())
            .and_then(|depth| depth.touch.as_ref());
        Some(json!({
            "instrument_key": key,
            "symbol": contract.symbol,
            "kind": match contract.kind {
                Kind::Future => "future",
                Kind::Call => "call",
                Kind::Put => "put",
            },
            "expiry": contract.expiry,
            "strike": contract.strike,
            "lot_size": contract.lot_size,
            "ltp": point.map(|point| point.price),
            "bid": touch.map(|quote| quote.bid),
            "ask": touch.map(|quote| quote.ask),
            "bid_units": touch.map(|quote| quote.bid_units),
            "ask_units": touch.map(|quote| quote.ask_units),
            "receipt_age_ms": point.and_then(|point| now.checked_sub(point.receipt)),
            "fresh": touch.is_some_and(|quote| quote.fresh(now, MAX_FINANCIAL_AGE_MS)),
        }))
    };
    let families = selected
        .iter()
        .map(|family| {
            json!({
                "underlying_key": family.underlying,
                "spot": family.spot,
                "futures": family.futures.iter().filter_map(row).collect::<Vec<_>>(),
                "options": family.options.iter().filter_map(row).collect::<Vec<_>>(),
            })
        })
        .collect::<Vec<_>>();
    json!({
        "paper_only": true,
        "tradeable": false,
        "families": families,
        "limitations": [
            "Derivative families are context; only contracts the paper book already supports can be traded",
            "A touch is executable only while its receipt is at most 2 seconds old"
        ]
    })
}

#[cfg(test)]
mod tests;

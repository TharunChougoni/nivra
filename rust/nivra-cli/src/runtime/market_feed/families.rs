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

/// The most bytes one session manifest may hold.
const MAX_MANIFEST_BYTES: u64 = 8_000_000;
/// The most suspended rows one master may list.
const MAX_SUSPENDED_ROWS: usize = 300_000;

/// The session manifest that dates and hashes the instrument master. A file
/// prepared for another day, or one that changed after preparation, cannot
/// speak for this session's ticks, lots or suspensions.
fn session_manifest(c: &Config, bod: &[u8]) -> Result<Value> {
    let path = c.directory.join("wide-universe.json");
    let bytes =
        crate::read_bounded(&path, MAX_MANIFEST_BYTES).map_err(|_| "feed_bod_unavailable")?;
    let manifest: Value =
        serde_json::from_slice(&bytes).map_err(|_| "feed_bod_master_unrecorded")?;
    if manifest["session"].as_str() != Some(&c.session.to_string()) {
        return Err("feed_bod_session_mismatch".into());
    }
    if manifest["source_hashes"]["upstox_nse_bod_sha256"].as_str() != Some(&digest(bod)) {
        return Err("feed_bod_master_changed".into());
    }
    Ok(manifest)
}

/// The contracts the session's suspended list blocks. The list is dated and
/// hashed with the same manifest as the BOD.
fn suspended_contracts(c: &Config, manifest: &Value) -> Result<BTreeSet<String>> {
    let bytes = fs::read(c.directory.join("upstox-suspended.json.gz"))
        .map_err(|_| "feed_suspended_unavailable")?;
    if bytes.len() as u64 > MAX_BOD_BYTES {
        return Err("feed_suspended_size".into());
    }
    if manifest["source_hashes"]["upstox_suspended_bod_sha256"].as_str() != Some(&digest(&bytes)) {
        return Err("feed_suspended_master_changed".into());
    }
    struct Rows {
        keys: BTreeSet<String>,
        seen: usize,
    }
    impl<'de> serde::de::Visitor<'de> for Rows {
        type Value = BTreeSet<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("suspended instrument array")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            mut self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            while let Some(row) = seq.next_element::<Value>()? {
                self.seen += 1;
                if self.seen > MAX_SUSPENDED_ROWS {
                    return Err(serde::de::Error::custom("feed_suspended_rows"));
                }
                if row["segment"] != "NSE_FO" {
                    continue;
                }
                let Some(key) = row["instrument_key"].as_str() else {
                    continue;
                };
                self.keys.insert(key.to_owned());
            }
            Ok(self.keys)
        }
    }
    let decoder = flate2::read::MultiGzDecoder::new(bytes.as_slice());
    let mut de = serde_json::Deserializer::from_reader(decoder);
    let keys = serde::de::Deserializer::deserialize_seq(
        &mut de,
        Rows {
            keys: BTreeSet::new(),
            seen: 0,
        },
    )
    .map_err(|_| "feed_suspended_invalid")?;
    de.end().map_err(|_| "feed_suspended_invalid")?;
    Ok(keys)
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
    /// The session whose dated master supplied every key, lot and tick.
    session: ExchangeDate,
    /// Suspended contracts the master listed and this load refused.
    suspended_contracts: usize,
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
    /// A family set can never exist without the session its terms came from.
    pub(crate) fn new(
        settings: &Derivatives,
        contracts: Vec<Contract>,
        session: ExchangeDate,
    ) -> Self {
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
            session,
            suspended_contracts: 0,
        }
    }

    /// The session whose master supplied the contracts.
    pub(crate) fn session(&self) -> ExchangeDate {
        self.session
    }

    pub(crate) fn suspended_contracts(&self) -> usize {
        self.suspended_contracts
    }

    /// Read the BOD the universe preparation saved for this session. The
    /// session manifest dates it: a file from another day, or one that changed
    /// after preparation, never supplies a tick, lot or suspended status.
    pub(crate) fn load(c: &Config, settings: &Derivatives) -> Result<Self> {
        let bod =
            fs::read(c.directory.join("upstox-NSE.json.gz")).map_err(|_| "feed_bod_unavailable")?;
        let session = ExchangeDate::parse(&c.session.to_string())?;
        let manifest = session_manifest(c, &bod)?;
        let suspended = suspended_contracts(c, &manifest)?;
        let contracts = read_bod(&bod, &settings.underlyings, session)?
            .into_iter()
            .filter(|contract| !suspended.contains(&contract.key))
            .collect::<Vec<_>>();
        let mut families = Self::new(settings, contracts, session);
        families.suspended_contracts = suspended.len();
        Ok(families)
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

/// The call and put key at each strike of one expiry.
type Strikes<'a> = BTreeMap<Price, [Option<&'a String>; 2]>;

/// Context for models and the dashboard, kept small for the decision brief:
/// futures by contract, options as one row per strike for each expiry. A bid
/// or ask appears only while its touch is at most 2 s old; the last price and
/// open interest always do. `tradeable: false` throughout.
pub(crate) fn context(
    contracts: &BTreeMap<String, Contract>,
    selected: &[Selected],
    points: &BTreeMap<String, Point>,
    now: i64,
    session: ExchangeDate,
    suspended_contracts: usize,
) -> Value {
    let ltp = |key: &str| points.get(key).map(|point| point.price);
    let oi = |key: &str| points.get(key).and_then(|point| point.open_interest);
    let touch = |key: &str| {
        points
            .get(key)
            .and_then(|point| point.depth.as_ref())
            .and_then(|depth| depth.touch.as_ref())
            .filter(|quote| quote.fresh(now, MAX_FINANCIAL_AGE_MS))
    };
    let side = |key: Option<&String>| {
        let key = key.map(String::as_str).unwrap_or_default();
        [
            json!(ltp(key)),
            json!(touch(key).map(|quote| quote.bid)),
            json!(touch(key).map(|quote| quote.ask)),
            json!(oi(key)),
        ]
    };
    let families = selected
        .iter()
        .map(|family| {
            let futures = family
                .futures
                .iter()
                .filter_map(|key| {
                    let contract = contracts.get(key)?;
                    Some(json!({
                        "symbol": contract.symbol,
                        "expiry": contract.expiry,
                        "lot_size": contract.lot_size,
                        "ltp": ltp(key),
                        "bid": touch(key).map(|quote| quote.bid),
                        "ask": touch(key).map(|quote| quote.ask),
                        "open_interest": oi(key),
                    }))
                })
                .collect::<Vec<_>>();
            let mut chains: BTreeMap<ExchangeDate, (u64, Strikes<'_>)> = BTreeMap::new();
            for key in &family.options {
                let Some(contract) = contracts.get(key) else {
                    continue;
                };
                let (Some(strike), side) =
                    (contract.strike, usize::from(contract.kind == Kind::Put))
                else {
                    continue;
                };
                let chain = chains
                    .entry(contract.expiry)
                    .or_insert((contract.lot_size, BTreeMap::new()));
                chain.1.entry(strike).or_default()[side] = Some(key);
            }
            let options = chains
                .into_iter()
                .map(|(expiry, (lot_size, strikes))| {
                    let rows = strikes
                        .into_iter()
                        .map(|(strike, [call, put])| {
                            std::iter::once(json!(strike))
                                .chain(side(call))
                                .chain(side(put))
                                .collect::<Vec<_>>()
                        })
                        .collect::<Vec<_>>();
                    json!({"expiry": expiry, "lot_size": lot_size, "rows": rows})
                })
                .collect::<Vec<_>>();
            json!({
                "underlying_key": family.underlying,
                "spot": family.spot,
                "futures": futures,
                "options": options,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "paper_only": true,
        "tradeable": false,
        "master_session": session,
        "suspended_contracts": suspended_contracts,
        "option_columns": [
            "strike", "call_ltp", "call_bid", "call_ask", "call_oi",
            "put_ltp", "put_bid", "put_ask", "put_oi"
        ],
        "families": families,
        "limitations": [
            "Derivative families are context; only contracts the paper book already supports can be traded",
            "A bid or ask is shown only while its touch is at most 2 seconds old"
        ]
    })
}

#[cfg(test)]
mod tests;

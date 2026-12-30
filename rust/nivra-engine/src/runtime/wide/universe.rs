use super::*;
use nivra_core::instruments::{SessionMaster, Terms};
use serde::de::{SeqAccess, Visitor};
const BOD: &str = "https://assets.upstox.com/market-quote/instruments/exchange/NSE.json.gz";
const SUSPENDED: &str =
    "https://assets.upstox.com/market-quote/instruments/exchange/suspended-instrument.json.gz";
pub(super) use nivra_core::execution::Instrument;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::runtime) struct Universe {
    pub instruments: Vec<Instrument>,
    pub exclusions: BTreeMap<String, usize>,
    file_date: NaiveDate,
    pub(in crate::runtime) session: NaiveDate,
    security_sha256: String,
    pub(in crate::runtime) broker_sha256: String,
    pub(in crate::runtime) suspended_sha256: String,
    received_ms: i64,
    /// The dated master every instrument's tick, lot and suspension came
    /// from. A manifest prepared before this field existed is filled from the
    /// hash-verified rebuild, never from a default.
    #[serde(default)]
    authority: Option<SessionMaster>,
}
impl Universe {
    pub(super) fn dashboard_projection(&self) -> serde_json::Value {
        let items = self
            .instruments
            .iter()
            .map(|instrument| {
                serde_json::json!({
                    "instrument_key":instrument.key,
                    "symbol":instrument.symbol,
                    "segment":"NSE_EQ",
                    "series":instrument.series,
                    "kind":"cash",
                    "lot_size":"1",
                    "tick":instrument.tick.amount().to_string(),
                    "tick_unit":"INR",
                    "cash_execution_verified":true,
                    "display_only":true
                })
            })
            .collect::<Vec<_>>();
        let rejected_rows: usize = self.exclusions.values().sum();
        let rows_seen = items.len().saturating_add(rejected_rows);
        let authority = self.authority.as_ref().map(|master| {
            serde_json::json!({
                "session":master.session(),
                "source":master.source(),
                "sha256":master.sha256(),
                "received_at_ms":master.received_ms(),
                "keys":master.len(),
                "suspended":master.suspended_count(),
                "suspended_keys":master.suspended().take(8).collect::<Vec<_>>()
            })
        });
        serde_json::json!({
            "source":"validated_nse_eq_universe",
            "authority":authority,
            "segment":"NSE_EQ",
            "series":"EQ",
            "file_date":self.file_date,
            "session":self.session,
            "received_at_ms":self.received_ms,
            "coverage_kind":"verified_cash_universe",
            "rows_seen":rows_seen,
            "rejected_rows":rejected_rows,
            "segments":{"NSE_EQ":items.len()},
            "kinds":{"cash":items.len()},
            "display_only":true,
            "source_hashes":{
                "nse_cm_security_sha256":self.security_sha256,
                "upstox_nse_bod_sha256":self.broker_sha256,
                "upstox_suspended_bod_sha256":self.suspended_sha256
            },
            "total":items.len(),
            "items":items
        })
    }
}
pub(super) fn number(v: &serde_json::Value) -> Result<Amount> {
    if !v.is_number() {
        return Err("number_missing".into());
    }
    Ok(Amount::parse(&v.to_string())?)
}
// Stream JSON rows: never materialize the 70k+ derivative catalog as a Value tree.
fn broker_rows(bytes: &[u8]) -> Result<Vec<serde_json::Value>> {
    struct Rows;
    impl<'de> Visitor<'de> for Rows {
        type Value = Vec<serde_json::Value>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("instrument array")
        }
        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            let mut n = 0;
            while let Some(v) = seq.next_element::<serde_json::Value>()? {
                n += 1;
                if n > 300000 {
                    return Err(serde::de::Error::custom("catalog_limit"));
                }
                if v["segment"] == "NSE_EQ" {
                    out.push(v);
                }
            }
            Ok(out)
        }
    }
    let decoder = flate2::read::GzDecoder::new(bytes).take(100_000_001);
    let mut de = serde_json::Deserializer::from_reader(decoder);
    let rows = serde::de::Deserializer::deserialize_seq(&mut de, Rows)?;
    de.end()?;
    Ok(rows)
}
fn build(c: &Config, security: &[u8], broker: &[u8], suspended: &[u8]) -> Result<Universe> {
    let blocked: BTreeSet<(String, String)> = broker_rows(suspended)?
        .iter()
        .filter_map(|r| {
            Some((
                r["instrument_key"].as_str()?.to_owned(),
                r["instrument_type"].as_str()?.to_owned(),
            ))
        })
        .collect();
    let mut mapping = BTreeMap::<(String, String), Vec<serde_json::Value>>::new();
    for row in broker_rows(broker)? {
        if let (Some(s), Some(series)) = (
            row["trading_symbol"].as_str(),
            row["instrument_type"].as_str(),
        ) {
            mapping
                .entry((s.to_owned(), series.to_owned()))
                .or_default()
                .push(row);
        }
    }
    let plain = flate2::read::GzDecoder::new(security).take(20_000_001);
    let mut reader = csv::Reader::from_reader(plain);
    let h = reader.headers()?.clone();
    let col = |s: &str| h.iter().position(|v| v == s).ok_or("security_column");
    let symbol = col("TckrSymb")?;
    let series = col("SctySrs")?;
    let isin = col("ISIN")?;
    let lot = col("NewBrdLotQty")?;
    let normal = col("ElgbltyNrmlMkt")?;
    let mut out = Vec::new();
    let mut exclusions = BTreeMap::<String, usize>::new();
    let mut keys = BTreeSet::new();
    let mut conflicts = BTreeSet::new();
    // Every normal-market EQ row keeps its dated terms, including the
    // suspended ones: a suspended key is refused by name, not by absence.
    let mut terms = BTreeMap::<String, Terms>::new();
    for r in reader.records() {
        let r = r?;
        let s = r.get(symbol).unwrap_or("");
        let kind = r.get(series).unwrap_or("");
        let reason = if kind == "BE" {
            Some("BE_trade_to_trade_excluded_from_intraday")
        } else if kind != "EQ" {
            Some("outside_cash_EQ_series")
        } else if r.get(lot) != Some("1") || r.get(normal) != Some("1") {
            Some("not_normal_market_unit_lot")
        } else {
            None
        };
        if let Some(reason) = reason {
            *exclusions.entry(reason.into()).or_default() += 1;
            continue;
        }
        let rows = mapping.get(&(s.to_owned(), kind.to_owned()));
        let Some(rows) = rows.filter(|v| v.len() == 1) else {
            *exclusions
                .entry("missing_or_ambiguous_broker_mapping".into())
                .or_default() += 1;
            continue;
        };
        let b = &rows[0];
        let key = b["instrument_key"].as_str().unwrap_or("");
        let id = r.get(isin).unwrap_or("");
        if id.len() != 12
            || !(id.starts_with("INE") || id.starts_with("INF"))
            || !id.bytes().all(|b| b.is_ascii_alphanumeric())
            || b["isin"] != id
            || b["exchange"] != "NSE"
            || key != format!("NSE_EQ|{id}")
            || b["lot_size"] != 1
            || b["security_type"] != "NORMAL"
        {
            *exclusions.entry("identity_kind_status".into()).or_default() += 1;
            continue;
        }
        // Upstox JSON tick_size is paise, converted explicitly once to INR.
        let tick = match number(&b["tick_size"])
            .and_then(|n| Ok(Price::try_from(n.checked_mul(a("0.01"))?)?))
        {
            Ok(p) if p.amount() >= a("0.01") && p.amount() <= a("100") => p,
            _ => {
                *exclusions.entry("unknown_tick".into()).or_default() += 1;
                continue;
            }
        };
        let suspended = blocked.contains(&(key.to_owned(), kind.to_owned()));
        terms.insert(key.to_owned(), Terms::new(tick, 1, suspended));
        if suspended {
            *exclusions
                .entry("suspended_by_session_master".into())
                .or_default() += 1;
            continue;
        }
        if !keys.insert(key.to_owned()) {
            conflicts.insert(key.to_owned());
            *exclusions.entry("duplicate_ISIN".into()).or_default() += 1;
            continue;
        }
        out.push(Instrument {
            key: key.into(),
            symbol: s.into(),
            series: kind.into(),
            tick,
            // Upstox BOD reports `EQ` for NSE ETFs; SEBI/NSDL `INF*` ISINs
            // uniquely identify mutual-fund / ETF units in the NSE EQ series.
            etf: b["instrument_type"] == "ETF" || id.starts_with("INF"),
        });
    }
    out.retain(|i| !conflicts.contains(&i.key));
    out.sort_by(|a, b| a.key.cmp(&b.key));
    if out.is_empty() || out.len() > 20000 {
        return Err("empty_validated_universe".into());
    }
    let (security_sha256, broker_sha256, suspended_sha256) =
        (digest(security), digest(broker), digest(suspended));
    let received_ms = millis();
    Ok(Universe {
        instruments: out,
        exclusions,
        file_date: c.previous_session,
        session: c.session,
        security_sha256: security_sha256.clone(),
        broker_sha256: broker_sha256.clone(),
        suspended_sha256: suspended_sha256.clone(),
        received_ms,
        authority: Some(SessionMaster::new(
            c.session,
            "nse_cm_security+upstox_bod+upstox_suspended",
            // The three source digests, in read order.
            format!("{security_sha256}{broker_sha256}{suspended_sha256}"),
            received_ms,
            terms,
        )),
    })
}
fn security_path(c: &Config) -> PathBuf {
    c.directory.join(format!(
        "NSE_CM_security_{}.csv.gz",
        c.previous_session.format("%d%m%Y")
    ))
}
pub(super) fn cached(c: &Config) -> Result<Universe> {
    let bytes = match fs::read(c.directory.join("wide-universe.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(Fail::new("history_universe_unavailable").into());
        }
        Err(_) => return Err(Fail::new("history_universe_unreadable").into()),
    };
    let manifest: Universe =
        serde_json::from_slice(&bytes).map_err(|_| Fail::new("history_universe_invalid"))?;
    if manifest.file_date != c.previous_session || manifest.session != c.session {
        return Err(Fail::new(
            "frozen_universe_session_mismatch_use_matching_metadata_in_new_session_directory",
        )
        .into());
    }
    let security =
        fs::read(security_path(c)).map_err(|_| Fail::new("history_universe_source_unavailable"))?;
    let broker = fs::read(c.directory.join("upstox-NSE.json.gz"))
        .map_err(|_| Fail::new("history_universe_source_unavailable"))?;
    let suspended = fs::read(c.directory.join("upstox-suspended.json.gz"))
        .map_err(|_| Fail::new("history_universe_source_unavailable"))?;
    if digest(&security) != manifest.security_sha256
        || digest(&broker) != manifest.broker_sha256
        || digest(&suspended) != manifest.suspended_sha256
    {
        return Err("universe_hash".into());
    }
    let rebuilt = build(c, &security, &broker, &suspended)?;
    let mut manifest = manifest;
    if rebuilt.instruments != manifest.instruments {
        // Allow seamless in-memory upgrade when an already-frozen session
        // manifest predates `INF*` ETF classification (identity/tick unchanged).
        let only_inf_etf_upgrade = rebuilt.instruments.len() == manifest.instruments.len()
            && rebuilt
                .instruments
                .iter()
                .zip(manifest.instruments.iter())
                .all(|(r, m)| {
                    r.key == m.key
                        && r.symbol == m.symbol
                        && r.series == m.series
                        && r.tick == m.tick
                        && (r.etf == m.etf || (r.etf && !m.etf && r.key.starts_with("NSE_EQ|INF")))
                });
        if !only_inf_etf_upgrade {
            return Err("universe_mapping_changed".into());
        }
        manifest.instruments = rebuilt.instruments;
    }
    if let Some(authority) = &manifest.authority
        && authority.session() != c.session
    {
        return Err(nivra_core::instruments::SESSION_MISMATCH.into());
    }
    // A manifest prepared before the master was recorded is filled from the
    // hash-verified rebuild: the same source files, dated by this session.
    if manifest.authority.is_none() {
        manifest.authority = rebuilt.authority;
    }
    Ok(manifest)
}
fn download(client: &data::Client, url: &str, max: u64) -> Result<Vec<u8>> {
    client.bytes(url, max)
}
pub(super) fn store_in_archive(c: &Config, u: &Universe) -> Result<()> {
    if c.market_archive.is_none() {
        return Ok(());
    }
    let mut db = super::super::market_archive::open(c)?;
    match nivra_store::market_archive::write_session_universe(&mut db, u.session, &u.instruments) {
        Ok(_) => Ok(()),
        Err(error)
            if crate::runtime::failure_code(error.as_ref())
                == "archive_session_universe_conflict" =>
        {
            // When an already-stored same-session universe only predates `INF*`
            // ETF classification, keep the immutable archive row intact.
            if let Some(stored) = nivra_store::market_archive::session_universe(&mut db, u.session)?
                && stored.len() == u.instruments.len()
                && u.instruments.iter().zip(stored.iter()).all(|(r, m)| {
                    r.key == m.key
                        && r.symbol == m.symbol
                        && r.series == m.series
                        && r.tick == m.tick
                        && (r.etf == m.etf || (r.etf && !m.etf && r.key.starts_with("NSE_EQ|INF")))
                })
            {
                return Ok(());
            }
            Err(error)
        }
        Err(error) => Err(error),
    }
}

/// Validate the session's three source files, then save them with the manifest
/// that dates and hashes them. `wide-universe.json` is the serialized
/// [`Universe`]; `dashboard_projection` is never written to disk.
pub(in crate::runtime) fn freeze(
    c: &Config,
    security: &[u8],
    broker: &[u8],
    suspended: &[u8],
) -> Result<Universe> {
    let u = build(c, security, broker, suspended)?;
    for (path, bytes) in [
        (security_path(c), security),
        (c.directory.join("upstox-NSE.json.gz"), broker),
        (c.directory.join("upstox-suspended.json.gz"), suspended),
    ] {
        fs::write(&path, bytes)?;
        fs::File::open(path)?.sync_all()?;
    }
    let tmp = c.directory.join("wide-universe.tmp");
    fs::write(&tmp, serde_json::to_vec(&u)?)?;
    fs::File::open(&tmp)?.sync_all()?;
    fs::rename(tmp, c.directory.join("wide-universe.json"))?;
    fs::File::open(&c.directory)?.sync_all()?;
    Ok(u)
}

pub(super) fn prepare(client: &data::Client, c: &Config) -> Result<Universe> {
    if let Ok(u) = cached(c) {
        store_in_archive(c, &u)?;
        return Ok(u);
    }
    // Preserve any existing manifest; never silently replace a frozen universe.
    if c.directory.join("wide-universe.json").exists() {
        return Err("frozen_universe_invalid".into());
    }
    let url = format!(
        "https://nsearchives.nseindia.com/content/cm/NSE_CM_security_{}.csv.gz",
        c.previous_session.format("%d%m%Y")
    );
    let security = download(client, &url, 5_000_000)?;
    let broker = download(client, BOD, 10_000_000)?;
    let suspended = download(client, SUSPENDED, 5_000_000)?;
    let u = freeze(c, &security, &broker, &suspended)?;
    store_in_archive(c, &u)?;
    Ok(u)
}

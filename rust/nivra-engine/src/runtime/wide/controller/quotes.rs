use super::*;
use crate::runtime::controller_events::{Event, Notify};
use crate::runtime::wide::reads::{
    FetchedQuoteRows, QuoteReadError, QuoteReadTarget, apply_executable_quotes,
    apply_scanner_metadata, fetch_quote_rows, record_read_failure,
};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};

#[derive(Clone, Copy)]
pub(in crate::runtime::wide) enum ReadKind {
    Held,
    ShadowHeld,
    Scanner { metadata_only: bool },
    Options,
    Depth,
}

impl ReadKind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::Scanner { .. } => "scanner",
            Self::Options => "options",
            Self::Depth => "depth",
            Self::ShadowHeld => "shadow_held",
        }
    }

    /// Whether the read carries the cash book's protection: only it may stop
    /// new cash decisions when it fails.
    pub(super) fn trading(self) -> bool {
        matches!(self, Self::Held)
    }

    fn slot(self) -> usize {
        match self {
            Self::Held => 0,
            Self::Scanner { .. } => 1,
            Self::Options => 2,
            Self::Depth => 3,
            Self::ShadowHeld => 4,
        }
    }
}

pub(in crate::runtime::wide) struct Request {
    pub(in crate::runtime::wide) kind: ReadKind,
    pub(in crate::runtime::wide) instruments: Vec<Instrument>,
}

pub(in crate::runtime::wide) struct Completed {
    pub(in crate::runtime::wide) request: Request,
    pub(in crate::runtime::wide) rows: std::result::Result<FetchedQuoteRows, QuoteReadError>,
}

struct Reader {
    requests: SyncSender<Request>,
    completed: Receiver<Completed>,
}

impl Reader {
    fn start(
        notify: Notify,
        name: &str,
        max_pending: usize,
        fetch: impl Fn(&[Instrument]) -> std::result::Result<FetchedQuoteRows, QuoteReadError>
        + Send
        + 'static,
    ) -> Result<Self> {
        let (requests, incoming) = sync_channel::<Request>(max_pending);
        let (outgoing, completed) = sync_channel(max_pending);
        thread::Builder::new().name(name.into()).spawn(move || {
            while let Ok(request) = incoming.recv() {
                let rows = fetch(&request.instruments);
                if outgoing.send(Completed { request, rows }).is_err() {
                    break;
                }
                notify.signal(Event::Quotes);
            }
        })?;
        Ok(Self {
            requests,
            completed,
        })
    }

    fn take(&self) -> Result<Option<Completed>> {
        match self.completed.try_recv() {
            Ok(completed) => Ok(Some(completed)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err("quote_reader_exited".into()),
        }
    }
}

/// Three serial lanes. Held protection and the option chain each read on
/// their own, so neither waits behind a scanner or depth batch on the
/// market lane. Every read still reserves the shared Upstox read journal
/// before it is sent, so a lane adds concurrency, never quota.
pub(super) struct QuoteReads {
    protection: Reader,
    options: Reader,
    market: Reader,
    pending: [bool; 5],
}

impl QuoteReads {
    pub(super) fn start(c: &Config, notify: Notify) -> Result<Self> {
        let lane = |name: &str, max_pending: usize| -> Result<Reader> {
            let client = data::Client::new(&c.market_data_transport)?;
            let c = c.clone();
            Reader::start(notify.clone(), name, max_pending, move |instruments| {
                fetch_quote_rows(&client, &c, instruments)
            })
        };
        Ok(Self {
            protection: lane("held-quotes", 1)?,
            options: lane("option-quotes", 1)?,
            // Scanner, depth and shadow-held: one pending read each.
            market: lane("market-quotes", 3)?,
            pending: [false; 5],
        })
    }

    pub(super) fn pending(&self, kind: ReadKind) -> bool {
        self.pending[kind.slot()]
    }

    pub(super) fn request(&mut self, kind: ReadKind, instruments: Vec<Instrument>) -> Result<()> {
        let pending = &mut self.pending[kind.slot()];
        if *pending {
            return Err("quote_read_already_pending".into());
        }
        let reader = match kind {
            ReadKind::Held => &self.protection,
            ReadKind::Options => &self.options,
            _ => &self.market,
        };
        reader
            .requests
            .try_send(Request { kind, instruments })
            .map_err(|_| "quote_reader_unavailable")?;
        *pending = true;
        Ok(())
    }
}

impl Controller {
    pub(super) fn commit_protection(&mut self) -> Result<()> {
        if let Some(completed) = self.quote_reads.protection.take()? {
            self.commit_read(completed)?;
        }
        Ok(())
    }

    pub(super) fn commit_market_reads(&mut self) -> Result<()> {
        while let Some(completed) = self.quote_reads.options.take()? {
            self.commit_read(completed)?;
        }
        while let Some(completed) = self.quote_reads.market.take()? {
            self.commit_read(completed)?;
        }
        Ok(())
    }

    pub(in crate::runtime::wide) fn commit_read(&mut self, completed: Completed) -> Result<()> {
        let Request { kind, instruments } = completed.request;
        self.quote_reads.pending[kind.slot()] = false;
        let cfg = self.event_config.as_ref();
        if matches!(kind, ReadKind::ShadowHeld) {
            if self
                .runs
                .get(&SleeveId::CashIntraday)
                .and_then(|run| run.shadow_slot())
                .is_none()
            {
                return Ok(());
            }
            let outcome = match completed.rows {
                Ok(rows) => Some(apply_executable_quotes(
                    rows,
                    &self.config,
                    &mut self.db,
                    &mut self.p,
                    &instruments,
                    &mut self.last_fresh_receipt,
                    cfg,
                    &self.feature_store,
                    QuoteReadTarget::Shadow,
                    self.runs
                        .get(&SleeveId::CashIntraday)
                        .and_then(|run| run.shadow_slot()),
                    self.archive.as_ref(),
                )),
                Err(_) => None,
            };
            let ok = outcome
                .as_ref()
                .is_some_and(|result| result.as_ref().is_ok_and(|o| o.failure.is_none()));
            if !ok
                && let Some(slot) = self
                    .runs
                    .get(&SleeveId::CashIntraday)
                    .and_then(|run| run.shadow_slot())
            {
                slot.receipt_gap();
            }
            if let Some(outcome) = outcome {
                let outcome = outcome?;
                self.note_read_outcome(&outcome);
            }
            return Ok(());
        }
        let outcome = match completed.rows {
            Err(error) => {
                if matches!(kind, ReadKind::Options)
                    && let Some(writer) = &self.archive
                {
                    writer.options.offer(
                        self.config.session,
                        millis(),
                        crate::runtime::market_archive::options::gap("option_read_unavailable"),
                    );
                }
                if matches!(kind, ReadKind::Held)
                    && let Some(slot) = self
                        .runs
                        .get(&SleeveId::CashIntraday)
                        .and_then(|run| run.shadow_slot())
                    && slot.holds_any(&instruments)
                {
                    slot.receipt_gap();
                }
                ReadOutcome::failed(record_read_failure(
                    error,
                    &mut self.db,
                    &self.config,
                    &mut self.p,
                    kind.trading(),
                )?)
            }
            Ok(rows) => match kind {
                ReadKind::Scanner {
                    metadata_only: true,
                    ..
                } => apply_scanner_metadata(
                    rows,
                    &self.config,
                    &mut self.db,
                    &mut self.p,
                    &instruments,
                    &mut self.scan,
                    cfg,
                    self.archive.as_ref(),
                )?,
                _ => {
                    let target = match kind {
                        ReadKind::Held => QuoteReadTarget::Held {
                            depth_sink: self
                                .runs
                                .contains_key(&SleeveId::CashIntraday)
                                .then_some(&mut self.scan),
                        },
                        ReadKind::ShadowHeld => unreachable!("shadow-only read handled separately"),
                        ReadKind::Options => QuoteReadTarget::Options {
                            scan: &mut self.scan,
                            spot: crate::runtime::options::spot_quote(
                                &self.index_context,
                                &self.config,
                                millis(),
                            ),
                        },
                        ReadKind::Depth => QuoteReadTarget::Depth {
                            scan: &mut self.scan,
                        },
                        ReadKind::Scanner { .. } => QuoteReadTarget::Scan(&mut self.scan),
                    };
                    let receipt = rows.receipt;
                    let outcome = apply_executable_quotes(
                        rows,
                        &self.config,
                        &mut self.db,
                        &mut self.p,
                        &instruments,
                        &mut self.last_fresh_receipt,
                        cfg,
                        &self.feature_store,
                        target,
                        self.runs
                            .get(&SleeveId::CashIntraday)
                            .and_then(|run| run.shadow_slot()),
                        self.archive.as_ref(),
                    )?;
                    if matches!(kind, ReadKind::Options)
                        && outcome.failure.is_none()
                        && let Some(run) = self.runs.get_mut(&SleeveId::Options)
                    {
                        run.request_observation();
                    }
                    let full = self.full_strategy_depth();
                    if outcome.failure.is_none()
                        && let Some(run) = self.runs.get_mut(&SleeveId::CashIntraday)
                        && self.strategy_inputs.rest_read(
                            &self.scan,
                            &instruments,
                            receipt,
                            millis(),
                        )
                        && (!full || matches!(kind, ReadKind::Held))
                    {
                        run.request_observation();
                    }
                    outcome
                }
            },
        };
        self.note_read_outcome(&outcome);
        let failed = outcome.failure.is_some();
        self.read_failures.record(kind, outcome.failure);
        if let ReadKind::Scanner { .. } = kind {
            if !failed && let Some(universe) = &self.universe {
                self.scan
                    .ranking
                    .sort_by(|x, y| y.0.cmp(&x.0).then(x.1.cmp(&y.1)));
                let end = self.scan.cursor + instruments.len();
                self.scan.cursor = if end >= universe.instruments.len() {
                    0
                } else {
                    end
                };
                self.checkpoint_scanner_due(millis())?;
            }
            self.last_scan = millis();
        }
        Ok(())
    }
}

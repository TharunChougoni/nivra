//! One bar run's books: it fills, marks and resets them batch by batch and
//! takes the strategy's targets. It knows nothing of the archive or of how the
//! strategy runs.
use super::{
    book::{Book, Summary, instrument_id},
    *,
};
use nivra_sandbox::luau::bar::{BarDetail, BarExecution, BarSplit, BarWorkerBatch};
use std::collections::BTreeSet;

/// One requested start of a fresh execution book. The strategy is told to
/// drop its simulated book at the same boundary, so neither side carries a
/// position the other has reset.
#[derive(Serialize)]
pub(super) struct BookReset {
    at_ms: i64,
    split: Split,
}

#[derive(Serialize)]
pub(super) struct StressFold {
    net_pnl: Option<Amount>,
    max_drawdown_bps: i64,
    open_positions: usize,
}

impl From<Summary> for StressFold {
    fn from(summary: Summary) -> Self {
        Self {
            net_pnl: summary.qualification_net_pnl,
            max_drawdown_bps: summary.max_drawdown_bps,
            open_positions: summary.open_positions,
        }
    }
}

/// What a run measured, in the report's own shape.
#[derive(Serialize)]
pub(super) struct Outcome {
    pub(super) book_resets: Vec<BookReset>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) folds: Vec<Summary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) adverse_slippage_folds: Vec<StressFold>,
    pub(super) training: Summary,
    pub(super) test: Summary,
    #[serde(skip)]
    pub(super) traces: [Trace; 2],
}

/// Target units by batch row.
type Targets = Vec<(usize, u64)>;

/// The batch a strategy sees. A projected one carries only the close.
pub(super) fn strategy_batch(
    at_ms: i64,
    split: Split,
    bars: &[Bar],
    projected: bool,
    execution: Option<BarExecution>,
) -> BarWorkerBatch {
    let column = |value: fn(&Bar) -> i64| bars.iter().map(value).collect::<Vec<_>>();
    BarWorkerBatch {
        at_ms,
        split: match split {
            Split::Training => BarSplit::Training,
            Split::Test => BarSplit::Test,
        },
        ids: column(|bar| instrument_id(bar.instrument)),
        close_paise: column(|bar| bar.close),
        detail: (!projected).then(|| BarDetail {
            open_paise: column(|bar| bar.open),
            high_paise: column(|bar| bar.high),
            low_paise: column(|bar| bar.low),
            volume: column(|bar| bar.volume),
        }),
        execution,
    }
}

/// The paper costs with ten more basis points of slippage.
pub(super) fn adverse(costs: &CostStack) -> Result<CostStack> {
    let mut adverse = costs.clone();
    adverse.slippage_bps = Money::try_from(
        costs
            .slippage_bps
            .amount()
            .checked_add(Amount::from_integer(10))?
            .min(Amount::parse("9999.99")?)
            .max(costs.slippage_bps.amount()),
    )?;
    Ok(adverse)
}

pub(super) struct Simulation<'a> {
    request: &'a Request,
    boundaries: Option<[i64; 2]>,
    embargoed: BTreeSet<chrono::NaiveDate>,
    training: Book<'a>,
    test: Book<'a>,
    /// The test book again at adverse slippage, when the test has folds.
    stress: Option<Book<'a>>,
    stress_folds: Vec<StressFold>,
    book_resets: Vec<BookReset>,
    training_started: bool,
    test_started: bool,
    last_fold: Option<usize>,
    test_first: Option<Summary>,
    folds: Vec<Summary>,
    test_trace: Trace,
}

impl<'a> Simulation<'a> {
    pub(super) fn new(request: &'a Request, adverse: &'a CostStack) -> Self {
        let qualification = request.qualification.as_ref();
        let boundaries = qualification.and_then(|q| q.fold_boundaries_ms);
        Self {
            request,
            boundaries,
            embargoed: qualification
                .map_or_else(BTreeSet::new, |q| q.embargoed_dates(&request.splits)),
            training: Book::new(request.capital, &request.costs),
            test: Book::new(request.capital, &request.costs),
            stress: boundaries.map(|_| Book::new(request.capital, adverse)),
            stress_folds: Vec::new(),
            book_resets: Vec::new(),
            training_started: false,
            test_started: false,
            last_fold: None,
            test_first: None,
            folds: Vec::new(),
            test_trace: Trace::default(),
        }
    }

    pub(super) fn on_batch(
        &mut self,
        at: i64,
        keys: &[String],
        bars: &[Bar],
        strategy: &mut dyn FnMut(&BarWorkerBatch) -> Result<Targets>,
    ) -> Result<()> {
        let Some(split) = self.request.split(at) else {
            return Ok(());
        };
        let reset = match split {
            Split::Training => {
                let reset = !std::mem::replace(&mut self.training_started, true);
                self.training.on_open(at, keys, bars)?;
                reset
            }
            Split::Test => {
                let reset = !std::mem::replace(&mut self.test_started, true);
                self.enter_fold(at)?;
                self.test.on_open(at, keys, bars)?;
                if let Some(book) = self.stress.as_mut() {
                    book.on_open(at, keys, bars)?;
                }
                reset
            }
        };
        if reset {
            self.book_resets.push(BookReset { at_ms: at, split });
        }
        if self.embargoed.contains(&nivra_core::time::ist_date(at)) {
            return Ok(());
        }
        let book = match split {
            Split::Training => &mut self.training,
            Split::Test => &mut self.test,
        };
        let execution = book.execution(reset)?;
        let targets = strategy(&strategy_batch(at, split, bars, false, Some(execution)))?;
        if split == Split::Test
            && let Some(stress) = self.stress.as_mut()
        {
            stress.orders(at, bars, targets.clone())?;
        }
        book.orders(at, bars, targets)
    }

    /// Close the report of the fold before `at` and carry its book on.
    fn enter_fold(&mut self, at: i64) -> Result<()> {
        let fold = match self.boundaries {
            Some([_, third]) if at >= third => 2,
            Some([second, _]) if at >= second => 1,
            _ => 0,
        };
        if self.last_fold.is_none() && fold != 0 {
            return Err("archive_bars_split_empty".into());
        }
        let Some(previous) = self.last_fold.replace(fold).filter(|last| *last != fold) else {
            return Ok(());
        };
        let next = self.test.carry()?;
        let (summary, trace) = std::mem::replace(&mut self.test, next).finish()?;
        self.test_trace.append(trace)?;
        if previous == 0 {
            self.test_first = Some(summary);
        } else {
            self.folds.push(summary);
        }
        if let Some(book) = self.stress.as_mut() {
            let next = book.carry()?;
            let (summary, _) = std::mem::replace(book, next).finish()?;
            self.stress_folds.push(summary.into());
        }
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<Outcome> {
        if self.training.summary.batches == 0 {
            return Err("archive_bars_split_empty".into());
        }
        let (training, training_trace) = self.training.finish()?;
        let (last_test, last_trace) = self.test.finish()?;
        self.test_trace.append(last_trace)?;
        let test = if self.boundaries.is_some() {
            let first = self.test_first.ok_or("archive_bars_split_empty")?;
            self.folds.push(last_test);
            if first.batches == 0
                || self.folds.len() != 2
                || self.folds.iter().any(|fold| fold.batches == 0)
            {
                return Err("archive_bars_split_empty".into());
            }
            first
        } else {
            last_test
        };
        if let Some(book) = self.stress {
            self.stress_folds.push(book.finish()?.0.into());
        }
        Ok(Outcome {
            book_resets: self.book_resets,
            folds: self.folds,
            adverse_slippage_folds: self.stress_folds,
            training,
            test,
            traces: [training_trace, self.test_trace],
        })
    }
}

use super::super::tape::TapeWatch;
use super::*;
use crate::runtime::market_feed::{self, Point};
use nivra_core::intraday::{Clock, Features, Receipt};

/// One pushed Full frame's depth, exactly as the socket decodes it: a
/// two-sided touch on the frame's own clocks.
fn pushed_touch(source: i64, receipt: i64) -> Point {
    let quote = Quote {
        bid: Price::try_from(Amount::from_integer(100)).unwrap(),
        ask: Price::try_from(Amount::from_integer(101)).unwrap(),
        bid_units: 5_000,
        deeper_bids: Vec::new(),
        ask_units: 4_000,
        source,
        receipt,
    };
    Point {
        price: quote.ask,
        source,
        receipt,
        sequence: 7,
        last_trade: quote.source,
        prior_close: None,
        depth: Some(Features::reduce(Receipt {
            clock: Clock {
                source,
                receipt,
                sequence: 7,
            },
            vwap: None,
            volume: None,
            buy_quantity: None,
            sell_quantity: None,
            touch: Some(quote),
            levels: Default::default(),
        })),
        open_interest: None,
        buy_quantity: None,
        sell_quantity: None,
    }
}

#[test]
fn a_promoted_key_reads_depth_from_the_pushed_frame_and_skips_the_rest_poll() {
    let instrument = instrument(1);
    let key = instrument.key.clone();
    let mut scan = Scanner::default();
    let sample = scan.samples.entry(key.clone()).or_default();
    assert!(market_feed::observe_depth(sample, &instrument, &pushed_touch(1_000, 1_001)).unwrap());
    // The pushed frame is the depth source: the touch keeps the frame's own
    // source and receipt clocks, and no REST read restamps them.
    let pushed = scan.samples[&key].executable.clone().unwrap();
    assert_eq!((pushed.source, pushed.receipt), (1_000, 1_001));
    assert_eq!((pushed.bid_units, pushed.ask_units), (5_000, 4_000));
    assert!(crate::runtime::strategy::selection::executable(&scan, &key, 1_001).is_some());

    // A promoted key is not scheduled for the REST depth read, and takes no
    // room in it: the socket carries it.
    let tape = TapeWatch::default();
    let carried = BTreeSet::from([key.clone()]);
    let (keys, dropped) = tape.batch(&[&key], &BTreeSet::new(), &carried, 200);
    assert_eq!(keys, Vec::<&str>::new());
    assert_eq!(dropped, 0);

    // A name the socket does not carry keeps the read: the unstreamed tail.
    let (keys, dropped) = tape.batch(&[&key], &BTreeSet::new(), &BTreeSet::new(), 200);
    assert_eq!((keys, dropped), (vec![key.as_str()], 0));
}

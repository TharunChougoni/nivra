use super::super::wire::{read_frame, serve_worker};
use super::*;

fn init(source: &str) -> BarWorkerInit {
    BarWorkerInit {
        source: source.into(),
        params_json: r#"{"units": 5, "list": [1.5, "two"], "nested": {"on": true}, "none": null}"#
            .into(),
        memory_limit: BAR_MEMORY_LIMIT as u64,
        wall_ms: 30_000,
    }
}

/// Instrument `n` opens at `100n`, and the other prices follow from that.
fn batch(at_ms: i64, split: BarSplit, ids: &[i64]) -> BarWorkerBatch {
    let column = |add: i64| ids.iter().map(|id| id * 100 + add).collect::<Vec<_>>();
    BarWorkerBatch {
        at_ms,
        split,
        ids: ids.to_vec(),
        close_paise: column(5),
        detail: Some(BarDetail {
            open_paise: column(0),
            high_paise: column(9),
            low_paise: column(-9),
            volume: column(1000),
        }),
        execution: None,
        market: Some(BarMarket {
            equal_weight_ret_bps: 25,
            market_vol_20d_bps: 1_500,
            breadth_above_20ma_bps: 6_000,
            breadth_above_50ma_bps: 5_500,
            advancers: 2,
            decliners: 1,
            total: ids.len() as u64,
        }),
    }
}

fn execution(reset: bool, positions: &[(i64, u64, i64)]) -> Option<BarExecution> {
    Some(BarExecution {
        reset,
        cash_paise: 1_000_000,
        positions: positions
            .iter()
            .map(|&(id, units, entry_paise)| BarPosition {
                id,
                units,
                entry_paise,
            })
            .collect(),
    })
}

#[test]
fn a_bar_script_sees_exact_columns_and_the_trusted_book_and_keeps_its_state() {
    let mut vm = BarVm::new(&init(
        r#"
        -- The engine copies each batch with trusted Luau and no interrupt. A
        -- script that shadows `buffer` must not run inside that copy.
        buffer = { readf64 = function() while true do end end }
        function on_bars(at_ms, split, bars, execution, params, state)
            for _, write in {
                function() bars.len = 1 end,
                function() bars.id[1] = 1 end,
                function() bars.close_paise[1] = 1 end,
                function() setmetatable(bars.close_paise, {}) end,
                function() execution.cash_paise = 1 end,
                function() execution.held[9] = 1 end,
                function() params.units = 1 end,
                function() params.list[3] = 1 end,
            } do
                assert(not pcall(write))
            end
            for _, read in {
                function() return bars.close end,
                function() return execution.cash end,
                function() return params.unit end,
                function() return params.nested.off end,
                function() return params.none end,
            } do
                local ok, message = pcall(read)
                assert(not ok and string.find(message, "unknown field"))
            end
            assert(#bars.id == bars.len and #bars.close_paise == bars.len and #bars.volume == bars.len)
            assert(bars.market ~= false and bars.market.equal_weight_ret_bps == 25)
            assert(bars.market.market_vol_20d_bps == 1500 and bars.market.breadth_above_20ma_bps == 6000)
            assert(bars.market.breadth_above_50ma_bps == 5500 and bars.market.total == bars.len)
            assert(not pcall(function() bars.market.total = 0 end))
            for i = 1, bars.len do
                local base = bars.id[i] * 100
                assert(bars.open_paise[i] == base and bars.high_paise[i] == base + 9)
                assert(bars.low_paise[i] == base - 9 and bars.close_paise[i] == base + 5)
                assert(bars.volume[i] == base + 1000)
            end
            assert(bars.id[bars.len + 1] == nil)
            assert(params.units == 5 and params.list[2] == "two" and params.nested.on)

            -- `state` outlives the book, which the script drops on a reset.
            state.seen = (state.seen or 0) + 1
            if execution.reset then state.book = { split = split } end
            assert(state.book.split == split)
            assert(execution.cash_paise == 1000000)
            assert(execution.held[999] == nil and execution.entry_paise[999] == nil)
            local out = {}
            for id, units in execution.held do
                table.insert(out, { id = id, units = 0 })
                assert(units == 7 and execution.entry_paise[id] == 301)
            end
            if state.seen == at_ms and bars.len == 2 then
                table.insert(out, { id = bars.id[2], units = params.units })
            end
            return out
        end
        "#,
    ))
    .unwrap();
    let mut call = |at, split, ids: &[i64], book| {
        let mut batch = batch(at, split, ids);
        batch.execution = book;
        vm.on_bars(&batch)
    };
    use BarSplit::{Test, Training};
    assert_eq!(
        call(1, Training, &[1, 3, 8], execution(true, &[])),
        Ok(vec![])
    );
    // Fewer rows than before leave nothing of the last batch behind.
    assert_eq!(
        call(2, Training, &[3, 4], execution(false, &[(3, 7, 301)])),
        Ok(vec![(0, 0), (1, 5)])
    );
    assert_eq!(
        call(3, Test, &[2, 7], execution(true, &[])),
        Ok(vec![(1, 5)])
    );
    assert_eq!(call(4, Test, &[], execution(false, &[])), Ok(vec![]));

    // A probe has no book, and a projected one hides all but the close.
    let mut vm = BarVm::new(&init(
        r#"
        function on_bars(_, split, bars, execution, params, state)
            assert(execution == false)
            if split == "training" then return { { id = 2, units = bars.close_paise[1] } } end
            return { { id = 2, units = bars.open_paise[1] } }
        end
        "#,
    ))
    .unwrap();
    let mut projected = batch(1, Training, &[2]);
    projected.detail = None;
    assert_eq!(vm.on_bars(&batch(1, Test, &[2])), Ok(vec![(0, 200)]));
    assert_eq!(vm.on_bars(&projected), Ok(vec![(0, 205)]));
    projected.split = Test;
    let error = vm.on_bars(&projected).unwrap_err();
    assert_eq!((error.code, error.line), (LuauErrorCode::Runtime, Some(5)));
    for hidden in ["high_paise", "low_paise", "volume"] {
        let source = format!("function on_bars(_, _, bars) return bars.{hidden}[1] end");
        assert!(
            BarVm::new(&init(&source))
                .unwrap()
                .on_bars(&projected)
                .is_err()
        );
    }

    // Worked guide bar example must run, preserve rings across reset and exit.
    let guide = include_str!("../../../../../agent/skills/strategy-abi/SKILL.md");
    let blocks: Vec<&str> = guide
        .split("```luau\n")
        .skip(1)
        .filter_map(|rest| rest.split("\n```").next())
        .collect();
    assert_eq!(blocks.len(), 3, "guide must have 3 worked luau examples");
    let source = blocks
        .iter()
        .copied()
        .find(|block| block.contains("function on_bars"))
        .expect("bar example");
    let mut doc = BarVm::new(&init(source)).unwrap();
    let doc_batch = |at, split, close, book| BarWorkerBatch {
        at_ms: at,
        split,
        ids: vec![1],
        close_paise: vec![close],
        detail: Some(BarDetail {
            open_paise: vec![close],
            high_paise: vec![close + 10],
            low_paise: vec![close - 10],
            volume: vec![100_000],
        }),
        execution: book,
        market: None,
    };
    let mut opened = vec![];
    for i in 0..21 {
        let close = 10_000 + i * 100;
        let targets = doc
            .on_bars(&doc_batch(
                i + 1,
                BarSplit::Training,
                close,
                execution(i == 0, &[]),
            ))
            .unwrap();
        if i == 20 {
            opened = targets;
        } else {
            assert!(targets.is_empty(), "training batch {i}: {targets:?}");
        }
    }
    assert_eq!(opened, vec![(0, 16)]);
    // Fresh test book but warm rings: must still open immediately.
    let test_open = doc
        .on_bars(&doc_batch(22, BarSplit::Test, 12_200, execution(true, &[])))
        .unwrap();
    assert_eq!(test_open, vec![(0, 16)]);
    // A held lot below its moving average exits with units 0.
    let test_exit = doc
        .on_bars(&doc_batch(
            23,
            BarSplit::Test,
            10_000,
            execution(false, &[(1, 16, 12_200)]),
        ))
        .unwrap();
    assert_eq!(test_exit, vec![(0, 0)]);
}

#[test]
fn targets_and_inputs_outside_the_contract_are_refused() {
    for (returned, code, message) in [
        ("nil", "output_invalid", "must return an array"),
        ("{ 1 }", "output_invalid", "must be a table"),
        (
            "{ { id = 3, units = 1 } }",
            "output_invalid",
            "no bar in this batch",
        ),
        (
            "{ { id = 1.5, units = 1 } }",
            "output_invalid",
            "whole number",
        ),
        (
            "{ { id = '1', units = 1 } }",
            "output_invalid",
            "must be a number",
        ),
        (
            "{ { id = 1 } }",
            "output_invalid",
            "target units must be a number",
        ),
        ("{ { id = 1, units = 0/0 } }", "output_invalid", "finite"),
        (
            "{ { id = 1, units = 0.5 } }",
            "output_invalid",
            "whole number",
        ),
        ("{ { id = 1, units = -1 } }", "output_invalid", "from 0 to"),
        (
            "{ { id = 1, units = 1000001 } }",
            "output_invalid",
            "from 0 to",
        ),
        (
            "{ { id = 1, units = 1 }, { id = 1, units = 2 } }",
            "output_invalid",
            "two targets for id 1",
        ),
        (
            "{ { id = 1, units = 1 }, { id = 2, units = 1 }, { id = 2, units = 1 } }",
            "output_invalid",
            "more targets than bars",
        ),
        ("{ [2] = { id = 1, units = 1 } }", "output_invalid", "gaps"),
        (
            "{ first = { id = 1, units = 1 } }",
            "output_invalid",
            "position",
        ),
        (
            "(function() while true do end end)()",
            "wall_deadline_exceeded",
            "",
        ),
        ("{ string.rep('a', 2e8) }", "memory_limit_exceeded", ""),
    ] {
        let mut init = init(&format!("function on_bars() return {returned} end"));
        if code == "wall_deadline_exceeded" {
            init.wall_ms = 20;
        }
        let mut vm = BarVm::new(&init).unwrap();
        let error = vm
            .on_bars(&batch(1, BarSplit::Test, &[1, 2]))
            .expect_err(returned);
        assert_eq!(error.code.as_str(), code, "{returned}: {error}");
        assert!(error.message.contains(message), "{returned}: {error}");
    }
    let mut vm = BarVm::new(&init(
        "function on_bars() return { { id = 2, units = 1000000 }, { id = 1, units = 0 } } end",
    ))
    .unwrap();
    assert_eq!(
        vm.on_bars(&batch(1, BarSplit::Test, &[1, 2])),
        Ok(vec![(0, 0), (1, 1_000_000)])
    );

    let mut inexact = batch(1, BarSplit::Test, &[1]);
    inexact.close_paise[0] = (1 << 53) + 1;
    let mut ragged = batch(1, BarSplit::Test, &[1]);
    ragged.detail.as_mut().unwrap().volume.clear();
    for bad in [
        batch(1, BarSplit::Test, &[2, 1]),
        batch(1, BarSplit::Test, &[0]),
        inexact,
        ragged,
    ] {
        assert_eq!(
            vm.on_bars(&bad).unwrap_err().code,
            LuauErrorCode::InputInvalid
        );
    }
    for (params, source, code) in [
        ("[]", "", LuauErrorCode::InputInvalid),
        (
            "{\"a\":[null]}",
            "function on_bars() end",
            LuauErrorCode::Runtime,
        ),
        (
            "{\"a\":9007199254740993}",
            "function on_bars() end",
            LuauErrorCode::Runtime,
        ),
        (
            "{}",
            "function on_bar() end",
            LuauErrorCode::EntrypointMissing,
        ),
        ("{}", "function on_bars(", LuauErrorCode::Syntax),
    ] {
        let mut init = init(source);
        init.params_json = params.into();
        assert_eq!(BarVm::new(&init).err().unwrap().code, code, "{params}");
    }
}

#[test]
fn the_worker_answers_each_frame_and_refuses_a_malformed_one() {
    let source = r#"
        function on_bars(at_ms, _, bars, execution)
            if at_ms == 3 then error("no more") end
            return { { id = bars.id[1], units = execution and execution.held[bars.id[1]] or 1 } }
        end
    "#;
    let mut full = batch(2, BarSplit::Test, &[4, 6]);
    full.execution = execution(true, &[(4, 11, 400)]);
    let mut projected = batch(1, BarSplit::Training, &[6]);
    projected.detail = None;
    let mut frames = Vec::new();
    init(source).encode(&mut frames);
    for batch in [&projected, &full, &batch(3, BarSplit::Test, &[4]), &full] {
        batch.encode(&mut frames);
    }

    let mut output = Vec::new();
    serve_worker::<BarVm>(frames.as_slice(), &mut output).unwrap();
    let mut replies = Vec::new();
    let (mut rest, mut body) = (output.as_slice(), Vec::new());
    while read_frame(&mut rest, &mut body).unwrap() {
        assert!(body.len() <= max_reply_bytes(2));
        replies.push(decode_reply(&body).unwrap());
    }
    // Ready, two answers, then the failure that ends the worker.
    let failure = BarWorkerFailure {
        code: "runtime_error".into(),
        message: "line 3: no more".into(),
    };
    assert_eq!(
        replies,
        [
            Ok(vec![]),
            Ok(vec![(0, 1)]),
            Ok(vec![(0, 11)]),
            Err(failure)
        ]
    );

    for end in (1..frames.len()).step_by(7) {
        // A cut anywhere is an error or, between frames, a clean end.
        let _ = serve_worker::<BarVm>(&frames[..end], std::io::sink());
    }
    let mut full_frame = Vec::new();
    full.encode(&mut full_frame);
    assert_eq!(BarWorkerBatch::decode(&full_frame[4..]), Ok(full));
    assert!(BarWorkerBatch::decode(&full_frame[4..full_frame.len() - 1]).is_err());
    // A count with no bytes behind it allocates nothing.
    let mut count = full_frame[4..].to_vec();
    count[9..13].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(BarWorkerBatch::decode(&count).is_err());
    assert!(serve_worker::<BarVm>([255; 8].as_slice(), std::io::sink()).is_err());
    for hostile in [
        &[1, 255, 255, 255, 255][..],
        &[2],
        &[],
        &[0, 1, 0, 0, 0, b'A'],
    ] {
        assert!(decode_reply(hostile).is_err());
    }
}

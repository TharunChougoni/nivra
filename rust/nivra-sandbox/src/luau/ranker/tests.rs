use super::super::wire::{read_frame, serve_worker};
use super::*;

fn snapshot() -> RankerSnapshot {
    // Deliberately unsorted input rows to verify deterministic key order.
    RankerSnapshot {
        rows: vec![
            RankerRow {
                key: "NSE_EQ|B".into(),
                features: BTreeMap::from([
                    ("price".into(), 200.0),
                    ("move_bps".into(), -50.0),
                    ("nan_feat".into(), f64::NAN),
                ]),
            },
            RankerRow {
                key: "NSE_EQ|A".into(),
                features: BTreeMap::from([("price".into(), 100.5), ("move_bps".into(), 150.0)]),
            },
        ],
    }
}

#[test]
fn a_ranker_script_sees_the_frozen_snapshot_contract_and_deterministic_order() {
    let mut vm = RankerVm::load(
        r#"
        local function fails(f, text)
            local ok, message = pcall(f)
            assert(not ok and string.find(message, text), tostring(message))
        end

        function score(snapshot)
            assert(snapshot.abi == "ranker_luau_v1")
            assert(#snapshot.rows == 2 and snapshot.rows[3] == nil)
            -- Deterministic ascending instrument key order.
            assert(snapshot.rows[1].key == "NSE_EQ|A")
            assert(snapshot.rows[2].key == "NSE_EQ|B")
            assert(snapshot.rows[1].features.price == 100.5)
            assert(snapshot.rows[2].features.price == 200.0)
            -- Non-finite features and missing features read nil on both views.
            assert(snapshot.rows[2].features.nan_feat == nil)
            assert(snapshot.rows[1].features.missing == nil)
            assert(snapshot.features["NSE_EQ|A"].price == 100.5)
            assert(snapshot.features["NSE_EQ|A"].missing == nil)
            assert(snapshot.features["NSE_EQ|MISSING"] == nil)
            -- Params are strict read-only.
            assert(snapshot.params.weight == 2 and snapshot.params.nested.on == true)

            fails(function() return snapshot.unknown_top end, "unknown field: unknown_top")
            fails(function() return snapshot.rows[1].bogus end, "unknown field: bogus")
            fails(function() return snapshot.params.missing_param end, "unknown field: missing_param")
            fails(function() snapshot.abi = "other" end, "readonly")
            fails(function() snapshot.rows[1] = {} end, "readonly")
            fails(function() snapshot.rows[1].key = "X" end, "readonly")
            fails(function() snapshot.rows[1].features.price = 1 end, "readonly")
            fails(function() snapshot.features["NSE_EQ|A"] = {} end, "readonly")
            fails(function() snapshot.features["NSE_EQ|A"].price = 1 end, "readonly")
            fails(function() snapshot.params.weight = 9 end, "readonly")

            local out = {}
            for _, row in snapshot.rows do
                local m = row.features.move_bps
                if m and m > 0 then
                    out[row.key] = m * snapshot.params.weight
                end
            end
            return out
        end
        "#,
        r#"{"weight": 2, "nested": {"on": true}}"#,
        Duration::from_secs(10),
    )
    .unwrap();

    let scores = vm.score(&snapshot()).unwrap();
    assert_eq!(scores, BTreeMap::from([("NSE_EQ|A".into(), 300.0)]));

    // Empty params default works and stays strict read-only.
    let mut empty_params = RankerVm::load(
        r#"
        function score(s)
            local ok, msg = pcall(function() return s.params.x end)
            assert(not ok and string.find(msg, "unknown field"))
            return {}
        end
        "#,
        "{}",
        Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(empty_params.score(&snapshot()), Ok(BTreeMap::new()));
}

#[test]
fn ranker_outputs_inputs_and_resource_limits_are_enforced() {
    let run = |source: &str, wall: Duration| {
        RankerVm::load(source, "{}", wall).and_then(|mut vm| vm.score(&snapshot()))
    };
    for (source, code, message, wall) in [
        (
            "x = 1",
            LuauErrorCode::EntrypointMissing,
            "function score",
            Duration::from_secs(5),
        ),
        (
            "function score(",
            LuauErrorCode::Syntax,
            "",
            Duration::from_secs(5),
        ),
        (
            "function score(s) return nil end",
            LuauErrorCode::OutputInvalid,
            "must return a table",
            Duration::from_secs(5),
        ),
        (
            "function score(s) return { [1] = 2 } end",
            LuauErrorCode::OutputInvalid,
            "score key must be a string",
            Duration::from_secs(5),
        ),
        (
            "function score(s) return { [''] = 1 } end",
            LuauErrorCode::OutputInvalid,
            "must not be empty",
            Duration::from_secs(5),
        ),
        (
            "function score(s) return { ['NSE_EQ|UNKNOWN'] = 1 } end",
            LuauErrorCode::OutputInvalid,
            "not in snapshot.rows",
            Duration::from_secs(5),
        ),
        (
            "function score(s) return { ['NSE_EQ|A'] = 'bad' } end",
            LuauErrorCode::OutputInvalid,
            "must be a number",
            Duration::from_secs(5),
        ),
        (
            "function score(s) return { ['NSE_EQ|A'] = 0/0 } end",
            LuauErrorCode::OutputInvalid,
            "must be finite",
            Duration::from_secs(5),
        ),
        (
            "function score(s) return { ['NSE_EQ|A'] = math.huge } end",
            LuauErrorCode::OutputInvalid,
            "must be finite",
            Duration::from_secs(5),
        ),
        (
            "function score(s) while true do end end",
            LuauErrorCode::WallDeadline,
            "",
            Duration::from_millis(20),
        ),
        (
            "function score(s) local t = table.create(2000000, 0) return t end",
            LuauErrorCode::MemoryLimit,
            "",
            Duration::from_secs(5),
        ),
    ] {
        let error = run(source, wall).expect_err(source);
        assert_eq!(error.code, code, "{source}: {error}");
        assert!(error.message.contains(message), "{source}: {error}");
    }

    assert_eq!(
        RankerVm::load("function score() return {} end", "{}", Duration::ZERO)
            .err()
            .unwrap()
            .code,
        LuauErrorCode::LimitsInvalid
    );
    assert_eq!(
        RankerVm::load(
            "function score() return {} end",
            "[]",
            Duration::from_secs(1)
        )
        .err()
        .unwrap()
        .code,
        LuauErrorCode::InputInvalid
    );

    let mut vm = RankerVm::load(
        "function score() return {} end",
        "{}",
        Duration::from_secs(5),
    )
    .unwrap();
    let dup = RankerSnapshot {
        rows: vec![
            RankerRow {
                key: "NSE_EQ|A".into(),
                features: BTreeMap::new(),
            },
            RankerRow {
                key: "NSE_EQ|A".into(),
                features: BTreeMap::new(),
            },
        ],
    };
    assert_eq!(
        vm.score(&dup).unwrap_err().code,
        LuauErrorCode::InputInvalid
    );
    let empty_key = RankerSnapshot {
        rows: vec![RankerRow {
            key: String::new(),
            features: BTreeMap::new(),
        }],
    };
    assert_eq!(
        vm.score(&empty_key).unwrap_err().code,
        LuauErrorCode::InputInvalid
    );
}

#[test]
fn the_ranker_worker_answers_frames_and_rejects_malformed_or_missing_workers() {
    let source = r#"
        local calls = 0
        function score(snapshot)
            calls += 1
            if calls == 2 then error("stop") end
            local out = {}
            for _, row in snapshot.rows do
                out[row.key] = (row.features.move_bps or 0) + snapshot.params.bias
            end
            return out
        end
    "#;
    let init = RankerWorkerInit {
        source: source.into(),
        params_json: r#"{"bias": 10}"#.into(),
        wall_ms: 5_000,
    };
    let snap = snapshot();
    let mut frames = Vec::new();
    init.encode(&mut frames);
    snap.encode(&mut frames);
    snap.encode(&mut frames);
    snap.encode(&mut frames);

    let mut output = Vec::new();
    serve_worker::<RankerVm>(frames.as_slice(), &mut output).unwrap();
    let (mut rest, mut body) = (output.as_slice(), Vec::new());
    assert!(read_frame(&mut rest, &mut body).unwrap());
    assert!(body.len() <= max_ready_bytes());
    assert_eq!(decode_ready(&body), Ok(Ok(())));

    let mut replies = Vec::new();
    while read_frame(&mut rest, &mut body).unwrap() {
        assert!(body.len() <= max_reply_bytes(snap.rows.len()));
        replies.push(decode_reply(&body).unwrap());
    }
    assert_eq!(replies.len(), 2);
    assert_eq!(
        replies[0],
        Ok(BTreeMap::from([
            ("NSE_EQ|A".into(), 160.0),
            ("NSE_EQ|B".into(), -40.0),
        ]))
    );
    let err = replies[1].as_ref().unwrap_err();
    assert_eq!(err.code, LuauErrorCode::Runtime);
    assert_eq!(err.line, Some(5));

    // Load failure is reported cleanly in the ready frame.
    let mut broken = Vec::new();
    RankerWorkerInit {
        source: "function score(".into(),
        params_json: "{}".into(),
        wall_ms: 5_000,
    }
    .encode(&mut broken);
    let mut output = Vec::new();
    serve_worker::<RankerVm>(broken.as_slice(), &mut output).unwrap();
    assert_eq!(
        decode_ready(&output[4..]).unwrap().unwrap_err().code,
        LuauErrorCode::Syntax
    );

    // Truncated streams and hostile frames never panic or over-allocate.
    for end in (1..frames.len()).step_by(7) {
        let _ = serve_worker::<RankerVm>(&frames[..end], std::io::sink());
    }
    let mut snap_frame = Vec::new();
    snap.encode(&mut snap_frame);
    assert!(RankerSnapshot::decode(&snap_frame[4..snap_frame.len() - 1]).is_err());
    for hostile in [
        &[][..],
        &[2],
        &[1, 255, 255, 255, 255],
        &[0, 1, 0, 0, 0, b'A'],
    ] {
        assert!(decode_ready(hostile).is_err());
        assert!(decode_reply(hostile).is_err());
    }

    // Worker spawn validation errors.
    let features = BTreeMap::from([("A".into(), serde_json::json!({"price": 10.0}))]);
    assert_eq!(
        score_luau_in_worker(
            Path::new("/nonexistent/nivra-ranker-worker"),
            "function score(s) return {} end",
            &features,
            Duration::from_secs(1),
        ),
        Err(Failure::Unavailable)
    );
    assert_eq!(
        score_luau_in_worker(
            Path::new("/nonexistent/nivra-ranker-worker"),
            "function score(s) return {} end",
            &features,
            Duration::ZERO,
        ),
        Err(Failure::Config)
    );
    assert_eq!(
        score_luau_in_worker(
            Path::new("/nonexistent/nivra-ranker-worker"),
            "",
            &features,
            Duration::from_secs(1),
        ),
        Err(Failure::Input)
    );
    assert_eq!(
        score_luau_in_worker(
            Path::new("/nonexistent/nivra-ranker-worker"),
            "function score(s) return {} end",
            &BTreeMap::from([("params".into(), serde_json::json!([]))]),
            Duration::from_secs(1),
        ),
        Err(Failure::Input)
    );
}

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

use super::*;
use std::sync::atomic::Ordering::SeqCst;

/// A budget that a test exhausts quickly, and no clock to make it flaky.
fn limits() -> LuauLimits {
    LuauLimits {
        max_interrupt_ticks: 200_000,
        wall_deadline: None,
        ..LuauLimits::default()
    }
}

fn failure(source: &str) -> LuauError {
    compile_check(source, &[], &limits()).expect_err(source)
}

/// Run a script of assertions, which fails with the line that did not hold.
fn passes(source: &str) {
    if let Err(error) = compile_check(source, &[], &limits()) {
        let line = error.line.unwrap_or(1) as usize;
        panic!("{error}\n{}", source.lines().nth(line - 1).unwrap_or(""));
    }
}

#[test]
fn runaway_scripts_stop_at_the_tick_budget_or_the_wall_deadline() {
    for source in [
        "while true do end",
        "while true do pcall(function() while true do end end) end",
        // Catching the overrun and returning normally is still an overrun.
        "pcall(function() while true do end end)",
        "xpcall(function() while true do end end, function() while true do end end)",
        "local s = string.rep('a', 3000) string.find(s, 'a-a-a-a-b')",
        "local xs = table.create(60000, 1) for _ = 1, 100 do nivra.stats.mean(xs) end",
    ] {
        assert_eq!(
            failure(source).code,
            LuauErrorCode::InstructionLimit,
            "{source}"
        );
    }
    for source in [
        "\nwhile true do end",
        "local t = table.create(60000, 1)\nwhile true do nivra.sorted_keys(t) end",
    ] {
        assert_eq!(
            failure(source).to_string(),
            "instruction_limit_exceeded at line 2"
        );
    }

    let vm = LuauVm::new(&LuauLimits {
        max_interrupt_ticks: u64::MAX,
        ..limits()
    })
    .unwrap();
    vm.load("function spin() while true do end end function ok() return 1 end")
        .unwrap();
    let flag = vm.deadline_flag();
    let timer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        flag.store(true, SeqCst);
    });
    let error = vm.call::<()>("spin", ()).unwrap_err();
    assert_eq!(error.code, LuauErrorCode::WallDeadline);
    timer.join().unwrap();
    // The flag holds until the caller clears it.
    assert!(vm.call::<i64>("ok", ()).is_err());
    vm.deadline_flag().store(false, SeqCst);
    assert_eq!(vm.call::<i64>("ok", ()), Ok(1));

    let error = compile_check(
        "while true do end",
        &[],
        &LuauLimits {
            max_interrupt_ticks: u64::MAX,
            wall_deadline: Some(Duration::from_millis(20)),
            ..limits()
        },
    )
    .unwrap_err();
    assert_eq!(error.code.as_str(), "wall_deadline_exceeded");
}

#[test]
fn every_invocation_has_its_own_tick_budget() {
    let vm = LuauVm::new(&limits()).unwrap();
    vm.load("function work(n) for _ = 1, n do end return n end")
        .unwrap();
    for _ in 0..3 {
        assert_eq!(vm.call::<i64>("work", 150_000), Ok(150_000));
    }
    assert!(vm.call::<i64>("work", 250_000).is_err());
    assert_eq!(vm.call::<i64>("work", 150_000), Ok(150_000));
    // Reading a result runs the script's metamethods inside the same budget.
    vm.load(
        "function trap() return setmetatable({}, {__index = function() while true do end end}) end",
    )
    .unwrap();
    let error = vm
        .run(|lua| {
            let trap: Table = lua.globals().get::<Function>("trap")?.call(())?;
            trap.get::<f64>("score")
        })
        .unwrap_err();
    assert_eq!(error.code, LuauErrorCode::InstructionLimit);
}

#[test]
fn memory_is_bounded_on_the_luau_heap_and_behind_helpers() {
    for source in [
        "string.rep('x', 2^30)",
        "local s = 'x' while true do s ..= s end",
        "local t = table.create(1000, string.rep('x', 100)) table.concat(t, string.rep('y', 1e5))",
        "buffer.create(2^29)",
    ] {
        assert_eq!(failure(source).code, LuauErrorCode::MemoryLimit, "{source}");
    }
    for (source, expected) in [
        (
            "rings = {} for i = 1, 4097 do rings[i] = nivra.ring(1) end",
            "ring_limit_exceeded",
        ),
        // 600 full rings reserve more than the VM's 16 MiB.
        (
            "rings = {} for i = 1, 600 do rings[i] = nivra.ring(2048) end",
            "ring_limit_exceeded",
        ),
        ("nivra.ring(2049)", "ring_capacity_invalid"),
        ("nivra.ring(0)", "ring_capacity_invalid"),
        (
            "nivra.stats.mean(table.create(65537, 1))",
            "series_too_long",
        ),
    ] {
        let error = failure(source);
        assert!(error.message.starts_with(expected), "{source}: {error}");
    }
    passes("rings = {} for i = 1, 4096 do rings[i] = nivra.ring(1) end");
    // Garbage does not count against a script that holds most of the limit.
    passes(
        "live = {} for i = 1, 10 * 1024 do live[i] = buffer.create(1000) end
        for i = 1, 5e4 do local garbage = string.rep('x', 500) .. i end",
    );
    let unlimited = LuauLimits {
        memory_limit_bytes: 0,
        ..limits()
    };
    assert_eq!(
        LuauVm::new(&unlimited).err().map(|error| error.code),
        Some(LuauErrorCode::LimitsInvalid)
    );
}

#[test]
fn scripts_get_a_frozen_environment_without_clocks_files_or_randomness() {
    passes(
        "for _, name in {'collectgarbage', 'coroutine', 'debug', 'dofile', 'gcinfo', 'getfenv',
            'io', 'loadfile', 'loadstring', 'newproxy', 'os', 'package', 'print', 'require',
            'setfenv'} do
            assert(_G[name] == nil, name)
        end
        assert(math.random == nil and math.randomseed == nil)
        assert(not getmetatable(nivra.ring(1)))",
    );
    for source in [
        "math.floor = nil",
        "string.rep = nil",
        "_G.tostring = nil",
        "rawset(nivra, 'buy', nil)",
        "nivra.stats.mean = nil",
        "setmetatable(nivra, nil)",
        "getmetatable(nivra).__index = nil",
        "getmetatable('').__index = nil",
    ] {
        let error = failure(source);
        assert_eq!(
            error.message, "attempt to modify a readonly table",
            "{source}"
        );
    }
    assert_eq!(failure("nivra.rng(5)").message, "unknown field: rng");
}

#[test]
fn strict_tables_are_read_only_and_refuse_unknown_fields() {
    let vm = LuauVm::new(&limits()).unwrap();
    vm.load(
        "function known(obs)
            local sum = 0
            for _, v in obs.prices do sum += v end
            for _, v in ipairs(obs.prices) do sum += v end
            for _, v in pairs(obs.prices) do sum += v end
            local copy = table.clone(obs)
            copy.at_ms = 8
            return obs.at_ms, #obs.prices, sum, obs.quotes.A.bid, copy.at_ms, rawget(obs, 'held')
        end
        function typo(obs)
            return obs.qoutes
        end
        function nested(obs) return obs.quotes.B end
        function absent(obs) return obs.held end
        function change(obs) obs.at_ms = 1 end
        function add(obs) obs.quotes.B = 1 end
        function raw(obs) rawset(obs, 'at_ms', 1) end
        function unwrap(obs) setmetatable(obs, nil) end
        function append(obs) table.insert(obs.prices, 4) end",
    )
    .unwrap();
    let obs = vm
        .run(|lua| {
            let obs = lua
                .load("{at_ms = 7, prices = {1, 2, 3}, quotes = {A = {bid = 99}}, held = nil}")
                .eval()?;
            freeze_strict_table(lua, obs)
        })
        .unwrap();
    let known: (i64, i64, i64, i64, i64, Option<i64>) = vm.call("known", &obs).unwrap();
    assert_eq!(known, (7, 3, 18, 99, 8, None));
    let error = vm.call::<()>("typo", &obs).unwrap_err();
    assert_eq!(
        error.to_string(),
        "runtime_error at line 11: unknown field: qoutes"
    );
    for (name, expected) in [
        ("nested", "unknown field: B"),
        ("absent", "unknown field: held"),
        ("change", "attempt to modify a readonly table"),
        ("add", "attempt to modify a readonly table"),
        ("raw", "attempt to modify a readonly table"),
        ("unwrap", "attempt to modify a readonly table"),
        ("append", "attempt to modify a readonly table"),
    ] {
        let error = vm.call::<()>(name, &obs).unwrap_err();
        assert_eq!(error.message, expected, "{name}");
    }
}

#[test]
fn numeric_helpers_match_known_values() {
    passes(
        "local function near(a, b) assert(math.abs(a - b) < 1e-6, a) end
        assert(nivra.adjust_tick_paise(10000, 3, 5, 'up') == 10005)
        assert(nivra.adjust_tick_paise(10000, 3, 5, 'down') == 10000)
        assert(nivra.adjust_tick_paise(10000, -3, 5, 'nearest') == 9995)
        assert(nivra.round_tick_paise(10002, 5, 'nearest') == 10000)
        near(nivra.bps_diff(101, 100), 100)
        assert(nivra.bps_diff(1, 0) == nil)

        local open = 1796355900000 -- 2026-12-04 09:15 IST
        assert(nivra.ist_minute(open) == 555)
        assert(nivra.ist_day(open) == 20261204)
        assert(nivra.ist_cutoff_ms(open, 15, 20) == 1796377800000)
        assert(nivra.ist_cutoff_ms(open, 24, 0) == nil)
        assert(nivra.ist_cutoff_ms(open, -1, 0) == nil)

        local m = nivra.math
        near(m.log1p(1), math.log(2)) near(m.expm1(1), math.exp(1) - 1) near(m.hypot(3, 4), 5)
        near(m.erf(1), 0.8427007929) near(m.norm_cdf(1.96), 0.9750021049)
        near(m.norm_inv(0.975), 1.9599639845)
        assert(m.norm_inv(1) == nil)

        local s = nivra.stats
        local xs = {2, 4, 4, 4, 5, 5, 7, 9}
        near(s.mean(xs), 5) near(s.var(xs), 4) near(s.std(xs), 2) near(s.var(xs, 1), 32 / 7)
        near(s.median(xs), 4.5) near(s.quantile(xs, 0.25), 4) near(s.mad(xs), 0.5)
        near(s.zscore(9, xs), 2) near(s.corr({1, 2, 3}, {6, 4, 2}), -1)
        local fit = s.ols({1, 2, 3}, {3, 5, 7})
        near(fit.slope, 2) near(fit.intercept, 1) near(fit.r2, 1)
        assert(s.mean({}) == nil and s.ols({1, 1}, {1, 2}) == nil and s.mean({0/0}) == nil)

        local o = nivra.options
        near(o.bs_price('call', 100, 100, 1, 0.05, 0.2), 10.450583572)
        near(o.bs_price('PE', 100, 100, 1, 0.05, 0.2), 5.573526022)
        near(o.bs_iv('CE', 10.450583572, 100, 100, 1, 0.05), 0.2)
        local greeks = o.bs_greeks('put', 100, 100, 1, 0.05, 0.2)
        near(greeks.delta, -0.3631693488) near(greeks.gamma, 0.0187620173)
        near(greeks.theta, -1.6578804239) near(greeks.vega, 37.5240346917)
        assert(o.bs_greeks('put', 100, 100, 0, 0.05, 0.2) == nil)",
    );
    for (source, expected) in [
        (
            "nivra.round_tick_paise('10000', 5, 'up')",
            "bad argument #1",
        ),
        (
            "nivra.round_tick_paise(100.5, 5, 'up')",
            "must be a whole number",
        ),
        (
            "nivra.round_tick_paise(2^53 * 2, 5, 'up')",
            "too large to be exact",
        ),
        (
            "nivra.adjust_tick_paise(2^53, 1e4, 1, 'up')",
            "price_out_of_range",
        ),
        ("nivra.round_tick_paise(100, 5, 'floor')", "bad argument #3"),
        (
            "nivra.options.bs_price('calls', 1, 1, 1, 0, 1)",
            "bad argument #1",
        ),
        ("nivra.stats.mean({1, '2'})", "series value 2"),
    ] {
        let error = failure(source);
        assert!(error.message.contains(expected), "{source}: {error}");
    }
}

#[test]
fn ring_positions_start_at_one_with_the_oldest_value() {
    passes(
        "local r = nivra.ring(3)
        assert(r:last() == nil and r:mean() == nil and r:get(1) == nil and r:len() == 0)
        for v = 1, 4 do r:push(v) end
        assert(r:cap() == 3 and r:len() == 3 and #r == 3 and r:is_full())
        assert(r:get(1) == 2 and r:get(3) == 4 and r:get(4) == nil and r:last() == 4)
        assert(r:sum() == 9 and r:mean() == 3 and r:min() == 2 and r:max() == 4)
        assert(math.abs(r:std() - math.sqrt(2 / 3)) < 1e-12)
        assert(r:ema(3) == 3.25 and r:ema(4) == nil)
        assert(r:wilder_rsi(2) == 100)
        local bars = nivra.ring(2)
        bars:push_bar(12, 8, 10)
        bars:push_bar(15, 11, 14)
        assert(bars:atr(2) == 4.5 and bars:last() == 14)",
    );
    for (source, expected) in [
        ("nivra.ring(3):get(0)", "ring positions start at 1"),
        ("nivra.ring(3):push(0/0)", "ring_value_invalid"),
        ("nivra.ring(3):push_bar(1, 2, 1)", "ring_bar_range_invalid"),
    ] {
        assert_eq!(failure(source).message, expected);
    }
}

#[test]
fn table_helpers_sort_keys_and_build_actions() {
    passes(
        "local keys = nivra.sorted_keys({b = 1, a = 1, B = 1, ['10'] = 1, [10] = 1, [-2.5] = 1, [3] = 1})
        local expected = {-2.5, 3, 10, '10', 'B', 'a', 'b'}
        assert(#keys == #expected)
        for i, key in expected do assert(keys[i] == key, i) end

        local spec = {instrument_key = 'A', units = 5, reference_paise = 10000, bps = 3, tick_paise = 5}
        local buy, sell = nivra.buy(spec), nivra.sell(spec)
        assert(buy.side == 'BUY' and buy.limit_price_paise == 10005 and buy.units == 5)
        assert(sell.side == 'SELL' and sell.limit_price_paise == 10000)
        assert(buy.bps == nil and buy.reference_paise == nil and spec.bps == 3)
        spec.rounding = 'down'
        assert(nivra.buy(spec).limit_price_paise == 10000)
        assert(nivra.buy({limit_price_paise = 9995}).limit_price_paise == 9995)",
    );
    let together = "set reference_paise, bps and tick_paise together, or only limit_price_paise";
    for (source, expected) in [
        ("nivra.buy({units = 0/0})", "units must be finite, got NaN"),
        (
            "nivra.sell({units = math.huge})",
            "units must be finite, got inf",
        ),
        ("nivra.buy({reference_paise = 100, bps = 1})", together),
        (
            "nivra.buy({reference_paise = 100, bps = 1, tick_paise = 5, limit_price_paise = 100})",
            together,
        ),
        (
            "nivra.buy({reference_paise = 100.5, bps = 1, tick_paise = 5})",
            "reference_paise must be a whole number, got 100.5",
        ),
        ("nivra.buy({side = 'SELL'})", "side must be BUY or absent"),
        (
            "nivra.sorted_keys({[true] = 1})",
            "sorted_keys needs number or string keys, got boolean",
        ),
    ] {
        assert_eq!(failure(source).message, expected, "{source}");
    }
}

#[test]
fn repeated_runs_agree_and_inexact_outputs_are_refused() {
    let run = || {
        let vm = LuauVm::new(&limits()).unwrap();
        vm.load(
            "function score(seed)
                local ring, out, book = nivra.ring(50), {}, {}
                for i = 1, 500 do
                    ring:push(math.sin(seed * i) * 100)
                    book['k' .. (i * 7919) % 501] = ring:std()
                end
                for key, value in book do table.insert(out, key .. '=' .. value) end
                return table.concat(out, ',')
            end",
        )
        .unwrap();
        vm.call::<String>("score", 1.7).unwrap()
    };
    let first = run();
    assert!(first.len() > 5_000);
    assert!((0..5).all(|_| run() == first));

    let vm = LuauVm::new(&limits()).unwrap();
    vm.load("function bad(which) return ({0/0, math.huge, -math.huge})[which] end")
        .unwrap();
    for which in 1..=3 {
        let error = vm
            .run(|lua| {
                let score = lua.globals().get::<Function>("bad")?.call(which)?;
                check_finite_f64(score, "score").map_err(mlua::Error::runtime)
            })
            .unwrap_err();
        assert!(error.message.starts_with("score must be finite"), "{error}");
    }
    let largest = 2f64.powi(53);
    assert_eq!(check_exact_i64(-largest, "units"), Ok(-(1 << 53)));
    for value in [f64::NAN, f64::INFINITY, 1.5, largest + 2.0] {
        assert!(check_exact_i64(value, "units").is_err(), "{value}");
    }
}

#[test]
fn compile_check_reports_the_line_and_the_missing_entrypoint() {
    let check = |source: &str| compile_check(source, &["on_observation"], &limits());
    assert_eq!(check("function on_observation(obs) return {} end"), Ok(()));
    let error = check("local a = 1\nlocal b = = 2").unwrap_err();
    assert_eq!((error.code, error.line), (LuauErrorCode::Syntax, Some(2)));
    let error = check("\n\nlocal x = nil + 1").unwrap_err();
    assert_eq!((error.code, error.line), (LuauErrorCode::Runtime, Some(3)));
    let error = check("on_observation = 5").unwrap_err();
    assert_eq!(error.code, LuauErrorCode::EntrypointMissing);
    let error = check(&" ".repeat(256 * 1024 + 1)).unwrap_err();
    assert_eq!(error.code, LuauErrorCode::SourceTooLarge);
}

#[test]
fn the_fingerprint_names_the_locked_engine() {
    let lock = include_str!("../../../../Cargo.lock");
    let version = |package: &str| {
        let (_, rest) = lock
            .split_once(&format!("name = \"{package}\"\nversion = \""))
            .expect(package);
        rest.split('"').next().unwrap()
    };
    let vm = LuauVm::new(&limits()).unwrap();
    let luau: String = vm.lua.globals().get("_VERSION").unwrap();
    assert_eq!(
        luau_runtime_fingerprint(),
        format!(
            "mlua-{}+{}",
            version("mlua"),
            luau.replace("Luau ", "luau-")
        )
    );
}

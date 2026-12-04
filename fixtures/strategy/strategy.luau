-- Fixture strategy_actions_luau_v1 strategy for the replay test. It acts by
-- step (seconds since params.start_ms) so each action's fill and fee can be
-- checked by hand: two sized entries, an exit revision, a gate refusal and a
-- planner refusal. The runtime sizes each buy from the sleeve policy and its
-- stop.
local function paise(rupees)
    return math.round(tonumber(rupees) * 100)
end

function on_observation(obs)
    local p = obs.params
    local actions = {}
    local step = (obs.at_ms - p.start_ms) // 1000
    if step == 0 or step == 3 then
        for _, key in nivra.sorted_keys(obs.quotes) do
            if obs.positions[key] then
                continue
            end
            local ask = obs.quotes[key].ask_paise
            -- One tick under the ask for B, so the execution gate refuses it.
            local under = if string.sub(key, -1) == "B" then obs.instruments[key].tick_paise else 0
            table.insert(actions, {
                instrument_key = key,
                side = "buy",
                max_price_paise = ask - under,
                conviction = if step == 3 then tonumber(p.conviction) else nil,
                rationale = "fixture entry",
                exit_intent = {
                    target_paise = ask + paise(p.target),
                    stop_paise = ask - paise(p.stop),
                    time_ms = obs.at_ms + p.hold_ms,
                },
            })
        end
    elseif step == 1 then
        for _, key in nivra.sorted_keys(obs.positions) do
            table.insert(actions, {
                instrument_key = key,
                side = "revise_exit",
                rationale = "tighten the target",
                exit_intent = {
                    target_paise = paise(p.revised_target),
                    stop_paise = obs.positions[key].exit_intent.stop_paise,
                },
            })
        end
    elseif step == 5 then
        table.insert(actions, {
            instrument_key = "NSE_EQ|TESTA",
            side = "sell",
            units = 9,
            min_price_paise = 9995,
            rationale = "already flat",
        })
    end
    return actions
end

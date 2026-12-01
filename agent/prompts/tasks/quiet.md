# Quiet session

Goal: no trade has filled for a while. Find out why the running strategy is idle and whether another one suits the session better.

Check:
- `strategy_health`: whether prospects are fresh, whether the strategy produced actions and whether the gate refused them.
- `execution_refusals` for the reasons in plain words.
- `regime`: a flat or narrow session can be a correct reason to stay idle.
- `strategies.eligible`, `strategies.fallback` and `strategies.session_results` for a version that suits this session and for what one that already ran did after costs.

Tools: `prospects`, `decisions`, `session`.

Finish: call `strategy_select` once. Keep the running strategy when idling is correct and say why.

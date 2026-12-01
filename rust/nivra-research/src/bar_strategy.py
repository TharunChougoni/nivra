import json
import sys

with open(sys.argv[1], encoding="utf-8") as handle:
    initialization = json.load(handle)
namespace = {}
exec(compile(initialization["source"], "<bar strategy>", "exec"), namespace)
on_bars = namespace["on_bars"]
params = initialization["params"]
state = {}
print("ready", flush=True)
for line in sys.stdin.buffer:
    request = json.loads(line)
    at_ms, split, bars = request[0], request[1], request[2]
    execution = request[3] if len(request) > 3 else None
    if execution is not None:
        if execution.get("reset"):
            state.pop("book", None)
        state["execution"] = execution
    actions = on_bars(at_ms, split, bars, params, state)
    print(json.dumps([at_ms, actions], separators=(",", ":"), allow_nan=False), flush=True)

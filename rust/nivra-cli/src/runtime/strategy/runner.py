import io
import json
import pickle
import sys
import time


class PlainUnpickler(pickle.Unpickler):
    """Loads only dicts, lists, strings, numbers, booleans and None."""

    def find_class(self, module, name):
        raise pickle.UnpicklingError("strategy_protocol_invalid")


def main():
    if len(sys.argv) < 4:
        sys.stderr.write("usage: runner.py <strategy.py> <params.json> <generation> [site_packages]\n")
        sys.exit(2)

    strategy_path = sys.argv[1]
    params_path = sys.argv[2]
    generation = int(sys.argv[3])
    if len(sys.argv) >= 5 and sys.argv[4]:
        sys.path.append(sys.argv[4])

    with open(strategy_path, "rb") as f:
        source_bytes = f.read()
    with open(params_path, "r", encoding="utf-8") as f:
        params = json.load(f)

    proto_in = sys.stdin.buffer
    proto_out = sys.stdout
    sink = io.StringIO()
    sys.stdin = io.StringIO("")
    sys.stdout = sink

    ns = {"__name__": "strategy_script"}
    code = compile(source_bytes, strategy_path, "exec")
    exec(code, ns)

    on_observation = ns.get("on_observation")
    if not callable(on_observation):
        proto_out.write(
            json.dumps(
                {
                    "v": 2,
                    "type": "error",
                    "generation": generation,
                    "error": "strategy_missing_on_observation",
                }
            )
            + "\n"
        )
        proto_out.flush()
        sys.exit(2)

    on_start = ns.get("on_start")
    if callable(on_start):
        on_start({"params": params})

    proto_out.write(
        json.dumps(
            {
                "v": 2,
                "type": "ready",
                "abi": "strategy_actions_v1",
                "generation": generation,
            }
        )
        + "\n"
    )
    proto_out.flush()

    while True:
        raw_line = proto_in.readline()
        if not raw_line:
            break
        req = json.loads(raw_line)
        size = req.get("observation_bytes") if isinstance(req, dict) else None
        body = proto_in.read(size) if type(size) is int and size > 0 else b""
        if (
            not isinstance(req, dict)
            or req.get("v") != 2
            or req.get("generation") != generation
            or type(req.get("seq")) is not int
            or len(body) != size
        ):
            proto_out.write(
                json.dumps(
                    {
                        "v": 2,
                        "type": "error",
                        "generation": generation,
                        "seq": req.get("seq") if isinstance(req, dict) else None,
                        "error": "strategy_protocol_invalid",
                    }
                )
                + "\n"
            )
            proto_out.flush()
            sys.exit(3)

        sink.seek(0)
        sink.truncate(0)
        observation = PlainUnpickler(io.BufferedReader(io.BytesIO(body))).load()
        t0 = time.monotonic_ns()
        result = on_observation(observation)
        elapsed_us = (time.monotonic_ns() - t0) // 1000
        payload = {"actions": result} if isinstance(result, list) else result
        try:
            line = json.dumps(
                {
                    "v": 2,
                    "type": "result",
                    "generation": generation,
                    "seq": req["seq"],
                    "output": payload,
                    "elapsed_us": elapsed_us,
                },
                allow_nan=False,
            )
        except ValueError:
            line = json.dumps(
                {
                    "v": 2,
                    "type": "error",
                    "generation": generation,
                    "seq": req["seq"],
                    "error": "strategy_output_non_finite",
                }
            )
        proto_out.write(line + "\n")
        proto_out.flush()


if __name__ == "__main__":
    main()

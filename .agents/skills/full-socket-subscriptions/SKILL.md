---
name: full-socket-subscriptions
description: Model-check which quotes the Upstox Full socket can cache after demand changes and reconnects. Use when editing subscription reconciliation, reconnect handling, or frame filtering.
---

# Full socket subscriptions

When the Full socket reads a frame, it may cache quotes only for keys in its current subscription set. Otherwise an unexpected frame can repopulate the cache with a quote for a key that this connection never subscribed to.

## Run the check

Use Java 11 or later and the [TLA+ 1.7.4 release](https://github.com/tlaplus/tlaplus/releases/tag/v1.7.4). Set TLA2TOOLS to the absolute path of its tla2tools.jar. The SHA-256 is 936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88.

Run from the repository root.

~~~sh
proof=$(mktemp -d)
cp .agents/skills/full-socket-subscriptions/model/FullSocket.{tla,cfg} "$proof/"
(cd "$proof" && java -XX:+UseParallelGC -cp "$TLA2TOOLS" tlc2.TLC -workers 1 FullSocket.tla)
cargo test --locked -p nivra-cli full_socket_ignores_previous_keys_after_reconnecting_without_demand
~~~

TLC should report no invariant violation. Use pstack's /statechart skill to read the results and trace failures. Set RetainDecodeKeys to TRUE in the temporary config and rerun TLC to reproduce the original counterexample. Restore FALSE for the production check.

## Coverage

The model was last checked against product commit 2f101a2ba8495da9cb08c233f96b0f0def48fc9d.

- ChangeDemand covers Worker::set_full_demand in rust/nivra-cli/src/runtime/market_feed.rs. The controller can change demand while the socket worker runs.
- Connect, Reconcile, Receive, and Disconnect cover Link::step, Link::reconcile, Link::ingest, and Link::failure in rust/nivra-cli/src/runtime/market_feed/link.rs. Only the socket worker polls frames. It completes reconciliation first or closes the socket on a subscription write failure.
- Receive models the membership check in decode in rust/nivra-cli/src/runtime/market_feed/wire.rs. It considers any otherwise valid frame, including unexpected keys.

TLC explores all demand subsets of two keys and any number of reconnects within that finite model. The model takes the subscription planner's result as input. It leaves out batch limits, provider acknowledgments, quote timestamps, LTPC, and the downstream paper book.

The original decoder retained its previous key set after the Full socket reconnected with no demand. Reconciliation made no subscription changes, then a frame for the old key entered the cache. The Rust test replays that sequence with a mock transport.

If one of the covered functions changes, inspect its transitions against the model, replay any counterexample in Rust, and update the sync commit after both checks pass.

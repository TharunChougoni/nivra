CREATE TABLE arena(
 id TEXT PRIMARY KEY, abi TEXT NOT NULL, engine TEXT NOT NULL,
 lifetime_trials INTEGER NOT NULL DEFAULT 0,
 prior_effective_trials REAL NOT NULL DEFAULT 0.0,
 active_partition INTEGER REFERENCES partition(id)
) STRICT;
CREATE TABLE partition(
 id INTEGER PRIMARY KEY, arena TEXT NOT NULL REFERENCES arena(id),
 version INTEGER NOT NULL, spec TEXT NOT NULL, spec_sha256 TEXT NOT NULL,
 look_budget INTEGER NOT NULL CHECK(look_budget>0),
 looks_used INTEGER NOT NULL DEFAULT 0 CHECK(looks_used BETWEEN 0 AND look_budget),
 costs_sha256 TEXT NOT NULL, gate_version INTEGER NOT NULL, opened_ms INTEGER NOT NULL,
 retired_ms INTEGER, retired_reason TEXT, UNIQUE(arena, version)
) STRICT;
CREATE UNIQUE INDEX active_arena_partition ON partition(arena) WHERE retired_ms IS NULL;
CREATE TABLE candidate(
 id INTEGER PRIMARY KEY, arena TEXT NOT NULL REFERENCES arena(id),
 source_path TEXT NOT NULL, source_sha256 TEXT NOT NULL, params_sha256 TEXT NOT NULL,
 parent_id INTEGER REFERENCES candidate(id), idea_id INTEGER REFERENCES arena_idea(id),
 family INTEGER, family_hint TEXT, frozen_ms INTEGER NOT NULL,
 UNIQUE(arena, source_sha256, params_sha256)
) STRICT;
CREATE TABLE evaluation(
 id INTEGER PRIMARY KEY, candidate_id INTEGER NOT NULL REFERENCES candidate(id),
 partition_id INTEGER NOT NULL REFERENCES partition(id),
 tier TEXT NOT NULL CHECK(tier IN ('explore','validate')),
 engine_sha256 TEXT NOT NULL, lease_generation INTEGER NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('reserved','running','scored','invalid','failed')),
 net_pnl TEXT, sharpe REAL, max_drawdown_bps INTEGER, trades INTEGER,
 evidence_blob TEXT, verdict TEXT, reason TEXT, created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL,
 UNIQUE(candidate_id,partition_id,tier,engine_sha256)
) STRICT;
CREATE TABLE look(
 id INTEGER PRIMARY KEY, partition_id INTEGER NOT NULL REFERENCES partition(id),
 candidate_id INTEGER NOT NULL REFERENCES candidate(id), family INTEGER, alpha REAL NOT NULL,
 passed INTEGER NOT NULL CHECK(passed IN (0,1)), reason TEXT NOT NULL, at_ms INTEGER NOT NULL,
 UNIQUE(partition_id,candidate_id)
) STRICT;
CREATE TABLE promotion(
 candidate_id INTEGER PRIMARY KEY REFERENCES candidate(id), arena TEXT NOT NULL REFERENCES arena(id),
 strategy_id TEXT NOT NULL UNIQUE,
 state TEXT NOT NULL CHECK(state IN ('forward','eligible','probation','demoted','retired')),
 reason TEXT NOT NULL, expected_daily_net TEXT NOT NULL, expected_sd TEXT NOT NULL,
 registered_in_library INTEGER NOT NULL DEFAULT 0, since_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL
) STRICT;
CREATE TABLE forward_row(
 candidate_id INTEGER NOT NULL REFERENCES candidate(id), arena TEXT NOT NULL REFERENCES arena(id),
 session TEXT NOT NULL, protocol_sha256 TEXT NOT NULL, net_pnl TEXT NOT NULL,
 max_drawdown_bps INTEGER NOT NULL, trades INTEGER NOT NULL, failures INTEGER NOT NULL,
 refusals INTEGER NOT NULL, evidence_blob TEXT, scored_ms INTEGER NOT NULL,
 PRIMARY KEY(candidate_id, session)
) STRICT;
CREATE TABLE data_exposure(
 arena TEXT NOT NULL REFERENCES arena(id), dataset TEXT NOT NULL,
 from_day TEXT NOT NULL, to_day TEXT NOT NULL,
 tier TEXT NOT NULL CHECK(tier IN ('explore','validate')), first_ms INTEGER NOT NULL,
 PRIMARY KEY(arena,dataset,from_day,to_day,tier)
) STRICT;
CREATE TABLE research_day(
 night_id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK(kind IN ('after_session','non_session')),
 window_open_ms INTEGER NOT NULL, window_close_ms INTEGER NOT NULL, quotas TEXT NOT NULL,
 plan_state TEXT, plan_blob TEXT, replans INTEGER NOT NULL DEFAULT 0,
 stop_reason TEXT, counters TEXT NOT NULL DEFAULT '{}', updated_ms INTEGER NOT NULL
) STRICT;
CREATE TABLE arena_idea(
 id INTEGER PRIMARY KEY, night_id TEXT REFERENCES research_day(night_id),
 arena TEXT NOT NULL REFERENCES arena(id), path TEXT, family_hint TEXT,
 move_kind TEXT NOT NULL, hypothesis TEXT NOT NULL, falsifier TEXT NOT NULL,
 parent_candidate INTEGER REFERENCES candidate(id), grid_json TEXT, max_variants INTEGER,
 status TEXT NOT NULL CHECK(status IN ('open','testing','promising','exhausted','blocked')),
 note TEXT, created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL
) STRICT;
CREATE TABLE research_event(
 id INTEGER PRIMARY KEY AUTOINCREMENT, night_id TEXT, arena TEXT, entity_kind TEXT NOT NULL,
 entity_id TEXT NOT NULL, event_kind TEXT NOT NULL, reason TEXT, body TEXT, at_ms INTEGER NOT NULL
) STRICT;
CREATE TRIGGER research_event_immutable BEFORE UPDATE ON research_event
BEGIN SELECT RAISE(ABORT,'research_event_immutable'); END;
CREATE TRIGGER research_event_permanent BEFORE DELETE ON research_event
BEGIN SELECT RAISE(ABORT,'research_event_permanent'); END;

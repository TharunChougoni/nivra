CREATE TABLE IF NOT EXISTS finding(
  id INTEGER PRIMARY KEY,
  arena TEXT,
  candidate_id INTEGER,
  idea_id INTEGER,
  family INTEGER,
  kind TEXT NOT NULL CHECK(kind IN ('positive','negative','inconclusive','procedure')),
  claim TEXT NOT NULL,
  scope TEXT NOT NULL,
  counterevidence TEXT NOT NULL,
  next_test TEXT NOT NULL,
  evidence_digest TEXT,
  created_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS skill_revision(
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  digest TEXT NOT NULL,
  parent_digest TEXT,
  finding_ids TEXT NOT NULL,
  status TEXT NOT NULL CHECK(status IN ('proposed','approved','rejected','retired')),
  decision_reason TEXT,
  reviewer TEXT,
  active_from_ms INTEGER,
  retired_at_ms INTEGER,
  created_at_ms INTEGER NOT NULL,
  UNIQUE(name, digest)
);
CREATE UNIQUE INDEX IF NOT EXISTS skill_one_active ON skill_revision(name) WHERE status = 'approved';
CREATE TABLE IF NOT EXISTS lease(
  name TEXT PRIMARY KEY,
  owner TEXT NOT NULL,
  pid INTEGER NOT NULL,
  generation INTEGER NOT NULL,
  expires_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS reservation(
  key TEXT PRIMARY KEY,
  day TEXT NOT NULL,
  kind TEXT NOT NULL CHECK(kind IN ('variant','turn')),
  calls INTEGER NOT NULL,
  usd_micros INTEGER NOT NULL,
  actual_calls INTEGER NOT NULL DEFAULT 0,
  actual_usd_micros INTEGER NOT NULL DEFAULT 0,
  -- 0 open, 1 settled, 2 settled without any work from the model
  settled INTEGER NOT NULL DEFAULT 0,
  created_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS reservation_day ON reservation(day, kind);
CREATE TABLE IF NOT EXISTS imported(
  sha256 TEXT NOT NULL,
  destination TEXT NOT NULL,
  origin TEXT NOT NULL,
  at_ms INTEGER NOT NULL,
  PRIMARY KEY(sha256, destination)
);
CREATE TABLE IF NOT EXISTS loop_state(
  id INTEGER PRIMARY KEY CHECK(id = 1),
  body TEXT NOT NULL
);

-- Durable typed requests between the trading and research lanes.
CREATE TABLE IF NOT EXISTS lane_messages(
  id TEXT PRIMARY KEY,
  session TEXT NOT NULL,
  kind TEXT NOT NULL,
  idempotency_key TEXT NOT NULL,
  state TEXT NOT NULL,
  body TEXT NOT NULL,
  created_ms INTEGER NOT NULL,
  expires_ms INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL,
  turn_id TEXT,
  reason TEXT,
  UNIQUE(session, kind, idempotency_key)
);
CREATE TABLE IF NOT EXISTS lane_message_events(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  message_id TEXT NOT NULL,
  from_state TEXT,
  to_state TEXT NOT NULL,
  reason TEXT NOT NULL,
  turn_id TEXT,
  at_ms INTEGER NOT NULL
);
-- Durable pi lane jobs: every trigger becomes one row before any turn runs.
-- A queued duplicate (same session, lane and key) is superseded in place.
CREATE TABLE IF NOT EXISTS lane_job(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session TEXT NOT NULL,
  lane TEXT NOT NULL CHECK(lane IN ('desk','research','review')),
  kind TEXT NOT NULL,
  idempotency_key TEXT NOT NULL,
  trigger TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('queued','running','done','failed','expired')),
  attempts INTEGER NOT NULL DEFAULT 0 CHECK(attempts >= 0),
  max_attempts INTEGER NOT NULL CHECK(max_attempts > 0),
  deadline_ms INTEGER NOT NULL,
  not_before_ms INTEGER NOT NULL,
  reason TEXT,
  alerted_ms INTEGER,
  created_ms INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS lane_job_queued
  ON lane_job(session, lane, idempotency_key) WHERE state='queued';
CREATE INDEX IF NOT EXISTS lane_job_open ON lane_job(state, session, lane);
-- The desk's durable mailbox and record. The controller applies or refuses
-- each pending decision at the top of a pass; the book records the applied
-- switch by this id.
CREATE TABLE IF NOT EXISTS desk_decision(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session TEXT NOT NULL,
  sleeve TEXT NOT NULL CHECK(sleeve IN ('options','cash_intraday','cash_swing')),
  slot TEXT CHECK(slot IN ('open','midday','afternoon')),
  job_id INTEGER REFERENCES lane_job(id),
  turn_id TEXT NOT NULL,
  trigger TEXT NOT NULL,
  menu_sha256 TEXT,
  choice TEXT,
  rationale TEXT NOT NULL,
  expected_outcome TEXT,
  generation INTEGER NOT NULL CHECK(generation >= 0),
  valid_until_ms INTEGER NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('pending','applied','refused')),
  refusal TEXT,
  created_ms INTEGER NOT NULL,
  settled_ms INTEGER,
  incumbent TEXT,
  CHECK((state = 'refused') = (refusal IS NOT NULL)),
  CHECK((state = 'pending') = (settled_ms IS NULL))
);
CREATE INDEX IF NOT EXISTS desk_decision_pending ON desk_decision(state) WHERE state='pending';
-- One version's shadow result on one session: cash sleeves leave `slot`
-- NULL, options name the slot. The nightly scoreboard writes it from a quote
-- replay, a swing dry run or the option evidence replayer. `inconclusive`
-- names why the session cannot grade the version, NULL when it can.
CREATE TABLE IF NOT EXISTS scoreboard(
  version TEXT NOT NULL,
  sleeve TEXT NOT NULL CHECK(sleeve IN ('options','cash_intraday','cash_swing')),
  slot TEXT CHECK(slot IN ('open','midday','afternoon')),
  session TEXT NOT NULL,
  evidence TEXT NOT NULL CHECK(evidence IN ('quote_replay','swing_dry_run','option_evidence')),
  net_pnl TEXT NOT NULL,
  trades INTEGER NOT NULL CHECK(trades >= 0),
  drawdown_bps INTEGER NOT NULL CHECK(drawdown_bps >= 0),
  actions INTEGER NOT NULL CHECK(actions >= 0),
  refusals INTEGER NOT NULL CHECK(refusals >= 0),
  calls INTEGER NOT NULL CHECK(calls >= 0),
  failures INTEGER NOT NULL CHECK(failures >= 0),
  regime_tags TEXT NOT NULL DEFAULT '[]',
  inconclusive TEXT CHECK(inconclusive IS NULL OR length(inconclusive) > 0),
  report_sha256 TEXT,
  recorded_ms INTEGER NOT NULL,
  CHECK((sleeve = 'options') = (slot IS NOT NULL))
);
CREATE UNIQUE INDEX IF NOT EXISTS scoreboard_key
  ON scoreboard(version, sleeve, ifnull(slot,''), session);

CREATE TABLE IF NOT EXISTS desk_basis(
 decision_id INTEGER PRIMARY KEY REFERENCES desk_decision(id),
 incumbent TEXT, at_ms INTEGER NOT NULL, portfolio BLOB NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS desk_grade(
 decision_id INTEGER PRIMARY KEY REFERENCES desk_decision(id),
 session TEXT NOT NULL, verdict TEXT NOT NULL, body TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS desk_grade_session ON desk_grade(session);
-- The desk's nightly record, reported once per graded session: the owner's
-- alert is sent before the row is written, so a cut-off step reports again.
CREATE TABLE IF NOT EXISTS desk_report(
 session TEXT PRIMARY KEY, verdict TEXT NOT NULL, alerted INTEGER NOT NULL, at_ms INTEGER NOT NULL
) STRICT;
-- The continuous shadow book of one swing version: the portfolio it holds
-- after its newest scored session, so the next session continues it instead
-- of re-deriving the holdings from the registration anchor.
CREATE TABLE IF NOT EXISTS swing_shadow(
 version TEXT PRIMARY KEY, session TEXT NOT NULL, state BLOB NOT NULL, updated_ms INTEGER NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS desk_regime(
 session TEXT NOT NULL, tag TEXT NOT NULL, PRIMARY KEY(session,tag)
) STRICT;

CREATE TABLE IF NOT EXISTS scoreboard_pending(
  arena TEXT NOT NULL,
  session TEXT NOT NULL,
  PRIMARY KEY(arena, session)
) STRICT;

CREATE TABLE IF NOT EXISTS campaign(
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  segment TEXT NOT NULL,
  protocol_version INTEGER NOT NULL,
  manifest_digest TEXT NOT NULL,
  development_from TEXT NOT NULL,
  development_to TEXT NOT NULL,
  selection_from TEXT NOT NULL,
  validation_from TEXT, validation_to TEXT,
  holdout_from TEXT, holdout_to TEXT,
  trial_cap INTEGER NOT NULL CHECK(trial_cap > 0),
  finalist_experiment_id INTEGER REFERENCES experiment(id),
  holdout_state TEXT NOT NULL DEFAULT 'unopened' CHECK(holdout_state IN ('unopened','reserved','opened','retired')),
  status TEXT NOT NULL CHECK(status IN ('active','exhausted','closed')),
  created_at_ms INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS campaign_holdout ON campaign(segment, holdout_from, holdout_to)
  WHERE holdout_from IS NOT NULL AND holdout_from > development_to;
CREATE TABLE IF NOT EXISTS idea(
  id INTEGER PRIMARY KEY,
  campaign_id INTEGER REFERENCES campaign(id),
  origin_request_key TEXT UNIQUE,
  family TEXT NOT NULL,
  regime TEXT NOT NULL CHECK(regime IN ('trend','range','unknown')),
  mechanism_key TEXT NOT NULL,
  hypothesis TEXT NOT NULL,
  falsifier TEXT NOT NULL,
  comparator TEXT NOT NULL,
  parent_experiment_id INTEGER REFERENCES experiment(id),
  status TEXT NOT NULL CHECK(status IN ('open','testing','kept','rejected','invalid','exhausted')),
  repairs INTEGER NOT NULL DEFAULT 0,
  created_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idea_family ON idea(campaign_id, family, regime);
CREATE TABLE IF NOT EXISTS experiment(
  id INTEGER PRIMARY KEY,
  campaign_id INTEGER NOT NULL REFERENCES campaign(id),
  idea_id INTEGER NOT NULL REFERENCES idea(id),
  parent_id INTEGER REFERENCES experiment(id),
  stage TEXT NOT NULL CHECK(stage IN ('bars','quote_replay')),
  source_path TEXT NOT NULL,
  source_blob TEXT NOT NULL,
  params_blob TEXT NOT NULL,
  manifest_blob TEXT NOT NULL,
  evaluator_digest TEXT NOT NULL,
  experiment_key TEXT NOT NULL UNIQUE,
  ordinal INTEGER NOT NULL,
  status TEXT NOT NULL CHECK(status IN ('reserved','scored','invalid','failed')),
  score TEXT,
  verdict TEXT CHECK(verdict IN ('keep','reject')),
  reason TEXT,
  report_blob TEXT,
  interpreted INTEGER NOT NULL DEFAULT 0,
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL,
  UNIQUE(campaign_id, ordinal)
);
CREATE TABLE IF NOT EXISTS attempt(
  id INTEGER PRIMARY KEY,
  experiment_id INTEGER NOT NULL REFERENCES experiment(id),
  attempt_no INTEGER NOT NULL,
  idempotency_key TEXT NOT NULL UNIQUE,
  job_id TEXT,
  job_revision INTEGER,
  lease_generation INTEGER NOT NULL,
  deadline_ms INTEGER NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('reserved','running','succeeded','invalid','failed','preempted')),
  failure TEXT,
  usage TEXT,
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL,
  UNIQUE(experiment_id, attempt_no)
);
CREATE TABLE IF NOT EXISTS finding(
  id INTEGER PRIMARY KEY,
  idea_id INTEGER REFERENCES idea(id),
  experiment_id INTEGER REFERENCES experiment(id),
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
CREATE TABLE IF NOT EXISTS cell(
  campaign_id INTEGER NOT NULL REFERENCES campaign(id),
  segment TEXT NOT NULL,
  family TEXT NOT NULL,
  regime TEXT NOT NULL,
  incumbent_experiment_id INTEGER NOT NULL REFERENCES experiment(id),
  PRIMARY KEY(campaign_id, segment, family, regime)
);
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

CREATE TABLE IF NOT EXISTS holdout_report(
  campaign_id INTEGER PRIMARY KEY REFERENCES campaign(id),
  verdict TEXT NOT NULL CHECK(verdict IN ('keep','reject','inconclusive')),
  report_blob TEXT
);

CREATE TABLE IF NOT EXISTS replay_exposure(
  from_day TEXT NOT NULL,
  to_day TEXT NOT NULL,
  PRIMARY KEY(from_day,to_day)
);

CREATE TABLE IF NOT EXISTS quote_draft(
  idea_id INTEGER PRIMARY KEY REFERENCES idea(id),
  source_blob TEXT NOT NULL,
  params_blob TEXT NOT NULL,
  frozen_at_ms INTEGER NOT NULL
);

-- Independent forward evidence for any reviewed library entry, which need not
-- belong to a campaign.
CREATE TABLE IF NOT EXISTS strategy_shadow_window(
  id INTEGER PRIMARY KEY,
  strategy_id TEXT NOT NULL UNIQUE,
  plan TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('running','between_sessions','completed','inconclusive')),
  reason TEXT,
  summary TEXT NOT NULL DEFAULT '{}'
);
CREATE UNIQUE INDEX IF NOT EXISTS strategy_shadow_one_window
  ON strategy_shadow_window((1)) WHERE state IN ('running','between_sessions');
CREATE TABLE IF NOT EXISTS strategy_shadow_session(
  window_id INTEGER NOT NULL REFERENCES strategy_shadow_window(id),
  session TEXT NOT NULL,
  ledger BLOB,
  PRIMARY KEY(window_id, session)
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
-- One row per research night, named by the sealed session that opened it (a
-- weekend folds into Friday's night). Counters only grow; the first blocking
-- reason is kept, later ones never overwrite it.
CREATE TABLE IF NOT EXISTS research_funnel(
  night TEXT PRIMARY KEY,
  plan_state TEXT,
  goal_turns INTEGER NOT NULL DEFAULT 0,
  bar_backtests INTEGER NOT NULL DEFAULT 0,
  quote_replay_backtests INTEGER NOT NULL DEFAULT 0,
  minute_backtests INTEGER NOT NULL DEFAULT 0,
  option_backtests INTEGER NOT NULL DEFAULT 0,
  verdicts INTEGER NOT NULL DEFAULT 0,
  registrations INTEGER NOT NULL DEFAULT 0,
  passed_holdout INTEGER,
  runnable_cash_intraday INTEGER,
  runnable_options INTEGER,
  runnable_cash_swing INTEGER,
  blocking_reason TEXT,
  blocking_at_ms INTEGER,
  alerted_at_ms INTEGER,
  updated_at_ms INTEGER NOT NULL,
  idle_goal_turns INTEGER NOT NULL DEFAULT 0
);
-- The night planner's idea files, one row per file the research lane has
-- reported on. A file with no row is still open.
CREATE TABLE IF NOT EXISTS night_idea(
  night TEXT NOT NULL,
  path TEXT NOT NULL,
  status TEXT NOT NULL CHECK(status IN ('open','promising','exhausted','blocked')),
  note TEXT NOT NULL,
  experiments TEXT NOT NULL,
  updated_at_ms INTEGER NOT NULL,
  PRIMARY KEY(night, path)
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
-- The rung each version reached, derived by code from its scoreboard rows.
-- `at_ms` is when it reached that rung; `updated_ms` when it was last derived.
CREATE TABLE IF NOT EXISTS qualification(
  version TEXT NOT NULL,
  sleeve TEXT NOT NULL CHECK(sleeve IN ('options','cash_intraday','cash_swing')),
  slot TEXT CHECK(slot IN ('open','midday','afternoon')),
  rung TEXT NOT NULL CHECK(rung IN ('candidate','eligible','demoted','retired')),
  reason TEXT NOT NULL,
  clean_sessions INTEGER NOT NULL CHECK(clean_sessions >= 0),
  required_sessions INTEGER NOT NULL CHECK(required_sessions > 0),
  session TEXT,
  at_ms INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL,
  CHECK((sleeve = 'options') = (slot IS NOT NULL))
);
CREATE UNIQUE INDEX IF NOT EXISTS qualification_key
  ON qualification(version, sleeve, ifnull(slot,''));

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
CREATE TABLE IF NOT EXISTS desk_regime(
 session TEXT NOT NULL, tag TEXT NOT NULL, PRIMARY KEY(session,tag)
) STRICT;

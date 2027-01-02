-- The normalized core database. Pure storage: every rule about what a row
-- means lives in the kernel, not here.
--
-- Companions: who a companion is (immutable profile) and where it is present.
CREATE TABLE companions (
    id TEXT PRIMARY KEY,
    revision INTEGER NOT NULL CHECK (revision > 0),
    avatar_sha256 TEXT,
    profile_json TEXT NOT NULL,
    voices_json TEXT NOT NULL,
    presence_client_id TEXT,
    presence_epoch INTEGER NOT NULL DEFAULT 0 CHECK (presence_epoch >= 0),
    dismissed INTEGER NOT NULL DEFAULT 0 CHECK (dismissed IN (0, 1)),
    quiet_until TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
) STRICT;

-- The master log: one row per message ever said, with the speaker's name
-- kept next to the text. `seq` never repeats, so clients can paginate by it.
CREATE TABLE messages (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    speaker_kind TEXT NOT NULL,
    companion_id TEXT,
    speaker_name TEXT NOT NULL,
    turn_id TEXT,
    origin_utterance_id TEXT,
    origin_client_id TEXT,
    input TEXT,
    text TEXT NOT NULL,
    attachments_json TEXT NOT NULL DEFAULT '[]',
    interrupted INTEGER NOT NULL DEFAULT 0 CHECK (interrupted IN (0, 1)),
    client_message_id TEXT,
    internal_tool_json TEXT,
    created_at TEXT NOT NULL
) STRICT;

-- The search index over the master log. Trigram tokenization matches
-- substrings, but needs at least three characters per query.
CREATE VIRTUAL TABLE messages_fts USING fts5(
    message_id UNINDEXED,
    text,
    tokenize = 'trigram'
);

-- One continuous timeline per companion over the master log: which companion
-- has witnessed which message.
CREATE TABLE companion_timeline (
    companion_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    message_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (companion_id, message_id),
    FOREIGN KEY (companion_id) REFERENCES companions (id) ON DELETE CASCADE,
    FOREIGN KEY (message_id) REFERENCES messages (id) ON DELETE CASCADE
) STRICT;
CREATE INDEX companion_timeline_seq ON companion_timeline (companion_id, message_seq);

-- The one sliding summary each companion's history is folded into, and the
-- message it covers up to.
CREATE TABLE companion_summaries (
    companion_id TEXT PRIMARY KEY,
    up_to_message_id TEXT NOT NULL,
    up_to_message_seq INTEGER NOT NULL,
    summary_text TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    FOREIGN KEY (companion_id) REFERENCES companions (id) ON DELETE CASCADE
) STRICT;

-- One dialogue turn of one companion: what caused it, its state, and how it
-- ended. A turn is that companion's own record; it never enters the history
-- API, the search index, or another companion's timeline.
CREATE TABLE turns (
    id TEXT PRIMARY KEY,
    companion_id TEXT NOT NULL,
    cause_kind TEXT NOT NULL,
    cause_label TEXT,
    cause_text TEXT,
    utterance_id TEXT,
    client_id TEXT,
    state TEXT NOT NULL,
    failure_reason TEXT,
    started_at TEXT NOT NULL,
    ended_at TEXT,
    FOREIGN KEY (companion_id) REFERENCES companions (id) ON DELETE CASCADE
) STRICT;
CREATE INDEX turns_companion_started ON turns (companion_id, started_at);

-- The parts a turn sent to the model and got back, in position order, kept
-- for reasoning replay. Like the turn itself, a step is one companion's own
-- record.
CREATE TABLE turn_steps (
    turn_id TEXT NOT NULL,
    position INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('input', 'response', 'tool_result')),
    parts_json TEXT NOT NULL,
    connection_id TEXT,
    model TEXT,
    PRIMARY KEY (turn_id, position),
    FOREIGN KEY (turn_id) REFERENCES turns (id) ON DELETE CASCADE
) STRICT;

-- Parallel work: a session is one goal, a run is one instruction inside it.
CREATE TABLE work_sessions (
    id TEXT PRIMARY KEY,
    companion_id TEXT NOT NULL,
    goal TEXT NOT NULL,
    origin TEXT NOT NULL,
    status TEXT NOT NULL,
    harness_plugin_id TEXT NOT NULL,
    harness_state_json TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
) STRICT;

CREATE TABLE work_runs (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    instruction TEXT NOT NULL,
    status TEXT NOT NULL,
    result_text TEXT,
    checkpoint_json TEXT,
    started_at TEXT NOT NULL,
    finished_at TEXT,
    FOREIGN KEY (session_id) REFERENCES work_sessions (id) ON DELETE CASCADE
) STRICT;
CREATE INDEX work_runs_session ON work_runs (session_id);

-- A confirmation waiting for an answer, with the call frozen as it was when
-- the hooks started.
CREATE TABLE interactions (
    id TEXT PRIMARY KEY,
    companion_id TEXT NOT NULL,
    session_id TEXT,
    run_id TEXT,
    plugin_id TEXT NOT NULL,
    frozen_call_json TEXT NOT NULL,
    request_json TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT
) STRICT;

-- Results and stimuli waiting to be delivered to a companion.
CREATE TABLE inbox (
    id TEXT PRIMARY KEY,
    companion_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    ttl_at TEXT,
    attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    next_attempt_at TEXT,
    created_at TEXT NOT NULL
) STRICT;

-- Per-day model usage counters, summed onto one row per slot and model.
CREATE TABLE model_usage (
    day TEXT NOT NULL,
    slot TEXT NOT NULL,
    companion_id TEXT NOT NULL,
    connection_id TEXT NOT NULL,
    model_id TEXT NOT NULL,
    modality TEXT NOT NULL,
    calls INTEGER NOT NULL DEFAULT 0 CHECK (calls >= 0),
    unknown_calls INTEGER NOT NULL DEFAULT 0 CHECK (unknown_calls >= 0),
    input_tokens INTEGER NOT NULL DEFAULT 0 CHECK (input_tokens >= 0),
    cached_input_tokens INTEGER NOT NULL DEFAULT 0 CHECK (cached_input_tokens >= 0),
    output_tokens INTEGER NOT NULL DEFAULT 0 CHECK (output_tokens >= 0),
    audio_seconds REAL NOT NULL DEFAULT 0 CHECK (audio_seconds >= 0),
    tts_characters INTEGER NOT NULL DEFAULT 0 CHECK (tts_characters >= 0),
    cost_usd REAL,
    cost_is_estimate INTEGER NOT NULL DEFAULT 0 CHECK (cost_is_estimate IN (0, 1)),
    PRIMARY KEY (day, slot, companion_id, connection_id, model_id, modality)
) STRICT;

-- The host-managed key-value storage of each plugin. `data_class` splits
-- conversation-derived data (erased with the history) from settings (kept).
CREATE TABLE plugin_kv (
    plugin_id TEXT NOT NULL,
    key TEXT NOT NULL,
    data_class TEXT NOT NULL,
    value_json TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (plugin_id, key)
) STRICT;

-- Whole values kept as JSON, one row per kind and id, each with the revision
-- an optimistic write must base on.
CREATE TABLE records (
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision > 0),
    body_json TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (kind, id)
) STRICT;

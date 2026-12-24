-- Whole values kept as JSON, one row per kind and id: what a person set up and
-- the small facts the host keeps about devices and plugins.
CREATE TABLE records (
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision > 0),
    body TEXT NOT NULL CHECK (json_valid(body)),
    PRIMARY KEY (kind, id)
) STRICT, WITHOUT ROWID;

-- Settings share one counter, so a deleted and recreated setting never meets an
-- old revision again.
CREATE TABLE settings_revision (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    revision INTEGER NOT NULL
) STRICT;
INSERT INTO settings_revision VALUES (1, 0);

-- The key of a connection: the service it was issued for, and the keychain slot
-- that holds it. A key is never handed to another service.
CREATE TABLE credentials (
    connection_id TEXT PRIMARY KEY,
    service TEXT NOT NULL,
    slot TEXT NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE audit (
    position INTEGER PRIMARY KEY AUTOINCREMENT,
    time INTEGER NOT NULL,
    operation TEXT NOT NULL,
    decision INTEGER NOT NULL,
    source INTEGER NOT NULL
) STRICT;
CREATE INDEX audit_time ON audit(time);

CREATE TABLE device_generation (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    generation INTEGER NOT NULL CHECK (generation >= 0)
) STRICT;
INSERT INTO device_generation VALUES (1, 0);

-- Conversations: one row per message, the one summary each companion's history
-- is folded into, and the memories each turn's prompt carried.
CREATE TABLE conversation_messages (
    companion_id TEXT NOT NULL,
    -- Places count from 1 without gaps, so a client reads the row's own place.
    position INTEGER NOT NULL CHECK (position >= 1),
    id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    role TEXT NOT NULL,
    text TEXT NOT NULL,
    time INTEGER NOT NULL,
    -- The id the client chose for a message it sent, so a resend is taken once.
    message_id TEXT,
    PRIMARY KEY (companion_id, position)
) STRICT, WITHOUT ROWID;
CREATE UNIQUE INDEX conversation_messages_id ON conversation_messages(companion_id, id);
CREATE UNIQUE INDEX conversation_messages_client ON conversation_messages(message_id) WHERE message_id IS NOT NULL;
CREATE INDEX conversation_messages_turn ON conversation_messages(companion_id, turn_id, role);

CREATE TABLE conversation_summaries (
    companion_id TEXT PRIMARY KEY,
    -- The position of the last message the text covers; 0 is no message at all.
    through INTEGER NOT NULL CHECK (through >= 0),
    text TEXT NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE conversation_injections (
    companion_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    memory_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    PRIMARY KEY (companion_id, turn_id, memory_id)
) STRICT, WITHOUT ROWID;

-- Every event a companion must be told about waits here until a turn answers it.
CREATE TABLE inbox (
    position INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,          -- also the id of the turn that answers it
    companion_id TEXT NOT NULL,
    source TEXT NOT NULL,             -- the schedule, run or card it came from
    event TEXT NOT NULL CHECK (json_valid(event)),
    ready_at INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX inbox_ready ON inbox(ready_at);

CREATE TABLE schedules (
    id TEXT PRIMARY KEY,
    companion_id TEXT NOT NULL,
    instruction TEXT NOT NULL,
    cron TEXT,
    zone TEXT NOT NULL,
    due INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE INDEX schedules_due ON schedules(due);

-- Delegated work: a session belongs to one companion and runs its instructions
-- one after another, in the order they were given.
CREATE TABLE work_sessions (
    id TEXT PRIMARY KEY,
    companion_id TEXT NOT NULL
) STRICT, WITHOUT ROWID;
CREATE INDEX work_sessions_companion ON work_sessions(companion_id);

CREATE TABLE work_runs (
    position INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    session_id TEXT NOT NULL REFERENCES work_sessions(id) ON DELETE CASCADE,
    instruction TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('queued', 'running', 'completed', 'stopped', 'failed', 'unknown')),
    report TEXT NOT NULL DEFAULT '',
    started_at INTEGER
) STRICT;
CREATE INDEX work_runs_session ON work_runs(session_id, position);
-- A session never runs two instructions at once.
CREATE UNIQUE INDEX work_runs_running ON work_runs(session_id) WHERE state = 'running';

-- The conversation an external agent keeps for a session, so the next run
-- resumes it while the connection is the one it was opened with.
CREATE TABLE agent_sessions (
    session_id TEXT PRIMARY KEY REFERENCES work_sessions(id) ON DELETE CASCADE,
    connection_id TEXT NOT NULL,
    connection_revision INTEGER NOT NULL,
    agent_session TEXT NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE skills (
    companion_id TEXT NOT NULL,
    name TEXT NOT NULL,
    overview TEXT NOT NULL,
    instructions TEXT NOT NULL,
    PRIMARY KEY (companion_id, name)
) STRICT, WITHOUT ROWID;

-- What a memory says never changes: a correction is a new memory that supersedes
-- it. So its words and its vectors stay true for as long as it exists.
CREATE TABLE memories (
    rowid INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    companion_id TEXT NOT NULL,
    shared INTEGER NOT NULL CHECK (shared IN (0, 1)),
    revision INTEGER NOT NULL,
    text TEXT NOT NULL,
    importance INTEGER NOT NULL CHECK (importance BETWEEN 0 AND 10),
    provenance TEXT NOT NULL,
    superseded_by TEXT,
    updated_at INTEGER NOT NULL,
    last_used INTEGER NOT NULL,
    -- Whether it comes to mind by itself. What was forgotten or corrected is only
    -- found by searching for it.
    recallable INTEGER NOT NULL AS (importance >= 2 AND superseded_by IS NULL)
) STRICT;
CREATE INDEX memories_scope ON memories(companion_id, importance, last_used);
-- Recall and search also read the facts shared with every companion.
CREATE INDEX memories_shared ON memories(shared, importance, last_used);

CREATE VIRTUAL TABLE memory_fts USING fts5(text, content='memories', content_rowid='rowid', tokenize='trigram');
INSERT INTO memory_fts(memory_fts, rank) VALUES ('secure-delete', 1);

CREATE TABLE memory_embeddings (
    space TEXT NOT NULL,
    memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    vector BLOB NOT NULL,
    PRIMARY KEY (space, memory_id)
) STRICT;
CREATE INDEX memory_embeddings_memory ON memory_embeddings(memory_id);

CREATE TRIGGER memories_insert AFTER INSERT ON memories BEGIN
    INSERT INTO memory_fts(rowid, text) VALUES (new.rowid, new.text);
END;
CREATE TRIGGER memories_delete AFTER DELETE ON memories BEGIN
    INSERT INTO memory_fts(memory_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
END;

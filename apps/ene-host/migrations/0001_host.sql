CREATE TABLE records (
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision > 0),
    body TEXT NOT NULL CHECK (json_valid(body)),
    PRIMARY KEY (kind, id)
) STRICT, WITHOUT ROWID;

CREATE TABLE receipts (
    key TEXT PRIMARY KEY,
    fingerprint TEXT,
    response TEXT,
    erased INTEGER NOT NULL DEFAULT 0,
    CHECK (
        (erased = 0 AND fingerprint IS NOT NULL AND response IS NOT NULL AND json_valid(response))
        OR (erased = 1 AND fingerprint IS NULL AND response IS NULL)
    )
) STRICT, WITHOUT ROWID;

CREATE TABLE journal_state (
    companion_id TEXT PRIMARY KEY,
    indexed_bytes INTEGER NOT NULL,
    message_count INTEGER NOT NULL,
    summary_through INTEGER NOT NULL,
    summary_offset INTEGER
) STRICT, WITHOUT ROWID;

CREATE TABLE journal_records (
    companion_id TEXT NOT NULL,
    byte_offset INTEGER NOT NULL,
    position INTEGER,
    turn_id TEXT NOT NULL,
    role TEXT NOT NULL,
    request_key TEXT,
    fingerprint TEXT,
    message_id TEXT,
    PRIMARY KEY (companion_id, byte_offset)
) STRICT, WITHOUT ROWID;
CREATE UNIQUE INDEX journal_position ON journal_records(companion_id, position) WHERE position IS NOT NULL;
CREATE INDEX journal_turn ON journal_records(companion_id, turn_id, role);
CREATE UNIQUE INDEX journal_request_key ON journal_records(request_key) WHERE request_key IS NOT NULL;

CREATE TABLE audit (
    position INTEGER PRIMARY KEY AUTOINCREMENT,
    time INTEGER NOT NULL,
    operation TEXT NOT NULL,
    decision TEXT NOT NULL,
    source TEXT NOT NULL
) STRICT;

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
    last_used INTEGER NOT NULL
) STRICT;

CREATE INDEX memories_scope ON memories(companion_id, importance, last_used);
CREATE INDEX memories_text ON memories(companion_id, text);

CREATE VIRTUAL TABLE memory_fts USING fts5(text, content='memories', content_rowid='rowid', tokenize='trigram');

INSERT INTO memory_fts(memory_fts, rank) VALUES ('secure-delete', 1);

CREATE TRIGGER memories_insert AFTER INSERT ON memories BEGIN
    INSERT INTO memory_fts(rowid, text) VALUES (new.rowid, new.text);
END;
CREATE TRIGGER memories_delete AFTER DELETE ON memories BEGIN
    INSERT INTO memory_fts(memory_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
END;
CREATE TRIGGER memories_update AFTER UPDATE OF text ON memories BEGIN
    INSERT INTO memory_fts(memory_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
    INSERT INTO memory_fts(rowid, text) VALUES (new.rowid, new.text);
END;

CREATE TABLE skills (
    companion_id TEXT NOT NULL,
    name TEXT NOT NULL,
    overview TEXT NOT NULL,
    instructions TEXT NOT NULL,
    PRIMARY KEY (companion_id, name)
) STRICT, WITHOUT ROWID;

CREATE TABLE schedules (
    id TEXT PRIMARY KEY,
    companion_id TEXT NOT NULL,
    instruction TEXT NOT NULL,
    cron TEXT,
    zone TEXT NOT NULL,
    due INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE INDEX schedules_due ON schedules(due);

CREATE TABLE reflection_checkpoints (
    companion_id TEXT PRIMARY KEY,
    through INTEGER NOT NULL,
    summary TEXT NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE credentials (
    connection_id TEXT PRIMARY KEY,
    destination TEXT NOT NULL,
    slot TEXT NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE schedule_deliveries (
    schedule_id TEXT NOT NULL,
    due INTEGER NOT NULL,
    turn_id TEXT NOT NULL UNIQUE,
    ready_at INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    work_started INTEGER NOT NULL DEFAULT 0 CHECK (work_started IN (0, 1)),
    PRIMARY KEY (schedule_id, due),
    FOREIGN KEY (schedule_id) REFERENCES schedules(id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

CREATE INDEX schedule_deliveries_ready ON schedule_deliveries(ready_at);

CREATE TABLE device_generation (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    generation INTEGER NOT NULL CHECK (generation >= 0)
) STRICT;

INSERT INTO device_generation VALUES (1, 0);

CREATE TABLE memory_embeddings (
    space TEXT NOT NULL,
    memory_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    vector BLOB NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (space, memory_id, revision)
) STRICT;

CREATE INDEX idx_memory_embeddings_memory ON memory_embeddings(memory_id);

-- Recreated settings must reject stale revisions.
CREATE TABLE settings_revision (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    revision INTEGER NOT NULL
) STRICT;
INSERT INTO settings_revision VALUES (1, 0);

-- The default width is learned only from requests which leave it unspecified.
CREATE TABLE embedding_dimensions (
    config TEXT PRIMARY KEY NOT NULL,
    dimensions INTEGER NOT NULL CHECK (dimensions BETWEEN 1 AND 8192)
) STRICT;

CREATE TRIGGER memory_embeddings_revision AFTER UPDATE OF revision ON memories
WHEN new.revision <> old.revision BEGIN
    DELETE FROM memory_embeddings WHERE memory_id=old.id AND revision<>new.revision;
END;

CREATE TRIGGER memory_embeddings_delete AFTER DELETE ON memories BEGIN
    DELETE FROM memory_embeddings WHERE memory_id=old.id;
END;

CREATE INDEX work_by_companion ON records(json_extract(body,'$.companionId'),id DESC) WHERE kind='work';

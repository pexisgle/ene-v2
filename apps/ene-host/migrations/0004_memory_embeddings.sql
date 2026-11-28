CREATE TABLE memory_embeddings (
    space TEXT NOT NULL,
    memory_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    vector BLOB NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (space, memory_id, revision)
) STRICT;

CREATE INDEX idx_memory_embeddings_memory ON memory_embeddings(memory_id);

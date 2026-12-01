DELETE FROM memory_embeddings
WHERE NOT EXISTS (
    SELECT 1 FROM memories
    WHERE memories.id = memory_embeddings.memory_id AND memories.revision = memory_embeddings.revision
);

-- The default width is learned only from requests which leave it unspecified.
CREATE TABLE embedding_dimensions (
    config TEXT PRIMARY KEY NOT NULL,
    dimensions INTEGER NOT NULL CHECK (dimensions BETWEEN 1 AND 8192)
) STRICT;

DELETE FROM memory_embeddings WHERE NOT EXISTS (
    SELECT 1 FROM memories WHERE id=memory_id AND memories.revision=memory_embeddings.revision
);

CREATE TRIGGER memory_embeddings_revision AFTER UPDATE OF revision ON memories
WHEN new.revision <> old.revision BEGIN
    DELETE FROM memory_embeddings WHERE memory_id=old.id AND revision<>new.revision;
END;

CREATE TRIGGER memory_embeddings_delete AFTER DELETE ON memories BEGIN
    DELETE FROM memory_embeddings WHERE memory_id=old.id;
END;

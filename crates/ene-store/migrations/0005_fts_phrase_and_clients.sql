-- Column-separated unigram/bigram FTS5 for order-sensitive Japanese phrase
-- matching, plus a normalized `clients` table replacing `records` rows of
-- kind `clients`, `tokens` and `nodes`.
--
-- FTS5 tables are rebuilt automatically on open (`rebuild_message_index_if_needed`
-- and `rebuild_plugin_index_if_needed`).
DROP TABLE IF EXISTS messages_fts;
CREATE VIRTUAL TABLE messages_fts USING fts5(
    message_id UNINDEXED,
    unigrams,
    bigrams,
    tokenize = 'unicode61 remove_diacritics 0'
);

DROP TABLE IF EXISTS plugin_index_fts;
CREATE VIRTUAL TABLE plugin_index_fts USING fts5(
    plugin_id UNINDEXED,
    doc_id UNINDEXED,
    unigrams,
    bigrams,
    tokenize = 'unicode61 remove_diacritics 0'
);

CREATE TABLE clients (
    client_id TEXT PRIMARY KEY,
    token_sha256 TEXT NOT NULL UNIQUE,
    label TEXT NOT NULL,
    roles_json TEXT NOT NULL,
    node_enabled INTEGER NOT NULL DEFAULT 1 CHECK (node_enabled IN (0, 1)),
    node_revision INTEGER NOT NULL DEFAULT 0 CHECK (node_revision >= 0),
    revision INTEGER NOT NULL DEFAULT 1 CHECK (revision > 0),
    paired_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
) STRICT;

-- Migrate any existing paired devices from the legacy `records` kinds.
INSERT OR IGNORE INTO clients (
    client_id, token_sha256, label, roles_json, node_enabled, node_revision,
    revision, paired_at, updated_at
)
SELECT
    c.id,
    json_extract(c.body_json, '$.token_sha256'),
    COALESCE(json_extract(c.body_json, '$.label'), c.id),
    COALESCE(json_extract(c.body_json, '$.roles'), '[]'),
    COALESCE(json_extract(n.body_json, '$.enabled'), 1),
    COALESCE(n.revision, 0),
    c.revision,
    COALESCE(json_extract(c.body_json, '$.paired_at'), c.updated_at),
    c.updated_at
FROM records c
LEFT JOIN records n ON n.kind = 'nodes' AND n.id = c.id
WHERE c.kind = 'clients'
  AND json_valid(c.body_json)
  AND json_extract(c.body_json, '$.token_sha256') IS NOT NULL;

DELETE FROM records WHERE kind IN ('clients', 'tokens', 'nodes');

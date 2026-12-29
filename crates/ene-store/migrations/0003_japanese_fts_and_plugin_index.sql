-- The search indexes and the plugin index, retokenized for Japanese.
--
-- `unicode61` alone keeps a whole run of Japanese in one token, so a one- or
-- two-character query could never match. Both indexes therefore store
-- pre-tokenized text: every CJK character as a unigram, every adjacent pair as
-- a bigram, and each ASCII word lowercased (see `src/japanese.rs`).
DROP TABLE IF EXISTS messages_fts;

CREATE VIRTUAL TABLE messages_fts USING fts5(
    message_id UNINDEXED,
    tokens,
    tokenize = 'unicode61 remove_diacritics 0'
);

-- The namespaced hybrid search index every host plugin shares: the same
-- unigram/bigram tokenization, with each document's embedding kept as packed
-- little-endian `f32` bytes next to the text it came from. `data_class` and
-- `companion_id` let one history erasure take the conversation data of every
-- plugin inside one transaction.
CREATE TABLE plugin_index (
    plugin_id TEXT NOT NULL,
    id TEXT NOT NULL,
    companion_id TEXT,
    data_class TEXT NOT NULL DEFAULT 'conversation',
    text TEXT NOT NULL,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    embedding_blob BLOB,
    embedding_space_id TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (plugin_id, id)
) STRICT;
CREATE INDEX plugin_index_companion ON plugin_index (plugin_id, companion_id);
CREATE INDEX plugin_index_class ON plugin_index (plugin_id, data_class);

CREATE VIRTUAL TABLE plugin_index_fts USING fts5(
    plugin_id UNINDEXED,
    doc_id UNINDEXED,
    tokens,
    tokenize = 'unicode61 remove_diacritics 0'
);

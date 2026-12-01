-- A deleted connection must never reuse a revision that approvals still refer to.
CREATE TABLE connection_revision (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    revision INTEGER NOT NULL
) STRICT;
INSERT INTO connection_revision
SELECT 1, coalesce(max(revision), 0) FROM records WHERE kind = 'connection';

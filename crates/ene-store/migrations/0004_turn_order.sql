-- The message sequence is the only order of a companion's history, so a turn
-- keeps its place by the sequence it comes after instead of by a wall clock.
ALTER TABLE turns ADD COLUMN message_id TEXT;
ALTER TABLE turns ADD COLUMN after_seq INTEGER NOT NULL DEFAULT 0;
ALTER TABLE turns ADD COLUMN local_only INTEGER NOT NULL DEFAULT 0
    CHECK (local_only IN (0, 1));

-- Old steps carry image bytes and do not say whether they were local only, so
-- they are not replayed; the conversation itself stays in `messages`.
DELETE FROM turn_steps;

-- A queued stimulus used to keep the bytes of its images beside it; the bytes
-- only ever travel as a blob id, so the row keeps the stimulus alone.
UPDATE inbox
   SET payload_json = json_extract(payload_json, '$[0]')
 WHERE kind = 'stimulus'
   AND json_valid(payload_json)
   AND json_type(payload_json, '$[0]') = 'object';

DROP INDEX turns_companion_started;
CREATE INDEX turns_companion_after_seq ON turns (companion_id, after_seq);

-- Every event a companion must be told about waits here until a turn answers
-- it, so an interruption, a failed model or a restart leaves it waiting
-- instead of losing it. A schedule's pending deliveries move over as they are,
-- keeping the turn id that answers them, the attempt count and the wait.
--
-- A once-only schedule was carried by its delivery, and now by its entry, so
-- the schedule itself goes. A cron schedule keeps its next due time.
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

INSERT INTO inbox (id, companion_id, source, event, ready_at, attempts)
SELECT d.turn_id,
       s.companion_id,
       s.id,
       json_object('kind', 'schedule_due', 'instruction', s.instruction),
       d.ready_at,
       d.attempts
FROM schedule_deliveries d
JOIN schedules s ON s.id = d.schedule_id
WHERE d.work_started = 0
ORDER BY d.ready_at, d.due;

DELETE FROM schedules
WHERE cron IS NULL
  AND EXISTS (SELECT 1 FROM schedule_deliveries d WHERE d.schedule_id = schedules.id);

DROP TABLE schedule_deliveries;

ALTER TABLE schedule_deliveries ADD COLUMN work_started INTEGER NOT NULL DEFAULT 0 CHECK(work_started IN (0,1));

UPDATE schedule_deliveries AS d SET work_started=1 WHERE EXISTS (
    SELECT 1 FROM receipts r
    JOIN records w ON w.kind='work' AND w.id=json_extract(r.response,'$.sessionId')
    JOIN schedules s ON s.id=d.schedule_id AND s.companion_id=json_extract(w.body,'$.companionId')
    JOIN json_each(w.body,'$.runs') run ON json_extract(run.value,'$.id')=json_extract(r.response,'$.id')
    WHERE r.key='schedule-work:' || d.turn_id AND r.erased=0
);

CREATE INDEX work_by_companion ON records(json_extract(body,'$.companionId'),id DESC) WHERE kind='work';

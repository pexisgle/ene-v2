-- Drops the tables of the work engine that is not built, and the companion
-- voices column no code reads any more. The inbox stays: a companion's loop
-- still delivers from it.
DROP TABLE work_runs;
DROP TABLE work_sessions;
DROP TABLE interactions;
ALTER TABLE companions DROP COLUMN voices_json;

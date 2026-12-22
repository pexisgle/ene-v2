-- Grants are the person's decisions now, by grant key, instead of the list they
-- resolved to at the time: a capability declared after the person changed
-- something keeps the default it was meant to have.
--
-- Every key a saved list held was a switch the person turned on, so it becomes a
-- decision of true; the eyes were renamed with the sense they now declare.
--
-- Every grant key the device is known to have declared, and the list does not
-- hold, becomes a decision of false: the person may have switched it off, and an
-- update must not switch it back on. The record of what a device declared kept
-- no group, so a key is derived the way the host that wrote it read one: the
-- group a plugin gives its tools — `plugin.<id>.<tool>` belongs to
-- `plugin.<id>` — or else the capability's own name.
--
-- The keys are distinct because json_patch changes only the first of two equal
-- ones, and a plugin declares one group many times.
UPDATE records
SET body = json_patch(
    (
        SELECT json_group_object(key, json('false'))
        FROM (
            SELECT DISTINCT CASE
                WHEN name = 'eye.watch' THEN 'eye.sense'
                WHEN name LIKE 'plugin.%.%'
                THEN substr(name, 1, 6 + instr(substr(name, 8), '.'))
                ELSE name
            END AS key
            FROM (
                SELECT json_extract(declared.value, '$[0]') AS name
                FROM records AS kept, json_each(kept.body) AS declared
                WHERE kept.kind = 'device_declared' AND kept.id = records.id
            )
        )
    ),
    (
        SELECT json_group_object(
            CASE WHEN value = 'eye.watch' THEN 'eye.sense' ELSE value END,
            json('true')
        )
        FROM json_each(records.body, '$.names')
    )
)
WHERE kind = 'device_grant'
  AND json_type(body, '$.names') = 'array';

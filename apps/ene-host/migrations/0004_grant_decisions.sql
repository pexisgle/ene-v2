-- Grants are the person's decisions now, by grant key, instead of the list they
-- resolved to at the time: a capability declared after the person changed
-- something keeps the default it was meant to have.
--
-- Every name a saved list held was a switch the person turned on, so it becomes
-- a decision of true; the eyes were renamed with the sense they now declare.
UPDATE records
SET body = (
    SELECT json('{' || coalesce(group_concat(json_quote(name) || ':true', ','), '') || '}')
    FROM (
        SELECT CASE WHEN value = 'eye.watch' THEN 'eye.sense' ELSE value END AS name
        FROM json_each(json_extract(records.body, '$.names'))
    )
)
WHERE kind = 'device_grant'
  AND json_type(body, '$.names') = 'array';

-- Every name the removed managed list decided by default is recorded as false
-- where the saved list did not hold it, because the person had switched it off
-- and an update must not switch it on again. A name the list did hold keeps its
-- true, which json_patch leaves the record's own value in place of.
UPDATE records
SET body = json_patch(
    '{"body.motion":false,"body.expression":false,"body.look_at":false,'
    || '"body.perch":false,"eye.sense":false,"work.read":false,"work.grep":false,'
    || '"work.find":false,"work.ls":false,"work.write":false,"work.edit":false}',
    body
)
WHERE kind = 'device_grant';

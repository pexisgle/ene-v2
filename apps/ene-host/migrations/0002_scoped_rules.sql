-- A saved allow rule named only an operation, which allowed it for every
-- receiver and every argument. Rules now name their receiver, so those are
-- dropped; ask and deny rules stay and keep covering every receiver.
DELETE FROM records
WHERE kind = 'rule'
  AND json_extract(body, '$.effect') IN (1, 'RULE_EFFECT_ALLOW');

-- Web search is a bundled plugin now, and a connection of the removed kind no
-- longer reads back, which would keep the host from starting.
DELETE FROM records
WHERE kind = 'connection' AND json_extract(body, '$.kind') = 'PROVIDER_KIND_SEARCH';

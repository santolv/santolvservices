-- Office documents carry pictures: one accepted update may hold an inserted image and the seed of
-- a document holds all of them. Raise the stored limits to the protocol's (16 MiB per update,
-- 64 MiB per document); the server enforces the same bounds before writing.
ALTER TABLE collaboration.updates DROP CONSTRAINT IF EXISTS updates_payload_check;
ALTER TABLE collaboration.updates
    ADD CONSTRAINT updates_payload_check CHECK (octet_length(payload) BETWEEN 1 AND 16777216);
ALTER TABLE collaboration.snapshots DROP CONSTRAINT IF EXISTS snapshots_state_check;
ALTER TABLE collaboration.snapshots
    ADD CONSTRAINT snapshots_state_check CHECK (octet_length(state) <= 67108864);

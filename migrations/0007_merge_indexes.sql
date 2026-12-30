-- Deleting a memory probes both foreign keys, even when it was never merged.
CREATE INDEX merges_source ON merges(source);
CREATE INDEX merges_target ON merges(target);

-- Dirty FIFO includes imports and both endpoints of graph changes. Collapse
-- repeated writes without moving a hot memory to the back of the queue.
CREATE TABLE maintenance_dirty (
    seq INTEGER PRIMARY KEY,
    memory_id TEXT NOT NULL UNIQUE REFERENCES memories(id) ON DELETE CASCADE
) STRICT;

-- At most one suggestion per anchor. A changed anchor is invalidated on
-- write. Check the neighbor's versions lazily to avoid fan-out on updates.
CREATE TABLE maintenance_queue (
    memory_id TEXT PRIMARY KEY REFERENCES memories(id) ON DELETE CASCADE,
    project_id TEXT,
    other_id TEXT REFERENCES memories(id) ON DELETE CASCADE,
    other_revision INTEGER,
    other_graph INTEGER,
    reason TEXT NOT NULL,
    available_at INTEGER NOT NULL
) STRICT;
CREATE INDEX maintenance_ready ON maintenance_queue(project_id,available_at,memory_id);
CREATE INDEX maintenance_neighbor ON maintenance_queue(other_id);
CREATE INDEX maintenance_conflicts ON relations(source,target) WHERE relation='contradicts';
CREATE INDEX maintenance_backlinks ON relations(target,source) WHERE relation='contradicts';
-- Reversal requires immutable provenance for both the current target
-- revision and the exact directed edge. Neither probe scans activity.
CREATE INDEX maintenance_status_events ON activity(resource_id,revision)
    WHERE operation='memories.supersession';
CREATE INDEX maintenance_edge_events ON activity(resource_id,json_extract(details,'$.target'),seq DESC)
    WHERE operation IN ('relations.create','relations.delete')
      AND json_extract(details,'$.relation')='supersedes';

CREATE TRIGGER maintenance_insert AFTER INSERT ON memories
BEGIN
    INSERT INTO maintenance_dirty(memory_id) VALUES(NEW.id) ON CONFLICT DO NOTHING;
END;
CREATE TRIGGER maintenance_change AFTER UPDATE OF revision,graph_version ON memories
BEGIN
    DELETE FROM maintenance_queue WHERE memory_id=NEW.id;
    DELETE FROM maintenance_locks WHERE memory_id=NEW.id AND review_id IS NULL;
    INSERT INTO maintenance_dirty(memory_id) VALUES(NEW.id) ON CONFLICT DO NOTHING;
END;

-- The sweep cursor is independent of dirty traffic. NULL means a completed
-- sweep, '' starts the next pass. Times are UTC Unix seconds.
CREATE TABLE maintenance_schedule (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    incremental INTEGER NOT NULL DEFAULT 0,
    daily INTEGER NOT NULL DEFAULT 0,
    weekly INTEGER NOT NULL DEFAULT 0,
    cursor TEXT,
    end_id TEXT,
    backlog INTEGER NOT NULL DEFAULT 0
) STRICT;
INSERT INTO maintenance_schedule(singleton) VALUES(1);

-- No memory text or decisions. A replay rehydrates the original assignment
-- only while all versions and the original lease remain current.
CREATE TABLE maintenance_reviews (
    review_id TEXT PRIMARY KEY,
    actor TEXT NOT NULL,
    claim_hash BLOB NOT NULL,
    expires_at INTEGER NOT NULL,
    assignments TEXT NOT NULL CHECK(json_type(assignments)='array'),
    resolve_hash BLOB,
    applied INTEGER
) STRICT;
CREATE INDEX maintenance_expiry ON maintenance_reviews(expires_at);

-- Global per memory, even across sessions authenticating as the same actor.
-- A NULL review_id represents a skip cooldown.
CREATE TABLE maintenance_locks (
    memory_id TEXT PRIMARY KEY REFERENCES memories(id) ON DELETE CASCADE,
    review_id TEXT,
    until_at INTEGER NOT NULL
) STRICT;
CREATE INDEX maintenance_unlock ON maintenance_locks(until_at);

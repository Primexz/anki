-- The local consistency queue remains independent of provider availability.
-- SQLite serializes writers, so applying is only visible inside the resolver's
-- transaction and rolls back with it. Graph triggers can fire for third parties
-- during a merge, even when their updated_by did not change.
CREATE TABLE background_state (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    paused INTEGER NOT NULL DEFAULT 0,
    applying INTEGER NOT NULL DEFAULT 0,
    turn INTEGER NOT NULL DEFAULT 0,
    generation INTEGER NOT NULL DEFAULT 0,
    last_success INTEGER,
    links_created INTEGER NOT NULL DEFAULT 0,
    updated INTEGER NOT NULL DEFAULT 0,
    merged INTEGER NOT NULL DEFAULT 0,
    archived INTEGER NOT NULL DEFAULT 0
) STRICT;
INSERT INTO background_state(singleton) VALUES(1);
ALTER TABLE maintenance_schedule ADD COLUMN cluster_pass INTEGER NOT NULL DEFAULT 0;

CREATE VIEW background_eligible AS
    SELECT id,project_id,revision,graph_version,updated_at FROM memories m
    WHERE status='active' AND importance!='pinned'
      AND (project_id IS NOT NULL OR kind='preference')
      AND NOT EXISTS(SELECT 1 FROM redirects WHERE source=m.id);

-- One ticket per memory. A NULL due time means this exact revision and graph
-- were reviewed. No prompt, provider reply or memory body is persisted.
CREATE TABLE background_jobs (
    memory_id TEXT PRIMARY KEY REFERENCES memories(id) ON DELETE CASCADE,
    project_id TEXT,
    pending_at INTEGER,
    due_at INTEGER,
    fresh INTEGER NOT NULL DEFAULT 0,
    hint_group TEXT,
    generation INTEGER NOT NULL DEFAULT 0,
    changed_at INTEGER NOT NULL DEFAULT (unixepoch()),
    reviewed_at INTEGER,
    reviewed_revision INTEGER,
    reviewed_graph INTEGER,
    CHECK ((pending_at IS NULL) = (due_at IS NULL))
) STRICT;
CREATE INDEX background_ready ON background_jobs(fresh,due_at,memory_id) WHERE due_at IS NOT NULL;
CREATE INDEX background_scope_ready ON background_jobs(project_id,fresh,due_at,memory_id)
    WHERE due_at IS NOT NULL;
CREATE INDEX background_symbols ON memory_references(symbol,memory_id) WHERE symbol IS NOT NULL;
CREATE INDEX background_edges ON activity(
    resource_id,json_extract(details,'$.target'),json_extract(details,'$.relation'),seq DESC
) WHERE operation IN ('relations.create','relations.delete');
CREATE INDEX background_restores ON activity(resource_id,revision)
    WHERE operation IN ('memories.restore','memories.supersession');
CREATE INDEX background_hints ON background_jobs(hint_group) WHERE hint_group IS NOT NULL;

-- Share the existing global per-memory locks with any outstanding legacy
-- claims. Receipts contain version tuples and numeric outcome counts only.
CREATE INDEX maintenance_lock_owner ON maintenance_locks(review_id);
CREATE TABLE background_reviews (
    review_id TEXT PRIMARY KEY,
    anchor TEXT NOT NULL,
    project_id TEXT,
    generation INTEGER NOT NULL,
    versions TEXT NOT NULL CHECK(json_type(versions)='array'),
    expires_at INTEGER NOT NULL,
    proposal_hash BLOB,
    receipt TEXT CHECK(json_type(receipt)='object')
) STRICT;
CREATE INDEX background_expiry ON background_reviews(expires_at);
CREATE INDEX background_inflight ON background_reviews(project_id,expires_at) WHERE receipt IS NULL;

INSERT INTO background_jobs(memory_id,project_id,pending_at,due_at)
    SELECT id,project_id,unixepoch(),unixepoch() FROM background_eligible;

-- Snapshot the counter before discovery. Check only the returned IDs against
-- that watermark, so unrelated writes cannot invalidate a cluster. SQLite
-- serializes writers and rolls the sequence back with a rejected proposal.
CREATE TRIGGER background_new_ticket AFTER INSERT ON background_jobs
BEGIN
    UPDATE background_state SET generation=generation+1;
    UPDATE background_jobs SET generation=(SELECT generation FROM background_state)
        WHERE memory_id=NEW.memory_id;
END;
CREATE TRIGGER background_reschedule AFTER UPDATE OF due_at,hint_group ON background_jobs
BEGIN
    UPDATE background_state SET generation=generation+1;
    UPDATE background_jobs SET generation=(SELECT generation FROM background_state)
        WHERE memory_id=NEW.memory_id;
END;

CREATE TRIGGER background_insert AFTER INSERT ON memories
BEGIN
    INSERT INTO background_jobs(memory_id,project_id,pending_at,due_at,fresh)
        SELECT id,project_id,unixepoch(),unixepoch()+30,1 FROM background_eligible WHERE id=NEW.id;
END;

CREATE TRIGGER background_change AFTER UPDATE OF revision,graph_version ON memories
WHEN NEW.revision!=OLD.revision OR NEW.graph_version!=OLD.graph_version
BEGIN
    DELETE FROM background_jobs WHERE memory_id=NEW.id
        AND NOT EXISTS(SELECT 1 FROM background_eligible WHERE id=NEW.id);
    INSERT INTO background_jobs(memory_id,project_id,pending_at,due_at,fresh)
        SELECT id,project_id,unixepoch(),unixepoch()+30,1 FROM background_eligible
        WHERE id=NEW.id AND (SELECT applying FROM background_state)=0
        ON CONFLICT(memory_id) DO UPDATE SET
            project_id=excluded.project_id,changed_at=excluded.changed_at,
            pending_at=coalesce(pending_at,excluded.pending_at),
            due_at=min(coalesce(due_at,excluded.due_at),excluded.due_at),
            fresh=1,hint_group=CASE WHEN project_id IS excluded.project_id THEN hint_group END;
    UPDATE background_jobs SET reviewed_revision=NEW.revision,reviewed_graph=NEW.graph_version
        WHERE memory_id=NEW.id AND due_at IS NULL AND (SELECT applying FROM background_state)=1;
END;

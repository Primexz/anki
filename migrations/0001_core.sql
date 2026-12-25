CREATE TABLE projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE COLLATE NOCASE,
    created_at TEXT NOT NULL,
    created_by TEXT NOT NULL
) STRICT;

CREATE TABLE memories (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    summary TEXT NOT NULL,
    content TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('fact','decision','preference','procedure','lesson','note','constraint')),
    project_id TEXT REFERENCES projects(id),
    tags TEXT NOT NULL CHECK (json_type(tags)='array'),
    "references" TEXT NOT NULL CHECK (json_type("references")='array'),
    importance TEXT NOT NULL CHECK (importance IN ('normal','high','pinned')),
    status TEXT NOT NULL CHECK (status IN ('active','archived','superseded')),
    revision INTEGER NOT NULL CHECK (revision > 0),
    created_at TEXT NOT NULL,
    created_by TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    graph_version INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX memories_scope ON memories(project_id,status,id);
CREATE INDEX memories_status ON memories(status,id);
CREATE INDEX memories_stale ON memories(status,updated_at);

CREATE TABLE memory_tags (
    memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    tag TEXT NOT NULL,
    PRIMARY KEY (memory_id,tag)
) STRICT;
CREATE INDEX tags_lookup ON memory_tags(tag,memory_id);
CREATE TABLE memory_references (
    memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    ordinal INTEGER NOT NULL,
    path TEXT NOT NULL,
    symbol TEXT,
    branch TEXT,
    "commit" TEXT,
    hash TEXT,
    PRIMARY KEY (memory_id,ordinal)
) STRICT;
CREATE INDEX refs_path ON memory_references(path,memory_id);
CREATE TABLE memory_sections (
    memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    ordinal INTEGER NOT NULL,
    heading TEXT NOT NULL,
    level INTEGER NOT NULL,
    start_byte INTEGER NOT NULL,
    end_byte INTEGER NOT NULL,
    PRIMARY KEY (memory_id,ordinal)
) STRICT;
CREATE TABLE memory_revisions (
    memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    snapshot TEXT NOT NULL CHECK (json_valid(snapshot)),
    PRIMARY KEY (memory_id,revision)
) STRICT;
CREATE TRIGGER revision_immutable BEFORE UPDATE ON memory_revisions
BEGIN SELECT RAISE(ABORT,'immutable revision'); END;
CREATE TRIGGER revision_retained BEFORE DELETE ON memory_revisions
WHEN EXISTS(SELECT 1 FROM memories WHERE id=OLD.memory_id)
BEGIN SELECT RAISE(ABORT,'cannot delete a revision'); END;

CREATE TABLE relations (
    source TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    target TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    relation TEXT NOT NULL CHECK (relation IN ('related_to','depends_on','references','supersedes','contradicts','derived_from')),
    CHECK (source <> target),
    PRIMARY KEY (source,target,relation)
) STRICT;
CREATE INDEX backlinks ON relations(target,source,relation);
-- Detect even a delete/recreate of identical edges before undo.
CREATE TRIGGER relation_insert AFTER INSERT ON relations
BEGIN
    UPDATE memories SET graph_version=graph_version+1 WHERE id IN (NEW.source,NEW.target);
END;
CREATE TRIGGER relation_delete AFTER DELETE ON relations
BEGIN
    UPDATE memories SET graph_version=graph_version+1 WHERE id IN (OLD.source,OLD.target);
END;

CREATE TABLE merges (
    id TEXT PRIMARY KEY,
    source TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    target TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    source_revision INTEGER NOT NULL,
    target_revision INTEGER NOT NULL,
    source_graph INTEGER NOT NULL,
    target_graph INTEGER NOT NULL,
    edges TEXT NOT NULL CHECK(json_valid(edges)),
    undone INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE TABLE redirects (
    source TEXT PRIMARY KEY REFERENCES memories(id) ON DELETE CASCADE,
    target TEXT NOT NULL REFERENCES memories(id) ON DELETE RESTRICT,
    merge_id TEXT NOT NULL UNIQUE REFERENCES merges(id) ON DELETE CASCADE,
    CHECK (source <> target)
) STRICT;
CREATE INDEX redirect_target ON redirects(target);

-- Never retain memory text in activity or in the retry table.
CREATE TABLE activity (
    seq INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    actor TEXT NOT NULL,
    operation TEXT NOT NULL,
    resource_id TEXT NOT NULL,
    revision INTEGER,
    created_at TEXT NOT NULL,
    details TEXT NOT NULL CHECK(json_valid(details))
) STRICT;
CREATE TRIGGER activity_immutable BEFORE UPDATE ON activity
BEGIN SELECT RAISE(ABORT,'immutable activity'); END;
CREATE TRIGGER activity_retained BEFORE DELETE ON activity
BEGIN SELECT RAISE(ABORT,'immutable activity'); END;
CREATE TABLE idempotency (
    actor TEXT NOT NULL,
    key TEXT NOT NULL,
    fingerprint BLOB NOT NULL,
    resource_id TEXT NOT NULL,
    PRIMARY KEY (actor,key)
) STRICT;

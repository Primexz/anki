CREATE TABLE IF NOT EXISTS embedding_config (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    model TEXT NOT NULL,
    generation INTEGER NOT NULL,
    enabled INTEGER NOT NULL CHECK(enabled IN (0,1))
) STRICT;
CREATE TABLE IF NOT EXISTS embedding_jobs (
    section_id INTEGER PRIMARY KEY REFERENCES search_sections(section_id) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    model TEXT NOT NULL,
    generation INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    ready_at INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX IF NOT EXISTS embedding_ready ON embedding_jobs(ready_at,section_id);
CREATE TABLE IF NOT EXISTS embedding_vectors (
    section_id INTEGER PRIMARY KEY REFERENCES search_sections(section_id) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    model TEXT NOT NULL,
    generation INTEGER NOT NULL,
    vector BLOB NOT NULL CHECK(length(vector)=1536)
) STRICT;

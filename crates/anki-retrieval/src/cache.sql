-- The token is read in the same snapshot as the lexical candidates. Random
-- tokens also distinguish databases and writers branching from a backup.
CREATE TABLE IF NOT EXISTS search_vector_epoch (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    token BLOB NOT NULL
) STRICT;
INSERT OR IGNORE INTO search_vector_epoch VALUES(1,randomblob(16));
CREATE TRIGGER IF NOT EXISTS search_vector_insert AFTER INSERT ON embedding_vectors
BEGIN UPDATE search_vector_epoch SET token=randomblob(16); END;
CREATE TRIGGER IF NOT EXISTS search_vector_update AFTER UPDATE ON embedding_vectors
BEGIN UPDATE search_vector_epoch SET token=randomblob(16); END;
CREATE TRIGGER IF NOT EXISTS search_vector_delete AFTER DELETE ON embedding_vectors
BEGIN UPDATE search_vector_epoch SET token=randomblob(16); END;
-- Section replacement, purge and reindex delete the corresponding vectors
-- via foreign keys. Cover in-place changes to scope and revision as well.
CREATE TRIGGER IF NOT EXISTS search_vector_memory AFTER UPDATE OF revision,status,project_id,kind,importance ON memories
BEGIN UPDATE search_vector_epoch SET token=randomblob(16); END;
CREATE TRIGGER IF NOT EXISTS search_vector_section AFTER UPDATE ON search_sections
BEGIN UPDATE search_vector_epoch SET token=randomblob(16); END;
-- Check the cache capacity without walking the vector BLOB pages.
CREATE INDEX IF NOT EXISTS search_vector_generation ON embedding_vectors(generation);

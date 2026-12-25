CREATE TABLE IF NOT EXISTS search_sections (
    section_id INTEGER PRIMARY KEY AUTOINCREMENT,
    memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    ordinal INTEGER NOT NULL,
    title TEXT NOT NULL,
    summary TEXT NOT NULL,
    tags TEXT NOT NULL,
    sources TEXT NOT NULL,
    body TEXT NOT NULL,
    UNIQUE(memory_id,ordinal)
) STRICT;

-- Startup compares only the active revision and the indexed metadata row.
CREATE INDEX IF NOT EXISTS search_active_revision ON memories(id,revision)
    WHERE status='active';
CREATE INDEX IF NOT EXISTS search_head_revision ON search_sections(memory_id,revision)
    WHERE ordinal=0;

CREATE VIRTUAL TABLE IF NOT EXISTS search_fts USING fts5(
    title, summary, tags, sources, body,
    content='search_sections', content_rowid='section_id',
    tokenize='unicode61 remove_diacritics 2'
);
CREATE TRIGGER IF NOT EXISTS search_add AFTER INSERT ON search_sections BEGIN
    INSERT INTO search_fts(rowid,title,summary,tags,sources,body)
    VALUES(new.section_id,new.title,new.summary,new.tags,new.sources,new.body);
END;
CREATE TRIGGER IF NOT EXISTS search_del AFTER DELETE ON search_sections BEGIN
    INSERT INTO search_fts(search_fts,rowid,title,summary,tags,sources,body)
    VALUES('delete',old.section_id,old.title,old.summary,old.tags,old.sources,old.body);
END;

CREATE TABLE IF NOT EXISTS search_identifiers (
    term TEXT NOT NULL,
    section_id INTEGER NOT NULL REFERENCES search_sections(section_id) ON DELETE CASCADE,
    PRIMARY KEY(term,section_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS search_identifier_section ON search_identifiers(section_id);

CREATE INDEX IF NOT EXISTS search_recall ON memories(
    status,CASE importance WHEN 'pinned' THEN 0 WHEN 'high' THEN 1 ELSE 2 END,id DESC
);
CREATE INDEX IF NOT EXISTS search_startup ON memories(
    status,CASE importance WHEN 'pinned' THEN 0 WHEN 'high' THEN 1 ELSE 2 END,id DESC
) WHERE importance IN ('pinned','high');
CREATE INDEX IF NOT EXISTS search_symbol ON memory_references(symbol,memory_id);
CREATE INDEX IF NOT EXISTS search_branch ON memory_references(branch,memory_id);
CREATE INDEX IF NOT EXISTS search_title ON memories(
    title COLLATE NOCASE,status,CASE importance WHEN 'pinned' THEN 0 WHEN 'high' THEN 1 ELSE 2 END,id DESC
);
CREATE INDEX IF NOT EXISTS search_kind ON memories(kind,status,project_id,id);

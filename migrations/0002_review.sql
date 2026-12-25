-- Derived columns travel with the canonical row during staged imports.
-- NULL marks legacy rows awaiting the restart-safe application backfill.
ALTER TABLE memories ADD COLUMN content_fingerprint BLOB CHECK(length(content_fingerprint)=32);
ALTER TABLE memories ADD COLUMN review_title TEXT;
ALTER TABLE memories ADD COLUMN review_terms BLOB CHECK(length(review_terms)<=1024 AND length(review_terms)%8=0);

CREATE INDEX review_fingerprints ON memories(project_id,content_fingerprint,id) WHERE status='active';
CREATE INDEX review_titles ON memories(project_id,review_title,id) WHERE status='active';
CREATE INDEX review_pending ON memories(id)
    WHERE content_fingerprint IS NULL OR review_title IS NULL OR review_terms IS NULL;

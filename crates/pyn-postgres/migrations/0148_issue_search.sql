-- lock-ok: rewrites only the issue tables, which no release before this one reads or writes
-- The words of issues and comments for search (pyn#2932); punctuation splits words, the title weighs most.
ALTER TABLE issues ADD COLUMN search tsvector GENERATED ALWAYS AS (
    setweight(to_tsvector('simple', regexp_replace(title, '[[:punct:]]+', ' ', 'g')), 'A') ||
    setweight(to_tsvector('simple', regexp_replace(body, '[[:punct:]]+', ' ', 'g')), 'B')
) STORED;
ALTER TABLE issue_comments ADD COLUMN search tsvector GENERATED ALWAYS AS (
    setweight(to_tsvector('simple', regexp_replace(body, '[[:punct:]]+', ' ', 'g')), 'C')
) STORED;

-- no-transaction
-- Name-reservation checks look an author up by lower case.
CREATE INDEX CONCURRENTLY IF NOT EXISTS revisions_author_lower_idx ON revisions (lower(author));

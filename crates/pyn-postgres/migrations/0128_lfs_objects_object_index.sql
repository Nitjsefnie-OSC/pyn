-- no-transaction
CREATE INDEX CONCURRENTLY IF NOT EXISTS lfs_objects_object_idx ON lfs_objects (repo, object);

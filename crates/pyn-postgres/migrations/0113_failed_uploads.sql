-- Bytes that failed, lapsed or cancelled uploads stored and left for cleanup (decision #2450). They count against the
-- owner's, the resource owner's and the repository's storage until cleanup reclaims them (#2489).
CREATE TABLE failed_uploads (
    id         bigserial   PRIMARY KEY,
    repo       text        NOT NULL,
    bytes      bigint      NOT NULL CHECK (bytes > 0),
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX failed_uploads_repo ON failed_uploads (repo);

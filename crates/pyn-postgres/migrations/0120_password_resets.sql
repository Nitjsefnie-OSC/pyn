-- One open password-reset link per account; only the hash of its token is kept.
CREATE TABLE password_resets (
    user_id     text        PRIMARY KEY REFERENCES users (id) ON UPDATE CASCADE ON DELETE CASCADE,
    token_hash  text        NOT NULL UNIQUE,
    email       text        NOT NULL,
    expires_at  timestamptz NOT NULL,
    hash_scheme text        NOT NULL DEFAULT 'sha256'
);
CREATE INDEX password_resets_expires_at_idx ON password_resets (expires_at);

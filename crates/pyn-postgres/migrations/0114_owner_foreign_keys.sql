-- lock-ok: deletes only lock rows whose owner has no account, which the new key would refuse; the table holds live locks only
-- A repository and a lock name their owner account, so a rename carries them with it and no name is left to claim.
DELETE FROM locks l WHERE NOT EXISTS (SELECT 1 FROM users u WHERE u.id = l.owner);
ALTER TABLE locks
    ADD CONSTRAINT locks_owner_fk FOREIGN KEY (owner) REFERENCES users (id) ON UPDATE CASCADE ON DELETE CASCADE NOT VALID;
ALTER TABLE locks VALIDATE CONSTRAINT locks_owner_fk;
ALTER TABLE repositories
    ADD CONSTRAINT repositories_owner_fk FOREIGN KEY (owner) REFERENCES users (id) ON UPDATE CASCADE NOT VALID;
-- Repositories are never deleted here: with orphans the key stays NOT VALID, which still checks new rows.
DO $$
DECLARE orphans bigint;
BEGIN
    SELECT count(*) INTO orphans FROM repositories r WHERE NOT EXISTS (SELECT 1 FROM users u WHERE u.id = r.owner);
    IF orphans = 0 THEN
        ALTER TABLE repositories VALIDATE CONSTRAINT repositories_owner_fk;
    ELSE
        RAISE NOTICE 'repositories_owner_fk left NOT VALID: % repositories name an owner with no account (see docs/deployment)', orphans;
    END IF;
END $$;

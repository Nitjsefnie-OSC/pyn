-- Revision numbers start above `floor`. The marker names the table, database and cluster it was written in, so a copy of
-- the database (a restore or a template copy) is noticed and the floor raised before a number is given out again.
CREATE TABLE number_floor (
    singleton         boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    table_oid         oid     NOT NULL,
    database_oid      oid     NOT NULL,
    system_identifier bigint  NOT NULL,
    floor             bigint  NOT NULL
);
INSERT INTO number_floor (table_oid, database_oid, system_identifier, floor)
SELECT to_regclass('number_floor')::oid, d.oid, c.system_identifier, 0
    FROM pg_control_system() c, pg_database d WHERE d.datname = current_database();

-- Where the run that fills unknown sizes continues after a start that stopped on a failing store.
CREATE TABLE object_size_scan (
    one  boolean PRIMARY KEY DEFAULT true CHECK (one),
    repo text NOT NULL,
    id   text NOT NULL
);

CREATE TABLE files (
    hash TEXT PRIMARY KEY NOT NULL,
    size INTEGER NOT NULL
) STRICT;

-- Who a file is kept for. By link, the key that uploaded it, and all can read it.
-- Otherwise one of its recipients, and only they can.
CREATE TABLE holds (
    hash TEXT NOT NULL REFERENCES files (hash) ON DELETE CASCADE,
    pubkey TEXT NOT NULL,
    by_link INTEGER NOT NULL,
    uploaded_at INTEGER NOT NULL,
    PRIMARY KEY (hash, pubkey, by_link)
) STRICT;

CREATE INDEX holds_uploaded_at ON holds (uploaded_at);

-- P9-12 review: whether each linked person's Plex sync direction was
-- seeded from what the config synced before directions were each
-- person's (0066). One row once done; the server seeds at most once.
CREATE TABLE plex_sync_seeded (
    -- Unix seconds.
    seeded_at INTEGER NOT NULL
);

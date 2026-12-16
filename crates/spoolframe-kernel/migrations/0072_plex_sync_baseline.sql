-- The Plex watch sync's baseline (P3-12): what each person's Plex account
-- listed on each server at the last run, so an item marked unwatched in
-- Plex is cleared here rather than sent back. Kept in memory before, so
-- a restart forgot it.

-- Each user's link as the sync follows it. `generation` is counted up
-- each time a link is made or removed, and their baselines go with it: a
-- run under an earlier link keeps nothing. `unknown`: what the account
-- listed before is not known (a user from before this table, or a link
-- still being made), so the first run on each server sends no old state
-- Plex lacks where Plex's state is taken too. No row: generation 0, and
-- nothing listed before was missed.
CREATE TABLE plex_sync_links (
    user_id TEXT PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    generation INTEGER NOT NULL,
    unknown INTEGER NOT NULL CHECK (unknown IN (0, 1))
);

-- Every user here now may have synced with the listing kept in memory.
INSERT INTO plex_sync_links (user_id, generation, unknown) SELECT id, 0, 1 FROM users;

-- One per user and Plex server: when the rows the last run planned from
-- were read, under which link, and since when state older than that
-- Plex lacks is held back (`held_before`, Unix seconds; NULL for none).
CREATE TABLE plex_sync_baselines (
    user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    -- The Plex server's id: `plex`, or one of `plex.servers`' ids.
    server_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    -- Unix seconds.
    read_at INTEGER NOT NULL,
    held_before INTEGER,
    PRIMARY KEY (user_id, server_id)
);

-- The items of a baseline, by the server's own id (`plex:movie:11`), as
-- Plex listed them: watched, the resume position, and Plex's time (Unix
-- seconds; NULL when Plex gave none, as for a push it acknowledged).
CREATE TABLE plex_sync_listed (
    user_id TEXT NOT NULL,
    server_id TEXT NOT NULL,
    media_id TEXT NOT NULL,
    watched INTEGER NOT NULL,
    position_ms INTEGER,
    plex_at INTEGER,
    PRIMARY KEY (user_id, server_id, media_id),
    FOREIGN KEY (user_id, server_id)
        REFERENCES plex_sync_baselines (user_id, server_id) ON DELETE CASCADE
);

-- The keys found to hold another item in Plex than a state here was
-- saved for (a Plex rebuild gives keys out again), per user and server,
-- with the external ids that state had then (a JSON array): it is not
-- paired with that key again until an id matches. Facts about the
-- server's keys, not about an account: kept over a relink.
CREATE TABLE plex_sync_strangers (
    user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    server_id TEXT NOT NULL,
    -- The server's own id (`plex:movie:11`).
    media_id TEXT NOT NULL,
    saved_ids TEXT NOT NULL,
    PRIMARY KEY (user_id, server_id, media_id)
);

-- P9-12: sources, and who each is shared with. A source is a library of
-- a Plex server as the config's `libraries` lists it, by the LibraryId
-- clients know it by (`plex:2`, `plex:cabin:3`); its definition stays in
-- the config, and only its sharing is kept here.
--
-- `everyone` shares it with every account on this server, guests
-- (portable accounts) too. Off, only the people in `source_grants` see
-- it; admins see every source either way. A source with no row is
-- everyone's: the server adds rows for new sources as the catalog is
-- replaced, and never deletes one for a source that went, so a source
-- added back is shared as it was.
--
-- Paired servers are not governed by these tables: `federation_grants`
-- (0048) is per source already, its `library` column being the source's
-- id, as `source` is here.
CREATE TABLE library_sources (
    -- The source's LibraryId, as written.
    id TEXT PRIMARY KEY NOT NULL,
    everyone INTEGER NOT NULL DEFAULT 1,
    -- Unix seconds.
    created_at INTEGER NOT NULL,
    -- The admin who last changed its sharing, by username, or
    -- 'server CLI'; NULL until someone does.
    changed_by TEXT,
    changed_at INTEGER
);

CREATE TABLE source_grants (
    source TEXT NOT NULL REFERENCES library_sources (id),
    -- A Principal as written: 'local:<uuid>' or 'portable:<identity>'.
    principal TEXT NOT NULL,
    granted_by TEXT NOT NULL,
    -- Unix seconds.
    granted_at INTEGER NOT NULL,
    PRIMARY KEY (source, principal)
);

-- Who a person is granted, for a sign-in's scope.
CREATE INDEX source_grants_principal ON source_grants (principal);

-- Carry-over: a library shared with a paired server is a source, shared
-- with everyone here as every library was before.
INSERT INTO library_sources (id, everyone, created_at)
    SELECT DISTINCT library, 1, CAST(strftime('%s', 'now') AS INTEGER)
    FROM federation_grants WHERE revoked_at IS NULL;

-- Which way each person's watch state syncs with their own Plex account
-- on each Plex server (P9-12): 'off', 'from_plex', 'to_plex' or 'both'.
-- No row is 'both'. A Plex source has no direction of its own any more,
-- only whether it is left out of the sync (the config's `sync = "off"`).
CREATE TABLE plex_sync_directions (
    -- A local user's Principal as written: only they link Plex.
    principal TEXT NOT NULL,
    -- The Plex server's id: `plex`, or one of `plex.servers`' ids.
    server TEXT NOT NULL,
    direction TEXT NOT NULL,
    -- Unix seconds.
    changed_at INTEGER NOT NULL,
    PRIMARY KEY (principal, server)
);

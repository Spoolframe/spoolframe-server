-- Follow-up to P9-12: how each show's episodes are listed. Kept by the
-- show's item id as clients know it (`plex:show:12`, `plex:show:cabin:4`),
-- never by anything of Plex's, so a show of Spoolframe's own catalog
-- (P9-06) takes its type the same way.

-- The type an admin set for a show: 'regular', 'periodic' or 'anime'. A
-- show with no row is regular.
CREATE TABLE show_types (
    show_id TEXT PRIMARY KEY NOT NULL,
    show_type TEXT NOT NULL,
    -- The admin who set it, by username, or 'server CLI'.
    changed_by TEXT NOT NULL,
    -- Unix seconds.
    changed_at INTEGER NOT NULL
);

-- The order each person reads a show in: 'seasons' or 'absolute'. A
-- person with no row for a show reads it by seasons.
CREATE TABLE episode_orders (
    -- A Principal as written: 'local:<uuid>' or 'portable:<identity>'.
    principal TEXT NOT NULL,
    show_id TEXT NOT NULL,
    episode_order TEXT NOT NULL,
    -- Unix seconds.
    changed_at INTEGER NOT NULL,
    PRIMARY KEY (principal, show_id)
);

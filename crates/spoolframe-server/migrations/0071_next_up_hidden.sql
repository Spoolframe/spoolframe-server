-- Shows a principal took off Next up (feature spoolframe:next-up-remove).
-- Neither changes the show's watch state.
CREATE TABLE next_up_hidden (
    principal TEXT NOT NULL,
    -- The show's MediaId. Named as continue_hidden's column.
    media_id TEXT NOT NULL,
    -- "Remove from Next up": when the show's current run was removed
    -- (Unix seconds, the server's time). The run ends for good when an
    -- episode of the show turns watched after this, as of that write's
    -- own time (a sync's or an offline device's): the column is cleared
    -- then, in the write's transaction, and the row goes if it holds no
    -- block. NULL when not removed, or when its run has ended.
    hidden_through INTEGER,
    -- "Never in Next up": off it whatever is watched (Unix seconds, when
    -- blocked). NULL when not blocked.
    blocked_at INTEGER,
    PRIMARY KEY (principal, media_id),
    CHECK (hidden_through IS NOT NULL OR blocked_at IS NOT NULL)
);

-- The show's stable ids, for each row on its own: what finds the show's
-- other copies (a paired server's, a second library's), and what follows
-- the show to a new key. Two rows may hold the same id (a block on one
-- copy, a remove on another); each keeps its own.
CREATE TABLE next_up_hidden_ids (
    principal TEXT NOT NULL,
    media_id TEXT NOT NULL,
    external_id TEXT NOT NULL,
    PRIMARY KEY (principal, media_id, external_id),
    FOREIGN KEY (principal, media_id) REFERENCES next_up_hidden (principal, media_id)
        ON UPDATE CASCADE ON DELETE CASCADE
);

-- A show's rows by one of its ids: the lookup that follows it to a new
-- key.
CREATE INDEX next_up_hidden_ids_by_id ON next_up_hidden_ids (principal, external_id);

-- Each show's stable ids as the catalog last gave them, kept as its
-- episodes are saved and as it is removed or blocked: what Home matches
-- Next up's candidates to the rows above by, with no catalog call. Not
-- anyone's: a show's ids are the same for everyone.
CREATE TABLE show_external_ids (
    show_id TEXT NOT NULL,
    external_id TEXT NOT NULL,
    PRIMARY KEY (show_id, external_id)
);

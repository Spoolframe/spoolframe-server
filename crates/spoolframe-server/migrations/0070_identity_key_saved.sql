-- RFC-012: when the server's identity key was last saved somewhere, and
-- how, which clears the admins' "Back up your server's key" banner. By
-- key: a new identity has not been saved, and brings the banner back.
CREATE TABLE identity_key_saved (
    -- The key's public half, as the apps pin it.
    endpoint_id TEXT PRIMARY KEY,
    -- Unix seconds, the latest time.
    saved_at INTEGER NOT NULL,
    -- 'backup' (a backup was downloaded or made by the CLI) or 'phrase'
    -- (an admin confirmed they saved the recovery phrase).
    how TEXT NOT NULL CHECK (how IN ('backup', 'phrase'))
);

-- An admin's "Later" on the banner: hidden for them until then.
CREATE TABLE backup_nudge_later (
    user_id TEXT PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    -- Unix seconds.
    until INTEGER NOT NULL
);

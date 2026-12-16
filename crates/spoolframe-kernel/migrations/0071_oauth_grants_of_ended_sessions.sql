-- A new password, a reset, a disable or leaving ends the user's OAuth
-- grants as it ends their sessions; before, they were left. Carried
-- over: no grant of a user disabled now (enabling them again would bring
-- it back), and none made before its user's password last changed.
-- Codes and tokens go with their grant; deleted here first, as the
-- cascade needs foreign keys on.
CREATE TEMP TABLE ended_grants AS
SELECT g.id FROM oauth_grants g JOIN users u ON u.id = g.user_id
WHERE u.disabled_at IS NOT NULL
UNION
SELECT g.id FROM oauth_grants g JOIN password_credentials p ON p.user_id = g.user_id
WHERE g.created_at < p.updated_at;

DELETE FROM oauth_tokens WHERE grant_id IN (SELECT id FROM ended_grants);
DELETE FROM oauth_codes WHERE grant_id IN (SELECT id FROM ended_grants);
DELETE FROM oauth_grants WHERE id IN (SELECT id FROM ended_grants);

DROP TABLE ended_grants;

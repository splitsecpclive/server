-- Match IDs become UUIDs, so a match's URL is unguessable: a private race's
-- live page (and, after it ends, its replay) can be shared by link without
-- being enumerable by walking sequential numbers.
--
-- Existing IDs convert deterministically: 123 becomes
-- 00000000-0000-4000-8000-00000000007b. That keeps the replay file renames a
-- pure function of the old name (match-123.race -> match-<uuid>.race, done
-- by the deploy alongside this migration with tools/rename_replays_uuid.py),
-- lets old .race headers (version 1,
-- a u32) derive their UUID, and makes legacy /matches/123 links redirectable
-- without a lookup table. Converted matches are all ended and already
-- public in the history, so their predictability costs nothing; new matches
-- get random v4 UUIDs from the default.
--
-- Deploy drained (no race under way), with backups of the database and the
-- replay directory: this conversion is a one-way door once a new match
-- exists. The lobby's saved state is discarded by the same deploy
-- (STATE_VERSION bump in server.rs).

-- Replay file names first, while `id` is still bigint.
UPDATE matches
SET replay_file = 'match-00000000-0000-4000-8000-' || lpad(to_hex(id), 12, '0') || '.race'
WHERE replay_file IS NOT NULL;

ALTER TABLE match_players DROP CONSTRAINT match_players_match_id_fkey;
ALTER TABLE road_matches DROP CONSTRAINT road_matches_match_id_fkey;
-- The sequence default cannot cast to uuid; it is replaced below.
ALTER TABLE matches ALTER COLUMN id DROP DEFAULT;

ALTER TABLE matches
    ALTER COLUMN id TYPE uuid
    USING ('00000000-0000-4000-8000-' || lpad(to_hex(id), 12, '0'))::uuid;
ALTER TABLE match_players
    ALTER COLUMN match_id TYPE uuid
    USING ('00000000-0000-4000-8000-' || lpad(to_hex(match_id), 12, '0'))::uuid;
ALTER TABLE road_matches
    ALTER COLUMN match_id TYPE uuid
    USING ('00000000-0000-4000-8000-' || lpad(to_hex(match_id), 12, '0'))::uuid;

ALTER TABLE matches ALTER COLUMN id SET DEFAULT gen_random_uuid();
DROP SEQUENCE IF EXISTS matches_id_seq;

ALTER TABLE match_players
    ADD CONSTRAINT match_players_match_id_fkey
    FOREIGN KEY (match_id) REFERENCES matches (id) ON DELETE CASCADE;
ALTER TABLE road_matches
    ADD CONSTRAINT road_matches_match_id_fkey
    FOREIGN KEY (match_id) REFERENCES matches (id) ON DELETE CASCADE;

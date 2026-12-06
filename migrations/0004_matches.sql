-- Matches that were started, for the public history page and replay viewer.
--
-- Only game data is kept here: no IP address, station URL or raw packet ever
-- goes into these tables. The raw race capture lives in a file beside the
-- server (see `SPLITSECPC_REPLAY_DIR`); `replay_file` is a file name, not a
-- public URL, and the API returns decoded frames only.

CREATE TABLE matches (
    id bigserial PRIMARY KEY,
    lobby_id integer NOT NULL,
    host_pid integer NOT NULL,
    -- 0 race, 3 elimination, 7 survival; null until the game says.
    mode smallint CHECK (mode IS NULL OR mode IN (0, 3, 7)),
    -- 1 public, 2 private; null until the game says.
    visibility smallint CHECK (visibility IS NULL OR visibility IN (1, 2)),
    -- Track IDs from docs/lobby-car-track-mapping.md, 0 to 14.
    track smallint CHECK (track IS NULL OR (track >= 0 AND track <= 14)),
    started_at timestamptz NOT NULL DEFAULT now(),
    ended_at timestamptz,
    -- The private replay file and what it should hash to.
    replay_file text,
    replay_bytes bigint,
    replay_sha256 bytea CHECK (replay_sha256 IS NULL OR octet_length(replay_sha256) = 32)
);

CREATE TABLE match_players (
    match_id bigint NOT NULL REFERENCES matches (id) ON DELETE CASCADE,
    pid integer NOT NULL,
    -- The model ID, for example `Musclecar_01`; null until the tunnel sees it.
    car text,
    PRIMARY KEY (match_id, pid)
);

CREATE INDEX matches_started_at ON matches (started_at DESC);
CREATE INDEX match_players_pid ON match_players (pid);

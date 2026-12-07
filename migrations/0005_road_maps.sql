-- The road map each track is drawn with, rebuilt after every match from the
-- running totals below (src/roads.rs). Nothing here identifies a player: only
-- where cars were relative to the game's own track nodes.

-- Matches already folded into the totals, so none is counted twice.
CREATE TABLE road_matches (
    match_id bigint PRIMARY KEY REFERENCES matches (id) ON DELETE CASCADE,
    track smallint NOT NULL,
    folded_at timestamptz NOT NULL DEFAULT now()
);

-- Per node, a grid of where cars were in the node's own coordinates
-- (roads::CELL metre cells): how many positions, and their heights summed.
CREATE TABLE road_cells (
    track smallint NOT NULL,
    node integer NOT NULL,
    cx smallint NOT NULL,
    cz smallint NOT NULL,
    hits integer NOT NULL,
    y_sum real NOT NULL,
    PRIMARY KEY (track, node, cx, cz)
);

-- Per ordered node pair, its crossings: how many, and the most recent
-- (roads::RESERVOIR) as 24-byte measurements (offset and motion, f32 LE).
CREATE TABLE road_crossings (
    track smallint NOT NULL,
    a integer NOT NULL,
    b integer NOT NULL,
    total bigint NOT NULL,
    recent bytea NOT NULL,
    PRIMARY KEY (track, a, b)
);

-- Sums that calibrate the velocity's scale (their ratio).
CREATE TABLE road_calibration (
    track smallint PRIMARY KEY,
    top double precision NOT NULL,
    bottom double precision NOT NULL
);

-- The last map built per track, as served by GET /api/v1/tracks/{track}/roads.
CREATE TABLE road_maps (
    track smallint PRIMARY KEY,
    built_at timestamptz NOT NULL DEFAULT now(),
    map text NOT NULL
);

-- Per-track driving profiles for stand-in AI (src/standin_drive.rs), compiled
-- from our own recorded replays plus the track's road map. One JSON document
-- per track: sector geometry (heading, width, successors) and recorded speed
-- percentiles, including a per-car-model breakdown. No player names, IDs or
-- network addresses are stored. The table is optional at runtime: a server
-- without profiles keeps using the old host-follow replay.

CREATE TABLE road_drive_profiles (
    track smallint PRIMARY KEY,
    built_at timestamptz NOT NULL DEFAULT now(),
    profile text NOT NULL
);

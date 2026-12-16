-- Crossings used to be stored with raw velocity motion and one global
-- calibration per track. A sender whose packets use another velocity scale
-- (different machine/clock) then gave inconsistent node placements. Folding
-- now calibrates each sender and stores crossings already in metres, so the
-- old totals and maps must be refolded (`splitsecpclive roads update`).
DELETE FROM road_crossings;
DELETE FROM road_cells;
DELETE FROM road_matches;
DELETE FROM road_maps;
-- Skipped matches (no full lap) stay in road_matches so update does not retry
-- them, but are not counted as matches the map was built from.
ALTER TABLE road_matches ADD COLUMN skipped boolean NOT NULL DEFAULT false;
DROP TABLE road_calibration;

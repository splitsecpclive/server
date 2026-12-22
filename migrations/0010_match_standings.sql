-- The finishing order of a race this server ran as host: one object per car
-- (place, car number, name, laps and, for a car that finished, time_ms).
ALTER TABLE matches ADD COLUMN standings jsonb;

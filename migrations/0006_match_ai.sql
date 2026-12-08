-- What decides a race's AI drivers, which no game sends: each picks them from
-- the host's room-state stamp, the players' cars and the difficulty
-- (docs/game-internals.md, AI drivers). Recorded by the race tunnel at the
-- race's first car update; null for races recorded before.

ALTER TABLE matches
    -- The room-state stamp in force when the race started (a u32).
    ADD COLUMN ai_seed bigint CHECK (ai_seed IS NULL OR (ai_seed >= 0 AND ai_seed <= 4294967295)),
    -- 0 easy, 1 medium, 2 hard, from the host's setup message.
    ADD COLUMN difficulty smallint CHECK (difficulty IS NULL OR difficulty IN (0, 1, 2));

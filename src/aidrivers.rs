//! The AI drivers of an online race. No game sends them: each picks the same
//! drivers from the same inputs, the host's room-state stamp (the seed), the
//! players' cars and the difficulty, with the code at `SplitSecond.exe`
//! `0x517280` (`docs/game-internals.md`, AI drivers). Predicted this way and
//! matched against the game's entrant list in six races on 2026-12-08, at
//! easy and hard, in new lobbies and rematches.
//!
//! The tables are the game's own, read from its memory: `data/ai-drivers.tsv`
//! is the pool at `[0xD64E24]` in its order (number, name, car), and
//! `data/car-ratings.tsv` each car model's rating (`+0x19C` of its entry).

use std::collections::HashMap;
use std::sync::OnceLock;

const DRIVERS: &str = include_str!("../data/ai-drivers.tsv");
const RATINGS: &str = include_str!("../data/car-ratings.tsv");

/// How far a candidate's car rating may be from the race's (`0xBAC270`).
const BAND: f64 = 0.15;
/// The difficulty's weight in the target rating (`0xD16DE4`), and the target's
/// offset (`0xD16DEC`).
const DIFFICULTY_STEP: f64 = 0.25;
const TARGET_OFFSET: f64 = 0.01;
/// Picks made, whatever the number of players; the AI slots take the first.
const PICKS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Driver {
    pub number: u32,
    pub name: &'static str,
    pub car: &'static str,
}

struct Tables {
    drivers: Vec<Driver>,
    ratings: HashMap<String, f32>,
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let drivers = DRIVERS
            .lines()
            .filter_map(|line| {
                let mut fields = line.split('\t');
                Some(Driver {
                    number: fields.next()?.parse().ok()?,
                    name: fields.next()?,
                    car: fields.next()?,
                })
            })
            .collect();
        let ratings = RATINGS
            .lines()
            .filter_map(|line| {
                let (car, rating) = line.split_once('\t')?;
                Some((car.to_ascii_lowercase(), rating.parse().ok()?))
            })
            .collect();
        Tables { drivers, ratings }
    })
}

/// The name pool stand-in `index` publishes (in AI mode): the
/// `index`-th driver of the full pool, in pool order. Static per
/// stand-in, so the one server-published name (participant list,
/// player data, slot, records, the host's "player left" toast)
/// cannot desync between surfaces or between races; only the
/// published *car* follows the per-race rating pick (`pick`).
pub fn pool_driver_name(index: usize) -> Option<&'static str> {
    tables().drivers.get(index).map(|driver| driver.name)
}

/// Every surname in the AI pool, in pool order. A stand-in in AI mode
/// publishes one of these, so account names matching one are reserved
/// (`accounts::valid_name`).
pub fn pool_names() -> impl Iterator<Item = &'static str> {
    tables().drivers.iter().map(|driver| driver.name)
}

/// True when `name` is one of the pool's surnames, whatever the case.
/// Reserved so a real account can never look like an AI car or a
/// stand-in in a lobby or a replay, which is what tells them apart.
pub fn is_pool_name(name: &str) -> bool {
    pool_names().any(|pool_name| pool_name.eq_ignore_ascii_case(name))
}

/// A car model's rating, if the game has one for it.
pub fn rating(car: &str) -> Option<f32> {
    tables().ratings.get(&car.to_ascii_lowercase()).copied()
}

/// The game's 30-bit multiply (`0x576500`), done in 15-bit halves.
fn multiply(a: u32, b: u32) -> u32 {
    let (a_low, b_low) = (a & 0x7fff, b & 0x7fff);
    let cross = (a >> 15)
        .wrapping_mul(b_low)
        .wrapping_add((b >> 15).wrapping_mul(a_low));
    ((cross << 15) & 0xffff_8000).wrapping_add(a_low.wrapping_mul(b_low)) & 0x3fff_ffff
}

/// The drivers picked for a race, in the order the AI slots take them (car
/// numbers from the number of players up). `cars` are the players' car
/// models; `difficulty` 0 easy, 1 medium, 2 hard. None if a car has no
/// rating or the difficulty is unknown.
pub fn pick(cars: &[&str], difficulty: u8, seed: u32) -> Option<Vec<&'static Driver>> {
    let weight = match difficulty {
        0 => 0.0,
        1 => 0.25,
        2 => 0.5,
        _ => return None,
    };
    if cars.is_empty() {
        return None;
    }
    let mut total = 0.0;
    for car in cars {
        total += f64::from(rating(car)?);
    }
    let race = total / cars.len() as f64;
    let target = race + weight * DIFFICULTY_STEP + TARGET_OFFSET;
    let car_rating = |driver: &Driver| rating(driver.car).map_or(0.0, f64::from);
    let (mut preferred, mut rest): (Vec<&Driver>, Vec<&Driver>) = tables()
        .drivers
        .iter()
        .filter(|driver| (car_rating(driver) - race).abs() < BAND)
        .partition(|driver| (target - BAND..=target).contains(&car_rating(driver)));
    let mut seed = seed;
    let mut picked = Vec::with_capacity(PICKS);
    for _ in 0..PICKS {
        let list = if preferred.is_empty() {
            &mut rest
        } else {
            &mut preferred
        };
        if list.is_empty() {
            break;
        }
        seed = multiply(seed, 0x1df_5e0d).wrapping_add(1) & 0x3fff_ffff;
        let index = ((u64::from(seed >> 15) * list.len() as u64) >> 15) as usize;
        picked.push(list.remove(index.min(list.len() - 1)));
    }
    picked.sort_by_key(|driver| driver.number);
    Some(picked)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(cars: &[&str], difficulty: u8, seed: u32) -> Vec<&'static str> {
        pick(cars, difficulty, seed)
            .unwrap()
            .iter()
            .take(6)
            .map(|driver| driver.name)
            .collect()
    }

    /// Each race checked against the game's entrant list on 2026-12-08, with
    /// its seed and the two players' cars (race 7's names read from the
    /// screen).
    #[test]
    fn picks_the_drivers_the_game_picked() {
        let cars = ["Supercar_07", "Musclecar_01"];
        let races: [(u8, u32, [&str; 6]); 6] = [
            (
                2,
                333,
                [
                    "PATEL", "SHIARLIS", "BARTLETT", "POIRRIER", "GRAHAM", "DALE",
                ],
            ),
            (
                2,
                695_394,
                ["PHILLIPS", "FLANAGAN", "SHIARLIS", "DALE", "GRAHAM", "FOOT"],
            ),
            (
                2,
                331,
                [
                    "PHILLIPS", "BARTLETT", "FLANAGAN", "SHIARLIS", "POIRRIER", "GRAHAM",
                ],
            ),
            (
                2,
                134_192,
                [
                    "BARTLETT", "SHIARLIS", "POIRRIER", "PATEL", "BURROWS", "GRAHAM",
                ],
            ),
            (
                2,
                267_204,
                ["HOLT", "FLANAGAN", "DALE", "RUBIN", "PATEL", "BURROWS"],
            ),
            (
                0,
                330,
                ["SAMPSON", "MOORE", "DRAY", "WILDING", "PEPPER", "POOK"],
            ),
        ];
        for (difficulty, seed, expected) in races {
            let mut got = names(&cars, difficulty, seed);
            let mut expected = expected.to_vec();
            got.sort_unstable();
            expected.sort_unstable();
            assert_eq!(got, expected, "seed {seed}");
        }
        // The order too, as the game's memory listed them (match 16), and a
        // sixth race, predicted before it was run (match 17).
        assert_eq!(
            names(&cars, 0, 330),
            ["SAMPSON", "MOORE", "DRAY", "WILDING", "PEPPER", "POOK"]
        );
        assert_eq!(
            names(&cars, 0, 360_629),
            ["FOOT", "SAMPSON", "NEB", "SLAGTER", "WILDING", "POOK"]
        );
    }

    #[test]
    fn needs_known_cars_and_difficulty() {
        assert!(pick(&["Supercar_07", "Spaceship_01"], 2, 1).is_none());
        assert!(pick(&["Supercar_07"], 3, 1).is_none());
        assert!(pick(&[], 2, 1).is_none());
        assert_eq!(rating("supercar_07"), Some(0.75));
    }

    #[test]
    fn the_tables_are_complete() {
        assert_eq!(tables().drivers.len(), 92);
        assert_eq!(tables().ratings.len(), 84);
        assert!(tables()
            .drivers
            .iter()
            .all(|driver| rating(driver.car).is_some()));
    }
}

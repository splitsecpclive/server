//! The game database's schema. The website's migrations live in `web/`; this is
//! the other half, used by `splitsecpclive migrate` before a deploy.
//!
//! Each file under `migrations/` runs once, in order, in its own transaction.
//! A version that has run is recorded with the checksum of the file as it was:
//! editing an applied migration is refused, because the database would no
//! longer match a fresh one. Add the next file instead.

use postgres::{Client, NoTls};
use sha2::{Digest, Sha256};

/// Applied in order. Never edit one that has been deployed; add another, named
/// `0002_something.sql` so that it sorts after the last.
const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_game", include_str!("../migrations/0001_game.sql")),
    (
        "0002_lobby_modes",
        include_str!("../migrations/0002_lobby_modes.sql"),
    ),
    (
        "0003_stats_ignored",
        include_str!("../migrations/0003_stats_ignored.sql"),
    ),
    (
        "0004_matches",
        include_str!("../migrations/0004_matches.sql"),
    ),
    (
        "0005_road_maps",
        include_str!("../migrations/0005_road_maps.sql"),
    ),
    (
        "0006_match_ai",
        include_str!("../migrations/0006_match_ai.sql"),
    ),
    (
        "0007_match_uuid",
        include_str!("../migrations/0007_match_uuid.sql"),
    ),
    (
        "0008_road_sender_calibration",
        include_str!("../migrations/0008_road_sender_calibration.sql"),
    ),
    (
        "0009_road_drive_profiles",
        include_str!("../migrations/0009_road_drive_profiles.sql"),
    ),
    (
        "0010_match_standings",
        include_str!("../migrations/0010_match_standings.sql"),
    ),
];

/// The lock both a deploy hook and a manual run take, so that two of them
/// cannot apply the same migration at once.
const LOCK: &str = "splitsecpclive_game_migrations";

/// Hashes what a checkout gives, whatever its line endings: git may write
/// CRLF on Windows and LF elsewhere.
fn checksum(sql: &str) -> String {
    let normalized = sql.replace("\r\n", "\n");
    format!("{:x}", Sha256::digest(normalized.as_bytes()))
}

pub fn run(url: &str) -> Result<(), String> {
    let mut client = Client::connect(url, NoTls).map_err(|e| e.to_string())?;
    client
        .batch_execute(&format!("SELECT pg_advisory_lock(hashtext('{LOCK}'))"))
        .map_err(|e| e.to_string())?;
    let result = run_locked(&mut client);
    // Closing the connection would release it too; this keeps the path short.
    let _ = client.batch_execute(&format!("SELECT pg_advisory_unlock(hashtext('{LOCK}'))"));
    result
}

fn run_locked(client: &mut Client) -> Result<(), String> {
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                 version text PRIMARY KEY,
                 checksum text NOT NULL,
                 applied_at timestamptz NOT NULL DEFAULT now()
             )",
        )
        .map_err(|e| e.to_string())?;
    let recorded: Vec<(String, String)> = client
        .query("SELECT version, checksum FROM schema_migrations", &[])
        .map_err(|e| e.to_string())?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();

    let mut done = 0;
    for (version, sql) in MIGRATIONS {
        let sum = checksum(sql);
        match recorded.iter().find(|(applied, _)| applied == version) {
            Some((_, applied)) if *applied != sum => {
                return Err(format!(
                    "migration {version} changed after it was applied; add a new migration instead"
                ));
            }
            Some(_) => continue,
            None => {
                let mut transaction = client.transaction().map_err(|e| e.to_string())?;
                transaction.batch_execute(sql).map_err(|e| e.to_string())?;
                transaction
                    .execute(
                        "INSERT INTO schema_migrations (version, checksum) VALUES ($1, $2)",
                        &[version, &sum],
                    )
                    .map_err(|e| e.to_string())?;
                transaction.commit().map_err(|e| e.to_string())?;
                println!("Applied database migration {version}");
                done += 1;
            }
        }
    }
    if done == 0 {
        println!("The game database is up to date.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn versions_are_unique_ordered_and_not_empty() {
        let mut seen = HashSet::new();
        for (version, sql) in MIGRATIONS {
            assert!(!version.is_empty());
            assert!(seen.insert(*version), "duplicate migration {version}");
            assert!(!sql.trim().is_empty());
        }
        let mut sorted = MIGRATIONS.to_vec();
        sorted.sort_by_key(|(version, _)| *version);
        assert_eq!(sorted, MIGRATIONS, "migrations are applied in this order");
    }

    #[test]
    fn the_checksum_ignores_line_endings() {
        assert_eq!(
            checksum("CREATE TABLE a ();\n"),
            checksum("CREATE TABLE a ();\r\n")
        );
        assert_ne!(
            checksum("CREATE TABLE a ();"),
            checksum("CREATE TABLE b ();")
        );
    }

    #[test]
    fn the_game_schema_has_the_tables_the_code_uses() {
        let sql = MIGRATIONS[0].1;
        for table in [
            "accounts",
            "server_state",
            "blocks",
            "server_now",
            "daily_stats",
            "daily_players",
        ] {
            assert!(sql.contains(&format!("CREATE TABLE {table}")), "{table}");
        }
    }

    #[test]
    fn the_ignored_statistics_tables_are_created() {
        let sql = MIGRATIONS[2].1;
        for table in ["stats_ignored_users", "stats_ignored_pids"] {
            assert!(sql.contains(&format!("CREATE TABLE {table}")), "{table}");
        }
    }

    #[test]
    fn the_match_tables_are_created() {
        let sql = MIGRATIONS[3].1;
        for table in ["matches", "match_players"] {
            assert!(sql.contains(&format!("CREATE TABLE {table}")), "{table}");
        }
        // The public side must never get an address from these. Ignore the
        // comments, which say so in words.
        let schema: String = sql
            .lines()
            .filter(|line| !line.trim_start().starts_with("--"))
            .collect();
        assert!(!schema.contains("address"));
        assert!(!schema.contains("inet"));
    }

    #[test]
    fn the_road_map_tables_are_created_and_migrated() {
        let created = MIGRATIONS[4].1;
        for table in [
            "road_matches",
            "road_cells",
            "road_crossings",
            "road_calibration",
            "road_maps",
        ] {
            assert!(
                created.contains(&format!("CREATE TABLE {table}")),
                "{table}"
            );
        }
        let migration = MIGRATIONS[7].1;
        assert!(migration.contains("ALTER TABLE road_matches ADD COLUMN skipped"));
        assert!(migration.contains("DROP TABLE road_calibration"));
        for table in ["road_crossings", "road_cells", "road_matches", "road_maps"] {
            assert!(
                migration.contains(&format!("DELETE FROM {table}")),
                "{table}"
            );
        }
    }

    #[test]
    fn the_drive_profile_table_is_created() {
        let migration = MIGRATIONS[8].1;
        assert!(migration.contains("CREATE TABLE road_drive_profiles"));
        assert!(migration.contains("track smallint PRIMARY KEY"));
        assert!(migration.contains("profile text NOT NULL"));
    }
}

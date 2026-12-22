//! Game accounts. Only the Kerberos key derived from a password is stored, but
//! that key is all it takes to log in to the game, so guard the database.

use std::sync::{Mutex, MutexGuard};

use crate::metrics::Timer;
use crate::trace::{self, Span, Value};

/// Times a database query for the metrics, and traces it inside the game call it serves (if any).
/// The span says where in this file the query is, never what it was asked with.
#[track_caller]
fn query_timer() -> (Timer, Span) {
    let at = std::panic::Location::caller();
    let mut span = Span::child("database query", trace::Kind::Client);
    span.set("db.system", Value::Str("postgresql"));
    span.set("code.filepath", Value::Str(at.file()));
    span.set("code.lineno", Value::Int(i64::from(at.line())));
    (Timer::start("splitsecpc_database_query_seconds", ""), span)
}
use crate::roads;
use postgres::error::SqlState;
use postgres::fallible_iterator::FallibleIterator;
use postgres::{Client, NoTls};
use uuid::Uuid;

use crate::crypto::{self, derive_key, principal_key};
use crate::stats::ModeCounts;

pub const DEFAULT_DATABASE: &str = "host=/run/postgresql user=splitsecpclive dbname=splitsecpclive";

/// The game's password field takes this many characters.
pub const MAX_PASSWORD: usize = 16;

/// A password the API is given may be the one derived from a Back on Air key
/// file, which is 24 characters: their patched game types it itself. Generated
/// passwords are always `MAX_PASSWORD` or shorter.
pub const MAX_GIVEN_PASSWORD: usize = 64;

/// The most game accounts one website user may own.
pub const MAX_ACCOUNTS: i64 = 5;

#[derive(Debug)]
pub enum AccountError {
    /// The request itself is wrong; the message is fit to show.
    Invalid(String),
    /// The name is already used, whatever the case.
    Taken,
    /// The website user owns too many game accounts.
    TooMany,
    /// No such account, or it does not belong to that user.
    NotFound,
    /// The database could not be reached or failed; the detail stays in the log.
    Database(String),
}

pub struct BlockRow {
    pub pid: i32,
    pub blocked_pid: i32,
    pub account: String,
    pub blocked: String,
}

pub struct NowRow {
    pub players: i32,
    pub lobbies: i32,
    pub lobby_players: i32,
    /// Race, elimination and survival, in that order.
    pub modes: [ModeCounts; 3],
}

/// A player in a stored match, as the public history shows them.
#[derive(Debug, Clone)]
pub struct MatchPlayerRow {
    pub pid: u32,
    pub name: String,
    pub car: Option<String>,
}

/// One started match, for the public history page.
#[derive(Debug, Clone)]
pub struct MatchRow {
    pub id: Uuid,
    pub lobby: u32,
    pub host: String,
    pub mode: Option<i16>,
    pub visibility: Option<i16>,
    pub track: Option<i16>,
    /// ISO 8601 in UTC, as PostgreSQL formats it.
    pub started_at: String,
    pub players: Vec<MatchPlayerRow>,
    /// The private replay file's name, if one was stored (it may since have been removed).
    pub replay_file: Option<String>,
    /// The finishing order as JSON, for a race the server ran.
    pub standings: Option<String>,
}

/// A match still being recorded, as the live view shows it: its players and
/// what the API needs to name the cars (`ai_seed`, `difficulty`), whether or
/// not it has ended or has a replay file yet.
pub struct LiveRow {
    pub track: Option<i16>,
    pub mode: Option<i16>,
    pub visibility: Option<i16>,
    /// ISO 8601 in UTC, as PostgreSQL formats it.
    pub started_at: String,
    pub ai_seed: Option<u32>,
    pub difficulty: Option<u8>,
    pub players: Vec<MatchPlayerRow>,
}

/// A match's private replay file and the players it belongs to.
pub struct ReplayRow {
    pub file: String,
    /// The track byte from the tunnel, so the viewer can pick the right map.
    pub track: Option<i16>,
    /// What the AI drivers were picked from (`aidrivers`), if recorded.
    pub ai_seed: Option<u32>,
    pub difficulty: Option<u8>,
    pub players: Vec<MatchPlayerRow>,
}

const NOW_QUERY: &str = "SELECT players, lobbies, lobby_players,
        race_public, race_private,
        elimination_public, elimination_private,
        survival_public, survival_private
     FROM server_now WHERE id = 1";

fn now_row(client: &mut Client) -> Result<Option<NowRow>, String> {
    let row = client
        .query_opt(NOW_QUERY, &[])
        .map_err(|e| e.to_string())?;
    Ok(row.map(|row| {
        let mode = |base: usize| ModeCounts {
            public: row.get::<_, i32>(base).max(0) as usize,
            private: row.get::<_, i32>(base + 1).max(0) as usize,
        };
        NowRow {
            players: row.get(0),
            lobbies: row.get(1),
            lobby_players: row.get(2),
            modes: [mode(3), mode(5), mode(7)],
        }
    }))
}

pub struct DayRow {
    pub day: String,
    pub players: i64,
    pub peak_players: i32,
    pub sign_ins: i32,
    pub lobbies: i32,
    pub new_accounts: i64,
}

/// Nothing easy to confuse, as it is typed by hand into the game.
const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789!#$%&+=?@*.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Account {
    pub pid: u32,
    pub key: [u8; 16],
}

impl Account {
    pub fn new(pid: u32, password: &str) -> Self {
        let key = derive_key(password.as_bytes(), pid);
        Account { pid, key }
    }
}

pub fn generate_password() -> String {
    // Bytes past the last whole multiple would make some characters likelier.
    let limit = 256 - 256 % ALPHABET.len();
    std::iter::repeat_with(crypto::random::<1>)
        .map(|[byte]| usize::from(byte))
        .filter(|&byte| byte < limit)
        .map(|byte| char::from(ALPHABET[byte % ALPHABET.len()]))
        .take(MAX_PASSWORD)
        .collect()
}

pub trait Accounts: Send + Sync {
    fn by_name(&self, name: &str) -> Result<Option<Account>, String>;
    fn by_pid(&self, pid: u32) -> Result<Option<Account>, String>;

    /// An account asked for by the game itself, which sends the password hashed
    /// 65000 times. False if the name is taken.
    fn create(&self, _name: &str, _hash: [u8; 16]) -> Result<bool, String> {
        Ok(false)
    }

    fn set_hash(&self, _pid: u32, _hash: [u8; 16]) -> Result<bool, String> {
        Ok(false)
    }

    /// Every block, as (who blocked, whom).
    fn blocks(&self) -> Result<Vec<(u32, u32)>, String> {
        Ok(Vec::new())
    }

    fn set_block(&self, _pid: u32, _other: u32, _blocked: bool) -> Result<(), String> {
        Ok(())
    }

    /// The synthetic PID a peer server's player keeps across logins and
    /// restarts, allocated on first sight; `None` where nothing is stored
    /// (the caller then numbers them for the length of its run).
    fn peer_player(&self, _peer: &str, _name: &str) -> Result<Option<u32>, String> {
        Ok(None)
    }

    /// Stores a match that just started, and returns its ID. The mode and
    /// visibility are from the lobby; the track and cars arrive later.
    fn match_started(
        &self,
        _lobby: u32,
        _host: u32,
        _mode: Option<u8>,
        _visibility: Option<u8>,
        _participants: &[u32],
    ) -> Result<Uuid, String> {
        Ok(Uuid::nil())
    }

    /// The track and mode the tunnel saw, once the host sends them.
    fn match_track(&self, _id: Uuid, _mode: u8, _track: u8) -> Result<(), String> {
        Ok(())
    }

    /// A player's car, once the tunnel sees their player-data message.
    fn match_car(&self, _id: Uuid, _pid: u32, _car: &str) -> Result<(), String> {
        Ok(())
    }

    /// The room-state stamp and difficulty a race's AI drivers were picked
    /// from, recorded at its first car update.
    fn match_ai(&self, _id: Uuid, _seed: u32, _difficulty: Option<u8>) -> Result<(), String> {
        Ok(())
    }

    /// The finishing order of a race the server ran, as a JSON array.
    fn match_standings(&self, _id: Uuid, _standings: &str) -> Result<(), String> {
        Ok(())
    }

    /// Marks the match as over and records the private replay file.
    fn match_ended(&self, _id: Uuid, _replay: Option<(&str, i64, [u8; 32])>) -> Result<(), String> {
        Ok(())
    }

    /// Drops a match row that never carried a race, so opening a lobby does not
    /// leave an empty entry in the history.
    fn match_discarded(&self, _id: Uuid) -> Result<(), String> {
        Ok(())
    }

    /// Recent matches, newest first.
    /// Ended matches, newest first, skipping the first `offset`.
    fn matches(&self, _limit: i64, _offset: i64) -> Result<Vec<MatchRow>, String> {
        Ok(Vec::new())
    }

    /// How many ended matches there are, for paging through them.
    fn match_count(&self) -> Result<i64, String> {
        Ok(0)
    }

    /// A player who joined the lobby after the launch.
    fn match_player(&self, _id: Uuid, _pid: u32) -> Result<(), String> {
        Ok(())
    }

    /// A match's private replay file and its players, if it has one.
    fn match_replay(&self, _id: Uuid) -> Result<Option<ReplayRow>, String> {
        Ok(None)
    }

    /// A match's row for the live view, ended or not, replay or not.
    fn match_live(&self, _id: Uuid) -> Result<Option<LiveRow>, String> {
        Ok(None)
    }

    /// Adds one match's road totals to its track's. False, and nothing
    /// added, if that match was folded in before.
    fn road_fold(
        &self,
        _match_id: Uuid,
        _track: i16,
        _totals: &roads::Totals,
    ) -> Result<bool, String> {
        Ok(false)
    }

    /// A track's road totals, every folded match together.
    fn road_totals(&self, _track: i16) -> Result<roads::Totals, String> {
        Ok(roads::Totals::default())
    }

    /// How many folded matches with road data (not skipped) a track has.
    /// Lower means its map needs more data; the seat warmer rotates on this.
    fn road_folded_matches(&self, _track: i16) -> Result<u32, String> {
        Ok(0)
    }

    fn road_map_save(&self, _track: i16, _map: &str) -> Result<(), String> {
        Ok(())
    }

    /// The last map built for a track, as JSON.
    fn road_map(&self, _track: i16) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// Ended matches with a replay and a known track, not yet folded into the
    /// road totals, oldest first: (match, track).
    fn road_unfolded(&self) -> Result<Vec<(Uuid, i16)>, String> {
        Ok(Vec::new())
    }

    /// Ended matches with a replay but no track, oldest first: (match, file).
    fn untracked_replays(&self) -> Result<Vec<(Uuid, String)>, String> {
        Ok(Vec::new())
    }

    /// The latest recorded replays for a track, with their private file names.
    /// At most `limit` rows, newest first.
    fn track_replays(&self, _track: i16, _limit: i64) -> Result<Vec<(Uuid, String)>, String> {
        Ok(Vec::new())
    }

    /// Stores a track's compiled drive profile JSON (see `standin_drive`).
    fn drive_profile_save(&self, _track: i16, _profile: &str) -> Result<(), String> {
        Ok(())
    }

    /// A track's last compiled drive profile JSON, if any.
    fn drive_profile(&self, _track: i16) -> Result<Option<String>, String> {
        Ok(None)
    }
}

/// The names the game may create accounts under: 1 to 16 of a safe subset,
/// and neither one that looks official nor one an AI car or a stand-in
/// publishes. The AI pool surnames are reserved because a stand-in in AI
/// mode takes its name from that pool: a real account must never look like
/// a stand-in in a lobby or a replay, where the name is the signal.
pub fn valid_name(name: &str) -> bool {
    well_formed(name) && !reserved_name(name)
}

/// Why [`valid_name`] refuses `name`, in words the website can show.
pub fn name_refusal(name: &str) -> &'static str {
    if !well_formed(name) {
        "Use 1 to 16 letters, digits, spaces, dashes or underscores."
    } else {
        "That name is reserved for AI drivers and stand-ins."
    }
}

fn well_formed(name: &str) -> bool {
    (1..=16).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" _-".contains(&b))
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !name.ends_with(' ')
        && !name.contains("  ")
}

/// Official-looking names, the AI pool's surnames and the stand-in names,
/// whatever the case.
fn reserved_name(name: &str) -> bool {
    const RESERVED: [&str; 10] = [
        "guest",
        "admin",
        "administrator",
        "root",
        "system",
        "server",
        "quazal",
        "moderator",
        "ai",
        "stand-in",
    ];
    let lower = name.to_lowercase();
    RESERVED.contains(&lower.as_str())
        || crate::aidrivers::is_pool_name(name)
        || standin_suffix(&lower)
}

/// "Stand-in 2" and the like: the per-stand-in names built from the
/// default base name, which a real account must not take either.
fn standin_suffix(lower: &str) -> bool {
    lower
        .strip_prefix("stand-in ")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()))
}

/// The `-XYZ` suffix of a name made by Back on Air's automatic sign-in, which
/// stays the same when the player renames themselves.
fn automatic_tag(name: &str) -> Option<&str> {
    let tag = name.get(name.len().checked_sub(4)?..)?;
    let mut bytes = tag.bytes();
    (bytes.next() == Some(b'-') && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
        .then_some(tag)
}

/// `server_state` rows: the lobby server's, and a separate tunnels process's.
pub const LOBBY_STATE: i32 = 1;
pub const TUNNELS_STATE: i32 = 2;

pub struct Database {
    url: String,
    client: Mutex<Client>,
}

fn account(row: postgres::Row) -> Result<Account, String> {
    let pid: i32 = row.get(0);
    let key: &[u8] = row.get(1);
    Ok(Account {
        pid: pid.try_into().map_err(|_| "negative PID")?,
        key: key.try_into().map_err(|_| "key of the wrong length")?,
    })
}

impl Database {
    pub fn connect(url: &str) -> Result<Self, postgres::Error> {
        // The tables come from `migrations/` (`splitsecpclive migrate`).
        let client = Client::connect(url, NoTls)?;
        Ok(Database {
            url: url.to_string(),
            client: Mutex::new(client),
        })
    }

    /// The database may have been restarted since the last query.
    fn client(&self) -> Result<MutexGuard<'_, Client>, String> {
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        if client.is_closed() {
            *client = Client::connect(&self.url, NoTls).map_err(|e| e.to_string())?;
        }
        Ok(client)
    }

    /// Creates the account, or replaces the password of an existing one.
    pub fn set_password(&self, name: &str, password: &str) -> Result<Account, postgres::Error> {
        let mut client = self.client.lock().expect("database lock");
        let mut transaction = client.transaction()?;
        transaction.batch_execute("LOCK TABLE accounts IN EXCLUSIVE MODE")?;
        let pid: i32 = match transaction
            .query_opt("SELECT pid FROM accounts WHERE username = $1", &[&name])?
        {
            Some(row) => row.get(0),
            None => transaction
                .query_one("SELECT nextval('account_pid')::integer", &[])?
                .get(0),
        };
        // The sequence starts at 1000 and stops where integer does.
        let account = Account::new(pid.unsigned_abs(), password);
        transaction.execute(
            "INSERT INTO accounts (pid, username, kerberos_key) VALUES ($1, $2, $3)
             ON CONFLICT (pid) DO UPDATE SET kerberos_key = excluded.kerberos_key",
            &[&pid, &name, &&account.key[..]],
        )?;
        // Whoever is signed in with the old password is signed out.
        transaction.execute(
            "SELECT pg_notify('passwords', $1::text)",
            &[&pid.to_string()],
        )?;
        transaction.commit()?;
        Ok(account)
    }

    /// Keeps the server's state for its next start.
    pub fn save_state(&self, data: &[u8]) -> Result<(), postgres::Error> {
        self.save_state_as(LOBBY_STATE, data)
    }

    /// One row per process that carries state over a restart. It holds the addresses of
    /// signed-in games, so it is sealed with `SPLITSECPC_STATE_KEY` when that is set.
    pub fn save_state_as(&self, id: i32, data: &[u8]) -> Result<(), postgres::Error> {
        let key = crate::sealed::key();
        if key.is_none() {
            splitsecpclive_protocol::log_warn!(
                "Saving state unencrypted: SPLITSECPC_STATE_KEY is not set"
            );
        }
        let data = crate::sealed::seal(key, data);
        let mut client = self.client.lock().expect("database lock");
        client.execute(
            "INSERT INTO server_state (id, data, saved_at) VALUES ($1, $2, LOCALTIMESTAMP)
             ON CONFLICT (id) DO UPDATE SET data = excluded.data, saved_at = excluded.saved_at",
            &[&id, &data],
        )?;
        Ok(())
    }

    /// Removes the saved state, returning it if it is recent enough for games
    /// to still be waiting.
    pub fn take_state(&self) -> Result<Option<Vec<u8>>, postgres::Error> {
        self.take_state_as(LOBBY_STATE)
    }

    pub fn take_state_as(&self, id: i32) -> Result<Option<Vec<u8>>, postgres::Error> {
        let mut client = self.client.lock().expect("database lock");
        let row = client.query_opt(
            "DELETE FROM server_state WHERE id = $1
             RETURNING data, saved_at > LOCALTIMESTAMP - interval '5 minutes'",
            &[&id],
        )?;
        let Some(data) = row
            .filter(|row| row.get(1))
            .map(|row| row.get::<_, Vec<u8>>(0))
        else {
            return Ok(None);
        };
        let opened = crate::sealed::open(crate::sealed::key(), &data);
        if opened.is_none() {
            splitsecpclive_protocol::log_warn!(
                "Saved state could not be decrypted: starting without it"
            );
        }
        Ok(opened)
    }

    /// The game accounts one website user owns.
    pub fn accounts_of(&self, user_id: i64) -> Result<Vec<(i32, String)>, String> {
        let _timer = query_timer();
        let mut client = self.client()?;
        let rows = client
            .query(
                "SELECT pid, username FROM accounts WHERE user_id = $1 ORDER BY pid",
                &[&user_id],
            )
            .map_err(|e| e.to_string())?;
        Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
    }

    /// Creates an account for a website user, generating a password when none is
    /// given. The password is returned once and never stored.
    pub fn create_for_user(
        &self,
        user_id: i64,
        name: &str,
        password: Option<&str>,
    ) -> Result<(Account, String), AccountError> {
        let _timer = query_timer();
        if !valid_name(name) {
            return Err(AccountError::Invalid(name_refusal(name).to_string()));
        }
        let password = password
            .map(str::to_string)
            .unwrap_or_else(generate_password);
        if password.is_empty() || password.len() > MAX_GIVEN_PASSWORD {
            return Err(AccountError::Invalid(
                "The password must be 1 to 64 characters.".to_string(),
            ));
        }
        let database = |e: postgres::Error| AccountError::Database(e.to_string());
        let mut client = self.client().map_err(AccountError::Database)?;
        let mut transaction = client.transaction().map_err(database)?;
        let owned: i64 = transaction
            .query_one(
                "SELECT count(*) FROM accounts WHERE user_id = $1",
                &[&user_id],
            )
            .map_err(database)?
            .get(0);
        if owned >= MAX_ACCOUNTS {
            return Err(AccountError::TooMany);
        }
        if transaction
            .query_opt(
                "SELECT 1 FROM accounts WHERE lower(username) = lower($1)",
                &[&name],
            )
            .map_err(database)?
            .is_some()
        {
            return Err(AccountError::Taken);
        }
        let pid: i32 = transaction
            .query_one("SELECT nextval('account_pid')::integer", &[])
            .map_err(database)?
            .get(0);
        let account = Account::new(pid.unsigned_abs(), &password);
        if let Err(error) = transaction.execute(
            "INSERT INTO accounts (pid, username, kerberos_key, user_id)
             VALUES ($1, $2, $3, $4)",
            &[&pid, &name, &&account.key[..], &user_id],
        ) {
            // Another request took the name between the two queries.
            if error.code() == Some(&SqlState::UNIQUE_VIOLATION) {
                return Err(AccountError::Taken);
            }
            return Err(database(error));
        }
        transaction.commit().map_err(database)?;
        Ok((account, password))
    }

    /// Links an account made in the game, proven by its password.
    pub fn claim_for_user(
        &self,
        user_id: i64,
        name: &str,
        password: &str,
    ) -> Result<(i32, String), AccountError> {
        let _timer = query_timer();
        let database = |e: postgres::Error| AccountError::Database(e.to_string());
        let mut client = self.client().map_err(AccountError::Database)?;
        let mut transaction = client.transaction().map_err(database)?;
        let owned: i64 = transaction
            .query_one(
                "SELECT count(*) FROM accounts WHERE user_id = $1",
                &[&user_id],
            )
            .map_err(database)?
            .get(0);
        if owned >= MAX_ACCOUNTS {
            return Err(AccountError::TooMany);
        }
        let Some(row) = transaction
            .query_opt(
                "SELECT pid FROM accounts WHERE username = $1 AND user_id IS NULL",
                &[&name],
            )
            .map_err(database)?
        else {
            return Err(AccountError::NotFound);
        };
        let pid: i32 = row.get(0);
        let key = Account::new(pid.unsigned_abs(), password).key;
        let linked = transaction
            .execute(
                "UPDATE accounts SET user_id = $1
                 WHERE pid = $2 AND kerberos_key = $3 AND user_id IS NULL",
                &[&user_id, &pid, &&key[..]],
            )
            .map_err(database)?;
        if linked == 0 {
            return Err(AccountError::NotFound);
        }
        transaction.commit().map_err(database)?;
        Ok((pid, name.to_string()))
    }

    /// Links the unclaimed account whose name ends in a Back on Air tag, when
    /// its password matches.
    pub fn claim_by_tag(
        &self,
        user_id: i64,
        tag: &str,
        password: &str,
    ) -> Result<(i32, String), AccountError> {
        let _timer = query_timer();
        if tag.len() != 4
            || !tag.starts_with('-')
            || !tag[1..]
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        {
            return Err(AccountError::Invalid("invalid tag".to_string()));
        }
        let database = |e: postgres::Error| AccountError::Database(e.to_string());
        let mut client = self.client().map_err(AccountError::Database)?;
        let mut transaction = client.transaction().map_err(database)?;
        let owned: i64 = transaction
            .query_one(
                "SELECT count(*) FROM accounts WHERE user_id = $1",
                &[&user_id],
            )
            .map_err(database)?
            .get(0);
        if owned >= MAX_ACCOUNTS {
            return Err(AccountError::TooMany);
        }
        // Tags are three of 32 characters, so only a few accounts can share one.
        let candidates = transaction
            .query(
                "SELECT pid, username FROM accounts
                 WHERE right(username, 4) = $1 AND user_id IS NULL LIMIT 5",
                &[&tag],
            )
            .map_err(database)?;
        for row in candidates {
            let pid: i32 = row.get(0);
            let username: String = row.get(1);
            let key = Account::new(pid.unsigned_abs(), password).key;
            let linked = transaction
                .execute(
                    "UPDATE accounts SET user_id = $1
                     WHERE pid = $2 AND kerberos_key = $3 AND user_id IS NULL",
                    &[&user_id, &pid, &&key[..]],
                )
                .map_err(database)?;
            if linked == 1 {
                transaction.commit().map_err(database)?;
                return Ok((pid, username));
            }
        }
        Err(AccountError::NotFound)
    }

    /// Gives an owned account a new game password and returns it once.
    pub fn reset_password_for_user(
        &self,
        user_id: i64,
        pid: i32,
        password: Option<&str>,
    ) -> Result<(String, String), AccountError> {
        let _timer = query_timer();
        let database = |e: postgres::Error| AccountError::Database(e.to_string());
        let mut client = self.client().map_err(AccountError::Database)?;
        let Some(row) = client
            .query_opt(
                "SELECT username FROM accounts WHERE pid = $1 AND user_id = $2",
                &[&pid, &user_id],
            )
            .map_err(database)?
        else {
            return Err(AccountError::NotFound);
        };
        let username: String = row.get(0);
        let password = password
            .map(str::to_string)
            .unwrap_or_else(generate_password);
        if password.is_empty() || password.len() > MAX_PASSWORD {
            return Err(AccountError::Invalid(
                "The password must be 1 to 16 characters.".to_string(),
            ));
        }
        let key = Account::new(pid.unsigned_abs(), &password).key;
        let updated = client
            .execute(
                "UPDATE accounts SET kerberos_key = $1 WHERE pid = $2 AND user_id = $3",
                &[&&key[..], &pid, &user_id],
            )
            .map_err(database)?;
        if updated == 0 {
            return Err(AccountError::NotFound);
        }
        Ok((username, password))
    }

    /// The blocks made by a website user's accounts.
    pub fn blocks_of(&self, user_id: i64) -> Result<Vec<BlockRow>, String> {
        let _timer = query_timer();
        let mut client = self.client()?;
        let rows = client
            .query(
                "SELECT blocks.pid, blocks.blocked_pid, mine.username, other.username
                 FROM blocks
                 JOIN accounts AS mine ON mine.pid = blocks.pid
                 JOIN accounts AS other ON other.pid = blocks.blocked_pid
                 WHERE mine.user_id = $1
                 ORDER BY mine.username, other.username",
                &[&user_id],
            )
            .map_err(|e| e.to_string())?;
        Ok(rows
            .iter()
            .map(|row| BlockRow {
                pid: row.get(0),
                blocked_pid: row.get(1),
                account: row.get(2),
                blocked: row.get(3),
            })
            .collect())
    }

    /// Lifts a block, if the account that made it belongs to the user.
    pub fn unblock_for_user(
        &self,
        user_id: i64,
        pid: i32,
        blocked_pid: i32,
    ) -> Result<(), AccountError> {
        let _timer = query_timer();
        let database = |e: postgres::Error| AccountError::Database(e.to_string());
        let mut client = self.client().map_err(AccountError::Database)?;
        let lifted = client
            .execute(
                "DELETE FROM blocks WHERE pid = $1 AND blocked_pid = $2
                 AND pid IN (SELECT pid FROM accounts WHERE user_id = $3)",
                &[&pid, &blocked_pid, &user_id],
            )
            .map_err(database)?;
        if lifted == 0 {
            return Err(AccountError::NotFound);
        }
        Ok(())
    }

    /// Everything the game database holds about one website user's game accounts, for their
    /// data export: the accounts, the blocks they made, the matches they played and the days
    /// they were counted as players. Other players' blocks of them are not theirs to see.
    pub fn data_of(&self, user_id: i64) -> Result<serde_json::Value, String> {
        let _timer = query_timer();
        let mut client = self.client()?;
        let error = |e: postgres::Error| e.to_string();
        const TIME: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'";
        let accounts = client
            .query(
                &format!(
                    "SELECT pid, username, to_char(created_at AT TIME ZONE 'UTC', {TIME})
                     FROM accounts WHERE user_id = $1 ORDER BY pid"
                ),
                &[&user_id],
            )
            .map_err(error)?;
        let blocks = client
            .query(
                &format!(
                    "SELECT mine.username, other.username,
                            to_char(blocks.created_at AT TIME ZONE 'UTC', {TIME})
                     FROM blocks
                     JOIN accounts AS mine ON mine.pid = blocks.pid
                     JOIN accounts AS other ON other.pid = blocks.blocked_pid
                     WHERE mine.user_id = $1
                     ORDER BY blocks.created_at"
                ),
                &[&user_id],
            )
            .map_err(error)?;
        let matches = client
            .query(
                &format!(
                    "SELECT m.id, mine.username, p.car, m.mode, m.visibility, m.track,
                            to_char(m.started_at AT TIME ZONE 'UTC', {TIME}),
                            to_char(m.ended_at AT TIME ZONE 'UTC', {TIME}),
                            m.replay_file IS NOT NULL
                     FROM match_players p
                     JOIN accounts AS mine ON mine.pid = p.pid
                     JOIN matches m ON m.id = p.match_id
                     WHERE mine.user_id = $1
                     ORDER BY m.started_at, m.id"
                ),
                &[&user_id],
            )
            .map_err(error)?;
        let days = client
            .query(
                "SELECT mine.username, d.day::text
                 FROM daily_players d JOIN accounts AS mine ON mine.pid = d.pid
                 WHERE mine.user_id = $1
                 ORDER BY d.day, mine.username",
                &[&user_id],
            )
            .map_err(error)?;
        Ok(serde_json::json!({
            "accounts": accounts.iter().map(|row| serde_json::json!({
                "pid": row.get::<_, i32>(0),
                "username": row.get::<_, String>(1),
                "createdAt": row.get::<_, String>(2),
            })).collect::<Vec<_>>(),
            "blocks": blocks.iter().map(|row| serde_json::json!({
                "account": row.get::<_, String>(0),
                "blocked": row.get::<_, String>(1),
                "createdAt": row.get::<_, String>(2),
            })).collect::<Vec<_>>(),
            "matches": matches.iter().map(|row| serde_json::json!({
                "id": row.get::<_, Uuid>(0),
                "account": row.get::<_, String>(1),
                "car": row.get::<_, Option<String>>(2),
                "mode": row.get::<_, Option<i16>>(3),
                "visibility": row.get::<_, Option<i16>>(4),
                "track": row.get::<_, Option<i16>>(5),
                "startedAt": row.get::<_, String>(6),
                "endedAt": row.get::<_, Option<String>>(7),
                "hasReplay": row.get::<_, bool>(8),
            })).collect::<Vec<_>>(),
            "daysPlayed": days.iter().map(|row| serde_json::json!({
                "account": row.get::<_, String>(0),
                "day": row.get::<_, String>(1),
            })).collect::<Vec<_>>(),
        }))
    }

    /// Anonymizes a website user's game accounts, or the one `pid` of them, when the user deletes
    /// it or their whole account. Each is renamed `Deleted #<pid>`, a
    /// name the game and the website cannot create, and given a random key that no password
    /// matches, so nobody can sign in with it or claim it. The link to the user and every block
    /// made by or of the accounts go. Matches keep the accounts under their new name, so the
    /// public history stays whole. Returns the PIDs, to sign out whoever uses them now.
    pub fn anonymize(&self, user_id: i64, pid: Option<i32>) -> Result<Vec<i32>, String> {
        let _timer = query_timer();
        let error = |e: postgres::Error| e.to_string();
        let mut client = self.client()?;
        let mut transaction = client.transaction().map_err(error)?;
        let pids: Vec<i32> = transaction
            .query(
                "SELECT pid FROM accounts WHERE user_id = $1 AND ($2::integer IS NULL OR pid = $2)
                 ORDER BY pid FOR UPDATE",
                &[&user_id, &pid],
            )
            .map_err(error)?
            .iter()
            .map(|row| row.get(0))
            .collect();
        transaction
            .execute(
                "DELETE FROM blocks WHERE pid = ANY($1) OR blocked_pid = ANY($1)",
                &[&pids],
            )
            .map_err(error)?;
        for pid in &pids {
            let mut key = [0u8; 16];
            getrandom::fill(&mut key).map_err(|e| e.to_string())?;
            transaction
                .execute(
                    "UPDATE accounts SET username = 'Deleted #' || pid, kerberos_key = $2,
                     user_id = NULL WHERE pid = $1",
                    &[pid, &&key[..]],
                )
                .map_err(error)?;
            // Whoever is signed in with it is signed out, as after a password change.
            transaction
                .execute(
                    "SELECT pg_notify('passwords', $1::text)",
                    &[&pid.to_string()],
                )
                .map_err(error)?;
        }
        if pid.is_none() {
            transaction
                .execute(
                    "DELETE FROM stats_ignored_users WHERE user_id = $1",
                    &[&user_id],
                )
                .map_err(error)?;
        }
        transaction.commit().map_err(error)?;
        Ok(pids)
    }

    /// What the public statistics page shows.
    pub fn statistics(&self) -> Result<(Option<NowRow>, Vec<DayRow>), String> {
        let _timer = query_timer();
        let mut client = self.client()?;
        let now = now_row(&mut client)?;
        let rows = client
            .query(
                "SELECT to_char(d.day, 'YYYY-MM-DD') AS day,
                        (SELECT count(DISTINCT coalesce(a.user_id, -p.pid::bigint))
                         FROM daily_players p LEFT JOIN accounts a ON a.pid = p.pid
                         WHERE p.day = d.day::date
                           AND NOT EXISTS (SELECT 1 FROM stats_ignored_users u
                                           WHERE u.user_id = a.user_id)
                           AND NOT EXISTS (SELECT 1 FROM stats_ignored_pids i
                                           WHERE i.pid = p.pid)) AS players,
                        coalesce(s.peak_players, 0) AS peak_players,
                        coalesce(s.sign_ins, 0) AS sign_ins,
                        coalesce(s.lobbies, 0) AS lobbies,
                        (SELECT count(*) FROM accounts a
                         WHERE a.created_at >= d.day::date
                           AND a.created_at < d.day::date + interval '1 day'
                           AND NOT EXISTS (SELECT 1 FROM stats_ignored_users u
                                           WHERE u.user_id = a.user_id)
                           AND NOT EXISTS (SELECT 1 FROM stats_ignored_pids i
                                           WHERE i.pid = a.pid)) AS new_accounts
                 FROM generate_series(CURRENT_DATE - 29, CURRENT_DATE, interval '1 day') AS d(day)
                 LEFT JOIN daily_stats s ON s.day = d.day::date
                 ORDER BY d.day DESC",
                &[],
            )
            .map_err(|e| e.to_string())?;
        Ok((
            now,
            rows.iter()
                .map(|row| DayRow {
                    day: row.get(0),
                    players: row.get(1),
                    peak_players: row.get(2),
                    sign_ins: row.get(3),
                    lobbies: row.get(4),
                    new_accounts: row.get(5),
                })
                .collect(),
        ))
    }

    /// Only the current numbers, for the website's live updates.
    pub fn statistics_now(&self) -> Result<Option<NowRow>, String> {
        let _timer = query_timer();
        let mut client = self.client()?;
        now_row(&mut client)
    }

    fn find(
        &self,
        query: &str,
        value: &(dyn postgres::types::ToSql + Sync),
    ) -> Result<Option<Account>, String> {
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        // The database may have been restarted since the last login.
        if client.is_closed() {
            *client = Client::connect(&self.url, NoTls).map_err(|e| e.to_string())?;
        }
        let row = client
            .query_opt(query, &[value])
            .map_err(|e| e.to_string())?;
        row.map(account).transpose()
    }
}

/// Passes on password changes made outside the running server (the command
/// line; the API signs the account out directly). A change the game makes
/// itself is not announced: it stays signed in.
pub fn watch_passwords(url: &str, mut changed: impl FnMut(u32)) -> Result<(), String> {
    let mut listener = Client::connect(url, NoTls).map_err(|e| e.to_string())?;
    listener
        .batch_execute("LISTEN passwords")
        .map_err(|e| e.to_string())?;
    loop {
        let mut notifications = listener.notifications();
        let mut waiting = notifications.blocking_iter();
        let notification = waiting
            .next()
            .map_err(|e| e.to_string())?
            .ok_or("the database closed the connection")?;
        if notification.channel() == "passwords" {
            if let Ok(pid) = notification.payload().parse() {
                changed(pid);
            }
        }
    }
}

/// Names differing only in case count as the same.
const NAME_TAKEN: &str = "SELECT 1 FROM accounts WHERE lower(username) = lower($1) AND pid <> $2";

impl Accounts for Database {
    fn road_fold(
        &self,
        match_id: Uuid,
        track: i16,
        totals: &roads::Totals,
    ) -> Result<bool, String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        let mut tx = client.transaction().map_err(|e| e.to_string())?;
        let skipped = totals.matches == 0;
        let new = tx
            .execute(
                "INSERT INTO road_matches (match_id, track, skipped) VALUES ($1, $2, $3)
                 ON CONFLICT DO NOTHING",
                &[&match_id, &track, &skipped],
            )
            .map_err(|e| e.to_string())?;
        if new == 0 {
            return Ok(false);
        }
        let mut nodes = Vec::new();
        let (mut cx, mut cz, mut hits, mut y_sum) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for (&(node, x, z), &(h, y)) in &totals.cells {
            nodes.push(i32::from(node));
            cx.push(x);
            cz.push(z);
            hits.push(i32::try_from(h).unwrap_or(i32::MAX));
            y_sum.push(y);
        }
        tx.execute(
            "INSERT INTO road_cells (track, node, cx, cz, hits, y_sum)
             SELECT $1, * FROM unnest($2::int[], $3::smallint[], $4::smallint[], $5::int[], $6::real[])
             ON CONFLICT (track, node, cx, cz) DO UPDATE
             SET hits = road_cells.hits + excluded.hits, y_sum = road_cells.y_sum + excluded.y_sum",
            &[&track, &nodes, &cx, &cz, &hits, &y_sum],
        )
        .map_err(|e| e.to_string())?;
        let keep = (roads::RESERVOIR * roads::CROSSING_BYTES) as i32;
        let statement = tx
            .prepare(
                "INSERT INTO road_crossings (track, a, b, total, recent) VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (track, a, b) DO UPDATE
                 SET total = road_crossings.total + excluded.total,
                     recent = substring(road_crossings.recent || excluded.recent
                         from greatest(1, octet_length(road_crossings.recent || excluded.recent) - $6 + 1))",
            )
            .map_err(|e| e.to_string())?;
        for (&(a, b), (total, recent)) in &totals.crossings {
            let bytes: Vec<u8> = recent.iter().flat_map(|c| c.to_bytes()).collect();
            let total = i64::try_from(*total).unwrap_or(i64::MAX);
            tx.execute(
                &statement,
                &[&track, &i32::from(a), &i32::from(b), &total, &bytes, &keep],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(true)
    }

    fn road_totals(&self, track: i16) -> Result<roads::Totals, String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        let mut totals = roads::Totals::default();
        for row in client
            .query(
                "SELECT node, cx, cz, hits, y_sum FROM road_cells WHERE track = $1",
                &[&track],
            )
            .map_err(|e| e.to_string())?
        {
            let node = u16::try_from(row.get::<_, i32>(0)).map_err(|e| e.to_string())?;
            let hits = u32::try_from(row.get::<_, i32>(3)).unwrap_or(0);
            totals
                .cells
                .insert((node, row.get(1), row.get(2)), (hits, row.get(4)));
        }
        for row in client
            .query(
                "SELECT a, b, total, recent FROM road_crossings WHERE track = $1",
                &[&track],
            )
            .map_err(|e| e.to_string())?
        {
            let a = u16::try_from(row.get::<_, i32>(0)).map_err(|e| e.to_string())?;
            let b = u16::try_from(row.get::<_, i32>(1)).map_err(|e| e.to_string())?;
            let total = u64::try_from(row.get::<_, i64>(2)).unwrap_or(0);
            let recent: Vec<u8> = row.get(3);
            totals
                .crossings
                .insert((a, b), (total, roads::Crossing::from_bytes(&recent)));
        }
        let matches: i64 = client
            .query_one(
                "SELECT count(*) FROM road_matches WHERE track = $1 AND NOT skipped",
                &[&track],
            )
            .map_err(|e| e.to_string())?
            .get(0);
        totals.matches = u32::try_from(matches).unwrap_or(u32::MAX);
        Ok(totals)
    }

    fn road_folded_matches(&self, track: i16) -> Result<u32, String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        let count: i64 = client
            .query_one(
                "SELECT count(*) FROM road_matches WHERE track = $1 AND NOT skipped",
                &[&track],
            )
            .map_err(|e| e.to_string())?
            .get(0);
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    fn road_map_save(&self, track: i16, map: &str) -> Result<(), String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        client
            .execute(
                "INSERT INTO road_maps (track, map) VALUES ($1, $2)
                 ON CONFLICT (track) DO UPDATE SET map = excluded.map, built_at = now()",
                &[&track, &map],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn road_map(&self, track: i16) -> Result<Option<String>, String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        client
            .query_opt("SELECT map FROM road_maps WHERE track = $1", &[&track])
            .map(|row| row.map(|row| row.get(0)))
            .map_err(|e| e.to_string())
    }

    fn untracked_replays(&self) -> Result<Vec<(Uuid, String)>, String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        client
            .query(
                "SELECT id, replay_file FROM matches
                 WHERE ended_at IS NOT NULL AND replay_file IS NOT NULL AND track IS NULL
                 ORDER BY id",
                &[],
            )
            .map(|rows| rows.iter().map(|row| (row.get(0), row.get(1))).collect())
            .map_err(|e| e.to_string())
    }

    fn road_unfolded(&self) -> Result<Vec<(Uuid, i16)>, String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        client
            .query(
                "SELECT m.id, m.track FROM matches m
                 WHERE m.ended_at IS NOT NULL AND m.replay_file IS NOT NULL AND m.track IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM road_matches r WHERE r.match_id = m.id)
                 ORDER BY m.id",
                &[],
            )
            .map(|rows| rows.iter().map(|row| (row.get(0), row.get(1))).collect())
            .map_err(|e| e.to_string())
    }

    fn track_replays(&self, track: i16, limit: i64) -> Result<Vec<(Uuid, String)>, String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        client
            .query(
                "SELECT id, replay_file FROM matches
                 WHERE ended_at IS NOT NULL AND track = $1 AND replay_file IS NOT NULL
                 ORDER BY ended_at DESC, id DESC LIMIT $2",
                &[&track, &limit.clamp(1, 256)],
            )
            .map(|rows| rows.iter().map(|row| (row.get(0), row.get(1))).collect())
            .map_err(|e| e.to_string())
    }

    fn drive_profile_save(&self, track: i16, profile: &str) -> Result<(), String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        client
            .execute(
                "INSERT INTO road_drive_profiles (track, profile) VALUES ($1, $2)
                 ON CONFLICT (track) DO UPDATE SET profile = excluded.profile, built_at = now()",
                &[&track, &profile],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn drive_profile(&self, track: i16) -> Result<Option<String>, String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        client
            .query_opt(
                "SELECT profile FROM road_drive_profiles WHERE track = $1",
                &[&track],
            )
            .map(|row| row.map(|row| row.get(0)))
            .map_err(|e| e.to_string())
    }

    fn blocks(&self) -> Result<Vec<(u32, u32)>, String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        let rows = client
            .query("SELECT pid, blocked_pid FROM blocks", &[])
            .map_err(|e| e.to_string())?;
        Ok(rows
            .iter()
            .map(|row| {
                let (pid, other): (i32, i32) = (row.get(0), row.get(1));
                (pid.unsigned_abs(), other.unsigned_abs())
            })
            .collect())
    }

    fn set_block(&self, pid: u32, other: u32, blocked: bool) -> Result<(), String> {
        let _timer = query_timer();
        let pid = i32::try_from(pid).map_err(|e| e.to_string())?;
        let other = i32::try_from(other).map_err(|e| e.to_string())?;
        let query = if blocked {
            "INSERT INTO blocks (pid, blocked_pid) VALUES ($1, $2) ON CONFLICT DO NOTHING"
        } else {
            "DELETE FROM blocks WHERE pid = $1 AND blocked_pid = $2"
        };
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        // The database may have been restarted since.
        if client.is_closed() {
            *client = Client::connect(&self.url, NoTls).map_err(|e| e.to_string())?;
        }
        client
            .execute(query, &[&pid, &other])
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn match_started(
        &self,
        lobby: u32,
        host: u32,
        mode: Option<u8>,
        visibility: Option<u8>,
        participants: &[u32],
    ) -> Result<Uuid, String> {
        let _timer = query_timer();
        let error = |e: postgres::Error| e.to_string();
        let lobby = i32::try_from(lobby).map_err(|e| e.to_string())?;
        let host = i32::try_from(host).map_err(|e| e.to_string())?;
        let mode = mode.map(i16::from);
        let visibility = visibility.map(i16::from);
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        let mut transaction = client.transaction().map_err(error)?;
        let id: Uuid = transaction
            .query_one(
                "INSERT INTO matches (lobby_id, host_pid, mode, visibility)
                 VALUES ($1, $2, $3, $4) RETURNING id",
                &[&lobby, &host, &mode, &visibility],
            )
            .map_err(error)?
            .try_get(0)
            .map_err(error)?;
        for pid in participants {
            let pid = i32::try_from(*pid).map_err(|e| e.to_string())?;
            transaction
                .execute(
                    "INSERT INTO match_players (match_id, pid) VALUES ($1, $2)
                     ON CONFLICT DO NOTHING",
                    &[&id, &pid],
                )
                .map_err(error)?;
        }
        transaction.commit().map_err(error)?;
        Ok(id)
    }

    fn match_track(&self, id: Uuid, mode: u8, track: u8) -> Result<(), String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        client
            .execute(
                "UPDATE matches SET mode = $2, track = $3 WHERE id = $1",
                &[&id, &i16::from(mode), &i16::from(track)],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn match_ai(&self, id: Uuid, seed: u32, difficulty: Option<u8>) -> Result<(), String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        client
            .execute(
                "UPDATE matches SET ai_seed = $2, difficulty = $3 WHERE id = $1",
                &[&id, &i64::from(seed), &difficulty.map(i16::from)],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn match_car(&self, id: Uuid, pid: u32, car: &str) -> Result<(), String> {
        let _timer = query_timer();
        let pid = i32::try_from(pid).map_err(|e| e.to_string())?;
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        client
            .execute(
                "UPDATE match_players SET car = $3 WHERE match_id = $1 AND pid = $2",
                &[&id, &pid, &car],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn match_standings(&self, id: Uuid, standings: &str) -> Result<(), String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        client
            .execute(
                "UPDATE matches SET standings = $2::text::jsonb WHERE id = $1",
                &[&id, &standings],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn match_ended(&self, id: Uuid, replay: Option<(&str, i64, [u8; 32])>) -> Result<(), String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        match replay {
            Some((file, bytes, hash)) => client.execute(
                "UPDATE matches
                 SET ended_at = now(), replay_file = $2, replay_bytes = $3, replay_sha256 = $4
                 WHERE id = $1",
                &[&id, &file, &bytes, &&hash[..]],
            ),
            None => client.execute("UPDATE matches SET ended_at = now() WHERE id = $1", &[&id]),
        }
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    fn match_discarded(&self, id: Uuid) -> Result<(), String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        client
            .execute("DELETE FROM matches WHERE id = $1", &[&id])
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn matches(&self, limit: i64, offset: i64) -> Result<Vec<MatchRow>, String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        let rows = client
            .query(
                "SELECT m.id, m.lobby_id, COALESCE(host.username, m.host_pid::text),
                        m.mode, m.visibility, m.track,
                        to_char(m.started_at AT TIME ZONE 'UTC',
                                'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
                        p.pid, COALESCE(a.username, p.pid::text), p.car,
                        m.replay_file, m.standings::text
                 FROM (SELECT * FROM matches WHERE ended_at IS NOT NULL
                       ORDER BY started_at DESC, id DESC LIMIT $1 OFFSET $2) m
                 JOIN match_players p ON p.match_id = m.id
                 LEFT JOIN accounts host ON host.pid = m.host_pid
                 LEFT JOIN accounts a ON a.pid = p.pid
                 ORDER BY m.started_at DESC, m.id DESC, p.pid",
                &[&limit, &offset],
            )
            .map_err(|e| e.to_string())?;
        let mut out: Vec<MatchRow> = Vec::new();
        for row in rows {
            let id: Uuid = row.get(0);
            if out.last().map(|match_row| match_row.id) != Some(id) {
                out.push(MatchRow {
                    id,
                    lobby: row.get::<_, i32>(1).unsigned_abs(),
                    host: row.get(2),
                    mode: row.get(3),
                    visibility: row.get(4),
                    track: row.get(5),
                    started_at: row.get(6),
                    players: Vec::new(),
                    replay_file: row.get(10),
                    standings: row.get(11),
                });
            }
            out.last_mut()
                .expect("just pushed")
                .players
                .push(MatchPlayerRow {
                    pid: row.get::<_, i32>(7).unsigned_abs(),
                    name: row.get(8),
                    car: row.get(9),
                });
        }
        Ok(out)
    }

    fn match_count(&self) -> Result<i64, String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        let row = client
            .query_one(
                "SELECT count(*) FROM matches WHERE ended_at IS NOT NULL",
                &[],
            )
            .map_err(|e| e.to_string())?;
        Ok(row.get(0))
    }

    fn match_player(&self, id: Uuid, pid: u32) -> Result<(), String> {
        let _timer = query_timer();
        let pid = i32::try_from(pid).map_err(|e| e.to_string())?;
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        client
            .execute(
                "INSERT INTO match_players (match_id, pid) VALUES ($1, $2)
                 ON CONFLICT DO NOTHING",
                &[&id, &pid],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn match_replay(&self, id: Uuid) -> Result<Option<ReplayRow>, String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        let rows = client
            .query(
                "SELECT m.replay_file, m.track, m.ai_seed, m.difficulty,
                        p.pid, COALESCE(a.username, p.pid::text), p.car
                 FROM matches m
                 JOIN match_players p ON p.match_id = m.id
                 LEFT JOIN accounts a ON a.pid = p.pid
                 WHERE m.id = $1 AND m.replay_file IS NOT NULL
                 ORDER BY p.pid",
                &[&id],
            )
            .map_err(|e| e.to_string())?;
        let Some(first) = rows.first() else {
            return Ok(None);
        };
        Ok(Some(ReplayRow {
            file: first.get(0),
            track: first.get(1),
            ai_seed: first
                .get::<_, Option<i64>>(2)
                .and_then(|seed| u32::try_from(seed).ok()),
            difficulty: first
                .get::<_, Option<i16>>(3)
                .and_then(|difficulty| u8::try_from(difficulty).ok()),
            players: rows
                .iter()
                .map(|row| MatchPlayerRow {
                    pid: row.get::<_, i32>(4).unsigned_abs(),
                    name: row.get(5),
                    car: row.get(6),
                })
                .collect(),
        }))
    }

    fn match_live(&self, id: Uuid) -> Result<Option<LiveRow>, String> {
        let _timer = query_timer();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        let rows = client
            .query(
                "SELECT m.track, m.mode, m.visibility,
                        to_char(m.started_at AT TIME ZONE 'UTC',
                                'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
                        m.ai_seed, m.difficulty,
                        p.pid, COALESCE(a.username, p.pid::text), p.car
                 FROM matches m
                 JOIN match_players p ON p.match_id = m.id
                 LEFT JOIN accounts a ON a.pid = p.pid
                 WHERE m.id = $1
                 ORDER BY p.pid",
                &[&id],
            )
            .map_err(|e| e.to_string())?;
        let Some(first) = rows.first() else {
            return Ok(None);
        };
        Ok(Some(LiveRow {
            track: first.get(0),
            mode: first.get(1),
            visibility: first.get(2),
            started_at: first.get(3),
            ai_seed: first
                .get::<_, Option<i64>>(4)
                .and_then(|seed| u32::try_from(seed).ok()),
            difficulty: first
                .get::<_, Option<i16>>(5)
                .and_then(|difficulty| u8::try_from(difficulty).ok()),
            players: rows
                .iter()
                .map(|row| MatchPlayerRow {
                    pid: row.get::<_, i32>(6).unsigned_abs(),
                    name: row.get(7),
                    car: row.get(8),
                })
                .collect(),
        }))
    }

    fn create(&self, name: &str, hash: [u8; 16]) -> Result<bool, String> {
        let _timer = query_timer();
        let error = |e: postgres::Error| e.to_string();
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        let mut transaction = client.transaction().map_err(error)?;
        transaction
            .batch_execute("LOCK TABLE accounts IN EXCLUSIVE MODE")
            .map_err(error)?;
        // The automatic sign-in of a renamed player: the same hash under the
        // same tag is the same account, which is renamed.
        let mut existing = None;
        if let Some(tag) = automatic_tag(name) {
            let rows = transaction
                .query(
                    "SELECT pid, kerberos_key FROM accounts WHERE right(username, 4) = $1",
                    &[&tag],
                )
                .map_err(error)?;
            for row in rows {
                let account = account(row)?;
                if account.key == principal_key(account.pid, hash) {
                    existing = Some(account.pid as i32);
                }
            }
        }
        let own = existing.unwrap_or(0);
        if transaction
            .query_opt(NAME_TAKEN, &[&name, &own])
            .map_err(error)?
            .is_some()
        {
            return Ok(false);
        }
        match existing {
            Some(pid) => transaction.execute(
                "UPDATE accounts SET username = $1 WHERE pid = $2",
                &[&name, &pid],
            ),
            None => {
                let pid: i32 = transaction
                    .query_one("SELECT nextval('account_pid')::integer", &[])
                    .map_err(error)?
                    .get(0);
                let key = principal_key(pid.unsigned_abs(), hash);
                transaction.execute(
                    "INSERT INTO accounts (pid, username, kerberos_key) VALUES ($1, $2, $3)",
                    &[&pid, &name, &&key[..]],
                )
            }
        }
        .map_err(error)?;
        transaction.commit().map_err(error)?;
        Ok(true)
    }

    fn set_hash(&self, pid: u32, hash: [u8; 16]) -> Result<bool, String> {
        let _timer = query_timer();
        let key = principal_key(pid, hash);
        let pid = i32::try_from(pid).map_err(|e| e.to_string())?;
        let mut client = self.client.lock().map_err(|e| e.to_string())?;
        client
            .execute(
                "UPDATE accounts SET kerberos_key = $1 WHERE pid = $2",
                &[&&key[..], &pid],
            )
            .map(|rows| rows == 1)
            .map_err(|e| e.to_string())
    }

    fn by_name(&self, name: &str) -> Result<Option<Account>, String> {
        let _timer = query_timer();
        self.find(
            "SELECT pid, kerberos_key FROM accounts WHERE username = $1",
            &name,
        )
    }

    fn by_pid(&self, pid: u32) -> Result<Option<Account>, String> {
        let _timer = query_timer();
        let Ok(pid) = i32::try_from(pid) else {
            return Ok(None);
        };
        self.find(
            "SELECT pid, kerberos_key FROM accounts WHERE pid = $1",
            &pid,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_database() -> String {
        std::env::var("SPLITSECPC_DATABASE").unwrap_or_else(|_| DEFAULT_DATABASE.to_string())
    }

    /// Needs a migrated database: `cargo test -- --ignored`. Removes what it
    /// creates, though player IDs are used up.
    #[test]
    #[ignore]
    fn the_game_creates_renames_and_rekeys_accounts() {
        let database = Database::connect(&test_database()).unwrap();
        let (first, renamed) = ("zz test-Q7Z", "zz other-Q7Z");
        let clean = || {
            let mut client = database.client.lock().unwrap();
            client
                .execute("DELETE FROM accounts WHERE username LIKE 'zz %-Q7Z'", &[])
                .unwrap();
        };
        clean();
        assert_eq!(database.create(first, [1; 16]), Ok(true));
        let account = database.by_name(first).unwrap().unwrap();
        assert_eq!(account.key, principal_key(account.pid, [1; 16]));
        // Taken, whatever the case, unless the hash and tag show who it is.
        assert_eq!(database.create(&first.to_uppercase(), [2; 16]), Ok(false));
        assert_eq!(database.create(renamed, [1; 16]), Ok(true));
        assert_eq!(database.by_name(renamed).unwrap().unwrap().pid, account.pid);
        assert_eq!(database.set_hash(account.pid, [3; 16]), Ok(true));
        let key = database.by_pid(account.pid).unwrap().unwrap().key;
        assert_eq!(key, principal_key(account.pid, [3; 16]));
        clean();
    }

    #[test]
    #[ignore]
    fn a_deleted_user_is_exported_then_anonymized() {
        let database = Database::connect(&test_database()).unwrap();
        let user = 990_000_001;
        let other = 2_000_000_009;
        let (account, _) = database
            .create_for_user(user, "zz export-Q7Z", Some("secret"))
            .unwrap();
        let pid = account.pid as i32;
        database.set_block(account.pid, other as u32, true).unwrap();
        let id = database
            .match_started(9_000_002, account.pid, Some(0), Some(1), &[account.pid])
            .unwrap();
        database.match_ended(id, None).unwrap();

        let data = database.data_of(user).unwrap();
        assert_eq!(data["accounts"][0]["username"], "zz export-Q7Z");
        assert!(data["matches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == id.to_string()));

        // One account of the user, then all of them.
        let (spare, _) = database
            .create_for_user(user, "zz spare-Q7Z", Some("secret"))
            .unwrap();
        let spare = spare.pid as i32;
        assert_eq!(database.anonymize(user, Some(spare)).unwrap(), vec![spare]);
        assert_eq!(
            database.anonymize(user, Some(spare)).unwrap(),
            Vec::<i32>::new()
        );
        assert_eq!(database.anonymize(user, None).unwrap(), vec![pid]);
        let renamed = format!("Deleted #{pid}");
        assert!(!valid_name(&renamed));
        assert_eq!(
            database.by_name(&renamed).unwrap().unwrap().pid,
            account.pid
        );
        assert!(database.by_name("zz export-Q7Z").unwrap().is_none());
        assert_ne!(
            database.by_pid(account.pid).unwrap().unwrap().key,
            account.key
        );
        assert!(database.accounts_of(user).unwrap().is_empty());
        assert!(!database
            .blocks()
            .unwrap()
            .contains(&(account.pid, other as u32)));
        let history = database.matches(1000, 0).unwrap();
        let row = history.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.host, renamed);

        let mut client = database.client.lock().unwrap();
        client
            .execute("DELETE FROM matches WHERE id = $1", &[&id])
            .unwrap();
        client
            .execute(
                "DELETE FROM accounts WHERE pid = ANY($1)",
                &[&vec![pid, spare]],
            )
            .unwrap();
    }

    #[test]
    #[ignore]
    fn a_match_under_way_has_a_live_row() {
        let database = Database::connect(&test_database()).unwrap();
        let user = 990_000_002;
        let (account, _) = database
            .create_for_user(user, "zz live-Q7Z", Some("secret"))
            .unwrap();
        let id = database
            .match_started(9_000_003, account.pid, Some(0), Some(1), &[account.pid])
            .unwrap();
        assert_ne!(id, Uuid::nil());
        database.match_car(id, account.pid, "Musclecar_01").unwrap();
        database.match_track(id, 0, 4).unwrap();
        database.match_ai(id, 331, Some(2)).unwrap();

        let row = database.match_live(id).unwrap().expect("the live row");
        assert_eq!(row.track, Some(4));
        assert_eq!(row.mode, Some(0));
        assert_eq!(row.visibility, Some(1));
        assert_eq!(row.ai_seed, Some(331));
        assert_eq!(row.difficulty, Some(2));
        assert_eq!(row.players.len(), 1);
        assert_eq!(row.players[0].pid, account.pid);
        assert_eq!(row.players[0].name, "zz live-Q7Z");
        assert_eq!(row.players[0].car.as_deref(), Some("Musclecar_01"));
        assert!(database.match_live(Uuid::nil()).unwrap().is_none());

        let mut client = database.client.lock().unwrap();
        client
            .execute("DELETE FROM matches WHERE id = $1", &[&id])
            .unwrap();
        client
            .execute(
                "DELETE FROM accounts WHERE pid = $1",
                &[&(account.pid as i32)],
            )
            .unwrap();
    }

    #[test]
    #[ignore]
    fn blocks_are_stored_once_and_removed() {
        let database = Database::connect(&test_database()).unwrap();
        // Player IDs no account has.
        let pair = (2_000_000_001, 2_000_000_002);
        for _ in 0..2 {
            database.set_block(pair.0, pair.1, true).unwrap();
        }
        let stored = database.blocks().unwrap();
        assert_eq!(stored.iter().filter(|&&b| b == pair).count(), 1);
        database.set_block(pair.0, pair.1, false).unwrap();
        assert!(!database.blocks().unwrap().contains(&pair));
    }

    #[test]
    #[ignore]
    fn a_started_match_is_stored_with_its_cars_and_track() {
        let database = Database::connect(&test_database()).unwrap();
        let (lobby, host, guest) = (9_000_000, 2_000_000_003, 2_000_000_004);
        let id = database
            .match_started(lobby, host, Some(0), Some(2), &[host, guest])
            .unwrap();
        database.match_track(id, 3, 4).unwrap();
        database.match_car(id, host, "Musclecar_01").unwrap();
        database
            .match_ended(id, Some(("match-test.race", 123, [7; 32])))
            .unwrap();
        let found = database.matches(100, 0).unwrap();
        let row = found.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.mode, Some(3));
        assert_eq!(row.track, Some(4));
        assert_eq!(row.visibility, Some(2));
        assert_eq!(row.players.len(), 2);
        assert!(row
            .players
            .iter()
            .any(|player| player.pid == host && player.car.as_deref() == Some("Musclecar_01")));

        // Paged: the next page starts where the first ended, and the count
        // covers every ended match.
        let total = database.match_count().unwrap();
        assert!(total >= 1);
        let first = database.matches(1, 0).unwrap();
        let second = database.matches(1, 1).unwrap();
        assert_eq!(first.len(), 1);
        if total >= 2 {
            assert_eq!(second.len(), 1);
            assert_ne!(first[0].id, second[0].id);
        }
        assert!(database.matches(1, total).unwrap().is_empty());

        // A lobby that never played a race stays out of the history.
        let pending = database
            .match_started(9_000_001, host, Some(0), Some(1), &[host])
            .unwrap();
        assert!(!database
            .matches(100, 0)
            .unwrap()
            .iter()
            .any(|row| row.id == pending));
        database
            .client
            .lock()
            .unwrap()
            .execute("DELETE FROM matches WHERE id = $1", &[&pending])
            .unwrap();

        database
            .client
            .lock()
            .unwrap()
            .execute("DELETE FROM matches WHERE id = $1", &[&id])
            .unwrap();
    }

    #[test]
    #[ignore]
    fn a_password_set_on_the_command_line_is_announced() {
        let (sender, seen) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            watch_passwords(&test_database(), |pid| {
                let _ = sender.send(pid);
            })
            .unwrap()
        });
        // Let the listener connect before the change is made.
        std::thread::sleep(std::time::Duration::from_millis(200));
        let wait = std::time::Duration::from_secs(5);
        let database = Database::connect(&test_database()).unwrap();
        let account = database.set_password("zz announced", "first").unwrap();
        loop {
            if seen.recv_timeout(wait).unwrap() == account.pid {
                break;
            }
        }
    }

    #[test]
    fn names_the_game_may_register() {
        for name in [
            "Fox",
            "Went The Fox",
            "racer-A1B",
            "a-b_c",
            "x",
            "Stand-in Fan",
        ] {
            assert!(valid_name(name), "{name}");
        }
        for name in [
            "",
            "Guest",
            " fox",
            "fox ",
            "a  b",
            "seventeen letters",
            // These turn the game's name field into asterisks.
            "a.b",
            "a@b",
            "a*b",
            "f\u{f6}x",
            // Stand-ins and AI cars publish these.
            "AI",
            "Stand-in",
            "stand-in 2",
            "ARMSTRONG",
            "armstrong",
            "Smith",
        ] {
            assert!(!valid_name(name), "{name}");
        }
        assert_eq!(automatic_tag("racer-A1B"), Some("-A1B"));
        assert_eq!(automatic_tag("racer-a1b"), None);
        assert_eq!(
            name_refusal("a.b"),
            "Use 1 to 16 letters, digits, spaces, dashes or underscores."
        );
        for name in ["ARMSTRONG", "Stand-in 3", "AI"] {
            assert_eq!(
                name_refusal(name),
                "That name is reserved for AI drivers and stand-ins.",
                "{name}"
            );
        }
    }

    #[test]
    fn every_ai_pool_surname_is_reserved() {
        let mut seen = 0;
        for name in crate::aidrivers::pool_names() {
            seen += 1;
            assert!(crate::aidrivers::is_pool_name(name), "{name}");
            assert!(!valid_name(name), "{name}");
            assert!(!valid_name(&name.to_lowercase()), "{name}");
        }
        // The whole pool, not just the picks: any of them can be published
        // by a stand-in, in order, as the pool fills up.
        assert!(seen >= 8, "only {seen} pool names");
    }

    #[test]
    fn passwords_fit_the_game() {
        let password = generate_password();
        assert_eq!(password.len(), MAX_PASSWORD);
        assert!(password.len() <= MAX_PASSWORD);
        assert!(password.bytes().all(|b| ALPHABET.contains(&b)));
        assert_ne!(password, generate_password());
    }
}

# Splitting the game server from the web app

Status: the boundary is built and deployed (2026-12-03), and all three
repositories are split: `splitsecpclive/server` (this one), `splitsecpclive/web`
and `splitsecpclive/desktop`. The game server uses its own database and the
website calls its private API; the tray app uses the protocol crate from here by
git tag. A game signed in against the new database on 2026-12-04, after which the
old game tables were dropped from the website's database.

## Built here (2026-12-03)

- `migrations/0001_game.sql` and `src/migrate.rs`: the game schema and the
  `splitsecpclive migrate` command. It records each version with the checksum of
  its file in `schema_migrations`, takes a Postgres advisory lock so two runs
  cannot overlap, and applies each file in one transaction. Editing a file that
  has run is refused; add the next one.
- `src/api.rs`: the private API. `splitsecpclive server` starts it when both
  `SPLITSECPC_API` and `SPLITSECPC_API_TOKEN` are set.
- `src/accounts.rs`: the database methods the API uses (a user's accounts,
  create, claim, claim by tag, reset password, blocks, unblock, statistics).
  Only the game database's own tables are touched.
- The website's `src/game_api.rs` and its handlers use the API instead of
  querying game tables (that code now lives in `splitsecpclive/web`).
- `blocks` notifications are gone. The API updates the live lobby state, and a
  password change pushes the PID onto the server's sign-out list. Only the
  command-line `passwords` notification is still listened for.
- Rathalos: role and database `splitsecpclive_game`, secret keys
  `GAME_DATABASE_URL` and `GAME_API_TOKEN` (from
  `scripts/secrets/splitsecpclive-secrets.sh`), Service `splitsecpclive-api`,
  the `migrate-game` PreSync job, `GAME_API_URL`/`GAME_API_TOKEN` on web and
  worker, and NetworkPolicies that let only those two reach the API.

## Why

The game server and the web app share one repository, one database and one
database schema. A web change can rebuild the game server image (any change
under `web/database`), a broken web test blocks a server release, and the web
app writes game tables directly. The goal is that a web deploy cannot restart
the game server, and that the game server keeps working when the website is
down.

## Target

Three repositories:

| Repository | Contains | Image |
| --- | --- | --- |
| `splitsecpclive/server` | game server, race tunnel, relay command, game database migrations, shared protocol crate | `ghcr.io/splitsecpclive/server` |
| `splitsecpclive/web` | website, website database migrations, queue worker | `ghcr.io/splitsecpclive/web` |
| `splitsecpclive/desktop` | tray app and the relay it runs; uses the shared protocol crate from the server repository | desktop release |

The manifests stay in Rathalos. After the split there are two Argo CD
Applications, one per image, each with its own Image Updater entry.

## Data ownership

Two databases on the existing CNPG cluster, each with its own owner role:

| Data | Database | Written by | Read by the web app |
| --- | --- | --- | --- |
| `accounts` (PID, name, Kerberos key, website user, created) | game | game server and API | API only |
| `blocks` | game | game server and API | API only |
| `server_state` | game | game server | never |
| `daily_players`, `daily_stats`, `server_now` | game | game server | API only |
| `matches`, `match_players` | game | game server | API only |
| `stats_ignored_users`, `stats_ignored_pids` | game | an operator, by hand | never |
| `users`, sessions, cache, jobs, password resets, 2FA, passkeys, Steam links | web | web app and worker | direct |
| `account_pid` sequence | game | game server and API | API only |

The game database has no foreign keys into the web database. `accounts.user_id`
is the website user ID, stored as a plain `bigint`; the API checks ownership
when a user acts on an account.

A separate database on the same cluster isolates schema and roles, not the
Postgres process. A dedicated CNPG cluster is a later option if failure
isolation is needed.

## Minimal API

The game server process serves a private HTTP/JSON API (no new process):

- `SPLITSECPC_API=0.0.0.0:9465` turns it on; unset means off.
- `SPLITSECPC_API_TOKEN` is required. Every request carries
  `Authorization: Bearer <token>`. The API is never exposed outside the cluster.
- The web app and worker are the only clients. If the API is down, the website
  still signs users in; only game-account and statistics pages fail.

Endpoints (implemented in `src/api.rs`):

| Method and path | Purpose |
| --- | --- |
| `GET /health` | liveness, no token, no player data |
| `GET /api/v1/accounts?user_id=ID` | the user's game accounts (`pid`, `username`) |
| `POST /api/v1/accounts` `{user_id, username, password?}` | create an account; a password is generated unless one is given (a given one may be a Back on Air key file's, up to 64 characters), and it is returned once |
| `POST /api/v1/accounts/claim` `{user_id, username, password}` | link an account made in the game, proven by its password |
| `POST /api/v1/accounts/claim-key` `{user_id, tag, password}` | link the Back on Air account with that tag |
| `POST /api/v1/accounts/{pid}/password` `{user_id, password?}` | new game password; signs the account out |
| `POST /api/v1/accounts/{pid}/anonymize` `{user_id}` | the user deleted that game account: renamed `Deleted #<pid>` (a name nobody can create), given a random key, unlinked, its blocks (both ways) removed, signed out; its matches keep it under the new name. 404 if the user does not own it |
| `POST /api/v1/accounts/anonymize` `{user_id}` | the same for every game account of a website user being deleted, and its `stats_ignored_users` row |
| `GET /api/v1/data?user_id=ID` | the user's data export: their accounts, the blocks they made, the matches they played (with car, mode, track, times) and the days they were counted |
| `GET /api/v1/blocks?user_id=ID` | blocks made by the user's accounts |
| `POST /api/v1/blocks/unblock` `{user_id, pid, blocked_pid}` | lift a block; takes effect at once |
| `GET /api/v1/statistics` | `server_now` and the last 30 days, for the public page |
| `GET /api/v1/statistics/now` | only the current numbers, for the page's live updates; includes `peers` (other community servers' live numbers) only while peering is enabled |
| `GET /api/v1/matches?limit=N&offset=M` | ended matches, newest first, skipping `M` (at most 100 a page), with host, mode, map, players and cars; `total` counts them all, for paging |
| `GET /api/v1/matches/{id}/replay` | decoded car frames for the viewer: time, sender, car, position, steering and place; no packets, addresses or station URLs |
| `GET /api/v1/matches/live` | public matches under way, with host, mode, map and players, for the history page's live section (private matches are watchable by link, listed nowhere) |
| `GET /api/v1/matches/{id}/live?since=N&wait_ms=M` | one held poll for a match under way: the batches after sequence `N` (decoded frames, race events, car numbering, and the road map built so far), or a snapshot when `reset` is set; waits up to `M` ms for the next batch, so the website chains these and relays them over SSE. 404 `not_live` when the match is not being raced (or live viewing is off, `SPLITSECPC_NO_LIVE=1`) |

Match IDs are UUIDs (`migrations/0007_match_uuid.sql`): a match's URL is
unguessable, which is what makes a private race watchable by link while it
runs. Matches recorded before the conversion carry the deterministic UUID
derived from their old sequential number, and the website resolves a legacy
numeric `/matches/123` link to it.

`now` holds `players`, `lobbies`, `lobby_players`, `modes` (`race`,
`elimination` and `survival`, each with `public` and `private` player counts)
and `capacity`, the players the race tunnel's ports can carry.

`matches` holds only a match ID, lobby ID, host name, mode, visibility, track,
start time and each player's PID, name and car. It never holds an IP address or
a station URL. A race's raw datagrams stay in a private file on the game server
(`SPLITSECPC_REPLAY_DIR`); the API serves neither the file nor any packet.

The daily figures leave out the accounts in `stats_ignored_users` (by website
user ID) and `stats_ignored_pids` (by game account). That keeps the operator's
own testing out of the public charts; the live `now` values are not filtered.

Responses are JSON. Errors are `{ "error": "...", "code": "..." }` with `400`,
`401`, `404`, `409` (name taken, too many accounts) or `500`. `code` is one of
`invalid`, `taken`, `too_many`, `not_found`, `not_live`, `unauthorized` or `unavailable`, so
the website can branch without matching a message. A key is never logged or
returned. The API uses the game server's existing name rules, password
generator and key derivation; the web app no longer needs its own copy for its
own accounts. `web/src/game.rs` keeps key derivation to check a password against
another server (Back on Air), and the name rules for a form error.

The `blocks` notification is gone: block changes made through the API update the
live lobby state directly, and a password change pushes the PID onto the
server's sign-out list. The command-line `account` command still sends a
`passwords` notification, which the server keeps listening for.

## Cutover

Done 2026-12-03, with no players signed in. The steps are kept for another
environment; the old game tables were dropped on 2026-12-04 after a game signed
in against the new database.

A short maintenance window, no dual-write:

1. Create the game database, role and schema: `data-secrets.sh` and
   `splitsecpclive-secrets.sh` for the credentials, then the `migrate-game` job
   (or `splitsecpclive migrate`) for the empty schema. Verify it is empty.
2. Announce; stop Argo CD's auto-sync for the app, then scale the game server,
   web and worker to zero. The game server saves its sessions and lobbies on
   `SIGTERM`, so wait for its pod to exit before copying.
3. Copy `accounts`, `blocks`, `server_state`, `daily_players`, `daily_stats`
   and `server_now` from the old database (for example `pg_dump --data-only`
   for each table into `psql`). The new schema refuses two names that differ
   only in case, and keys that are not 16 bytes: resolve any such rows before
   copying. Set `account_pid` to the old database's `last_value`, or at least
   above the largest PID: PIDs of deleted accounts must not come back. Keep the
   old tables for rollback. As the cluster's superuser, inside the Postgres
   pod:

   ```sh
   for table in accounts blocks server_state daily_players daily_stats server_now; do
     pg_dump --data-only --no-owner -t "$table" -d splitsecpclive | psql -d splitsecpclive_game
   done
   last=$(psql -tAc "SELECT last_value FROM account_pid" -d splitsecpclive)
   psql -d splitsecpclive_game -c "SELECT setval('account_pid', $last)"
   ```
4. Deploy: the `migrate-game` hook runs first, then the game server on the game
   database. It restores the copied sessions if it starts within five minutes.
5. Start web and worker with `GAME_API_URL` and `GAME_API_TOKEN`, and turn
   auto-sync back on.
6. Verify sign-in, a created account, a claimed account, a password change, a
   lifted block and the statistics page. Keep the old database for a rollback
   window; drop the legacy tables later.

The old image and old database are the rollback. If the game server starts
later than five minutes after the copy, it simply starts without the old
sessions and lobbies.

## Phases

1. **Boundary in the monorepo (this repo).** Game schema and `migrate`
   command, API, web client, Rathalos game database/role/secret, API Service,
   NetworkPolicy and env. Built and deployed 2026-12-03.
2. **Desktop split.** Done 2026-12-03: the tray app is `splitsecpclive/desktop`
   with its own releases; it takes `prudp`, `rmc`, `crypto`, `relay`, `describe`
   and `logging` from the `splitsecpclive-protocol` crate here, by the
   `protocol-v0.1.0` git tag.
3. **Web split.** Done 2026-12-03: the website is `splitsecpclive/web` with its
   own migrations, CI, `ghcr.io/splitsecpclive/web` image, Argo Application and
   Image Updater entry. The server image no longer rebuilds for a web or web
   migration change.
4. **Cleanup.** Done 2026-12-04: the legacy game tables, the `account_pid`
   sequence and `notify_blocks()` were dropped from the website's database
   (after a game sign-in verified the cutover), and their create migrations
   were removed from `splitsecpclive/web`.

## Not changed

- The game protocol, the race tunnel and the relay's behaviour.
- The website's own accounts, sessions, 2FA, passkeys, Steam linking and mail.
- The game server's five-minute session restore.

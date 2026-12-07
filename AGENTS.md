# splitsecpclive

Self-hostable multiplayer server, tunnel and relay for the game Split/Second, reverse engineered from its traffic. `README.md` has usage, the packet layout and the captures.

## Status

Verified with the game (2026-12-03): sign-in (`Login` to `Register`), an empty friends list, and hosting a public race lobby (WAITING FOR PLAYERS). The lobby run had Back on Air installed with `online_server = 127.0.0.1`, `online_autologin = false`, `online_relay = off`.

Also verified: a second game (over the LAN, through the relay) joining a public lobby; both screens listed both players. That used NAT probe forwarding, `RequestURLs`, join notifications (`SPLITSECPC_NOTIFICATIONS=1`, which the game answered successfully) and direct UDP 9103 between the two machines.

Private game invitations, verified: the friends list (`0x14/10`, `01 00` for friends, `02 01` for pending requests, which the game accepts by itself with `0x14/3`), `InviteParticipants` (`0x15/5`), `GetInvitationsReceived` (`0x15/10`, entries gathering, guest, message) and `AcceptInvitation` (`0x15/6`), which joins without a `Participate`. Listing a player as a pending request without answering `0x14/3` hangs sign-in.

A two-player race started from a private lobby (Start Game) over the LAN. The server received no further calls when it started, so race traffic goes directly between the games (inferred; UDP 9103 was open both ways).

That race finished with results listing both players (one as DNF when the countdown ran out), again with no server calls.

Both games then returned to the lobby, and a second race started from it.

Also verified: with direct game-to-game traffic blocked by firewall, `SPLITSECPC_RACE_TUNNEL` (`src/racetunnel.rs`) carried a lobby and a race between the two machines on one LAN. So the games need no patch to be tunnelled, at least there. Not verified across routers.

Verified with Back on Air on both machines at its default settings (its default server name pointed at ours in `/etc/hosts`, `SPLITSECPC_TUNNEL=1`, `SPLITSECPC_OPEN_REGISTRATION=1`): automatic sign-in (unknown name, guest, `CreateAccount`, login), a private lobby with invite and accept, and the tunnel carrying the first second of game-to-game traffic before the games switched to a direct path. No packets were dropped by the signature checks. Not verified: a whole race through the tunnel (`online_relay = always`).

Ported but not tried: `ChangePassword`, the automatic account rename, and the rate limits under load. Not ported: their statistics page and GeoIP (the public statistics page belongs in the website repository, `splitsecpclive/web`). They have no in-game leaderboards.

Everybody signed in is a friend unless blocked (`blocks` table). The online friends list has Add and Remove: Remove sends `0x14/7` with a PID (verified) and blocks; Add asks for a name, then calls `0x0a/4` and `0x19/18` (`GetStatus`, verified to be needed: an error shows "player is offline"); then `0x14/1` (PID), which unblocks (verified), and asks to invite that player (`0x15/5`). `0x14/2` (name) also unblocks, assumed and never seen. A block hides both players from each other's friends and stops invitations between them; lobby searches and joins are deliberately not affected. Someone who blocked you is "not found" by name (`0x0a/4` answers 0) unless you blocked them too, and an invitation a block stops is answered false (assumed to show as not sent). These are answered with an error on purpose: harmless to the game, while a success reply to `0x14/1` froze it. Selecting a player calls `0x0a/4` with their name (answered with their PID); that screen only offers "Add to friends".

Any unhandled call is answered with an error, since an unanswered one freezes the game. A game connecting again from the same port ends its old session (not verified live).

Known: a crashed or force-closed game stays in a shared lobby until `IDLE_DROP_IN_GAME` (20 minutes of silence) or until it signs in again from the same port. Idle games ping about every 10 s; the longest silence in this project's logs was 49 s, while Back on Air saw a live racing game silent for 75 s.

Verified against the deployed server (`splitsecpclive.went.tf`, given to games by name) with unmodified games and the desktop app: account creation from the game's own prompt, sign-in, and an invitation from one game to another. Joining failed ("no longer exists") with one game in a virtual machine behind its own NAT. The secure connection goes straight to the server, not through the app.

Verified over the deployed server with two unmodified games (desktop app on each, 2026-12-03): invite, join and complete races through the race tunnel. A packet capture on one machine during a race showed no packets to or from the other, only to the server, at about 6 to 7 datagrams a second each way (about 105 bytes each). Both machines were behind the same home router for that capture. A complete race between different networks also worked, with one machine on a phone hotspot, its traffic going through the race tunnel (server log).

A game whose address changes while signed in froze (verified: Wi-Fi to hotspot; its packets from the new address were ignored). The secure server now moves the connection to the new address if the signature matches, and the relay opens a new socket when unanswered for 15 s. Verified with a game in a lobby: switching to a hotspot, the game itself said the network cable was disconnected and returned from the lobby; the server moved the connection and handled the leave, with no freeze. So a lobby or race is not expected to survive a network change. The relay reconnect has not been tried.

Restart limit: a game that was polling (friends screen) while the server was down for a few seconds stayed on "please wait" afterwards, sending only pings. Seen again on 2026-12-08 with both games sitting in a private lobby, which polls the friends list (`0x14/10`, `02 01`) every 0.5 s: the call sent as the server stopped was resent every 30 ms and given up after 0.6 s, the server came back about 2 s later, and both games froze with only pings, never another call. So a restart must keep the gap under about half a second, or wait until no game is on a lobby or friends screen. Since then the server saves each connection's last call if it was a poll from the last 2 s, and after restoring answers the poll that must have come next (the game numbers its calls one by one): `answer_open_polls`. Tried with the game (2026-12-08): after a 6 s stop both games got the missing answer and polled on. But twice in a row the guest (PC, ThinkPad hosting) stopped polling about 4 s after the server came back (10 s after it stopped), every poll of its answered (debug log), and froze on leaving the lobby, stuck in a 10 ms `Sleep` loop (`SplitSecond.exe+0x1b5180`). The host left cleanly. After a quick restart (`-Restart`, about 1 s down, each game still missing one poll, which was answered) the guest polled on and left cleanly, so the length of the outage is what matters: likely the gap in game-to-game traffic, since the race tunnel restarts with the server. So keep restarts short, which `run-local.ps1` now does, and move the tunnels to their own process (plan item 4). `run-local.ps1` builds into `target-next` before stopping the old server, so the gap is the save and the start alone. Stop and start in one step, with games off the online screens.

Goal: tunnel all race traffic through the server, without peer to peer. For patched games, `SPLITSECPC_TUNNEL_ONLY=1` withholds PEERINFO so they stay on the tunnel (not verified live). Unpatched games have `racetunnel.rs` (hardened: only signed-in addresses; not tried with the game since).

2-player public races: `SPLITSECPC_STANDIN` adds a fake third participant to a public lobby with exactly two real players and keeps it through the launch, so the game's count reaches three without the stand-in having to speak the peer-to-peer protocol; it is given the host's address so probes reach a real game. The game calls the launch method as soon as a public lobby exists; it is answered as session registration and the lobby stays open. Tried with the game: the stand-in is listed and probed as a third participant. Not tried: a whole two-player public race.

On `SIGTERM`/`SIGINT`, or `POST /api/v1/shutdown` with the API token (the local `run-local.ps1 -Stop`/`-Restart`), the server saves sessions and lobbies to `server_state` and restores them if restarted within 5 minutes (verified: two games in a private lobby carried on across a restart; the joiner quit, the host acknowledged the leave notification, was invited again, rejoined and raced). Restart between races: a race under way during a restart kept running through the tunnel, but backing out of it afterwards froze both games, which then sent no calls (verified 2026-12-06). The local script refuses to stop while players are online unless `-Force`. Killing it any other way strands them: they hang on leaving a lobby. Bump `STATE_VERSION` when the saved format changes.

Not verified: a whole two-player public race (the stand-in is listed and probed, and the launch guard is live), three-player public races, whether notifications are required, lobby-closed notifications, and the matchmaking methods neither game has called.

Match history: `LaunchSession` stores a row in `matches` with the lobby, host, mode and visibility, and one `match_players` row per participant. Only rows that were ended (`ended_at`) are listed: a public lobby that never played a race is deleted when it closes, and stays out of the history until it does. The race tunnel reads the host's `02 05 00 00 06 01 20/21 <mode> <track>` message and each player's `Musclecar_/Supercar_/Truck_/Unique_` model string, and updates the row. With `SPLITSECPC_REPLAY_DIR` set, each match also gets a private `.race` file of its datagrams (header plus `time, sender, length, bytes`), whose size and SHA-256 go in the row. `src/replay.rs` decodes the car updates into positions; `GET /api/v1/matches?limit=N` lists the matches and `GET /api/v1/matches/{id}/replay` returns the decoded frames, events, cars and the match's `track` byte, never packets. The website's `/matches` page lists recent matches and `/matches/{id}` draws them on a timeline. No IP address or station URL is stored for the public side; the raw files are never served.

Road map (2026-12-07, not deployed): after each match with a replay, `src/roads.rs` folds it on its own thread into per-track totals that do not depend on where the nodes are thought to be (`migrations/0005_road_maps.sql`: a position grid per game node in the node's own coordinates, the recent crossings per node pair, the velocity calibration; `road_matches` keeps each match from counting twice) and rebuilds that track's map: one least-squares solve places the nodes (Downtown Central, track 4, pinned to the website's frame at node 53), crossings that agree with it are the links, each node's edges are the outermost cells cars reached after strays across a barrier are split off. Totals only grow, so edges only move out. Wrecks to resets are left out (race events). `GET /api/v1/tracks/{track}/roads` serves the last map; `splitsecpclive roads update` folds every stored replay not yet folded (the backfill after deploying), `roads rebuild <track>` rebuilds from the totals, and `roads build <track> <file.race|.csv>...` builds from files alone. Checked against `web/scripts/derive_roads.py` on the same 83 races: 282 shared nodes, road centres 0.18 m apart (median), widths 0.8 m wider (the edges are the outermost positions, not percentiles); 426 of the links agree, 12 more and 6 fewer. Not yet tried against the database or a live match; the website and the overlay still use the committed `downtownRoads.ts`.

Constraints:

 * The game's password field takes at most 16 characters, rejects some special characters and can't be pasted into.
 * `Login` carries no password, so the server stores the derived Kerberos key, one per username.
 * The website (`splitsecpclive/web`) has registration, sign-in, password reset and game accounts (create, claim by game password, new password); its game-account, block and statistics pages call the game server's private API (`src/api.rs` here), so it has no role on the game database. Its `game.rs` keeps the server's key and name rules only to check a password against Back on Air and for a nicer form error. Its tests passed on 2026-12-03 against a stand-in game API. The block list lifts blocks, which the API applies to the live lobby at once; a new game password from the website ends that PID's connection (the API pushes it onto the server's sign-out list), while `splitsecpclive account` still announces it with a `passwords` notification (the API's direct push is not tried with the game; the game's own `ChangePassword` is not announced). A connection replaced by a newer sign-in or a password change is sent a PRUDP DISCONNECT; whether the game acts on it is not tried. Before that, the replaced game was only forgotten: it went on looking signed in, its packets dropped, until it signed in again and replaced the other. Reset mail uses the `smtp` mailer in the website's `src/smtp.rs` (no authentication; tested against a stand-in server, not a real relay) and needs a `queue:work` worker. The `log` mailer writes reset links to the log, so never run the worker with it. The public `/statistics` page (the numbers come from `src/stats.rs` here; the counts by mode and public/private were verified with the game on 2026-12-04, and the page updates live over SSE; capacity comes from `SPLITSECPC_RACE_PORTS`; countries are not counted). TOTP 2FA is in the website's `src/http/handlers/two_factor.rs` (not tried with a real authenticator app). Passkeys (`handlers/passkeys.rs`, webauthn-rs, which needs OpenSSL, so the website does not build natively on Windows) were tried with a software authenticator and Edge's virtual one, not with a real device. Still to do: the game's leaderboards (protocols 101/102, currently refused). "Sign in through Steam" (OpenID 2.0) is wanted there; it can't authenticate the game itself.

Game database and API (2026-12-03, deployed): the game server owns `accounts`, `blocks`, `server_state`, `daily_players`, `daily_stats` and `server_now` in its own database. `migrations/` creates them through `splitsecpclive migrate` (checksums, one migration at a time, an advisory lock against a second runner); the website never writes them. The cutover copied the tables with no players signed in; a game signed in and launched a lobby against the new database on 2026-12-04, after which the old game tables were dropped from the website's database. The website (`splitsecpclive/web`) and the tray app (`splitsecpclive/desktop`) are separate repositories; this one keeps the server and the protocol crate they share. Plan and endpoints: `docs/game-web-split.md`.

Open questions:

 * Across routers, the direct connection (without the race tunnel) may need NAT traversal.

## Plan

Agreed order:

1. ~~Test a race through the race tunnel over the deployed server.~~ Done, see Status.
2. ~~One `splitsecpclive-web` image for the web app and its migrations, replacing `-migrate`.~~ Done, and the website is now its own repository, image and Argo Application (`splitsecpclive/web`); a web deploy cannot rebuild or restart the game server.
3. Health checks that do not depend on each other. The game server checks itself: a `splitsecpclive health` command (exit status, for container probes; the image has no shell) and `GET /health` on the metrics HTTP listener (for an uptime monitor), both sending the game's opening packet to both server ports. The website has only its own `GET /up`, as in SledgeHammerTime. The deployment has to expose `/health` without making the metrics public, and should require several failures before restarting, which disrupts players.
4. Both tunnels in their own process and image, so that server deploys do not interrupt races: running races carry on while the lobby server is down, tunnel state survives its restarts, `SIGTERM` waits for race traffic to stop (with a maximum), real client IPs are still needed. Tell the deployment before the first split deploy.
5. OpenTelemetry traces (OTLP/HTTP, off unless an endpoint is set): one per game request with its database queries; no names, messages, addresses or keys.
6. Remove a blocked player from the host's private lobby by cutting their traffic in the race tunnel: stop forwarding between them and everyone else in it, take them out of the lobby and keep them out. Public lobbies stay unaffected, and so does a block by anyone but the host. First test, on a local server with two games in a lobby, what both do when one pair goes silent (assumed: they time out; they might hang or lose the whole lobby). A "lobby closed" notification alone did not make a game leave (tried on Back on Air's server with direct connections).

## Layout

 * `src/main.rs`: command line (`server`, `relay`, `account`, `migrate`)
 * `src/api.rs`: the website's private JSON API (game accounts, blocks, statistics)
 * `src/migrate.rs`: the game database's migrations; `migrations/` holds the SQL
 * `protocol/`: the crate shared with the tray app: `prudp` (packets), `rmc` (calls), `crypto`, `relay`, `describe` and `logging`
 * `src/server.rs`: authentication and secure servers
 * `src/matchmaking.rs`: lobbies, in memory
 * `src/accounts.rs`: game database accounts, game passwords, blocks, statistics and match history
 * `src/limits.rs`: rate limits
 * `src/tunnel.rs`: tunnel for patched games (`SPLITSECPC_TUNNEL=1`)
 * `src/racetunnel.rs`: tunnel for unpatched games; records matches and their private replay files
 * `src/raceprotocol.rs`: reads what the race tunnel carries, to count events and note anomalies; it must never hold traffic back. Format in `docs/race-protocol.md`
 * Tray app: github.com/splitsecpclive/desktop, its own repository and releases; uses the protocol crate from here by git tag
 * `mods/`: local debugging tools loaded into the game, never for public online play: `overlay` (in-game map, standings and projection), `telemetry-log` (datagram logger and the DLL injector), `local-state` (reads car state and the track graph from memory). Windows, 32-bit; each has a README with its build
 * `src/metrics.rs`: Prometheus metrics (`SPLITSECPC_METRICS`); label values must stay fixed strings, never anything about a player
 * Website: github.com/splitsecpclive/web, its own repository, crate, image and Argo Application; its own database, and the game server's API for game accounts, blocks and statistics

## Conventions

 * The tray app's repository (`splitsecpclive/desktop`) uses Conventional Commits; release-please turns them into versions, `CHANGELOG.md` and releases with Windows and Linux builds there. This repository and the website may use any message.
 * Log through `log_error!`, `log_warn!`, `log_info!` and `log_debug!` (`protocol/src/logging.rs`). `warn` is for anything we do not know exactly (unknown calls, messages, packets) and for refusals; `error` for failures; player activity is `info`, packet traffic `debug`. Above `debug`, never log a password key or a player's IP address: use `server::who`, and add what a new call says to `describe::details`.
 * Terms: "tunnel" is race traffic routed through the server; "relay" is everything else (the `relay` command, `protocol/src/relay.rs`). Back on Air's own names (`online_relay`, `relay.py`) stay as they are.
 * All schema changes are migrations: the website's are Laravel migrations in that repository's `database/migrations`, the game server's are SQL files in `migrations/` applied by `splitsecpclive migrate`. Neither app creates tables at runtime, and an applied migration is never edited: add the next one.
 * `cargo test` in the website repository needs `DATABASE_URL` pointing at a role with CREATEDB (each test gets a numbered copy of the database); with a scratch role its suite passed on 2026-12-03, against a stand-in game API in its `tests/support`.
 * Rust, with few external crates (in the game server). The original JavaScript experiment was deliberately replaced; it's only in git history.
 * Before finishing a change: `cargo fmt --check`, `cargo clippy --all-targets` and `cargo test`.
 * The captures in `protocol/src/prudp.rs` are real packets sent by the game and must round-trip byte for byte. Never edit them to make a test pass; add new ones as they are captured.
 * Mark protocol claims as verified (seen from the game) or assumed, in comments and docs.
 * Keep `README.md` in step with what actually works.
 * The setup relies on public DNS resolving `splitsecpclive.quazal.net` to `127.0.0.1`, which this project doesn't necessarily control. Keep the hosts file method documented.

Tried in the game by hand: both fields take at most 16 characters; typing `@`, `*` or `.` into the username field turns everything typed into asterisks until the field is emptied, so names exclude them. The password field takes them, other ASCII symbols and spaces.

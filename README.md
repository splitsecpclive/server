# splitsecpclive/server

**Split/Second Community Multiplayer Server**: a self-hostable multiplayer server and relay for [Split/Second](https://store.steampowered.com/app/297860/SplitSecond/), whose original servers were shut down relatively soon after launch.

> [!IMPORTANT]
> **You can sign in, open a public lobby and join it from a second game, invite another player into a private one and run a two-player race to its results over a LAN.** A two-player race between different networks has worked through the race tunnel; more players are untested. Every other signed-in player counts as your friend; removing one in the game's friends list blocks them, and adding them again by name unblocks them. Join notifications are experimental, there are no in-game leaderboards, and tunnelling race traffic is experimental. The website has a public match history (`/matches`) built from the races the tunnel carries.

This is an unofficial community project, not affiliated with or endorsed by Disney or Black Rock Studio.

The website's public `/statistics` page shows players and lobbies at the moment and daily totals for 30 days, without names; with peering enabled the homepage and statistics page also show the observer's live player and public-lobby counts for the other community servers. Game accounts linked to one website account count as one player. The game server records them (`src/stats.rs`). The operator's own accounts can be left out of the daily totals by adding their website user ID to `stats_ignored_users`, or a game account's PID to `stats_ignored_pids` (the live numbers still include them).

Website accounts can turn on two-factor sign-in with an authenticator app (`/security`), with recovery codes; it does not apply to signing in to the game. The authenticator secret is encrypted with `APP_KEY`, so changing that key breaks it.

Passkeys, added on the same page, sign in to the website without a password (and without the authenticator code). They are bound to the host in `APP_URL`, so moving the site breaks them, and they need a database session store (`SESSION_DRIVER=encrypted-database`, which the website uses to keep sessions' IP addresses and browsers encrypted, or `database`).

The website (a separate repository, [splitsecpclive/web](https://github.com/splitsecpclive/web)) links OpenSSL, so build it on Linux (on Windows, in WSL) with the OpenSSL development package installed.

The landing page video is made from a race recording with `python3 -I scripts/landing_video.py RECORDING resources/video STILLS START-END...` in that repository (needs ffmpeg).

## How it works

The game looks for its server at `splitsecpclive.quazal.net`, UDP port `31120`. That name currently resolves to `127.0.0.1` in public DNS, so the game talks to your own machine without being modified. You can answer it there with the server, or run the relay to forward the traffic to a server elsewhere:

```
Split/Second ──UDP──> server (127.0.0.1:31120)

Split/Second ──UDP──> relay (127.0.0.1:31120) ──UDP──> server (anywhere)
```

## Connecting your game

[How to connect](https://github.com/splitsecpclive/web/blob/main/resources/content/connect.md): the desktop app, a hosts file line or your own DNS server. The website's front page shows the same file, so edit it there. A race between two computers on one network has been finished with the hosts line; between networks it has not been tried, and the DNS way has not been tried.

## Desktop app

The tray app lives in its own repository, [splitsecpclive/desktop](https://github.com/splitsecpclive/desktop), with builds on its releases page. It runs the relay to `splitsecpc.live`, so an unmodified game goes online there. The first start copies it into your user folders, adds menu entries and starts it with your computer; the tray menu can switch that off and quit. `--stop` and `--uninstall` do what they say (for desktops without a tray). Another server can be set in its settings file (`~/.config/splitsecpclive/settings`, `%APPDATA%\splitsecpclive\settings` on Windows).

It has been used with the game on Windows (in a virtual machine) and Linux to create an account, sign in and send an invitation. Races through the deployed server's tunnel have been completed with it on two Linux machines. The Linux tray menu is untested.

## Building

You need Rust 1.88 or newer for the game server and a PostgreSQL server.

```sh
cargo build --release
```

The binary ends up at `target/release/splitsecpclive` (`.exe` on Windows).

## Accounts

The server keeps its own accounts in PostgreSQL, and owns those tables.

```sh
createuser splitsecpclive
createdb -O splitsecpclive splitsecpclive
```

Set `SPLITSECPC_DATABASE` to a PostgreSQL connection string if yours differs from the default (`host=/run/postgresql user=splitsecpclive dbname=splitsecpclive`). Create or update the tables with the command that ships with the server, before starting it and again after updating:

```sh
cargo run -- migrate
```

The website ([splitsecpclive/web](https://github.com/splitsecpclive/web)) keeps its own database (users, sessions, password resets, 2FA, passkeys) and never touches the game server's tables: it calls the game server's private API for game accounts, blocks and statistics. The game server therefore works when the website is down, and a website migration or deploy does not restart it. See `docs/game-web-split.md`.

The website's repository builds its own image: it serves on port 8000 (health check at `/up`), and runs the website's migrations when given `migrate --force`. The root `Dockerfile` here builds the game server, which runs the game migrations when given `migrate`.

With `BACK_ON_AIR_SERVER=host:port` set on the website, linking by key file also takes a name: if no account here matches, that server is asked whether the name goes with the key file, and the name is then reserved for the player here. It is sent only the name. Tried against this project's server only; ask whoever runs the other server before pointing the website at it.

On the website (`/register`), players can make a website account, create game accounts and get new game passwords, and link an account made from inside the game by entering its game password, or one made by [Back on Air](https://github.com/xenophobentx/back-on-air) with its key file and the Steam account linked by signing in with Steam (the file is read in the browser only; linking Steam through its OpenID sign-in fills the ID in, and needs `APP_URL` to be the public address), and unblock players their game accounts blocked. Password reset emails need `MAIL_MAILER=smtp` with `MAIL_HOST`, `MAIL_PORT` and `MAIL_ENCRYPTION` (`starttls`, `tls` or `none`; no authentication), and a queue worker (`queue:work`). Players can also sign in with Discord (`DISCORD_CLIENT_ID` and `DISCORD_CLIENT_SECRET`, callback `/auth/discord/callback`) or link it to an existing account from the dashboard, download everything the site and this server hold about them (`/security`), and delete their account: its game accounts are anonymized at once, and the website account 14 days later unless they sign in again or follow the emailed link.

```sh
splitsecpclive account YourName
```

This creates the account, or resets its password, and prints a new game password once. Names are case-sensitive, and the game's password field takes up to 16 characters. The names an AI car or a stand-in publishes are reserved and cannot be made into accounts (the 92 surnames in `data/ai-drivers.tsv`, `AI`, and `Stand-in`/`Stand-in N`): a real player must never look like one in a lobby or a replay, where the name is the only signal.

> [!WARNING]
> The game's protocol is weak. The database holds a key derived from each password, which is enough to log in as that user, so never reuse a password from elsewhere and keep the database private.

## Running

Release builds log warnings and errors only, which includes anything unrecognised; debug builds (`cargo run`) log everything. `SPLITSECPC_LOG=error|warn|info|debug` overrides either. `info` follows players by name and PID and says what each known call asked for. Up to `info`, no password keys or player IP addresses are logged (an address shows as a label like `client #1a2b3c`); unrecognised calls are printed raw, whatever they hold. `debug` adds every packet as bytes, from which both can be recovered.

Set `SPLITSECPC_METRICS` to a `host:port`, such as `127.0.0.1:9464`, to serve Prometheus metrics at `/metrics`. There is no authentication, so keep that port private. The series are described in their `HELP` lines and say nothing about individual players. No latency is measured between two games: through the tunnel it is roughly the sum of each game's round trip to the server (`splitsecpc_client_rtt_seconds`, which only covers the secure connection and login traffic, not the tunnel itself). The same listener answers `GET /health`: `200 ok` when both server ports answer the game's opening packet, `503` with what failed otherwise (in the tunnels process, `200` while it runs). Expose that path alone if an uptime monitor needs it. `splitsecpclive health [address]` makes the same check once and exits 0 or 1, for container probes.

Set `OTEL_EXPORTER_OTLP_ENDPOINT` to an OpenTelemetry collector's OTLP/HTTP address, such as `http://otel-collector:4318`, to send traces (plain HTTP only; `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES` work as usual). Each game call is one trace, named for what it does ("signing in", "creating a lobby"), with its protocol and method numbers, its outcome, and a span for each database query it made. Nothing about the player is in them: no names, parameters, addresses or keys. The friends-list polls a lobby sends twice a second are left out unless `SPLITSECPC_TRACE_POLLS=1`.

Set `SPLITSECPC_API` to a `host:port` and `SPLITSECPC_API_TOKEN` to a secret to serve the game server's private API, which the website uses for game accounts, blocks and statistics (`docs/game-web-split.md`). Every call carries `Authorization: Bearer` with that token; `GET /health` needs none. Keep it off the public internet: it can change game passwords. `GET /api/v1/status` gives the lobby and player counts, `GET /api/v1/state` gives every open lobby and registered player at once (the `splitsecpclive status` command prints it as tables; a second argument `raw` prints the JSON as answered), `POST /api/v1/lobbies/<id>/close` removes a lobby by force and ends its players' connections so their games drop out on their own (a "lobby closed" notice alone does not make a game leave), and `POST /api/v1/shutdown` asks the server to save its sessions and lobbies and exit, like `SIGTERM`.

**Terms:** a *tunnel* carries race traffic (game to game) through the server. The *relay* (`splitsecpclive relay`) forwards everything else, the game's traffic with the server.

Optional switches, each enabled by setting it to `1`:

| Variable | Effect |
| -------- | ------ |
| `SPLITSECPC_OPEN_REGISTRATION` | The game may create accounts and change passwords by itself (guest login), as Back on Air's `online_autologin` does. Anyone who can reach the server can then register |
| `SPLITSECPC_TUNNEL` | Tunnel race traffic for games patched with Back on Air (their `online_relay` setting), two ports above the main one (`31122`) |
| `SPLITSECPC_TUNNEL_ONLY` | With the above: never tell patched games where each other are, so all their traffic goes through the server. Not tried with the game yet |

`SPLITSECPC_STANDIN=1` enables the stand-in. It tops a public lobby up to the three players the game wants to start: two stand-ins beside a solo host, one beside two real players, and none once a third real player joins; they stay through the launch, so the game still counts the three it wants while starting, and a solo host can start a public race. The match and its replay keep only the real players. A stand-in's address is the host's (the host's race-tunnel port with the tunnel), so the game's probe reaches a real answering game. It turns join notifications on, since that notice is how the game learns about them. The game calls the launch method as soon as a public lobby exists, before anyone joins; it is answered as session registration, so the lobby stays open for players and the race starts between the games. Tried with the game: the stand-in is listed and probed as a third participant, and a whole two-player public race ran end to end on 2026-12-14 (join, countdown, race, results, rematch, leave; `docs/race-protocol.md`). With `SPLITSECPC_STANDIN_PEER=1` added (the tunnel in this process, or the separate tunnels process over its control connection), the stand-in instead gets a dedicated account and its own tunnel ports, answered by the server speaking the peer protocol itself (`src/fakestation.rs`): both PRUDP handshakes, the lobby objects a joining game sends, and the host's gather/race setup. It takes its object-ID block from the host's `0x0b` method RESPONSE to its own kind-0 IDGenerator events (not from the dataset-1 `0x02` broadcasts, which name every station's allocation). With `SPLITSECPC_STANDIN_AI=1` (set on the tunnels process too when it runs separately with `SPLITSECPC_TUNNELS`, where the stand-in code runs) the stand-in stays in the race at peer state 9 and drives its own car: when the track has a compiled recorded profile (`road_drive_profiles`, from our road maps + replays via `splitsecpclive drive rebuild`, see `docs/standin-driving.md`) it runs a closed-loop vehicle model over the per-sector track geometry and recorded per-car-model speeds, keeping its static stand-in name and the picked AI driver's car; otherwise it falls back to replaying the room host's own car state lagged per station (600 ms + 600 ms per station slot). Without AI mode the stand-in parks and quits the race at load as before. Stand-ins are always named from the fixed AI driver table (one reserved surname per station); their accounts keep the `Stand-in N` series, so `SPLITSECPC_STANDIN_PEER=1` alone is enough. Tried with the game, same run: it is listed, gathered and probed as a station.

**Virtual Stand-in friend (private lobbies):** with `SPLITSECPC_STANDIN_INVITES=1` added to `SPLITSECPC_STANDIN_PEER=1` and a race tunnel, every signed-in player's friends list also shows a virtual entry named `Stand-in` (fixed sentinel PID `0x00FFFFFE`, status Online; not an account). Fake stations (pool stand-ins and seat warmers) are never listed as friends. In a private lobby, inviting that entry (`InviteParticipants` `0x15/5`) auto-accepts on its behalf and adds one free pooled stand-in per invite (published under its normal AI surname, with the same station, probe, and race path as public stand-ins); invites in public lobbies and in a full lobby are refused. Stand-ins invited into a private lobby stay through refreshes and rematches until a real player takes a full lobby's slot or the inviter removes the friend. Selecting a stand-in in the lobby player list shows "Add to Friends" because it is not a friend; the server resolves its published surname to its station PID and treats `AddFriend`/`RemoveFriend` on it as a host-only eject of that specific stand-in (non-hosts and public lobbies are ignored, and nothing is written to `blocks` or friendships). Removing `Stand-in` in the friends list (`0x14/7`) leaves the entry listed (nothing is written to `blocks`) and, when the private lobby's host does it, ejects that lobby's most recently added stand-in (one per removal; a guest's removal changes no lobby). No migration, saved-state, wire-format, or tunnel change; live-tested with the retail game (2026-12-17): the list shows only `Stand-in`, inviting adds a pooled stand-in, Remove Friend ejects it while `Stand-in` stays listed, and inviting again works.

**Seat-warmer public lobby:** with `SPLITSECPC_SEAT_WARMER=1` (and `SPLITSECPC_RACE_TUNNEL` set) the server pre-hosts one public lobby per game mode by default (race, elimination, survival) with a fake host station (`src/fakestation.rs` host role), publishing a map chosen by the server: `SPLITSECPC_SEAT_WARMER_MODE` (`all` default; or `race`, `elimination`, `survival` for one), `SPLITSECPC_SEAT_WARMER_TRACK` (a fixed track id 0-14 valid for the mode; unset picks the mode's track with the fewest folded non-skipped `road_matches`, preferring a track no other active seat warmer hosts, and re-checks each idle pre-hosted lobby every 5 s so it switches to whichever track needs map data next without a restart; `road_matches` are added when races fold), `SPLITSECPC_SEAT_WARMER_DIFFICULTY` (0-2, default 1) and `SPLITSECPC_SEAT_WARMER_GRACE_SECS` (default 4). The fake host answers a real guest's station join as station 1, sends the lobby objects and the chosen map, and after the guest has synced and stayed the grace period it sends PRUDP DISCONNECT and leaves the lobby; the guest game then takes host ownership as when a real host leaves. The former seat-warmer station is retired completely (its PID is not reused in the guest's next lobby: the guest game caches it and skips the NAT probe for its new station URL, so behind a relay that stand-in never syncs) and the server waits up to 20 s for the guest's own lobby: when the guest registers a public lobby its stand-in top-up skips the usual 12 s delay, so on joining it is immediately topped up with two fresh AI stand-ins (their `NAT` 2 probe requests are spaced 400 ms apart), and the AIs leave as real players arrive (none once three real players are in). If the guest creates a private lobby or no public lobby appears, another pre-hosted lobby for that mode is armed once the wait ends, and whenever a seat-warmer lobby is missing, there is no real public lobby of that mode open (a real public lobby always wins), and no failed-creation retry (5 s) is pending. The pre-hosted lobby takes one real guest and is not topped up with guest stand-ins. A player car change in the lobby needs no name or player-setup update: the stand-in follows the car by resending its class-25 dataset 2 (or, with `SPLITSECPC_STANDIN_AI=1`, the picked AI driver's car chosen from the room seed, difficulty and every peer's latest car, sent to every established session) under the same static pool name, and freezes it at peer state 7. Live-verified with the retail game (`docs/race-protocol.md` "Seat-warmer host station"); it uses the same PRUDP/NetZ peer code as the stand-in station. `STATE_VERSION` 8 saves the per-mode seat warmers and 9 a stand-in's ID blocks; the control greeting is now `SSTC\x05`, so the lobby server and tunnels must run the same image.

**Peering with another server:** set `SPLITSECPC_PEERS=revised=live.splitsecond.dev:31120` (a comma-separated list of `[label=]host:port`; empty or unset keeps peering off) together with `SPLITSECPC_RACE_TUNNEL`. The server then shadows local players on the peer, mirrors friends and public lobbies both ways, lets players join across, and tops up the peer's public lobbies with this server's stand-ins over the race tunnel. Set `SPLITSECPC_PEER_ALLOWLIST` to a comma-separated list of local account names (case-insensitive) to let only those accounts trigger peering: unlisted accounts are shadowed only while in a lobby with a listed one, and only local public lobbies containing a listed account are mirrored; with no listed account signed in, peering is idle except for a read-only watch (friends list at most once a minute, nothing mirrored or joined) while stand-ins are hosted, so a public lobby holding a listed player on the peer can still be topped up. The host name in a public lobby's description also counts as a listed player, so Back on Air (whose friends list is always empty) is watched too; give its relay with `SPLITSECPC_PEER_RELAY_<LABEL>=host:port` so the observer registers a virtual station and sees the relay pool its patched clients play in (those relay-pool lobbies are counted in the live peer numbers but not mirrored or topped up until the relay is bridged). Peer passwords default to `password` and can be overridden per label with `SPLITSECPC_PEER_PASSWORD`/`SPLITSECPC_PEER_PASSWORD_<LABEL>`. Back on Air's rendezvous server is supported too: missing shadow accounts are created through its guest flow, invalid local names get a deterministic valid form, and its always-empty friends list is handled by discovering players from lobby owners/participants as `Player <pid>`; its patched tunnel/VIP relay stations are not bridged yet. See `docs/peering.md`.

Stop the server with Ctrl+C, `SIGTERM`, or `POST /api/v1/shutdown` (with the API token) and it saves its sessions and lobbies to the database; started again within five minutes, it carries on with them, including public lobbies and their stand-in. Games in a lobby carried on through a stop of about 6 seconds; a race through a restart has not been tried since a fix for games that stopped sending afterwards. A server that is killed or crashes loses the state, and signed-in games hang until closed.

**Race tunnel for unpatched games:** players normally send race traffic directly to each other. Set `SPLITSECPC_RACE_TUNNEL` to the server's IPv4 address, as players reach it, to carry that traffic through the server instead, on UDP ports `31200` to `32767`, which must be reachable. It only sends to the addresses players are signed in from, frees ports when they leave and limits each port's rate. It also watches what passes, without dropping or changing it: power plays, wrecks and takedowns are counted in the metrics, and traffic unlike any seen from a game is counted and logged (see `docs/race-protocol.md`; not yet run against a live game). A two-player race between different networks has worked. The server must see players' real IP addresses.

**Seat warmer as race host (experiment; two real players and two AI cars raced, and started a second race, on 2026-12-22):** with `SPLITSECPC_SEAT_WARMER_HOST=1` added to `SPLITSECPC_SEAT_WARMER=1`, the seat warmer does not leave after the grace period; it stays the host and takes its guests through a 35 s countdown, the race and the results back to the lobby, then again (`docs/server-host.md`). It puts a stand-in in the lobby first (needs `SPLITSECPC_STANDIN_PEER=1` and the tunnel in this process), so a single real guest is the third player (it leaves when a second real one joins; not yet seen with the game). `SPLITSECPC_SEAT_WARMER_AI=<count>` creates up to that many AI cars (one fewer for each real player after the first) in the free grid slots and hands them all to the first guest, whose game drives them. The finishing order is stored with the match and returned as `standings` by `GET /api/v1/matches`, with the games' own finish times. The host's own car stays parked under the track but shows in the game's in-race position list. Each race moves on to the next track unless `SPLITSECPC_SEAT_WARMER_TRACK` fixes one (not yet seen with the game), and a restart during a race is not handled.

**Road map feed (experimental):** with `SPLITSECPC_MAP_FEED=1` the race tunnel answers a signed-in player whose overlay asks for the solved road map of the track they are racing on (`src/mapfeed.rs`; during a race, the map `live.rs` rebuilds from the race so far, unless the stored one covers more), so the overlay can draw it over the game's own track graph. Off by default. An overlay only asks after its hello on the auth or secure port is answered (`src/hello.rs`), as an older server would pass the request on to the other player. A tunnel run as a separate process needs the same setting as those.

**Tunnels in their own process:** `splitsecpclive tunnels` runs both tunnels (the race tunnel, and the patched-game tunnel with `SPLITSECPC_TUNNEL=1`) apart from the lobby server, so the lobby server can be restarted or deployed while races go on. Start the lobby server with `SPLITSECPC_TUNNELS` set to the tunnels' control address and both with the same `SPLITSECPC_TUNNELS_TOKEN`; the lobby tells the tunnels who is signed in and which matches run, and sends the whole list again whenever it connects, so either can restart. The tunnels process takes `SPLITSECPC_RACE_TUNNEL`, `SPLITSECPC_REPLAY_DIR`, `SPLITSECPC_METRICS` and the database like the server, plus `SPLITSECPC_TUNNELS_CONTROL` (where to listen, default `0.0.0.0:9466`; keep it private), `SPLITSECPC_TUNNEL_LISTEN` (default `0.0.0.0:31122`), and `SPLITSECPC_LOBBY_API` with `SPLITSECPC_API_TOKEN` (the lobby's API, which says whether two patched games may talk). On `SIGTERM` it waits until no race has sent anything for 20 s, at most `SPLITSECPC_TUNNELS_DRAIN` seconds (default 600), then saves and exits; `splitsecpclive tunnels stop` asks the same (for Windows). Without `SPLITSECPC_TUNNELS` the server runs the tunnels itself, as before. Tried locally with two games in a lobby, and deployed; not yet tried with a race.

Set `SPLITSECPC_RACE_PORTS` to how many of those ports the deployment exposes, so the statistics page can show the capacity: one player per seven ports, since a full eight-player lobby needs seven tunnels per player. For example, `1568` ports are 224 players. Unset or zero means the capacity is unknown.

**Saved state is encrypted:** on a restart the lobby server and the tunnels process save the signed-in games, with their IP addresses, to the `server_state` table, and take them back on the next start (within 5 minutes; the row is deleted either way). Set `SPLITSECPC_STATE_KEY` to 64 hex digits (`openssl rand -hex 32`), the same for both processes, and the saved state is sealed with ChaCha20-Poly1305 (`src/sealed.rs`). Without it the state is stored in the clear and a warning is logged; a sealed state that cannot be opened (another key, or none) is dropped and the games sign in again.

Set `SPLITSECPC_REPLAY_DIR` to a private directory to record each tunneled race there. The server writes each datagram to one private file per match as it arrives, so an interrupted match still leaves a readable recording; the database stores the match's mode, map, players, cars and the file's size and SHA-256, and the website's `/matches` page shows them. A match with a replay also gets a `/matches/{id}` viewer: the server decodes the car updates into positions and the page draws them on a timeline. A race still under way can be watched on that same page as it happens (a moment behind the cars, with the road map the server builds from the race so far — a track nobody has raced before grows its first, provisional map during its first race); public races and open public lobbies are listed together under "Live now", private ones are watchable only by their link, since match IDs are UUIDs (migration `0007_match_uuid.sql`; older numeric links still resolve). Set `SPLITSECPC_NO_LIVE=1` to turn live viewing off. The files hold the games' own join messages, station addresses included, so they are never served; the API returns only the metadata and decoded frames. Without this variable, matches are still recorded, but without a replay file. Keep the directory private: it holds the players' own race traffic.

Set `SPLITSECPC_NOTIFICATIONS=1` to tell players when others join or leave their lobby. It is off by default because the message layout is unverified, but `SPLITSECPC_STANDIN` turns it on: the stand-in exists for the game only as a join notice.

Players connect to each other directly for races, on UDP port `9103` in the LAN setup tested so far, so their firewalls must allow it.

```
splitsecpclive server [listen]          default: 0.0.0.0:31120
splitsecpclive relay <remote> [listen]  default: 127.0.0.1:31120
splitsecpclive account <username> [-]   with -, reads the password from standard input
splitsecpclive migrate                  create or update the game database
splitsecpclive drive rebuild <track|all>
                                         compile recorded AI driving profiles
                                         (needs the database and
                                         SPLITSECPC_REPLAY_DIR)
splitsecpclive tunnels                  run the tunnels apart from the server
splitsecpclive tunnels stop             ask them to stop once races have ended
splitsecpclive health [address]         exit 0 if both server ports answer
```

The server uses two UDP ports: the one given (authentication) and the next one up (secure server), so `31120` and `31121` by default. The relay forwards both.

 * **Server on the same machine as the game:** `splitsecpclive server`
 * **Server elsewhere:** run `splitsecpclive server` there with both ports reachable, and `splitsecpclive relay your.server.example:31120` on the machine running the game. The server tells the game to find the secure server at `SPLITSECPC_ADDRESS` (default `127.0.0.1`, which is right when using the relay)

Then launch Split/Second, go online and sign in.

### If the game doesn't reach you

Some routers and DNS resolvers refuse public answers that point to `127.0.0.1` (DNS rebind protection), and whoever controls `quazal.net` could change the record. In either case, add this line to your hosts file (`C:\Windows\System32\drivers\etc\hosts` on Windows, `/etc/hosts` on Linux):

```
127.0.0.1 splitsecpclive.quazal.net
```

## Helping out

The most useful thing right now is a log of what the game asks for. Run the server with `SPLITSECPC_LOG=debug`, use the online menus, and open an issue with the output; lines containing `TODO` are the unimplemented parts. Debug logs include IP addresses, usernames and session data, so remove what you don't want to publish.

## Protocol notes

The game uses Quazal Net-Z for (at least) its online features, and speaks PRUDP v0. The handshake packets are 15 bytes long:

| Bytes | Description |
| ----- | ----------- |
| 1     | Source virtual port
| 2     | Destination virtual port
| 3     | Type (low 3 bits) and flags (high 5 bits)
| 4     | Session ID
| 5-8   | Packet signature
| 9-10  | Sequence ID (little-endian)
| 11-14 | Connection signature (SYN and CONNECT)
| 15    | Checksum

**Checksum:** add up all complete little-endian 32-bit words of everything before the checksum byte. Then add the four bytes of that sum and any leftover bytes to `0xd2`, keeping the low 8 bits. `0xd2` was derived from captured packets.

Values of byte 3 seen so far:

| Value  | Meaning |
| ------ | ------- |
| `0x20` | SYN, wants an acknowledgement
| `0x08` | SYN acknowledgement (the game sent this when its own SYN was echoed back to it)
| `0x31` | CONNECT, reliable, wants an acknowledgement

### After the handshake

Verified against the game:

 * `DATA` packets carry a fragment ID, then a payload encrypted with RC4 key `CD&ML` (each packet on its own). The first decrypted byte is `0` when uncompressed
 * Requests are Quazal RMC calls: size, protocol ID with the high bit set, call ID, method ID, parameters
 * `Login` (protocol `0x0a`, method 1) sends only the username. The reply holds a ticket sealed (RC4 + HMAC-MD5) with the password MD5-hashed `65000 + PID % 1024` times
 * `RequestTicket` (`0x0a`, 3), then a `CONNECT` to the secure server with the ticket, then `Register` (`0x0b`, 1)
 * `GetDetailedList` (friends, `0x14`, 10) is requested repeatedly afterwards
 * Hosting a public race uses MatchMaking (`0x15`): `FindByType` (17) for `ATVGameSession`, then `RegisterGathering` (1), `Participate` (11), `LaunchSession` (26) and `UpdateGathering` (4)

### Captures

From the original experiment, which echoed packets back to the game with the virtual ports swapped. `RECV` is what the game sent.

```
RECV <<< 3f3120000000000000000000000062
SEND >>> 313f20000000000000000000000062
RECV <<< 3f310800000000000000503b4c7697
SEND >>> 313f0800000000000000503b4c7697
RECV <<< 3f31310d503b4c760100503b4c761b
```

```
RECV <<< 3f3120000000000000000000000062
SEND >>> 313f20000000000000000000000062
RECV <<< 3f3108000000000000002bc037bd29
SEND >>> 313f08000000000000002bc037bd29
RECV <<< 3f3131222bc037bd01002bc037bd54
```

```
RECV <<< 3f3120000000000000000000000062
SEND >>> 313f20000000000000000000000062
RECV <<< 3f31080000000000000004eb55f684
SEND >>> 313f080000000000000004eb55f684
RECV <<< 3f31310c04eb55f6010004eb55f6f5
```

## Roadmap

 * Two-player public races. A public lobby calls the launch method as soon as it exists, before anyone joins; answering it keeps the lobby open (the race itself starts between the games). `SPLITSECPC_STANDIN` tops a public lobby up to the three participants the game wants (two beside a solo host, one beside two real players) and keeps them through the launch, so the game's count reaches three and a solo host can start. Tried with the game: the stand-in is listed and probed, and a whole two-player public race ran end to end on 2026-12-14
 * Verify notifications (the game answers them; whether they are required is untested), and a stored friends list (Add and Remove currently block and unblock)
 * Test the race tunnel with more than two players
 * Start a public race with three players, on this server (also untested on the other two)
 * The game's leaderboards (protocols 101 and 102, currently refused)
 * Operator tools to disable or delete an account (the terms allow it; today it means the private API's anonymize call or the database)
 * Lap and finish times in match history and replays (the clock in each car's game mode data, not yet decoded)
 * A live view of a race under way on the website
 * Discord presence, invites and joins through the tray app (Discord Social SDK)

## Thanks

 * [xenophobentx/back-on-air](https://github.com/xenophobentx/back-on-air) (MIT): the matchmaking, connection, delivery, account creation, rate limit and tunnel behaviour is ported from its replacement server. It is also a patch for the game with its own online server
 * [Kinnay/NintendoClients](https://github.com/Kinnay/NintendoClients) and its wiki (PRUDP, RMC, Kerberos)
 * [michal-kapala/acb-rdv](https://github.com/michal-kapala/acb-rdv), for the formats of the older PC games
 * [dead-game-entrepreneurs/quetzal](https://github.com/dead-game-entrepreneurs/quetzal), for the older friends protocol

## License

[MIT](LICENSE)

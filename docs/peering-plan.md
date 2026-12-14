# Peering plan — federation with Revised servers (issue #6)

Status: plan only, not implemented. Date: 2026-12-13.
Issue: <https://github.com/splitsecpclive/server/issues/6>

## 1. Requirement restated

Currently the server only runs standalone: players signed in to it only see each
other. Revised is a more mature community project with a more active playerbase.

Peering mode, configured with a **list of peer servers**, should make a player
connected to either server show up as a player on both, while our server still
acts as a relay for its clients for match recording. A local player must be
able to join lobbies in either server's set (peer-hosted or locally hosted).

Hard constraint from the issue: **no players connected on our side = no
connections opened to peers.** Only traffic for actively present local players
flows upstream, and race traffic is tunnelled through our server so matches
involving our players are recorded.

Revised specifics that shape this (corrected 2026-12-13): Revised accepts any
player name with the literal password `password` and **creates no accounts**.
There is no account provisioning or operator-consent gate for logging in as a
client; a peer connection is an ordinary ephemeral client session. Compatibility
questions (ticket form, formats, duplicate-name behaviour, rate limits) remain
Phase-0 spike items, but they are technical, not permission, questions.

## 2. Relevant current architecture (verified in source)

- Auth (default 31120) and secure (31121) are separate `Server` instances
  sharing `Config { matchmaking: Mutex<Matchmaking>, accounts, … }`
  (`src/server.rs:113`, `src/server.rs:1624`). `Login` returns PID plus a
  Kerberos-sealed ticket; secure `CONNECT` validates the ticket
  (`check_ticket`, `src/server.rs:870`); `Register (0x0b/1)` stores station
  URLs (`src/matchmaking.rs:511`).
- Everybody signed in is a friend unless blocked (`friends_of`,
  `src/matchmaking.rs:641`). Lobbies are in-memory `Gathering`s whose
  `id/owner/host` are rewritten server-side at `RegisterGathering`
  (`src/matchmaking.rs:1180`). Public-lobby discovery is `FindByType (0x15/17)`;
  joining is `Participate (0x15/11)` or `AcceptInvitation (0x15/6)`;
  `GetParticipantsURLs (0x15/16)` returns station URLs tagged `PID=<pid>`.
- **The server is server-only.** There is no PRUDP client anywhere.
  `Server::handle/connect/data` (`src/server.rs:336,793,962`) is the mirror
  image of what a peer client must implement. The `protocol/` crate already
  provides the packet codec, RC4 payload cipher, `derive_key/seal/open`, and
  RMC encode/parse needed to build one.
- Race tunnel: one UDP port per ordered `(viewer, target)` pair.
  `stations_for()` hands the viewer a tunnel URL
  (`src/matchmaking.rs:549`, `src/racetunnel.rs:862,1100`). Forwarding only
  accepts packets from the viewer's signed-in address and only sends to
  signed-in/`seen` addresses — a peer player satisfies neither, so the tunnel
  needs an explicit, vetted extension (§5.3). Recording (`Table::watch`,
  `src/racetunnel.rs:283`) is keyed by PID and already captures setup/car data
  seen before `start_match` via its `pending` map.
- Precedents to reuse: **stand-ins** (`src/matchmaking.rs:204-360`,
  `src/fakestation.rs`) — synthetic participants injected into lobbies, a pool
  of dedicated accounts, join notifications forced on, exclusion from match
  rows/stats; the **separate tunnels process** (`src/tunnelcontrol.rs`) —
  stand-in peer mode used to be refused there ("the separate tunnels process
  cannot answer for it") and now works over the control connection: the lobby
  sends the stand-in stations it allocates (ENABLE_FAKE / FORGET_STANDIN /
  SET_STANDIN_PEERS, kept in the lobby's snapshot so a restarted tunnels
  process is brought back in step); a peer uplink only forwards between
  sockets the tunnels process owns, so peering supports the separate tunnels
  process in v1 by extending `tunnelcontrol` (section 5.3); the secure server's
  500 ms `tick()` (`src/server.rs:719,1466`) is
  where peer events are applied, because blocking call answering freezes games
  (`src/server.rs:598`).
- Database: `match_players.pid` and `blocks` have no FK to `accounts`
  (`migrations/0001_game.sql:35`, `migrations/0004_matches.sql:26`), and
  `matches()` already `LEFT JOIN`s accounts with
  `COALESCE(username, pid::text)` (`src/accounts.rs:1244`). Synthetic PIDs fit
  in `i32`; they need a name source (`peer_players`, §7).
- Revised behaviour (live-tested 2026-12-05, `ssr-functionality-matrix.md`):
  any name + `password`; all signed-in players appear in the friends list;
  invites and public/private lobbies work; race traffic is direct P2P between
  games (no race tunnel). A scripted protocol client (Back on Air's) has
  already driven it, so client-mode peering is viable.

## 3. Recommended design: shadow per player + synthetic mirrors

Peering must work against stock Quazal servers by speaking the game protocol
as a client, because Revised's server is unpublished.

- For each locally signed-in player, open one upstream secure connection per
  peer, logged in under that player's name (exact name by default; see §6).
  That shadow *is* the player on the peer: visible in their friends list, able
  to host, join and invite there.
- For each peer, one **observer connection** (ephemeral login, ideally not
  `Register`ed so it does not appear as a player) polls presence and lobby
  lists while at least one local player is present.
- Peer players are represented locally as **synthetic participants** with
  synthetic PIDs/GIDs, inserted into the same `names/stations/gatherings`
  structures stand-ins use — so `friends_of`, `FindByType`, invites and
  `GetParticipantsURLs` mostly work unchanged.
- Race traffic between a local game and a remote game is forwarded by our
  race tunnel (§5.3), so recording works in both hosting directions. Local
  games always authenticate to our server; accounts, blocks and website
  integration stay local. The desktop `relay` is unaffected.

Rejected alternatives: (a) transparent UDP proxy of auth/secure to a chosen
peer (the `protocol/src/relay.rs` model) — a client binds to one upstream
only, loses local accounts/blocks/identity, and presence cannot merge both
sets; (b) one bridge account per peer — cannot appear as, host as, or join as
each individual player; (c) a new federation protocol — impossible against
Revised's unpublished server.

## 4. Configuration

| Variable | Meaning |
|---|---|
| `SPLITSECPC_PEERS` | Comma-separated peer auth addresses, e.g. `live.splitsecond.dev:31120`. Unset/empty = standalone (default behaviour unchanged). Cap at 8 in v1 (warn and ignore extras). |
| `SPLITSECPC_PEER_PASSWORD` | Password for shadow/observer logins (default `password`, Revised's public literal). One password for all peers in v1. |

Preconditions for enabling (warn and stay off otherwise):
`SPLITSECPC_RACE_TUNNEL` set and notifications forced on. The race tunnel may
run in-process or as the separate `tunnels` process (`SPLITSECPC_TUNNELS`);
both are supported in v1, the separate process via the extended
`tunnelcontrol` protocol (§5.3), using the same exposed race-tunnel port
range for uplinks. The secure address/port are taken from each peer's
`Login` reply rather than assuming `port+1`.

## 5. Core mechanisms

### 5.1 Upstream client (new `src/peerclient.rs`, transport only)

Mirror of the server handshake: SYN (src `0x3f`, dst `0x31`) → SYN-ACK body is
the server signature → CONNECT (seq 1, body = our 4-byte signature +
payload) → reliable DATA (fragment byte, `pack()`, retransmit after 1.5 s up
to 8 tries like `src/server.rs`), in-order reassembly with an ahead-buffer,
ping ACKs, 64 KiB message cap. Flow: auth `Login(name)` → parse
`(pid, ticket, secure_url)` → `RequestTicket` → secure CONNECT with the ticket
payload (open the ticket with `derive_key(password, pid)`; build the
`seal(session_key, pid, conn_id=1, challenge)` check — our server accepts two
wire forms, `src/server.rs:876`; which form Revised accepts is a Phase-0 item)
→ `Register(urls)`. Provide a `call(protocol, method, params)` API with
call-ID matching, error-code surfacing, and a 5 s timeout that drops the
connection. Inbound server calls (`0x0e/1` notices, `0x03/2` probe initiation)
dispatch as events; answer `success(&[])`. Unit-test against an in-process
`Server` over loopback UDP (pattern follows `src/server.rs:2021`).

### 5.2 Peer manager thread (new `src/peer.rs`)

A single thread owns all upstream sockets (observer + shadows), processes a
FIFO intent queue, and emits events on an mpsc channel. It never holds the
matchmaking lock during upstream peer waits (brief tunnel
allocation/control calls follow the existing synchronous `PORT` pattern);
lock order remains Matchmaking → tunnel table only.

Intents (non-blocking `try_send` from server hooks / matchmaking):
`Present{pid,name}`, `Gone{pid}`, `MirrorCreate/Update/Launch/Close{local_gid,
gathering}`, `Participate{local_pid, local_gid}`, `Leave{…}`,
`Invite{from, local_gid, guests, msg}`, `CancelInvite{…}`, `Decline{…}`,
`SetState{local_gid, state}`. The manager resolves local↔remote GIDs itself
(single-threaded ⇒ causal order: create before participate).

Events (drained in secure `tick()`, ≤500 ms latency, then `send_notices()`):
`PresenceUpsert/Remove{peer, remote_pid, name}`,
`MirrorOutRemote{local_gid, peer, remote_gid}`,
`GatheringInDiscovered/Updated/Removed{…}`,
`ParticipantsChanged{local_gid, present_remote_pids}`,
`Invitations{local_pid, [(remote_gid, msg)]}`,
`Probe{local_pid, url}` (required: the peer server's NAT traversal asks a
player to probe others exactly as ours does, and `Tunnel probe: ask every
named target, not just the first` (`2f516f9`) confirms probes are core — the
shadow receives `0x03/2` and relays it to the local game with the uplink
URL, one call per target, mirroring `server::probe`),
`PeerUp/Down{peer}`.

Refcount/idle rule: shadows are created on `Present` and torn down on `Gone`;
the observer connects on the first present player and disconnects — removing
all synthetics — when the count reaches zero. There is no upstream traffic at
all while no local player is present. Polling starts around presence 2 s,
gatherings/participants 1–2 s, invitations per shadow 2 s, adjusted to
whatever peer rate limits Phase 0 reveals.

Loop prevention: the manager tracks every shadow's remote PID per peer and
filters those PIDs (and gatherings owned by shadows that mirror ours) out of
re-mirroring. Synthetic players never spawn shadows, so two of our servers
peering at each other cannot echo presence or lobbies.

### 5.3 Race-tunnel extension (`src/racetunnel.rs`)

- `peers: HashMap<synth_pid, PeerEndpoints { candidates, seen }>` and one
  **uplink port per local player** (`uplinks: HashMap<local_pid, Uplink>`),
  allocated from the same 31200+ range. A shadow's `Register` URL on the peer
  is its uplink URL — the single address every remote game gets for that
  player, independent of pairing.
- `stations_for(local, synth)` returns a normal pair-port tunnel URL (existing
  code path once `known()` includes peers). Local→remote datagrams go out via
  the uplink socket to `peers[synth].seen` or the first candidate. Candidates
  are endpoints parsed from the peer's `GetParticipantsURLs`/`RequestURLs`
  (tagged `PID=`), never invented.
- Remote→local datagrams arrive on the uplink: demultiplex by source address
  matching a candidate/`seen` for that local player (games use one station
  socket, so the source should equal the registered seen address — the key
  Phase-0/3 spike assumption) → synthetic viewer PID → `watch(synth_pid, …)`
  for recording → forward via the pair socket to the local game. Source-check
  exemptions mirror the fake-station exemption (`src/racetunnel.rs:1141`);
  per-port rate buckets apply unchanged.
- **Address retargeting across the peer boundary (required, not optional):**
  `06d47a0` and `518f802` show station addresses travel inside packet
  payloads (whole unfragmented bundles and single `0x15` relay packets), and
  the tunnel already rewrites the local player's direct address to the
  pair-port URL for real peers. Peering must extend the same rewriting both
  ways:
  - **local → remote:** station data sent up the uplink (and in any direct
    path) names the local player by the address the receiving remote game
    reaches them on — by default the uplink URL, or that receiver's pair-port
    URL where forwarding gives us the receiver (below).
  - **remote → local:** station data relayed from a remote game to a local
    game names each synthetic player by the pair-port URL, never its direct
    address, so the local game opens its station session (and the session is
    recorded) instead of a direct peer session it ignores.
  - Both forms need handling: rebuild bundle members and single NetZ packets
    with the body replaced and both checksums redone, exactly as the two
    commits do for the local player; streams to or from the player itself
    stay untouched.
  - Because retargeting happens while forwarding, pair ports may have to be
    opened outside `stations_for` (the `ensure_pair_port` pattern from
    `06d47a0`: allocate, bind, spawn the forward thread from the forward
    path). This also allows using **pair ports as the primary reachability
    mechanism** — each receiver's station data points at its pair port — with
    the uplink as the single registered address for peers that ignore
    embedded station data and the fallback demux path above. That reduces
    reliance on the source-address assumption (§9).
- **Port accounting (capacity figure):** one uplink is held per shadowed
  local player from sign-in, shared across all peers and remote players (no
  per-peer multiplier; synthetic players hold no uplinks). The website's
  capacity is `SPLITSECPC_RACE_PORTS / 7` today — seven pair ports per player
  in a full eight-player lobby (`race_capacity()`, `src/server.rs:1544`) —
  which would overstate effective capacity while peering holds uplinks. So
  when peering is actually enabled, the divisor becomes **8** (7 pair ports
  + 1 uplink per counted player, worst case all counted players signed in
  and racing): e.g. 1568 exposed ports displays **196** instead of 224. With
  peering off or disabled by its preconditions it stays 7, and unset/zero
  `SPLITSECPC_RACE_PORTS` still displays 0 (unknown). No new external ports:
  uplinks come from the already-exposed race-tunnel range.
- New `RaceTunnels` trait methods (`enable_peer_uplink`,
  `set_peer_endpoint`, `forget_peer`), implemented by both tunnel forms:
  - In-process `RaceTunnel` allocates/logs the uplink directly.
  - `RemoteTunnels` forwards them over `tunnelcontrol` with new frames
    (`ENABLE_PEER_UPLINK(local_pid) -> port`,
    `SET_PEER_ENDPOINT(synth_pid, candidates)`, `FORGET_PEER(synth_pid)`),
    in the same synchronous request/response style as the existing `PORT`
    frame. The `Snapshot` re-sent on every (re)connect
    (`src/tunnelcontrol.rs:103-136`) gains `peers` and `uplinks` — including
    uplink port numbers, so a tunnels-process restart rebinds the same
    uplink URL already registered on the peer (and the manager re-registers
    if a number genuinely cannot be rebound). The snapshot already persists
    through the lobby's saved state (`RemoteTunnels::save/restore`,
    `src/tunnelcontrol.rs:312-319`); no database change is needed. Synthetic
    participants already fit `START_MATCH`'s PID list, so recording via
    `watch` is unchanged in both forms. The frames join the versioned
    protocol after the live-viewing change (`6105e8d`: greeting `SSTC\x02`,
    `LIVE_POLL`/`LIST_LIVE`), so lobby and tunnels must be upgraded together
    as usual; older tunnels processes reject the newer greeting.
  - Trust boundary: endpoint frames are only accepted on the authenticated
    lobby↔tunnels control connection (already token-gated), and the manager
    only sets endpoints parsed from authenticated peer gathering responses
    for synthetic participants. An unreachable tunnels process makes uplink
    allocation fail and shadow registration retry/log — local play continues
    (the existing `PORT` behaviour).

### 5.4 Matchmaking changes (`src/matchmaking.rs`)

- Registries mirroring the stand-in section: `peer_players`,
  `peer_gatherings_in/out`, and predicates `is_peer_pid/is_peer_gid`.
- Mirror-in: observer discovery creates a local `Gathering` with synthetic
  owner/host and starts its match immediately (registration semantics, like
  local `LaunchSession`) so tunnel pending-capture and replay work for
  remote-hosted races. Participant diffs are poll-applied with join/leave
  notices to local real participants; a `FindBySingleID` poll propagates
  tail/settings/owner changes.
- Mirror-out: `RegisterGathering/UpdateGathering/LaunchSession/Unregister/
  SetState` from a local owner are relayed via the owner's shadow on each
  peer; joins/leaves are relayed via each player's shadow.
- Joins of synthetic gatherings are **optimistic**: `Participate` succeeds
  locally at once, the upstream join is async, failure rolls back with
  `NOTIFY_GONE`. (A synchronous upstream call under the matchmaking lock
  risks the >0.6 s freeze described at `src/server.rs:598`.)
- Guards: `refresh_standin` skips synthetic-GID gatherings; `friends_of`
  hides synthetics from tunnelled (patched) viewers (`same_pool` already
  hides mirror-in lobbies from them in `list()`); `totals()/mode_players()`
  exclude synthetics from stats like stand-ins; `save/restore` filters
  synthetic gatherings/participants/stations (no format change, no
  `STATE_VERSION` bump) and resync rebuilds them; restored real sign-ins
  re-trigger `Present`.
- Operator snapshot (if the in-progress `GET /api/v1/state` /
  `splitsecpclive status` work lands, currently uncommitted): extend
  `PlayerState`/`LobbyState` so mirror-in lobbies appear as lobbies and
  peer-backed players are flagged (`peer`, `synthetic` or similar)
  instead of looking like ordinary local players; shadow station URLs are
  then the uplink URLs, which is what an operator needs to debug peering.
  Logs stay as they are: no addresses above `debug`.
- Friends/block fixes in `src/server.rs`: `GetPID (0x0a/4)`,
  `AddFriendByName (0x14/2)` and Add/Remove (`0x14/1,7`) currently require a
  local account row (`by_name/by_pid`, `src/server.rs:1324,1346`). Accept
  synthetic PIDs/names via the registry so cross-server blocks persist
  (`blocks` has no FK and is already loaded into matchmaking at startup).

### 5.5 Synthetic identity and naming

Revised logins are ephemeral sessions; whether a name's PID is stable across
relogins is a Phase-0 test (login → disconnect → login, compare PIDs).

- If Revised PIDs are stable per name (or for persistent-account peers),
  synthetic PIDs can be deterministic:
  `0x2000_0000 + peer_idx * 0x0400_0000 + remote_pid` (GIDs use base
  `0x4000_0000`), peer_idx < 8, remote IDs beyond the stride are not mirrored.
- If Revised PIDs change per login, allocation is registry-based instead:
  the manager assigns a synthetic PID per `(peer, normalised remote name)`
  (reused across sessions, persisted in `peer_players`), while the current
  `remote_pid` is tracked separately for upstream calls. This keeps local
  blocks and match-history identities stable across reconnects. Concurrent
  duplicate names get separate allocations.
- Shadow login names default to the player's exact local name (no accounts
  exist on Revised to collide with). Mangle (e.g. suffix, truncated to 16)
  only if Phase 0 shows duplicate-name logins disrupt the existing session,
  or if a name is invalid on the peer. A remote name colliding with a
  different local account is displayed with a distinguishing suffix locally.

## 6. Flows

- **Presence:** local `Register` → `Present` intent → shadow login/Register on
  each peer (uplink URL). Observer polls peer friends lists → synthetic
  presence applied in `tick()` → visible in local friends lists. Last local
  player gone ⇒ shadows disconnect, observer disconnects, synthetics removed.
- **Local-hosted lobby:** owner's shadow mirrors the gathering on each peer;
  remote joins appear as synthetic participants (polling
  `GetParticipantsURLs` on the mirror + presence names), race traffic flows
  local game ↔ pair port ↔ uplink ↔ remote game, recorded as a local match,
  with station data retargeted at each hop (§5.3).
- **Peer-hosted lobby:** observer mirrors it in as a synthetic gathering;
  local `Participate` optimistically joins locally and via the player's
  shadow upstream; endpoints are learned from participant URLs; traffic and
  recording follow the same tunnel path, with the match started at mirror
  creation.
- **Invites:** local→remote via the inviter's shadow
  (`InviteParticipants` with translated GIDs/PIDs); remote→local via
  per-shadow `GetInvitationsReceived` polls applied as local invitations on
  the mirrored gathering, accepted through the normal path. Local blocks
  filter both directions before anything is sent/applied.

## 7. Persistence, stats, metrics, docs

- Migration **`0008_peer_players.sql`** (`0007` is now `0007_match_uuid.sql`,
  `6105e8d`): synthetic PID → display name, peer label, and (if registry
  allocation is used) `(peer, name_lower)` unique key. New
  `Accounts::peer_name/set_peer_name` (trait defaults for mocks).
  Match IDs are `Uuid` throughout since `6105e8d`
  (`match_started`, `match_track/car/ai/ended/discarded/player/replay/live`,
  the `tunnelcontrol` frames and `LobbyState.match_id`), so the synthetic
  wiring uses the same type. Join the new table wherever player names are
  resolved: `matches()`, `match_replay()` **and `match_live()`**
  (`src/accounts.rs:1391`, the live viewer's separate query), all as
  `COALESCE(a.username, pp.name, pid::text)`. Otherwise remote players show
  as raw synthetic PIDs in both match history and the live viewer.
- Stats exclude synthetic participants (local-only counts, documented). The
  displayed capacity accounts for uplink reservations as in §5.3: divisor 8
  with peering enabled, 7 otherwise; synthetic players hold no uplinks and
  do not consume the counted capacity.
  Metrics: `splitsecpc_peer_connections` gauge per peer index and an errors
  counter — fixed labels only, per `src/metrics.rs` conventions. Upstream
  calls are logged via `describe` (no addresses above debug, per
  `AGENTS.md`).
- Docs: this plan graduates to `docs/peering.md` with spike findings;
  README/AGENTS.md and `src/main.rs` usage text updated. No new crates (std
  threads/mpsc only). Finish criteria per `AGENTS.md`: `cargo fmt --check`,
  `cargo clippy --all-targets`, `cargo test`.

## 8. Phased implementation

**Phase 0 — Spike (decision gate).** Scripted client against (a) our server
on loopback, (b) live Revised: login/ticket/secure-CONNECT form and secure
port from the `Login` reply; `Register` with empty vs tunnel URLs;
friends-list layout; `FindByType` paging; `GetParticipantsURLs` PID tagging;
`RequestURLs`; whether Revised sends `0x0e` notices; PID stability across
relogin; duplicate-name login behaviour (second login with a name already
online); idle timeout and poll-rate tolerance; and whether Revised's lobbies
relay station data with embedded addresses, and in which packet forms
(bundle members, single `0x15` relays), so the retargeting from `06d47a0` /
`518f802` covers what Revised actually sends. If Revised's formats diverge
materially from ours, re-plan the parsers before writing the manager.

**Phase 1 — Upstream client transport** (`src/peerclient.rs`, §5.1) with
loopback tests against an in-process `Server`. No behaviour change when
peering is off.

**Phase 2 — Manager + presence** (§5.2, §5.4 guards): config parsing and
startup preconditions, observer/shadow lifecycle with the idle rule, synthetic
presence in friends lists, `Register`/`drop_connection` hooks, restored
sign-ins re-presented. Verify both games see each other in friends lists and
that an idle server opens no upstream connections.

**Phase 3 — Tunnel peer endpoints** (§5.3) with loopback tests: two synthetic
peers, uplink demux by source, recording via `watch`, and the cross-peer
address retargeting (bundle and single-packet forms, pair ports opened on the
forward path), checked against captured station data from `06d47a0`/`518f802`
fixtures. Includes the
`tunnelcontrol` extension (uplink allocation, peer endpoints, snapshot
peers/uplinks) so the separate tunnels process works in v1, tested over a
loopback control connection including reconnect resync and uplink-port
rebinding. No lobby mirroring yet.

**Phase 4 — Lobby mirroring both directions** (§5.4, §6): mirror-out
create/update/launch/close, mirror-in discovery and participant sync,
optimistic joins with rollback, invites both ways, `SetState` relay.

**Phase 5 — Persistence/stats/docs** (§7).

**Phase 6 — Real-game verification** (local game → our server; second
machine, vanilla + hosts file → Revised; our server peering to Revised).
Drive the games by keyboard (Windows: SendInput; ThinkPad: SSH + xdotool
XTEST over XWayland — RDP key injection does not reach its game),
screenshot-verify between keys, and remember lobby joins are serial — enter
the host first, then guests 10–15 s apart, each guest joining within ~12 s of
lobby creation; the host's countdown is 30 s once full. Then verify:
presence both ways and the idle rule (no upstream sockets while empty);
local-hosted public race with a remote joiner, replay recorded with both
cars; remote-hosted race joined locally, recorded; private invites both
directions; cross-server block; peer player leaving mid-lobby and host
migration; server restart with peers present (purge/resync, no freeze);
stand-in + peering together; patched (Back on Air) client unaffected and
local-only; peer unreachable at startup and peer dying mid-session (local
play continues, synthetics expire); and the same peer race through the
separate `tunnels` process — lobby restart mid-race (tunnels carry on,
manager relogins and re-registers the same uplinks) and tunnels restart
(snapshot resync rebinds the same uplink ports) — plus the in-process form
as regression. Capacity accounting (§5.3): with a known
`SPLITSECPC_RACE_PORTS` the statistics capacity drops from `ports/7` to
`ports/8` exactly when peering is enabled (e.g. 1568 → 224 off, 196 on) and
is unchanged when peering is off/disabled.

## 9. Risks and open questions

- **Demux assumption (§5.3):** a remote game's source address on our uplink
  must match its registered candidate/`seen` address. The retargeting work
  reduces this exposure: per-receiver pair-port URLs in station data make the
  receiving remote game come to a port we keyed to its PID, so attribution
  no longer depends on the source address alone. The uplink path keeps the
  learned `seen` fallback for peers that ignore embedded station data; if
  those send from a different socket too, preallocate per-pair ports and
  register several URLs on the shadow (bounded by the game's URL limits).
- **Synthetic PID range:** games may truncate PIDs to 16 bits in some packets
  (`src/fakestation.rs:732` does for stand-ins). Phase 0 must test a real
  game with synthetic PIDs >65535 in friends/gathering/station contexts;
  fallback is a persisted allocation pool below 65536.
- **Revised protocol differences:** friends-list layout is assumed from other
  Quazal servers and unverified even locally in detail; Revised may differ.
  Parsers must be tolerant and spike-verified.
- **Notifications:** peering forces local notifications on (stand-in
  precedent: the game accepts the join notice). Remote join notices into a
  local lobby must be verified not to disturb the host game.
- **Patched games:** Back on Air–patched clients (virtual tunnel addresses)
  are excluded from synthetic presence/lobbies in v1; bridging the patched
  tunnel to the race tunnel is a follow-up.
- **Non-Revised peers:** persistent-account peers (e.g. another splitsecpclive
  instance) need shadow accounts provisioned there; v1 targets no-auth peers.
- **Separate tunnels process (in v1 scope):** peer endpoints arrive over the
  authenticated control channel and become UDP destinations (§5.3) — validate
  them (synthetic PIDs only, bounded candidate counts, sane addresses; rate
  buckets unchanged). Uplink port numbers must survive tunnels reconnects/
  restarts via the snapshot, or shadows must re-register. Stand-in *peer*
  stations (`fakestation.rs` synthesizes packets) remain in-process-only;
  that limitation is unaffected.
- **Duplicate names:** two different people with the same name on different
  servers appear as same-named distinct PIDs; name-based flows
  (`GetPID(name)`, add-by-name) resolve to the local account. Accepted in v1
  and logged.

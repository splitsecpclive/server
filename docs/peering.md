# Peering with Revised and Back on Air: what exists

The design and the reasons are in `docs/peering-plan.md`. This file is what has
been built and what was seen against the real thing. Verified means seen
against live Revised (`live.splitsecond.dev:31120`), Back on Air's local
`rdvd` server, or our own server over loopback; assumed is everything else.

## Use

```
SPLITSECPC_PEERS=revised=live.splitsecond.dev:31120,boa=host:port   # [label=]host:port, at most 8; unset = standalone
SPLITSECPC_PEER_PASSWORD=password             # the default password (Revised's literal one)
SPLITSECPC_PEER_PASSWORD_BOA=...              # one peer's own, by its label (upper case, other characters as _)
SPLITSECPC_PEER_RELAY_BOA=host:31122          # that peer's Back on Air relay, for the observer's virtual station
SPLITSECPC_PEER_ALLOWLIST=WentTheFox          # optional: only these account names may trigger peering
SPLITSECPC_RACE_TUNNEL=<ip>                   # required, or peering stays off
```

### Peer allowlist

`SPLITSECPC_PEER_ALLOWLIST` is a comma-separated list of local account names
(matched case-insensitively; unset or empty leaves every local account able to
trigger peering, as before). With it set:

- Only an allowlisted signed-in account gets a shadow on a peer and brings
  the observer into its full poll. With no allowlisted account signed in,
  peering is completely idle (no peer sockets) unless stand-in hosting is
  enabled; a server hosting stand-ins keeps a read-only watching observer
  online (see "Watching without a local player" below).
- A local public lobby is mirrored only if one of its local participants is
  allowlisted. That lobby is then mirrored whole, with temporary shadows for
  its other local participants; when the allowlisted player leaves, those
  temporary shadows and the mirror go, and no unrelated lobby is ever shown.
- Joins into a peer's lobby are forwarded only for a peer lobby holding an
  allowlisted player, local or on the peer: a peer public lobby is topped up
  with our stand-ins only when its owner, host or a participant is allowlisted
  (or an allowlisted local player joined it). Other local players' joins are
  ignored.
- A non-allowlisted player who is not in a lobby with an allowlisted player
  has no shadow on any peer and does not appear there.

#### Watching without a local player

With `SPLITSECPC_STANDIN`/`SPLITSECPC_STANDIN_PEER` and an allowlist, the
unregistered observer stays signed in while nobody local is signed in, using
only small read-only queries:

- No allowlisted player seen online on the peer: one friends-list call and one
  `FindByType` public-lobby list at most once a minute (the observer's normal
  10 s pings keep the session alive). It publishes nothing, allocates no
  synthetic players and shows no lobbies.
- An allowlisted player is online there: the same two small calls and at most
  two `GetParticipantsURLs` calls per 10 s cycle (plus the matched lobby's
  participant list when its owner or host is allowlisted). Nothing is joined
  or written.
- A public lobby holds an allowlisted player: that lobby alone is published,
  our stand-ins join it through their shadows (and can then race through the
  tunnel) like a local lobby. Full polling resumes only while those shadows
  exist, then drops back to the watch. The host name in the lobby description
  counts as an allowlisted player too, so this works on Back on Air, whose
  friends list is always empty.
- Back on Air patched clients play in its relay pool (virtual `10.254.x.y`
  stations). With `SPLITSECPC_PEER_RELAY_<LABEL>` set, the observer claims a
  virtual address from that relay and registers it as its station, so its
  `FindByType` sees that pool's public lobbies; those lobbies are counted in
  the live peer numbers, but are not published or topped up until the relay
  is bridged to our race tunnel.

The watch is passive: it never changes anything on the peer until a lobby is
matched and a stand-in shadow joins it.

Each poll also keeps live per-peer numbers: remote players seen online
(friends list and public lobbies, excluding our own shadows) and public
lobbies seen. With peering enabled the game server's statistics API includes
them as `peers` on `GET /api/v1/statistics` and `GET /api/v1/statistics/now`
(absent while peering is off), and the website shows them as "Other community
servers" on the homepage and statistics page.

A peer is a `PeerSpec` (`src/peer.rs`): a stable label (logs, the database key of its players,
its password variable; defaults to the host part of the address), its address, its
password and an optional relay address. Peers are independent: each has its own sessions, its own synthetic PID range, its
own poll backoff (a peer that is down costs the others nothing: polls wait 1.5 s at most and
back off to 30 s), and the same name on two peers is two players.

### Peer differences (Back on Air)

Back on Air has real accounts and always answers the friends list empty. Our
`PeerClient::sign_in` handles both automatically: when a peer refuses `Login`
with `ERR_INVALID_USERNAME`, it logs in as `guest` on the same authentication
connection, creates the account through the guest secure connection with
`CreateAccount` (the `65000 x MD5` password key, as its game client does), and
then signs in as the new account. If Back on Air rejects the name (3 to 16
characters, safe character set, not reserved), `back_on_air_name` gives it a
deterministic valid form (`Al_F8FFA2`), so the same local player always maps to
the same account there; a second `CreateAccount` for that form returns
`ERR_USERNAME_EXISTS` if it already exists. The observer account is
`splitsecpclive`, and secure `CONNECT` tries the wrapped payload first and
falls back to plain: Back on Air requires wrapped, Revised was only seen with
plain, and ours accepts both.

Back on Air's per-address limits (about 12 `Login` calls a minute with burst 8,
30 new connections a minute with burst 12, and 5 account creations an hour
after a burst of 5) mean a burst of new local players can take several
sign-in backoff retries (5 s doubling to 120 s) before all their shadows
appear there.

Because Back on Air's friends list is empty, the manager discovers players
from public lobby owners, hosts and `GetParticipantsURLs` `PID=` tags, and
uses the lobby description as the host's name when it has none. Names are only
known for our own shadows (mapped back by remote PID to local names); everyone
else gets the placeholder `Player <pid>`, which keeps their synthetic identity
distinct and stable. The observer can also join Back on Air's relay pool with
`SPLITSECPC_PEER_RELAY_<LABEL>`: it claims a virtual `10.254.x.y` station
through the relay (keeping it alive with its HELLO every 20 s) and registers
it, so the relay-pool public lobbies appear in its polls and live counts.
Those virtual lobbies are not mirrored or topped up yet; bridging the relay
traffic to our race tunnel is still to do.

Wire differences go in `peerclient.rs` where the packet is read or written and
stay tolerant: nothing is required of a peer that our own server does not also
do. Check each new peer first with `peer-spike`, which prints what it answers.

`SPLITSECPC_RACE_TUNNEL_PORT` moves the race tunnel's first port from 31200, for a
second server beside another on one machine.
`splitsecpclive peer-spike <host:port> <name> [password]` signs in on a peer as a
client and prints its friends lists, `FindByType` answers and the calls it makes to us
(`SPLITSECPC_SPIKE_HOLD=<seconds>` keeps it connected and re-polling the friends list;
`SPLITSECPC_SPIKE_RELAY=<host:port>` with `SPLITSECPC_SPIKE_NOREGISTER=1` signs in
the observer way through a Back on Air relay).

## Built

- `src/peerclient.rs`: the PRUDP client (handshake, reliable DATA with resends and in-order
  reassembly, pings, answers to the server's own calls, `Login` → ticket → secure
  `CONNECT` → `Register`). Tested against our `Server` over loopback.
- `src/peer.rs`: the manager thread. One shadow session per local player per peer, signed in
  under the player's exact name (mangled deterministically where the peer rejects it), plus
  one unregistered observer per peer (`splitsecpclive`) that polls friends lists, public
  lobbies and `GetParticipantsURLs` every 2 s in normal peering (or the read-only watch
  above with an allowlist and no local player); players without a usable name from the peer's
  friends list are named `Player <pid>` from lobby owners/hosts/participants; synthetic PIDs
  from `0x2000_0000`, one stride of `0x0400_0000` per peer, one per (peer, lowercase name)
  for the whole run; own shadows are filtered out of what is published back. Replaying a
  local lobby also sends `Participate` for its shadow owner so the peer's participant list
  includes the host. The idle rule holds: with nobody present and stand-in hosting off
  there are no sockets (tested).
- `src/matchmaking.rs`: the registry of peer players (`peer_players`), `apply_peer_events`
  on the secure server's tick, `Present`/`Gone` hooks on `Register`/`player_gone`, restored
  sign-ins shadowed again after a restart, synthetic entries left out of the saved state,
  `peer` on the operator snapshot's players (and `status`).
- Lobbies both ways: public lobbies are mirrored to peers (and theirs mirrored back as
  synthetic gatherings), local and peer players can join across, `FindByType`/join/leave
  calls are reconciled on each peer, and probe requests are relayed so NAT traversal works.
  A leave sends matchmaking method 12 before the shadow's session closes, so the peer's
  client shows the quit instead of waiting for a timeout.
- Peer uplink in the race tunnel (`src/racetunnel.rs`, `src/tunnelcontrol.rs`): a peer's
  public lobby is topped up with our stand-in stations just like a local one. Each stand-in
  shadow registers a tunnel station URL on the peer, answered by `src/fakestation.rs`; the
  tunnel knows peer players' station addresses and carries the stand-in's traffic to the
  peer's game. An observer stays online while stand-ins are hosted even with no local game
  signed in. Control protocol frames 15 (`ADD_PEER_PLAYER`) and 16 (`PEER_STATION`) and the
  snapshot's peer players came with greeting `SSTC\x04`; frame 20 (`PEER_ENTRY`) makes it
  `SSTC\x05`, so the lobby server and tunnels processes must be deployed on the same image.
- What a stand-in's shadow does for a game it does not have: it registers a tunnel station
  URL without a `PID=` (the port to the host in a peer's lobby, a port open to any known
  peer player in a mirrored lobby of ours, told apart by source address), and once joined it
  asks the lobby's other players to probe it (NAT protocol method 1), one stand-in every
  400 ms, using the addresses the observer's poll listed. Seen working with the Revised client (below).
- Capacity: with peering on, the statistics divisor is 8 (7 pair ports + 1 uplink), 7 otherwise.

## Verified against live Revised (2026-12-14)

- Revised speaks the same PRUDP and RMC as ours with one difference: it sets flag `0x8`
  ("has size") on everything it sends, which puts a 2-byte payload length after the
  fragment ID of DATA and after the 4 signature bytes of SYN/CONNECT answers. The client
  strips it (`strip_size`). Our packets without it are accepted.
- Login with any name and the password `password` works; the secure `CONNECT` is accepted in
  the plain (unwrapped) form; `Register` with no URLs works and answers our station as
  Revised sees it.
- PIDs are stable per name (`PeerSpike` was 1008 on every login, `PeerSpike2` 1009), allocated
  from 1008 up: Revised does remember names, contrary to the plan's "no accounts".
- Our friends-list layout parses Revised's: after our shadow signed in, Revised's own client
  list showed it, and ours listed Revised's players with synthetic PIDs.
- Revised keeps a disconnected player on its list for a short while (about 30 s), so a
  player can show for that long after leaving.
- Empty `FindByType` answers for the three type names tried; the lobby formats are not yet
  seen from Revised.
- With a local game in a live public lobby, the peer mirror listed it, added our two
  stand-ins (ARMSTRONG and SMITH) through their shadows on Revised, and their fake stations
  connected through the tunnel station URLs; the lobby countdown started and the race
  loaded to the grid. Revised's public lobby list and joins work both ways. That lobby was
  hosted by a game on our server: whether a Revised client sees the stand-ins was not
  checked, and later it did not.

## Relaying and PIDs across servers

All traffic between our games or stand-ins and a peer's games passes through the race tunnel:

- The shadow of a player or stand-in of ours registers a shared tunnel port on the peer
  (a stand-in in a peer's lobby registers its port to the host). Peer players are told apart
  there by source address, against the addresses their station URLs list.
- Our games are given a tunnel port for each peer player, and a probe asked of a peer
  player is passed to the peer with their own addresses.
- Probe packets are renamed on the way through: toward the peer, the PID it gave our
  shadow; toward us, the synthetic PID. Stand-ins do the same in what they send themselves,
  station URLs (`RVCID=`) included.

Stand-ins were verified with the Revised client (below); relaying between two real players is
unit-tested on loopback only.

Not translated: the `RVCID=` in station URLs inside the games' own data (a game's announce,
a host's station list). Changing its length would mean rebuilding the packets around it,
and whether a game minds is not known.

## Verified with the Revised client (2026-12-22)

A test server on the same PC as the client, the client hosting a public lobby on live Revised:
two stand-ins appeared in its lobby and showed ready, the countdown ran, the race loaded and
finished. The server log shows the host gathering through peer states 3 to 9, the stand-ins
quitting at load as designed, and no warnings. Neither the stand-ins' PID in the games' own
data nor the relayed addresses got in the way. Both stayed in the lobby afterwards, but the
results screen listed only one of them (SMITH, 3rd, DNF) and not ARMSTRONG. The same happens
without peering (solo retail host on our server, 2026-12-22: ARMSTRONG listed DNF, SMITH
missing), so it is a stand-in quirk. The
stand-ins were numbering their cars and game modes wrongly (`race-protocol.md`, "Object-ID
blocks are granted"), giving one of them the host's own handles; that one was the one listed.
With the numbering corrected neither is listed, also when a stand-in keeps its car and game
mode through the race. Why a stand-in gets no results row is still not known. Not yet tested: a real player on each server
racing each other, and a Revised client joining a lobby hosted on our server.

## Verified against live Back on Air (2026-12-20)

- Observer `splitsecpclive` (account registered from a Back on Air key file
  with no Steam identity) signed in through `SPLITSECPC_PEER_RELAY_BOA`:
  `Register` answered a virtual station URL (`10.254.x.y`), and the session
  stayed in the relay pool for `FindByType`. No players or lobbies were open
  on that server during the check, so relay-pool lobby listing itself was
  not seen live yet; the local tests cover the watch match by lobby name.

## Verified against Back on Air's local rdvd (2026-12-14)

Tested with our server peering to `rdvd_server.py` on loopback, non-tunnelled
(direct station URLs), with scripted clients on both sides:

- The idle rule holds: before any local player signs in, no account is created
  on Back on Air and no peer traffic happens; after the last local player
  leaves, the observer and shadows sign out and polling stops.
- Observer `splitsecpclive` and a local player's shadow (`LocalAnn`) are
  created automatically on Back on Air; an invalid local name (`Al`) becomes
  a deterministic valid account (`Al_F8FFA2`); own shadows are not echoed
  back as remote players.
- A Back on Air public lobby is mirrored locally with a synthetic owner, the
  owner's presence appears as `Player <pid>`, and its participants (including
  a second Back on Air player) appear in the local lobby. A Back on Air private
  lobby is listed by Back on Air's `FindByType` but not mirrored here.
- A local player joining the Back on Air lobby sends `Participate` as their
  shadow; Back on Air's participants list includes the shadow and the local
  lobby shows the synthetic participants and their URLs.
- A local public lobby is mirrored to Back on Air; the shadow host is sent
  `Participate` and `UpdateGathering`; a Back on Air guest joins it, sees the
  shadow host before itself in the probe list, and appears in our lobby.
- A local private lobby stays out of `FindByType`/`FindByDescription` on both
  servers while still reachable by `FindBySingleID` and joinable.
- Closing a mirrored lobby on either side removes the mirror on the other.

## Not built yet

Invitations across, the `peer_players` table and its use in match history and the live
viewer, cross-server blocks, and stand-in driving in AI mode (the current stand-ins are
parked human stations; replay/host-follow driving is still being worked on once there is
enough recorded track data). Back on Air's patched clients tunnel through its own
relay with virtual `10.254.x.y` station addresses; bridging those virtual stations
and relay SEND/DELIVER traffic to our race tunnel is not built yet, so only direct
(non-tunnelled) Back on Air peering has been verified locally.

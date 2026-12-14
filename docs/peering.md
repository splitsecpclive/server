# Peering with Revised (issue #6): what exists

The design and the reasons are in `docs/peering-plan.md`. This file is what has
been built and what was seen against the real thing. Verified means seen
against live Revised (`live.splitsecond.dev:31120`) or our own server over
loopback; assumed is everything else.

## Use

```
SPLITSECPC_PEERS=revised=live.splitsecond.dev:31120,boa=host:port   # [label=]host:port, at most 8; unset = standalone
SPLITSECPC_PEER_PASSWORD=password             # the default password (Revised's literal one)
SPLITSECPC_PEER_PASSWORD_BOA=...              # one peer's own, by its label (upper case, other characters as _)
SPLITSECPC_RACE_TUNNEL=<ip>                   # required, or peering stays off
```

A peer is a `PeerSpec` (`src/peer.rs`): a stable label (logs, the database key of its players,
its password variable; defaults to the host part of the address), its address and its
password. Peers are independent: each has its own sessions, its own synthetic PID range, its
own poll backoff (a peer that is down costs the others nothing: polls wait 1.5 s at most and
back off to 30 s), and the same name on two peers is two players.

### Adding another kind of peer (Back on Air next)

What Revised let us skip and a peer with real accounts will not: shadows sign in with an
account's password, so a peer like Back on Air needs per-player credentials or a provisioned
shadow account (the design's "non-Revised peers" risk), and a name that is invalid there needs
mangling. Those belong as fields on `PeerSpec` (a name policy, a credentials source) consumed
in `Manager::connect_missing`, not as branches elsewhere. Wire differences (like Revised's
size flag) go in `peerclient.rs` where the packet is read, and are tolerant: nothing is
required of a peer that our own server does not also do. Check each new peer first with
`peer-spike`, which prints exactly what it answers.

`SPLITSECPC_RACE_TUNNEL_PORT` moves the race tunnel's first port from 31200, for a
second server beside another on one machine.
`splitsecpclive peer-spike <host:port> <name> [password]` signs in on a peer as a
client and prints its friends lists, `FindByType` answers and the calls it makes to us
(`SPLITSECPC_SPIKE_HOLD=<seconds>` keeps it connected and re-polling the friends list).

## Built

- `src/peerclient.rs`: the PRUDP client (handshake, reliable DATA with resends and in-order
  reassembly, pings, answers to the server's own calls, `Login` → ticket → secure
  `CONNECT` → `Register`). Tested against our `Server` over loopback.
- `src/peer.rs`: the manager thread. One shadow session per local player per peer, signed in
  under the player's exact name; presence polled every 2 s through any signed-in shadow
  (no separate observer: a shadow can ask, and an extra named player would show on the
  peer); synthetic PIDs from `0x2000_0000`, one stride of `0x0400_0000` per peer, one per
  (peer, lowercase name) for the whole run; own shadows are filtered out of what is
  published back. The idle rule holds: with nobody present there are no sockets (tested).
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
  snapshot's peer players require greeting `SSTC\x03`, so the lobby server and tunnels
  processes must be deployed on the same image.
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
  loaded to the grid. Revised's public lobby list and joins work both ways.

## Not built yet

Invitations across, the `peer_players` table and its use in match history and the live
viewer, cross-server blocks, and stand-in driving in AI mode (the current stand-ins are
parked human stations; replay/host-follow driving is still being worked on once there is
enough recorded track data).

# Peering with Revised (issue #6): what exists

The design and the reasons are in `docs/peering-plan.md`. This file is what has
been built and what was seen against the real thing. Verified means seen
against live Revised (`live.splitsecond.dev:31120`) or our own server over
loopback; assumed is everything else.

## Use

```
SPLITSECPC_PEERS=live.splitsecond.dev:31120   # comma-separated, at most 8; unset = standalone
SPLITSECPC_PEER_PASSWORD=password             # Revised's literal password (the default)
SPLITSECPC_RACE_TUNNEL=<ip>                   # required, or peering stays off
```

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

## Not built yet

Lobby mirroring in both directions, invitations across, the race tunnel's uplinks and
address retargeting (and the `tunnelcontrol` frames), the `peer_players` table and its use
in match history and the live viewer, cross-server blocks. Until the tunnel half exists a
player on one side can see the other in the friends list but cannot race with them.

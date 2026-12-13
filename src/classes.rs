//! NetZ constants: DO class IDs (top 10 bits of an object handle,
//! `handle >> 22`), named from the retail executable's
//! RTTI/DDL registrations (`Quazal::_DO_*`, `cATVNetDO*`).
//! Framework IDs pinned from live instances in the running
//! game 2026-12-13 (see `docs/race-protocol.md` for the scan
//! method and the full table); class 0's C++ name is unpinned
//! (no live instances found - RootDO by role). Unused ones are
//! defined for completeness (not sent/handled yet).

/// Station-connection registration objects in the `0x01`
/// exchange (C++ class unpinned, RootDO by role).
pub(crate) const CLASS_ROOT_DO: u32 = 0;
/// `Quazal::_DO_Station`: station URLs/state, one per game.
pub(crate) const CLASS_STATION: u32 = 3;
/// `Quazal::_DO_Session`: session attributes text, one per game.
#[allow(dead_code)]
pub(crate) const CLASS_SESSION: u32 = 4;
/// `Quazal::_DO_IDGenerator`: ID ranges (`m_oMasterRange`), the
/// kind-0 answer objects, twenty-one per established station.
pub(crate) const CLASS_ID_GENERATOR: u32 = 5;
/// `Quazal::_DO_PromotionReferee`: master-election singleton.
pub(crate) const CLASS_PROMOTION_REFEREE: u32 = 6;
/// `Quazal::_DO_SessionClock`: clock pulses, one per game.
pub(crate) const CLASS_SESSION_CLOCK: u32 = 18;
/// `Quazal::_DO_cLiveDOStation`: per-game live station object.
pub(crate) const CLASS_LIVE_DO_STATION: u32 = 19;
/// `Quazal::_DO_cLiveDORoom`: live room counts, one per game.
pub(crate) const CLASS_LIVE_DO_ROOM: u32 = 20;
/// `Quazal::_DO_cNetChatParticipant`: per-game chat participant.
pub(crate) const CLASS_NET_CHAT_PARTICIPANT: u32 = 22;
/// `Quazal::_DO_cDOMessages`: game message pump, one per game.
pub(crate) const CLASS_DO_MESSAGES: u32 = 23;
/// `cATVNetDOGameSetup`: race setup, the host's.
pub(crate) const CLASS_GAME_SETUP: u32 = 24;
/// `cATVNetDOPlayerSetup`: player data + vehicle, one per game.
pub(crate) const CLASS_PLAYER_SETUP: u32 = 25;
/// `cATVNetDOPlayerDOHandles`: one per car slot.
pub(crate) const CLASS_PLAYER_DO_HANDLES: u32 = 26;
/// `cATVNetDORoomState`: room seed/slots, the host's.
pub(crate) const CLASS_ROOM_STATE: u32 = 27;
/// `cATVNetDOPeerGameState`: peer state byte, one per game.
pub(crate) const CLASS_PEER_GAME_STATE: u32 = 28;
/// `cATVNetDOPlayerUpdater`: car state, one per car.
pub(crate) const CLASS_PLAYER_UPDATER: u32 = 29;
/// `cATVNetDOPhysicsObjectUpdater`: one in a race.
pub(crate) const CLASS_PHYSICS_OBJECT_UPDATER: u32 = 30;
/// `cATVNetDONemesisTruckUpdater`: trucks, eight in a race.
#[allow(dead_code)]
pub(crate) const CLASS_NEMESIS_TRUCK_UPDATER: u32 = 31;
/// `cATVNetDOGameModeUpdater`: game-mode data, one per car.
pub(crate) const CLASS_GAME_MODE_UPDATER: u32 = 33;

/// NetZ EVENT kinds (type `0x0a`, kind byte at offset 17;
/// `docs/race-protocol.md`, "Events").
pub(crate) const EVENT_POWER_PLAY: u8 = 0x64;
/// Car-state event kind.
pub(crate) const EVENT_CAR_STATE: u8 = 0x67;
/// Takedown event kind.
pub(crate) const EVENT_TAKEDOWN: u8 = 0x68;
/// Countdown/timer event kind (36 bytes): stage bodies
/// `[0][start clock ms][duration ms][-1]` (60000, then 20000
/// 60 s later) and ticks `[1][0][0][0..2]`, host-sent at load
/// and during the race (decoded from captures, 2026-12-13).
pub(crate) const EVENT_KIND_0X69: u8 = 0x69;
/// Race-progress event kind.
#[allow(dead_code)]
pub(crate) const EVENT_RACE_PROGRESS: u8 = 0x6f;

/// Car-state event (`EVENT_CAR_STATE`) state values.
pub(crate) const CAR_STATE_WRECKED: u32 = 1;
/// Back on the track after a wreck.
pub(crate) const CAR_STATE_RESET: u32 = 2;
/// Placed on the track at the start.
pub(crate) const CAR_STATE_PLACED: u32 = 3;

/// SessionClock (class 18) method IDs, from its `_DOC_` registration
/// in the retail executable.
#[allow(dead_code)]
pub(crate) const CLOCK_ADJUST_TIME: u16 = 11;
/// Clock pulse to answer and adopt.
pub(crate) const CLOCK_SYNC_REQUEST: u16 = 12;
/// Clock pulse reply echoing the sender's clock.
pub(crate) const CLOCK_SYNC_RESPONSE: u16 = 13;

/// cDOMessages (class 23) `ProcessMessage` method ID: every race
/// EVENT (`EVENT_*` kinds) is an RMC-style call with this method on
/// the sender's cDOMessages handle (wire-verified in captures).
#[allow(dead_code)]
pub(crate) const DOMESSAGES_PROCESS_MESSAGE: u16 = 15;

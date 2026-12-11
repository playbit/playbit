# Multiplayer

Instances of one session find each other through presence and exchange live
messages over session channels. Both are ephemeral. Anything that must survive a
restart belongs in the session's volume data. The API is in
`../../playbit-api/src/context/session.rs`, with `presence` in
`src/context/environment.rs`. For the frame loop, input and the
`required_host_features` names, read [games and realtime](games-and-realtime.md).

## Presence and channels

**Presence** is the roster of instances in the session. Call `context.session()`
once at startup to start or reuse live membership. `context.presence(&mut rows)`
fills caller-owned `Participant` records and returns the filled slice. Each has
`account_id`, `device_id`, `instance_id`, `build_id` and `display_name()`. When
the storage is too small it returns `PollError::BufferTooSmall(count)`; allocate
that many and read again. Membership arrives asynchronously, so the first read
can be empty. Read again on every `EventKind::PresenceChanged`. One account can
run several instances, so identify a player by `instance_id`;
`context.identity()?.instance_id` is this instance. Sort the roster yourself.

**Channels** carry bytes between subscribed instances:

```rust
let session = context.session()?;
let channel = session.channel(context, "mygame.room.v1")?;
let opening = channel.subscribe(context)?;
```

`Channel` is a `Copy` handle. Keep it and each `OperationHandle` in app state.
On `EventKind::DataReady`, compare `event.operation()` with the handles you hold
and call `context.take_channel(handle)`. `Ok(Completion::Ready(()))` finishes
the subscription, `Ok(Completion::Pending)` means wait for the next event and an
error ends that operation. `channel.publish(context, bytes)` returns another
handle. Its completion means the service accepted a delivery attempt, not that
anyone received it. `channel.unsubscribe(context)` stops receiving and
`channel.close(context)` retires the handle.

Each delivery is an `EventKind::ChannelMessage`. `event.channel_message()`
returns `ChannelMessage { channel, sender, message_id, data }`. `sender` is a
`Participant` holding IDs only; look its name up in presence. A subscribed
publisher receives its own messages, so drop those whose `sender.instance_id` is
yours. Compare `channel` with your handle when you hold several.
`EventKind::ChannelStatus` reports a change in live membership through
`event.channel_status()`.

Limits:

- A name is 1–223 UTF-8 bytes, case-sensitive and not normalized.
- An instance holds at most 16 channel handles.
- A message is at most 32 KiB; `publish` returns `Error::LimitExceeded` beyond it.
- An instance has at most 64 pending operations of all kinds
  (`MAX_PENDING_OPERATIONS`). Collect every publish completion and keep one
  publish in flight per channel.
- There is no history, offline queue or replay. An instance receives only what
  is published after its subscription completes, and inbound messages can be
  dropped when it falls behind.

## Readiness and errors

A new session is published to Playbit's service by its first `subscribe` or
`publish` on a named channel. The app does not have to store shared data first.
Reading presence alone publishes nothing.
Presence lists the other instances once the subscription completes, which can
take a moment, and the first successful subscribe of a new session can deliver
one `Unavailable` status before it. The account must be signed in and
connected. Only an app's publisher initializes its World, so a channel app
whose users create their own sessions should declare a `session` volume.

A failed `subscribe` or `publish` completes with an error from
`context.take_channel`. A later loss of live membership arrives as
`EventKind::ChannelStatus`; `event.channel_status()` returns the same errors:

| Error | Meaning | Do |
| --- | --- | --- |
| `Unavailable` | Disconnected, or the service refused for now. The host keeps listening and restores subscriptions after reconnecting. | Keep running alone. Retry a failed subscribe or publish after a delay, for example on the next `Wake`. |
| `LimitExceeded` | Live messages were dropped because this instance fell behind. Membership continues. | Wait for the next full snapshot. |
| `AccessDenied` | A subscribe or publish could not open the new session's World or Shared volume for this account on this device. | Stop retrying. Show that the session is unavailable. |
| `Unsupported` | A subscribe or publish in a session whose root volume is not shared with the service. | Stop retrying. Play alone. |
| Another error, such as `Conflict` | The store could not open the session's volume just now. | Retry after a delay. |
| `Uncertain` | A publish may or may not have been delivered. | Send the next snapshot; never resend a one-time event blindly. |

Never retry in a loop without a delay. When a status does not explain itself,
run `pb doctor SESSION`: it reports the connection, the result of a
synchronization attempt, and the session's state on this device.

## Patterns

`pb init --template multiplayer` scaffolds a working room: `src/room.rs` holds
presence, leader choice and the channel, and `src/app.rs` the packets. Its
`playbit-volumes.json` declares an empty `session` volume, so the room's first
subscribe publishes the session through Shared rather than World. Start
from it, and use the patterns below to grow it.

**One authority, chosen without messages.** Collect the `instance_id` of every
participant, sort and remove duplicates. The lowest ID runs the simulation.
Every instance computes the same answer from the same roster. While the roster
is empty or lacks this instance, play alone as your own authority. Recompute on
every `PresenceChanged`.

```rust
fn member_ids(participants: &[Participant]) -> Vec<[u8; 16]> {
    let mut ids: Vec<_> = participants.iter().map(|p| p.instance_id).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}
```

**Guests own their input, the authority owns the world.** A guest publishes only
its own controls in a small packet. The authority maps `sender.instance_id` to a
seat, ignores senders that are not in the roster, and lets an input expire to
neutral when it is not refreshed (about 0.7 s works) so a vanished player stops.
It steps the simulation and publishes complete snapshots. Guests apply a
snapshot only when its sender is the current authority and its version is newer.

**Snapshot rate.** Publish on a network pulse derived from accumulated frame
time, not on every frame. A 50 ms pulse (20 per second) during play and a
quarter of that on idle screens is a sound start. Skip a pulse while the
previous publish is pending. Keep snapshots to a few hundred bytes of fixed-width
fields. A hidden authority gets no frames; continue its pulse from
`context.wake_after`, at one-second granularity.

**Smoothing.** Draw a visual copy of remote state, never the raw snapshot.
Extrapolate each snapshot by velocity times its age, capped near 0.1 s, and move
the visual copy `1 - exp(-dt * 13)` of the way there each frame. Predict the
local player's own entity from local input between snapshots. Snap, without
easing, at a round start or seat change.

**Packet versioning.** Put the protocol version in the channel name so that
builds with different formats never read each other's packets. Start each packet
with a kind byte and use little-endian fixed-width fields. Carry a snapshot
version and a round counter to discard stale or reordered packets. Packets come
from other participants, possibly running another build: decode with
`playbit_api::abi::syscall::Reader` (`u8`, `u32`, `id`, `finish`), range-check
every field, and reject the packet on any error or trailing byte.

**Joining and handoff.** With no replay, the periodic full snapshot is how a
newcomer catches up. Show a joining state until the first snapshot from the
authority arrives. When the lowest ID changes, the latest state lives only in
the other instances. Have the new authority wait a short window in which peers
offer their newest snapshot, adopt the newest, and only then simulate.

## Testing locally

Run two instances of one session on the same Mac and drive each by instance ID:

```sh
pb run                                    # builds, opens and watches; prints JSON
pb join SESSION --new-instance --detach   # a second instance of that session
pb session instances SESSION              # instance IDs and their processes
pb screenshot SESSION two.png --instance ID
pb logs SESSION --follow --grep room        # every instance; lines start with [ID] when several run
pb input SESSION key W down --instance ID
pb input SESSION pointer 1 down 120 80 --instance ID
pb input SESSION key W --hold 300ms --instance ID
pb input SESSION script rally.txt --instance ID
```

`SESSION` is the join code or link in the `pb run` output. Keep `pb run` in a
retained terminal. Without `--detach`, `pb join` follows that instance's logs
until it exits. Place `--instance ID` last. `screenshot` needs it once several
instances run. Both instances share one account and device, so only
`instance_id` tells them apart. Keep part of every instance's window
uncovered: a window that other windows cover completely
[stops drawing](developing-apps.md#verification-tools), and its screenshot
goes stale.

`KEY` is any Playbit key name such as `W`, `Left`, `Space` or `Escape`, delivered
as window input. A key stays held until the matching `up`. Pointer `X` and `Y`
are logical canvas-local coordinates; `down` presses the primary button and a
`move` with `primary` drags. Separate commands land hundreds of milliseconds
apart. For timing that matters, `--hold` presses and releases one key, and a
script file runs lines of `key`, `pointer`, `click`, `wait 450ms` and
`screenshot FILE.png` on one schedule. Use `pb help input` and `pb help logs`
for this installation's exact arguments.

Verify with both windows: each instance shows the other in its roster, exactly
one is the authority, input sent to the guest moves its entity in the
authority's screenshot, and quitting the authority (`pb stop SESSION --instance
ID`) hands over without losing the state. Channels and presence travel through
Playbit's service even between two instances on one Mac, so the conditions in
Readiness and errors apply to local tests too.

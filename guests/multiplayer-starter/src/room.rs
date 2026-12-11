// The room: who is here, who leads, and how packets reach the others.
//
// Every instance in a session subscribes to one live channel. Presence lists
// the connected instances. Sorted by instance ID, that list is the same on
// every instance, so its first member leads without an election.
//
// Presence decides who leads, not whether that member can publish. A leader
// whose window is hidden, or whose subscription has not completed, stalls the
// room until it returns or leaves.
//
// Channels keep no history and can drop messages. Send complete state in each
// packet rather than a change to earlier state.
//
// While the connection is down the room keeps the members it last saw and
// `joined` is false. Going solo instead would make every instance a leader.

use playbit_api::abi::syscall::{Error, EventKind};
use playbit_api::context::{
    Channel, Completion, Context, Event, OperationHandle, Participant, PollError,
};

pub type InstanceId = [u8; 16];

/// Channel name within the session. Rename it when the packet format changes.
const CHANNEL: &str = "starter.v1";
/// Seconds between attempts to subscribe.
const RETRY: f32 = 2.0;

#[derive(Clone, Default)]
pub struct Member {
    pub id: InstanceId,
    /// Names are optional and can change. Identify members by ID.
    pub name: Option<String>,
}

#[derive(Default)]
pub struct Room {
    me: Member,
    /// Everyone in the room, sorted by ID. Holds only this instance while it
    /// is alone or still connecting, and the last list seen while disconnected.
    members: Vec<Member>,
    /// Presence lists this instance: it is connected to the room.
    joined: bool,
    channel: Option<Channel>,
    subscribing: Option<OperationHandle>,
    publishing: Option<OperationHandle>,
    /// The newest packet that arrived while another was being sent.
    queued: Option<Vec<u8>>,
    subscribed: bool,
    /// This session cannot carry channels here, so asking again cannot help.
    refused: bool,
    retry_in: f32,
    presence_changed: bool,
    /// Presence listed this instance again after it had not. `take_rejoined`
    /// clears it.
    rejoined: bool,
}

impl Room {
    /// Call once, on the first turn.
    pub fn start(&mut self, context: &mut Context<'_>) {
        if let Ok(identity) = context.identity() {
            let name = identity.display_name().ok().flatten().and_then(drawable);
            self.me = Member { id: identity.instance_id, name };
        }
        self.members = vec![self.me.clone()];
        self.subscribe(context);
    }

    pub fn me(&self) -> InstanceId {
        self.me.id
    }

    pub fn members(&self) -> &[Member] {
        &self.members
    }

    /// The member with the lowest instance ID leads.
    pub fn leader(&self) -> InstanceId {
        self.members.first().map_or(self.me.id, |leader| leader.id)
    }

    pub fn is_leader(&self) -> bool {
        self.leader() == self.me.id
    }

    /// False while connecting or disconnected. The members are then the last
    /// ones seen, and `send` publishes nothing.
    pub fn joined(&self) -> bool {
        self.joined
    }

    /// True once after each time this instance joins or returns to the room.
    /// Its state may be older than the other members' by then. Events arrive
    /// while the window is hidden, so this also reports a connection that was
    /// lost and restored between two frames.
    pub fn take_rejoined(&mut self) -> bool {
        std::mem::take(&mut self.rejoined)
    }

    /// Call regularly with the seconds since the previous call.
    pub fn tick(&mut self, context: &mut Context<'_>, elapsed: f32) {
        if !self.subscribed && !self.refused {
            self.retry_in -= elapsed;
            if self.retry_in <= 0.0 {
                self.subscribe(context);
            }
        }
        if self.presence_changed {
            self.read_presence(context);
        }
    }

    /// Pass every event here. Returns the sender and bytes of a packet from
    /// another member.
    pub fn event<'a>(
        &mut self,
        context: &mut Context<'_>,
        event: Event<'a>,
    ) -> Option<(InstanceId, &'a [u8])> {
        match event.kind {
            EventKind::PresenceChanged => self.presence_changed = true,
            EventKind::DataReady => {
                if let Ok(operation) = event.operation() {
                    self.completed(context, operation);
                }
            }
            EventKind::ChannelStatus => {
                if let Ok(status) = event.channel_status() {
                    // `LimitExceeded` means messages were dropped. Any other
                    // status means this instance left the room. After
                    // `Unavailable` the host restores the subscription when it
                    // reconnects, and presence lists this instance again.
                    if status != Error::LimitExceeded {
                        self.joined = false;
                    }
                    self.failed(status);
                    if status == Error::StaleHandle {
                        // The subscription ended; `tick` opens it again.
                        self.subscribed = false;
                        self.channel = None;
                    }
                    self.presence_changed = true;
                }
            }
            EventKind::ChannelMessage => {
                let message = event.channel_message().ok()?;
                let sender = message.sender.instance_id;
                // A subscribed publisher also receives its own packets.
                let known =
                    sender != self.me.id && self.members.iter().any(|member| member.id == sender);
                if known && Some(message.channel) == self.channel {
                    return Some((sender, message.data));
                }
            }
            _ => {}
        }
        None
    }

    /// Publish a packet to the other members. Does nothing while alone or not
    /// joined: a packet held until the connection returns would carry old
    /// state. While the previous packet is still being sent, only the newest
    /// one waits.
    pub fn send(&mut self, context: &mut Context<'_>, packet: &[u8]) {
        if self.members.len() < 2 || !self.joined {
            self.queued = None;
            return;
        }
        if self.publishing.is_some() {
            self.queued = Some(packet.to_vec());
        } else if let Some(channel) = self.channel {
            self.publishing = channel.publish(context, packet).ok();
        }
    }

    fn subscribe(&mut self, context: &mut Context<'_>) {
        if self.subscribed || self.subscribing.is_some() {
            return;
        }
        self.retry_in = RETRY;
        // After a failure here or in `completed`, `tick` tries again.
        if self.channel.is_none() {
            match context.session().and_then(|session| session.channel(context, CHANNEL)) {
                Ok(channel) => self.channel = Some(channel),
                Err(error) => self.failed(error),
            }
        }
        if let Some(channel) = self.channel {
            match channel.subscribe(context) {
                Ok(operation) => self.subscribing = Some(operation),
                Err(error) => self.failed(error),
            }
        }
    }

    fn completed(&mut self, context: &mut Context<'_>, operation: OperationHandle) {
        if self.subscribing == Some(operation) {
            match context.take_channel(operation) {
                Ok(Completion::Pending) => {}
                Ok(Completion::Ready(())) => {
                    self.subscribing = None;
                    self.subscribed = true;
                    self.presence_changed = true;
                }
                Err(error) => {
                    self.subscribing = None;
                    self.failed(error);
                }
            }
        } else if self.publishing == Some(operation)
            && !matches!(context.take_channel(operation), Ok(Completion::Pending))
        {
            self.publishing = None;
            if let Some(packet) = self.queued.take() {
                self.send(context, &packet);
            }
        }
    }

    /// The account may not use this session, or the session cannot carry
    /// channels on this device. Asking again cannot help, so play on alone.
    /// Any other failure usually means "not connected yet".
    fn failed(&mut self, error: Error) {
        if matches!(error, Error::AccessDenied | Error::Unsupported) {
            self.refused = true;
            self.subscribed = false;
            self.joined = false;
            self.members = vec![self.me.clone()];
        }
    }

    fn read_presence(&mut self, context: &mut Context<'_>) {
        self.presence_changed = false;
        let mut members = if self.subscribed { present(context) } else { Vec::new() };
        members.sort_by_key(|member| member.id);
        members.dedup_by_key(|member| member.id);
        // Presence lists this instance once it has joined, and is empty while
        // the connection is down. Keep the room as it was until presence returns.
        let joined = members.iter().any(|member| member.id == self.me.id);
        self.rejoined |= joined && !self.joined;
        self.joined = joined;
        if joined {
            self.members = members;
        }
    }
}

/// Names come from other people. Canvas text cannot hold control characters or
/// Unicode line separators, so drop them before drawing a name.
fn drawable(name: &str) -> Option<String> {
    let name: String =
        name.chars().filter(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}')).collect();
    (!name.is_empty()).then_some(name)
}

fn present(context: &mut Context<'_>) -> Vec<Member> {
    let mut rows = vec![Participant::default(); 16];
    // A buffer that is too small reports the number of rows needed.
    if let Err(PollError::BufferTooSmall(count)) = context.presence(&mut rows) {
        rows = vec![Participant::default(); count];
    }
    let Ok(present) = context.presence(&mut rows) else {
        return Vec::new();
    };
    present
        .iter()
        .map(|participant| Member {
            id: participant.instance_id,
            name: participant.display_name().ok().flatten().and_then(drawable),
        })
        .collect()
}

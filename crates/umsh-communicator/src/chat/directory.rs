//! What this device knows of the mesh, as plain facts for a host that is
//! not a screen: every node kept, saved or only heard, and every channel
//! held, with whole keys and numbers rather than the short, formatted text
//! the interface's lists show.
//!
//! A service that serves the device's knowledge to other programs, such as
//! a Linux daemon answering a mesh client over a socket, needs a node's
//! whole public key to name it and how long ago it was heard as a number;
//! [`model::PeerSummary`] carries neither. Nothing here changes what the
//! chats hold, and nothing secret leaves: a channel is its two-byte
//! identifier, which every frame on it carries in the clear, never its key
//! or its tag.

use alloc::string::String;
use alloc::vec::Vec;

use umsh_text::ConversationKey;
use umsh_ux_communicator::model;

use super::Chats;
use super::peers::forwards;
use crate::record::PeerFilter;
use crate::store::ChatStore;

/// One node the device keeps: saved, or heard and not saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownNode {
    /// Its whole Ed25519 public key: what names it.
    pub key: [u8; 32],
    /// The saved peer it is, when it is saved.
    pub peer: Option<model::PeerId>,
    /// What it calls itself, as its latest identity says.
    pub name: Option<String>,
    /// What it is called here, which nothing it says replaces.
    pub alias: Option<String>,
    /// Its name and identity came signed by its key, or in a frame only its
    /// key could have sent; otherwise they are only what someone said of it.
    pub verified: bool,
    /// It says it forwards others' frames.
    pub forwards: bool,
    /// How many seconds ago it was last heard, when that is known.
    pub heard_ago_s: Option<u32>,
    /// How many radio links the last frame heard from it crossed, the last
    /// one into this device included: one when it was heard directly.
    pub hops: Option<u8>,
    /// The learned route back to it, as a number of repeaters: zero is a
    /// direct link. `None` when no route is learned.
    pub route_repeaters: Option<u8>,
    /// How strongly its last frame came in, in dBm, when it came directly.
    pub rssi_dbm: Option<i16>,
    /// The same frame's signal-to-noise ratio, in centibels.
    pub snr_centibels: Option<i16>,
}

/// One channel the device holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldChannel {
    /// Its chat, which stays the same while the channel is held.
    pub chat: model::ChatId,
    /// The two-byte identifier every frame on it carries in the clear.
    pub channel_id: [u8; 2],
    /// It is UMSH's well-known `public` channel.
    pub public: bool,
}

impl<S: ChatStore> Chats<S> {
    /// Every node kept, saved or heard, the most recently heard first; a
    /// node never heard since power-on follows, by when it was last heard
    /// by the wall clock, and one never heard at all comes last.
    pub fn known_nodes(&self, now_ms: u64, wall: Option<u32>) -> Vec<KnownNode> {
        let mut nodes: Vec<KnownNode> = self
            .store
            .peers(PeerFilter::All)
            .flatten()
            .map(|kept| {
                let link = self.links.get(&kept.key.0);
                let signal = link.and_then(|link| link.direct_signal());
                KnownNode {
                    key: kept.key.0,
                    peer: kept.saved.then_some(kept.id.0),
                    name: kept.name.as_deref().map(String::from),
                    alias: kept.alias.as_deref().map(String::from),
                    verified: kept.linked,
                    forwards: forwards(&kept),
                    heard_ago_s: self.heard_ago(&kept.key, Some(&kept), now_ms, wall),
                    hops: link.and_then(|link| link.hops()),
                    route_repeaters: kept
                        .route
                        .as_ref()
                        .map(|route| u8::try_from(route.len()).unwrap_or(u8::MAX)),
                    rssi_dbm: signal.map(|signal| signal.rssi),
                    snr_centibels: signal.map(|signal| signal.snr),
                }
            })
            .collect();
        nodes.sort_by_key(|node| node.heard_ago_s.unwrap_or(u32::MAX));
        nodes
    }

    /// Every channel held, in the order their chats were made.
    pub fn held_channels(&self) -> Vec<HeldChannel> {
        let public = (self.crypto.tag)(&self.crypto.well_known.public);
        let mut channels: Vec<HeldChannel> = self
            .store
            .chats()
            .flatten()
            .filter_map(|record| match record.conversation {
                ConversationKey::ChannelGroup { channel } => Some(HeldChannel {
                    chat: record.id.0,
                    channel_id: channel.channel_id().0,
                    public: channel == public,
                }),
                _ => None,
            })
            .collect();
        channels.sort_by_key(|channel| channel.chat);
        channels
    }
}

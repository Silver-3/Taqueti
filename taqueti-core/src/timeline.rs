//! Timeline: fetching a room's history and resolving it into the events
//! the timeline renders.
//!
//! The shell owns one [`TimelineWindow`] per selected room: fetched pages
//! merge into it, local echoes live in it, and [`TimelineWindow::snapshot`]
//! resolves it into the serializable [`TimelineSnapshot`] the UI renders.
//! Fetching goes through `/messages` (the SDK's `Room::messages`, which
//! also decrypts); grouping — day separators and same-sender runs — and
//! relation aggregation (replies, edits, reactions, redactions) are pure
//! functions over the window, so they are unit-testable without a server.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{Local, NaiveDate, TimeZone};
use matrix_sdk::{
    Client, Room,
    deserialized_responses::{ShieldState, ShieldStateCode, TimelineEvent, VerificationState},
};
use ruma::{
    EventId, OwnedEventId, OwnedMxcUri, OwnedUserId, RoomId, UInt,
    events::{
        AnyMessageLikeEvent, AnySyncMessageLikeEvent, AnySyncStateEvent, AnySyncTimelineEvent,
        AnyTimelineEvent, MessageLikeEvent, StateEvent, SyncMessageLikeEvent, SyncStateEvent,
        location::LocationContent,
        message::TextContentBlock,
        poll::{
            start::{PollContentBlock, PollKind},
            unstable_start::{UnstablePollStartContentBlock, UnstablePollStartEventContent},
        },
        room::member::{MembershipState, RoomMemberEventContent},
        room::message::{MessageType, Relation, RoomMessageEventContent},
        room::redaction::SyncRoomRedactionEvent,
        room::{EncryptedFile, MediaSource},
        sticker::StickerEventContent,
    },
};
use serde::{Deserialize, Serialize};

/// Events fetched per timeline page, mirroring element-web's legacy
/// `PAGINATE_SIZE`.
pub const PAGE_SIZE: u16 = 50;

/// The window is capped so a long-open room cannot grow without bound;
/// element-web's new timeline VM caps at 1000 messages.
pub const WINDOW_LIMIT: usize = 500;

/// Context events fetched on each side of a jumped-to event: element's
/// permalink jump lands the reader in the middle of a `/context` page.
const JUMP_CONTEXT: u16 = 20;

// -- Display model (crosses IPC) ------------------------------------------

/// A timeline ready to render: resolved events with their grouping
/// decorations, plus the pagination and read-marker state the scroll UX
/// needs.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TimelineSnapshot {
    pub room_id: String,
    /// Renderable events, oldest first, with decorations computed.
    pub events: Vec<DisplayEvent>,
    /// Older events exist: back-pagination can fetch more.
    pub has_more_history: bool,
    /// The event the read marker sits at (`m.fully_read`, else the latest
    /// read receipt); `None` hides the "new messages" divider.
    pub read_marker_event_id: Option<String>,
}

/// A thread ready to render: the root event first — element's thread view
/// always shows the message the thread grew from — then its replies, with
/// the pagination state the scroll UX needs.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ThreadSnapshot {
    pub room_id: String,
    pub root_event_id: String,
    /// Renderable events, oldest first: the root, then the replies.
    pub events: Vec<DisplayEvent>,
    /// Older replies exist: back-pagination can fetch more.
    pub has_more_history: bool,
}

/// One reader of an event, as the read-receipt row under it shows:
/// element lists readers newest-receipt first.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReadReceipt {
    /// The reader's user ID.
    pub user_id: String,
    /// The reader's display name, resolved when the receipt arrived.
    pub name: String,
    /// Milliseconds since the epoch, from the receipt's own timestamp.
    pub ts: u64,
}

/// One renderable timeline event.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DisplayEvent {
    pub event_id: String,
    pub sender: String,
    pub sender_name: String,
    pub sender_avatar_url: Option<String>,
    /// Milliseconds since the epoch.
    pub ts: u64,
    pub category: EventCategory,
    pub content: Option<DisplayContent>,
    /// The event this one replies to, when known.
    pub reply_to: Option<ReplyPreview>,
    /// The thread summary of a thread root, when the server bundled the
    /// thread's aggregation — element's reply-count chip.
    pub thread_summary: Option<ThreadSummary>,
    /// Reactions, one entry per distinct emoji key.
    pub reactions: Vec<Reaction>,
    /// Everyone other than the user who has read this event — or an
    /// event whose receipt folded into it — newest receipt first.
    pub read_receipts: Vec<ReadReceipt>,
    /// True when an edit replaced this event's content.
    pub is_edited: bool,
    /// Local-echo delivery state; `None` for events that came from the
    /// server.
    pub send_state: Option<SendState>,
    /// Day-separator label to render before this event, if any.
    pub date_separator: Option<String>,
    /// Show the sender header (avatar + name) on this event.
    pub show_sender: bool,
    /// The authenticity shield for an encrypted delivery, when the
    /// sender device's verification state flags a problem.
    pub shield: Option<ShieldBadge>,
}

/// What kind of thing an event is, which decides how the UI renders it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventCategory {
    /// `m.room.message` and friends: rendered as a chat bubble.
    Message,
    /// Membership and room state changes: rendered as a centered line.
    System,
    /// Anything unrecognized: rendered as a placeholder line.
    Unknown,
}

/// The renderable content of an event.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DisplayContent {
    Message {
        /// The `msgtype` (`m.text`, `m.notice`, `m.emote`, media types…).
        msgtype: String,
        /// The plain-text fallback — always present on messages.
        body: String,
        /// HTML rendering when the sender provided one.
        formatted_body: Option<String>,
        format: Option<String>,
        /// The message's media attachment, for media msgtypes.
        media: Option<Box<DisplayMedia>>,
        /// The content-embedded link previews below the message.
        url_previews: Vec<DisplayUrlPreview>,
    },
    /// A pre-formatted system line ("Alice joined the room").
    System { summary: String },
    /// A poll: the question and answers, plus the tally compiled from
    /// the window's response events.
    Poll {
        question: String,
        answers: Vec<PollAnswer>,
        /// Whether results show before the poll closes.
        disclosed: bool,
        max_selections: u64,
        /// An end event closed the poll.
        ended: bool,
        /// Users with a valid vote.
        total_votes: usize,
        /// The signed-in user's selections, when they voted.
        my_answers: Vec<String>,
        results: Vec<PollResult>,
    },
    /// An event type this client does not know.
    Unknown {
        event_type: String,
        /// The event's wire JSON, pretty-printed for element's
        /// "Event source" view, when the event carries one.
        raw_json: Option<String>,
    },
    /// An encrypted event this device could not decrypt.
    UnableToDecrypt,
}

/// A message's media attachment as the UI sees it: what to render and
/// what to ask the shell to download. Encrypted files carry no URI —
/// the UI requests them by event ID and the shell resolves the source
/// (keeping crypto material out of IPC).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DisplayMedia {
    /// The file's `mxc://` URI, when unencrypted.
    pub url: Option<String>,
    /// True when the file is end-to-end encrypted.
    pub encrypted: bool,
    /// The thumbnail's `mxc://` URI, when unencrypted and present.
    pub thumbnail_url: Option<String>,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub mimetype: Option<String>,
    pub size: Option<u64>,
    /// Playback duration in milliseconds (audio, video).
    pub duration_ms: Option<u64>,
    /// Blurhash placeholder (MSC2448).
    pub blurhash: Option<String>,
    /// The file is an animation (GIF).
    pub animated: bool,
    /// The audio message is a voice message (the MSC3245 marker key).
    pub voice: bool,
    /// Voice-message waveform peaks, each 0–1024 (MSC3245).
    pub waveform: Option<Vec<u16>>,
    /// The uploaded file's name.
    pub filename: Option<String>,
    /// A location message's `geo:` URI.
    pub geo_uri: Option<String>,
    /// The location's coordinates, parsed from the geo URI when it
    /// parses; both `None` together when it does not.
    pub geo_lat: Option<f64>,
    pub geo_lon: Option<f64>,
}

/// A content-embedded link preview as the UI sees it: the card data
/// plus the image, with the URI convention [`DisplayMedia`] uses —
/// encrypted images carry no URI.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DisplayUrlPreview {
    /// The URL the preview is for — the card's click target.
    pub link: String,
    pub title: String,
    pub site_name: String,
    pub description: Option<String>,
    pub image: Option<DisplayPreviewImage>,
}

/// A preview card's image, mirroring the window's `PreviewImage`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DisplayPreviewImage {
    /// The image's `mxc://` URI, when unencrypted.
    pub url: Option<String>,
    /// True when the image is end-to-end encrypted.
    pub encrypted: bool,
    pub width: Option<u64>,
    pub height: Option<u64>,
}

/// A quote of the event being replied to. The snippet is resolved when
/// the quoted event is in the loaded window; otherwise the UI falls back
/// to a generic quote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReplyPreview {
    pub event_id: String,
    pub sender_name: Option<String>,
    pub body: Option<String>,
}

/// A thread root's summary — the data behind element's reply-count chip.
/// It rides the server's bundled aggregation
/// (`unsigned["m.relations"]["m.thread"]`); a root the server has not
/// bundled carries no summary, so the chip waits for the aggregation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThreadSummary {
    /// Replies in the thread, root excluded.
    pub reply_count: u64,
    /// True when the signed-in user replied in this thread — element's
    /// "My threads" filter reads the same flag from the aggregation.
    pub participated: bool,
    /// The thread's latest message-like event, when the server bundled
    /// it; the target of "jump to latest" affordances.
    pub latest_event_id: Option<String>,
    /// Its plain-text body, for the chip's preview.
    pub latest_body: Option<String>,
}

/// One reaction emoji on an event, with everyone who reacted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reaction {
    pub key: String,
    pub senders: Vec<String>,
}

/// One answer option of a poll: its ID and its text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PollAnswer {
    pub id: String,
    pub text: String,
}

/// One answer's tally: how many users selected it. Results come in
/// the poll's answer order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PollResult {
    pub answer_id: String,
    pub votes: usize,
}

/// Local-echo delivery state of an event this client sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SendState {
    Sending,
    Sent,
    Failed { error: String },
}

/// The authenticity badge element draws on an encrypted message: the
/// SDK's shield state, flattened for the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShieldBadge {
    /// Which problem the shield flags.
    pub code: ShieldCode,
    /// Red when the message's authenticity is in doubt, grey when it is
    /// merely unproven.
    pub tone: ShieldTone,
    /// The human-readable reason — the tooltip text.
    pub message: String,
}

/// How loudly a [`ShieldBadge`] warns: element's two shield colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShieldTone {
    Red,
    Grey,
}

/// Which authenticity problem a [`ShieldBadge`] flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShieldCode {
    AuthenticityNotGuaranteed,
    UnknownDevice,
    UnsignedDevice,
    UnverifiedIdentity,
    VerificationViolation,
    MismatchedSender,
}

// -- Window model (shell-side state) --------------------------------------

/// What a [`TimelineWindow`] holds between fetches: the merged, resolved
/// events of one room, in timeline order (oldest first).
#[derive(Debug, Clone)]
pub struct TimelineWindow {
    room_id: String,
    /// The signed-in user, so the snapshot can mark the user's own
    /// poll selections and receipts exclude the user's own reading;
    /// set once the shell selects the room.
    own_user: Option<String>,
    events: Vec<WindowEvent>,
    /// Read receipts by the event they anchor to, then by reader: a
    /// receipt for an event the window hasn't loaded waits here until
    /// it does, and receipts anchored to hidden events (reactions,
    /// edits) fold into the last shown event above at snapshot time.
    receipts: BTreeMap<String, BTreeMap<String, ReadReceipt>>,
    /// Token for the next back-pagination fetch (`None`: at the start).
    back_token: Option<String>,
    has_more_history: bool,
}

/// One event in a [`TimelineWindow`], resolved for display but not yet
/// decorated or aggregated.
#[derive(Debug, Clone)]
pub struct WindowEvent {
    pub event_id: String,
    pub sender: String,
    pub sender_name: String,
    pub sender_avatar_url: Option<String>,
    /// Milliseconds since the epoch.
    pub ts: u64,
    pub content: WindowContent,
    /// The relation this event carries, if any.
    pub relation: Option<WindowRelation>,
    /// A thread root's summary from the server's bundled aggregation;
    /// replies and un-bundled roots carry `None`.
    pub thread_summary: Option<ThreadSummary>,
    /// Local-echo state; `None` for server events.
    pub echo: Option<EchoState>,
    /// The authenticity shield for an encrypted delivery, when the
    /// sender device's verification state flags a problem.
    pub shield: Option<ShieldBadge>,
}

/// Resolved content of a window event.
#[derive(Debug, Clone)]
pub enum WindowContent {
    Message {
        msgtype: String,
        body: String,
        formatted_body: Option<String>,
        format: Option<String>,
        /// The message's media attachment, for media msgtypes.
        media: Option<Box<WindowMedia>>,
        /// The content-embedded link previews a text message carries
        /// (MSC4095 bundles), parsed from the raw event JSON.
        url_previews: Vec<UrlPreview>,
    },
    System {
        summary: String,
    },
    /// A poll start: the question and answers, flattened from whichever
    /// event shape (stable or unstable) carried them.
    Poll {
        question: String,
        answers: Vec<PollAnswer>,
        disclosed: bool,
        max_selections: u64,
    },
    /// A poll vote: the answer IDs selected on the target poll start.
    /// `labels` carry the answer text so a failed echo can name what
    /// it tried to send; server copies leave them empty.
    PollResponse {
        target: String,
        answers: Vec<String>,
        labels: Vec<String>,
    },
    /// A poll end: closes the target poll start.
    PollEnd {
        target: String,
    },
    Unknown {
        event_type: String,
        /// The event's wire JSON, pretty-printed for element's
        /// "Event source" view. Only relation-less unknowns carry it —
        /// reactions and redactions ride relations and never render.
        raw_json: Option<String>,
    },
    /// The event's content was redacted; element-web hides such events.
    Redacted,
    /// An encrypted event this device could not decrypt. The sender is
    /// visible even when the content is not — encryption hides content,
    /// not the sender — so the row keeps the sender's name and carries
    /// element's failure copy.
    UnableToDecrypt,
}

/// A message's media attachment: the file sources the shell downloads
/// and the metadata the UI renders from. The window side keeps the full
/// [`MediaSource`] — including encrypted-file key material — so the
/// shell can fetch (and later decrypt) media on the UI's behalf.
#[derive(Debug, Clone)]
pub struct WindowMedia {
    /// The file's source. Location messages carry no file — only
    /// `geo_uri`.
    pub source: Option<MediaSource>,
    /// The thumbnail's source, when the event carries one.
    pub thumbnail: Option<MediaSource>,
    /// Metadata from whichever info type the event carries.
    pub info: MediaInfo,
    /// A location message's `geo:` URI.
    pub geo_uri: Option<String>,
}

impl WindowMedia {
    /// The display form: URIs and flags, no crypto material.
    fn display(&self) -> DisplayMedia {
        let (url, encrypted) = match &self.source {
            Some(MediaSource::Plain(url)) => (Some(url.to_string()), false),
            Some(MediaSource::Encrypted(_)) => (None, true),
            None => (None, false),
        };
        let thumbnail_url = match &self.thumbnail {
            Some(MediaSource::Plain(url)) => Some(url.to_string()),
            _ => None,
        };
        let (geo_lat, geo_lon) = self
            .geo_uri
            .as_deref()
            .and_then(parse_geo_uri)
            .map_or((None, None), |(lat, lon)| (Some(lat), Some(lon)));
        DisplayMedia {
            url,
            encrypted,
            thumbnail_url,
            width: self.info.width,
            height: self.info.height,
            mimetype: self.info.mimetype.clone(),
            size: self.info.size,
            duration_ms: self.info.duration_ms,
            blurhash: self.info.blurhash.clone(),
            animated: self.info.animated,
            voice: self.info.voice,
            waveform: self.info.waveform.clone(),
            filename: self.info.filename.clone(),
            geo_uri: self.geo_uri.clone(),
            geo_lat,
            geo_lon,
        }
    }
}

/// Parse a `geo:` URI into (latitude, longitude), mirroring element's
/// parseGeoUri: the coordinates sit before any `;` parameters, and each
/// parses parseFloat-style — a leading number wins over trailing junk
/// like a `?z=14` query.
fn parse_geo_uri(uri: &str) -> Option<(f64, f64)> {
    let uri = uri.trim();
    let rest = uri.strip_prefix("geo:")?;
    let mut coords = rest.split(';').next()?.split(',');
    let latitude = parse_leading_float(coords.next()?)?;
    let longitude = parse_leading_float(coords.next()?)?;
    Some((latitude, longitude))
}

/// parseFloat's leniency: the longest leading run of numeric characters
/// parses, so `13.405?z=14` yields 13.405.
fn parse_leading_float(token: &str) -> Option<f64> {
    let end = token
        .find(|c: char| !(c.is_numeric() || matches!(c, '.' | '+' | '-' | 'e' | 'E')))
        .unwrap_or(token.len());
    token[..end].parse().ok()
}

/// One content-embedded link preview (an MSC4095 bundle entry): the
/// card data below a message, plus its image when the bundle carries a
/// usable one.
#[derive(Debug, Clone)]
pub struct UrlPreview {
    /// The URL the preview is for — the card's click target.
    pub link: String,
    pub title: String,
    /// The site name, derived from the link's hostname.
    pub site_name: String,
    pub description: Option<String>,
    pub image: Option<PreviewImage>,
}

impl UrlPreview {
    /// The display copy: the image's URI convention matches
    /// [`DisplayMedia`]'s — encrypted images carry no URI.
    fn display(&self) -> DisplayUrlPreview {
        DisplayUrlPreview {
            link: self.link.clone(),
            title: self.title.clone(),
            site_name: self.site_name.clone(),
            description: self.description.clone(),
            image: self.image.as_ref().map(|image| DisplayPreviewImage {
                url: match &image.source {
                    MediaSource::Plain(uri) => Some(uri.to_string()),
                    MediaSource::Encrypted(_) => None,
                },
                encrypted: matches!(image.source, MediaSource::Encrypted(_)),
                width: image.width,
                height: image.height,
            }),
        }
    }
}

/// A preview card's image: the source keeps the crypto material so the
/// shell can queue the download like any other media.
#[derive(Debug, Clone)]
pub struct PreviewImage {
    pub source: MediaSource,
    pub width: Option<u64>,
    pub height: Option<u64>,
}

/// Media metadata, flattened from whichever info type the event
/// carries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaInfo {
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub mimetype: Option<String>,
    pub size: Option<u64>,
    /// Playback duration in milliseconds (audio, video).
    pub duration_ms: Option<u64>,
    /// Blurhash placeholder (MSC2448).
    pub blurhash: Option<String>,
    /// The file is an animation (GIF).
    pub animated: bool,
    /// The audio message is a voice message (the MSC3245 marker key).
    pub voice: bool,
    /// Voice-message waveform peaks, each 0–1024 (MSC3245).
    pub waveform: Option<Vec<u16>>,
    /// The uploaded file's name.
    pub filename: Option<String>,
}

/// A relation between this event and another: what it quotes, replaces,
/// annotates, or redacts.
#[derive(Debug, Clone)]
pub enum WindowRelation {
    /// A reply: what this event quotes. An echo knows the quoted
    /// sender; a live event carries only the target's ID — the spec's
    /// `m.in_reply_to` has no sender field.
    Reply {
        target: String,
        sender: Option<String>,
    },
    /// An edit: the target's content is replaced by `content`.
    Replacement {
        target: String,
        content: WindowContent,
    },
    /// A thread message: the thread's root event it belongs to, plus
    /// the event being replied to within the thread — `None` for a
    /// plain thread message, whose `m.in_reply_to` is only element's
    /// fallback for clients without thread support and never renders a
    /// quote.
    Thread {
        root: String,
        reply_to: Option<String>,
    },
    /// A reaction: `key` on the target event.
    Annotation { target: String, key: String },
    /// A redaction: the target event is removed from the timeline.
    Redaction { target: String },
}

/// Delivery state of a local echo, tracked until the server confirms (or
/// rejects) the send.
#[derive(Debug, Clone)]
pub enum EchoState {
    Sending,
    Sent,
    Failed { error: String },
}

/// The echo ID an event with this transaction ID lives under until the
/// server's sync copy replaces it.
pub fn echo_id(txn_id: &str) -> String {
    format!("txn:{txn_id}")
}

/// What a failed local echo carries, for retrying its send: the
/// transaction ID to resend under, the message as typed, and the reply
/// it carried.
#[derive(Debug, Clone)]
pub struct FailedEcho {
    /// The echo's transaction ID — its event ID without the `txn:`
    /// prefix.
    pub txn_id: String,
    /// The message text as typed; a retry renders it through the
    /// markdown path again.
    pub body: String,
    /// The echoed message's msgtype; a media msgtype's retry resends
    /// its attachment instead of re-rendering text.
    pub msgtype: String,
    /// A media echo's attachment — the uploaded file's source and info
    /// — which the retry re-sends without uploading again.
    pub media: Option<WindowMedia>,
    /// The replied-to event's ID and sender, when the message was a
    /// reply.
    pub reply: Option<(String, String)>,
    /// The thread the message composed into — its root event, and the
    /// event being replied to within the thread — when the message was
    /// a thread message; a retry re-sends it into the thread. A plain
    /// thread message carries no reply target, so its retry falls back
    /// to the root as the reply fallback.
    pub thread: Option<(String, Option<String>)>,
    /// A poll start echo: the question and the answers as
    /// (ID, text) pairs, which the retry re-sends as a new poll.
    pub poll_start: Option<(String, Vec<(String, String)>)>,
    /// A vote echo: the target poll and the selected answer IDs, which
    /// the retry re-sends.
    pub poll_vote: Option<(String, Vec<String>)>,
}

#[derive(Debug, thiserror::Error)]
pub enum TimelineError {
    #[error("room {0} is not known to the client")]
    UnknownRoom(String),
    #[error("invalid event ID: {0}")]
    InvalidEventId(String),
    #[error(transparent)]
    Sdk(#[from] matrix_sdk::Error),
}

// -- Fetching --------------------------------------------------------------

/// What to fetch: a page of at most `limit` events, older than `before`
/// (a pagination token or event ID); `None` fetches the latest page.
#[derive(Debug, Clone, Default)]
pub struct TimelineFetch {
    pub before: Option<String>,
    pub limit: u16,
}

impl TimelineFetch {
    /// The latest page of `limit` events.
    pub fn latest(limit: u16) -> Self {
        Self {
            before: None,
            limit,
        }
    }

    /// The page older than the given token.
    pub fn older_than(token: impl Into<String>, limit: u16) -> Self {
        Self {
            before: Some(token.into()),
            limit,
        }
    }
}

impl TimelineWindow {
    /// An empty window for a room, ready for its first fetch.
    pub fn new(room_id: impl Into<String>) -> Self {
        Self {
            room_id: room_id.into(),
            own_user: None,
            events: Vec::new(),
            receipts: BTreeMap::new(),
            back_token: None,
            has_more_history: false,
        }
    }

    /// The signed-in user, for marking the user's own poll selections
    /// and for keeping the user's own reading out of their receipts.
    pub fn set_own_user(&mut self, user: OwnedUserId) {
        self.own_user = Some(user.to_string());
    }

    pub fn room_id(&self) -> &str {
        &self.room_id
    }

    /// Whether older events exist beyond the loaded window.
    pub fn has_more_history(&self) -> bool {
        self.has_more_history
    }

    /// The token for the next back-pagination fetch, if any.
    pub fn back_token(&self) -> Option<&str> {
        self.back_token.as_deref()
    }

    /// Fetch one page and merge it into the window.
    ///
    /// Back-pagination merges the page in front of what is loaded; the
    /// latest page replaces the overlap with what it carries. The window
    /// is capped at [`WINDOW_LIMIT`] events, trimming the oldest.
    pub async fn fetch_page(
        &mut self,
        client: &Client,
        fetch: TimelineFetch,
    ) -> Result<(), TimelineError> {
        let room = client
            .get_room(
                &RoomId::parse(&self.room_id)
                    .map_err(|_| TimelineError::UnknownRoom(self.room_id.clone()))?,
            )
            .ok_or_else(|| TimelineError::UnknownRoom(self.room_id.clone()))?;
        let is_back_pagination = fetch.before.is_some();
        let page = fetch_page(&room, fetch).await?;

        if is_back_pagination {
            self.merge_older(page.events, page.end_token, page.has_more);
        } else {
            self.merge_latest(page.events, page.end_token, page.has_more);
        }
        Ok(())
    }

    /// Whether the event is already loaded in the window: a jump to a
    /// loaded event only needs to scroll, as element's does when the
    /// event is in the sync data.
    pub fn contains_event(&self, event_id: &str) -> bool {
        self.events.iter().any(|event| event.event_id == event_id)
    }

    /// Replace the window with a `/context` page centred on `event_id`:
    /// the target sits in the middle, with up to [`JUMP_CONTEXT`]
    /// events on either side. Pagination re-anchors to the page, so
    /// back-pagination continues from the page's start.
    pub async fn fetch_around(
        &mut self,
        client: &Client,
        event_id: &str,
    ) -> Result<(), TimelineError> {
        let target = EventId::parse(event_id)
            .map_err(|_| TimelineError::InvalidEventId(event_id.to_string()))?;
        let room = client
            .get_room(
                &RoomId::parse(&self.room_id)
                    .map_err(|_| TimelineError::UnknownRoom(self.room_id.clone()))?,
            )
            .ok_or_else(|| TimelineError::UnknownRoom(self.room_id.clone()))?;
        let context = room
            .event_with_context(&target, true, UInt::from(JUMP_CONTEXT), None)
            .await?;

        // Oldest-first: the server carries `events_before` in reverse
        // chronological order, the target between the two halves.
        let mut chunk = context.events_before;
        chunk.reverse();
        chunk.extend(context.event);
        chunk.extend(context.events_after);

        let senders = unique_senders(&chunk);
        let names = resolve_sender_names(&room, &senders).await;
        let events: Vec<WindowEvent> = chunk
            .iter()
            .filter_map(|event| resolve_event(event, &names))
            .collect();

        self.events = events;
        trim_oldest(&mut self.events);
        self.back_token = context.prev_batch_token;
        // A start token exists whenever older events do.
        self.has_more_history = self.back_token.is_some();
        Ok(())
    }

    /// Replace the window with the room's latest page: the way back to
    /// the live edge after a context jump left the window short of the
    /// newest events.
    pub async fn fetch_latest(&mut self, client: &Client) -> Result<(), TimelineError> {
        let room = client
            .get_room(
                &RoomId::parse(&self.room_id)
                    .map_err(|_| TimelineError::UnknownRoom(self.room_id.clone()))?,
            )
            .ok_or_else(|| TimelineError::UnknownRoom(self.room_id.clone()))?;
        let page = fetch_page(&room, TimelineFetch::latest(PAGE_SIZE)).await?;
        self.events = page.events;
        trim_oldest(&mut self.events);
        self.back_token = page.end_token;
        self.has_more_history = page.has_more;
        Ok(())
    }

    /// Merge a freshly fetched latest page: everything at or after the
    /// page's oldest event is replaced, so re-selecting a room does not
    /// duplicate events.
    fn merge_latest(
        &mut self,
        events: Vec<WindowEvent>,
        end_token: Option<String>,
        has_more: bool,
    ) {
        if let Some(first) = events.first()
            && let Some(position) = self
                .events
                .iter()
                .position(|event| event.event_id == first.event_id)
        {
            self.events.drain(position..);
        }
        self.events.extend(events);
        trim_oldest(&mut self.events);
        // Without an end token, paginate from the oldest event still
        // loaded — after trimming, so the token names a real event.
        self.back_token =
            end_token.or_else(|| self.events.first().map(|event| event.event_id.clone()));
        self.has_more_history = has_more;
    }

    /// Merge a back-pagination page in front of the loaded window;
    /// trimming drops the oldest, as element's unpagination does.
    fn merge_older(&mut self, events: Vec<WindowEvent>, end_token: Option<String>, has_more: bool) {
        self.events.splice(0..0, events);
        trim_oldest(&mut self.events);
        self.back_token = end_token;
        self.has_more_history = has_more;
    }

    /// Append a live event (arrived through sync) to the window.
    ///
    /// Events already in the window are ignored; an event whose
    /// `transaction_id` matches a local echo replaces that echo — the
    /// server's copy of a message this client sent. Echoes live under
    /// the event ID `txn:<transaction id>` until the server confirms.
    pub fn append_live(&mut self, event: WindowEvent, transaction_id: Option<&str>) {
        if self
            .events
            .iter()
            .any(|existing| existing.event_id == event.event_id)
        {
            return;
        }
        if let Some(txn) = transaction_id {
            let echo_id = echo_id(txn);
            if let Some(echo) = self
                .events
                .iter_mut()
                .find(|existing| existing.event_id == echo_id)
            {
                *echo = event;
                return;
            }
        }
        self.events.push(event);
        trim_oldest(&mut self.events);
    }

    /// Move a local echo to a new delivery state, once the send request
    /// completes.
    pub fn set_echo_state(&mut self, txn_id: &str, state: EchoState) {
        let id = echo_id(txn_id);
        if let Some(event) = self.events.iter_mut().find(|event| event.event_id == id) {
            event.echo = Some(state);
        }
    }

    /// A failed echo by its echo ID, for retrying its send. `None` when
    /// no failed echo lives under that ID.
    pub fn failed_echo(&self, echo_event_id: &str) -> Option<FailedEcho> {
        let event = self.events.iter().find(|event| {
            event.event_id == echo_event_id && matches!(event.echo, Some(EchoState::Failed { .. }))
        })?;
        let txn_id = event.event_id.strip_prefix("txn:")?.to_string();
        let (body, msgtype, media, poll_start, poll_vote) = match &event.content {
            // Echoes are messages, polls, or votes; anything else under
            // an echo ID is not retryable.
            WindowContent::Message {
                msgtype,
                body,
                media,
                ..
            } => (
                body.clone(),
                msgtype.clone(),
                media.as_deref().cloned(),
                None,
                None,
            ),
            WindowContent::Poll {
                question, answers, ..
            } => (
                question.clone(),
                "m.poll.start".to_string(),
                None,
                Some((
                    question.clone(),
                    answers
                        .iter()
                        .map(|a| (a.id.clone(), a.text.clone()))
                        .collect(),
                )),
                None,
            ),
            WindowContent::PollResponse {
                target,
                answers,
                labels,
            } => (
                format!("Vote: {}", labels.join(", ")),
                "m.poll.response".to_string(),
                None,
                None,
                Some((target.clone(), answers.clone())),
            ),
            _ => return None,
        };
        let reply = match &event.relation {
            Some(WindowRelation::Reply { target, sender }) => sender
                .as_deref()
                .map(|sender| (target.clone(), sender.to_string())),
            _ => None,
        };
        let thread = match &event.relation {
            Some(WindowRelation::Thread { root, reply_to }) => {
                Some((root.clone(), reply_to.clone()))
            }
            _ => None,
        };
        Some(FailedEcho {
            txn_id,
            body,
            msgtype,
            media,
            reply,
            thread,
            poll_start,
            poll_vote,
        })
    }

    /// The newest real event's ID — echoes are not room events, so they
    /// never count when marking the room read.
    pub fn latest_event_id(&self) -> Option<&str> {
        self.events
            .iter()
            .rev()
            .find(|event| event.echo.is_none())
            .map(|event| event.event_id.as_str())
    }

    /// The media attachment of the event with this ID, if it carries
    /// one. The shell resolves download sources — encrypted key
    /// material included — through this, so crypto never crosses IPC.
    pub fn media_of(&self, event_id: &str) -> Option<&WindowMedia> {
        self.events
            .iter()
            .find(|event| event.event_id == event_id)
            .and_then(|event| match &event.content {
                WindowContent::Message { media, .. } => media.as_deref(),
                _ => None,
            })
    }

    /// A link preview image's download source, found by the event and
    /// the preview's matched URL. The shell resolves it the same way as
    /// [`TimelineWindow::media_of`], so encrypted preview images keep
    /// their key material out of IPC.
    pub fn preview_image_of(&self, event_id: &str, link: &str) -> Option<&PreviewImage> {
        self.events
            .iter()
            .find(|event| event.event_id == event_id)
            .and_then(|event| match &event.content {
                WindowContent::Message { url_previews, .. } => url_previews
                    .iter()
                    .find(|preview| preview.link == link)
                    .and_then(|preview| preview.image.as_ref()),
                _ => None,
            })
    }

    /// Absorb a chunk of live events from a sync update for this room.
    ///
    /// Sender names and renderable content are resolved as for fetched
    /// pages; each message's `unsigned.transaction_id` ties the server's
    /// copy to the local echo this client created when it sent the
    /// message, so [`TimelineWindow::append_live`] replaces the echo.
    pub async fn absorb_live(&mut self, room: &Room, chunk: &[TimelineEvent]) {
        let senders = unique_senders(chunk);
        let names = resolve_sender_names(room, &senders).await;
        for event in chunk {
            if let Some(window_event) = resolve_event(event, &names) {
                let txn = transaction_id_of(event);
                // A thread reply for a root already in the window bumps
                // the root's summary: the server re-sends updated
                // aggregations in later syncs but does not re-emit the
                // root, so without the event cache the window keeps the
                // count current itself. Repeat deliveries change nothing.
                let fresh = !self
                    .events
                    .iter()
                    .any(|existing| existing.event_id == window_event.event_id);
                if fresh
                    && let Some(WindowRelation::Thread { root, .. }) =
                        window_event.relation.as_ref()
                {
                    self.bump_thread_summary(root, &window_event);
                }
                self.append_live(window_event, txn.as_deref());
            }
        }
    }

    /// Fold a sync update's ephemeral events into the window's read
    /// receipts: every public `m.read` from someone other than the user
    /// marks that reader. Private receipts stay private, a reader's
    /// latest receipt for an event replaces their earlier one, and the
    /// snapshot attaches them to the events they anchor to.
    pub async fn absorb_receipts(
        &mut self,
        room: &Room,
        ephemeral: &[ruma::serde::Raw<ruma::events::AnySyncEphemeralRoomEvent>],
    ) {
        for event in ephemeral {
            let Ok(ruma::events::AnySyncEphemeralRoomEvent::Receipt(receipt)) = event.deserialize()
            else {
                continue;
            };
            for (event_id, receipts) in &receipt.content.0 {
                // Only public read receipts draw a reader row: private
                // ones belong to their sender alone, and other receipt
                // types carry no reader to show.
                let Some(readers) = receipts.get(&ruma::events::receipt::ReceiptType::Read) else {
                    continue;
                };
                for (user_id, entry) in readers {
                    if self.own_user.as_deref() == Some(user_id.as_str()) {
                        continue;
                    }
                    let receipt = ReadReceipt {
                        user_id: user_id.to_string(),
                        name: receipt_reader_name(room, user_id).await,
                        ts: entry
                            .ts
                            .map(|ts| u64::from(ts.get()))
                            .unwrap_or_else(now_millis),
                    };
                    self.receipts
                        .entry(event_id.to_string())
                        .or_default()
                        .insert(user_id.to_string(), receipt);
                }
            }
        }
    }

    /// Re-derive a thread root's summary when one of its replies arrives
    /// live. A root outside the window keeps its fetched count until the
    /// next fetch reloads it.
    fn bump_thread_summary(&mut self, root: &str, reply: &WindowEvent) {
        let Some(root_event) = self.events.iter_mut().find(|event| event.event_id == root) else {
            return;
        };
        let Some(summary) = root_event.thread_summary.as_mut() else {
            return;
        };
        summary.reply_count += 1;
        summary.latest_event_id = Some(reply.event_id.clone());
        summary.latest_body = match &reply.content {
            WindowContent::Message { body, .. } => Some(body.clone()),
            _ => None,
        };
        if self.own_user.as_deref() == Some(reply.sender.as_str()) {
            summary.participated = true;
        }
    }

    /// The renderable snapshot: relations aggregated, decorations
    /// computed. `read_marker` is the event the read marker sits at.
    pub fn snapshot(&self, read_marker: Option<&str>) -> TimelineSnapshot {
        build_snapshot(
            &self.room_id,
            &self.events,
            self.has_more_history,
            read_marker,
            self.own_user.as_deref(),
            &self.receipts,
        )
    }
}

// -- Thread window (shell-side state) ----------------------------------------

/// A thread's window: the root event pinned at the top and its replies,
/// resolved for display but not yet decorated or aggregated. Replies load
/// like a room's timeline — the latest page first, pagination walking
/// backwards — while the root seeds the window, so element's thread view
/// always shows the message the thread grew from.
pub struct ThreadWindow {
    room_id: String,
    root_event_id: OwnedEventId,
    /// The signed-in user, so the snapshot can flag the user's own poll
    /// selections; set once the shell opens the thread.
    own_user: Option<String>,
    /// The thread's root event, resolved once by the first fetch.
    root: Option<WindowEvent>,
    /// The thread's replies, oldest first.
    events: Vec<WindowEvent>,
    /// Token for the next back-pagination fetch (`None`: at the start).
    back_token: Option<String>,
    has_more_history: bool,
}

impl ThreadWindow {
    pub fn new(room_id: impl Into<String>, root_event_id: OwnedEventId) -> Self {
        Self {
            room_id: room_id.into(),
            root_event_id,
            own_user: None,
            root: None,
            events: Vec::new(),
            back_token: None,
            has_more_history: false,
        }
    }

    pub fn set_own_user(&mut self, user: OwnedUserId) {
        self.own_user = Some(user.to_string());
    }

    pub fn room_id(&self) -> &str {
        &self.room_id
    }

    pub fn root_event_id(&self) -> &str {
        self.root_event_id.as_str()
    }

    pub fn has_more_history(&self) -> bool {
        self.has_more_history
    }

    pub fn back_token(&self) -> Option<&str> {
        self.back_token.as_deref()
    }

    /// Seed the window: resolve the root event once — a root the client
    /// cannot fetch leaves the window without one, and the thread renders
    /// its replies alone — then fetch the thread's latest replies below it.
    pub async fn fetch_initial(&mut self, client: &Client) -> Result<(), TimelineError> {
        let room = room_of(client, &self.room_id)?;
        if self.root.is_none() {
            self.root = resolve_thread_root(&room, &self.root_event_id).await;
        }
        let page = fetch_thread_page(&room, &self.root_event_id, None, PAGE_SIZE).await?;
        self.events = page.events;
        self.back_token = page.end_token;
        self.has_more_history = page.has_more;
        Ok(())
    }

    /// The next page of older replies, merged in front of the loaded ones;
    /// the root stays pinned at the top and trimming drops the oldest
    /// replies, as the room window's does.
    pub async fn fetch_older(&mut self, client: &Client) -> Result<(), TimelineError> {
        let room = room_of(client, &self.room_id)?;
        let token = self
            .back_token
            .clone()
            .ok_or_else(|| TimelineError::UnknownRoom(self.room_id.clone()))?;
        let page = fetch_thread_page(&room, &self.root_event_id, Some(&token), PAGE_SIZE).await?;
        self.events.splice(0..0, page.events);
        trim_oldest(&mut self.events);
        self.back_token = page.end_token;
        self.has_more_history = page.has_more;
        Ok(())
    }

    /// Absorb a chunk of live events from a sync update for this room: a
    /// reply to this thread joins the window; anything else belongs to the
    /// room timeline, whose observer keeps the root's summary current.
    pub async fn absorb_live(&mut self, room: &Room, chunk: &[TimelineEvent]) {
        let senders = unique_senders(chunk);
        let names = resolve_sender_names(room, &senders).await;
        for event in chunk {
            if let Some(window_event) = resolve_event(event, &names) {
                let is_reply = matches!(
                    &window_event.relation,
                    Some(WindowRelation::Thread { root, .. }) if root == self.root_event_id.as_str()
                );
                if is_reply {
                    // The server's copy of a local echo carries the same
                    // transaction ID and replaces it, as the room window's
                    // does.
                    let txn = transaction_id_of(event);
                    self.push_live(window_event, txn.as_deref());
                }
            }
        }
    }

    /// Insert a local echo into the window: the message as typed, under
    /// its echo ID — the server's copy (same transaction ID) replaces it
    /// when sync delivers it, as the room window's does.
    pub fn insert_echo(&mut self, event: WindowEvent) {
        self.push_live(event, None);
    }

    /// Move a local echo to a new delivery state, once the send request
    /// completes.
    pub fn set_echo_state(&mut self, txn_id: &str, state: EchoState) {
        let id = echo_id(txn_id);
        if let Some(event) = self.events.iter_mut().find(|event| event.event_id == id) {
            event.echo = Some(state);
        }
    }

    /// The event a plain thread message falls back to: the thread's
    /// latest real event, or its root when the thread holds no replies
    /// yet — element's thread composer sends plain messages with the
    /// thread's latest event as the fallback, so unthreaded clients can
    /// show them in context. Local echoes never count: their transaction
    /// IDs are not event IDs the server accepts.
    pub fn fallback_event_id(&self) -> &str {
        self.events
            .iter()
            .rev()
            .find(|event| event.echo.is_none())
            .map(|event| event.event_id.as_str())
            .unwrap_or(self.root_event_id.as_str())
    }

    /// Add a live event: an event already present stays, and the
    /// server's copy of a local echo — same transaction ID — replaces
    /// the echo, as [`TimelineWindow::append_live`] does.
    fn push_live(&mut self, event: WindowEvent, transaction_id: Option<&str>) {
        if self
            .events
            .iter()
            .any(|existing| existing.event_id == event.event_id)
        {
            return;
        }
        if let Some(txn) = transaction_id {
            let echo = echo_id(txn);
            if let Some(existing) = self
                .events
                .iter_mut()
                .find(|existing| existing.event_id == echo)
            {
                *existing = event;
                return;
            }
        }
        self.events.push(event);
        trim_oldest(&mut self.events);
    }

    /// The renderable snapshot: the root first, then the replies, with the
    /// same decorations a room timeline computes.
    pub fn snapshot(&self) -> ThreadSnapshot {
        let mut all = Vec::with_capacity(self.events.len() + 1);
        all.extend(self.root.iter().cloned());
        all.extend(self.events.iter().cloned());
        // Thread replies carry no receipt rows: receipts anchor to room
        // timeline events, and the thread window doesn't ingest them.
        let snapshot = build_snapshot(
            &self.room_id,
            &all,
            self.has_more_history,
            None,
            self.own_user.as_deref(),
            &BTreeMap::new(),
        );
        ThreadSnapshot {
            room_id: self.room_id.clone(),
            root_event_id: self.root_event_id.to_string(),
            events: snapshot.events,
            has_more_history: self.has_more_history,
        }
    }
}

/// The client's copy of a room, by ID.
fn room_of(client: &Client, room_id: &str) -> Result<Room, TimelineError> {
    client
        .get_room(
            &RoomId::parse(room_id).map_err(|_| TimelineError::UnknownRoom(room_id.to_string()))?,
        )
        .ok_or_else(|| TimelineError::UnknownRoom(room_id.to_string()))
}

/// Resolve the thread's root event. A root the server will not hand back —
/// redacted out of the window, or gone — resolves to nothing, and the
/// thread renders its replies alone.
async fn resolve_thread_root(room: &Room, root_event_id: &OwnedEventId) -> Option<WindowEvent> {
    let event = room.event(root_event_id, None).await.ok()?;
    let sender = event.sender().map(|user| user.to_string())?;
    let names = resolve_sender_names(room, &[sender]).await;
    resolve_event(&event, &names)
}

/// Fetch one page of a thread's replies: the events related to the root —
/// its `m.thread` replies, plus the reactions and edits those carry — in
/// the server's backward order, normalized to oldest-first like a room's
/// page. Backward pagination continues from the response's `next_batch`
/// token, the one the SDK's thread paginator feeds back; reaching the
/// thread start clears it.
async fn fetch_thread_page(
    room: &Room,
    root_event_id: &OwnedEventId,
    from: Option<&str>,
    limit: u16,
) -> Result<Page, TimelineError> {
    let options = matrix_sdk::room::RelationsOptions {
        from: from.map(str::to_string),
        dir: ruma::api::Direction::Backward,
        limit: Some(limit.into()),
        include_relations: matrix_sdk::room::IncludeRelations::AllRelations,
        recurse: true,
    };
    let relations = room.relations(root_event_id.to_owned(), options).await?;

    let mut chunk = relations.chunk;
    chunk.sort_by(|a, b| {
        (timestamp_of(a), a.event_id().map(|id| id.to_string()))
            .cmp(&(timestamp_of(b), b.event_id().map(|id| id.to_string())))
    });

    let senders = unique_senders(&chunk);
    let names = resolve_sender_names(room, &senders).await;

    let events = chunk
        .iter()
        .filter_map(|event| resolve_event(event, &names))
        .collect();

    // A response without a token reached the thread's start.
    Ok(Page {
        events,
        end_token: relations.next_batch_token.clone(),
        has_more: relations.next_batch_token.is_some(),
    })
}

// -- Thread list (shell-side state) -------------------------------------------

/// Which threads a list fetch includes — element's "Show" filter over a
/// room's threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThreadFilter {
    /// Every thread in the room.
    All,
    /// Only threads the signed-in user participated in.
    Participated,
}

/// A room's thread list ready to render: its thread roots, ordered by
/// most recent activity — the server's order, which the list keeps —
/// with the pagination state loading more needs.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ThreadListSnapshot {
    pub room_id: String,
    /// Renderable root events; each carries its bundled thread summary,
    /// so a row shows its reply count like a timeline root does.
    pub events: Vec<DisplayEvent>,
    /// Older-activity threads exist: loading more can fetch them.
    pub has_more_history: bool,
}

/// A room's thread list: the thread roots fetched page by page, the way
/// element's thread panel lists them. Roots only — the replies load with
/// the thread itself — and no live observer: the list refreshes when it
/// opens or loads more.
pub struct ThreadListWindow {
    room_id: String,
    filter: ThreadFilter,
    /// The thread roots, in the server's order: most recent activity
    /// first.
    events: Vec<WindowEvent>,
    /// Token for the next page (`None`: at the end of the history).
    from_token: Option<String>,
    has_more_history: bool,
}

impl ThreadListWindow {
    pub fn new(room_id: impl Into<String>, filter: ThreadFilter) -> Self {
        Self {
            room_id: room_id.into(),
            filter,
            events: Vec::new(),
            from_token: None,
            has_more_history: false,
        }
    }

    pub fn has_more_history(&self) -> bool {
        self.has_more_history
    }

    /// Fetch the list's first page: the room's most recent threads.
    pub async fn fetch_initial(&mut self, client: &Client) -> Result<(), TimelineError> {
        let room = room_of(client, &self.room_id)?;
        let page = fetch_thread_list_page(&room, self.filter, None, PAGE_SIZE).await?;
        self.events = page.events;
        self.from_token = page.end_token;
        self.has_more_history = page.has_more;
        Ok(())
    }

    /// The next page of older-activity threads, appended after the
    /// loaded ones — the list's order is the server's, newest activity
    /// first.
    pub async fn fetch_older(&mut self, client: &Client) -> Result<(), TimelineError> {
        let room = room_of(client, &self.room_id)?;
        let token = self
            .from_token
            .clone()
            .ok_or_else(|| TimelineError::UnknownRoom(self.room_id.clone()))?;
        let page = fetch_thread_list_page(&room, self.filter, Some(&token), PAGE_SIZE).await?;
        self.events.extend(page.events);
        self.from_token = page.end_token;
        self.has_more_history = page.has_more;
        Ok(())
    }

    /// The renderable snapshot: the room's thread roots with the same
    /// decorations a room timeline computes.
    pub fn snapshot(&self) -> ThreadListSnapshot {
        let snapshot = build_snapshot(
            &self.room_id,
            &self.events,
            self.has_more_history,
            None,
            None,
            &BTreeMap::new(),
        );
        ThreadListSnapshot {
            room_id: self.room_id.clone(),
            events: snapshot.events,
            has_more_history: self.has_more_history,
        }
    }
}

/// Fetch one page of a room's thread list: the thread roots ordered by
/// most recent activity — the server's order, which the window keeps —
/// each carrying its bundled thread summary. Pagination continues from
/// the response's `next_batch` token, which the SDK surfaces as the
/// roots' `prev_batch_token`; reaching the end of the history clears it.
async fn fetch_thread_list_page(
    room: &Room,
    filter: ThreadFilter,
    from: Option<&str>,
    limit: u16,
) -> Result<Page, TimelineError> {
    let options = matrix_sdk::room::ListThreadsOptions {
        include_threads: match filter {
            ThreadFilter::All => ruma::api::client::threads::get_threads::v1::IncludeThreads::All,
            ThreadFilter::Participated => {
                ruma::api::client::threads::get_threads::v1::IncludeThreads::Participated
            }
        },
        from: from.map(str::to_string),
        limit: Some(limit.into()),
    };
    let roots = room.list_threads(options).await?;

    let senders = unique_senders(&roots.chunk);
    let names = resolve_sender_names(room, &senders).await;

    let events = roots
        .chunk
        .iter()
        .filter_map(|event| resolve_event(event, &names))
        .collect();

    // A response without a token reached the end of the room's history.
    Ok(Page {
        events,
        end_token: roots.prev_batch_token.clone(),
        has_more: roots.prev_batch_token.is_some(),
    })
}

fn trim_oldest(events: &mut Vec<WindowEvent>) {
    let excess = events.len().saturating_sub(WINDOW_LIMIT);
    if excess > 0 {
        events.drain(0..excess);
    }
}

/// One fetched page, before it joins the window.
struct Page {
    events: Vec<WindowEvent>,
    /// Token for the next back-pagination step.
    end_token: Option<String>,
    has_more: bool,
}

/// Fetch one page of the room's timeline, oldest event first.
async fn fetch_page(room: &Room, fetch: TimelineFetch) -> Result<Page, TimelineError> {
    let mut options = matrix_sdk::room::MessagesOptions::backward();
    options.limit = fetch.limit.into();
    if let Some(before) = &fetch.before {
        options = options.from(before.as_str());
    }
    let messages = room.messages(options).await?;

    // `/messages` ordering is the server's; normalize to oldest-first by
    // (timestamp, event ID) so pagination and grouping are deterministic.
    let mut chunk = messages.chunk;
    chunk.sort_by(|a, b| {
        (timestamp_of(a), a.event_id().map(|id| id.to_string()))
            .cmp(&(timestamp_of(b), b.event_id().map(|id| id.to_string())))
    });

    let senders = unique_senders(&chunk);
    let names = resolve_sender_names(room, &senders).await;

    let events = chunk
        .iter()
        .filter_map(|event| resolve_event(event, &names))
        .collect();

    // A full page means the server may have more history above it.
    let has_more = chunk.len() as u16 == fetch.limit;

    Ok(Page {
        events,
        end_token: messages.end.clone(),
        has_more,
    })
}

fn timestamp_of(event: &TimelineEvent) -> u64 {
    event.timestamp.map_or(0, |ts| u64::from(ts.get()))
}

/// The distinct senders of a chunk, for batched name resolution.
fn unique_senders(chunk: &[TimelineEvent]) -> Vec<String> {
    let mut senders = Vec::new();
    for event in chunk {
        let sender = match &event.kind {
            matrix_sdk::deserialized_responses::TimelineEventKind::PlainText { event } => event
                .deserialize()
                .ok()
                .map(|event| event.sender().to_string()),
            matrix_sdk::deserialized_responses::TimelineEventKind::Decrypted(decrypted) => {
                decrypted
                    .event
                    .deserialize()
                    .ok()
                    .map(|event| event.sender().to_string())
            }
            // The encrypted event's sender is readable even when its
            // content is not.
            matrix_sdk::deserialized_responses::TimelineEventKind::UnableToDecrypt { .. } => {
                event.sender().map(|user| user.to_string())
            }
        };
        if let Some(sender) = sender
            && !senders.contains(&sender)
        {
            senders.push(sender);
        }
    }
    senders
}

/// Resolve display names from the room's synced members; senders whose
/// membership was never synced fall back to their localpart.
async fn resolve_sender_names(
    room: &Room,
    senders: &[String],
) -> HashMap<String, (String, Option<String>)> {
    let mut names = HashMap::new();
    for sender in senders {
        let Ok(user_id) = sender.parse::<OwnedUserId>() else {
            continue;
        };
        let (display_name, avatar_url) = match room.get_member_no_sync(&user_id).await {
            Ok(Some(member)) => (
                member
                    .display_name()
                    .map(|name| name.to_string())
                    .unwrap_or_else(|| user_id.localpart().to_string()),
                member.avatar_url().map(|url| url.to_string()),
            ),
            _ => (user_id.localpart().to_string(), None),
        };
        names.insert(sender.clone(), (display_name, avatar_url));
    }
    names
}

/// A reader's display name for the receipt row, falling back to their
/// localpart when the room carries no member record for them.
async fn receipt_reader_name(room: &Room, user_id: &ruma::UserId) -> String {
    match room.get_member_no_sync(user_id).await {
        Ok(Some(member)) => member
            .display_name()
            .map(str::to_string)
            .unwrap_or_else(|| user_id.localpart().to_string()),
        _ => user_id.localpart().to_string(),
    }
}

/// Resolve one raw timeline event into a window event, or `None` when it
/// carries nothing renderable.
fn resolve_event(
    event: &TimelineEvent,
    names: &HashMap<String, (String, Option<String>)>,
) -> Option<WindowEvent> {
    let ts = event.timestamp.map_or(0, |ts| u64::from(ts.get()));
    let mut shield = None;
    let mut resolved = match &event.kind {
        matrix_sdk::deserialized_responses::TimelineEventKind::PlainText { event } => {
            let timeline = event.deserialize().ok()?;
            resolve_sync_timeline(&timeline, names, ts)
        }
        matrix_sdk::deserialized_responses::TimelineEventKind::Decrypted(decrypted) => {
            shield = shield_badge_of(&decrypted.encryption_info.verification_state);
            let timeline = decrypted.event.deserialize().ok()?;
            resolve_plain_timeline(&timeline, names)
        }
        // An encrypted event this device could not decrypt: element keeps
        // the sender's row and shows the failure's copy. The sender is
        // readable even when the content is not.
        matrix_sdk::deserialized_responses::TimelineEventKind::UnableToDecrypt { .. } => {
            let sender = event
                .sender()
                .map_or_else(String::new, |user| user.to_string());
            let event_id = event
                .event_id()
                .map_or_else(String::new, |id| id.to_string());
            let base = base_for(&event_id, &sender, ts, names);
            Some(base.window_event(WindowContent::UnableToDecrypt, None))
        }
    }?;
    resolved.shield = shield;
    // Thread roots carry the server's bundled aggregation — the reply
    // count, participation flag and latest message behind the chip.
    resolved.thread_summary = thread_summary_of(event);
    // Link-preview bundles ride in content keys ruma drops, so they
    // parse from the raw JSON and attach to the text message.
    if let WindowContent::Message {
        msgtype,
        body,
        url_previews,
        ..
    } = &mut resolved.content
        && msgtype == "m.text"
    {
        *url_previews = parse_url_previews(event.raw().json().get(), body);
    }
    // Unknown events keep their wire JSON for element's "Event source"
    // view; reactions and redactions ride relations and never render.
    if resolved.relation.is_none()
        && let WindowContent::Unknown { raw_json, .. } = &mut resolved.content
    {
        *raw_json = pretty_event_json(event.raw().json().get());
    }
    Some(resolved)
}

/// A thread root's summary from the server's bundled aggregation
/// (`unsigned["m.relations"]["m.thread"]`). Roots the server has not
/// bundled — ones this client just sent, or a server that does not
/// aggregate — carry no summary, so the chip waits for the aggregation.
fn thread_summary_of(event: &TimelineEvent) -> Option<ThreadSummary> {
    let bundled = matrix_sdk::serde_helpers::extract_bundled_thread(event.raw())?;
    let latest = &bundled.latest_event;
    Some(ThreadSummary {
        reply_count: widen(Some(&bundled.count)).unwrap_or(0),
        participated: bundled.current_user_participated,
        latest_event_id: latest
            .get_field::<ruma::OwnedEventId>("event_id")
            .ok()
            .flatten()
            .map(|id| id.to_string()),
        latest_body: latest.deserialize().ok().and_then(|event| match event {
            AnySyncMessageLikeEvent::RoomMessage(SyncMessageLikeEvent::Original(original)) => {
                Some(original.content.body().to_string())
            }
            _ => None,
        }),
    })
}

/// The badge for a decrypted event's verification state, decorated the
/// way element does: the SDK's lax ruleset. Most of the SDK's messages
/// already match element's tooltip copy; the verification violation and
/// the mismatched sender are named element's way instead.
fn shield_badge_of(state: &VerificationState) -> Option<ShieldBadge> {
    let (code, tone, message) = match state.to_shield_state_lax() {
        ShieldState::None => return None,
        ShieldState::Red { code, message } => (code, ShieldTone::Red, message),
        ShieldState::Grey { code, message } => (code, ShieldTone::Grey, message),
    };
    let message = match code {
        ShieldStateCode::VerificationViolation => {
            "Sender's verified digital identity was reset".to_string()
        }
        ShieldStateCode::MismatchedSender => {
            "The sender of the event does not match the owner of the device that sent it."
                .to_string()
        }
        _ => message.to_string(),
    };
    Some(ShieldBadge {
        code: shield_code_of(code),
        tone,
        message,
    })
}

fn shield_code_of(code: ShieldStateCode) -> ShieldCode {
    match code {
        ShieldStateCode::AuthenticityNotGuaranteed => ShieldCode::AuthenticityNotGuaranteed,
        ShieldStateCode::UnknownDevice => ShieldCode::UnknownDevice,
        ShieldStateCode::UnsignedDevice => ShieldCode::UnsignedDevice,
        ShieldStateCode::UnverifiedIdentity => ShieldCode::UnverifiedIdentity,
        ShieldStateCode::VerificationViolation => ShieldCode::VerificationViolation,
        ShieldStateCode::MismatchedSender => ShieldCode::MismatchedSender,
    }
}

/// The transaction ID a message event carries in `unsigned` — the one
/// this client generated when it sent the message, tying the server's
/// copy to its local echo. Every message-like type can carry one, so
/// the event's own accessor answers for all of them.
fn transaction_id_of(event: &TimelineEvent) -> Option<String> {
    match &event.kind {
        matrix_sdk::deserialized_responses::TimelineEventKind::PlainText { event } => event
            .deserialize()
            .ok()?
            .transaction_id()
            .map(|txn| txn.to_string()),
        matrix_sdk::deserialized_responses::TimelineEventKind::Decrypted(decrypted) => decrypted
            .event
            .deserialize()
            .ok()?
            .transaction_id()
            .map(|txn| txn.to_string()),
        matrix_sdk::deserialized_responses::TimelineEventKind::UnableToDecrypt { .. } => None,
    }
}

/// Everything a resolved event shares, whatever its exact type.
#[derive(Clone)]
struct EventBase {
    event_id: String,
    sender: String,
    sender_name: String,
    sender_avatar_url: Option<String>,
    ts: u64,
}

impl EventBase {
    fn window_event(
        &self,
        content: WindowContent,
        relation: Option<WindowRelation>,
    ) -> WindowEvent {
        WindowEvent {
            event_id: self.event_id.clone(),
            sender: self.sender.clone(),
            sender_name: self.sender_name.clone(),
            sender_avatar_url: self.sender_avatar_url.clone(),
            ts: self.ts,
            content,
            relation,
            thread_summary: None,
            echo: None,
            shield: None,
        }
    }
}

fn base_for(
    event_id: &str,
    sender: &str,
    ts: u64,
    names: &HashMap<String, (String, Option<String>)>,
) -> EventBase {
    let (sender_name, sender_avatar_url) = names.get(sender).cloned().unwrap_or_else(|| {
        (
            sender
                .rsplit_once(':')
                .map_or_else(|| sender.to_string(), |(name, _)| name.to_string()),
            None,
        )
    });
    EventBase {
        event_id: event_id.to_string(),
        sender: sender.to_string(),
        sender_name,
        sender_avatar_url,
        ts,
    }
}

fn resolve_sync_timeline(
    timeline: &AnySyncTimelineEvent,
    names: &HashMap<String, (String, Option<String>)>,
    ts: u64,
) -> Option<WindowEvent> {
    match timeline {
        AnySyncTimelineEvent::MessageLike(message) => {
            let base = base_for(
                message.event_id().as_ref(),
                message.sender().as_ref(),
                ts,
                names,
            );
            match message {
                AnySyncMessageLikeEvent::RoomMessage(SyncMessageLikeEvent::Original(original)) => {
                    resolve_room_message(&base, &original.content)
                }
                AnySyncMessageLikeEvent::RoomMessage(SyncMessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnySyncMessageLikeEvent::Reaction(SyncMessageLikeEvent::Original(original)) => {
                    Some(base.window_event(
                        WindowContent::Unknown {
                            event_type: "m.reaction".to_string(),
                            raw_json: None,
                        },
                        Some(WindowRelation::Annotation {
                            target: original.content.relates_to.event_id.to_string(),
                            key: original.content.relates_to.key.clone(),
                        }),
                    ))
                }
                AnySyncMessageLikeEvent::Reaction(SyncMessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnySyncMessageLikeEvent::RoomRedaction(SyncRoomRedactionEvent::Original(
                    original,
                )) => {
                    Some(
                        base.window_event(
                            WindowContent::Unknown {
                                event_type: "m.room.redaction".to_string(),
                                raw_json: None,
                            },
                            original.content.redacts.as_ref().map(|target| {
                                WindowRelation::Redaction {
                                    target: target.to_string(),
                                }
                            }),
                        ),
                    )
                }
                AnySyncMessageLikeEvent::RoomRedaction(SyncRoomRedactionEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnySyncMessageLikeEvent::Sticker(SyncMessageLikeEvent::Original(original)) => {
                    Some(sticker_window_event(&base, &original.content))
                }
                AnySyncMessageLikeEvent::Sticker(SyncMessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnySyncMessageLikeEvent::Location(SyncMessageLikeEvent::Original(original)) => {
                    let relation = match original.content.relates_to.as_ref() {
                        Some(Relation::Reply(reply)) => Some(WindowRelation::Reply {
                            target: reply.in_reply_to.event_id.to_string(),
                            sender: None,
                        }),
                        Some(Relation::Replacement(replacement)) => {
                            Some(WindowRelation::Replacement {
                                target: replacement.event_id.to_string(),
                                content: location_window_content(
                                    &replacement.new_content.text,
                                    &replacement.new_content.location,
                                ),
                            })
                        }
                        Some(Relation::Thread(thread)) => Some(thread_window_relation(thread)),
                        _ => None,
                    };
                    Some(base.window_event(
                        location_window_content(&original.content.text, &original.content.location),
                        relation,
                    ))
                }
                AnySyncMessageLikeEvent::Location(SyncMessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnySyncMessageLikeEvent::PollStart(SyncMessageLikeEvent::Original(original)) => {
                    let replacement = match &original.content.relates_to {
                        Some(Relation::Replacement(replacement)) => {
                            Some(replacement.event_id.to_string())
                        }
                        _ => None,
                    };
                    Some(poll_start_window_event(
                        &base,
                        poll_fields_stable(&original.content.poll),
                        replacement,
                    ))
                }
                AnySyncMessageLikeEvent::PollStart(SyncMessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnySyncMessageLikeEvent::UnstablePollStart(SyncMessageLikeEvent::Original(
                    original,
                )) => match &original.content {
                    UnstablePollStartEventContent::New(new) => Some(poll_start_window_event(
                        &base,
                        poll_fields_unstable(&new.poll_start),
                        None,
                    )),
                    UnstablePollStartEventContent::Replacement(replacement) => {
                        match &replacement.poll_start {
                            Some(block) => Some(poll_start_window_event(
                                &base,
                                poll_fields_unstable(block),
                                Some(replacement.relates_to.event_id.to_string()),
                            )),
                            None => Some(base.window_event(WindowContent::Redacted, None)),
                        }
                    }
                    // The enum is non-exhaustive for future MSC shapes.
                    _ => None,
                },
                AnySyncMessageLikeEvent::UnstablePollStart(SyncMessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnySyncMessageLikeEvent::PollResponse(SyncMessageLikeEvent::Original(original)) => {
                    Some(base.window_event(
                        WindowContent::PollResponse {
                            target: original.content.relates_to.event_id.to_string(),
                            answers: original.content.selections.clone().into_iter().collect(),
                            labels: Vec::new(),
                        },
                        None,
                    ))
                }
                AnySyncMessageLikeEvent::PollResponse(SyncMessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnySyncMessageLikeEvent::UnstablePollResponse(SyncMessageLikeEvent::Original(
                    original,
                )) => Some(base.window_event(
                    WindowContent::PollResponse {
                        target: original.content.relates_to.event_id.to_string(),
                        answers: original.content.poll_response.answers.clone(),
                        labels: Vec::new(),
                    },
                    None,
                )),
                AnySyncMessageLikeEvent::UnstablePollResponse(SyncMessageLikeEvent::Redacted(
                    _,
                )) => Some(base.window_event(WindowContent::Redacted, None)),
                AnySyncMessageLikeEvent::PollEnd(SyncMessageLikeEvent::Original(original)) => {
                    Some(base.window_event(
                        WindowContent::PollEnd {
                            target: original.content.relates_to.event_id.to_string(),
                        },
                        None,
                    ))
                }
                AnySyncMessageLikeEvent::PollEnd(SyncMessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnySyncMessageLikeEvent::UnstablePollEnd(SyncMessageLikeEvent::Original(
                    original,
                )) => Some(base.window_event(
                    WindowContent::PollEnd {
                        target: original.content.relates_to.event_id.to_string(),
                    },
                    None,
                )),
                AnySyncMessageLikeEvent::UnstablePollEnd(SyncMessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                // Calls, verification, other MSC types: phase 7+.
                other => Some(base.window_event(
                    WindowContent::Unknown {
                        event_type: other.event_type().to_string(),
                        raw_json: None,
                    },
                    None,
                )),
            }
        }
        AnySyncTimelineEvent::State(state) => {
            let base = base_for(
                state.event_id().as_ref(),
                state.sender().as_ref(),
                ts,
                names,
            );
            Some(resolve_sync_state(state, base))
        }
    }
}

fn resolve_plain_timeline(
    timeline: &AnyTimelineEvent,
    names: &HashMap<String, (String, Option<String>)>,
) -> Option<WindowEvent> {
    match timeline {
        AnyTimelineEvent::MessageLike(message) => {
            let ts = u64::from(message.origin_server_ts().get());
            let base = base_for(
                message.event_id().as_ref(),
                message.sender().as_ref(),
                ts,
                names,
            );
            match message {
                AnyMessageLikeEvent::RoomMessage(MessageLikeEvent::Original(original)) => {
                    resolve_room_message(&base, &original.content)
                }
                AnyMessageLikeEvent::RoomMessage(MessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnyMessageLikeEvent::Reaction(MessageLikeEvent::Original(original)) => {
                    Some(base.window_event(
                        WindowContent::Unknown {
                            event_type: "m.reaction".to_string(),
                            raw_json: None,
                        },
                        Some(WindowRelation::Annotation {
                            target: original.content.relates_to.event_id.to_string(),
                            key: original.content.relates_to.key.clone(),
                        }),
                    ))
                }
                AnyMessageLikeEvent::Reaction(MessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnyMessageLikeEvent::RoomRedaction(
                    ruma::events::room::redaction::RoomRedactionEvent::Original(original),
                ) => {
                    Some(
                        base.window_event(
                            WindowContent::Unknown {
                                event_type: "m.room.redaction".to_string(),
                                raw_json: None,
                            },
                            original.content.redacts.as_ref().map(|target| {
                                WindowRelation::Redaction {
                                    target: target.to_string(),
                                }
                            }),
                        ),
                    )
                }
                AnyMessageLikeEvent::RoomRedaction(
                    ruma::events::room::redaction::RoomRedactionEvent::Redacted(_),
                ) => Some(base.window_event(WindowContent::Redacted, None)),
                AnyMessageLikeEvent::Sticker(MessageLikeEvent::Original(original)) => {
                    Some(sticker_window_event(&base, &original.content))
                }
                AnyMessageLikeEvent::Sticker(MessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnyMessageLikeEvent::Location(MessageLikeEvent::Original(original)) => {
                    let relation = match original.content.relates_to.as_ref() {
                        Some(Relation::Reply(reply)) => Some(WindowRelation::Reply {
                            target: reply.in_reply_to.event_id.to_string(),
                            sender: None,
                        }),
                        Some(Relation::Replacement(replacement)) => {
                            Some(WindowRelation::Replacement {
                                target: replacement.event_id.to_string(),
                                content: location_window_content(
                                    &replacement.new_content.text,
                                    &replacement.new_content.location,
                                ),
                            })
                        }
                        Some(Relation::Thread(thread)) => Some(thread_window_relation(thread)),
                        _ => None,
                    };
                    Some(base.window_event(
                        location_window_content(&original.content.text, &original.content.location),
                        relation,
                    ))
                }
                AnyMessageLikeEvent::Location(MessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnyMessageLikeEvent::PollStart(MessageLikeEvent::Original(original)) => {
                    let replacement = match &original.content.relates_to {
                        Some(Relation::Replacement(replacement)) => {
                            Some(replacement.event_id.to_string())
                        }
                        _ => None,
                    };
                    Some(poll_start_window_event(
                        &base,
                        poll_fields_stable(&original.content.poll),
                        replacement,
                    ))
                }
                AnyMessageLikeEvent::PollStart(MessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnyMessageLikeEvent::UnstablePollStart(MessageLikeEvent::Original(original)) => {
                    match &original.content {
                        UnstablePollStartEventContent::New(new) => Some(poll_start_window_event(
                            &base,
                            poll_fields_unstable(&new.poll_start),
                            None,
                        )),
                        UnstablePollStartEventContent::Replacement(replacement) => {
                            match &replacement.poll_start {
                                Some(block) => Some(poll_start_window_event(
                                    &base,
                                    poll_fields_unstable(block),
                                    Some(replacement.relates_to.event_id.to_string()),
                                )),
                                None => Some(base.window_event(WindowContent::Redacted, None)),
                            }
                        }
                        // The enum is non-exhaustive for future MSC shapes.
                        _ => None,
                    }
                }
                AnyMessageLikeEvent::UnstablePollStart(MessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnyMessageLikeEvent::PollResponse(MessageLikeEvent::Original(original)) => {
                    Some(base.window_event(
                        WindowContent::PollResponse {
                            target: original.content.relates_to.event_id.to_string(),
                            answers: original.content.selections.clone().into_iter().collect(),
                            labels: Vec::new(),
                        },
                        None,
                    ))
                }
                AnyMessageLikeEvent::PollResponse(MessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnyMessageLikeEvent::UnstablePollResponse(MessageLikeEvent::Original(original)) => {
                    Some(base.window_event(
                        WindowContent::PollResponse {
                            target: original.content.relates_to.event_id.to_string(),
                            answers: original.content.poll_response.answers.clone(),
                            labels: Vec::new(),
                        },
                        None,
                    ))
                }
                AnyMessageLikeEvent::UnstablePollResponse(MessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnyMessageLikeEvent::PollEnd(MessageLikeEvent::Original(original)) => {
                    Some(base.window_event(
                        WindowContent::PollEnd {
                            target: original.content.relates_to.event_id.to_string(),
                        },
                        None,
                    ))
                }
                AnyMessageLikeEvent::PollEnd(MessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                AnyMessageLikeEvent::UnstablePollEnd(MessageLikeEvent::Original(original)) => {
                    Some(base.window_event(
                        WindowContent::PollEnd {
                            target: original.content.relates_to.event_id.to_string(),
                        },
                        None,
                    ))
                }
                AnyMessageLikeEvent::UnstablePollEnd(MessageLikeEvent::Redacted(_)) => {
                    Some(base.window_event(WindowContent::Redacted, None))
                }
                other => Some(base.window_event(
                    WindowContent::Unknown {
                        event_type: other.event_type().to_string(),
                        raw_json: None,
                    },
                    None,
                )),
            }
        }
        AnyTimelineEvent::State(state) => {
            let ts = u64::from(state.origin_server_ts().get());
            let base = base_for(
                state.event_id().as_ref(),
                state.sender().as_ref(),
                ts,
                names,
            );
            Some(resolve_plain_state(state, base))
        }
    }
}

fn resolve_room_message(
    base: &EventBase,
    content: &RoomMessageEventContent,
) -> Option<WindowEvent> {
    let relation = match content.relates_to.as_ref() {
        Some(Relation::Reply(reply)) => Some(WindowRelation::Reply {
            target: reply.in_reply_to.event_id.to_string(),
            sender: None,
        }),
        Some(Relation::Replacement(replacement)) => {
            // An edit carries the target's new content.
            let new_content = message_content(&replacement.new_content.msgtype);
            Some(WindowRelation::Replacement {
                target: replacement.event_id.to_string(),
                content: new_content,
            })
        }
        Some(Relation::Thread(thread)) => Some(thread_window_relation(thread)),
        // Custom relation types: phase 9+.
        _ => None,
    };

    Some(base.window_event(message_content(&content.msgtype), relation))
}

/// The window relation of an `m.thread` relation: the thread's root,
/// plus the event being replied to within the thread — a plain thread
/// message's `m.in_reply_to` is only element's fallback for unthreaded
/// clients, and carries no quote.
fn thread_window_relation(thread: &ruma::events::relation::Thread) -> WindowRelation {
    // Element's quote rule: a plain thread message's fallback relation
    // is invisible — it never renders a quote — while a genuine
    // in-thread reply carries the event it targeted.
    WindowRelation::Thread {
        root: thread.event_id.to_string(),
        reply_to: match thread.is_falling_back {
            true => None,
            false => thread
                .in_reply_to
                .as_ref()
                .map(|reply| reply.event_id.to_string()),
        },
    }
}

/// The display fields of a message: the msgtype string, the plain body,
/// the HTML rendering when the msgtype carries one, and the media
/// attachment for media msgtypes.
fn message_content(msgtype: &MessageType) -> WindowContent {
    let formatted = match msgtype {
        MessageType::Text(text) => text.formatted.as_ref(),
        MessageType::Notice(notice) => notice.formatted.as_ref(),
        MessageType::Emote(emote) => emote.formatted.as_ref(),
        // Media msgtypes have no HTML rendering.
        _ => None,
    };
    WindowContent::Message {
        msgtype: msgtype.msgtype().to_string(),
        body: msgtype.body().to_string(),
        formatted_body: formatted.map(|formatted| formatted.body.clone()),
        format: formatted.map(|_| "org.matrix.custom.html".to_string()),
        media: message_media(msgtype).map(Box::new),
        // Previews parse from the raw event JSON after resolution.
        url_previews: Vec::new(),
    }
}

/// The media a message's msgtype carries, if any: the file source, the
/// thumbnail source, and the info block flattened into [`MediaInfo`].
fn message_media(msgtype: &MessageType) -> Option<WindowMedia> {
    match msgtype {
        MessageType::Image(image) => {
            let mut info = MediaInfo::default();
            if let Some(image_info) = image.info.as_deref() {
                info.width = widen(image_info.width.as_ref());
                info.height = widen(image_info.height.as_ref());
                info.mimetype = image_info.mimetype.clone();
                info.size = widen(image_info.size.as_ref());
                info.blurhash = image_info.blurhash.clone();
                info.animated = image_info.is_animated.unwrap_or(false);
            }
            info.filename = image.filename.clone();
            Some(WindowMedia {
                source: Some(image.source.clone()),
                thumbnail: image
                    .info
                    .as_deref()
                    .and_then(|info| info.thumbnail_source.clone()),
                info,
                geo_uri: None,
            })
        }
        MessageType::Video(video) => {
            let mut info = MediaInfo::default();
            if let Some(video_info) = video.info.as_deref() {
                info.width = widen(video_info.width.as_ref());
                info.height = widen(video_info.height.as_ref());
                info.mimetype = video_info.mimetype.clone();
                info.size = widen(video_info.size.as_ref());
                info.blurhash = video_info.blurhash.clone();
                info.duration_ms = video_info.duration.map(duration_ms);
            }
            info.filename = video.filename.clone();
            Some(WindowMedia {
                source: Some(video.source.clone()),
                thumbnail: video
                    .info
                    .as_deref()
                    .and_then(|info| info.thumbnail_source.clone()),
                info,
                geo_uri: None,
            })
        }
        MessageType::Audio(audio) => {
            let mut info = MediaInfo::default();
            if let Some(audio_info) = audio.info.as_deref() {
                info.mimetype = audio_info.mimetype.clone();
                info.size = widen(audio_info.size.as_ref());
                info.duration_ms = audio_info.duration.map(duration_ms);
            }
            info.filename = audio.filename.clone();
            // Voice messages: the MSC3245 marker key selects the
            // waveform player; the peaks ride in the MSC1767 audio
            // block. (The legacy MSC2516 marker is not modeled.)
            info.voice = audio.voice.is_some();
            if let Some(block) = audio.audio.as_ref() {
                if info.duration_ms.is_none() {
                    info.duration_ms = Some(duration_ms(block.duration));
                }
                info.waveform = Some(
                    block
                        .waveform
                        .iter()
                        .map(|peak| u16::try_from(i128::from(peak.get())).unwrap_or(u16::MAX))
                        .collect(),
                );
            }
            Some(WindowMedia {
                source: Some(audio.source.clone()),
                thumbnail: None,
                info,
                geo_uri: None,
            })
        }
        MessageType::File(file) => {
            let mut info = MediaInfo::default();
            if let Some(file_info) = file.info.as_deref() {
                info.mimetype = file_info.mimetype.clone();
                info.size = widen(file_info.size.as_ref());
            }
            info.filename = file.filename.clone();
            Some(WindowMedia {
                source: Some(file.source.clone()),
                thumbnail: None,
                info,
                geo_uri: None,
            })
        }
        MessageType::Location(location) => Some(WindowMedia {
            // A location message carries no file — only the geo URI
            // (and a static-map thumbnail, when present).
            source: None,
            thumbnail: location
                .info
                .as_deref()
                .and_then(|info| info.thumbnail_source.clone()),
            info: MediaInfo::default(),
            geo_uri: Some(location.geo_uri.clone()),
        }),
        // Text, notice, emote and everything else carry no media.
        _ => None,
    }
}

/// JSON integers arrive as `js_int::UInt`; media metadata carries them
/// as plain integers, widening through `i128` — the only lossless
/// conversion `UInt` offers — and saturating beyond `u64::MAX`, a
/// magnitude no real media reaches.
fn widen(value: Option<&UInt>) -> Option<u64> {
    value.map(|value| u64::try_from(i128::from(*value)).unwrap_or(u64::MAX))
}

/// A duration in milliseconds, saturating beyond `u64::MAX`.
fn duration_ms(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// A sticker renders as a message bubble: its image plus its alt text
/// as the body. Element shows no lightbox for stickers.
fn sticker_window_event(base: &EventBase, content: &StickerEventContent) -> WindowEvent {
    let source: MediaSource = content.source.clone().into();
    let mut info = MediaInfo::default();
    info.width = widen(content.info.width.as_ref());
    info.height = widen(content.info.height.as_ref());
    info.mimetype = content.info.mimetype.clone();
    info.size = widen(content.info.size.as_ref());
    info.blurhash = content.info.blurhash.clone();
    info.animated = content.info.is_animated.unwrap_or(false);
    base.window_event(
        WindowContent::Message {
            msgtype: "m.sticker".to_string(),
            body: content.body.clone(),
            formatted_body: None,
            format: None,
            media: Some(Box::new(WindowMedia {
                source: Some(source),
                thumbnail: None,
                info,
                geo_uri: None,
            })),
            url_previews: Vec::new(),
        },
        None,
    )
}

/// The poll fields a start event carries, flattened from the stable
/// content block: the question text, the answers, whether results show
/// before the poll closes, and the selection cap.
fn poll_fields_stable(poll: &PollContentBlock) -> (String, Vec<PollAnswer>, bool, u64) {
    (
        poll.question
            .text
            .find_plain()
            .unwrap_or_default()
            .to_string(),
        poll.answers
            .iter()
            .map(|answer| PollAnswer {
                id: answer.id.clone(),
                text: answer.text.find_plain().unwrap_or_default().to_string(),
            })
            .collect(),
        poll.kind == PollKind::Disclosed,
        u64::try_from(i64::from(poll.max_selections)).unwrap_or(1),
    )
}

/// The poll fields a start event carries, flattened from the unstable
/// content block.
fn poll_fields_unstable(
    poll: &UnstablePollStartContentBlock,
) -> (String, Vec<PollAnswer>, bool, u64) {
    (
        poll.question.text.clone(),
        poll.answers
            .iter()
            .map(|answer| PollAnswer {
                id: answer.id.clone(),
                text: answer.text.clone(),
            })
            .collect(),
        poll.kind == PollKind::Disclosed,
        u64::try_from(i64::from(poll.max_selections)).unwrap_or(1),
    )
}

/// The window event of a poll start: the flattened fields, plus the
/// replacement relation carrying them when the event edits another
/// poll's start.
fn poll_start_window_event(
    base: &EventBase,
    fields: (String, Vec<PollAnswer>, bool, u64),
    replacement: Option<String>,
) -> WindowEvent {
    let content = WindowContent::Poll {
        question: fields.0.clone(),
        answers: fields.1.clone(),
        disclosed: fields.2,
        max_selections: fields.3,
    };
    match replacement {
        Some(target) => base.window_event(
            content.clone(),
            Some(WindowRelation::Replacement { target, content }),
        ),
        None => base.window_event(content, None),
    }
}

/// The window content of an MSC3488 location message: the geo URI
/// carried as the message's media, the plain-text fallback — or the URI
/// itself when no text rides along — as the body.
fn location_window_content(text: &TextContentBlock, location: &LocationContent) -> WindowContent {
    WindowContent::Message {
        msgtype: "m.location".to_string(),
        body: text.find_plain().unwrap_or(&location.uri).to_string(),
        formatted_body: None,
        format: None,
        media: Some(Box::new(WindowMedia {
            source: None,
            thumbnail: None,
            info: MediaInfo::default(),
            geo_uri: Some(location.uri.clone()),
        })),
        url_previews: Vec::new(),
    }
}

/// The most previews one message shows; element caps at two with a
/// "show N more" toggle Taqueti does not have.
const MAX_URL_PREVIEWS: usize = 2;

/// element's floor for rejecting a favicon-sized preview image: below
/// it the picture is a site icon, not a card banner.
const MIN_PREVIEW_IMAGE_PX: u64 = 96;
const MIN_PREVIEW_IMAGE_BYTES: u64 = 8192;

/// Parse the content-embedded link previews a message carries: the
/// MSC4095 `m.url_previews` bundle when present, else beeper's
/// `com.beeper.linkpreviews`. Both are arrays of entries, and ruma
/// drops these unknown content keys, so the parse reads the raw event
/// JSON. element's rules minus the server-fetch fallback: the matched
/// URL must appear in the body, an entry carrying nothing but its
/// matched URL skips (no fetch would fill it in), and at most
/// [`MAX_URL_PREVIEWS`] cards show. An empty array is the sender's
/// opt-out — it yields no previews on its own.
fn parse_url_previews(raw_json: &str, body: &str) -> Vec<UrlPreview> {
    let Ok(raw) = serde_json::from_str::<serde_json::Value>(raw_json) else {
        return Vec::new();
    };
    let Some(entries) = raw
        .get("content")
        .and_then(|content| {
            content
                .get("m.url_previews")
                .or_else(|| content.get("com.beeper.linkpreviews"))
        })
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    let mut previews = Vec::new();
    for entry in entries {
        if previews.len() >= MAX_URL_PREVIEWS {
            break;
        }
        if let Some(preview) = parse_url_preview(entry, body) {
            previews.push(preview);
        }
    }
    previews
}

/// One bundle entry as one card. The matched URL's key differs per
/// bundle shape — `matrix:matched_url` on the stable, `matched_url` on
/// beeper's — while the OpenGraph fields are shared.
fn parse_url_preview(entry: &serde_json::Value, body: &str) -> Option<UrlPreview> {
    let link = entry
        .get("matrix:matched_url")
        .or_else(|| entry.get("matched_url"))
        .and_then(serde_json::Value::as_str)?
        .to_string();
    // element only previews URLs the body literally carries.
    if !body.contains(&link) {
        return None;
    }
    let image = preview_image(entry);
    let og_title = og_str(entry, "og:title");
    let og_description = og_str(entry, "og:description");
    // An entry carrying nothing but its matched URL asks the sender's
    // client to fetch it server-side; Taqueti has no fetch path.
    if og_title.is_none() && og_description.is_none() && image.is_none() {
        return None;
    }
    let site_name = hostname_of(&link);
    // element's title chain: og:title → og:description → site name →
    // the link. A card whose title fell all the way back to the link
    // carries nothing worth showing.
    let title = match (&og_title, &og_description, &site_name) {
        (Some(title), _, _) => title.clone(),
        (None, Some(description), _) => description.clone(),
        (None, None, Some(site)) => site.clone(),
        (None, None, None) => link.clone(),
    };
    if title == link && image.is_none() {
        return None;
    }
    // A description that only repeats the site name adds nothing.
    let description = og_description.filter(|description| {
        !site_name
            .as_deref()
            .is_some_and(|site| description.eq_ignore_ascii_case(site))
    });
    Some(UrlPreview {
        link,
        title,
        site_name: site_name.unwrap_or_default(),
        description,
        image,
    })
}

/// The bundle's image: `og:image` as an mxc URI, plain or encrypted
/// (the stable `matrix:image:encrypted`, beeper's `beeper:image:
/// encryption`). A non-mxc image URL is no image — element loads
/// preview images through the media repo only — and a favicon-sized
/// one is a site icon, not a banner.
fn preview_image(entry: &serde_json::Value) -> Option<PreviewImage> {
    let uri = entry.get("og:image").and_then(serde_json::Value::as_str)?;
    let width = og_num(entry, "og:image:width");
    let height = og_num(entry, "og:image:height");
    let size = og_num(entry, "matrix:image:size");
    let too_small = width.is_some_and(|width| width < MIN_PREVIEW_IMAGE_PX)
        || height.is_some_and(|height| height < MIN_PREVIEW_IMAGE_PX)
        || size.is_some_and(|size| size < MIN_PREVIEW_IMAGE_BYTES);
    if too_small {
        return None;
    }
    let source = match entry
        .get("matrix:image:encrypted")
        .or_else(|| entry.get("beeper:image:encryption"))
    {
        Some(file) => MediaSource::Encrypted(Box::new(
            serde_json::from_value::<EncryptedFile>(file.clone()).ok()?,
        )),
        // element loads preview images through the media repo only, so
        // a plain image that is not an mxc URI is no image.
        None if !uri.starts_with("mxc://") => return None,
        None => MediaSource::Plain(OwnedMxcUri::from(uri)),
    };
    Some(PreviewImage {
        source,
        width,
        height,
    })
}

/// An OpenGraph string field.
fn og_str(entry: &serde_json::Value, key: &str) -> Option<String> {
    entry.get(key)?.as_str().map(str::to_string)
}

/// An OpenGraph numeric field, which arrives as a number or a string.
fn og_num(entry: &serde_json::Value, key: &str) -> Option<u64> {
    match entry.get(key)? {
        serde_json::Value::Number(number) => number.as_u64(),
        serde_json::Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// A URL's hostname — the part between the scheme and the next `/`,
/// `?`, or `#`, without userinfo or port — which becomes the card's
/// site name.
fn hostname_of(link: &str) -> Option<String> {
    let after_scheme = link.split_once("://").map_or(link, |(_, rest)| rest);
    let authority = after_scheme.split(['/', '?', '#']).next()?;
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = authority
        .split_once(':')
        .map_or(authority, |(host, _)| host);
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

/// element's devtools indent: four spaces per nesting level.
const PRETTY_INDENT: usize = 4;

/// Format the event's wire JSON the way element's "Event source" view
/// does: four spaces per nesting level. Unparseable JSON passes
/// through as `None` — the tile then shows only the event type.
fn pretty_event_json(json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let mut out = String::new();
    write_pretty(&value, 0, &mut out);
    Some(out)
}

fn write_pretty(value: &serde_json::Value, indent: usize, out: &mut String) {
    match value {
        serde_json::Value::Null => out.push_str("null"),
        serde_json::Value::Bool(true) => out.push_str("true"),
        serde_json::Value::Bool(false) => out.push_str("false"),
        serde_json::Value::Number(number) => out.push_str(&number.to_string()),
        serde_json::Value::String(text) => {
            out.push_str(&serde_json::Value::String(text.clone()).to_string());
        }
        serde_json::Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(",\n");
                }
                push_indent(out, indent + PRETTY_INDENT);
                write_pretty(item, indent + PRETTY_INDENT, out);
            }
            out.push('\n');
            push_indent(out, indent);
            out.push(']');
        }
        serde_json::Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            for (index, (key, value)) in map.iter().enumerate() {
                if index > 0 {
                    out.push_str(",\n");
                }
                push_indent(out, indent + PRETTY_INDENT);
                out.push_str(&serde_json::Value::String(key.clone()).to_string());
                out.push_str(": ");
                write_pretty(value, indent + PRETTY_INDENT, out);
            }
            out.push('\n');
            push_indent(out, indent);
            out.push('}');
        }
    }
}

fn push_indent(out: &mut String, indent: usize) {
    out.extend(std::iter::repeat_n(' ', indent));
}

fn resolve_sync_state(state: &AnySyncStateEvent, base: EventBase) -> WindowEvent {
    match state {
        AnySyncStateEvent::RoomMember(SyncStateEvent::Original(member)) => {
            membership_event(base, &member.content)
        }
        AnySyncStateEvent::RoomMember(SyncStateEvent::Redacted(_)) => {
            base.window_event(WindowContent::Redacted, None)
        }
        AnySyncStateEvent::RoomName(SyncStateEvent::Original(event)) => {
            state_summary(base, &event.content.name, "changed the room name")
        }
        AnySyncStateEvent::RoomTopic(SyncStateEvent::Original(event)) => {
            state_summary(base, &event.content.topic, "changed the room topic")
        }
        other => base.window_event(
            WindowContent::Unknown {
                event_type: other.event_type().to_string(),
                raw_json: None,
            },
            None,
        ),
    }
}

fn resolve_plain_state(state: &ruma::events::AnyStateEvent, base: EventBase) -> WindowEvent {
    match state {
        ruma::events::AnyStateEvent::RoomMember(StateEvent::Original(member)) => {
            membership_event(base, &member.content)
        }
        ruma::events::AnyStateEvent::RoomMember(StateEvent::Redacted(_)) => {
            base.window_event(WindowContent::Redacted, None)
        }
        other => base.window_event(
            WindowContent::Unknown {
                event_type: other.event_type().to_string(),
                raw_json: None,
            },
            None,
        ),
    }
}

fn membership_event(base: EventBase, content: &RoomMemberEventContent) -> WindowEvent {
    match membership_summary(content) {
        Some(summary) => base.window_event(WindowContent::System { summary }, None),
        None => base.window_event(
            WindowContent::Unknown {
                event_type: "m.room.member".to_string(),
                raw_json: None,
            },
            None,
        ),
    }
}

fn state_summary(base: EventBase, value: &str, fallback: &str) -> WindowEvent {
    let summary = if value.is_empty() {
        format!("{} {fallback}", base.sender_name)
    } else {
        format!("{} {fallback} to “{value}”", base.sender_name)
    };
    base.window_event(WindowContent::System { summary }, None)
}

/// A human-readable line for a membership change, element-web style.
fn membership_summary(content: &RoomMemberEventContent) -> Option<String> {
    let name = content.displayname.as_deref().unwrap_or("Someone");
    let summary = match content.membership {
        MembershipState::Join => format!("{name} joined the room"),
        MembershipState::Invite => format!("{name} was invited"),
        MembershipState::Leave => format!("{name} left the room"),
        MembershipState::Ban => format!("{name} was banned"),
        MembershipState::Knock => format!("{name} knocked"),
        // Custom membership states: no known summary.
        _ => return None,
    };
    Some(summary)
}

// -- Snapshot: aggregation + decoration ------------------------------------

/// Aggregate the window's relations and decorate the result for display:
/// day separators and same-sender runs (element-web's grouper rules),
/// reaction chips, edit markers, reply quotes.
fn build_snapshot(
    room_id: &str,
    window: &[WindowEvent],
    has_more_history: bool,
    read_marker: Option<&str>,
    own_user: Option<&str>,
    receipts: &BTreeMap<String, BTreeMap<String, ReadReceipt>>,
) -> TimelineSnapshot {
    // Index targets by event ID for relation lookups.
    let mut by_id: HashMap<&str, usize> = HashMap::new();
    for (index, event) in window.iter().enumerate() {
        by_id.entry(event.event_id.as_str()).or_insert(index);
    }

    // Apply relations: edits replace, reactions collect, redactions hide.
    let mut contents: Vec<WindowContent> =
        window.iter().map(|event| event.content.clone()).collect();
    let mut edited: Vec<bool> = vec![false; window.len()];
    let mut hidden: Vec<bool> = vec![false; window.len()];
    let mut reactions: Vec<Vec<Reaction>> = vec![Vec::new(); window.len()];

    // Poll votes collect into their start event; ends close it and cut
    // off votes that arrived after. A failed vote echo stays visible
    // so its retry button reaches it.
    let mut ended: Vec<Option<u64>> = vec![None; window.len()];
    let mut votes: Vec<Vec<(String, u64, Vec<String>)>> = vec![Vec::new(); window.len()];
    for (index, event) in window.iter().enumerate() {
        match &event.content {
            WindowContent::PollResponse {
                target, answers, ..
            } => {
                let failed = matches!(event.echo, Some(EchoState::Failed { .. }));
                if !failed && let Some(&target_index) = by_id.get(target.as_str()) {
                    votes[target_index].push((event.sender.clone(), event.ts, answers.clone()));
                }
                hidden[index] = !failed; // votes never render alone
            }
            WindowContent::PollEnd { target } => {
                if let Some(&target_index) = by_id.get(target.as_str()) {
                    ended[target_index] =
                        Some(ended[target_index].unwrap_or(event.ts).min(event.ts));
                }
                hidden[index] = true; // ends never render alone
            }
            _ => {}
        }
    }

    for (index, event) in window.iter().enumerate() {
        match &event.relation {
            Some(WindowRelation::Annotation { target, key }) => {
                if let Some(&target_index) = by_id.get(target.as_str()) {
                    add_reaction(&mut reactions[target_index], key, &event.sender_name);
                }
                hidden[index] = true; // reactions never render alone
            }
            Some(WindowRelation::Replacement { target, content }) => {
                if let Some(&target_index) = by_id.get(target.as_str()) {
                    contents[target_index] = content.clone();
                    edited[target_index] = true;
                }
                hidden[index] = true; // edits never render alone
            }
            Some(WindowRelation::Redaction { target }) => {
                if let Some(&target_index) = by_id.get(target.as_str()) {
                    hidden[target_index] = true;
                    reactions[target_index].clear();
                }
                hidden[index] = true; // redactions never render alone
            }
            Some(WindowRelation::Reply { .. }) | Some(WindowRelation::Thread { .. }) | None => {}
        }
    }

    // Redacted content hides too (element-web drops redacted events).
    for (index, content) in contents.iter().enumerate() {
        if matches!(content, WindowContent::Redacted) {
            hidden[index] = true;
        }
    }

    // Visible events, in order.
    let visible: Vec<usize> = (0..window.len()).filter(|&index| !hidden[index]).collect();

    // Read receipts attach to the event they anchor to; receipts
    // anchored to hidden events (reactions, edits, votes) fold into the
    // last shown event above, element's way. Receipts for events the
    // window hasn't loaded stay in the window until a later page brings
    // the event in.
    let mut folded: BTreeMap<usize, BTreeMap<String, ReadReceipt>> = BTreeMap::new();
    for (anchor, readers) in receipts {
        let Some(&anchor_index) = by_id.get(anchor.as_str()) else {
            continue;
        };
        let target = if !hidden[anchor_index] {
            Some(anchor_index)
        } else {
            visible
                .iter()
                .rev()
                .find(|&&index| index < anchor_index)
                .copied()
        };
        if let Some(target) = target {
            let target_readers = folded.entry(target).or_default();
            for (user, receipt) in readers {
                target_readers
                    .entry(user.clone())
                    .and_modify(|existing| {
                        if receipt.ts > existing.ts {
                            *existing = receipt.clone();
                        }
                    })
                    .or_insert_with(|| receipt.clone());
            }
        }
    }

    let mut events = Vec::with_capacity(visible.len());
    let mut previous: Option<(EventCategory, String, NaiveDate)> = None;
    for &index in &visible {
        let event = &window[index];
        let date = local_date(event.ts);
        let content = contents[index].clone();
        let category = match &content {
            WindowContent::Message { .. }
            | WindowContent::Poll { .. }
            | WindowContent::PollResponse { .. }
            // Element renders undecryptable events as chat rows too.
            | WindowContent::UnableToDecrypt => EventCategory::Message,
            WindowContent::System { .. } => EventCategory::System,
            WindowContent::Unknown { .. }
            | WindowContent::PollEnd { .. }
            | WindowContent::Redacted => EventCategory::Unknown,
        };

        // Day separator: a new calendar day, or the very beginning of
        // the room's history (element-web's `wantsDateSeparator`).
        let date_separator = match previous {
            None if !has_more_history => Some(date_label(date)),
            Some((_, _, previous_date)) if previous_date != date => Some(date_label(date)),
            _ => None,
        };

        // Same-sender run: the header shows on the first message of a
        // run; any non-message event or day change breaks the run.
        let show_sender = !matches!(
            (&category, &previous),
            (
                EventCategory::Message,
                Some((EventCategory::Message, previous_sender, previous_date))
            ) if previous_sender == &event.sender && previous_date == &date
        );

        let reply_to = match &event.relation {
            Some(WindowRelation::Reply { target, .. })
            | Some(WindowRelation::Thread {
                reply_to: Some(target),
                ..
            }) => {
                let quoted = by_id.get(target.as_str()).and_then(|&target_index| {
                    (!hidden[target_index]).then_some(&window[target_index])
                });
                Some(ReplyPreview {
                    event_id: target.clone(),
                    sender_name: quoted.map(|event| event.sender_name.clone()),
                    body: quoted.and_then(|event| {
                        match &contents[by_id[event.event_id.as_str()]] {
                            WindowContent::Message { body, .. } => Some(body.clone()),
                            _ => None,
                        }
                    }),
                })
            }
            _ => None,
        };

        // A poll renders with its compiled tally; a failed vote echo
        // renders as the row that carries its retry.
        let display = match &content {
            WindowContent::Poll {
                question,
                answers,
                disclosed,
                max_selections,
            } => {
                let (results, my_answers, total_votes) = tally_poll(
                    answers,
                    *max_selections,
                    &votes[index],
                    own_user,
                    ended[index],
                );
                DisplayContent::Poll {
                    question: question.clone(),
                    answers: answers.clone(),
                    disclosed: *disclosed,
                    max_selections: *max_selections,
                    ended: ended[index].is_some(),
                    total_votes,
                    my_answers,
                    results,
                }
            }
            WindowContent::PollResponse {
                labels, answers, ..
            } => DisplayContent::Message {
                msgtype: "m.poll.response".to_string(),
                body: format!(
                    "Vote: {}",
                    if labels.is_empty() {
                        answers.join(", ")
                    } else {
                        labels.join(", ")
                    }
                ),
                formatted_body: None,
                format: None,
                media: None,
                url_previews: Vec::new(),
            },
            _ => display_content(&content),
        };

        // Readers newest-receipt first, element's display order.
        let mut read_receipts: Vec<ReadReceipt> = folded
            .get(&index)
            .map(|readers| readers.values().cloned().collect())
            .unwrap_or_default();
        read_receipts.sort_by_key(|receipt| std::cmp::Reverse(receipt.ts));

        events.push(DisplayEvent {
            event_id: event.event_id.clone(),
            sender: event.sender.clone(),
            sender_name: event.sender_name.clone(),
            sender_avatar_url: event.sender_avatar_url.clone(),
            ts: event.ts,
            category,
            content: Some(display),
            reply_to,
            thread_summary: event.thread_summary.clone(),
            reactions: reactions[index].clone(),
            read_receipts,
            is_edited: edited[index],
            send_state: event.echo.as_ref().map(SendState::from),
            date_separator,
            show_sender,
            shield: event.shield.clone(),
        });

        previous = Some((category, event.sender.clone(), date));
    }

    TimelineSnapshot {
        room_id: room_id.to_string(),
        events,
        has_more_history,
        read_marker_event_id: read_marker.map(str::to_string),
    }
}

fn display_content(content: &WindowContent) -> DisplayContent {
    match content {
        WindowContent::Message {
            msgtype,
            body,
            formatted_body,
            format,
            media,
            url_previews,
        } => DisplayContent::Message {
            msgtype: msgtype.clone(),
            body: body.clone(),
            formatted_body: formatted_body.clone(),
            format: format.clone(),
            media: media.as_ref().map(|media| Box::new(media.display())),
            url_previews: url_previews.iter().map(UrlPreview::display).collect(),
        },
        WindowContent::System { summary } => DisplayContent::System {
            summary: summary.clone(),
        },
        WindowContent::Unknown {
            event_type,
            raw_json,
        } => DisplayContent::Unknown {
            event_type: event_type.clone(),
            raw_json: raw_json.clone(),
        },
        // Polls and their votes are aggregated into the poll tile; an
        // end never renders. Reaching here means one slipped through.
        WindowContent::Poll { .. }
        | WindowContent::PollResponse { .. }
        | WindowContent::PollEnd { .. } => DisplayContent::Unknown {
            event_type: "m.poll".to_string(),
            raw_json: None,
        },
        WindowContent::Redacted => DisplayContent::Unknown {
            event_type: "redacted".to_string(),
            raw_json: None,
        },
        WindowContent::UnableToDecrypt => DisplayContent::UnableToDecrypt,
    }
}

/// Compile one poll's vote records: the latest valid response per user
/// wins, a selection naming an unknown answer spoils the vote, extra
/// selections truncate to the poll's cap, and votes after the poll's
/// end are dropped — the semantics element's poll aggregation and
/// ruma's compile helper agree on. Returns the per-answer tallies in
/// answer order, the signed-in user's selections, and the number of
/// users who voted.
fn tally_poll(
    answers: &[PollAnswer],
    max_selections: u64,
    responses: &[(String, u64, Vec<String>)],
    own_user: Option<&str>,
    end_ts: Option<u64>,
) -> (Vec<PollResult>, Vec<String>, usize) {
    let ids: BTreeSet<&str> = answers.iter().map(|answer| answer.id.as_str()).collect();
    let mut latest: BTreeMap<&str, (u64, Option<Vec<String>>)> = BTreeMap::new();
    for (sender, ts, selections) in responses {
        if end_ts.is_some_and(|end| *ts > end) {
            continue;
        }
        let valid = selections
            .iter()
            .all(|selection| ids.contains(selection.as_str()))
            .then(|| {
                selections
                    .iter()
                    .take(max_selections as usize)
                    .cloned()
                    .collect()
            });
        let entry = latest.entry(sender.as_str()).or_insert((0, None));
        if entry.0 < *ts {
            *entry = (*ts, valid);
        }
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut total_votes = 0;
    let mut my_answers = Vec::new();
    for (sender, (_, selections)) in &latest {
        let Some(selections) = selections else {
            continue;
        };
        total_votes += 1;
        if own_user.is_some_and(|own| own == *sender) {
            my_answers = selections.clone();
        }
        for selection in selections {
            *counts.entry(selection.as_str()).or_insert(0) += 1;
        }
    }
    let results = answers
        .iter()
        .map(|answer| PollResult {
            answer_id: answer.id.clone(),
            votes: counts.get(answer.id.as_str()).copied().unwrap_or(0),
        })
        .collect();
    (results, my_answers, total_votes)
}

fn add_reaction(reactions: &mut Vec<Reaction>, key: &str, sender_name: &str) {
    if let Some(reaction) = reactions.iter_mut().find(|reaction| reaction.key == key) {
        if !reaction.senders.iter().any(|sender| sender == sender_name) {
            reaction.senders.push(sender_name.to_string());
        }
    } else {
        reactions.push(Reaction {
            key: key.to_string(),
            senders: vec![sender_name.to_string()],
        });
    }
}

impl From<&EchoState> for SendState {
    fn from(echo: &EchoState) -> Self {
        match echo {
            EchoState::Sending => SendState::Sending,
            EchoState::Sent => SendState::Sent,
            EchoState::Failed { error } => SendState::Failed {
                error: error.clone(),
            },
        }
    }
}

// -- Dates ------------------------------------------------------------------

/// The calendar day a timestamp falls on, in the machine's timezone.
fn local_date(ts: u64) -> NaiveDate {
    match Local
        .timestamp_millis_opt(ts.min(i64::MAX as u64) as i64)
        .single()
    {
        Some(datetime) => datetime.date_naive(),
        // A timestamp outside chrono's range: give it its own day so it
        // still separates cleanly.
        None => NaiveDate::from_ymd_opt(1970, 1, 1).unwrap(),
    }
}

/// The separator label: Today / Yesterday / weekday within the week /
/// full date — element-web's `DateSeparatorViewModel` rules.
fn date_label(date: NaiveDate) -> String {
    date_label_with(date, local_date(now_millis()))
}

fn date_label_with(date: NaiveDate, today: NaiveDate) -> String {
    if date == today {
        return "Today".to_string();
    }
    if let Some(yesterday) = today.checked_sub_days(chrono::Days::new(1))
        && date == yesterday
    {
        return "Yesterday".to_string();
    }
    if (today - date).num_days() < 7 {
        return date.format("%A").to_string();
    }
    date.format("%d %B %Y").to_string()
}

pub(crate) fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::{MockHomeserver, signed_in_client};
    use chrono::Days;
    use matrix_sdk::{
        config::SyncSettings,
        deserialized_responses::{
            AlgorithmInfo, DecryptedRoomEvent, DeviceLinkProblem, EncryptionInfo,
            UnableToDecryptInfo, UnableToDecryptReason, VerificationLevel,
        },
    };
    use ruma::{events::room::message::ImageMessageEventContent, serde::Raw};
    use serde_json::json;
    use std::sync::Arc;

    const SYNC_PATH: &str = "/_matrix/client/v3/sync";
    const MESSAGES_PATH: &str = "/_matrix/client/v3/rooms/!general:example.org/messages";

    /// Noon of `offset` days from today, in the machine's timezone, in
    /// milliseconds since the epoch. Fixture timestamps anchor to it so
    /// date-separator labels stay deterministic whenever tests run.
    fn day_noon_ms(offset: i64) -> u64 {
        let today = Local::now().date_naive();
        let days = Days::new(offset.unsigned_abs());
        let date = if offset < 0 {
            today.checked_sub_days(days).expect("date in range")
        } else {
            today.checked_add_days(days).expect("date in range")
        };
        noon_ms(date)
    }

    fn noon_ms(date: NaiveDate) -> u64 {
        let noon = date.and_hms_opt(12, 0, 0).expect("noon exists");
        u64::try_from(
            Local
                .from_local_datetime(&noon)
                .single()
                .expect("noon is unambiguous")
                .timestamp_millis(),
        )
        .expect("positive millis")
    }

    fn message_event(id: &str, sender_name: &str, ts: u64, body: &str) -> WindowEvent {
        WindowEvent {
            event_id: id.to_string(),
            sender: format!("@{sender_name}:example.org"),
            sender_name: sender_name.to_string(),
            sender_avatar_url: None,
            ts,
            content: WindowContent::Message {
                msgtype: "m.text".to_string(),
                body: body.to_string(),
                formatted_body: None,
                format: None,
                media: None,
                url_previews: Vec::new(),
            },
            relation: None,
            thread_summary: None,
            echo: None,
            shield: None,
        }
    }

    /// An event whose only content is its relation — reactions, edits and
    /// redactions carry no renderable payload of their own.
    fn relation_event(
        id: &str,
        sender_name: &str,
        ts: u64,
        relation: WindowRelation,
    ) -> WindowEvent {
        WindowEvent {
            event_id: id.to_string(),
            sender: format!("@{sender_name}:example.org"),
            sender_name: sender_name.to_string(),
            sender_avatar_url: None,
            ts,
            content: WindowContent::Unknown {
                event_type: "m.room.message".to_string(),
                raw_json: None,
            },
            relation: Some(relation),
            thread_summary: None,
            echo: None,
            shield: None,
        }
    }

    /// An encrypted event this device could not decrypt still renders: the
    /// sender's row carries the failure, and the sender is readable even
    /// when the content is not.
    #[test]
    fn undecryptable_events_keep_their_sender_row() {
        let raw = Raw::from_json_string(
            json!({
                "type": "m.room.encrypted",
                "content": {"algorithm": "m.megolm.v1.aes-sha2",
                             "sender_key": "curvekey", "device_id": "DEVB",
                             "session_id": "SESS1", "ciphertext": "AQAAA"},
                "event_id": "$utd1",
                "sender": "@bob:example.org",
                "origin_server_ts": 1_700_000_000_000u64,
            })
            .to_string(),
        )
        .expect("valid event json");
        let utd_info = UnableToDecryptInfo {
            session_id: Some("SESS1".to_string()),
            reason: UnableToDecryptReason::MissingMegolmSession {
                withheld_code: None,
            },
        };
        let timeline = TimelineEvent::from_utd(raw, utd_info);

        // The shell's names map carries member display names, so the row
        // shows the name rather than the bare localpart.
        let mut names = HashMap::new();
        names.insert("@bob:example.org".to_string(), ("Bob".to_string(), None));
        let resolved = resolve_event(&timeline, &names).expect("UTD resolves");
        assert!(matches!(resolved.content, WindowContent::UnableToDecrypt));
        assert_eq!(resolved.event_id, "$utd1");
        assert_eq!(resolved.sender, "@bob:example.org");
        assert_eq!(resolved.sender_name, "Bob");
        assert_eq!(resolved.shield, None);
    }

    /// A decrypted event carries the sender device's verification state as
    /// element's shield badge.
    #[test]
    fn decrypted_events_decorate_with_the_verification_shield() {
        let json = json!({
            "type": "m.room.message",
            "room_id": "!general:example.org",
            "content": {"msgtype": "m.text", "body": "hello"},
            "event_id": "$enc1",
            "sender": "@bob:example.org",
            "origin_server_ts": 1_700_000_000_000u64,
        })
        .to_string();
        let raw = Raw::from_json_string(json).expect("valid event json");
        let timeline = TimelineEvent::from_decrypted(
            DecryptedRoomEvent {
                event: raw,
                encryption_info: Arc::new(EncryptionInfo {
                    sender: "@bob:example.org".parse().unwrap(),
                    sender_device: Some(ruma::owned_device_id!("DEVB")),
                    forwarder: None,
                    algorithm_info: AlgorithmInfo::MegolmV1AesSha2 {
                        curve25519_key: "curve".to_string(),
                        sender_claimed_keys: BTreeMap::new(),
                        session_id: None,
                    },
                    verification_state: VerificationState::Unverified(
                        VerificationLevel::UnsignedDevice,
                    ),
                }),
                unsigned_encryption_info: None,
            },
            None,
        );

        let resolved = resolve_event(&timeline, &HashMap::new()).expect("decrypted resolves");
        assert!(matches!(resolved.content, WindowContent::Message { .. }));
        assert_eq!(
            resolved.shield,
            Some(ShieldBadge {
                code: ShieldCode::UnsignedDevice,
                tone: ShieldTone::Red,
                message: "Encrypted by a device not verified by its owner.".to_string(),
            })
        );
    }

    /// The shield mapping follows element's lax decoration rules: verified
    /// senders and identities the user never showed interest in carry no
    /// badge; element's words replace the SDK's for the identity reset.
    #[test]
    fn shield_mapping_follows_element_s_lax_rules() {
        assert_eq!(shield_badge_of(&VerificationState::Verified), None);
        assert_eq!(
            shield_badge_of(&VerificationState::Unverified(
                VerificationLevel::UnverifiedIdentity
            )),
            None
        );
        assert_eq!(
            shield_badge_of(&VerificationState::Unverified(
                VerificationLevel::VerificationViolation
            )),
            Some(ShieldBadge {
                code: ShieldCode::VerificationViolation,
                tone: ShieldTone::Red,
                message: "Sender's verified digital identity was reset".to_string(),
            })
        );
        assert_eq!(
            shield_badge_of(&VerificationState::Unverified(VerificationLevel::None(
                DeviceLinkProblem::InsecureSource
            ))),
            Some(ShieldBadge {
                code: ShieldCode::AuthenticityNotGuaranteed,
                tone: ShieldTone::Grey,
                message: "The authenticity of this encrypted message can't be guaranteed on \
                          this device."
                    .to_string(),
            })
        );
    }

    /// An encrypted event whose room key never arrived renders as an
    /// undecryptable row instead of vanishing.
    #[tokio::test]
    async fn encrypted_events_without_a_room_key_render_as_undecryptable() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        // The SDK may query device keys while processing the encrypted
        // event; empty answers keep it moving.
        mock.route("/_matrix/client/v3/keys/query", 200, "{}");
        mock.route("/_matrix/client/v3/keys/claim", 200, "{}");
        // In the past: the SDK clamps future timestamps to "now".
        let now = now_millis();
        let page = format!(
            r#"{{
                "start": "s1",
                "end": "s0",
                "chunk": [
                    {{"type": "m.room.encrypted",
                      "content": {{"algorithm": "m.megolm.v1.aes-sha2",
                                   "sender_key": "curvekey", "device_id": "DEVB",
                                   "session_id": "SESS1", "ciphertext": "AQAAA"}},
                      "event_id": "$utd", "sender": "@bob:example.org",
                      "origin_server_ts": {}}},
                    {{"type": "m.room.message",
                      "content": {{"msgtype": "m.text", "body": "hello"}},
                      "event_id": "$m1", "sender": "@bob:example.org",
                      "origin_server_ts": {}}}
                ]
            }}"#,
            now - 1000,
            now - 2000
        );
        mock.route(MESSAGES_PATH, 200, &page);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();

        let mut window = TimelineWindow::new("!general:example.org");
        window
            .fetch_page(&client, TimelineFetch::latest(PAGE_SIZE))
            .await
            .unwrap();

        let snapshot = window.snapshot(None);
        // Oldest first: the plaintext message, then the undecryptable row.
        assert_eq!(event_ids(&snapshot), vec!["$m1", "$utd"]);
        assert!(matches!(
            snapshot.events[1].content,
            Some(DisplayContent::UnableToDecrypt)
        ));
        assert_eq!(snapshot.events[1].sender_name, "Bob");
        assert_eq!(snapshot.events[1].shield, None);
    }

    fn event_ids(snapshot: &TimelineSnapshot) -> Vec<String> {
        snapshot
            .events
            .iter()
            .map(|event| event.event_id.clone())
            .collect()
    }

    // -- Read receipts ---------------------------------------------------------

    /// A synthetic `m.receipt` ephemeral event, as a sync update carries
    /// it: no `room_id`, the room comes from the sync context.
    fn receipt_edu(content: serde_json::Value) -> Raw<ruma::events::AnySyncEphemeralRoomEvent> {
        Raw::from_json_string(json!({ "type": "m.receipt", "content": content }).to_string())
            .expect("receipt EDU parses")
    }

    /// A signed-in client with the fixture room, plus a window that knows
    /// the user and holds one message from Bob.
    async fn receipt_setup() -> (Room, TimelineWindow) {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();
        let room = room_of(&client, "!general:example.org").unwrap();

        let mut window = TimelineWindow::new("!general:example.org");
        window.set_own_user(ruma::owned_user_id!("@alice:example.org"));
        window.append_live(message_event("$m1", "bob", day_noon_ms(0), "hello"), None);
        (room, window)
    }

    #[tokio::test]
    async fn read_receipts_attach_to_their_event() {
        let (room, mut window) = receipt_setup().await;

        let edu = receipt_edu(json!({
            "$m1": {
                "m.read": {
                    "@bob:example.org": { "ts": 900 },
                    "@alice:example.org": { "ts": 900 }
                },
                "m.read.private": {
                    "@carol:example.org": { "ts": 900 }
                }
            }
        }));
        window.absorb_receipts(&room, &[edu]).await;

        let snapshot = window.snapshot(None);
        let event = snapshot
            .events
            .iter()
            .find(|event| event.event_id == "$m1")
            .expect("the message");
        // Bob's public read counts; the user's own reading never shows,
        // and a private receipt stays private.
        assert_eq!(
            event.read_receipts,
            vec![ReadReceipt {
                user_id: "@bob:example.org".to_string(),
                name: "Bob".to_string(),
                ts: 900,
            }]
        );
    }

    #[tokio::test]
    async fn receipts_on_hidden_events_fold_into_the_last_shown_event() {
        let (room, mut window) = receipt_setup().await;
        // A reaction on the message hides the reaction row, exactly the
        // shape element folds receipts out of.
        window.append_live(
            relation_event(
                "$r1",
                "carol",
                day_noon_ms(0) + 1,
                WindowRelation::Annotation {
                    target: "$m1".to_string(),
                    key: "🎉".to_string(),
                },
            ),
            None,
        );

        let edu = receipt_edu(json!({
            "$r1": {
                "m.read": { "@carol:example.org": { "ts": 950 } }
            }
        }));
        window.absorb_receipts(&room, &[edu]).await;

        let snapshot = window.snapshot(None);
        let message = snapshot
            .events
            .iter()
            .find(|event| event.event_id == "$m1")
            .expect("the message");
        // Carol has no member record: her localpart stands in.
        assert_eq!(
            message.read_receipts,
            vec![ReadReceipt {
                user_id: "@carol:example.org".to_string(),
                name: "carol".to_string(),
                ts: 950,
            }]
        );
    }

    #[tokio::test]
    async fn a_readers_latest_receipt_replaces_the_earlier_one() {
        let (room, mut window) = receipt_setup().await;

        let first = receipt_edu(json!({
            "$m1": { "m.read": { "@bob:example.org": { "ts": 100 } } }
        }));
        window.absorb_receipts(&room, &[first]).await;
        let second = receipt_edu(json!({
            "$m1": {
                "m.read": {
                    "@bob:example.org": { "ts": 200 },
                    "@carol:example.org": { "ts": 150 }
                }
            }
        }));
        window.absorb_receipts(&room, &[second]).await;

        let snapshot = window.snapshot(None);
        let event = snapshot
            .events
            .iter()
            .find(|event| event.event_id == "$m1")
            .expect("the message");
        // Newest receipt first, the reader's single entry the latest.
        assert_eq!(
            event.read_receipts,
            vec![
                ReadReceipt {
                    user_id: "@bob:example.org".to_string(),
                    name: "Bob".to_string(),
                    ts: 200,
                },
                ReadReceipt {
                    user_id: "@carol:example.org".to_string(),
                    name: "carol".to_string(),
                    ts: 150,
                },
            ]
        );
    }

    #[tokio::test]
    async fn receipts_wait_for_events_the_window_has_not_loaded() {
        let (room, mut window) = receipt_setup().await;

        let edu = receipt_edu(json!({
            "$old": { "m.read": { "@bob:example.org": { "ts": 100 } } }
        }));
        window.absorb_receipts(&room, &[edu]).await;
        // The receipt anchors to an event the window hasn't loaded: it
        // waits, and attaches once a later page brings the event in.
        assert!(window.snapshot(None).events[0].read_receipts.is_empty());
        window.append_live(message_event("$old", "bob", day_noon_ms(-1), "older"), None);
        let snapshot = window.snapshot(None);
        let event = snapshot
            .events
            .iter()
            .find(|event| event.event_id == "$old")
            .expect("the older message");
        assert_eq!(event.read_receipts.len(), 1);
    }

    // -- Grouping + decoration ------------------------------------------------

    #[test]
    fn groups_consecutive_messages_from_one_sender() {
        let noon = day_noon_ms(0);
        let window = vec![
            message_event("$1", "bob", noon - 3000, "one"),
            message_event("$2", "bob", noon - 2000, "two"),
            message_event("$3", "alice", noon - 1000, "three"),
        ];
        let snapshot = build_snapshot(
            "!general:example.org",
            &window,
            false,
            None,
            None,
            &BTreeMap::new(),
        );
        assert_eq!(event_ids(&snapshot), vec!["$1", "$2", "$3"]);
        // The window starts here, so the first event carries the separator.
        assert_eq!(snapshot.events[0].date_separator.as_deref(), Some("Today"));
        assert!(snapshot.events[1].date_separator.is_none());
        // The header shows on the first message of a same-sender run only.
        assert!(snapshot.events[0].show_sender);
        assert!(!snapshot.events[1].show_sender);
        assert!(snapshot.events[2].show_sender);
    }

    #[test]
    fn separates_days_and_breaks_sender_runs() {
        let window = vec![
            message_event("$1", "bob", day_noon_ms(-1), "yesterday"),
            message_event("$2", "bob", day_noon_ms(-1) + 1000, "yesterday two"),
            message_event("$3", "bob", day_noon_ms(0), "today"),
        ];
        let snapshot = build_snapshot(
            "!general:example.org",
            &window,
            false,
            None,
            None,
            &BTreeMap::new(),
        );
        assert_eq!(
            snapshot.events[0].date_separator.as_deref(),
            Some("Yesterday")
        );
        assert!(snapshot.events[1].date_separator.is_none());
        assert_eq!(snapshot.events[2].date_separator.as_deref(), Some("Today"));
        // A day change breaks the run even though bob sent both messages.
        assert!(snapshot.events[2].show_sender);
    }

    #[test]
    fn no_separator_when_history_continues_above() {
        let noon = day_noon_ms(0);
        let window = vec![message_event("$1", "bob", noon, "one")];
        let snapshot = build_snapshot(
            "!general:example.org",
            &window,
            true,
            None,
            None,
            &BTreeMap::new(),
        );
        // Older events exist above: the loaded window is not the start.
        assert!(snapshot.events[0].date_separator.is_none());
        assert!(snapshot.has_more_history);
    }

    // -- Relations: edits, reactions, redactions --------------------------------

    #[test]
    fn edits_replace_target_content() {
        let noon = day_noon_ms(0);
        let window = vec![
            message_event("$1", "bob", noon - 2000, "hello"),
            relation_event(
                "$2",
                "bob",
                noon - 1000,
                WindowRelation::Replacement {
                    target: "$1".to_string(),
                    content: WindowContent::Message {
                        msgtype: "m.text".to_string(),
                        body: "hello edited".to_string(),
                        formatted_body: None,
                        format: None,
                        media: None,
                        url_previews: Vec::new(),
                    },
                },
            ),
        ];
        let snapshot = build_snapshot(
            "!general:example.org",
            &window,
            false,
            None,
            None,
            &BTreeMap::new(),
        );
        // The edit itself never renders alone.
        assert_eq!(event_ids(&snapshot), vec!["$1"]);
        let edited = &snapshot.events[0];
        assert!(edited.is_edited);
        assert_eq!(
            edited.content,
            Some(DisplayContent::Message {
                msgtype: "m.text".to_string(),
                body: "hello edited".to_string(),
                formatted_body: None,
                format: None,
                media: None,
                url_previews: Vec::new(),
            })
        );
    }

    #[test]
    fn reactions_collect_per_key() {
        let noon = day_noon_ms(0);
        let window = vec![
            message_event("$1", "bob", noon - 4000, "hi"),
            relation_event(
                "$2",
                "alice",
                noon - 3000,
                WindowRelation::Annotation {
                    target: "$1".to_string(),
                    key: "👍".to_string(),
                },
            ),
            relation_event(
                "$3",
                "bob",
                noon - 2000,
                WindowRelation::Annotation {
                    target: "$1".to_string(),
                    key: "👍".to_string(),
                },
            ),
            relation_event(
                "$4",
                "carol",
                noon - 1000,
                WindowRelation::Annotation {
                    target: "$1".to_string(),
                    key: "🎉".to_string(),
                },
            ),
        ];
        let snapshot = build_snapshot(
            "!general:example.org",
            &window,
            false,
            None,
            None,
            &BTreeMap::new(),
        );
        assert_eq!(event_ids(&snapshot), vec!["$1"]);
        let reactions = &snapshot.events[0].reactions;
        assert_eq!(reactions.len(), 2);
        assert_eq!(reactions[0].key, "👍");
        assert_eq!(
            reactions[0].senders,
            vec!["alice".to_string(), "bob".to_string()]
        );
        assert_eq!(reactions[1].key, "🎉");
        assert_eq!(reactions[1].senders, vec!["carol".to_string()]);
    }

    #[test]
    fn redactions_hide_their_target() {
        let noon = day_noon_ms(0);
        let window = vec![
            message_event("$1", "bob", noon - 2000, "oops"),
            relation_event(
                "$2",
                "bob",
                noon - 1000,
                WindowRelation::Redaction {
                    target: "$1".to_string(),
                },
            ),
            message_event("$3", "alice", noon, "still here"),
        ];
        let snapshot = build_snapshot(
            "!general:example.org",
            &window,
            false,
            None,
            None,
            &BTreeMap::new(),
        );
        assert_eq!(event_ids(&snapshot), vec!["$3"]);
    }

    #[test]
    fn reply_previews_resolve_from_the_window() {
        let noon = day_noon_ms(0);
        let window = vec![
            message_event("$1", "bob", noon - 3000, "hello there"),
            relation_event(
                "$2",
                "alice",
                noon - 2000,
                WindowRelation::Reply {
                    target: "$1".to_string(),
                    sender: None,
                },
            ),
            relation_event(
                "$3",
                "alice",
                noon - 1000,
                WindowRelation::Reply {
                    target: "$unloaded".to_string(),
                    sender: None,
                },
            ),
        ];
        let snapshot = build_snapshot(
            "!general:example.org",
            &window,
            false,
            None,
            None,
            &BTreeMap::new(),
        );
        // The quoted event renders too — a reply never hides its target.
        assert_eq!(event_ids(&snapshot), vec!["$1", "$2", "$3"]);
        let quoted = snapshot.events[1].reply_to.as_ref().expect("reply preview");
        assert_eq!(quoted.event_id, "$1");
        assert_eq!(quoted.sender_name.as_deref(), Some("bob"));
        assert_eq!(quoted.body.as_deref(), Some("hello there"));
        // The quoted event is outside the window: generic fallback.
        let fallback = snapshot.events[2]
            .reply_to
            .as_ref()
            .expect("fallback preview");
        assert_eq!(fallback.event_id, "$unloaded");
        assert_eq!(fallback.sender_name, None);
        assert_eq!(fallback.body, None);
    }

    // -- Threads -----------------------------------------------------------------

    #[test]
    fn thread_relations_resolve_from_the_wire() {
        // The first message of a thread: a regular message carrying
        // element's fallback reply for clients without thread support.
        // The fallback never renders a quote — only genuine in-thread
        // replies do.
        let event = live_event(
            "$r1",
            "@bob:example.org",
            "first reply",
            day_noon_ms(0),
            Some(json!({
                "rel_type": "m.thread",
                "event_id": "$root",
                "m.in_reply_to": {"event_id": "$root"},
                "is_falling_back": true,
            })),
            None,
        );
        let resolved = resolve_event(&event, &HashMap::new()).expect("thread reply resolves");
        match resolved.relation {
            Some(WindowRelation::Thread { root, reply_to }) => {
                assert_eq!(root, "$root");
                assert!(reply_to.is_none());
            }
            other => panic!("expected a thread relation, got {other:?}"),
        }

        // A reply within the thread: the fallback points at the event
        // being replied to, and `is_falling_back` stays unset.
        let event = live_event(
            "$r2",
            "@alice:example.org",
            "in-thread reply",
            day_noon_ms(0),
            Some(json!({
                "rel_type": "m.thread",
                "event_id": "$root",
                "m.in_reply_to": {"event_id": "$r1"},
            })),
            None,
        );
        let resolved = resolve_event(&event, &HashMap::new()).expect("thread reply resolves");
        match resolved.relation {
            Some(WindowRelation::Thread { root, reply_to }) => {
                assert_eq!(root, "$root");
                assert_eq!(reply_to.as_deref(), Some("$r1"));
            }
            other => panic!("expected a thread relation, got {other:?}"),
        }

        // The legacy unstable relation type lands on the same variant.
        let event = live_event(
            "$r3",
            "@bob:example.org",
            "legacy thread",
            day_noon_ms(0),
            Some(json!({
                "rel_type": "io.element.thread",
                "event_id": "$root",
            })),
            None,
        );
        let resolved = resolve_event(&event, &HashMap::new()).expect("legacy thread resolves");
        match resolved.relation {
            Some(WindowRelation::Thread { root, reply_to }) => {
                assert_eq!(root, "$root");
                assert_eq!(reply_to, None);
            }
            other => panic!("expected a thread relation, got {other:?}"),
        }
    }

    #[test]
    fn root_summaries_come_from_bundled_aggregations() {
        // The server bundles the thread's aggregation into the root's
        // unsigned data: count, participation and the latest message.
        let event = live_event(
            "$root",
            "@bob:example.org",
            "the root",
            day_noon_ms(0),
            None,
            Some(json!({
                "m.relations": {"m.thread": {
                    "count": 5,
                    "current_user_participated": true,
                    "latest_event": {
                        "type": "m.room.message",
                        "event_id": "$r5",
                        "sender": "@alice:example.org",
                        "origin_server_ts": day_noon_ms(0),
                        "content": {"msgtype": "m.text", "body": "latest here"}
                    }
                }}
            })),
        );
        let resolved = resolve_event(&event, &HashMap::new()).expect("root resolves");
        let summary = resolved.thread_summary.clone().expect("bundled summary");
        assert_eq!(summary.reply_count, 5);
        assert!(summary.participated);
        assert_eq!(summary.latest_event_id.as_deref(), Some("$r5"));
        assert_eq!(summary.latest_body.as_deref(), Some("latest here"));

        // The snapshot carries the summary to the UI.
        let snapshot = build_snapshot(
            "!general:example.org",
            std::slice::from_ref(&resolved),
            false,
            None,
            None,
            &BTreeMap::new(),
        );
        assert_eq!(snapshot.events[0].thread_summary, Some(summary));

        // A root the server has not bundled carries no summary: the
        // chip waits for the aggregation.
        let bare = live_event(
            "$bare",
            "@bob:example.org",
            "no thread",
            day_noon_ms(0),
            None,
            None,
        );
        let resolved = resolve_event(&bare, &HashMap::new()).expect("bare resolves");
        assert_eq!(resolved.thread_summary, None);
    }

    #[test]
    fn thread_replies_render_inline_with_their_root() {
        let noon = day_noon_ms(0);
        let mut root = message_event("$root", "bob", noon, "the root");
        root.thread_summary = Some(ThreadSummary {
            reply_count: 1,
            participated: false,
            latest_event_id: Some("$r1".to_string()),
            latest_body: Some("first reply".to_string()),
        });
        let mut reply = message_event("$r1", "alice", noon + 1000, "first reply");
        reply.relation = Some(WindowRelation::Thread {
            root: "$root".to_string(),
            reply_to: Some("$root".to_string()),
        });
        let snapshot = build_snapshot(
            "!general:example.org",
            &[root, reply],
            false,
            None,
            None,
            &BTreeMap::new(),
        );
        // Element shows thread replies in the main timeline: both events
        // render, and only the root carries the chip's summary.
        assert_eq!(
            event_ids(&snapshot),
            vec!["$root".to_string(), "$r1".to_string()]
        );
        assert_eq!(
            snapshot.events[0]
                .thread_summary
                .as_ref()
                .map(|s| s.reply_count),
            Some(1)
        );
        assert_eq!(snapshot.events[1].thread_summary, None);
    }

    // -- Local echoes ------------------------------------------------------------

    #[test]
    fn echoes_carry_send_state() {
        let noon = day_noon_ms(0);
        let mut sending = message_event("txn:abc123", "alice", noon - 2000, "sending");
        sending.echo = Some(EchoState::Sending);
        let mut failed = message_event("txn:def456", "alice", noon - 1000, "failed");
        failed.echo = Some(EchoState::Failed {
            error: "network down".to_string(),
        });
        let window = vec![
            sending,
            failed,
            message_event("$1", "bob", noon, "from the server"),
        ];
        let snapshot = build_snapshot(
            "!general:example.org",
            &window,
            false,
            None,
            None,
            &BTreeMap::new(),
        );
        assert_eq!(snapshot.events[0].send_state, Some(SendState::Sending));
        assert_eq!(
            snapshot.events[1].send_state,
            Some(SendState::Failed {
                error: "network down".to_string()
            })
        );
        assert_eq!(snapshot.events[2].send_state, None);
    }

    #[test]
    fn failed_echo_extracts_what_a_retry_needs() {
        let mut window = TimelineWindow::new("!general:example.org");
        let mut echo = message_event("txn:abc123", "alice", 1000, "hello");
        echo.echo = Some(EchoState::Failed {
            error: "network down".to_string(),
        });
        echo.relation = Some(WindowRelation::Reply {
            target: "$1".to_string(),
            sender: Some("@bob:example.org".to_string()),
        });
        window.append_live(echo, None);
        let mut sending = message_event("txn:going", "alice", 1001, "still going");
        sending.echo = Some(EchoState::Sending);
        window.append_live(sending, None);

        let failed = window.failed_echo("txn:abc123").expect("failed echo");
        assert_eq!(failed.txn_id, "abc123");
        assert_eq!(failed.body, "hello");
        assert_eq!(failed.msgtype, "m.text");
        assert!(failed.media.is_none());
        assert_eq!(
            failed.reply,
            Some(("$1".to_string(), "@bob:example.org".to_string()))
        );
        // A sending echo and an unknown ID are not retryable.
        assert!(window.failed_echo("txn:going").is_none());
        assert!(window.failed_echo("txn:nope").is_none());
    }

    #[test]
    fn failed_thread_echo_keeps_its_thread_context() {
        let mut window = TimelineWindow::new("!general:example.org");
        let mut echo = message_event("txn:abc123", "alice", 1000, "thread message");
        echo.echo = Some(EchoState::Failed {
            error: "network down".to_string(),
        });
        echo.relation = Some(WindowRelation::Thread {
            root: "$root".to_string(),
            reply_to: Some("$latest".to_string()),
        });
        window.append_live(echo, None);

        // A retry re-sends the message into the thread: the echo's
        // thread relation carries the root and the reply fallback.
        let failed = window.failed_echo("txn:abc123").expect("failed echo");
        assert_eq!(
            failed.thread,
            Some(("$root".to_string(), Some("$latest".to_string())))
        );
    }

    // -- Window merging ------------------------------------------------------------

    #[test]
    fn latest_page_replaces_the_overlap() {
        let mut window = TimelineWindow::new("!general:example.org");
        let noon = day_noon_ms(0);
        window.merge_latest(
            vec![
                message_event("$1", "bob", noon - 3000, "one"),
                message_event("$2", "bob", noon - 2000, "two"),
            ],
            Some("t1".to_string()),
            false,
        );
        // A refetch carries newer copies of overlapping events.
        window.merge_latest(
            vec![
                message_event("$2", "bob", noon - 2000, "two v2"),
                message_event("$3", "alice", noon - 1000, "three"),
            ],
            Some("t2".to_string()),
            false,
        );
        let ids: Vec<String> = window
            .events
            .iter()
            .map(|event| event.event_id.clone())
            .collect();
        assert_eq!(ids, vec!["$1", "$2", "$3"]);
        assert_eq!(window.back_token(), Some("t2"));
    }

    #[test]
    fn older_page_prepends() {
        let mut window = TimelineWindow::new("!general:example.org");
        let noon = day_noon_ms(0);
        window.merge_latest(
            vec![
                message_event("$2", "bob", noon - 2000, "two"),
                message_event("$3", "alice", noon - 1000, "three"),
            ],
            Some("t1".to_string()),
            true,
        );
        window.merge_older(
            vec![message_event("$1", "bob", noon - 3000, "one")],
            None,
            false,
        );
        let ids: Vec<String> = window
            .events
            .iter()
            .map(|event| event.event_id.clone())
            .collect();
        assert_eq!(ids, vec!["$1", "$2", "$3"]);
        assert!(!window.has_more_history());
    }

    #[test]
    fn window_trims_oldest_events() {
        let mut window = TimelineWindow::new("!general:example.org");
        let noon = day_noon_ms(0);
        let events: Vec<WindowEvent> = (0..=WINDOW_LIMIT)
            .map(|index| message_event(&format!("$e{index}"), "bob", noon + index as u64, "msg"))
            .collect();
        window.merge_latest(events, None, false);
        assert_eq!(window.events.len(), WINDOW_LIMIT);
        // Trimming drops the oldest; the fallback token names the oldest
        // event that survived.
        assert_eq!(window.events.first().unwrap().event_id, "$e1");
        assert_eq!(window.back_token(), Some("$e1"));
    }

    #[test]
    fn live_events_dedupe_and_replace_echoes() {
        let mut window = TimelineWindow::new("!general:example.org");
        let noon = day_noon_ms(0);
        let mut echo = message_event("txn:abc", "alice", noon - 1000, "hi");
        echo.echo = Some(EchoState::Sending);
        window.events.push(echo);

        // A duplicate of an already-loaded event is ignored.
        window.append_live(message_event("$1", "bob", noon, "one"), None);
        window.append_live(message_event("$1", "bob", noon, "one again"), None);
        assert_eq!(window.events.len(), 2);

        // The server's copy of an echo replaces it in place.
        window.append_live(message_event("$1", "alice", noon - 1000, "hi"), Some("abc"));
        assert_eq!(window.events.len(), 2);
        assert_eq!(window.events[1].event_id, "$1");
        assert!(window.events[1].echo.is_none());
    }

    // -- Content summaries -----------------------------------------------------------

    #[test]
    fn membership_events_summarize() {
        let join: RoomMemberEventContent =
            serde_json::from_str(r#"{"membership": "join", "displayname": "Carol"}"#).unwrap();
        assert_eq!(
            membership_summary(&join).as_deref(),
            Some("Carol joined the room")
        );
        let leave: RoomMemberEventContent =
            serde_json::from_str(r#"{"membership": "leave"}"#).unwrap();
        assert_eq!(
            membership_summary(&leave).as_deref(),
            Some("Someone left the room")
        );
    }

    #[test]
    fn state_events_summarize() {
        let base = EventBase {
            event_id: "$1".to_string(),
            sender: "@alice:example.org".to_string(),
            sender_name: "Alice".to_string(),
            sender_avatar_url: None,
            ts: 0,
        };
        let named = state_summary(base.clone(), "General", "changed the room name");
        assert!(matches!(
            named.content,
            WindowContent::System { ref summary } if summary == "Alice changed the room name to “General”"
        ));
        let empty = state_summary(base, "", "changed the room name");
        assert!(matches!(
            empty.content,
            WindowContent::System { ref summary } if summary == "Alice changed the room name"
        ));
    }

    #[test]
    fn unknown_events_render_as_placeholder() {
        let noon = day_noon_ms(0);
        let unknown = WindowEvent {
            event_id: "$1".to_string(),
            sender: "@bob:example.org".to_string(),
            sender_name: "Bob".to_string(),
            sender_avatar_url: None,
            ts: noon,
            content: WindowContent::Unknown {
                event_type: "org.example.widget".to_string(),
                raw_json: None,
            },
            relation: None,
            thread_summary: None,
            echo: None,
            shield: None,
        };
        let snapshot = build_snapshot(
            "!general:example.org",
            &[unknown],
            false,
            None,
            None,
            &BTreeMap::new(),
        );
        assert_eq!(snapshot.events[0].category, EventCategory::Unknown);
        assert_eq!(
            snapshot.events[0].content,
            Some(DisplayContent::Unknown {
                event_type: "org.example.widget".to_string(),
                raw_json: None,
            })
        );
    }

    #[test]
    fn pretty_event_json_indents_four_spaces_per_level() {
        let pretty =
            pretty_event_json(r#"{"type":"org.example.widget","content":{"a":[1,2]}}"#).unwrap();
        assert_eq!(
            pretty,
            "{\n    \"type\": \"org.example.widget\",\n    \"content\": {\n        \"a\": [\n            1,\n            2\n        ]\n    }\n}"
        );
        // Empty containers stay on one line, as JSON.stringify does.
        assert_eq!(
            pretty_event_json(r#"{"a":{},"b":[]}"#).as_deref(),
            Some("{\n    \"a\": {},\n    \"b\": []\n}")
        );
        // Unparseable JSON has no pretty copy.
        assert_eq!(pretty_event_json("not json"), None);
    }

    #[test]
    fn unknown_events_carry_their_wire_json_for_the_source_view() {
        use ruma::serde::Raw;

        let event_json = serde_json::json!({
            "type": "org.example.widget",
            "sender": "@bob:example.org",
            "content": {"custom": true},
            "event_id": "$w",
            "origin_server_ts": 12345u64
        });
        let event =
            TimelineEvent::from_plaintext(Raw::from_json_string(event_json.to_string()).unwrap());
        let WindowContent::Unknown {
            event_type,
            raw_json,
        } = &resolve_event(&event, &HashMap::new())
            .expect("resolves")
            .content
        else {
            panic!("expected an unknown event");
        };
        assert_eq!(event_type, "org.example.widget");
        // The wire JSON stays in element's four-space devtools format.
        let pretty = raw_json.as_deref().expect("wire JSON");
        assert!(
            pretty.contains("{\n    \"type\": \"org.example.widget\","),
            "{pretty}"
        );
        assert!(pretty.contains("\"content\": {"), "{pretty}");

        // Reactions ride a relation and never render, so they carry no
        // source copy.
        let reaction_json = serde_json::json!({
            "type": "m.reaction",
            "sender": "@bob:example.org",
            "content": {
                "m.relates_to": {
                    "rel_type": "m.annotation",
                    "key": "👍",
                    "event_id": "$1"
                }
            },
            "event_id": "$r",
            "origin_server_ts": 12346u64
        });
        let event = TimelineEvent::from_plaintext(
            Raw::from_json_string(reaction_json.to_string()).unwrap(),
        );
        let resolved = resolve_event(&event, &HashMap::new()).expect("resolves");
        assert!(resolved.relation.is_some());
        assert!(matches!(
            resolved.content,
            WindowContent::Unknown { raw_json: None, .. }
        ));
    }

    #[test]
    fn snapshot_carries_room_and_read_marker() {
        let noon = day_noon_ms(0);
        let window = vec![message_event("$1", "bob", noon, "hi")];
        let snapshot = build_snapshot(
            "!general:example.org",
            &window,
            false,
            Some("$1"),
            None,
            &BTreeMap::new(),
        );
        assert_eq!(snapshot.room_id, "!general:example.org");
        assert_eq!(snapshot.read_marker_event_id.as_deref(), Some("$1"));
    }

    // -- Media metadata ----------------------------------------------------------------

    #[test]
    fn image_messages_carry_media_metadata() {
        let content: RoomMessageEventContent = serde_json::from_str(
            r#"{
            "msgtype": "m.image",
            "body": "sunset.jpg",
            "filename": "sunset.jpg",
            "url": "mxc://example.org/image123",
            "info": {
                "w": 1920,
                "h": 1080,
                "mimetype": "image/jpeg",
                "size": 12345,
                "xyz.amorgan.blurhash": "LEHV6nWB2yk8pyo0adR*.7kCMdnj",
                "thumbnail_url": "mxc://example.org/thumb123"
            }
        }"#,
        )
        .unwrap();
        let WindowContent::Message { body, media, .. } = message_content(&content.msgtype) else {
            panic!("expected a message");
        };
        assert_eq!(body, "sunset.jpg");
        let display = media.expect("image media").display();
        assert_eq!(display.url.as_deref(), Some("mxc://example.org/image123"));
        assert!(!display.encrypted);
        assert_eq!(
            display.thumbnail_url.as_deref(),
            Some("mxc://example.org/thumb123")
        );
        assert_eq!(display.width, Some(1920));
        assert_eq!(display.height, Some(1080));
        assert_eq!(display.mimetype.as_deref(), Some("image/jpeg"));
        assert_eq!(display.size, Some(12345));
        assert_eq!(
            display.blurhash.as_deref(),
            Some("LEHV6nWB2yk8pyo0adR*.7kCMdnj")
        );
        assert!(!display.animated);
        assert_eq!(display.filename.as_deref(), Some("sunset.jpg"));
    }

    #[test]
    fn media_of_finds_the_events_attachment() {
        use ruma::OwnedMxcUri;

        let msgtype = MessageType::Image(ImageMessageEventContent::new(
            "sunset.jpg".to_string(),
            MediaSource::Plain(OwnedMxcUri::from("mxc://example.org/image123")),
        ));
        let WindowContent::Message { media, .. } = message_content(&msgtype) else {
            panic!("expected a message");
        };
        let mut window = TimelineWindow::new("!general:example.org");
        let mut image = message_event("$img", "bob", day_noon_ms(0), "sunset.jpg");
        image.content = WindowContent::Message {
            msgtype: "m.image".to_string(),
            body: "sunset.jpg".to_string(),
            formatted_body: None,
            format: None,
            media,
            url_previews: Vec::new(),
        };
        window.append_live(image, None);
        window.append_live(message_event("$text", "bob", day_noon_ms(0), "hi"), None);

        assert!(window.media_of("$img").is_some());
        // The window resolves sources the display snapshot drops.
        assert!(
            window
                .media_of("$img")
                .and_then(|media| media.source.as_ref())
                .is_some()
        );
        assert!(window.media_of("$text").is_none());
        assert!(window.media_of("$missing").is_none());
    }

    #[test]
    fn encrypted_media_carries_no_uri() {
        use ruma::{
            OwnedMxcUri,
            events::room::{
                EncryptedFile, EncryptedFileHashes, EncryptedFileInfo, V2EncryptedFileInfo,
            },
        };

        let file = EncryptedFile::new(
            OwnedMxcUri::from("mxc://example.org/enc123"),
            EncryptedFileInfo::V2(V2EncryptedFileInfo::encode([7u8; 32], [3u8; 16])),
            EncryptedFileHashes::with_sha256([9u8; 32]),
        );
        let msgtype = MessageType::Image(ImageMessageEventContent::new(
            "secret.jpg".to_string(),
            MediaSource::Encrypted(Box::new(file)),
        ));
        let WindowContent::Message { media, .. } = message_content(&msgtype) else {
            panic!("expected a message");
        };
        let display = media.expect("image media").display();
        // Encrypted files expose no URI — the shell holds the key
        // material and downloads on the UI's behalf.
        assert!(display.encrypted);
        assert_eq!(display.url, None);
    }

    #[test]
    fn video_messages_carry_duration_and_thumbnail() {
        let content: RoomMessageEventContent = serde_json::from_str(
            r#"{
            "msgtype": "m.video",
            "body": "clip.mp4",
            "filename": "clip.mp4",
            "url": "mxc://example.org/video123",
            "info": {
                "duration": 5000,
                "w": 640,
                "h": 360,
                "mimetype": "video/mp4",
                "size": 987654,
                "thumbnail_url": "mxc://example.org/poster123"
            }
        }"#,
        )
        .unwrap();
        let WindowContent::Message { media, .. } = message_content(&content.msgtype) else {
            panic!("expected a message");
        };
        let display = media.expect("video media").display();
        assert_eq!(display.url.as_deref(), Some("mxc://example.org/video123"));
        assert_eq!(display.duration_ms, Some(5000));
        assert_eq!(display.width, Some(640));
        assert_eq!(display.height, Some(360));
        assert_eq!(display.mimetype.as_deref(), Some("video/mp4"));
        assert_eq!(display.size, Some(987654));
        assert_eq!(
            display.thumbnail_url.as_deref(),
            Some("mxc://example.org/poster123")
        );
    }

    #[test]
    fn voice_messages_carry_the_waveform() {
        let content: RoomMessageEventContent = serde_json::from_str(
            r#"{
            "msgtype": "m.audio",
            "body": "voice message",
            "url": "mxc://example.org/audio123",
            "info": { "duration": 12000, "mimetype": "audio/ogg", "size": 4321 },
            "org.matrix.msc3245.voice": {},
            "org.matrix.msc1767.audio": {
                "duration": 12000,
                "waveform": [0, 512, 1024, 256]
            }
        }"#,
        )
        .unwrap();
        let WindowContent::Message { media, .. } = message_content(&content.msgtype) else {
            panic!("expected a message");
        };
        let display = media.expect("audio media").display();
        assert!(display.voice);
        assert_eq!(display.duration_ms, Some(12000));
        assert_eq!(
            display.waveform.as_deref(),
            Some(&[0u16, 512, 1024, 256][..])
        );
        assert_eq!(display.mimetype.as_deref(), Some("audio/ogg"));
        assert_eq!(display.size, Some(4321));
    }

    #[test]
    fn plain_audio_without_the_marker_is_not_voice() {
        let content: RoomMessageEventContent = serde_json::from_str(
            r#"{
            "msgtype": "m.audio",
            "body": "song.mp3",
            "filename": "song.mp3",
            "url": "mxc://example.org/audio456",
            "info": { "duration": 30000, "mimetype": "audio/mpeg" }
        }"#,
        )
        .unwrap();
        let WindowContent::Message { media, .. } = message_content(&content.msgtype) else {
            panic!("expected a message");
        };
        let display = media.expect("audio media").display();
        assert!(!display.voice);
        assert_eq!(display.waveform, None);
        assert_eq!(display.duration_ms, Some(30000));
        assert_eq!(display.filename.as_deref(), Some("song.mp3"));
    }

    #[test]
    fn file_and_location_messages_resolve_their_metadata() {
        let file: RoomMessageEventContent = serde_json::from_str(
            r#"{
            "msgtype": "m.file",
            "body": "report.pdf",
            "filename": "report.pdf",
            "url": "mxc://example.org/file123",
            "info": { "mimetype": "application/pdf", "size": 555 }
        }"#,
        )
        .unwrap();
        let WindowContent::Message { media, .. } = message_content(&file.msgtype) else {
            panic!("expected a message");
        };
        let display = media.expect("file media").display();
        assert_eq!(display.url.as_deref(), Some("mxc://example.org/file123"));
        assert_eq!(display.filename.as_deref(), Some("report.pdf"));
        assert_eq!(display.mimetype.as_deref(), Some("application/pdf"));
        assert_eq!(display.size, Some(555));

        let location: RoomMessageEventContent = serde_json::from_str(
            r#"{
            "msgtype": "m.location",
            "body": "geo:52.52,13.405?z=14",
            "geo_uri": "geo:52.52,13.405?z=14"
        }"#,
        )
        .unwrap();
        let WindowContent::Message { body, media, .. } = message_content(&location.msgtype) else {
            panic!("expected a message");
        };
        assert_eq!(body, "geo:52.52,13.405?z=14");
        let media = media.expect("location media");
        assert_eq!(media.geo_uri.as_deref(), Some("geo:52.52,13.405?z=14"));
        // A location carries no file to download.
        assert!(media.source.is_none());
        // The display form parses the URI the way element's does: the
        // trailing `?z=14` query junk does not defeat the coordinates.
        let display = media.display();
        assert_eq!(display.geo_lat, Some(52.52));
        assert_eq!(display.geo_lon, Some(13.405));
    }

    #[test]
    fn geo_uris_parse_the_way_element_parses_them() {
        assert_eq!(parse_geo_uri("geo:52.52,13.405"), Some((52.52, 13.405)));
        // Trailing query junk: parseFloat stops at the first invalid run.
        assert_eq!(
            parse_geo_uri("geo:52.52,13.405?z=14"),
            Some((52.52, 13.405))
        );
        // The `;u=` uncertainty parameter and surrounding space are ignored.
        assert_eq!(
            parse_geo_uri("  geo:52.52,13.405;u=30  "),
            Some((52.52, 13.405))
        );
        // Negative coordinates parse.
        assert_eq!(
            parse_geo_uri("geo:-3.7038,37.4885"),
            Some((-3.7038, 37.4885))
        );
        // Altitude rides along as a third coordinate and is ignored.
        assert_eq!(parse_geo_uri("geo:52.52,13.405,30"), Some((52.52, 13.405)));
        // No geo: scheme, no coordinates, or unparseable numbers: none.
        assert_eq!(parse_geo_uri("52.52,13.405"), None);
        assert_eq!(parse_geo_uri("geo:"), None);
        assert_eq!(parse_geo_uri("geo:52.52"), None);
        assert_eq!(parse_geo_uri("geo:north,west"), None);
    }

    #[test]
    fn msc3488_location_events_resolve_as_location_messages() {
        let content: ruma::events::location::LocationEventContent = serde_json::from_str(
            r#"{
                "org.matrix.msc1767.text": [{ "body": "Berlin" }],
                "m.location": { "uri": "geo:52.52,13.405" }
            }"#,
        )
        .unwrap();
        let WindowContent::Message {
            msgtype,
            body,
            media,
            ..
        } = location_window_content(&content.text, &content.location)
        else {
            panic!("expected a message");
        };
        assert_eq!(msgtype, "m.location");
        assert_eq!(body, "Berlin");
        let media = media.expect("location media");
        assert_eq!(media.geo_uri.as_deref(), Some("geo:52.52,13.405"));
        // Without text, the URI itself stands as the body fallback.
        let WindowContent::Message { body, .. } =
            location_window_content(&Default::default(), &content.location)
        else {
            panic!("expected a message");
        };
        assert_eq!(body, "geo:52.52,13.405");
    }

    // -- Content-embedded link previews --------------------------------------------------

    /// Wrap bundle entries in a raw event JSON string the way a synced
    /// message would carry them.
    fn bundle_raw(entries: serde_json::Value) -> String {
        serde_json::json!({
            "content": { "msgtype": "m.text", "m.url_previews": entries }
        })
        .to_string()
    }

    #[test]
    fn url_previews_parse_a_stable_bundle_entry() {
        let raw = bundle_raw(serde_json::json!([{
            "matrix:matched_url": "https://example.com/post",
            "og:title": "Example Post",
            "og:description": "A description",
            "og:image": "mxc://example.org/img",
            "og:image:width": 800,
            "og:image:height": 400
        }]));
        let previews = parse_url_previews(&raw, "look at https://example.com/post");
        assert_eq!(previews.len(), 1);
        let preview = &previews[0];
        assert_eq!(preview.link, "https://example.com/post");
        assert_eq!(preview.title, "Example Post");
        assert_eq!(preview.site_name, "example.com");
        assert_eq!(preview.description.as_deref(), Some("A description"));
        let image = preview.image.as_ref().expect("preview image");
        assert_eq!(image.width, Some(800));
        assert_eq!(image.height, Some(400));
        assert!(matches!(image.source, MediaSource::Plain(_)));
        // The display copy keeps the URI for a plain image.
        let display = preview.display();
        assert_eq!(
            display.image.as_ref().unwrap().url.as_deref(),
            Some("mxc://example.org/img")
        );
        assert!(!display.image.as_ref().unwrap().encrypted);
    }

    #[test]
    fn url_previews_drop_entries_element_drops() {
        // The matched URL is not literally in the body.
        let raw = bundle_raw(serde_json::json!([{
            "matrix:matched_url": "https://other.com/x",
            "og:title": "Other"
        }]));
        assert!(parse_url_previews(&raw, "look at https://example.com/post").is_empty());

        // An entry carrying nothing but its matched URL asks for a
        // server fetch Taqueti does not do, so it drops.
        let raw =
            bundle_raw(serde_json::json!([{ "matrix:matched_url": "https://example.com/post" }]));
        assert!(parse_url_previews(&raw, "https://example.com/post").is_empty());

        // A title that is just the link, with no image, is nothing
        // worth showing.
        let raw = bundle_raw(serde_json::json!([{
            "matrix:matched_url": "https://example.com/post",
            "og:title": "https://example.com/post"
        }]));
        assert!(parse_url_previews(&raw, "https://example.com/post").is_empty());

        // A description that only repeats the site name adds nothing.
        let raw = bundle_raw(serde_json::json!([{
            "matrix:matched_url": "https://example.com/post",
            "og:title": "Example Post",
            "og:description": "Example.com"
        }]));
        let previews = parse_url_previews(&raw, "https://example.com/post");
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].description, None);
    }

    #[test]
    fn url_previews_keep_an_image_only_entry_under_its_site_name() {
        // No og:title or og:description: the title falls back to the
        // site name, and the card shows because the image is there.
        let raw = bundle_raw(serde_json::json!([{
            "matrix:matched_url": "https://example.com/post",
            "og:image": "mxc://example.org/img"
        }]));
        let previews = parse_url_previews(&raw, "https://example.com/post");
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].title, "example.com");
        assert!(previews[0].image.is_some());
    }

    #[test]
    fn url_previews_reject_small_and_non_mxc_images() {
        let body = "https://example.com/post";
        // Favicon-sized by width.
        let raw = bundle_raw(serde_json::json!([{
            "matrix:matched_url": "https://example.com/post",
            "og:title": "T", "og:image": "mxc://example.org/img", "og:image:width": 50
        }]));
        assert!(parse_url_previews(&raw, body)[0].image.is_none());
        // Favicon-sized by byte count.
        let raw = bundle_raw(serde_json::json!([{
            "matrix:matched_url": "https://example.com/post",
            "og:title": "T", "og:image": "mxc://example.org/img", "matrix:image:size": 100
        }]));
        assert!(parse_url_previews(&raw, body)[0].image.is_none());
        // A plain https image is not loadable through the media repo.
        let raw = bundle_raw(serde_json::json!([{
            "matrix:matched_url": "https://example.com/post",
            "og:title": "T", "og:image": "https://example.com/img.png"
        }]));
        assert!(parse_url_previews(&raw, body)[0].image.is_none());
        // OpenGraph numerics may arrive as strings.
        let raw = bundle_raw(serde_json::json!([{
            "matrix:matched_url": "https://example.com/post",
            "og:title": "T", "og:image": "mxc://example.org/img", "og:image:width": "800"
        }]));
        assert_eq!(
            parse_url_previews(&raw, body)[0]
                .image
                .as_ref()
                .unwrap()
                .width,
            Some(800)
        );
    }

    #[test]
    fn url_previews_read_encrypted_and_beeper_bundles() {
        use ruma::events::room::{
            EncryptedFile, EncryptedFileHashes, EncryptedFileInfo, V2EncryptedFileInfo,
        };
        let body = "https://example.com/post";
        // An encrypted image carries no URI and marks itself encrypted.
        let file = EncryptedFile::new(
            ruma::OwnedMxcUri::from("mxc://example.org/enc"),
            EncryptedFileInfo::V2(V2EncryptedFileInfo::encode([7u8; 32], [3u8; 16])),
            EncryptedFileHashes::with_sha256([9u8; 32]),
        );
        let raw = bundle_raw(serde_json::json!([{
            "matrix:matched_url": "https://example.com/post",
            "og:title": "T",
            "og:image": "mxc://example.org/enc",
            "matrix:image:encrypted": serde_json::to_value(&file).unwrap()
        }]));
        let previews = parse_url_previews(&raw, body);
        assert!(matches!(
            previews[0].image.as_ref().unwrap().source,
            MediaSource::Encrypted(_)
        ));
        let display = previews[0].display();
        assert_eq!(display.image.as_ref().unwrap().url, None);
        assert!(display.image.as_ref().unwrap().encrypted);

        // beeper's unstable bundle shape: `com.beeper.linkpreviews`,
        // `matched_url`, and `beeper:image:encryption`.
        let raw = serde_json::json!({
            "content": { "msgtype": "m.text", "com.beeper.linkpreviews": [{
                "matched_url": "https://example.com/post",
                "og:title": "Beeper Post"
            }]}
        })
        .to_string();
        let previews = parse_url_previews(&raw, body);
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].title, "Beeper Post");

        // The stable bundle wins when both are present.
        let raw = serde_json::json!({
            "content": { "msgtype": "m.text",
                "m.url_previews": [{ "matrix:matched_url": "https://example.com/post", "og:title": "Stable" }],
                "com.beeper.linkpreviews": [{ "matched_url": "https://example.com/post", "og:title": "Beeper" }]
            }
        })
        .to_string();
        assert_eq!(parse_url_previews(&raw, body)[0].title, "Stable");

        // At most two cards show.
        let raw = bundle_raw(serde_json::json!([
            { "matrix:matched_url": "https://example.com/1", "og:title": "One" },
            { "matrix:matched_url": "https://example.com/2", "og:title": "Two" },
            { "matrix:matched_url": "https://example.com/3", "og:title": "Three" }
        ]));
        let body3 = "https://example.com/1 https://example.com/2 https://example.com/3";
        assert_eq!(parse_url_previews(&raw, body3).len(), 2);

        // An empty array is the sender's opt-out.
        let raw = bundle_raw(serde_json::json!([]));
        assert!(parse_url_previews(&raw, body).is_empty());
    }

    #[test]
    fn hostname_of_strips_scheme_userinfo_port_and_path() {
        assert_eq!(
            hostname_of("https://example.com/post"),
            Some("example.com".into())
        );
        assert_eq!(
            hostname_of("http://example.com:8080/x?y=1#z"),
            Some("example.com".into())
        );
        assert_eq!(
            hostname_of("https://user@example.com/x"),
            Some("example.com".into())
        );
        assert_eq!(hostname_of("example.com"), Some("example.com".into()));
        assert_eq!(hostname_of("https:///path"), None);
    }

    #[test]
    fn stickers_resolve_as_message_bubbles() {
        let content: StickerEventContent = serde_json::from_str(
            r#"{
            "body": "a waving cat",
            "url": "mxc://example.org/sticker123",
            "info": { "w": 256, "h": 256, "mimetype": "image/png" }
        }"#,
        )
        .unwrap();
        let base = EventBase {
            event_id: "$1".to_string(),
            sender: "@alice:example.org".to_string(),
            sender_name: "alice".to_string(),
            sender_avatar_url: None,
            ts: 0,
        };
        let event = sticker_window_event(&base, &content);
        let WindowContent::Message {
            msgtype,
            body,
            media,
            ..
        } = event.content
        else {
            panic!("expected a message");
        };
        assert_eq!(msgtype, "m.sticker");
        // The sticker's alt text is its body — element shows no caption.
        assert_eq!(body, "a waving cat");
        let display = media.expect("sticker media").display();
        assert_eq!(display.url.as_deref(), Some("mxc://example.org/sticker123"));
        assert_eq!(display.width, Some(256));
        assert_eq!(display.height, Some(256));
        assert_eq!(display.mimetype.as_deref(), Some("image/png"));
    }

    // -- Polls ---------------------------------------------------------------------

    #[test]
    fn poll_starts_flatten_from_both_event_shapes() {
        let unstable: UnstablePollStartEventContent = serde_json::from_str(
            r#"{
                "org.matrix.msc3381.poll.start": {
                    "question": { "org.matrix.msc1767.text": "Lunch?" },
                    "kind": "org.matrix.msc3381.poll.disclosed",
                    "answers": [
                        { "id": "a0", "org.matrix.msc1767.text": "Pizza" },
                        { "id": "a1", "org.matrix.msc1767.text": "Tacos" }
                    ]
                },
                "org.matrix.msc1767.text": "Lunch?\n1. Pizza\n2. Tacos"
            }"#,
        )
        .unwrap();
        let UnstablePollStartEventContent::New(new) = unstable else {
            panic!("expected a new poll start");
        };
        let (question, answers, disclosed, max_selections) = poll_fields_unstable(&new.poll_start);
        assert_eq!(question, "Lunch?");
        assert!(disclosed);
        assert_eq!(max_selections, 1);
        assert_eq!(answers[0].id, "a0");
        assert_eq!(answers[1].text, "Tacos");

        let stable: ruma::events::poll::start::PollStartEventContent = serde_json::from_str(
            r#"{
                "m.poll": {
                    "question": { "m.text": [{ "body": "Lunch?" }] },
                    "kind": "m.undisclosed",
                    "answers": [
                        { "m.id": "a0", "m.text": [{ "body": "Pizza" }] },
                        { "m.id": "a1", "m.text": [{ "body": "Tacos" }] }
                    ]
                },
                "m.text": [{ "body": "Lunch?" }]
            }"#,
        )
        .unwrap();
        let (question, answers, disclosed, max_selections) = poll_fields_stable(&stable.poll);
        assert_eq!(question, "Lunch?");
        assert!(!disclosed);
        assert_eq!(max_selections, 1);
        assert_eq!(answers[0].id, "a0");
        assert_eq!(answers[1].text, "Tacos");
    }

    /// A poll start window event, for the aggregation tests below.
    fn poll_event(event_id: &str, ts: u64) -> WindowEvent {
        WindowEvent {
            event_id: event_id.to_string(),
            sender: "@alice:example.org".to_string(),
            sender_name: "alice".to_string(),
            sender_avatar_url: None,
            ts,
            content: WindowContent::Poll {
                question: "Lunch?".to_string(),
                answers: vec![
                    PollAnswer {
                        id: "a0".to_string(),
                        text: "Pizza".to_string(),
                    },
                    PollAnswer {
                        id: "a1".to_string(),
                        text: "Tacos".to_string(),
                    },
                ],
                disclosed: true,
                max_selections: 1,
            },
            relation: None,
            thread_summary: None,
            echo: None,
            shield: None,
        }
    }

    /// A vote window event on the poll above.
    fn vote_event(event_id: &str, sender: &str, ts: u64, answers: &[&str]) -> WindowEvent {
        WindowEvent {
            event_id: event_id.to_string(),
            sender: sender.to_string(),
            sender_name: sender
                .rsplit_once(':')
                .map_or(sender, |(name, _)| name)
                .to_string(),
            sender_avatar_url: None,
            ts,
            content: WindowContent::PollResponse {
                target: "$poll".to_string(),
                answers: answers.iter().map(|id| id.to_string()).collect(),
                labels: Vec::new(),
            },
            relation: None,
            thread_summary: None,
            echo: None,
            shield: None,
        }
    }

    #[test]
    fn poll_votes_aggregate_one_per_user() {
        let window = vec![
            poll_event("$poll", 100),
            vote_event("$v1", "@alice:example.org", 100, &["a0"]),
            vote_event("$v2", "@bob:example.org", 100, &["a1"]),
            // Alice changes her mind: her latest vote wins, not both.
            vote_event("$v3", "@alice:example.org", 200, &["a1"]),
            // A selection naming an unknown answer spoils the ballot.
            vote_event("$v4", "@carol:example.org", 100, &["a9"]),
        ];
        let snapshot = build_snapshot(
            "!general:example.org",
            &window,
            false,
            None,
            Some("@alice:example.org"),
            &BTreeMap::new(),
        );
        // The votes never render; the poll does.
        assert_eq!(snapshot.events.len(), 1);
        let Some(DisplayContent::Poll {
            results,
            total_votes,
            my_answers,
            ended,
            ..
        }) = &snapshot.events[0].content
        else {
            panic!("expected a poll");
        };
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].answer_id, "a0");
        assert_eq!(results[0].votes, 0);
        assert_eq!(results[1].answer_id, "a1");
        assert_eq!(results[1].votes, 2);
        assert_eq!(*total_votes, 2);
        assert_eq!(my_answers, &["a1".to_string()]);
        assert!(!ended);
    }

    #[test]
    fn poll_end_cuts_off_late_votes() {
        let mut end = vote_event("$end", "@bob:example.org", 150, &[]);
        end.content = WindowContent::PollEnd {
            target: "$poll".to_string(),
        };
        let window = vec![
            poll_event("$poll", 100),
            vote_event("$v1", "@alice:example.org", 100, &["a0"]),
            // Just in time counts; a vote after the end does not.
            vote_event("$v2", "@carol:example.org", 150, &["a1"]),
            vote_event("$v3", "@dave:example.org", 200, &["a1"]),
            end,
        ];
        let snapshot = build_snapshot(
            "!general:example.org",
            &window,
            false,
            None,
            None,
            &BTreeMap::new(),
        );
        let Some(DisplayContent::Poll {
            results,
            total_votes,
            ended,
            ..
        }) = &snapshot.events[0].content
        else {
            panic!("expected a poll");
        };
        assert!(ended);
        assert_eq!(results[0].votes, 1);
        assert_eq!(results[1].votes, 1);
        assert_eq!(*total_votes, 2);
    }

    #[test]
    fn a_failed_vote_stays_visible_for_retry() {
        let mut echo = vote_event("txn:abc123", "@alice:example.org", 100, &["a1"]);
        echo.content = WindowContent::PollResponse {
            target: "$poll".to_string(),
            answers: vec!["a1".to_string()],
            labels: vec!["Tacos".to_string()],
        };
        echo.echo = Some(EchoState::Failed {
            error: "network down".to_string(),
        });
        let mut model = TimelineWindow::new("!general:example.org");
        model.events.push(poll_event("$poll", 100));
        model.events.push(echo);
        // The failed echo renders as its own row — the poll's tally
        // ignores it — and the retry path can rebuild the vote.
        let snapshot = model.snapshot(None);
        assert_eq!(snapshot.events.len(), 2);
        assert_eq!(
            snapshot.events[1].send_state,
            Some(SendState::Failed {
                error: "network down".to_string()
            })
        );
        let failed_echo = model.failed_echo("txn:abc123").expect("failed vote echo");
        assert_eq!(
            failed_echo.poll_vote,
            Some(("$poll".to_string(), vec!["a1".to_string()]))
        );
        assert_eq!(failed_echo.msgtype, "m.poll.response");
    }

    // -- Date labels --------------------------------------------------------------------

    #[test]
    fn date_labels_follow_element_web_rules() {
        let today = Local::now().date_naive();
        assert_eq!(date_label_with(today, today), "Today");
        assert_eq!(
            date_label_with(today.checked_sub_days(Days::new(1)).unwrap(), today),
            "Yesterday"
        );
        // Within the week: the weekday name.
        let two_days_ago = today.checked_sub_days(Days::new(2)).unwrap();
        assert_eq!(
            date_label_with(two_days_ago, today),
            two_days_ago.format("%A").to_string()
        );
        // Older than a week: the full date.
        let ten_days_ago = today.checked_sub_days(Days::new(10)).unwrap();
        assert_eq!(
            date_label_with(ten_days_ago, today),
            ten_days_ago.format("%d %B %Y").to_string()
        );
    }

    // -- Fetching against the mock homeserver --------------------------------------------

    /// A joined room with alice (no display name) and bob (display name Bob).
    const ROOM_SYNC: &str = r#"{
        "next_batch": "s1",
        "rooms": {
            "join": {
                "!general:example.org": {
                    "state": {"events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$create", "origin_server_ts": 1000},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@alice:example.org",
                         "content": {"membership": "join"},
                         "event_id": "$ma", "origin_server_ts": 1001},
                        {"type": "m.room.member", "state_key": "@bob:example.org",
                         "sender": "@bob:example.org",
                         "content": {"membership": "join", "displayname": "Bob"},
                         "event_id": "$mb", "origin_server_ts": 1002}
                    ]},
                    "timeline": {"events": [], "limited": false},
                    "unread_notifications": {"highlight_count": 0, "notification_count": 0}
                }
            }
        }
    }"#;

    #[tokio::test]
    async fn fetch_resolves_events_names_and_grouping() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        // Timestamps stay safely in the past: the SDK clamps
        // `origin_server_ts` to "now", which would collapse the ordering
        // of future-dated fixtures.
        let now = now_millis();
        // The server answers newest-first; normalization flips it. Carol's
        // join arrives inside the chunk, not via sync.
        let page = format!(
            r#"{{
                "start": "s1",
                "end": "s0",
                "chunk": [
                    {{"type": "m.room.member", "state_key": "@carol:example.org",
                      "sender": "@carol:example.org",
                      "content": {{"membership": "join", "displayname": "Carol"}},
                      "event_id": "$s1", "origin_server_ts": {}}},
                    {{"type": "m.room.message",
                      "content": {{"msgtype": "m.emote", "body": "waves",
                                   "format": "org.matrix.custom.html",
                                   "formatted_body": "<em>waves</em>"}},
                      "event_id": "$m2", "sender": "@bob:example.org",
                      "origin_server_ts": {}}},
                    {{"type": "m.room.message",
                      "content": {{"msgtype": "m.text", "body": "hello"}},
                      "event_id": "$m1", "sender": "@bob:example.org",
                      "origin_server_ts": {}}}
                ]
            }}"#,
            now - 1000,
            now - 2000,
            now - 3000
        );
        mock.route(MESSAGES_PATH, 200, &page);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();

        let mut window = TimelineWindow::new("!general:example.org");
        window
            .fetch_page(&client, TimelineFetch::latest(PAGE_SIZE))
            .await
            .unwrap();

        let snapshot = window.snapshot(None);
        assert!(!snapshot.has_more_history);
        // Normalized to oldest-first.
        assert_eq!(event_ids(&snapshot), vec!["$m1", "$m2", "$s1"]);
        // The window starts here, so only the first event gets a separator;
        // the label text itself is covered by the pure date-label tests.
        assert!(snapshot.events[0].date_separator.is_some());
        assert!(snapshot.events[1].date_separator.is_none());
        assert!(snapshot.events[2].date_separator.is_none());
        // Synced member names win; the unsynced sender falls back to localpart.
        assert_eq!(snapshot.events[0].sender_name, "Bob");
        assert_eq!(snapshot.events[2].sender_name, "carol");
        // The emote continues bob's run; the state event breaks it.
        assert!(!snapshot.events[1].show_sender);
        assert!(snapshot.events[2].show_sender);
        assert!(matches!(
            snapshot.events[2].content,
            Some(DisplayContent::System { ref summary }) if summary == "Carol joined the room"
        ));
        // The emote carries its HTML rendering.
        assert_eq!(
            snapshot.events[1].content,
            Some(DisplayContent::Message {
                msgtype: "m.emote".to_string(),
                body: "waves".to_string(),
                formatted_body: Some("<em>waves</em>".to_string()),
                format: Some("org.matrix.custom.html".to_string()),
                media: None,
                url_previews: Vec::new(),
            })
        );
        assert_eq!(window.back_token(), Some("s0"));
    }

    #[tokio::test]
    async fn fetch_around_replaces_the_window_with_a_context_page() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        // In the past: the SDK clamps future timestamps to "now".
        let now = now_millis();
        let context_path = "/_matrix/client/v3/rooms/!general:example.org/context/$target";
        mock.route(
            context_path,
            200,
            &json!({
                "start": "ctx_start",
                "end": "ctx_end",
                "event": {
                    "type": "m.room.message",
                    "content": {"msgtype": "m.text", "body": "the target"},
                    "event_id": "$target",
                    "sender": "@bob:example.org",
                    "origin_server_ts": now - 2000,
                },
                "events_before": [
                    {"type": "m.room.message",
                     "content": {"msgtype": "m.text", "body": "newer before"},
                     "event_id": "$before2",
                     "sender": "@bob:example.org",
                     "origin_server_ts": now - 1500},
                    {"type": "m.room.message",
                     "content": {"msgtype": "m.text", "body": "older before"},
                     "event_id": "$before1",
                     "sender": "@alice:example.org",
                     "origin_server_ts": now - 3000},
                ],
                "events_after": [
                    {"type": "m.room.message",
                     "content": {"msgtype": "m.text", "body": "after"},
                     "event_id": "$after1",
                     "sender": "@alice:example.org",
                     "origin_server_ts": now - 1000},
                ],
            })
            .to_string(),
        );
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();

        let mut window = TimelineWindow::new("!general:example.org");
        // The old window's events go with the replaced page.
        window.append_live(message_event("$stale", "bob", now, "stale"), None);
        assert!(window.contains_event("$stale"));

        window.fetch_around(&client, "$target").await.unwrap();

        let snapshot = window.snapshot(None);
        // `events_before` arrives newest-first; the page lands
        // oldest-first with the target in the middle.
        assert_eq!(
            event_ids(&snapshot),
            vec!["$before1", "$before2", "$target", "$after1"]
        );
        assert!(!window.contains_event("$stale"));
        // Pagination re-anchors to the page: back continues from its
        // start, and a start token means older events exist.
        assert_eq!(window.back_token(), Some("ctx_start"));
        assert!(snapshot.has_more_history);

        // An unparseable event ID never reaches the server.
        assert!(matches!(
            window.fetch_around(&client, "not-an-event-id").await,
            Err(TimelineError::InvalidEventId(_))
        ));
    }

    #[tokio::test]
    async fn fetch_latest_replaces_a_context_jumped_window() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        // In the past: the SDK clamps future timestamps to "now".
        let now = now_millis();
        let page = format!(
            r#"{{
                "start": "s1",
                "end": "s0",
                "chunk": [
                    {{"type": "m.room.message",
                      "content": {{"msgtype": "m.text", "body": "live"}},
                      "event_id": "$live1", "sender": "@bob:example.org",
                      "origin_server_ts": {}}}
                ]
            }}"#,
            now - 1000
        );
        mock.route(MESSAGES_PATH, 200, &page);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();

        // The window holds the far end of a context page; the latest
        // page replaces it wholesale, so the window ends at the live
        // edge again.
        let mut window = TimelineWindow::new("!general:example.org");
        window.append_live(message_event("$old", "bob", now - 60_000, "old"), None);

        window.fetch_latest(&client).await.unwrap();
        let snapshot = window.snapshot(None);
        assert_eq!(event_ids(&snapshot), vec!["$live1"]);
        assert_eq!(window.back_token(), Some("s0"));
    }

    #[tokio::test]
    async fn back_pagination_merges_older_events() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        // In the past: the SDK clamps future timestamps to "now".
        let now = now_millis();
        let latest = format!(
            r#"{{
                "start": "s3",
                "end": "t1",
                "chunk": [
                    {{"type": "m.room.message",
                      "content": {{"msgtype": "m.text", "body": "three"}},
                      "event_id": "$m3", "sender": "@alice:example.org",
                      "origin_server_ts": {}}},
                    {{"type": "m.room.message",
                      "content": {{"msgtype": "m.text", "body": "two"}},
                      "event_id": "$m2", "sender": "@bob:example.org",
                      "origin_server_ts": {}}}
                ]
            }}"#,
            now,
            now - 1000
        );
        // No `end`: the start of history.
        let older = format!(
            r#"{{
                "start": "t1",
                "chunk": [
                    {{"type": "m.room.message",
                      "content": {{"msgtype": "m.text", "body": "one"}},
                      "event_id": "$m1", "sender": "@carol:example.org",
                      "origin_server_ts": {}}}
                ]
            }}"#,
            now - 2000
        );
        mock.route_sequence(MESSAGES_PATH, vec![(200, latest), (200, older)]);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();

        let mut window = TimelineWindow::new("!general:example.org");
        window
            .fetch_page(&client, TimelineFetch::latest(PAGE_SIZE))
            .await
            .unwrap();
        assert_eq!(window.back_token(), Some("t1"));

        window
            .fetch_page(&client, TimelineFetch::older_than("t1", PAGE_SIZE))
            .await
            .unwrap();

        let snapshot = window.snapshot(None);
        assert_eq!(event_ids(&snapshot), vec!["$m1", "$m2", "$m3"]);
        // The older page was short: the start of history was reached.
        assert!(!snapshot.has_more_history);
        assert_eq!(window.back_token(), None);
    }

    /// A live plaintext message as sync delivers it, carrying the
    /// transaction ID a sent message has in `unsigned`.
    fn live_message(
        id: &str,
        sender: &str,
        body: &str,
        ts: u64,
        txn: Option<&str>,
    ) -> TimelineEvent {
        let mut unsigned = serde_json::Map::new();
        if let Some(txn) = txn {
            unsigned.insert("transaction_id".to_string(), serde_json::json!(txn));
        }
        let event = serde_json::json!({
            "type": "m.room.message",
            "content": {"msgtype": "m.text", "body": body},
            "event_id": id,
            "sender": sender,
            "origin_server_ts": ts,
            "unsigned": unsigned,
        });
        TimelineEvent::from_plaintext(
            ruma::serde::Raw::from_json_string(event.to_string()).expect("event JSON parses"),
        )
    }

    /// A live plaintext message with extra `content` and `unsigned` keys —
    /// thread relations and bundled thread aggregations ride those.
    fn live_event(
        id: &str,
        sender: &str,
        body: &str,
        ts: u64,
        relates_to: Option<serde_json::Value>,
        unsigned: Option<serde_json::Value>,
    ) -> TimelineEvent {
        let mut event = json!({
            "type": "m.room.message",
            "content": {"msgtype": "m.text", "body": body},
            "event_id": id,
            "sender": sender,
            "origin_server_ts": ts,
        });
        if let Some(relates_to) = relates_to {
            event["content"]["m.relates_to"] = relates_to;
        }
        if let Some(unsigned) = unsigned {
            event["unsigned"] = unsigned;
        }
        TimelineEvent::from_plaintext(
            ruma::serde::Raw::from_json_string(event.to_string()).expect("event JSON parses"),
        )
    }

    #[tokio::test]
    async fn absorb_live_replaces_echoes_and_resolves_names() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();
        let room = client
            .get_room(&RoomId::parse("!general:example.org").unwrap())
            .unwrap();

        let now = now_millis();
        let txn = "abc123";
        let mut window = TimelineWindow::new("!general:example.org");
        // The echo send_text leaves behind: Sending, under txn:<id>.
        window.append_live(
            WindowEvent {
                event_id: echo_id(txn),
                sender: "@alice:example.org".to_string(),
                sender_name: "alice".to_string(),
                sender_avatar_url: None,
                ts: now - 200,
                content: WindowContent::Message {
                    msgtype: "m.text".to_string(),
                    body: "hello".to_string(),
                    formatted_body: None,
                    format: None,
                    media: None,
                    url_previews: Vec::new(),
                },
                relation: None,
                thread_summary: None,
                echo: Some(EchoState::Sending),
                shield: None,
            },
            None,
        );

        // Bob's message arrives while the echo waits; the echo keeps its
        // place at the end.
        window
            .absorb_live(
                &room,
                &[live_message(
                    "$m1",
                    "@bob:example.org",
                    "hi",
                    now - 100,
                    None,
                )],
            )
            .await;
        assert_eq!(
            event_ids(&window.snapshot(None)),
            vec![echo_id(txn), "$m1".to_string()]
        );

        // The server's copy of alice's message replaces her echo — its
        // timestamp stays where the echo sat, so ordering holds.
        window
            .absorb_live(
                &room,
                &[live_message(
                    "$m2",
                    "@alice:example.org",
                    "hello",
                    now - 190,
                    Some(txn),
                )],
            )
            .await;
        // A repeat delivery changes nothing.
        window
            .absorb_live(
                &room,
                &[live_message(
                    "$m2",
                    "@alice:example.org",
                    "hello",
                    now - 190,
                    Some(txn),
                )],
            )
            .await;

        let snapshot = window.snapshot(None);
        assert_eq!(event_ids(&snapshot), vec!["$m2", "$m1"]);
        assert!(
            snapshot
                .events
                .iter()
                .all(|event| event.send_state.is_none())
        );
        // Synced member names resolve for live events.
        assert_eq!(snapshot.events[0].sender_name, "alice");
        assert_eq!(snapshot.events[1].sender_name, "Bob");

        // The transaction ID is only carried by messages that sent one.
        assert_eq!(
            transaction_id_of(&live_message("$x", "@bob:example.org", "x", now, Some(txn))),
            Some(txn.to_string())
        );
        assert_eq!(
            transaction_id_of(&live_message("$y", "@bob:example.org", "y", now, None)),
            None
        );
    }

    #[tokio::test]
    async fn absorb_live_bumps_the_root_summary() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();
        let room = client
            .get_room(&RoomId::parse("!general:example.org").unwrap())
            .unwrap();

        let mut window = TimelineWindow::new("!general:example.org");
        window.set_own_user("@alice:example.org".parse().expect("user id parses"));
        let now = now_millis();
        // The root, fetched with the server's aggregation bundled.
        let mut root = message_event("$root", "bob", now - 3000, "the root");
        root.thread_summary = Some(ThreadSummary {
            reply_count: 2,
            participated: false,
            latest_event_id: None,
            latest_body: None,
        });
        window.append_live(root, None);

        // Bob's reply arrives: the count ticks up and the latest message
        // becomes the reply — bob is not the signed-in user, so
        // participation stays false.
        window
            .absorb_live(
                &room,
                &[live_event(
                    "$r1",
                    "@bob:example.org",
                    "first reply",
                    now - 2000,
                    Some(json!({
                        "rel_type": "m.thread",
                        "event_id": "$root",
                        "m.in_reply_to": {"event_id": "$root"},
                        "is_falling_back": true,
                    })),
                    None,
                )],
            )
            .await;

        // Alice replies too: her participation flips the flag.
        let alice_reply = || {
            live_event(
                "$r2",
                "@alice:example.org",
                "my reply",
                now - 1000,
                Some(json!({
                    "rel_type": "m.thread",
                    "event_id": "$root",
                    "m.in_reply_to": {"event_id": "$r1"},
                })),
                None,
            )
        };
        window.absorb_live(&room, &[alice_reply()]).await;

        // A repeat delivery changes nothing.
        window.absorb_live(&room, &[alice_reply()]).await;

        let snapshot = window.snapshot(None);
        let summary = snapshot.events[0]
            .thread_summary
            .as_ref()
            .expect("root summary");
        assert_eq!(summary.reply_count, 4);
        assert!(summary.participated);
        assert_eq!(summary.latest_event_id.as_deref(), Some("$r2"));
        assert_eq!(summary.latest_body.as_deref(), Some("my reply"));
    }

    // -- Threads: the thread window ------------------------------------------------

    /// A thread's root event, as the server hands it back from `/event`.
    fn root_event_json(root_id: &str, ts: u64) -> String {
        json!({
            "type": "m.room.message",
            "content": {"msgtype": "m.text", "body": "the root"},
            "event_id": root_id,
            "sender": "@bob:example.org",
            "origin_server_ts": ts,
        })
        .to_string()
    }

    /// One thread reply, as `/relations` carries it.
    fn thread_reply_json(
        id: &str,
        root_id: &str,
        sender: &str,
        body: &str,
        ts: u64,
    ) -> serde_json::Value {
        json!({
            "type": "m.room.message",
            "content": {"msgtype": "m.text", "body": body, "m.relates_to": {
                "rel_type": "m.thread",
                "event_id": root_id,
                "m.in_reply_to": {"event_id": root_id},
                "is_falling_back": true,
            }},
            "event_id": id,
            "sender": sender,
            "origin_server_ts": ts,
        })
    }

    fn thread_ids(snapshot: &ThreadSnapshot) -> Vec<String> {
        snapshot
            .events
            .iter()
            .map(|event| event.event_id.clone())
            .collect()
    }

    #[tokio::test]
    async fn thread_window_seeds_root_and_loads_replies() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();

        let now = now_millis();
        let root_id = "$threadroot";
        let event_path = format!("/_matrix/client/v3/rooms/!general:example.org/event/{root_id}");
        let relations_path =
            format!("/_matrix/client/v1/rooms/!general:example.org/relations/{root_id}");
        mock.route(&event_path, 200, &root_event_json(root_id, now - 3000));
        // The server answers newest-first; the window normalizes.
        mock.route(
            &relations_path,
            200,
            &json!({"chunk": [
                thread_reply_json("$reply2", root_id, "@alice:example.org", "second reply", now - 1000),
                thread_reply_json("$reply1", root_id, "@bob:example.org", "first reply", now - 2000),
            ]})
            .to_string(),
        );

        let mut window = ThreadWindow::new(
            "!general:example.org",
            ruma::EventId::parse(root_id).unwrap(),
        );
        window.set_own_user("@alice:example.org".parse().expect("user id parses"));
        window.fetch_initial(&client).await.expect("thread loads");

        let snapshot = window.snapshot();
        assert_eq!(snapshot.root_event_id, root_id);
        assert!(!snapshot.has_more_history);
        // The root pins the top; the replies follow, oldest first.
        assert_eq!(thread_ids(&snapshot), vec![root_id, "$reply1", "$reply2"]);
        assert_eq!(snapshot.events[0].sender_name, "Bob");
    }

    #[tokio::test]
    async fn thread_window_paginates_older_replies() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();

        let now = now_millis();
        let root_id = "$threadroot";
        let event_path = format!("/_matrix/client/v3/rooms/!general:example.org/event/{root_id}");
        let relations_path =
            format!("/_matrix/client/v1/rooms/!general:example.org/relations/{root_id}");
        mock.route(&event_path, 200, &root_event_json(root_id, now - 3000));
        // The first page carries a token: older replies exist.
        mock.route_sequence(
            &relations_path,
            vec![
                (
                    200,
                    json!({"chunk": [
                        thread_reply_json("$reply2", root_id, "@alice:example.org", "second reply", now - 1000),
                    ], "next_batch": "tok1"})
                        .to_string(),
                ),
                (
                    200,
                    json!({"chunk": [
                        thread_reply_json("$reply1", root_id, "@bob:example.org", "first reply", now - 2000),
                    ], "next_batch": null})
                        .to_string(),
                ),
            ],
        );

        let mut window = ThreadWindow::new(
            "!general:example.org",
            ruma::EventId::parse(root_id).unwrap(),
        );
        window.fetch_initial(&client).await.expect("thread loads");
        let snapshot = window.snapshot();
        assert!(snapshot.has_more_history);
        assert_eq!(thread_ids(&snapshot), vec![root_id, "$reply2"]);

        window
            .fetch_older(&client)
            .await
            .expect("older replies load");
        let snapshot = window.snapshot();
        assert!(!snapshot.has_more_history);
        // The older page merged in front of the loaded replies; the root
        // stayed pinned at the top.
        assert_eq!(thread_ids(&snapshot), vec![root_id, "$reply1", "$reply2"]);
    }

    #[tokio::test]
    async fn thread_window_absorbs_live_replies() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();
        let room = client
            .get_room(&RoomId::parse("!general:example.org").unwrap())
            .unwrap();

        let now = now_millis();
        let root_id = "$threadroot";
        let mut window = ThreadWindow::new(
            "!general:example.org",
            ruma::EventId::parse(root_id).unwrap(),
        );
        // The window holds replies only; the root arrives with a fetch.
        window
            .events
            .push(message_event("$reply1", "bob", now - 2000, "first reply"));

        // A reply to this thread joins the window…
        window
            .absorb_live(
                &room,
                &[live_event(
                    "$reply2",
                    "@alice:example.org",
                    "second reply",
                    now - 1000,
                    Some(json!({
                        "rel_type": "m.thread",
                        "event_id": root_id,
                        "m.in_reply_to": {"event_id": root_id},
                        "is_falling_back": true,
                    })),
                    None,
                )],
            )
            .await;
        let snapshot = window.snapshot();
        assert_eq!(thread_ids(&snapshot), vec!["$reply1", "$reply2"]);

        // …while a reply to another thread stays out, and a repeat
        // delivery changes nothing.
        window
            .absorb_live(
                &room,
                &[live_event(
                    "$elsewhere",
                    "@bob:example.org",
                    "another thread",
                    now - 500,
                    Some(json!({"rel_type": "m.thread", "event_id": "$otherroot"})),
                    None,
                )],
            )
            .await;
        window
            .absorb_live(
                &room,
                &[live_event(
                    "$reply2",
                    "@alice:example.org",
                    "second reply",
                    now - 1000,
                    Some(json!({"rel_type": "m.thread", "event_id": root_id})),
                    None,
                )],
            )
            .await;
        let snapshot = window.snapshot();
        assert_eq!(thread_ids(&snapshot), vec!["$reply1", "$reply2"]);
    }

    #[tokio::test]
    async fn thread_window_echo_replaced_by_the_server_copy() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();
        let room = client
            .get_room(&RoomId::parse("!general:example.org").unwrap())
            .unwrap();

        let now = now_millis();
        let root_id = "$threadroot";
        let mut window = ThreadWindow::new(
            "!general:example.org",
            ruma::EventId::parse(root_id).unwrap(),
        );
        // The echo of a sent message renders like the real event…
        let mut echo = message_event(&echo_id("abc123"), "alice", now - 2000, "thread message");
        echo.relation = Some(WindowRelation::Thread {
            root: root_id.to_string(),
            reply_to: Some(root_id.to_string()),
        });
        echo.echo = Some(EchoState::Sending);
        window.insert_echo(echo);
        assert_eq!(thread_ids(&window.snapshot()), vec![echo_id("abc123")]);

        // …and the server's copy — same transaction ID — replaces it,
        // so the panel shows one message, not two.
        window
            .absorb_live(
                &room,
                &[live_event(
                    "$sent",
                    "@alice:example.org",
                    "thread message",
                    now - 1000,
                    Some(json!({
                        "rel_type": "m.thread",
                        "event_id": root_id,
                        "m.in_reply_to": {"event_id": root_id},
                        "is_falling_back": true,
                    })),
                    Some(json!({"transaction_id": "abc123"})),
                )],
            )
            .await;
        assert_eq!(thread_ids(&window.snapshot()), vec!["$sent"]);
    }

    #[test]
    fn thread_fallback_skips_echoes() {
        let mut window = ThreadWindow::new(
            "!general:example.org",
            ruma::EventId::parse("$root").unwrap(),
        );
        // With no replies, the root is the fallback.
        assert_eq!(window.fallback_event_id(), "$root");

        let noon = day_noon_ms(0);
        window
            .events
            .push(message_event("$reply1", "bob", noon - 2000, "first"));
        window
            .events
            .push(message_event("$reply2", "bob", noon - 1000, "second"));
        // The thread's latest real event is the fallback…
        assert_eq!(window.fallback_event_id(), "$reply2");
        // …and an echo under construction never is: its transaction ID
        // is not an event ID the server accepts.
        let mut echo = message_event(&echo_id("abc123"), "alice", noon, "pending");
        echo.echo = Some(EchoState::Sending);
        window.insert_echo(echo);
        assert_eq!(window.fallback_event_id(), "$reply2");
    }

    #[tokio::test]
    async fn thread_window_renders_replies_alone_without_its_root() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();

        let now = now_millis();
        let root_id = "$threadroot";
        let event_path = format!("/_matrix/client/v3/rooms/!general:example.org/event/{root_id}");
        let relations_path =
            format!("/_matrix/client/v1/rooms/!general:example.org/relations/{root_id}");
        // The server will not hand the root back — redacted out of the
        // window, or gone.
        mock.route(
            &event_path,
            404,
            &json!({"errcode": "M_NOT_FOUND", "error": "not found"}).to_string(),
        );
        mock.route(
            &relations_path,
            200,
            &json!({"chunk": [
                thread_reply_json("$reply1", root_id, "@bob:example.org", "first reply", now - 2000),
            ]})
            .to_string(),
        );

        let mut window = ThreadWindow::new(
            "!general:example.org",
            ruma::EventId::parse(root_id).unwrap(),
        );
        window.fetch_initial(&client).await.expect("thread loads");

        // The thread renders its replies alone.
        let snapshot = window.snapshot();
        assert_eq!(thread_ids(&snapshot), vec!["$reply1"]);
    }

    // -- Threads: the thread list --------------------------------------------------

    /// A thread root with its bundled summary, as `/threads` carries it.
    fn thread_root_json(
        id: &str,
        sender: &str,
        body: &str,
        ts: u64,
        count: u64,
        latest_body: &str,
    ) -> serde_json::Value {
        json!({
            "type": "m.room.message",
            "content": {"msgtype": "m.text", "body": body},
            "event_id": id,
            "sender": sender,
            "origin_server_ts": ts,
            "unsigned": {"m.relations": {"m.thread": {
                "count": count,
                "current_user_participated": false,
                "latest_event": {
                    "type": "m.room.message",
                    "event_id": "$latest",
                    "sender": sender,
                    "origin_server_ts": ts,
                    "content": {"msgtype": "m.text", "body": latest_body},
                },
            }}},
        })
    }

    fn list_root_ids(snapshot: &ThreadListSnapshot) -> Vec<String> {
        snapshot
            .events
            .iter()
            .map(|event| event.event_id.clone())
            .collect()
    }

    #[tokio::test]
    async fn thread_list_fetches_roots_with_their_summaries() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();

        let now = now_millis();
        let threads_path = "/_matrix/client/v1/rooms/!general:example.org/threads";
        // The server orders by most recent activity; the list keeps it.
        mock.route(
            threads_path,
            200,
            &json!({"chunk": [
                thread_root_json("$root2", "@bob:example.org", "second root", now - 1000, 3, "latest reply"),
                thread_root_json("$root1", "@alice:example.org", "first root", now - 5000, 1, "a reply"),
            ]})
            .to_string(),
        );

        let mut window = ThreadListWindow::new("!general:example.org", ThreadFilter::All);
        window.fetch_initial(&client).await.expect("list loads");

        let snapshot = window.snapshot();
        assert_eq!(snapshot.room_id, "!general:example.org");
        assert!(!snapshot.has_more_history);
        assert_eq!(list_root_ids(&snapshot), vec!["$root2", "$root1"]);
        let summary = snapshot.events[0]
            .thread_summary
            .as_ref()
            .expect("root summary");
        assert_eq!(summary.reply_count, 3);
        assert_eq!(summary.latest_body.as_deref(), Some("latest reply"));
    }

    #[tokio::test]
    async fn thread_list_paginates_older_threads() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();

        let now = now_millis();
        let threads_path = "/_matrix/client/v1/rooms/!general:example.org/threads";
        // The first page carries a token: older-activity threads exist.
        mock.route_sequence(
            threads_path,
            vec![
                (
                    200,
                    json!({"chunk": [
                        thread_root_json("$root2", "@bob:example.org", "second root", now - 1000, 2, "a reply"),
                    ], "next_batch": "tok1"})
                        .to_string(),
                ),
                (
                    200,
                    json!({"chunk": [
                        thread_root_json("$root1", "@alice:example.org", "first root", now - 5000, 1, "a reply"),
                    ], "next_batch": null})
                        .to_string(),
                ),
            ],
        );

        let mut window = ThreadListWindow::new("!general:example.org", ThreadFilter::Participated);
        window.fetch_initial(&client).await.expect("list loads");
        let snapshot = window.snapshot();
        assert!(snapshot.has_more_history);
        assert_eq!(list_root_ids(&snapshot), vec!["$root2"]);

        window
            .fetch_older(&client)
            .await
            .expect("older threads load");
        let snapshot = window.snapshot();
        assert!(!snapshot.has_more_history);
        // The older page appended after the loaded roots: the list's
        // order is the server's, newest activity first.
        assert_eq!(list_root_ids(&snapshot), vec!["$root2", "$root1"]);
    }
}

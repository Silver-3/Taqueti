//! Sending: outgoing messages, edits, reactions, typing notices and
//! receipts.
//!
//! Message sends go through a local echo: the shell's [`TimelineWindow`]
//! gets the message under the ID `txn:<transaction id>` before the
//! request goes out, and the echo moves to `Sent` or `Failed` when the
//! request completes. The server's copy arrives through sync carrying the
//! same transaction ID and replaces the echo (see
//! [`TimelineWindow::append_live`]).

use matrix_sdk::{Room, room::Receipts, room::edit::EditedContent};
use ruma::{
    EventId, OwnedMxcUri, OwnedTransactionId, TransactionId, UInt, UserId,
    api::client::receipt::create_receipt::v3::ReceiptType,
    assign,
    events::{
        AnyMessageLikeEventContent,
        fully_read::FullyReadEventContent,
        poll::{
            start::PollKind,
            unstable_response::UnstablePollResponseEventContent,
            unstable_start::{
                NewUnstablePollStartEventContent, UnstablePollAnswer, UnstablePollAnswers,
                UnstablePollStartContentBlock, UnstablePollStartEventContent,
            },
        },
        reaction::ReactionEventContent,
        receipt::ReceiptThread,
        relation::{Annotation, Thread},
        room::{
            ImageInfo, MediaSource,
            message::{
                AddMentions, AudioInfo, AudioMessageEventContent, EmoteMessageEventContent,
                FileInfo, FileMessageEventContent, ForwardThread, ImageMessageEventContent,
                MessageType, ReplyMetadata, ReplyWithinThread, RoomMessageEventContent,
                RoomMessageEventContentWithoutRelation, VideoInfo, VideoMessageEventContent,
            },
        },
        sticker::{StickerEventContent, StickerMediaSource},
    },
};
use tokio::sync::mpsc;

use crate::markdown::MessageContent;
use crate::stickers::{Sticker, dimensions};
use crate::timeline::{
    EchoState, FailedEcho, MediaInfo, PollAnswer, ThreadWindow, TimelineWindow, WindowContent,
    WindowEvent, WindowMedia, WindowRelation, echo_id, now_millis,
};

#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error(transparent)]
    Sdk(#[from] matrix_sdk::Error),
    #[error(transparent)]
    Edit(#[from] matrix_sdk::room::edit::EditError),
    #[error("invalid event ID: {0}")]
    InvalidEventId(String),
    #[error("invalid poll: {0}")]
    InvalidPoll(String),
    #[error("{0} is not a failed send")]
    UnknownEcho(String),
    #[error("the failed echo's media carries no file")]
    MissingMedia,
}

/// A file the user picked for upload: its name and bytes. The name's
/// extension picks the mimetype, and the mimetype the message's
/// msgtype — an unknown type is a plain file.
#[derive(Debug, Clone)]
pub struct MediaFile {
    pub filename: String,
    pub data: Vec<u8>,
}

/// One upload's byte progress, for the UI's upload row.
#[derive(Debug, Clone)]
pub struct UploadProgress {
    pub filename: String,
    pub received: usize,
    pub total: usize,
}

/// What a completed message send produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendReceipt {
    /// The transaction ID; the echo lives under `txn:<this>` until the
    /// server's sync copy replaces it.
    pub txn_id: String,
    /// The event ID the server assigned.
    pub event_id: String,
}

/// The event a message replies to. The composer knows both fields from
/// the timeline it is replying in.
#[derive(Debug, Clone, Copy)]
pub struct ReplyTarget<'a> {
    pub event_id: &'a str,
    pub sender: &'a str,
}

/// The thread a message composes into: the thread's root event, and the
/// event the message falls back to. Element's thread composer sends
/// plain messages with the thread's latest event as the fallback, so
/// unthreaded clients can show them in context.
#[derive(Debug, Clone, Copy)]
pub struct ThreadSend<'a> {
    pub root: &'a str,
    pub fallback: &'a str,
}

/// Send composer text as a message, optionally as a reply.
///
/// Puts the local echo into the window first, then sends; the echo ends
/// up `Sent` or `Failed { error }` once the request completes.
pub async fn send_text(
    window: &mut TimelineWindow,
    room: &Room,
    text: &str,
    reply_to: Option<ReplyTarget<'_>>,
) -> Result<SendReceipt, SendError> {
    let txn_id = TransactionId::new();
    let txn_str = txn_id.to_string();
    let (emote, text) = strip_command_prefix(text);
    let markdown = MessageContent::from_markdown(text);
    let content = build_message_content(&markdown, emote, reply_to)?;

    insert_echo(window, room, &txn_str, &markdown, emote, reply_to).await;

    match room.send(content).with_transaction_id(txn_id).await {
        Ok(result) => {
            window.set_echo_state(&txn_str, EchoState::Sent);
            Ok(SendReceipt {
                txn_id: txn_str,
                event_id: result.response.event_id.to_string(),
            })
        }
        Err(error) => {
            window.set_echo_state(
                &txn_str,
                EchoState::Failed {
                    error: error.to_string(),
                },
            );
            Err(SendError::Sdk(error))
        }
    }
}

/// Send composer text into a thread: the echo lands in the thread
/// window first — the panel shows it at once — and in the room window,
/// where the main timeline shows it where the server's copy will land.
/// The echo ends up `Sent` or `Failed { error }` once the request
/// completes, in both windows.
pub async fn send_thread_text(
    thread_window: &mut ThreadWindow,
    room_window: &mut TimelineWindow,
    room: &Room,
    text: &str,
    thread: ThreadSend<'_>,
) -> Result<SendReceipt, SendError> {
    let txn_id = TransactionId::new();
    let txn_str = txn_id.to_string();
    let (emote, text) = strip_command_prefix(text);
    let markdown = MessageContent::from_markdown(text);
    let own_user = room.own_user_id();
    let content = build_thread_content(&markdown, emote, own_user, &thread)?;

    insert_thread_echo(
        thread_window,
        room_window,
        room,
        &txn_str,
        &markdown,
        emote,
        &thread,
    )
    .await;

    match room.send(content).with_transaction_id(txn_id).await {
        Ok(result) => {
            thread_window.set_echo_state(&txn_str, EchoState::Sent);
            room_window.set_echo_state(&txn_str, EchoState::Sent);
            Ok(SendReceipt {
                txn_id: txn_str,
                event_id: result.response.event_id.to_string(),
            })
        }
        Err(error) => {
            let failed = EchoState::Failed {
                error: error.to_string(),
            };
            thread_window.set_echo_state(&txn_str, failed.clone());
            room_window.set_echo_state(&txn_str, failed);
            Err(SendError::Sdk(error))
        }
    }
}

/// Retry a failed send under its original transaction ID: the server's
/// confirmation arrives with the same ID and replaces the echo, so the
/// timeline shows one message, not two.
pub async fn retry_send(
    window: &mut TimelineWindow,
    thread_window: Option<&mut ThreadWindow>,
    room: &Room,
    echo_event_id: &str,
) -> Result<SendReceipt, SendError> {
    let failed = window
        .failed_echo(echo_event_id)
        .ok_or_else(|| SendError::UnknownEcho(echo_event_id.to_string()))?;
    // A thread echo re-sends into its thread: the thread relation
    // carries over, and the echo in the open thread window — when the
    // thread is still open — follows the send.
    if let Some((root, fallback)) = &failed.thread {
        let thread = ThreadSend {
            root,
            fallback: fallback.as_deref().unwrap_or(root.as_str()),
        };
        return retry_thread_send(window, thread_window, room, &failed, &thread).await;
    }
    let reply_to = failed
        .reply
        .as_ref()
        .map(|(event_id, sender)| ReplyTarget { event_id, sender });
    // A sticker echo re-sends its stored source; an emote's body
    // carries no prefix and markdown re-renders it; a media echo
    // re-sends its uploaded attachment — the upload is not repeated.
    // Plain text re-renders through the markdown path rather than
    // reuse the stored HTML. Poll echoes re-send their stored poll or
    // vote.
    let content: AnyMessageLikeEventContent = if let Some((question, answers)) = &failed.poll_start
    {
        let poll_answers: Vec<UnstablePollAnswer> = answers
            .iter()
            .map(|(id, text)| UnstablePollAnswer::new(id.clone(), text.clone()))
            .collect();
        build_poll_start(question, &poll_answers)?.into()
    } else if let Some((target, ids)) = &failed.poll_vote {
        UnstablePollResponseEventContent::new(ids.clone(), parse_event_id(target)?).into()
    } else {
        match (failed.msgtype.as_str(), failed.media.as_ref()) {
            ("m.sticker", Some(media)) => {
                let source = media.source.as_ref().ok_or(SendError::MissingMedia)?;
                StickerEventContent::with_source(
                    failed.body.clone(),
                    sticker_info(&media.info),
                    StickerMediaSource::from(source.clone()),
                )
                .into()
            }
            ("m.emote", _) => {
                let markdown = MessageContent::from_markdown(&failed.body);
                build_message_content(&markdown, true, reply_to)?.into()
            }
            (_, Some(media)) => {
                let source = media.source.as_ref().ok_or(SendError::MissingMedia)?;
                let mimetype = media
                    .info
                    .mimetype
                    .clone()
                    .unwrap_or_else(|| "application/octet-stream".to_string());
                apply_reply(
                    RoomMessageEventContent::new(media_content(
                        &failed.msgtype,
                        &failed.body,
                        &mimetype,
                        media.info.size,
                        source,
                    )),
                    reply_to,
                )?
                .into()
            }
            _ => {
                let markdown = MessageContent::from_markdown(&failed.body);
                build_message_content(&markdown, false, reply_to)?.into()
            }
        }
    };
    let txn_id: OwnedTransactionId = failed.txn_id.as_str().into();

    window.set_echo_state(&failed.txn_id, EchoState::Sending);
    match room.send(content).with_transaction_id(txn_id).await {
        Ok(result) => {
            window.set_echo_state(&failed.txn_id, EchoState::Sent);
            Ok(SendReceipt {
                txn_id: failed.txn_id,
                event_id: result.response.event_id.to_string(),
            })
        }
        Err(error) => {
            window.set_echo_state(
                &failed.txn_id,
                EchoState::Failed {
                    error: error.to_string(),
                },
            );
            Err(SendError::Sdk(error))
        }
    }
}

/// Re-send a failed thread message under its original transaction ID:
/// the thread relation carries over, and the echo — in the room window,
/// and in the open thread window when the thread is still open — moves
/// back through `Sending` to its outcome.
async fn retry_thread_send(
    room_window: &mut TimelineWindow,
    mut thread_window: Option<&mut ThreadWindow>,
    room: &Room,
    failed: &FailedEcho,
    thread: &ThreadSend<'_>,
) -> Result<SendReceipt, SendError> {
    // Thread echoes are composer text: an emote's body carries no
    // prefix and markdown re-renders it.
    let own_user = room.own_user_id();
    let emote = failed.msgtype == "m.emote";
    let markdown = MessageContent::from_markdown(&failed.body);
    let content = build_thread_content(&markdown, emote, own_user, thread)?;
    let txn_id: OwnedTransactionId = failed.txn_id.as_str().into();

    let mut set_states = |state: EchoState| {
        room_window.set_echo_state(&failed.txn_id, state.clone());
        if let Some(window) = &mut thread_window {
            window.set_echo_state(&failed.txn_id, state);
        }
    };
    set_states(EchoState::Sending);
    match room.send(content).with_transaction_id(txn_id).await {
        Ok(result) => {
            set_states(EchoState::Sent);
            Ok(SendReceipt {
                txn_id: failed.txn_id.clone(),
                event_id: result.response.event_id.to_string(),
            })
        }
        Err(error) => {
            set_states(EchoState::Failed {
                error: error.to_string(),
            });
            Err(SendError::Sdk(error))
        }
    }
}

/// The event content for composer text: an emote or a text message,
/// plain or HTML depending on whether markdown changed anything.
fn base_message_content(markdown: &MessageContent, emote: bool) -> RoomMessageEventContent {
    if emote {
        let emote = match markdown.formatted_body.as_deref() {
            Some(html) => EmoteMessageEventContent::html(&markdown.body, html),
            None => EmoteMessageEventContent::plain(&markdown.body),
        };
        RoomMessageEventContent::new(MessageType::Emote(emote))
    } else {
        match markdown.formatted_body.as_deref() {
            Some(html) => RoomMessageEventContent::text_html(&markdown.body, html),
            None => RoomMessageEventContent::text_plain(&markdown.body),
        }
    }
}

/// The event content for composer text, plus the reply relation when
/// replying.
fn build_message_content(
    markdown: &MessageContent,
    emote: bool,
    reply_to: Option<ReplyTarget<'_>>,
) -> Result<RoomMessageEventContent, SendError> {
    apply_reply(base_message_content(markdown, emote), reply_to)
}

/// The event content for a message composed into a thread: element's
/// thread-composer shape — a plain new message in the thread carries the
/// thread relation with `is_falling_back` set and the thread's latest
/// event as the fallback, so unthreaded clients can show the message in
/// context. The relation carries no mention, as element's does.
fn build_thread_content(
    markdown: &MessageContent,
    emote: bool,
    own_user: &UserId,
    thread: &ThreadSend<'_>,
) -> Result<RoomMessageEventContent, SendError> {
    let content = base_message_content(markdown, emote);
    let root = parse_event_id(thread.root)?;
    let fallback = parse_event_id(thread.fallback)?;
    // The metadata's thread points at the root; its event is the reply
    // fallback unthreaded clients see.
    let thread_relation = Thread::without_fallback(root);
    let metadata = ReplyMetadata::new(&fallback, own_user, Some(&thread_relation));
    Ok(content.make_for_thread(metadata, ReplyWithinThread::No, AddMentions::No))
}

/// Split the composer's command prefixes off the text, as element does:
/// a leading `/me ` plus an argument turns the rest into an emote (a
/// bare `/me ` is ordinary text, as element's editor treats it), and a
/// leading `//` escapes one slash so the text keeps it. The checks run
/// in this order, so `/me //hi` is an emote whose body is `/hi`.
fn strip_command_prefix(text: &str) -> (bool, &str) {
    let (emote, text) = match text.strip_prefix("/me ") {
        Some(rest) if !rest.is_empty() => (true, rest),
        _ => (false, text),
    };
    // One slash stays: `//word` displays as `/word`.
    let text = if text.starts_with("//") {
        &text[1..]
    } else {
        text
    };
    (emote, text)
}

/// Attach the reply relation to a message's content, when replying.
fn apply_reply(
    content: RoomMessageEventContent,
    reply_to: Option<ReplyTarget<'_>>,
) -> Result<RoomMessageEventContent, SendError> {
    let Some(target) = reply_to else {
        return Ok(content);
    };
    let event_id = parse_event_id(target.event_id)?;
    let sender = UserId::parse(target.sender)
        .map_err(|error| SendError::InvalidEventId(error.to_string()))?;
    // A room-timeline reply does not forward the target's thread
    // relation — thread messages compose from the thread panel's
    // composer instead; the reply relation carries no mention, as in
    // element.
    Ok(content.make_reply_to(
        ReplyMetadata::new(&event_id, &sender, None),
        ForwardThread::No,
        AddMentions::No,
    ))
}

/// Send a picked file as a media message: upload it, echo it into the
/// window, and send. The echo carries the uploaded file's source and
/// info, so the timeline renders it like the server's copy will. Byte
/// progress goes to `progress` as the upload leaves, until the send
/// ends.
pub async fn send_media(
    window: &mut TimelineWindow,
    room: &Room,
    file: MediaFile,
    reply_to: Option<ReplyTarget<'_>>,
    progress: Option<mpsc::UnboundedSender<UploadProgress>>,
) -> Result<SendReceipt, SendError> {
    let mimetype = mime_guess::from_path(&file.filename).first_or_octet_stream();
    let msgtype = msgtype_for_mimetype(&mimetype);
    let size = file.data.len();
    let client = room.client();

    // Encrypted rooms upload an AES-CTR encrypted copy, as element
    // does; the room's encryption state picks the path.
    let source = if room.latest_encryption_state().await?.is_encrypted() {
        let mut cursor = std::io::Cursor::new(file.data.as_slice());
        let mut upload = client.upload_encrypted_file(&mut cursor);
        let pump = progress.map(|tx| {
            spawn_progress_pump(
                upload.subscribe_to_send_progress(),
                tx,
                file.filename.clone(),
            )
        });
        let encrypted = upload.await?;
        if let Some(pump) = pump {
            pump.abort();
        }
        MediaSource::Encrypted(Box::new(encrypted))
    } else {
        let mut upload = client.media().upload(&mimetype, file.data, None);
        let pump = progress.map(|tx| {
            spawn_progress_pump(
                upload.subscribe_to_send_progress(),
                tx,
                file.filename.clone(),
            )
        });
        let response = upload.await?;
        if let Some(pump) = pump {
            pump.abort();
        }
        MediaSource::Plain(response.content_uri)
    };

    let txn_id = TransactionId::new();
    let txn_str = txn_id.to_string();
    let mimetype = mimetype.essence_str().to_string();
    let content = apply_reply(
        RoomMessageEventContent::new(media_content(
            msgtype,
            &file.filename,
            &mimetype,
            Some(size as u64),
            &source,
        )),
        reply_to,
    )?;

    insert_media_echo(
        window,
        room,
        &txn_str,
        msgtype,
        &file.filename,
        size,
        &mimetype,
        &source,
        reply_to,
    )
    .await;

    match room.send(content).with_transaction_id(txn_id).await {
        Ok(result) => {
            window.set_echo_state(&txn_str, EchoState::Sent);
            Ok(SendReceipt {
                txn_id: txn_str,
                event_id: result.response.event_id.to_string(),
            })
        }
        Err(error) => {
            window.set_echo_state(
                &txn_str,
                EchoState::Failed {
                    error: error.to_string(),
                },
            );
            Err(SendError::Sdk(error))
        }
    }
}

/// The outcome of a sticker send: the receipt, plus the mxc URI when a
/// fresh plaintext upload produced one — the shell caches it so the
/// sticker uploads once per session.
#[derive(Debug)]
pub struct StickerReceipt {
    pub receipt: SendReceipt,
    pub uploaded_mxc: Option<OwnedMxcUri>,
}

/// Send a bundled sticker: upload it unless the shell already holds its
/// mxc, echo it into the window, and send under a transaction ID.
///
/// The upload stays plaintext in every room. Element's sticker path
/// never media-encrypts, and element's encrypted-media gate demotes an
/// encrypted SVG without a thumbnail to a file tile — plaintext is
/// both the parity choice and the one that renders. The shell's cache
/// holds the uploaded URI, so a sticker uploads once per session in
/// any room.
pub async fn send_sticker(
    window: &mut TimelineWindow,
    room: &Room,
    sticker: &Sticker,
    cached_mxc: Option<OwnedMxcUri>,
) -> Result<StickerReceipt, SendError> {
    let mimetype = mime_guess::from_path(sticker.filename).first_or_octet_stream();
    let client = room.client();

    let (source, uploaded_mxc) = if let Some(url) = cached_mxc {
        (StickerMediaSource::Plain(url), None)
    } else {
        let response = client
            .media()
            .upload(&mimetype, sticker.data.to_vec(), None)
            .await?;
        (
            StickerMediaSource::Plain(response.content_uri.clone()),
            Some(response.content_uri),
        )
    };

    let txn_id = TransactionId::new();
    let txn_str = txn_id.to_string();

    insert_sticker_echo(window, room, &txn_str, sticker, &source).await;

    let mimetype = mimetype.essence_str().to_string();
    let (width, height) = dimensions(sticker.data).unwrap_or((0, 0));
    let info = assign!(ImageInfo::new(), {
        mimetype: Some(mimetype),
        size: Some(UInt::new_wrapping(sticker.data.len() as u64)),
        width: (width > 0).then(|| UInt::new_wrapping(width)),
        height: (height > 0).then(|| UInt::new_wrapping(height)),
    });
    let content = StickerEventContent::with_source(sticker.name.to_string(), info, source);

    match room.send(content).with_transaction_id(txn_id).await {
        Ok(result) => {
            window.set_echo_state(&txn_str, EchoState::Sent);
            Ok(StickerReceipt {
                receipt: SendReceipt {
                    txn_id: txn_str,
                    event_id: result.response.event_id.to_string(),
                },
                uploaded_mxc,
            })
        }
        Err(error) => {
            window.set_echo_state(
                &txn_str,
                EchoState::Failed {
                    error: error.to_string(),
                },
            );
            Err(SendError::Sdk(error))
        }
    }
}

/// The local echo of a sticker send: the art's source and info under
/// the echo ID, in `Sending` state.
async fn insert_sticker_echo(
    window: &mut TimelineWindow,
    room: &Room,
    txn_str: &str,
    sticker: &Sticker,
    source: &StickerMediaSource,
) {
    let (sender, sender_name, sender_avatar_url) = echo_sender(room).await;
    let mimetype = mime_guess::from_path(sticker.filename).first_or_octet_stream();
    let (width, height) = dimensions(sticker.data).unwrap_or((0, 0));
    window.append_live(
        WindowEvent {
            event_id: echo_id(txn_str),
            sender,
            sender_name,
            sender_avatar_url,
            ts: now_millis(),
            content: WindowContent::Message {
                msgtype: "m.sticker".to_string(),
                body: sticker.name.to_string(),
                formatted_body: None,
                format: None,
                media: Some(Box::new(WindowMedia {
                    source: Some(MediaSource::from(source.clone())),
                    thumbnail: None,
                    info: MediaInfo {
                        mimetype: Some(mimetype.essence_str().to_string()),
                        size: Some(sticker.data.len() as u64),
                        width: (width > 0).then_some(width),
                        height: (height > 0).then_some(height),
                        ..MediaInfo::default()
                    },
                    geo_uri: None,
                })),
                url_previews: Vec::new(),
            },
            relation: None,
            thread_summary: None,
            echo: Some(EchoState::Sending),
            shield: None,
        },
        None,
    );
}

/// The sticker event's info block, rebuilt from the echo's stored
/// metadata for a retry.
fn sticker_info(info: &MediaInfo) -> ImageInfo {
    assign!(ImageInfo::new(), {
        mimetype: info.mimetype.clone(),
        size: info.size.map(UInt::new_wrapping),
        width: info.width.map(UInt::new_wrapping),
        height: info.height.map(UInt::new_wrapping),
        blurhash: info.blurhash.clone(),
        is_animated: if info.animated { Some(true) } else { None },
    })
}

/// Send a poll: the unstable start event element sends, with a local
/// echo under a transaction ID.
///
/// Element lets the poll creator pick the kind; Taqueti sends disclosed
/// polls, since its timeline has no end-poll flow for undisclosed ones
/// to close under. Answers get sequential IDs; the fallback text lists
/// them numbered, as element's does.
pub async fn send_poll(
    window: &mut TimelineWindow,
    room: &Room,
    question: &str,
    answers: &[&str],
) -> Result<SendReceipt, SendError> {
    let txn_id = TransactionId::new();
    let txn_str = txn_id.to_string();

    let poll_answers: Vec<UnstablePollAnswer> = answers
        .iter()
        .enumerate()
        .map(|(index, text)| UnstablePollAnswer::new(format!("a{index}"), *text))
        .collect();
    let content = build_poll_start(question, &poll_answers)?;
    insert_poll_echo(window, room, &txn_str, question, &poll_answers).await;

    match room.send(content).with_transaction_id(txn_id).await {
        Ok(result) => {
            window.set_echo_state(&txn_str, EchoState::Sent);
            Ok(SendReceipt {
                txn_id: txn_str,
                event_id: result.response.event_id.to_string(),
            })
        }
        Err(error) => {
            window.set_echo_state(
                &txn_str,
                EchoState::Failed {
                    error: error.to_string(),
                },
            );
            Err(SendError::Sdk(error))
        }
    }
}

/// Send one vote on a poll: the unstable response event element sends,
/// referencing the start, with a local echo under a transaction ID.
pub async fn send_poll_vote(
    window: &mut TimelineWindow,
    room: &Room,
    target_event_id: &str,
    answer_id: &str,
    answer_text: &str,
) -> Result<SendReceipt, SendError> {
    let txn_id = TransactionId::new();
    let txn_str = txn_id.to_string();

    let target = parse_event_id(target_event_id)?;
    insert_vote_echo(
        window,
        room,
        &txn_str,
        target_event_id,
        answer_id,
        answer_text,
    )
    .await;

    let content = UnstablePollResponseEventContent::new(vec![answer_id.to_string()], target);
    match room.send(content).with_transaction_id(txn_id).await {
        Ok(result) => {
            window.set_echo_state(&txn_str, EchoState::Sent);
            Ok(SendReceipt {
                txn_id: txn_str,
                event_id: result.response.event_id.to_string(),
            })
        }
        Err(error) => {
            window.set_echo_state(
                &txn_str,
                EchoState::Failed {
                    error: error.to_string(),
                },
            );
            Err(SendError::Sdk(error))
        }
    }
}

/// The poll start event for a question and its answers, shared by the
/// send and the retry. Ruma caps the answers at element's 20-option
/// maximum; the composer enforces its 2-option minimum.
fn build_poll_start(
    question: &str,
    answers: &[UnstablePollAnswer],
) -> Result<UnstablePollStartEventContent, SendError> {
    let converted = UnstablePollAnswers::try_from(answers.to_vec())
        .map_err(|error| SendError::InvalidPoll(error.to_string()))?;
    let mut block = UnstablePollStartContentBlock::new(question, converted);
    block.kind = PollKind::Disclosed;
    let fallback = {
        let lines: Vec<String> = answers
            .iter()
            .enumerate()
            .map(|(index, answer)| format!("{}. {}", index + 1, answer.text))
            .collect();
        format!("{}\n{}", question, lines.join("\n"))
    };
    Ok(UnstablePollStartEventContent::New(
        NewUnstablePollStartEventContent::plain_text(fallback, block),
    ))
}

/// The local echo of a poll send: the flattened poll under the echo ID.
async fn insert_poll_echo(
    window: &mut TimelineWindow,
    room: &Room,
    txn_str: &str,
    question: &str,
    answers: &[UnstablePollAnswer],
) {
    let (sender, sender_name, sender_avatar_url) = echo_sender(room).await;
    window.append_live(
        WindowEvent {
            event_id: echo_id(txn_str),
            sender,
            sender_name,
            sender_avatar_url,
            ts: now_millis(),
            content: WindowContent::Poll {
                question: question.to_string(),
                answers: answers
                    .iter()
                    .map(|answer| PollAnswer {
                        id: answer.id.clone(),
                        text: answer.text.clone(),
                    })
                    .collect(),
                disclosed: true,
                max_selections: 1,
            },
            relation: None,
            thread_summary: None,
            echo: Some(EchoState::Sending),
            shield: None,
        },
        None,
    );
}

/// The local echo of a vote: the selection under the echo ID, carrying
/// the answer text so a failed echo can name what it tried to send.
async fn insert_vote_echo(
    window: &mut TimelineWindow,
    room: &Room,
    txn_str: &str,
    target_event_id: &str,
    answer_id: &str,
    answer_text: &str,
) {
    let (sender, sender_name, sender_avatar_url) = echo_sender(room).await;
    window.append_live(
        WindowEvent {
            event_id: echo_id(txn_str),
            sender,
            sender_name,
            sender_avatar_url,
            ts: now_millis(),
            content: WindowContent::PollResponse {
                target: target_event_id.to_string(),
                answers: vec![answer_id.to_string()],
                labels: vec![answer_text.to_string()],
            },
            relation: None,
            thread_summary: None,
            echo: Some(EchoState::Sending),
            shield: None,
        },
        None,
    );
}

/// The msgtype a mimetype picks: image, video, and audio types map to
/// their message kinds; everything else is a plain file.
fn msgtype_for_mimetype(mimetype: &mime::Mime) -> &'static str {
    match mimetype.type_().as_str() {
        "image" => "m.image",
        "video" => "m.video",
        "audio" => "m.audio",
        _ => "m.file",
    }
}

/// The message content for an uploaded file: the filename as body
/// (body-as-caption, MSC2530, with no caption to carry) and the info
/// block with the mimetype and size.
fn media_content(
    msgtype: &str,
    body: &str,
    mimetype: &str,
    size: Option<u64>,
    source: &MediaSource,
) -> MessageType {
    let size = size.map(UInt::new_wrapping);
    match msgtype {
        "m.image" => {
            let info = assign!(ImageInfo::new(), { mimetype: Some(mimetype.to_string()), size });
            MessageType::Image(assign!(
                ImageMessageEventContent::new(body.to_string(), source.clone()),
                { info: Some(Box::new(info)) }
            ))
        }
        "m.video" => {
            let info = assign!(VideoInfo::new(), { mimetype: Some(mimetype.to_string()), size });
            MessageType::Video(assign!(
                VideoMessageEventContent::new(body.to_string(), source.clone()),
                { info: Some(Box::new(info)) }
            ))
        }
        "m.audio" => {
            let info = assign!(AudioInfo::new(), { mimetype: Some(mimetype.to_string()), size });
            MessageType::Audio(assign!(
                AudioMessageEventContent::new(body.to_string(), source.clone()),
                { info: Some(Box::new(info)) }
            ))
        }
        _ => {
            let info = assign!(FileInfo::new(), { mimetype: Some(mimetype.to_string()), size });
            MessageType::File(assign!(
                FileMessageEventContent::new(body.to_string(), source.clone()),
                { info: Some(Box::new(info)) }
            ))
        }
    }
}

/// Forward an upload's byte progress until the upload's handle is
/// aborted or the UI stops listening.
fn spawn_progress_pump(
    mut subscriber: matrix_sdk::Subscriber<matrix_sdk::TransmissionProgress>,
    tx: mpsc::UnboundedSender<UploadProgress>,
    filename: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(progress) = subscriber.next().await {
            let update = UploadProgress {
                filename: filename.clone(),
                received: progress.current,
                total: progress.total,
            };
            if tx.send(update).is_err() {
                break;
            }
        }
    })
}

/// The local echo of an upload: the message as it will send — the
/// filename as body, the attachment's source and info — under the echo
/// ID, in `Sending` state.
#[allow(clippy::too_many_arguments)]
async fn insert_media_echo(
    window: &mut TimelineWindow,
    room: &Room,
    txn_str: &str,
    msgtype: &str,
    filename: &str,
    size: usize,
    mimetype: &str,
    source: &MediaSource,
    reply_to: Option<ReplyTarget<'_>>,
) {
    let (sender, sender_name, sender_avatar_url) = echo_sender(room).await;
    let relation = reply_to.map(|target| WindowRelation::Reply {
        target: target.event_id.to_string(),
        sender: Some(target.sender.to_string()),
    });
    window.append_live(
        WindowEvent {
            event_id: echo_id(txn_str),
            sender,
            sender_name,
            sender_avatar_url,
            ts: now_millis(),
            content: WindowContent::Message {
                msgtype: msgtype.to_string(),
                body: filename.to_string(),
                formatted_body: None,
                format: None,
                media: Some(Box::new(WindowMedia {
                    source: Some(source.clone()),
                    thumbnail: None,
                    info: MediaInfo {
                        mimetype: Some(mimetype.to_string()),
                        size: Some(size as u64),
                        filename: Some(filename.to_string()),
                        ..MediaInfo::default()
                    },
                    geo_uri: None,
                })),
                url_previews: Vec::new(),
            },
            relation,
            thread_summary: None,
            echo: Some(EchoState::Sending),
            shield: None,
        },
        None,
    );
}

/// The local echo: the message as typed, under the echo ID, in `Sending`
/// state — including the reply quote, so the echo renders like the real
/// event will.
async fn insert_echo(
    window: &mut TimelineWindow,
    room: &Room,
    txn_str: &str,
    markdown: &MessageContent,
    emote: bool,
    reply_to: Option<ReplyTarget<'_>>,
) {
    let (sender, sender_name, sender_avatar_url) = echo_sender(room).await;
    let relation = reply_to.map(|target| WindowRelation::Reply {
        target: target.event_id.to_string(),
        // The echo knows who it replies to; a retry needs both halves.
        sender: Some(target.sender.to_string()),
    });
    window.append_live(
        WindowEvent {
            event_id: echo_id(txn_str),
            sender,
            sender_name,
            sender_avatar_url,
            ts: now_millis(),
            content: WindowContent::Message {
                msgtype: if emote { "m.emote" } else { "m.text" }.to_string(),
                body: markdown.body.clone(),
                formatted_body: markdown.formatted_body.clone(),
                format: markdown.format.map(str::to_string),
                media: None,
                url_previews: Vec::new(),
            },
            relation,
            thread_summary: None,
            echo: Some(EchoState::Sending),
            shield: None,
        },
        None,
    );
}

/// The local echo of a thread message: the message as typed, under the
/// echo ID, in both windows — the thread panel shows it at once, and the
/// room timeline shows it where the server's copy will land. The echo
/// carries the thread relation, so it renders like the real event will.
async fn insert_thread_echo(
    thread_window: &mut ThreadWindow,
    room_window: &mut TimelineWindow,
    room: &Room,
    txn_str: &str,
    markdown: &MessageContent,
    emote: bool,
    thread: &ThreadSend<'_>,
) {
    let (sender, sender_name, sender_avatar_url) = echo_sender(room).await;
    let echo = WindowEvent {
        event_id: echo_id(txn_str),
        sender,
        sender_name,
        sender_avatar_url,
        ts: now_millis(),
        content: WindowContent::Message {
            msgtype: if emote { "m.emote" } else { "m.text" }.to_string(),
            body: markdown.body.clone(),
            formatted_body: markdown.formatted_body.clone(),
            format: markdown.format.map(str::to_string),
            media: None,
            url_previews: Vec::new(),
        },
        relation: Some(WindowRelation::Thread {
            root: thread.root.to_string(),
            // The server's copy carries element's fallback relation,
            // which never renders a quote, so the echo renders like it.
            reply_to: None,
        }),
        thread_summary: None,
        echo: Some(EchoState::Sending),
        shield: None,
    };
    room_window.append_live(echo.clone(), None);
    thread_window.insert_echo(echo);
}

/// The logged-in user as the timeline shows them: display name and avatar
/// from their membership in the room, localpart as fallback.
async fn echo_sender(room: &Room) -> (String, String, Option<String>) {
    let own_user = room.own_user_id();
    let (sender_name, sender_avatar_url) = match room.get_member_no_sync(own_user).await {
        Ok(Some(member)) => (
            member
                .display_name()
                .map(str::to_string)
                .unwrap_or_else(|| own_user.localpart().to_string()),
            member.avatar_url().map(|url| url.to_string()),
        ),
        _ => (own_user.localpart().to_string(), None),
    };
    (own_user.to_string(), sender_name, sender_avatar_url)
}

/// Send an edit replacing a message's content.
///
/// The SDK reads the target from the store to carry its mentions over, so
/// the target must be the logged-in user's own message and already known
/// to the client. A `/me ` prefix in the text turns the edit into an
/// emote, as the composer loads emotes for editing.
pub async fn send_edit(room: &Room, target_event_id: &str, text: &str) -> Result<(), SendError> {
    let target = parse_event_id(target_event_id)?;
    let (emote, text) = strip_command_prefix(text);
    let markdown = MessageContent::from_markdown(text);
    let new_content = if emote {
        let emote = match markdown.formatted_body.as_deref() {
            Some(html) => EmoteMessageEventContent::html(&markdown.body, html),
            None => EmoteMessageEventContent::plain(&markdown.body),
        };
        RoomMessageEventContentWithoutRelation::new(MessageType::Emote(emote))
    } else {
        match markdown.formatted_body.as_deref() {
            Some(html) => RoomMessageEventContentWithoutRelation::text_html(&markdown.body, html),
            None => RoomMessageEventContentWithoutRelation::text_plain(&markdown.body),
        }
    };
    let edit = room
        .make_edit_event(&target, EditedContent::RoomMessage(new_content))
        .await?;
    room.send(edit).await?;
    Ok(())
}

/// React to an event with an emoji key.
pub async fn send_reaction(room: &Room, target_event_id: &str, key: &str) -> Result<(), SendError> {
    let target = parse_event_id(target_event_id)?;
    let content = ReactionEventContent::new(Annotation::new(target, key.to_string()));
    room.send(content).await?;
    Ok(())
}

/// Send (or clear) a typing notice. The homeserver expires it after a few
/// seconds; the UI re-sends while the user keeps typing.
pub async fn set_typing(room: &Room, typing: bool) -> Result<(), SendError> {
    room.typing_notice(typing).await?;
    Ok(())
}

/// Acknowledge an event with a read receipt (`m.read`).
pub async fn send_read_receipt(room: &Room, event_id: &str) -> Result<(), SendError> {
    let event_id = parse_event_id(event_id)?;
    room.send_single_receipt(ReceiptType::Read, ReceiptThread::Unthreaded, event_id)
        .await?;
    Ok(())
}

/// Move the room's fully-read marker (`m.fully_read` room account data).
pub async fn send_fully_read(room: &Room, event_id: &str) -> Result<(), SendError> {
    let event_id = parse_event_id(event_id)?;
    room.send_multiple_receipts(Receipts::new().fully_read_marker(event_id))
        .await?;
    Ok(())
}

/// The event the room's fully-read marker sits at, if it is set. The
/// timeline renders its "new messages" divider from this.
pub async fn read_marker(room: &Room) -> Result<Option<String>, SendError> {
    Ok(room
        .account_data_static::<FullyReadEventContent>()
        .await?
        .and_then(|raw| raw.deserialize().ok())
        .map(|event| event.content.event_id.to_string()))
}

fn parse_event_id(event_id: &str) -> Result<ruma::OwnedEventId, SendError> {
    EventId::parse(event_id).map_err(|error| SendError::InvalidEventId(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::{MockHomeserver, signed_in_client};
    use crate::timeline::{SendState, echo_id};
    use matrix_sdk::config::SyncSettings;

    const SYNC_PATH: &str = "/_matrix/client/v3/sync";
    const SEND_PREFIX: &str = "/_matrix/client/v3/rooms/!general:example.org/send/";
    const TYPING_PREFIX: &str = "/_matrix/client/v3/rooms/!general:example.org/typing/";
    const RECEIPT_PREFIX: &str = "/_matrix/client/v3/rooms/!general:example.org/receipt/";
    const READ_MARKERS_PATH: &str = "/_matrix/client/v3/rooms/!general:example.org/read_markers";
    const MEDIA_CONFIG_PATH: &str = "/_matrix/client/v1/media/config";
    const MEDIA_UPLOAD_PATH: &str = "/_matrix/media/v3/upload";

    /// Route an upload's prerequisites: the server's size limit — the
    /// SDK checks it before every upload — and the upload endpoint
    /// answering with a URI.
    fn route_uploads(mock: &MockHomeserver, content_uri: &str) {
        mock.route(MEDIA_CONFIG_PATH, 200, r#"{"m.upload.size":10485760}"#);
        mock.route(
            MEDIA_UPLOAD_PATH,
            200,
            &format!(r#"{{"content_uri":"{content_uri}"}}"#),
        );
    }

    /// A joined room with the logged-in user alice and bob.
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

    /// The room synced and fetched, plus the window the shell would own.
    async fn synced_room(
        mock: &MockHomeserver,
    ) -> (matrix_sdk::Client, matrix_sdk::Room, TimelineWindow) {
        mock.route(SYNC_PATH, 200, ROOM_SYNC);
        route_plaintext(mock, "!general:example.org");
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();
        let room = client
            .get_room(&ruma::RoomId::parse("!general:example.org").unwrap())
            .unwrap();
        let window = TimelineWindow::new("!general:example.org");
        (client, room, window)
    }

    /// The echo's display state from the window's snapshot.
    fn echo_display(window: &TimelineWindow, txn: &str) -> Option<SendState> {
        let id = echo_id(txn);
        window
            .snapshot(None)
            .events
            .into_iter()
            .find(|event| event.event_id == id)
            .and_then(|event| event.send_state)
    }

    fn json_body(request: &crate::mock_hs::RecordedRequest) -> serde_json::Value {
        serde_json::from_str(&request.body).expect("JSON request body")
    }

    #[tokio::test]
    async fn send_text_posts_the_message_and_moves_the_echo() {
        let mock = MockHomeserver::start();
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$sent1"}"#);
        let (_client, room, mut window) = synced_room(&mock).await;

        let receipt = send_text(&mut window, &room, "hello", None).await.unwrap();
        assert_eq!(receipt.event_id, "$sent1");
        assert!(!receipt.txn_id.is_empty());

        // The request went to the send endpoint, carrying the transaction
        // ID so the server echoes it back through sync.
        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.method, "PUT");
        assert!(request.path.ends_with(&receipt.txn_id), "{}", request.path);
        let body = json_body(request);
        assert_eq!(body["msgtype"], "m.text");
        assert_eq!(body["body"], "hello");
        assert!(body.get("formatted_body").is_none());

        // The echo sits in the window, now Sent.
        assert_eq!(
            echo_display(&window, &receipt.txn_id),
            Some(SendState::Sent)
        );
        let snapshot = window.snapshot(None);
        let echo = snapshot
            .events
            .iter()
            .find(|event| event.event_id == echo_id(&receipt.txn_id));
        let echo = echo.expect("echo in snapshot");
        assert_eq!(echo.sender, "@alice:example.org");
        assert_eq!(echo.sender_name, "alice");
        assert_eq!(
            echo.content,
            Some(crate::timeline::DisplayContent::Message {
                msgtype: "m.text".to_string(),
                body: "hello".to_string(),
                formatted_body: None,
                format: None,
                media: None,
                url_previews: Vec::new(),
            })
        );
    }

    #[tokio::test]
    async fn send_text_failure_marks_the_echo_failed() {
        let mock = MockHomeserver::start();
        // A permanent error, not a 5xx: the SDK retries those with
        // backoff for minutes, which would hang the test.
        mock.route_prefix(
            SEND_PREFIX,
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"nope"}"#,
        );
        let (_client, room, mut window) = synced_room(&mock).await;

        let error = send_text(&mut window, &room, "hello", None)
            .await
            .unwrap_err();
        assert!(matches!(error, SendError::Sdk(_)));
        match echo_display(&window, &echo_txn_of(&mock)) {
            Some(SendState::Failed { error }) => assert!(!error.is_empty()),
            other => panic!("expected a failed echo, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn retry_reposts_a_failed_message_under_the_same_transaction() {
        let mock = MockHomeserver::start();
        mock.route_prefix(
            SEND_PREFIX,
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"nope"}"#,
        );
        let (_client, room, mut window) = synced_room(&mock).await;

        send_text(&mut window, &room, "hello", None)
            .await
            .unwrap_err();
        let txn = echo_txn_of(&mock);

        // The server recovers: the most recently registered prefix wins.
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$retried"}"#);
        let receipt = retry_send(&mut window, None, &room, &echo_id(&txn))
            .await
            .unwrap();

        // Both requests carry the same transaction ID, so the server's
        // copy replaces the one echo.
        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 2);
        assert!(requests[1].path.ends_with(&txn), "{}", requests[1].path);
        assert_eq!(receipt.event_id, "$retried");
        assert_eq!(echo_display(&window, &txn), Some(SendState::Sent));
    }

    #[tokio::test]
    async fn retry_of_a_reply_keeps_the_relation() {
        let mock = MockHomeserver::start();
        mock.route_prefix(
            SEND_PREFIX,
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"nope"}"#,
        );
        let (_client, room, mut window) = synced_room(&mock).await;

        send_text(
            &mut window,
            &room,
            "reply text",
            Some(ReplyTarget {
                event_id: "$target1",
                sender: "@bob:example.org",
            }),
        )
        .await
        .unwrap_err();
        let txn = echo_txn_of(&mock);

        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$retried2"}"#);
        retry_send(&mut window, None, &room, &echo_id(&txn))
            .await
            .unwrap();

        let body = json_body(&mock.requests_for(SEND_PREFIX)[1]);
        assert_eq!(body["body"], "reply text");
        assert_eq!(
            body["m.relates_to"]["m.in_reply_to"]["event_id"],
            "$target1"
        );
    }

    #[tokio::test]
    async fn retry_rejects_an_echo_that_is_not_failed() {
        let mock = MockHomeserver::start();
        let (_client, room, mut window) = synced_room(&mock).await;

        // No echo lives under that ID at all.
        let error = retry_send(&mut window, None, &room, "$not-an-echo")
            .await
            .unwrap_err();
        assert!(matches!(error, SendError::UnknownEcho(_)));
    }

    #[tokio::test]
    async fn send_text_with_reply_carries_the_relation_only() {
        let mock = MockHomeserver::start();
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$sent2"}"#);
        let (_client, room, mut window) = synced_room(&mock).await;

        let receipt = send_text(
            &mut window,
            &room,
            "hi",
            Some(ReplyTarget {
                event_id: "$target1",
                sender: "@bob:example.org",
            }),
        )
        .await
        .unwrap();

        let requests = mock.requests_for(SEND_PREFIX);
        let body = json_body(&requests[0]);
        assert_eq!(
            body["m.relates_to"]["m.in_reply_to"]["event_id"],
            "$target1"
        );
        // Element merges the reply relation without mentioning the person
        // replied to.
        assert!(body.get("m.mentions").is_none());

        // The echo quotes the target immediately.
        let snapshot = window.snapshot(None);
        let echo = snapshot
            .events
            .iter()
            .find(|event| event.event_id == echo_id(&receipt.txn_id))
            .expect("echo in snapshot");
        let reply = echo.reply_to.as_ref().expect("reply quote");
        assert_eq!(reply.event_id, "$target1");
    }

    #[tokio::test]
    async fn send_text_with_markup_sends_formatted_body() {
        let mock = MockHomeserver::start();
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$sent3"}"#);
        let (_client, room, mut window) = synced_room(&mock).await;

        send_text(&mut window, &room, "**bold**", None)
            .await
            .unwrap();

        let requests = mock.requests_for(SEND_PREFIX);
        let body = json_body(&requests[0]);
        assert_eq!(body["body"], "**bold**");
        assert_eq!(body["format"], "org.matrix.custom.html");
        assert_eq!(body["formatted_body"], "<strong>bold</strong>");
    }

    #[tokio::test]
    async fn send_thread_text_posts_into_both_windows() {
        let mock = MockHomeserver::start();
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$sent1"}"#);
        let (_client, room, mut room_window) = synced_room(&mock).await;
        let mut thread_window = ThreadWindow::new(
            "!general:example.org",
            ruma::EventId::parse("$root").unwrap(),
        );

        let receipt = send_thread_text(
            &mut thread_window,
            &mut room_window,
            &room,
            "hello thread",
            ThreadSend {
                root: "$root",
                fallback: "$latest",
            },
        )
        .await
        .unwrap();
        assert_eq!(receipt.event_id, "$sent1");

        // The request carries the thread relation as element's thread
        // composer sends it: the root, the thread's latest event as the
        // reply fallback for unthreaded clients, and the falling-back
        // flag set.
        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 1);
        let body = json_body(&requests[0]);
        assert_eq!(body["body"], "hello thread");
        let relates = &body["m.relates_to"];
        assert_eq!(relates["rel_type"], "m.thread");
        assert_eq!(relates["event_id"], "$root");
        assert_eq!(relates["m.in_reply_to"]["event_id"], "$latest");
        assert_eq!(relates["is_falling_back"], true);

        // The echo sits in both windows — the panel shows it at once,
        // the room timeline where the server's copy will land — and
        // both moved to Sent.
        assert_eq!(
            echo_display(&room_window, &receipt.txn_id),
            Some(SendState::Sent)
        );
        let echo = thread_window
            .snapshot()
            .events
            .into_iter()
            .find(|event| event.event_id == echo_id(&receipt.txn_id))
            .expect("echo in the thread window");
        assert_eq!(echo.send_state, Some(SendState::Sent));
    }

    #[tokio::test]
    async fn thread_send_failure_retries_into_the_thread() {
        let mock = MockHomeserver::start();
        mock.route_prefix(
            SEND_PREFIX,
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"nope"}"#,
        );
        let (_client, room, mut room_window) = synced_room(&mock).await;
        let mut thread_window = ThreadWindow::new(
            "!general:example.org",
            ruma::EventId::parse("$root").unwrap(),
        );

        send_thread_text(
            &mut thread_window,
            &mut room_window,
            &room,
            "hello thread",
            ThreadSend {
                root: "$root",
                fallback: "$root",
            },
        )
        .await
        .unwrap_err();
        let txn = echo_txn_of(&mock);

        // Both windows' echoes carry the failure…
        assert!(matches!(
            echo_display(&room_window, &txn),
            Some(SendState::Failed { .. })
        ));
        let echo = thread_window
            .snapshot()
            .events
            .into_iter()
            .find(|event| event.event_id == echo_id(&txn))
            .expect("echo in the thread window");
        assert!(matches!(echo.send_state, Some(SendState::Failed { .. })));

        // …and the retry re-sends into the thread under the same
        // transaction ID, with the thread relation carried over.
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$retried"}"#);
        let receipt = retry_send(
            &mut room_window,
            Some(&mut thread_window),
            &room,
            &echo_id(&txn),
        )
        .await
        .unwrap();

        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 2);
        assert!(requests[1].path.ends_with(&txn), "{}", requests[1].path);
        let body = json_body(&requests[1]);
        assert_eq!(body["m.relates_to"]["rel_type"], "m.thread");
        assert_eq!(body["m.relates_to"]["event_id"], "$root");
        assert_eq!(body["m.relates_to"]["is_falling_back"], true);
        assert_eq!(receipt.event_id, "$retried");
        assert_eq!(echo_display(&room_window, &txn), Some(SendState::Sent));
        let echo = thread_window
            .snapshot()
            .events
            .into_iter()
            .find(|event| event.event_id == echo_id(&txn))
            .expect("echo in the thread window");
        assert_eq!(echo.send_state, Some(SendState::Sent));
    }

    #[tokio::test]
    async fn send_reaction_posts_the_annotation() {
        let mock = MockHomeserver::start();
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$react1"}"#);
        let (_client, room, _window) = synced_room(&mock).await;

        send_reaction(&room, "$target1", "👍").await.unwrap();

        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].path.contains("/send/m.reaction/"),
            "{}",
            requests[0].path
        );
        let body = json_body(&requests[0]);
        assert_eq!(body["m.relates_to"]["rel_type"], "m.annotation");
        assert_eq!(body["m.relates_to"]["event_id"], "$target1");
        assert_eq!(body["m.relates_to"]["key"], "👍");
    }

    #[tokio::test]
    async fn send_edit_replaces_the_target() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, EDIT_SYNC);
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$edit1"}"#);
        route_plaintext(&mock, "!general:example.org");
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();
        let room = client
            .get_room(&ruma::RoomId::parse("!general:example.org").unwrap())
            .unwrap();

        send_edit(&room, "$orig1", "edited **text**").await.unwrap();

        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 1);
        let body = json_body(&requests[0]);
        assert_eq!(body["m.relates_to"]["rel_type"], "m.replace");
        assert_eq!(body["m.relates_to"]["event_id"], "$orig1");
        // The replacement content sits next to the relation, per spec.
        let new_content = &body["m.new_content"];
        assert_eq!(new_content["msgtype"], "m.text");
        assert_eq!(new_content["body"], "edited **text**");
        assert_eq!(
            new_content["formatted_body"],
            "edited <strong>text</strong>"
        );
    }

    #[tokio::test]
    async fn editing_an_emote_keeps_it_an_emote() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, EDIT_SYNC);
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$edit2"}"#);
        route_plaintext(&mock, "!general:example.org");
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();
        let room = client
            .get_room(&ruma::RoomId::parse("!general:example.org").unwrap())
            .unwrap();

        // The edit composer loads emotes with their `/me ` prefix; the
        // edit strips it and keeps the emote msgtype.
        send_edit(&room, "$emote1", "/me waves **quickly**")
            .await
            .unwrap();

        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 1);
        let body = json_body(&requests[0]);
        let new_content = &body["m.new_content"];
        assert_eq!(new_content["msgtype"], "m.emote");
        assert_eq!(new_content["body"], "waves **quickly**");
        assert_eq!(
            new_content["formatted_body"],
            "waves <strong>quickly</strong>"
        );
        // The outer body carries the replacement fallback, as ruma's
        // replacement builder does for every edit.
        assert_eq!(body["body"], "* waves **quickly**");
    }

    /// The target of an edit must be the logged-in user's own message,
    /// already in the store.
    const EDIT_SYNC: &str = r#"{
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
                         "event_id": "$ma", "origin_server_ts": 1001}
                    ]},
                    "timeline": {"events": [
                        {"type": "m.room.message",
                         "content": {"msgtype": "m.text", "body": "original"},
                         "event_id": "$orig1", "sender": "@alice:example.org",
                         "origin_server_ts": 2000},
                        {"type": "m.room.message",
                         "content": {"msgtype": "m.emote", "body": "waves"},
                         "event_id": "$emote1", "sender": "@alice:example.org",
                         "origin_server_ts": 2001}
                    ], "limited": false},
                    "unread_notifications": {"highlight_count": 0, "notification_count": 0}
                }
            }
        }
    }"#;

    #[tokio::test]
    async fn typing_notice_hits_the_typing_endpoint() {
        let mock = MockHomeserver::start();
        mock.route_prefix(TYPING_PREFIX, 200, "{}");
        let (_client, room, _window) = synced_room(&mock).await;

        set_typing(&room, true).await.unwrap();

        let requests = mock.requests_for(TYPING_PREFIX);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "PUT");
        assert!(
            requests[0].path.contains("/typing/@alice:example.org"),
            "{}",
            requests[0].path
        );
        assert_eq!(json_body(&requests[0])["typing"], true);
    }

    #[tokio::test]
    async fn receipts_hit_their_endpoints() {
        let mock = MockHomeserver::start();
        mock.route_prefix(RECEIPT_PREFIX, 200, "{}");
        mock.route(READ_MARKERS_PATH, 200, "{}");
        let (_client, room, _window) = synced_room(&mock).await;

        send_read_receipt(&room, "$ev1").await.unwrap();
        send_fully_read(&room, "$ev2").await.unwrap();

        let receipt_requests = mock.requests_for(RECEIPT_PREFIX);
        assert_eq!(receipt_requests.len(), 1);
        assert!(
            receipt_requests[0].path.contains("/receipt/m.read/$ev1"),
            "{}",
            receipt_requests[0].path
        );

        let marker_requests = mock.requests_for(READ_MARKERS_PATH);
        assert_eq!(marker_requests.len(), 1);
        assert_eq!(marker_requests[0].method, "POST");
        assert_eq!(json_body(&marker_requests[0])["m.fully_read"], "$ev2");
    }

    #[tokio::test]
    async fn read_marker_returns_the_stored_fully_read() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, MARKER_SYNC);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();
        let general = client
            .get_room(&ruma::RoomId::parse("!general:example.org").unwrap())
            .unwrap();
        let party = client
            .get_room(&ruma::RoomId::parse("!party:example.org").unwrap())
            .unwrap();

        assert_eq!(
            read_marker(&general).await.unwrap().as_deref(),
            Some("$marker1")
        );
        // A room without the marker has none.
        assert_eq!(read_marker(&party).await.unwrap(), None);
    }

    const MARKER_SYNC: &str = r#"{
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
                         "event_id": "$ma", "origin_server_ts": 1001}
                    ]},
                    "timeline": {"events": [], "limited": false},
                    "account_data": {"events": [
                        {"type": "m.fully_read", "content": {"event_id": "$marker1"}}
                    ]},
                    "unread_notifications": {"highlight_count": 0, "notification_count": 0}
                },
                "!party:example.org": {
                    "state": {"events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$create2", "origin_server_ts": 1000}
                    ]},
                    "timeline": {"events": [], "limited": false},
                    "unread_notifications": {"highlight_count": 0, "notification_count": 0}
                }
            }
        }
    }"#;

    #[tokio::test]
    async fn send_media_uploads_an_image_and_echoes_it() {
        let mock = MockHomeserver::start();
        route_uploads(&mock, "mxc://example.org/uploaded1");
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$sent1"}"#);
        let (_client, room, mut window) = synced_room(&mock).await;

        let receipt = send_media(
            &mut window,
            &room,
            MediaFile {
                filename: "cat.png".to_string(),
                data: b"pixels".to_vec(),
            },
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(receipt.event_id, "$sent1");

        // The file went to the media upload endpoint.
        assert_eq!(mock.requests_for(MEDIA_UPLOAD_PATH).len(), 1);

        // The send carried the image content: the filename as body
        // (body-as-caption), the uploaded URI, and the file's mimetype
        // and size.
        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 1);
        let body = json_body(&requests[0]);
        assert_eq!(body["msgtype"], "m.image");
        assert_eq!(body["body"], "cat.png");
        assert_eq!(body["url"], "mxc://example.org/uploaded1");
        assert_eq!(body["info"]["mimetype"], "image/png");
        assert_eq!(body["info"]["size"], serde_json::json!(6));

        // The echo renders as the image message the server will confirm.
        assert_eq!(
            echo_display(&window, &receipt.txn_id),
            Some(SendState::Sent)
        );
        let snapshot = window.snapshot(None);
        let echo = snapshot
            .events
            .iter()
            .find(|event| event.event_id == echo_id(&receipt.txn_id))
            .expect("echo in snapshot");
        let Some(crate::timeline::DisplayContent::Message {
            msgtype,
            body,
            media,
            ..
        }) = &echo.content
        else {
            panic!("the echo is a message");
        };
        assert_eq!(msgtype, "m.image");
        assert_eq!(body, "cat.png");
        let media = media.as_ref().expect("the echo carries media");
        assert_eq!(media.url.as_deref(), Some("mxc://example.org/uploaded1"));
        assert_eq!(media.mimetype.as_deref(), Some("image/png"));
        assert_eq!(media.size, Some(6));
        assert_eq!(media.filename.as_deref(), Some("cat.png"));
    }

    #[tokio::test]
    async fn a_failed_media_send_retries_without_reuploading() {
        let mock = MockHomeserver::start();
        route_uploads(&mock, "mxc://example.org/uploaded2");
        // A permanent error, not a 5xx: the SDK retries those with
        // backoff for minutes, which would hang the test.
        mock.route_prefix(
            SEND_PREFIX,
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"nope"}"#,
        );
        let (_client, room, mut window) = synced_room(&mock).await;

        send_media(
            &mut window,
            &room,
            MediaFile {
                filename: "notes.txt".to_string(),
                data: b"hello".to_vec(),
            },
            None,
            None,
        )
        .await
        .unwrap_err();
        let txn = echo_txn_of(&mock);

        // The echo failed with its attachment intact.
        match echo_display(&window, &txn) {
            Some(SendState::Failed { error }) => assert!(!error.is_empty()),
            other => panic!("expected a failed echo, got {other:?}"),
        }

        // The server recovers: the most recently registered prefix wins.
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$retried"}"#);
        let receipt = retry_send(&mut window, None, &room, &echo_id(&txn))
            .await
            .unwrap();

        // The resend carried the same attachment under the same
        // transaction — a text extension's message is a file — without
        // a second upload.
        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 2);
        assert!(requests[1].path.ends_with(&txn), "{}", requests[1].path);
        let body = json_body(&requests[1]);
        assert_eq!(body["msgtype"], "m.file");
        assert_eq!(body["url"], "mxc://example.org/uploaded2");
        assert_eq!(mock.requests_for(MEDIA_UPLOAD_PATH).len(), 1);
        assert_eq!(receipt.event_id, "$retried");
        assert_eq!(echo_display(&window, &txn), Some(SendState::Sent));
    }

    #[tokio::test]
    async fn send_sticker_uploads_and_echoes() {
        let mock = MockHomeserver::start();
        route_uploads(&mock, "mxc://example.org/sticker1");
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$st1"}"#);
        let (_client, room, mut window) = synced_room(&mock).await;

        let sticker = crate::stickers::find("heart").unwrap();
        let result = send_sticker(&mut window, &room, sticker, None)
            .await
            .unwrap();

        assert_eq!(result.receipt.event_id, "$st1");
        assert!(result.uploaded_mxc.is_some());
        assert_eq!(mock.requests_for(MEDIA_UPLOAD_PATH).len(), 1);

        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 1);
        let body = json_body(&requests[0]);
        assert_eq!(body["body"], "Heart");
        assert_eq!(body["url"], "mxc://example.org/sticker1");
        assert_eq!(body["info"]["mimetype"], "image/svg+xml");
        // The art's size rides the info, so clients size the sticker
        // without fetching it.
        assert_eq!(body["info"]["w"], serde_json::json!(128));
        assert_eq!(body["info"]["h"], serde_json::json!(128));

        // The echo carries the sticker's source under the sticker
        // msgtype, now Sent, dimensions included.
        let snapshot = window.snapshot(None);
        let echo = snapshot
            .events
            .iter()
            .find(|event| event.event_id == echo_id(&result.receipt.txn_id))
            .expect("echo in snapshot");
        assert_eq!(echo.send_state, Some(SendState::Sent));
        match &echo.content {
            Some(crate::timeline::DisplayContent::Message {
                msgtype,
                body,
                media,
                ..
            }) => {
                assert_eq!(msgtype, "m.sticker");
                assert_eq!(body, "Heart");
                let media = media.as_ref().expect("the echo carries media");
                assert_eq!((media.width, media.height), (Some(128), Some(128)));
            }
            other => panic!("expected a sticker message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_cached_sticker_mxc_skips_the_upload() {
        let mock = MockHomeserver::start();
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$st2"}"#);
        let (_client, room, mut window) = synced_room(&mock).await;

        let sticker = crate::stickers::find("star").unwrap();
        let cached = ruma::OwnedMxcUri::from("mxc://example.org/cached");
        let result = send_sticker(&mut window, &room, sticker, Some(cached))
            .await
            .unwrap();

        // No upload: the cached URI rides the event, and the shell gets
        // nothing new to cache.
        assert_eq!(mock.requests_for(MEDIA_UPLOAD_PATH).len(), 0);
        assert!(result.uploaded_mxc.is_none());
        let body = json_body(&mock.requests_for(SEND_PREFIX)[0]);
        assert_eq!(body["url"], "mxc://example.org/cached");
        assert_eq!(result.receipt.event_id, "$st2");
    }

    #[tokio::test]
    async fn a_failed_sticker_send_retries() {
        let mock = MockHomeserver::start();
        route_uploads(&mock, "mxc://example.org/sticker3");
        // A permanent error, not a 5xx: the SDK retries those with
        // backoff for minutes, which would hang the test.
        mock.route_prefix(
            SEND_PREFIX,
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"nope"}"#,
        );
        let (_client, room, mut window) = synced_room(&mock).await;

        let sticker = crate::stickers::find("fire").unwrap();
        send_sticker(&mut window, &room, sticker, None)
            .await
            .unwrap_err();
        let txn = echo_txn_of(&mock);

        // The server recovers: the most recently registered prefix wins.
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$st3"}"#);
        let result = retry_send(&mut window, None, &room, &echo_id(&txn))
            .await
            .unwrap();

        // The retry re-sends the stored source under the same
        // transaction — no second upload.
        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 2);
        assert!(requests[1].path.ends_with(&txn), "{}", requests[1].path);
        let body = json_body(&requests[1]);
        assert_eq!(body["body"], "Fire");
        assert_eq!(body["url"], "mxc://example.org/sticker3");
        assert_eq!(mock.requests_for(MEDIA_UPLOAD_PATH).len(), 1);
        assert_eq!(result.event_id, "$st3");
    }

    #[tokio::test]
    async fn send_poll_sends_the_unstable_start() {
        let mock = MockHomeserver::start();
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$poll1"}"#);
        let (_client, room, mut window) = synced_room(&mock).await;

        let receipt = send_poll(&mut window, &room, "Lunch?", &["Pizza", "Tacos"])
            .await
            .unwrap();

        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].path.contains("org.matrix.msc3381.poll.start"),
            "{}",
            requests[0].path
        );
        let body = json_body(&requests[0]);
        let start = &body["org.matrix.msc3381.poll.start"];
        assert_eq!(start["question"]["org.matrix.msc1767.text"], "Lunch?");
        assert_eq!(start["kind"], "org.matrix.msc3381.poll.disclosed");
        assert_eq!(start["answers"][0]["id"], "a0");
        assert_eq!(start["answers"][1]["org.matrix.msc1767.text"], "Tacos");
        assert_eq!(
            body["org.matrix.msc1767.text"],
            "Lunch?\n1. Pizza\n2. Tacos"
        );
        assert_eq!(receipt.event_id, "$poll1");

        let snapshot = window.snapshot(None);
        assert_eq!(snapshot.events[0].send_state, Some(SendState::Sent));
        assert!(matches!(
            snapshot.events[0].content,
            Some(crate::timeline::DisplayContent::Poll { .. })
        ));
    }

    #[tokio::test]
    async fn a_poll_over_twenty_answers_is_rejected() {
        let mock = MockHomeserver::start();
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$poll2"}"#);
        let (_client, room, mut window) = synced_room(&mock).await;

        let answers: Vec<&str> = vec!["answer"; 21];
        let error = send_poll(&mut window, &room, "Lunch?", &answers)
            .await
            .unwrap_err();
        assert!(matches!(error, SendError::InvalidPoll(_)), "{error:?}");
        assert_eq!(mock.requests_for(SEND_PREFIX).len(), 0);
        // Nothing echoed: the window is untouched.
        assert_eq!(window.snapshot(None).events.len(), 0);
    }

    #[tokio::test]
    async fn a_failed_vote_retries_under_the_same_transaction() {
        let mock = MockHomeserver::start();
        // A permanent error, not a 5xx: the SDK retries those with
        // backoff for minutes, which would hang the test.
        mock.route_prefix(
            SEND_PREFIX,
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"nope"}"#,
        );
        let (_client, room, mut window) = synced_room(&mock).await;

        send_poll_vote(&mut window, &room, "$poll1", "a0", "Pizza")
            .await
            .unwrap_err();
        let txn = echo_txn_of(&mock);

        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$v1"}"#);
        let result = retry_send(&mut window, None, &room, &echo_id(&txn))
            .await
            .unwrap();

        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 2);
        assert!(requests[1].path.ends_with(&txn), "{}", requests[1].path);
        assert!(
            requests[1]
                .path
                .contains("org.matrix.msc3381.poll.response"),
            "{}",
            requests[1].path
        );
        let body = json_body(&requests[1]);
        assert_eq!(body["org.matrix.msc3381.poll.response"]["answers"][0], "a0");
        assert_eq!(body["m.relates_to"]["rel_type"], "m.reference");
        assert_eq!(body["m.relates_to"]["event_id"], "$poll1");
        assert_eq!(result.event_id, "$v1");
    }

    #[test]
    fn msgtype_follows_the_mimetype() {
        let msgtype =
            |path: &str| msgtype_for_mimetype(&mime_guess::from_path(path).first_or_octet_stream());
        assert_eq!(msgtype("photo.png"), "m.image");
        assert_eq!(msgtype("clip.mp4"), "m.video");
        assert_eq!(msgtype("song.ogg"), "m.audio");
        assert_eq!(msgtype("report.pdf"), "m.file");
        // An extensionless name is an unknown type: a plain file.
        assert_eq!(msgtype("archive"), "m.file");
    }

    #[test]
    fn command_prefixes_strip_like_element() {
        assert_eq!(strip_command_prefix("/me waves"), (true, "waves"));
        // The prefix needs its space and an argument: a bare `/me` or
        // `/me ` is ordinary text.
        assert_eq!(strip_command_prefix("/me"), (false, "/me"));
        assert_eq!(strip_command_prefix("/me "), (false, "/me "));
        // `//` escapes one slash.
        assert_eq!(strip_command_prefix("//hello"), (false, "/hello"));
        // The emote check runs first, so an escaped slash stays inside
        // the emote's body.
        assert_eq!(strip_command_prefix("/me //hello"), (true, "/hello"));
        assert_eq!(strip_command_prefix("hello"), (false, "hello"));
    }

    #[tokio::test]
    async fn an_emote_sends_without_its_prefix_and_retries_as_one() {
        let mock = MockHomeserver::start();
        // A permanent error, not a 5xx: the SDK retries those with
        // backoff for minutes, which would hang the test.
        mock.route_prefix(
            SEND_PREFIX,
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"nope"}"#,
        );
        let (_client, room, mut window) = synced_room(&mock).await;

        send_text(&mut window, &room, "/me waves", None)
            .await
            .unwrap_err();
        let txn = echo_txn_of(&mock);

        // The echo carries the stripped body under the emote msgtype.
        let snapshot = window.snapshot(None);
        let echo = snapshot
            .events
            .iter()
            .find(|event| event.event_id == echo_id(&txn))
            .expect("echo in snapshot");
        assert_eq!(
            echo.content,
            Some(crate::timeline::DisplayContent::Message {
                msgtype: "m.emote".to_string(),
                body: "waves".to_string(),
                formatted_body: None,
                format: None,
                media: None,
                url_previews: Vec::new(),
            })
        );

        // The server recovers: the most recently registered prefix wins.
        mock.route_prefix(SEND_PREFIX, 200, r#"{"event_id":"$emote1"}"#);
        let receipt = retry_send(&mut window, None, &room, &echo_id(&txn))
            .await
            .unwrap();

        // The retry re-renders the body as an emote — no `/me` prefix
        // in the stored body to strip again.
        let requests = mock.requests_for(SEND_PREFIX);
        assert_eq!(requests.len(), 2);
        let body = json_body(&requests[1]);
        assert_eq!(body["msgtype"], "m.emote");
        assert_eq!(body["body"], "waves");
        assert_eq!(receipt.event_id, "$emote1");
    }

    /// The transaction ID of the one send request the mock saw.
    fn echo_txn_of(mock: &MockHomeserver) -> String {
        let path = &mock.requests_for(SEND_PREFIX)[0].path;
        path.rsplit('/')
            .next()
            .expect("path ends with the txn ID")
            .to_string()
    }

    /// Every send first probes the room's encryption state; the mock's
    /// fallback 404 (`M_UNRECOGNIZED`) would abort the send, so answer the
    /// probe the way a plaintext room's server does — `M_NOT_FOUND`.
    fn route_plaintext(mock: &MockHomeserver, room_id: &str) {
        mock.route(
            &format!("/_matrix/client/v3/rooms/{room_id}/state/m.room.encryption/"),
            404,
            r#"{"errcode":"M_NOT_FOUND","error":"No state found"}"#,
        );
    }
}

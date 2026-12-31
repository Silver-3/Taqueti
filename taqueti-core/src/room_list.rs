//! Room list model: the data the left panel renders.
//!
//! A snapshot is built from the local store after sync updates: which rooms
//! are visible (element-web hides left/banned rooms, spaces — they live in
//! the space tree — and tombstoned rooms), their display data and badges,
//! and the display order: sections like element-web (invites, favourites,
//! people, rooms, low priority), recency within a section.

use std::cmp::Ordering;
use std::ops::Deref;

use matrix_sdk::{Client, RoomMemberships, RoomState};
use ruma::{
    UserId,
    events::room::{
        encryption::RoomEncryptionEventContent, join_rules::JoinRule,
        tombstone::RoomTombstoneEventContent,
    },
    room::RoomType,
};
use serde::Serialize;

/// One room, resolved for display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RoomListItem {
    pub room_id: String,
    /// Canonical alias, else the room name, else the DM peer, else the room ID.
    pub name: String,
    pub avatar_url: Option<String>,
    pub topic: Option<String>,
    /// Joined members known locally; lazy-loaded rooms under-report.
    pub member_count: u64,
    pub is_encrypted: bool,
    pub is_dm: bool,
    pub is_favourite: bool,
    pub is_low_priority: bool,
    pub is_invite: bool,
    pub is_public: bool,
    /// Server-side highlight (mention) count.
    pub mention_count: u64,
    /// Server-side total notification count.
    pub notification_count: u64,
    /// Client-computed unread messages since the last read receipt.
    pub unread_count: u64,
    pub is_marked_unread: bool,
    /// Timestamp of the latest known event, in ms since the epoch.
    pub latest_event_ts: Option<u64>,
}

/// A room list ready to render, in display order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RoomListSnapshot {
    pub rooms: Vec<RoomListItem>,
}

#[derive(Debug, thiserror::Error)]
pub enum RoomListError {
    #[error("not signed in")]
    NotLoggedIn,
    #[error(transparent)]
    Sdk(#[from] matrix_sdk::Error),
}

/// Build the current room list from the client's local store. No network
/// involved: read it after a sync update (or at startup, from the cache).
pub async fn build_room_list(client: &Client) -> Result<RoomListSnapshot, RoomListError> {
    let own_user_id = client.user_id().ok_or(RoomListError::NotLoggedIn)?;

    let mut rooms = Vec::new();
    for room in client.rooms() {
        if !matches!(
            room.state(),
            RoomState::Joined | RoomState::Invited | RoomState::Knocked
        ) {
            continue;
        }
        if matches!(room.room_type(), Some(RoomType::Space)) {
            continue;
        }
        if room
            .get_state_event_static::<RoomTombstoneEventContent>()
            .await?
            .is_some()
        {
            continue;
        }

        let members = room.members_no_sync(RoomMemberships::JOIN).await?;
        let is_dm = room.is_dm();
        let notification_counts = room.unread_notification_counts();

        rooms.push(RoomListItem {
            room_id: room.room_id().to_string(),
            name: resolve_name(&room, &members, own_user_id, is_dm),
            avatar_url: room.avatar_url().map(|url| url.to_string()),
            topic: room.topic(),
            member_count: members.len() as u64,
            is_encrypted: room
                .get_state_event_static::<RoomEncryptionEventContent>()
                .await?
                .is_some(),
            is_dm,
            is_favourite: room.is_favourite(),
            is_low_priority: room.is_low_priority(),
            is_invite: room.state() == RoomState::Invited,
            is_public: room.join_rule() == Some(JoinRule::Public),
            mention_count: notification_counts.highlight_count,
            notification_count: notification_counts.notification_count,
            unread_count: room.num_unread_messages(),
            is_marked_unread: room.is_marked_unread(),
            latest_event_ts: room.latest_event_timestamp().map(|ts| u64::from(ts.get())),
        });
    }

    sort_rooms(&mut rooms);

    Ok(RoomListSnapshot { rooms })
}

/// Element-web's display order: pinned sections (invites, favourites,
/// low priority), then the recency score, then most recent first, then
/// room ID so the list is stable.
fn sort_rooms(rooms: &mut [RoomListItem]) {
    rooms.sort_by(|a, b| {
        section_rank(a)
            .cmp(&section_rank(b))
            .then_with(|| recency_score(a).cmp(&recency_score(b)))
            .then_with(|| match (a.latest_event_ts, b.latest_event_ts) {
                (Some(x), Some(y)) => y.cmp(&x),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            })
            .then_with(|| a.room_id.cmp(&b.room_id))
    });
}

/// Display name resolution, element-web style: canonical alias wins, then
/// the `m.room.name` event, then the DM peer's display name, then the room
/// ID as a last resort.
fn resolve_name<M>(
    room: &matrix_sdk::Room,
    members: &[M],
    own_user_id: &UserId,
    is_dm: bool,
) -> String
where
    M: Deref<Target = matrix_sdk::BaseRoomMember>,
{
    if let Some(alias) = room.canonical_alias() {
        return alias.to_string();
    }
    if let Some(name) = room.name() {
        return name.to_owned();
    }
    if is_dm {
        let peer = members
            .iter()
            .filter(|member| member.user_id() != own_user_id)
            .min_by(|a, b| a.user_id().cmp(b.user_id()));
        if let Some(peer) = peer {
            return peer
                .display_name()
                .unwrap_or_else(|| peer.user_id().as_str())
                .to_owned();
        }
    }
    room.room_id().to_string()
}

/// Element-web's section order: invites and favourites pinned top, low
/// priority pinned bottom, people (DMs) and plain rooms in between.
fn section_rank(item: &RoomListItem) -> u8 {
    if item.is_invite {
        0
    } else if item.is_favourite {
        1
    } else if item.is_low_priority {
        4
    } else if item.is_dm {
        2
    } else {
        3
    }
}

/// Element-web's recency sorter scores low-priority rooms below normal
/// ones; muted rooms sink further (mute lands in Phase 11).
fn recency_score(item: &RoomListItem) -> u8 {
    if item.is_low_priority { 2 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::{MockHomeserver, signed_in_client};
    use matrix_sdk::config::SyncSettings;

    const SYNC_PATH: &str = "/_matrix/client/v3/sync";

    /// A joined encrypted room with a name, topic, two members and server
    /// unread counts, plus an invite.
    const BASIC_SYNC: &str = r#"{
        "next_batch": "s1",
        "rooms": {
            "join": {
                "!general:example.org": {
                    "state": { "events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$create", "origin_server_ts": 1000},
                        {"type": "m.room.name", "state_key": "", "sender": "@alice:example.org",
                         "content": {"name": "General"},
                         "event_id": "$name", "origin_server_ts": 1001},
                        {"type": "m.room.topic", "state_key": "", "sender": "@alice:example.org",
                         "content": {"topic": "Everything"},
                         "event_id": "$topic", "origin_server_ts": 1002},
                        {"type": "m.room.encryption", "state_key": "", "sender": "@alice:example.org",
                         "content": {"algorithm": "m.megolm.v1.aes-sha2"},
                         "event_id": "$enc", "origin_server_ts": 1003},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@alice:example.org",
                         "content": {"membership": "join"},
                         "event_id": "$m1", "origin_server_ts": 1004},
                        {"type": "m.room.member", "state_key": "@bob:example.org",
                         "sender": "@bob:example.org",
                         "content": {"membership": "join", "displayname": "Bob"},
                         "event_id": "$m2", "origin_server_ts": 1005}
                    ]},
                    "timeline": {"events": [], "limited": false},
                    "unread_notifications": {"highlight_count": 2, "notification_count": 5}
                }
            },
            "invite": {
                "!party:example.org": {
                    "invite_state": { "events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@bob:example.org",
                         "content": {"creator": "@bob:example.org", "room_version": "10"},
                         "event_id": "$icreate", "origin_server_ts": 2000},
                        {"type": "m.room.name", "state_key": "", "sender": "@bob:example.org",
                         "content": {"name": "Party"},
                         "event_id": "$iname", "origin_server_ts": 2001},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@bob:example.org",
                         "content": {"membership": "invite"},
                         "event_id": "$im1", "origin_server_ts": 2002}
                    ]}
                }
            }
        }
    }"#;

    #[tokio::test]
    async fn snapshot_reports_rooms_with_badges() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, BASIC_SYNC);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();

        let snapshot = build_room_list(&client).await.unwrap();
        assert_eq!(snapshot.rooms.len(), 2);

        let general = snapshot
            .rooms
            .iter()
            .find(|room| room.room_id == "!general:example.org")
            .expect("general room");
        assert_eq!(general.name, "General");
        assert_eq!(general.topic.as_deref(), Some("Everything"));
        assert!(general.is_encrypted);
        assert_eq!(general.member_count, 2);
        assert_eq!(general.mention_count, 2);
        assert_eq!(general.notification_count, 5);
        assert!(!general.is_dm);
        assert!(!general.is_invite);
        assert!(!general.is_favourite);
        assert!(!general.is_public);

        let party = snapshot
            .rooms
            .iter()
            .find(|room| room.room_id == "!party:example.org")
            .expect("party room");
        assert!(party.is_invite);
        assert_eq!(party.name, "Party");

        // Invites sort before joined rooms.
        assert_eq!(snapshot.rooms[0].room_id, "!party:example.org");
    }

    /// Tagged, DM and aliased rooms; sections and tags arrive via account
    /// data (`m.tag` per room, `m.direct` globally).
    const TAGGED_SYNC: &str = r##"{
        "next_batch": "s1",
        "rooms": {
            "join": {
                "!fav:example.org": {
                    "state": {"events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$fc", "origin_server_ts": 1000},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@alice:example.org",
                         "content": {"membership": "join"},
                         "event_id": "$fm1", "origin_server_ts": 1001}
                    ]},
                    "timeline": {"events": [], "limited": false},
                    "account_data": {"events": [
                        {"type": "m.tag", "content": {"tags": {"m.favourite": {}}}}
                    ]}
                },
                "!dm:example.org": {
                    "state": {"events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@bob:example.org",
                         "content": {"creator": "@bob:example.org", "room_version": "10"},
                         "event_id": "$dc", "origin_server_ts": 2000},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@alice:example.org",
                         "content": {"membership": "join"},
                         "event_id": "$dm1", "origin_server_ts": 2001},
                        {"type": "m.room.member", "state_key": "@bob:example.org",
                         "sender": "@bob:example.org",
                         "content": {"membership": "join", "displayname": "Bob"},
                         "event_id": "$dm2", "origin_server_ts": 2002}
                    ]},
                    "timeline": {"events": [], "limited": false}
                },
                "!alpha:example.org": {
                    "state": {"events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$ac", "origin_server_ts": 3000},
                        {"type": "m.room.canonical_alias", "state_key": "", "sender": "@alice:example.org",
                         "content": {"alias": "#alpha:example.org"},
                         "event_id": "$aa", "origin_server_ts": 3001},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@alice:example.org",
                         "content": {"membership": "join"},
                         "event_id": "$am1", "origin_server_ts": 3002}
                    ]},
                    "timeline": {"events": [], "limited": false}
                },
                "!low:example.org": {
                    "state": {"events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$lc", "origin_server_ts": 4000},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@alice:example.org",
                         "content": {"membership": "join"},
                         "event_id": "$lm1", "origin_server_ts": 4001}
                    ]},
                    "timeline": {"events": [], "limited": false},
                    "account_data": {"events": [
                        {"type": "m.tag", "content": {"tags": {"m.lowpriority": {}}}}
                    ]}
                }
            }
        },
        "account_data": {"events": [
            {"type": "m.direct", "content": {"@bob:example.org": ["!dm:example.org"]}}
        ]}
    }"##;

    /// Left, space and tombstoned rooms never reach the list.
    const EXCLUDED_SYNC: &str = r#"{
        "next_batch": "s1",
        "rooms": {
            "join": {
                "!keep:example.org": {
                    "state": {"events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$kc", "origin_server_ts": 1000},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@alice:example.org",
                         "content": {"membership": "join"},
                         "event_id": "$km1", "origin_server_ts": 1001}
                    ]},
                    "timeline": {"events": [], "limited": false}
                },
                "!space:example.org": {
                    "state": {"events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10",
                                     "type": "m.space"},
                         "event_id": "$sc", "origin_server_ts": 2000}
                    ]},
                    "timeline": {"events": [], "limited": false}
                },
                "!dead:example.org": {
                    "state": {"events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$tc", "origin_server_ts": 3000},
                        {"type": "m.room.tombstone", "state_key": "", "sender": "@alice:example.org",
                         "content": {"body": "This room has been replaced",
                                     "replacement_room": "!new:example.org"},
                         "event_id": "$tt", "origin_server_ts": 3001}
                    ]},
                    "timeline": {"events": [], "limited": false}
                }
            },
            "leave": {
                "!gone:example.org": {
                    "state": {"events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$gc", "origin_server_ts": 4000},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@alice:example.org",
                         "content": {"membership": "leave"},
                         "event_id": "$gm1", "origin_server_ts": 4001}
                    ]},
                    "timeline": {"events": [], "limited": false}
                }
            }
        }
    }"#;

    fn item(room_id: &str) -> RoomListItem {
        RoomListItem {
            room_id: room_id.to_owned(),
            name: room_id.to_owned(),
            avatar_url: None,
            topic: None,
            member_count: 0,
            is_encrypted: false,
            is_dm: false,
            is_favourite: false,
            is_low_priority: false,
            is_invite: false,
            is_public: false,
            mention_count: 0,
            notification_count: 0,
            unread_count: 0,
            is_marked_unread: false,
            latest_event_ts: None,
        }
    }

    #[test]
    fn sort_orders_sections_then_recency() {
        let mut rooms = vec![
            item("!low"),
            item("!zeta"),
            item("!dm"),
            item("!invite"),
            item("!fav"),
            item("!alpha"),
        ];
        rooms[0].is_low_priority = true;
        rooms[1].latest_event_ts = Some(2000);
        rooms[2].is_dm = true;
        rooms[3].is_invite = true;
        rooms[4].is_favourite = true;
        rooms[5].latest_event_ts = Some(1000);

        sort_rooms(&mut rooms);

        let order: Vec<&str> = rooms.iter().map(|room| room.room_id.as_str()).collect();
        assert_eq!(
            order,
            vec!["!invite", "!fav", "!dm", "!zeta", "!alpha", "!low"]
        );
    }

    #[test]
    fn sort_puts_undated_rooms_last_and_breaks_ties_by_id() {
        let mut rooms = vec![item("!a"), item("!b"), item("!d"), item("!c")];
        rooms[0].latest_event_ts = Some(500);
        rooms[1].latest_event_ts = Some(900);
        // !c and !d have no timestamp.

        sort_rooms(&mut rooms);

        let order: Vec<&str> = rooms.iter().map(|room| room.room_id.as_str()).collect();
        assert_eq!(order, vec!["!b", "!a", "!c", "!d"]);
    }

    #[tokio::test]
    async fn sections_and_tags_from_sync() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, TAGGED_SYNC);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();

        let snapshot = build_room_list(&client).await.unwrap();
        let order: Vec<&str> = snapshot
            .rooms
            .iter()
            .map(|room| room.room_id.as_str())
            .collect();
        assert_eq!(
            order,
            vec![
                "!fav:example.org",
                "!dm:example.org",
                "!alpha:example.org",
                "!low:example.org"
            ]
        );

        let find = |id: &str| {
            snapshot
                .rooms
                .iter()
                .find(|room| room.room_id == id)
                .unwrap_or_else(|| panic!("missing room {id}"))
        };
        assert!(find("!fav:example.org").is_favourite);
        assert!(find("!low:example.org").is_low_priority);

        let dm = find("!dm:example.org");
        assert!(dm.is_dm);
        // No name on the room: the DM peer's display name stands in.
        assert_eq!(dm.name, "Bob");
        assert_eq!(dm.member_count, 2);

        // Canonical alias wins over the room ID.
        assert_eq!(find("!alpha:example.org").name, "#alpha:example.org");
    }

    #[tokio::test]
    async fn hides_left_space_and_tombstoned_rooms() {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, EXCLUDED_SYNC);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();

        let snapshot = build_room_list(&client).await.unwrap();
        let order: Vec<&str> = snapshot
            .rooms
            .iter()
            .map(|room| room.room_id.as_str())
            .collect();
        assert_eq!(order, vec!["!keep:example.org"]);
    }
}

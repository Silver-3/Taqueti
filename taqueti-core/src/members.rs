//! The room's member list — element's People panel data: members with
//! their resolved roles and the moderation gates the viewer holds over
//! each row, plus the moderation actions themselves.

use matrix_sdk::{Client, Room, RoomMemberships, room::RoomMemberRole};
use ruma::{RoomId, UserId, events::room::member::MembershipState};
use serde::Serialize;
use thiserror::Error;

/// One member-panel row, with its role and the moderation gates the
/// viewer holds over it precomputed — the UI only renders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemberInfo {
    pub user_id: String,
    pub display_name: Option<String>,
    /// Element's badge tier: creator, admin, moderator, or user.
    pub role: String,
    /// The member's presence state — "online", "unavailable",
    /// "offline", or "unknown" — or `None` when the homeserver gave
    /// no answer; the presence module pulls it after the list builds.
    pub presence: Option<String>,
    pub is_invited: bool,
    pub is_self: bool,
    pub can_kick: bool,
    pub can_ban: bool,
    pub can_invite: bool,
}

/// Why the member list or a moderation action failed.
#[derive(Debug, Error)]
pub enum MembersError {
    #[error("that room is not known to the client")]
    UnknownRoom(String),
    #[error("that is not a room ID")]
    InvalidRoom(String),
    #[error("that is not a user address")]
    InvalidUser(String),
    #[error("the member operation failed: {0}")]
    Server(String),
}

/// The room's members as element's People panel lists them — joined and
/// invited — sorted power level descending then name, with every row's
/// moderation gates resolved against the viewer.
pub async fn list_members(client: &Client, room_id: &str) -> Result<Vec<MemberInfo>, MembersError> {
    let room = panel_room(client, room_id).await?;
    let mut members = room
        .members(RoomMemberships::JOIN | RoomMemberships::INVITE)
        .await
        .map_err(|source| MembersError::Server(source.to_string()))?;
    let power_levels = room.power_levels_or_default().await;
    let own = client
        .user_id()
        .ok_or_else(|| MembersError::Server("the client does not know its user".to_string()))?;

    // Element sorts by presence first; taqueti's presence arrives
    // after the list builds (a pull, not a sync stream), so the sort
    // stands on what the list knows: power level descending, then name.
    members.sort_by(|a, b| {
        b.power_level()
            .cmp(&a.power_level())
            .then_with(|| a.name().to_lowercase().cmp(&b.name().to_lowercase()))
    });

    Ok(members
        .iter()
        .map(|member| {
            let user = member.user_id();
            MemberInfo {
                user_id: user.to_string(),
                display_name: member.display_name().map(str::to_owned),
                role: role_name(member.suggested_role_for_power_level()).to_string(),
                presence: None,
                is_invited: *member.membership() == MembershipState::Invite,
                is_self: user == own,
                can_kick: power_levels.user_can_kick_user(own, user),
                can_ban: power_levels.user_can_ban_user(own, user),
                can_invite: power_levels.user_can_invite(own),
            }
        })
        .collect())
}

/// Kick a member — element's "Remove from room", or "Disinvite from
/// room" for an invite; element reuses the kick for both.
pub async fn kick_member(
    client: &Client,
    room_id: &str,
    user_id: &str,
    reason: Option<&str>,
) -> Result<(), MembersError> {
    let room = panel_room(client, room_id).await?;
    let user = parse_user(user_id)?;
    room.kick_user(user, reason)
        .await
        .map_err(|source| MembersError::Server(source.to_string()))
}

/// Ban a member — element's "Ban from room", reason included.
pub async fn ban_member(
    client: &Client,
    room_id: &str,
    user_id: &str,
    reason: Option<&str>,
) -> Result<(), MembersError> {
    let room = panel_room(client, room_id).await?;
    let user = parse_user(user_id)?;
    room.ban_user(user, reason)
        .await
        .map_err(|source| MembersError::Server(source.to_string()))
}

/// Invite a user by address — the panel's invite button's one field.
pub async fn invite_member(
    client: &Client,
    room_id: &str,
    user_id: &str,
) -> Result<(), MembersError> {
    let room = panel_room(client, room_id).await?;
    let user = parse_user(user_id)?;
    room.invite_user_by_id(user)
        .await
        .map_err(|source| MembersError::Server(source.to_string()))
}

fn role_name(role: RoomMemberRole) -> &'static str {
    match role {
        RoomMemberRole::Creator => "creator",
        RoomMemberRole::Administrator => "admin",
        RoomMemberRole::Moderator => "moderator",
        RoomMemberRole::User => "user",
    }
}

fn parse_user(user_id: &str) -> Result<&UserId, MembersError> {
    <&UserId>::try_from(user_id.trim())
        .map_err(|source| MembersError::InvalidUser(source.to_string()))
}

async fn panel_room(client: &Client, room_id: &str) -> Result<Room, MembersError> {
    let id =
        RoomId::parse(room_id).map_err(|source| MembersError::InvalidRoom(source.to_string()))?;
    client
        .get_room(&id)
        .ok_or_else(|| MembersError::UnknownRoom(room_id.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::{self, MockHomeserver};

    const SYNC_PATH: &str = "/_matrix/client/v3/sync";
    const ROOMS_PATH: &str = "/_matrix/client/v3/rooms/";

    /// Alice (100), Bob (50), and Carol (0) joined "!general:example.org"
    /// with kick/ban at 50 and invites open to everyone; Dave is invited.
    const MEMBER_SYNC: &str = r#"{
        "next_batch": "s1",
        "rooms": {
            "join": {
                "!general:example.org": {
                    "state": { "events": [
                        {"type": "m.room.create", "state_key": "", "sender": "@alice:example.org",
                         "content": {"creator": "@alice:example.org", "room_version": "10"},
                         "event_id": "$c", "origin_server_ts": 1},
                        {"type": "m.room.power_levels", "state_key": "", "sender": "@alice:example.org",
                         "content": {"users": {"@alice:example.org": 100, "@bob:example.org": 50,
                                               "@carol:example.org": 0, "@dave:example.org": 0},
                                     "events_default": 50, "kick": 50, "ban": 50, "invite": 0},
                         "event_id": "$pl", "origin_server_ts": 2},
                        {"type": "m.room.member", "state_key": "@alice:example.org",
                         "sender": "@alice:example.org",
                         "content": {"membership": "join", "displayname": "Alice"},
                         "event_id": "$ma", "origin_server_ts": 3},
                        {"type": "m.room.member", "state_key": "@bob:example.org",
                         "sender": "@bob:example.org",
                         "content": {"membership": "join", "displayname": "Bob"},
                         "event_id": "$mb", "origin_server_ts": 4},
                        {"type": "m.room.member", "state_key": "@carol:example.org",
                         "sender": "@carol:example.org",
                         "content": {"membership": "join"},
                         "event_id": "$mc", "origin_server_ts": 5},
                        {"type": "m.room.member", "state_key": "@dave:example.org",
                         "sender": "@alice:example.org",
                         "content": {"membership": "invite", "displayname": "Dave"},
                         "event_id": "$md", "origin_server_ts": 6}
                    ]},
                    "timeline": {"events": [], "limited": false}
                }
            },
            "invite": {}
        }
    }"#;

    async fn synced_client(mock: &MockHomeserver) -> matrix_sdk::Client {
        mock.route(SYNC_PATH, 200, MEMBER_SYNC);
        let client = mock_hs::signed_in_client(&mock.base_url()).await;
        client
            .sync_once(matrix_sdk::config::SyncSettings::default())
            .await
            .unwrap();
        client
    }

    /// The `/members` chunk element's fetch lands: the same four members
    /// the sync state carries.
    const MEMBERS_CHUNK: &str = r#"{
        "chunk": [
            {"type": "m.room.member", "state_key": "@alice:example.org",
             "sender": "@alice:example.org",
             "content": {"membership": "join", "displayname": "Alice"},
             "event_id": "$ma", "origin_server_ts": 3},
            {"type": "m.room.member", "state_key": "@bob:example.org",
             "sender": "@bob:example.org",
             "content": {"membership": "join", "displayname": "Bob"},
             "event_id": "$mb", "origin_server_ts": 4},
            {"type": "m.room.member", "state_key": "@carol:example.org",
             "sender": "@carol:example.org",
             "content": {"membership": "join"},
             "event_id": "$mc", "origin_server_ts": 5},
            {"type": "m.room.member", "state_key": "@dave:example.org",
             "sender": "@alice:example.org",
             "content": {"membership": "invite", "displayname": "Dave"},
             "event_id": "$md", "origin_server_ts": 6}
        ]
    }"#;

    #[tokio::test]
    async fn list_members_orders_by_power_then_resolves_roles_and_gates() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;
        // The member fetch element's panel triggers; the sync state only
        // carried the viewer's own membership.
        mock.route_prefix(ROOMS_PATH, 200, MEMBERS_CHUNK);

        let members = list_members(&client, "!general:example.org").await.unwrap();
        let ids: Vec<&str> = members.iter().map(|m| m.user_id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "@alice:example.org",
                "@bob:example.org",
                "@carol:example.org",
                "@dave:example.org"
            ]
        );

        let alice = &members[0];
        assert_eq!(alice.display_name.as_deref(), Some("Alice"));
        assert_eq!(alice.role, "admin");
        assert!(alice.is_self);
        assert!(!alice.is_invited);
        // Nobody affects themselves, the panel hides it.
        assert!(!alice.can_kick);
        assert!(!alice.can_ban);

        assert_eq!(members[1].role, "moderator");
        assert_eq!(members[2].role, "user");
        // Alice's gates hold over everyone below her.
        assert!(members[2].can_kick && members[2].can_ban);

        let dave = &members[3];
        assert!(dave.is_invited);
        assert_eq!(dave.display_name.as_deref(), Some("Dave"));
        // Every row carries the viewer's invite permission (open here).
        assert!(dave.can_invite);
    }

    #[tokio::test]
    async fn kick_member_carries_the_reason() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;
        mock.route_prefix(ROOMS_PATH, 200, "{}");

        kick_member(
            &client,
            "!general:example.org",
            "@carol:example.org",
            Some("spam"),
        )
        .await
        .unwrap();

        let requests = mock.requests_for(ROOMS_PATH);
        assert_eq!(requests.len(), 1);
        assert!(requests[0].path.ends_with("/kick"), "{}", requests[0].path);
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["user_id"], "@carol:example.org");
        assert_eq!(body["reason"], "spam");
    }

    #[tokio::test]
    async fn ban_member_carries_the_reason() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;
        mock.route_prefix(ROOMS_PATH, 200, "{}");

        ban_member(&client, "!general:example.org", "@carol:example.org", None)
            .await
            .unwrap();

        let requests = mock.requests_for(ROOMS_PATH);
        assert_eq!(requests.len(), 1);
        assert!(requests[0].path.ends_with("/ban"), "{}", requests[0].path);
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["user_id"], "@carol:example.org");
        assert!(body["reason"].is_null());
    }

    #[tokio::test]
    async fn invite_member_sends_the_user() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;
        mock.route_prefix(ROOMS_PATH, 200, "{}");

        invite_member(&client, "!general:example.org", "@erin:example.org")
            .await
            .unwrap();

        let requests = mock.requests_for(ROOMS_PATH);
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].path.ends_with("/invite"),
            "{}",
            requests[0].path
        );
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["user_id"], "@erin:example.org");
    }

    #[tokio::test]
    async fn member_operations_reject_bad_rooms_and_users() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;

        assert!(matches!(
            list_members(&client, "!unknown:example.org")
                .await
                .unwrap_err(),
            MembersError::UnknownRoom(_)
        ));
        assert!(matches!(
            kick_member(&client, "!general:example.org", "carol", None)
                .await
                .unwrap_err(),
            MembersError::InvalidUser(_)
        ));
        assert!(matches!(
            ban_member(&client, "general", "@carol:example.org", None)
                .await
                .unwrap_err(),
            MembersError::InvalidRoom(_)
        ));
    }

    #[tokio::test]
    async fn moderation_reports_server_errors() {
        let mock = MockHomeserver::start();
        let client = synced_client(&mock).await;
        mock.route_prefix(
            ROOMS_PATH,
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"you are not allowed to kick"}"#,
        );

        let err = kick_member(&client, "!general:example.org", "@carol:example.org", None)
            .await
            .unwrap_err();
        assert!(matches!(err, MembersError::Server(_)), "{err:?}");
    }
}

//! Presence, best effort: sliding sync carries no presence channel —
//! MSC4186 defines none, and element-web loses presence in that mode
//! too — so taqueti pulls each member's state from the homeserver's
//! presence API instead. Member lists are read on every sync tick; the
//! cache's TTL keeps that from becoming a request per member per tick.
//! A homeserver with presence disabled answers with an error — those
//! rows simply show no dot.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use matrix_sdk::Client;
use ruma::{OwnedUserId, presence::PresenceState};

use crate::members::MemberInfo;

/// How long a pulled presence stays fresh before the next fetch.
const PRESENCE_TTL: Duration = Duration::from_secs(120);

/// A pulled answer: the member's state name, or `None` when the
/// homeserver refused (presence disabled, or the user unknown). Both
/// answers cache for the TTL — a room without presence should not
/// re-fetch on every sync tick.
struct PresenceEntry {
    fetched: Instant,
    state: Option<String>,
}

/// Presence answers by user ID, shared across member-list reads.
#[derive(Default)]
pub struct PresenceCache {
    entries: HashMap<String, PresenceEntry>,
}

/// Stamp each member's presence: pull fresh states from the homeserver
/// in parallel as cache entries expire, then copy the cached answers —
/// fresh or expired-but-not-yet-refetched — onto the rows. A row whose
/// state stayed unknown carries `None`, and the panel shows no dot.
pub async fn enrich_members(
    client: &Client,
    cache: &mut PresenceCache,
    members: &mut [MemberInfo],
) {
    let now = Instant::now();
    let stale: Vec<String> = members
        .iter()
        .map(|member| member.user_id.clone())
        .filter(|user_id| {
            cache
                .entries
                .get(user_id)
                .is_none_or(|entry| now.duration_since(entry.fetched) >= PRESENCE_TTL)
        })
        .collect();

    let fetched = join_all(stale.iter().map(|user_id| async move {
        let Ok(user_id) = user_id.parse::<OwnedUserId>() else {
            return None;
        };
        match client.fetch_presence(&user_id).await {
            Ok(response) => Some(state_name(&response.presence).to_owned()),
            Err(_) => None,
        }
    }))
    .await;

    for (user_id, state) in stale.into_iter().zip(fetched) {
        cache.entries.insert(
            user_id,
            PresenceEntry {
                fetched: now,
                state,
            },
        );
    }

    for member in members.iter_mut() {
        member.presence = cache
            .entries
            .get(&member.user_id)
            .and_then(|entry| entry.state.clone());
    }
}

/// Element's presence states, as the panel's dots show them.
fn state_name(state: &PresenceState) -> &'static str {
    match state {
        PresenceState::Online => "online",
        PresenceState::Unavailable => "unavailable",
        PresenceState::Offline => "offline",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::{MockHomeserver, signed_in_client};

    fn member(user_id: &str) -> MemberInfo {
        MemberInfo {
            user_id: user_id.to_string(),
            display_name: None,
            role: "user".to_string(),
            is_invited: false,
            is_self: false,
            can_kick: false,
            can_ban: false,
            can_invite: false,
            presence: None,
        }
    }

    #[tokio::test]
    async fn presence_pulls_each_member_once_and_caches_the_answer() {
        let mock = MockHomeserver::start();
        mock.route(
            "/_matrix/client/v3/presence/@bob:example.org/status",
            200,
            r#"{"presence":"online"}"#,
        );
        // Carol has no route: the homeserver's refusal caches like any
        // other answer, so her row shows no dot without re-fetching.
        let client = signed_in_client(&mock.base_url()).await;
        let mut members = vec![member("@bob:example.org"), member("@carol:example.org")];

        let mut cache = PresenceCache::default();
        enrich_members(&client, &mut cache, &mut members).await;
        assert_eq!(members[0].presence.as_deref(), Some("online"));
        assert_eq!(members[1].presence, None);
        assert_eq!(mock.requests_for("/_matrix/client/v3/presence/").len(), 2);

        // A later member-list read answers from the cache: fresh rows
        // get the cached states without new requests.
        let mut members = vec![member("@bob:example.org"), member("@carol:example.org")];
        enrich_members(&client, &mut cache, &mut members).await;
        assert_eq!(members[0].presence.as_deref(), Some("online"));
        assert_eq!(members[1].presence, None);
        assert_eq!(mock.requests_for("/_matrix/client/v3/presence/").len(), 2);
    }

    #[tokio::test]
    async fn presence_states_map_to_the_panel_names() {
        let mock = MockHomeserver::start();
        mock.route(
            "/_matrix/client/v3/presence/@bob:example.org/status",
            200,
            r#"{"presence":"unavailable"}"#,
        );
        mock.route(
            "/_matrix/client/v3/presence/@carol:example.org/status",
            200,
            r#"{"presence":"offline"}"#,
        );
        let client = signed_in_client(&mock.base_url()).await;
        let mut members = vec![member("@bob:example.org"), member("@carol:example.org")];

        let mut cache = PresenceCache::default();
        enrich_members(&client, &mut cache, &mut members).await;
        assert_eq!(members[0].presence.as_deref(), Some("unavailable"));
        assert_eq!(members[1].presence.as_deref(), Some("offline"));
    }
}

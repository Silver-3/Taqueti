//! Space tree: spaces as folders in the sidebar.
//!
//! The tree comes from `m.space.child` state events — each space room
//! advertises its children (rooms and sub-spaces). Selecting a node
//! filters the room list to the rooms under that space; element-web shows
//! a room under any of its ancestor spaces, so the filter is hierarchical
//! (rooms in nested spaces count too).

use std::collections::{BTreeSet, HashMap, VecDeque};

use matrix_sdk::{Client, RoomState};
use ruma::{OwnedRoomId, RoomId, events::space::child::SpaceChildEventContent, room::RoomType};
use serde::Serialize;

/// A space in the sidebar tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpaceNode {
    pub space_id: String,
    pub name: String,
    pub avatar_url: Option<String>,
    /// Sub-spaces directly beneath this one, sorted by name.
    pub children: Vec<SpaceNode>,
}

#[derive(Debug, thiserror::Error)]
pub enum SpacesError {
    #[error("not signed in")]
    NotLoggedIn,
    #[error(transparent)]
    Sdk(#[from] matrix_sdk::Error),
}

/// The joined spaces we know about and their `m.space.child` edges.
struct SpaceGraph {
    spaces: HashMap<OwnedRoomId, matrix_sdk::Room>,
    /// parent space ID -> child room/space IDs, sorted.
    children: HashMap<OwnedRoomId, Vec<OwnedRoomId>>,
}

async fn collect_graph(client: &Client) -> Result<SpaceGraph, SpacesError> {
    let mut spaces = HashMap::new();
    let mut children = HashMap::new();

    for room in client.rooms() {
        if room.state() != RoomState::Joined {
            continue;
        }
        if !matches!(room.room_type(), Some(RoomType::Space)) {
            continue;
        }

        let mut kids = Vec::new();
        for event in room
            .get_state_events_static::<SpaceChildEventContent>()
            .await?
        {
            let Ok(deserialized) = event.deserialize() else {
                continue;
            };
            if let Some(sync) = deserialized.as_sync() {
                kids.push(sync.state_key().to_owned());
            }
        }
        kids.sort();
        kids.dedup();

        let room_id = room.room_id().to_owned();
        spaces.insert(room_id.clone(), room);
        children.insert(room_id, kids);
    }

    Ok(SpaceGraph { spaces, children })
}

/// Build the space tree: roots are the spaces without a parent among the
/// joined spaces. A space listed by several parents appears once, under
/// the lexicographically smallest parent, so multi-homed spaces don't
/// duplicate.
pub async fn build_space_tree(client: &Client) -> Result<Vec<SpaceNode>, SpacesError> {
    let graph = collect_graph(client).await?;

    // One parent per space, chosen deterministically.
    let mut parent_of: HashMap<OwnedRoomId, OwnedRoomId> = HashMap::new();
    for (parent, kids) in &graph.children {
        for kid in kids {
            if !graph.spaces.contains_key(kid) {
                continue;
            }
            match parent_of.get(kid) {
                Some(current) if current <= parent => {}
                _ => {
                    parent_of.insert(kid.clone(), parent.clone());
                }
            }
        }
    }

    let mut roots: Vec<OwnedRoomId> = graph
        .spaces
        .keys()
        .filter(|id| !parent_of.contains_key(*id))
        .cloned()
        .collect();
    roots.sort();

    let mut built = BTreeSet::new();
    let mut nodes = Vec::new();
    for root in roots {
        if let Some(node) = build_node(&graph, &root, &mut built) {
            nodes.push(node);
        }
    }
    Ok(nodes)
}

fn build_node(
    graph: &SpaceGraph,
    space_id: &OwnedRoomId,
    built: &mut BTreeSet<OwnedRoomId>,
) -> Option<SpaceNode> {
    // Cycle guard: adversarial `m.space.child` data must not loop forever.
    if !built.insert(space_id.clone()) {
        return None;
    }
    let room = graph.spaces.get(space_id)?;

    let mut children = Vec::new();
    if let Some(kids) = graph.children.get(space_id) {
        for kid in kids {
            if let Some(node) = build_node(graph, kid, built) {
                children.push(node);
            }
        }
    }
    children.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.space_id.cmp(&b.space_id))
    });

    Some(SpaceNode {
        space_id: space_id.to_string(),
        name: space_name(room),
        avatar_url: room.avatar_url().map(|url| url.to_string()),
        children,
    })
}

/// All room IDs under the given space at any depth — the room-list filter
/// for a selected space. Sub-spaces are tree nodes, not rooms, so they
/// don't appear; their rooms do. Unknown spaces yield an empty list.
pub async fn rooms_in_space(
    client: &Client,
    space_id: &RoomId,
) -> Result<Vec<String>, SpacesError> {
    let graph = collect_graph(client).await?;

    let mut rooms = BTreeSet::new();
    let mut queue = VecDeque::new();
    let mut seen = BTreeSet::new();
    if graph.spaces.contains_key(space_id) {
        queue.push_back(space_id.to_owned());
        seen.insert(space_id.to_owned());
    }
    while let Some(current) = queue.pop_front() {
        let Some(kids) = graph.children.get(&current) else {
            continue;
        };
        for kid in kids {
            if graph.spaces.contains_key(kid) {
                if seen.insert(kid.clone()) {
                    queue.push_back(kid.clone());
                }
            } else {
                rooms.insert(kid.to_string());
            }
        }
    }

    Ok(rooms.into_iter().collect())
}

/// Space display name: canonical alias, else `m.room.name`, else the ID.
fn space_name(room: &matrix_sdk::Room) -> String {
    if let Some(alias) = room.canonical_alias() {
        return alias.to_string();
    }
    if let Some(name) = room.name() {
        return name.to_owned();
    }
    room.room_id().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_hs::{MockHomeserver, signed_in_client};
    use matrix_sdk::config::SyncSettings;

    const SYNC_PATH: &str = "/_matrix/client/v3/sync";

    fn state_event(event_type: &str, state_key: &str, content: &str, ts: u64) -> String {
        format!(
            r#"{{"type": "{event_type}", "state_key": "{state_key}",
                 "sender": "@alice:example.org", "content": {content},
                 "event_id": "$e{ts}", "origin_server_ts": {ts}}}"#
        )
    }

    fn create_event(room_type: Option<&str>, ts: u64) -> String {
        let type_field = match room_type {
            Some(t) => format!(r#""room_version": "10", "type": "{t}""#),
            None => r#""room_version": "10""#.to_owned(),
        };
        state_event(
            "m.room.create",
            "",
            &format!(r#"{{"creator": "@alice:example.org", {type_field}}}"#),
            ts,
        )
    }

    fn name_event(name: &str, ts: u64) -> String {
        state_event("m.room.name", "", &format!(r#"{{"name": "{name}"}}"#), ts)
    }

    fn child_event(child: &str, ts: u64) -> String {
        state_event("m.space.child", child, r#"{"via": ["example.org"]}"#, ts)
    }

    fn join_member(ts: u64) -> String {
        state_event(
            "m.room.member",
            "@alice:example.org",
            r#"{"membership": "join"}"#,
            ts,
        )
    }

    /// !root (space) -> !sub (space), !general (room), !dev (space)
    /// !sub -> !backend (room)
    /// !dev -> !frontend (room)
    /// !orphan (space, no parent) -> !loose (room)
    const SPACES_SYNC: &str = r#"{
        "next_batch": "s1",
        "rooms": {
            "join": {
                "!root:example.org": {
                    "state": {"events": [
                        CREATE_ROOT, NAME("Root"), MEMBER,
                        CHILD("!sub:example.org"), CHILD("!general:example.org"), CHILD("!dev:example.org")
                    ]},
                    "timeline": {"events": [], "limited": false}
                },
                "!sub:example.org": {
                    "state": {"events": [
                        CREATE_SUB, NAME("Sub"), MEMBER,
                        CHILD("!backend:example.org")
                    ]},
                    "timeline": {"events": [], "limited": false}
                },
                "!dev:example.org": {
                    "state": {"events": [
                        CREATE_SUB, NAME("Dev"), MEMBER,
                        CHILD("!frontend:example.org")
                    ]},
                    "timeline": {"events": [], "limited": false}
                },
                "!orphan:example.org": {
                    "state": {"events": [
                        CREATE_SUB, NAME("Orphan"), MEMBER,
                        CHILD("!loose:example.org")
                    ]},
                    "timeline": {"events": [], "limited": false}
                },
                "!general:example.org": {
                    "state": {"events": [CREATE_ROOM, NAME("General"), MEMBER]},
                    "timeline": {"events": [], "limited": false}
                },
                "!backend:example.org": {
                    "state": {"events": [CREATE_ROOM, NAME("Backend"), MEMBER]},
                    "timeline": {"events": [], "limited": false}
                },
                "!frontend:example.org": {
                    "state": {"events": [CREATE_ROOM, NAME("Frontend"), MEMBER]},
                    "timeline": {"events": [], "limited": false}
                },
                "!loose:example.org": {
                    "state": {"events": [CREATE_ROOM, NAME("Loose"), MEMBER]},
                    "timeline": {"events": [], "limited": false}
                }
            }
        }
    }"#;

    fn expand(template: &str) -> String {
        template
            .replace("CREATE_ROOT", &create_event(Some("m.space"), 1))
            .replace("CREATE_SUB", &create_event(Some("m.space"), 2))
            .replace("CREATE_ROOM", &create_event(None, 3))
            .replace("NAME(\"Root\")", &name_event("Root", 10))
            .replace("NAME(\"Sub\")", &name_event("Sub", 11))
            .replace("NAME(\"Dev\")", &name_event("Dev", 12))
            .replace("NAME(\"Orphan\")", &name_event("Orphan", 13))
            .replace("NAME(\"General\")", &name_event("General", 14))
            .replace("NAME(\"Backend\")", &name_event("Backend", 15))
            .replace("NAME(\"Frontend\")", &name_event("Frontend", 16))
            .replace("NAME(\"Loose\")", &name_event("Loose", 17))
            .replace("MEMBER", &join_member(20))
            .replace(
                "CHILD(\"!sub:example.org\")",
                &child_event("!sub:example.org", 30),
            )
            .replace(
                "CHILD(\"!general:example.org\")",
                &child_event("!general:example.org", 31),
            )
            .replace(
                "CHILD(\"!dev:example.org\")",
                &child_event("!dev:example.org", 32),
            )
            .replace(
                "CHILD(\"!backend:example.org\")",
                &child_event("!backend:example.org", 33),
            )
            .replace(
                "CHILD(\"!frontend:example.org\")",
                &child_event("!frontend:example.org", 34),
            )
            .replace(
                "CHILD(\"!loose:example.org\")",
                &child_event("!loose:example.org", 35),
            )
    }

    async fn synced_client() -> (MockHomeserver, Client) {
        let mock = MockHomeserver::start();
        mock.route(SYNC_PATH, 200, &expand(SPACES_SYNC));
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();
        (mock, client)
    }

    #[tokio::test]
    async fn tree_nests_subspaces_and_sorts_by_name() {
        let (_mock, client) = synced_client().await;

        let roots = build_space_tree(&client).await.unwrap();
        let ids: Vec<&str> = roots.iter().map(|node| node.space_id.as_str()).collect();
        // !orphan has no parent; !root is the other root.
        assert_eq!(ids, vec!["!orphan:example.org", "!root:example.org"]);

        let root = roots
            .iter()
            .find(|n| n.space_id == "!root:example.org")
            .unwrap();
        assert_eq!(root.name, "Root");
        let child_names: Vec<&str> = root.children.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(child_names, vec!["Dev", "Sub"]);

        let sub = root.children.iter().find(|n| n.name == "Sub").unwrap();
        assert_eq!(sub.children.len(), 0); // !backend is a room, not a node
        assert_eq!(sub.space_id, "!sub:example.org");
    }

    #[tokio::test]
    async fn space_filter_is_hierarchical() {
        let (_mock, client) = synced_client().await;

        let root_room = ruma::room_id!("!root:example.org");
        let mut rooms = rooms_in_space(&client, root_room).await.unwrap();
        rooms.sort();
        assert_eq!(
            rooms,
            vec![
                "!backend:example.org",
                "!frontend:example.org",
                "!general:example.org"
            ]
        );

        let sub_room = ruma::room_id!("!sub:example.org");
        assert_eq!(
            rooms_in_space(&client, sub_room).await.unwrap(),
            vec!["!backend:example.org"]
        );

        // Unknown / non-space rooms yield nothing.
        assert!(
            rooms_in_space(&client, ruma::room_id!("!general:example.org"))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            rooms_in_space(&client, ruma::room_id!("!nope:example.org"))
                .await
                .unwrap()
                .is_empty()
        );
    }
}

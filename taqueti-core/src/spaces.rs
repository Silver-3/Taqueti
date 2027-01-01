//! Space tree: spaces as folders in the sidebar, plus creating spaces
//! and editing their hierarchy.
//!
//! The tree comes from `m.space.child` state events — each space room
//! advertises its children (rooms and sub-spaces). Selecting a node
//! filters the room list to the rooms under that space; element-web shows
//! a room under any of its ancestor spaces, so the filter is hierarchical
//! (rooms in nested spaces count too).

use std::collections::{BTreeSet, HashMap, VecDeque};

use matrix_sdk::{Client, RoomState};
use ruma::{
    OwnedRoomId, RoomId,
    api::client::room::{
        Visibility,
        create_room::v3::{Request as CreateRoomRequest, RoomPreset},
    },
    events::{AnyStateEventContent, space::child::SpaceChildEventContent},
    room::RoomType,
    serde::Raw,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::rooms::CreateRoomError;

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
    #[error("that room ID is not valid: {0}")]
    InvalidRoomId(String),
    #[error("unknown room")]
    UnknownRoom,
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

/// What the space creation form asks for. Spaces are never encrypted, so
/// the room dialog's fields shrink to these.
#[derive(Debug, Clone, Default)]
pub struct CreateSpaceOptions {
    /// The space name — required.
    pub name: String,
    /// The description, if the form got one.
    pub topic: Option<String>,
    /// Public spaces are directory-listed; private ones are invite-only.
    pub is_public: bool,
    /// Full room alias as typed (`#local:domain`); only the local part
    /// travels, and only public spaces carry one.
    pub room_alias: Option<String>,
}

/// Create a space with element's `createSpace` values: the `m.space`
/// creation content is what marks a room a space, admins-only timeline
/// writes keep hidden sync spam out of the room, and history opens up for
/// public spaces while private ones stay invited-only.
pub async fn create_space(
    client: &Client,
    opts: &CreateSpaceOptions,
) -> Result<String, CreateRoomError> {
    let mut request = CreateRoomRequest::new();
    request.name = Some(opts.name.trim().to_owned());
    if let Some(topic) = opts
        .topic
        .as_deref()
        .map(str::trim)
        .filter(|topic| !topic.is_empty())
    {
        request.topic = Some(topic.to_owned());
    }
    request.preset = Some(if opts.is_public {
        RoomPreset::PublicChat
    } else {
        RoomPreset::PrivateChat
    });
    request.visibility = if opts.is_public {
        Visibility::Public
    } else {
        Visibility::Private
    };
    // Only public spaces carry an address, as element's space form does.
    if opts.is_public
        && let Some(alias) = opts
            .room_alias
            .as_deref()
            .map(str::trim)
            .filter(|alias| !alias.is_empty())
    {
        // `#local:domain` — the local part is all that travels; a local
        // part cannot contain a colon, so the cut is always right.
        let local = alias.trim_start_matches('#');
        request.room_alias_name = Some(local.split(':').next().unwrap_or(local).to_owned());
    }
    request.creation_content = Some(raw_content(json!({"type": "m.space"})));
    request.power_level_content_override = Some(raw_content(json!({
        // Only admins write to the timeline, as element's createSpace
        // does; public spaces let members invite, private ones keep
        // invites to admins.
        "events_default": 100,
        "invite": if opts.is_public { 0 } else { 50 },
    })));
    request.initial_state = vec![
        // Element lets guests in by default, spaces included — a private
        // space needs an invite anyway.
        raw_content(json!({
            "type": "m.room.guest_access",
            "state_key": "",
            "content": {"guest_access": "can_join"},
        })),
        // Public spaces open their history to the world; private ones
        // keep it invited-only.
        raw_content(json!({
            "type": "m.room.history_visibility",
            "state_key": "",
            "content": {
                "history_visibility": if opts.is_public { "world_readable" } else { "invited" },
            },
        })),
    ];

    let room = client
        .create_room(request)
        .await
        .map_err(|source| CreateRoomError::Server(source.to_string()))?;
    Ok(room.room_id().to_string())
}

/// Advertise a room as a child of the space. The `via` list routes joins
/// through the child's own homeserver — element offers its full server
/// candidates, and for a room the client already knows, its own server is
/// the one that matters.
pub async fn add_room_to_space(
    client: &Client,
    space_id: &str,
    child_room_id: &str,
) -> Result<(), SpacesError> {
    let space = space_room(client, space_id).await?;
    let child = RoomId::parse(child_room_id)
        .map_err(|source| SpacesError::InvalidRoomId(source.to_string()))?
        .to_owned();
    // A parsed room ID always carries its domain, so via is never empty.
    let via: Vec<ruma::OwnedServerName> = child
        .server_name()
        .map(|server| vec![server.to_owned()])
        .unwrap_or_default();
    space
        .send_state_event_for_key(&child, SpaceChildEventContent::new(via))
        .await?;
    Ok(())
}

/// Stop advertising a room as a child of the space. The spec reads a
/// child event without `via` as no longer a child, so removal sends empty
/// content — element does the same when it unwires a room upgrade.
pub async fn remove_room_from_space(
    client: &Client,
    space_id: &str,
    child_room_id: &str,
) -> Result<(), SpacesError> {
    let space = space_room(client, space_id).await?;
    let child = RoomId::parse(child_room_id)
        .map_err(|source| SpacesError::InvalidRoomId(source.to_string()))?;
    space
        .send_state_event_raw(
            "m.space.child",
            child.as_str(),
            Raw::<AnyStateEventContent>::from_json_string("{}".to_string())
                .expect("empty content serializes"),
        )
        .await?;
    Ok(())
}

fn raw_content<T>(content: Value) -> Raw<T> {
    Raw::from_json_string(content.to_string()).expect("content serializes")
}

async fn space_room(client: &Client, room_id: &str) -> Result<matrix_sdk::Room, SpacesError> {
    let id =
        RoomId::parse(room_id).map_err(|source| SpacesError::InvalidRoomId(source.to_string()))?;
    client.get_room(&id).ok_or(SpacesError::UnknownRoom)
}

/// A direct child of a space, resolved for display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpaceChildInfo {
    pub room_id: String,
    /// The child's display name when the client knows the room; the ID
    /// otherwise.
    pub name: String,
}

/// The space's direct children — rooms and sub-spaces alike — sorted by
/// name. Element's manage view lists the same set from the hierarchy
/// endpoint; taqueti reads the local `m.space.child` state instead, so
/// children the client never joined still appear (by ID) and can be
/// unadvertised.
pub async fn list_space_children(
    client: &Client,
    space_id: &str,
) -> Result<Vec<SpaceChildInfo>, SpacesError> {
    let room = space_room(client, space_id).await?;
    let mut children = Vec::new();
    for event in room
        .get_state_events_static::<SpaceChildEventContent>()
        .await?
    {
        let Ok(deserialized) = event.deserialize() else {
            continue;
        };
        let Some(sync) = deserialized.as_sync() else {
            continue;
        };
        let child_id = sync.state_key();
        let name = client
            .get_room(child_id)
            .map(|child| space_name(&child))
            .unwrap_or_else(|| child_id.to_string());
        children.push(SpaceChildInfo {
            room_id: child_id.to_string(),
            name,
        });
    }
    children.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.room_id.cmp(&b.room_id)));
    Ok(children)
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

    const CREATE_PATH: &str = "/_matrix/client/v3/createRoom";
    const ROOT_STATE: &str = "/_matrix/client/v3/rooms/!root:example.org/state/";

    /// The one createRoom request the mock saw, parsed.
    fn create_request_body(mock: &MockHomeserver) -> Value {
        let requests = mock.requests_for(CREATE_PATH);
        assert_eq!(requests.len(), 1);
        serde_json::from_str(&requests[0].body).expect("JSON request body")
    }

    /// The event types in a create request's initial state.
    fn state_types(body: &Value) -> Vec<String> {
        body["initial_state"]
            .as_array()
            .expect("initial_state array")
            .iter()
            .map(|event| event["type"].as_str().expect("event type").to_string())
            .collect()
    }

    /// The initial-state event of the given type.
    fn state_event_of(body: &Value, event_type: &str) -> Value {
        body["initial_state"]
            .as_array()
            .expect("initial_state array")
            .iter()
            .find(|event| event["type"].as_str() == Some(event_type))
            .expect("event present")
            .clone()
    }

    #[tokio::test]
    async fn create_space_sends_the_element_space_values() {
        let mock = MockHomeserver::start();
        mock.route(CREATE_PATH, 200, r#"{"room_id":"!newspace:example.org"}"#);
        let client = signed_in_client(&mock.base_url()).await;

        let space_id = create_space(
            &client,
            &CreateSpaceOptions {
                name: "Team".to_string(),
                topic: Some("The team space".to_string()),
                is_public: false,
                room_alias: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(space_id, "!newspace:example.org");

        let body = create_request_body(&mock);
        assert_eq!(body["name"], "Team");
        assert_eq!(body["topic"], "The team space");
        assert_eq!(body["preset"], "private_chat");
        // Private visibility is the request's default and rides only when
        // it differs.
        assert!(body["visibility"].is_null());
        assert_eq!(body["creation_content"]["type"], "m.space");
        // Admins write to the timeline; private spaces keep invites to
        // admins.
        assert_eq!(body["power_level_content_override"]["events_default"], 100);
        assert_eq!(body["power_level_content_override"]["invite"], 50);

        let types = state_types(&body);
        assert!(types.contains(&"m.room.guest_access".to_string()));
        // Spaces never encrypt.
        assert!(!types.contains(&"m.room.encryption".to_string()));
        assert_eq!(
            state_event_of(&body, "m.room.guest_access")["content"]["guest_access"],
            "can_join"
        );
        assert_eq!(
            state_event_of(&body, "m.room.history_visibility")["content"]["history_visibility"],
            "invited"
        );
    }

    #[tokio::test]
    async fn create_space_public_opens_history_and_takes_the_alias() {
        let mock = MockHomeserver::start();
        mock.route(CREATE_PATH, 200, r#"{"room_id":"!newspace:example.org"}"#);
        let client = signed_in_client(&mock.base_url()).await;

        create_space(
            &client,
            &CreateSpaceOptions {
                name: "Team".to_string(),
                topic: None,
                is_public: true,
                room_alias: Some("#team:example.org".to_string()),
            },
        )
        .await
        .unwrap();

        let body = create_request_body(&mock);
        assert_eq!(body["preset"], "public_chat");
        assert_eq!(body["visibility"], "public");
        assert_eq!(body["room_alias_name"], "team");
        // Public spaces let members invite, and history opens to the
        // world.
        assert_eq!(body["power_level_content_override"]["invite"], 0);
        assert_eq!(
            state_event_of(&body, "m.room.history_visibility")["content"]["history_visibility"],
            "world_readable"
        );
        assert!(body["topic"].is_null());
    }

    #[tokio::test]
    async fn add_room_to_space_advertises_the_child() {
        let (mock, client) = synced_client().await;
        mock.route(
            &format!("{ROOT_STATE}m.space.child/!newkid:example.org"),
            200,
            r#"{"event_id":"$x"}"#,
        );

        add_room_to_space(&client, "!root:example.org", "!newkid:example.org")
            .await
            .unwrap();

        let requests = mock.requests_for(ROOT_STATE);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "PUT");
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        // The child's own homeserver becomes the routing candidate.
        assert_eq!(body["via"], serde_json::json!(["example.org"]));
    }

    #[tokio::test]
    async fn remove_room_from_space_sends_empty_content() {
        let (mock, client) = synced_client().await;
        mock.route(
            &format!("{ROOT_STATE}m.space.child/!general:example.org"),
            200,
            r#"{"event_id":"$x"}"#,
        );

        remove_room_from_space(&client, "!root:example.org", "!general:example.org")
            .await
            .unwrap();

        let requests = mock.requests_for(ROOT_STATE);
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        // A child event without `via` is no longer a child.
        assert_eq!(body, serde_json::json!({}));
    }

    #[tokio::test]
    async fn hierarchy_rejects_unknown_and_malformed_rooms() {
        let (_mock, client) = synced_client().await;

        assert!(matches!(
            add_room_to_space(&client, "!nope:example.org", "!kid:example.org")
                .await
                .unwrap_err(),
            SpacesError::UnknownRoom
        ));
        assert!(matches!(
            add_room_to_space(&client, "!root:example.org", "not-a-room-id")
                .await
                .unwrap_err(),
            SpacesError::InvalidRoomId(_)
        ));
        assert!(matches!(
            remove_room_from_space(&client, "!root:example.org", "not-a-room-id")
                .await
                .unwrap_err(),
            SpacesError::InvalidRoomId(_)
        ));
    }

    /// Removal sends empty content, and the tree reads children by
    /// deserializing them — a `via`-less event simply drops out.
    #[tokio::test]
    async fn a_child_event_without_via_is_not_a_child() {
        let mock = MockHomeserver::start();
        let sync = format!(
            r#"{{
                "next_batch": "s1",
                "rooms": {{
                    "join": {{
                        "!root:example.org": {{
                            "state": {{"events": [
                                {}, {}, {}
                            ]}},
                            "timeline": {{"events": [], "limited": false}}
                        }}
                    }}
                }}
            }}"#,
            create_event(Some("m.space"), 1),
            join_member(20),
            state_event("m.space.child", "!ghost:example.org", "{}", 30),
        );
        mock.route(SYNC_PATH, 200, &sync);
        let client = signed_in_client(&mock.base_url()).await;
        client.sync_once(SyncSettings::default()).await.unwrap();

        assert!(
            rooms_in_space(&client, ruma::room_id!("!root:example.org"))
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn children_list_resolves_known_names_and_sorts() {
        let (_mock, client) = synced_client().await;

        let children = list_space_children(&client, "!root:example.org")
            .await
            .unwrap();
        let ids: Vec<&str> = children.iter().map(|c| c.room_id.as_str()).collect();
        // Root advertises !sub, !general and !dev; names sort the rows.
        assert_eq!(
            ids,
            vec![
                "!dev:example.org",
                "!general:example.org",
                "!sub:example.org"
            ]
        );
        assert_eq!(children[0].name, "Dev");
        assert_eq!(children[1].name, "General");
        assert_eq!(children[2].name, "Sub");
    }

    #[tokio::test]
    async fn children_list_rejects_unknown_spaces() {
        let (_mock, client) = synced_client().await;

        assert!(matches!(
            list_space_children(&client, "!nope:example.org")
                .await
                .unwrap_err(),
            SpacesError::UnknownRoom
        ));
        assert!(matches!(
            list_space_children(&client, "not-a-room-id")
                .await
                .unwrap_err(),
            SpacesError::InvalidRoomId(_)
        ));
    }
}

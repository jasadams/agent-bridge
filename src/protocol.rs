use serde::{Deserialize, Serialize};

pub const MAX_FRAME: usize = 256 * 1024;

/// Non-empty spelling of the empty "start from the beginning" cursor. Some MCP
/// clients drop empty-string arguments and send invalid JSON, so every cursor
/// whose documented start value is empty also accepts this. It cannot collide
/// with a real cursor, which is base64url of JSON.
pub const START_CURSOR: &str = "start";
pub const MAX_BODY: usize = 64 * 1024;
pub const MAX_REPLY_HOPS: u32 = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Claude,
    Codex,
    #[serde(rename = "opencode")]
    #[value(name = "opencode")]
    OpenCode,
    Inbox,
}

impl std::str::FromStr for Provider {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "opencode" => Ok(Self::OpenCode),
            "inbox" => Ok(Self::Inbox),
            _ => anyhow::bail!("Unknown provider: {value}"),
        }
    }
}

impl Provider {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::Inbox => "inbox",
        }
    }
}

/// Explicit, bounded local event interests; selector-specific fields are strict.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(tag = "event", deny_unknown_fields)]
pub enum EventSelector {
    #[serde(rename = "board.changed")]
    BoardChanged { board: crate::board::Name },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agent {
    pub name: String,
    pub provider: Provider,
    pub session: String,
    pub endpoint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub sender: String,
    pub recipient: String,
    pub recipient_session: String,
    pub body: String,
    pub parent: Option<String>,
    pub hops: u32,
    pub state: String,
    pub detail: Option<String>,
    pub created: i64,
    pub updated: i64,
}

/// One durable lifecycle, exposed as four delivery outcomes. Legacy names stay
/// on disk and peer protocol v1 so old peers can still synchronize history.
pub fn delivery_state(state: &str) -> &'static str {
    match state {
        "queued" | "sending" | "blocked" | "pending" => "pending",
        "submitted" | "acknowledged" | "delivered" => "delivered",
        "failed" | "cancelled" => "failed",
        _ => "unknown",
    }
}

pub(crate) fn delivery_outcome(
    state: &str,
    provider: Option<&str>,
    phase: Option<&str>,
) -> &'static str {
    if (state == "submitted" && !matches!(provider, Some("codex" | "opencode" | "inbox")))
        || (state == "queued" && phase.is_some_and(|phase| phase != "queued"))
        || (state == "sending" && matches!(phase, Some("reconcile" | "legacy" | "uncertain")))
    {
        "unknown"
    } else {
        delivery_state(state)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    TopicPushGet {
        topic: crate::topics::TopicRef,
        agent: crate::topics::AgentRef,
    },
    TopicPushSet {
        topic: crate::topics::TopicRef,
        agent: crate::topics::AgentRef,
        mode: String,
    },
    TopicCreate {
        name: String,
    },
    TopicList {
        #[serde(default)]
        include_archived: bool,
    },
    TopicInspect {
        topic: crate::topics::TopicRef,
    },
    TopicRename {
        topic: crate::topics::TopicRef,
        name: String,
    },
    TopicArchive {
        topic: crate::topics::TopicRef,
    },
    TopicRestore {
        topic: crate::topics::TopicRef,
    },
    TopicPublish {
        topic: crate::topics::TopicRef,
        id: String,
        author: crate::topics::AgentRef,
        body: String,
        #[serde(default)]
        parent: Option<String>,
        #[serde(default)]
        mentions: Vec<crate::topics::AgentRef>,
    },
    TopicRead {
        topic: crate::topics::TopicRef,
        #[serde(default)]
        cursor: Option<String>,
        #[serde(default)]
        before: Option<String>,
        #[serde(default = "topic_limit")]
        limit: usize,
    },
    Register {
        name: String,
        provider: Provider,
        session: String,
        #[serde(default)]
        replace: bool,
    },
    /// Start a Claude SessionStart binding without creating route membership. `orca_session`
    /// is the Orca chat the session runs in, when it runs in one, so a message held for it can
    /// wake the chat.
    ClaudeBind {
        session: String,
        endpoint: String,
        #[serde(default)]
        orca_session: Option<String>,
    },
    /// A Codex thread's start or end hook: `orca_session` is the Orca chat the thread runs in,
    /// when it runs in one, so a message for it can wake the chat. `None` clears the record.
    CodexOrca {
        session: String,
        #[serde(default)]
        orca_session: Option<String>,
    },
    /// End only the matching normalized Claude endpoint, never its replacement.
    ClaudeUnbind {
        session: String,
        endpoint: String,
    },
    #[serde(rename = "opencode_admit")]
    OpenCodeAdmit {
        id: String,
        session: String,
        attempt: String,
    },
    #[serde(rename = "opencode_notice")]
    OpenCodeNotice {
        id: String,
        recipient: String,
        content: String,
        #[serde(default)]
        event_token: Option<String>,
    },
    CodexNotice {
        id: String,
        recipient: String,
        session: String,
        content: String,
        #[serde(default)]
        event_token: Option<String>,
    },
    Unregister {
        name: String,
        session: String,
    },
    List {
        #[serde(default)]
        all: bool,
        #[serde(default = "max_age_days")]
        max_age_days: u32,
    },
    /// Read-only local routing configuration lookup. Never native presence.
    Resolve {
        name: String,
    },
    Send {
        id: String,
        sender: String,
        recipient: String,
        body: String,
        #[serde(default)]
        parent: Option<String>,
    },
    History {
        #[serde(default)]
        agent: Option<String>,
        #[serde(default = "history_limit")]
        limit: usize,
    },
    /// Creation-only incremental history in insertion order. An empty cursor, or `start`, starts a scan.
    HistorySince {
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        cursor: Option<String>,
        #[serde(default = "history_limit")]
        limit: usize,
    },
    Get {
        id: String,
    },
    Retry {
        id: String,
        #[serde(default)]
        allow_duplicate: bool,
    },
    Cancel {
        id: String,
    },
    Pause {
        paused: bool,
    },
    BoardMessageSend {
        request: crate::board_messages::Submission,
    },
    AddBoardMessageInput {
        agent: String,
        board: crate::board::Name,
        expected_revision: String,
        id: String,
        label: String,
    },
    BoardList,
    BoardArchivedList,
    BoardInspect {
        board: crate::board::Name,
        /// Resolve the owner names of message controls (`message_labels`). Resolution reads native
        /// clients, so a caller that polls sets it only when it needs names.
        #[serde(default)]
        labels: bool,
    },
    BoardArchive {
        board: crate::board::Name,
        expected_revision: String,
    },
    BoardRestore {
        board: crate::board::Name,
        expected_revision: String,
    },
    BoardCreate {
        board: crate::board::Name,
    },
    NamedBoardRead {
        board: crate::board::Name,
    },
    NamedBoardUpdate {
        board: crate::board::Name,
        expected_revision: String,
        edits: Vec<crate::board::Edit>,
        #[serde(default)]
        actor: Option<String>,
    },
    Subscribe {
        agent: String,
        events: Vec<EventSelector>,
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        board_revisions: std::collections::BTreeMap<crate::board::Name, String>,
    },
    Unsubscribe {
        agent: String,
        #[serde(default)]
        events: Option<Vec<EventSelector>>,
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        board_revisions: std::collections::BTreeMap<crate::board::Name, String>,
    },
    BoardRead,
    BoardUpdate {
        expected_revision: String,
        edits: Vec<crate::board::Edit>,
        #[serde(default)]
        actor: Option<String>,
    },
    Status,
    // The `monitor_*` op names are the wire contract with a running broker of another version;
    // only the Rust names changed.
    #[serde(rename = "monitor_enable")]
    WebEnable {
        port: u16,
    },
    #[serde(rename = "monitor_disable")]
    WebDisable,
    #[serde(rename = "monitor_status")]
    WebStatus,
    #[serde(rename = "monitor_access")]
    WebAccess,
    Identity,
    MachineShow,
    MachineSetName {
        name: String,
    },
    RelayList,
    RelayAdd {
        address: String,
    },
    RelayRemove {
        peer_id: String,
    },
    PeersList,
    PeerConnections,
    SharedSessions,
    PeerUnshareSession {
        peer: String,
        provider: Provider,
        session: String,
    },
    PeerShare {
        peer: String,
        agent: String,
        shared: bool,
    },
    PeersDiscover,
    NetworkLan {
        #[serde(default)]
        listen: Option<String>,
    },
    ContactCreate {
        seconds: u64,
    },
    ContactConnect {
        link: String,
        use_invite_relays: bool,
        seconds: u64,
    },
    ContactLocation {
        location: String,
        seconds: u64,
    },
    LanPairingOpen {
        seconds: u64,
    },
    LanPairingWatch {
        agent: String,
        #[serde(default)]
        id: Option<String>,
        seconds: u64,
    },
    LanPairingClose,
    LanPairingList,
    LanPairingConnect {
        peer: String,
        #[serde(default)]
        address: Option<String>,
        seconds: u64,
    },
    LanPairingAccept {
        id: String,
    },
    LanPairingConfirm {
        id: String,
        code: String,
    },
    LanPairingCancel {
        id: String,
    },
    PairingOffer {
        seconds: u64,
    },
    PairingJoin {
        token: String,
        fingerprint: String,
        #[serde(default)]
        alias: Option<String>,
    },
    PairingFinish {
        token: String,
        fingerprint: String,
        #[serde(default)]
        alias: Option<String>,
    },
    PairingCancel {
        nonce: String,
    },
    InvitationCreate {
        seconds: u64,
    },
    InvitationAccept {
        token: String,
        fingerprint: String,
        #[serde(default)]
        alias: Option<String>,
    },
    RemoteList,
    RemoteListPeer {
        peer: String,
    },
    NetworkConfigure {
        enabled: bool,
        #[serde(default)]
        listen: Option<String>,
    },
    PeerAddress {
        peer: String,
        address: String,
    },
    PeerPair {
        peer_id: String,
        fingerprint: String,
        #[serde(default)]
        alias: Option<String>,
    },
    PeerGrant {
        peer: String,
        agent: String,
        permission: crate::network::trust::Permission,
        allow: bool,
    },
    PeerRevoke {
        peer: String,
    },
}
impl Request {
    /// Main has no archive lifecycle and keeps its frozen legacy read wire.
    /// Named inspection never falls back to main on an older broker.
    pub fn board_inspect(board: crate::board::Name) -> Self {
        if board.is_main() {
            Self::BoardRead
        } else {
            // Callers of this helper get the same reply as before the flag existed: with owner names.
            Self::BoardInspect {
                board,
                labels: true,
            }
        }
    }

    pub fn board_read(board: crate::board::Name) -> Self {
        if board.is_main() {
            Self::BoardRead
        } else {
            Self::NamedBoardRead { board }
        }
    }
    pub fn board_update(
        board: crate::board::Name,
        expected_revision: String,
        edits: Vec<crate::board::Edit>,
        actor: Option<String>,
    ) -> Self {
        if board.is_main() {
            Self::BoardUpdate {
                expected_revision,
                edits,
                actor,
            }
        } else {
            Self::NamedBoardUpdate {
                board,
                expected_revision,
                edits,
                actor,
            }
        }
    }
}

fn topic_limit() -> usize {
    50
}

fn history_limit() -> usize {
    30
}

fn max_age_days() -> u32 {
    7
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_persisted: Option<bool>,
}

#[derive(Debug)]
pub(crate) struct SendNotPersisted(pub String);

impl std::fmt::Display for SendNotPersisted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for SendNotPersisted {}

impl Response {
    pub fn from_result(result: anyhow::Result<serde_json::Value>) -> Self {
        match result {
            Ok(result) => Self {
                ok: true,
                result: Some(result),
                error: None,
                send_persisted: None,
            },
            Err(error) => Self {
                ok: false,
                result: None,
                error: Some(format!("{error:#}")),
                send_persisted: error.downcast_ref::<SendNotPersisted>().map(|_| false),
            },
        }
    }
}

#[cfg(test)]
mod send_response_tests {
    use super::*;

    #[derive(Deserialize)]
    struct LegacyResponse {
        ok: bool,
        error: Option<String>,
    }

    #[test]
    fn rejection_metadata_preserves_legacy_response_compatibility() {
        let legacy: Response = serde_json::from_str(r#"{"ok":false,"error":"failed"}"#).unwrap();
        assert_eq!(legacy.send_persisted, None);
        let response = Response::from_result(Err(SendNotPersisted("failed".into()).into()));
        let json = serde_json::to_string(&response).unwrap();
        let old: LegacyResponse = serde_json::from_str(&json).unwrap();
        assert!(!old.ok);
        assert_eq!(old.error.as_deref(), Some("failed"));
        assert_eq!(response.send_persisted, Some(false));
    }
}

#[cfg(test)]
mod board_compatibility_tests {
    use super::*;
    use serde_json::json;

    // Frozen old board protocol: unit reads and strict unknown-field handling.
    #[derive(Debug, Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
    enum OldBoardRequest {
        #[serde(rename = "board_read")]
        Read,
        #[serde(rename = "board_update")]
        Update {
            expected_revision: String,
            edits: Vec<crate::board::Edit>,
            #[serde(default)]
            actor: Option<String>,
        },
    }
    fn old_accepts(value: serde_json::Value) -> bool {
        // Consume fields as an old handler would, without executing any side effects.
        match serde_json::from_value::<OldBoardRequest>(value) {
            Ok(OldBoardRequest::Read) => true,
            Ok(OldBoardRequest::Update {
                expected_revision,
                edits,
                actor,
            }) => !expected_revision.is_empty() && !edits.is_empty() && actor.is_none(),
            Err(_) => false,
        }
    }
    #[test]
    fn main_builders_keep_legacy_wire_fixtures() {
        let main = crate::board::Name::default();
        let revision = "0".repeat(64);
        let fixtures = [
            (
                Request::board_read(main.clone()),
                json!({"op":"board_read"}),
            ),
            (
                Request::board_update(
                    main.clone(),
                    revision.clone(),
                    vec![crate::board::Edit::Append { text: "x".into() }],
                    None,
                ),
                json!({"op":"board_update","expected_revision":revision,"edits":[{"op":"append","text":"x"}],"actor":null}),
            ),
        ];
        for (request, fixture) in fixtures {
            assert_eq!(serde_json::to_value(request).unwrap(), fixture);
            assert!(old_accepts(fixture.clone()));
            assert!(serde_json::from_value::<Request>(fixture).is_ok());
        }
    }
    #[test]
    fn old_protocol_stub_rejects_every_distinct_named_operation() {
        let name: crate::board::Name = "release".parse().unwrap();
        for request in [
            Request::board_read(name.clone()),
            Request::board_update(
                name.clone(),
                "0".repeat(64),
                vec![crate::board::Edit::Append {
                    text: "must not reach main".into(),
                }],
                None,
            ),
            Request::BoardCreate { board: name },
            Request::BoardList,
        ] {
            let wire = serde_json::to_value(request).unwrap();
            assert!(!old_accepts(wire.clone()), "{wire}");
            assert!(serde_json::from_value::<Request>(wire).is_ok());
        }
    }
    #[test]
    fn board_request_helpers_keep_their_replies_when_names_are_optional() {
        let named: crate::board::Name = "alpha".parse().unwrap();
        // `board_inspect` always replied with owner names; `board_read` of a named board never did.
        assert!(matches!(
            Request::board_inspect(named.clone()),
            Request::BoardInspect { labels: true, .. }
        ));
        assert!(matches!(
            Request::board_read(named),
            Request::NamedBoardRead { .. }
        ));
        assert!(matches!(
            Request::board_inspect(crate::board::Name::default()),
            Request::BoardRead
        ));
    }
}

#[cfg(test)]
mod web_wire_tests {
    use super::*;
    use serde_json::json;

    // The web requests keep the op names they had as "monitor_*": a CLI and a running broker of
    // different versions must still understand each other. Literal strings, not derived from the
    // Rust names.
    #[test]
    fn web_requests_serialize_to_the_monitor_op_names() {
        let fixtures = [
            (
                Request::WebEnable { port: 4321 },
                json!({"op":"monitor_enable","port":4321}),
            ),
            (Request::WebDisable, json!({"op":"monitor_disable"})),
            (Request::WebStatus, json!({"op":"monitor_status"})),
            (Request::WebAccess, json!({"op":"monitor_access"})),
        ];
        for (request, wire) in fixtures {
            assert_eq!(serde_json::to_value(&request).unwrap(), wire);
            let parsed: Request = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(&parsed).unwrap(), wire);
        }
    }

    #[test]
    fn web_op_names_are_not_accepted_under_the_rust_names() {
        for op in ["web_enable", "web_disable", "web_status", "web_access"] {
            assert!(
                serde_json::from_value::<Request>(json!({"op":op,"port":0})).is_err(),
                "{op} must not be a wire name"
            );
        }
    }
}

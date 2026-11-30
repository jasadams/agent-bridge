use crate::{
    clients::{ConnectorState, NativeState},
    db::Db,
    delivery,
    network::identity::Identity,
    protocol::{Agent, MAX_FRAME, Provider, Request, Response},
};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use serde_json::{Value, json};
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{Notify, Semaphore},
    task::JoinSet,
    time::timeout,
};

// Keep the exact-session concurrency fence until the native worker is joined,
// even when its durable outcome has already been stored.
#[derive(Default)]
struct CodexWorkers(std::collections::HashMap<tokio::task::Id, String>);
impl CodexWorkers {
    fn sessions(&self) -> Vec<String> {
        self.0.values().cloned().collect()
    }
    fn track(&mut self, id: tokio::task::Id, agent: &crate::protocol::Agent) {
        if agent.provider == Provider::Codex {
            self.0.insert(id, agent.session.clone());
        }
    }
    fn completed<T>(
        &mut self,
        result: &std::result::Result<(tokio::task::Id, T), tokio::task::JoinError>,
    ) {
        let id = match result {
            Ok((id, _)) => *id,
            Err(error) => error.id(),
        };
        self.0.remove(&id);
    }
}

#[derive(PartialEq, Eq)]
pub(crate) enum CodexRoute {
    /// The native daemon lists the session: delivered through it.
    Ready,
    /// Not listed, but its start hook reported the Orca chat it runs in (the ID): reached by
    /// waking that chat, which reads the message from its inbox.
    Orca(String),
    Hold,
    Refuse(String),
}

enum PreparedSend {
    Duplicate(crate::protocol::Message),
    Local(Agent, Agent),
    Remote(Agent, Option<crate::network::wire::RemoteAgent>, String),
}

#[derive(Clone)]
pub(crate) struct NetworkSnapshot {
    pub generation: u64,
    pub config: crate::network::store::NetworkConfig,
    pub relays: Vec<crate::network::relay_config::RelayNode>,
    pub handle: crate::network::transport::Handle,
}

/// Request-local resolution state, dropped with the request: the agents already resolved, and each
/// provider's native names read at most once (`None` when that read failed).
#[derive(Default)]
pub(crate) struct AgentRefs {
    refs: std::collections::HashMap<(String, Option<String>), crate::naming::AgentRef>,
    natives:
        std::collections::HashMap<&'static str, Option<std::collections::HashMap<String, String>>>,
}

#[derive(Clone)]
pub struct Broker {
    service_lock: std::sync::Weak<File>,
    pub(crate) db: Arc<Mutex<Db>>,
    pub(crate) web_control: Arc<Mutex<crate::web::Control>>,
    pub(crate) wake: Arc<Notify>,
    /// Claude sessions an Orca wake was requested for and that have not bound a socket since.
    orca_wakes: Arc<Mutex<std::collections::HashSet<String>>>,
    wakes: Arc<crate::orca_wake::Wakes>,
    /// The Orca CLI a wake runs. The installed one; a test substitutes a script.
    pub(crate) orca_cli: PathBuf,
    pub(crate) network_wake: Arc<Notify>,
    pub(crate) pairing_notifications: Arc<Mutex<crate::pairing_notifications::State>>,
    pub(crate) board_notifications: Arc<Mutex<crate::board_notifications::State>>,
    pub(crate) lan_pairing: Arc<Mutex<Option<crate::network::lan_pairing::Manager>>>,
    pub(crate) pairing_routes:
        Arc<Mutex<std::collections::BTreeMap<String, Vec<libp2p::Multiaddr>>>>,
    pub(crate) network_status: Arc<Mutex<Value>>,
    pub(crate) network_handle: Arc<Mutex<Option<NetworkSnapshot>>>,
    pub(crate) network_generation: Arc<AtomicU64>,
    pub(crate) pairing_generation: Arc<AtomicU64>,
    pub(crate) contact_routes: Arc<Mutex<std::collections::BTreeMap<String, (String, String)>>>,
    pub state_dir: PathBuf,
    codex_bin: PathBuf,
    discovery_status: Arc<Mutex<Value>>,
    claude_state: Arc<dyn ConnectorState>,
    codex_state: Arc<crate::clients::codex_discovery::State>,
}

pub fn private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    let meta = std::fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && !meta.file_type().is_symlink(),
        "State directory must be a real directory"
    );
    ensure!(
        meta.uid() == unsafe { libc::geteuid() },
        "State directory belongs to another user"
    );
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

pub struct BoundServer {
    pub listener: UnixListener,
    pub broker: Broker,
    _lock: Arc<File>,
    socket: PathBuf,
}
impl Drop for BoundServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
    }
}

impl Broker {
    fn pairing_addresses(&self) -> Vec<String> {
        self.network_status.lock().unwrap()["listening"]
            .as_array()
            .map(|values| {
                values
                    .iter()
                    .filter_map(|v| v.as_str())
                    .filter(|a| crate::network::store::validate_address(a, false).is_ok())
                    .take(4)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn local_machine(&self, db: &Db) -> Result<Value> {
        let machine_name = db.machine_name()?;
        // Keep local-only use independent of identity creation or a damaged network key.
        let peer_id = if self.state_dir.join("identity.key").exists() {
            Identity::load_or_create(&self.state_dir)
                .ok()
                .map(|identity| identity.info().peer_id)
        } else {
            None
        };
        Ok(
            json!({"peer_id":peer_id,"machine_name":machine_name,"peer_alias":null,"display_name":machine_name}),
        )
    }

    fn message_machine(&self, db: &Db, address: &str) -> Result<Value> {
        if let Some((peer_id, _)) = address.split_once('/') {
            let peer = db.peer(peer_id)?;
            Ok(
                json!({"peer_id":peer.peer_id,"machine_name":peer.machine_name,"peer_alias":peer.alias,"display_name":peer.display_name}),
            )
        } else {
            self.local_machine(db)
        }
    }

    /// The one agent resolver: route ID -> {id, name, provider, machine}, read on demand from the native
    /// client. Nothing is cached. `remote_label` is the untrusted name a remote sender attached. Never call
    /// this with the DB lock held; native reads block.
    pub(crate) fn resolve_agent(
        &self,
        id: &str,
        remote_label: Option<&str>,
    ) -> crate::naming::AgentRef {
        self.resolve_agent_with(id, remote_label, &mut |provider, session| {
            self.native_get(provider, session)
                .ok()
                .flatten()
                .and_then(|state| state.display_name)
        })
    }

    /// `resolve_agent` with the native-name lookup supplied, so one request can resolve many agents from a
    /// single read per provider.
    fn resolve_agent_with(
        &self,
        id: &str,
        remote_label: Option<&str>,
        native_name: &mut dyn FnMut(&Provider, &str) -> Option<String>,
    ) -> crate::naming::AgentRef {
        use crate::naming::{AgentRef, fallback_label, sanitize_label};
        if let Some((peer_id, name)) = id.split_once('/') {
            let machine = self
                .db
                .lock()
                .unwrap()
                .peer(peer_id)
                .ok()
                .and_then(|p| sanitize_label(&p.display_name))
                .unwrap_or_else(|| peer_id.to_owned());
            let route = crate::db::canonical_route(name).ok().flatten();
            let label = remote_label
                .and_then(sanitize_label)
                .or_else(|| match &route {
                    Some((provider, session)) => Some(fallback_label(provider, session)),
                    None => sanitize_label(name),
                });
            return AgentRef {
                id: id.into(),
                name: label.unwrap_or_else(|| name.into()),
                provider: route.map(|(provider, _)| provider),
                machine,
                local: false,
            };
        }
        let (agent, machine) = {
            let db = self.db.lock().unwrap();
            (db.agent(id).ok(), db.machine_name().unwrap_or_default())
        };
        let name = agent.as_ref().and_then(|agent| {
            if id != crate::clients::lifecycle::routing_name(&agent.provider, &agent.session) {
                // An explicit registration alias is already the agent's chosen name.
                return sanitize_label(id);
            }
            let native = native_name(&agent.provider, &agent.session);
            Some(crate::naming::client_label(
                &agent.provider,
                &agent.session,
                native.as_deref(),
            ))
        });
        AgentRef {
            id: id.into(),
            name: name.unwrap_or_else(|| id.into()),
            provider: agent.map(|agent| agent.provider),
            machine,
            local: true,
        }
    }

    /// Turn what a person typed (a name or an ID) into the exact ID before anything is stored.
    /// An exact ID always wins; `peer/agent` stays an ID. Reads native clients on demand, with no
    /// DB lock held and nothing kept afterwards.
    fn resolve_input(&self, input: &str) -> Result<String> {
        {
            let db = self.db.lock().unwrap();
            let remote = input
                .split_once('/')
                .is_some_and(|(peer, _)| db.peer(peer).is_ok());
            if remote || db.agent(input).is_ok() {
                return Ok(input.into());
            }
        }
        let mut candidates = Vec::new();
        for provider in [Provider::Claude, Provider::Codex, Provider::OpenCode] {
            // A provider that cannot be read contributes no candidates.
            if let Ok(states) = self.native_list(&provider, 7) {
                candidates.extend(states.into_iter().map(|state| {
                    let name = state
                        .display_name
                        .as_deref()
                        .and_then(crate::naming::sanitize_label)
                        .unwrap_or_else(|| {
                            crate::naming::fallback_label(&provider, &state.session)
                        });
                    (
                        crate::clients::lifecycle::routing_name(&provider, &state.session),
                        name,
                    )
                }));
            }
        }
        crate::naming::match_name(input, &candidates)
            .map_err(|message| crate::protocol::SendNotPersisted(message).into())
    }

    /// Machine and sender-name context for one delivery; resolves the sender once, with no DB lock held.
    fn delivery_machines(&self, msg: &crate::protocol::Message) -> Result<Value> {
        let label = if msg.sender.contains('/') {
            self.db.lock().unwrap().inbound_source_label(&msg.id)
        } else {
            None
        };
        let sender = self.resolve_agent(&msg.sender, label.as_deref());
        let db = self.db.lock().unwrap();
        Ok(
            json!({"source_machine":self.message_machine(&db, &msg.sender)?,"destination_machine":self.message_machine(&db, &msg.recipient)?,"sender_name":sender.label()}),
        )
    }

    fn message_value(&self, db: &Db, message: &crate::protocol::Message) -> Result<Value> {
        let mut value = json!(message);
        value["state"] = json!(db.delivery_state(message)?);
        if message.state == "blocked" {
            value["detail"] = json!(format!(
                "{}; policy-blocked, restore exact-session permissions and explicitly retry this ID; it will not resume automatically",
                message.detail.as_deref().unwrap_or("Delivery is blocked")
            ));
        }
        value["source_machine"] = self.message_machine(db, &message.sender)?;
        value["destination_machine"] = self.message_machine(db, &message.recipient)?;
        if let Some(transfer) = db.transfer_info(&message.id)? {
            value["transfer"] = transfer;
        }
        if let Some(diagnostic) = db.opencode_attempt_diagnostic(&message.id)? {
            value["opencode_attempt"] = diagnostic;
        }
        Ok(value)
    }

    pub fn bind(state_dir: PathBuf, codex_bin: PathBuf) -> Result<BoundServer> {
        private_dir(&state_dir)?;
        let state_dir = state_dir.canonicalize()?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(state_dir.join("service.lock"))?;
        lock.try_lock_exclusive()
            .context("Another agent-bridge service owns this state directory")?;
        let lock = Arc::new(lock);
        let socket = state_dir.join("bridge.sock");
        ensure!(
            socket.as_os_str().len() < 104,
            "State directory is too long for a macOS socket path; select a shorter --state-dir"
        );
        if let Ok(meta) = std::fs::symlink_metadata(&socket) {
            use std::os::unix::fs::FileTypeExt;
            ensure!(
                meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() },
                "Refusing to replace a non-socket or foreign socket"
            );
            // Hold our lock, but also avoid replacing a live listener created by another program.
            ensure!(
                std::os::unix::net::UnixStream::connect(&socket).is_err(),
                "Socket already has a live listener"
            );
            std::fs::remove_file(&socket)?;
        }
        let dbpath = state_dir.join("messages.sqlite3");
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&dbpath)?;
        std::fs::set_permissions(&dbpath, std::fs::Permissions::from_mode(0o600))?;
        let db = Db::open(&dbpath)?;
        crate::board_lifecycle::initialize(&db)?;
        for error in crate::board_lifecycle::cleanup(&db, &state_dir, crate::db::now())? {
            eprintln!("Board archive recovery: {error}");
        }
        let event_state = crate::board_notifications::State::default();
        let listener = UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        let broker = Self {
            service_lock: Arc::downgrade(&lock),
            db: Arc::new(Mutex::new(db)),
            web_control: Arc::new(Mutex::new(crate::web::Control::default())),
            wake: Arc::new(Notify::new()),
            orca_wakes: Arc::new(Mutex::new(std::collections::HashSet::new())),
            wakes: Arc::default(),
            orca_cli: crate::orca_wake::default_cli(),
            network_wake: Arc::new(Notify::new()),
            pairing_notifications: Arc::new(Mutex::new(
                crate::pairing_notifications::State::default(),
            )),
            board_notifications: Arc::new(Mutex::new(event_state)),
            lan_pairing: Arc::new(Mutex::new(None)),
            pairing_routes: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
            network_status: Arc::new(Mutex::new(json!({"enabled":false}))),
            network_handle: Arc::new(Mutex::new(None)),
            network_generation: Arc::new(AtomicU64::new(0)),
            pairing_generation: Arc::new(AtomicU64::new(0)),
            contact_routes: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
            state_dir,
            codex_bin,
            discovery_status: Arc::new(Mutex::new(json!({"state":"disabled"}))),
            claude_state: Arc::new(crate::clients::claude_discovery::State::new("claude")),
            codex_state: Arc::new(crate::clients::codex_discovery::State::default()),
        };
        Ok(BoundServer {
            listener,
            broker,
            _lock: lock,
            socket,
        })
    }

    /// One connector implementation per provider for this request. OpenCode's
    /// sockets are discovered in the state directory; no DB lock is held while
    /// the native read runs.
    fn connector(&self, provider: &Provider) -> Result<Option<Arc<dyn ConnectorState>>> {
        Ok(match provider {
            Provider::Claude => Some(self.claude_state.clone()),
            Provider::Codex => Some(self.codex_state.clone()),
            Provider::OpenCode => Some(Arc::new(crate::clients::opencode::State::new(
                &self.state_dir,
            ))),
            Provider::Inbox => None,
        })
    }

    pub(crate) fn native_get(
        &self,
        provider: &Provider,
        session: &str,
    ) -> Result<Option<NativeState>> {
        let Some(connector) = self.connector(provider)? else {
            return Ok(None);
        };
        connector
            .get(session)
            .map_err(|error| anyhow::anyhow!("{error}"))
    }

    fn native_list(
        &self,
        provider: &Provider,
        max_age_days: u32,
    ) -> std::result::Result<Vec<NativeState>, crate::clients::StateError> {
        match self.connector(provider) {
            Ok(Some(connector)) => connector.list(max_age_days),
            Ok(None) => Ok(Vec::new()),
            Err(error) => Err(crate::clients::StateError::Unavailable(error.to_string())),
        }
    }

    /// The Orca chat a message's sender runs in. Only a bound session can send a wake, so
    /// anything else (the board's `user`, an Inbox, an OpenCode session, a session outside
    /// Orca) has none.
    fn sender_orca(&self, db: &Db, sender: &str) -> Result<Option<String>> {
        match db.agent(sender) {
            Ok(source) if source.provider == Provider::Claude => db.claude_orca(&source.session),
            Ok(source) if source.provider == Provider::Codex => db.codex_orca(&source.session),
            _ => Ok(None),
        }
    }

    /// Why a wake from the sender's Orca chat `from` to a recipient whose Orca chat is known
    /// cannot even be attempted.
    fn wake_blocker(&self, from: &Option<String>) -> Option<&'static str> {
        if from.is_none() {
            Some(
                "only a Claude or Codex session running in Orca can wake the recipient, and the sender is not one",
            )
        } else if !crate::orca_wake::available(&self.orca_cli) {
            Some("Orca CLI not found")
        } else {
            None
        }
    }

    /// Queue the wake with the one wake worker (see `orca_wake::Wakes`), off the database lock,
    /// and hand the outcome to `done`. The one place a wake is run, whoever it wakes.
    fn spawn_wake(
        &self,
        from: String,
        to: String,
        note: crate::orca_wake::Note,
        done: impl FnOnce(&Broker, Result<(), String>) + Send + 'static,
    ) {
        let broker = self.clone();
        self.wakes.submit(
            &self.orca_cli,
            &from,
            &to,
            note,
            Box::new(move |result| done(&broker, result)),
        );
    }

    /// A new message was accepted for a Claude session whose socket is gone. Say whether its
    /// Orca chat can be woken and, when it can, ask once per outage; the answer is added to the
    /// message detail when the call settles, so a failure is never hidden. The call runs on its
    /// own thread, off the database lock.
    fn hold_offline(
        &self,
        db: &Db,
        message: crate::protocol::Message,
    ) -> Result<crate::protocol::Message> {
        if !message
            .detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with(crate::clients::claude::OFFLINE_PREFIX))
        {
            return Ok(message);
        }
        let session = message.recipient_session.clone();
        let target = db.claude_orca(&session)?;
        let from = self.sender_orca(db, &message.sender)?;
        // A wake that cannot even be attempted says why on this message and never uses up the
        // outage's one attempt: a later message from a sender in Orca may still make it.
        let reason = match &target {
            None => Some("no Orca session is recorded for the recipient"),
            Some(_) => self.wake_blocker(&from),
        };
        let (Some(to), Some(from), None) = (target, from, reason) else {
            db.offline_note(
                &message.id,
                &format!("cannot wake: {}", reason.unwrap_or_default()),
            )?;
            return db.get(&message.id);
        };
        if !self.orca_wakes.lock().unwrap().insert(session.clone()) {
            return Ok(message);
        }
        let id = message.id.clone();
        self.spawn_wake(
            from,
            to,
            crate::orca_wake::Note::Resume,
            move |broker, result| {
                let note = match result {
                    Ok(()) => {
                        // The session bound a socket while the call ran: this outage is over, and
                        // a note on the message would describe the wrong one.
                        if !broker.orca_wakes.lock().unwrap().contains(&session) {
                            return;
                        }
                        "wake requested".to_owned()
                    }
                    Err(error) => {
                        // A later send may try again.
                        broker.orca_wakes.lock().unwrap().remove(&session);
                        format!("wake failed: {error}")
                    }
                };
                if let Err(error) = broker.db.lock().unwrap().offline_note(&id, &note) {
                    eprintln!("Could not record the wake outcome for {id}: {error:#}");
                }
            },
        );
        Ok(message)
    }

    /// Resolve configured routing identity and enrich transport details from the
    /// connector boundary when available. Native errors never become a false
    /// empty directory; durable work still keeps its immutable identity.
    fn prepare_agent(&self, name: &str, require_present: bool) -> Result<Agent> {
        let agent = {
            let db = self.db.lock().unwrap();
            db.agent(name)?
        };
        if agent.provider == Provider::Inbox {
            if require_present {
                let enabled = self
                    .db
                    .lock()
                    .unwrap()
                    .inbox_enabled(&agent.name, &agent.session)?;
                ensure!(
                    enabled,
                    "Inbox registration is disabled; enable it explicitly before new work"
                );
            }
            return Ok(agent);
        }
        // OpenCode sockets are resolved per delivery, never pinned to the agent. Claude's
        // endpoint is the socket its session-start hook bound, and the Claude directory
        // reports no endpoint, so asking it (a `claude agents --json` process) adds nothing.
        if require_present
            && !matches!(agent.provider, Provider::OpenCode | Provider::Claude)
            && let Ok(Some(state)) = self.native_get(&agent.provider, &agent.session)
        {
            // Enrich only this request from the connector observation. Absence
            // never fabricates a catalog row; durable work remains queued for
            // the immutable identity and is delivered only when it is present.
            return Ok(Agent {
                name: agent.name,
                endpoint: state
                    .transport_endpoint
                    .unwrap_or_else(|| agent.endpoint.clone()),
                provider: agent.provider,
                session: agent.session,
            });
        }
        Ok(agent)
    }

    /// Duplicate readback first, then request-local native verification for a
    /// new local send. The final locked arm repeats the duplicate and route
    /// fences immediately before the durable insert.
    fn prepare_send(
        &self,
        id: &str,
        sender: &str,
        recipient: &str,
        body: &str,
        parent: &Option<String>,
    ) -> Result<PreparedSend> {
        if let Some(message) = self
            .db
            .lock()
            .unwrap()
            .send_duplicate(id, sender, recipient, body, parent)?
        {
            return Ok(PreparedSend::Duplicate(message));
        }
        if recipient.contains('/') {
            let source = self.prepare_agent(sender, true)?;
            let (peer, name) = recipient
                .split_once('/')
                .context("Remote destination must be peer/agent")?;
            let destination = {
                let db = self.db.lock().unwrap();
                db.agent(name)
                    .ok()
                    .map(|agent| crate::network::wire::RemoteAgent {
                        name: name.into(),
                        provider: agent.provider,
                        session: agent.session,
                    })
            };
            let destination = match destination {
                Some(destination) => Some(destination),
                None => self
                    .sync_remote_directory(peer)?
                    .into_iter()
                    .find(|row| row["name"] == name)
                    .and_then(|row| {
                        Some(crate::network::wire::RemoteAgent {
                            name: name.into(),
                            provider: row["provider"].as_str()?.parse().ok()?,
                            session: row["session"].as_str()?.into(),
                        })
                    }),
            };
            let label = self.resolve_agent(&source.name, None).name;
            return Ok(PreparedSend::Remote(source, destination, label));
        }
        let source = self.prepare_agent(sender, true)?;
        let destination = self.prepare_agent(recipient, true)?;
        // A Claude session that has bound a socket is registered even while that socket is gone
        // (its process stopped or restarted): the message is kept and delivered when it binds
        // again. A session that never bound one, or ended cleanly and unbound, is refused.
        // Only the binding row is read: `claude agents --json` is far slower and lists only
        // running processes, so it adds nothing for a session that is down.
        if destination.provider == Provider::Claude && destination.endpoint.is_empty() {
            return Err(
                crate::protocol::SendNotPersisted(crate::clients::claude::not_registered(
                    &destination.name,
                ))
                .into(),
            );
        }
        for (side, agent) in [("Sender", &source), ("Recipient", &destination)] {
            if agent.provider == Provider::OpenCode
                && !matches!(
                    self.native_get(&agent.provider, &agent.session),
                    Ok(Some(_))
                )
            {
                return Err(crate::protocol::SendNotPersisted(format!(
                    "{side} {} is not reachable: no OpenCode plugin answered for its session",
                    agent.name
                ))
                .into());
            }
        }
        let route = {
            let db = self.db.lock().unwrap();
            self.codex_route(&db, &destination)?
        };
        if let CodexRoute::Refuse(error) = route {
            return Err(crate::protocol::SendNotPersisted(error).into());
        }
        Ok(PreparedSend::Local(source, destination))
    }

    /// What a new message to this Codex session can expect. Codex input is delivered only to a
    /// thread the native daemon has loaded, and a queued message is not claimed until the
    /// observer lists that thread. Only a definite observation refuses the send: the observer is
    /// connected, its listing is complete and the session is not in it, so nothing would ever
    /// attempt the message. Any other state (observer disconnected or reconnecting, listing not
    /// finished) is transient, so the message is held and says so. Only reads the observation.
    pub(crate) fn codex_route(&self, db: &Db, agent: &Agent) -> Result<CodexRoute> {
        if agent.provider != Provider::Codex {
            return Ok(CodexRoute::Ready);
        }
        let observed = self.codex_state.get(&agent.session);
        if matches!(observed, Ok(Some(_))) {
            return Ok(CodexRoute::Ready);
        }
        // Not on the daemon (a chat in Orca runs its own app server and never is): reachable by
        // waking the Orca chat its start hook reported.
        if let Some(orca) = db.codex_orca(&agent.session)? {
            return Ok(CodexRoute::Orca(orca));
        }
        Ok(match observed {
            Ok(_) => CodexRoute::Refuse(crate::clients::codex::not_reachable(
                &agent.name,
                "the native Codex daemon is connected and does not list its session",
            )),
            Err(_) => CodexRoute::Hold,
        })
    }

    /// A message stored for a Codex session the observer did not list when it was stored says
    /// so, so the sender can tell a message that will arrive when the session appears from one
    /// that is being delivered. Claiming it, or its delivery outcome, replaces the detail. The
    /// note is made for any route that is not ready, so a change in the observation between the
    /// send check and the insert cannot leave a stored message unmarked. A session in an Orca
    /// chat is woken instead, and its message is settled as Unknown once the wake is sent.
    fn hold_codex(
        &self,
        db: &Db,
        agent: &Agent,
        message: crate::protocol::Message,
    ) -> Result<crate::protocol::Message> {
        match self.codex_route(db, agent)? {
            CodexRoute::Ready => Ok(message),
            CodexRoute::Orca(to) => self.wake_codex(db, message, to),
            CodexRoute::Hold | CodexRoute::Refuse(_) => {
                db.hold_note(&message.id, crate::clients::codex::HELD_DETAIL)?;
                db.get(&message.id)
            }
        }
    }

    /// Wake the Orca chat of a Codex session, once for this message: nothing tells the bridge
    /// when such a chat is running again, so there is no outage to coalesce wakes over. The
    /// message is stored either way and is in the recipient's inbox; its detail says whether
    /// the wake was sent, and a wake that could not be sent or failed leaves it pending.
    fn wake_codex(
        &self,
        db: &Db,
        message: crate::protocol::Message,
        to: String,
    ) -> Result<crate::protocol::Message> {
        let from = self.sender_orca(db, &message.sender)?;
        let reason = self.wake_blocker(&from);
        let (Some(from), None) = (from, reason) else {
            db.hold_note(
                &message.id,
                &format!(
                    "{} cannot wake: {}; the message is in the recipient's inbox (list_messages)",
                    crate::clients::codex::ORCA_PREFIX,
                    reason.unwrap_or_default()
                ),
            )?;
            return db.get(&message.id);
        };
        db.hold_note(&message.id, crate::clients::codex::ORCA_WAKING)?;
        let id = message.id.clone();
        self.spawn_wake(from, to, crate::orca_wake::Note::ReadInbox, move |broker, result| {
            let db = broker.db.lock().unwrap();
            let settled = match result {
                Ok(()) => db.orca_woken(&id, crate::clients::codex::ORCA_WOKEN),
                Err(error) => db.orca_note(
                    &id,
                    &format!(
                        "{} wake failed: {error}; the message is in the recipient's inbox (list_messages) but nothing told the chat",
                        crate::clients::codex::ORCA_PREFIX
                    ),
                ),
            };
            if let Err(error) = settled {
                eprintln!("Could not record the wake outcome for {id}: {error:#}");
            }
        });
        db.get(&message.id)
    }

    fn prepare_list(&self, all: bool, max_age_days: u32) -> Result<Value> {
        ensure!(max_age_days >= 1, "max_age_days must be at least 1");
        let (configured, machine) = {
            let db = self.db.lock().unwrap();
            (db.listed_agents(all)?, self.local_machine(&db)?)
        };
        let mut providers = Vec::new();
        let mut rows: std::collections::BTreeMap<(String, String, String), Value> =
            std::collections::BTreeMap::new();
        let mut native_sessions = std::collections::BTreeSet::new();
        for provider in [
            Provider::Claude,
            Provider::Codex,
            Provider::OpenCode,
            Provider::Inbox,
        ] {
            if provider == Provider::Inbox {
                providers.push(json!({"provider":"inbox","state":"complete"}));
                continue;
            }
            match self.native_list(&provider, max_age_days) {
                Ok(states) => {
                    providers.push(json!({"provider":provider,"state":"complete"}));
                    for state in states {
                        native_sessions
                            .insert((provider.label().to_string(), state.session.clone()));
                        let name =
                            crate::clients::lifecycle::routing_name(&provider, &state.session);
                        rows.entry((name.clone(), provider.label().into(), state.session.clone()))
                            .or_insert_with(|| {
                                json!({
                                    "id":name,
                                    "name":name,
                                    "provider":provider,
                                    "session":state.session,
                                    "display_name":crate::naming::client_label(&provider, &state.session, state.display_name.as_deref()),
                                    "status":state.status,
                                    "directory":state.directory,
                                    "updated_ms":state.updated_ms,
                                    "machine_name":machine["machine_name"],
                                    "peer_id":machine["peer_id"],
                                    "machine_display_name":machine["display_name"],
                                })
                            });
                    }
                }
                Err(error) => {
                    let (state, detail) = match error {
                        crate::clients::StateError::Unavailable(detail) => ("unavailable", detail),
                        crate::clients::StateError::Incomplete(detail) => ("incomplete", detail),
                    };
                    providers.push(json!({
                        "provider":provider,
                        "state":state,
                        "detail":detail.chars().take(512).collect::<String>(),
                    }));
                }
            }
        }
        // Explicit aliases appear only when their exact target is present in
        // this request. Manual Inbox rows remain visible configuration.
        for agent in configured {
            if agent.provider == Provider::Inbox {
                let enabled = self
                    .db
                    .lock()
                    .unwrap()
                    .inbox_enabled(&agent.name, &agent.session)?;
                let mut row = json!({
                    "id":agent.name,
                    "name":agent.name,
                    "provider":"inbox",
                    "session":agent.session,
                    "display_name":crate::naming::sanitize_label(&agent.name).unwrap_or_else(|| agent.name.clone()),
                    "status":Value::Null,
                    "directory":Value::Null,
                    "updated_ms":Value::Null,
                    "machine_name":machine["machine_name"],
                    "peer_id":machine["peer_id"],
                    "machine_display_name":machine["display_name"],
                    "enabled":enabled,
                });
                if !enabled {
                    row["stale_reason"] = json!("disabled");
                }
                rows.insert(
                    (agent.name.clone(), "inbox".into(), agent.session.clone()),
                    row,
                );
                continue;
            }
            if native_sessions.contains(&(agent.provider.label().into(), agent.session.clone())) {
                rows.entry((
                    agent.name.clone(),
                    agent.provider.label().into(),
                    agent.session.clone(),
                ))
                .or_insert_with(|| {
                    json!({
                        "id":agent.name,
                        "name":agent.name,
                        "provider":agent.provider,
                        "session":agent.session,
                        "display_name":crate::naming::sanitize_label(&agent.name).unwrap_or_else(|| agent.name.clone()),
                        "status":Value::Null,
                        "directory":Value::Null,
                        "updated_ms":Value::Null,
                        "machine_name":machine["machine_name"],
                        "peer_id":machine["peer_id"],
                        "machine_display_name":machine["display_name"],
                    })
                });
            }
        }
        Ok(json!({
            "agents": rows.into_values().collect::<Vec<_>>(),
            "providers": providers,
        }))
    }

    /// Request-local native presence snapshot for claiming durable work. Native
    /// absence leaves queued work untouched; it never becomes a false delivery.
    fn native_readiness(&self) -> std::collections::HashSet<(String, String)> {
        // Bindings are delivery coordinates. Claiming does not probe the socket
        // (that would create payload-free native connections); a dead socket
        // fails the delivery attempt with its existing diagnostic.
        let mut ready: std::collections::HashSet<_> = self
            .db
            .lock()
            .unwrap()
            .claude_binding_sessions()
            .unwrap_or_default()
            .into_iter()
            .map(|session| ("claude".to_string(), session))
            .collect();
        if let Ok(rows) = self.codex_state.list(7) {
            for row in rows {
                ready.insert(("codex".into(), row.session));
            }
        }
        ready
    }

    pub(crate) fn prepare_directory(&self) -> Result<Vec<Agent>> {
        let configured = self.db.lock().unwrap().listed_agents(true)?;
        let mut directory = Vec::new();
        for provider in [Provider::Claude, Provider::Codex, Provider::OpenCode] {
            let Ok(rows) = self.native_list(&provider, 7) else {
                continue;
            };
            for row in rows {
                directory.push(Agent {
                    name: crate::clients::lifecycle::routing_name(&provider, &row.session),
                    provider: provider.clone(),
                    session: row.session,
                    endpoint: String::new(),
                });
            }
        }
        for agent in configured {
            if agent.provider == Provider::Inbox {
                let enabled = self
                    .db
                    .lock()
                    .unwrap()
                    .inbox_enabled(&agent.name, &agent.session)?;
                if enabled {
                    directory.push(agent);
                }
                continue;
            }
            // Explicit aliases are owner configuration. Connector-present
            // canonical Claude/Codex rows were added above; Claude bindings are
            // delivery coordinates, not directory membership.
            directory.push(agent);
        }
        directory.sort_by(|left, right| left.name.cmp(&right.name));
        directory.dedup_by(|left, right| left.name == right.name);
        Ok(directory)
    }

    /// On-demand peer directory. Nothing is persisted; a failed lookup is not a
    /// false empty directory.
    async fn remote_directory(&self, only: Option<&str>) -> Result<Value> {
        let peers = {
            let db = self.db.lock().unwrap();
            ensure!(db.network_config()?.enabled, "Networking is disabled");
            let mut peers = db.peers()?;
            if let Some(only) = only {
                let peer = db.peer(only)?;
                ensure!(!peer.revoked, "Peer is revoked");
                peers.retain(|candidate| candidate.peer_id == peer.peer_id);
            }
            let peers = peers
                .into_iter()
                .filter(|peer| !peer.revoked)
                .collect::<Vec<_>>();
            ensure!(
                !peers.is_empty(),
                "No active paired peers are available for a remote directory"
            );
            peers
        };
        let handle = self
            .network_handle
            .lock()
            .unwrap()
            .clone()
            .context("Network transport is not ready; retry after status shows a connection")?
            .handle;
        let status = self.network_status.lock().unwrap().clone();
        let stored = {
            let db = self.db.lock().unwrap();
            db.network_peers()?
        };
        let mut rows = Vec::new();
        for peer in peers {
            let peer_id: libp2p::PeerId = peer.peer_id.parse()?;
            let mut addresses: Vec<libp2p::Multiaddr> = Vec::new();
            for (id, address) in &stored {
                if id == &peer.peer_id
                    && let Ok(address) = address.parse()
                {
                    addresses.push(address);
                }
            }
            for path in status["paths"].as_array().into_iter().flatten() {
                if path["peer_id"] != peer.peer_id {
                    continue;
                }
                for address in path["addresses"].as_array().into_iter().flatten().take(8) {
                    if let Some(address) = address
                        .as_str()
                        .and_then(|value| value.parse::<libp2p::Multiaddr>().ok())
                    {
                        addresses.push(address);
                    }
                }
            }
            for discovered in status["discovered"].as_array().into_iter().flatten() {
                if discovered["peer_id"] != peer.peer_id {
                    continue;
                }
                for address in discovered["addresses"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(8)
                {
                    if let Some(address) = address
                        .as_str()
                        .and_then(|value| value.parse::<libp2p::Multiaddr>().ok())
                    {
                        addresses.push(address);
                    }
                }
            }
            addresses.truncate(8);
            for address in &mut addresses {
                if !address
                    .iter()
                    .any(|part| matches!(part, libp2p::multiaddr::Protocol::P2p(_)))
                {
                    address.push(libp2p::multiaddr::Protocol::P2p(peer_id));
                }
            }
            ensure!(
                !addresses.is_empty(),
                "No authenticated route is available for peer {}; reconnect before listing its directory",
                peer.display_name
            );
            let response = match handle
                .request_addresses(
                    peer_id,
                    addresses.clone(),
                    crate::network::wire::WireRequest::new(
                        crate::network::wire::Operation::DirectorySupported {
                            providers: crate::network::wire::supported_providers(),
                        },
                    ),
                )
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    return Err(error);
                }
            };
            let crate::network::wire::WireResponse::SupportedDirectory { providers, agents } =
                response
            else {
                anyhow::bail!("Peer did not return a supported directory");
            };
            crate::network::wire::validate_providers(&providers)?;
            ensure!(
                agents
                    .iter()
                    .all(|agent| providers.iter().any(|p| p == agent.provider.label())),
                "Directory contains an unadvertised provider"
            );
            for agent in agents {
                let id = format!("{}/{}", peer.peer_id, agent.name);
                let resolved = self.resolve_agent(&id, None);
                rows.push(json!({
                    "id":id,
                    "display_name":resolved.name,
                    "peer_id":peer.peer_id,
                    "peer_alias":peer.alias,
                    "machine_name":peer.machine_name,
                    "machine_display_name":peer.display_name,
                    "name":agent.name,
                    "provider":agent.provider,
                    "session":agent.session,
                    "qualified_name":format!("{}/{}",peer.alias.as_deref().unwrap_or(&peer.peer_id),agent.name),
                    "online":true,
                }));
            }
        }
        Ok(json!(rows))
    }

    /// Blocking request paths may ask the active transport for one fresh peer
    /// directory. This is request-local and never persisted.
    fn sync_remote_directory(&self, peer: &str) -> Result<Vec<Value>> {
        let broker = self.clone();
        let peer = peer.to_owned();
        let run = move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(broker.remote_directory(Some(&peer)))
        };
        let value = if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::spawn(run)
                .join()
                .map_err(|_| anyhow::anyhow!("Remote directory worker stopped"))??
        } else {
            run()?
        };
        value
            .as_array()
            .cloned()
            .context("Peer directory response is not an array")
    }

    async fn ready_network(&self, cancel: u64) -> Result<NetworkSnapshot> {
        let expected = {
            let db = self.db.lock().unwrap();
            let config = db.network_config()?;
            ensure!(config.enabled, "Networking is disabled");
            (config, db.relay_nodes()?)
        };
        self.network_wake.notify_one();
        timeout(Duration::from_secs(5), async {
            loop {
                ensure!(
                    self.pairing_generation.load(Ordering::SeqCst) == cancel,
                    "Pairing was cancelled while preparing contact"
                );
                let current = self.network_handle.lock().unwrap().clone();
                if let Some(snapshot) = current
                    && (snapshot.config.clone(), snapshot.relays.clone()) == expected
                {
                    return Ok(snapshot);
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .context("Networking is not ready; inspect status and retry")?
    }
    fn start_contact(
        &self,
        peer: &str,
        addresses: Vec<libp2p::Multiaddr>,
        seconds: u64,
        cancel: u64,
        snapshot: &NetworkSnapshot,
        persist_direct: bool,
    ) -> Result<Value> {
        ensure!(
            !persist_direct || addresses.len() == 1,
            "Direct contact requires one location"
        );
        let db = self.db.lock().unwrap();
        ensure!(
            db.network_config()? == snapshot.config
                && snapshot.config.enabled
                && db.relay_nodes()? == snapshot.relays
                && self.network_generation.load(Ordering::SeqCst) == snapshot.generation,
            "Network configuration changed during contact lookup"
        );
        ensure!(
            self.pairing_generation.load(Ordering::SeqCst) == cancel,
            "Pairing was cancelled during contact lookup"
        );
        let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
        let mut guard = self.lan_pairing.lock().unwrap();
        let manager = guard.get_or_insert(crate::network::lan_pairing::Manager::new(&local)?);
        let view = manager.start(peer, seconds, crate::db::now())?;
        let mut routes = self.pairing_routes.lock().unwrap();
        let active = manager
            .list(crate::db::now())
            .into_iter()
            .map(|v| v.peer)
            .collect::<std::collections::HashSet<_>>();
        routes.retain(|peer, _| active.contains(peer));
        let mut contacts = self.contact_routes.lock().unwrap();
        contacts.retain(|peer, _| active.contains(peer));
        contacts.remove(peer);
        if persist_direct {
            contacts.insert(peer.into(), (view.id.clone(), addresses[0].to_string()));
        }
        drop(contacts);
        routes.insert(peer.into(), addresses);
        let mut result = json!(view);
        result["identity_unverified"] = json!(true);
        drop(guard);
        drop(db);
        self.network_wake.notify_one();
        Ok(result)
    }
    // A started blocking task is not cancelled when its waiter is dropped.
    // Retain exclusive broker ownership until that task has actually finished.
    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(Broker) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let ownership = self
            .service_lock
            .upgrade()
            .context("Broker ownership ended")?;
        let broker = self.clone();
        tokio::task::spawn_blocking(move || {
            let _ownership = ownership;
            work(broker)
        })
        .await?
    }

    pub async fn request_async(&self, req: Request) -> Result<Value> {
        match req {
            req @ Request::Register {
                provider: Provider::OpenCode,
                ..
            } => self.blocking(move |broker| broker.request(req)).await,
            Request::WebEnable { port } => {
                self.web_control.lock().unwrap().enable(port);
                timeout(Duration::from_secs(5), async {
                    loop {
                        let value = self.web_control.lock().unwrap().credentials();
                        ensure!(
                            value["requested_port"].as_u64() == Some(port as u64),
                            "Web enable was superseded"
                        );
                        if value["url"].is_string() {
                            return Ok(value);
                        }
                        if let Some(error) = value["last_error"].as_str() {
                            anyhow::bail!("Web interface could not start: {error}");
                        }
                        ensure!(
                            value["enabled"] == true,
                            "Web interface was disabled while starting"
                        );
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                })
                .await
                .context("Web interface did not start in time; run `agent-bridge web status`")?
            }
            Request::RemoteList => self.remote_directory(None).await,
            Request::RemoteListPeer { peer } => self.remote_directory(Some(&peer)).await,
            Request::ContactLocation { location, seconds } => {
                ensure!(
                    (30..=600).contains(&seconds),
                    "Pairing lifetime must be 30–600 seconds"
                );
                let address = crate::network::relay_config::contact_location(&location)?;
                let cancel = self.pairing_generation.load(Ordering::SeqCst);
                let snapshot = self.ready_network(cancel).await?;
                let peer = snapshot
                    .handle
                    .resolve_contact(address.clone())
                    .await?
                    .to_string();
                self.start_contact(&peer, vec![address], seconds, cancel, &snapshot, true)
            }
            Request::ContactConnect {
                link,
                use_invite_relays,
                seconds,
            } => {
                ensure!(
                    (30..=600).contains(&seconds),
                    "Pairing lifetime must be 30–600 seconds"
                );
                let contact = crate::network::contact::verify(&link, crate::db::now())?;
                let cancel = self.pairing_generation.load(Ordering::SeqCst);
                {
                    let mut db = self.db.lock().unwrap();
                    ensure!(
                        db.network_config()?.enabled,
                        "Enable networking before connecting a contact"
                    );
                    let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                    ensure!(
                        contact.peer_id != local,
                        "Cannot pair this bridge with itself"
                    );
                    let configured = db.relay_nodes()?;
                    let unfamiliar = contact
                        .relays
                        .iter()
                        .any(|address| !configured.iter().any(|node| &node.address == address));
                    ensure!(
                        !unfamiliar || use_invite_relays,
                        "This contact introduces new or changed relay addresses; use --use-invite-relays to choose them explicitly"
                    );
                    ensure!(
                        !contact.relays.iter().any(|address| {
                            crate::network::relay_config::validate_relay(address)
                                .is_ok_and(|r| r.peer_id == local)
                        }),
                        "This bridge cannot be its own relay"
                    );
                    if unfamiliar {
                        db.add_relays(&contact.relays)?;
                    }
                }
                let snapshot = self.ready_network(cancel).await?;
                // Expiry is checked again after waiting for infrastructure reconfiguration.
                let contact = crate::network::contact::verify(&link, crate::db::now())?;
                let routes = contact
                    .relays
                    .iter()
                    .map(|relay| format!("{relay}/p2p-circuit/p2p/{}", contact.peer_id).parse())
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                self.start_contact(&contact.peer_id, routes, seconds, cancel, &snapshot, false)
            }
            other => self.blocking(move |broker| broker.request(other)).await,
        }
    }

    pub fn request(&self, req: Request) -> Result<Value> {
        let sending = matches!(req, Request::Send { .. });
        let inspecting = matches!(req, Request::BoardInspect { labels: true, .. });
        let mut value = self.request_locked(req)?;
        if inspecting {
            // Owner names are resolved here, after the database lock is released: native reads block.
            let snapshot: crate::board::Snapshot = serde_json::from_value(value.clone())?;
            value["message_labels"] = json!(self.board_message_labels(&snapshot));
        }
        // Resolved after the database lock is released: native name reads block.
        let mut seen = AgentRefs::default();
        if sending {
            // A send's reply names Claude agents from stored identity only. Their client name
            // costs a `claude agents --json` process, slow on a busy machine, and the compact
            // MCP receipt omits it. Reads and listings still resolve it.
            seen.natives.insert(Provider::Claude.label(), None);
        }
        self.attach_message_agents(&mut value, &mut seen);
        Ok(value)
    }

    /// `resolve_agent` once per distinct (route, remote label) within one request. `seen` is request-local
    /// and dropped with it; the label is per message, so it is part of the key. Cost is one native read per
    /// distinct local agent, as for `list_agents`.
    pub(crate) fn agent_ref_once(
        &self,
        route: &str,
        label: Option<&str>,
        seen: &mut AgentRefs,
    ) -> crate::naming::AgentRef {
        let key = (route.to_owned(), label.map(str::to_owned));
        if let Some(found) = seen.refs.get(&key) {
            return found.clone();
        }
        let AgentRefs { refs, natives } = seen;
        let resolved = self.resolve_agent_with(route, label, &mut |provider, session| {
            natives
                .entry(provider.label())
                .or_insert_with(|| {
                    // Native lookups that failed simply fall back to the generated name.
                    self.native_list(provider, 36_500).ok().map(|states| {
                        states
                            .into_iter()
                            .filter_map(|s| Some((s.session, s.display_name?)))
                            .collect()
                    })
                })
                .as_ref()?
                .get(session)
                .cloned()
        });
        refs.insert(key, resolved.clone());
        resolved
    }

    /// Adds `sender_agent`/`recipient_agent` ({id, name, provider, machine}) to every message record in a
    /// reply: records are the objects with string `sender` and `recipient`, found at the top level, in
    /// arrays and under `message`/`messages`. `seen` only dedupes this request's agents.
    fn attach_message_agents(&self, value: &mut Value, seen: &mut AgentRefs) {
        match value {
            Value::Array(items) => items
                .iter_mut()
                .for_each(|item| self.attach_message_agents(item, seen)),
            Value::Object(map) => {
                if let (Some(Value::String(sender)), Some(Value::String(recipient))) =
                    (map.get("sender"), map.get("recipient"))
                {
                    let (sender, recipient) = (sender.clone(), recipient.clone());
                    let label = map
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|_| sender.contains('/'))
                        .and_then(|id| self.db.lock().unwrap().inbound_source_label(id));
                    for (key, route, label) in [
                        ("sender_agent", sender, label),
                        ("recipient_agent", recipient, None),
                    ] {
                        let resolved = self.agent_ref_once(&route, label.as_deref(), seen);
                        map.insert(key.into(), json!(resolved));
                    }
                }
                for key in ["message", "messages"] {
                    if let Some(inner) = map.get_mut(key) {
                        self.attach_message_agents(inner, seen);
                    }
                }
            }
            _ => {}
        }
    }

    fn request_locked(&self, mut req: Request) -> Result<Value> {
        // Complete all native/provider I/O before taking the DB administration
        // lock. These snapshots are request-local and discarded on return.
        if let Request::Send {
            id,
            sender,
            recipient,
            ..
        } = &mut req
        {
            // Names become IDs here, before duplicate detection or storage see them. A failed
            // resolution proves nothing was stored only if this ID is new: a retry of a stored
            // send must stay uncertain, never "not persisted".
            for side in [&mut *sender, &mut *recipient] {
                *side = match self.resolve_input(side) {
                    Ok(resolved) => resolved,
                    Err(error)
                        if matches!(self.db.lock().unwrap().get_optional(id), Ok(Some(_))) =>
                    {
                        anyhow::bail!(
                            "Message {id} was already stored, but {error:#}. Retry with the exact IDs"
                        )
                    }
                    Err(error) => return Err(error),
                };
            }
        }
        let prepared_send = match &req {
            Request::Send {
                id,
                sender,
                recipient,
                body,
                parent,
            } => Some(self.prepare_send(id, sender, recipient, body, parent)?),
            _ => None,
        };
        let prepared_list = match &req {
            Request::List { all, max_age_days } => Some(self.prepare_list(*all, *max_age_days)?),
            _ => None,
        };
        let prepared_subscribe = match &req {
            Request::Subscribe { agent, .. } => Some(self.prepare_agent(agent, true)?),
            _ => None,
        };
        let mut db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Database lock poisoned"))?;
        {
            let mut state = self.board_notifications.lock().unwrap();
            state.prune(|name| db.agent(name).ok());
        }
        let req = match req {
            Request::BoardRead => Request::NamedBoardRead {
                board: Default::default(),
            },
            Request::BoardUpdate {
                expected_revision,
                edits,
                actor,
            } => Request::NamedBoardUpdate {
                board: Default::default(),
                expected_revision,
                edits,
                actor,
            },
            request => request,
        };
        let result = (|| -> Result<Value> {
            Ok(match req {
                Request::TopicPushGet { topic, agent } => {
                    let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                    let mut value = json!(db.topic_push_get(&local, &topic, &agent)?);
                    value["delivery"] = json!(db.topic_push_diagnostics(&local, &topic, &agent)?);
                    value
                }
                Request::TopicPushSet { topic, agent, mode } => {
                    let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                    json!(db.topic_push_set(&local, &topic, &agent, &mode)?)
                }
                Request::TopicCreate { name } => {
                    let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                    json!(db.topic_create(&local, &name, &Default::default())?)
                }
                Request::TopicList { include_archived } => {
                    let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                    json!({"topics": db.topic_list(&local, include_archived)?})
                }
                Request::TopicInspect { topic } => {
                    let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                    json!(db.topic_inspect(&local, &topic)?)
                }
                Request::TopicRename { topic, name } => {
                    let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                    json!(db.topic_rename(&local, &topic, &name)?)
                }
                Request::TopicArchive { topic } => {
                    let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                    json!(db.topic_archive(&local, &topic, true)?)
                }
                Request::TopicRestore { topic } => {
                    let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                    json!(db.topic_archive(&local, &topic, false)?)
                }
                Request::TopicPublish {
                    topic,
                    id,
                    author,
                    body,
                    parent,
                    mentions,
                } => {
                    let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                    json!(db.topic_publish(
                        &local,
                        &crate::topics::TopicPublication {
                            topic,
                            id,
                            author,
                            body,
                            parent,
                            mentions,
                        },
                        &Default::default(),
                    )?)
                }
                Request::TopicRead {
                    topic,
                    cursor,
                    before,
                    limit,
                } => {
                    let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                    json!(db.topic_read(
                        &local,
                        &topic,
                        cursor.as_deref(),
                        before.as_deref(),
                        limit
                    )?)
                }
                // Board edits share the broker's local administration mutex. No
                // network request can invoke this API or select a filesystem path.
                Request::BoardMessageSend { request } => {
                    self.board_message_submit_locked(&db, &request).body
                }
                Request::AddBoardMessageInput {
                    agent,
                    board,
                    expected_revision,
                    id,
                    label,
                } => {
                    let actor = db.agent(&agent)?;
                    if actor.provider == Provider::Inbox {
                        ensure!(
                            db.inbox_enabled(&actor.name, &actor.session)?,
                            "Message input owner must be enabled"
                        );
                    }
                    let marker = crate::board_messages::Marker {
                        id,
                        instance: uuid::Uuid::new_v4().to_string(),
                        label,
                        owner: crate::board_messages::Owner {
                            name: actor.name.clone(),
                            provider: actor.provider.clone(),
                            session: actor.session.clone(),
                            // The target is resolved by name when a message is sent, never
                            // pinned to a socket path that dies with the session's process.
                            endpoint: String::new(),
                        },
                    };
                    ensure!(
                        marker.valid(),
                        "Invalid message input identity, ID or label"
                    );
                    let current = self.read_board_locked(&db, &board)?;
                    let text = format!(
                        "{}<!-- board-message: {} -->\n",
                        if current.markdown.ends_with('\n') || current.markdown.is_empty() {
                            ""
                        } else {
                            "\n"
                        },
                        serde_json::to_string(&marker)?
                    );
                    let candidate = format!("{}{text}", current.markdown);
                    ensure!(crate::board_interaction::controls(&candidate).iter().any(|control| matches!(&control.kind, crate::board_interaction::Kind::Message { id, instance, owner } if id == &marker.id && instance == &marker.instance && owner == &marker.owner) && control.label == marker.label), "Message input ID is duplicated or board controls are malformed");
                    match self.update_board_locked(
                        &db,
                        &board,
                        &expected_revision,
                        &[crate::board::Edit::Append { text }],
                        Some(&actor),
                    ) {
                        Ok(board) => json!({"applied":true,"board":board}),
                        Err(error) => {
                            if let Some(conflict) = error.downcast_ref::<crate::board::Conflict>() {
                                json!({"applied":false,"conflict":true,"board":conflict.current})
                            } else {
                                return Err(error);
                            }
                        }
                    }
                }
                Request::BoardList => json!(self.list_boards_locked(&db)?),
                Request::BoardArchivedList => json!(crate::board_lifecycle::archived(
                    &db,
                    &self.state_dir,
                    crate::db::now()
                )?),
                Request::BoardInspect { board, .. } => {
                    let snapshot = crate::board_lifecycle::inspect(
                        &db,
                        &self.state_dir,
                        &board,
                        crate::db::now(),
                    )?;
                    json!(snapshot)
                }
                Request::BoardArchive {
                    board,
                    expected_revision,
                } => {
                    json!(self.archive_board_locked(
                        &db,
                        &board,
                        &expected_revision,
                        crate::db::now()
                    )?)
                }
                Request::BoardRestore {
                    board,
                    expected_revision,
                } => {
                    json!(crate::board_lifecycle::restore(
                        &db,
                        &self.state_dir,
                        &board,
                        &expected_revision,
                        crate::db::now()
                    )?)
                }
                Request::BoardCreate { board } => {
                    json!(crate::board_lifecycle::create(
                        &db,
                        &self.state_dir,
                        &board
                    )?)
                }
                Request::NamedBoardRead { board } => {
                    json!(self.read_board_locked(&db, &board)?)
                }
                Request::BoardRead | Request::BoardUpdate { .. } => {
                    unreachable!("Legacy board requests normalized above")
                }
                Request::NamedBoardUpdate {
                    board: name,
                    expected_revision,
                    edits,
                    actor,
                } => {
                    let actor = actor.map(|name| db.agent(&name)).transpose()?;
                    if let Some(agent) = &actor
                        && agent.provider == Provider::Inbox
                    {
                        ensure!(
                            db.inbox_enabled(&agent.name, &agent.session)?,
                            "Board writer must be an enabled local registration"
                        );
                    }
                    match self.update_board_locked(
                        &db,
                        &name,
                        &expected_revision,
                        &edits,
                        actor.as_ref(),
                    ) {
                        Ok(board) => {
                            json!({"applied":true,"board":board})
                        }
                        Err(error) => {
                            if let Some(conflict) = error.downcast_ref::<crate::board::Conflict>() {
                                json!({"applied":false,"conflict":true,"board":conflict.current,"message":"The board changed. Review this current snapshot and retry your edits with its revision."})
                            } else {
                                return Err(error);
                            }
                        }
                    }
                }
                Request::Subscribe {
                    agent: _,
                    events,
                    board_revisions,
                } => {
                    self.validate_board_fences_locked(&db, &events, &board_revisions)?;
                    let prepared =
                        prepared_subscribe.context("Subscribe preparation is missing")?;
                    let mut boards = std::collections::BTreeMap::new();
                    ensure!(
                        !events.is_empty() && events.len() <= 64,
                        "Provide between 1 and 64 event selectors"
                    );
                    for event in &events {
                        let crate::protocol::EventSelector::BoardChanged { board } = event;
                        boards.insert(board.clone(), self.read_board_locked(&db, board)?.revision);
                    }
                    let recovery = db.event_recovery(Some(&prepared))?;
                    let mut state = self.board_notifications.lock().unwrap();
                    state.prune(|name| db.agent(name).ok());
                    state.subscribe(
                        prepared.clone(),
                        &events,
                        &boards,
                        std::time::Instant::now(),
                    )?;
                    let effective = state.events(&prepared.name);
                    json!({"agent":prepared.name,"events":effective,"persistent":false,"recovery":recovery})
                }
                Request::Unsubscribe {
                    agent,
                    events,
                    board_revisions,
                } => {
                    self.validate_board_fences_locked(
                        &db,
                        events.as_deref().unwrap_or_default(),
                        &board_revisions,
                    )?;
                    if let Some(events) = &events {
                        ensure!(
                            !events.is_empty() && events.len() <= 64,
                            "Provide between 1 and 64 event selectors"
                        );
                        for event in events {
                            let crate::protocol::EventSelector::BoardChanged { board } = event;
                            self.read_board_locked(&db, board)?;
                        }
                    }
                    let receiver = db.agent(&agent).ok();
                    let recovery = db.event_recovery(receiver.as_ref())?;
                    let mut state = self.board_notifications.lock().unwrap();
                    state.unsubscribe(&agent, events.as_deref());
                    json!({"agent":agent,"events":state.events(&agent),"agents":[],"persistent":false,"recovery":recovery})
                }
                Request::Register {
                    name,
                    provider,
                    session,
                    replace,
                } => {
                    let mut agent = Agent {
                        name,
                        provider,
                        session,
                        endpoint: String::new(),
                    };
                    if agent.provider == Provider::Inbox {
                        crate::clients::validate_registration(&mut agent)?;
                    } else {
                        crate::clients::validate_session(&agent.provider, &agent.session)?;
                    }
                    db.register(&agent, replace)?;
                    json!(agent)
                }
                Request::ClaudeBind {
                    session,
                    endpoint,
                    orca_session,
                } => {
                    db.claude_bind(&session, &endpoint, orca_session.as_deref())?;
                    // The session is back: a later outage may wake it again, and the
                    // messages held while it was down are claimable now.
                    self.orca_wakes.lock().unwrap().remove(&session);
                    self.wake.notify_one();
                    json!({"bound":true,"session":session})
                }
                Request::CodexOrca {
                    session,
                    orca_session,
                } => {
                    db.codex_orca_set(&session, orca_session.as_deref())?;
                    json!({"recorded":true,"session":session})
                }
                Request::ClaudeUnbind { session, endpoint } => {
                    db.claude_unbind(&session, &endpoint)?;
                    json!({"unbound":true,"session":session})
                }
                Request::OpenCodeAdmit {
                    id,
                    session,
                    attempt,
                } => {
                    let message = db.get(&id)?;
                    let agent = db.stored_destination(&message)?;
                    db.topic_push_authorize(&id, &agent)?;
                    if let Some(token) = db.event_control_token(&id)? {
                        self.authorize_event_locked(&db, &agent, &token)?;
                    }
                    db.opencode_admit(&id, &session, &attempt)?
                }
                Request::OpenCodeNotice {
                    id,
                    recipient,
                    content,
                    event_token,
                } => {
                    let agent = db.agent(&recipient)?;
                    ensure!(
                        agent.provider == Provider::OpenCode,
                        "Typed OpenCode notice requires an exact local session"
                    );
                    if let Some(token) = &event_token {
                        self.authorize_event_locked(&db, &agent, token)?;
                    }
                    let transaction = db.conn.unchecked_transaction()?;
                    let source = Agent {
                        name: "user".into(),
                        provider: Provider::Inbox,
                        session: "user".into(),
                        endpoint: String::new(),
                    };
                    let message = db.send(&id, &source, &agent, &content, &None)?;
                    db.opencode_notice_content(&id, &content)?;
                    if let Some(token) = &event_token {
                        db.event_control_record(&id, token)?;
                    }
                    transaction.commit()?;
                    json!({"queued":true,"message":self.message_value(&db, &message)?})
                }
                Request::CodexNotice {
                    id,
                    recipient,
                    session,
                    content,
                    event_token,
                } => {
                    let agent = db.agent(&recipient)?;
                    if let Some(token) = &event_token {
                        self.authorize_event_locked(&db, &agent, token)?;
                    }
                    let message = db.codex_event_notice(
                        &id,
                        &recipient,
                        &session,
                        &content,
                        event_token.as_deref(),
                    )?;
                    json!({"queued":true,"message":self.message_value(&db, &message)?})
                }
                Request::Unregister { name, session } => {
                    db.unregister(&name, &session)?;
                    json!({"unregistered":name})
                }
                Request::List { .. } => prepared_list.context("List preparation is missing")?,
                Request::Resolve { name } => json!(db.agent(&name)?),
                Request::Send {
                    id,
                    sender,
                    recipient,
                    body,
                    parent,
                } => {
                    let sent = match prepared_send.context("Send preparation is missing")? {
                        PreparedSend::Duplicate(message) => Ok(message),
                        PreparedSend::Remote(source, destination, label) => {
                            let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                            db.send_remote(
                                &local,
                                &id,
                                &source,
                                &recipient,
                                &body,
                                &parent,
                                destination.as_ref(),
                                Some(label),
                            )
                        }
                        PreparedSend::Local(source, destination) => {
                            // Repeat the duplicate readback and route fences under
                            // the final administration lock.
                            if let Some(message) =
                                db.send_duplicate(&id, &sender, &recipient, &body, &parent)?
                            {
                                Ok(message)
                            } else {
                                let current_source = db.agent(&sender)?;
                                let current_target = db.agent(&recipient)?;
                                ensure!(
                                    current_source.provider == source.provider
                                        && current_source.session == source.session
                                        && current_target.provider == destination.provider
                                        && current_target.session == destination.session,
                                    "Route changed while preparing the send; retry with the current identity"
                                );
                                db.send(&id, &source, &destination, &body, &parent)
                                    .and_then(|message| self.hold_offline(&db, message))
                                    .and_then(|message| self.hold_codex(&db, &destination, message))
                            }
                        }
                    };
                    let message = match sent {
                        Ok(message) => message,
                        Err(error) => {
                            // This runs under the broker's database lock. Only
                            // claim a definite rejection when readback proves no
                            // message was persisted; otherwise preserve ambiguity.
                            if matches!(db.get_optional(&id), Ok(None)) {
                                return Err(crate::protocol::SendNotPersisted(format!(
                                    "{error:#}"
                                ))
                                .into());
                            }
                            return Err(error);
                        }
                    };
                    self.message_value(&db, &message)?
                }
                Request::History { agent, limit } => {
                    let agent = agent
                        .map(|name| db.agent(&name).map(|a| a.name))
                        .transpose()?;
                    json!(
                        db.history(&agent, limit)?
                            .iter()
                            .map(|message| self.message_value(&db, message))
                            .collect::<Result<Vec<_>>>()?
                    )
                }
                Request::Get { id } => self.message_value(&db, &db.get(&id)?)?,
                Request::HistorySince {
                    agent,
                    cursor,
                    limit,
                } => {
                    let agent = agent
                        .map(|name| db.agent(&name).map(|a| a.name))
                        .transpose()?;
                    let page = db.history_since(&agent, cursor.as_deref(), limit)?;
                    json!({
                        "messages": page.messages.iter()
                            .map(|message| self.message_value(&db, message))
                            .collect::<Result<Vec<_>>>()?,
                        "cursor": page.cursor,
                        "has_more": page.has_more,
                    })
                }
                Request::Retry {
                    id,
                    allow_duplicate,
                } => {
                    let message = db.retry(&id, allow_duplicate)?;
                    // A retried message to a Codex chat in Orca is woken again: the daemon will
                    // never list it, so the dispatcher would only mark it held.
                    let agent = db.stored_destination(&message)?;
                    let message = match self.codex_route(&db, &agent)? {
                        CodexRoute::Orca(to) => self.wake_codex(&db, message, to)?,
                        _ => message,
                    };
                    self.message_value(&db, &message)?
                }
                Request::Cancel { id } => self.message_value(&db, &db.cancel(&id)?)?,
                Request::Pause { paused } => {
                    db.pause(paused)?;
                    json!({"paused":paused})
                }
                Request::WebEnable { .. } => anyhow::bail!("Use the asynchronous web RPC"),
                Request::WebDisable => self.web_control.lock().unwrap().disable(),
                Request::WebStatus => self.web_control.lock().unwrap().status(),
                Request::WebAccess => self.web_control.lock().unwrap().credentials(),
                Request::Status => {
                    let mut network = self.network_status.lock().unwrap().clone();
                    network["configured"] = json!(db.network_config()?);
                    let updates = match crate::update::cached_status(&self.state_dir) {
                        Ok(status) => json!(status),
                        Err(error) => json!({"error": format!("{error:#}")}),
                    };
                    json!({"version":crate::VERSION,"build_commit":crate::BUILD_COMMIT,"pid":std::process::id(),"state_dir":self.state_dir,"paused":db.paused()?,"messages":db.counts()?,"codex_discovery":self.discovery_status.lock().unwrap().clone(),"network":network,"monitor":self.web_control.lock().unwrap().status(),"machine":self.local_machine(&db)?,"updates":updates,"board_archives":crate::board_lifecycle::diagnostics(&db)?})
                }
                Request::RemoteList | Request::RemoteListPeer { .. } => {
                    anyhow::bail!("Use the asynchronous on-demand peer directory RPC")
                }
                Request::RelayList => json!(db.relay_nodes()?),
                Request::RelayAdd { address } => {
                    let configured = crate::network::relay_config::validate_relay(&address)?;
                    if self.state_dir.join("identity.key").exists() {
                        ensure!(
                            Identity::load_or_create(&self.state_dir)?.info().peer_id
                                != configured.peer_id,
                            "This bridge cannot be its own relay"
                        );
                    }
                    json!(db.add_relay(&address)?)
                }
                Request::RelayRemove { peer_id } => json!(db.remove_relay(&peer_id)?),
                Request::NetworkConfigure { enabled, listen } => {
                    if !enabled {
                        self.pairing_notifications.lock().unwrap().reset();
                        self.pairing_generation.fetch_add(1, Ordering::SeqCst);
                        self.contact_routes.lock().unwrap().clear();
                        if let Some(manager) = self.lan_pairing.lock().unwrap().as_mut() {
                            manager.close();
                        }
                        self.pairing_routes.lock().unwrap().clear();
                    }
                    if enabled {
                        Identity::load_or_create(&self.state_dir)?;
                    }
                    db.set_network_mode(enabled, listen.as_deref(), enabled.then_some(false))?;
                    json!(db.network_config()?)
                }
                Request::NetworkLan { listen } => {
                    Identity::load_or_create(&self.state_dir)?;
                    db.set_network_mode(
                        true,
                        Some(listen.as_deref().unwrap_or("/ip4/0.0.0.0/udp/0/quic-v1")),
                        Some(true),
                    )?;
                    json!(db.network_config()?)
                }
                Request::PeersDiscover => {
                    let config = db.network_config()?;
                    let mut discovered = if config.enabled && config.lan {
                        self.network_status.lock().unwrap()["discovered"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    if config.enabled {
                        let status = self.network_status.lock().unwrap().clone();
                        for (peer_id, addresses) in crate::network::relay_config::rendezvous_routes(
                            &status["rendezvous"],
                            &db.relay_nodes()?,
                            &Identity::load_or_create(&self.state_dir)?.info().peer_id,
                        ) {
                            if let Some(existing) = discovered
                                .iter_mut()
                                .find(|entry| entry["peer_id"] == peer_id)
                            {
                                let hints = existing["addresses"]
                                    .as_array_mut()
                                    .context("Invalid discovery hints")?;
                                for address in addresses {
                                    if hints.len() < 8
                                        && !hints.iter().any(|a| a == &address.to_string())
                                    {
                                        hints.push(json!(address.to_string()));
                                    }
                                }
                                existing["via_rendezvous"] = json!(true);
                            } else {
                                discovered.push(json!({"peer_id":peer_id,"addresses":addresses.into_iter().map(|a|a.to_string()).collect::<Vec<_>>(),"via_rendezvous":true}));
                            }
                        }
                    }
                    let peers = db.peers()?;
                    let mut labels: std::collections::BTreeMap<
                        String,
                        std::collections::BTreeSet<String>,
                    > = std::collections::BTreeMap::new();
                    for entry in &discovered {
                        if let (Some(name), Some(id)) =
                            (entry["machine_name"].as_str(), entry["peer_id"].as_str())
                        {
                            labels.entry(name.into()).or_default().insert(id.into());
                        }
                    }
                    for peer in &peers {
                        if let Some(name) = peer.alias.as_ref().or(peer.machine_name.as_ref()) {
                            labels
                                .entry(name.clone())
                                .or_default()
                                .insert(peer.peer_id.clone());
                        }
                    }
                    let all_ids: std::collections::BTreeSet<String> = discovered
                        .iter()
                        .filter_map(|entry| entry["peer_id"].as_str().map(str::to_string))
                        .chain(peers.iter().map(|peer| peer.peer_id.clone()))
                        .collect();
                    for entry in &mut discovered {
                        let id = entry["peer_id"].clone();
                        let peer = peers.iter().find(|peer| id == peer.peer_id);
                        let claimed = entry["machine_name"].as_str();
                        let name = peer
                            .and_then(|peer| peer.machine_name.as_deref())
                            .or(claimed);
                        let peer_id = id.as_str().unwrap_or_default();
                        let suffix = (8.min(peer_id.len())..=peer_id.len())
                            .map(|length| &peer_id[peer_id.len() - length..])
                            .find(|suffix| {
                                !all_ids
                                    .iter()
                                    .any(|other| other != peer_id && other.ends_with(suffix))
                            })
                            .unwrap_or(peer_id);
                        let display =
                            if let Some(alias) = peer.and_then(|peer| peer.alias.as_deref()) {
                                alias.to_string()
                            } else if let Some(name) = name {
                                if labels.get(name).is_some_and(|ids| ids.len() > 1) {
                                    format!("{name} [{suffix}]")
                                } else {
                                    name.into()
                                }
                            } else {
                                format!("peer [{suffix}]")
                            };
                        entry["machine_display_name"] = json!(display);
                        entry["authenticated_machine_name"] =
                            json!(peer.and_then(|peer| peer.machine_name.as_ref()));
                        entry["fingerprint"] = id;
                        entry["trusted"] = json!(peer.is_some_and(|peer| !peer.revoked));
                        entry["revoked"] = json!(peer.is_some_and(|peer| peer.revoked));
                        entry["verified_advertisement"] = json!(false);
                    }
                    json!(discovered)
                }
                Request::ContactCreate { seconds } => {
                    ensure!(
                        db.network_config()?.enabled,
                        "Enable networking before creating a contact"
                    );
                    let identity = Identity::load_or_create(&self.state_dir)?;
                    let relays = db
                        .relay_nodes()?
                        .into_iter()
                        .map(|r| r.address)
                        .collect::<Vec<_>>();
                    let contact = crate::network::contact::create(
                        &identity,
                        &db.machine_name()?,
                        &relays,
                        seconds,
                    )?;
                    let mut guard = self.lan_pairing.lock().unwrap();
                    guard
                        .get_or_insert(crate::network::lan_pairing::Manager::new(
                            &identity.info().peer_id,
                        )?)
                        .open(seconds, crate::db::now())?;
                    json!(contact)
                }
                Request::ContactConnect { .. } | Request::ContactLocation { .. } => {
                    anyhow::bail!("Use the asynchronous contact RPC")
                }
                Request::LanPairingWatch { agent, id, seconds } => {
                    let agent = db.agent(&agent)?;
                    ensure!(
                        crate::clients::supports(
                            &agent.provider,
                            crate::clients::Capability::PairingPrompts
                        ),
                        "Pairing prompts are unavailable for this native client; use the explicit CLI pairing workflow"
                    );
                    let now = crate::db::now();
                    let mut pairing = self.lan_pairing.lock().unwrap();
                    let manager = pairing.as_mut().context("No pairing window or exchange")?;
                    if let Some(id) = id.as_deref() {
                        ensure!(
                            manager.list(now).iter().any(|view| view.id == id),
                            "Unknown or expired pairing exchange"
                        );
                    } else {
                        ensure!(
                            manager.window_open(now),
                            "Open a pairing window before selecting its agent"
                        );
                    }
                    self.pairing_notifications.lock().unwrap().watch(
                        agent.clone(),
                        id.clone(),
                        seconds,
                        now,
                    )?;
                    json!({"notification_agent":agent.name,"provider":agent.provider,"session":agent.session,"id":id,"valid_for_seconds":seconds})
                }
                Request::LanPairingClose => {
                    self.pairing_notifications.lock().unwrap().reset();
                    self.pairing_generation.fetch_add(1, Ordering::SeqCst);
                    self.contact_routes.lock().unwrap().clear();
                    if let Some(manager) = self.lan_pairing.lock().unwrap().as_mut() {
                        manager.close();
                    }
                    self.pairing_routes.lock().unwrap().clear();
                    json!({"open":false})
                }
                Request::LanPairingList => {
                    let mut guard = self.lan_pairing.lock().unwrap();
                    let requests = guard
                        .as_mut()
                        .map(|manager| manager.list(crate::db::now()))
                        .unwrap_or_default();
                    let discovered = self.network_status.lock().unwrap().clone();
                    let requests: Vec<_> = requests
                        .into_iter()
                        .map(|view| {
                            let mut value = json!(view);
                            let known = db.peer(&view.peer).ok();
                            let claim = discovered["discovered"]
                                .as_array()
                                .and_then(|entries| {
                                    entries.iter().find(|e| e["peer_id"] == view.peer)
                                })
                                .and_then(|entry| entry["machine_name"].as_str());
                            value["display_name"] = json!(
                                known
                                    .as_ref()
                                    .map(|p| p.display_name.as_str())
                                    .or(claim)
                                    .unwrap_or(&view.peer)
                            );
                            value["identity_verified"] =
                                json!(known.as_ref().is_some_and(|p| !p.revoked));
                            value
                        })
                        .collect();
                    json!({"open":guard.as_mut().is_some_and(|manager| manager.window_open(crate::db::now())), "requests":requests})
                }
                Request::LanPairingOpen { seconds } => {
                    ensure!(
                        db.network_config()?.enabled,
                        "Enable networking before opening pairing"
                    );
                    let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                    let mut guard = self.lan_pairing.lock().unwrap();
                    let manager =
                        guard.get_or_insert(crate::network::lan_pairing::Manager::new(&local)?);
                    manager.open(seconds, crate::db::now())?;
                    json!({"open":true,"valid_for_seconds":seconds})
                }
                Request::LanPairingConnect {
                    peer,
                    address,
                    seconds,
                } => {
                    ensure!(
                        db.network_config()?.enabled,
                        "Enable networking before pairing"
                    );
                    let status = self.network_status.lock().unwrap().clone();
                    let mut entries = status["discovered"].as_array().cloned().unwrap_or_default();
                    let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                    for (id, addresses) in crate::network::relay_config::rendezvous_routes(
                        &status["rendezvous"],
                        &db.relay_nodes()?,
                        &local,
                    ) {
                        if let Some(entry) = entries.iter_mut().find(|entry| entry["peer_id"] == id)
                        {
                            let hints = entry["addresses"]
                                .as_array_mut()
                                .context("Invalid discovery hints")?;
                            for address in addresses {
                                if hints.len() < 8 {
                                    hints.push(json!(address.to_string()));
                                }
                            }
                        } else {
                            entries.push(json!({"peer_id":id,"addresses":addresses.into_iter().map(|a|a.to_string()).collect::<Vec<_>>()}));
                        }
                    }
                    let matches: Vec<_> = entries
                        .iter()
                        .filter(|entry| entry["peer_id"] == peer || entry["machine_name"] == peer)
                        .collect();
                    let (peer_id, addresses): (String, Vec<libp2p::Multiaddr>) = if let Some(
                        address,
                    ) = address
                    {
                        crate::network::store::validate_address(&address, false)?;
                        if address.contains("/p2p-circuit/") {
                            crate::network::relay_config::configured_circuit(
                                &address,
                                &peer,
                                &db.relay_nodes()?,
                            )?;
                        }
                        let id: libp2p::PeerId = peer
                            .parse()
                            .context("An explicit address requires a canonical peer ID")?;
                        ensure!(id.to_string() == peer, "Peer ID must be canonical");
                        (peer, vec![address.parse()?])
                    } else {
                        ensure!(
                            matches.len() == 1,
                            "Target is missing or ambiguous; use peers discover and a canonical peer ID"
                        );
                        let entry = matches[0];
                        let id = entry["peer_id"]
                            .as_str()
                            .context("Invalid discovery identity")?
                            .to_string();
                        let addresses = entry["addresses"]
                            .as_array()
                            .context("No discovered addresses")?
                            .iter()
                            .take(4)
                            .filter_map(|value| value.as_str()?.parse().ok())
                            .collect();
                        (id, addresses)
                    };
                    ensure!(!addresses.is_empty(), "No reachable target hints");
                    let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                    let mut guard = self.lan_pairing.lock().unwrap();
                    let manager =
                        guard.get_or_insert(crate::network::lan_pairing::Manager::new(&local)?);
                    let view = manager.start(&peer_id, seconds, crate::db::now())?;
                    let mut routes = self.pairing_routes.lock().unwrap();
                    // No more routes than active pairing transactions; bounded even after cancellation.
                    if routes.len() >= 8 && !routes.contains_key(&peer_id) {
                        routes.clear();
                    }
                    routes.insert(peer_id, addresses);
                    json!(view)
                }
                Request::LanPairingAccept { id } => {
                    ensure!(db.network_config()?.enabled, "Networking is disabled");
                    let mut guard = self.lan_pairing.lock().unwrap();
                    json!(
                        guard
                            .as_mut()
                            .context("No pairing window")?
                            .accept(&id, crate::db::now())?
                    )
                }
                Request::LanPairingConfirm { id, code } => {
                    ensure!(db.network_config()?.enabled, "Networking is disabled");
                    let mut guard = self.lan_pairing.lock().unwrap();
                    json!(guard.as_mut().context("No pairing window")?.confirm(
                        &id,
                        &code,
                        crate::db::now()
                    )?)
                }
                Request::LanPairingCancel { id } => {
                    self.pairing_generation.fetch_add(1, Ordering::SeqCst);
                    self.contact_routes
                        .lock()
                        .unwrap()
                        .retain(|_, (pending, _)| pending != &id);
                    self.lan_pairing
                        .lock()
                        .unwrap()
                        .as_mut()
                        .context("No pairing window")?
                        .cancel(&id, crate::db::now())?;
                    json!({"cancelled":true,"id":id})
                }
                Request::PairingOffer { seconds } => {
                    let identity = Identity::load_or_create(&self.state_dir)?;
                    json!(db.pairing_offer(&identity, &self.pairing_addresses(), seconds)?)
                }
                Request::PairingJoin {
                    token,
                    fingerprint,
                    alias,
                } => {
                    let identity = Identity::load_or_create(&self.state_dir)?;
                    let mut result = serde_json::to_value(db.pairing_join(
                        &identity,
                        &token,
                        &fingerprint,
                        alias.as_deref(),
                        &self.pairing_addresses(),
                    )?)?;
                    result["mutual_pairing_complete"] = json!(false);
                    result
                }
                Request::PairingFinish {
                    token,
                    fingerprint,
                    alias,
                } => {
                    let identity = Identity::load_or_create(&self.state_dir)?;
                    json!({"peer":db.pairing_finish(&identity, &token, &fingerprint, alias.as_deref())?, "local_pairing_complete":true})
                }
                Request::PairingCancel { nonce } => {
                    db.pairing_cancel(&nonce)?;
                    json!({"cancelled":true,"nonce":nonce})
                }
                Request::InvitationCreate { seconds } => {
                    let identity = Identity::load_or_create(&self.state_dir)?;
                    let addresses: Vec<String> = self.network_status.lock().unwrap()["listening"]
                        .as_array()
                        .map(|values| {
                            values
                                .iter()
                                .filter_map(|value| value.as_str())
                                .filter(|address| {
                                    crate::network::store::validate_address(address, false).is_ok()
                                })
                                .take(4)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    json!({"invitation":crate::network::invitation::create(&identity, &addresses, seconds)?,"fingerprint":identity.info().fingerprint,"valid_for_seconds":seconds})
                }
                Request::InvitationAccept {
                    token,
                    fingerprint,
                    alias,
                } => {
                    let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                    json!(db.accept_invitation(&token, &fingerprint, alias.as_deref(), &local)?)
                }
                Request::PeerAddress { peer, address } => {
                    db.set_peer_address(&peer, &address)?;
                    json!({"peer":peer,"address":address})
                }
                Request::Identity => json!(Identity::load_or_create(&self.state_dir)?.info()),
                Request::MachineShow => self.local_machine(&db)?,
                Request::MachineSetName { name } => {
                    db.set_machine_name(&name)?;
                    self.local_machine(&db)?
                }
                Request::PeersList => json!(db.peers()?),
                Request::SharedSessions => db.shared_sessions()?,
                Request::PeerUnshareSession {
                    peer,
                    provider,
                    session,
                } => json!(db.unshare_peer_session(&peer, &provider, &session)?),
                Request::PeerShare {
                    peer,
                    agent,
                    shared,
                } => json!(db.share_peer_session(&peer, &agent, shared)?),
                Request::PeerConnections => {
                    let status = self.network_status.lock().unwrap().clone();
                    let enabled = db.network_config()?.enabled;
                    let peers = db.peers()?;
                    let sharing = db.shared_sessions()?;
                    let mut guard = self.lan_pairing.lock().unwrap();
                    let requests = guard
                        .as_mut()
                        .map(|manager| manager.list(crate::db::now()))
                        .unwrap_or_default();
                    let mut rows = std::collections::BTreeMap::<String, Value>::new();
                    for peer in peers {
                        let connected = enabled
                            && !peer.revoked
                            && status["connected"]
                                .as_array()
                                .is_some_and(|ids| ids.iter().any(|id| id == &peer.peer_id));
                        let state = if peer.revoked {
                            "revoked"
                        } else if connected {
                            "connected"
                        } else if !enabled {
                            "network_disabled"
                        } else {
                            "offline"
                        };
                        let sessions: Vec<_> = sharing
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter(|s| s["peer_id"] == peer.peer_id)
                            .cloned()
                            .collect();
                        rows.insert(peer.peer_id.clone(), json!({"peer_id":peer.peer_id,"display_name":peer.display_name,"alias":peer.alias,"machine_name":peer.machine_name,"trusted":!peer.revoked,"revoked":peer.revoked,"connected":connected,"state":state,"pairing":[],"shared_sessions":sessions}));
                    }
                    // Only report authenticated live endpoint paths. Infrastructure
                    // observations and stale snapshots never imply peer authorization.
                    for (id, row) in &mut rows {
                        let transport = if row["connected"] == true {
                            status["paths"]
                                .as_array()
                                .and_then(|paths| {
                                    paths.iter().find(|path| path["peer_id"] == id.as_str())
                                })
                                .cloned()
                        } else {
                            None
                        };
                        row["path"] = transport
                            .as_ref()
                            .and_then(|path| path.get("path"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        row["transport"] = transport.unwrap_or(Value::Null);
                    }
                    if enabled {
                        for discovered in status["discovered"].as_array().into_iter().flatten() {
                            let Some(id) = discovered["peer_id"].as_str() else {
                                continue;
                            };
                            rows.entry(id.to_string()).or_insert_with(|| json!({"peer_id":id,"display_name":discovered["machine_name"],"machine_name":discovered["machine_name"],"trusted":false,"revoked":false,"connected":false,"state":"unpaired","pairing":[],"shared_sessions":[]}));
                        }
                        let local = Identity::load_or_create(&self.state_dir)?.info().peer_id;
                        for (id, _) in crate::network::relay_config::rendezvous_routes(
                            &status["rendezvous"],
                            &db.relay_nodes()?,
                            &local,
                        ) {
                            rows.entry(id.clone()).or_insert_with(|| json!({"peer_id":id,"display_name":id,"trusted":false,"revoked":false,"connected":false,"state":"unpaired","via_rendezvous":true,"pairing":[],"shared_sessions":[]}));
                        }
                    }
                    for request in requests {
                        let row = rows.entry(request.peer.clone()).or_insert_with(|| json!({"peer_id":request.peer,"display_name":request.peer,"trusted":false,"revoked":false,"connected":false,"state":"unpaired","pairing":[],"shared_sessions":[]}));
                        if !matches!(request.state, "paired" | "cancelled")
                            && row["trusted"] == false
                            && row["revoked"] != true
                        {
                            row["state"] = json!("pairing_pending");
                        }
                        // Connection summaries need state, not the locally displayed secret comparison code.
                        row["pairing"].as_array_mut().unwrap().push(json!({"id":request.id,"state":request.state,"role":request.role,"expires_at":request.expires_at,"local_confirmed":request.local_confirmed,"remote_confirmed":request.remote_confirmed}));
                    }
                    for row in rows.values_mut() {
                        row.as_object_mut()
                            .unwrap()
                            .entry("path")
                            .or_insert(Value::Null);
                        row.as_object_mut()
                            .unwrap()
                            .entry("transport")
                            .or_insert(Value::Null);
                    }
                    json!(rows.into_values().collect::<Vec<_>>())
                }
                Request::PeerPair {
                    peer_id,
                    fingerprint,
                    alias,
                } => {
                    ensure!(
                        peer_id != Identity::load_or_create(&self.state_dir)?.info().peer_id,
                        "Cannot pair this bridge with itself"
                    );
                    let suggested = if alias.is_none() && db.peer(&peer_id).is_err() {
                        self.network_status.lock().unwrap()["discovered"]
                            .as_array()
                            .and_then(|entries| {
                                entries.iter().find(|entry| entry["peer_id"] == peer_id)
                            })
                            .and_then(|entry| entry["machine_name"].as_str())
                            .map(str::to_string)
                            .map(|name| db.suggest_peer_alias(&peer_id, &name))
                            .transpose()?
                    } else {
                        None
                    };
                    json!(db.pair_peer(
                        &peer_id,
                        &fingerprint,
                        alias.as_deref().or(suggested.as_deref())
                    )?)
                }
                Request::PeerGrant {
                    peer,
                    agent,
                    permission,
                    allow,
                } => {
                    json!(db.grant_peer(&peer, &agent, permission, allow)?)
                }
                Request::PeerRevoke { peer } => {
                    self.pairing_notifications.lock().unwrap().reset();
                    self.pairing_generation.fetch_add(1, Ordering::SeqCst);
                    self.contact_routes.lock().unwrap().clear();
                    // Invalidate all incomplete approvals before revocation can race a delayed MAC.
                    if let Some(manager) = self.lan_pairing.lock().unwrap().as_mut() {
                        manager.close();
                    }
                    self.pairing_routes.lock().unwrap().clear();
                    db.revoke_peer(&peer)?;
                    json!({"revoked":peer})
                }
            })
        })();
        {
            let mut state = self.board_notifications.lock().unwrap();
            state.prune(|name| db.agent(name).ok());
        }
        self.revoke_event_controls_locked(&db)?;
        drop(db);
        self.wake.notify_one();
        self.network_wake.notify_one();
        result
    }

    pub(crate) fn event_guard(
        &self,
        agent: &crate::protocol::Agent,
        token: &str,
    ) -> crate::clients::NoticeGuard {
        let broker = self.clone();
        let agent = agent.clone();
        let token = token.to_owned();
        Arc::new(move || {
            let db = broker.db.lock().unwrap();
            ensure!(!db.paused()?, "Event delivery paused");
            broker.authorize_event_locked(&db, &agent, &token)
        })
    }
    fn authorize_event_locked(
        &self,
        db: &Db,
        agent: &crate::protocol::Agent,
        token: &str,
    ) -> Result<()> {
        ensure!(token.len() <= 1024, "Event authorization exceeds limit");
        let current = db.agent(&agent.name)?;
        ensure!(
            current.provider == agent.provider
                && current.session == agent.session
                && current.endpoint == agent.endpoint,
            "Event recipient registration changed"
        );
        ensure!(
            self.board_notifications
                .lock()
                .unwrap()
                .authorizes(token, &current),
            "Event subscription was removed or replaced"
        );
        Ok(())
    }
    fn revoke_event_controls_locked(&self, db: &Db) -> Result<()> {
        for (id, token) in db.event_controls()? {
            let message = db.get(&id)?;
            let valid = db.agent(&message.recipient).ok().is_some_and(|agent| {
                agent.session == message.recipient_session
                    && self.authorize_event_locked(db, &agent, &token).is_ok()
            });
            if !valid {
                db.event_control_revoke(&id)?;
            }
        }
        Ok(())
    }

    /// Shared explicit user submission path. The caller holds the DB mutex.
    pub fn board_message_submit_locked(
        &self,
        db: &Db,
        request: &crate::board_messages::Submission,
    ) -> crate::board_messages::Reply {
        use crate::board_messages::Reply;
        if !request.valid() {
            return Reply::error(400, "invalid", "Invalid board message submission");
        }
        match db.board_message_receipt(request) {
            Ok(Some(mut receipt)) => {
                receipt["duplicate"] = json!(true);
                // Old board receipts are immutable idempotency records. Normalize
                // their presentation without rewriting them or enqueueing work.
                if let Some(state) = receipt["state"].as_str().map(str::to_owned) {
                    receipt["state"] = json!(crate::protocol::delivery_state(&state));
                }
                if let Some(state) = receipt["message"]["state"].as_str().map(str::to_owned) {
                    receipt["message"]["state"] = json!(crate::protocol::delivery_state(&state));
                }
                return Reply {
                    status: 200,
                    body: receipt,
                };
            }
            Err(error) => {
                return if error
                    .downcast_ref::<crate::board_messages::IdConflict>()
                    .is_some()
                {
                    Reply::error(409, "conflict", error)
                } else {
                    Reply::error(500, "uncertain", error)
                };
            }
            Ok(None) => (),
        }
        let snapshot = match self.read_board_locked(db, &request.board) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                if let Ok(board) = crate::board_lifecycle::inspect(
                    db,
                    &self.state_dir,
                    &request.board,
                    crate::db::now(),
                ) && !board.writable()
                {
                    return Reply {
                        status: 409,
                        body: json!({"code":"archived","error":"This board is not active; no message was sent","board":board}),
                    };
                }
                return Reply::error(503, "unavailable", error);
            }
        };
        let conflict = |error: &str| {
            let mut reply = Reply::error(409, "conflict", error);
            reply.body["board"] = json!(snapshot);
            reply
        };
        if snapshot.revision != request.expected_revision {
            return conflict("Board changed; review the current control before sending");
        }
        let controls = crate::board_interaction::controls(&snapshot.markdown);
        let Some(control) = controls.iter().find(|control| {
            crate::board_interaction::control_id(&snapshot, control) == request.control_id
        }) else {
            return conflict("Message input is missing, duplicated or malformed");
        };
        let crate::board_interaction::Kind::Message { owner, .. } = &control.kind else {
            return conflict("Selected control is not a message input");
        };
        let agent = match db.agent(&owner.name) {
            Ok(agent) if owner.matches(&agent) => agent,
            _ => {
                return Reply::error(
                    503,
                    "unavailable",
                    "Exact message input owner is closed, disabled or replaced",
                );
            }
        };
        // The same rule as `Broker::send`: a Claude session with no binding has nowhere to
        // be held for, so the input is refused rather than accepted and left pending.
        if agent.provider == Provider::Claude && agent.endpoint.is_empty() {
            return Reply::error(
                503,
                "unavailable",
                crate::clients::claude::not_registered(&agent.name),
            );
        }
        match self.codex_route(db, &agent) {
            Ok(CodexRoute::Refuse(error)) => return Reply::error(503, "unavailable", error),
            Ok(_) => {}
            Err(error) => return Reply::error(500, "internal", format!("{error:#}")),
        }
        if agent.provider == Provider::Inbox
            && !db
                .inbox_enabled(&agent.name, &agent.session)
                .unwrap_or(false)
        {
            return Reply::error(503, "unavailable", "Message input inbox is disabled");
        }
        // The native admission checks and OpenCode durable queue guards in
        // Db::insert_message remain authoritative. No native conversation starts here.
        let result = (|| -> Result<Value> {
            let tx = db.conn.unchecked_transaction()?;
            let source = Agent {
                name: "user".into(),
                provider: Provider::Inbox,
                session: "user".into(),
                endpoint: String::new(),
            };
            let message = db.send(&request.id, &source, &agent, &request.text, &None)?;
            let message = self.hold_codex(db, &agent, message)?;
            let receipt = json!({"accepted":true,"id":request.id,"message":self.message_value(db, &message)?,"state":db.delivery_state(&message)?,"duplicate":false});
            tx.execute("INSERT INTO board_message_receipts(id,submission,owner,receipt) VALUES(?1,?2,?3,?4)", rusqlite::params![request.id, serde_json::to_string(request)?, serde_json::to_string(owner)?, serde_json::to_string(&receipt)?])?;
            tx.commit()?;
            Ok(receipt)
        })();
        match result {
            Ok(body) => {
                self.wake.notify_one();
                Reply { status: 200, body }
            }
            Err(error) => {
                let message = error.to_string();
                if error
                    .downcast_ref::<crate::codex_admission::Capacity>()
                    .is_some()
                    || message.contains("Queue is full")
                    || message.contains("queue is full")
                {
                    Reply::error(429, "rejected", error)
                } else if message.contains("admission")
                    || message.contains("session")
                    || message.contains("disabled")
                {
                    Reply::error(503, "unavailable", error)
                } else {
                    Reply::error(500, "uncertain", error)
                }
            }
        }
    }

    /// Caller already holds the local database administration mutex.
    pub(crate) fn read_board_locked(
        &self,
        db: &Db,
        name: &crate::board::Name,
    ) -> Result<crate::board::Snapshot> {
        crate::board_lifecycle::read_active(db, &self.state_dir, name)
    }

    /// Enrich the exact snapshots read by the bounded board listing.
    pub(crate) fn list_boards_locked(&self, db: &Db) -> Result<Vec<crate::board::Summary>> {
        crate::board_lifecycle::list_active(db, &self.state_dir)
    }

    fn validate_board_fences_locked(
        &self,
        db: &Db,
        events: &[crate::protocol::EventSelector],
        revisions: &std::collections::BTreeMap<crate::board::Name, String>,
    ) -> Result<()> {
        let names = events
            .iter()
            .map(|event| {
                let crate::protocol::EventSelector::BoardChanged { board } = event;
                board.clone()
            })
            .collect::<std::collections::BTreeSet<_>>();
        ensure!(
            revisions.len() <= 64 && revisions.keys().all(|name| names.contains(name)),
            "Board revision fences must match the requested event selectors"
        );
        for name in names {
            if !name.is_main() || revisions.contains_key(&name) {
                let current = self.read_board_locked(db, &name)?;
                ensure!(
                    revisions.get(&name) == Some(&current.revision),
                    "Named-board subscription revision is missing or stale; read the board and provide board_revisions before retrying"
                );
            }
        }
        Ok(())
    }

    pub(crate) fn archive_board_locked(
        &self,
        db: &Db,
        name: &crate::board::Name,
        expected: &str,
        now: i64,
    ) -> Result<crate::board::Snapshot> {
        let board = crate::board_lifecycle::archive(db, &self.state_dir, name, expected, now)?;
        self.board_notifications
            .lock()
            .unwrap()
            .invalidate_board(name);
        self.revoke_event_controls_locked(db)?;
        Ok(board)
    }

    pub(crate) async fn board_cleanup_loop(&self, period: std::time::Duration) {
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let result = {
                let db = self.db.lock().unwrap();
                crate::board_lifecycle::cleanup(&db, &self.state_dir, crate::db::now())
            };
            match result {
                Ok(errors) => {
                    for error in errors {
                        eprintln!("Board archive cleanup: {error}");
                    }
                }
                Err(error) => {
                    eprintln!("Board archive cleanup failed; retrying on the next pass: {error:#}")
                }
            }
        }
    }

    /// Caller holds the local DB administration mutex. HTTP additionally retains
    /// its web generation guard through this update and both observations.
    pub(crate) fn update_board_locked(
        &self,
        db: &Db,
        name: &crate::board::Name,
        expected: &str,
        edits: &[crate::board::Edit],
        actor: Option<&crate::protocol::Agent>,
    ) -> Result<crate::board::Snapshot> {
        let before = self.read_board_locked(db, name)?;
        if before.revision != expected {
            return Err(crate::board::Conflict { current: before }.into());
        }
        let raw_expected = crate::board::snapshot(
            &self.state_dir,
            name,
            before.markdown.clone(),
            before.exists,
        )
        .revision;
        self.board_notifications.lock().unwrap().observe_named(
            name,
            &before.revision,
            None,
            std::time::Instant::now(),
        );
        let board = match crate::board::update_named(&self.state_dir, name, &raw_expected, edits) {
            Ok(board) => crate::board_lifecycle::enrich_written(db, &self.state_dir, board)?,
            Err(error) => {
                if let Some(conflict) = error.downcast_ref::<crate::board::Conflict>() {
                    return Err(crate::board::Conflict {
                        current: crate::board_lifecycle::enrich_written(
                            db,
                            &self.state_dir,
                            conflict.current.clone(),
                        )?,
                    }
                    .into());
                }
                return Err(error);
            }
        };
        self.board_notifications.lock().unwrap().observe_named(
            name,
            &board.revision,
            actor,
            std::time::Instant::now(),
        );
        Ok(board)
    }

    pub fn discovery_status(&self, status: Value) {
        *self.discovery_status.lock().unwrap() = status;
    }

    async fn dispatch(&self) -> Result<()> {
        let mut workers = JoinSet::new();
        let mut codex_workers = CodexWorkers::default();
        loop {
            self.blocking(move |broker| -> Result<()> {
                let db = broker.db.lock().unwrap();
                let now = crate::db::now();
                // Unresolved receipts block their session queue; reconcile them
                // read-only with bounded backoff instead of waiting for a manual retry.
                if let Err(error) = db.opencode_sweep_uncertain(now) {
                    eprintln!("OpenCode reconciliation sweep failed: {error:#}");
                }
                let mut state = broker.board_notifications.lock().unwrap();
                state.prune(|name| db.agent(name).ok());
                Ok(())
            })
            .await?;
            // Construct and enable before querying so arrivals cannot be lost between query and wait.
            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            while workers.len() < 16 {
                let busy_codex = codex_workers.sessions();
                let next = self
                    .blocking(move |broker| -> Result<_> {
                        // Readiness and housekeeping only matter for a claimable message.
                        if !broker.db.lock().unwrap().has_claimable()? {
                            return Ok(None);
                        }
                        let readiness = broker.native_readiness();
                        let claimed = {
                            let mut db = broker.db.lock().unwrap();
                            broker.revoke_event_controls_locked(&db)?;
                            db.topic_push_revoke_obsolete()?;
                            db.claim_excluding_codex(&busy_codex, Some(&readiness))?
                        };
                        Ok(claimed
                            .map(|(msg, agent)| {
                                let machines = broker.delivery_machines(&msg)?;
                                let db = broker.db.lock().unwrap();
                                let dispatch = if agent.provider == Provider::OpenCode {
                                    let content = crate::clients::Adapter::OpenCode
                                        .message_content(&msg, &broker.state_dir, &machines);
                                    match db.opencode_dispatch(&msg, &agent, &content) {
                                        Ok(dispatch) => Some(dispatch),
                                        Err(error) => {
                                            db.opencode_dispatch_failed(
                                                &msg.id,
                                                &error.to_string(),
                                            )?;
                                            return Ok(None);
                                        }
                                    }
                                } else {
                                    None
                                };
                                let raw_codex_notice = agent.provider == Provider::Codex
                                    && db.codex_is_notice(&msg.id)?;
                                let event_token = db.event_control_token(&msg.id)?;
                                Ok::<_, anyhow::Error>(Some((
                                    msg,
                                    agent,
                                    machines,
                                    dispatch,
                                    raw_codex_notice,
                                    event_token,
                                )))
                            })
                            .transpose()?
                            .flatten())
                    })
                    .await?;
                let Some((msg, agent, machines, dispatch, raw_codex_notice, event_token)) = next
                else {
                    break;
                };
                let this = self.clone();
                let worker_agent = agent.clone();
                let worker = workers.spawn(async move {
                    let mut outcome = if raw_codex_notice {
                        if let Some(token) = &event_token {
                            crate::clients::codex::deliver_guarded(
                                &msg,
                                &msg.body,
                                Some(this.event_guard(&agent, token)),
                            )
                            .await
                        } else {
                            crate::clients::deliver_content(&agent, &msg, &msg.body).await
                        }
                    } else if let Some(dispatch) = &dispatch {
                        crate::clients::opencode::deliver_dispatch(&this.state_dir, &agent, dispatch).await
                    } else {
                        delivery::deliver_with_machines(
                            &agent,
                            &msg,
                            &this.codex_bin,
                            &this.state_dir,
                            &machines,
                        )
                        .await
                    };
                    if raw_codex_notice && outcome.state == "submitted" {
                        outcome.detail = "Native accepted typed control".into();
                    }
                    if matches!(outcome.state, "failed" | "offline") {
                        eprintln!("Control {} failed: {}", msg.id, outcome.detail);
                    } else if outcome.state == "uncertain" {
                        eprintln!(
                            "Control {} has Unknown delivery after an ambiguous native attempt; inspect the native conversation, without resubmission: {}",
                            msg.id, outcome.detail
                        );
                    }
                    let finish_id = msg.id.clone();
                    let attempted = agent.endpoint.clone();
                    let result = this
                        .blocking(move |finish_broker| {
                            let db = finish_broker.db.lock().unwrap();
                            if let Some(dispatch) = &dispatch {
                                db.opencode_finish(
                                    &msg.id,
                                    dispatch,
                                    outcome.state,
                                    &outcome.detail,
                                )
                            } else if outcome.state == "offline" {
                                // Nothing was written. A message held for the session may need
                                // to wake it, which is decided here for a socket that only
                                // refused (a gone file was already handled when it was sent).
                                if db.finish_offline(&msg.id, &attempted, &outcome.detail)? {
                                    let held = db.get(&msg.id)?;
                                    finish_broker.hold_offline(&db, held)?;
                                }
                                Ok(())
                            } else {
                                db.finish(&msg.id, outcome.state, &outcome.detail)
                            }
                        })
                        .await;
                    if let Err(e) = result {
                        eprintln!("Could not persist delivery outcome {}: {e:#}", finish_id);
                    }
                    this.wake.notify_one();
                    this.network_wake.notify_one();
                });
                codex_workers.track(worker.id(), &worker_agent);
            }
            // Every new message wakes this loop. A claimable message may only be
            // waiting on native readiness (poll); otherwise sleep until the next
            // reconcile is due, and not at all when nothing is pending.
            let wait = self
                .blocking(|broker| {
                    let db = broker.db.lock().unwrap();
                    Ok(if db.has_claimable()? {
                        Some(Duration::from_secs(1))
                    } else {
                        db.next_reconcile_in()?
                    })
                })
                .await?;
            tokio::select! {
                _=&mut notified=>{},
                _=async {
                    match wait {
                        Some(delay) => tokio::time::sleep(delay).await,
                        None => std::future::pending().await,
                    }
                }=>{},
                Some(result)=workers.join_next_with_id(),if !workers.is_empty()=>{
                    codex_workers.completed(&result);
                    result.context("Delivery task panicked")?;
                },
            }
        }
    }

    async fn connection(&self, stream: UnixStream) -> Result<()> {
        ensure!(
            stream.peer_cred()?.uid() == unsafe { libc::geteuid() },
            "Foreign user connection refused"
        );
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read).take(MAX_FRAME as u64 + 1);
        let mut frame = Vec::new();
        timeout(Duration::from_secs(5), reader.read_until(b'\n', &mut frame)).await??;
        let response = Response::from_result(
            async {
                ensure!(
                    frame.len() <= MAX_FRAME && frame.last() == Some(&b'\n'),
                    "Request must be one newline-terminated JSON frame, at most 256 KiB"
                );
                self.request_async(serde_json::from_slice(&frame).map_err(|error| {
                    if ["opencode_observe", "opencode_heartbeat", "opencode_close"]
                        .iter()
                        .any(|op| frame.windows(op.len()).any(|w| w == op.as_bytes()))
                    {
                        anyhow::anyhow!("OpenCode plugin is outdated; restart OpenCode")
                    } else {
                        anyhow::Error::new(error).context("Invalid request")
                    }
                })?)
                .await
            }
            .await,
        );
        let mut bytes = serde_json::to_vec(&response)?;
        bytes.push(b'\n');
        timeout(Duration::from_secs(5), write.write_all(&bytes)).await??;
        Ok(())
    }
}

pub async fn serve(bound: BoundServer) -> Result<()> {
    serve_with_discovery(bound, None).await
}

pub async fn serve_with_discovery(bound: BoundServer, codex_home: Option<PathBuf>) -> Result<()> {
    let permits = Arc::new(Semaphore::new(64));
    let mut connections = JoinSet::new();
    let broker = bound.broker.clone();
    let dispatcher = broker.dispatch();
    tokio::pin!(dispatcher);
    let web_server = crate::web::run(broker.clone());
    tokio::pin!(web_server);
    let pairing_notifications = crate::pairing_notifications::run(broker.clone());
    tokio::pin!(pairing_notifications);
    let board_notifications = crate::board_notifications::run(broker.clone());
    tokio::pin!(board_notifications);
    let board_cleanup = broker.board_cleanup_loop(std::time::Duration::from_secs(300));
    tokio::pin!(board_cleanup);
    let networking = crate::network::worker::run(broker.clone());
    tokio::pin!(networking);
    let observer = crate::clients::observe(
        bound.broker.codex_state.clone(),
        codex_home,
        bound.broker.discovery_status.clone(),
    );
    tokio::pin!(observer);
    let update_checks = crate::update::run_checks(broker.state_dir.clone());
    tokio::pin!(update_checks);
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    eprintln!(
        "agent-bridge {} listening at {}",
        crate::VERSION,
        bound.socket.display()
    );
    let result = loop {
        tokio::select! {
            res=bound.listener.accept(), if permits.available_permits() > 0=>{
                let (stream,_)=res?;
                // Only this loop acquires permits, so the guarded accept cannot
                // race another acquirer. Leave excess peers in the bounded OS
                // listen backlog rather than dropping an unread request.
                let permit=permits.clone().try_acquire_owned().expect("accept requires a connection permit");
                let broker=bound.broker.clone();
                connections.spawn(async move {let _permit=permit;if let Err(e)=broker.connection(stream).await{eprintln!("Connection: {e:#}");}});
            },
            Some(_)=connections.join_next(),if !connections.is_empty()=>{},
            res=&mut dispatcher=>break res,
            _=&mut web_server=>unreachable!("Web worker runs until shutdown"),
            res=&mut pairing_notifications=>break res,
            res=&mut board_notifications=>break res,
            _=&mut board_cleanup=>unreachable!("Board archive cleanup runs until shutdown"),
            _=&mut networking=>unreachable!("Network worker runs until shutdown"),
            _=&mut observer=>unreachable!("Discovery observer runs until shutdown"),
            _=&mut update_checks=>unreachable!("Update checker runs until shutdown"),
            _=tokio::signal::ctrl_c()=>break Ok(()),
            _=terminate.recv()=>break Ok(()),
        }
    };
    broker.web_control.lock().unwrap().disable();
    connections.abort_all();
    result
}

/// Project only documented board snapshot locations from older brokers. Keep
/// unrelated records and authored Markdown byte-exact.
fn logical_board_rpc_result(request: &Request, mut value: Value) -> Value {
    fn snapshot(value: &mut Value) {
        if let Some(object) = value.as_object_mut() {
            object.remove("path");
        }
    }
    match request {
        Request::BoardRead
        | Request::NamedBoardRead { .. }
        | Request::BoardCreate { .. }
        | Request::BoardInspect { .. }
        | Request::BoardArchive { .. }
        | Request::BoardRestore { .. } => snapshot(&mut value),
        Request::BoardUpdate { .. }
        | Request::NamedBoardUpdate { .. }
        | Request::AddBoardMessageInput { .. }
        | Request::BoardMessageSend { .. } => {
            if let Some(board) = value.get_mut("board") {
                snapshot(board);
            }
        }
        Request::BoardList | Request::BoardArchivedList => {
            if let Some(boards) = value.as_array_mut() {
                for board in boards {
                    snapshot(board);
                }
            }
        }
        _ => (),
    }
    value
}

pub async fn rpc(state_dir: &Path, req: &Request) -> Result<Value> {
    let path = state_dir.join("bridge.sock");
    let operation = async {
        let stream = UnixStream::connect(&path).await.with_context(|| {
            format!(
                "Cannot connect to {}; check service status and this command's permission to access the Unix socket",
                path.display()
            )
        })?;
        ensure!(
            stream.peer_cred()?.uid() == unsafe { libc::geteuid() },
            "Service is owned by another user"
        );
        let (read, mut write) = stream.into_split();
        let mut bytes = serde_json::to_vec(req)?;
        bytes.push(b'\n');
        ensure!(bytes.len() <= MAX_FRAME, "Request exceeds 256 KiB");
        write.write_all(&bytes).await?;
        let mut reader = BufReader::new(read).take(40 * 1024 * 1024);
        let mut frame = Vec::new();
        reader.read_until(b'\n', &mut frame).await?;
        ensure!(
            frame.last() == Some(&b'\n'),
            "Service closed without a complete response; use the same --id to retry a send safely"
        );
        let response: Response = serde_json::from_slice(&frame)?;
        if !response.ok {
            let error = response.error.unwrap_or_default();
            if response.send_persisted == Some(false) {
                return Err(crate::protocol::SendNotPersisted(error).into());
            }
            anyhow::bail!("{error}")
        }
        Ok(logical_board_rpc_result(
            req,
            response.result.unwrap_or(Value::Null),
        ))
    };
    let seconds = if matches!(
        req,
        Request::ContactConnect { .. } | Request::ContactLocation { .. }
    ) {
        25
    } else {
        10
    };
    timeout(Duration::from_secs(seconds), operation)
        .await
        .context("Service request timed out; retry sends with the same --id")?
}

#[cfg(test)]
mod request_scheduling_tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_blocking_request_retains_service_ownership_until_finished() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state");
        let bound = Broker::bind(state.clone(), "/missing/codex".into()).unwrap();
        let broker = bound.broker.clone();
        let held = broker.clone();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let ready = barrier.clone();
        let (release, wait) = std::sync::mpsc::channel();
        let owner = std::thread::spawn(move || {
            let _guard = held.db.lock().unwrap();
            ready.wait();
            let _ = wait.recv_timeout(Duration::from_secs(2));
        });
        barrier.wait();
        let request = tokio::spawn(async move {
            broker
                .request_async(Request::List {
                    all: false,
                    max_age_days: 7,
                })
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        request.abort();
        let _ = request.await;
        drop(bound);
        let replacement_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(state.join("service.lock"))
            .unwrap();
        let acquired = replacement_lock.try_lock_exclusive().is_ok();
        if acquired {
            FileExt::unlock(&replacement_lock).unwrap();
        }
        release.send(()).unwrap();
        owner.join().unwrap();
        assert!(
            !acquired,
            "replacement broker acquired ownership while an old blocking request could still mutate state"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn database_contention_does_not_block_async_request_timers() {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = bound.broker.clone();
        let held = broker.clone();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let ready = barrier.clone();
        let owner = std::thread::spawn(move || {
            let _guard = held.db.lock().unwrap();
            ready.wait();
            std::thread::sleep(Duration::from_millis(400));
        });
        barrier.wait();
        let started = std::time::Instant::now();
        let request = tokio::spawn(async move {
            broker
                .request_async(Request::List {
                    all: false,
                    max_age_days: 7,
                })
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let elapsed = started.elapsed();
        request.await.unwrap().unwrap();
        owner.join().unwrap();
        assert!(
            elapsed < Duration::from_millis(200),
            "database contention blocked the async runtime for {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn claude_topic_notification_uses_the_direct_message_frame() {
        use crate::topics::{AgentRef, TopicLimits, TopicPublication};
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncReadExt;
        let root = tempfile::Builder::new()
            .prefix("ab-topic-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = root.path().join("native.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let agent = crate::protocol::Agent {
            name: "claude-topic".into(),
            provider: Provider::Claude,
            session: uuid::Uuid::new_v4().to_string(),
            endpoint: socket.to_string_lossy().into_owned(),
        };
        let bound = Broker::bind(root.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = bound.broker.clone();
        {
            let mut db = broker.db.lock().unwrap();
            db.claude_bind(&agent.session, &agent.endpoint, None)
                .unwrap();
            db.register(&agent, false).unwrap();
            let local = libp2p_identity::Keypair::generate_ed25519()
                .public()
                .to_peer_id()
                .to_string();
            let topic = db
                .topic_create(&local, "Parity", &TopicLimits::default())
                .unwrap()
                .reference;
            let identity = AgentRef {
                bridge_id: None,
                agent_id: format!("claude-{}", agent.session),
            };
            db.topic_push_set(&local, &topic, &identity, "all").unwrap();
            db.topic_publish(
                &local,
                &TopicPublication {
                    topic,
                    id: uuid::Uuid::new_v4().to_string(),
                    author: AgentRef {
                        bridge_id: None,
                        agent_id: "inbox-user".into(),
                    },
                    body: "hello topic".into(),
                    parent: None,
                    mentions: vec![],
                },
                &TopicLimits::default(),
            )
            .unwrap();
        }
        let dispatcher = tokio::spawn(async move { broker.dispatch().await });
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        dispatcher.abort();
        let frame: Value = serde_json::from_slice(&bytes).unwrap();
        let content = frame["message"]["content"].as_str().unwrap();
        assert!(
            content.starts_with("<cross-session-message from-name=\"@topic\">"),
            "topic notification must use the DM renderer, got: {content}"
        );
        assert!(content.contains("Agent Bridge topic notification"));
        assert!(content.contains("Reply to: @topic"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn database_contention_in_dispatch_does_not_block_async_timers() {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = bound.broker.clone();
        let held = broker.clone();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let ready = barrier.clone();
        let owner = std::thread::spawn(move || {
            let _guard = held.db.lock().unwrap();
            ready.wait();
            std::thread::sleep(Duration::from_millis(400));
        });
        barrier.wait();
        let started = std::time::Instant::now();
        let dispatcher = tokio::spawn(async move { broker.dispatch().await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let elapsed = started.elapsed();
        dispatcher.abort();
        let _ = dispatcher.await;
        owner.join().unwrap();
        assert!(
            elapsed < Duration::from_millis(200),
            "dispatch blocked the async runtime for {elapsed:?}"
        );
    }
}

#[cfg(test)]
mod machine_tests {
    use super::*;

    #[tokio::test]
    async fn resolver_names_agents_from_the_client_once_per_call() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let mut bound =
            Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let session = "97e8d81e-073d-4cde-a017-4a8255b7b3b8";
        let other = "11111111-2222-4333-8444-555555555555";
        let calls = directory.path().join("calls");
        let script = directory.path().join("claude");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho x >> {}\nprintf '[{{\"sessionId\":\"{session}\",\"name\":\"Plan\\\\u202ener\"}},{{\"sessionId\":\"{other}\"}}]'\n",
                calls.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        bound.broker.claude_state = Arc::new(crate::clients::claude_discovery::State::new(script));
        let broker = &bound.broker;
        let route = format!("claude-{session}");
        let named = broker.resolve_agent(&route, None);
        assert_eq!(named.name, "Planner");
        assert_eq!(
            (named.id.as_str(), named.provider.clone(), named.local),
            (route.as_str(), Some(Provider::Claude), true)
        );
        assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);
        // No client name: the single fallback, not the raw route.
        assert_eq!(
            broker.resolve_agent(&format!("claude-{other}"), None).name,
            "Claude 5555"
        );
        // Explicit aliases are already the agent's chosen name; unknown routes stay as given.
        broker
            .db
            .lock()
            .unwrap()
            .register(
                &crate::protocol::Agent {
                    name: "reviewer".into(),
                    provider: Provider::Codex,
                    session: session.into(),
                    endpoint: String::new(),
                },
                false,
            )
            .unwrap();
        assert_eq!(broker.resolve_agent("reviewer", None).name, "reviewer");
        assert_eq!(broker.resolve_agent("missing", None).name, "missing");
        // Remote senders: the attached label is untrusted and sanitized; without it, the fallback.
        let remote = broker.resolve_agent("unknown-peer/reviewer", Some("Dev\u{202e}\nAgent"));
        assert_eq!(
            (remote.name.as_str(), remote.local, remote.label()),
            ("DevAgent", false, "unknown-peer/DevAgent".to_string())
        );
        assert_eq!(
            broker
                .resolve_agent(&format!("unknown-peer/claude-{session}"), None)
                .name,
            "Claude b3b8"
        );
    }

    #[tokio::test]
    async fn many_distinct_claude_agents_cost_one_native_read_per_request() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let mut bound =
            Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let sessions = [
            "97e8d81e-073d-4cde-a017-4a8255b7b3b1",
            "97e8d81e-073d-4cde-a017-4a8255b7b3b2",
            "97e8d81e-073d-4cde-a017-4a8255b7b3b3",
            "97e8d81e-073d-4cde-a017-4a8255b7b3b4",
        ];
        let calls = directory.path().join("calls");
        let script = directory.path().join("claude");
        let rows: Vec<String> = sessions
            .iter()
            .enumerate()
            .map(|(i, s)| format!("{{\"sessionId\":\"{s}\",\"name\":\"Agent {i}\"}}"))
            .collect();
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho x >> {}\nprintf '[{}]'\n",
                calls.display(),
                rows.join(",")
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        bound.broker.claude_state = Arc::new(crate::clients::claude_discovery::State::new(script));
        let broker = &bound.broker;
        let routes: Vec<String> = sessions.iter().map(|s| format!("claude-{s}")).collect();
        {
            let db = broker.db.lock().unwrap();
            for pair in routes.windows(2) {
                db.send_names(
                    &uuid::Uuid::new_v4().to_string(),
                    &pair[0],
                    &pair[1],
                    "hi",
                    &None,
                )
                .unwrap();
            }
        }
        let reads = || std::fs::read_to_string(&calls).map_or(0, |c| c.lines().count());
        let history = broker
            .request(Request::History {
                agent: None,
                limit: 10,
            })
            .unwrap();
        let mut names: Vec<_> = history
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| [&m["sender_agent"]["name"], &m["recipient_agent"]["name"]])
            .map(|n| n.as_str().unwrap().to_owned())
            .collect();
        names.sort();
        names.dedup();
        assert_eq!(names, ["Agent 0", "Agent 1", "Agent 2", "Agent 3"]);
        assert_eq!(
            reads(),
            1,
            "history resolves every agent from one Claude read"
        );
        let query: crate::web::WebQuery = serde_urlencoded::from_str("").unwrap();
        let page = broker.web_messages(query).unwrap();
        assert_eq!(page["messages"].as_array().unwrap().len(), 3);
        assert_eq!(reads(), 2, "a web page is one more Claude read");
    }

    #[tokio::test]
    async fn a_remote_sender_label_is_per_message_within_one_request() {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let route = "unknown-peer/reviewer";
        let mut seen = AgentRefs::default();
        let names: Vec<String> = [Some("First"), None, Some("Second\u{202e}")]
            .into_iter()
            .map(|label| broker.agent_ref_once(route, label, &mut seen).name)
            .collect();
        assert_eq!(names, ["First", "reviewer", "Second"]);
    }

    /// A Claude directory that records every call, so a test can prove a send never starts one.
    fn counting_claude_directory(
        directory: &std::path::Path,
        bound: &mut BoundServer,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let calls = directory.join("calls");
        let script = directory.join("claude");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho x >> {}\nprintf '[]'\n", calls.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        bound.broker.claude_state = Arc::new(crate::clients::claude_discovery::State::new(script));
        calls
    }

    fn bind_claude(broker: &Broker, session: &str, socket: &std::path::Path) -> String {
        broker
            .request(Request::ClaudeBind {
                session: session.into(),
                endpoint: socket.to_string_lossy().into_owned(),
                orca_session: None,
            })
            .unwrap();
        format!("claude-{session}")
    }

    #[tokio::test]
    async fn a_claude_send_uses_the_bound_socket_without_starting_the_claude_directory() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let mut bound =
            Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let calls = counting_claude_directory(directory.path(), &mut bound);
        let sockets = directory.path().join("s");
        std::fs::create_dir(&sockets).unwrap();
        std::fs::set_permissions(&sockets, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = sockets.join("r.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let broker = &bound.broker;
        let sender = bind_claude(broker, "97e8d81e-073d-4cde-a017-4a8255b7b3b8", &socket);
        let recipient = bind_claude(broker, "11111111-2222-4333-8444-555555555555", &socket);
        let sent = broker
            .request(Request::Send {
                id: uuid::Uuid::new_v4().to_string(),
                sender,
                recipient,
                body: "hello".into(),
                parent: None,
            })
            .unwrap();
        assert!(sent["id"].is_string(), "{sent}");
        assert!(
            !calls.exists(),
            "a send must not run `claude agents --json`"
        );
    }

    #[tokio::test]
    async fn a_claude_session_that_never_bound_a_socket_is_still_refused_before_anything_is_stored()
    {
        let directory = tempfile::tempdir().unwrap();
        let mut bound =
            Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let calls = counting_claude_directory(directory.path(), &mut bound);
        let broker = &bound.broker;
        let (live, _listener) = claude_listener(directory.path(), "s.sock");
        let sender = bind_claude(broker, "97e8d81e-073d-4cde-a017-4a8255b7b3b8", &live);
        let id = uuid::Uuid::new_v4().to_string();
        let error = broker
            .request(Request::Send {
                id: id.clone(),
                sender,
                recipient: "claude-11111111-2222-4333-8444-555555555555".into(),
                body: "hello".into(),
                parent: None,
            })
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::protocol::SendNotPersisted>()
                .is_some(),
            "{error:#}"
        );
        assert!(format!("{error:#}").contains("not registered"), "{error:#}");
        assert!(broker.request(Request::Get { id }).is_err());
        assert!(!calls.exists());
    }

    fn codex_sender(
        directory: &std::path::Path,
        broker: &Broker,
    ) -> (String, std::os::unix::net::UnixListener) {
        let (live, listener) = claude_listener(directory, "s.sock");
        (
            bind_claude(broker, "97e8d81e-073d-4cde-a017-4a8255b7b3b8", &live),
            listener,
        )
    }

    fn send_to_codex(broker: &Broker, sender: &str, session: &str, id: &str) -> Result<Value> {
        broker.request(Request::Send {
            id: id.into(),
            sender: sender.into(),
            recipient: format!("codex-{session}"),
            body: "hello".into(),
            parent: None,
        })
    }

    #[tokio::test]
    async fn a_send_is_refused_only_when_the_connected_daemon_completely_lists_other_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let (sender, _listener) = codex_sender(directory.path(), broker);
        let loaded = "01a22979-4139-7091-840e-c03c87322794";
        let other = "11a22979-4139-7091-840e-c03c87322794";
        broker.codex_state.observe_loaded(&[loaded]);
        let new_id = || uuid::Uuid::new_v4().to_string();
        let accepted = send_to_codex(broker, &sender, loaded, &new_id()).unwrap();
        assert_eq!(accepted["state"], "pending", "{accepted}");
        assert!(accepted["detail"].is_null(), "{accepted}");
        let refused_id = new_id();
        let error = send_to_codex(broker, &sender, other, &refused_id).unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::protocol::SendNotPersisted>()
                .is_some(),
            "{error:#}"
        );
        let text = format!("{error:#}");
        assert!(text.contains("is not reachable"), "{text}");
        assert!(text.contains("does not list its session"), "{text}");
        assert!(text.contains("orca orchestration send"), "{text}");
        assert!(
            text.contains("trust the Agent Bridge hook once with /hooks"),
            "{text}"
        );
        // The refused id was never stored.
        assert!(broker.request(Request::Get { id: refused_id }).is_err());
    }

    #[tokio::test]
    async fn every_unfinished_codex_observation_holds_the_send_with_a_detail_until_the_session_appears()
     {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let (sender, _listener) = codex_sender(directory.path(), broker);
        let session = "01a22979-4139-7091-840e-c03c87322794";
        let held = |broker: &Broker| {
            let id = uuid::Uuid::new_v4().to_string();
            let sent = send_to_codex(broker, &sender, session, &id).unwrap();
            assert_eq!(sent["state"], "pending", "{sent}");
            assert_eq!(sent["detail"], crate::clients::codex::HELD_DETAIL, "{sent}");
            let read = broker.request(Request::Get { id: id.clone() }).unwrap();
            assert_eq!(read["detail"], crate::clients::codex::HELD_DETAIL, "{read}");
            id
        };
        // Never connected, then connected with the list still loading, then dropped again.
        let first = held(broker);
        broker.codex_state.observe_incomplete();
        let second = held(broker);
        broker.codex_state.observe_disconnected();
        let third = held(broker);
        // A stored id is returned as stored even while the observation is down.
        let again = send_to_codex(broker, &sender, session, &first).unwrap();
        assert_eq!(again["id"], first);
        // The session appears: every held message is claimed, in order, and delivery replaces
        // the held detail.
        broker.codex_state.observe_loaded(&[session]);
        for expected in [&first, &second, &third] {
            let readiness = broker.native_readiness();
            let (message, _) = broker
                .db
                .lock()
                .unwrap()
                .claim_excluding_codex(&[], Some(&readiness))
                .unwrap()
                .expect("a held message is claimed once the session is listed");
            assert_eq!(&message.id, expected);
            // Once claimed it is being delivered, so it no longer says it is held.
            let claimed = broker
                .request(Request::Get {
                    id: message.id.clone(),
                })
                .unwrap();
            assert!(claimed["detail"].is_null(), "{claimed}");
            broker
                .db
                .lock()
                .unwrap()
                .finish(&message.id, "submitted", "native accepted")
                .unwrap();
            let read = broker.request(Request::Get { id: message.id }).unwrap();
            assert_eq!(read["state"], "delivered", "{read}");
            assert_eq!(read["detail"], "native accepted");
        }
    }

    #[tokio::test]
    async fn a_stored_message_is_marked_held_even_if_the_observation_changed_after_the_send_check()
    {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let (sender, _listener) = codex_sender(directory.path(), broker);
        let session = "01a22979-4139-7091-840e-c03c87322794";
        let sent = send_to_codex(broker, &sender, session, &uuid::Uuid::new_v4().to_string());
        let id = sent.unwrap()["id"].as_str().unwrap().to_owned();
        // The daemon now completely lists other sessions only (a refusal if asked again).
        broker
            .codex_state
            .observe_loaded(&["11a22979-4139-7091-840e-c03c87322794"]);
        let db = broker.db.lock().unwrap();
        db.conn
            .execute("UPDATE messages SET detail=NULL WHERE id=?1", [&id])
            .unwrap();
        let agent = db.agent(&format!("codex-{session}")).unwrap();
        let message = broker
            .hold_codex(&db, &agent, db.get(&id).unwrap())
            .unwrap();
        assert_eq!(
            message.detail.as_deref(),
            Some(crate::clients::codex::HELD_DETAIL)
        );
    }

    #[tokio::test]
    async fn a_queued_codex_message_the_daemon_stops_listing_or_that_is_retried_says_it_is_held() {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let (sender, _listener) = codex_sender(directory.path(), broker);
        let session = "01a22979-4139-7091-840e-c03c87322794";
        let other = "11a22979-4139-7091-840e-c03c87322794";
        let claim = || {
            let readiness = broker.native_readiness();
            broker
                .db
                .lock()
                .unwrap()
                .claim_excluding_codex(&[], Some(&readiness))
                .unwrap()
        };
        let detail =
            |id: &str| broker.request(Request::Get { id: id.into() }).unwrap()["detail"].clone();
        // Listed when sent (no note), then dropped by the daemon before it is claimed.
        broker.codex_state.observe_loaded(&[session]);
        let id = uuid::Uuid::new_v4().to_string();
        let sent = send_to_codex(broker, &sender, session, &id).unwrap();
        assert!(sent["detail"].is_null(), "{sent}");
        broker.codex_state.observe_loaded(&[other]);
        assert!(claim().is_none());
        assert_eq!(detail(&id), crate::clients::codex::HELD_DETAIL);
        // Listed again: claimed, the note is cleared, and delivery fails definitely.
        broker.codex_state.observe_loaded(&[session]);
        let (message, _) = claim().unwrap();
        assert_eq!(message.id, id);
        assert!(detail(&id).is_null());
        broker
            .db
            .lock()
            .unwrap()
            .finish(&id, "failed", "native rejected")
            .unwrap();
        // Retried while the session is not listed: pending again, and it says why.
        broker.codex_state.observe_loaded(&[other]);
        let retried = broker
            .request(Request::Retry {
                id: id.clone(),
                allow_duplicate: false,
            })
            .unwrap();
        assert_eq!(retried["state"], "pending", "{retried}");
        assert!(retried["detail"].is_null(), "{retried}");
        assert!(claim().is_none());
        assert_eq!(detail(&id), crate::clients::codex::HELD_DETAIL);
    }

    #[tokio::test]
    async fn a_board_message_input_follows_the_same_codex_rule() {
        use crate::board_messages::Submission;
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let session = "01a22979-4139-7091-840e-c03c87322794";
        let before: crate::board::Snapshot =
            serde_json::from_value(broker.request(Request::BoardRead).unwrap()).unwrap();
        let added = broker
            .request(Request::AddBoardMessageInput {
                agent: format!("codex-{session}"),
                board: Default::default(),
                expected_revision: before.revision,
                id: "compose".into(),
                label: "Message codex".into(),
            })
            .unwrap();
        assert_eq!(added["applied"], true, "{added}");
        let board: crate::board::Snapshot = serde_json::from_value(added["board"].clone()).unwrap();
        let controls = crate::board_interaction::controls(&board.markdown);
        let control_id = crate::board_interaction::control_id(&board, &controls[0]);
        let send = || {
            broker
                .request(Request::BoardMessageSend {
                    request: Submission {
                        board: Default::default(),
                        expected_revision: board.revision.clone(),
                        control_id: control_id.clone(),
                        id: uuid::Uuid::new_v4().to_string(),
                        text: "hello".into(),
                    },
                })
                .unwrap()
        };
        // The daemon completely lists other sessions only: refused, nothing stored.
        broker
            .codex_state
            .observe_loaded(&["11a22979-4139-7091-840e-c03c87322794"]);
        let refused = send();
        assert_eq!(refused["accepted"], false, "{refused}");
        assert_eq!(refused["code"], "unavailable", "{refused}");
        assert!(
            refused["error"]
                .as_str()
                .unwrap()
                .contains("is not reachable"),
            "{refused}"
        );
        assert_eq!(broker.db.lock().unwrap().counts().unwrap(), json!({}));
        // Daemon not connected: held, and the receipt says so.
        broker.codex_state.observe_disconnected();
        let held = send();
        assert_eq!(held["accepted"], true, "{held}");
        assert_eq!(
            held["message"]["detail"],
            crate::clients::codex::HELD_DETAIL,
            "{held}"
        );
        // Listed: accepted with no hold note.
        broker.codex_state.observe_loaded(&[session]);
        let accepted = send();
        assert_eq!(accepted["accepted"], true, "{accepted}");
        assert!(accepted["message"]["detail"].is_null(), "{accepted}");
    }

    const CODEX_SESSION: &str = "01a22979-4139-7091-840e-c03c87322794";
    const CODEX_ORCA: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";

    /// A Codex thread's start hook, as it reports the Orca chat the thread runs in.
    fn codex_hook(broker: &Broker, session: &str, orca: Option<&str>) {
        broker
            .request(Request::CodexOrca {
                session: session.into(),
                orca_session: orca.map(Into::into),
            })
            .unwrap();
    }

    fn wait_for_state(broker: &Broker, id: &str, state: &str) -> Value {
        for _ in 0..500 {
            let read = broker.request(Request::Get { id: id.into() }).unwrap();
            if read["state"] == state {
                return read;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("message never reached {state}");
    }

    /// A broker whose Orca CLI is a recording stub, a Claude sender running in Orca and a
    /// Codex session on the other end that the daemon completely lists nothing of.
    fn orca_codex_fixture(
        directory: &std::path::Path,
    ) -> (BoundServer, std::path::PathBuf, String, String) {
        let mut bound = Broker::bind(directory.join("state"), "/missing/codex".into()).unwrap();
        let (cli, calls) = fake_orca(directory);
        bound.broker.orca_cli = cli;
        let (live, listener) = claude_listener(directory, "sender.sock");
        std::mem::forget(listener);
        let sender = bind_claude(&bound.broker, SENDER_SESSION, &live);
        bind_in_orca(&bound.broker, SENDER_SESSION, &live, SENDER_ORCA);
        bound.broker.codex_state.observe_loaded(&[]);
        let recipient = format!("codex-{CODEX_SESSION}");
        (bound, calls, sender, recipient)
    }

    /// AGB-75: a Codex chat in Orca is not on the native daemon, but its start hook reported the
    /// Orca chat. The message is accepted and stored, the chat gets one fixed-text note that
    /// tells it to read its inbox, and the message settles as Unknown with a detail that says
    /// what the bridge could and could not see.
    #[tokio::test]
    async fn a_codex_chat_in_orca_is_accepted_woken_with_the_inbox_note_and_settles_unknown() {
        let directory = tempfile::tempdir().unwrap();
        let (bound, calls, sender, recipient) = orca_codex_fixture(directory.path());
        let broker = &bound.broker;
        codex_hook(broker, CODEX_SESSION, Some(CODEX_ORCA));
        let sent = send_to(broker, &sender, &recipient, "SECRET-BODY");
        assert_eq!(sent["state"], "pending", "{sent}");
        let id = sent["id"].as_str().unwrap();
        let settled = wait_for_state(broker, id, "unknown");
        assert_eq!(
            settled["detail"],
            crate::clients::codex::ORCA_WOKEN,
            "{settled}"
        );
        let recorded = std::fs::read_to_string(&calls).unwrap();
        assert_eq!(recorded.lines().count(), 1, "{recorded}");
        assert!(recorded.contains(&format!("--from orca_session_id:{SENDER_ORCA}")));
        assert!(recorded.contains(&format!("--to orca_session_id:{CODEX_ORCA}")));
        assert!(
            recorded.contains("list_messages"),
            "the note says where to read the message: {recorded}"
        );
        assert!(!recorded.contains("SECRET-BODY"), "{recorded}");
        assert!(!recorded.contains(&sender) && !recorded.contains(CODEX_SESSION));
        // What the chat does next: read its inbox. The message is there with its sender.
        let history = broker
            .request(Request::History {
                agent: Some(recipient.clone()),
                limit: 10,
            })
            .unwrap();
        let history = history.to_string();
        assert!(
            history.contains("SECRET-BODY") && history.contains(&sender),
            "{history}"
        );
        // The wake did not queue it for the daemon: it is not claimable.
        broker.codex_state.observe_loaded(&[CODEX_SESSION]);
        let readiness_after = broker.native_readiness();
        assert!(
            broker
                .db
                .lock()
                .unwrap()
                .claim_excluding_codex(&[], Some(&readiness_after))
                .unwrap()
                .is_none()
        );
    }

    /// A thread listed on the daemon is delivered through it, never woken, even with an Orca
    /// chat recorded; and a Codex session
    /// that is neither on the daemon nor in Orca keeps the earlier refuse and hold rules.
    #[tokio::test]
    async fn the_daemon_route_and_the_unbound_rules_are_unchanged_by_the_orca_route() {
        let directory = tempfile::tempdir().unwrap();
        let (bound, calls, sender, recipient) = orca_codex_fixture(directory.path());
        let broker = &bound.broker;
        // Listed on the daemon and recorded in Orca: the daemon route, no wake, no detail.
        codex_hook(broker, CODEX_SESSION, Some(CODEX_ORCA));
        broker.codex_state.observe_loaded(&[CODEX_SESSION]);
        let listed = send_to(broker, &sender, &recipient, "daemon");
        assert_eq!(listed["state"], "pending", "{listed}");
        assert!(listed["detail"].is_null(), "{listed}");
        assert!(!calls.exists(), "a daemon thread is never woken");
        // Not in Orca: refused when the daemon completely lists other sessions, naming the
        // hook trust step, and nothing is stored.
        codex_hook(broker, CODEX_SESSION, None);
        broker.codex_state.observe_loaded(&[]);
        let refused_id = uuid::Uuid::new_v4().to_string();
        let error = send_to_codex(broker, &sender, CODEX_SESSION, &refused_id).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("does not list its session"), "{text}");
        assert!(
            text.contains("trust the Agent Bridge hook once with /hooks"),
            "{text}"
        );
        assert!(broker.request(Request::Get { id: refused_id }).is_err());
        // Not in Orca and the observation is not complete: held, with the same hint.
        broker.codex_state.observe_disconnected();
        let held = send_to(broker, &sender, &recipient, "held");
        assert_eq!(held["detail"], crate::clients::codex::HELD_DETAIL, "{held}");
        assert!(
            crate::clients::codex::HELD_DETAIL
                .contains("trust the Agent Bridge hook once with /hooks")
        );
        assert!(!calls.exists());
    }

    /// The AGB-72 wake rules hold on this path: only a sender bound to an Orca chat triggers
    /// it, a wake that cannot be sent says why on the message and leaves it pending, and a
    /// failed wake is reported, never shown as delivered.
    #[tokio::test]
    async fn a_codex_wake_needs_a_bound_sender_and_a_failure_is_reported_not_hidden() {
        let directory = tempfile::tempdir().unwrap();
        let (bound, calls, sender, recipient) = orca_codex_fixture(directory.path());
        let broker = &bound.broker;
        codex_hook(broker, CODEX_SESSION, Some(CODEX_ORCA));
        // The board's `user` and a Claude session outside Orca have no chat to send from.
        let from_user = send_to(broker, "user", &recipient, "u");
        assert!(
            from_user["detail"]
                .as_str()
                .unwrap()
                .starts_with("orca: cannot wake: only a Claude or Codex session running in Orca"),
            "{from_user}"
        );
        assert_eq!(from_user["state"], "pending");
        let (plain_socket, plain_listener) = claude_listener(directory.path(), "plain.sock");
        std::mem::forget(plain_listener);
        let plain = bind_claude(
            broker,
            "22222222-3333-4444-8555-666666666666",
            &plain_socket,
        );
        let from_plain = send_to(broker, &plain, &recipient, "p");
        assert!(
            from_plain["detail"]
                .as_str()
                .unwrap()
                .contains("cannot wake: only a Claude or Codex"),
            "{from_plain}"
        );
        assert!(!calls.exists(), "nothing is sent without a bound sender");
        // A failing Orca CLI: the message stays pending and says so.
        std::fs::write(directory.path().join("fail"), "").unwrap();
        let failed = send_to(broker, &sender, &recipient, "f");
        let detail = wait_for_detail(broker, failed["id"].as_str().unwrap(), "wake failed");
        assert!(detail.starts_with("orca: wake failed"), "{detail}");
        let read = broker
            .request(Request::Get {
                id: failed["id"].as_str().unwrap().into(),
            })
            .unwrap();
        assert_eq!(read["state"], "pending", "{read}");
        // A missing CLI is reported before any attempt.
        let mut other =
            Broker::bind(directory.path().join("state2"), "/missing/codex".into()).unwrap();
        other.broker.orca_cli = directory.path().join("no-such-orca");
        let (live, listener) = claude_listener(directory.path(), "sender2.sock");
        std::mem::forget(listener);
        let other_sender = bind_claude(&other.broker, SENDER_SESSION, &live);
        bind_in_orca(&other.broker, SENDER_SESSION, &live, SENDER_ORCA);
        other.broker.codex_state.observe_loaded(&[]);
        codex_hook(&other.broker, CODEX_SESSION, Some(CODEX_ORCA));
        let missing = send_to(&other.broker, &other_sender, &recipient, "m");
        assert!(
            missing["detail"]
                .as_str()
                .unwrap()
                .contains("cannot wake: Orca CLI not found"),
            "{missing}"
        );
    }

    /// A Codex chat in Orca can wake another one: the sender's own Orca chat is the `--from`.
    #[tokio::test]
    async fn a_codex_chat_in_orca_can_be_the_sender_of_a_wake() {
        let directory = tempfile::tempdir().unwrap();
        let (bound, calls, _, recipient) = orca_codex_fixture(directory.path());
        let broker = &bound.broker;
        codex_hook(broker, CODEX_SESSION, Some(CODEX_ORCA));
        let other_session = "33333333-4444-4555-8666-777777777777";
        codex_hook(broker, other_session, Some(SENDER_ORCA));
        broker.codex_state.observe_loaded(&[other_session]);
        let sent = send_to(broker, &format!("codex-{other_session}"), &recipient, "x");
        wait_for_state(broker, sent["id"].as_str().unwrap(), "unknown");
        let recorded = std::fs::read_to_string(&calls).unwrap();
        assert!(
            recorded.contains(&format!("--from orca_session_id:{SENDER_ORCA}")),
            "{recorded}"
        );
        assert!(
            recorded.contains(&format!("--to orca_session_id:{CODEX_ORCA}")),
            "{recorded}"
        );
    }

    /// The recorded chat is replaced by the thread's next start, cleared by a start outside
    /// Orca or by the end hook, never trusted over a failed wake, and only a well-formed Orca ID
    /// is kept. A chat that crashed leaves its row until one of those; the wake to it fails and
    /// says so.
    #[tokio::test]
    async fn the_recorded_orca_chat_is_replaced_cleared_and_validated() {
        let directory = tempfile::tempdir().unwrap();
        let (bound, calls, sender, recipient) = orca_codex_fixture(directory.path());
        let broker = &bound.broker;
        let recorded =
            |broker: &Broker| broker.db.lock().unwrap().codex_orca(CODEX_SESSION).unwrap();
        codex_hook(broker, CODEX_SESSION, Some("not-a-uuid"));
        assert_eq!(recorded(broker), None, "only a well-formed Orca ID is kept");
        codex_hook(broker, CODEX_SESSION, Some(CODEX_ORCA));
        assert_eq!(recorded(broker).as_deref(), Some(CODEX_ORCA));
        // The next start of the same thread, now in another chat, replaces the row.
        let replacement = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
        codex_hook(broker, CODEX_SESSION, Some(replacement));
        let sent = send_to(broker, &sender, &recipient, "r");
        wait_for_state(broker, sent["id"].as_str().unwrap(), "unknown");
        let calls_text = std::fs::read_to_string(&calls).unwrap();
        assert!(
            calls_text.contains(&format!("--to orca_session_id:{replacement}")),
            "{calls_text}"
        );
        assert!(!calls_text.contains(CODEX_ORCA), "{calls_text}");
        // A crashed chat's row is still there; Orca refusing the wake is reported, and the
        // message is not shown as reaching anyone.
        std::fs::write(directory.path().join("fail"), "").unwrap();
        let stale = send_to(broker, &sender, &recipient, "s");
        wait_for_detail(broker, stale["id"].as_str().unwrap(), "wake failed");
        assert_eq!(
            broker
                .request(Request::Get {
                    id: stale["id"].as_str().unwrap().into()
                })
                .unwrap()["state"],
            "pending"
        );
        // The end hook clears it: the send is refused again.
        codex_hook(broker, CODEX_SESSION, None);
        assert_eq!(recorded(broker), None);
        let error = send_to_codex(
            broker,
            &sender,
            CODEX_SESSION,
            &uuid::Uuid::new_v4().to_string(),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("is not reachable"),
            "{error:#}"
        );
    }

    /// Retrying the Unknown message wakes the chat again rather than leaving it marked held for a
    /// daemon that never lists the chat; messages nothing can wake do not fill the session's 64
    /// pending deliveries.
    #[tokio::test]
    async fn a_retried_orca_message_is_woken_again_and_unwoken_ones_do_not_fill_the_session() {
        let directory = tempfile::tempdir().unwrap();
        let (mut bound, calls, sender, recipient) = orca_codex_fixture(directory.path());
        let cli = bound.broker.orca_cli.clone();
        let broker = &bound.broker;
        codex_hook(broker, CODEX_SESSION, Some(CODEX_ORCA));
        let sent = send_to(broker, &sender, &recipient, "again");
        let id = sent["id"].as_str().unwrap().to_owned();
        wait_for_state(broker, &id, "unknown");
        let retried = broker
            .request(Request::Retry {
                id: id.clone(),
                allow_duplicate: true,
            })
            .unwrap();
        assert!(
            retried["detail"].as_str().unwrap().starts_with("orca:"),
            "{retried}"
        );
        wait_for_state(broker, &id, "unknown");
        assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 2);
        // A retry whose wake cannot be sent says why and leaves the message pending.
        bound.broker.orca_cli = directory.path().join("no-such-orca");
        let again = bound
            .broker
            .request(Request::Retry {
                id: id.clone(),
                allow_duplicate: true,
            })
            .unwrap();
        assert_eq!(again["state"], "pending", "{again}");
        assert!(
            again["detail"]
                .as_str()
                .unwrap()
                .contains("cannot wake: Orca CLI not found"),
            "{again}"
        );
        bound.broker.orca_cli = cli;
        // Messages nothing can wake stay queued and pending; they are stored, not work waiting for
        // a wake, so they do not fill the session's 64 pending deliveries.
        for index in 0..70 {
            let stored = send_to(&bound.broker, "user", &recipient, &format!("u{index}"));
            assert_eq!(stored["state"], "pending", "{stored}");
        }
    }

    /// A recording stub that takes a moment per call and notes how many calls overlap.
    fn slow_orca(directory: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = directory.join("bin/orca");
        let log = directory.join("orca-log");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho start >> {log}\nsleep 0.3\necho end >> {log}\nexit 0\n",
                log = log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        log
    }

    /// A flood of messages from a bound sender to a Codex chat in Orca makes a bounded number of
    /// Orca processes, never more than one at a time, whatever the count; every accepted message
    /// is stored and readable in the inbox, and the rest are refused by the session's cap.
    #[tokio::test]
    async fn a_flood_to_a_codex_chat_in_orca_makes_a_bounded_number_of_wakes() {
        let directory = tempfile::tempdir().unwrap();
        let (bound, _calls, sender, recipient) = orca_codex_fixture(directory.path());
        let log = slow_orca(directory.path());
        let broker = &bound.broker;
        codex_hook(broker, CODEX_SESSION, Some(CODEX_ORCA));
        let mut accepted = Vec::new();
        let mut last = 0;
        for index in 0..1500 {
            let result = broker.request(Request::Send {
                id: uuid::Uuid::new_v4().to_string(),
                sender: sender.clone(),
                recipient: recipient.clone(),
                body: format!("flood-{index}"),
                parent: None,
            });
            match result {
                Ok(sent) => {
                    accepted.push(sent["id"].as_str().unwrap().to_owned());
                    last = index;
                }
                Err(error) => assert!(
                    format!("{error:#}").contains("Codex session is full")
                        || format!("{error:#}").contains("Queue is full"),
                    "{error:#}"
                ),
            }
        }
        assert!(!accepted.is_empty());
        for id in &accepted {
            wait_for_state(broker, id, "unknown");
        }
        let log = std::fs::read_to_string(&log).unwrap();
        let (mut running, mut peak, mut calls) = (0, 0, 0);
        for line in log.lines() {
            if line == "start" {
                running += 1;
                calls += 1;
                peak = peak.max(running);
            } else {
                running -= 1;
            }
        }
        assert_eq!(peak, 1, "wakes must not overlap: {log}");
        assert!(
            calls <= 20 && calls < accepted.len(),
            "{calls} wakes for {} messages",
            accepted.len()
        );
        // Every accepted message is stored and readable by the recipient.
        let history = broker
            .request(Request::History {
                agent: Some(recipient.clone()),
                limit: 100,
            })
            .unwrap()
            .to_string();
        assert!(
            history.contains(&format!("flood-{last}")),
            "the newest accepted message is readable"
        );
    }

    /// A message sent while a wake is running is not covered by it (that note may already have
    /// been delivered and read): it gets a wake of its own, and both settle.
    #[tokio::test]
    async fn a_message_sent_while_a_wake_is_running_gets_its_own_wake() {
        let directory = tempfile::tempdir().unwrap();
        let (bound, _calls, sender, recipient) = orca_codex_fixture(directory.path());
        let log = slow_orca(directory.path());
        let broker = &bound.broker;
        codex_hook(broker, CODEX_SESSION, Some(CODEX_ORCA));
        let first = send_to(broker, &sender, &recipient, "first");
        for _ in 0..500 {
            if std::fs::read_to_string(&log).is_ok_and(|log| log.contains("start")) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !std::fs::read_to_string(&log).unwrap().contains("end"),
            "the first wake must still be running"
        );
        let second = send_to(broker, &sender, &recipient, "second");
        wait_for_state(broker, first["id"].as_str().unwrap(), "unknown");
        wait_for_state(broker, second["id"].as_str().unwrap(), "unknown");
        let starts = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .filter(|line| *line == "start")
            .count();
        assert_eq!(starts, 2, "one wake each");
    }

    /// A Codex chat in Orca is a sender kind of its own for a wake to a Claude chat; an
    /// OpenCode or Inbox sender is told it cannot wake; and when the daemon later lists a
    /// session whose message was left waiting with `orca:`, the dispatcher claims it.
    #[tokio::test]
    async fn codex_senders_wake_claude_and_other_senders_cannot_and_a_listed_session_is_claimed() {
        let directory = tempfile::tempdir().unwrap();
        let mut bound =
            Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let (cli, calls) = fake_orca(directory.path());
        bound.broker.orca_cli = cli;
        let broker = &bound.broker;
        // Codex chat in Orca -> Claude chat in Orca.
        let other = "33333333-4444-4555-8666-777777777777";
        codex_hook(broker, other, Some(SENDER_ORCA));
        let (old, old_listener) = claude_listener(directory.path(), "old.sock");
        let claude = bind_claude(broker, RECIPIENT_SESSION, &old);
        bind_in_orca(broker, RECIPIENT_SESSION, &old, RECIPIENT_ORCA);
        drop(old_listener);
        std::fs::remove_file(&old).unwrap();
        let sent = send_to(broker, &format!("codex-{other}"), &claude, "from codex");
        wait_for_detail(broker, sent["id"].as_str().unwrap(), "wake requested");
        let recorded = std::fs::read_to_string(&calls).unwrap();
        assert!(
            recorded.contains(&format!("--from orca_session_id:{SENDER_ORCA}")),
            "{recorded}"
        );
        assert!(
            recorded.contains(&format!("--to orca_session_id:{RECIPIENT_ORCA}")),
            "{recorded}"
        );
        // An Inbox sender (the board's `user`) cannot wake a Codex chat in Orca.
        codex_hook(broker, CODEX_SESSION, Some(CODEX_ORCA));
        let from_inbox = send_to(broker, "user", &format!("codex-{CODEX_SESSION}"), "inbox");
        assert!(
            from_inbox["detail"]
                .as_str()
                .unwrap()
                .starts_with("orca: cannot wake"),
            "{from_inbox}"
        );
        // The daemon lists the session later: the waiting message is claimed for delivery.
        broker.codex_state.observe_loaded(&[CODEX_SESSION]);
        let readiness = broker.native_readiness();
        let claimed = broker
            .db
            .lock()
            .unwrap()
            .claim_excluding_codex(&[], Some(&readiness))
            .unwrap();
        assert_eq!(claimed.unwrap().0.id, from_inbox["id"].as_str().unwrap());
    }

    /// A broker that stopped while a wake was being sent settles the message on restart: the
    /// bridge cannot tell whether the chat was told, so it is Unknown, never "waking" forever.
    #[tokio::test]
    async fn a_wake_interrupted_by_a_restart_settles_as_unknown() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("db");
        let id = {
            let db = Db::open(&path).unwrap();
            let source = Agent {
                name: "user".into(),
                provider: Provider::Inbox,
                session: "user".into(),
                endpoint: String::new(),
            };
            let target = Agent {
                name: format!("codex-{CODEX_SESSION}"),
                provider: Provider::Codex,
                session: CODEX_SESSION.into(),
                endpoint: String::new(),
            };
            let message = db
                .send(
                    &uuid::Uuid::new_v4().to_string(),
                    &source,
                    &target,
                    "x",
                    &None,
                )
                .unwrap();
            db.hold_note(&message.id, crate::clients::codex::ORCA_WAKING)
                .unwrap();
            message.id
        };
        let db = Db::open(&path).unwrap();
        let settled = db.get(&id).unwrap();
        assert_eq!(settled.state, "uncertain");
        assert_eq!(
            settled.detail.as_deref(),
            Some(crate::clients::codex::ORCA_INTERRUPTED)
        );
    }

    /// A board message input for a Codex chat in Orca follows the same route: accepted, stored,
    /// and its receipt says why no wake could be sent (the board is not a chat in Orca).
    #[tokio::test]
    async fn a_board_message_input_for_a_codex_chat_in_orca_is_accepted_and_says_it_cannot_wake() {
        use crate::board_messages::Submission;
        let directory = tempfile::tempdir().unwrap();
        let (bound, calls, _, _) = orca_codex_fixture(directory.path());
        let broker = &bound.broker;
        codex_hook(broker, CODEX_SESSION, Some(CODEX_ORCA));
        let before: crate::board::Snapshot =
            serde_json::from_value(broker.request(Request::BoardRead).unwrap()).unwrap();
        let added = broker
            .request(Request::AddBoardMessageInput {
                agent: format!("codex-{CODEX_SESSION}"),
                board: Default::default(),
                expected_revision: before.revision,
                id: "compose".into(),
                label: "Message codex".into(),
            })
            .unwrap();
        let board: crate::board::Snapshot = serde_json::from_value(added["board"].clone()).unwrap();
        let controls = crate::board_interaction::controls(&board.markdown);
        let control_id = crate::board_interaction::control_id(&board, &controls[0]);
        let receipt = broker
            .request(Request::BoardMessageSend {
                request: Submission {
                    board: Default::default(),
                    expected_revision: board.revision.clone(),
                    control_id,
                    id: uuid::Uuid::new_v4().to_string(),
                    text: "hello".into(),
                },
            })
            .unwrap();
        assert_eq!(receipt["accepted"], true, "{receipt}");
        let detail = receipt["message"]["detail"].as_str().unwrap();
        assert!(detail.starts_with("orca: cannot wake"), "{receipt}");
        assert!(!calls.exists());
    }

    #[tokio::test]
    async fn a_queued_message_says_it_is_offline_and_a_refused_socket_is_offline_not_failed() {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let (live, _live_listener) = claude_listener(directory.path(), "sender.sock");
        let sender = bind_claude(broker, "97e8d81e-073d-4cde-a017-4a8255b7b3b8", &live);
        let session = "11111111-2222-4333-8444-555555555555";
        // The file stays but nothing listens on it: the process died without cleaning up.
        let (stale, listener) = claude_listener(directory.path(), "stale.sock");
        let recipient = bind_claude(broker, session, &stale);
        drop(listener);
        let id = uuid::Uuid::new_v4().to_string();
        let sent = broker
            .request(Request::Send {
                id: id.clone(),
                sender,
                recipient,
                body: "hello".into(),
                parent: None,
            })
            .unwrap();
        assert_eq!(sent["state"], "pending", "{sent}");
        let claim = || {
            let readiness = broker.native_readiness();
            broker
                .db
                .lock()
                .unwrap()
                .claim_excluding_codex(&[], Some(&readiness))
                .unwrap()
        };
        // First attempt reaches the refused socket and writes nothing.
        let (message, agent) = claim().unwrap();
        let outcome = crate::delivery::deliver(
            &agent,
            &message,
            std::path::Path::new("/missing/codex"),
            directory.path(),
        )
        .await;
        assert_eq!(outcome.state, "offline", "{}", outcome.detail);
        broker
            .db
            .lock()
            .unwrap()
            .finish_offline(&id, &agent.endpoint, &outcome.detail)
            .unwrap();
        let held = broker.request(Request::Get { id: id.clone() }).unwrap();
        assert_eq!(held["state"], "pending", "{held}");
        assert_eq!(held["detail"], crate::clients::claude::OFFLINE_DETAIL);
        assert!(
            claim().is_none(),
            "a refused socket is not retried until it changes"
        );
        let (fresh, listener) = claude_listener(directory.path(), "new.sock");
        bind_claude(broker, session, &fresh);
        let (message, agent) = claim().expect("the rebind releases it");
        let outcome = crate::delivery::deliver(
            &agent,
            &message,
            std::path::Path::new("/missing/codex"),
            directory.path(),
        )
        .await;
        assert_eq!(outcome.state, "submitted", "{}", outcome.detail);
        assert!(claude_frame_id(&listener).contains("hello"));
    }

    /// A directory holding an executable `orca` that records its arguments, and fails when a
    /// `fail` file exists. No real Orca is involved.
    fn fake_orca(directory: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let bin = directory.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let calls = directory.join("orca-calls");
        let script = bin.join("orca");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {calls}\n[ -e {fail} ] && {{ echo nope >&2; exit 1; }}\nexit 0\n",
                calls = calls.display(),
                fail = directory.join("fail").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        (script, calls)
    }

    /// Bind a Claude session as its start hook does inside Orca.
    fn bind_in_orca(broker: &Broker, session: &str, socket: &std::path::Path, orca: &str) {
        broker
            .request(Request::ClaudeBind {
                session: session.into(),
                endpoint: socket.to_string_lossy().into_owned(),
                orca_session: Some(orca.into()),
            })
            .unwrap();
    }

    fn wait_for_detail(broker: &Broker, id: &str, needle: &str) -> String {
        for _ in 0..500 {
            let detail = broker.request(Request::Get { id: id.into() }).unwrap()["detail"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if detail.contains(needle) {
                return detail;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("detail never contained {needle:?}");
    }

    const SENDER_SESSION: &str = "97e8d81e-073d-4cde-a017-4a8255b7b3b8";
    const RECIPIENT_SESSION: &str = "11111111-2222-4333-8444-555555555555";
    const SENDER_ORCA: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const RECIPIENT_ORCA: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

    /// A live sender and a recipient whose socket is gone; either may be bound inside Orca.
    fn offline_pair(
        directory: &std::path::Path,
        broker: &Broker,
        sender_orca: Option<&str>,
        recipient_orca: Option<&str>,
    ) -> (String, String, std::path::PathBuf) {
        let (live, listener) = claude_listener(directory, "sender.sock");
        std::mem::forget(listener);
        let sender = bind_claude(broker, SENDER_SESSION, &live);
        if let Some(orca) = sender_orca {
            bind_in_orca(broker, SENDER_SESSION, &live, orca);
        }
        let (old, old_listener) = claude_listener(directory, "old.sock");
        let recipient = bind_claude(broker, RECIPIENT_SESSION, &old);
        if let Some(orca) = recipient_orca {
            bind_in_orca(broker, RECIPIENT_SESSION, &old, orca);
        }
        drop(old_listener);
        std::fs::remove_file(&old).unwrap();
        (sender, recipient, old)
    }

    fn send_to(broker: &Broker, sender: &str, recipient: &str, body: &str) -> Value {
        broker
            .request(Request::Send {
                id: uuid::Uuid::new_v4().to_string(),
                sender: sender.into(),
                recipient: recipient.into(),
                body: body.into(),
                parent: None,
            })
            .unwrap()
    }

    /// AGB-72 wake: one fixed-text note per outage, from the sender's Orca chat to the
    /// recipient's, carrying nothing of the message; the outcome lands in the detail of the
    /// message that made the attempt, and every held message says it is offline.
    #[tokio::test]
    async fn an_offline_recipient_in_orca_is_woken_once_per_outage_with_a_fixed_note() {
        let directory = tempfile::tempdir().unwrap();
        let mut bound =
            Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let (cli, calls) = fake_orca(directory.path());
        bound.broker.orca_cli = cli;
        let broker = &bound.broker;
        let (sender, recipient, _) = offline_pair(
            directory.path(),
            broker,
            Some(SENDER_ORCA),
            Some(RECIPIENT_ORCA),
        );
        let first = send_to(broker, &sender, &recipient, "SECRET-BODY-1");
        let second = send_to(broker, &sender, &recipient, "SECRET-BODY-2");
        let detail = wait_for_detail(broker, first["id"].as_str().unwrap(), "wake requested");
        assert!(
            detail.starts_with(crate::clients::claude::OFFLINE_PREFIX),
            "{detail}"
        );
        let recorded = std::fs::read_to_string(&calls).unwrap();
        assert_eq!(
            recorded.lines().count(),
            1,
            "one wake for two sends: {recorded}"
        );
        assert!(recorded.contains(&format!("--from orca_session_id:{SENDER_ORCA}")));
        assert!(recorded.contains(&format!("--to orca_session_id:{RECIPIENT_ORCA}")));
        assert!(
            !recorded.contains("SECRET-BODY"),
            "the note carries no message content"
        );
        assert!(!recorded.contains(&sender) && !recorded.contains(&recipient));
        // The later message is held and says so, without a wake note of its own.
        assert_eq!(second["state"], "pending");
        assert_eq!(second["detail"], crate::clients::claude::OFFLINE_DETAIL);
        // The session binds a new socket (the wake worked); a later outage wakes it again.
        let (fresh, fresh_listener) = claude_listener(directory.path(), "new.sock");
        bind_in_orca(broker, RECIPIENT_SESSION, &fresh, RECIPIENT_ORCA);
        drop(fresh_listener);
        std::fs::remove_file(&fresh).unwrap();
        let third = send_to(broker, &sender, &recipient, "again");
        wait_for_detail(broker, third["id"].as_str().unwrap(), "wake requested");
        assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 2);
    }

    /// A wake that cannot be made says why on that message and does not use up the outage's one
    /// attempt, so a later message from a sender in Orca still wakes the recipient.
    #[tokio::test]
    async fn a_wake_that_cannot_be_made_says_why_and_does_not_use_up_the_attempt() {
        let directory = tempfile::tempdir().unwrap();
        let mut bound =
            Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let (cli, calls) = fake_orca(directory.path());
        bound.broker.orca_cli = cli;
        let broker = &bound.broker;
        let (sender, recipient, _) =
            offline_pair(directory.path(), broker, None, Some(RECIPIENT_ORCA));
        let plain = send_to(broker, "user", &recipient, "b");
        assert!(
            plain["detail"].as_str().unwrap().starts_with("offline:"),
            "{plain}"
        );
        let unsent = send_to(broker, &sender, &recipient, "c");
        assert!(
            unsent["detail"]
                .as_str()
                .unwrap()
                .contains("cannot wake: only a Claude or Codex session running in Orca"),
            "{unsent}"
        );
        assert!(!calls.exists(), "no wake without both Orca sessions");
        // The sender now runs in Orca: its next message makes the attempt.
        let (live, _listener) = claude_listener(directory.path(), "sender-in-orca.sock");
        std::mem::forget(_listener);
        bind_in_orca(broker, SENDER_SESSION, &live, SENDER_ORCA);
        let woken = send_to(broker, &sender, &recipient, "d");
        wait_for_detail(broker, woken["id"].as_str().unwrap(), "wake requested");
        assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);
    }

    #[tokio::test]
    async fn a_recipient_outside_orca_or_a_missing_orca_cli_is_reported_not_attempted() {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let (sender, recipient, _) =
            offline_pair(directory.path(), broker, Some(SENDER_ORCA), None);
        let none = send_to(broker, &sender, &recipient, "a");
        assert!(
            none["detail"]
                .as_str()
                .unwrap()
                .contains("cannot wake: no Orca session is recorded for the recipient"),
            "{none}"
        );
        // Both in Orca, but the installed CLI is not at its fixed path (this machine's default
        // path is replaced by none here).
        let directory = tempfile::tempdir().unwrap();
        let mut bound =
            Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        bound.broker.orca_cli = directory.path().join("no-such-orca");
        let broker = &bound.broker;
        let (sender, recipient, _) = offline_pair(
            directory.path(),
            broker,
            Some(SENDER_ORCA),
            Some(RECIPIENT_ORCA),
        );
        let missing = send_to(broker, &sender, &recipient, "a");
        assert!(
            missing["detail"]
                .as_str()
                .unwrap()
                .contains("cannot wake: Orca CLI not found"),
            "{missing}"
        );
    }

    /// A failed wake is reported, and the next send tries again.
    #[tokio::test]
    async fn a_failed_wake_is_reported_and_retried_by_the_next_send() {
        let directory = tempfile::tempdir().unwrap();
        let mut bound =
            Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let (cli, calls) = fake_orca(directory.path());
        bound.broker.orca_cli = cli;
        let broker = &bound.broker;
        let (sender, recipient, _) = offline_pair(
            directory.path(),
            broker,
            Some(SENDER_ORCA),
            Some(RECIPIENT_ORCA),
        );
        std::fs::write(directory.path().join("fail"), "").unwrap();
        let failed = send_to(broker, &sender, &recipient, "d");
        let detail = wait_for_detail(broker, failed["id"].as_str().unwrap(), "wake failed");
        assert!(detail.starts_with("offline:"), "{detail}");
        let again = send_to(broker, &sender, &recipient, "e");
        wait_for_detail(broker, again["id"].as_str().unwrap(), "wake failed");
        assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 2);
    }

    /// Only a well-formed Orca ID is kept from a bind; nothing else the hook reports matters.
    #[tokio::test]
    async fn only_an_orca_session_uuid_is_recorded_by_a_bind() {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let (live, _listener) = claude_listener(directory.path(), "s.sock");
        for (reported, kept) in [
            (RECIPIENT_ORCA, Some(RECIPIENT_ORCA)),
            ("not-a-uuid", None),
            ("BBBBBBBB-BBBB-4BBB-8BBB-BBBBBBBBBBBB", None),
            ("--from x", None),
        ] {
            bind_in_orca(broker, RECIPIENT_SESSION, &live, reported);
            assert_eq!(
                broker
                    .db
                    .lock()
                    .unwrap()
                    .claude_orca(RECIPIENT_SESSION)
                    .unwrap()
                    .as_deref(),
                kept,
                "{reported}"
            );
        }
        // A rebind outside Orca forgets it.
        bind_claude(broker, RECIPIENT_SESSION, &live);
        assert_eq!(
            broker
                .db
                .lock()
                .unwrap()
                .claude_orca(RECIPIENT_SESSION)
                .unwrap(),
            None
        );
    }

    /// A control notice behind a held ordinary message is not held with it: it keeps failing
    /// definitely, as before.
    #[tokio::test]
    async fn a_control_behind_a_held_message_is_not_held_with_it() {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let (sender, recipient, _) = offline_pair(directory.path(), broker, None, None);
        let ordinary = send_to(broker, &sender, &recipient, "ordinary");
        let control = send_to(broker, &sender, &recipient, "control");
        {
            let db = broker.db.lock().unwrap();
            db.conn
                .execute(
                    "UPDATE message_context SET destination=json_set(destination,'$.control_notice',1) WHERE id=?",
                    [control["id"].as_str().unwrap()],
                )
                .unwrap();
        }
        let readiness = broker.native_readiness();
        let claimed = broker
            .db
            .lock()
            .unwrap()
            .claim_excluding_codex(&[], Some(&readiness))
            .unwrap()
            .expect("the control is attempted, and fails definitely");
        assert_eq!(claimed.0.id, control["id"].as_str().unwrap());
        assert_ne!(claimed.0.id, ordinary["id"].as_str().unwrap());
    }

    /// A socket file left behind with nothing listening (the process was killed) still wakes
    /// the chat, once the dispatcher finds it refusing, and is not retried against that socket.
    #[tokio::test]
    async fn a_refusing_socket_wakes_the_chat_and_keeps_the_wake_note_on_later_attempts() {
        let directory = tempfile::tempdir().unwrap();
        let mut bound =
            Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let (cli, calls) = fake_orca(directory.path());
        bound.broker.orca_cli = cli;
        let broker = bound.broker.clone();
        let (live, live_listener) = claude_listener(directory.path(), "sender.sock");
        std::mem::forget(live_listener);
        let sender = bind_claude(&broker, SENDER_SESSION, &live);
        bind_in_orca(&broker, SENDER_SESSION, &live, SENDER_ORCA);
        let (stale, listener) = claude_listener(directory.path(), "stale.sock");
        let recipient = bind_claude(&broker, RECIPIENT_SESSION, &stale);
        bind_in_orca(&broker, RECIPIENT_SESSION, &stale, RECIPIENT_ORCA);
        drop(listener); // the file stays, nothing listens
        let dispatcher = {
            let broker = broker.clone();
            tokio::spawn(async move { broker.dispatch().await })
        };
        let sent = send_to(&broker, &sender, &recipient, "hello");
        let id = sent["id"].as_str().unwrap().to_owned();
        let detail = {
            let broker = broker.clone();
            let id = id.clone();
            tokio::task::spawn_blocking(move || wait_for_detail(&broker, &id, "wake requested"))
                .await
                .unwrap()
        };
        assert!(
            detail.starts_with(crate::clients::claude::OFFLINE_PREFIX),
            "{detail}"
        );
        assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        let held = broker.request(Request::Get { id }).unwrap();
        assert_eq!(held["state"], "pending", "{held}");
        assert!(
            held["detail"].as_str().unwrap().contains("wake requested"),
            "{held}"
        );
        assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);
        // A later message behind it says it is offline too, and makes no second wake.
        let behind = send_to(&broker, &sender, &recipient, "later");
        assert_eq!(
            behind["detail"],
            crate::clients::claude::OFFLINE_DETAIL,
            "{behind}"
        );
        assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);
        dispatcher.abort();
    }

    /// A bind that lands between the claim and the refused attempt's outcome releases the
    /// message at once and wakes nobody: the outage it describes is already over.
    #[tokio::test]
    async fn a_rebind_between_the_attempt_and_its_outcome_releases_the_message_without_a_wake() {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let (live, live_listener) = claude_listener(directory.path(), "sender.sock");
        std::mem::forget(live_listener);
        let sender = bind_claude(broker, SENDER_SESSION, &live);
        let (stale, listener) = claude_listener(directory.path(), "stale.sock");
        let recipient = bind_claude(broker, RECIPIENT_SESSION, &stale);
        drop(listener);
        let sent = send_to(broker, &sender, &recipient, "hello");
        let id = sent["id"].as_str().unwrap();
        let claim = || {
            let readiness = broker.native_readiness();
            broker
                .db
                .lock()
                .unwrap()
                .claim_excluding_codex(&[], Some(&readiness))
                .unwrap()
        };
        let (message, agent) = claim().unwrap();
        let outcome = crate::delivery::deliver(
            &agent,
            &message,
            std::path::Path::new("/missing/codex"),
            directory.path(),
        )
        .await;
        assert_eq!(outcome.state, "offline", "{}", outcome.detail);
        // The session binds a new socket before the outcome is recorded.
        let (fresh, fresh_listener) = claude_listener(directory.path(), "new.sock");
        bind_claude(broker, RECIPIENT_SESSION, &fresh);
        let newly_held = broker
            .db
            .lock()
            .unwrap()
            .finish_offline(id, &agent.endpoint, &outcome.detail)
            .unwrap();
        assert!(!newly_held, "no outage, so no wake");
        let released = broker.request(Request::Get { id: id.into() }).unwrap();
        assert!(released["detail"].is_null(), "{released}");
        let (message, agent) = claim().expect("claimable at once on the new socket");
        let outcome = crate::delivery::deliver(
            &agent,
            &message,
            std::path::Path::new("/missing/codex"),
            directory.path(),
        )
        .await;
        assert_eq!(outcome.state, "submitted", "{}", outcome.detail);
        assert!(claude_frame_id(&fresh_listener).contains("hello"));
    }

    /// Claim as the dispatcher does.
    fn claim_now(broker: &Broker) -> Option<(crate::protocol::Message, Agent)> {
        let readiness = broker.native_readiness();
        broker
            .db
            .lock()
            .unwrap()
            .claim_excluding_codex(&[], Some(&readiness))
            .unwrap()
    }

    /// The mark left by a refused attempt is cleared by a bind, even when the new socket has the
    /// same path: the message is then claimed at once.
    #[tokio::test]
    async fn a_bind_to_the_same_path_clears_the_refused_mark_and_releases_the_message() {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let (live, live_listener) = claude_listener(directory.path(), "sender.sock");
        std::mem::forget(live_listener);
        let sender = bind_claude(broker, SENDER_SESSION, &live);
        let (path, listener) = claude_listener(directory.path(), "same.sock");
        let recipient = bind_claude(broker, RECIPIENT_SESSION, &path);
        drop(listener); // the file stays, nothing listens
        let sent = send_to(broker, &sender, &recipient, "hello");
        let (message, agent) = claim_now(broker).unwrap();
        let outcome = crate::delivery::deliver(
            &agent,
            &message,
            std::path::Path::new("/missing/codex"),
            directory.path(),
        )
        .await;
        assert_eq!(outcome.state, "offline", "{}", outcome.detail);
        broker
            .db
            .lock()
            .unwrap()
            .finish_offline(&message.id, &agent.endpoint, &outcome.detail)
            .unwrap();
        assert!(
            claim_now(broker).is_none(),
            "held while that socket refuses"
        );
        // The session restarts and listens on the very same path again.
        std::fs::remove_file(&path).unwrap();
        let (_, listener) = claude_listener(directory.path(), "same.sock");
        bind_claude(broker, RECIPIENT_SESSION, &path);
        let (message, agent) = claim_now(broker).expect("the bind releases the message");
        assert_eq!(message.id, sent["id"].as_str().unwrap());
        let outcome = crate::delivery::deliver(
            &agent,
            &message,
            std::path::Path::new("/missing/codex"),
            directory.path(),
        )
        .await;
        assert_eq!(outcome.state, "submitted", "{}", outcome.detail);
        assert!(claude_frame_id(&listener).contains("hello"));
    }

    /// Messages for a session wait in send order: while the first is held, a later one is not
    /// attempted (and not delivered ahead of it) in the same pass.
    #[tokio::test]
    async fn a_later_message_is_not_attempted_while_an_earlier_one_is_held() {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let (live, live_listener) = claude_listener(directory.path(), "sender.sock");
        std::mem::forget(live_listener);
        let sender = bind_claude(broker, SENDER_SESSION, &live);
        let (stale, listener) = claude_listener(directory.path(), "stale.sock");
        let recipient = bind_claude(broker, RECIPIENT_SESSION, &stale);
        drop(listener);
        let first = send_to(broker, &sender, &recipient, "first");
        let (message, agent) = claim_now(broker).unwrap();
        let outcome = crate::delivery::deliver(
            &agent,
            &message,
            std::path::Path::new("/missing/codex"),
            directory.path(),
        )
        .await;
        broker
            .db
            .lock()
            .unwrap()
            .finish_offline(&message.id, &agent.endpoint, &outcome.detail)
            .unwrap();
        // A second message arrives while the first is held and the socket file still exists.
        let second = send_to(broker, &sender, &recipient, "second");
        assert!(
            second["detail"]
                .as_str()
                .unwrap()
                .starts_with(crate::clients::claude::OFFLINE_DETAIL),
            "{second}"
        );
        assert!(
            claim_now(broker).is_none(),
            "the second message must not be attempted ahead of the first"
        );
        assert_eq!(first["id"], json!(message.id));
    }

    /// Notifications and controls are not held for an offline session (they would arrive stale):
    /// they fail definitely, as before.
    #[tokio::test]
    async fn event_controls_and_topic_work_keep_failing_definitely_for_an_offline_session() {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let (sender, recipient, _) = offline_pair(directory.path(), broker, None, None);
        let control = send_to(broker, &sender, &recipient, "control");
        let id = control["id"].as_str().unwrap();
        {
            let db = broker.db.lock().unwrap();
            db.conn
                .execute(
                    "UPDATE message_context SET destination=json_set(destination,'$.event_control','token') WHERE id=?",
                    [id],
                )
                .unwrap();
        }
        let (message, agent) = claim_now(broker).expect("a control is attempted at once");
        assert_eq!(message.id, id);
        let outcome = crate::delivery::deliver(
            &agent,
            &message,
            std::path::Path::new("/missing/codex"),
            directory.path(),
        )
        .await;
        assert_eq!(outcome.state, "offline");
        let held = broker
            .db
            .lock()
            .unwrap()
            .finish_offline(id, &agent.endpoint, &outcome.detail)
            .unwrap();
        assert!(!held);
        let after = broker.request(Request::Get { id: id.into() }).unwrap();
        assert_eq!(after["state"], "failed", "{after}");
    }

    /// A board input for a Claude session with no binding is refused, as a send to it is.
    #[tokio::test]
    async fn a_board_message_to_an_unbound_claude_session_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let (socket, _listener) = claude_listener(directory.path(), "s.sock");
        let owner = bind_claude(broker, RECIPIENT_SESSION, &socket);
        let before: crate::board::Snapshot =
            serde_json::from_value(broker.request(Request::BoardRead).unwrap()).unwrap();
        let added = broker
            .request(Request::AddBoardMessageInput {
                agent: owner,
                board: Default::default(),
                expected_revision: before.revision,
                id: "compose".into(),
                label: "Message coordinator".into(),
            })
            .unwrap();
        let board: crate::board::Snapshot = serde_json::from_value(added["board"].clone()).unwrap();
        // The session ends cleanly: its hook removes the binding.
        broker
            .request(Request::ClaudeUnbind {
                session: RECIPIENT_SESSION.into(),
                endpoint: socket.to_string_lossy().into_owned(),
            })
            .unwrap();
        let control = crate::board_interaction::controls(&board.markdown)
            .into_iter()
            .find(|control| matches!(control.kind, crate::board_interaction::Kind::Message { .. }))
            .unwrap();
        let refused = broker
            .request(Request::BoardMessageSend {
                request: crate::board_messages::Submission {
                    board: Default::default(),
                    expected_revision: board.revision.clone(),
                    control_id: crate::board_interaction::control_id(&board, &control),
                    id: uuid::Uuid::new_v4().to_string(),
                    text: "nobody home".into(),
                },
            })
            .unwrap();
        assert_eq!(refused["accepted"], false, "{refused}");
        assert!(
            refused["error"]
                .as_str()
                .unwrap()
                .contains("not registered"),
            "{refused}"
        );
    }

    /// The shared 1000-message queue cap counts messages held for offline sessions, so a dead
    /// session can fill it. Pinned here so the owner's decision on limits is easy to apply.
    #[tokio::test]
    async fn messages_held_for_an_offline_session_count_toward_the_shared_queue_cap() {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let (live, _live_listener) = claude_listener(directory.path(), "sender.sock");
        let sender = bind_claude(broker, "97e8d81e-073d-4cde-a017-4a8255b7b3b8", &live);
        let (old, listener) = claude_listener(directory.path(), "old.sock");
        let dead = bind_claude(broker, "11111111-2222-4333-8444-555555555555", &old);
        let (other, _other_listener) = claude_listener(directory.path(), "other.sock");
        let live_recipient = bind_claude(broker, "22222222-3333-4444-8555-666666666666", &other);
        drop(listener);
        std::fs::remove_file(&old).unwrap();
        for number in 0..1000 {
            broker
                .request(Request::Send {
                    id: uuid::Uuid::new_v4().to_string(),
                    sender: sender.clone(),
                    recipient: dead.clone(),
                    body: format!("held {number}"),
                    parent: None,
                })
                .unwrap();
        }
        let error = broker
            .request(Request::Send {
                id: uuid::Uuid::new_v4().to_string(),
                sender,
                recipient: live_recipient,
                body: "to a live session".into(),
                parent: None,
            })
            .unwrap_err();
        assert!(format!("{error:#}").contains("Queue is full"), "{error:#}");
    }

    #[tokio::test]
    async fn retrying_a_stored_claude_send_after_its_socket_died_returns_the_stored_message() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let mut bound =
            Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        counting_claude_directory(directory.path(), &mut bound);
        let sockets = directory.path().join("s");
        std::fs::create_dir(&sockets).unwrap();
        std::fs::set_permissions(&sockets, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = sockets.join("r.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let broker = &bound.broker;
        let sender = bind_claude(broker, "97e8d81e-073d-4cde-a017-4a8255b7b3b8", &socket);
        let recipient = bind_claude(broker, "11111111-2222-4333-8444-555555555555", &socket);
        let send = || Request::Send {
            id: "6f0f6f0e-3b0a-4f2b-9d57-0d1d2c3b4a5f".into(),
            sender: sender.clone(),
            recipient: recipient.clone(),
            body: "hello".into(),
            parent: None,
        };
        let first = broker.request(send()).unwrap();
        drop(listener);
        std::fs::remove_file(&socket).unwrap();
        let retry = broker.request(send()).unwrap();
        assert_eq!(retry["id"], first["id"]);
    }

    /// A private socket directory and a live listener on `name` inside it, as a Claude
    /// session's hook binds one.
    fn claude_listener(
        directory: &std::path::Path,
        name: &str,
    ) -> (std::path::PathBuf, std::os::unix::net::UnixListener) {
        use std::os::unix::fs::PermissionsExt;
        let sockets = directory.join("s");
        if !sockets.exists() {
            std::fs::create_dir(&sockets).unwrap();
            std::fs::set_permissions(&sockets, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let socket = sockets.join(name);
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        (socket, listener)
    }

    fn claude_frame_id(listener: &std::os::unix::net::UnixListener) -> String {
        use std::io::BufRead;
        let (stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        std::io::BufReader::new(stream)
            .read_line(&mut line)
            .unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        frame.to_string()
    }

    /// AGB-72: the session's process stopped, so its socket is gone while its registration
    /// stays. Sends must be kept, not refused, and arrive once and in order after the
    /// session binds its new socket.
    #[tokio::test]
    async fn messages_to_a_claude_session_whose_socket_is_gone_queue_and_arrive_once_in_order_after_it_rebinds()
     {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let (live, _live_listener) = claude_listener(directory.path(), "sender.sock");
        let sender = bind_claude(broker, "97e8d81e-073d-4cde-a017-4a8255b7b3b8", &live);
        let (old, old_listener) = claude_listener(directory.path(), "old.sock");
        let recipient = bind_claude(broker, "11111111-2222-4333-8444-555555555555", &old);
        drop(old_listener);
        std::fs::remove_file(&old).unwrap();
        let ids = [
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
        ];
        for (number, id) in ids.iter().enumerate() {
            let sent = broker
                .request(Request::Send {
                    id: id.clone(),
                    sender: sender.clone(),
                    recipient: recipient.clone(),
                    body: format!("message {number}"),
                    parent: None,
                })
                .unwrap_or_else(|error| {
                    panic!("a send to an offline session must queue: {error:#}")
                });
            assert_eq!(sent["id"], json!(id));
            assert_eq!(sent["state"], "pending", "{sent}");
        }
        let claim = || {
            let readiness = broker.native_readiness();
            broker
                .db
                .lock()
                .unwrap()
                .claim_excluding_codex(&[], Some(&readiness))
                .unwrap()
        };
        assert!(
            claim().is_none(),
            "nothing may be attempted while the socket is gone"
        );
        for id in &ids {
            let message = broker.request(Request::Get { id: id.clone() }).unwrap();
            assert_eq!(message["state"], "pending", "{message}");
        }
        let (fresh, listener) = claude_listener(directory.path(), "new.sock");
        bind_claude(broker, "11111111-2222-4333-8444-555555555555", &fresh);
        for (number, id) in ids.iter().enumerate() {
            let (message, agent) = claim().expect("a rebind releases the queued messages");
            assert_eq!(&message.id, id, "send order");
            assert_eq!(
                std::path::Path::new(&agent.endpoint)
                    .canonicalize()
                    .unwrap(),
                fresh.canonicalize().unwrap()
            );
            let outcome = crate::delivery::deliver(
                &agent,
                &message,
                std::path::Path::new("/missing/codex"),
                directory.path(),
            )
            .await;
            assert_eq!(outcome.state, "submitted", "{}", outcome.detail);
            broker
                .db
                .lock()
                .unwrap()
                .finish(&message.id, outcome.state, &outcome.detail)
                .unwrap();
            assert!(claude_frame_id(&listener).contains(&format!("message {number}")));
        }
        assert!(claim().is_none(), "each message is delivered exactly once");
    }

    /// AGB-72: a board "Message <agent>" input must follow the agent across a restart, whether
    /// it was created with an empty endpoint (now) or a socket path (before), and must never
    /// deliver to a different session.
    #[tokio::test]
    async fn board_message_inputs_resolve_their_claude_target_by_name_after_a_restart() {
        use crate::board_messages::{Marker, Owner, Submission};
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let session = "11111111-2222-4333-8444-555555555555";
        let (old, old_listener) = claude_listener(directory.path(), "old.sock");
        let owner = bind_claude(broker, session, &old);
        let other_session = "22222222-3333-4444-8555-666666666666";
        let (other_socket, _other_listener) = claude_listener(directory.path(), "other.sock");
        bind_claude(broker, other_session, &other_socket);
        let before: crate::board::Snapshot =
            serde_json::from_value(broker.request(Request::BoardRead).unwrap()).unwrap();
        let added = broker
            .request(Request::AddBoardMessageInput {
                agent: owner.clone(),
                board: Default::default(),
                expected_revision: before.revision,
                id: "compose".into(),
                label: "Message coordinator".into(),
            })
            .unwrap();
        assert_eq!(added["applied"], true, "{added}");
        // An input written before this change carries the socket path of the dead process; one
        // naming another session than the owner it claims must stay refused.
        let marker = |id: &str, endpoint: &str, session: &str| Marker {
            id: id.into(),
            instance: uuid::Uuid::new_v4().to_string(),
            label: format!("Message {id}"),
            owner: Owner {
                name: owner.clone(),
                provider: crate::protocol::Provider::Claude,
                session: session.into(),
                endpoint: endpoint.into(),
            },
        };
        let text = [
            marker("legacy", &old.to_string_lossy(), session),
            marker("wrong-session", "", other_session),
        ]
        .iter()
        .map(|marker| {
            format!(
                "<!-- board-message: {} -->\n",
                serde_json::to_string(marker).unwrap()
            )
        })
        .collect::<String>();
        let current: crate::board::Snapshot =
            serde_json::from_value(added["board"].clone()).unwrap();
        let board = crate::board::update_named(
            &broker.state_dir,
            &Default::default(),
            &current.revision,
            &[crate::board::Edit::Append { text }],
        )
        .unwrap();
        // The restart: the old socket disappears, the session binds a new one.
        drop(old_listener);
        std::fs::remove_file(&old).unwrap();
        let (fresh, listener) = claude_listener(directory.path(), "new.sock");
        bind_claude(broker, session, &fresh);
        let controls = crate::board_interaction::controls(&board.markdown);
        let send = |label: &str, body: &str| {
            let control = controls
                .iter()
                .find(|control| control.label == label)
                .unwrap();
            broker
                .request(Request::BoardMessageSend {
                    request: Submission {
                        board: Default::default(),
                        expected_revision: board.revision.clone(),
                        control_id: crate::board_interaction::control_id(&board, control),
                        id: uuid::Uuid::new_v4().to_string(),
                        text: body.into(),
                    },
                })
                .unwrap()
        };
        for (label, body) in [
            ("Message coordinator", "new input"),
            ("Message legacy", "old input"),
        ] {
            let sent = send(label, body);
            assert_eq!(sent["accepted"], true, "{label}: {sent}");
            assert_eq!(sent["message"]["recipient"], json!(owner));
            let readiness = broker.native_readiness();
            let (message, agent) = broker
                .db
                .lock()
                .unwrap()
                .claim_excluding_codex(&[], Some(&readiness))
                .unwrap()
                .unwrap();
            assert_eq!(message.recipient_session, session);
            assert_eq!(
                std::path::Path::new(&agent.endpoint)
                    .canonicalize()
                    .unwrap(),
                fresh.canonicalize().unwrap()
            );
            let outcome = crate::delivery::deliver(
                &agent,
                &message,
                std::path::Path::new("/missing/codex"),
                directory.path(),
            )
            .await;
            assert_eq!(outcome.state, "submitted", "{}", outcome.detail);
            broker
                .db
                .lock()
                .unwrap()
                .finish(&message.id, outcome.state, &outcome.detail)
                .unwrap();
            assert!(claude_frame_id(&listener).contains(body));
        }
        let refused = send("Message wrong-session", "never");
        assert_eq!(refused["accepted"], false, "{refused}");
        assert_eq!(refused["code"], "unavailable");
    }

    #[tokio::test]
    async fn every_payload_with_an_agent_also_carries_its_name() {
        let directory = tempfile::tempdir().unwrap();
        let bound = Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        for name in ["alpha", "beta"] {
            broker
                .request(Request::Register {
                    name: name.into(),
                    provider: Provider::Inbox,
                    session: name.into(),
                    replace: false,
                })
                .unwrap();
        }
        let sent = broker
            .request(Request::Send {
                id: uuid::Uuid::new_v4().to_string(),
                sender: "alpha".into(),
                recipient: "beta".into(),
                body: "hello".into(),
                parent: None,
            })
            .unwrap();
        let id = sent["id"].as_str().unwrap().to_owned();
        let assert_named = |message: &Value| {
            for (key, route) in [("sender_agent", "alpha"), ("recipient_agent", "beta")] {
                let agent = &message[key];
                assert_eq!(agent["id"], route, "{key} in {message}");
                assert_eq!(agent["name"], route);
                assert_eq!(agent["provider"], "inbox");
                assert!(agent["machine"].is_string());
            }
        };
        assert_named(&sent);
        assert_named(&broker.request(Request::Get { id: id.clone() }).unwrap());
        let history = broker
            .request(Request::History {
                agent: None,
                limit: 10,
            })
            .unwrap();
        assert_named(&history[0]);
        let since = broker
            .request(Request::HistorySince {
                agent: None,
                cursor: Some(String::new()),
                limit: 10,
            })
            .unwrap();
        assert_named(&since["messages"][0]);
        let query: crate::web::WebQuery = serde_urlencoded::from_str("").unwrap();
        let page = broker.web_messages(query).unwrap();
        let row = &page["messages"][0];
        assert_eq!(row["source_agent"]["id"], "alpha");
        assert_eq!(row["source_agent"]["name"], "alpha");
        assert_eq!(row["destination_agent"]["id"], "beta");
        broker
            .request(Request::Send {
                id: uuid::Uuid::new_v4().to_string(),
                sender: "beta".into(),
                recipient: "alpha".into(),
                body: "reply".into(),
                parent: Some(id.clone()),
            })
            .unwrap();
        let detail = broker.web_message(&id).unwrap();
        assert_eq!(detail["message"]["destination_agent"]["name"], "beta");
        assert_eq!(detail["related"][0]["source_agent"]["id"], "beta");
        assert_eq!(detail["related"][0]["destination_agent"]["id"], "alpha");
        let listing = broker
            .request(Request::List {
                all: false,
                max_age_days: 30,
            })
            .unwrap();
        for row in listing["agents"].as_array().unwrap() {
            assert!(
                row["id"].is_string() && row["display_name"].is_string(),
                "{row}"
            );
        }
    }

    #[tokio::test]
    async fn every_provider_envelope_shows_the_sender_name_not_the_route() {
        use crate::clients::Adapter;
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let mut bound =
            Broker::bind(directory.path().join("state"), "/missing/codex".into()).unwrap();
        let named = "97e8d81e-073d-4cde-a017-4a8255b7b3b8";
        let unnamed = "11111111-2222-4333-8444-555555555555";
        let script = directory.path().join("claude");
        std::fs::write(
            &script,
            format!("#!/bin/sh\nprintf '[{{\"sessionId\":\"{named}\",\"name\":\"Planner\"}},{{\"sessionId\":\"{unnamed}\"}}]'\n"),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        bound.broker.claude_state = Arc::new(crate::clients::claude_discovery::State::new(script));
        let broker = &bound.broker;
        for (session, shown) in [(named, "Planner"), (unnamed, "Claude 5555")] {
            let route = format!("claude-{session}");
            let msg = crate::protocol::Message {
                id: uuid::Uuid::new_v4().to_string(),
                sender: route.clone(),
                recipient: "reviewer".into(),
                recipient_session: "s".into(),
                body: "hello".into(),
                parent: None,
                hops: 0,
                state: "sending".into(),
                detail: None,
                created: 0,
                updated: 0,
            };
            let machines = broker.delivery_machines(&msg).unwrap();
            for adapter in [Adapter::Claude, Adapter::OpenCode, Adapter::Codex] {
                let text = adapter.message_content(&msg, &broker.state_dir, &machines);
                assert!(text.contains(shown), "{text}");
                // The route stays only in the exact routing fields, never as the shown name.
                match adapter {
                    Adapter::Claude => {
                        assert!(text.contains(&format!("from-name=\"{shown}\"")), "{text}")
                    }
                    Adapter::OpenCode => {
                        assert!(text.starts_with(&format!("{shown}:\n")), "{text}")
                    }
                    Adapter::Codex => assert!(
                        text.contains(&format!("\"from_name\":\"{shown}\"")),
                        "{text}"
                    ),
                }
            }
        }
    }

    #[tokio::test]
    async fn discovery_names_are_cosmetic_and_pairing_keeps_owner_aliases() {
        let directory = tempfile::Builder::new()
            .prefix("ab-names-")
            .tempdir_in("/tmp")
            .unwrap();
        let state = directory.path().join("state");
        let bound = Broker::bind(state.clone(), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let local = broker.request(Request::MachineShow).unwrap();
        assert!(local["peer_id"].is_null());
        assert!(!state.join("identity.key").exists());
        let first = libp2p::PeerId::random().to_string();
        let second = libp2p::PeerId::random().to_string();
        broker
            .request(Request::NetworkLan { listen: None })
            .unwrap();
        *broker.network_status.lock().unwrap() = json!({"discovered":[
            {"peer_id":first,"machine_name":"machine-b","addresses":["/ip4/192.168.1.10/udp/44001/quic-v1"]},
            {"peer_id":second,"machine_name":"machine-b","addresses":["/ip4/192.168.1.11/udp/44001/quic-v1"]}
        ]});
        let discovered = broker.request(Request::PeersDiscover).unwrap();
        assert!(
            discovered[0]["machine_display_name"]
                .as_str()
                .unwrap()
                .starts_with("machine-b [")
        );
        assert_ne!(
            discovered[0]["machine_display_name"],
            discovered[1]["machine_display_name"]
        );
        assert_eq!(discovered[0]["verified_advertisement"], false);
        assert!(discovered[0]["authenticated_machine_name"].is_null());
        assert!(broker.db.lock().unwrap().peers().unwrap().is_empty());
        let paired = broker
            .request(Request::PeerPair {
                peer_id: first.clone(),
                fingerprint: first.clone(),
                alias: None,
            })
            .unwrap();
        assert_eq!(paired["alias"], "machine-b");
        assert!(paired["machine_name"].is_null());
        assert!(paired["grants"].as_array().unwrap().is_empty());
        let other = broker
            .request(Request::PeerPair {
                peer_id: second.clone(),
                fingerprint: second.clone(),
                alias: None,
            })
            .unwrap();
        assert_ne!(other["alias"], paired["alias"]);
        broker
            .db
            .lock()
            .unwrap()
            .remember_peer_name(&first, "renamed")
            .unwrap();
        let paired = broker
            .request(Request::PeerPair {
                peer_id: first.clone(),
                fingerprint: first,
                alias: None,
            })
            .unwrap();
        assert_eq!(paired["alias"], "machine-b");
        assert_eq!(paired["machine_name"], "renamed");
    }
}

#[cfg(test)]
mod opencode_admission_tests {
    use super::*;
    use crate::{
        network::wire::{Envelope, RemoteAgent},
        protocol::Agent,
    };
    #[tokio::test]
    async fn opencode_board_opt_in_does_not_enable_owner_pairing_prompts() {
        let root = tempfile::tempdir().unwrap();
        let bound = Broker::bind(root.path().join("state"), "/missing/codex".into()).unwrap();
        let broker = &bound.broker;
        let agent = Agent {
            name: "opencode-ses_0123456789abcdefghijklmnop".into(),
            provider: Provider::OpenCode,
            session: "ses_0123456789abcdefghijklmnop".into(),
            endpoint: format!("/tmp/{}.sock", uuid::Uuid::new_v4()),
        };
        assert!(
            broker
                .request(Request::Subscribe {
                    board_revisions: Default::default(),
                    agent: agent.name.clone(),
                    events: vec![crate::protocol::EventSelector::BoardChanged {
                        board: Default::default()
                    }],
                })
                .unwrap()["events"]
                .as_array()
                .unwrap()
                .len()
                == 1
        );
        let error = broker
            .request(Request::LanPairingWatch {
                agent: agent.name.clone(),
                id: None,
                seconds: 120,
            })
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Pairing prompts are unavailable")
        );
        broker
            .request(Request::Unsubscribe {
                board_revisions: Default::default(),
                agent: agent.name,
                events: None,
            })
            .unwrap();
    }
    #[tokio::test]
    async fn remote_policy_is_rechecked_through_actual_admission_request_after_claim() {
        for revoke in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let bound = Broker::bind(root.path().join("state"), "/missing/codex".into()).unwrap();
            let broker = &bound.broker;
            let origin = libp2p_identity::Keypair::generate_ed25519()
                .public()
                .to_peer_id()
                .to_string();
            let local = broker.request(Request::Identity).unwrap()["peer_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let agent = Agent {
                name: "opencode-ses_0123456789abcdefghijklmnop".into(),
                provider: Provider::OpenCode,
                session: "ses_0123456789abcdefghijklmnop".into(),
                endpoint: format!("/tmp/{}.sock", uuid::Uuid::new_v4()),
            };
            let (message, dispatch) = {
                let mut db = broker.db.lock().unwrap();
                // Inject a verified-live database fixture; native probes have
                // separate real-socket coverage. No dispatcher runs in this test.
                db.pair_peer(&origin, &origin, Some("origin")).unwrap();
                db.share_peer_session(&origin, &agent.name, true).unwrap();
                let envelope = Envelope {
                    origin_peer: origin.clone(),
                    id: uuid::Uuid::new_v4().to_string(),
                    source: RemoteAgent {
                        name: "source".into(),
                        provider: Provider::Inbox,
                        session: "source".into(),
                    },
                    source_label: Some("Dev".into()),
                    destination_peer: local.clone(),
                    destination: RemoteAgent {
                        name: agent.name.clone(),
                        provider: agent.provider.clone(),
                        session: agent.session.clone(),
                    },
                    body: "Gate after native delivery claim".into(),
                    parent: None,
                    hops: 0,
                };
                db.accept_remote_names(&local, &origin, &envelope).unwrap();
                let (msg, target) = db.claim().unwrap().unwrap();
                assert_eq!(db.inbound_source_label(&msg.id).as_deref(), Some("Dev"));
                let frame = db
                    .opencode_dispatch(&msg, &target, "durable peer content")
                    .unwrap();
                (msg, frame)
            };
            // This is the deterministic gate after receiving the delivery frame,
            // before the plugin invokes the real privileged admission operation.
            assert_eq!(dispatch.frame["op"], "deliver");
            let admission = || Request::OpenCodeAdmit {
                id: message.id.clone(),
                session: agent.session.clone(),
                attempt: dispatch.attempt.clone(),
            };
            broker.request(admission()).expect("Positive control: the current remote Receive grant admits this valid claimed frame");
            if revoke {
                broker
                    .request(Request::PeerRevoke {
                        peer: origin.clone(),
                    })
                    .unwrap();
            } else {
                broker
                    .request(Request::PeerShare {
                        peer: origin.clone(),
                        agent: agent.name.clone(),
                        shared: false,
                    })
                    .unwrap();
            }
            let denied = broker.request(admission());
            assert!(
                denied.is_err(),
                "Revoked/unshared receiving policy must deny an already claimed frame"
            );
            let db = broker.db.lock().unwrap();
            let phase: String = db
                .conn
                .query_row(
                    "SELECT phase FROM opencode_deliveries WHERE id=?",
                    [&message.id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(phase, "dispatched"); // No insertion receipt or admission authority.
            db.opencode_finish(
                &message.id,
                &dispatch,
                "queued",
                "plugin deferred denied admission before native invocation",
            )
            .unwrap();
            assert_eq!(db.get(&message.id).unwrap().state, "queued");
        }
    }
}

#[cfg(test)]
mod codex_worker_tests {
    use super::*;
    use crate::protocol::Agent;
    #[tokio::test]
    async fn codex_fast_ack_cannot_release_worker_fence_and_all_completions_remove_it() {
        let root = tempfile::tempdir().unwrap();
        let mut db = Db::open(&root.path().join("db")).unwrap();
        let one = Agent {
            name: "one".into(),
            provider: Provider::Codex,
            session: "123e4567-e89b-12d3-a456-426614174000".into(),
            endpoint: String::new(),
        };
        let mut alias = one.clone();
        alias.name = "alias".into();
        let mut other = one.clone();
        other.name = "other".into();
        other.session = "123e4567-e89b-12d3-a456-426614174001".into();
        for agent in [&one, &alias, &other] {
            db.register(agent, false).unwrap();
        }
        let send = |db: &Db, agent: &Agent| {
            db.send_names(
                &uuid::Uuid::new_v4().to_string(),
                "user",
                &agent.name,
                "peer input",
                &None,
            )
            .unwrap()
        };
        let first = send(&db, &one);
        let second = send(&db, &alias);
        assert_eq!(db.claim().unwrap().unwrap().0.id, first.id);
        let mut workers = JoinSet::new();
        let mut busy = CodexWorkers::default();
        let (release, held) = tokio::sync::oneshot::channel();
        let worker = workers.spawn(async move {
            held.await.unwrap();
        });
        busy.track(worker.id(), &one);
        db.finish(&first.id, "submitted", "native accepted")
            .unwrap();
        assert!(
            db.claim_excluding_codex(&busy.sessions(), None)
                .unwrap()
                .is_none()
        );
        let unrelated = send(&db, &other);
        assert_eq!(
            db.claim_excluding_codex(&busy.sessions(), None)
                .unwrap()
                .unwrap()
                .0
                .id,
            unrelated.id
        );
        db.finish(&unrelated.id, "submitted", "accepted").unwrap();
        release.send(()).unwrap();
        let result = workers.join_next_with_id().await.unwrap();
        busy.completed(&result);
        result.unwrap();
        assert_eq!(
            db.claim_excluding_codex(&busy.sessions(), None)
                .unwrap()
                .unwrap()
                .0
                .id,
            second.id
        );
        db.finish(&second.id, "submitted", "accepted").unwrap();
        assert_eq!(db.get(&first.id).unwrap().state, "submitted");
        for cancel in [false, true] {
            let queued = send(&db, &alias);
            let worker = workers.spawn(async move {
                if !cancel {
                    panic!("injected worker panic");
                }
                std::future::pending::<()>().await;
            });
            busy.track(worker.id(), &one);
            assert!(
                db.claim_excluding_codex(&busy.sessions(), None)
                    .unwrap()
                    .is_none()
            );
            if cancel {
                worker.abort();
            }
            let result = workers.join_next_with_id().await.unwrap();
            assert!(result.is_err());
            busy.completed(&result);
            assert!(busy.sessions().is_empty());
            assert_eq!(
                db.claim_excluding_codex(&busy.sessions(), None)
                    .unwrap()
                    .unwrap()
                    .0
                    .id,
                queued.id
            );
            db.finish(&queued.id, "failed", "test worker cleanup")
                .unwrap();
        }
    }
}

#[cfg(test)]
mod board_rpc_projection_tests {
    use super::*;

    #[test]
    fn legacy_projection_is_limited_to_known_request_snapshot_positions() {
        let snapshot = json!({"name":"logical","path":"/private/boards/logical.md","markdown":"Authored /work/report.md and {\"path\":\"example\"}","revision":"current","exists":true});
        for operation in [
            "board_read",
            "named_board_read",
            "board_create",
            "board_inspect",
            "board_archive",
            "board_restore",
        ] {
            let mut request = json!({"op":operation});
            if operation != "board_read" {
                request["board"] = json!("logical");
            }
            if matches!(operation, "board_archive" | "board_restore") {
                request["expected_revision"] = json!("current");
            }
            let request: Request = serde_json::from_value(request).unwrap();
            let result = logical_board_rpc_result(&request, snapshot.clone());
            assert!(result.get("path").is_none(), "{operation}");
            assert_eq!(result["markdown"], snapshot["markdown"]);
        }
        for operation in [
            "board_update",
            "named_board_update",
            "add_board_message_input",
            "board_message_send",
        ] {
            let request = match operation {
                "board_update" => json!({"op":operation,"expected_revision":"current","edits":[]}),
                "named_board_update" => {
                    json!({"op":operation,"board":"logical","expected_revision":"current","edits":[]})
                }
                "add_board_message_input" => {
                    json!({"op":operation,"board":"logical","expected_revision":"current","agent":"owner","id":"compose","label":"Message owner"})
                }
                _ => {
                    json!({"op":operation,"request":{"board":"logical","expected_revision":"current","control_id":"control","id":"id","text":"Authored path text"}})
                }
            };
            let request: Request = serde_json::from_value(request).unwrap();
            let envelope = json!({"board":snapshot,"message":{"path":"/unrelated/endpoint","body":"Authored /work/report.md"}});
            let result = logical_board_rpc_result(&request, envelope.clone());
            assert!(result["board"].get("path").is_none(), "{operation}");
            assert_eq!(result["board"]["markdown"], snapshot["markdown"]);
            assert_eq!(result["message"], envelope["message"]);
        }
        for request in [Request::BoardList, Request::BoardArchivedList] {
            let result = logical_board_rpc_result(&request, json!([snapshot]));
            assert!(result[0].get("path").is_none());
        }
        let unrelated = json!({"path":"/unrelated/connection","state_dir":"/private/state","endpoint":"/private/socket","board":snapshot});
        assert_eq!(
            logical_board_rpc_result(&Request::Status, unrelated.clone()),
            unrelated
        );
    }
}

//! The client side of the ACP extensions contract for one connection, independent of processes
//! and streams: lines come in through the `from_*` methods, and what must be written comes back
//! as [`Output`]s, in order.
//!
//! Ids authored by the client and the agent go through untouched. Requests authored by an `act`
//! instance get an id in the router's namespace (`acp-ext:<index>:<sequence>`), which cannot
//! collide with the edges' ids, and get their own id back on delivery.

use collections::{HashMap, IndexMap};
use serde_json::{Map, Value, json};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Level {
    Read,
    Act,
    Intercept,
}

impl Level {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Level::Read => "read",
            Level::Act => "act",
            Level::Intercept => "intercept",
        }
    }
}

/// An instance's port: the client port (its standard I/O) or its agent port.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Port {
    Client,
    Agent,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Output {
    ToClient(String),
    ToAgent(String),
    /// An `act` instance's request to one of the methods Zed offers extensions. Zed's response
    /// comes back through [`Router::from_client`].
    ToHost(String),
    ToInstance {
        index: usize,
        port: Port,
        line: String,
    },
    /// The user prompts in a session not yet told about these bypassed extensions.
    Bypassed {
        session_id: Value,
        extensions: Vec<String>,
    },
    /// An `act` instance prompted the agent: a turn Zed did not start.
    TurnStarted {
        session_id: Value,
    },
    /// The agent answered that prompt.
    TurnEnded {
        session_id: Value,
        stop_reason: Option<String>,
    },
}

/// Requests toward the client that the client puts to the user, the same in ACP v1 and v2: the
/// only ones an `act` extension may answer.
const USER_ANSWERED: [&str; 2] = ["session/request_permission", "elicitation/create"];
const ROUTER_ID_PREFIX: &str = "acp-ext:";
/// Methods Zed offers extensions: `_zed.dev/<method>` requests toward the client.
pub(crate) const HOST_METHOD_PREFIX: &str = "_zed.dev/";
/// Contests remembered at most: a client that never answers would otherwise grow them forever.
const MAX_CONTESTS: usize = 1000;

/// A line, with its JSON-RPC object when it is one.
struct Message {
    line: String,
    object: Option<Map<String, Value>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Request,
    Notification,
    Response,
    Other,
}

impl Message {
    fn parse(line: String) -> Self {
        let object = match serde_json::from_str(&line) {
            Ok(Value::Object(object)) => Some(object),
            _ => None,
        };
        Self { line, object }
    }

    fn from_value(value: Value) -> Self {
        Self::parse(value.to_string())
    }

    /// Anything that is neither a request, a notification nor a response goes through untracked.
    fn kind(&self) -> Kind {
        let Some(object) = &self.object else {
            return Kind::Other;
        };
        match (object.contains_key("method"), object.get("id")) {
            (true, Some(id)) if !id.is_null() => Kind::Request,
            (true, _) => Kind::Notification,
            (false, Some(_)) => Kind::Response,
            (false, None) => Kind::Other,
        }
    }

    /// The map key of the message's id: `1` and `"1"` are different ids.
    fn key(&self) -> String {
        key(self.id().unwrap_or(&Value::Null))
    }

    fn id(&self) -> Option<&Value> {
        self.object.as_ref()?.get("id")
    }

    fn method(&self) -> Option<&str> {
        self.object.as_ref()?.get("method")?.as_str()
    }

    fn param(&self, name: &str) -> Option<&Value> {
        self.object.as_ref()?.get("params")?.get(name)
    }

    fn with_id(&self, id: Value) -> Self {
        let mut object = self.object.clone().unwrap_or_default();
        object.insert("id".into(), id);
        Self::from_value(Value::Object(object))
    }

    fn with_param(&self, name: &str, value: Value) -> Self {
        let mut object = self.object.clone().unwrap_or_default();
        if let Some(Value::Object(params)) = object.get_mut("params") {
            params.insert(name.into(), value);
        }
        Self::from_value(Value::Object(object))
    }

    /// The session of a `session/prompt` request.
    fn prompted_session(&self) -> Option<&Value> {
        if self.kind() != Kind::Request || self.method() != Some("session/prompt") {
            return None;
        }
        self.param("sessionId")
    }
}

fn key(id: &Value) -> String {
    id.to_string()
}

fn error_response(id: &Value, extension: &str) -> Message {
    Message::from_value(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": -32603, "message": format!("ACP extension {extension} failed") },
    }))
}

fn cancel_request(request_id: &Value) -> Message {
    Message::from_value(json!({
        "jsonrpc": "2.0",
        "method": "$/cancel_request",
        "params": { "requestId": request_id },
    }))
}

struct Instance {
    id: String,
    level: Level,
    alive: bool,
    /// Inline only: requests that went into the instance and came out neither answered nor
    /// forwarded, by the port they went in through, keyed by id.
    held: [HashMap<String, Value>; 2],
    /// Inline only: since when a request waits while the instance emits nothing.
    waiting_since: Option<Instant>,
    stall_timeout: Duration,
}

impl Instance {
    fn held(&mut self, port: Port) -> &mut HashMap<String, Value> {
        &mut self.held[port as usize]
    }
}

/// A request toward the client that the user answers: the client and `act` instances compete,
/// and the first response wins.
struct Contest {
    wire_id: Value,
    method: String,
    session_id: Option<Value>,
    /// Whether the client is a candidate: not for a question about an extension's own request.
    client: bool,
    candidates: Vec<usize>,
    winner: Option<Winner>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Winner {
    Client,
    Router,
    Instance(usize),
}

/// A request authored by an `act` instance, under its router id.
struct Authored {
    instance: usize,
    original_id: Value,
    /// Where the response goes back.
    port: Port,
    /// The session of a prompt: a turn that ends with the response.
    turn: Option<Value>,
}

pub(crate) struct Router {
    instances: Vec<Instance>,
    /// Indices of the intercepting instances, client side first.
    inline: Vec<usize>,
    /// Indices of the `read` and `act` instances.
    taps: Vec<usize>,
    /// By router id.
    authored: HashMap<String, Authored>,
    /// Router ids by instance, port and the instance's own id.
    router_ids: HashMap<(usize, Port, String), Value>,
    /// By wire id, oldest first.
    contests: IndexMap<String, Contest>,
    sequence: u64,
    initialize_id: Option<String>,
    /// Negotiated protocol version, once `initialize` is answered.
    version: Option<u64>,
    /// Extensions bypassed so far, in order, including those that never started.
    bypassed: Vec<String>,
    /// How many of them each session was told about, by session id.
    told: HashMap<String, usize>,
}

impl Router {
    /// `instances`: id, level and stall timeout of each running instance; intercepting ones are
    /// chained in this order, client side first.
    pub(crate) fn new(instances: Vec<(String, Level, Duration)>) -> Self {
        let instances: Vec<Instance> = instances
            .into_iter()
            .map(|(id, level, stall_timeout)| Instance {
                id,
                level,
                alive: true,
                held: Default::default(),
                waiting_since: None,
                stall_timeout,
            })
            .collect();
        let (inline, taps) = instances
            .iter()
            .enumerate()
            .map(|(index, instance)| (index, instance.level))
            .partition::<Vec<_>, _>(|(_, level)| *level == Level::Intercept);
        Self {
            instances,
            inline: inline.into_iter().map(|(index, _)| index).collect(),
            taps: taps.into_iter().map(|(index, _)| index).collect(),
            authored: HashMap::default(),
            router_ids: HashMap::default(),
            contests: IndexMap::default(),
            sequence: 0,
            initialize_id: None,
            version: None,
            bypassed: Vec::new(),
            told: HashMap::default(),
        }
    }

    /// An extension that never started, which the user is told about like a bypassed one.
    pub(crate) fn not_started(&mut self, id: String) {
        self.bypassed.push(id);
    }

    /// A line from the client edge, toward the agent.
    pub(crate) fn from_client(&mut self, line: String, now: Instant) -> Vec<Output> {
        let mut out = Vec::new();
        let message = Message::parse(line);
        if let Some(session_id) = message.prompted_session() {
            self.tell_bypassed(session_id.clone(), &mut out);
        }
        match message.kind() {
            Kind::Request if message.method() == Some("initialize") => {
                self.initialize_id = Some(message.key());
            }
            Kind::Response => {
                if let Some(contest) = self.contests.get(&message.key()) {
                    if contest.winner.is_some() || !contest.client {
                        log::info!("late response to {} discarded", message.key());
                        return out;
                    }
                    self.settle(&message.key(), Winner::Client, &mut out);
                }
            }
            _ => {}
        }
        self.toward_agent(message, 0, None, now, &mut out);
        out
    }

    /// A line from the agent edge, toward the client.
    pub(crate) fn from_agent(&mut self, line: String, now: Instant) -> Vec<Output> {
        let mut out = Vec::new();
        let before = self.inline.len();
        self.toward_client(Message::parse(line), before, None, now, &mut out);
        out
    }

    /// A line an instance emitted on one of its ports.
    pub(crate) fn from_instance(
        &mut self,
        index: usize,
        port: Port,
        line: String,
        now: Instant,
    ) -> Vec<Output> {
        let mut out = Vec::new();
        let Some(level) = self
            .instances
            .get(index)
            .filter(|instance| instance.alive)
            .map(|instance| instance.level)
        else {
            return out;
        };
        let message = Message::parse(line);
        match (level, port) {
            (Level::Read, _) => {}
            (Level::Intercept, _) => self.from_inline(index, port, message, now, &mut out),
            (Level::Act, Port::Agent) => self.act_toward_agent(index, message, now, &mut out),
            (Level::Act, Port::Client) => self.act_toward_client(index, message, now, &mut out),
        }
        out
    }

    /// Intercepting instances that hold a request and emitted nothing for longer than the
    /// timeout. The caller fails them.
    pub(crate) fn stalled(&self, now: Instant) -> Vec<usize> {
        self.inline
            .iter()
            .copied()
            .filter(|&index| {
                self.instances.get(index).is_some_and(|instance| {
                    instance.alive
                        && instance
                            .waiting_since
                            .is_some_and(|since| now.duration_since(since) > instance.stall_timeout)
                })
            })
            .collect()
    }

    /// An instance exited, stalled or fell behind: it is bypassed, and the requests an
    /// intercepting one held are answered with an error so that each still gets its response.
    pub(crate) fn fail(&mut self, index: usize, now: Instant) -> Vec<Output> {
        let mut out = Vec::new();
        let Some(instance) = self.instances.get_mut(index) else {
            return out;
        };
        if !instance.alive {
            return out;
        }
        instance.alive = false;
        instance.waiting_since = None;
        let id = instance.id.clone();
        let level = instance.level;
        let toward_agent = std::mem::take(instance.held(Port::Client));
        let toward_client = std::mem::take(instance.held(Port::Agent));
        self.bypassed.push(id.clone());
        if level == Level::Act {
            self.withdraw(index, &id, now, &mut out);
            return out;
        }
        let Some(position) = self.position(index) else {
            return out;
        };
        // Requests from the client side are answered toward the client, and vice versa.
        for request_id in toward_agent.values() {
            let response = error_response(request_id, &id);
            self.toward_client(response, position, None, now, &mut out);
        }
        for request_id in toward_client.values() {
            let response = error_response(request_id, &id);
            self.toward_agent(response, position + 1, None, now, &mut out);
        }
        out
    }

    pub(crate) fn is_alive(&self, index: usize) -> bool {
        self.instances
            .get(index)
            .is_some_and(|instance| instance.alive)
    }

    fn position(&self, index: usize) -> Option<usize> {
        self.inline.iter().position(|&inline| inline == index)
    }

    /// The first live intercepting instance among `positions` of the chain.
    fn next_alive(&self, mut positions: impl Iterator<Item = usize>) -> Option<usize> {
        positions.find_map(|position| {
            let index = *self.inline.get(position)?;
            self.is_alive(index).then_some(index)
        })
    }

    /// Into the chain toward the agent, from the `from`-th intercepting instance on. `author`:
    /// the `act` instance that authored a notification, spared its copy. Once through an
    /// interceptor, the message is the interceptor's: the author is no longer tracked.
    fn toward_agent(
        &mut self,
        message: Message,
        from: usize,
        author: Option<usize>,
        now: Instant,
        out: &mut Vec<Output>,
    ) {
        match self.next_alive(from..self.inline.len()) {
            Some(index) => {
                self.hold(index, Port::Client, &message, now);
                out.push(Output::ToInstance {
                    index,
                    port: Port::Client,
                    line: message.line,
                });
            }
            None => self.deliver_to_agent(message, author, out),
        }
    }

    /// Into the chain toward the client, from the instance before the `before`-th intercepting
    /// one, backward.
    fn toward_client(
        &mut self,
        message: Message,
        before: usize,
        author: Option<usize>,
        now: Instant,
        out: &mut Vec<Output>,
    ) {
        match self.next_alive((0..before.min(self.inline.len())).rev()) {
            Some(index) => {
                self.hold(index, Port::Agent, &message, now);
                out.push(Output::ToInstance {
                    index,
                    port: Port::Agent,
                    line: message.line,
                });
            }
            None => self.deliver_to_client(message, author, out),
        }
    }

    /// Whatever an intercepting instance emits is the flow.
    fn from_inline(
        &mut self,
        index: usize,
        port: Port,
        message: Message,
        now: Instant,
        out: &mut Vec<Output>,
    ) {
        // A request leaves `held` once answered, or forwarded under the same id: its response
        // then comes from further down the chain, even if this instance fails meanwhile.
        let (answered, forwarded) = match port {
            Port::Client => (Port::Client, Port::Agent),
            Port::Agent => (Port::Agent, Port::Client),
        };
        let Some(instance) = self.instances.get_mut(index) else {
            return;
        };
        match message.kind() {
            Kind::Response => {
                instance.held(answered).remove(&message.key());
            }
            Kind::Request => {
                instance.held(forwarded).remove(&message.key());
            }
            Kind::Notification | Kind::Other => {}
        }
        // Any output restarts the clock while the instance still holds requests.
        let holding = instance.held.iter().any(|held| !held.is_empty());
        instance.waiting_since = holding.then_some(now);
        let Some(position) = self.position(index) else {
            return;
        };
        match port {
            Port::Client => self.toward_client(message, position, None, now, out),
            Port::Agent => self.toward_agent(message, position + 1, None, now, out),
        }
    }

    fn hold(&mut self, index: usize, port: Port, message: &Message, now: Instant) {
        let (Kind::Request, Some(id)) = (message.kind(), message.id()) else {
            return;
        };
        if let Some(instance) = self.instances.get_mut(index) {
            instance.held(port).insert(key(id), id.clone());
            instance.waiting_since.get_or_insert(now);
        }
    }

    fn deliver_to_agent(&mut self, message: Message, author: Option<usize>, out: &mut Vec<Output>) {
        if message.kind() == Kind::Response
            && let Some(request) = self.take_authored(&message.key(), Port::Client)
        {
            // The client answered an `act` instance's request.
            self.copy(Port::Client, &message, Some(request.instance), out);
            self.to_author(&request, message.with_id(request.original_id.clone()), out);
            return;
        }
        let author = author.or_else(|| self.author_of(&message));
        self.copy(Port::Client, &message, author, out);
        out.push(Output::ToAgent(message.line));
    }

    fn deliver_to_client(
        &mut self,
        message: Message,
        author: Option<usize>,
        out: &mut Vec<Output>,
    ) {
        match message.kind() {
            Kind::Response if self.initialize_id.as_ref() == Some(&message.key()) => {
                self.initialize_id = None;
                self.version = message
                    .object
                    .as_ref()
                    .and_then(|object| object.get("result")?.get("protocolVersion")?.as_u64());
            }
            Kind::Request => {
                if self.open_contest(&message, out) {
                    return;
                }
            }
            _ => {}
        }
        if message.kind() == Kind::Response
            && let Some(request) = self.take_authored(&message.key(), Port::Agent)
        {
            // The agent answered an `act` instance's request.
            if let Some(session_id) = request.turn.clone() {
                let stop_reason = message
                    .object
                    .as_ref()
                    .and_then(|object| object.get("result")?.get("stopReason")?.as_str())
                    .map(str::to_string);
                out.push(Output::TurnEnded {
                    session_id,
                    stop_reason,
                });
            }
            self.copy(Port::Agent, &message, Some(request.instance), out);
            self.to_author(&request, message.with_id(request.original_id.clone()), out);
            return;
        }
        let author = author.or_else(|| self.author_of(&message));
        self.copy(Port::Agent, &message, author, out);
        // Zed's own methods are for extensions: the agent's requests to them reach the client.
        let for_host = message.kind() == Kind::Request
            && self.authored.contains_key(&message.key())
            && message
                .method()
                .is_some_and(|method| method.starts_with(HOST_METHOD_PREFIX));
        out.push(if for_host {
            Output::ToHost(message.line)
        } else {
            Output::ToClient(message.line)
        });
    }

    /// Tap copies, as delivered: toward the agent on the client port, toward the client on the
    /// agent port. An instance does not get copies of its own messages.
    fn copy(&self, port: Port, message: &Message, except: Option<usize>, out: &mut Vec<Output>) {
        for &index in &self.taps {
            if self.is_alive(index) && Some(index) != except {
                out.push(Output::ToInstance {
                    index,
                    port,
                    line: message.line.clone(),
                });
            }
        }
    }

    /// The `act` instance that authored a request, if any.
    fn author_of(&self, message: &Message) -> Option<usize> {
        match message.kind() {
            Kind::Request => self
                .authored
                .get(&message.key())
                .map(|request| request.instance),
            // A response to one of the agent's questions, which an `act` instance may have won.
            Kind::Response => match self.contests.get(&message.key())?.winner? {
                Winner::Instance(index) => Some(index),
                Winner::Client | Winner::Router => None,
            },
            Kind::Notification | Kind::Other => None,
        }
    }

    /// A request from the agent: one the user answers opens a contest. Returns whether the
    /// request was delivered, to the extension it is about.
    fn open_contest(&mut self, message: &Message, out: &mut Vec<Output>) -> bool {
        let message_key = message.key();
        // A new request under an id the agent used before replaces what was known of it.
        self.contests.shift_remove(&message_key);
        let method = message.method().unwrap_or_default();
        if !USER_ANSWERED.contains(&method) || self.authored.contains_key(&message_key) {
            return false;
        }
        // A question about an extension's own request goes to that extension only.
        let own = (method == "elicitation/create")
            .then(|| message.param("requestId"))
            .flatten()
            .and_then(|request_id| self.authored.get(&key(request_id)))
            .filter(|request| request.port == Port::Agent)
            .map(|request| (request.instance, request.original_id.clone()));
        let candidates = match &own {
            Some((instance, _)) => vec![*instance],
            None => self
                .taps
                .iter()
                .copied()
                .filter(|&index| {
                    self.instances
                        .get(index)
                        .is_some_and(|instance| instance.alive && instance.level == Level::Act)
                })
                .collect(),
        };
        self.contests.insert(
            message_key,
            Contest {
                wire_id: message.id().cloned().unwrap_or_default(),
                method: method.to_string(),
                session_id: message.param("sessionId").cloned(),
                client: own.is_none(),
                candidates,
                winner: None,
            },
        );
        self.prune();
        let Some((instance, original_id)) = own else {
            return false;
        };
        self.copy(Port::Agent, message, Some(instance), out);
        if self.is_alive(instance) {
            out.push(Output::ToInstance {
                index: instance,
                port: Port::Agent,
                line: message.with_param("requestId", original_id).line,
            });
        }
        true
    }

    /// The first response wins; the other candidates are told with `$/cancel_request`, and so
    /// is the client, which then retracts the request from its interface.
    fn settle(&mut self, contest_key: &str, winner: Winner, out: &mut Vec<Output>) {
        let Some(contest) = self.contests.get_mut(contest_key) else {
            return;
        };
        contest.winner = Some(winner);
        let cancel = cancel_request(&contest.wire_id);
        let tell_client = contest.client && winner != Winner::Client;
        let losers: Vec<usize> = contest
            .candidates
            .iter()
            .copied()
            .filter(|&candidate| Winner::Instance(candidate) != winner)
            .collect();
        for candidate in losers {
            if self.is_alive(candidate) {
                out.push(Output::ToInstance {
                    index: candidate,
                    port: Port::Agent,
                    line: cancel.line.clone(),
                });
            }
        }
        if tell_client {
            out.push(Output::ToClient(cancel.line));
        }
        self.prune();
    }

    /// Settled contests go first, then the oldest.
    fn prune(&mut self) {
        if self.contests.len() <= MAX_CONTESTS {
            return;
        }
        let mut excess = self.contests.len() - MAX_CONTESTS / 2;
        self.contests.retain(|_, contest| {
            let remove = excess > 0 && contest.winner.is_some();
            excess -= usize::from(remove);
            !remove
        });
        while self.contests.len() > MAX_CONTESTS / 2 {
            self.contests.shift_remove_index(0);
        }
    }

    /// A failed `act` instance is no longer a candidate. A question about its own request now
    /// has no one to answer it: the agent gets an error.
    fn withdraw(&mut self, index: usize, extension: &str, now: Instant, out: &mut Vec<Output>) {
        let open: Vec<String> = self
            .contests
            .iter()
            .filter(|(_, contest)| contest.winner.is_none() && contest.candidates.contains(&index))
            .map(|(key, _)| key.clone())
            .collect();
        for contest_key in open {
            let Some(contest) = self.contests.get_mut(&contest_key) else {
                continue;
            };
            contest.candidates.retain(|&candidate| candidate != index);
            if !contest.client && contest.candidates.is_empty() {
                contest.winner = Some(Winner::Router);
                let response = error_response(&contest.wire_id, extension);
                self.toward_agent(response, 0, None, now, out);
            }
        }
    }

    /// Emitted on its agent port: requests and notifications as the client could, and answers
    /// to the questions the user answers.
    fn act_toward_agent(
        &mut self,
        index: usize,
        message: Message,
        now: Instant,
        out: &mut Vec<Output>,
    ) {
        match message.kind() {
            Kind::Request => {
                let turn = message.prompted_session().cloned();
                let id = self.router_id(index, Port::Agent, &message, turn.clone());
                if let Some(session_id) = turn {
                    out.push(Output::TurnStarted { session_id });
                }
                self.toward_agent(message.with_id(id), 0, None, now, out);
            }
            Kind::Notification => {
                let cancelled_session = (message.method() == Some("session/cancel")
                    && self.version == Some(1))
                .then(|| message.param("sessionId").cloned())
                .flatten();
                let message = self.translate_cancel(index, Port::Agent, message);
                self.toward_agent(message, 0, Some(index), now, out);
                if let Some(session_id) = cancelled_session {
                    self.cancel_permissions(&session_id, now, out);
                }
            }
            Kind::Response => {
                let message_key = message.key();
                let open = self.contests.get(&message_key).is_some_and(|contest| {
                    contest.winner.is_none() && contest.candidates.contains(&index)
                });
                if !open {
                    self.discard(index, &message, "a response to no open question");
                    return;
                }
                self.settle(&message_key, Winner::Instance(index), out);
                self.toward_agent(message, 0, None, now, out);
            }
            Kind::Other => self.discard(index, &message, "not a JSON-RPC message"),
        }
    }

    /// Emitted on its client port: notifications adding to the conversation, and the client's
    /// own `_` methods.
    fn act_toward_client(
        &mut self,
        index: usize,
        message: Message,
        now: Instant,
        out: &mut Vec<Output>,
    ) {
        let before = self.inline.len();
        match message.kind() {
            Kind::Notification if message.method() == Some("$/cancel_request") => {
                // It may only cancel its own requests: the others are the agent's to cancel.
                let own = message.param("requestId").is_some_and(|id| {
                    self.router_ids
                        .contains_key(&(index, Port::Client, key(id)))
                });
                if !own {
                    self.discard(
                        index,
                        &message,
                        "a cancellation of a request it did not send",
                    );
                    return;
                }
                let message = self.translate_cancel(index, Port::Client, message);
                self.toward_client(message, before, Some(index), now, out);
            }
            Kind::Notification => self.toward_client(message, before, Some(index), now, out),
            Kind::Request
                if message
                    .method()
                    .is_some_and(|method| method.starts_with('_')) =>
            {
                let id = self.router_id(index, Port::Client, &message, None);
                self.toward_client(message.with_id(id), before, None, now, out);
            }
            Kind::Request | Kind::Response | Kind::Other => {
                self.discard(index, &message, "not allowed toward the client")
            }
        }
    }

    fn discard(&self, index: usize, message: &Message, reason: &str) {
        let extension = self
            .instances
            .get(index)
            .map_or("?", |instance| instance.id.as_str());
        log::warn!(
            "ACP extension {extension}: message {} discarded: {reason}",
            message.method().unwrap_or("response"),
        );
    }

    /// v1: on `session/cancel`, the client answers the session's pending permission requests
    /// with `cancelled`. When an extension cancels, the client never sees it, so the router does.
    fn cancel_permissions(&mut self, session_id: &Value, now: Instant, out: &mut Vec<Output>) {
        let pending: Vec<(String, Value)> = self
            .contests
            .iter()
            .filter(|(_, contest)| {
                contest.winner.is_none()
                    && contest.method == "session/request_permission"
                    && contest.session_id.as_ref() == Some(session_id)
            })
            .map(|(key, contest)| (key.clone(), contest.wire_id.clone()))
            .collect();
        for (contest_key, wire_id) in pending {
            self.settle(&contest_key, Winner::Router, out);
            let response = Message::from_value(json!({
                "jsonrpc": "2.0",
                "id": wire_id,
                "result": { "outcome": { "outcome": "cancelled" } },
            }));
            self.toward_agent(response, 0, None, now, out);
        }
    }

    /// A `$/cancel_request` an instance sends about its own request names it by its router id.
    fn translate_cancel(&self, index: usize, port: Port, message: Message) -> Message {
        if message.method() != Some("$/cancel_request") {
            return message;
        }
        let router_id = message
            .param("requestId")
            .and_then(|id| self.router_ids.get(&(index, port, key(id))));
        match router_id {
            Some(router_id) => message.with_param("requestId", router_id.clone()),
            None => message,
        }
    }

    fn router_id(
        &mut self,
        index: usize,
        port: Port,
        message: &Message,
        turn: Option<Value>,
    ) -> Value {
        self.sequence += 1;
        let id = Value::String(format!("{ROUTER_ID_PREFIX}{index}:{}", self.sequence));
        let original_id = message.id().cloned().unwrap_or_default();
        self.router_ids
            .insert((index, port, key(&original_id)), id.clone());
        self.authored.insert(
            key(&id),
            Authored {
                instance: index,
                original_id,
                port,
                turn,
            },
        );
        id
    }

    /// The `act` request a response answers, if it was sent on `port`; it is then forgotten.
    fn take_authored(&mut self, router_id: &str, port: Port) -> Option<Authored> {
        if self.authored.get(router_id)?.port != port {
            return None;
        }
        let request = self.authored.remove(router_id)?;
        self.router_ids
            .remove(&(request.instance, request.port, key(&request.original_id)));
        Some(request)
    }

    fn to_author(&self, request: &Authored, message: Message, out: &mut Vec<Output>) {
        if self.is_alive(request.instance) {
            out.push(Output::ToInstance {
                index: request.instance,
                port: request.port,
                line: message.line,
            });
        }
    }

    fn tell_bypassed(&mut self, session_id: Value, out: &mut Vec<Output>) {
        let told = self.told.entry(key(&session_id)).or_default();
        if *told < self.bypassed.len() {
            out.push(Output::Bypassed {
                session_id,
                extensions: self.bypassed[*told..].to_vec(),
            });
            *told = self.bypassed.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(30);

    fn router(levels: &[Level]) -> Router {
        Router::new(
            levels
                .iter()
                .enumerate()
                .map(|(index, &level)| (format!("extension{index}"), level, TIMEOUT))
                .collect(),
        )
    }

    fn request(id: impl Into<Value>, method: &str) -> String {
        json!({ "jsonrpc": "2.0", "id": id.into(), "method": method, "params": {} }).to_string()
    }

    fn notification(method: &str, params: Value) -> String {
        json!({ "jsonrpc": "2.0", "method": method, "params": params }).to_string()
    }

    fn response(id: impl Into<Value>) -> String {
        json!({ "jsonrpc": "2.0", "id": id.into(), "result": {} }).to_string()
    }

    fn prompt(id: impl Into<Value>, session: &str) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": id.into(),
            "method": "session/prompt",
            "params": { "sessionId": session, "prompt": [] },
        })
        .to_string()
    }

    fn cancel(request_id: impl Into<Value>) -> String {
        cancel_request(&request_id.into()).line
    }

    fn permission(id: impl Into<Value>) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": id.into(),
            "method": "session/request_permission",
            "params": { "sessionId": "s", "toolCall": { "toolCallId": "t" }, "options": [] },
        })
        .to_string()
    }

    fn to_instance(index: usize, port: Port, line: &str) -> Output {
        Output::ToInstance {
            index,
            port,
            line: line.to_string(),
        }
    }

    fn parse(line: &str) -> Value {
        serde_json::from_str(line).unwrap_or_default()
    }

    /// The only output, sent to the agent, parsed.
    fn single_to_agent(outputs: &[Output]) -> Value {
        match outputs {
            [Output::ToAgent(line)] => parse(line),
            other => panic!("expected a single line to the agent, got {other:?}"),
        }
    }

    fn told(outputs: Vec<Output>) -> Option<(Value, Vec<String>)> {
        outputs.into_iter().find_map(|output| match output {
            Output::Bypassed {
                session_id,
                extensions,
            } => Some((session_id, extensions)),
            _ => None,
        })
    }

    #[test]
    fn without_extensions_the_flow_goes_through() {
        let mut router = router(&[]);
        let now = Instant::now();
        assert_eq!(
            router.from_client(request(1, "session/new"), now),
            [Output::ToAgent(request(1, "session/new"))]
        );
        assert_eq!(
            router.from_agent(response(1), now),
            [Output::ToClient(response(1))]
        );
    }

    #[test]
    fn taps_get_copies_and_read_output_is_discarded() {
        let mut router = router(&[Level::Read, Level::Read]);
        let now = Instant::now();
        assert_eq!(
            router.from_client(request(1, "session/new"), now),
            [
                to_instance(0, Port::Client, &request(1, "session/new")),
                to_instance(1, Port::Client, &request(1, "session/new")),
                Output::ToAgent(request(1, "session/new"))
            ]
        );
        assert_eq!(
            router.from_agent(response(1), now),
            [
                to_instance(0, Port::Agent, &response(1)),
                to_instance(1, Port::Agent, &response(1)),
                Output::ToClient(response(1))
            ]
        );
        assert!(
            router
                .from_instance(0, Port::Agent, request(9, "session/new"), now)
                .is_empty()
        );
    }

    #[test]
    fn a_failed_tap_gets_no_more_copies() {
        let mut router = router(&[Level::Read, Level::Read]);
        let now = Instant::now();
        assert!(router.fail(0, now).is_empty());
        assert!(!router.is_alive(0));
        assert_eq!(
            router.from_agent(response(1), now),
            [
                to_instance(1, Port::Agent, &response(1)),
                Output::ToClient(response(1))
            ]
        );
    }

    #[test]
    fn interceptors_are_chained_in_order_and_taps_see_the_flow_as_delivered() {
        let mut router = router(&[Level::Intercept, Level::Read, Level::Intercept]);
        let now = Instant::now();
        assert_eq!(
            router.from_client(request(1, "session/new"), now),
            [to_instance(0, Port::Client, &request(1, "session/new"))]
        );
        let altered = request(1, "session/load");
        assert_eq!(
            router.from_instance(0, Port::Agent, altered.clone(), now),
            [to_instance(2, Port::Client, &altered)]
        );
        assert_eq!(
            router.from_instance(2, Port::Agent, altered.clone(), now),
            [
                to_instance(1, Port::Client, &altered),
                Output::ToAgent(altered)
            ]
        );
        assert_eq!(
            router.from_agent(response(1), now),
            [to_instance(2, Port::Agent, &response(1))]
        );
        assert_eq!(
            router.from_instance(2, Port::Client, response(1), now),
            [to_instance(0, Port::Agent, &response(1))]
        );
        assert_eq!(
            router.from_instance(0, Port::Client, response(1), now),
            [
                to_instance(1, Port::Agent, &response(1)),
                Output::ToClient(response(1))
            ]
        );
    }

    #[test]
    fn a_failed_interceptor_is_bypassed_and_its_held_requests_answered() {
        let mut router = router(&[Level::Intercept, Level::Intercept]);
        let now = Instant::now();
        router.from_client(request(1, "session/new"), now);
        router.from_instance(0, Port::Agent, request(1, "session/new"), now);
        // The second instance holds request 1 and fails: the error goes back through the first.
        let error = error_response(&json!(1), "extension1").line;
        assert_eq!(router.fail(1, now), [to_instance(0, Port::Agent, &error)]);
        assert!(!router.is_alive(1));
        // The first had forwarded it: it holds nothing, and later messages skip the second.
        assert!(router.fail(0, now).is_empty());
        assert_eq!(
            router.from_client(request(2, "session/new"), now),
            [Output::ToAgent(request(2, "session/new"))]
        );
    }

    #[test]
    fn an_interceptor_holding_a_request_without_output_stalls() {
        let mut router = router(&[Level::Intercept]);
        let start = Instant::now();
        router.from_client(request(1, "session/new"), start);
        assert!(router.stalled(start + TIMEOUT / 2).is_empty());
        // Any output restarts the clock.
        let update = notification("session/update", json!({}));
        router.from_instance(0, Port::Client, update, start + TIMEOUT / 2);
        assert!(router.stalled(start + TIMEOUT).is_empty());
        assert_eq!(router.stalled(start + TIMEOUT * 2), [0]);
        // Once it answers, it holds nothing and cannot stall.
        router.from_instance(0, Port::Client, response(1), start + TIMEOUT);
        assert!(router.stalled(start + TIMEOUT * 3).is_empty());
    }

    #[test]
    fn lines_that_are_not_json_go_through_untracked() {
        let mut router = router(&[Level::Intercept]);
        let now = Instant::now();
        router.from_client("not json".into(), now);
        assert!(router.stalled(now + TIMEOUT * 2).is_empty());
    }

    #[test]
    fn each_session_is_told_once_about_bypassed_extensions() {
        let mut router = router(&[Level::Read, Level::Intercept]);
        router.not_started("missing".into());
        let now = Instant::now();
        assert_eq!(
            told(router.from_client(prompt(1, "s"), now)),
            Some((json!("s"), vec!["missing".to_string()]))
        );
        assert_eq!(told(router.from_client(prompt(2, "s"), now)), None);
        router.fail(1, now);
        router.fail(1, now);
        assert_eq!(
            told(router.from_client(prompt(3, "s"), now)),
            Some((json!("s"), vec!["extension1".to_string()]))
        );
        assert_eq!(
            told(router.from_client(prompt(4, "other"), now)),
            Some((
                json!("other"),
                vec!["missing".to_string(), "extension1".to_string()]
            ))
        );
        assert_eq!(
            told(router.from_client(request(5, "session/new"), now)),
            None
        );
    }

    #[test]
    fn act_requests_get_a_router_id_and_their_own_id_back() {
        let mut router = router(&[Level::Act, Level::Read]);
        let now = Instant::now();
        let outputs = router.from_instance(0, Port::Agent, request(1, "session/new"), now);
        // The tap's copy and the agent's line carry the router id; the author gets no copy.
        let [
            Output::ToInstance {
                index: 1,
                line: copy,
                ..
            },
            Output::ToAgent(sent),
        ] = outputs.as_slice()
        else {
            panic!("unexpected outputs {outputs:?}");
        };
        let router_id = parse(sent)["id"].clone();
        assert_eq!(router_id, json!("acp-ext:0:1"));
        assert_eq!(parse(copy)["id"], router_id);

        assert_eq!(
            router.from_agent(response(router_id.clone()), now),
            [
                to_instance(1, Port::Agent, &response(router_id)),
                to_instance(0, Port::Agent, &response(1)),
            ],
            "the client never sees it"
        );
    }

    #[test]
    fn act_prompts_are_reported_as_turns() {
        let mut router = router(&[Level::Act]);
        let now = Instant::now();
        let outputs = router.from_instance(0, Port::Agent, prompt(1, "s"), now);
        let [Output::TurnStarted { session_id }, Output::ToAgent(sent)] = outputs.as_slice() else {
            panic!("unexpected outputs {outputs:?}");
        };
        assert_eq!(session_id, &json!("s"));
        let answer = json!({ "jsonrpc": "2.0", "id": parse(sent)["id"], "result": { "stopReason": "end_turn" } });
        assert_eq!(
            router.from_agent(answer.to_string(), now)[0],
            Output::TurnEnded {
                session_id: json!("s"),
                stop_reason: Some("end_turn".into())
            }
        );
    }

    #[test]
    fn act_cancellations_of_its_own_requests_are_translated() {
        let mut router = router(&[Level::Act]);
        let now = Instant::now();
        let sent =
            single_to_agent(&router.from_instance(0, Port::Agent, request(7, "session/new"), now));
        assert_eq!(
            router.from_instance(0, Port::Agent, cancel(7), now),
            [Output::ToAgent(cancel(sent["id"].clone()))]
        );

        // Toward the client, it may only cancel its own requests.
        let outputs = router.from_instance(0, Port::Client, request(3, "_zed/open_thread"), now);
        let [Output::ToClient(sent)] = outputs.as_slice() else {
            panic!("unexpected outputs {outputs:?}");
        };
        assert_eq!(
            router.from_instance(0, Port::Client, cancel(3), now),
            [Output::ToClient(cancel(parse(sent)["id"].clone()))]
        );
        router.from_agent(request(8, "fs/read_text_file"), now);
        assert!(
            router
                .from_instance(0, Port::Client, cancel(8), now)
                .is_empty()
        );
    }

    #[test]
    fn act_notifications_toward_the_client_are_not_copied_to_their_author() {
        let mut router = router(&[Level::Act, Level::Read]);
        let update = notification("session/update", json!({ "sessionId": "s" }));
        assert_eq!(
            router.from_instance(0, Port::Client, update.clone(), Instant::now()),
            [
                to_instance(1, Port::Agent, &update),
                Output::ToClient(update)
            ]
        );
    }

    #[test]
    fn act_client_methods_are_answered_back_on_its_client_port() {
        let mut router = router(&[Level::Act]);
        let now = Instant::now();
        let outputs = router.from_instance(0, Port::Client, request(3, "_zed/open_thread"), now);
        let [Output::ToClient(sent)] = outputs.as_slice() else {
            panic!("unexpected outputs {outputs:?}");
        };
        assert_eq!(
            router.from_client(response(parse(sent)["id"].clone()), now),
            [to_instance(0, Port::Client, &response(3))]
        );
    }

    #[test]
    fn zed_methods_are_served_to_extensions_only() {
        let mut router = router(&[Level::Act]);
        let now = Instant::now();
        let outputs =
            router.from_instance(0, Port::Client, request(3, "_zed.dev/list_threads"), now);
        let [Output::ToHost(sent)] = outputs.as_slice() else {
            panic!("unexpected outputs {outputs:?}");
        };
        assert_eq!(
            router.from_client(response(parse(sent)["id"].clone()), now),
            [to_instance(0, Port::Client, &response(3))]
        );

        let from_agent = request(5, "_zed.dev/list_threads");
        assert_eq!(
            router.from_agent(from_agent.clone(), now),
            [
                to_instance(0, Port::Agent, &from_agent),
                Output::ToClient(from_agent)
            ]
        );
    }

    #[test]
    fn act_output_it_may_not_author_is_discarded() {
        let mut router = router(&[Level::Act]);
        let now = Instant::now();
        router.from_client(request(1, "session/new"), now);
        router.from_agent(request(5, "fs/read_text_file"), now);
        // Answering for the agent, asking as the agent, answering for the client.
        assert!(
            router
                .from_instance(0, Port::Client, response(1), now)
                .is_empty()
        );
        assert!(
            router
                .from_instance(
                    0,
                    Port::Client,
                    request(2, "session/request_permission"),
                    now
                )
                .is_empty()
        );
        assert!(
            router
                .from_instance(0, Port::Agent, response(5), now)
                .is_empty()
        );
    }

    #[test]
    fn past_an_interceptor_a_notification_is_the_interceptors() {
        let mut router = router(&[Level::Intercept, Level::Act]);
        let now = Instant::now();
        let session_cancel = notification("session/cancel", json!({ "sessionId": "s" }));
        router.from_instance(1, Port::Agent, session_cancel.clone(), now);
        assert_eq!(
            router.from_instance(0, Port::Agent, session_cancel.clone(), now),
            [
                to_instance(1, Port::Client, &session_cancel),
                Output::ToAgent(session_cancel)
            ],
            "the act extension sees it as the interceptor's"
        );
    }

    #[test]
    fn arbitration_act_answers_first() {
        let mut router = router(&[Level::Act, Level::Act]);
        let now = Instant::now();
        router.from_agent(permission(10), now);
        // The client and the other candidate are told; the losers' answers are discarded.
        assert_eq!(
            router.from_instance(0, Port::Agent, response(10), now),
            [
                to_instance(1, Port::Agent, &cancel(10)),
                Output::ToClient(cancel(10)),
                to_instance(1, Port::Client, &response(10)),
                Output::ToAgent(response(10)),
            ]
        );
        assert!(router.from_client(response(10), now).is_empty());
        assert!(
            router
                .from_instance(1, Port::Agent, response(10), now)
                .is_empty()
        );
    }

    #[test]
    fn arbitration_client_answers_first() {
        let mut router = router(&[Level::Act]);
        let now = Instant::now();
        router.from_agent(permission("p"), now);
        assert_eq!(
            router.from_client(response("p"), now),
            [
                to_instance(0, Port::Agent, &cancel("p")),
                to_instance(0, Port::Client, &response("p")),
                Output::ToAgent(response("p")),
            ]
        );
        assert!(
            router
                .from_instance(0, Port::Agent, response("p"), now)
                .is_empty()
        );
    }

    #[test]
    fn arbitration_goes_through_interceptors_toward_the_agent() {
        let mut router = router(&[Level::Intercept, Level::Act]);
        let now = Instant::now();
        router.from_agent(permission(4), now);
        router.from_instance(0, Port::Client, permission(4), now);
        assert_eq!(
            router.from_instance(1, Port::Agent, response(4), now),
            [
                Output::ToClient(cancel(4)),
                to_instance(0, Port::Client, &response(4)),
            ]
        );
    }

    #[test]
    fn arbitration_starts_afresh_when_the_agent_reuses_an_id() {
        let mut router = router(&[Level::Act]);
        let now = Instant::now();
        router.from_agent(permission(5), now);
        router.from_client(response(5), now);
        router.from_agent(request(5, "fs/read_text_file"), now);
        assert_eq!(
            router.from_client(response(5), now),
            [
                to_instance(0, Port::Client, &response(5)),
                Output::ToAgent(response(5))
            ]
        );
    }

    #[test]
    fn arbitration_forgets_the_oldest_unanswered_questions() {
        let mut router = router(&[Level::Act]);
        let now = Instant::now();
        for id in 0..=MAX_CONTESTS {
            router.from_agent(permission(id), now);
        }
        assert!(
            router
                .from_instance(0, Port::Agent, response(0), now)
                .is_empty()
        );
        let recent = router.from_instance(0, Port::Agent, response(MAX_CONTESTS), now);
        assert!(recent.contains(&Output::ToAgent(response(MAX_CONTESTS))));
    }

    #[test]
    fn an_elicitation_about_an_act_request_goes_to_its_author() {
        let mut router = router(&[Level::Act]);
        let now = Instant::now();
        let sent =
            single_to_agent(&router.from_instance(0, Port::Agent, request(1, "session/new"), now));
        let elicitation = json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "elicitation/create",
            "params": { "requestId": sent["id"], "mode": "url", "url": "https://example.com" },
        });
        let outputs = router.from_agent(elicitation.to_string(), now);
        let [
            Output::ToInstance {
                index: 0,
                port: Port::Agent,
                line,
            },
        ] = outputs.as_slice()
        else {
            panic!("unexpected outputs {outputs:?}");
        };
        assert_eq!(parse(line)["params"]["requestId"], json!(1));
        assert_eq!(
            router.from_instance(0, Port::Agent, response(20), now),
            [Output::ToAgent(response(20))]
        );
    }

    #[test]
    fn a_question_about_a_failed_extensions_request_gets_an_error() {
        let mut router = router(&[Level::Act]);
        let now = Instant::now();
        let sent =
            single_to_agent(&router.from_instance(0, Port::Agent, request(1, "session/new"), now));
        let elicitation = json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "elicitation/create",
            "params": { "requestId": sent["id"], "mode": "url", "url": "https://example.com" },
        });
        router.from_agent(elicitation.to_string(), now);
        let error = error_response(&json!(21), "extension0").line;
        assert_eq!(router.fail(0, now), [Output::ToAgent(error)]);
    }

    #[test]
    fn v1_session_cancel_from_act_cancels_pending_permissions() {
        let mut router = router(&[Level::Act]);
        let now = Instant::now();
        router.from_client(request(0, "initialize"), now);
        router.from_agent(
            json!({ "jsonrpc": "2.0", "id": 0, "result": { "protocolVersion": 1 } }).to_string(),
            now,
        );
        router.from_agent(permission(30), now);
        let session_cancel = notification("session/cancel", json!({ "sessionId": "s" }));
        let cancelled = json!({
            "jsonrpc": "2.0",
            "id": 30,
            "result": { "outcome": { "outcome": "cancelled" } },
        });
        assert_eq!(
            router.from_instance(0, Port::Agent, session_cancel.clone(), now),
            [
                Output::ToAgent(session_cancel),
                to_instance(0, Port::Agent, &cancel(30)),
                Output::ToClient(cancel(30)),
                to_instance(0, Port::Client, &cancelled.to_string()),
                Output::ToAgent(cancelled.to_string()),
            ]
        );
    }

    #[test]
    fn a_failed_act_instance_is_no_longer_a_candidate() {
        let mut router = router(&[Level::Act]);
        let now = Instant::now();
        router.from_agent(permission(1), now);
        assert!(router.fail(0, now).is_empty());
        assert_eq!(
            router.from_client(response(1), now),
            [Output::ToAgent(response(1))]
        );
    }
}

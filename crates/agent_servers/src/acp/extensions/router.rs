//! The client side of the ACP extensions contract for one connection, independent of processes
//! and streams: lines come in through the `from_*` methods, and what must be written comes back
//! as [`Output`]s, in order. Supports `read` (tap) and `intercept` (inline) extensions.

use collections::HashMap;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Level {
    Read,
    Intercept,
}

impl Level {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Level::Read => "read",
            Level::Intercept => "intercept",
        }
    }
}

/// An instance's port: the client port (its standard I/O) or its agent port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Port {
    Client,
    Agent,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Output {
    ToClient(String),
    ToAgent(String),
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

pub(crate) struct Router {
    instances: Vec<Instance>,
    /// Indices of the intercepting instances, client side first.
    inline: Vec<usize>,
    /// Extensions bypassed so far, in order, including those that never started.
    bypassed: Vec<String>,
    /// How many of them each session was told about, by session id.
    told: HashMap<String, usize>,
}

enum Kind {
    Request(Value),
    Response(Value),
    Other,
}

/// Requests and responses carry an id; anything else, valid or not, goes through untracked.
fn kind(line: &str) -> Kind {
    let Ok(Value::Object(message)) = serde_json::from_str::<Value>(line) else {
        return Kind::Other;
    };
    match (message.get("id"), message.contains_key("method")) {
        (Some(id), true) if !id.is_null() => Kind::Request(id.clone()),
        (Some(id), false) => Kind::Response(id.clone()),
        _ => Kind::Other,
    }
}

/// The session of a `session/prompt` request.
fn prompted_session(line: &str) -> Option<Value> {
    let Ok(Value::Object(mut message)) = serde_json::from_str::<Value>(line) else {
        return None;
    };
    if message.get("method")?.as_str()? != "session/prompt" {
        return None;
    }
    match message.remove("params")? {
        Value::Object(mut params) => params.remove("sessionId"),
        _ => None,
    }
}

fn error_response(id: &Value, extension: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": -32603, "message": format!("ACP extension {extension} failed") },
    })
    .to_string()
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
        let inline = instances
            .iter()
            .enumerate()
            .filter(|(_, instance)| instance.level == Level::Intercept)
            .map(|(index, _)| index)
            .collect();
        Self {
            instances,
            inline,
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
        if let Some(session_id) = prompted_session(&line) {
            self.tell_bypassed(session_id, &mut out);
        }
        self.toward_agent(line, 0, now, &mut out);
        out
    }

    /// A line from the agent edge, toward the client.
    pub(crate) fn from_agent(&mut self, line: String, now: Instant) -> Vec<Output> {
        let mut out = Vec::new();
        self.toward_client(line, self.inline.len(), now, &mut out);
        out
    }

    /// A line an instance emitted on one of its ports. The output of `read` instances is discarded.
    pub(crate) fn from_instance(
        &mut self,
        index: usize,
        port: Port,
        line: String,
        now: Instant,
    ) -> Vec<Output> {
        let mut out = Vec::new();
        let Some(instance) = self.instances.get_mut(index) else {
            return out;
        };
        if !instance.alive || instance.level == Level::Read {
            return out;
        }
        // A request leaves `held` once answered, or forwarded under the same id: its response
        // then comes from further down the chain, even if this instance fails meanwhile.
        let (answered, forwarded) = match port {
            Port::Client => (Port::Client, Port::Agent),
            Port::Agent => (Port::Agent, Port::Client),
        };
        match kind(&line) {
            Kind::Response(id) => {
                instance.held(answered).remove(&id.to_string());
            }
            Kind::Request(id) => {
                instance.held(forwarded).remove(&id.to_string());
            }
            Kind::Other => {}
        }
        // Any output restarts the clock while the instance still holds requests.
        let holding = instance.held.iter().any(|held| !held.is_empty());
        instance.waiting_since = holding.then_some(now);
        let Some(position) = self.position(index) else {
            return out;
        };
        match port {
            Port::Client => self.toward_client(line, position, now, &mut out),
            Port::Agent => self.toward_agent(line, position + 1, now, &mut out),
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

    /// An instance exited, stalled or fell behind: it is bypassed, and the requests it held are
    /// answered with an error so that each still gets its response.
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
        let toward_agent = std::mem::take(instance.held(Port::Client));
        let toward_client = std::mem::take(instance.held(Port::Agent));
        self.bypassed.push(id.clone());
        let Some(position) = self.position(index) else {
            return out;
        };
        // Requests from the client side are answered toward the client, and vice versa.
        for request_id in toward_agent.values() {
            self.toward_client(error_response(request_id, &id), position, now, &mut out);
        }
        for request_id in toward_client.values() {
            self.toward_agent(error_response(request_id, &id), position + 1, now, &mut out);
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

    /// Into the chain toward the agent, from the `from`-th intercepting instance on.
    fn toward_agent(&mut self, line: String, from: usize, now: Instant, out: &mut Vec<Output>) {
        match self.next_alive(from..self.inline.len()) {
            Some(index) => {
                self.hold(index, Port::Client, &line, now);
                out.push(Output::ToInstance {
                    index,
                    port: Port::Client,
                    line,
                });
            }
            None => {
                self.copy(Port::Client, &line, out);
                out.push(Output::ToAgent(line));
            }
        }
    }

    /// Into the chain toward the client, from the instance before the `before`-th intercepting
    /// one, backward.
    fn toward_client(&mut self, line: String, before: usize, now: Instant, out: &mut Vec<Output>) {
        match self.next_alive((0..before.min(self.inline.len())).rev()) {
            Some(index) => {
                self.hold(index, Port::Agent, &line, now);
                out.push(Output::ToInstance {
                    index,
                    port: Port::Agent,
                    line,
                });
            }
            None => {
                self.copy(Port::Agent, &line, out);
                out.push(Output::ToClient(line));
            }
        }
    }

    fn hold(&mut self, index: usize, port: Port, line: &str, now: Instant) {
        let Kind::Request(id) = kind(line) else {
            return;
        };
        if let Some(instance) = self.instances.get_mut(index) {
            instance.held(port).insert(id.to_string(), id);
            instance.waiting_since.get_or_insert(now);
        }
    }

    /// Tap copies, as delivered: toward the agent on the client port, toward the client on
    /// the agent port.
    fn copy(&self, port: Port, line: &str, out: &mut Vec<Output>) {
        for (index, instance) in self.instances.iter().enumerate() {
            if instance.alive && instance.level == Level::Read {
                out.push(Output::ToInstance {
                    index,
                    port,
                    line: line.to_string(),
                });
            }
        }
    }

    fn tell_bypassed(&mut self, session_id: Value, out: &mut Vec<Output>) {
        let told = self.told.entry(session_id.to_string()).or_default();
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

    fn request(id: u64) -> String {
        json!({ "jsonrpc": "2.0", "id": id, "method": "session/new", "params": {} }).to_string()
    }

    fn response(id: u64) -> String {
        json!({ "jsonrpc": "2.0", "id": id, "result": {} }).to_string()
    }

    fn prompt(id: u64, session: &str) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": { "sessionId": session, "prompt": [] },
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

    fn router(levels: &[Level]) -> Router {
        Router::new(
            levels
                .iter()
                .enumerate()
                .map(|(index, &level)| (format!("extension{index}"), level, TIMEOUT))
                .collect(),
        )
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
            router.from_client(request(1), now),
            [Output::ToAgent(request(1))]
        );
        assert_eq!(
            router.from_agent(response(1), now),
            [Output::ToClient(response(1))]
        );
    }

    #[test]
    fn taps_get_copies_and_their_output_is_discarded() {
        let mut router = router(&[Level::Read, Level::Read]);
        let now = Instant::now();
        assert_eq!(
            router.from_client(request(1), now),
            [
                to_instance(0, Port::Client, &request(1)),
                to_instance(1, Port::Client, &request(1)),
                Output::ToAgent(request(1))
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
                .from_instance(0, Port::Agent, request(9), now)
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
            router.from_client(request(1), now),
            [to_instance(0, Port::Client, &request(1))]
        );
        let altered = json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "altered": true } }).to_string();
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
        router.from_client(request(1), now);
        router.from_instance(0, Port::Agent, request(1), now);
        // The second instance holds request 1 and fails: the error goes back through the first.
        let error = error_response(&json!(1), "extension1");
        assert_eq!(router.fail(1, now), [to_instance(0, Port::Agent, &error)]);
        assert!(!router.is_alive(1));
        // The first instance had forwarded it: it holds nothing, and later messages skip the second.
        assert_eq!(
            router.fail(0, now),
            Vec::<Output>::new(),
            "nothing held by the first"
        );
        assert_eq!(
            router.from_client(request(2), now),
            [Output::ToAgent(request(2))]
        );
    }

    #[test]
    fn an_interceptor_holding_a_request_without_output_stalls() {
        let mut router = router(&[Level::Intercept]);
        let start = Instant::now();
        router.from_client(request(1), start);
        assert!(router.stalled(start + TIMEOUT / 2).is_empty());
        // Any output restarts the clock.
        router.from_instance(
            0,
            Port::Client,
            json!({ "jsonrpc": "2.0", "method": "session/update", "params": {} }).to_string(),
            start + TIMEOUT / 2,
        );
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
        assert_eq!(told(router.from_client(request(5), now)), None);
    }
}

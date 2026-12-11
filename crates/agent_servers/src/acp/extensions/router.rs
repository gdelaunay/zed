//! The client side of the ACP extensions contract for one connection, independent of processes
//! and streams: lines come in through the `from_*` methods, and what must be written comes back
//! as [`Output`]s, in order. Supports `read` (tap) extensions.

use collections::HashMap;
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Level {
    Read,
}

impl Level {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Level::Read => "read",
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
    alive: bool,
}

pub(crate) struct Router {
    instances: Vec<Instance>,
    /// Extensions bypassed so far, in order, including those that never started.
    bypassed: Vec<String>,
    /// How many of them each session was told about, by session id.
    told: HashMap<String, usize>,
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

impl Router {
    /// `instances`: id and level of each running instance.
    pub(crate) fn new(instances: Vec<(String, Level)>) -> Self {
        Self {
            instances: instances
                .into_iter()
                .map(|(id, Level::Read)| Instance { id, alive: true })
                .collect(),
            bypassed: Vec::new(),
            told: HashMap::default(),
        }
    }

    /// An extension that never started, which the user is told about like a bypassed one.
    pub(crate) fn not_started(&mut self, id: String) {
        self.bypassed.push(id);
    }

    /// A line from the client edge, toward the agent.
    pub(crate) fn from_client(&mut self, line: String) -> Vec<Output> {
        let mut out = Vec::new();
        if let Some(session_id) = prompted_session(&line) {
            self.tell_bypassed(session_id, &mut out);
        }
        self.copy(Port::Client, &line, &mut out);
        out.push(Output::ToAgent(line));
        out
    }

    /// A line from the agent edge, toward the client.
    pub(crate) fn from_agent(&mut self, line: String) -> Vec<Output> {
        let mut out = Vec::new();
        self.copy(Port::Agent, &line, &mut out);
        out.push(Output::ToClient(line));
        out
    }

    /// An instance exited or fell behind: it is bypassed.
    pub(crate) fn fail(&mut self, index: usize) {
        let Some(instance) = self.instances.get_mut(index) else {
            return;
        };
        if instance.alive {
            instance.alive = false;
            self.bypassed.push(instance.id.clone());
        }
    }

    pub(crate) fn is_alive(&self, index: usize) -> bool {
        self.instances
            .get(index)
            .is_some_and(|instance| instance.alive)
    }

    /// Tap copies, as delivered: toward the agent on the client port, toward the client on
    /// the agent port.
    fn copy(&self, port: Port, line: &str, out: &mut Vec<Output>) {
        for (index, instance) in self.instances.iter().enumerate() {
            if instance.alive {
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
    use serde_json::json;

    fn request(id: u64) -> String {
        json!({ "jsonrpc": "2.0", "id": id, "method": "session/new", "params": {} }).to_string()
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

    fn router(count: usize) -> Router {
        Router::new(
            (0..count)
                .map(|index| (format!("extension{index}"), Level::Read))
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
        let mut router = router(0);
        assert_eq!(
            router.from_client(request(1)),
            vec![Output::ToAgent(request(1))]
        );
        assert_eq!(
            router.from_agent("x".into()),
            vec![Output::ToClient("x".into())]
        );
    }

    #[test]
    fn taps_get_copies_on_the_port_of_each_direction() {
        let mut router = router(2);
        let copy = |index, port| Output::ToInstance {
            index,
            port,
            line: request(1),
        };
        assert_eq!(
            router.from_client(request(1)),
            vec![
                copy(0, Port::Client),
                copy(1, Port::Client),
                Output::ToAgent(request(1)),
            ]
        );
        assert_eq!(
            router.from_agent(request(1)),
            vec![
                copy(0, Port::Agent),
                copy(1, Port::Agent),
                Output::ToClient(request(1)),
            ]
        );
    }

    #[test]
    fn a_failed_tap_gets_no_more_copies() {
        let mut router = router(2);
        router.fail(0);
        assert!(!router.is_alive(0));
        assert_eq!(
            router.from_agent("x".into()),
            vec![
                Output::ToInstance {
                    index: 1,
                    port: Port::Agent,
                    line: "x".into(),
                },
                Output::ToClient("x".into()),
            ]
        );
    }

    #[test]
    fn each_session_is_told_once_about_bypassed_extensions() {
        let mut router = router(2);
        router.not_started("missing".into());
        assert_eq!(
            told(router.from_client(prompt(1, "s"))),
            Some((json!("s"), vec!["missing".to_string()]))
        );
        assert_eq!(told(router.from_client(prompt(2, "s"))), None);
        router.fail(1);
        router.fail(1);
        assert_eq!(
            told(router.from_client(prompt(3, "s"))),
            Some((json!("s"), vec!["extension1".to_string()]))
        );
        assert_eq!(
            told(router.from_client(prompt(4, "other"))),
            Some((
                json!("other"),
                vec!["missing".to_string(), "extension1".to_string()]
            ))
        );
        assert_eq!(told(router.from_client(request(5))), None);
    }
}

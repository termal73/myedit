//! The user's AI connection: which provider, endpoint and model. Stored in
//! settings.json (never the key: that goes to [`crate::keystore`]).

use std::sync::mpsc::channel;
use std::time::Duration;

use serde_json::{json, Value};

use crate::anthropic::{self, Anthropic};
use crate::chat::{ModelInfo, Provider};
use crate::openai::OpenAi;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderKind {
    /// Claude through the Anthropic API.
    Anthropic,
    /// Any OpenAI-compatible endpoint (OpenAI, OpenRouter, others).
    OpenAi,
    /// A server on this computer (Ollama, llama.cpp server, LM Studio).
    Local,
}

impl ProviderKind {
    pub const ALL: [ProviderKind; 3] = [
        ProviderKind::Anthropic,
        ProviderKind::OpenAi,
        ProviderKind::Local,
    ];

    pub fn id(self) -> &'static str {
        match self {
            ProviderKind::Anthropic => "anthropic",
            ProviderKind::OpenAi => "openai",
            ProviderKind::Local => "local",
        }
    }

    pub fn from_id(s: &str) -> Option<ProviderKind> {
        ProviderKind::ALL.into_iter().find(|k| k.id() == s)
    }

    pub fn title(self) -> &'static str {
        match self {
            ProviderKind::Anthropic => "Claude (Anthropic)",
            ProviderKind::OpenAi => "Compatible con OpenAI",
            ProviderKind::Local => "Servidor local",
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            ProviderKind::Anthropic => "Los modelos Claude con tu clave de API de Anthropic.",
            ProviderKind::OpenAi => "OpenAI, OpenRouter o cualquier servicio con la misma API.",
            ProviderKind::Local => {
                "Ollama, llama.cpp o LM Studio en este equipo: nada sale de tu ordenador."
            }
        }
    }

    /// Name of the stored secret of this provider.
    pub fn secret_name(self) -> &'static str {
        self.id()
    }

    pub fn needs_key(self) -> bool {
        self != ProviderKind::Local
    }
}

/// OpenAI-compatible presets (label, base URL).
pub const OPENAI_PRESETS: [(&str, &str); 3] = [
    ("OpenAI", "https://api.openai.com/v1"),
    ("OpenRouter", "https://openrouter.ai/api/v1"),
    ("Otro servicio (URL propia)", ""),
];

/// Local servers probed by "Buscar servidores" (name, default port).
pub const LOCAL_SERVERS: [(&str, u16); 3] = [
    ("Ollama", 11434),
    ("LM Studio", 1234),
    ("llama.cpp server", 8080),
];

/// Claude models offered before the connection is tested (id, label).
pub const CLAUDE_MODELS: [(&str, &str); 3] = [
    ("claude-sonnet-5-5", "Claude Sonnet 5.5 (equilibrado)"),
    ("claude-opus-5-5", "Claude Opus 5.5 (más capaz)"),
    ("claude-haiku-5-5", "Claude Haiku 5.5 (más rápido)"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connection {
    pub kind: ProviderKind,
    /// Empty: the provider's default (Anthropic).
    pub base_url: String,
    pub model: String,
}

impl Connection {
    pub fn anthropic(model: &str) -> Connection {
        Connection {
            kind: ProviderKind::Anthropic,
            base_url: String::new(),
            model: model.to_string(),
        }
    }

    /// The endpoint actually used (`anthropic_base` overrides the default
    /// Anthropic URL, for tests).
    pub fn endpoint(&self, anthropic_base: &str) -> String {
        if self.base_url.trim().is_empty() && self.kind == ProviderKind::Anthropic {
            anthropic_base.to_string()
        } else {
            self.base_url.trim().to_string()
        }
    }

    pub fn provider(&self, anthropic_base: &str, key: Option<String>) -> Box<dyn Provider> {
        provider_for(self.kind, &self.endpoint(anthropic_base), key)
    }

    /// "Claude Sonnet 5.5 · Anthropic", "llama3.1 · Ollama (local)".
    pub fn label(&self) -> String {
        let model = CLAUDE_MODELS
            .iter()
            .find(|m| m.0 == self.model)
            .map_or(self.model.as_str(), |m| {
                m.1.split(" (").next().unwrap_or(m.1)
            });
        let where_ = match self.kind {
            ProviderKind::Anthropic => "Anthropic".to_string(),
            ProviderKind::OpenAi => OPENAI_PRESETS
                .iter()
                .find(|p| !p.1.is_empty() && self.base_url.starts_with(p.1))
                .map_or_else(|| host_of(&self.base_url), |p| p.0.to_string()),
            ProviderKind::Local => {
                let port = port_of(&self.base_url);
                LOCAL_SERVERS
                    .iter()
                    .find(|s| Some(s.1) == port)
                    .map_or("servidor local".to_string(), |s| format!("{} (local)", s.0))
            }
        };
        format!("{model} · {where_}")
    }

    pub fn to_json(&self) -> Value {
        json!({"kind": self.kind.id(), "base_url": self.base_url, "model": self.model})
    }

    pub fn from_json(v: &Value) -> Option<Connection> {
        Some(Connection {
            kind: ProviderKind::from_id(v["kind"].as_str()?)?,
            base_url: v["base_url"].as_str().unwrap_or("").to_string(),
            model: v["model"].as_str().filter(|m| !m.is_empty())?.to_string(),
        })
    }
}

pub fn provider_for(kind: ProviderKind, base_url: &str, key: Option<String>) -> Box<dyn Provider> {
    let key = key.unwrap_or_default();
    match kind {
        ProviderKind::Anthropic => Box::new(Anthropic {
            base_url: if base_url.is_empty() {
                anthropic::DEFAULT_BASE_URL.to_string()
            } else {
                base_url.to_string()
            },
            api_key: key,
        }),
        ProviderKind::OpenAi | ProviderKind::Local => Box::new(OpenAi {
            base_url: base_url.to_string(),
            api_key: key,
        }),
    }
}

fn host_of(url: &str) -> String {
    let rest = url.split("://").nth(1).unwrap_or(url);
    rest.split(['/', ':']).next().unwrap_or(rest).to_string()
}

fn port_of(url: &str) -> Option<u16> {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let host = rest.split('/').next()?;
    host.rsplit_once(':')?.1.parse().ok()
}

/// A local server that answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalServer {
    pub name: String,
    pub base_url: String,
    pub models: Vec<ModelInfo>,
}

/// Base URL of a local server on `port`.
pub fn local_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/v1")
}

/// Probes `candidates` (name, base URL) in parallel and returns those that
/// list their models. Only ever called on localhost URLs.
pub fn detect_local(candidates: &[(String, String)], timeout: Duration) -> Vec<LocalServer> {
    let (tx, rx) = channel();
    for (i, (name, url)) in candidates.iter().enumerate() {
        let (tx, name, url) = (tx.clone(), name.clone(), url.clone());
        std::thread::spawn(move || {
            let r = probe(&url, timeout).map(|models| LocalServer {
                name,
                base_url: url,
                models,
            });
            let _ = tx.send((i, r));
        });
    }
    drop(tx);
    let mut found: Vec<(usize, LocalServer)> = rx
        .iter()
        .filter_map(|(i, r)| r.ok().map(|s| (i, s)))
        .collect();
    found.sort_by_key(|f| f.0);
    found.into_iter().map(|f| f.1).collect()
}

fn probe(base: &str, timeout: Duration) -> Result<Vec<ModelInfo>, ()> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(timeout)
        .timeout(timeout * 4)
        .build();
    let v: Value = agent
        .get(&format!("{}/models", base.trim_end_matches('/')))
        .call()
        .map_err(|_| ())?
        .into_string()
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .ok_or("json")
        .map_err(|_| ())?;
    let data = v["data"].as_array().ok_or(())?;
    Ok(data
        .iter()
        .filter_map(|m| {
            let id = m["id"].as_str()?.to_string();
            Some(ModelInfo {
                label: id.clone(),
                id,
            })
        })
        .collect())
}

/// Default candidates of [`detect_local`].
pub fn default_local_candidates() -> Vec<(String, String)> {
    LOCAL_SERVERS
        .iter()
        .map(|(n, p)| (n.to_string(), local_url(*p)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testserver::MockServer;

    #[test]
    fn json_round_trip_and_labels() {
        let c = Connection {
            kind: ProviderKind::Local,
            base_url: local_url(11434),
            model: "llama3.1".into(),
        };
        assert_eq!(Connection::from_json(&c.to_json()), Some(c.clone()));
        assert_eq!(c.label(), "llama3.1 · Ollama (local)");
        assert_eq!(
            Connection::anthropic("claude-opus-5-5").label(),
            "Claude Opus 5.5 · Anthropic"
        );
        let o = Connection {
            kind: ProviderKind::OpenAi,
            base_url: "https://openrouter.ai/api/v1".into(),
            model: "x/y".into(),
        };
        assert_eq!(o.label(), "x/y · OpenRouter");
        let o2 = Connection {
            base_url: "https://llm.example.com:8443/v1".into(),
            ..o
        };
        assert_eq!(o2.label(), "x/y · llm.example.com");
        assert!(Connection::from_json(&json!({"kind": "x", "model": "m"})).is_none());
        assert!(Connection::from_json(&json!({"kind": "openai", "model": ""})).is_none());
        assert_eq!(
            Connection::anthropic("m").endpoint("http://mock"),
            "http://mock"
        );
    }

    #[test]
    fn detects_only_servers_that_answer() {
        let srv = MockServer::start(vec![(
            200,
            "application/json".into(),
            r#"{"object":"list","data":[{"id":"qwen3"}]}"#.into(),
        )]);
        // A closed port: bind and drop to get one that refuses.
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let found = detect_local(
            &[
                ("Muerto".into(), local_url(dead)),
                ("Simulado".into(), format!("{}/v1", srv.url)),
            ],
            Duration::from_millis(500),
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "Simulado");
        assert_eq!(found[0].models[0].id, "qwen3");
    }
}

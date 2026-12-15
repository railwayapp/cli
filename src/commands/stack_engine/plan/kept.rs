//! What a workspace keeps between plans in `S/state.json`: the host port each published port got, and each secret
//! generated for it. A plan asks for them ([`Kept::host_port`], [`Kept::secret`]); afterwards the ports something
//! else now holds are moved ([`Kept::settle_ports`]) and the plan is made again.

use indexmap::IndexMap;
use std::collections::HashSet;

use rand::RngCore;
use serde_json::{Map, Value, json};

use super::ROUTER_KEY;
use super::snapshot::{ALPHANUMERIC, ROUTER_PORTS};

#[derive(Debug, Default)]
pub struct Kept {
    /// Port name (`router`, `<key>:<internal port>`) -> its host port.
    pub ports: Map<String, Value>,
    /// Secret key (`<service>.<variable>`) -> its value.
    pub secrets: Map<String, Value>,
    /// Port name -> the service key that asked for it, in this plan.
    requested: IndexMap<String, String>,
    /// Service keys with a running container: a port they hold stays theirs.
    running: HashSet<String>,
}

impl Kept {
    /// The ports and secrets of a `state.json` object.
    pub fn of(state: &Map<String, Value>, running: HashSet<String>) -> Self {
        let field = |key: &str| {
            state
                .get(key)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default()
        };
        Self {
            ports: field("ports"),
            secrets: field("secrets"),
            requested: IndexMap::new(),
            running,
        }
    }

    pub fn port(&self, name: &str) -> Option<u16> {
        self.ports
            .get(name)
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
    }

    /// Whether a port can stay `name`'s: it is free, or the running service that holds it is `holder`.
    fn usable(&self, name: &str, port: u16, holder: &str, free: &dyn Fn(u16) -> bool) -> bool {
        (self.port(name) == Some(port) && self.running.contains(holder)) || free(port)
    }

    /// The router's port, kept while it is usable, else the first free of [`ROUTER_PORTS`], then 28081 up.
    pub fn router_port(&mut self, free: &dyn Fn(u16) -> bool) -> Result<u16, String> {
        if let Some(port) = self.port("router").filter(|p| *p > 0)
            && self.usable("router", port, ROUTER_KEY, free)
        {
            return Ok(port);
        }
        let port = ROUTER_PORTS
            .into_iter()
            .chain(28081..28481)
            .find(|p| free(*p))
            .ok_or_else(|| {
                format!(
                    "None of the ports {} or 28081-28480 is free for the local router.",
                    ROUTER_PORTS.map(|p| p.to_string()).join(", ")
                )
            })?;
        self.ports.insert("router".into(), json!(port));
        Ok(port)
    }

    /// A TCP proxy's host port: the one it had, else the port developers expect (5432 for Postgres).
    pub fn host_port(&mut self, key: &str, internal: u16) -> u16 {
        let name = format!("{key}:{internal}");
        self.requested.insert(name.clone(), key.to_string());
        self.port(&name).unwrap_or_else(|| {
            self.ports.insert(name, json!(internal));
            internal
        })
    }

    /// A secret generated once per key, then the same at every plan: `length` characters of `alphabet` (of
    /// [`ALPHANUMERIC`] when the generator names no character).
    pub fn secret(&mut self, key: &str, length: usize, alphabet: &str) -> String {
        if let Some(existing) = self
            .secrets
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return existing.to_string();
        }
        let mut units: Vec<u16> = alphabet.encode_utf16().collect();
        if units.is_empty() {
            units = ALPHANUMERIC.encode_utf16().collect();
        }
        let mut bytes = vec![0u8; length];
        rand::thread_rng().fill_bytes(&mut bytes);
        let picked: Vec<u16> = bytes
            .iter()
            .filter_map(|b| units.get(usize::from(*b) % units.len()).copied())
            .collect();
        let value = String::from_utf16_lossy(&picked);
        self.secrets.insert(key.into(), json!(value));
        value
    }

    /// Moves every port this plan asked for that something else now holds (or another name took): `+10000` below
    /// 10000, else the next one up. True when one moved (the plan is made again).
    pub fn settle_ports(&mut self, free: &dyn Fn(u16) -> bool) -> bool {
        let mut moved = false;
        for (name, holder) in self.requested.clone() {
            let Some(mut port) = self.port(&name) else {
                continue;
            };
            loop {
                let taken = self.ports.iter().any(|(other, value)| {
                    *other != name && value.as_u64() == Some(u64::from(port))
                });
                if self.usable(&name, port, &holder, free) && !taken {
                    break;
                }
                port = if port < 10000 {
                    port + 10000
                } else {
                    port.saturating_add(1)
                };
                self.ports.insert(name.clone(), json!(port));
                moved = true;
                if port == u16::MAX {
                    break;
                }
            }
        }
        moved
    }

    /// Puts the ports and secrets back into a `state.json` object, over what it holds.
    pub fn write_into(&self, state: &mut Map<String, Value>) {
        let mut merge = |key: &str, mine: &Map<String, Value>| {
            if mine.is_empty() && !state.contains_key(key) {
                return;
            }
            let mut all = state
                .get(key)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            all.extend(mine.clone());
            state.insert(key.into(), Value::Object(all));
        };
        merge("secrets", &self.secrets);
        merge("ports", &self.ports);
    }
}

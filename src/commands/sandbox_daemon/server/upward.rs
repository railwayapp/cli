//! Requests sent UP the held stream to the attached client: `/attach`, `/up`, `/up/reply`.
//!
//! A relay keeps one `POST /attach` open for as long as it lives: that is what "a client is
//! attached" means. A request goes up as ONE line, `{ "up": "<id>", "route": "…", "body": … }`,
//! and its answer comes back through `/up/reply` as `{ "up": "<id>", "status": <n>, "reply": … }`.
//!
//! - nobody attached: the caller is told so at once (503, `noClient`);
//! - the stream it went up on ends before the answer: it is sent again, under the same id, on
//!   another attached stream or the next one to attach; if none comes within `stream`, 502;
//! - a client that answers 501 has nobody serving: the next attached client is asked, and if
//!   there is none the answer is "no client attached".
//!
//! Telling the session: with work in hand and no counted session running, each
//! open stream is asked, at most every 30 s, to start the session: one line `{ "up": "<id>", "route": "/session",
//! "body": { "session": false, "work": [...] } }`. Its answers are counted for `/state.sessionAsks`. The lifecycle
//! (lifecycle.rs) asks every 5 s with the session's state and the work in hand.

use crate::commands::sandbox_daemon::base::lock::LockAnyway;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::{base::reply::Reply, http::safe_key};

/// `UP_WAIT_MS`: how long a request sent up waits for its answer, and for a stream to carry it.
pub const ANSWER_MS: u64 = 120_000;
pub const STREAM_MS: u64 = 15_000;

/// A status and a reply, as the client gave them (or as said here).
pub type Answer = (u16, Value);

fn no_client() -> Answer {
    (
        503,
        json!({ "noClient": true, "error": "no client attached" }),
    )
}

fn gone() -> Answer {
    (
        502,
        json!({ "gone": true, "error": "the client on your machine went away before it answered; whether the request was carried out is not known" }),
    )
}

fn timed_out(wait: Duration) -> Answer {
    let secs = (wait.as_millis() as f64 / 1000.0).round() as u64;
    (
        504,
        json!({ "timedOut": true, "error": format!("the client on your machine has not answered in {secs} s; whether the request was carried out is not known") }),
    )
}

struct Client {
    id: u64,
    tx: mpsc::UnboundedSender<String>,
}

struct Pending {
    line: String,
    on: Option<u64>,
    declined: HashSet<u64>,
    settle: Option<oneshot::Sender<Answer>>,
    orphaned: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Default)]
struct Inner {
    clients: Vec<Client>,
    next: u64,
    ups: HashMap<String, Pending>,
    /// `tellSession`'s: when it last asked, under which id, and what it counted.
    session_asked_at: i64,
    session_ask_id: String,
    session_asks: SessionAsks,
}

/// `sessionAsks`: how many times the client was asked to start the session, and what the answers were.
#[derive(Default, Clone)]
struct SessionAsks {
    asked: u64,
    last_at: Option<String>,
    clients: Option<usize>,
    answers: Option<Vec<u16>>,
}

/// `SESSION_ASK_EVERY_MS`.
pub const SESSION_ASK_EVERY_MS: i64 = 30_000;
/// `SESSION_CHECK_MS`: how often the lifecycle asks `tell_session`.
pub const SESSION_CHECK_MS: u64 = 5_000;
/// How many answers to the session ask `/state.sessionAsks.answers` keeps (the newest).
pub const SESSION_ANSWERS_KEPT: usize = 20;
/// `SESSION_ROUTE`.
pub const SESSION_ROUTE: &str = "/session";

/// The attached clients and the requests sent up to them.
pub struct Upward {
    inner: Mutex<Inner>,
    answer: Duration,
    stream: Duration,
}

impl Default for Upward {
    fn default() -> Self {
        Self::with_wait(
            Duration::from_millis(ANSWER_MS),
            Duration::from_millis(STREAM_MS),
        )
    }
}

/// One attached relay: the lines to write up its stream. Dropped (its connection closed), the
/// client is gone and what it carried unanswered is sent again.
pub struct Attached {
    id: u64,
    hub: Arc<Upward>,
    pub rx: mpsc::UnboundedReceiver<String>,
}

impl Drop for Attached {
    fn drop(&mut self) {
        self.hub.detach(self.id);
    }
}

impl Upward {
    /// The waits for an answer and for a stream (tests shorten them).
    pub fn with_wait(answer: Duration, stream: Duration) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            answer,
            stream,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock_anyway()
    }

    /// How many relays hold a stream (`/state` `clients`).
    pub fn clients(&self) -> u32 {
        self.lock().clients.len() as u32
    }

    /// A relay is here. Requests whose stream went away are asked again on this one.
    pub fn attach(self: &Arc<Self>) -> Attached {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut inner = self.lock();
        inner.next += 1;
        let id = inner.next;
        inner.clients.push(Client { id, tx });
        let waiting: Vec<String> = inner
            .ups
            .iter()
            .filter(|(_, entry)| entry.on.is_none())
            .map(|(key, _)| key.clone())
            .collect();
        for key in waiting {
            self.send_up(&mut inner, &key);
        }
        drop(inner);
        Attached {
            id,
            hub: self.clone(),
            rx,
        }
    }

    fn detach(self: &Arc<Self>, id: u64) {
        let mut inner = self.lock();
        let Some(at) = inner.clients.iter().position(|c| c.id == id) else {
            return;
        };
        inner.clients.remove(at);
        let carried: Vec<String> = inner
            .ups
            .iter()
            .filter(|(_, entry)| entry.on == Some(id))
            .map(|(key, _)| key.clone())
            .collect();
        for key in carried {
            if let Some(entry) = inner.ups.get_mut(&key) {
                entry.on = None;
            }
            self.send_up(&mut inner, &key);
        }
    }

    /// Writes a pending request to an attached client that has not declined it; with none,
    /// starts the wait for one.
    fn send_up(self: &Arc<Self>, inner: &mut Inner, key: &str) {
        let Inner { clients, ups, .. } = inner;
        let Some(entry) = ups.get_mut(key) else {
            return;
        };
        if let Some(timer) = entry.orphaned.take() {
            timer.abort();
        }
        if let Some(client) = clients.iter().find(|c| !entry.declined.contains(&c.id)) {
            entry.on = Some(client.id);
            // A client whose stream is gone is detached when its stream drops, and what it carried is sent again.
            let _ = client.tx.send(entry.line.clone());
            return;
        }
        // Everyone attached has said nobody is serving there: that is "no client", now.
        if !clients.is_empty() {
            Self::settle(inner, key, no_client());
            return;
        }
        let hub = self.clone();
        let wait = self.stream;
        let owned = key.to_string();
        entry.orphaned = Some(tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            Self::settle(&mut hub.lock(), &owned, gone());
        }));
    }

    fn settle(inner: &mut Inner, key: &str, answer: Answer) {
        let Some(mut entry) = inner.ups.remove(key) else {
            return;
        };
        if let Some(timer) = entry.orphaned.take() {
            timer.abort();
        }
        if let Some(settle) = entry.settle.take() {
            // A caller that stopped waiting (its own timeout) has nobody to hand the answer to.
            let _ = settle.send(answer);
        }
    }

    /// Sends one request up and waits for its answer: its status and reply, as they are.
    pub async fn up(
        self: &Arc<Self>,
        route: &str,
        body: Value,
        id: Option<&str>,
        timeout: Option<Duration>,
    ) -> Answer {
        let (tx, rx) = oneshot::channel();
        let key = {
            let mut inner = self.lock();
            if inner.clients.is_empty() {
                return no_client();
            }
            let key = id.and_then(safe_key).unwrap_or_else(random_id);
            let line = format!("{}\n", json!({ "up": key, "route": route, "body": body }));
            inner.ups.insert(
                key.clone(),
                Pending {
                    line,
                    on: None,
                    declined: HashSet::new(),
                    settle: Some(tx),
                    orphaned: None,
                },
            );
            self.send_up(&mut inner, &key);
            key
        };
        let wait = timeout.unwrap_or(self.answer);
        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(answer)) => answer,
            _ => {
                let answer = timed_out(wait);
                Self::settle(&mut self.lock(), &key, answer.clone());
                answer
            }
        }
    }

    /// `tellSession`: asks each open stream to start the counted session when there is work in hand and none runs, at
    /// most every 30 s. `running`: whether the session runs; `work`: the work in hand, asked only when it may matter.
    /// Returns whether it asked.
    pub fn tell_session(
        &self,
        now: i64,
        running: bool,
        work: impl FnOnce() -> Vec<String>,
    ) -> bool {
        {
            let inner = self.lock();
            if inner.clients.is_empty() || now - inner.session_asked_at < SESSION_ASK_EVERY_MS {
                return false;
            }
        }
        if running {
            return false;
        }
        let work = work();
        if work.is_empty() {
            return false;
        }
        let mut inner = self.lock();
        inner.session_asked_at = now;
        inner.session_ask_id = format!(
            "session-{}-{now}-{}",
            std::process::id(),
            inner.session_asks.asked + 1
        );
        inner.session_asks = SessionAsks {
            asked: inner.session_asks.asked + 1,
            last_at: Some(crate::commands::sandbox_daemon::base::clock::iso(now)),
            clients: Some(inner.clients.len()),
            answers: None,
        };
        let line = format!(
            "{}\n",
            json!({ "up": inner.session_ask_id, "route": SESSION_ROUTE, "body": { "session": false, "work": work } })
        );
        for client in &inner.clients {
            // As in `send_up`: a stream that is gone is detached on its own.
            let _ = client.tx.send(line.clone());
        }
        true
    }

    /// `/state.sessionAsks`, once the client has been asked.
    pub fn session_asks(&self) -> Option<Value> {
        let asks = self.lock().session_asks.clone();
        if asks.asked == 0 {
            return None;
        }
        let mut out = serde_json::Map::new();
        out.insert("asked".into(), json!(asks.asked));
        if let Some(at) = asks.last_at {
            out.insert("lastAt".into(), json!(at));
        }
        if let Some(clients) = asks.clients {
            out.insert("clients".into(), json!(clients));
        }
        if let Some(answers) = asks.answers {
            out.insert("answers".into(), json!(answers));
        }
        Some(Value::Object(out))
    }

    /// The client's answer to a request sent up. False when nothing here was waiting for it.
    pub fn up_reply(self: &Arc<Self>, key: &str, status: u16, reply: Value) -> bool {
        let mut inner = self.lock();
        if !key.is_empty() && key == inner.session_ask_id {
            inner
                .session_asks
                .answers
                .get_or_insert_with(Vec::new)
                .push(status);
            // Anyone may post a reply under the ask's id: only the newest are kept, so /state stays bounded.
            if let Some(answers) = inner.session_asks.answers.as_mut()
                && answers.len() > SESSION_ANSWERS_KEPT
            {
                answers.drain(..answers.len() - SESSION_ANSWERS_KEPT);
            }
            return true;
        }
        let Some(entry) = inner.ups.get_mut(key) else {
            return false;
        };
        if status == 501 {
            // Nobody serves on that stream: ask the next one.
            if let Some(on) = entry.on.take() {
                entry.declined.insert(on);
            }
            self.send_up(&mut inner, key);
            return true;
        }
        let status = if status == 0 { 502 } else { status };
        Self::settle(&mut inner, key, (status, reply));
        true
    }
}

/// `/up` `{ route, body, timeoutSec? }`: the client's answer, as it is. No lock state stops it.
pub async fn up_route(hub: &Arc<Upward>, body: &Value, id: Option<&str>) -> Reply {
    let route = match body.get("route") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    let asked = body.get("body").cloned().unwrap_or(Value::Null);
    let timeout = body
        .get("timeoutSec")
        .and_then(number)
        .filter(|secs| *secs > 0.0)
        .map(|secs| Duration::from_millis((secs * 1000.0) as u64));
    let (status, reply) = hub.up(&route, asked, id, timeout).await;
    Reply::new(status, reply)
}

/// `/up/reply` `{ up, status, reply }`: `{ taken }`.
pub fn up_reply_route(hub: &Arc<Upward>, body: &Value) -> Reply {
    let key = match body.get("up") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    let status = body
        .get("status")
        .and_then(number)
        .filter(|n| n.is_finite() && *n >= 0.0 && *n <= f64::from(u16::MAX))
        .map(|n| n as u16)
        .unwrap_or(0);
    let reply = body.get("reply").cloned().unwrap_or(Value::Null);
    let taken = !key.is_empty() && hub.up_reply(&key, status, reply);
    Reply::ok(json!({ "taken": taken }))
}

/// `randomUUID()`: a version 4 UUID from the process's random source.
fn random_id() -> String {
    let n = (rand::random::<u128>() & !(0xf << 76) & !(0x3 << 62)) | (0x4 << 76) | (0x2 << 62);
    let hex = format!("{n:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// JavaScript's `Number(x)` for what a JSON body can hold.
fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hub(answer_ms: u64, stream_ms: u64) -> Arc<Upward> {
        Arc::new(Upward::with_wait(
            Duration::from_millis(answer_ms),
            Duration::from_millis(stream_ms),
        ))
    }

    fn line(text: &str) -> Value {
        serde_json::from_str(text.trim_end()).unwrap()
    }

    #[tokio::test]
    async fn a_stream_that_ends_hands_its_request_to_the_next_one_to_attach() {
        let hub = hub(5000, 2000);
        let mut first = hub.attach();
        let asking = {
            let hub = hub.clone();
            tokio::spawn(async move { hub.up("/r", Value::Null, Some("a1"), None).await })
        };
        assert_eq!(line(&first.rx.recv().await.unwrap())["up"], json!("a1"));
        drop(first);
        let mut second = hub.attach();
        let again = line(&second.rx.recv().await.unwrap());
        assert_eq!(
            (again["up"].clone(), again["body"].clone()),
            (json!("a1"), Value::Null)
        );
        hub.up_reply("a1", 201, json!("done"));
        assert_eq!(asking.await.unwrap(), (201, json!("done")));
    }

    #[tokio::test]
    async fn gone_when_no_stream_comes_back_in_time() {
        let hub = hub(5000, 50);
        let mut client = hub.attach();
        let asking = {
            let hub = hub.clone();
            tokio::spawn(async move { hub.up("/r", json!({}), Some("g1"), None).await })
        };
        client.rx.recv().await.unwrap();
        drop(client);
        assert_eq!(asking.await.unwrap(), gone());
    }

    #[tokio::test]
    async fn a_501_asks_the_next_client_and_then_says_no_client() {
        let hub = hub(5000, 1000);
        let mut one = hub.attach();
        let mut two = hub.attach();
        let asking = {
            let hub = hub.clone();
            tokio::spawn(async move { hub.up("/r", json!({}), Some("d1"), None).await })
        };
        one.rx.recv().await.unwrap();
        assert!(hub.up_reply("d1", 501, Value::Null));
        two.rx.recv().await.unwrap();
        assert!(hub.up_reply("d1", 501, Value::Null));
        assert_eq!(asking.await.unwrap(), no_client());
    }

    #[tokio::test]
    async fn an_unanswered_request_times_out_with_504() {
        let hub = hub(5000, 1000);
        let _client = hub.attach();
        let reply = up_route(
            &hub,
            &json!({ "route": "/slow", "timeoutSec": 0.05 }),
            Some("t1"),
        )
        .await;
        assert_eq!(reply.status, 504);
        assert_eq!(reply.body["timedOut"], json!(true));
        assert!(!hub.up_reply("t1", 200, json!({})));
    }

    // While a client holds a stream and there is work in hand with no counted session, the daemon
    // asks it up the stream to start the session, at most every 30 s; nothing is said with no work, with the session
    // running, or with no client; the answers are counted.
    // Anyone may post a reply under the session ask's id, so the replies kept are bounded.
    #[tokio::test]
    async fn the_session_asks_answers_are_bounded() {
        let hub = Arc::new(Upward::default());
        let mut attached = hub.attach();
        assert!(hub.tell_session(100_000, false, || vec!["w".into()]));
        let line: Value = serde_json::from_str(attached.rx.recv().await.unwrap().trim()).unwrap();
        let ask = line["up"].as_str().unwrap().to_string();
        for n in 0..(SESSION_ANSWERS_KEPT as u16 + 5) {
            assert!(hub.up_reply(&ask, 200 + n, json!({})));
        }
        let answers = hub.session_asks().unwrap()["answers"].clone();
        assert_eq!(answers.as_array().unwrap().len(), SESSION_ANSWERS_KEPT);
        assert_eq!(
            answers[SESSION_ANSWERS_KEPT - 1],
            json!(200 + SESSION_ANSWERS_KEPT as u16 + 4)
        );
    }

    #[tokio::test]
    async fn tell_session_asks_up_the_stream() {
        let hub = Arc::new(Upward::default());
        assert!(
            !hub.tell_session(100_000, false, || vec!["a run is going (x)".into()]),
            "no client"
        );
        let mut attached = hub.attach();
        assert!(
            !hub.tell_session(100_000, true, || vec!["w".into()]),
            "the session runs"
        );
        assert!(!hub.tell_session(100_000, false, Vec::new), "no work");
        assert!(hub.tell_session(100_000, false, || vec!["a run is going (x)".into()]));
        let line: Value = serde_json::from_str(attached.rx.recv().await.unwrap().trim()).unwrap();
        assert_eq!(
            (line["route"].clone(), line["body"].clone()),
            (
                json!("/session"),
                json!({ "session": false, "work": ["a run is going (x)"] })
            )
        );
        assert!(
            !hub.tell_session(120_000, false, || vec!["w".into()]),
            "at most every 30 s"
        );
        assert!(hub.up_reply(line["up"].as_str().unwrap(), 200, json!({})));
        let asks = hub.session_asks().unwrap();
        assert_eq!(
            (
                asks["asked"].clone(),
                asks["clients"].clone(),
                asks["answers"].clone()
            ),
            (json!(1), json!(1), json!([200]))
        );
        assert!(hub.tell_session(130_000, false, || vec!["w".into()]));
    }
}

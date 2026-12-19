//! Health asked at a container's address, without `docker exec`: an HTTP `GET`, a Postgres startup, a Redis `PING`.
//! What a direct asking answers (`ProbeAnswer`), which asking a container has (`direct_probe`), and since when a
//! health request has answered and failed (`failing_since`). The bring-up's follower and an edit's sync ask through
//! these; the check asks through them too.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// `healthy | not-yet | unreachable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProbeAnswer {
    Healthy,
    NotYet,
    Unreachable,
}

/// For how long an address that does not answer as healthy is asked before the check runs in the container.
pub const DIRECT_GIVE_UP_MS: u64 = 5000;

/// One conversation: connect, send, read until `done` says the answer or the time is up. Never fails.
async fn converse(
    host: &str,
    port: u16,
    send: &[u8],
    done: impl Fn(&[u8]) -> Option<ProbeAnswer>,
    timeout: Duration,
) -> ProbeAnswer {
    use std::io::ErrorKind;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let not_ours = |kind: ErrorKind| {
        if matches!(
            kind,
            ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset | ErrorKind::BrokenPipe
        ) {
            ProbeAnswer::NotYet
        } else {
            ProbeAnswer::Unreachable
        }
    };
    let connected = AtomicBool::new(false);
    let talk = async {
        let mut socket = match tokio::net::TcpStream::connect((host, port)).await {
            Ok(socket) => socket,
            Err(error) => return not_ours(error.kind()),
        };
        connected.store(true, Ordering::SeqCst);
        if let Err(error) = socket.write_all(send).await {
            return not_ours(error.kind());
        }
        let mut read = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match socket.read(&mut chunk).await {
                Ok(0) => return done(&read).unwrap_or(ProbeAnswer::NotYet),
                Ok(n) => {
                    read.extend_from_slice(&chunk[..n]);
                    if let Some(answer) = done(&read) {
                        return answer;
                    }
                    if read.len() > 65_536 {
                        return ProbeAnswer::NotYet;
                    }
                }
                Err(error) => return not_ours(error.kind()),
            }
        }
    };
    match tokio::time::timeout(timeout, talk).await {
        Ok(answer) => answer,
        // No answer in time from an address that took the connection is "not yet"; one that never connected is unreachable.
        Err(_) => {
            if connected.load(Ordering::SeqCst) {
                ProbeAnswer::NotYet
            } else {
                ProbeAnswer::Unreachable
            }
        }
    }
}

/// Whether `host:port` takes a connection: healthy when it does (closed at once, nothing sent), not yet when it is
/// refused, unreachable when no answer comes in time or the address cannot be reached.
pub async fn connect_probe(host: &str, port: u16, timeout: Duration) -> ProbeAnswer {
    use std::io::ErrorKind;
    match tokio::time::timeout(timeout, tokio::net::TcpStream::connect((host, port))).await {
        Ok(Ok(_)) => ProbeAnswer::Healthy,
        Ok(Err(error))
            if matches!(
                error.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset
            ) =>
        {
            ProbeAnswer::NotYet
        }
        _ => ProbeAnswer::Unreachable,
    }
}

/// `GET <path>` as the container's own check sends it; healthy on a 2xx status line. `answered` is set when
/// the server replied with a status that is not a success.
pub async fn http_probe(
    host: &str,
    port: u16,
    path: &str,
    timeout: Duration,
    answered: Option<&AtomicBool>,
) -> ProbeAnswer {
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    let request = format!("GET {path} HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    converse(
        host,
        port,
        request.as_bytes(),
        |read| {
            let end = read.iter().position(|b| *b == b'\n')?;
            let status: String = read[..end].iter().map(|b| *b as char).collect();
            match status_code(&status) {
                Some(code) if (200..300).contains(&code) => Some(ProbeAnswer::Healthy),
                Some(_) => {
                    if let Some(flag) = answered {
                        flag.store(true, Ordering::SeqCst);
                    }
                    Some(ProbeAnswer::NotYet)
                }
                None => Some(ProbeAnswer::NotYet),
            }
        },
        timeout,
    )
    .await
}

/// The status code of `HTTP/<d>[.<d>] <ddd>…`.
fn status_code(line: &str) -> Option<u16> {
    let rest = line.strip_prefix("HTTP/")?;
    let b = rest.as_bytes();
    let mut at = 0;
    if !b.first()?.is_ascii_digit() {
        return None;
    }
    at += 1;
    if b.get(at) == Some(&b'.') {
        if !b.get(at + 1)?.is_ascii_digit() {
            return None;
        }
        at += 2;
    }
    if b.get(at) != Some(&b' ') {
        return None;
    }
    let code = rest.get(at + 1..at + 4)?;
    if code.bytes().all(|c| c.is_ascii_digit()) {
        code.parse().ok()
    } else {
        None
    }
}

/// The startup packet `pg_isready` sends (protocol 3.0, the user and the database).
pub fn postgres_startup(user: &str, database: &str) -> Vec<u8> {
    let mut body = vec![0, 3, 0, 0];
    body.extend_from_slice(format!("user\0{user}\0database\0{database}\0\0").as_bytes());
    let mut packet = ((body.len() + 4) as i32).to_be_bytes().to_vec();
    packet.extend(body);
    packet
}

/// A Postgres server's first answer, as libpq's ping reads it: anything but 57P03 is a server that accepts.
pub fn postgres_answer(read: &[u8]) -> Option<ProbeAnswer> {
    if read.len() < 5 {
        return None;
    }
    let kind = read[0] as char;
    if kind != 'E' {
        return Some(if matches!(kind, 'R' | 'S' | 'N') {
            ProbeAnswer::Healthy
        } else {
            ProbeAnswer::NotYet
        });
    }
    // The length counts itself (4 bytes): anything shorter is no Postgres error message, never a slice to take.
    let length = usize::try_from(u32::from_be_bytes([read[1], read[2], read[3], read[4]]))
        .unwrap_or(usize::MAX);
    if length < 4 {
        return Some(ProbeAnswer::NotYet);
    }
    // Not all of it read yet: wait for the rest.
    let body = read.get(5..length.saturating_add(1))?;
    let fields = String::from_utf8_lossy(body).to_string();
    let code = fields.split('\0').find_map(|f| f.strip_prefix('C'));
    Some(if code == Some("57P03") {
        ProbeAnswer::NotYet
    } else {
        ProbeAnswer::Healthy
    })
}

pub async fn postgres_probe(
    host: &str,
    port: u16,
    user: &str,
    database: &str,
    timeout: Duration,
) -> ProbeAnswer {
    converse(
        host,
        port,
        &postgres_startup(user, database),
        postgres_answer,
        timeout,
    )
    .await
}

/// PING after AUTH: healthy on PONG.
pub fn redis_answer(read: &[u8], auth_sent: bool) -> Option<ProbeAnswer> {
    let text: String = read.iter().map(|b| *b as char).collect();
    let lines: Vec<&str> = text.split("\r\n").collect();
    let needed = if auth_sent { 2 } else { 1 };
    if lines.len() <= needed {
        return None;
    }
    Some(if lines[needed - 1] == "+PONG" {
        ProbeAnswer::Healthy
    } else {
        ProbeAnswer::NotYet
    })
}

pub async fn redis_probe(
    host: &str,
    port: u16,
    password: Option<&str>,
    timeout: Duration,
) -> ProbeAnswer {
    let auth = password
        .filter(|p| !p.is_empty())
        .map(|p| format!("*2\r\n$4\r\nAUTH\r\n${}\r\n{p}\r\n", p.len()))
        .unwrap_or_default();
    let send = format!("{auth}*1\r\n$4\r\nPING\r\n");
    let sent = !auth.is_empty();
    converse(
        host,
        port,
        send.as_bytes(),
        |read| redis_answer(read, sent),
        timeout,
    )
    .await
}

/// What a container is asked as (`ProbeTarget`).
#[derive(Debug, Clone, Default)]
pub struct ProbeTarget {
    pub host: String,
    pub engine: Option<String>,
    pub env: BTreeMap<String, String>,
    pub path: Option<String>,
    /// Its check is its port taking a connection, with nothing sent (a dev command's: compose.rs `port_test`).
    pub connect: bool,
}

/// Which direct asking a container has, or `None` when its check has none of this kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectProbe {
    /// The port takes a connection: closed again at once, nothing sent.
    Connect { host: String, port: u16 },
    Http {
        host: String,
        port: u16,
        path: String,
    },
    Postgres {
        host: String,
        user: String,
        database: String,
    },
    Redis {
        host: String,
        password: Option<String>,
    },
}

pub fn direct_probe(target: &ProbeTarget) -> Option<DirectProbe> {
    if target.host.is_empty() {
        return None;
    }
    let host = target.host.clone();
    match target.engine.as_deref() {
        Some("postgres") => {
            let user = target.env.get("POSTGRES_USER").filter(|u| !u.is_empty())?;
            let database = target.env.get("POSTGRES_DB").filter(|d| !d.is_empty())?;
            return Some(DirectProbe::Postgres {
                host,
                user: user.clone(),
                database: database.clone(),
            });
        }
        Some("redis") => {
            return Some(DirectProbe::Redis {
                host,
                password: target.env.get("REDIS_PASSWORD").cloned(),
            });
        }
        Some(_) => return None,
        None => {}
    }
    let port: u16 = target
        .env
        .get("PORT")?
        .trim()
        .parse()
        .ok()
        .filter(|p| *p > 0)?;
    if target.connect {
        return Some(DirectProbe::Connect { host, port });
    }
    let path = target.path.as_ref().filter(|p| !p.is_empty())?;
    let allowed = |c: char| c.is_ascii_alphanumeric() || "/_.~?&=%:@,+-".contains(c);
    if !path.chars().all(allowed) {
        return None;
    }
    Some(DirectProbe::Http {
        host,
        port,
        path: path.clone(),
    })
}

impl DirectProbe {
    /// Asks once, within its bounds (HTTP 4 s, the stores 3 s).
    pub async fn ask(&self, answered: Option<&AtomicBool>) -> ProbeAnswer {
        match self {
            DirectProbe::Connect { host, port } => {
                connect_probe(host, *port, Duration::from_millis(1000)).await
            }
            DirectProbe::Http { host, port, path } => {
                http_probe(host, *port, path, Duration::from_millis(4000), answered).await
            }
            DirectProbe::Postgres {
                host,
                user,
                database,
            } => postgres_probe(host, 5432, user, database, Duration::from_millis(3000)).await,
            DirectProbe::Redis { host, password } => {
                redis_probe(host, 6379, password.as_deref(), Duration::from_millis(3000)).await
            }
        }
    }
}

/// Since when a container's health request has been ANSWERED and failed without a break.
pub fn failing_since(
    before: Option<u64>,
    direct: bool,
    answer: ProbeAnswer,
    answered: bool,
    now: u64,
) -> Option<u64> {
    if answer == ProbeAnswer::Healthy {
        return None;
    }
    if !direct {
        return before;
    }
    if answered {
        Some(before.unwrap_or(now))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn serve_once(reply: &'static [u8], silent: bool) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                if silent {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                } else {
                    let _ = socket.write_all(reply).await;
                }
            }
        });
        port
    }

    /// "a dead reference cuts a start short only once the health request has ANSWERED and failed
    /// for 30 s: a refusal, a silence or the check run in the container does not start the clock"
    #[tokio::test]
    async fn probes_answered_failure_and_the_clock() {
        let failing = serve_once(
            b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 5\r\n\r\nno db",
            false,
        )
        .await;
        let fine = serve_once(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok", false).await;
        let silent = serve_once(b"", true).await;
        let asked = |port: u16, ms: u64| async move {
            let answered = AtomicBool::new(false);
            let answer = http_probe(
                "127.0.0.1",
                port,
                "/health",
                Duration::from_millis(ms),
                Some(&answered),
            )
            .await;
            (answer, answered.load(Ordering::SeqCst))
        };
        assert_eq!(
            asked(failing, 4000).await,
            (ProbeAnswer::NotYet, true),
            "a 500 is an answer, and not a success"
        );
        assert_eq!(asked(fine, 4000).await, (ProbeAnswer::Healthy, false));
        assert_eq!(
            asked(silent, 200).await,
            (ProbeAnswer::NotYet, false),
            "a listener that says nothing has not answered"
        );
        // Nothing listens: refused is "not yet".
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        assert_eq!(asked(port, 1000).await, (ProbeAnswer::NotYet, false));
        // The follower's own asking carries the same word.
        let target = ProbeTarget {
            host: "127.0.0.1".into(),
            env: BTreeMap::from([("PORT".to_string(), failing.to_string())]),
            path: Some("/health".into()),
            engine: None,
            connect: false,
        };
        let direct = direct_probe(&target).unwrap();
        let via = AtomicBool::new(false);
        assert_eq!(direct.ask(Some(&via)).await, ProbeAnswer::NotYet);
        assert!(via.load(Ordering::SeqCst));
        // The clock.
        assert_eq!(
            failing_since(None, true, ProbeAnswer::NotYet, true, 1000),
            Some(1000)
        );
        assert_eq!(
            failing_since(Some(1000), true, ProbeAnswer::NotYet, true, 9000),
            Some(1000)
        );
        assert_eq!(
            failing_since(Some(1000), true, ProbeAnswer::NotYet, false, 9000),
            None,
            "nothing answered: a slow starter is not failed early"
        );
        assert_eq!(
            failing_since(Some(1000), true, ProbeAnswer::Unreachable, false, 9000),
            None
        );
        assert_eq!(
            failing_since(Some(1000), true, ProbeAnswer::Healthy, false, 9000),
            None
        );
        assert_eq!(
            failing_since(None, false, ProbeAnswer::NotYet, false, 9000),
            None
        );
        assert_eq!(
            failing_since(Some(1000), false, ProbeAnswer::NotYet, false, 9000),
            Some(1000)
        );
        assert_eq!(
            failing_since(Some(1000), false, ProbeAnswer::Healthy, false, 9000),
            None
        );
    }

    /// The stores' askings and `direct_probe`'s choice.
    #[test]
    fn probe_wire_and_choice() {
        let packet = postgres_startup("u", "d");
        assert_eq!(&packet[..4], &(packet.len() as i32).to_be_bytes());
        assert_eq!(&packet[4..8], &[0, 3, 0, 0]);
        assert!(packet.ends_with(b"user\0u\0database\0d\0\0"));
        assert_eq!(postgres_answer(b"R\0\0"), None);
        assert_eq!(
            postgres_answer(b"R\0\0\0\x08\0\0\0\0"),
            Some(ProbeAnswer::Healthy)
        );
        let starting = [b"E".as_slice(), &13i32.to_be_bytes(), b"C57P03\0\0\0"].concat();
        assert_eq!(postgres_answer(&starting), Some(ProbeAnswer::NotYet));
        let refused = [b"E".as_slice(), &13i32.to_be_bytes(), b"C28P01\0\0\0"].concat();
        assert_eq!(
            postgres_answer(&refused),
            Some(ProbeAnswer::Healthy),
            "a refusal of this user is a server that accepts"
        );
        assert_eq!(redis_answer(b"+OK\r\n", true), None);
        assert_eq!(
            redis_answer(b"+OK\r\n+PONG\r\n", true),
            Some(ProbeAnswer::Healthy)
        );
        assert_eq!(
            redis_answer(b"-LOADING\r\n", false),
            Some(ProbeAnswer::NotYet)
        );
        let t = |engine: Option<&str>, env: &[(&str, &str)], path: Option<&str>| ProbeTarget {
            host: "10.0.0.2".into(),
            engine: engine.map(String::from),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            path: path.map(String::from),
            connect: false,
        };
        assert!(matches!(
            direct_probe(&t(
                Some("postgres"),
                &[("POSTGRES_USER", "u"), ("POSTGRES_DB", "d")],
                None
            )),
            Some(DirectProbe::Postgres { .. })
        ));
        assert_eq!(
            direct_probe(&t(Some("postgres"), &[("POSTGRES_USER", "u")], None)),
            None
        );
        assert!(matches!(
            direct_probe(&t(Some("redis"), &[], None)),
            Some(DirectProbe::Redis { password: None, .. })
        ));
        assert_eq!(direct_probe(&t(Some("mysql"), &[], None)), None);
        assert_eq!(
            direct_probe(&t(None, &[("PORT", "3000")], Some("/health?x=1"))),
            Some(DirectProbe::Http {
                host: "10.0.0.2".into(),
                port: 3000,
                path: "/health?x=1".into()
            })
        );
        assert_eq!(
            direct_probe(&t(None, &[("PORT", "3000")], Some("/h;rm"))),
            None,
            "a path a shell would read otherwise is left to the container's check"
        );
        assert_eq!(direct_probe(&t(None, &[("PORT", "x")], Some("/h"))), None);
        assert_eq!(
            direct_probe(&ProbeTarget {
                host: String::new(),
                ..t(None, &[("PORT", "1")], Some("/h"))
            }),
            None
        );
        assert_eq!(status_code("HTTP/1.1 204 No Content"), Some(204));
        assert_eq!(status_code("HTTP/2 301"), Some(301));
        assert_eq!(status_code("HTTX/1.1 200"), None);
    }

    /// A reply on a Postgres port whose error length is shorter than its own field, or longer than anything sent, is
    /// not a crash of the engine: too short is not Postgres (not yet healthy), too long waits for the rest.
    #[test]
    fn a_malformed_postgres_reply_is_not_a_crash() {
        assert_eq!(postgres_answer(b"E\0\0\0\0"), Some(ProbeAnswer::NotYet));
        assert_eq!(
            postgres_answer(b"E\0\0\0\x03xyz"),
            Some(ProbeAnswer::NotYet)
        );
        assert_eq!(postgres_answer(b"E\xff\xff\xff\xffC57P03"), None);
    }

    // "a dev server is up once its port answers", asked at its address: a connection taken is healthy, a refused one
    // is not yet, and nothing is sent. A connect-only check needs no path.
    #[tokio::test]
    async fn a_port_check_is_a_connection_at_the_address() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open = listener.local_addr().unwrap().port();
        let closed = {
            let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            gone.local_addr().unwrap().port()
        };
        let target = |port: u16, connect: bool| ProbeTarget {
            host: "127.0.0.1".into(),
            engine: None,
            env: BTreeMap::from([("PORT".to_string(), port.to_string())]),
            path: None,
            connect,
        };
        assert_eq!(
            direct_probe(&target(open, false)),
            None,
            "no path, no asking"
        );
        let direct = direct_probe(&target(open, true)).unwrap();
        assert_eq!(
            direct,
            DirectProbe::Connect {
                host: "127.0.0.1".into(),
                port: open
            }
        );
        assert_eq!(direct.ask(None).await, ProbeAnswer::Healthy);
        let refused = direct_probe(&target(closed, true)).unwrap();
        assert_eq!(refused.ask(None).await, ProbeAnswer::NotYet);
        drop(listener);
    }
}

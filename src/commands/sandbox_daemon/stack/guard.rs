//! The network guard: nftables table `inet railway_dev_guard`, which rejects traffic from the sandbox and its containers
//! to the environment's private network; and the rule that nothing found on a disk is started before this process
//! has installed it and read it back (decisions guard-at-start, copy-always-preparing, guard-state-reads-the-table).
//!
//! Every `nft` and `getent` goes through [`GuardRun`]; the tests give their own (no rule is ever installed by a
//! test).

use super::super::base::lock::LockAnyway;
use std::sync::{Arc, Mutex};

use std::time::Duration;

use futures::future::BoxFuture;
use serde::Serialize;

/// The table.
pub const GUARD_TABLE: &str = "railway_dev_guard";
/// `nft list table inet <table>`.
fn list_args(table: &str) -> Vec<String> {
    ["list", "table", "inet", table].map(String::from).to_vec()
}

/// What the kernel holds of the table.
async fn list_table(run: &GuardRun) -> Ran {
    run("nft".into(), list_args(GUARD_TABLE)).await
}

/// [`list_table`] for a caller that cannot await.
fn list_table_blocking() -> std::io::Result<std::process::Output> {
    super::super::machine::timed_output(
        super::super::base::launch::std_command("nft", &[], &[]).args(list_args(GUARD_TABLE)),
    )
}
/// `PRIVATE_RANGES`.
pub const PRIVATE_V6: &str = "fd12::/16";
pub const PRIVATE_V4: &str = "10.0.0.0/8";

/// `/etc/resolv.conf` as it is, when it can be read.
pub fn host_resolv_conf() -> Option<String> {
    std::fs::read_to_string("/etc/resolv.conf").ok()
}

/// The machine's resolvers when its resolv.conf searches `railway.internal`; `None` elsewhere.
pub fn private_network(resolv_conf: Option<&str>) -> Option<Vec<String>> {
    let lines: Vec<&str> = resolv_conf.unwrap_or("").split('\n').collect();
    let searches = lines.iter().any(|line| {
        let t = line.trim_start();
        (t.starts_with("search ") || t.starts_with("search\t"))
            && t.split_whitespace()
                .skip(1)
                .any(|d| d == "railway.internal")
    });
    if !searches {
        return None;
    }
    Some(
        lines
            .iter()
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                (words.next() == Some("nameserver"))
                    .then(|| words.next().map(str::to_string))
                    .flatten()
            })
            .collect(),
    )
}

fn is_v6(address: &str) -> bool {
    address.contains(':')
}

fn is_address(address: &str) -> bool {
    !address.is_empty()
        && address
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
}

/// One environment service the sandbox was attached to, with the addresses its private name had when asked.
#[derive(Debug, Clone, PartialEq)]
pub struct Attached {
    pub name: String,
    pub addresses: Vec<String>,
}

/// The nftables script. Pure.
pub fn guard_rules(nameservers: &[String], attached: &[Attached]) -> String {
    let resolvers: Vec<&String> = nameservers
        .iter()
        .filter(|a| {
            is_address(a)
                && if is_v6(a) {
                    a.to_ascii_lowercase().starts_with("fd12:")
                } else {
                    a.starts_with("10.")
                }
        })
        .collect();
    let allowed: Vec<(String, &String)> = attached
        .iter()
        .flat_map(|entry| {
            let name: String = entry
                .name
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '.' || *c == '-')
                .collect();
            entry
                .addresses
                .iter()
                .filter(|a| is_address(a))
                .map(move |a| (name.clone(), a))
        })
        .collect();
    let family = |a: &str| if is_v6(a) { "ip6" } else { "ip" };
    // One guard, replaced whole.
    let mut lines = vec![
        format!("table inet {GUARD_TABLE}"),
        format!("delete table inet {GUARD_TABLE}"),
        format!("table inet {GUARD_TABLE} {{"),
        "  chain private {".into(),
        "    ct state established,related accept".into(),
    ];
    lines.extend(resolvers.iter().map(|a| {
        format!(
            "    {} daddr {a} meta l4proto {{ tcp, udp }} th dport 53 accept",
            family(a)
        )
    }));
    lines.extend(allowed.iter().map(|(name, a)| {
        format!(
            "    {} daddr {a} counter accept comment \"attached: {name}\"",
            family(a)
        )
    }));
    lines.extend([
        "    icmpv6 type { nd-neighbor-solicit, nd-neighbor-advert, nd-router-solicit, nd-router-advert } accept".to_string(),
        format!("    ip6 daddr {PRIVATE_V6} counter reject with icmpx admin-prohibited"),
        format!("    ip daddr {PRIVATE_V4} counter reject with icmpx admin-prohibited"),
        "  }".into(),
        "  chain output {".into(),
        "    type filter hook output priority filter; policy accept;".into(),
        "    oifname \"lo\" accept".into(),
        "    jump private".into(),
        "  }".into(),
        "  chain forward {".into(),
        "    type filter hook forward priority filter - 10; policy accept;".into(),
        "    jump private".into(),
        "  }".into(),
        "}".into(),
        String::new(),
    ]);
    lines.join("\n")
}

/// `GuardState`: `on` (the rules are in the kernel), `open` (a private network and no guard), `none` (nothing to guard).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GuardState {
    pub state: String,
    pub attached: Vec<String>,
    pub detail: String,
}

impl GuardState {
    fn none() -> Self {
        Self {
            state: "none".into(),
            attached: vec![],
            detail: "not on a Railway private network".into(),
        }
    }
}

/// What the kernel holds, from what `nft list table` printed. Pure.
pub fn guard_read(status: i32, stdout: &str) -> GuardState {
    if status != 0
        || !stdout.contains(&format!("daddr {PRIVATE_V6}"))
        || !stdout.contains(&format!("daddr {PRIVATE_V4}"))
    {
        return GuardState {
            state: "open".into(),
            attached: vec![],
            detail: "on the environment's private network with no guard".into(),
        };
    }
    let mut attached: Vec<String> = vec![];
    for part in stdout.split("comment \"attached: ").skip(1) {
        if let Some(name) = part.split('"').next().filter(|n| !n.is_empty())
            && !attached.iter().any(|a| a == name)
        {
            attached.push(name.to_string());
        }
    }
    let detail = if attached.is_empty() {
        "new connections to the private network are rejected".to_string()
    } else {
        format!(
            "new connections to the private network are rejected, except to {}",
            attached.join(", ")
        )
    };
    GuardState {
        state: "on".into(),
        attached,
        detail,
    }
}

/// What one child process came to (`GuardRun`'s answer).
#[derive(Debug, Clone, Default)]
pub struct Ran {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// One awaited child process (`GuardRun`).
pub type GuardRun = Arc<dyn Fn(String, Vec<String>) -> BoxFuture<'static, Ran> + Send + Sync>;

/// The machine's own: awaited, never blocking the runtime.
pub fn real_run() -> GuardRun {
    Arc::new(|program, args| {
        Box::pin(async move {
            match super::super::base::launch::tokio_command(&program, &[], &[])
                .args(&args)
                .stdin(std::process::Stdio::null())
                .output()
                .await
            {
                Ok(out) => Ran {
                    status: out.status.code().unwrap_or(1),
                    stdout: String::from_utf8_lossy(&out.stdout).to_string(),
                    stderr: String::from_utf8_lossy(&out.stderr).to_string(),
                },
                Err(error) => Ran {
                    status: 1,
                    stdout: String::new(),
                    stderr: error.to_string(),
                },
            }
        })
    })
}

/// Installs (or replaces) the guard on a machine on a Railway private network, then reads it back; nothing anywhere
/// else. `Err` when it cannot. `RAILWAY_DEV_NETWORK_GUARD=off` deletes
/// the table and is reported `open`.
pub async fn ensure_guard(
    attached: &[Attached],
    resolv_conf: Option<&str>,
    guard_env: Option<&str>,
    run: &GuardRun,
) -> Result<GuardState, String> {
    let Some(nameservers) = private_network(resolv_conf) else {
        return Ok(GuardState::none());
    };
    if guard_env.map(str::trim) == Some("off") {
        run(
            "nft".into(),
            ["delete", "table", "inet", GUARD_TABLE]
                .map(String::from)
                .to_vec(),
        )
        .await;
        return Ok(GuardState { state: "open".into(), attached: vec![], detail: "RAILWAY_DEV_NETWORK_GUARD=off: this machine and its containers can reach every service of the environment".into() });
    }
    // From a file: nft reads its rules from a regular file only.
    let dir = tempfile::Builder::new()
        .prefix("railway-dev-guard-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    let file = dir.path().join("guard.nft");
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut handle = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&file)
            .map_err(|e| e.to_string())?;
        handle
            .write_all(guard_rules(&nameservers, attached).as_bytes())
            .map_err(|e| e.to_string())?;
    }
    let applied = run(
        "nft".into(),
        vec!["-f".into(), file.to_string_lossy().to_string()],
    )
    .await;
    drop(dir);
    let now = if applied.status == 0 {
        let listed = run("nft".into(), list_args(GUARD_TABLE)).await;
        Some(guard_read(listed.status, &listed.stdout))
    } else {
        None
    };
    match now {
        Some(now) if now.state == "on" => Ok(now),
        _ => {
            let said = if applied.stderr.trim().is_empty() {
                "nft did not apply the rules".to_string()
            } else {
                applied
                    .stderr
                    .trim()
                    .split('\n')
                    .next()
                    .unwrap_or("")
                    .to_string()
            };
            Err(format!(
                "This machine is on the environment's private network and the guard that keeps it off the environment's services could not be installed ({said}). Nothing was started. To start anyway, with every service of the environment reachable from here, set RAILWAY_DEV_NETWORK_GUARD=off."
            ))
        }
    }
}

/// What the kernel's table holds now; nothing installed.
pub async fn read_guard(resolv_conf: Option<&str>, run: &GuardRun) -> GuardState {
    if private_network(resolv_conf).is_none() {
        return GuardState::none();
    }
    let listed = list_table(run).await;
    guard_read(listed.status, &listed.stdout)
}

/// The addresses a private name has on the machine's resolver (`getent ahosts`, 10 s).
pub async fn resolve_private(name: &str, run: &GuardRun) -> Vec<String> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '.' || c == '-')
    {
        return vec![];
    }
    let Ok(found) = tokio::time::timeout(
        Duration::from_secs(10),
        run("getent".into(), vec!["ahosts".into(), name.into()]),
    )
    .await
    else {
        return vec![];
    };
    if found.status != 0 {
        return vec![];
    }
    let mut out: Vec<String> = vec![];
    for line in found.stdout.split('\n') {
        let first = line.split_whitespace().next().unwrap_or("");
        if is_address(first) && !out.iter().any(|a| a == first) {
            out.push(first.to_string());
        }
    }
    out
}

/// The environment services a slice attaches to, resolved now.
pub async fn resolve_attached(
    domains: &[(String, String)],
    resolv_conf: Option<&str>,
    run: &GuardRun,
) -> Vec<Attached> {
    if private_network(resolv_conf).is_none() {
        return vec![];
    }
    let mut out = vec![];
    for (name, domain) in domains {
        out.push(Attached {
            name: name.clone(),
            addresses: resolve_private(domain, run).await,
        });
    }
    out
}

/// What a daemon's guard record says (`GuardSaid`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GuardSaid {
    pub verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    pub detail: String,
    pub at: i64,
    pub attempts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_at: Option<i64>,
}

/// 10 s apart for the first minute, then once a minute.
pub fn guard_retry_delay(since_first_failure_ms: i64) -> u64 {
    if since_first_failure_ms < 60_000 {
        10_000
    } else {
        60_000
    }
}

/// One asking of the guard (the record's own `verify`, ready's step 2, an apply's).
pub type Verify = Arc<dyn Fn() -> BoxFuture<'static, Result<GuardState, String>> + Send + Sync>;

struct Record {
    said: Option<GuardSaid>,
    failures: u32,
    first_failed_at: i64,
    closed: bool,
    epoch: u64,
}

/// The daemon's guard, asked once as this is made; the gate only reads the answer. A failed asking is
/// made again by the record itself until one holds, and the first that holds calls `on_verified`.
pub struct GuardAtStart {
    record: Mutex<Record>,
    first: tokio::sync::watch::Receiver<bool>,
    verify: Verify,
    on_verified: Option<Arc<dyn Fn() + Send + Sync>>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    delay: Arc<dyn Fn(i64) -> u64 + Send + Sync>,
}

/// The gate's words while the guard is not verified.
pub fn not_verified_said(detail: &str) -> String {
    format!(
        "this machine's guard has not been verified in this boot, so nothing found on the disk is started ({})",
        detail.chars().take(200).collect::<String>()
    )
}

impl GuardAtStart {
    pub fn start(verify: Verify, on_verified: Option<Arc<dyn Fn() + Send + Sync>>) -> Arc<Self> {
        Self::start_with(
            verify,
            on_verified,
            Arc::new(crate::commands::sandbox_daemon::base::clock::now_ms),
            Arc::new(guard_retry_delay),
        )
    }

    pub fn start_with(
        verify: Verify,
        on_verified: Option<Arc<dyn Fn() + Send + Sync>>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
        delay: Arc<dyn Fn(i64) -> u64 + Send + Sync>,
    ) -> Arc<Self> {
        let (done, first) = tokio::sync::watch::channel(false);
        let me = Arc::new(Self {
            record: Mutex::new(Record {
                said: None,
                failures: 0,
                first_failed_at: 0,
                closed: false,
                epoch: 0,
            }),
            first,
            verify: verify.clone(),
            on_verified,
            now,
            delay,
        });
        let asking = me.clone();
        tokio::spawn(async move {
            // The answer is kept in the record by `ask` itself; this task only says when the first ended.
            let _ = asking.ask(&verify).await;
            // No one waiting is fine: the record already holds the answer.
            let _ = done.send(true);
        });
        me
    }

    fn rec(&self) -> std::sync::MutexGuard<'_, Record> {
        self.record.lock_anyway()
    }

    /// What /state says.
    pub fn said(&self) -> Option<GuardSaid> {
        self.rec().said.clone()
    }

    /// `took`: what an asking found, whoever made it.
    pub fn took(&self, state: &GuardState) {
        let was = {
            let mut rec = self.rec();
            let was = rec.said.as_ref().map(|s| s.verified);
            rec.said = Some(GuardSaid {
                verified: true,
                state: Some(state.state.clone()),
                detail: state.detail.clone(),
                at: (self.now)(),
                attempts: rec.failures + 1,
                next_at: None,
            });
            rec.failures = 0;
            rec.epoch += 1;
            was
        };
        if was == Some(false)
            && let Some(on) = &self.on_verified
        {
            on();
        }
    }

    /// `failed`: recorded, and asked again by the record itself after its delay.
    pub fn failed(self: &Arc<Self>, error: &str) {
        let at = (self.now)();
        let (wait, epoch, closed) = {
            let mut rec = self.rec();
            if rec.failures == 0 {
                rec.first_failed_at = at;
            }
            rec.failures += 1;
            rec.epoch += 1;
            let wait = (self.delay)(at - rec.first_failed_at);
            let detail: String = error
                .split('\n')
                .next()
                .unwrap_or("")
                .chars()
                .take(300)
                .collect();
            rec.said = Some(GuardSaid {
                verified: false,
                state: None,
                detail,
                at,
                attempts: rec.failures,
                next_at: (!rec.closed).then_some(at + wait as i64),
            });
            (wait, rec.epoch, rec.closed)
        };
        if closed {
            return;
        }
        let me = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(wait)).await;
            let Some(me) = me.upgrade() else { return };
            let still = {
                let rec = me.rec();
                !rec.closed && rec.epoch == epoch
            };
            if still {
                let verify = me.verify.clone();
                // Kept in the record by `ask` itself.
                let _ = me.ask(&verify).await;
            }
        });
    }

    async fn ask(self: &Arc<Self>, asking: &Verify) -> Result<GuardState, String> {
        match asking().await {
            Ok(state) => {
                self.took(&state);
                Ok(state)
            }
            Err(error) => {
                self.failed(&error);
                Err(error)
            }
        }
    }

    async fn first_done(&self) {
        let mut first = self.first.clone();
        // The sender lives as long as the record, so this ends when the first asking does.
        let _ = first.wait_for(|done| *done).await;
    }

    /// `gate`: true only once this process has verified the guard; until then, the reason. Installs nothing.
    pub async fn gate(&self) -> Result<(), String> {
        self.first_done().await;
        match self.said() {
            Some(said) if said.verified => Ok(()),
            said => Err(not_verified_said(
                &said.map(|s| s.detail).unwrap_or_else(|| "not asked".into()),
            )),
        }
    }

    /// `again`: the same asking made by what installs the guard anyway (ready's step 2), into this one record.
    pub async fn again(self: &Arc<Self>, other: Option<Verify>) -> Result<GuardState, String> {
        self.first_done().await;
        let asking = other.unwrap_or_else(|| self.verify.clone());
        self.ask(&asking).await
    }

    pub fn close(&self) {
        let mut rec = self.rec();
        rec.closed = true;
        rec.epoch += 1;
    }
}

/// `/state.guard`: the record, its times as ISO strings.
pub fn said_json(said: &GuardSaid) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    out.insert("verified".into(), said.verified.into());
    if let Some(state) = &said.state {
        out.insert("state".into(), state.clone().into());
    }
    out.insert("detail".into(), said.detail.clone().into());
    out.insert(
        "at".into(),
        crate::commands::sandbox_daemon::base::clock::iso(said.at).into(),
    );
    out.insert("attempts".into(), said.attempts.into());
    if let Some(next) = said.next_at {
        out.insert(
            "nextAt".into(),
            crate::commands::sandbox_daemon::base::clock::iso(next).into(),
        );
    }
    serde_json::Value::Object(out)
}

// ---- the daemon's guard check -----------------------------------------------------------------------------------

/// Installs and reads back this machine's guard; `Err` is why it could not be.
pub type GuardVerify = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

/// The daemon's guard: off a Railway private network there is nothing to guard; `RAILWAY_DEV_NETWORK_GUARD=off`
/// (`names::network_guard`, the lifecycle writer's) is the user's switch; on one, the kernel's table must hold the
/// guard's rules, which the engine's start installed and read back ([`GuardAtStart`]) and
/// every apply installs again (stack.rs `ensure_guard`). Read here, not installed.
pub fn guard_verify() -> Result<(), String> {
    let resolv = host_resolv_conf();
    if private_network(resolv.as_deref()).is_none() {
        return Ok(());
    }
    if super::super::names::network_guard()
        .as_deref()
        .map(str::trim)
        == Some("off")
    {
        return Ok(());
    }
    let now = match list_table_blocking() {
        Ok(out) => guard_read(
            out.status.code().unwrap_or(1),
            &String::from_utf8_lossy(&out.stdout),
        ),
        Err(error) => return Err(format!("nft could not be run: {error}")),
    };
    if now.state == "on" {
        Ok(())
    } else {
        Err(now.detail)
    }
}

/// This machine's guard as the daemon asks it before a container found on the disk is started: the verify (`None`:
/// the daemon's own, [`guard_verify`]), and whether it held once in this daemon.
#[derive(Default)]
pub struct GuardCheck {
    pub verify: Mutex<Option<GuardVerify>>,
    verified: std::sync::atomic::AtomicBool,
}

impl GuardCheck {
    /// `Ok` once the guard has been verified in this daemon, else why not.
    pub fn gate(&self) -> Result<(), String> {
        if self.verified.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        let verify = self.verify.lock_anyway().clone();
        let verified = match verify {
            Some(verify) => verify(),
            None => guard_verify(),
        };
        match verified {
            Ok(()) => {
                self.verified
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
            Err(error) => {
                let first: String = error
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(200)
                    .collect();
                Err(format!(
                    "this machine's guard has not been verified in this boot, so nothing found on the disk is started ({first})"
                ))
            }
        }
    }
}

/// The kernel's guard table as read now: off a Railway private network there is none to read;
/// `RAILWAY_DEV_NETWORK_GUARD=off` is said as such; else `nft list table inet railway_dev_guard` read as
/// [`guard_read`] reads it.
pub(crate) fn guard_table() -> (String, String) {
    let resolv = host_resolv_conf();
    if private_network(resolv.as_deref()).is_none() {
        return ("none".into(), "not on a Railway private network".into());
    }
    if super::super::names::network_guard()
        .as_deref()
        .map(str::trim)
        == Some("off")
    {
        return ("open".into(), "RAILWAY_DEV_NETWORK_GUARD=off: this machine and its containers can reach every service of the environment".into());
    }
    // Timed: a read that holds its thread is said in `/state.loop.blocks` (machine.rs).
    let read = match list_table_blocking() {
        Ok(out) => guard_read(
            out.status.code().unwrap_or(1),
            &String::from_utf8_lossy(&out.stdout),
        ),
        Err(_) => guard_read(1, ""),
    };
    (read.state, read.detail)
}

#[cfg(test)]
mod tests {
    //! The guard's cases, and "guard-at-start: …" (the record's half).
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    const PRIVATE: &str =
        "search railway.internal\nnameserver fd12::10\nnameserver 10.0.0.2\nnameserver 8.8.8.8\n";

    fn fake(listing: &'static str, apply: i32, calls: Arc<Mutex<Vec<String>>>) -> GuardRun {
        Arc::new(move |program, args| {
            calls
                .lock()
                .unwrap()
                .push(format!("{program} {}", args.join(" ")));
            let out = match (program.as_str(), args.first().map(String::as_str)) {
                ("nft", Some("-f")) => Ran {
                    status: apply,
                    stdout: String::new(),
                    stderr: if apply == 0 {
                        String::new()
                    } else {
                        "Error: Could not process rule: Operation not permitted\nmore".into()
                    },
                },
                ("nft", Some("list")) => Ran {
                    status: 0,
                    stdout: listing.into(),
                    stderr: String::new(),
                },
                ("getent", _) => Ran {
                    status: 0,
                    stdout: "fd12:1::5   STREAM api.railway.internal\nfd12:1::5   DGRAM\n".into(),
                    stderr: String::new(),
                },
                _ => Ran::default(),
            };
            Box::pin(async move { out })
        })
    }

    #[test]
    fn the_rules_reject_the_private_ranges_and_let_dns_and_attached_through() {
        let rules = guard_rules(
            &[
                "fd12::10".into(),
                "10.0.0.2".into(),
                "8.8.8.8".into(),
                "bad;rm".into(),
            ],
            &[Attached {
                name: "pg\"x".into(),
                addresses: vec!["fd12:1::5".into(), "x;y".into()],
            }],
        );
        assert!(rules.starts_with(
            "table inet railway_dev_guard\ndelete table inet railway_dev_guard\ntable inet railway_dev_guard {\n"
        ));
        assert!(
            rules.contains("    ip6 daddr fd12::10 meta l4proto { tcp, udp } th dport 53 accept\n")
        );
        assert!(
            rules.contains("    ip daddr 10.0.0.2 meta l4proto { tcp, udp } th dport 53 accept\n")
        );
        assert!(!rules.contains("8.8.8.8") && !rules.contains("bad") && !rules.contains("x;y"));
        assert!(
            rules.contains("    ip6 daddr fd12:1::5 counter accept comment \"attached: pgx\"\n")
        );
        assert!(rules.contains("    ip6 daddr fd12::/16 counter reject with icmpx admin-prohibited\n    ip daddr 10.0.0.0/8 counter reject with icmpx admin-prohibited\n"));
        assert!(rules.contains("type filter hook forward priority filter - 10; policy accept;"));
        assert_eq!(private_network(Some("nameserver 1.1.1.1\n")), None);
        assert_eq!(
            private_network(Some(PRIVATE)),
            Some(vec!["fd12::10".into(), "10.0.0.2".into(), "8.8.8.8".into()])
        );
    }

    #[tokio::test]
    async fn ensure_installs_reads_back_and_refuses_in_words() {
        let calls = Arc::new(Mutex::new(vec![]));
        let listing = "table inet railway_dev_guard {\n ip6 daddr fd12::/16 counter reject\n ip daddr 10.0.0.0/8 counter reject\n}";
        assert_eq!(
            ensure_guard(
                &[],
                Some("nameserver 1.1.1.1"),
                None,
                &fake(listing, 0, calls.clone())
            )
            .await
            .unwrap()
            .state,
            "none"
        );
        assert!(
            calls.lock().unwrap().is_empty(),
            "nothing is run off a private network"
        );
        let on = ensure_guard(&[], Some(PRIVATE), None, &fake(listing, 0, calls.clone()))
            .await
            .unwrap();
        assert_eq!(on.state, "on");
        let said = calls.lock().unwrap().clone();
        assert!(
            said[0].starts_with("nft -f ")
                && said[0].ends_with("/guard.nft")
                && said[1] == "nft list table inet railway_dev_guard",
            "{said:?}"
        );
        let refused = ensure_guard(&[], Some(PRIVATE), None, &fake(listing, 1, calls.clone()))
            .await
            .unwrap_err();
        assert_eq!(
            refused,
            "This machine is on the environment's private network and the guard that keeps it off the environment's services could not be installed (Error: Could not process rule: Operation not permitted). Nothing was started. To start anyway, with every service of the environment reachable from here, set RAILWAY_DEV_NETWORK_GUARD=off."
        );
        calls.lock().unwrap().clear();
        let off = ensure_guard(
            &[],
            Some(PRIVATE),
            Some(" off "),
            &fake(listing, 0, calls.clone()),
        )
        .await
        .unwrap();
        assert_eq!(
            (off.state.as_str(), calls.lock().unwrap().clone()),
            (
                "open",
                vec!["nft delete table inet railway_dev_guard".to_string()]
            )
        );
        let attached = resolve_attached(
            &[("pg".into(), "api.railway.internal".into())],
            Some(PRIVATE),
            &fake(listing, 0, calls.clone()),
        )
        .await;
        assert_eq!(
            attached,
            vec![Attached {
                name: "pg".into(),
                addresses: vec!["fd12:1::5".into()]
            }]
        );
        assert_eq!(
            read_guard(Some(PRIVATE), &fake("", 0, calls)).await.state,
            "open"
        );
    }

    // guard-at-start (the record's half): asked once as it is made; the gate reads the answer and installs nothing;
    // a failed asking is said with its attempts and when it asks next, and is asked again by itself; the first that
    // holds calls on_verified; ready's step 2 (`again`) asks into the same record.
    #[tokio::test]
    async fn the_record_is_asked_at_start_and_again_by_itself() {
        let asked = Arc::new(AtomicU32::new(0));
        let fails = Arc::new(AtomicU32::new(2));
        let (a, f) = (asked.clone(), fails.clone());
        let verify: Verify = Arc::new(move || {
            a.fetch_add(1, Ordering::SeqCst);
            let fail = f.load(Ordering::SeqCst) > 0;
            if fail {
                f.fetch_sub(1, Ordering::SeqCst);
            }
            Box::pin(async move {
                if fail {
                    Err("nft: Operation not permitted\nsecond".to_string())
                } else {
                    Ok(GuardState {
                        state: "on".into(),
                        attached: vec![],
                        detail: "new connections to the private network are rejected".into(),
                    })
                }
            })
        });
        let released = Arc::new(AtomicU32::new(0));
        let r = released.clone();
        let guard = GuardAtStart::start_with(
            verify,
            Some(Arc::new(move || {
                r.fetch_add(1, Ordering::SeqCst);
            })),
            Arc::new(|| 1_000),
            Arc::new(|_| 30),
        );
        let gate = guard.gate().await.unwrap_err();
        assert_eq!(
            gate,
            "this machine's guard has not been verified in this boot, so nothing found on the disk is started (nft: Operation not permitted)"
        );
        let said = guard.said().unwrap();
        assert_eq!(
            (said.verified, said.attempts, said.next_at),
            (false, 1, Some(1_030))
        );
        assert_eq!(
            said_json(&said)["nextAt"],
            serde_json::json!(crate::commands::sandbox_daemon::base::clock::iso(1_030))
        );
        // Asked again by the record itself: the second fails, the third holds and releases what was held.
        for _ in 0..100 {
            if guard.said().unwrap().verified {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let said = guard.said().unwrap();
        assert_eq!(
            (
                said.verified,
                said.state.as_deref(),
                said.attempts,
                released.load(Ordering::SeqCst)
            ),
            (true, Some("on"), 3, 1)
        );
        assert!(guard.gate().await.is_ok());
        // Ready's step 2: the same record; no second release.
        let again = guard.again(None).await.unwrap();
        assert_eq!(
            (
                again.state.as_str(),
                asked.load(Ordering::SeqCst),
                released.load(Ordering::SeqCst)
            ),
            ("on", 4, 1)
        );
        guard.close();
    }
}

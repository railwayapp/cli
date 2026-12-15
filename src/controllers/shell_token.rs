//! Short-lived tokens for a sandbox's tcp-proxy bridges (`/ws/exec`,
//! `/ws/files`), minted with `generateShellToken`, and a cache for them.
//!
//! tcp-proxy verifies these JWTs itself at each WebSocket upgrade and they are
//! not single-use, so one token authorizes any number of connections until it
//! expires. [`ShellTokens`] keeps one per sandbox and scope, reuses it until a
//! minute before its own lifetime (`exp - iat`) runs out, shares one mint
//! between concurrent callers, and drops a token a dial refused.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use base64::Engine;
use tokio::sync::Mutex;

use crate::client::post_graphql;
use crate::gql::mutations;

/// What a token lets its holder do on the sandbox's bridges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShellScope {
    /// Run commands over `/ws/exec`.
    Shell,
    /// Read files over `/ws/files`.
    FilesRead,
    /// Read and change files over `/ws/files`.
    FilesReadWrite,
}

impl ShellScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shell => "shell",
            Self::FilesRead => "files:read",
            Self::FilesReadWrite => "files:read files:write",
        }
    }
}

/// A cached token stops being handed out this long before it expires, so it
/// is still valid when tcp-proxy checks it at the upgrade.
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);

/// Mint a token for one sandbox with the given scope.
pub async fn mint_shell_token(
    client: &reqwest::Client,
    backboard: String,
    environment_id: &str,
    sandbox_id: &str,
    scope: ShellScope,
) -> Result<String> {
    let res = post_graphql::<mutations::GenerateShellToken, _>(
        client,
        backboard,
        mutations::generate_shell_token::Variables {
            input: mutations::generate_shell_token::ShellTokenInput {
                environment_id: environment_id.to_string(),
                instance_id: sandbox_id.to_string(),
                kind: Some("sandbox".to_string()),
                port: None,
                scope: scope.as_str().to_string(),
                service_id: None,
            },
        },
    )
    .await?;
    Ok(res.generate_shell_token)
}

struct Cached {
    jwt: String,
    reusable_until: Instant,
}

type Slot = Arc<Mutex<Option<Cached>>>;

/// Tokens per (sandbox, scope). Cheap to share behind an `Arc`.
#[derive(Default)]
pub struct ShellTokens {
    slots: std::sync::Mutex<HashMap<(String, ShellScope), Slot>>,
}

impl ShellTokens {
    fn slot(&self, sandbox_id: &str, scope: ShellScope) -> Slot {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots
            .entry((sandbox_id.to_string(), scope))
            .or_default()
            .clone()
    }

    /// The cached token for this sandbox and scope, or a fresh one from
    /// `mint`. Concurrent callers for the same key wait on one mint; a failed
    /// mint caches nothing, so the next caller tries again.
    pub async fn get<F, Fut>(&self, sandbox_id: &str, scope: ShellScope, mint: F) -> Result<String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<String>>,
    {
        let slot = self.slot(sandbox_id, scope);
        let mut cached = slot.lock().await;
        if let Some(entry) = cached.as_ref()
            && entry.reusable_until > Instant::now()
        {
            return Ok(entry.jwt.clone());
        }
        // Measured from before the request, so the window never outlives the
        // token.
        let asked_at = Instant::now();
        let jwt = mint().await?;
        *cached = Some(Cached {
            reusable_until: asked_at + reuse_window(&jwt),
            jwt: jwt.clone(),
        });
        Ok(jwt)
    }

    /// Stop handing out `jwt` (a dial with it was refused). A no-op once the
    /// slot holds a newer token.
    pub async fn evict(&self, sandbox_id: &str, scope: ShellScope, jwt: &str) {
        let slot = self.slot(sandbox_id, scope);
        let mut cached = slot.lock().await;
        if cached.as_ref().is_some_and(|entry| entry.jwt == jwt) {
            *cached = None;
        }
    }
}

/// The token's own lifetime (`exp - iat`) less the margin, so a skewed local
/// clock cannot stretch it. A token that cannot be decoded is used once.
fn reuse_window(jwt: &str) -> Duration {
    let lifetime = || -> Option<u64> {
        let payload = jwt.split('.').nth(1)?;
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload.trim_end_matches('='))
            .ok()?;
        let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let exp = claims.get("exp")?.as_u64()?;
        let iat = claims.get("iat")?.as_u64()?;
        exp.checked_sub(iat)
    };
    lifetime()
        .map(Duration::from_secs)
        .and_then(|d| d.checked_sub(EXPIRY_MARGIN))
        .unwrap_or(Duration::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// An unsigned token with the given lifetime; only its claims are read.
    fn token(lifetime_secs: u64, tag: &str) -> String {
        let enc = |v: serde_json::Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string())
        };
        format!(
            "{}.{}.{}",
            enc(serde_json::json!({ "alg": "none" })),
            enc(serde_json::json!({ "iat": 1000, "exp": 1000 + lifetime_secs, "tag": tag })),
            "sig"
        )
    }

    #[test]
    fn reuse_window_is_lifetime_less_a_minute() {
        assert_eq!(reuse_window(&token(600, "a")), Duration::from_secs(540));
        // Shorter than the margin, or unreadable: used once.
        assert_eq!(reuse_window(&token(30, "a")), Duration::ZERO);
        assert_eq!(reuse_window("not-a-jwt"), Duration::ZERO);
    }

    #[tokio::test]
    async fn reuses_a_live_token_and_shares_one_mint() {
        let tokens = Arc::new(ShellTokens::default());
        let mints = Arc::new(AtomicUsize::new(0));
        let mut joins = Vec::new();
        for _ in 0..8 {
            let tokens = tokens.clone();
            let mints = mints.clone();
            joins.push(tokio::spawn(async move {
                tokens
                    .get("sbx", ShellScope::Shell, || async move {
                        mints.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        Ok(token(600, "one"))
                    })
                    .await
                    .unwrap()
            }));
        }
        for join in joins {
            assert_eq!(join.await.unwrap(), token(600, "one"));
        }
        assert_eq!(mints.load(Ordering::SeqCst), 1);

        // Another scope is its own token.
        let other = tokens
            .get("sbx", ShellScope::FilesRead, || async {
                Ok(token(600, "two"))
            })
            .await
            .unwrap();
        assert_eq!(other, token(600, "two"));
    }

    #[tokio::test]
    async fn an_expired_or_evicted_token_is_minted_again() {
        let tokens = ShellTokens::default();
        // Too short to reuse: every call mints.
        let first = tokens
            .get("sbx", ShellScope::Shell, || async { Ok(token(10, "a")) })
            .await
            .unwrap();
        let second = tokens
            .get("sbx", ShellScope::Shell, || async { Ok(token(600, "b")) })
            .await
            .unwrap();
        assert_ne!(first, second);

        // Evicting a token that is no longer cached changes nothing.
        tokens.evict("sbx", ShellScope::Shell, &first).await;
        let still = tokens
            .get("sbx", ShellScope::Shell, || async { Ok(token(600, "c")) })
            .await
            .unwrap();
        assert_eq!(still, second);

        tokens.evict("sbx", ShellScope::Shell, &second).await;
        let fresh = tokens
            .get("sbx", ShellScope::Shell, || async { Ok(token(600, "d")) })
            .await
            .unwrap();
        assert_eq!(fresh, token(600, "d"));
    }

    #[tokio::test]
    async fn a_failed_mint_caches_nothing() {
        let tokens = ShellTokens::default();
        let failed = tokens
            .get("sbx", ShellScope::Shell, || async {
                Err(anyhow::anyhow!("refused"))
            })
            .await;
        assert!(failed.is_err());
        let ok = tokens
            .get("sbx", ShellScope::Shell, || async { Ok(token(600, "a")) })
            .await
            .unwrap();
        assert_eq!(ok, token(600, "a"));
    }
}

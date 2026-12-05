//! Authentication & authorization facade (`architecture.md` §5).
//!
//! Every credential type (static `yania_sk_*`, OAuth 2.1 `yania_at_*`) is normalised into a
//! [`Principal`]; every access decision goes through [`PolicyEngine`]. There is no user layer:
//! `LocalOwner` is the OS user running the desktop app and short-circuits policy, while a `Bot`
//! is constrained only by its own Allow/Deny rule list.
//!
//! This module owns the `bot_auth.db` store, the in-memory hot cache, OAuth consent resolution
//! and the audit helpers.

pub mod consent;
pub mod crypto;
pub mod oauth;
pub mod policy;
pub mod rate_limit;
pub mod store;

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::auth::consent::{ConsentRegistry, ConsentState};
use crate::auth::crypto::{ct_eq, sha256, sk_prefix};
use crate::auth::oauth::{AuthorizeRequest, BotChoice};
use crate::auth::policy::{AclRule, Action, PolicyEngine, ReadScopeFilter};
use crate::auth::rate_limit::SlidingWindowLimiter;
use crate::auth::store::{AuthStore, BotRecord, OauthTokenRow, SecretKeyRecord};
use crate::error::{Result, YaniaError};
use crate::fs::{is_markdown_rel_path, normalize_rel_path};

/// Attempts allowed per minute for token endpoint failures.
const TOKEN_FAILURES_PER_MINUTE: usize = 10;
/// Dynamic client registrations allowed per minute.
const REGISTRATIONS_PER_MINUTE: usize = 10;
/// Successful credential use refreshes `last_used_at` at most this often.
const TOUCH_THROTTLE: Duration = Duration::from_secs(300);

/// Which credential a bot presented on this request. Never serialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotCredentialKind {
    OAuthToken { token_id: i64 },
    SecretKey { key_id: i64 },
}

/// The two identity kinds of a single-user desktop app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    /// Native GUI in-process calls, or stdio without `--as-bot` (full permissions).
    LocalOwner,
    /// A bot accessing MCP through a static SK or an OAuth 2.1 access token.
    Bot {
        bot_id: i64,
        name: String,
        credential: BotCredentialKind,
    },
}

impl Principal {
    pub fn is_local_owner(&self) -> bool {
        matches!(self, Principal::LocalOwner)
    }

    pub fn is_bot(&self) -> bool {
        matches!(self, Principal::Bot { .. })
    }

    /// Stable key used for `Mcp-Session-Id` ownership binding.
    pub fn key(&self) -> String {
        match self {
            Principal::LocalOwner => "owner".to_string(),
            Principal::Bot { bot_id, .. } => format!("bot:{bot_id}"),
        }
    }

    /// Bot id for ACL lookups (`None` for the local owner).
    pub fn acl_subject(&self) -> Option<i64> {
        match self {
            Principal::LocalOwner => None,
            Principal::Bot { bot_id, .. } => Some(*bot_id),
        }
    }

    pub fn describe(&self) -> (&'static str, String) {
        match self {
            Principal::LocalOwner => ("owner", "local".to_string()),
            Principal::Bot { bot_id, .. } => ("bot", bot_id.to_string()),
        }
    }
}

/// Principal attached to an incoming HTTP request by the transport layer.
#[derive(Debug, Clone)]
pub struct RequestPrincipal(pub Principal);

/// Safe bot summary for the native management UI (never contains key hashes or raw keys).
#[derive(Debug, Clone, Serialize)]
pub struct BotView {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub disabled: bool,
}

impl From<&BotRecord> for BotView {
    fn from(b: &BotRecord) -> Self {
        Self {
            id: b.id,
            name: b.name.clone(),
            description: b.description.clone(),
            disabled: b.disabled,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PermissionSummary {
    pub effect: String,
    pub scope_type: String,
    pub scope_path: String,
    pub can_read: bool,
    pub can_write: bool,
    pub can_delete: bool,
}

impl From<&AclRule> for PermissionSummary {
    fn from(r: &AclRule) -> Self {
        Self {
            effect: r.effect.as_str().to_string(),
            scope_type: r.scope.type_str().to_string(),
            scope_path: r.scope.path().to_string(),
            can_read: r.can_read,
            can_write: r.can_write,
            can_delete: r.can_delete,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ConsentDecision {
    Approve {
        bot: BotChoice,
        /// `None` when binding an existing bot: the original rules are preserved.
        rules: Option<Vec<AclRule>>,
    },
    Deny,
}

#[derive(Default)]
struct AuthCache {
    /// `bot_id -> disabled`.
    bots: HashMap<i64, bool>,
    acls: HashMap<i64, Vec<AclRule>>,
}

/// Central authentication/authorization service.
pub struct AuthService {
    store: Arc<AuthStore>,
    access_token_ttl_secs: u64,
    refresh_token_ttl_secs: u64,
    max_oauth_clients: usize,
    consents: ConsentRegistry,
    cache: RwLock<AuthCache>,
    token_limiter: SlidingWindowLimiter,
    register_limiter: SlidingWindowLimiter,
    touch_throttle: std::sync::Mutex<HashMap<String, Instant>>,
}

impl AuthService {
    /// Open `bot_auth.db`, initialise caches and the pending-consent registry.
    pub fn open(
        db_file: &std::path::Path,
        access_token_ttl_secs: u64,
        refresh_token_ttl_secs: u64,
        max_oauth_clients: usize,
    ) -> Result<Arc<Self>> {
        let service = Arc::new(Self {
            store: Arc::new(AuthStore::open(db_file)?),
            access_token_ttl_secs,
            refresh_token_ttl_secs,
            max_oauth_clients,
            consents: ConsentRegistry::new(),
            cache: RwLock::new(AuthCache::default()),
            token_limiter: SlidingWindowLimiter::new(
                Duration::from_secs(60),
                TOKEN_FAILURES_PER_MINUTE,
            ),
            register_limiter: SlidingWindowLimiter::new(
                Duration::from_secs(60),
                REGISTRATIONS_PER_MINUTE,
            ),
            touch_throttle: std::sync::Mutex::new(HashMap::new()),
        });
        service.reload_all_acl()?;
        Ok(service)
    }

    pub fn store(&self) -> &Arc<AuthStore> {
        &self.store
    }

    pub fn consents(&self) -> &ConsentRegistry {
        &self.consents
    }

    pub fn token_limiter(&self) -> &SlidingWindowLimiter {
        &self.token_limiter
    }

    pub fn register_limiter(&self) -> &SlidingWindowLimiter {
        &self.register_limiter
    }

    pub fn access_token_ttl_secs(&self) -> u64 {
        self.access_token_ttl_secs
    }

    pub fn refresh_token_ttl_secs(&self) -> u64 {
        self.refresh_token_ttl_secs
    }

    pub fn max_oauth_clients(&self) -> usize {
        self.max_oauth_clients
    }

    // ----- credential authentication --------------------------------------

    /// Authenticate `Authorization: Bearer <token>` as a static SK or OAuth access token.
    pub fn authenticate_bearer(&self, token: &str) -> Result<Principal> {
        let token = token.trim();
        if token.is_empty() {
            return Err(YaniaError::Unauthorized("missing bearer token".into()));
        }
        if token.starts_with("yania_sk_") {
            self.authenticate_secret_key(token)
        } else if token.starts_with("yania_at_") {
            self.authenticate_access_token(token)
        } else {
            Err(YaniaError::Unauthorized("unrecognized bearer token".into()))
        }
    }

    fn authenticate_secret_key(&self, token: &str) -> Result<Principal> {
        let prefix = sk_prefix(token);
        if prefix.is_empty() {
            return Err(YaniaError::Unauthorized("malformed secret key".into()));
        }
        let digest = sha256(token.as_bytes());
        let candidates = self.store.find_secret_keys_by_prefix(&prefix)?;
        // The full 256-bit secret is compared in constant time against every candidate sharing
        // the public 8-character prefix.
        let Some((lookup, _stored_hash)) = candidates
            .into_iter()
            .find(|(_, stored)| ct_eq(&digest, stored))
        else {
            return Err(YaniaError::Unauthorized("invalid secret key".into()));
        };
        if lookup.revoked_at.is_some() {
            return Err(YaniaError::Unauthorized("secret key revoked".into()));
        }
        if lookup
            .expires_at
            .is_some_and(|exp| exp <= store::now_secs())
        {
            return Err(YaniaError::Unauthorized("secret key expired".into()));
        }
        if lookup.bot_disabled {
            return Err(YaniaError::Unauthorized("bot disabled".into()));
        }
        self.touch_once(&format!("sk:{}", lookup.key_id), || {
            self.store.touch_secret_key(lookup.key_id)
        });
        Ok(Principal::Bot {
            bot_id: lookup.bot_id,
            name: lookup.bot_name,
            credential: BotCredentialKind::SecretKey {
                key_id: lookup.key_id,
            },
        })
    }

    fn authenticate_access_token(&self, token: &str) -> Result<Principal> {
        let digest = sha256(token.as_bytes());
        let Some(row) = self.store.find_oauth_access(&digest)? else {
            return Err(YaniaError::Unauthorized("invalid access token".into()));
        };
        if row.revoked_at.is_some() {
            return Err(YaniaError::Unauthorized("access token revoked".into()));
        }
        if row.access_expires_at <= store::now_secs() {
            return Err(YaniaError::Unauthorized("access token expired".into()));
        }
        if row.bot_disabled {
            return Err(YaniaError::Unauthorized("bot disabled".into()));
        }
        self.touch_once(&format!("oauth:{}", row.id), || {
            self.store.touch_oauth_access(row.id)
        });
        Ok(Principal::Bot {
            bot_id: row.bot_id,
            name: row.bot_name,
            credential: BotCredentialKind::OAuthToken { token_id: row.id },
        })
    }

    /// Avoid writing `last_used_at` on every request of a hot MCP session.
    fn touch_once(&self, key: &str, touch: impl FnOnce() -> Result<()>) {
        let now = Instant::now();
        let mut map = self
            .touch_throttle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map
            .get(key)
            .is_some_and(|last| now.duration_since(*last) < TOUCH_THROTTLE)
        {
            return;
        }
        map.insert(key.to_string(), now);
        drop(map);
        let _ = touch();
    }

    /// Principal used by stdio when `--as-bot <bot_id>` is supplied.
    pub fn bot_principal(&self, bot_id: i64) -> Result<Principal> {
        let bot = self
            .store
            .get_bot(bot_id)?
            .ok_or_else(|| YaniaError::NotFound(format!("bot id={bot_id}")))?;
        if bot.disabled {
            return Err(YaniaError::Forbidden("bot is disabled".into()));
        }
        Ok(Principal::Bot {
            bot_id: bot.id,
            name: bot.name,
            credential: BotCredentialKind::SecretKey { key_id: 0 },
        })
    }

    // ----- policy ----------------------------------------------------------

    pub fn rules_for(&self, principal: &Principal) -> Vec<AclRule> {
        match principal {
            Principal::LocalOwner => Vec::new(),
            Principal::Bot { bot_id, .. } => self
                .cache
                .read()
                .map(|c| c.acls.get(bot_id).cloned().unwrap_or_default())
                .unwrap_or_default(),
        }
    }

    pub fn can(&self, principal: &Principal, rel_path: &str, action: Action) -> bool {
        if principal.is_local_owner() {
            return true;
        }
        let Ok(norm) = normalize_rel_path(rel_path) else {
            return false;
        };
        if !is_markdown_rel_path(&norm) {
            return false;
        }
        let Principal::Bot { bot_id, .. } = principal else {
            return true;
        };
        let cache = match self.cache.read() {
            Ok(c) => c,
            Err(e) => e.into_inner(),
        };
        if cache.bots.get(bot_id).copied().unwrap_or(true) {
            // Unknown or disabled bots are denied. `unwrap_or(true)` fails closed for stale ids.
            return false;
        }
        let rules = cache.acls.get(bot_id).map(Vec::as_slice).unwrap_or(&[]);
        PolicyEngine::is_allowed(rules, &norm, action)
    }

    pub fn read_scope(&self, principal: &Principal) -> ReadScopeFilter {
        match principal {
            Principal::LocalOwner => ReadScopeFilter::unrestricted(),
            Principal::Bot { bot_id, .. } => {
                let cache = match self.cache.read() {
                    Ok(c) => c,
                    Err(e) => e.into_inner(),
                };
                if cache.bots.get(bot_id).copied().unwrap_or(true) {
                    return ReadScopeFilter::deny_everything();
                }
                let rules = cache.acls.get(bot_id).map(Vec::as_slice).unwrap_or(&[]);
                ReadScopeFilter::from_rules(rules)
            }
        }
    }

    pub fn audit(&self, principal: &Principal, action: &str, target: &str, result: &str) {
        let (actor_type, actor_id) = principal.describe();
        let _ = self
            .store
            .audit(actor_type, &actor_id, action, target, result);
    }

    // ----- cache reload ----------------------------------------------------

    pub fn reload_all_acl(&self) -> Result<()> {
        let bots = self.store.list_bots()?;
        let acls = self.store.load_all_acl()?;
        let mut cache = self.cache.write().unwrap_or_else(|e| e.into_inner());
        cache.bots = bots.into_iter().map(|b| (b.id, b.disabled)).collect();
        cache.acls.clear();
        for (bot_id, rule) in acls {
            cache.acls.entry(bot_id).or_default().push(rule);
        }
        Ok(())
    }

    pub fn reload_bot(&self, bot_id: i64) -> Result<()> {
        let bot = self.store.get_bot(bot_id)?;
        let rules = self.store.get_acl(bot_id)?;
        let mut cache = self.cache.write().unwrap_or_else(|e| e.into_inner());
        match bot {
            Some(bot) => {
                cache.bots.insert(bot_id, bot.disabled);
                cache.acls.insert(bot_id, rules);
            }
            None => {
                cache.bots.remove(&bot_id);
                cache.acls.remove(&bot_id);
            }
        }
        Ok(())
    }

    // ----- bot / SK / ACL management (LocalOwner only, enforced by callers) --

    pub fn list_bots(&self) -> Result<Vec<BotView>> {
        Ok(self.store.list_bots()?.iter().map(BotView::from).collect())
    }

    pub fn get_bot(&self, bot_id: i64) -> Result<Option<BotView>> {
        Ok(self.store.get_bot(bot_id)?.as_ref().map(BotView::from))
    }

    pub fn create_bot(&self, name: &str, description: &str) -> Result<BotRecord> {
        let name = name.trim();
        if name.is_empty() {
            return Err(YaniaError::Config("bot name must not be empty".into()));
        }
        let bot = self.store.create_bot(name, description.trim())?;
        self.reload_bot(bot.id)?;
        Ok(bot)
    }

    pub fn update_bot(
        &self,
        bot_id: i64,
        name: Option<&str>,
        description: Option<&str>,
        disabled: Option<bool>,
    ) -> Result<()> {
        if name.is_some_and(|n| n.trim().is_empty()) {
            return Err(YaniaError::Config("bot name must not be empty".into()));
        }
        self.store.update_bot(bot_id, name, description, disabled)?;
        self.reload_bot(bot_id)
    }

    pub fn delete_bot(&self, bot_id: i64) -> Result<()> {
        self.store.delete_bot(bot_id)?;
        self.reload_bot(bot_id)
    }

    pub fn get_bot_acl(&self, bot_id: i64) -> Result<Vec<AclRule>> {
        self.store.get_acl(bot_id)
    }

    pub fn set_bot_acl(&self, bot_id: i64, rules: &[AclRule]) -> Result<()> {
        if self.store.get_bot(bot_id)?.is_none() {
            return Err(YaniaError::NotFound(format!("bot id={bot_id}")));
        }
        self.store.replace_acl(bot_id, rules)?;
        self.reload_bot(bot_id)
    }

    /// Create a static SK and return its **one-time plaintext** plus the stored metadata.
    pub fn create_secret_key(&self, bot_id: i64, name: &str) -> Result<(String, SecretKeyRecord)> {
        if self.store.get_bot(bot_id)?.is_none() {
            return Err(YaniaError::NotFound(format!("bot id={bot_id}")));
        }
        let full_key = crypto::generate_secret_key();
        let prefix = sk_prefix(&full_key);
        let hash = sha256(full_key.as_bytes());
        let record = self
            .store
            .create_secret_key(bot_id, name, &prefix, &hash, None)?;
        Ok((full_key, record))
    }

    pub fn list_secret_keys(&self, bot_id: i64) -> Result<Vec<SecretKeyRecord>> {
        self.store.list_secret_keys(bot_id)
    }

    pub fn revoke_secret_key(&self, bot_id: i64, key_id: i64) -> Result<()> {
        self.store.revoke_secret_key(bot_id, key_id)
    }

    pub fn list_bot_tokens(&self, bot_id: i64) -> Result<Vec<OauthTokenRow>> {
        self.store.list_bot_oauth_tokens(bot_id)
    }

    pub fn revoke_bot_token(&self, bot_id: i64, token_id: i64) -> Result<()> {
        let tokens = self.store.list_bot_oauth_tokens(bot_id)?;
        if !tokens.iter().any(|t| t.id == token_id) {
            return Err(YaniaError::NotFound(format!("token id={token_id}")));
        }
        self.store.revoke_oauth_token(token_id)?;
        self.consents.notify_bot_tokens_changed(bot_id);
        Ok(())
    }

    /// Tell the native layer that a bot's token list changed. Called after token issuance and
    /// revocation so the management window refreshes immediately, including tokens minted by an
    /// OAuth client through `/oauth/token` rather than by the GUI.
    pub(crate) fn notify_bot_tokens_changed(&self, bot_id: i64) {
        self.consents.notify_bot_tokens_changed(bot_id);
    }

    pub fn list_audit(&self, limit: usize, offset: usize) -> Result<Vec<store::AuditLogRow>> {
        self.store.list_audit(limit, offset)
    }

    // ----- OAuth consent state machine -------------------------------------

    /// Resolve a pending consent exactly once.
    ///
    /// The first caller atomically transitions `Pending -> Resolving`; any concurrent or later
    /// caller gets [`YaniaError::Conflict`] (HTTP 409). Grant failures release the claim so the
    /// user may retry from the native window.
    pub fn resolve_consent(&self, consent_id: &str, decision: ConsentDecision) -> Result<String> {
        let Some(request) = self.consents.request(consent_id) else {
            return Err(YaniaError::NotFound(format!("consent id={consent_id}")));
        };
        if !self.consents.begin_resolve(consent_id) {
            return Err(YaniaError::Conflict(
                "consent has already been resolved or is being resolved".into(),
            ));
        }

        let authorize = AuthorizeRequest {
            client_id: request.client_id.clone(),
            client_name: request.client_name.clone(),
            redirect_uri: request.redirect_uri.clone(),
            state: request.state.clone(),
            code_challenge: request.code_challenge.clone(),
            suggested_scopes: request.suggested_scopes.clone(),
        };
        let outcome = match decision {
            ConsentDecision::Deny => Ok(self.deny_consent(&authorize).redirect_url),
            ConsentDecision::Approve { bot, rules } => self
                .grant_consent(&authorize, bot, rules.as_deref())
                .map(|resolution| resolution.redirect_url),
        };

        match outcome {
            Ok(url) => {
                let resolved = self.consents.resolve(
                    consent_id,
                    ConsentState::Resolved {
                        redirect_url: url.clone(),
                    },
                );
                if !resolved {
                    return Err(YaniaError::Conflict(
                        "consent state changed concurrently".into(),
                    ));
                }
                Ok(url)
            }
            Err(err) => {
                self.consents.release_resolve(consent_id);
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::policy::{Effect, ScopeType};

    fn service() -> (tempfile::TempDir, Arc<AuthService>) {
        let dir = tempfile::tempdir().unwrap();
        let svc = AuthService::open(
            &dir.path().join(store::AUTH_DB_FILE),
            900,
            30 * 24 * 3600,
            128,
        )
        .unwrap();
        (dir, svc)
    }

    #[test]
    fn local_owner_short_circuits_and_bots_default_deny() {
        let (_dir, svc) = service();
        assert!(svc.can(&Principal::LocalOwner, "any/thing.md", Action::Delete));
        let bot = svc.create_bot("agent", "").unwrap();
        let principal = svc.bot_principal(bot.id).unwrap();
        assert!(!svc.can(&principal, "docs/a.md", Action::Read));
        svc.set_bot_acl(
            bot.id,
            &[AclRule::new(
                ScopeType::Group("docs".into()),
                true,
                false,
                false,
            )],
        )
        .unwrap();
        assert!(svc.can(&principal, "docs/a.md", Action::Read));
        assert!(!svc.can(&principal, "docs/a.md", Action::Write));
        assert!(!svc.can(&principal, "other.md", Action::Read));
        // Deny always wins over a broader allow.
        svc.set_bot_acl(
            bot.id,
            &[
                AclRule::new(ScopeType::All, true, false, false),
                AclRule::with_effect(
                    Effect::Deny,
                    ScopeType::Group("secret".into()),
                    true,
                    false,
                    false,
                ),
            ],
        )
        .unwrap();
        assert!(svc.can(&principal, "open.md", Action::Read));
        assert!(!svc.can(&principal, "secret/x.md", Action::Read));
        assert!(!svc.can(&principal, "secret.md", Action::Read));
    }

    #[test]
    fn secret_key_roundtrip_and_revocation() {
        let (_dir, svc) = service();
        let bot = svc.create_bot("cursor", "").unwrap();
        let (raw, record) = svc.create_secret_key(bot.id, "laptop").unwrap();
        assert!(raw.starts_with("yania_sk_"));
        let principal = svc.authenticate_bearer(&raw).unwrap();
        assert_eq!(principal.key(), format!("bot:{}", bot.id));
        assert!(matches!(
            principal,
            Principal::Bot {
                credential: BotCredentialKind::SecretKey { key_id },
                ..
            } if key_id == record.id
        ));
        // Wrong but prefix-matching token must fail.
        let mut tampered = raw.clone();
        tampered.pop();
        tampered.push(if raw.ends_with('A') { 'B' } else { 'A' });
        assert!(svc.authenticate_bearer(&tampered).is_err());

        svc.revoke_secret_key(bot.id, record.id).unwrap();
        assert!(svc.authenticate_bearer(&raw).is_err());
    }

    #[test]
    fn disabling_a_bot_revokes_credentials_immediately() {
        let (_dir, svc) = service();
        let bot = svc.create_bot("cursor", "").unwrap();
        let (raw, _) = svc.create_secret_key(bot.id, "laptop").unwrap();
        assert!(svc.authenticate_bearer(&raw).is_ok());
        svc.update_bot(bot.id, None, None, Some(true)).unwrap();
        assert!(svc.authenticate_bearer(&raw).is_err());
        assert!(svc.bot_principal(bot.id).is_err());
    }
}

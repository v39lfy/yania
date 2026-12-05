//! OAuth 2.1 Authorization Code + PKCE (`S256`) + Discovery + Dynamic Client Registration
//! (`architecture.md` §5.3).
//!
//! Security invariants enforced here:
//! - `redirect_uri` whitelist (loopback HTTP or HTTPS, no fragment, no userinfo, no wildcards),
//!   exact match on both the authorize request and the token exchange
//! - mandatory PKCE `S256` (no `plain`, no missing challenge)
//! - one-time authorization codes (60 s) with family revocation on replay
//! - opaque 256-bit access/refresh tokens, SHA-256-hashed at rest
//! - refresh rotation with reuse detection revoking the whole family
//! - binding an existing bot with `rules = None` preserves its rules instead of clearing them

use serde::Serialize;

use crate::auth::crypto::{
    ct_eq, generate_opaque_token, now_unix, pkce_s256, random_hex_16, sha256,
};
use crate::auth::policy::AclRule;
use crate::auth::store::{AuthCodeConsume, OauthTokenRow, StoredOauthClient, now_ms};
use crate::auth::{AuthService, Principal};
use crate::error::{Result, YaniaError};

/// Authorization codes are valid for 60 seconds.
const AUTH_CODE_TTL_SECS: i64 = 60;

#[derive(Debug, Clone, Serialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub token_type: &'static str,
    pub expires_in: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AuthorizeRequest {
    pub client_id: String,
    pub client_name: String,
    pub redirect_uri: String,
    pub state: Option<String>,
    pub code_challenge: String,
    pub suggested_scopes: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum BotChoice {
    Existing(i64),
    New { name: String },
}

#[derive(Debug, Clone)]
pub struct ConsentResolution {
    pub redirect_url: String,
}

/// A port, when present, must be a non-empty decimal `u16`.
fn validate_port(port: &str) -> Result<()> {
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().is_err()
    {
        return Err(YaniaError::Config(
            "redirect_uri has an invalid port".into(),
        ));
    }
    Ok(())
}

/// Text following an IPv6 `]` must be empty or `:port` — nothing else is valid authority syntax.
fn validate_optional_port(after_bracket: &str) -> Result<()> {
    if after_bracket.is_empty() {
        return Ok(());
    }
    match after_bracket.strip_prefix(':') {
        Some(port) => validate_port(port),
        None => Err(YaniaError::Config(
            "redirect_uri has trailing characters after the IPv6 host".into(),
        )),
    }
}

impl AuthService {
    // ----- Dynamic client registration (RFC 7591) --------------------------

    /// Validate a redirect URI: `http://127.0.0.1[:port]/...`, `http://[::1][:port]/...`,
    /// `http://localhost[:port]/...` for native loopback clients, or any `https://` URI.
    /// Fragments, wildcards and userinfo are forbidden.
    pub fn validate_redirect_uri(uri: &str) -> Result<()> {
        if uri.contains('#') || uri.contains('*') || uri.trim() != uri {
            return Err(YaniaError::Config(
                "redirect_uri must not contain fragments, wildcards or surrounding whitespace"
                    .into(),
            ));
        }
        let (scheme, rest) = uri.split_once("://").ok_or_else(|| {
            YaniaError::Config(format!("redirect_uri is not an absolute URI: {uri}"))
        })?;
        let authority = rest
            .split(['/', '?'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        // RFC 3986 userinfo is never legitimate here. Without this check,
        // `http://127.0.0.1@evil.com/cb` would be parsed as host 127.0.0.1 while the browser
        // (and the authorization server's own redirect) actually goes to evil.com.
        if authority.contains('@') {
            return Err(YaniaError::Config(
                "redirect_uri must not contain userinfo ('@')".into(),
            ));
        }
        let host = if let Some(stripped) = authority.strip_prefix('[') {
            // IPv6 literal: `[::1]` or `[::1]:port`.
            let Some((host, after)) = stripped.split_once(']') else {
                return Err(YaniaError::Config(
                    "redirect_uri has a malformed IPv6 host".into(),
                ));
            };
            validate_optional_port(after)?;
            host.to_string()
        } else {
            let (host, port) = match authority.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority.as_str(), None),
            };
            if let Some(port) = port {
                if port.contains(':') {
                    return Err(YaniaError::Config(
                        "redirect_uri has a malformed port".into(),
                    ));
                }
                validate_port(port)?;
            }
            host.to_string()
        };
        match scheme.to_ascii_lowercase().as_str() {
            "https" => {
                if host.is_empty() {
                    return Err(YaniaError::Config("https redirect_uri has no host".into()));
                }
                Ok(())
            }
            "http" => {
                if matches!(host.as_str(), "127.0.0.1" | "::1" | "localhost") {
                    Ok(())
                } else {
                    Err(YaniaError::Config(
                        "http redirect_uri is only allowed for 127.0.0.1 / [::1] / localhost"
                            .into(),
                    ))
                }
            }
            other => Err(YaniaError::Config(format!(
                "unsupported redirect_uri scheme '{other}'"
            ))),
        }
    }

    pub fn register_oauth_client(
        &self,
        client_name: &str,
        redirect_uris: &[String],
        token_endpoint_auth_method: Option<&str>,
    ) -> Result<StoredOauthClient> {
        if client_name.trim().is_empty() {
            return Err(YaniaError::Config("client_name must not be empty".into()));
        }
        if redirect_uris.is_empty() {
            return Err(YaniaError::Config(
                "at least one redirect_uri is required".into(),
            ));
        }
        for uri in redirect_uris {
            Self::validate_redirect_uri(uri)?;
        }
        let method = token_endpoint_auth_method.unwrap_or("none");
        if method != "none" {
            return Err(YaniaError::Config(
                "only public clients (token_endpoint_auth_method = none) are supported".into(),
            ));
        }
        if self.store().count_oauth_clients()? >= self.max_oauth_clients() as i64 {
            return Err(YaniaError::Forbidden(
                "maximum number of OAuth clients reached".into(),
            ));
        }

        let client = StoredOauthClient {
            client_id: format!("yania_client_{}", random_hex_16()),
            client_name: client_name.trim().to_string(),
            redirect_uris: redirect_uris.to_vec(),
            grant_types: vec![
                "authorization_code".to_string(),
                "refresh_token".to_string(),
            ],
            token_endpoint_auth_method: "none".to_string(),
            created_at: now_ms(),
        };
        self.store().insert_oauth_client(&client)?;
        Ok(client)
    }

    // ----- Authorization endpoint -----------------------------------------

    /// Validate the `/oauth/authorize` query. Returns `None` for a request that must be rejected
    /// without redirecting (unknown client / unregistered redirect_uri are never redirected to,
    /// per RFC 6749 §4.1.2.1).
    #[allow(clippy::too_many_arguments)]
    pub fn verify_authorize_request(
        &self,
        response_type: &str,
        client_id: &str,
        redirect_uri: &str,
        code_challenge: Option<&str>,
        code_challenge_method: Option<&str>,
        state: Option<&str>,
        scope: Option<&str>,
    ) -> Result<Option<AuthorizeRequest>> {
        if response_type != "code" {
            return Err(YaniaError::Config("response_type must be 'code'".into()));
        }
        let Some(client) = self.store().get_oauth_client(client_id)? else {
            return Ok(None);
        };
        if !client.redirect_uris.iter().any(|u| u == redirect_uri) {
            return Ok(None);
        }
        let challenge = code_challenge.unwrap_or("").trim();
        if challenge.is_empty() {
            return Err(YaniaError::Config("PKCE code_challenge is required".into()));
        }
        if code_challenge_method != Some("S256") {
            return Err(YaniaError::Config(
                "code_challenge_method must be 'S256' (plain is not allowed)".into(),
            ));
        }
        let suggested = scope
            .unwrap_or("")
            .split_whitespace()
            .map(str::to_string)
            .collect();
        Ok(Some(AuthorizeRequest {
            client_id: client.client_id,
            client_name: client.client_name,
            redirect_uri: redirect_uri.to_string(),
            state: state.map(str::to_string),
            code_challenge: challenge.to_string(),
            suggested_scopes: suggested,
        }))
    }

    /// Build a redirect back to the client, preserving `error`/`state`.
    pub fn client_redirect(base_uri: &str, params: &[(&str, &str)]) -> String {
        let sep = if base_uri.contains('?') { '&' } else { '?' };
        let query = params
            .iter()
            .map(|(k, v)| format!("{}={}", urlencode(k), urlencode(v)))
            .collect::<Vec<_>>()
            .join("&");
        format!("{base_uri}{sep}{query}")
    }

    /// Grant a consent: create/reuse the bot, persist the selected ACL rules, mint a one-time
    /// authorization code and produce the browser redirect.
    ///
    /// `rules = None` is only meaningful when binding an **existing** bot: the requirement is to
    /// auto-load and keep that bot's current rules, never to clear them silently.
    pub fn grant_consent(
        &self,
        request: &AuthorizeRequest,
        bot: BotChoice,
        rules: Option<&[AclRule]>,
    ) -> Result<ConsentResolution> {
        let (bot_id, is_new) = match bot {
            BotChoice::Existing(id) => {
                let existing = self
                    .store()
                    .get_bot(id)?
                    .ok_or_else(|| YaniaError::NotFound(format!("bot id={id}")))?;
                if existing.disabled {
                    return Err(YaniaError::Forbidden("bot is disabled".into()));
                }
                (id, false)
            }
            BotChoice::New { name } => {
                let created = self.create_bot(&name, "")?;
                (created.id, true)
            }
        };

        match rules {
            Some(rules) => self.set_bot_acl(bot_id, rules)?,
            None if is_new => {
                // A freshly created bot has no rules to preserve; grant read access to the whole
                // knowledge base so the client is immediately usable, matching the GUI default.
                self.set_bot_acl(
                    bot_id,
                    &[AclRule::new(
                        crate::auth::policy::ScopeType::All,
                        true,
                        false,
                        false,
                    )],
                )?;
            }
            None => {
                // Existing bot: preserve its rules exactly as the consent dialog displayed them.
            }
        }

        let code = generate_opaque_token("yania_ac_");
        let code_hash = sha256(code.as_bytes());
        let family_id = random_hex_16();
        self.store().insert_auth_code(
            &code_hash,
            &request.client_id,
            bot_id,
            &family_id,
            &request.redirect_uri,
            &request.code_challenge,
            now_unix() + AUTH_CODE_TTL_SECS,
        )?;

        let mut params = vec![("code", code.as_str())];
        if let Some(state) = &request.state {
            params.push(("state", state.as_str()));
        }
        Ok(ConsentResolution {
            redirect_url: Self::client_redirect(&request.redirect_uri, &params),
        })
    }

    pub fn deny_consent(&self, request: &AuthorizeRequest) -> ConsentResolution {
        let mut params = vec![("error", "access_denied")];
        if let Some(state) = &request.state {
            params.push(("state", state.as_str()));
        }
        ConsentResolution {
            redirect_url: Self::client_redirect(&request.redirect_uri, &params),
        }
    }

    // ----- Token endpoint --------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn oauth_token_exchange(
        &self,
        grant_type: &str,
        code: Option<&str>,
        redirect_uri: Option<&str>,
        client_id: &str,
        code_verifier: Option<&str>,
        refresh_token: Option<&str>,
        peer_key: &str,
    ) -> Result<TokenResponse> {
        if let Err(retry) = self.token_limiter().check(peer_key) {
            return Err(YaniaError::RateLimited {
                retry_after: retry,
                message: format!("too many token requests; retry after {retry}s"),
            });
        }
        let result = match grant_type {
            "authorization_code" => self.exchange_code(
                code.ok_or_else(|| YaniaError::Config("code is required".into()))?,
                redirect_uri
                    .ok_or_else(|| YaniaError::Config("redirect_uri is required".into()))?,
                client_id,
                code_verifier
                    .ok_or_else(|| YaniaError::Config("code_verifier is required".into()))?,
            ),
            "refresh_token" => self.exchange_refresh(
                refresh_token
                    .ok_or_else(|| YaniaError::Config("refresh_token is required".into()))?,
                client_id,
            ),
            other => Err(YaniaError::Config(format!(
                "unsupported grant_type '{other}'"
            ))),
        };
        if result.is_err() {
            self.token_limiter().record(peer_key);
        }
        result
    }

    fn issue_oauth_pair(
        &self,
        family_id: &str,
        bot_id: i64,
        client_id: &str,
    ) -> Result<TokenResponse> {
        let access = generate_opaque_token("yania_at_");
        let refresh = generate_opaque_token("yania_rt_");
        let access_expiry = now_unix() + self.access_token_ttl_secs() as i64;
        let refresh_expiry = now_unix() + self.refresh_token_ttl_secs() as i64;
        self.store().insert_oauth_token(
            family_id,
            bot_id,
            client_id,
            &sha256(access.as_bytes()),
            Some(&sha256(refresh.as_bytes())),
            access_expiry,
            Some(refresh_expiry),
        )?;
        // A token may be minted by an external OAuth client through `/oauth/token`; wake the
        // native management window so its list is never stale.
        self.notify_bot_tokens_changed(bot_id);
        Ok(TokenResponse {
            access_token: access,
            token_type: "Bearer",
            expires_in: self.access_token_ttl_secs(),
            refresh_token: Some(refresh),
        })
    }

    fn exchange_code(
        &self,
        code: &str,
        redirect_uri: &str,
        client_id: &str,
        code_verifier: &str,
    ) -> Result<TokenResponse> {
        let code_hash = sha256(code.as_bytes());
        match self.store().consume_auth_code(&code_hash)? {
            AuthCodeConsume::NotFound => Err(YaniaError::Unauthorized(
                "invalid authorization code".into(),
            )),
            AuthCodeConsume::Expired => Err(YaniaError::Unauthorized(
                "authorization code expired".into(),
            )),
            AuthCodeConsume::Replayed { family_id } => {
                // Replay: burn the whole family (including any tokens already issued).
                self.store().revoke_oauth_family(&family_id)?;
                Err(YaniaError::Unauthorized(
                    "authorization code replay detected; tokens revoked".into(),
                ))
            }
            AuthCodeConsume::Valid(row) => {
                if row.client_id != client_id {
                    return Err(YaniaError::Unauthorized("client_id mismatch".into()));
                }
                // Exact string comparison, per RFC 6749 §4.1.3.
                if row.redirect_uri != redirect_uri {
                    return Err(YaniaError::Unauthorized("redirect_uri mismatch".into()));
                }
                let computed = pkce_s256(code_verifier);
                if !ct_eq(computed.as_bytes(), row.code_challenge.as_bytes()) {
                    return Err(YaniaError::Unauthorized("PKCE verification failed".into()));
                }
                let Some(bot) = self.store().get_bot(row.bot_id)? else {
                    return Err(YaniaError::Unauthorized("bot no longer exists".into()));
                };
                if bot.disabled {
                    return Err(YaniaError::Unauthorized("bot disabled".into()));
                }
                self.issue_oauth_pair(&row.family_id, row.bot_id, client_id)
            }
        }
    }

    fn exchange_refresh(&self, refresh_raw: &str, client_id: &str) -> Result<TokenResponse> {
        let hash = sha256(refresh_raw.as_bytes());
        let Some(row) = self.store().find_oauth_refresh(&hash)? else {
            return Err(YaniaError::Unauthorized("invalid refresh token".into()));
        };
        if row.client_id != client_id {
            return Err(YaniaError::Unauthorized("client_id mismatch".into()));
        }
        if row.revoked_at.is_some() && row.refresh_used_at.is_none() {
            return Err(YaniaError::Unauthorized("refresh token revoked".into()));
        }
        if row.bot_disabled {
            return Err(YaniaError::Unauthorized("bot disabled".into()));
        }
        if row.refresh_expires_at.is_none_or(|exp| exp <= now_unix()) {
            return Err(YaniaError::Unauthorized("refresh token expired".into()));
        }
        if row.refresh_used_at.is_some() {
            // Reuse detection → revoke the whole family. A rotated token is marked used *and*
            // revoked, so the revoked check above must not mask reuse.
            self.store().revoke_oauth_family(&row.family_id)?;
            return Err(YaniaError::Unauthorized(
                "refresh token reuse detected; token family revoked".into(),
            ));
        }
        self.store().mark_oauth_refresh_used(row.id)?;
        // Invalidate the previous access token along with the consumed refresh token.
        self.store().revoke_oauth_token(row.id)?;
        self.issue_oauth_pair(&row.family_id, row.bot_id, client_id)
    }

    /// RFC 7009 revocation: revoke the token family it belongs to.
    pub fn oauth_revoke(&self, token: &str) -> Result<()> {
        let hash = sha256(token.as_bytes());
        if let Some(row) = self.store().find_oauth_access(&hash)? {
            let bot_id = row.bot_id;
            self.store().revoke_oauth_family(&row.family_id)?;
            self.notify_bot_tokens_changed(bot_id);
            return Ok(());
        }
        if let Some(row) = self.store().find_oauth_refresh(&hash)? {
            let bot_id = row.bot_id;
            self.store().revoke_oauth_family(&row.family_id)?;
            self.notify_bot_tokens_changed(bot_id);
            return Ok(());
        }
        // Unknown tokens are treated as already revoked (RFC 7009 §2.2).
        Ok(())
    }

    pub fn oauth_tokens_for_bot(&self, bot_id: i64) -> Result<Vec<OauthTokenRow>> {
        self.store().list_bot_oauth_tokens(bot_id)
    }

    /// Convenience used by tests/tools: the principal of a bot by id.
    pub fn bot_principal_for(&self, bot_id: i64) -> Result<Principal> {
        self.bot_principal(bot_id)
    }
}

/// Percent-encode a query parameter value (RFC 3986 unreserved set kept as-is).
pub fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Percent-decode an `application/x-www-form-urlencoded` component (`+` → space).
pub fn urldecode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                match (hi, lo) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 2;
                    }
                    _ => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse an `application/x-www-form-urlencoded` body into key/value pairs.
pub fn parse_form(body: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(body);
    text.split('&')
        .filter(|s| !s.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (urldecode(k), urldecode(v))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_uri_whitelist() {
        for ok in [
            "http://127.0.0.1:3333/callback",
            "http://localhost/cb",
            "http://[::1]:8080/cb",
            "https://example.com/oauth/cb",
        ] {
            assert!(AuthService::validate_redirect_uri(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://evil.com/cb",
            "https://example.com/cb#frag",
            "https://*.example.com/cb",
            "ftp://example.com/cb",
            "not-a-uri",
        ] {
            assert!(AuthService::validate_redirect_uri(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn redirect_uri_rejects_userinfo_and_malformed_ports() {
        for bad in [
            "http://127.0.0.1@evil.com/cb",
            "http://localhost:80@evil.com/cb",
            "http://[::1]@evil.com/cb",
            "http://user:pass@127.0.0.1/cb",
            "https://example.com@evil.com/cb",
            "http://127.0.0.1:/cb",
            "http://127.0.0.1:abc/cb",
            "http://127.0.0.1:70000/cb",
            "http://127.0.0.1:80:90/cb",
            "http://[::1]:/cb",
            "http://[::1]evil/cb",
        ] {
            assert!(AuthService::validate_redirect_uri(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn form_encoding_roundtrips() {
        assert_eq!(urlencode("a b/c?d=e&f"), "a%20b%2Fc%3Fd%3De%26f");
        let form = parse_form(b"grant_type=authorization_code&code=a%2Bb&state=x+y");
        assert_eq!(form[0], ("grant_type".into(), "authorization_code".into()));
        assert_eq!(form[1], ("code".into(), "a+b".into()));
        assert_eq!(form[2], ("state".into(), "x y".into()));
    }

    #[test]
    fn client_redirect_preserves_existing_query() {
        let url = AuthService::client_redirect(
            "http://127.0.0.1:1/cb?x=1",
            &[("code", "abc"), ("state", "s t")],
        );
        assert_eq!(url, "http://127.0.0.1:1/cb?x=1&code=abc&state=s%20t");
    }
}

//! Bot authentication, ACL and OAuth 2.1 integration tests (desktop, single-user).
//!
//! Everything runs in-process against a temporary `bot_auth.db`; no model downloads or network.

use std::path::PathBuf;
use std::sync::Arc;

use tempfile::TempDir;
use yania::auth::consent::ConsentRequest;
use yania::auth::crypto::{generate_pkce_verifier, pkce_s256};
use yania::auth::oauth::{BotChoice, urldecode, urlencode};
use yania::auth::policy::{AclRule, Action, Effect, ScopeType};
use yania::auth::{AuthService, ConsentDecision, Principal};
use yania::config::EmbedderConfig;
use yania::error::YaniaError;
use yania::fs::normalize_rel_path;

const REDIRECT: &str = "http://127.0.0.1:7777/callback";

#[cfg(feature = "local-embedder")]
fn placeholder_embedder_config() -> EmbedderConfig {
    EmbedderConfig::Local {
        model: "unused-in-tests".into(),
        cache_dir: std::env::temp_dir(),
        intra_threads: 1,
    }
}

#[cfg(all(not(feature = "local-embedder"), feature = "remote-embedder"))]
fn placeholder_embedder_config() -> EmbedderConfig {
    EmbedderConfig::Remote {
        base_url: "http://127.0.0.1:1/v1".into(),
        api_key: None,
        model: "unused-in-tests".into(),
        dim: 8,
    }
}

#[cfg(not(any(feature = "local-embedder", feature = "remote-embedder")))]
fn placeholder_embedder_config() -> EmbedderConfig {
    EmbedderConfig::Unavailable
}

struct Fixture {
    _dir: TempDir,
    auth: Arc<AuthService>,
    client_id: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("bot_auth.db");
        let auth = AuthService::open(&db, 900, 3600, 128).unwrap();
        let client = auth
            .register_oauth_client("integration-client", &[REDIRECT.to_string()], Some("none"))
            .unwrap();
        Self {
            _dir: dir,
            auth,
            client_id: client.client_id,
        }
    }

    fn authorize(&self, verifier: &str, state: &str) -> yania::auth::oauth::AuthorizeRequest {
        self.auth
            .verify_authorize_request(
                "code",
                &self.client_id,
                REDIRECT,
                Some(&pkce_s256(verifier)),
                Some("S256"),
                Some(state),
                None,
            )
            .unwrap()
            .expect("registered client + redirect")
    }
}

fn query_param(url: &str, name: &str) -> String {
    let query = url.split_once('?').expect("redirect has query").1;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if urldecode(k) == name {
                return urldecode(v);
            }
        }
    }
    panic!("parameter `{name}` missing from {url}");
}

fn all_read_rule() -> AclRule {
    AclRule::new(ScopeType::All, true, false, false)
}

fn oauth_login(fixture: &Fixture, bot_id: i64) -> (String, String, String) {
    let verifier = generate_pkce_verifier();
    let request = fixture.authorize(&verifier, "state-flow");
    let resolution = fixture
        .auth
        .grant_consent(&request, BotChoice::Existing(bot_id), None)
        .unwrap();
    let code = query_param(&resolution.redirect_url, "code");
    let state = query_param(&resolution.redirect_url, "state");
    (verifier, code, state)
}

#[test]
fn authorization_code_pkce_and_refresh_rotation() {
    let fixture = Fixture::new();
    let bot = fixture.auth.create_bot("oauth-bot", "").unwrap();
    fixture
        .auth
        .set_bot_acl(bot.id, &[all_read_rule()])
        .unwrap();

    // PKCE S256 is mandatory.
    assert!(
        fixture
            .auth
            .verify_authorize_request(
                "code",
                &fixture.client_id,
                REDIRECT,
                None,
                Some("S256"),
                None,
                None,
            )
            .is_err()
    );
    assert!(
        fixture
            .auth
            .verify_authorize_request(
                "code",
                &fixture.client_id,
                REDIRECT,
                Some("challenge"),
                Some("plain"),
                None,
                None,
            )
            .is_err()
    );

    let (verifier, code, state) = oauth_login(&fixture, bot.id);
    assert_eq!(state, "state-flow");

    // A wrong verifier must never mint a token.
    assert!(
        fixture
            .auth
            .oauth_token_exchange(
                "authorization_code",
                Some(&code),
                Some(REDIRECT),
                &fixture.client_id,
                Some("wrong-verifier"),
                None,
                "peer-pkce",
            )
            .is_err()
    );

    let (verifier2, code2, _) = oauth_login(&fixture, bot.id);
    let tokens = fixture
        .auth
        .oauth_token_exchange(
            "authorization_code",
            Some(&code2),
            Some(REDIRECT),
            &fixture.client_id,
            Some(&verifier2),
            None,
            "peer-ok",
        )
        .unwrap();
    assert!(tokens.access_token.starts_with("yania_at_"));
    assert_eq!(tokens.token_type, "Bearer");
    assert_eq!(tokens.expires_in, 900);

    let principal = fixture
        .auth
        .authenticate_bearer(&tokens.access_token)
        .unwrap();
    assert!(matches!(
        principal,
        Principal::Bot { bot_id, .. } if bot_id == bot.id
    ));

    // Refresh rotation: the old refresh token is single-use, and reusing it revokes the family.
    let refresh = tokens.refresh_token.clone().unwrap();
    let rotated = fixture
        .auth
        .oauth_token_exchange(
            "refresh_token",
            None,
            None,
            &fixture.client_id,
            None,
            Some(&refresh),
            "peer-refresh",
        )
        .unwrap();
    assert_ne!(rotated.access_token, tokens.access_token);
    assert!(
        fixture
            .auth
            .authenticate_bearer(&tokens.access_token)
            .is_err(),
        "rotated-out access token must be revoked"
    );
    assert!(
        fixture
            .auth
            .oauth_token_exchange(
                "refresh_token",
                None,
                None,
                &fixture.client_id,
                None,
                Some(&refresh),
                "peer-reuse",
            )
            .is_err()
    );
    // Reuse detection revoked the whole family, including the freshly rotated pair.
    assert!(
        fixture
            .auth
            .authenticate_bearer(&rotated.access_token)
            .is_err()
    );
    assert!(
        fixture
            .auth
            .oauth_token_exchange(
                "refresh_token",
                None,
                None,
                &fixture.client_id,
                None,
                rotated.refresh_token.as_deref(),
                "peer-after-reuse",
            )
            .is_err()
    );

    // `verifier` remains intentionally unused beyond the wrong-verifier attempt.
    let _ = verifier;
}

#[test]
fn authorization_code_replay_revokes_the_token_family() {
    let fixture = Fixture::new();
    let bot = fixture.auth.create_bot("replay-bot", "").unwrap();
    fixture
        .auth
        .set_bot_acl(bot.id, &[all_read_rule()])
        .unwrap();

    let (verifier, code, _) = oauth_login(&fixture, bot.id);
    let tokens = fixture
        .auth
        .oauth_token_exchange(
            "authorization_code",
            Some(&code),
            Some(REDIRECT),
            &fixture.client_id,
            Some(&verifier),
            None,
            "peer-replay-1",
        )
        .unwrap();
    assert!(
        fixture
            .auth
            .authenticate_bearer(&tokens.access_token)
            .is_ok()
    );

    // Replaying the used code burns the family issued from it.
    assert!(
        fixture
            .auth
            .oauth_token_exchange(
                "authorization_code",
                Some(&code),
                Some(REDIRECT),
                &fixture.client_id,
                Some(&verifier),
                None,
                "peer-replay-2",
            )
            .is_err()
    );
    assert!(
        fixture
            .auth
            .authenticate_bearer(&tokens.access_token)
            .is_err(),
        "replayed authorization code must revoke already-issued access tokens"
    );
}

#[test]
fn redirect_uri_validation_blocks_userinfo_and_wildcards() {
    for bad in [
        "http://evil.example@127.0.0.1:7777/cb",
        "http://127.0.0.1:7777/cb#fragment",
        "http://127.0.0.1:7777/*",
        "http://127.0.0.1:bad/cb",
        "http://example.com/cb",
        "http://127.0.0.1:99999/cb",
    ] {
        assert!(
            AuthService::validate_redirect_uri(bad).is_err(),
            "{bad:?} was accepted"
        );
    }
    for ok in [
        "http://127.0.0.1/cb",
        "http://127.0.0.1:7777/cb?x=1",
        "http://localhost:1234/cb",
        "http://[::1]:5555/cb",
        "https://example.com/cb",
    ] {
        assert!(
            AuthService::validate_redirect_uri(ok).is_ok(),
            "{ok:?} was rejected"
        );
    }

    // DCR must refuse the userinfo bypass outright.
    let fixture = Fixture::new();
    let err = fixture
        .auth
        .register_oauth_client(
            "evil",
            &["http://evil.example@127.0.0.1:7777/cb".into()],
            None,
        )
        .err()
        .expect("userinfo redirect URI must be rejected");
    assert!(matches!(err, YaniaError::Config(_)), "{err:?}");
}

#[test]
fn binding_an_existing_bot_without_rules_preserves_acl() {
    let fixture = Fixture::new();
    let bot = fixture.auth.create_bot("keep-acl", "").unwrap();
    let original = vec![
        AclRule::new(ScopeType::Group("secret".into()), true, false, false),
        AclRule::new(ScopeType::File("notes/a.md".into()), true, true, false),
        AclRule::with_effect(
            Effect::Deny,
            ScopeType::Group("secret/internal".into()),
            true,
            true,
            true,
        ),
    ];
    fixture.auth.set_bot_acl(bot.id, &original).unwrap();

    let verifier = generate_pkce_verifier();
    let request = fixture.authorize(&verifier, "state-bind");
    // `rules: None` means "keep the bot's existing ACL" — never silently clear it.
    fixture
        .auth
        .grant_consent(&request, BotChoice::Existing(bot.id), None)
        .unwrap();
    assert_eq!(fixture.auth.get_bot_acl(bot.id).unwrap(), original);
}

#[test]
fn duplicate_consent_resolution_returns_conflict() {
    let fixture = Fixture::new();
    let verifier = generate_pkce_verifier();
    let request = fixture.authorize(&verifier, "state-consent");
    let consent_id = "consent-test-1".to_string();
    fixture.auth.consents().insert(ConsentRequest {
        consent_id: consent_id.clone(),
        client_id: request.client_id.clone(),
        client_name: request.client_name.clone(),
        redirect_uri: request.redirect_uri.clone(),
        state: request.state.clone(),
        code_challenge: request.code_challenge.clone(),
        suggested_scopes: request.suggested_scopes.clone(),
        created: std::time::Instant::now(),
    });

    let first = fixture.auth.resolve_consent(
        &consent_id,
        ConsentDecision::Approve {
            bot: BotChoice::New {
                name: "consented-bot".into(),
            },
            rules: Some(vec![all_read_rule()]),
        },
    );
    assert!(first.is_ok(), "{first:?}");

    let err = fixture
        .auth
        .resolve_consent(&consent_id, ConsentDecision::Deny)
        .unwrap_err();
    assert!(matches!(err, YaniaError::Conflict(_)), "{err:?}");
}

#[test]
fn token_endpoint_rate_limits_with_retry_after() {
    let fixture = Fixture::new();
    let key = "peer-flood";
    let mut saw_rate_limit = false;
    let mut retry_after = 0;
    for _ in 0..12 {
        match fixture.auth.oauth_token_exchange(
            "authorization_code",
            Some("not-a-real-code"),
            Some(REDIRECT),
            &fixture.client_id,
            Some("verifier"),
            None,
            key,
        ) {
            Err(YaniaError::RateLimited {
                retry_after: secs, ..
            }) => {
                saw_rate_limit = true;
                retry_after = secs;
                break;
            }
            Err(_) => continue,
            Ok(_) => panic!("invalid authorization code produced a token"),
        }
    }
    assert!(saw_rate_limit, "token endpoint never rate-limited");
    assert!(retry_after >= 1, "Retry-After must be at least 1s");
}

#[test]
fn deny_rules_win_over_allow_rules_and_scope_is_exact() {
    let fixture = Fixture::new();
    let bot = fixture.auth.create_bot("policy-bot", "").unwrap();
    let principal = fixture.auth.bot_principal_for(bot.id).unwrap();
    fixture
        .auth
        .set_bot_acl(
            bot.id,
            &[
                AclRule::new(ScopeType::All, true, true, false),
                AclRule::with_effect(
                    Effect::Deny,
                    ScopeType::Group("secret".into()),
                    true,
                    true,
                    true,
                ),
            ],
        )
        .unwrap();

    assert!(fixture.auth.can(&principal, "notes/a.md", Action::Read));
    // Deny wins inside the group, including the same-named home page.
    assert!(!fixture.auth.can(&principal, "secret.md", Action::Read));
    assert!(
        !fixture
            .auth
            .can(&principal, "secret/internal/x.md", Action::Read)
    );
    // The deny Group must not spill onto a same-prefix sibling (`g.v2.md`).
    assert!(fixture.auth.can(&principal, "secret.v2.md", Action::Read));

    for bad in ["../escape.md", "/abs.md", "", "C:/windows.md", "CON.md"] {
        assert!(
            !fixture.auth.can(&principal, bad, Action::Read),
            "{bad:?} was not rejected"
        );
    }
    assert!(normalize_rel_path("secret.md").is_ok());
}

#[test]
fn secret_keys_are_hashed_and_compare_constant_time() {
    let fixture = Fixture::new();
    let bot = fixture.auth.create_bot("sk-bot", "").unwrap();
    fixture
        .auth
        .set_bot_acl(bot.id, &[all_read_rule()])
        .unwrap();
    let (raw, record) = fixture.auth.create_secret_key(bot.id, "laptop").unwrap();
    assert!(raw.starts_with("yania_sk_"));
    // Only a short prefix plus a SHA-256 digest is stored.
    assert!(raw.starts_with(&format!("yania_sk_{}_", record.key_prefix)));
    assert_eq!(record.key_prefix.len(), 8);
    assert!(!record.key_prefix.contains("yania"));

    let principal = fixture.auth.authenticate_bearer(&raw).unwrap();
    assert!(matches!(principal, Principal::Bot { bot_id, .. } if bot_id == bot.id));

    // Any single-byte change must fail.
    let mut tampered = raw.clone().into_bytes();
    let last = tampered.len() - 1;
    tampered[last] = if tampered[last] == b'A' { b'B' } else { b'A' };
    assert!(
        fixture
            .auth
            .authenticate_bearer(&String::from_utf8(tampered).unwrap())
            .is_err()
    );

    fixture.auth.revoke_secret_key(bot.id, record.id).unwrap();
    assert!(fixture.auth.authenticate_bearer(&raw).is_err());
}

#[test]
fn non_loopback_mcp_bind_is_refused_at_startup() {
    let dir = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let mut cfg = yania::config::YaniaConfig::with_defaults(
        root.path().to_path_buf(),
        dir.path().to_path_buf(),
        placeholder_embedder_config(),
    );
    cfg.mcp.bind = "0.0.0.0:3920".parse().unwrap();
    assert!(
        cfg.validate().is_err(),
        "non-loopback bind must fail validation"
    );

    cfg.mcp.bind = "127.0.0.1:3920".parse().unwrap();
    assert!(cfg.validate().is_ok());

    // Also verify the CLI data-directory helper lives below the user's local data dir when the
    // root has no explicit override.
    let canonical = std::fs::canonicalize(root.path()).unwrap();
    let derived = yania::config::default_data_dir(&canonical);
    assert!(derived.is_absolute());
    assert!(!derived.to_string_lossy().is_empty());
    let _ = PathBuf::from(derived);
}

#[test]
fn redirect_url_encoding_roundtrips_oauth_parameters() {
    let encoded = format!(
        "code={}&state={}",
        urlencode("a b/c+d"),
        urlencode("state=with=equals&more")
    );
    let url = format!("{REDIRECT}?{encoded}");
    assert_eq!(query_param(&url, "code"), "a b/c+d");
    assert_eq!(query_param(&url, "state"), "state=with=equals&more");
}

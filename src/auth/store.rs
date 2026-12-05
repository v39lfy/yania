//! `bot_auth.db` persistence: bots, static secret keys, ACL rules, OAuth clients/tokens/codes,
//! system metadata and audit logs (`architecture.md` §5.4).
//!
//! Independent from `wiki_catalog.db` (avoiding lock contention with the catalog watcher) and
//! stored as a sibling of `lancedb`/`wiki_catalog.db`. On Unix the file is forced to `0600`.
//!
//! All methods are synchronous: the database is embedded, WAL-mode and touched by short
//! statements. There is no password hashing and no user table by design — the desktop app has a
//! single trusted `LocalOwner` plus bots.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::auth::policy::{AclRule, Effect, ScopeType};
use crate::error::{Result, YaniaError};

pub const AUTH_DB_FILE: &str = "bot_auth.db";

/// Current `system_meta.schema_version`.
pub const SCHEMA_VERSION: &str = "1";

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn sql_err(err: rusqlite::Error) -> YaniaError {
    YaniaError::Internal(format!("sqlite bot auth store error: {err}"))
}

/// Derive `bot_auth.db` from the LanceDB directory using the same rule as `WikiCatalog::open`.
pub fn auth_db_path(db_path: &Path) -> PathBuf {
    if db_path.file_name().and_then(|s| s.to_str()) == Some("lancedb") {
        db_path.with_file_name(AUTH_DB_FILE)
    } else {
        db_path.join(AUTH_DB_FILE)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotRecord {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub disabled: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretKeyRecord {
    pub id: i64,
    pub bot_id: i64,
    pub name: String,
    pub key_prefix: String,
    pub expires_at: Option<i64>,
    pub revoked_at: Option<i64>,
    pub last_used_at: Option<i64>,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct SecretKeyLookup {
    pub key_id: i64,
    pub bot_id: i64,
    pub bot_name: String,
    pub bot_disabled: bool,
    pub expires_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredOauthClient {
    pub client_id: String,
    pub client_name: String,
    pub redirect_uris: Vec<String>,
    pub grant_types: Vec<String>,
    pub token_endpoint_auth_method: String,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct OauthTokenRow {
    pub id: i64,
    pub family_id: String,
    pub bot_id: i64,
    pub client_id: String,
    /// Client display name from `oauth_clients`; `None` if the registration has been removed.
    pub client_name: Option<String>,
    pub bot_name: String,
    pub bot_disabled: bool,
    pub access_expires_at: i64,
    pub refresh_expires_at: Option<i64>,
    pub refresh_used_at: Option<i64>,
    pub revoked_at: Option<i64>,
    pub last_used_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct AuthCodeRow {
    pub client_id: String,
    pub bot_id: i64,
    pub family_id: String,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub expires_at: i64,
}

/// Result of atomically consuming an authorization code.
#[derive(Debug)]
pub enum AuthCodeConsume {
    Valid(AuthCodeRow),
    /// The code had already been consumed → the caller must revoke its whole token family.
    Replayed {
        family_id: String,
    },
    Expired,
    NotFound,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditLogRow {
    pub id: i64,
    pub ts: i64,
    pub actor_type: String,
    pub actor_id: String,
    pub action: String,
    pub target: String,
    pub result: String,
}

/// Embedded `bot_auth.db`.
pub struct AuthStore {
    db_file: PathBuf,
    conn: Mutex<Connection>,
}

impl AuthStore {
    pub fn open(db_file: &Path) -> Result<Self> {
        if let Some(parent) = db_file.parent() {
            std::fs::create_dir_all(parent).map_err(YaniaError::Io)?;
        }
        let conn = Connection::open(db_file).map_err(sql_err)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )
        .map_err(sql_err)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o600);
            let _ = std::fs::set_permissions(db_file, perms);
        }

        let store = Self {
            db_file: db_file.to_path_buf(),
            conn: Mutex::new(conn),
        };
        store.init_schema()?;
        Ok(store)
    }

    pub fn db_file(&self) -> &Path {
        &self.db_file
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn with_conn<T>(&self, f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>) -> Result<T> {
        let mut conn = self.lock();
        f(&mut conn).map_err(sql_err)
    }

    fn init_schema(&self) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute_batch(
                r#"
CREATE TABLE IF NOT EXISTS system_meta (
    key         TEXT PRIMARY KEY,
    value       BLOB NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS bots (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    disabled    INTEGER NOT NULL DEFAULT 0 CHECK (disabled IN (0, 1)),
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS bot_secret_keys (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    bot_id       INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    key_prefix   TEXT NOT NULL,
    key_hash     BLOB NOT NULL UNIQUE,
    expires_at   INTEGER,
    revoked_at   INTEGER,
    last_used_at INTEGER,
    created_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_bot_sk_bot ON bot_secret_keys(bot_id);

CREATE TABLE IF NOT EXISTS acl_rules (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    bot_id       INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
    effect       TEXT NOT NULL DEFAULT 'allow' CHECK (effect IN ('allow', 'deny')),
    scope_type   TEXT NOT NULL CHECK (scope_type IN ('all', 'group', 'file')),
    scope_path   TEXT NOT NULL,
    can_read     INTEGER NOT NULL DEFAULT 0 CHECK (can_read IN (0, 1)),
    can_write    INTEGER NOT NULL DEFAULT 0 CHECK (can_write IN (0, 1)),
    can_delete   INTEGER NOT NULL DEFAULT 0 CHECK (can_delete IN (0, 1)),
    created_at   INTEGER NOT NULL,
    UNIQUE(bot_id, effect, scope_type, scope_path)
);
CREATE INDEX IF NOT EXISTS idx_acl_bot ON acl_rules(bot_id);

CREATE TABLE IF NOT EXISTS oauth_clients (
    client_id                   TEXT PRIMARY KEY,
    client_name                 TEXT NOT NULL,
    redirect_uris_json          TEXT NOT NULL,
    grant_types_json            TEXT NOT NULL,
    token_endpoint_auth_method  TEXT NOT NULL DEFAULT 'none',
    created_at                  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS oauth_auth_codes (
    code_hash              BLOB PRIMARY KEY,
    client_id              TEXT NOT NULL REFERENCES oauth_clients(client_id) ON DELETE CASCADE,
    bot_id                 INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
    family_id              TEXT NOT NULL,
    redirect_uri           TEXT NOT NULL,
    code_challenge         TEXT NOT NULL,
    code_challenge_method  TEXT NOT NULL CHECK (code_challenge_method = 'S256'),
    expires_at             INTEGER NOT NULL,
    used_at                INTEGER,
    created_at             INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS oauth_tokens (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    family_id           TEXT NOT NULL,
    bot_id              INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
    client_id           TEXT NOT NULL REFERENCES oauth_clients(client_id) ON DELETE CASCADE,
    access_token_hash   BLOB NOT NULL UNIQUE,
    refresh_token_hash  BLOB UNIQUE,
    access_expires_at   INTEGER NOT NULL,
    refresh_expires_at  INTEGER,
    refresh_used_at     INTEGER,
    revoked_at          INTEGER,
    last_used_at        INTEGER,
    created_at          INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_oauth_tokens_bot ON oauth_tokens(bot_id);
CREATE INDEX IF NOT EXISTS idx_oauth_tokens_family ON oauth_tokens(family_id);

CREATE TABLE IF NOT EXISTS audit_logs (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    ts          INTEGER NOT NULL,
    actor_type  TEXT NOT NULL,
    actor_id    TEXT NOT NULL,
    action      TEXT NOT NULL,
    target      TEXT NOT NULL DEFAULT '',
    result      TEXT NOT NULL CHECK (result IN ('ok', 'denied', 'error'))
);
CREATE INDEX IF NOT EXISTS idx_audit_ts ON audit_logs(ts DESC);
"#,
            )?;
            let now = now_ms();
            conn.execute(
                "INSERT INTO system_meta (key, value, updated_at) VALUES ('schema_version', ?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET updated_at = excluded.updated_at",
                params![SCHEMA_VERSION.as_bytes(), now],
            )?;
            Ok(())
        })
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT value FROM system_meta WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()
        })
    }

    // ----- bots ------------------------------------------------------------

    fn map_bot(row: &rusqlite::Row<'_>) -> rusqlite::Result<BotRecord> {
        Ok(BotRecord {
            id: row.get(0)?,
            name: row.get(1)?,
            description: row.get(2)?,
            disabled: row.get::<_, i64>(3)? != 0,
            created_at: row.get(4)?,
            updated_at: row.get(5)?,
        })
    }

    pub fn list_bots(&self) -> Result<Vec<BotRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, description, disabled, created_at, updated_at
                 FROM bots ORDER BY id ASC",
            )?;
            let rows = stmt.query_map([], Self::map_bot)?;
            rows.collect()
        })
    }

    pub fn get_bot(&self, id: i64) -> Result<Option<BotRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT id, name, description, disabled, created_at, updated_at
                 FROM bots WHERE id = ?1",
                params![id],
                Self::map_bot,
            )
            .optional()
        })
    }

    pub fn create_bot(&self, name: &str, description: &str) -> Result<BotRecord> {
        let now = now_ms();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO bots (name, description, disabled, created_at, updated_at)
                 VALUES (?1, ?2, 0, ?3, ?3)",
                params![name, description, now],
            )?;
            let id = conn.last_insert_rowid();
            conn.query_row(
                "SELECT id, name, description, disabled, created_at, updated_at
                 FROM bots WHERE id = ?1",
                params![id],
                Self::map_bot,
            )
        })
    }

    pub fn update_bot(
        &self,
        id: i64,
        name: Option<&str>,
        description: Option<&str>,
        disabled: Option<bool>,
    ) -> Result<()> {
        let now = now_ms();
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            if let Some(name) = name {
                tx.execute(
                    "UPDATE bots SET name = ?1, updated_at = ?2 WHERE id = ?3",
                    params![name, now, id],
                )?;
            }
            if let Some(description) = description {
                tx.execute(
                    "UPDATE bots SET description = ?1, updated_at = ?2 WHERE id = ?3",
                    params![description, now, id],
                )?;
            }
            if let Some(disabled) = disabled {
                tx.execute(
                    "UPDATE bots SET disabled = ?1, updated_at = ?2 WHERE id = ?3",
                    params![disabled as i64, now, id],
                )?;
                if disabled {
                    // Disabling a bot revokes every credential it holds, immediately.
                    tx.execute(
                        "UPDATE bot_secret_keys SET revoked_at = ?1 WHERE bot_id = ?2 AND revoked_at IS NULL",
                        params![now, id],
                    )?;
                    tx.execute(
                        "UPDATE oauth_tokens SET revoked_at = ?1 WHERE bot_id = ?2 AND revoked_at IS NULL",
                        params![now, id],
                    )?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn delete_bot(&self, id: i64) -> Result<()> {
        // bot_secret_keys / acl_rules / oauth_auth_codes / oauth_tokens cascade via foreign keys.
        self.with_conn(|conn| {
            conn.execute("DELETE FROM bots WHERE id = ?1", params![id])?;
            Ok(())
        })
    }

    // ----- static secret keys ---------------------------------------------

    fn map_sk(row: &rusqlite::Row<'_>) -> rusqlite::Result<SecretKeyRecord> {
        Ok(SecretKeyRecord {
            id: row.get(0)?,
            bot_id: row.get(1)?,
            name: row.get(2)?,
            key_prefix: row.get(3)?,
            expires_at: row.get(4)?,
            revoked_at: row.get(5)?,
            last_used_at: row.get(6)?,
            created_at: row.get(7)?,
        })
    }

    pub fn create_secret_key(
        &self,
        bot_id: i64,
        name: &str,
        key_prefix: &str,
        key_hash: &[u8],
        expires_at: Option<i64>,
    ) -> Result<SecretKeyRecord> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO bot_secret_keys (bot_id, name, key_prefix, key_hash, expires_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![bot_id, name, key_prefix, key_hash, expires_at, now_ms()],
            )?;
            let id = conn.last_insert_rowid();
            conn.query_row(
                "SELECT id, bot_id, name, key_prefix, expires_at, revoked_at, last_used_at, created_at
                 FROM bot_secret_keys WHERE id = ?1",
                params![id],
                Self::map_sk,
            )
        })
    }

    pub fn list_secret_keys(&self, bot_id: i64) -> Result<Vec<SecretKeyRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, bot_id, name, key_prefix, expires_at, revoked_at, last_used_at, created_at
                 FROM bot_secret_keys WHERE bot_id = ?1 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![bot_id], Self::map_sk)?;
            rows.collect()
        })
    }

    pub fn revoke_secret_key(&self, bot_id: i64, key_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE bot_secret_keys SET revoked_at = ?1
                 WHERE id = ?2 AND bot_id = ?3 AND revoked_at IS NULL",
                params![now_ms(), key_id, bot_id],
            )?;
            Ok(())
        })
    }

    pub fn find_secret_key(&self, key_hash: &[u8]) -> Result<Option<SecretKeyLookup>> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT k.id, k.bot_id, b.name, b.disabled, k.expires_at, k.revoked_at
                 FROM bot_secret_keys k JOIN bots b ON b.id = k.bot_id
                 WHERE k.key_hash = ?1",
                params![key_hash],
                |r| {
                    Ok(SecretKeyLookup {
                        key_id: r.get(0)?,
                        bot_id: r.get(1)?,
                        bot_name: r.get(2)?,
                        bot_disabled: r.get::<_, i64>(3)? != 0,
                        expires_at: r.get(4)?,
                        revoked_at: r.get(5)?,
                    })
                },
            )
            .optional()
        })
    }

    /// Candidates sharing the (public, non-secret) 8-character prefix, together with the stored
    /// hash. The caller compares the SHA-256 digest in constant time.
    pub fn find_secret_keys_by_prefix(
        &self,
        key_prefix: &str,
    ) -> Result<Vec<(SecretKeyLookup, Vec<u8>)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT k.id, k.bot_id, b.name, b.disabled, k.expires_at, k.revoked_at, k.key_hash
                 FROM bot_secret_keys k JOIN bots b ON b.id = k.bot_id
                 WHERE k.key_prefix = ?1",
            )?;
            let rows = stmt.query_map(params![key_prefix], |r| {
                Ok((
                    SecretKeyLookup {
                        key_id: r.get(0)?,
                        bot_id: r.get(1)?,
                        bot_name: r.get(2)?,
                        bot_disabled: r.get::<_, i64>(3)? != 0,
                        expires_at: r.get(4)?,
                        revoked_at: r.get(5)?,
                    },
                    r.get::<_, Vec<u8>>(6)?,
                ))
            })?;
            rows.collect()
        })
    }

    pub fn touch_secret_key(&self, key_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE bot_secret_keys SET last_used_at = ?1 WHERE id = ?2",
                params![now_ms(), key_id],
            )?;
            Ok(())
        })
    }

    // ----- ACL rules -------------------------------------------------------

    fn map_acl(row: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, AclRule)> {
        let bot_id: i64 = row.get(0)?;
        let effect: String = row.get(1)?;
        let scope_type: String = row.get(2)?;
        let scope_path: String = row.get(3)?;
        let scope = match scope_type.as_str() {
            "all" => ScopeType::All,
            "group" => ScopeType::Group(scope_path),
            _ => ScopeType::File(scope_path),
        };
        Ok((
            bot_id,
            AclRule {
                effect: if effect == "deny" {
                    Effect::Deny
                } else {
                    Effect::Allow
                },
                scope,
                can_read: row.get::<_, i64>(4)? != 0,
                can_write: row.get::<_, i64>(5)? != 0,
                can_delete: row.get::<_, i64>(6)? != 0,
            },
        ))
    }

    pub fn load_all_acl(&self) -> Result<Vec<(i64, AclRule)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT bot_id, effect, scope_type, scope_path, can_read, can_write, can_delete
                 FROM acl_rules ORDER BY id ASC",
            )?;
            let rows = stmt.query_map([], Self::map_acl)?;
            rows.collect()
        })
    }

    pub fn get_acl(&self, bot_id: i64) -> Result<Vec<AclRule>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT bot_id, effect, scope_type, scope_path, can_read, can_write, can_delete
                 FROM acl_rules WHERE bot_id = ?1 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![bot_id], Self::map_acl)?;
            let mut out = Vec::new();
            for row in rows {
                let (_, rule) = row?;
                out.push(rule);
            }
            Ok(out)
        })
    }

    /// Atomically replace every rule for a bot. Rules with the same `effect` + scope are merged
    /// (actions ORed) so the UI can never trigger the `UNIQUE` constraint.
    pub fn replace_acl(&self, bot_id: i64, rules: &[AclRule]) -> Result<()> {
        let mut merged: Vec<AclRule> = Vec::with_capacity(rules.len());
        for rule in rules {
            if let Some(existing) = merged.iter_mut().find(|r| {
                r.effect == rule.effect
                    && r.scope.type_str() == rule.scope.type_str()
                    && r.scope.path() == rule.scope.path()
            }) {
                existing.can_read |= rule.can_read;
                existing.can_write |= rule.can_write;
                existing.can_delete |= rule.can_delete;
            } else {
                merged.push(rule.clone());
            }
        }
        let rules = merged;
        let now = now_ms();
        self.with_conn(move |conn| {
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM acl_rules WHERE bot_id = ?1", params![bot_id])?;
            for rule in &rules {
                tx.execute(
                    "INSERT INTO acl_rules
                     (bot_id, effect, scope_type, scope_path, can_read, can_write, can_delete, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        bot_id,
                        rule.effect.as_str(),
                        rule.scope.type_str(),
                        rule.scope.path(),
                        rule.can_read as i64,
                        rule.can_write as i64,
                        rule.can_delete as i64,
                        now
                    ],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Rewrite exact `Group`/`File` scope paths after a desktop drag/move
    /// (`architecture.md` §5.2).
    pub fn migrate_acl_paths(&self, moved: &[(String, String)]) -> Result<()> {
        if moved.is_empty() {
            return Ok(());
        }
        let moved = moved.to_vec();
        self.with_conn(move |conn| {
            let tx = conn.transaction()?;
            let rows: Vec<(i64, i64, String, String, String)> = {
                let mut stmt = tx.prepare(
                    "SELECT id, bot_id, effect, scope_type, scope_path
                     FROM acl_rules WHERE scope_type != 'all'",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            };

            for (id, bot_id, effect, scope_type, scope_path) in rows {
                let mut new_path: Option<String> = None;
                for (src, dst) in &moved {
                    if scope_path == *src {
                        new_path = Some(dst.clone());
                        break;
                    }
                    // Moving a whole group: rewrite descendant scopes too.
                    if let Some(rest) = scope_path.strip_prefix(&format!("{src}/")) {
                        new_path = Some(format!("{dst}/{rest}"));
                        break;
                    }
                }
                if let Some(path) = new_path {
                    // The UNIQUE constraint may collide; delete the stale row instead of
                    // failing the whole move (the destination rule wins).
                    let exists: Option<i64> = tx
                        .query_row(
                            "SELECT id FROM acl_rules
                             WHERE bot_id = ?1 AND effect = ?2 AND scope_type = ?3 AND scope_path = ?4",
                            params![bot_id, effect, scope_type, path],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if exists.is_some() {
                        tx.execute("DELETE FROM acl_rules WHERE id = ?1", params![id])?;
                    } else {
                        tx.execute(
                            "UPDATE acl_rules SET scope_path = ?1 WHERE id = ?2",
                            params![path, id],
                        )?;
                    }
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    // ----- OAuth clients / codes / tokens ---------------------------------

    fn map_client(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredOauthClient> {
        let redirect_json: String = row.get(2)?;
        let grants_json: String = row.get(3)?;
        Ok(StoredOauthClient {
            client_id: row.get(0)?,
            client_name: row.get(1)?,
            redirect_uris: serde_json::from_str(&redirect_json).unwrap_or_default(),
            grant_types: serde_json::from_str(&grants_json).unwrap_or_default(),
            token_endpoint_auth_method: row.get(4)?,
            created_at: row.get(5)?,
        })
    }

    pub fn count_oauth_clients(&self) -> Result<i64> {
        self.with_conn(|conn| {
            conn.query_row("SELECT COUNT(*) FROM oauth_clients", [], |r| r.get(0))
        })
    }

    pub fn insert_oauth_client(&self, client: &StoredOauthClient) -> Result<()> {
        let redirects = serde_json::to_string(&client.redirect_uris)
            .map_err(|e| YaniaError::Internal(format!("serialize redirect_uris: {e}")))?;
        let grants = serde_json::to_string(&client.grant_types)
            .map_err(|e| YaniaError::Internal(format!("serialize grant_types: {e}")))?;
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO oauth_clients
                 (client_id, client_name, redirect_uris_json, grant_types_json, token_endpoint_auth_method, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    client.client_id,
                    client.client_name,
                    redirects,
                    grants,
                    client.token_endpoint_auth_method,
                    client.created_at
                ],
            )?;
            Ok(())
        })
    }

    pub fn get_oauth_client(&self, client_id: &str) -> Result<Option<StoredOauthClient>> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT client_id, client_name, redirect_uris_json, grant_types_json,
                        token_endpoint_auth_method, created_at
                 FROM oauth_clients WHERE client_id = ?1",
                params![client_id],
                Self::map_client,
            )
            .optional()
        })
    }

    pub fn insert_auth_code(
        &self,
        code_hash: &[u8],
        client_id: &str,
        bot_id: i64,
        family_id: &str,
        redirect_uri: &str,
        code_challenge: &str,
        expires_at: i64,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO oauth_auth_codes
                 (code_hash, client_id, bot_id, family_id, redirect_uri, code_challenge,
                  code_challenge_method, expires_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'S256', ?7, ?8)",
                params![
                    code_hash,
                    client_id,
                    bot_id,
                    family_id,
                    redirect_uri,
                    code_challenge,
                    expires_at,
                    now_ms()
                ],
            )?;
            Ok(())
        })
    }

    /// Atomically consume an authorization code (one-shot, 60 s TTL).
    pub fn consume_auth_code(&self, code_hash: &[u8]) -> Result<AuthCodeConsume> {
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            let row: Option<(String, i64, String, String, String, i64, Option<i64>)> = tx
                .query_row(
                    "SELECT client_id, bot_id, family_id, redirect_uri, code_challenge, expires_at, used_at
                     FROM oauth_auth_codes WHERE code_hash = ?1",
                    params![code_hash],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    },
                )
                .optional()?;

            let Some((client_id, bot_id, family_id, redirect_uri, code_challenge, expires_at, used_at)) = row
            else {
                return Ok(AuthCodeConsume::NotFound);
            };
            if used_at.is_some() {
                return Ok(AuthCodeConsume::Replayed { family_id });
            }
            if expires_at <= now_secs() {
                return Ok(AuthCodeConsume::Expired);
            }
            tx.execute(
                "UPDATE oauth_auth_codes SET used_at = ?1 WHERE code_hash = ?2",
                params![now_secs(), code_hash],
            )?;
            tx.commit()?;
            Ok(AuthCodeConsume::Valid(AuthCodeRow {
                client_id,
                bot_id,
                family_id,
                redirect_uri,
                code_challenge,
                expires_at,
            }))
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_oauth_token(
        &self,
        family_id: &str,
        bot_id: i64,
        client_id: &str,
        access_hash: &[u8],
        refresh_hash: Option<&[u8]>,
        access_expires_at: i64,
        refresh_expires_at: Option<i64>,
    ) -> Result<i64> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO oauth_tokens
                 (family_id, bot_id, client_id, access_token_hash, refresh_token_hash,
                  access_expires_at, refresh_expires_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    family_id,
                    bot_id,
                    client_id,
                    access_hash,
                    refresh_hash,
                    access_expires_at,
                    refresh_expires_at,
                    now_ms()
                ],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    fn oauth_token_select(where_clause: &str) -> String {
        format!(
            "SELECT t.id, t.family_id, t.bot_id, t.client_id, b.name, b.disabled,
                    t.access_expires_at, t.refresh_expires_at, t.refresh_used_at,
                    t.revoked_at, t.last_used_at, c.client_name
             FROM oauth_tokens t
             JOIN bots b ON b.id = t.bot_id
             LEFT JOIN oauth_clients c ON c.client_id = t.client_id
             WHERE {where_clause}"
        )
    }

    fn map_oauth_token(row: &rusqlite::Row<'_>) -> rusqlite::Result<OauthTokenRow> {
        Ok(OauthTokenRow {
            id: row.get(0)?,
            family_id: row.get(1)?,
            bot_id: row.get(2)?,
            client_id: row.get(3)?,
            client_name: row.get(11)?,
            bot_name: row.get(4)?,
            bot_disabled: row.get::<_, i64>(5)? != 0,
            access_expires_at: row.get(6)?,
            refresh_expires_at: row.get(7)?,
            refresh_used_at: row.get(8)?,
            revoked_at: row.get(9)?,
            last_used_at: row.get(10)?,
        })
    }

    pub fn find_oauth_access(&self, access_hash: &[u8]) -> Result<Option<OauthTokenRow>> {
        self.with_conn(|conn| {
            conn.query_row(
                &Self::oauth_token_select("t.access_token_hash = ?1"),
                params![access_hash],
                Self::map_oauth_token,
            )
            .optional()
        })
    }

    pub fn find_oauth_refresh(&self, refresh_hash: &[u8]) -> Result<Option<OauthTokenRow>> {
        self.with_conn(|conn| {
            conn.query_row(
                &Self::oauth_token_select("t.refresh_token_hash = ?1"),
                params![refresh_hash],
                Self::map_oauth_token,
            )
            .optional()
        })
    }

    pub fn mark_oauth_refresh_used(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE oauth_tokens SET refresh_used_at = ?1 WHERE id = ?2 AND refresh_used_at IS NULL",
                params![now_ms(), id],
            )?;
            Ok(())
        })
    }

    pub fn revoke_oauth_family(&self, family_id: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE oauth_tokens SET revoked_at = ?1 WHERE family_id = ?2 AND revoked_at IS NULL",
                params![now_ms(), family_id],
            )?;
            Ok(())
        })
    }

    pub fn revoke_oauth_token(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE oauth_tokens SET revoked_at = ?1 WHERE id = ?2 AND revoked_at IS NULL",
                params![now_ms(), id],
            )?;
            Ok(())
        })
    }

    pub fn revoke_bot_oauth_tokens(&self, bot_id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE oauth_tokens SET revoked_at = ?1 WHERE bot_id = ?2 AND revoked_at IS NULL",
                params![now_ms(), bot_id],
            )?;
            Ok(())
        })
    }

    pub fn touch_oauth_access(&self, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE oauth_tokens SET last_used_at = ?1 WHERE id = ?2",
                params![now_ms(), id],
            )?;
            Ok(())
        })
    }

    pub fn list_bot_oauth_tokens(&self, bot_id: i64) -> Result<Vec<OauthTokenRow>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare(&Self::oauth_token_select("t.bot_id = ?1 ORDER BY t.id ASC"))?;
            let rows = stmt.query_map(params![bot_id], Self::map_oauth_token)?;
            rows.collect()
        })
    }

    // ----- audit log -------------------------------------------------------

    pub fn audit(
        &self,
        actor_type: &str,
        actor_id: &str,
        action: &str,
        target: &str,
        result: &str,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO audit_logs (ts, actor_type, actor_id, action, target, result)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![now_ms(), actor_type, actor_id, action, target, result],
            )?;
            Ok(())
        })
    }

    pub fn list_audit(&self, limit: usize, offset: usize) -> Result<Vec<AuditLogRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, ts, actor_type, actor_id, action, target, result
                 FROM audit_logs ORDER BY ts DESC, id DESC LIMIT ?1 OFFSET ?2",
            )?;
            let rows = stmt.query_map(params![limit as i64, offset as i64], |r| {
                Ok(AuditLogRow {
                    id: r.get(0)?,
                    ts: r.get(1)?,
                    actor_type: r.get(2)?,
                    actor_id: r.get(3)?,
                    action: r.get(4)?,
                    target: r.get(5)?,
                    result: r.get(6)?,
                })
            })?;
            rows.collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, AuthStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::open(&dir.path().join(AUTH_DB_FILE)).unwrap();
        (dir, store)
    }

    fn allow(scope: ScopeType) -> AclRule {
        AclRule::new(scope, true, true, false)
    }

    #[test]
    fn schema_is_initialized_without_user_tables() {
        let (_dir, store) = store();
        let tables: Vec<String> = {
            let conn = store.lock();
            let mut stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<std::result::Result<Vec<String>, _>>()
                .unwrap()
                .into_iter()
                .filter(|name| name != "sqlite_sequence")
                .collect()
        };
        assert_eq!(
            tables,
            vec![
                "acl_rules",
                "audit_logs",
                "bot_secret_keys",
                "bots",
                "oauth_auth_codes",
                "oauth_clients",
                "oauth_tokens",
                "system_meta",
            ]
        );
        assert!(!tables.iter().any(|t| t == "users"));
        let version = store.get_meta("schema_version").unwrap().unwrap();
        assert_eq!(version, SCHEMA_VERSION.as_bytes());
    }

    #[cfg(unix)]
    #[test]
    fn database_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, store) = store();
        let mode = std::fs::metadata(store.db_file())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "bot_auth.db must be 0600");
        assert!(dir.path().exists());
    }

    #[test]
    fn sk_lookup_and_revoke() {
        let (_dir, store) = store();
        let bot = store.create_bot("Cursor", "editor agent").unwrap();
        let hash = vec![7u8; 32];
        let key = store
            .create_secret_key(bot.id, "laptop", "AbCd1234", &hash, None)
            .unwrap();
        let found = store.find_secret_key(&hash).unwrap().unwrap();
        assert_eq!(found.key_id, key.id);
        assert_eq!(found.bot_id, bot.id);
        assert!(!found.bot_disabled);
        store.touch_secret_key(key.id).unwrap();
        store.revoke_secret_key(bot.id, key.id).unwrap();
        assert!(
            store
                .find_secret_key(&hash)
                .unwrap()
                .unwrap()
                .revoked_at
                .is_some()
        );
        assert_eq!(store.list_secret_keys(bot.id).unwrap().len(), 1);
    }

    #[test]
    fn acl_replace_merges_duplicates_and_migrates_paths() {
        let (_dir, store) = store();
        let bot = store.create_bot("Claude", "").unwrap();
        store
            .replace_acl(
                bot.id,
                &[
                    allow(ScopeType::Group("docs".into())),
                    AclRule::new(ScopeType::Group("docs".into()), false, true, true),
                    AclRule::new(ScopeType::File("docs/a.md".into()), true, false, false),
                ],
            )
            .unwrap();
        let rules = store.get_acl(bot.id).unwrap();
        assert_eq!(rules.len(), 2);
        assert!(rules[0].can_read && rules[0].can_write && rules[0].can_delete);

        store
            .migrate_acl_paths(&[("docs".into(), "archive/docs".into())])
            .unwrap();
        let rules = store.get_acl(bot.id).unwrap();
        assert!(
            rules
                .iter()
                .any(|r| matches!(&r.scope, ScopeType::Group(p) if p == "archive/docs"))
        );
        assert!(
            rules
                .iter()
                .any(|r| matches!(&r.scope, ScopeType::File(p) if p == "archive/docs/a.md"))
        );
    }

    #[test]
    fn auth_code_is_one_shot_and_replay_is_visible() {
        let (_dir, store) = store();
        let bot = store.create_bot("Bot", "").unwrap();
        store
            .insert_oauth_client(&StoredOauthClient {
                client_id: "cid".into(),
                client_name: "client".into(),
                redirect_uris: vec!["http://127.0.0.1:1/cb".into()],
                grant_types: vec!["authorization_code".into()],
                token_endpoint_auth_method: "none".into(),
                created_at: now_ms(),
            })
            .unwrap();
        let hash = [9u8; 32];
        store
            .insert_auth_code(
                &hash,
                "cid",
                bot.id,
                "family",
                "http://127.0.0.1:1/cb",
                "challenge",
                now_secs() + 60,
            )
            .unwrap();
        assert!(matches!(
            store.consume_auth_code(&hash).unwrap(),
            AuthCodeConsume::Valid(_)
        ));
        match store.consume_auth_code(&hash).unwrap() {
            AuthCodeConsume::Replayed { family_id } => assert_eq!(family_id, "family"),
            other => panic!("expected replay, got {other:?}"),
        }
    }

    #[test]
    fn audit_roundtrip() {
        let (_dir, store) = store();
        store
            .audit("bot", "1", "read_markdown", "a.md", "ok")
            .unwrap();
        store
            .audit("bot", "1", "delete_markdown", "b.md", "denied")
            .unwrap();
        let rows = store.list_audit(10, 0).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].result, "denied");
    }
}

//! In-memory pending OAuth consent registry and the desktop wake-up channel
//! (`architecture.md` §5.3).
//!
//! `GET /oauth/authorize` registers a five-minute `PendingConsent` and immediately notifies the
//! native layer through a `tokio::sync::broadcast` channel. Milestone 3's GUI subscribes to that
//! channel and maps each event to a native window that is raised to the front; the browser only
//! polls the tiny status endpoint until the user resolves the consent.
//!
//! The state machine is deliberately explicit — `Pending -> Resolving -> Resolved | Denied` —
//! with an atomic claim so two concurrent accepts can never mint two bots or two authorization
//! codes. Whoever loses that race receives an HTTP 409.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::sync::broadcast;

/// Pending consent lifetime.
pub const CONSENT_TTL: Duration = Duration::from_secs(300);

/// A pending desktop OAuth authorization awaiting confirmation in the native GUI.
#[derive(Debug, Clone, Serialize)]
pub struct ConsentRequest {
    pub consent_id: String,
    pub client_id: String,
    pub client_name: String,
    pub redirect_uri: String,
    pub state: Option<String>,
    pub code_challenge: String,
    pub suggested_scopes: Vec<String>,
    #[serde(skip)]
    pub created: Instant,
}

#[derive(Debug, Clone)]
pub enum ConsentState {
    Pending,
    /// A resolver has atomically claimed this consent and is creating the bot/grant.
    Resolving,
    /// Consent granted; browser may redirect to this URL (already contains the one-time code).
    Resolved {
        redirect_url: String,
    },
    Denied {
        redirect_url: String,
    },
}

impl ConsentState {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Resolving => "resolving",
            Self::Resolved { .. } => "resolved",
            Self::Denied { .. } => "denied",
        }
    }

    pub fn redirect_url(&self) -> Option<&str> {
        match self {
            Self::Resolved { redirect_url } | Self::Denied { redirect_url } => Some(redirect_url),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ConsentStatus {
    pub client_name: String,
    pub client_id: String,
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirect_url: Option<String>,
}

/// Event delivered to the native layer (Milestone 3 maps `Requested` to
/// `UiEvent::OAuthConsentRequested` and raises the window).
#[derive(Debug, Clone)]
pub enum ConsentEvent {
    Requested(ConsentRequest),
    Resolved {
        consent_id: String,
        granted: bool,
    },
    /// A bot's OAuth token set changed (issued, rotated or revoked). The native management
    /// window must refresh its list instead of waiting for the next manual reload.
    BotTokensChanged {
        bot_id: i64,
    },
}

/// In-memory pending-consent registry (5-minute TTL) plus wake-up broadcast.
pub struct ConsentRegistry {
    entries: Mutex<HashMap<String, (ConsentRequest, ConsentState)>>,
    events: broadcast::Sender<ConsentEvent>,
}

impl Default for ConsentRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ConsentRegistry {
    pub fn new() -> Self {
        let (events, _) = broadcast::channel(64);
        Self {
            entries: Mutex::new(HashMap::new()),
            events,
        }
    }

    /// Subscribe the native GUI to consent requests/resolutions.
    pub fn subscribe(&self) -> broadcast::Receiver<ConsentEvent> {
        self.events.subscribe()
    }

    pub fn insert(&self, request: ConsentRequest) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        map.retain(|_, (req, _)| now.duration_since(req.created) < CONSENT_TTL);
        map.insert(
            request.consent_id.clone(),
            (request.clone(), ConsentState::Pending),
        );
        drop(map);
        let _ = self.events.send(ConsentEvent::Requested(request));
    }

    pub fn get(&self, consent_id: &str) -> Option<ConsentStatus> {
        let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.get(consent_id).map(|(req, state)| ConsentStatus {
            client_name: req.client_name.clone(),
            client_id: req.client_id.clone(),
            state: state.label(),
            redirect_url: state.redirect_url().map(str::to_string),
        })
    }

    pub fn request(&self, consent_id: &str) -> Option<ConsentRequest> {
        let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.get(consent_id).map(|(req, _)| req.clone())
    }

    /// Atomically claim a pending consent for resolution. Only one caller can win, so duplicate
    /// or concurrent `resolve` requests cannot create duplicate bots/codes.
    pub fn begin_resolve(&self, consent_id: &str) -> bool {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, slot)) = map.get_mut(consent_id)
            && matches!(slot, ConsentState::Pending)
        {
            *slot = ConsentState::Resolving;
            return true;
        }
        false
    }

    /// Release a claim after the grant failed, so the caller may retry.
    pub fn release_resolve(&self, consent_id: &str) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, slot)) = map.get_mut(consent_id)
            && matches!(slot, ConsentState::Resolving)
        {
            *slot = ConsentState::Pending;
        }
    }

    pub fn resolve(&self, consent_id: &str, state: ConsentState) -> bool {
        let granted = matches!(state, ConsentState::Resolved { .. });
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let updated = if let Some((_, slot)) = map.get_mut(consent_id) {
            if matches!(slot, ConsentState::Pending | ConsentState::Resolving) {
                *slot = state;
                true
            } else {
                false
            }
        } else {
            false
        };
        drop(map);
        if updated {
            let _ = self.events.send(ConsentEvent::Resolved {
                consent_id: consent_id.to_string(),
                granted,
            });
        }
        updated
    }

    pub fn remove(&self, consent_id: &str) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(consent_id);
    }

    /// Notify the native layer that a bot's OAuth token set changed.
    pub fn notify_bot_tokens_changed(&self, bot_id: i64) {
        let _ = self.events.send(ConsentEvent::BotTokensChanged { bot_id });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: &str) -> ConsentRequest {
        ConsentRequest {
            consent_id: id.into(),
            client_id: "client".into(),
            client_name: "Cursor".into(),
            redirect_uri: "http://127.0.0.1:9999/cb".into(),
            state: Some("s".into()),
            code_challenge: "ch".into(),
            suggested_scopes: vec!["docs".into()],
            created: Instant::now(),
        }
    }

    #[test]
    fn consent_registry_resolves_exactly_once() {
        let reg = ConsentRegistry::new();
        reg.insert(request("c1"));
        assert_eq!(reg.get("c1").unwrap().state, "pending");
        assert!(reg.begin_resolve("c1"));
        // A second concurrent resolver must lose the race.
        assert!(!reg.begin_resolve("c1"));
        assert_eq!(reg.get("c1").unwrap().state, "resolving");
        reg.release_resolve("c1");
        assert!(reg.begin_resolve("c1"));
        assert!(reg.resolve(
            "c1",
            ConsentState::Resolved {
                redirect_url: "http://x".into()
            }
        ));
        assert!(!reg.begin_resolve("c1"));
        // A second resolve (e.g. duplicate HTTP request) must be reported as a conflict.
        assert!(!reg.resolve(
            "c1",
            ConsentState::Denied {
                redirect_url: "http://y".into()
            }
        ));
        assert_eq!(reg.get("c1").unwrap().state, "resolved");
    }

    #[tokio::test]
    async fn insert_wakes_native_subscriber() {
        let reg = ConsentRegistry::new();
        let mut rx = reg.subscribe();
        reg.insert(request("c2"));
        match rx.recv().await.unwrap() {
            ConsentEvent::Requested(req) => assert_eq!(req.consent_id, "c2"),
            other => panic!("expected Requested, got {other:?}"),
        }
    }
}

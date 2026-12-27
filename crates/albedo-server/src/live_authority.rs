//! The live-connection registry.
//!
//! Every live connection (a PHOSPHOR lane, an SSE patch stream, a WebTransport
//! session) registers here while it is open. A visitor's connection closes when
//! the token it was admitted with runs out.
//!
//! A connection registers **before** its identity is resolved ([`LiveRegistry::open`])
//! and goes live once it is known ([`LiveRegistry::admit`]).
//!
//! ## The cutoff
//!
//! An emitter loads the state immediately before handing a frame to the response
//! body or the QUIC stream ([`LiveEntry::admits`]); a frame handed off after a
//! load that saw `Live` may still reach the client, nothing after the close
//! does. `Closed` is terminal: [`LiveEntry::promote`] is a compare-and-swap that
//! fails once the entry is closed.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use dashmap::DashMap;
use tokio::sync::Notify;

use crate::auth::Identity;

/// Which transport an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveKind {
    /// A PHOSPHOR trunk.
    Phosphor,
    /// A standalone SSE patch stream.
    Sse,
    /// A WebTransport session.
    WebTransport,
}

/// An entry's lifecycle. Stored in an `AtomicU8`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LiveState {
    /// Registered; not admitted yet. Emits nothing protected.
    Opening = 0,
    /// Admitted under current authority.
    Live = 1,
    /// Closed. Terminal.
    Closed = 2,
}

impl LiveState {
    const fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Opening,
            1 => Self::Live,
            _ => Self::Closed,
        }
    }
}

type CloseHook = Box<dyn FnOnce() + Send>;

/// One registered live connection.
pub struct LiveEntry {
    id: u64,
    kind: LiveKind,
    state: AtomicU8,
    /// When the visitor's sign-in runs out, epoch ms. Set once, on admission.
    expires_at: OnceLock<i64>,
    /// Fires once when the entry closes. `notify_one` leaves a permit, so an
    /// emitter between polls still sees it.
    closed: Notify,
    /// Teardown to run on close (removing subscriptions installed earlier).
    hooks: Mutex<Vec<CloseHook>>,
}

impl std::fmt::Debug for LiveEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveEntry")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("state", &self.state())
            .field("expires_at", &self.expires_at.get())
            .finish()
    }
}

impl LiveEntry {
    /// The entry's current state.
    #[must_use]
    pub fn state(&self) -> LiveState {
        LiveState::from_u8(self.state.load(Ordering::Acquire))
    }

    /// **Handoff admission.** Load immediately before handing a protected frame
    /// to the response body or the QUIC send stream; hand it off only on `true`.
    #[inline]
    #[must_use]
    pub fn admits(&self) -> bool {
        self.state.load(Ordering::Acquire) == LiveState::Live as u8
    }

    /// Whether the entry has closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.state() == LiveState::Closed
    }

    /// The transport.
    #[must_use]
    pub const fn kind(&self) -> LiveKind {
        self.kind
    }

    /// `Opening → Live`. Fails, and leaves the entry closed, once it is closed.
    pub fn promote(&self) -> bool {
        self.state
            .compare_exchange(
                LiveState::Opening as u8,
                LiveState::Live as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Close. Idempotent; returns `true` only for the call that closed it.
    pub fn close(&self) -> bool {
        let previous = self.state.swap(LiveState::Closed as u8, Ordering::AcqRel);
        if previous == LiveState::Closed as u8 {
            return false;
        }
        self.closed.notify_one();
        // Hooks are drained before user callbacks run; poisoning cannot leave
        // a partially executed callback in this owned list.
        let hooks = std::mem::take(
            &mut *self
                .hooks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for hook in hooks {
            hook();
        }
        true
    }

    /// Resolves once the entry is closed.
    pub async fn wait_closed(&self) {
        if self.is_closed() {
            return;
        }
        self.closed.notified().await;
    }

    /// Run `hook` when the entry closes — or now, if it already has.
    ///
    /// Installation and close coordinate under the hooks lock: a hook added
    /// after `close` took the list runs here instead, so a subscription
    /// installed across an await can never outlive a close it raced.
    pub fn on_close(&self, hook: impl FnOnce() + Send + 'static) {
        let mut hooks = self
            .hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.is_closed() {
            drop(hooks);
            hook();
            return;
        }
        hooks.push(Box::new(hook));
    }
}

/// Removes the entry from the registry when dropped — retention is exactly the
/// connection's lifetime. Dropping also closes it, so a cancelled open leaves
/// nothing behind.
pub struct LiveHandle {
    registry: Arc<LiveRegistry>,
    entry: Arc<LiveEntry>,
}

impl LiveHandle {
    /// The entry.
    #[must_use]
    pub const fn entry(&self) -> &Arc<LiveEntry> {
        &self.entry
    }
}

impl Drop for LiveHandle {
    fn drop(&mut self) {
        self.entry.close();
        self.registry.remove(&self.entry);
    }
}

/// The registry.
#[derive(Default)]
pub struct LiveRegistry {
    next_id: AtomicU64,
    entries: DashMap<u64, Arc<LiveEntry>>,
    /// Signed-in entries ordered by expiry, so a tick costs O(expired), not
    /// O(connections).
    expiries: Mutex<BTreeSet<(i64, u64)>>,
}

impl LiveRegistry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many entries are registered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether none are.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Register a connection. Resolve who it is, then call [`Self::admit`].
    #[must_use]
    pub fn open(self: &Arc<Self>, kind: LiveKind) -> LiveHandle {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let entry = Arc::new(LiveEntry {
            id,
            kind,
            state: AtomicU8::new(LiveState::Opening as u8),
            expires_at: OnceLock::new(),
            closed: Notify::new(),
            hooks: Mutex::new(Vec::new()),
        });
        self.entries.insert(id, entry.clone());
        LiveHandle {
            registry: self.clone(),
            entry,
        }
    }

    /// Take the connection live for `identity`, unless its sign-in has already
    /// run out or the connection closed meanwhile. Returns whether it is live.
    pub fn admit(&self, handle: &LiveHandle, identity: &Identity) -> bool {
        let entry = &handle.entry;
        let until = identity
            .principal()
            .and_then(|principal| principal.session_expires_at);
        if let Some(until) = until {
            if entry.expires_at.set(until).is_ok() {
                self.expiries().insert((until, entry.id));
            }
            // Resolving who it is, or the middleware, may have outlasted the
            // token. Never take that stale answer live.
            if until <= crate::auth::now_ms() {
                entry.close();
                return false;
            }
        }
        entry.promote()
    }

    /// Close entries whose sign-in ran out at or before `now`. Returns how many.
    pub fn close_expired(&self, now: i64) -> usize {
        let mut due = Vec::new();
        {
            let mut expiries = self.expiries();
            while let Some(&(at, id)) = expiries.first() {
                if at > now {
                    break;
                }
                expiries.pop_first();
                due.push(id);
            }
        }
        // Closing runs hooks, and hooks must not run under a registry lock.
        due.into_iter()
            .filter_map(|id| self.entries.get(&id).map(|entry| entry.clone()))
            .filter(|entry| entry.close())
            .count()
    }

    fn remove(&self, entry: &LiveEntry) {
        if self.entries.remove(&entry.id).is_none() {
            return;
        }
        if let Some(until) = entry.expires_at.get() {
            self.expiries().remove(&(*until, entry.id));
        }
    }

    fn expiries(&self) -> std::sync::MutexGuard<'_, BTreeSet<(i64, u64)>> {
        self.expiries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// How often the sweep runs.
pub const SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Close connections as their sign-ins run out.
pub fn start_expiry_sweep(registry: Arc<LiveRegistry>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SWEEP_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            registry.close_expired(crate::auth::now_ms());
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use dom_render_compiler::auth::{Principal, PrincipalId};
    use std::sync::atomic::AtomicUsize;

    fn until(expires_at: i64) -> Identity {
        let mut principal = Principal::new(PrincipalId::parse("u_ada").unwrap(), "supabase");
        principal.session_expires_at = Some(expires_at);
        Identity::of(principal)
    }

    fn far() -> i64 {
        crate::auth::now_ms() + 60_000
    }

    #[test]
    fn closed_is_terminal_and_promote_cannot_reopen() {
        let registry = Arc::new(LiveRegistry::new());
        let handle = registry.open(LiveKind::Sse);
        assert!(!handle.entry().admits(), "opening emits nothing protected");
        assert!(handle.entry().close());
        assert!(!handle.entry().close(), "only the first close reports it");
        assert!(!registry.admit(&handle, &Identity::Anonymous));
        assert!(!handle.entry().admits());
    }

    #[test]
    fn expiry_closes_due_entries_only() {
        let registry = Arc::new(LiveRegistry::new());
        let now = crate::auth::now_ms();
        let [due, later, anonymous] = [
            until(now + 30_000),
            until(now + 90_000),
            Identity::Anonymous,
        ]
        .map(|identity| {
            let handle = registry.open(LiveKind::Phosphor);
            assert!(registry.admit(&handle, &identity));
            handle
        });
        assert_eq!(registry.close_expired(now + 30_000), 1);
        assert!(due.entry().is_closed());
        assert!(later.entry().admits() && anonymous.entry().admits());
    }

    #[test]
    fn an_open_delayed_past_expiry_is_not_admitted() {
        let registry = Arc::new(LiveRegistry::new());
        let handle = registry.open(LiveKind::WebTransport);
        assert!(!registry.admit(&handle, &until(crate::auth::now_ms() - 1)));
        assert!(handle.entry().is_closed());
    }

    #[test]
    fn a_hook_runs_once_whether_installed_before_or_after_the_close() {
        let registry = Arc::new(LiveRegistry::new());
        let handle = registry.open(LiveKind::Sse);
        let ran = Arc::new(AtomicUsize::new(0));
        let hook = |ran: &Arc<AtomicUsize>| {
            let ran = ran.clone();
            move || {
                ran.fetch_add(1, Ordering::SeqCst);
            }
        };
        handle.entry().on_close(hook(&ran));
        handle.entry().close();
        handle.entry().on_close(hook(&ran));
        handle.entry().close();
        assert_eq!(ran.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn dropping_the_handle_closes_and_unregisters() {
        let registry = Arc::new(LiveRegistry::new());
        let handle = registry.open(LiveKind::Sse);
        assert!(registry.admit(&handle, &until(far())));
        let entry = handle.entry().clone();
        drop(handle);
        assert!(registry.is_empty() && registry.expiries().is_empty());
        tokio::time::timeout(std::time::Duration::from_secs(1), entry.wait_closed())
            .await
            .unwrap();
    }
}

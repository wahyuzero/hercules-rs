#![forbid(unsafe_code)]

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::config::ConfigDict;

/// Listener callback type: receives the `{"message", "type"}` notification.
pub type ListenerFn = Arc<dyn Fn(&ConfigDict) + Send + Sync>;

static NEXT_LISTENER_ID: AtomicU64 = AtomicU64::new(1);

/// Error type for the notification module (kept for API symmetry; the
/// upstream paths that could raise are swallowed into logs).
#[derive(Debug, Clone)]
pub struct NotificationError {
    class: &'static str,
    message: String,
}

impl NotificationError {
    pub fn class(&self) -> &'static str {
        self.class
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for NotificationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for NotificationError {}

struct ListenerEntry {
    id: u64,
    callback: ListenerFn,
}

/// NotificationManager handles the dispatching of notifications to registered
/// listeners.
#[derive(Default)]
pub struct NotificationManager {
    listeners: Mutex<Vec<ListenerEntry>>,
    is_hub: bool,
}

/// Handle returned by `register_listener`; pass it to `unregister_listener`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListenerHandle(pub u64);

impl NotificationManager {
    /// Initialize the NotificationManager with no listeners.
    pub fn new() -> Self {
        Self { listeners: Mutex::new(Vec::new()), is_hub: false }
    }

    fn with_hub_flag(mut self, is_hub: bool) -> Self {
        self.is_hub = is_hub;
        self
    }

    /// Notify all registered listeners with a message and its type.
    ///
    /// Notifications dispatched on a non-hub instance are also forwarded to
    /// the module-level `notification_hub`. Forwarding never raises and
    /// cannot recurse.
    pub fn notify(&self, message: &str, message_type: &str) {
        let mut notification = ConfigDict::new();
        notification.insert("message".to_string(), serde_json::json!(message));
        notification.insert("type".to_string(), serde_json::json!(message_type));

        // Iterate a snapshot (upstream iterates `list(self.listeners)`) so a
        // listener registering/unregistering mid-delivery cannot corrupt the
        // loop; the snapshot is released before calling out.
        let snapshot: Vec<ListenerFn> = {
            let listeners = self.listeners.lock().unwrap_or_else(|p| p.into_inner());
            listeners.iter().map(|l| Arc::clone(&l.callback)).collect()
        };

        for listener in &snapshot {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                listener(&notification);
            }));
            if let Err(exc) = result {
                // One raising listener must never break delivery to the others.
                let text = if let Some(s) = exc.downcast_ref::<&str>() {
                    (*s).to_string()
                } else if let Some(s) = exc.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "unknown listener error".to_string()
                };
                crate::log_error!("Notification listener <closure> failed: {}", text);
            }
        }

        if !self.is_hub {
            let hub = get_notification_hub();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                hub.notify(message, message_type);
            }));
            if let Err(exc) = result {
                let text = if let Some(s) = exc.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "hub forwarding failed".to_string()
                };
                crate::log_debug!("Failed to forward notification to hub: {}", text);
            }
        }

        if self.listeners.lock().unwrap_or_else(|p| p.into_inner()).is_empty() {
            crate::log_debug!(
                "No listeners available, discarding message: {}",
                serde_json::to_string(&notification).unwrap_or_default()
            );
        }
    }

    /// Register a new listener to receive notifications; returns the handle
    /// used for unregistration.
    pub fn register_listener(&self, listener: ListenerFn) -> ListenerHandle {
        let id = NEXT_LISTENER_ID.fetch_add(1, Ordering::SeqCst);
        let mut listeners = self.listeners.lock().unwrap_or_else(|p| p.into_inner());
        listeners.push(ListenerEntry { id, callback: listener });
        ListenerHandle(id)
    }

    /// Unregister a listener; unknown handles are ignored and logged at debug
    /// instead of raising.
    pub fn unregister_listener(&self, handle: ListenerHandle) {
        let mut listeners = self.listeners.lock().unwrap_or_else(|p| p.into_inner());
        let len_before = listeners.len();
        listeners.retain(|l| l.id != handle.0);
        if listeners.len() == len_before {
            crate::log_debug!(
                "unregister_listener called for a listener that is not registered: {:?}",
                handle.0
            );
        }
    }

    /// Number of currently registered listeners.
    pub fn listener_count(&self) -> usize {
        self.listeners.lock().unwrap_or_else(|p| p.into_inner()).len()
    }
}

fn hub_cell() -> &'static NotificationManager {
    static HUB: OnceLock<NotificationManager> = OnceLock::new();
    HUB.get_or_init(|| NotificationManager::new().with_hub_flag(true))
}

/// Return the process-wide notification hub singleton.
///
/// Listeners registered on this hub receive every notification dispatched
/// through any `NotificationManager` instance in the process.
pub fn get_notification_hub() -> &'static NotificationManager {
    hub_cell()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn notify_reaches_listeners_and_hub() {
        static SEEN_LOCAL: AtomicUsize = AtomicUsize::new(0);
        static SEEN_HUB: AtomicUsize = AtomicUsize::new(0);

        // Reset the hub listeners between test runs by tracking ids.
        let hub = get_notification_hub();

        let manager = NotificationManager::new();
        let handle = manager.register_listener(Arc::new(|_n| {
            SEEN_LOCAL.fetch_add(1, Ordering::SeqCst);
        }));
        // Register a panic-raising listener: must not break delivery.
        manager.register_listener(Arc::new(|_n| panic!("listener boom")));
        manager.register_listener(Arc::new(|_n| {
            SEEN_LOCAL.fetch_add(10, Ordering::SeqCst);
        }));

        manager.notify("hello", "step");
        assert_eq!(SEEN_LOCAL.load(Ordering::SeqCst), 11);

        // Forwarding reaches the hub.
        let hub_handle = hub.register_listener(Arc::new(|_n| {
            SEEN_HUB.fetch_add(1, Ordering::SeqCst);
        }));
        manager.notify("again", "action");
        assert!(SEEN_HUB.load(Ordering::SeqCst) >= 1);
        assert_eq!(SEEN_LOCAL.load(Ordering::SeqCst), 22);

        manager.unregister_listener(handle);
        assert_eq!(manager.listener_count(), 2);
        hub.unregister_listener(hub_handle);
    }

    #[test]
    fn unregister_unknown_listener_is_silent() {
        let manager = NotificationManager::new();
        manager.unregister_listener(ListenerHandle(9999)); // debug log only
        assert_eq!(manager.listener_count(), 0);
    }

    #[test]
    fn notification_shape_message_and_type() {
        let manager = NotificationManager::new();
        let got = Arc::new(Mutex::new(Vec::<ConfigDict>::new()));
        let sink = Arc::clone(&got);
        manager.register_listener(Arc::new(move |n| {
            sink.lock().unwrap().push(n.clone());
        }));
        manager.notify("m1", "info");
        let seen = got.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let n = &seen[0];
        // key order: message, type
        let keys: Vec<&String> = n.keys().collect();
        assert_eq!(keys, vec!["message", "type"]);
        assert_eq!(n.get("message"), Some(&json!("m1")));
        assert_eq!(n.get("type"), Some(&json!("info")));
    }

    #[test]
    fn hub_singleton_is_same_instance() {
        assert!(std::ptr::eq(get_notification_hub(), get_notification_hub()));
    }
}

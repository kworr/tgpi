use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use ttl_cache::TtlCache;

use crate::bot::progress::ToolCall;
use crate::bot::state::ChatKey;
use crate::bot::transport;

pub(crate) struct ActiveTool {
    pub call: ToolCall,
    pub tail: Vec<String>,
    pub first_chunk: Option<String>,
    pub message_ids: Vec<transport::MessageId>,
}

impl ActiveTool {
    pub(crate) fn new(call: ToolCall) -> Self {
        Self {
            call,
            tail: Vec::new(),
            first_chunk: None,
            message_ids: Vec::new(),
        }
    }
}

pub(crate) type ActiveTools = HashMap<String, ActiveTool>;

/// Capacity for restored calls only; checked-out active calls are pinned outside the cache.
pub(crate) const TOOL_STATE_CAPACITY: usize = 1024;
const DEFAULT_PI_TIMEOUT_SECS: u64 = 1800;

pub(crate) fn tool_state_ttl(pi_timeout_secs: u64) -> Duration {
    Duration::from_secs(pi_timeout_secs.saturating_mul(3))
}

type ToolKey = (ChatKey, String);

/// Process-lifetime tool state shared by successive owners of one conversation.
#[derive(Clone)]
pub(crate) struct ToolStateStore {
    inner: Arc<Mutex<TtlCache<ToolKey, ActiveTool>>>,
    ttl: Duration,
}

impl Default for ToolStateStore {
    fn default() -> Self {
        Self::with_ttl(tool_state_ttl(DEFAULT_PI_TIMEOUT_SECS))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl ToolStateStore {
    pub(crate) fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TtlCache::new(capacity))),
            ttl,
        }
    }

    pub(crate) fn with_ttl(ttl: Duration) -> Self {
        Self::new(TOOL_STATE_CAPACITY, ttl)
    }

    /// Check out calls so capacity eviction and TTL cannot discard active work.
    pub(crate) fn take(&self, key: &ChatKey) -> ActiveTools {
        let mut cache = lock(&self.inner);
        let call_ids: Vec<String> = cache
            .iter()
            .filter(|((chat_key, _), _)| chat_key == key)
            .map(|((_, call_id), _)| call_id.clone())
            .collect();
        call_ids
            .into_iter()
            .filter_map(|call_id| {
                let tool_key = (key.clone(), call_id);
                cache
                    .remove(&tool_key)
                    .map(|tool| (tool_key.1, tool))
            })
            .collect()
    }

    /// Return calls on drop. Existing call IDs win over stale restored state.
    pub(crate) fn restore(&self, key: &ChatKey, tools: ActiveTools) {
        let mut cache = lock(&self.inner);
        let _ = cache.iter().count();
        for (call_id, tool) in tools {
            let tool_key = (key.clone(), call_id);
            if cache.contains_key(&tool_key) {
                continue;
            }
            cache.insert(tool_key, tool, self.ttl);
        }
    }

    /// Purge expired restored entries during independent maintenance.
    pub(crate) fn purge(&self) {
        let _ = lock(&self.inner).iter().count();
    }
}

/// Own checked-out calls and return them on every Rust drop path.
pub(crate) struct ToolStateGuard {
    store: ToolStateStore,
    key: ChatKey,
    tools: Option<ActiveTools>,
}

impl ToolStateGuard {
    pub(crate) fn new(store: ToolStateStore, key: &ChatKey) -> Self {
        let tools = store.take(key);
        Self {
            store,
            key: key.clone(),
            tools: Some(tools),
        }
    }
}

impl std::ops::Deref for ToolStateGuard {
    type Target = ActiveTools;

    fn deref(&self) -> &Self::Target {
        self.tools.as_ref().expect("checked-out tool state")
    }
}

impl std::ops::DerefMut for ToolStateGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.tools.as_mut().expect("checked-out tool state")
    }
}

impl Drop for ToolStateGuard {
    fn drop(&mut self) {
        if let Some(tools) = self.tools.take() {
            self.store.restore(&self.key, tools);
        }
    }
}

/// Insert a new call or enrich the existing call with its execution arguments.
/// Returns whether this call was already present.
pub(crate) fn start(
    tools: &mut ActiveTools,
    tool_call_id: String,
    tool_name: String,
    summary: Option<String>,
) -> bool {
    let repeated = tools.contains_key(&tool_call_id);
    let summary = summary.or_else(|| {
        tools
            .get(&tool_call_id)
            .and_then(|tool| tool.call.summary.clone())
    });
    if repeated {
        if let Some(tool) = tools.get_mut(&tool_call_id) {
            tool.call.summary = summary;
        }
    } else {
        tools.insert(
            tool_call_id.clone(),
            ActiveTool::new(ToolCall::new(tool_call_id, tool_name, summary)),
        );
    }
    repeated
}

/// Append output to the call identified by the event, not the latest call.
pub(crate) fn output(tools: &mut ActiveTools, tool_call_id: &str, output: &str) {
    if let Some(tool) = tools.get_mut(tool_call_id) {
        crate::bot::progress::push_tail(&mut tool.tail, output);
    }
}

/// Remove a completed call only after its final duration was published.
pub(crate) fn finish(tools: &mut ActiveTools, tool_call_id: &str, published: bool) {
    if published {
        tools.remove(tool_call_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_events_are_tracked_by_call_id() {
        let mut tools = ActiveTools::new();
        assert!(!start(&mut tools, "one".to_string(), "bash".to_string(), None));
        assert!(!start(&mut tools, "two".to_string(), "bash".to_string(), None));

        output(&mut tools, "one", "first output");
        assert!(start(
            &mut tools,
            "one".to_string(),
            "bash".to_string(),
            Some("cargo test".to_string()),
        ));

        assert_eq!(tools.len(), 2);
        assert_eq!(tools["one"].tail, vec!["first output"]);
        assert_eq!(tools["one"].call.summary.as_deref(), Some("cargo test"));
        assert!(tools["two"].tail.is_empty());

        finish(&mut tools, "one", false);
        assert!(tools.contains_key("one"));
        finish(&mut tools, "one", true);
        assert!(!tools.contains_key("one"));
        assert!(tools.contains_key("two"));
    }

    #[test]
    fn guard_hands_unfinished_tools_to_the_next_owner() {
        let store = ToolStateStore::default();
        let key = "10::20".to_string();
        {
            let mut tools = ToolStateGuard::new(store.clone(), &key);
            start(&mut tools, "call".to_string(), "bash".to_string(), None);
        }

        let mut recovered = ToolStateGuard::new(store.clone(), &key);
        assert!(recovered.contains_key("call"));
        finish(&mut recovered, "call", true);
    }

    #[test]
    fn ttl_is_refreshed_and_expired_tools_are_not_handed_off() {
        smol::block_on(async {
            let store = ToolStateStore::new(8, std::time::Duration::from_millis(80));
            let refreshed_key = "10::20".to_string();
            let mut refreshed = ToolStateGuard::new(store.clone(), &refreshed_key);
            start(
                &mut refreshed,
                "call".to_string(),
                "bash".to_string(),
                None,
            );
            smol::Timer::after(std::time::Duration::from_millis(50)).await;
            output(&mut refreshed, "call", "new output");
            drop(refreshed);
            smol::Timer::after(std::time::Duration::from_millis(50)).await;
            assert!(store.take(&refreshed_key).contains_key("call"));

            let expired_key = "10::21".to_string();
            let mut expired = ToolStateGuard::new(store.clone(), &expired_key);
            start(&mut expired, "call".to_string(), "bash".to_string(), None);
            drop(expired);
            smol::Timer::after(std::time::Duration::from_millis(100)).await;
            assert!(store.take(&expired_key).is_empty());
        });
    }

    #[test]
    fn capacity_evicts_only_restored_tools() {
        let store = ToolStateStore::new(1, std::time::Duration::from_secs(60));
        let first_key = "10::20".to_string();
        let second_key = "10::21".to_string();
        let mut first = ToolStateGuard::new(store.clone(), &first_key);
        start(&mut first, "first".to_string(), "bash".to_string(), None);
        let mut second = ToolStateGuard::new(store.clone(), &second_key);
        start(
            &mut second,
            "second".to_string(),
            "bash".to_string(),
            None,
        );
        drop(second);
        assert!(first.contains_key("first"));
        drop(first);

        assert!(store.take(&second_key).is_empty());
        assert!(store.take(&first_key).contains_key("first"));
    }

    #[test]
    fn restore_preserves_newer_call_state() {
        let store = ToolStateStore::default();
        let key = "10::20".to_string();
        let mut stale = ActiveTools::new();
        start(
            &mut stale,
            "call".to_string(),
            "bash".to_string(),
            Some("old".to_string()),
        );
        let mut current = ActiveTools::new();
        start(
            &mut current,
            "call".to_string(),
            "bash".to_string(),
            Some("new".to_string()),
        );

        store.restore(&key, current);
        store.restore(&key, stale);

        let restored = store.take(&key);
        assert_eq!(restored["call"].call.summary.as_deref(), Some("new"));
    }
}

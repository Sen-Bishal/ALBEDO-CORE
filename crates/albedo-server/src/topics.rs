//! Bringing a declared source's current value into the topic registry.
//!
//! [`ResolvedSourceTopic`] says *which* topic a request needs; this says how its
//! value gets there. The upstream is the truth and the topic value is a cache,
//! so warming is idempotent, a miss is merely slower, and nothing here can be
//! the reason a page fails.
//!
//! Both callers go through [`TopicWarmer`]: a render before it reads a source,
//! and a subscribe before it snapshots each topic. If they filled topics by
//! different paths, the page could show one shape and the lane another.

use async_trait::async_trait;
use dom_render_compiler::runtime::ResolvedSourceTopic;

/// Fill source topics on demand.
///
/// Implementations must be **fail-soft**: an upstream can be down, rate-limited
/// or slow, none of which is a reason for a page to fail. A source that cannot
/// be warmed leaves its slot empty and is logged.
#[async_trait]
pub trait TopicWarmer: Send + Sync {
    /// Ensure every source's topic is registered and carries its current value.
    async fn warm_sources(&self, sources: &[ResolvedSourceTopic]) {
        let _ = sources;
    }
}

/// The warmer for a server with no declared sources. A topic it leaves alone
/// stays unregistered, which keeps *empty* and *unknown* apart.
pub struct NoTopicWarmer;

#[async_trait]
impl TopicWarmer for NoTopicWarmer {}

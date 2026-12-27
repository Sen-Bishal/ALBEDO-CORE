//! Running a module that answers one request: `src/middleware.ts`, or an endpoint
//! under `src/routes/`.
//!
//! Each pass runs on a pooled engine and either completes or suspends with the
//! calls it could not answer. A suspension releases the engine, charges every
//! staged call to the caller's **outbound** bucket and its host's shared one,
//! resolves them through APERTURE — egress policy and idempotency keys included —
//! appends the outcomes to an in-memory journal, and runs the next pass. The same
//! protocol an action uses, and the same `resolve_steps`.
//!
//! No durable ledger: the code decides a response and writes nothing here, so there
//! is no submit to answer from a log after a crash. The journal lives exactly as
//! long as the request.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::engine_pool::QuickJsEnginePool;

/// Which of the two a module is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Middleware,
    Endpoint,
}

/// The module, everything it imports, and the pool it loads them on.
pub(crate) struct RequestCode {
    kind: Kind,
    entry: Arc<str>,
    modules: Arc<Vec<(String, String)>>,
    pool: Arc<QuickJsEnginePool>,
}

impl RequestCode {
    pub(crate) fn new(
        kind: Kind,
        entry: &str,
        modules: Vec<(String, String)>,
        pool: Arc<QuickJsEnginePool>,
    ) -> Self {
        Self {
            kind,
            entry: Arc::from(entry),
            modules: Arc::new(modules),
            pool,
        }
    }

    /// The file it runs, as the build named it.
    pub(crate) fn entry(&self) -> &str {
        &self.entry
    }

    const fn what(&self) -> &'static str {
        match self.kind {
            Kind::Middleware => "middleware",
            Kind::Endpoint => "endpoint",
        }
    }

    /// Run it to an answer: its value, and the cookies it set.
    ///
    /// # Errors
    /// [`RunError::Refused`] when a call is over the caller's outbound budget;
    /// otherwise [`RunError::Failed`], naming the entry.
    pub(crate) async fn run(
        &self,
        request_json: String,
        context_json: String,
        scope: dom_render_compiler::runtime::request_scope::RequestScope,
        timeout: Duration,
        outbound: Outbound<'_>,
    ) -> Result<(Value, Vec<String>), RunError> {
        tokio::time::timeout(
            timeout,
            self.drive(&request_json, &context_json, scope, outbound),
        )
        .await
        .unwrap_or_else(|_| {
            Err(RunError::Failed(format!(
                "{} {} did not finish within {} ms",
                self.what(),
                self.entry,
                timeout.as_millis()
            )))
        })
    }

    async fn drive(
        &self,
        request_json: &str,
        context_json: &str,
        scope: dom_render_compiler::runtime::request_scope::RequestScope,
        outbound: Outbound<'_>,
    ) -> Result<(Value, Vec<String>), RunError> {
        use dom_render_compiler::aperture::{resolve_steps, Journal, DEFAULT_PASS_CAP};
        use dom_render_compiler::runtime::bridge::PendingStep;
        use dom_render_compiler::runtime::quickjs_engine::MiddlewareRun;
        use dom_render_compiler::runtime::web_api::ReplayOrigin;

        let kind = self.kind;
        let origin = ReplayOrigin::now();
        let scope = Arc::new(scope);
        let fail = |message: String| {
            RunError::Failed(format!("{} {}: {message}", self.what(), self.entry))
        };
        // Shared, not re-copied per pass: code that calls out runs its body
        // once per round trip, and the request it sees does not change.
        let request_json: Arc<str> = Arc::from(request_json);
        let context_json: Arc<str> = Arc::from(context_json);
        // Not built until a pass stages a call. Most code here never does, and
        // the journal's id is a random draw plus a format.
        let mut journal: Option<Journal> = None;

        for _ in 0..DEFAULT_PASS_CAP {
            let modules = Arc::clone(&self.modules);
            let entry = Arc::clone(&self.entry);
            let request_json = Arc::clone(&request_json);
            let context_json = Arc::clone(&context_json);
            let scope = Arc::clone(&scope);
            let journal_json = journal.as_ref().map(|j| j.to_script_value().to_string());

            let (pass, cookies) = self
                .pool
                .with_engine(
                    move |engine| -> Result<(MiddlewareRun, Vec<String>), String> {
                        use dom_render_compiler::runtime::engine::RuntimeEngine;
                        for (specifier, code) in modules.iter() {
                            engine
                                .load_module(specifier, code)
                                .map_err(|err| err.to_string())?;
                        }
                        engine.set_replay_origin(origin);
                        engine.set_request_scope(&scope);
                        let journal = journal_json.as_deref().unwrap_or("[]");
                        let pass = match kind {
                            Kind::Middleware => engine.eval_middleware(
                                &entry,
                                &request_json,
                                &context_json,
                                journal,
                            ),
                            Kind::Endpoint => {
                                engine.eval_endpoint(&entry, &request_json, &context_json, journal)
                            }
                        }
                        .map_err(|err| err.to_string())?;
                        Ok((pass, engine.take_set_cookies()))
                    },
                )
                .await
                .map_err(|err| fail(err.to_string()))?
                .map_err(RunError::Failed)?;

            let pending = match pass {
                MiddlewareRun::Completed(value) => return Ok((value, cookies)),
                MiddlewareRun::Suspended {
                    pending,
                    journal_len,
                } => {
                    let held = journal.as_ref().map_or(0, Journal::len);
                    if journal_len as usize != held {
                        return Err(fail(format!(
                            "a pass saw {journal_len} recorded fetch() answers but {held} exist"
                        )));
                    }
                    pending
                }
            };

            // Charged before anything leaves the process: an anonymous page view
            // that fans out to somebody else's API is the cheapest way to spend
            // an operator's quota, and a refusal after the fact saves nothing.
            for request in pending.iter().filter_map(PendingStep::as_fetch) {
                (outbound.admit)(&request.url).map_err(RunError::Refused)?;
            }
            // Random per request: this id only keys the `Idempotency-Key` a POST
            // carries, and a request that is retried by its client is a new decision.
            let journal = journal.get_or_insert_with(|| {
                Journal::new(format!("rq_{:016x}", rand::random::<u64>()), self.what())
            });
            resolve_steps(outbound.client, journal, &pending)
                .await
                .map_err(|err| fail(err.to_string()))?;
        }

        Err(fail(format!(
            "made fetch() calls across more than {DEFAULT_PASS_CAP} passes"
        )))
    }
}

/// What this code's `fetch()` goes out through, and what it is charged to.
pub struct Outbound<'a> {
    /// `None` only on a server built without one; a `fetch()` then fails loudly.
    pub client: Option<&'a dom_render_compiler::aperture::ApertureClient>,
    /// Charge one outbound call to this URL — the caller's bucket and the
    /// host's shared one — or say why not.
    pub admit: &'a (dyn Fn(&str) -> Result<(), dom_render_compiler::shutter::Verdict> + Sync),
}

/// Why it produced no answer.
pub enum RunError {
    /// It failed — threw, timed out, diverged, or returned something invalid.
    Failed(String),
    /// A `fetch()` was over the caller's outbound budget.
    Refused(dom_render_compiler::shutter::Verdict),
}

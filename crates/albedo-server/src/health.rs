//! A2 · `/_albedo/health` and `/_albedo/ready` — what Docker's `HEALTHCHECK`,
//! Fly's checks, a load balancer and a Kubernetes probe ask.
//!
//! 🔴 **The shipped `HEALTHCHECK` fetched `/`.** An app whose home page sits
//! behind sign-in answers that with a redirect, a slow one answers it late, a
//! broken one with a 500 — and each marks a healthy server unhealthy for an
//! orchestrator to kill. A probe has to ask the server, not the app.
//!
//! Two questions, because "no" means different things:
//!
//! - **health** — is the process answering? No render, no app code. A "no" here means *restart it*,
//!   so it must never say no for anything a restart would not fix.
//! - **ready** — should traffic come here? No while shutting down, so a load balancer stops sending
//!   requests *before* the drain closes connections — the half of a rolling deploy that otherwise
//!   drops them.
//!
//! Mounted on the router itself, ahead of dispatch: no middleware, no route
//! gate, no rate limit. A probe a sign-in gate could redirect, or that SHUTTER
//! could 429 because the prober shares an address with real traffic, is the
//! defect being replaced. The bodies name a state and nothing else — no
//! version, nothing a stranger could fingerprint.

use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio::sync::watch;

/// Liveness.
pub const HEALTH_PATH: &str = "/_albedo/health";

/// Readiness.
pub const READY_PATH: &str = "/_albedo/ready";

fn answer(status: StatusCode, state: &str) -> Response {
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_TYPE, "application/json"),
        ],
        format!("{{\"status\":\"{state}\"}}"),
    )
        .into_response()
}

/// `GET /_albedo/health`.
pub async fn health() -> Response {
    answer(StatusCode::OK, "ok")
}

/// What `/_albedo/ready` reads.
#[derive(Clone)]
pub struct Readiness {
    /// Flips once, when shutdown begins.
    pub shutdown: watch::Receiver<bool>,
}

/// `GET /_albedo/ready`.
pub async fn ready(readiness: Readiness) -> Response {
    if *readiness.shutdown.borrow() {
        return answer(StatusCode::SERVICE_UNAVAILABLE, "draining");
    }
    answer(StatusCode::OK, "ready")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_server_that_is_shutting_down_is_not_ready_but_still_alive() {
        let (tx, shutdown) = watch::channel(false);
        let readiness = Readiness { shutdown };
        assert_eq!(ready(readiness.clone()).await.status(), StatusCode::OK);
        tx.send(true).unwrap();
        assert_eq!(
            ready(readiness).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(health().await.status(), StatusCode::OK);
    }
}

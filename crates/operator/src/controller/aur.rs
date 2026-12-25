//! Keeps the controller's traffic to the AUR polite: one request at a time,
//! spaced out, and none at all for a while after one fails. The AUR resets
//! the connections of clients that send it bursts, and answers 429 to an
//! address that sent its RPC more than 4000 requests in a day.

use std::future::Future;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

/// The least time between the starts of two requests.
pub const SPACING: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
#[error("the AUR is unavailable; not asking it for {resume_in:?}")]
pub struct BackingOff {
    pub resume_in: Duration,
}

/// A failure that starts a pause.
pub struct Outage {
    /// How long the AUR asked to be left alone, when it said.
    pub retry_after: Option<Duration>,
}

pub struct AurGate {
    spacing: Duration,
    first_backoff: Duration,
    max_backoff: Duration,
    state: Mutex<State>,
}

struct State {
    next: Instant,
    backoff: Duration,
    paused_until: Option<Instant>,
}

impl AurGate {
    fn new(spacing: Duration, first_backoff: Duration, max_backoff: Duration) -> Self {
        AurGate {
            spacing,
            first_backoff,
            max_backoff,
            state: Mutex::new(State {
                next: Instant::now(),
                backoff: first_backoff,
                paused_until: None,
            }),
        }
    }

    /// For git: a failed request pauses for 5 minutes, up to an hour.
    pub fn git() -> Self {
        Self::new(SPACING, Duration::from_secs(5 * 60), Duration::from_secs(60 * 60))
    }

    /// For the RPC. Its limit counts a day from an address's first request,
    /// and requests over it still count, so the pauses are long: an hour, up
    /// to a day.
    pub fn rpc(spacing: Duration) -> Self {
        Self::new(spacing, Duration::from_secs(60 * 60), Duration::from_secs(24 * 60 * 60))
    }

    /// Runs a git `request` once it's this one's turn. Fails with
    /// [`BackingOff`] while a pause lasts, and when the AUR itself fails
    /// `request`, which starts a pause that doubles with each such failure in
    /// a row. A failure of one repo doesn't.
    pub async fn run<T>(&self, request: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
        self.run_with(request, |e| is_outage(e).then_some(Outage { retry_after: None }))
            .await
    }

    /// Like [`run`](Self::run), with `outage` saying which failures start a
    /// pause. One with `retry_after` pauses that long instead.
    pub async fn run_with<T>(
        &self,
        request: impl Future<Output = anyhow::Result<T>>,
        outage: impl FnOnce(&anyhow::Error) -> Option<Outage>,
    ) -> anyhow::Result<T> {
        let mut state = self.state.lock().await;
        let now = Instant::now();
        if let Some(until) = state.paused_until.filter(|u| *u > now) {
            return Err(BackingOff { resume_in: until - now }.into());
        }
        tokio::time::sleep_until(state.next).await;
        let result = request.await;
        let done = Instant::now();
        state.next = done + self.spacing;
        let e = match result {
            Ok(v) => {
                state.paused_until = None;
                state.backoff = self.first_backoff;
                return Ok(v);
            }
            Err(e) => e,
        };
        let Some(outage) = outage(&e) else {
            return Err(e);
        };
        let pause = match outage.retry_after {
            Some(asked) => asked.min(self.max_backoff),
            None => {
                let pause = state.backoff;
                state.backoff = (pause * 2).min(self.max_backoff);
                pause
            }
        };
        tracing::warn!("the AUR failed a request, pausing for {pause:?}: {e:#}");
        state.paused_until = Some(done + pause);
        Err(e.context(BackingOff { resume_in: pause }))
    }
}

/// Whether git failed to talk to the AUR at all (reset, refused, rate-limited,
/// timed out), as opposed to the AUR answering about one repo.
fn is_outage(e: &anyhow::Error) -> bool {
    let msg = format!("{e:#}");
    ["unable to access", "timed out", "RPC failed", "early EOF"]
        .iter()
        .any(|m| msg.contains(m))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST_BACKOFF: Duration = Duration::from_secs(5 * 60);
    const HOUR: Duration = Duration::from_secs(60 * 60);
    const RESET: &str = "git ls-remote failed: fatal: unable to access 'https://aur.archlinux.org/a.git/': Recv failure: Connection reset by peer";

    #[tokio::test(start_paused = true)]
    async fn spaces_requests_out() {
        let gate = AurGate::git();
        let start = Instant::now();
        for _ in 0..3 {
            gate.run(async { anyhow::Ok(()) }).await.unwrap();
        }
        assert_eq!(start.elapsed(), SPACING * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn pauses_after_a_failure_and_doubles_the_pause() {
        let gate = AurGate::git();
        let failed = gate
            .run(async { anyhow::Result::<()>::Err(anyhow::anyhow!(RESET)) })
            .await;
        assert_eq!(
            failed.unwrap_err().downcast_ref::<BackingOff>().unwrap().resume_in,
            FIRST_BACKOFF
        );

        let refused = gate.run(async { anyhow::Ok(()) }).await.unwrap_err();
        assert_eq!(refused.downcast_ref::<BackingOff>().unwrap().resume_in, FIRST_BACKOFF);

        tokio::time::advance(FIRST_BACKOFF).await;
        gate.run(async { anyhow::Result::<()>::Err(anyhow::anyhow!(RESET)) })
            .await
            .unwrap_err();
        let refused = gate.run(async { anyhow::Ok(()) }).await.unwrap_err();
        assert_eq!(
            refused.downcast_ref::<BackingOff>().unwrap().resume_in,
            FIRST_BACKOFF * 2
        );

        tokio::time::advance(FIRST_BACKOFF * 2).await;
        gate.run(async { anyhow::Ok(()) }).await.unwrap();
        gate.run(async { anyhow::Result::<()>::Err(anyhow::anyhow!(RESET)) })
            .await
            .unwrap_err();
        let refused = gate.run(async { anyhow::Ok(()) }).await.unwrap_err();
        assert_eq!(refused.downcast_ref::<BackingOff>().unwrap().resume_in, FIRST_BACKOFF);
    }

    #[tokio::test(start_paused = true)]
    async fn a_broken_repo_doesnt_pause_the_others() {
        let gate = AurGate::git();
        for _ in 0..2 {
            let failed = gate
                .run(async {
                    anyhow::Result::<()>::Err(anyhow::anyhow!("https://aur.archlinux.org/gone.git has no ref HEAD"))
                })
                .await
                .unwrap_err();
            assert!(failed.downcast_ref::<BackingOff>().is_none());
            gate.run(async { anyhow::Ok(()) }).await.unwrap();
        }
    }

    async fn rate_limited(gate: &AurGate, retry_after: Option<Duration>) -> Duration {
        let failed = gate
            .run_with(async { anyhow::Result::<()>::Err(anyhow::anyhow!("429")) }, |_| {
                Some(Outage { retry_after })
            })
            .await
            .unwrap_err();
        failed.downcast_ref::<BackingOff>().unwrap().resume_in
    }

    #[tokio::test(start_paused = true)]
    async fn the_rpc_pause_starts_at_an_hour_and_doubles_up_to_a_day() {
        let gate = AurGate::rpc(SPACING);
        let mut pauses = Vec::new();
        for _ in 0..7 {
            let pause = rate_limited(&gate, None).await;
            let refused = gate.run(async { anyhow::Ok(()) }).await.unwrap_err();
            assert_eq!(refused.downcast_ref::<BackingOff>().unwrap().resume_in, pause);
            tokio::time::advance(pause).await;
            pauses.push(pause);
        }
        assert_eq!(pauses, [1, 2, 4, 8, 16, 24, 24].map(|h| HOUR * h));

        gate.run(async { anyhow::Ok(()) }).await.unwrap();
        assert_eq!(rate_limited(&gate, None).await, HOUR);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_the_aur_asks_for_is_followed() {
        let gate = AurGate::rpc(SPACING);
        assert_eq!(rate_limited(&gate, Some(HOUR * 3)).await, HOUR * 3);
        tokio::time::advance(HOUR * 3 - SPACING).await;
        gate.run(async { anyhow::Ok(()) }).await.unwrap_err();
        tokio::time::advance(SPACING).await;
        gate.run(async { anyhow::Ok(()) }).await.unwrap();
        assert_eq!(rate_limited(&gate, Some(HOUR * 100)).await, HOUR * 24);
    }
}

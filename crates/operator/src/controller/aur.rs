//! Keeps the controller's git traffic to the AUR polite: one request at a
//! time, spaced out, and none at all for a while after one fails. The AUR
//! resets the connections of clients that send it bursts.

use std::future::Future;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

/// The least time between the starts of two requests.
const SPACING: Duration = Duration::from_secs(1);
const FIRST_BACKOFF: Duration = Duration::from_secs(5 * 60);
const MAX_BACKOFF: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, thiserror::Error)]
#[error("not asking the AUR until {resume_in:?} from now, after a failed request")]
pub struct BackingOff {
    pub resume_in: Duration,
}

pub struct AurGate {
    state: Mutex<State>,
}

struct State {
    next: Instant,
    backoff: Duration,
    paused_until: Option<Instant>,
}

impl Default for AurGate {
    fn default() -> Self {
        AurGate {
            state: Mutex::new(State {
                next: Instant::now(),
                backoff: FIRST_BACKOFF,
                paused_until: None,
            }),
        }
    }
}

impl AurGate {
    /// Runs `request` once it's this one's turn, or fails with [`BackingOff`]
    /// while a pause after a failure lasts. Any failure starts a pause, which
    /// doubles with each failure in a row.
    pub async fn run<T>(&self, request: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
        let mut state = self.state.lock().await;
        let now = Instant::now();
        if let Some(until) = state.paused_until.filter(|u| *u > now) {
            return Err(BackingOff { resume_in: until - now }.into());
        }
        tokio::time::sleep_until(state.next).await;
        let result = request.await;
        let done = Instant::now();
        state.next = done + SPACING;
        match &result {
            Ok(_) => {
                state.paused_until = None;
                state.backoff = FIRST_BACKOFF;
            }
            Err(e) => {
                tracing::warn!("the AUR failed a request, pausing for {:?}: {e:#}", state.backoff);
                state.paused_until = Some(done + state.backoff);
                state.backoff = (state.backoff * 2).min(MAX_BACKOFF);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn spaces_requests_out() {
        let gate = AurGate::default();
        let start = Instant::now();
        for _ in 0..3 {
            gate.run(async { anyhow::Ok(()) }).await.unwrap();
        }
        assert_eq!(start.elapsed(), SPACING * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn pauses_after_a_failure_and_doubles_the_pause() {
        let gate = AurGate::default();
        let failed = gate
            .run(async { anyhow::Result::<()>::Err(anyhow::anyhow!("reset")) })
            .await;
        assert!(failed.unwrap_err().downcast_ref::<BackingOff>().is_none());

        let refused = gate.run(async { anyhow::Ok(()) }).await.unwrap_err();
        assert_eq!(refused.downcast_ref::<BackingOff>().unwrap().resume_in, FIRST_BACKOFF);

        tokio::time::advance(FIRST_BACKOFF).await;
        gate.run(async { anyhow::Result::<()>::Err(anyhow::anyhow!("reset")) })
            .await
            .unwrap_err();
        let refused = gate.run(async { anyhow::Ok(()) }).await.unwrap_err();
        assert_eq!(
            refused.downcast_ref::<BackingOff>().unwrap().resume_in,
            FIRST_BACKOFF * 2
        );

        tokio::time::advance(FIRST_BACKOFF * 2).await;
        gate.run(async { anyhow::Ok(()) }).await.unwrap();
        gate.run(async { anyhow::Result::<()>::Err(anyhow::anyhow!("reset")) })
            .await
            .unwrap_err();
        let refused = gate.run(async { anyhow::Ok(()) }).await.unwrap_err();
        assert_eq!(refused.downcast_ref::<BackingOff>().unwrap().resume_in, FIRST_BACKOFF);
    }
}

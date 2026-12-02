//! Retain the turn's execution slot while a dispatched effect settles.
use anyhow::{Result, ensure};
use std::{
    future::{Future, pending},
    sync::{Arc, atomic::{AtomicUsize, Ordering}},
    time::Duration,
};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

tokio::task_local! {
    static HOSTED: Arc<Lease>;
}

pub(crate) struct Lease {
    expires_at_ms: i64,
    deadline: Instant,
    cancel: CancellationToken,
    active: AtomicUsize,
}

impl Lease {
    pub(crate) fn check(&self) -> Result<()> {
        ensure!(
            !self.cancel.is_cancelled()
                && Instant::now() < self.deadline
                && chrono::Utc::now().timestamp_millis() < self.expires_at_ms,
            "The hosted room execution lease ended"
        );
        Ok(())
    }
}

pub(crate) fn current_lease() -> Option<Arc<Lease>> {
    HOSTED.try_with(Arc::clone).ok()
}

pub(crate) fn expires_at_ms() -> Option<i64> {
    HOSTED.try_with(|lease| lease.expires_at_ms).ok()
}

pub(crate) fn check() -> Result<()> {
    HOSTED.try_with(|lease| lease.check()).unwrap_or(Ok(()))
}

pub(crate) struct Dispatched(Arc<Lease>);

impl Drop for Dispatched {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Take the guard only at the dispatch boundary, after any approval or validation.
pub(crate) fn enter() -> Result<Option<Dispatched>> {
    HOSTED.try_with(|lease| {
        lease.check()?;
        lease.active.fetch_add(1, Ordering::Relaxed);
        Ok(Some(Dispatched(lease.clone())))
    }).unwrap_or(Ok(None))
}

/// Recheck at the start of work queued on the blocking pool.
pub(crate) fn blocking<T: Send + 'static>(
    effect: impl FnOnce() -> Result<T> + Send + 'static,
) -> tokio::task::JoinHandle<Result<T>> {
    let lease = current_lease();
    tokio::task::spawn_blocking(move || {
        if let Some(lease) = lease {
            lease.check()?;
        }
        effect()
    })
}

pub(crate) async fn cancelled() {
    match HOSTED.try_with(|lease| lease.cancel.clone()) {
        Ok(cancel) => cancel.cancelled().await,
        Err(_) => pending::<()>().await,
    }
}

pub(crate) async fn drive<T>(
    expires_at_ms: Option<i64>,
    cancel: &CancellationToken,
    run: impl Future<Output = T>,
) -> Option<T> {
    let Some(expires_at_ms) = expires_at_ms else {
        return tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            result = run => Some(result),
        };
    };
    let millis = expires_at_ms.saturating_sub(chrono::Utc::now().timestamp_millis());
    let deadline = Instant::now() + Duration::from_millis(millis.max(0) as u64);
    let lease = Arc::new(Lease {
        expires_at_ms,
        deadline,
        cancel: cancel.clone(),
        active: AtomicUsize::new(0),
    });
    let run = HOSTED.scope(lease.clone(), run);
    tokio::pin!(run);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {}
        _ = sleep_until(deadline) => cancel.cancel(),
        result = &mut run => return lease.check().is_ok().then_some(result),
    }
    if lease.active.load(Ordering::Relaxed) != 0 {
        // Dropping this future could detach a blocking task or an external call.
        // The same scope refuses new dispatches while the existing one settles.
        run.await;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn cancellation_drains_dispatched_work_but_refuses_another_effect() {
        let cancel = CancellationToken::new();
        let (started, entered) = oneshot::channel();
        let (release, blocked) = oneshot::channel();
        let (refused, refusal) = oneshot::channel();
        let worker = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                drive(Some(chrono::Utc::now().timestamp_millis() + 30_000), &cancel, async {
                    let effect = enter().unwrap();
                    started.send(()).unwrap();
                    blocked.await.unwrap();
                    drop(effect);
                    refused.send(enter().is_err()).unwrap();
                }).await
            }
        });
        entered.await.unwrap();
        cancel.cancel();
        tokio::task::yield_now().await;
        assert!(!worker.is_finished());
        release.send(()).unwrap();
        assert!(refusal.await.unwrap());
        assert_eq!(worker.await.unwrap(), None);
    }
}

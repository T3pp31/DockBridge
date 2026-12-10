use std::sync::Arc;
use std::time::Duration;

use tokio::time::{Instant as TokioInstant, Sleep};

/// A deadline that pauses while asynchronous user prompts are active.
#[derive(Debug)]
pub(super) struct PromptAwareDeadline {
    state: std::sync::Mutex<PromptDeadlineState>,
}

#[derive(Debug)]
enum PromptDeadlineState {
    Active(TokioInstant),
    Paused {
        remaining: Duration,
        count: usize,
        wakers: Vec<std::task::Waker>,
    },
}

impl PromptAwareDeadline {
    fn from_duration(duration: Duration) -> Self {
        Self {
            state: std::sync::Mutex::new(PromptDeadlineState::Active(
                TokioInstant::now() + duration,
            )),
        }
    }

    pub(super) fn from_secs(secs: u64) -> Self {
        Self::from_duration(Duration::from_secs(secs))
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, PromptDeadlineState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn pause(&self) -> PromptDeadlinePause<'_> {
        let mut state = self.lock_state();
        let paused = match &mut *state {
            PromptDeadlineState::Active(deadline) => {
                let remaining = deadline.saturating_duration_since(TokioInstant::now());
                Some(PromptDeadlineState::Paused {
                    remaining,
                    count: 1,
                    wakers: Vec::new(),
                })
            }
            PromptDeadlineState::Paused { count, .. } => {
                *count += 1;
                None
            }
        };
        if let Some(paused) = paused {
            *state = paused;
        }
        PromptDeadlinePause { deadline: self }
    }

    fn resume(&self) {
        let mut wakers = Vec::new();
        {
            let mut state = self.lock_state();
            let mut activation = None;
            match &mut *state {
                PromptDeadlineState::Paused { count, .. } if *count > 1 => {
                    *count -= 1;
                }
                PromptDeadlineState::Paused {
                    remaining,
                    wakers: paused_wakers,
                    ..
                } => {
                    activation = Some((*remaining, std::mem::take(paused_wakers)));
                }
                PromptDeadlineState::Active(_) => {}
            }
            if let Some((remaining, paused_wakers)) = activation {
                *state = PromptDeadlineState::Active(TokioInstant::now() + remaining);
                wakers = paused_wakers;
            }
        }
        for waker in wakers {
            waker.wake();
        }
    }

    fn current_deadline_or_register_waker(&self, waker: &std::task::Waker) -> Option<TokioInstant> {
        let mut state = self.lock_state();
        match &mut *state {
            PromptDeadlineState::Active(deadline) => Some(*deadline),
            PromptDeadlineState::Paused { wakers, .. } => {
                if !wakers.iter().any(|registered| registered.will_wake(waker)) {
                    wakers.push(waker.clone());
                }
                None
            }
        }
    }

    fn current_deadline(&self) -> Option<TokioInstant> {
        match *self.lock_state() {
            PromptDeadlineState::Active(deadline) => Some(deadline),
            PromptDeadlineState::Paused { .. } => None,
        }
    }
}

pub(super) struct PromptDeadlinePause<'a> {
    deadline: &'a PromptAwareDeadline,
}

impl Drop for PromptDeadlinePause<'_> {
    fn drop(&mut self) {
        self.deadline.resume();
    }
}

/// Applies a timeout whose deadline pauses while a user prompt is active.
pub(super) struct PromptAwareTimeout<F> {
    future: std::pin::Pin<Box<F>>,
    deadline: Arc<PromptAwareDeadline>,
    sleep: std::pin::Pin<Box<Sleep>>,
}

impl<F: std::future::Future> PromptAwareTimeout<F> {
    pub(super) fn new(future: F, deadline: Arc<PromptAwareDeadline>) -> Self {
        let initial_deadline = deadline
            .current_deadline()
            .unwrap_or_else(TokioInstant::now);
        Self {
            future: Box::pin(future),
            deadline,
            sleep: Box::pin(tokio::time::sleep_until(initial_deadline)),
        }
    }
}

impl<F: std::future::Future> std::future::Future for PromptAwareTimeout<F> {
    type Output = Result<F::Output, ()>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        if let std::task::Poll::Ready(output) = self.future.as_mut().poll(cx) {
            return std::task::Poll::Ready(Ok(output));
        }

        let Some(current_deadline) = self.deadline.current_deadline_or_register_waker(cx.waker())
        else {
            return std::task::Poll::Pending;
        };
        if self.sleep.as_ref().get_ref().deadline() != current_deadline {
            self.sleep = Box::pin(tokio::time::sleep_until(current_deadline));
        }
        if self.sleep.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(Err(()));
        }

        std::task::Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use super::{PromptAwareDeadline, PromptAwareTimeout};

    struct CountingWake(AtomicUsize);

    impl std::task::Wake for CountingWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn prompt_deadline_resume_wakes_timeout_registered_while_paused() {
        let deadline = Arc::new(PromptAwareDeadline::from_secs(60));
        let mut timeout = Box::pin(PromptAwareTimeout::new(
            std::future::pending::<()>(),
            deadline.clone(),
        ));
        let wake_count = Arc::new(CountingWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(wake_count.clone());
        let mut context = std::task::Context::from_waker(&waker);
        let pause = deadline.pause();

        assert!(timeout.as_mut().poll(&mut context).is_pending());
        assert_eq!(wake_count.0.load(Ordering::SeqCst), 0);

        drop(pause);

        assert_eq!(wake_count.0.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn prompt_deadline_resume_keeps_only_remaining_budget() {
        let deadline = Arc::new(PromptAwareDeadline::from_secs(1));
        let future = {
            let deadline = deadline.clone();
            async move {
                {
                    let _pause = deadline.pause();
                    assert!(deadline.current_deadline().is_none());
                    tokio::time::sleep(Duration::from_millis(1200)).await;
                }
                assert!(deadline.current_deadline().is_some());
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
        };

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            PromptAwareTimeout::new(future, deadline),
        )
        .await;

        assert!(matches!(result, Ok(Err(()))));
    }

    #[tokio::test]
    async fn prompt_deadline_resume_allows_completion_within_remaining_budget() {
        let deadline = Arc::new(PromptAwareDeadline::from_secs(1));
        let future = {
            let deadline = deadline.clone();
            async move {
                {
                    let _pause = deadline.pause();
                    tokio::time::sleep(Duration::from_millis(1200)).await;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        };

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            PromptAwareTimeout::new(future, deadline),
        )
        .await;

        assert!(matches!(result, Ok(Ok(()))));
    }

    #[tokio::test]
    async fn prompt_time_extends_connect_timeout() {
        let deadline = Arc::new(PromptAwareDeadline::from_secs(1));
        let future = {
            let deadline = deadline.clone();
            async move {
                let _pause = deadline.pause();
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
        };

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            PromptAwareTimeout::new(future, deadline),
        )
        .await;

        assert!(matches!(result, Ok(Ok(()))));
    }

    #[tokio::test]
    async fn prompt_timeout_applies_initial_deadline_without_extension() {
        let deadline = Arc::new(PromptAwareDeadline::from_duration(Duration::from_millis(
            50,
        )));
        let future = tokio::time::sleep(Duration::from_millis(100));

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            PromptAwareTimeout::new(future, deadline),
        )
        .await;

        assert!(matches!(result, Ok(Err(()))));
    }
}

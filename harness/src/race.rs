use std::future::Future;
use std::task::Poll;

#[derive(Debug, PartialEq, Eq)]
pub enum Either<A, B> {
    Left(A),
    Right(B),
}

pub async fn first_of<A: Future, B: Future>(left: A, right: B) -> Either<A::Output, B::Output> {
    tokio::pin!(left, right);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(value) = left.as_mut().poll(cx) {
            return Poll::Ready(Either::Left(value));
        }
        if let Poll::Ready(value) = right.as_mut().poll(cx) {
            return Poll::Ready(Either::Right(value));
        }
        Poll::Pending
    })
    .await
}

pub fn locked<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_poisoned_lock_is_still_taken() {
        let mutex = std::sync::Arc::new(std::sync::Mutex::new(5));
        let held = mutex.clone();
        let _ = std::thread::spawn(move || {
            let _guard = held.lock().unwrap();
            panic!("poison it");
        })
        .join();
        assert_eq!(*locked(&mutex), 5);
        assert_eq!(*locked(&std::sync::Mutex::new(6)), 6);
    }

    #[tokio::test]
    async fn the_left_future_wins_when_both_are_ready() {
        let won = first_of(std::future::ready(1), std::future::ready("b")).await;
        assert_eq!(won, Either::Left(1));
    }

    #[tokio::test]
    async fn the_right_future_wins_when_the_left_is_still_pending() {
        let won = first_of(std::future::pending::<u8>(), std::future::ready("b")).await;
        assert_eq!(won, Either::Right("b"));
    }

    #[tokio::test]
    async fn the_earlier_of_two_timers_wins_and_the_loser_is_left_unfinished() {
        let slow = tokio::time::sleep(Duration::from_secs(30));
        let quick = tokio::time::sleep(Duration::from_millis(10));
        assert_eq!(first_of(slow, quick).await, Either::Right(()));
    }
}

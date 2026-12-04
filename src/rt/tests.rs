use std::{collections::HashSet, thread::ThreadId, time::Duration};

use thread_aware::unaware;

use super::*;

#[test]
fn arty_runtime_distributes_tasks_across_configured_workers_and_contains_panics() {
    let runtime = build_runtime("starling-rt-test", 3).expect("build arty runtime");
    let ids = runtime
        .scheduler()
        .block_on(async |cx| {
            let workers: Vec<_> = cx.control().workers().collect();
            assert_eq!(workers.len(), 3);

            // Spawn 6 tasks round-robin across the 3 configured workers and collect ThreadIds.
            let mut handles = Vec::new();
            for i in 0..6 {
                let target = &workers[i % workers.len()];
                handles.push(
                    cx.scheduler()
                        .spawn_at(target, unaware(()), |_| async move {
                            unaware(std::thread::current().id())
                        }),
                );
            }
            let mut seen = HashSet::<ThreadId>::new();
            for h in handles {
                seen.insert(h.await.expect("worker task joined").into_inner());
            }

            // A task panic must be contained by TaskPanic::ignore() and reported via JoinError.
            let panicking = cx.scheduler().spawn(async |_| -> u32 {
                panic!("simulated worker panic");
            });
            let err = panicking
                .await
                .expect_err("panic must surface as JoinError");
            assert!(err.is_panic());

            // Runtime continues serving subsequent tasks after a contained panic.
            let after = cx
                .scheduler()
                .spawn(async |_| 42_u32)
                .await
                .expect("runtime still healthy after panic");
            assert_eq!(after, 42);

            seen
        })
        .expect("block_on succeeded");
    runtime.stop().expect("clean runtime shutdown");
    assert_eq!(ids.len(), 3);
}

#[arty::test]
async fn watch_channel_cancellation_and_timeout_behave_deterministically() {
    let (tx, mut rx) = watch_channel(1_u32);
    assert_eq!(*rx.borrow(), 1);
    tx.send_replace(2);
    rx.changed().await.expect("change delivered");
    assert_eq!(*rx.borrow_and_update(), 2);

    assert!(!tx.send_if_modified(|v| *v == 999));
    assert!(tx.send_if_modified(|v| {
        *v = 3;
        true
    }));
    rx.changed().await.expect("modified change delivered");
    assert_eq!(*rx.borrow_and_update(), 3);
    drop(tx);
    assert_eq!(rx.changed().await, Err(WatchClosed));

    let token = CancelToken::new();
    let guard = token.clone().drop_guard();
    assert!(!token.is_cancelled());
    drop(guard);
    assert!(token.is_cancelled());
    token.cancelled().await;

    let timed_out = timeout(Duration::from_millis(20), std::future::pending::<()>()).await;
    assert_eq!(timed_out, Err(Elapsed));
}

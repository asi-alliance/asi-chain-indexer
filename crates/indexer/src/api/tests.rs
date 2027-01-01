use super::*;
use futures::{future::pending, poll};
use sqlx::postgres::PgPoolOptions;
use tokio::sync::oneshot;

fn app(capacity: usize) -> App {
    App {
        db: PgPoolOptions::new().connect_lazy_with(Default::default()),
        node: NodeClient::new("127.0.0.1", 1, 1, "classic", Duration::from_secs(1), 1024).unwrap(),
        metrics: Arc::default(),
        config: Config::from_env().unwrap(),
        cache: Mutex::default(),
        cache_capacity: capacity,
        balances: Mutex::default(),
    }
}

#[tokio::test]
async fn counts_share_only_the_current_generation() {
    let app = app(4);
    let (release, wait) = oneshot::channel();
    let mut first = Box::pin(app.cached(CacheKey::Counts, async { Ok(wait.await.unwrap()) }));
    assert!(poll!(&mut first).is_pending());
    let mut peer = Box::pin(app.cached(CacheKey::Counts, async { panic!("second loader") }));
    assert!(poll!(&mut peer).is_pending());

    // Neither another key nor a new generation waits for the old SQL.
    let page = app.cached(CacheKey::Transfers(1, 10, None, None), async {
        Ok(json!(3))
    });
    assert_eq!(*page.await.unwrap(), 3);
    app.metrics.invalidate();
    let current = app
        .cached(CacheKey::Counts, async { Ok(json!(2)) })
        .await
        .unwrap();
    assert_eq!(*current, 2);
    release.send(json!(1)).unwrap();
    let old = first.await.unwrap();
    assert_eq!(*old, 1);
    assert!(Arc::ptr_eq(&old, &peer.await.unwrap()));
    let cached = app
        .cached(CacheKey::Counts, async { panic!("lost entry") })
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&current, &cached));
}

#[tokio::test]
async fn counts_retry_after_a_shared_error_even_before_the_last_waiter_resumes() {
    let app = app(1);
    let (release, wait) = oneshot::channel();
    let mut first = Box::pin(app.cached(CacheKey::Counts, async {
        wait.await.unwrap();
        Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR, "failed"))
    }));
    assert!(poll!(&mut first).is_pending());
    let mut peer = Box::pin(app.cached(CacheKey::Counts, async { panic!("second loader") }));
    assert!(poll!(&mut peer).is_pending());
    release.send(()).unwrap();
    assert!(first.await.is_err());
    let fresh = app
        .cached(CacheKey::Counts, async { Ok(json!(7)) })
        .await
        .unwrap();
    assert_eq!(*fresh, 7);
    assert!(peer.await.is_err());
}

#[tokio::test]
async fn cancelling_the_initializer_allows_a_waiter_to_take_over() {
    let app = app(1);
    let mut first = Box::pin(app.cached(CacheKey::Counts, pending()));
    assert!(poll!(&mut first).is_pending());
    let mut peer = Box::pin(app.cached(CacheKey::Counts, async { Ok(json!(8)) }));
    assert!(poll!(&mut peer).is_pending());
    drop(first);
    assert_eq!(*peer.await.unwrap(), 8);

    app.metrics.invalidate();
    let mut abandoned = Box::pin(app.cached(CacheKey::Counts, pending()));
    assert!(poll!(&mut abandoned).is_pending());
    drop(abandoned);
    assert!(app.cache.lock().unwrap().loading_counts.upgrade().is_none());
}

#[tokio::test]
async fn disabled_cache_does_not_join_status_loads() {
    let app = app(0);
    let mut slow = Box::pin(app.cached(CacheKey::Counts, pending()));
    assert!(poll!(&mut slow).is_pending());
    for i in [1, 2] {
        let value = app
            .cached(CacheKey::Counts, async { Ok(json!(i)) })
            .await
            .unwrap();
        assert_eq!(*value, i);
    }
}

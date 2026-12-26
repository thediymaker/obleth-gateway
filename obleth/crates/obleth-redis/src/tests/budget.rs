//! Per-minute buckets, term budgets and daily counters.

use crate::test_util::*;
use crate::*;

/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn budget_reserve_and_reconcile() {
    let Ok(url) = std::env::var("OBLETH_TEST_REDIS_URL") else {
        eprintln!("skipping: set OBLETH_TEST_REDIS_URL to run");
        return;
    };
    let store = RedisStore::connect(&url).await.expect("connect");
    let tenant = Uuid::new_v4();
    let capacity = 100i64;
    let tpm = 0i64; // no refill, so accounting is deterministic

    // first reserve of 60 succeeds, leaving 40
    let out = store
        .reserve_with_term(&tenant, capacity, tpm, 60, None, 0.0)
        .await
        .unwrap();
    assert_eq!(
        out,
        ReserveOutcome::Reserved {
            remaining: 40,
            taken: 60
        }
    );

    // The bucket is stamped with the Redis clock, not this process's.
    let mut conn = store.conn.clone();
    let ts: i64 = conn
        .hget(RedisStore::budget_key(&tenant), "ts")
        .await
        .unwrap();
    let (secs, micros): (i64, i64) = redis::cmd("TIME").query_async(&mut conn).await.unwrap();
    let redis_now = secs * 1000 + micros / 1000;
    assert!(
        (redis_now - ts).abs() < 5_000,
        "ts {ts} vs Redis {redis_now}"
    );

    // 50 more exceeds the remaining 40 -> denied
    let out = store
        .reserve_with_term(&tenant, capacity, tpm, 50, None, 0.0)
        .await
        .unwrap();
    assert!(matches!(out, ReserveOutcome::RateLimited { .. }));

    // reconcile: estimated 60 but actual 10 -> refund 50, back to 90
    let after = store
        .settle_bucket(&tenant, capacity, tpm, 60, 10)
        .await
        .unwrap();
    assert_eq!(after, 90);
}

/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn combined_reserve_gates_on_term_budget_first() {
    let Ok(url) = std::env::var("OBLETH_TEST_REDIS_URL") else {
        eprintln!("skipping: set OBLETH_TEST_REDIS_URL to run");
        return;
    };
    let store = RedisStore::connect(&url).await.expect("connect");
    let tenant = Uuid::new_v4();
    let capacity = 100i64;
    let tpm = 0i64; // no refill, so accounting is deterministic

    // No term gate: behaves like a plain reserve.
    let out = store
        .reserve_with_term(&tenant, capacity, tpm, 60, None, 0.0)
        .await
        .unwrap();
    assert_eq!(
        out,
        ReserveOutcome::Reserved {
            remaining: 40,
            taken: 60
        }
    );

    // Bucket exhausted -> RateLimited, nothing reserved.
    let out = store
        .reserve_with_term(&tenant, capacity, tpm, 50, None, 0.0)
        .await
        .unwrap();
    assert!(matches!(out, ReserveOutcome::RateLimited { .. }));

    // Accumulate term usage, then a gate below that usage must reject
    // WITHOUT touching the bucket.
    store
        .term_usage_add(&tenant, "l:0", 500, 1.25)
        .await
        .unwrap();
    let gate = TermGate {
        period_key: "l:0",
        budget_tokens: Some(500),
        budget_cost_usd: None,
        reservation: Uuid::new_v4(),
    };
    let out = store
        .reserve_with_term(&tenant, capacity, tpm, 10, Some(gate), 0.0)
        .await
        .unwrap();
    assert_eq!(
        out,
        ReserveOutcome::TermExhausted {
            used_tokens: 500,
            used_cost: 1.25
        }
    );
    // Bucket untouched by the term rejection: 40 tokens still reservable.
    let out = store
        .reserve_with_term(&tenant, capacity, tpm, 40, None, 0.0)
        .await
        .unwrap();
    assert_eq!(
        out,
        ReserveOutcome::Reserved {
            remaining: 0,
            taken: 40
        }
    );

    // A roomy term gate passes through to the bucket (now empty).
    let gate = TermGate {
        period_key: "l:0",
        budget_tokens: Some(1_000_000),
        budget_cost_usd: Some(100.0),
        reservation: Uuid::new_v4(),
    };
    let out = store
        .reserve_with_term(&tenant, capacity, tpm, 10, Some(gate), 0.0)
        .await
        .unwrap();
    assert!(matches!(out, ReserveOutcome::RateLimited { .. }));

    // A different period key rolls the counters: gate opens again.
    let gate = TermGate {
        period_key: "m:2026-06",
        budget_tokens: Some(500),
        budget_cost_usd: None,
        reservation: Uuid::new_v4(),
    };
    let out = store
        .reserve_with_term(&Uuid::new_v4(), capacity, tpm, 10, Some(gate), 0.0)
        .await
        .unwrap();
    assert_eq!(
        out,
        ReserveOutcome::Reserved {
            remaining: 90,
            taken: 10
        }
    );
}

/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn zero_capacity_means_no_per_minute_token_cap() {
    let Ok(url) = std::env::var("OBLETH_TEST_REDIS_URL") else {
        eprintln!("skipping: set OBLETH_TEST_REDIS_URL to run");
        return;
    };
    let store = RedisStore::connect(&url).await.expect("connect");
    let tenant = Uuid::new_v4();

    let out = store
        .reserve_with_term(&tenant, 0, 0, 1_000_000, None, 0.0)
        .await
        .unwrap();
    assert_eq!(
        out,
        ReserveOutcome::Reserved {
            remaining: 0,
            taken: 0
        }
    );

    store
        .term_usage_add(&tenant, "l:0", 500, 1.25)
        .await
        .unwrap();
    let gate = TermGate {
        period_key: "l:0",
        budget_tokens: Some(500),
        budget_cost_usd: None,
        reservation: Uuid::new_v4(),
    };
    let out = store
        .reserve_with_term(&tenant, 0, 0, 10, Some(gate), 0.0)
        .await
        .unwrap();
    assert!(matches!(out, ReserveOutcome::TermExhausted { .. }));
}

async fn term_field(store: &RedisStore, scope: &Uuid, field: &str) -> Option<String> {
    let mut conn = store.conn.clone();
    conn.hget(RedisStore::term_usage_key(scope), field)
        .await
        .unwrap()
}

async fn reserved_field(store: &RedisStore, scope: &Uuid, field: &str) -> Option<String> {
    let mut conn = store.conn.clone();
    conn.hget(RedisStore::term_reserved_key(scope), field)
        .await
        .unwrap()
}

/// Stand-in for the 10-minute lifetime of every reservation in the scope
/// running out on never-settled requests.
async fn expire_reservations_now(store: &RedisStore, scope: &Uuid) {
    let mut conn = store.conn.clone();
    let key = RedisStore::term_reserved_expiry_key(scope);
    let ids: Vec<String> = conn.zrange(&key, 0, -1).await.unwrap();
    for id in ids {
        let _: i64 = conn.zadd(&key, id, 0).await.unwrap();
    }
}

/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn each_reservation_expires_on_its_own() {
    let Some(store) = test_store().await else {
        return;
    };
    let scope = Uuid::new_v4();
    let (older, newer, third) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let rkey = RedisStore::term_reserved_key(&scope);
    let expiry = RedisStore::term_reserved_expiry_key(&scope);
    let reserve = |tokens, id| {
        store.reserve_with_term(&scope, 0, 0, tokens, Some(held_gate("l:0", 100, id)), 0.0)
    };
    reserve(60, older).await.unwrap();
    reserve(40, newer).await.unwrap();
    let mut conn = store.conn.clone();
    for key in [&rkey, &expiry] {
        let ttl: i64 = conn.pttl(key).await.unwrap();
        assert!(ttl > 590_000 && ttl <= 600_000, "PTTL={ttl}");
    }
    assert!(matches!(
        reserve(1, third).await.unwrap(),
        ReserveOutcome::TermHeld { .. }
    ));

    // Only the older reservation's lifetime runs out: its 60 come free and
    // the newer 40 still hold.
    let _: i64 = conn
        .zadd(&expiry, older.simple().to_string(), 0)
        .await
        .unwrap();
    assert!(matches!(
        reserve(1, third).await.unwrap(),
        ReserveOutcome::Reserved { .. }
    ));
    assert_eq!(
        reserved_field(&store, &scope, "tokens").await.as_deref(),
        Some("41")
    );

    // Its late settle, sent twice, releases nothing and is counted once.
    let commit = Uuid::new_v4();
    for _ in 0..2 {
        let committed = store
            .term_reconcile_once(&scope, "l:0", &older, 25, 0.0, Some(&commit))
            .await
            .unwrap();
        assert_eq!(committed, (25, 0.0));
    }
    assert_eq!(
        reserved_field(&store, &scope, "tokens").await.as_deref(),
        Some("41")
    );
    let mut held: Vec<String> = conn.zrange(&expiry, 0, -1).await.unwrap();
    held.sort();
    let mut expect = vec![newer.simple().to_string(), third.simple().to_string()];
    expect.sort();
    assert_eq!(held, expect);

    // The others settle and nothing is held.
    for (id, used) in [(newer, 40), (third, 1)] {
        store
            .term_reconcile(&scope, "l:0", &id, used, 0.0)
            .await
            .unwrap();
    }
    assert_eq!(
        reserved_field(&store, &scope, "tokens").await.as_deref(),
        Some("0")
    );
    assert_eq!(store.term_usage_peek(&scope, "l:0").await.unwrap().0, 66);

    // Committed usage has no TTL at all, independent of reservations: it
    // is budget state, and a TTL would make it evictable under
    // volatile-lru.
    let ttl: i64 = redis::cmd("PTTL")
        .arg(RedisStore::term_usage_key(&scope))
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(ttl, -1, "committed term usage must not expire");
}

/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn daily_counters_add_up_and_expire() {
    let Some(store) = test_store().await else {
        return;
    };
    let id = Uuid::new_v4().to_string();
    store
        .bump_daily("test", &id, "2026-09-27", &[("calls", 1), ("ms", 40)])
        .await
        .unwrap();
    store
        .bump_daily(
            "test",
            &id,
            "2026-09-27",
            &[("calls", 1), ("ms", 60), ("errors", 1)],
        )
        .await
        .unwrap();
    store
        .bump_daily("test", &id, "2026-09-28", &[("calls", 3)])
        .await
        .unwrap();
    let days = [
        "2026-09-26".to_string(),
        "2026-09-27".to_string(),
        "2026-09-28".to_string(),
    ];
    let read = store
        .read_daily("test", &[id.clone(), "nobody".into()], &days)
        .await
        .unwrap();
    let mine = &read[&id];
    assert_eq!(mine.len(), 2, "a day with nothing recorded is left out");
    assert_eq!(mine[0].0, "2026-09-27");
    assert_eq!(mine[0].1["calls"], 2);
    assert_eq!(mine[0].1["ms"], 100);
    assert_eq!(mine[0].1["errors"], 1);
    assert_eq!(mine[1].1["calls"], 3);
    assert!(read["nobody"].is_empty());
    let mut conn = store.conn.clone();
    let ttl: i64 = redis::cmd("TTL")
        .arg(RedisStore::daily_stats_key("test", &id, "2026-09-27"))
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(
        ttl > 0 && ttl <= RedisStore::DAILY_STATS_TTL_SECS,
        "counters must expire, got {ttl}"
    );
}

#[tokio::test]
async fn committed_term_usage_never_expires_and_drops_a_legacy_ttl() {
    let Some(store) = test_store().await else {
        return;
    };
    let scope = Uuid::new_v4();
    let key = RedisStore::term_usage_key(&scope);
    let mut conn = store.conn.clone();

    store.term_usage_add(&scope, "l:0", 10, 0.5).await.unwrap();
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&key)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(ttl, -1, "add must leave committed usage without a TTL");

    // A key written by an earlier version carries a 1-year TTL; the next
    // write must clear it, not refresh it.
    let _: i64 = redis::cmd("PEXPIRE")
        .arg(&key)
        .arg(31_536_000_000_i64)
        .query_async(&mut conn)
        .await
        .unwrap();
    store.term_usage_add(&scope, "l:0", 5, 0.0).await.unwrap();
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&key)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(ttl, -1, "a legacy TTL must be cleared on the next add");
    assert_eq!(store.term_usage_peek(&scope, "l:0").await.unwrap().0, 15);

    // A scope that is only ever gated (no new usage) is cleared too.
    let _: i64 = redis::cmd("PEXPIRE")
        .arg(&key)
        .arg(31_536_000_000_i64)
        .query_async(&mut conn)
        .await
        .unwrap();
    store
        .reserve_with_term(&scope, 0, 0, 1, Some(token_gate("l:0", 100)), 0.0)
        .await
        .unwrap();
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&key)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(ttl, -1, "a legacy TTL must be cleared by the gate");

    let _: () = conn.del(&key).await.unwrap();
}

/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn leaked_reservation_expires_and_stops_blocking_the_scope() {
    let Some(store) = test_store().await else {
        return;
    };
    let scope = Uuid::new_v4();
    store.term_usage_add(&scope, "l:0", 50, 0.0).await.unwrap();
    // Reserve 50 and never settle (crash / SIGKILL): the scope is at cap.
    store
        .reserve_with_term(&scope, 0, 0, 50, Some(token_gate("l:0", 100)), 0.0)
        .await
        .unwrap();
    let out = store
        .reserve_with_term(&scope, 0, 0, 1, Some(token_gate("l:0", 100)), 0.0)
        .await
        .unwrap();
    assert!(matches!(out, ReserveOutcome::TermHeld { .. }));

    expire_reservations_now(&store, &scope).await;

    // Reserved reads as 0 again; only the committed 50 counts.
    let out = store
        .reserve_with_term(&scope, 0, 0, 10, Some(token_gate("l:0", 100)), 0.0)
        .await
        .unwrap();
    assert!(matches!(out, ReserveOutcome::Reserved { .. }));
    assert_eq!(
        reserved_field(&store, &scope, "tokens").await.as_deref(),
        Some("10")
    );
}

/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn reconcile_after_reservation_expiry_still_commits_actual() {
    let Some(store) = test_store().await else {
        return;
    };
    let scope = Uuid::new_v4();
    let id = Uuid::new_v4();
    store
        .reserve_with_term(&scope, 0, 0, 40, Some(held_gate("l:0", 100, id)), 0.4)
        .await
        .unwrap();
    expire_reservations_now(&store, &scope).await;

    let committed = store
        .term_reconcile(&scope, "l:0", &id, 25, 0.3)
        .await
        .unwrap();
    assert_eq!(committed, (25, 0.3));
    assert_eq!(
        reserved_field(&store, &scope, "tokens").await.as_deref(),
        Some("0")
    );
}

/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn reservation_from_a_previous_period_is_discarded() {
    let Some(store) = test_store().await else {
        return;
    };
    let scope = Uuid::new_v4();
    store
        .reserve_with_term(&scope, 0, 0, 90, Some(token_gate("m:2026-08", 100)), 0.0)
        .await
        .unwrap();
    let out = store
        .reserve_with_term(&scope, 0, 0, 5, Some(token_gate("m:2026-09", 100)), 0.0)
        .await
        .unwrap();
    assert!(matches!(out, ReserveOutcome::Reserved { .. }));
    assert_eq!(
        reserved_field(&store, &scope, "tokens").await.as_deref(),
        Some("5")
    );
}

fn token_gate(period_key: &str, cap: i64) -> TermGate<'_> {
    held_gate(period_key, cap, Uuid::new_v4())
}

/// A token gate whose reservation the test settles by its id.
fn held_gate(period_key: &str, cap: i64, reservation: Uuid) -> TermGate<'_> {
    TermGate {
        period_key,
        budget_tokens: Some(cap),
        budget_cost_usd: None,
        reservation,
    }
}

/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn term_reservation_counts_toward_the_cap() {
    let Some(store) = test_store().await else {
        return;
    };
    let scope = Uuid::new_v4();
    store.term_usage_add(&scope, "l:0", 50, 0.0).await.unwrap();

    // 50 committed + 0 reserved < 100: admitted, reserves 40.
    let out = store
        .reserve_with_term(&scope, 0, 0, 40, Some(token_gate("l:0", 100)), 0.4)
        .await
        .unwrap();
    assert!(matches!(out, ReserveOutcome::Reserved { .. }));
    assert_eq!(
        reserved_field(&store, &scope, "tokens").await.as_deref(),
        Some("40")
    );
    // 50 + 40 < 100: admitted, reserves 10 more.
    let out = store
        .reserve_with_term(&scope, 0, 0, 10, Some(token_gate("l:0", 100)), 0.1)
        .await
        .unwrap();
    assert!(matches!(out, ReserveOutcome::Reserved { .. }));
    // 50 + 50 >= 100: rejected although only 50 is committed, and as held,
    // since the budget itself is not spent.
    let out = store
        .reserve_with_term(&scope, 0, 0, 1, Some(token_gate("l:0", 100)), 0.0)
        .await
        .unwrap();
    assert_eq!(
        out,
        ReserveOutcome::TermHeld {
            used_tokens: 50,
            used_cost: 0.0
        }
    );
    let reserved_cost: f64 = reserved_field(&store, &scope, "cost")
        .await
        .unwrap()
        .parse()
        .unwrap();
    assert!((reserved_cost - 0.5).abs() < 1e-9, "{reserved_cost}");

    // Reserved cost counts toward a cost cap the same way.
    let cost_scope = Uuid::new_v4();
    let gate = || TermGate {
        period_key: "l:0",
        budget_tokens: None,
        budget_cost_usd: Some(1.0),
        reservation: Uuid::new_v4(),
    };
    for expect_ok in [true, true, false] {
        let out = store
            .reserve_with_term(&cost_scope, 0, 0, 1, Some(gate()), 0.75)
            .await
            .unwrap();
        assert_eq!(
            matches!(out, ReserveOutcome::Reserved { .. }),
            expect_ok,
            "{out:?}"
        );
    }
}

/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn rate_limited_requests_reserve_no_term_budget() {
    let Some(store) = test_store().await else {
        return;
    };
    let scope = Uuid::new_v4();
    let out = store
        .reserve_with_term(&scope, 10, 0, 5, Some(token_gate("l:0", 1000)), 0.0)
        .await
        .unwrap();
    assert!(matches!(out, ReserveOutcome::Reserved { .. }));
    // 8 does not fit the 5 left in the bucket.
    let out = store
        .reserve_with_term(&scope, 10, 0, 8, Some(token_gate("l:0", 1000)), 0.0)
        .await
        .unwrap();
    assert!(matches!(out, ReserveOutcome::RateLimited { .. }));
    assert_eq!(
        reserved_field(&store, &scope, "tokens").await.as_deref(),
        Some("5")
    );
}

/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn term_reconcile_moves_reservation_to_committed() {
    let Some(store) = test_store().await else {
        return;
    };
    let scope = Uuid::new_v4();
    let id = Uuid::new_v4();
    store
        .reserve_with_term(&scope, 0, 0, 40, Some(held_gate("l:0", 100, id)), 0.4)
        .await
        .unwrap();
    let committed = store
        .term_reconcile(&scope, "l:0", &id, 25, 0.3)
        .await
        .unwrap();
    assert_eq!(committed, (25, 0.3));
    assert_eq!(
        store.term_usage_peek(&scope, "l:0").await.unwrap(),
        committed
    );
    assert_eq!(
        reserved_field(&store, &scope, "tokens").await.as_deref(),
        Some("0")
    );
    let reserved_cost: f64 = reserved_field(&store, &scope, "cost")
        .await
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(reserved_cost, 0.0);

    // Settling a reservation that is no longer held releases nothing
    // (releasing more would inflate headroom); the usage still counts.
    let (tokens, cost) = store
        .term_reconcile(&scope, "l:0", &id, 5, 0.05)
        .await
        .unwrap();
    assert_eq!(tokens, 30);
    assert!((cost - 0.35).abs() < 1e-9, "{cost}");
    assert_eq!(
        reserved_field(&store, &scope, "tokens").await.as_deref(),
        Some("0")
    );
    let reserved_cost: f64 = reserved_field(&store, &scope, "cost")
        .await
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(reserved_cost, 0.0);
    let (tokens, cost) = store.term_usage_peek(&scope, "l:0").await.unwrap();
    assert_eq!(tokens, 30);
    assert!((cost - 0.35).abs() < 1e-9, "{cost}");
}

/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn term_reconcile_after_period_roll_keeps_the_new_period() {
    let Some(store) = test_store().await else {
        return;
    };
    let scope = Uuid::new_v4();
    let id = Uuid::new_v4();
    store
        .reserve_with_term(&scope, 0, 0, 40, Some(held_gate("m:2026-08", 100, id)), 0.0)
        .await
        .unwrap();
    // Another request rolls the counters to the next period and reserves.
    store
        .reserve_with_term(&scope, 0, 0, 7, Some(token_gate("m:2026-09", 100)), 0.0)
        .await
        .unwrap();
    // The straggler from the old period settles: its usage is counted,
    // but it must neither wipe the new period nor release the new
    // period's reservation.
    let committed = store
        .term_reconcile(&scope, "m:2026-08", &id, 30, 0.0)
        .await
        .unwrap();
    assert_eq!(committed, (30, 0.0));
    assert_eq!(
        term_field(&store, &scope, "period").await.as_deref(),
        Some("m:2026-09")
    );
    assert_eq!(
        reserved_field(&store, &scope, "tokens").await.as_deref(),
        Some("7")
    );
    assert_eq!(
        term_field(&store, &scope, "tokens").await.as_deref(),
        Some("30")
    );
}

/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn concurrent_reservations_at_cap_minus_one_admit_only_one() {
    let Some(store) = test_store().await else {
        return;
    };
    let scope = Uuid::new_v4();
    store.term_usage_add(&scope, "l:0", 99, 0.0).await.unwrap();
    let (ra, rb) = tokio::join!(
        store.reserve_with_term(&scope, 0, 0, 10, Some(token_gate("l:0", 100)), 0.0),
        store.reserve_with_term(&scope, 0, 0, 10, Some(token_gate("l:0", 100)), 0.0),
    );
    let outcomes = [ra.unwrap(), rb.unwrap()];
    let admitted = outcomes
        .iter()
        .filter(|o| matches!(o, ReserveOutcome::Reserved { .. }))
        .count();
    let rejected = outcomes
        .iter()
        .filter(|o| matches!(o, ReserveOutcome::TermHeld { .. }))
        .count();
    assert_eq!((admitted, rejected), (1, 1), "{outcomes:?}");
}

/// A budget whose rest is held by requests in flight is told apart from a
/// spent one: the first frees up when they finish, the second does not.
/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn a_held_budget_is_told_apart_from_a_spent_one() {
    let Some(store) = test_store().await else {
        return;
    };
    let scope = Uuid::new_v4();
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let reserve = |tokens, id| {
        store.reserve_with_term(&scope, 0, 0, tokens, Some(held_gate("l:0", 100, id)), 0.0)
    };
    assert!(matches!(
        reserve(100, first).await.unwrap(),
        ReserveOutcome::Reserved { .. }
    ));
    assert!(matches!(
        reserve(1, Uuid::new_v4()).await.unwrap(),
        ReserveOutcome::TermHeld { .. }
    ));
    // The request in flight ends having used 30: 70 are free again.
    store
        .term_reconcile(&scope, "l:0", &first, 30, 0.0)
        .await
        .unwrap();
    assert!(matches!(
        reserve(70, second).await.unwrap(),
        ReserveOutcome::Reserved { .. }
    ));
    // That one uses all 70: the budget is spent, whatever is in flight.
    store
        .term_reconcile(&scope, "l:0", &second, 70, 0.0)
        .await
        .unwrap();
    assert_eq!(
        reserve(1, Uuid::new_v4()).await.unwrap(),
        ReserveOutcome::TermExhausted {
            used_tokens: 100,
            used_cost: 0.0
        }
    );
}

/// A request can hold more against the term cap than it takes from the
/// per-minute bucket: the bucket loses the estimate, the cap the hold, and
/// settlement gives the hold back.
/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn a_hold_above_the_estimate_leaves_the_per_minute_bucket_alone() {
    let Some(store) = test_store().await else {
        return;
    };
    let scope = Uuid::new_v4();
    let id = Uuid::new_v4();
    let reserve = || {
        store.reserve_holding(
            &scope,
            1_000,
            0,
            600,
            Some(held_gate("l:0", 20_000, id)),
            8_300,
            0.0,
        )
    };
    assert_eq!(
        reserve().await.unwrap(),
        ReserveOutcome::Reserved {
            remaining: 400,
            taken: 600
        }
    );
    assert_eq!(
        reserved_field(&store, &scope, "tokens").await.as_deref(),
        Some("8300")
    );
    store
        .term_reconcile(&scope, "l:0", &id, 450, 0.0)
        .await
        .unwrap();
    assert_eq!(
        reserved_field(&store, &scope, "tokens").await.as_deref(),
        Some("0")
    );
    assert_eq!(
        term_field(&store, &scope, "tokens").await.as_deref(),
        Some("450")
    );
}

/// The measured case: 32 requests at once that named no output cap, on a key
/// capped at 5,000 tokens. Each reserved about 600 and wrote far more, so all
/// were admitted and the cap reached 379%. Holding the largest output an
/// estimate assumes, the first holds the whole cap and the others wait for it.
/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn requests_in_parallel_without_an_output_cap_cannot_pass_a_cap_together() {
    let Some(store) = test_store().await else {
        return;
    };
    let scope = Uuid::new_v4();
    let outcomes = futures_util::future::join_all((0..32).map(|_| {
        store.reserve_holding(
            &scope,
            0,
            0,
            600,
            Some(token_gate("l:0", 5_000)),
            8_280,
            0.0,
        )
    }))
    .await;
    let admitted = outcomes
        .iter()
        .filter(|o| matches!(o, Ok(ReserveOutcome::Reserved { .. })))
        .count();
    let held = outcomes
        .iter()
        .filter(|o| matches!(o, Ok(ReserveOutcome::TermHeld { .. })))
        .count();
    assert_eq!((admitted, held), (1, 31), "{outcomes:?}");
}

/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn reconcile_that_recreates_the_bucket_sets_ttl_and_ts() {
    let Some(store) = test_store().await else {
        return;
    };
    let tenant = Uuid::new_v4();
    // Bucket expired between reserve and reconcile.
    let remaining = store.settle_bucket(&tenant, 100, 0, 10, 30).await.unwrap();
    assert_eq!(remaining, 80);
    let mut conn = store.conn.clone();
    let key = RedisStore::budget_key(&tenant);
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&key)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(ttl > 0, "recreated bucket must expire, PTTL={ttl}");
    let ts: Option<i64> = conn.hget(&key, "ts").await.unwrap();
    assert!(ts.is_some(), "recreated bucket must be re-seeded with ts");
}

/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn estimate_larger_than_capacity_is_admitted_against_a_full_bucket() {
    let Some(store) = test_store().await else {
        return;
    };
    let (capacity, tpm) = (100i64, 0i64);

    let reserve = |tenant: Uuid, n: u32| {
        let store = store.clone();
        async move {
            store
                .reserve_with_term(&tenant, capacity, tpm, n, None, 0.0)
                .await
                .unwrap()
        }
    };

    let tenant = Uuid::new_v4();
    assert_eq!(
        reserve(tenant, 150).await,
        ReserveOutcome::Reserved {
            remaining: -50,
            taken: 150
        },
        "oversized request against a full bucket must pass"
    );
    // Bucket now in debt: the next request waits for refill.
    assert!(matches!(
        reserve(tenant, 150).await,
        ReserveOutcome::RateLimited { .. }
    ));

    // The debt floor (-capacity) still holds.
    assert_eq!(
        reserve(Uuid::new_v4(), 10_000).await,
        ReserveOutcome::Reserved {
            remaining: -capacity,
            taken: 2 * capacity,
        }
    );

    // A partially drained bucket still rejects the oversized request.
    let tenant = Uuid::new_v4();
    reserve(tenant, 1).await;
    assert!(matches!(
        reserve(tenant, 150).await,
        ReserveOutcome::RateLimited { .. }
    ));
}

/// A commit named with an id is applied once however often it arrives: an
/// answer that never came does not say whether Redis ran the command, so the
/// gateway sends it again, and the budget must not count it twice.
/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn a_commit_sent_again_is_applied_once() {
    let Some(store) = test_store().await else {
        return;
    };
    let scope = Uuid::new_v4();
    let id = Uuid::new_v4();
    store
        .reserve_with_term(&scope, 0, 0, 40, Some(held_gate("l:0", 100, id)), 0.4)
        .await
        .unwrap();
    let commit = Uuid::new_v4();
    let send = || store.term_reconcile_once(&scope, "l:0", &id, 30, 0.3, Some(&commit));
    assert_eq!(send().await.unwrap(), (30, 0.3));
    // The same commit again: nothing is released or added a second time.
    assert_eq!(send().await.unwrap(), (30, 0.3));
    assert_eq!(
        term_field(&store, &scope, "tokens").await.as_deref(),
        Some("30")
    );
    assert_eq!(
        reserved_field(&store, &scope, "tokens").await.as_deref(),
        Some("0")
    );
    // Another request's commit is its own.
    let other = Uuid::new_v4();
    assert_eq!(
        store
            .term_usage_add_once(&scope, "l:0", 5, 0.0, Some(&other))
            .await
            .unwrap()
            .0,
        35
    );
    assert_eq!(
        store
            .term_usage_add_once(&scope, "l:0", 5, 0.0, Some(&other))
            .await
            .unwrap()
            .0,
        35
    );
    // The marker lasts five minutes, longer than the gateway keeps trying.
    let mut conn = store.conn.clone();
    let ttl: i64 = conn
        .pttl(RedisStore::term_commit_key(&scope, &commit))
        .await
        .unwrap();
    assert!(ttl > 290_000 && ttl <= 300_000, "PTTL={ttl}");
    // A commit without an id is added every time, as before.
    store.term_usage_add(&scope, "l:0", 5, 0.0).await.unwrap();
    assert_eq!(
        store.term_usage_add(&scope, "l:0", 5, 0.0).await.unwrap().0,
        45
    );
}

/// A commit that fails while Redis cannot be reached is not lost: sent again
/// once Redis is back, it lands, and only once.
/// Integration test; runs only when `OBLETH_TEST_REDIS_URL` is set.
#[tokio::test]
async fn a_commit_that_failed_during_an_outage_lands_once_redis_is_back() {
    let Ok(url) = std::env::var("OBLETH_TEST_REDIS_URL") else {
        eprintln!("skipping: set OBLETH_TEST_REDIS_URL to run");
        return;
    };
    let info = redis::Client::open(url.as_str())
        .unwrap()
        .get_connection_info()
        .clone();
    let redis::ConnectionAddr::Tcp(host, port) = info.addr.clone() else {
        eprintln!("skipping: the relay needs a TCP Redis URL");
        return;
    };
    let relay = Relay::start(format!("{host}:{port}")).await;
    let mut relayed = info.clone();
    relayed.addr = redis::ConnectionAddr::Tcp("127.0.0.1".into(), relay.port);
    let client = redis::Client::open(relayed).unwrap();
    let config = ConnectionManagerConfig::new()
        .set_response_timeout(std::time::Duration::from_millis(250))
        .set_connection_timeout(std::time::Duration::from_millis(500))
        .set_number_of_retries(0);
    let store = RedisStore {
        conn: relayed_connection(&client, config).await,
        client,
    };
    let scope = Uuid::new_v4();
    let id = Uuid::new_v4();
    store
        .reserve_with_term(&scope, 0, 0, 40, Some(held_gate("l:0", 100, id)), 0.0)
        .await
        .unwrap();
    let commit = Uuid::new_v4();
    let send = || store.term_reconcile_once(&scope, "l:0", &id, 30, 0.0, Some(&commit));

    relay.down();
    assert!(
        send().await.is_err(),
        "the commit must fail while Redis is away"
    );

    relay.up().await;
    let landed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Ok(totals) = send().await {
                return totals;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the commit lands once Redis is back");
    assert_eq!(landed.0, 30);
    assert_eq!(send().await.unwrap().0, 30);
    assert_eq!(
        reserved_field(&store, &scope, "tokens").await.as_deref(),
        Some("0")
    );
}

/// Put a bucket in the state it had `ago_ms` ago, on the Redis clock.
async fn set_bucket(store: &RedisStore, tenant: &Uuid, tokens: i64, ago_ms: i64) {
    let mut conn = store.conn.clone();
    let (secs, micros): (i64, i64) = redis::cmd("TIME").query_async(&mut conn).await.unwrap();
    let ts = secs * 1000 + micros / 1000 - ago_ms;
    let _: () = conn
        .hset_multiple(
            RedisStore::budget_key(tenant),
            &[("tokens", tokens), ("ts", ts)],
        )
        .await
        .unwrap();
}

/// What a bucket holds, without the refill since it was last touched.
async fn bucket_tokens(store: &RedisStore, tenant: &Uuid) -> i64 {
    let mut conn = store.conn.clone();
    let tokens: f64 = conn
        .hget(RedisStore::budget_key(tenant), "tokens")
        .await
        .unwrap();
    tokens.floor() as i64
}

/// Requests one after the other, each settled before the next: how many of
/// 20 are admitted by a bucket that does not refill meanwhile.
async fn admitted_of_20(store: &RedisStore, limit: i64, estimate: u32, used: u32) -> usize {
    let tenant = Uuid::new_v4();
    let mut admitted = 0;
    for _ in 0..20 {
        let outcome = store
            .reserve_with_term(&tenant, limit, 0, estimate, None, 0.0)
            .await
            .unwrap();
        if let ReserveOutcome::Reserved { taken, .. } = outcome {
            admitted += 1;
            store
                .settle_bucket(&tenant, limit, 0, taken, used)
                .await
                .unwrap();
        }
    }
    admitted
}

/// An estimate above the bucket's capacity takes less than itself, and gave
/// itself back whole: 20 of 20 such requests were admitted at a limit of
/// 10,000, 160,000 tokens at once. What a key may send does not depend on how
/// large it says its requests are.
#[tokio::test]
async fn a_large_estimate_does_not_switch_the_limit_off() {
    let Some(store) = test_store().await else {
        return;
    };
    // An estimate that fits: as many as the limit covers.
    assert_eq!(admitted_of_20(&store, 10_000, 2_000, 1_500).await, 6);
    assert_eq!(admitted_of_20(&store, 10_000, 9_000, 8_000).await, 1);
    // One that never does needs a full bucket each time.
    for (limit, estimate, used) in [
        (10_000, 12_000, 8_000),
        (10_000, 33_000, 8_000),
        (10_000, 131_000, 8_000),
        (10_000, 131_000, 500),
        (10_000, 131_000, 60_000),
        (1, 100, 4),
    ] {
        assert_eq!(
            admitted_of_20(&store, limit, estimate, used).await,
            1,
            "limit {limit}, estimate {estimate}, used {used}"
        );
    }
    // Requests that used nothing (refused by the upstream) cost nothing.
    assert_eq!(admitted_of_20(&store, 10_000, 131_000, 0).await, 20);
}

/// After a request the bucket is short of what it used, whatever its
/// estimate, down to a debt of one minute's tokens.
#[tokio::test]
async fn a_settled_request_leaves_the_bucket_short_of_what_it_used() {
    let Some(store) = test_store().await else {
        return;
    };
    let limit = 10_000;
    for estimate in [
        2_000, 9_999, 10_000, 10_001, 19_999, 20_001, 33_000, 131_000,
    ] {
        for (used, left) in [
            (0, 10_000),
            (500, 9_500),
            (8_000, 2_000),
            (15_000, -5_000),
            (60_000, -10_000),
        ] {
            let tenant = Uuid::new_v4();
            let outcome = store
                .reserve_with_term(&tenant, limit, 0, estimate, None, 0.0)
                .await
                .unwrap();
            let ReserveOutcome::Reserved { remaining, taken } = outcome else {
                panic!("a full bucket admits an estimate of {estimate}: {outcome:?}");
            };
            assert_eq!(taken, i64::from(estimate).min(2 * limit));
            assert_eq!(remaining, limit - taken);
            let after = store
                .settle_bucket(&tenant, limit, 0, taken, used)
                .await
                .unwrap();
            assert_eq!(after, left, "estimate {estimate}, used {used}");
        }
    }
}

/// A refusal takes nothing, and a request admitted without a reservation
/// (Redis did not answer, and the gateway fails open) gives nothing back.
#[tokio::test]
async fn what_was_not_taken_is_not_given_back() {
    let Some(store) = test_store().await else {
        return;
    };
    let tenant = Uuid::new_v4();
    let reserve = |n| store.reserve_with_term(&tenant, 1_000, 0, n, None, 0.0);
    assert_eq!(
        reserve(900).await.unwrap(),
        ReserveOutcome::Reserved {
            remaining: 100,
            taken: 900
        }
    );
    assert_eq!(
        reserve(5_000).await.unwrap(),
        ReserveOutcome::RateLimited { remaining: 100 }
    );
    let settle = |taken, used| store.settle_bucket(&tenant, 1_000, 0, taken, used);
    assert_eq!(settle(0, 40).await.unwrap(), 60);
}

/// The time a request ran counts against what it used, not against a debt
/// that was cut to the floor when it ended: the wait starts then.
#[tokio::test]
async fn a_debt_is_not_paid_off_with_time_from_before_it() {
    let Some(store) = test_store().await else {
        return;
    };
    // At 100 a minute, a reservation of 20 made 90 seconds ago.
    let run = |used| {
        let store = store.clone();
        async move {
            let tenant = Uuid::new_v4();
            set_bucket(&store, &tenant, 80, 90_000).await;
            store
                .settle_bucket(&tenant, 100, 100, 20, used)
                .await
                .unwrap();
            let left = bucket_tokens(&store, &tenant).await;
            let next = store
                .reserve_with_term(&tenant, 100, 100, 20, None, 0.0)
                .await
                .unwrap();
            (left, next)
        }
    };
    // Far more than a minute and a half of tokens: a whole debt, from now.
    let (left, next) = run(5_000).await;
    assert_eq!(left, -100);
    assert!(
        matches!(next, ReserveOutcome::RateLimited { remaining } if remaining < -90),
        "{next:?}"
    );
    // 120 over those 90 seconds were within the limit: nothing is owed.
    let (left, next) = run(120).await;
    assert_eq!(left, 100);
    assert!(matches!(next, ReserveOutcome::Reserved { .. }), "{next:?}");
}

/// A debt is paid back at the limit's own rate, whole tokens at a time or not.
#[tokio::test]
async fn a_debt_is_paid_back_at_the_limits_rate() {
    let Some(store) = test_store().await else {
        return;
    };
    let tenant = Uuid::new_v4();
    let reserve = |n| store.reserve_with_term(&tenant, 1_000, 1_000, n, None, 0.0);
    // Half a minute after a whole debt: -1,000 + 500.
    set_bucket(&store, &tenant, -1_000, 30_000).await;
    let ReserveOutcome::RateLimited { remaining } = reserve(1).await.unwrap() else {
        panic!("still in debt");
    };
    assert!((-500..-400).contains(&remaining), "{remaining}");
    // An estimate above the limit waits for the full bucket: two minutes.
    set_bucket(&store, &tenant, -1_000, 110_000).await;
    assert!(matches!(
        reserve(5_000).await.unwrap(),
        ReserveOutcome::RateLimited { .. }
    ));
    set_bucket(&store, &tenant, -1_000, 120_000).await;
    assert!(matches!(
        reserve(5_000).await.unwrap(),
        ReserveOutcome::Reserved { taken: 2_000, .. }
    ));
}

/// A bucket nobody touched for ten minutes expires, and had been full for
/// most of them. A request still running then settles against a full bucket:
/// it adds nothing to it, and pays for what it used.
#[tokio::test]
async fn a_bucket_that_expired_mid_request_is_full_and_no_more() {
    let Some(store) = test_store().await else {
        return;
    };
    for (used, left) in [(0, 1_000), (500, 1_000), (2_300, 700), (90_000, -1_000)] {
        let tenant = Uuid::new_v4();
        let outcome = store
            .reserve_with_term(&tenant, 1_000, 0, 9_000, None, 0.0)
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            ReserveOutcome::Reserved { taken: 2_000, .. }
        ));
        let mut conn = store.conn.clone();
        let _: () = conn.del(RedisStore::budget_key(&tenant)).await.unwrap();
        let after = store
            .settle_bucket(&tenant, 1_000, 0, 2_000, used)
            .await
            .unwrap();
        assert_eq!(after, left, "used {used}");
    }
}

/// A request settles under the limit it was admitted under. If the limit was
/// raised meanwhile, it neither empties the bucket down to the old one nor
/// forgives a debt below the old floor; if it was lowered, the debt is cut to
/// the new floor, so the key is back within two minutes as always.
#[tokio::test]
async fn a_limit_changed_mid_request_neither_empties_a_bucket_nor_forgives_a_debt() {
    let Some(store) = test_store().await else {
        return;
    };
    let tenant = Uuid::new_v4();
    // Admitted at 100, settled when the bucket holds 8,000 of a new 10,000.
    let settle = |taken, used| store.settle_bucket(&tenant, 100, 0, taken, used);
    set_bucket(&store, &tenant, 8_000, 0).await;
    assert_eq!(settle(200, 50).await.unwrap(), 8_000, "a refund");
    assert_eq!(settle(50, 550).await.unwrap(), 7_500, "a charge");
    set_bucket(&store, &tenant, -8_000, 0).await;
    assert_eq!(settle(50, 550).await.unwrap(), -8_000, "a debt stands");
    assert_eq!(settle(200, 50).await.unwrap(), -7_850, "a refund");

    // Lowered from 10,000 to 100 with a debt of 10,000: a hundred minutes at
    // the new rate, where a debt is never more than one.
    set_bucket(&store, &tenant, -10_000, 0).await;
    let outcome = store
        .reserve_with_term(&tenant, 100, 0, 10, None, 0.0)
        .await
        .unwrap();
    assert_eq!(outcome, ReserveOutcome::RateLimited { remaining: -100 });
    // What a request admitted at 10,000 gives back fills the new bucket only.
    let after = store
        .settle_bucket(&tenant, 10_000, 0, 20_000, 500)
        .await
        .unwrap();
    assert_eq!(after, 10_000);
    let outcome = store
        .reserve_with_term(&tenant, 100, 0, 10, None, 0.0)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        ReserveOutcome::Reserved {
            remaining: 90,
            taken: 10
        }
    );
}

/// Gateways of the previous release share the bucket during a rolling
/// update. They settle with a script that leaves the time stamp as it is and
/// knows two arguments; both kinds read and write the same two fields.
#[tokio::test]
async fn the_previous_releases_settlement_works_on_the_same_bucket() {
    let Some(store) = test_store().await else {
        return;
    };
    const PREVIOUS: &str = r#"
local tokens = tonumber(redis.call('HGET', KEYS[1], 'tokens'))
local cap = tonumber(ARGV[1])
if tokens == nil then tokens = cap end
tokens = math.max(-cap, math.min(cap, tokens + tonumber(ARGV[2])))
redis.call('HSET', KEYS[1], 'tokens', tokens)
redis.call('PEXPIRE', KEYS[1], 600000)
return math.floor(tokens)
"#;
    let tenant = Uuid::new_v4();
    let reserve = |n| store.reserve_with_term(&tenant, 1_000, 0, n, None, 0.0);
    assert!(matches!(
        reserve(300).await.unwrap(),
        ReserveOutcome::Reserved { taken: 300, .. }
    ));
    assert_eq!(
        store
            .settle_bucket(&tenant, 1_000, 0, 300, 100)
            .await
            .unwrap(),
        900
    );
    let mut conn = store.conn.clone();
    let after: i64 = redis::Script::new(PREVIOUS)
        .key(RedisStore::budget_key(&tenant))
        .arg(1_000)
        .arg(-200)
        .invoke_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(after, 700);
    assert_eq!(
        reserve(300).await.unwrap(),
        ReserveOutcome::Reserved {
            remaining: 400,
            taken: 300
        }
    );
    // The bucket holds nothing a previous release does not know.
    let mut fields: Vec<String> = conn.hkeys(RedisStore::budget_key(&tenant)).await.unwrap();
    fields.sort();
    assert_eq!(fields, ["tokens", "ts"]);
}

/// Any mix of requests, in any order, neither makes tokens nor loses them.
/// What a bucket holds is never more than its limit and the refill so far
/// leave after all that was taken and used, so no order of requests gets more
/// than the limit; and never less than what was taken and used explains, so
/// nobody waits for tokens nobody had. Then the same with the limit changed
/// while requests run. In the end an estimate of any size is admitted after
/// two minutes.
#[tokio::test]
async fn a_random_run_neither_makes_nor_loses_tokens() {
    let Some(store) = test_store().await else {
        return;
    };
    #[derive(PartialEq, Debug, Clone, Copy)]
    enum Mode {
        /// Requests use no more than was taken for them: nothing is forgiven.
        WithinTheirEstimate,
        AnyUse,
        LimitChanges,
    }
    let mut conn = store.conn.clone();
    for mode in [Mode::WithinTheirEstimate, Mode::AnyUse, Mode::LimitChanges] {
        for seed in 1..=8u64 {
            let mut state = seed;
            let mut below = |n: u64| {
                // splitmix64
                state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let z = (state ^ (state >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                let z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                ((z ^ (z >> 31)) % n) as i64
            };
            let tenant = Uuid::new_v4();
            let key = RedisStore::budget_key(&tenant);
            let started = std::time::Instant::now();
            // Milliseconds skipped, by moving the bucket's time stamp back.
            let mut skipped = 0i64;
            let mut limit = 1_000i64;
            // Requests in flight: the limit they run under, what they took.
            let mut running: Vec<(i64, i64)> = Vec::new();
            let mut used_in_all = 0i64;
            for step in 0..200 {
                let at = format!("{mode:?}, seed {seed}, step {step}");
                let left = match below(10) {
                    0..=3 => {
                        let estimate = [below(100), below(1_000), below(9_000)][below(3) as usize];
                        let outcome = store
                            .reserve_with_term(&tenant, limit, limit, estimate as u32, None, 0.0)
                            .await
                            .unwrap();
                        match outcome {
                            ReserveOutcome::Reserved { remaining, taken } => {
                                assert_eq!(taken, estimate.min(2 * limit), "{at}");
                                running.push((limit, taken));
                                remaining
                            }
                            ReserveOutcome::RateLimited { remaining } => {
                                assert!(remaining < estimate.min(limit), "{at}: {outcome:?}");
                                remaining
                            }
                            other => panic!("{at}: {other:?}"),
                        }
                    }
                    4..=6 if !running.is_empty() => {
                        let one = below(running.len() as u64) as usize;
                        let (its_limit, taken) = running.swap_remove(one);
                        let used = match mode {
                            Mode::WithinTheirEstimate => below(taken as u64 + 1),
                            _ => [0, below(500), below(20_000)][below(3) as usize],
                        };
                        used_in_all += used;
                        store
                            .settle_bucket(&tenant, its_limit, its_limit, taken, used as u32)
                            .await
                            .unwrap()
                    }
                    7 if mode == Mode::LimitChanges => {
                        limit = [100, 1_000, 5_000][below(3) as usize];
                        continue;
                    }
                    8 if below(10) == 0 => {
                        // Untouched for ten minutes, the bucket is gone.
                        skipped += 600_000;
                        let _: () = conn.del(&key).await.unwrap();
                        continue;
                    }
                    _ => {
                        let ms = below(30_000);
                        if conn.exists(&key).await.unwrap() {
                            skipped += ms;
                            let _: () = conn.hincr(&key, "ts", -ms).await.unwrap();
                        }
                        continue;
                    }
                };
                if mode == Mode::LimitChanges {
                    assert!((-5_000..=5_000).contains(&left), "{at}: {left}");
                    continue;
                }
                assert!((-limit..=limit).contains(&left), "{at}: {left}");
                let taken: i64 = running.iter().map(|(_, taken)| taken).sum();
                let explained = limit - taken - used_in_all;
                assert!(left >= explained - 1, "{at}: {left} of {explained}");
                if mode == Mode::WithinTheirEstimate {
                    let elapsed = skipped + started.elapsed().as_millis() as i64 + 1;
                    let refill = elapsed * limit / 60_000 + 1;
                    assert!(left <= explained + refill, "{at}: {left}");
                }
            }
            for (its_limit, taken) in running {
                store
                    .settle_bucket(&tenant, its_limit, its_limit, taken, 20_000)
                    .await
                    .unwrap();
            }
            let reserve = || store.reserve_with_term(&tenant, limit, limit, 9_000, None, 0.0);
            reserve().await.unwrap();
            let _: () = conn.hincr(&key, "ts", -120_000).await.unwrap();
            let outcome = reserve().await.unwrap();
            assert!(
                matches!(outcome, ReserveOutcome::Reserved { .. }),
                "{mode:?}, seed {seed}: {outcome:?} two minutes later"
            );
        }
    }
}

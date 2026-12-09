//! Why WiredTiger rolled a transaction back is kept from the failing call
//! (`secantus_wt::take_last_rollback`), as mongod's `wtRCToStatus` reads it
//! there: the session's next call resets its own, and the cursor that failed
//! is usually closed on the way out before anyone asks. Without it, a
//! cache-pressure rollback met under a helper that closed its cursor read as
//! a plain write conflict (112 where mongod answers 388).

use secantus_wt::{sub_level, take_last_rollback, Connection};

const CONFIG: &str = "create,cache_size=64M,log=(enabled=false)";

fn temp_home() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("secantus-wt-rollback-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_rollback_keeps_its_reason_and_session_past_the_cursor_close() {
    let home = temp_home();
    let conn = Connection::open(home.to_str().unwrap(), CONFIG).unwrap();
    let first = conn.open_session().unwrap();
    first
        .create("table:t", "key_format=S,value_format=u")
        .unwrap();
    let second = conn.open_session().unwrap();

    // The first transaction holds an uncommitted update to `k`...
    first.begin_transaction(None).unwrap();
    let cur = first.open_cursor("table:t", None).unwrap();
    cur.set_key_s("k");
    cur.set_value_u(b"first");
    cur.insert().unwrap();

    // ...so the second's update of it is rolled back as a conflict.
    second.begin_transaction(None).unwrap();
    let err = {
        let cur = second.open_cursor("table:t", None).unwrap();
        cur.set_key_s("k");
        cur.set_value_u(b"second");
        cur.update().unwrap_err()
        // The cursor closes here, a call on `second`.
    };
    assert!(err.is_rollback(), "{err}");

    let (reason, from) = take_last_rollback().expect("the rollback's reason was kept");
    assert_eq!(reason.sub_level, sub_level::WT_WRITE_CONFLICT, "{reason:?}");
    assert!(!reason.is_cache_pressure());
    assert_eq!(from, second.id());
    assert_ne!(from, first.id());
    // Taken, so it answers once.
    assert!(take_last_rollback().is_none());

    second.rollback_transaction(None).unwrap();
    drop(cur);
    first.rollback_transaction(None).unwrap();
    drop((first, second));
    drop(conn);
    let _ = std::fs::remove_dir_all(&home);
}

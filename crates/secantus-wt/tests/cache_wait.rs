//! A read outside a transaction does not wait for content another session's
//! transaction holds dirty (`cmake/patch_wt_read_cache_wait.py`). Stock
//! WiredTiger asked it, as it asks a writer, to help write that content out,
//! which cannot be done before the transaction ends: it waited until
//! WiredTiger rolled the transaction back, about 89 seconds.

use std::time::{Duration, Instant};

use secantus_wt::{Connection, Session};

// mongod's 20% dirty trigger; one eviction thread is enough here.
const CONFIG: &str = "create,cache_size=64M,eviction_dirty_target=5,eviction_dirty_trigger=20,\
                      log=(enabled=false)";

fn read(session: &Session) -> Vec<u8> {
    let cur = session.open_cursor("table:other", None).unwrap();
    cur.set_key_s("k");
    cur.search().unwrap();
    cur.get_value_u().unwrap()
}

#[test]
fn a_read_outside_a_transaction_does_not_wait_for_anothers_dirty_content() {
    let home = std::env::temp_dir().join(format!("secantus-wt-cachewait-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let conn = Connection::open(home.to_str().unwrap(), CONFIG).unwrap();
    let holder = conn.open_session().unwrap();
    for table in ["table:held", "table:other"] {
        holder.create(table, "key_format=S,value_format=u").unwrap();
    }
    {
        let cur = holder.open_cursor("table:other", None).unwrap();
        cur.set_key_s("k");
        cur.set_value_u(b"v");
        cur.insert().unwrap();
    }

    // 20 MB of a 64 MB cache, uncommitted: over the trigger, far from full.
    holder.begin_transaction(None).unwrap();
    let cur = holder.open_cursor("table:held", None).unwrap();
    for i in 0..200 {
        cur.set_key_s(&format!("{i:05}"));
        cur.set_value_u(&vec![b'x'; 100_000]);
        cur.insert().unwrap();
    }

    let (tell, told) = std::sync::mpsc::channel();
    let reader = conn.open_session().unwrap();
    std::thread::scope(|s| {
        s.spawn(move || {
            let start = Instant::now();
            let value = read(&reader);
            // The receiver is gone only if the wait below has failed.
            let _ = tell.send((value, start.elapsed()));
        });
        let answer = told.recv_timeout(Duration::from_secs(20));
        drop(cur);
        // Ends the wait of an unpatched reader, so a failure is reported.
        holder.rollback_transaction(None).unwrap();
        let (value, took) = answer.expect("the read waited for another session's transaction");
        assert_eq!(value, b"v");
        assert!(took < Duration::from_secs(5), "the read took {took:?}");
    });
    drop(holder);
    drop(conn);
    let _ = std::fs::remove_dir_all(&home);
}

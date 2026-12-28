//! `prepare` leaves no thread behind. In a file of its own: the count is
//! the whole process's.

#[cfg(target_os = "linux")]
#[test]
fn a_prepared_process_has_the_threads_it_had() {
    let threads = || std::fs::read_dir("/proc/self/task").unwrap().count();
    let before = threads();
    secantus_mdb::prepare().unwrap();
    assert_eq!(threads(), before);
}

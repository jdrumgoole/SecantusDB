//! A confined worker can use its own directory and nothing else.
//!
//! No test harness: it would run this on a second thread, and `sandbox::enter`
//! wants a process of one, as a worker is.

#[cfg(target_os = "linux")]
mod linux;

fn main() {
    #[cfg(target_os = "linux")]
    linux::nothing_but_its_own_directory_is_left();
}

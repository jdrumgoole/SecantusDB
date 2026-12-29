//! See `main.rs`. The attempts are made by this program run again as a child,
//! since there is no way back.

use std::io::Read;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Command;

use secantus_cloud_worker::sandbox;

const CHILD: &str = "SECANTUS_TEST_CONFINED_IN";

pub fn nothing_but_its_own_directory_is_left() {
    if let Some(dir) = std::env::var_os(CHILD) {
        attempts(PathBuf::from(dir));
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let mine = root.path().join("mine");
    std::fs::create_dir(&mine).unwrap();
    std::fs::write(root.path().join("theirs"), "secret").unwrap();
    std::os::unix::fs::symlink(root.path().join("theirs"), mine.join("link")).unwrap();
    let port = TcpListener::bind("127.0.0.1:0").unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .env(CHILD, &mine)
        .env("PORT", port.local_addr().unwrap().port().to_string())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("confined and tried everything"), "{text}");
    println!("test nothing_but_its_own_directory_is_left ... ok");
}

fn attempts(mine: PathBuf) {
    let port: u16 = std::env::var("PORT").unwrap().parse().unwrap();
    let theirs = mine.with_file_name("theirs");
    let parent = std::os::unix::process::parent_id();
    assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "secret");
    TcpStream::connect(("127.0.0.1", port)).unwrap();
    // SAFETY: only asks.
    let root = unsafe { libc::geteuid() } == 0;
    sandbox::enter(&[&mine], false).unwrap();
    let tried = std::thread::spawn(move || {
        // Its own still works, from a thread started after.
        std::fs::write(mine.join("a"), "x").unwrap();
        std::fs::rename(mine.join("a"), mine.join("b")).unwrap();
        assert_eq!(std::fs::read_to_string(mine.join("b")).unwrap(), "x");
        let (mut a, b) = UnixStream::pair().unwrap();
        drop(b);
        assert_eq!(a.read(&mut [0; 1]).unwrap(), 0);

        assert!(std::fs::read(&theirs).is_err());
        assert!(std::fs::read(mine.join("link")).is_err());
        assert!(std::fs::write(&theirs, "!").is_err());
        assert!(std::fs::read_dir(mine.parent().unwrap()).is_err());
        assert!(std::fs::read("/etc/passwd").is_err());
        assert!(std::fs::hard_link(&theirs, mine.join("hard")).is_err());
        assert!(std::fs::rename(&theirs, mine.join("moved")).is_err());
        assert!(std::fs::read(format!("/proc/{parent}/environ")).is_err());
        assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
        assert!(TcpListener::bind("127.0.0.1:0").is_err());
        assert!(UdpSocket::bind("127.0.0.1:0").is_err());
        assert!(Command::new("/bin/true").status().is_err());
        // No power of the superuser's is left, whoever this is run as.
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let held: Vec<_> = (status.lines())
            .filter(|l| l.starts_with("Cap"))
            .filter(|l| root || !l.starts_with("CapBnd"))
            .filter(|l| !l.ends_with("0000000000000000"))
            .collect();
        assert!(held.is_empty(), "{held:?}");
        assert!(status.contains("NoNewPrivs:\t1"));
        // SAFETY: neither changes anything of this process's when refused.
        unsafe {
            if root {
                assert_eq!(libc::setresuid(1, 1, 1), -1);
            }
            assert_eq!(libc::unshare(libc::CLONE_NEWNS), -1);
        }
        // SAFETY: signal 0 only asks whether the signal could be sent.
        unsafe {
            assert_eq!(libc::kill(parent as i32, 0), -1);
            assert_eq!(libc::kill(std::process::id() as i32, 0), 0);
            assert_eq!(libc::ptrace(libc::PTRACE_ATTACH, parent, 0, 0), -1);
            match libc::fork() {
                0 => libc::_exit(0),
                made => assert_eq!(made, -1),
            }
        }
    });
    tried.join().unwrap();
    eprintln!("confined and tried everything");
}

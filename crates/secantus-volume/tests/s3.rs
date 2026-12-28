//! The S3 client against a server that speaks S3. Run it with
//! `AWS_ENDPOINT_URL`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and
//! `SECANTUS_TEST_S3=s3://bucket/prefix` set:
//! `cargo test -p secantus-volume --test s3 -- --ignored`.

use std::sync::Arc;

use secantus_volume::{create, Created, ObjectStore, Options, S3Config, S3Store, Volume};

fn store() -> S3Store {
    let url = std::env::var("SECANTUS_TEST_S3").expect("SECANTUS_TEST_S3 names the bucket");
    S3Store::new(S3Config::from_url(&url).unwrap()).unwrap()
}

#[test]
#[ignore = "needs an S3 server; see the head of this file"]
fn speaks_s3() {
    let s = store();
    assert_eq!(s.create("t/seg/01", b"one").unwrap(), Created::Yes);
    assert_eq!(s.create("t/seg/01", b"two").unwrap(), Created::Exists);
    assert_eq!(s.get("t/seg/01").unwrap().unwrap(), b"one");
    s.put("t/seg/01", b"three").unwrap();
    assert_eq!(s.get("t/seg/01").unwrap().unwrap(), b"three");
    assert_eq!(s.get("t/seg/none").unwrap(), None);
    assert_eq!(s.get_range("t/seg/01", 1, 3).unwrap(), b"hre");
    assert_eq!(s.get_range("t/seg/01", 3, 100).unwrap(), b"ee");
    assert_eq!(s.get_range("t/seg/01", 100, 5).unwrap(), b"");
    assert!(s.get_range("t/seg/none", 0, 5).is_err());
    for n in 2..=1100 {
        s.put(&format!("t/seg/{n:04}"), b"").unwrap();
    }
    let all = s.list("t/seg/", None, 5000).unwrap();
    assert_eq!(all.len(), 1100);
    assert!(all.is_sorted());
    assert_eq!(
        s.list("t/seg/", Some("t/seg/0500"), 2).unwrap(),
        ["t/seg/0501", "t/seg/0502"]
    );
    s.delete("t/seg/0002").unwrap();
    s.delete("t/seg/0002").unwrap();
    assert_eq!(s.get("t/seg/0002").unwrap(), None);
}

#[test]
#[ignore = "needs an S3 server; see the head of this file"]
fn a_volume_lives_in_s3() {
    let s: Arc<dyn ObjectStore> = Arc::new(store());
    create(&*s, "vol").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let options = |n: &str| Options {
        cache_dir: dir.path().join(n),
        cache_bytes: 1 << 26,
        head: None,
    };
    let v = Volume::open(s.clone(), "vol", &options("a")).unwrap();
    let f = v.create_file("x").unwrap();
    for i in 0..20u64 {
        v.write_at(f, i * 1000, &[i as u8; 1000]).unwrap();
        v.sync().unwrap();
    }
    drop(v);
    let v = Volume::open(s, "vol", &options("b")).unwrap();
    let mut out = vec![0; 20_000];
    v.read_at(f, 0, &mut out).unwrap();
    assert!(out.iter().enumerate().all(|(n, b)| *b as usize == n / 1000));
}

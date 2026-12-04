//! Host save-data store (#135): container checks, atomic commit and crash
//! windows. Every test uses its own fresh directory under the temporary
//! directory and removes it afterwards.
use super::{Crash, Load, MAX_DATA, PARAM_LEN, SaveStore, crc32};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A fresh, empty profile directory removed on drop.
pub(crate) struct Profile(pub(crate) PathBuf);
impl Profile {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let unique = format!(
            "nw135-save-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let path = std::env::temp_dir().join(unique);
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn clock() -> i64 {
    1_700_000_000
}
fn store(profile: &Profile) -> SaveStore {
    SaveStore::with_clock(profile.path(), clock).unwrap()
}
fn param(fill: u8) -> Box<[u8; PARAM_LEN]> {
    Box::new([fill; PARAM_LEN])
}
fn present(data: &[u8], param: Option<&[u8; PARAM_LEN]>) -> Load {
    Load::Present {
        data: data.to_vec(),
        param: param.map(|p| Box::new(*p)),
    }
}

#[test]
fn crc_matches_the_ieee_check_value() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    assert_eq!(crc32(b""), 0);
}

#[test]
fn commits_round_trip_with_and_without_a_parameter() {
    let profile = Profile::new();
    let s = store(&profile);
    assert_eq!(s.load(0, 0).unwrap(), Load::Absent);
    s.commit(0, 0, b"first", None).unwrap();
    assert_eq!(s.load(0, 0).unwrap(), present(b"first", None));
    let p = param(7);
    s.commit(0, 0, b"second save", Some(&p)).unwrap();
    assert_eq!(s.load(0, 0).unwrap(), present(b"second save", Some(&p)));
    // Users and slots are separate files; nothing else was touched.
    assert_eq!(s.load(1, 0).unwrap(), Load::Absent);
    assert_eq!(s.load(0, 3).unwrap(), Load::Absent);
    s.commit(1, 3, b"x", None).unwrap();
    assert_eq!(s.load(0, 0).unwrap(), present(b"second save", Some(&p)));
    assert_eq!(s.load(1, 3).unwrap(), present(b"x", None));
}

#[test]
fn layout_is_built_from_checked_integers_under_the_profile() {
    let profile = Profile::new();
    let s = store(&profile);
    s.commit(5, 2, b"data", None).unwrap();
    let path = s.path(5, 2);
    assert_eq!(
        path,
        profile
            .path()
            .join("save-memory")
            .join("user-5")
            .join("slot-2.nwsm")
    );
    assert!(path.is_file());
    // Only the committed file is left: no temporary file remains.
    let names: Vec<_> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["slot-2.nwsm"]);
}

#[test]
fn opening_a_missing_or_non_directory_profile_fails() {
    let profile = Profile::new();
    assert!(SaveStore::open(&profile.path().join("missing")).is_err());
    let file = profile.path().join("file");
    fs::write(&file, b"x").unwrap();
    assert!(SaveStore::open(&file).is_err());
}

#[test]
fn empty_or_oversized_data_is_never_committed() {
    let profile = Profile::new();
    let s = store(&profile);
    assert!(s.commit(0, 0, b"", None).is_err());
    let big = vec![0u8; MAX_DATA as usize + 1];
    assert!(s.commit(0, 0, &big, None).is_err());
    assert_eq!(s.load(0, 0).unwrap(), Load::Absent);
    // The largest size commits and loads.
    let max = vec![0x5a; MAX_DATA as usize];
    s.commit(0, 0, &max, None).unwrap();
    match s.load(0, 0).unwrap() {
        Load::Present { data, param } => {
            assert_eq!(data.len(), MAX_DATA as usize);
            assert!(data.iter().all(|&b| b == 0x5a));
            assert!(param.is_none());
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn every_damaged_container_loads_broken_and_is_left_untouched() {
    let profile = Profile::new();
    let s = store(&profile);
    let p = param(3);
    s.commit(0, 1, b"payload bytes", Some(&p)).unwrap();
    let path = s.path(0, 1);
    let good = fs::read(&path).unwrap();
    let data_at = 24 + PARAM_LEN;
    let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
    // One flipped byte in every region.
    for (name, at) in [
        ("magic", 0),
        ("version", 8),
        ("flags", 12),
        ("length", 16),
        ("parameter", 24 + 100),
        ("data", data_at + 3),
        ("checksum", good.len() - 1),
    ] {
        let mut bad = good.clone();
        bad[at] ^= 0x40;
        cases.push((name, bad));
    }
    cases.push(("truncated", good[..good.len() - 1].to_vec()));
    cases.push(("header only", good[..24].to_vec()));
    cases.push(("empty", Vec::new()));
    let mut extended = good.clone();
    extended.push(0);
    cases.push(("extended", extended));
    // A consistent checksum over a wrong magic, version, flag or length is
    // still refused by the field checks.
    let resealed = |mut bad: Vec<u8>| {
        let body = bad.len() - 4;
        let crc = crc32(&bad[..body]).to_le_bytes();
        bad[body..].copy_from_slice(&crc);
        bad
    };
    for (name, at, value) in [
        ("magic", 0usize, b'X'),
        ("version", 8, 2),
        ("unknown flag", 12, 3),
        // The length word says one byte less than the file holds.
        ("length mismatch", 16, 12),
    ] {
        let mut bad = good.clone();
        bad[at] = value;
        cases.push((name, resealed(bad)));
    }
    let mut zero = good[..data_at].to_vec();
    zero[16] = 0;
    zero.extend([0; 4]);
    cases.push(("zero length", resealed(zero)));
    for (name, bytes) in cases {
        fs::write(&path, &bytes).unwrap();
        assert_eq!(s.load(0, 1).unwrap(), Load::Broken, "{name}");
        assert_eq!(fs::read(&path).unwrap(), bytes, "{name}: file changed");
    }
    // An oversized file is broken without being read.
    let file = fs::File::create(&path).unwrap();
    file.set_len(MAX_DATA + 24 + PARAM_LEN as u64 + 5).unwrap();
    drop(file);
    assert_eq!(s.load(0, 1).unwrap(), Load::Broken);
    // Restoring the good image loads it again.
    fs::write(&path, &good).unwrap();
    assert_eq!(s.load(0, 1).unwrap(), present(b"payload bytes", Some(&p)));
}

#[test]
fn a_crash_at_any_commit_step_keeps_the_previous_complete_save() {
    for crash in [Crash::MidWrite, Crash::BeforeRename] {
        let profile = Profile::new();
        let mut s = store(&profile);
        let old = param(1);
        s.commit(2, 0, b"old progress", Some(&old)).unwrap();
        s.crash = Some(crash);
        let new = param(2);
        assert!(s.commit(2, 0, b"new progress!!", Some(&new)).is_err());
        // The process "restarts": a fresh store sees the old save whole.
        let relaunched = store(&profile);
        assert_eq!(
            relaunched.load(2, 0).unwrap(),
            present(b"old progress", Some(&old)),
            "{crash:?}"
        );
        // The stale temporary file is replaced by the next commit.
        assert!(
            s.path(2, 0).with_extension("nwsm.tmp").exists(),
            "{crash:?}"
        );
        relaunched
            .commit(2, 0, b"new progress!!", Some(&new))
            .unwrap();
        assert_eq!(
            relaunched.load(2, 0).unwrap(),
            present(b"new progress!!", Some(&new))
        );
        assert!(!s.path(2, 0).with_extension("nwsm.tmp").exists());
    }
}

#[test]
fn a_crash_before_the_first_commit_leaves_no_save() {
    for crash in [Crash::MidWrite, Crash::BeforeRename] {
        let profile = Profile::new();
        let mut s = store(&profile);
        s.crash = Some(crash);
        assert!(s.commit(0, 0, b"never", None).is_err());
        assert_eq!(store(&profile).load(0, 0).unwrap(), Load::Absent);
    }
}

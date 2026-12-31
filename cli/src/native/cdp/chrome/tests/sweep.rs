use super::super::*;

use std::os::unix::fs::symlink;

fn dead_pid() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    child.wait().unwrap();
    child.id()
}

fn local_lock(pid: u32) -> Option<String> {
    Some(format!("{}-{pid}", local_hostname().unwrap()))
}

fn profile(root: &Path, prefix: &str, lock: Option<String>) -> PathBuf {
    let path = root.join(format!("{prefix}{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&path).unwrap();
    if let Some(target) = lock {
        symlink(target, path.join("SingletonLock")).unwrap();
    }
    path
}

#[test]
fn classifies_temp_profiles() {
    use TempProfileState::*;
    let root = tempfile::tempdir().unwrap();
    let chrome = "agent-browser-chrome-";
    let cases = [
        (chrome, local_lock(dead_pid()), Stale),
        ("agent-browser-profile-", None, Stale),
        (chrome, local_lock(std::process::id()), Active),
        (chrome, Some("elsewhere-1".into()), Skip),
        (chrome, Some("garbage".into()), Skip),
        ("unrelated-", None, Skip),
    ];
    for (case, (prefix, lock, expected)) in cases.into_iter().enumerate() {
        let path = profile(root.path(), prefix, lock);
        let state = classify_temp_profile(&path, Duration::ZERO);
        assert_eq!(state, expected, "case {case}");
    }
    let stale = profile(root.path(), chrome, None);
    assert_eq!(classify_temp_profile(&stale, STALE_PROFILE_MIN_AGE), Recent);
    let link = root
        .path()
        .join(format!("{chrome}{}", uuid::Uuid::new_v4()));
    symlink(&stale, &link).unwrap();
    assert_eq!(classify_temp_profile(&link, Duration::ZERO), Skip);
    let named = root.path().join("agent-browser-profile-work");
    std::fs::create_dir(&named).unwrap();
    assert_eq!(classify_temp_profile(&named, Duration::ZERO), Skip);
}

#[test]
fn sweep_removes_stale_profiles_up_to_the_cap_and_keeps_live_ones() {
    let root = tempfile::tempdir().unwrap();
    let count = STALE_PROFILE_MAX_PER_SWEEP + 5;
    for _ in 0..count {
        profile(root.path(), "agent-browser-profile-", None);
        let live = local_lock(std::process::id());
        profile(root.path(), "agent-browser-chrome-", live);
    }

    sweep_stale_temp_profiles(root.path(), Duration::ZERO);

    let left = |kind: &str| {
        std::fs::read_dir(root.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(kind))
            .count()
    };
    assert_eq!(left("chrome"), count);
    assert_eq!(left("profile"), 5);
}

#[test]
fn spawned_sweep_removes_stale_profiles_without_touching_live_ones() {
    let root = tempfile::tempdir().unwrap();
    let stale = profile(root.path(), "agent-browser-profile-", None);
    let live = profile(
        root.path(),
        "agent-browser-chrome-",
        local_lock(std::process::id()),
    );

    spawn_stale_temp_profile_sweep(root.path().to_path_buf(), Duration::ZERO)
        .expect("sweep thread")
        .join()
        .unwrap();

    assert!(!stale.exists(), "stale profile should be swept");
    assert!(live.exists(), "live profile must survive the sweep");
}

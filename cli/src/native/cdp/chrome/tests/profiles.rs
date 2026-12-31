use super::super::*;
use super::test_deadline;

#[test]
fn test_prepare_profile_local_state_seeds_missing_state_and_preserves_existing_state() {
    let dir = tempfile::tempdir().unwrap();
    for (name, existing_preferences) in [("new-profile", false), ("existing-profile", true)] {
        let profile = dir.path().join(name);
        let preferences = profile.join("Preferences");
        if existing_preferences {
            std::fs::create_dir(&profile).unwrap();
            std::fs::write(&preferences, "{}").unwrap();
        }
        prepare_profile_local_state(&profile).unwrap();
        let state = profile.join("Local State");
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
        assert_eq!(json["password_manager"]["os_password_blank"], false);
        assert_eq!(
            json["password_manager"]["os_password_last_changed"],
            i64::MAX.to_string()
        );
        if existing_preferences {
            assert_eq!(std::fs::read_to_string(&preferences).unwrap(), "{}");
        }
        let original = br#"{"browser":{"existing":true}}"#;
        std::fs::write(&state, original).unwrap();
        prepare_profile_local_state(&profile).unwrap();
        assert_eq!(std::fs::read(&state).unwrap(), original);
    }
}

#[test]
fn test_launch_with_seed_prepares_empty_explicit_profile() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("new-profile");
    let options = LaunchOptions {
        profile: Some(profile.to_string_lossy().into_owned()),
        ..Default::default()
    };
    let result = try_launch_chrome_with_seed(
        &dir.path().join("unavailable-browser"),
        &options,
        true,
        CHROME_STARTUP_ATTEMPTS[0],
    );
    assert!(result.is_err());
    let state = std::fs::read_to_string(profile.join("Local State")).unwrap();
    let state: serde_json::Value = serde_json::from_str(&state).unwrap();
    assert_eq!(state["password_manager"]["os_password_blank"], false);
}

#[test]
fn test_launch_with_seed_fails_before_spawn_when_seeding_fails() {
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("blocked");
    std::fs::write(&blocked, b"file where a directory must be created").unwrap();
    let options = LaunchOptions {
        profile: Some(blocked.join("profile").to_string_lossy().into_owned()),
        ..Default::default()
    };
    let error = try_launch_chrome_with_seed(
        &dir.path().join("unavailable-browser"),
        &options,
        true,
        CHROME_STARTUP_ATTEMPTS[0],
    )
    .err()
    .expect("profile initialization should fail before spawning");
    assert!(
        error.contains("Failed to initialize Windows Chrome profile"),
        "unexpected error: {error}"
    );
}

#[test]
fn test_launch_without_seed_does_not_create_local_state() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("new-profile");
    let options = LaunchOptions {
        profile: Some(profile.to_string_lossy().into_owned()),
        ..Default::default()
    };
    let result = try_launch_chrome_with_seed(
        &dir.path().join("unavailable-browser"),
        &options,
        false,
        CHROME_STARTUP_ATTEMPTS[0],
    );
    assert!(result.is_err());
    assert!(!profile.join("Local State").exists());
}

#[test]
fn test_is_chrome_profile_name_distinguishes_paths() {
    for (input, is_name) in [
        ("Profile 1", true),
        ("", true),
        ("/tmp/dir", false),
        ("~/my-profile", false),
        (r"C:\Users\foo", false),
        ("relative/path", false),
    ] {
        assert_eq!(is_chrome_profile_name(input), is_name, "{input:?}");
    }
}

/// Helper to create a fake Chrome user-data dir with a `Local State` file.
fn create_fake_local_state(base: &Path, profiles: &[(&str, &str)]) {
    let mut info_cache = serde_json::Map::new();
    for (dir_name, display_name) in profiles {
        let mut entry = serde_json::Map::new();
        entry.insert(
            "name".to_string(),
            serde_json::Value::String(display_name.to_string()),
        );
        info_cache.insert(dir_name.to_string(), serde_json::Value::Object(entry));
    }

    let local_state = serde_json::json!({
        "profile": {
            "info_cache": info_cache
        }
    });

    std::fs::create_dir_all(base).unwrap();
    std::fs::write(
        base.join("Local State"),
        serde_json::to_string_pretty(&local_state).unwrap(),
    )
    .unwrap();
}

struct CopiedProfile(PathBuf);

impl Drop for CopiedProfile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn test_list_chrome_profiles_valid() {
    let dir = tempfile::tempdir().unwrap();
    create_fake_local_state(
        dir.path(),
        &[("Default", "Person 1"), ("Profile 1", "Work")],
    );

    let profiles = list_chrome_profiles(dir.path());
    assert_eq!(profiles.len(), 2);
    assert_eq!(profiles[0].directory, "Default");
    assert_eq!(profiles[0].name, "Person 1");
    assert_eq!(profiles[1].directory, "Profile 1");
    assert_eq!(profiles[1].name, "Work");
}

#[test]
fn test_list_chrome_profiles_unavailable_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("Local State");
    for contents in [None, Some("not json"), Some(r#"{"profile":{}}"#)] {
        if let Some(contents) = contents {
            std::fs::write(&state, contents).unwrap();
        }
        assert!(list_chrome_profiles(dir.path()).is_empty(), "{contents:?}");
    }
}

#[test]
fn test_resolve_chrome_profile_matches_directory_and_display_name() {
    let dir = tempfile::tempdir().unwrap();
    create_fake_local_state(
        dir.path(),
        &[("Default", "Person 1"), ("Profile 1", "Work")],
    );
    for (input, expected) in [
        ("Default", "Default"),
        ("default", "Default"),
        ("work", "Profile 1"),
    ] {
        assert_eq!(resolve_chrome_profile(dir.path(), input).unwrap(), expected);
    }
}

#[test]
fn test_resolve_chrome_profile_not_found() {
    let dir = tempfile::tempdir().unwrap();
    create_fake_local_state(dir.path(), &[("Default", "Person 1")]);

    let result = resolve_chrome_profile(dir.path(), "Nonexistent");
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.contains("not found"));
    assert!(err.contains("Default"));
    assert!(err.contains("full path"));
}

#[test]
fn test_resolve_chrome_profile_ambiguous_display_name() {
    let dir = tempfile::tempdir().unwrap();
    create_fake_local_state(dir.path(), &[("Default", "Work"), ("Profile 1", "Work")]);

    let result = resolve_chrome_profile(dir.path(), "Work");
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.contains("Ambiguous"));
    assert!(err.contains("Default"));
    assert!(err.contains("Profile 1"));
}

#[test]
fn test_copy_chrome_profile_normalizes_crashed_exit_type() {
    let compact = r#"{"a":1,"profile":{"exit_type":"Crashed","name":"x"}}"#;
    let spaced = "{ \"profile\": { \"exit_type\" : \"Crashed\" } }";
    for (name, prefs, normalized) in [
        ("compact", Some(compact), true),
        ("spaced", Some(spaced), true),
        (
            "normal",
            Some(r#"{"profile":{"exit_type":"Normal"}}"#),
            false,
        ),
        ("missing-field", Some(r#"{"profile":{}}"#), false),
        (
            "malformed",
            Some(r#"{"profile":{"exit_type":"Crashed""#),
            false,
        ),
        ("missing-file", None, false),
    ] {
        let src = tempfile::tempdir().unwrap();
        create_fake_local_state(src.path(), &[("Default", "Person 1")]);
        std::fs::create_dir(src.path().join("Default")).unwrap();
        if let Some(p) = prefs {
            std::fs::write(src.path().join("Default/Preferences"), p).unwrap();
        }
        let temp =
            CopiedProfile(copy_chrome_profile(src.path(), "Default", test_deadline()).unwrap());
        let copied = std::fs::read(temp.0.join("Default/Preferences")).ok();
        match prefs {
            None => assert!(copied.is_none(), "{name}"),
            Some(p) if normalized => {
                let mut want: serde_json::Value = serde_json::from_str(p).unwrap();
                want["profile"]["exit_type"] = "Normal".into();
                let got: serde_json::Value = serde_json::from_slice(&copied.unwrap()).unwrap();
                assert_eq!(got, want, "{name}");
            }
            Some(p) => assert_eq!(copied.unwrap(), p.as_bytes(), "{name}"),
        }
        if let Some(p) = prefs {
            let source = std::fs::read(src.path().join("Default/Preferences")).unwrap();
            assert_eq!(source, p.as_bytes(), "{name}");
        }
    }
}

#[test]
fn test_copy_chrome_profile_missing_source() {
    let src = tempfile::tempdir().unwrap();

    let result = copy_chrome_profile(src.path(), "Nonexistent", test_deadline());
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("Profile directory not found"));
}

#[test]
fn test_copy_chrome_profile_missing_local_state() {
    let src = tempfile::tempdir().unwrap();
    let profile_path = src.path().join("Default");
    std::fs::create_dir_all(&profile_path).unwrap();
    std::fs::write(profile_path.join("Cookies"), "data").unwrap();

    let temp_path = copy_chrome_profile(src.path(), "Default", test_deadline()).unwrap();
    let temp = CopiedProfile(temp_path);

    assert!(!temp.0.join("Local State").exists());
    assert!(temp.0.join("Default/Cookies").is_file());
}

/// A profile copy keeps what reusing a login needs and leaves the heavy,
/// non-auth directories and the session files behind (#2637).
///
/// Sign-in state is not only in `Cookies`: sites that keep their session in
/// `Local Storage` or `IndexedDB` (Firebase Auth and several SPAs) stay
/// signed in only if those directories come along.
#[test]
fn test_copy_chrome_profile_keeps_auth_and_skips_heavy_entries() {
    let src = tempfile::tempdir().unwrap();
    create_fake_local_state(src.path(), &[("Default", "Person 1")]);
    let profile = src.path().join("Default");
    std::fs::create_dir_all(&profile).unwrap();
    for file in ["Cookies", "Preferences", "Login Data", "Web Data"] {
        std::fs::write(profile.join(file), "auth").unwrap();
    }
    std::fs::create_dir_all(profile.join("Network")).unwrap();
    std::fs::write(profile.join("Network/Cookies"), "auth").unwrap();
    std::fs::create_dir_all(profile.join("Local Storage/leveldb")).unwrap();
    std::fs::write(profile.join("Local Storage/leveldb/000003.log"), "auth").unwrap();
    // IndexedDB holds auth state for some sites, so it must survive.
    std::fs::create_dir_all(profile.join("IndexedDB/https_example.com_0.indexeddb.leveldb"))
        .unwrap();
    std::fs::write(
        profile.join("IndexedDB/https_example.com_0.indexeddb.leveldb/000005.ldb"),
        "auth",
    )
    .unwrap();
    let heavy_dirs = [
        "Extensions",
        "Extension State",
        "Sessions",
        "Cache",
        "Code Cache",
        "Service Worker",
    ];
    for dir in heavy_dirs {
        std::fs::create_dir_all(profile.join(dir)).unwrap();
        std::fs::write(profile.join(dir).join("bulk"), "heavy").unwrap();
    }
    for file in ["History", "Favicons", "Current Session", "Last Tabs"] {
        std::fs::write(profile.join(file), "heavy").unwrap();
    }

    let temp = CopiedProfile(copy_chrome_profile(src.path(), "Default", test_deadline()).unwrap());
    assert_eq!(
        std::fs::read(temp.0.join("Local State")).unwrap(),
        std::fs::read(src.path().join("Local State")).unwrap()
    );
    let copied = temp.0.join("Default");

    for file in [
        "Cookies",
        "Preferences",
        "Login Data",
        "Web Data",
        "Network/Cookies",
        "Local Storage/leveldb/000003.log",
        "IndexedDB/https_example.com_0.indexeddb.leveldb/000005.ldb",
    ] {
        assert_eq!(std::fs::read(copied.join(file)).unwrap(), b"auth", "{file}");
    }
    for dir in heavy_dirs {
        assert!(!copied.join(dir).exists(), "{dir} must not be copied");
    }
    for file in ["History", "Favicons", "Current Session", "Last Tabs"] {
        assert!(!copied.join(file).exists(), "{file} must not be copied");
    }
}

/// A symlink inside a profile can point anywhere, so the copy skips it
/// instead of following it out of the profile or into a loop.
#[cfg(unix)]
#[test]
fn test_copy_dir_recursive_skips_symlinks() {
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), "secret").unwrap();
    std::fs::create_dir_all(src.path().join("keep")).unwrap();
    std::fs::write(src.path().join("keep/data"), "keep-data").unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("secret"),
        src.path().join("linked-file"),
    )
    .unwrap();
    std::os::unix::fs::symlink(outside.path(), src.path().join("linked-dir")).unwrap();
    std::os::unix::fs::symlink(src.path(), src.path().join("loop")).unwrap();

    copy_dir_recursive(src.path(), dst.path(), test_deadline()).unwrap();

    assert!(dst.path().join("keep/data").is_file());
    for link in ["linked-file", "linked-dir", "loop"] {
        assert!(
            std::fs::symlink_metadata(dst.path().join(link)).is_err(),
            "{link} must not be copied"
        );
    }
}

#[cfg(unix)]
#[test]
fn prepare_profile_preferences_sets_network_prediction_never_and_preserves_keys() {
    let root = tempfile::tempdir().unwrap();
    prepare_profile_preferences(root.path(), &[]);
    let fresh: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.path().join("Default/Preferences")).unwrap())
            .unwrap();
    assert_eq!(fresh["net"]["network_prediction_options"], 2);
    assert_eq!(
        fresh["webrtc"]["ip_handling_policy"],
        "disable_non_proxied_udp"
    );

    let custom_dir = root.path().join("Profile 1");
    std::fs::create_dir_all(&custom_dir).unwrap();
    std::fs::write(
        custom_dir.join("Preferences"),
        r#"{"browser":{"existing":true},"net":{"other":1}}"#,
    )
    .unwrap();
    prepare_profile_preferences(root.path(), &["--profile-directory=Profile 1".to_string()]);
    let merged: serde_json::Value =
        serde_json::from_slice(&std::fs::read(custom_dir.join("Preferences")).unwrap()).unwrap();
    assert_eq!(merged["browser"]["existing"], true);
    assert_eq!(merged["net"]["other"], 1);
    assert_eq!(merged["net"]["network_prediction_options"], 2);

    // Path-traversal arguments fall back to Default instead of escaping.
    let traversal = tempfile::tempdir().unwrap();
    prepare_profile_preferences(
        traversal.path(),
        &["--profile-directory=../escape".to_string()],
    );
    assert!(traversal.path().join("Default/Preferences").is_file());

    // Symlinked profile directories (even with a trailing slash in
    // `--profile-directory`) are never followed.
    #[cfg(unix)]
    {
        let sym_root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), sym_root.path().join("Linked")).unwrap();
        prepare_profile_preferences(
            sym_root.path(),
            &["--profile-directory=Linked/".to_string()],
        );
        assert!(!outside.path().join("Preferences").exists());
    }
}

use super::super::*;

fn build_args(options: LaunchOptions) -> Vec<String> {
    build_chrome_args(&LaunchOptions {
        profile: Some("/unused/profile".into()),
        ..options
    })
    .unwrap()
    .args
}

#[test]
fn test_dev_shm_capacity_threshold() {
    let threshold = 256 * 1024 * 1024;
    assert!(dev_shm_is_too_small(threshold - 1));
    assert!(!dev_shm_is_too_small(threshold));
}

#[test]
fn test_existing_disable_dev_shm_arg_is_not_duplicated() {
    assert!(!should_disable_dev_shm(&[
        "--disable-dev-shm-usage".to_string()
    ]));
}

#[test]
fn test_sandbox_switch_preserves_explicit_forms_and_precedes_positionals() {
    for (input, switch) in [
        (vec!["--no-sandbox"], "--no-sandbox"),
        (vec!["-no-sandbox"], "-no-sandbox"),
        (vec!["--no-sandbox=1"], "--no-sandbox=1"),
        (vec!["--", "--no-sandbox"], "--no-sandbox"),
    ] {
        let options = LaunchOptions {
            profile: Some("/unused/profile".into()),
            args: input.iter().map(|arg| (*arg).into()).collect(),
            ..Default::default()
        };
        let result = build_chrome_args_in(&options, true).unwrap();
        let switches = result.args.split(|arg| arg == "--").next().unwrap();
        let sandbox_switches: Vec<_> = switches
            .iter()
            .filter(|arg| arg.trim_start_matches('-').starts_with("no-sandbox"))
            .map(String::as_str)
            .collect();
        assert_eq!(sandbox_switches, [switch], "{input:?}");
        if input[0] == "--" {
            assert_eq!(
                result.args.get(switches.len() + 1).map(String::as_str),
                Some(input[1])
            );
        }
        assert!(sandboxed_chrome(Path::new("/chrome"), &result.args).is_none());
    }
}

#[test]
fn test_sandboxed_chrome_skips_no_sandbox_launches() {
    let chrome = Path::new("/opt/chrome/chrome");
    let sandboxed = vec!["--headless=new".to_string()];
    assert_eq!(sandboxed_chrome(chrome, &sandboxed), Some(chrome));
    let unsandboxed = vec!["--headless=new".to_string(), "--no-sandbox".to_string()];
    assert_eq!(sandboxed_chrome(chrome, &unsandboxed), None);
}

#[test]
fn test_build_args_proxy_and_bypass() {
    for (proxy, expected) in [
        ("///", "--proxy-server=///"),
        ("", "--proxy-server="),
        ("direct://", "--proxy-server=direct://"),
        (
            "http://proxy.example:8080,direct://",
            "--proxy-server=http://proxy.example:8080,direct://",
        ),
        (
            "http://proxy.example:8080/",
            "--proxy-server=http://proxy.example:8080",
        ),
    ] {
        let opts = LaunchOptions {
            proxy: Some(proxy.to_string()),
            proxy_bypass: Some("localhost,*.example.com".to_string()),
            ..Default::default()
        };
        let args = build_args(opts);
        assert!(args.iter().any(|arg| arg == expected));
        assert!(args
            .iter()
            .any(|arg| arg == "--proxy-bypass-list=localhost,*.example.com"));
    }
}

#[test]
fn test_build_args_effective_headless_mode() {
    for (headless, extensions, effective) in [
        (true, None, true),
        (false, None, false),
        (true, Some(vec!["/tmp/ext".into()]), false),
        (true, Some(Vec::new()), true),
    ] {
        let with_extension = extensions.as_ref().is_some_and(|list| !list.is_empty());
        let options = LaunchOptions {
            headless,
            extensions,
            ..Default::default()
        };
        #[cfg(target_os = "linux")]
        assert_eq!(xvfb_applicable(&options), !effective);
        let args = build_args(options);
        for flag in [
            "--headless=new",
            "--mute-audio",
            "--hide-scrollbars",
            "--enable-unsafe-swiftshader",
            "--window-size=1280,720",
        ] {
            assert_eq!(
                args.iter().any(|arg| arg == flag),
                effective,
                "{flag}, headless={headless}, with_extension={with_extension}"
            );
        }
        assert_eq!(
            args.iter().any(|arg| arg == "--load-extension=/tmp/ext"),
            with_extension
        );
        assert!(args.iter().any(|arg| arg == "--disable-smooth-scrolling"));
    }
}

#[test]
fn test_build_args_profile_no_temp_dir() {
    let opts = LaunchOptions {
        profile: Some("/tmp/my-profile".to_string()),
        ..Default::default()
    };
    let result = build_chrome_args(&opts).unwrap();
    assert!(result.temp_user_data_dir.is_none());
    assert!(result
        .args
        .iter()
        .any(|a| a == "--user-data-dir=/tmp/my-profile"));
}

#[test]
fn test_build_args_window_size_override() {
    for arg in ["--window-size=1920,1080", "--start-maximized"] {
        let args = build_args(LaunchOptions {
            headless: true,
            args: vec![arg.into()],
            ..Default::default()
        });
        assert!(args.iter().any(|a| a == arg));
        assert!(!args.iter().any(|a| a == "--window-size=1280,720"));
    }
}

#[test]
fn test_build_args_hide_scrollbars_false_suppresses_default_hide_scrollbars() {
    let opts = LaunchOptions {
        headless: true,
        hide_scrollbars: false,
        ..Default::default()
    };
    let args = build_args(opts);
    assert!(
        !args.iter().any(|a| a == "--hide-scrollbars"),
        "--hide-scrollbars false should suppress agent-browser's default hide switch"
    );
}

#[test]
fn test_build_args_disables_translate() {
    let opts = LaunchOptions::default();
    let args = build_args(opts);
    assert!(args
        .iter()
        .any(|a| a.contains("--disable-features") && a.contains("Translate")));
}

#[test]
fn test_build_args_webgpu_default_off() {
    let opts = LaunchOptions::default();
    let args = build_args(opts);
    assert!(!args.iter().any(|a| a == "--enable-unsafe-webgpu"));
    assert!(!args.iter().any(|a| a.contains("Vulkan")));
    assert!(!args.iter().any(|a| a.starts_with("--use-webgpu-adapter")));
}

#[test]
fn test_build_args_confines_only_restricted_sessions() {
    let permissive = "--webrtc-ip-handling-policy=default";
    let safe = "--webrtc-ip-handling-policy=disable_non_proxied_udp";
    let conflicting = [
        permissive,
        "-webrtc-ip-handling-policy=default",
        "--webrtc-ip-handling-policy",
    ];
    for (restrict_webrtc, input, expected, confined) in [
        (false, vec![], vec![], false),
        (false, conflicting.to_vec(), conflicting.to_vec(), false),
        (false, vec![safe], vec![safe], true),
        (true, conflicting.to_vec(), vec![safe], true),
        (true, vec!["--", "about:blank"], vec![safe], true),
    ] {
        let args = build_args(LaunchOptions {
            restrict_webrtc,
            args: input.iter().map(|arg| (*arg).into()).collect(),
            ..Default::default()
        });
        let policies: Vec<_> = args
            .iter()
            .filter(|arg| {
                arg.trim_start_matches('-')
                    .starts_with("webrtc-ip-handling-policy")
            })
            .map(String::as_str)
            .collect();
        assert_eq!(
            policies, expected,
            "{input:?}, restrict_webrtc={restrict_webrtc}"
        );
        assert_eq!(has_confined_webrtc(&args), confined, "{args:?}");
    }
}

#[test]
fn test_webrtc_confinement_requires_unambiguous_launch_evidence() {
    let safe = "--webrtc-ip-handling-policy=disable_non_proxied_udp";
    for args in [
        vec![],
        vec!["--disable-background-networking"],
        vec!["--force-webrtc-ip-handling-policy=disable_non_proxied_udp"],
        vec!["--webrtc-ip-handling-policy=default"],
        vec!["-webrtc-ip-handling-policy"],
        vec![safe, "-webrtc-ip-handling-policy=default"],
        vec!["-webrtc-ip-handling-policy=default", safe],
        vec!["--", safe],
    ] {
        let args: Vec<String> = args.into_iter().map(str::to_string).collect();
        assert!(!has_confined_webrtc(&args), "{args:?}");
    }
    assert!(has_confined_webrtc(&[safe.to_string()]));
    assert!(has_confined_webrtc(&[
        "-webrtc-ip-handling-policy=disable_non_proxied_udp".to_string()
    ]));
}

#[test]
fn test_build_args_webgpu_includes_webgpu_flags() {
    let opts = LaunchOptions {
        webgpu: true,
        ..Default::default()
    };
    let args = build_args(opts);
    assert!(args.iter().any(|a| a == "--enable-unsafe-webgpu"));
    if cfg!(target_os = "linux") {
        let features: Vec<&str> = args
            .iter()
            .find_map(|arg| arg.strip_prefix("--enable-features="))
            .unwrap()
            .split(',')
            .collect();
        assert!(features.contains(&"NetworkService"));
        assert!(features.contains(&"NetworkServiceInProcess"));
        assert!(features.contains(&"Vulkan"));
        assert!(args.iter().any(|a| a == "--use-angle=vulkan"));
        assert!(args.iter().any(|a| a == "--use-vulkan=swiftshader"));
        assert!(args.iter().any(|a| a == "--use-webgpu-adapter=swiftshader"));
        assert!(args.iter().any(|a| a == "--disable-vulkan-surface"));
    } else {
        assert!(!args.iter().any(|a| a.starts_with("--use-webgpu-adapter")));
    }
}

#[test]
fn test_build_args_merges_user_enable_features() {
    let opts = LaunchOptions {
        webgpu: true,
        args: vec![
            "--enable-features=Foo,Bar".to_string(),
            "--some-other-flag".to_string(),
            // Duplicate of a preset feature must not repeat.
            "--enable-features=NetworkService".to_string(),
        ],
        ..Default::default()
    };
    let args = build_args(opts);
    let flags: Vec<&String> = args
        .iter()
        .filter(|a| a.starts_with("--enable-features="))
        .collect();
    assert_eq!(flags.len(), 1, "user features must merge, not clobber");
    let features: Vec<&str> = flags[0]
        .strip_prefix("--enable-features=")
        .unwrap()
        .split(',')
        .collect();
    assert!(features.contains(&"NetworkService"));
    assert!(features.contains(&"Foo"));
    assert!(features.contains(&"Bar"));
    if cfg!(target_os = "linux") {
        assert!(
            features.contains(&"Vulkan"),
            "user --enable-features must not drop the WebGPU preset's Vulkan"
        );
    }
    assert_eq!(
        features.iter().filter(|f| **f == "NetworkService").count(),
        1
    );
    assert!(args.iter().any(|a| a == "--some-other-flag"));
}

#[test]
fn test_build_args_enables_webmcp_by_default() {
    let args = build_args(LaunchOptions::default());
    let features = args
        .iter()
        .find(|arg| arg.starts_with("--enable-features="))
        .unwrap();
    let features: Vec<&str> = features["--enable-features=".len()..].split(',').collect();
    for feature in ["WebMCP", "WebMCPTesting", "DevToolsWebMCPSupport"] {
        assert!(features.contains(&feature), "{features:?}");
    }
}

#[test]
fn test_build_args_webmcp_opt_out() {
    let args = build_args(LaunchOptions {
        webmcp: false,
        ..Default::default()
    });
    let features = args
        .iter()
        .find(|arg| arg.starts_with("--enable-features="))
        .unwrap();
    assert!(!features.contains("WebMCP"), "{features}");
}

#[test]
fn test_build_args_ignore_https_errors_includes_flag() {
    let opts = LaunchOptions {
        ignore_https_errors: true,
        ..Default::default()
    };
    let args = build_args(opts);
    assert!(args.iter().any(|a| a == "--ignore-certificate-errors"));
}

#[test]
fn test_build_args_ignore_https_errors_default_no_flag() {
    let opts = LaunchOptions::default();
    let args = build_args(opts);
    assert!(!args.iter().any(|a| a == "--ignore-certificate-errors"));
}

#[test]
fn test_build_args_smooth_scrolling_opt_in_omits_flag() {
    let opts = LaunchOptions {
        smooth_scrolling: true,
        ..Default::default()
    };
    let args = build_args(opts);
    assert!(!args.iter().any(|a| a == "--disable-smooth-scrolling"));
}

#[test]
fn test_build_args_use_real_keychain_true() {
    let opts = LaunchOptions {
        use_real_keychain: true,
        ..Default::default()
    };
    let args = build_args(opts);
    assert!(
        !args.iter().any(|a| a == "--password-store=basic"),
        "should NOT have --password-store=basic when use_real_keychain is true"
    );
    assert!(
        !args.iter().any(|a| a == "--use-mock-keychain"),
        "should NOT have --use-mock-keychain when use_real_keychain is true"
    );
}

#[test]
fn test_build_args_use_real_keychain_false_default() {
    let opts = LaunchOptions::default();
    let args = build_args(opts);
    assert!(
        args.iter().any(|a| a == "--password-store=basic"),
        "should have --password-store=basic by default"
    );
    assert!(
        args.iter().any(|a| a == "--use-mock-keychain"),
        "should have --use-mock-keychain by default"
    );
}

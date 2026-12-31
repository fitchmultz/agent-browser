use crate::flags::Flags;

mod capture;
mod grammar;
mod inspection;
mod interaction;
mod navigation;
mod network;
mod site_data;
mod waiting;
mod workflows;

fn default_flags() -> Flags {
    Flags {
        session: "test".to_string(),
        session_source: "--session",
        json: false,
        headed: false,
        debug: false,
        headers: None,
        executable_path: None,
        extensions: Vec::new(),
        init_scripts: Vec::new(),
        enable: Vec::new(),
        cdp: None,
        cdp_headers: None,
        capabilities: None,
        profile: None,
        state: None,
        proxy: None,
        proxy_bypass: None,
        args: None,
        user_agent: None,
        provider: None,
        ignore_https_errors: false,
        ca_cert: None,
        clear_ca_cert: false,
        use_system_ca: false,
        allow_file_access: false,
        hide_scrollbars: true,
        webgpu: false,
        smooth_scrolling: false,
        no_webmcp: false,
        no_xvfb: false,
        no_xvfb_set: false,
        device: None,
        auto_connect: false,
        pin_tab: false,
        session_name: None,
        restore: None,
        restore_save: None,
        restore_check_url: None,
        restore_check_text: None,
        restore_check_fn: None,
        namespace: None,
        restore_uses_session: false,
        cli_executable_path: false,
        cli_extensions: false,
        cli_profile: false,
        cli_state: false,
        cli_proxy: false,
        cli_ca_cert: false,
        cli_use_system_ca: false,
        cli_allow_file_access: false,
        cli_hide_scrollbars: false,
        cli_annotate: false,
        cli_download_path: false,
        cli_headed: false,
        cli_webgpu: false,
        cli_smooth_scrolling: false,
        cli_no_webmcp: false,
        cli_auto_connect: false,
        cli_cdp: false,
        cli_cdp_headers: false,
        cli_capabilities: false,
        default_cdp: None,
        default_provider: None,
        cli_provider: false,
        no_auto_connect: false,
        cli_pin_tab: false,
        cli_input_mode: false,
        annotate: false,
        color_scheme: None,
        download_path: None,
        content_boundaries: false,
        max_output: None,
        max_sessions: None,
        allowed_domains: None,
        capture: None,
        flow_auto: None,
        action_policy: None,
        confirm_actions: None,
        confirm_interactive: false,
        engine: None,
        screenshot_dir: None,
        screenshot_quality: None,
        screenshot_format: None,
        idle_timeout: None,
        default_timeout: None,
        background: None,
        no_auto_dialog: false,
        relaunch: false,
        model: None,
        plugins: Vec::new(),
        verbose: false,
        quiet: false,
        input_mode: "instant".to_string(),
        observe: false,
    }
}

fn args(s: &str) -> Vec<String> {
    s.split_whitespace().map(String::from).collect()
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| part.to_string()).collect()
}

fn flags_with_default_timeout(ms: u64) -> Flags {
    let mut f = default_flags();
    f.default_timeout = Some(ms);
    f
}

fn cwd_path(rel: &str) -> String {
    std::env::current_dir()
        .unwrap()
        .join(rel)
        .to_string_lossy()
        .into_owned()
}

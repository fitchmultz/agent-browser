//! Browser provider connections for remote sessions.
//!
//! Supports AgentCore, Browserbase, Browserless, Browser Use, and Kernel providers,
//! plus `browser.provider` plugins. Each returns an endpoint that speaks CDP,
//! WebDriver BiDi, or WebDriver.

use crate::session_settings::Running;
use serde_json::{json, Value};
use std::env;
use std::time::Duration;

const BROWSER_USE_API_BASE: &str = "https://api.browser-use.com/api/v4";
const BROWSER_USE_CREATE_DEADLINE: Duration = Duration::from_secs(10);
const BROWSER_USE_STOP_DEADLINE: Duration = Duration::from_secs(4);

/// Whether a provider name is one of the built-in CDP providers, which take
/// precedence over a plugin with the same name.
pub fn is_builtin_provider(provider_name: &str) -> bool {
    matches!(
        provider_name.to_lowercase().as_str(),
        "browserbase" | "browserless" | "browser-use" | "browseruse" | "kernel" | "agentcore"
    )
}

/// Provider session info for cleanup on failure.
#[derive(Debug, Clone)]
pub struct ProviderSession {
    pub provider: String,
    pub session_id: String,
}

#[derive(Debug)]
pub struct ProviderConnection {
    pub ws_url: String,
    pub session: Option<ProviderSession>,
    /// If true, the WebSocket IS the page session (no Target.* commands).
    pub direct_page: bool,
    /// Connect headers the provider needs on its endpoint.
    pub headers: Option<Vec<(String, String)>>,
    /// Protocol capabilities the provider negotiated for its endpoint.
    pub capabilities: Option<Value>,
    pub metadata: Option<Value>,
}

fn provider_http_client(trust: &crate::tls::TrustOptions) -> Result<reqwest::Client, String> {
    crate::tls::apply_to_reqwest(reqwest::Client::builder(), trust)?
        .build()
        .map_err(|e| format!("Failed to initialize provider HTTP client: {}", e))
}

/// Connects to the specified browser provider and returns a CDP WebSocket URL
/// along with session info for cleanup on failure.
pub async fn connect_provider(provider_name: &str) -> Result<ProviderConnection, String> {
    let plugins = crate::plugins::plugins_from_env();
    connect_provider_with_plugins(provider_name, &plugins, &Running::from_env()).await
}

/// Connects to a built-in provider or a plugin provider from the supplied
/// registry. Callers that already loaded config must use this helper so policy
/// checks and provider execution consult the same plugin list.
pub async fn connect_provider_with_plugins(
    provider_name: &str,
    plugins: &[crate::plugins::PluginConfig],
    settings: &Running,
) -> Result<ProviderConnection, String> {
    connect_provider_with_plugins_and_trust(
        provider_name,
        plugins,
        settings,
        &crate::tls::process_options(),
    )
    .await
}

/// Connects to a built-in provider or plugin provider using explicit TLS trust options.
pub async fn connect_provider_with_plugins_and_trust(
    provider_name: &str,
    plugins: &[crate::plugins::PluginConfig],
    settings: &Running,
    trust: &crate::tls::TrustOptions,
) -> Result<ProviderConnection, String> {
    connect_provider_with_plugins_options_and_trust(provider_name, plugins, settings, None, trust)
        .await
}

/// Connects to a built-in provider or plugin provider with launch options
/// supplied by the command that requested the provider. Built-in providers keep
/// their existing environment-based behavior; plugin providers receive these
/// options in the stdio protocol request.
pub async fn connect_provider_with_plugins_and_options(
    provider_name: &str,
    plugins: &[crate::plugins::PluginConfig],
    settings: &Running,
    launch_options: Option<Value>,
) -> Result<ProviderConnection, String> {
    connect_provider_with_plugins_options_and_trust(
        provider_name,
        plugins,
        settings,
        launch_options,
        &crate::tls::process_options(),
    )
    .await
}

async fn connect_provider_with_plugins_options_and_trust(
    provider_name: &str,
    plugins: &[crate::plugins::PluginConfig],
    settings: &Running,
    launch_options: Option<Value>,
    trust: &crate::tls::TrustOptions,
) -> Result<ProviderConnection, String> {
    match provider_name.to_lowercase().as_str() {
        "browserbase" => {
            let (url, session) = connect_browserbase(trust).await?;
            Ok(ProviderConnection {
                ws_url: url,
                session,
                direct_page: false,
                headers: None,
                capabilities: None,
                metadata: None,
            })
        }
        "browserless" => {
            let (url, session) = connect_browserless(trust).await?;
            Ok(ProviderConnection {
                ws_url: url,
                session,
                direct_page: false,
                headers: None,
                capabilities: None,
                metadata: None,
            })
        }
        "browser-use" | "browseruse" => {
            let (url, session) = connect_browser_use(trust).await?;
            Ok(ProviderConnection {
                ws_url: url,
                session,
                direct_page: false,
                headers: None,
                capabilities: None,
                metadata: None,
            })
        }
        "kernel" => {
            let (url, session) = connect_kernel(trust).await?;
            Ok(ProviderConnection {
                ws_url: url,
                session,
                direct_page: false,
                headers: None,
                capabilities: None,
                metadata: None,
            })
        }
        "agentcore" => {
            let (url, session) = connect_agentcore(trust).await?;
            Ok(ProviderConnection {
                ws_url: url,
                session,
                direct_page: false,
                headers: None,
                capabilities: None,
                metadata: None,
            })
        }
        _ => {
            connect_plugin_provider_with_plugins_and_options(
                provider_name,
                plugins,
                settings,
                launch_options,
            )
            .await
        }
    }
}

/// Close a provider session with the plugin registry that created it.
pub async fn close_provider_session_with_plugins(
    session: &ProviderSession,
    plugins: &[crate::plugins::PluginConfig],
) -> Result<(), String> {
    close_provider_session_with_plugins_and_trust(session, plugins, &crate::tls::process_options())
        .await
}

/// Close a provider session with the plugin registry and TLS trust options that created it.
pub async fn close_provider_session_with_plugins_and_trust(
    session: &ProviderSession,
    plugins: &[crate::plugins::PluginConfig],
    trust: &crate::tls::TrustOptions,
) -> Result<(), String> {
    if let Some(plugin_name) = session.provider.strip_prefix("plugin:") {
        if let Ok(cleanup) = serde_json::from_str::<Value>(&session.session_id) {
            let _ =
                crate::plugins::close_browser_provider_with_plugins(plugin_name, plugins, cleanup)
                    .await;
        }
        return Ok(());
    }

    if session.provider == "browser-use" {
        return stop_browser_use_session_at_with_tls(
            BROWSER_USE_API_BASE,
            &session.session_id,
            BROWSER_USE_STOP_DEADLINE,
            trust,
        )
        .await;
    }

    if session.provider == "agentcore" {
        let _ = close_agentcore_session(&session.session_id, trust).await;
        return Ok(());
    }

    match session.provider.as_str() {
        "browserbase" => {
            if let (Ok(api_key), Ok(client)) =
                (env::var("BROWSERBASE_API_KEY"), provider_http_client(trust))
            {
                let _ = client
                    .post(format!(
                        "https://api.browserbase.com/v1/sessions/{}",
                        session.session_id
                    ))
                    .header("Content-Type", "application/json")
                    .header("X-BB-API-Key", &api_key)
                    .json(&serde_json::json!({ "status": "REQUEST_RELEASE" }))
                    .send()
                    .await;
            }
        }
        "browserless" => {
            // session_id holds the stop URL for browserless
            if let Ok(client) = provider_http_client(trust) {
                let _ = client.delete(&session.session_id).send().await;
            }
        }
        "kernel" => {
            if let Ok(api_key) = env::var("KERNEL_API_KEY") {
                let client = provider_http_client(trust)?;
                let endpoint = env::var("KERNEL_ENDPOINT")
                    .unwrap_or_else(|_| "https://api.onkernel.com".to_string());
                client
                    .delete(format!(
                        "{}/browsers/{}",
                        endpoint.trim_end_matches('/'),
                        session.session_id
                    ))
                    .header("Authorization", format!("Bearer {}", api_key))
                    .send()
                    .await
                    .map_err(|e| format!("Kernel cleanup request failed: {}", e))?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub async fn connect_plugin_provider_with_plugins_and_options(
    provider_name: &str,
    plugins: &[crate::plugins::PluginConfig],
    settings: &Running,
    launch_options: Option<Value>,
) -> Result<ProviderConnection, String> {
    if crate::plugins::find_plugin(plugins, provider_name).is_none() {
        return Err(format!(
            "unknown_provider: Unknown provider '{}'. Supported: browserbase, browserless, browser-use, kernel, agentcore, or a configured plugin with browser.provider",
            provider_name
        ));
    }

    let mut plugin_launch_options = serde_json::Map::new();
    plugin_launch_options.insert(
        "headed".to_string(),
        json!(settings.plugin_provider_headed()),
    );
    plugin_launch_options.insert(
        "engine".to_string(),
        json!(settings.engine().unwrap_or_else(|| "chrome".to_string())),
    );
    plugin_launch_options.insert("userAgent".to_string(), json!(settings.user_agent()));
    plugin_launch_options.insert("colorScheme".to_string(), json!(settings.color_scheme()));

    if let Some(Value::Object(command_options)) = launch_options {
        for (key, value) in command_options {
            plugin_launch_options.insert(key, value);
        }
    }

    let request = json!({
        "provider": provider_name,
        "session": env::var("AGENT_BROWSER_SESSION").unwrap_or_else(|_| "default".to_string()),
        "launchOptions": Value::Object(plugin_launch_options),
    });
    let browser =
        crate::plugins::connect_browser_provider_with_plugins(provider_name, plugins, request)
            .await?;
    let session = browser.cleanup.as_ref().map(|cleanup| ProviderSession {
        provider: format!("plugin:{}", provider_name),
        session_id: serde_json::to_string(cleanup).unwrap_or_else(|_| "{}".to_string()),
    });
    let headers: Option<Vec<(String, String)>> =
        browser.headers.map(|headers| headers.into_iter().collect());
    Ok(ProviderConnection {
        ws_url: browser.endpoint,
        session,
        direct_page: browser.direct_page,
        headers,
        capabilities: browser.capabilities,
        metadata: browser.metadata,
    })
}

async fn connect_browserbase(
    trust: &crate::tls::TrustOptions,
) -> Result<(String, Option<ProviderSession>), String> {
    let api_key = env::var("BROWSERBASE_API_KEY")
        .map_err(|_| "BROWSERBASE_API_KEY environment variable is not set")?;

    let client = provider_http_client(trust)?;
    let response = client
        .post("https://api.browserbase.com/v1/sessions")
        .header("content-type", "application/json")
        .header("x-bb-api-key", &api_key)
        .body("{}")
        .send()
        .await
        .map_err(|e| format!("Browserbase request failed: {}", e))?;

    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| format!("Failed to read Browserbase response: {}", e))?;

    if !status.is_success() {
        return Err(format!(
            "Browserbase API error ({}): {}",
            status.as_u16(),
            body
        ));
    }

    let json: Value =
        serde_json::from_str(&body).map_err(|e| format!("Invalid Browserbase response: {}", e))?;

    let session_id = json
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let ws_url = json
        .get("connectUrl")
        .and_then(|v| v.as_str())
        .map(String::from)
        .ok_or_else(|| "Browserbase response missing connectUrl".to_string())?;

    Ok((
        ws_url,
        Some(ProviderSession {
            provider: "browserbase".to_string(),
            session_id,
        }),
    ))
}

async fn connect_browserless(
    trust: &crate::tls::TrustOptions,
) -> Result<(String, Option<ProviderSession>), String> {
    let api_key = env::var("BROWSERLESS_API_KEY")
        .map_err(|_| "BROWSERLESS_API_KEY environment variable is not set")?;

    let api_url = env::var("BROWSERLESS_API_URL")
        .unwrap_or_else(|_| "https://production-sfo.browserless.io".to_string());
    let browser_type =
        env::var("BROWSERLESS_BROWSER_TYPE").unwrap_or_else(|_| "chromium".to_string());

    let supported = ["chromium", "chrome"];
    if !supported.contains(&browser_type.as_str()) {
        return Err(format!(
            "BROWSERLESS_BROWSER_TYPE \"{}\" is not supported. Only {} are allowed.",
            browser_type,
            supported.join(", ")
        ));
    }

    let ttl: u64 = env::var("BROWSERLESS_TTL")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300000);
    let stealth = env::var("BROWSERLESS_STEALTH")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(true);

    let url = format!("{}/session", api_url.trim_end_matches('/'));

    let client = provider_http_client(trust)?;
    let response = client
        .post(&url)
        .query(&[("token", &api_key)])
        .header("Content-Type", "application/json")
        .json(&json!({
            "ttl": ttl,
            "stealth": stealth,
            "browser": browser_type,
        }))
        .send()
        .await
        .map_err(|e| format!("Browserless request failed: {}", e))?;

    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| format!("Failed to read Browserless response: {}", e))?;

    if !status.is_success() {
        return Err(format!(
            "Browserless API error ({}): {}",
            status.as_u16(),
            body
        ));
    }

    let json: Value =
        serde_json::from_str(&body).map_err(|e| format!("Invalid Browserless response: {}", e))?;

    let connect_url = json
        .get("connect")
        .and_then(|v| v.as_str())
        .map(String::from)
        .ok_or_else(|| "Browserless response missing 'connect' URL".to_string())?;

    let stop_url = json
        .get("stop")
        .and_then(|v| v.as_str())
        .map(String::from)
        .ok_or_else(|| "Browserless response missing 'stop' URL".to_string())?;

    Ok((
        connect_url,
        Some(ProviderSession {
            provider: "browserless".to_string(),
            // Store the stop URL as the session_id for cleanup
            session_id: stop_url,
        }),
    ))
}

async fn connect_browser_use(
    trust: &crate::tls::TrustOptions,
) -> Result<(String, Option<ProviderSession>), String> {
    connect_browser_use_at_with_tls(BROWSER_USE_API_BASE, BROWSER_USE_CREATE_DEADLINE, trust).await
}

fn browser_use_client(trust: &crate::tls::TrustOptions) -> Result<reqwest::Client, String> {
    crate::tls::apply_to_reqwest(
        reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()),
        trust,
    )?
    .build()
    .map_err(|_| "Browser Use HTTP client could not be initialized".to_string())
}

async fn browser_use_response(request: reqwest::RequestBuilder) -> Result<Value, String> {
    fn safe_error(error: reqwest::Error) -> String {
        if error.is_timeout() {
            "request timed out"
        } else if error.is_decode() {
            "invalid response"
        } else {
            "request failed"
        }
        .to_string()
    }
    let response = request.send().await.map_err(safe_error)?;
    if !response.status().is_success() {
        return Err(format!("API error (status {})", response.status().as_u16()));
    }
    response.json().await.map_err(safe_error)
}

#[cfg(test)]
async fn connect_browser_use_at(
    base: &str,
    deadline: Duration,
) -> Result<(String, Option<ProviderSession>), String> {
    connect_browser_use_at_with_tls(base, deadline, &crate::tls::TrustOptions::default()).await
}

async fn connect_browser_use_at_with_tls(
    base: &str,
    deadline: Duration,
    trust: &crate::tls::TrustOptions,
) -> Result<(String, Option<ProviderSession>), String> {
    let key = env::var("BROWSER_USE_API_KEY")
        .map_err(|_| "BROWSER_USE_API_KEY environment variable is not set")?;
    let unknown = |error| {
        format!("Browser Use create {error}; the browser may still have been created; inspect Browser Use Cloud before retrying")
    };
    let response = browser_use_response(
        browser_use_client(trust)?
            .post(format!("{base}/browsers"))
            .header("X-Browser-Use-API-Key", &key)
            .timeout(deadline)
            .json(&browser_use_create_body_from_lookup(|name| {
                env::var(name).ok()
            })),
    )
    .await
    .map_err(unknown)?;
    let id = response["id"]
        .as_str()
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .filter(|id| Some(*id) != uuid::Uuid::parse_str(&key).ok())
        .ok_or_else(|| unknown("response did not contain a valid browser id".to_string()))?;
    Ok((
        response["cdpUrl"].as_str().unwrap_or_default().to_string(),
        Some(ProviderSession {
            provider: "browser-use".to_string(),
            session_id: id.to_string(),
        }),
    ))
}

#[cfg(test)]
async fn stop_browser_use_session_at(
    base: &str,
    session_id: &str,
    deadline: Duration,
) -> Result<(), String> {
    stop_browser_use_session_at_with_tls(
        base,
        session_id,
        deadline,
        &crate::tls::TrustOptions::default(),
    )
    .await
}

async fn stop_browser_use_session_at_with_tls(
    base: &str,
    session_id: &str,
    deadline: Duration,
    trust: &crate::tls::TrustOptions,
) -> Result<(), String> {
    let id = uuid::Uuid::parse_str(session_id)
        .map_err(|_| "Browser Use session id is not a valid UUID")?;
    let key = env::var("BROWSER_USE_API_KEY").map_err(|_| {
        format!("BROWSER_USE_API_KEY is not set; Browser Use browser {id} was not stopped")
    })?;
    if uuid::Uuid::parse_str(&key).ok() == Some(id) {
        return Err("Browser Use session identity matches a credential".to_string());
    }
    let response = browser_use_response(
        browser_use_client(trust)?
            .patch(format!("{base}/browsers/{id}"))
            .header("X-Browser-Use-API-Key", key)
            .timeout(deadline)
            .json(&json!({ "action": "stop" })),
    )
    .await
    .map_err(|error| format!("Browser Use stop {error} for browser {id}"))?;
    if response["id"]
        .as_str()
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        != Some(id)
        || response["status"] != "stopped"
    {
        return Err(format!(
            "Browser Use did not acknowledge browser {id} as stopped"
        ));
    }
    Ok(())
}

fn browser_use_create_body_from_lookup<F>(mut lookup: F) -> Value
where
    F: FnMut(&str) -> Option<String>,
{
    let mut body = serde_json::Map::new();

    if let Some(profile_id) = lookup("BROWSER_USE_PROFILE_ID").filter(|value| !value.is_empty()) {
        body.insert("profileId".to_string(), json!(profile_id));
    }

    if let Some(proxy_country) =
        lookup("BROWSER_USE_PROXY_COUNTRY").filter(|value| !value.is_empty())
    {
        let proxy_country = proxy_country.to_ascii_lowercase();
        body.insert(
            "proxyCountryCode".to_string(),
            if matches!(proxy_country.as_str(), "none" | "direct") {
                Value::Null
            } else {
                json!(proxy_country)
            },
        );
    }

    if let Some(recording) = lookup("BROWSER_USE_ENABLE_RECORDING") {
        body.insert(
            "enableRecording".to_string(),
            json!(!matches!(
                recording.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | ""
            )),
        );
    }

    Value::Object(body)
}

/// Kernel expects `profile` as an object (`{"name": ..., "save_changes": ...}`), not a string.
fn kernel_profile_from_env() -> Option<Value> {
    let name = env::var("KERNEL_PROFILE_NAME")
        .ok()
        .filter(|v| !v.is_empty())?;
    let save_changes = env::var("KERNEL_PROFILE_SAVE_CHANGES")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    Some(json!({ "name": name, "save_changes": save_changes }))
}

async fn connect_kernel(
    trust: &crate::tls::TrustOptions,
) -> Result<(String, Option<ProviderSession>), String> {
    let api_key = env::var("KERNEL_API_KEY").ok();
    let endpoint =
        env::var("KERNEL_ENDPOINT").unwrap_or_else(|_| "https://api.onkernel.com".to_string());

    let url = format!("{}/browsers", endpoint.trim_end_matches('/'));

    let headless = env::var("KERNEL_HEADLESS")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(true);
    let stealth = env::var("KERNEL_STEALTH")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let timeout_seconds = env::var("KERNEL_TIMEOUT_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(300);

    let mut body = json!({
        "headless": headless,
        "stealth": stealth,
        "timeout_seconds": timeout_seconds,
    });

    if let Some(profile) = kernel_profile_from_env() {
        body.as_object_mut()
            .unwrap()
            .insert("profile".to_string(), profile);
    }

    let client = provider_http_client(trust)?;
    let mut request = client.post(&url).header("Content-Type", "application/json");
    if let Some(ref key) = api_key {
        request = request.header("Authorization", format!("Bearer {}", key));
    }
    let response = request
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Kernel request failed: {}", e))?;

    let status = response.status();
    let resp_body = response
        .text()
        .await
        .map_err(|e| format!("Failed to read Kernel response: {}", e))?;

    if !status.is_success() {
        return Err(format!(
            "Kernel API error ({}): {}",
            status.as_u16(),
            resp_body
        ));
    }

    let json: Value =
        serde_json::from_str(&resp_body).map_err(|e| format!("Invalid Kernel response: {}", e))?;

    let session_id = json
        .get("session_id")
        .or_else(|| json.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let ws_url = json
        .get("cdp_ws_url")
        .or_else(|| json.get("connectUrl"))
        .or_else(|| json.get("connect_url"))
        .or_else(|| json.get("cdpUrl"))
        .or_else(|| json.get("cdp_url"))
        .and_then(|v| v.as_str())
        .map(String::from)
        .ok_or_else(|| {
            "Kernel response missing cdp_ws_url, connectUrl, connect_url, cdpUrl, or cdp_url"
                .to_string()
        })?;

    Ok((
        ws_url,
        Some(ProviderSession {
            provider: "kernel".to_string(),
            session_id,
        }),
    ))
}

// ============================================================================
// AgentCore Provider (AWS Bedrock AgentCore Browser)
// ============================================================================

mod agentcore {
    use super::*;

    /// AgentCore-specific session info for Live View URL
    pub struct AgentCoreSessionInfo {
        pub session_id: String,
        pub browser_identifier: String,
        pub region: String,
        pub live_view_url: String,
    }

    thread_local! {
        static AGENTCORE_INFO: std::cell::RefCell<Option<AgentCoreSessionInfo>> = const { std::cell::RefCell::new(None) };
        static AGENTCORE_WS_HEADERS: std::cell::RefCell<Option<Vec<(String, String)>>> = const { std::cell::RefCell::new(None) };
    }

    pub fn set_agentcore_info(info: AgentCoreSessionInfo) {
        AGENTCORE_INFO.with(|cell| *cell.borrow_mut() = Some(info));
    }

    pub fn get_agentcore_info() -> Option<AgentCoreSessionInfo> {
        AGENTCORE_INFO.with(|cell| {
            cell.borrow().as_ref().map(|i| AgentCoreSessionInfo {
                session_id: i.session_id.clone(),
                browser_identifier: i.browser_identifier.clone(),
                region: i.region.clone(),
                live_view_url: i.live_view_url.clone(),
            })
        })
    }

    pub fn set_agentcore_ws_headers(headers: Vec<(String, String)>) {
        AGENTCORE_WS_HEADERS.with(|cell| *cell.borrow_mut() = Some(headers));
    }

    pub fn take_agentcore_ws_headers() -> Option<Vec<(String, String)>> {
        AGENTCORE_WS_HEADERS.with(|cell| cell.borrow_mut().take())
    }

    pub async fn connect(
        trust: &crate::tls::TrustOptions,
    ) -> Result<(String, Option<ProviderSession>), String> {
        let region = env::var("AGENTCORE_REGION")
            .or_else(|_| env::var("AWS_REGION"))
            .or_else(|_| env::var("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|_| "us-east-1".to_string());
        let browser_id =
            env::var("AGENTCORE_BROWSER_ID").unwrap_or_else(|_| "aws.browser.v1".to_string());
        let timeout_secs: u64 = env::var("AGENTCORE_SESSION_TIMEOUT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3600);

        let host = format!("bedrock-agentcore.{}.amazonaws.com", region);
        let path = format!(
            "/browsers/{}/sessions/start",
            urlencoding::encode(&browser_id)
        );
        let url = format!("https://{}{}", host, path);

        // Generate a unique session name
        let session_name = format!("agent-browser-{}", &uuid::Uuid::new_v4().to_string()[..8]);

        let mut body_json = json!({
            "name": session_name,
            "sessionTimeoutSeconds": timeout_secs
        });
        if let Ok(profile_id) = env::var("AGENTCORE_PROFILE_ID") {
            if !profile_id.is_empty() {
                body_json.as_object_mut().unwrap().insert(
                    "profileConfiguration".to_string(),
                    json!({ "profileIdentifier": profile_id }),
                );
            }
        }
        let body = serde_json::to_string(&body_json)
            .map_err(|e| format!("Failed to serialize request body: {}", e))?;

        let signed_headers = sign_request("PUT", &url, &region, Some(&body)).await?;

        let client = super::provider_http_client(trust)?;
        let mut req = client.put(&url).body(body.clone());
        for (key, value) in &signed_headers {
            req = req.header(key.as_str(), value.as_str());
        }

        let response = req
            .send()
            .await
            .map_err(|e| format!("AgentCore request failed: {}", e))?;

        let status = response.status();
        let resp_body = response
            .text()
            .await
            .map_err(|e| format!("Failed to read AgentCore response: {}", e))?;

        if !status.is_success() {
            return Err(format!(
                "AgentCore API error ({}): {}",
                status.as_u16(),
                resp_body
            ));
        }

        let json: Value = serde_json::from_str(&resp_body)
            .map_err(|e| format!("Invalid AgentCore response: {}", e))?;

        let session_id = json
            .get("sessionId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "AgentCore response missing sessionId".to_string())?
            .to_string();

        let browser_identifier = json
            .get("browserIdentifier")
            .and_then(|v| v.as_str())
            .unwrap_or(&browser_id)
            .to_string();

        let live_view_url = format!(
            "https://{}.console.aws.amazon.com/bedrock-agentcore/browser/{}/session/{}#",
            region, browser_identifier, session_id
        );

        set_agentcore_info(AgentCoreSessionInfo {
            session_id: session_id.clone(),
            browser_identifier: browser_identifier.clone(),
            region: region.clone(),
            live_view_url: live_view_url.clone(),
        });

        eprintln!("Session: {}", session_id);
        eprintln!("Live View: {}", live_view_url);

        let ws_path = format!(
            "/browser-streams/{}/sessions/{}/automation",
            browser_identifier, session_id
        );
        let ws_url = format!("wss://{}{}", host, ws_path);

        let ws_headers = sign_request(
            "GET",
            &format!("https://{}{}", host, ws_path),
            &region,
            None,
        )
        .await?;
        set_agentcore_ws_headers(ws_headers);

        Ok((
            ws_url,
            Some(ProviderSession {
                provider: "agentcore".to_string(),
                session_id,
            }),
        ))
    }

    /// Get AWS credentials from environment variables or AWS CLI
    fn get_aws_credentials() -> Result<(String, String, Option<String>), String> {
        // First try environment variables
        if let (Ok(access_key), Ok(secret_key)) = (
            env::var("AWS_ACCESS_KEY_ID"),
            env::var("AWS_SECRET_ACCESS_KEY"),
        ) {
            return Ok((access_key, secret_key, env::var("AWS_SESSION_TOKEN").ok()));
        }

        // Fall back to AWS CLI
        let mut cmd = std::process::Command::new("aws");
        cmd.args(["configure", "export-credentials", "--format", "env"]);

        // Honor AWS_PROFILE
        if let Ok(profile) = env::var("AWS_PROFILE") {
            cmd.args(["--profile", &profile]);
        }

        let output = cmd.output()
            .map_err(|e| format!("Failed to run aws CLI: {}. Install AWS CLI or set AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY", e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "AWS CLI failed: {}. Run 'aws sso login' or set credentials",
                stderr.trim()
            ));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut access_key = None;
        let mut secret_key = None;
        let mut session_token = None;

        for line in stdout.lines() {
            if let Some(val) = line.strip_prefix("export AWS_ACCESS_KEY_ID=") {
                access_key = Some(val.to_string());
            } else if let Some(val) = line.strip_prefix("export AWS_SECRET_ACCESS_KEY=") {
                secret_key = Some(val.to_string());
            } else if let Some(val) = line.strip_prefix("export AWS_SESSION_TOKEN=") {
                session_token = Some(val.to_string());
            }
        }

        match (access_key, secret_key) {
            (Some(ak), Some(sk)) => Ok((ak, sk, session_token)),
            _ => Err("Failed to parse credentials from AWS CLI output".to_string()),
        }
    }

    async fn sign_request(
        method: &str,
        url: &str,
        region: &str,
        body: Option<&str>,
    ) -> Result<Vec<(String, String)>, String> {
        use hmac::{Hmac, Mac};
        use sha2::{Digest, Sha256};

        // Get credentials from environment or AWS CLI
        let (access_key, secret_key, session_token) = get_aws_credentials()?;

        let parsed_url = url::Url::parse(url).map_err(|e| format!("Invalid URL: {}", e))?;
        let host = parsed_url.host_str().unwrap_or("");

        // Get current time
        let now = chrono::Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();

        // Create canonical request
        let payload_hash = if let Some(b) = body {
            let mut hasher = Sha256::new();
            hasher.update(b.as_bytes());
            hex::encode(hasher.finalize())
        } else {
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string()
            // empty string hash
        };

        let canonical_uri = parsed_url.path();
        let canonical_querystring = parsed_url.query().unwrap_or("");

        let mut signed_headers = "content-type;host;x-amz-date".to_string();
        let mut canonical_headers = format!(
            "content-type:application/json\nhost:{}\nx-amz-date:{}\n",
            host, amz_date
        );

        if let Some(ref token) = session_token {
            signed_headers = "content-type;host;x-amz-date;x-amz-security-token".to_string();
            canonical_headers = format!(
                "content-type:application/json\nhost:{}\nx-amz-date:{}\nx-amz-security-token:{}\n",
                host, amz_date, token
            );
        }

        let canonical_request = format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            method,
            canonical_uri,
            canonical_querystring,
            canonical_headers,
            signed_headers,
            payload_hash
        );

        // Create string to sign
        let algorithm = "AWS4-HMAC-SHA256";
        let credential_scope = format!("{}/{}/bedrock-agentcore/aws4_request", date_stamp, region);

        let mut hasher = Sha256::new();
        hasher.update(canonical_request.as_bytes());
        let canonical_request_hash = hex::encode(hasher.finalize());

        let string_to_sign = format!(
            "{}\n{}\n{}\n{}",
            algorithm, amz_date, credential_scope, canonical_request_hash
        );

        // Calculate signature
        type HmacSha256 = Hmac<Sha256>;

        let k_date = HmacSha256::new_from_slice(format!("AWS4{}", secret_key).as_bytes())
            .unwrap()
            .chain_update(date_stamp.as_bytes())
            .finalize()
            .into_bytes();

        let k_region = HmacSha256::new_from_slice(&k_date)
            .unwrap()
            .chain_update(region.as_bytes())
            .finalize()
            .into_bytes();

        let k_service = HmacSha256::new_from_slice(&k_region)
            .unwrap()
            .chain_update(b"bedrock-agentcore")
            .finalize()
            .into_bytes();

        let k_signing = HmacSha256::new_from_slice(&k_service)
            .unwrap()
            .chain_update(b"aws4_request")
            .finalize()
            .into_bytes();

        let signature = hex::encode(
            HmacSha256::new_from_slice(&k_signing)
                .unwrap()
                .chain_update(string_to_sign.as_bytes())
                .finalize()
                .into_bytes(),
        );

        // Build authorization header
        let authorization = format!(
            "{} Credential={}/{}, SignedHeaders={}, Signature={}",
            algorithm, access_key, credential_scope, signed_headers, signature
        );

        let mut headers = vec![
            ("host".to_string(), host.to_string()),
            ("content-type".to_string(), "application/json".to_string()),
            ("x-amz-date".to_string(), amz_date),
            ("authorization".to_string(), authorization),
        ];

        if let Some(token) = session_token {
            headers.push(("x-amz-security-token".to_string(), token));
        }

        Ok(headers)
    }

    pub async fn close_session(
        session_id: &str,
        trust: &crate::tls::TrustOptions,
    ) -> Result<(), String> {
        let info = get_agentcore_info();
        let (region, browser_id) = match &info {
            Some(i) => (i.region.clone(), i.browser_identifier.clone()),
            None => {
                let region = env::var("AGENTCORE_REGION")
                    .or_else(|_| env::var("AWS_REGION"))
                    .or_else(|_| env::var("AWS_DEFAULT_REGION"))
                    .unwrap_or_else(|_| "us-east-1".to_string());
                let browser_id = env::var("AGENTCORE_BROWSER_ID")
                    .unwrap_or_else(|_| "aws.browser.v1".to_string());
                (region, browser_id)
            }
        };

        let host = format!("bedrock-agentcore.{}.amazonaws.com", region);
        let path = format!(
            "/browsers/{}/sessions/stop",
            urlencoding::encode(&browser_id)
        );
        let url = format!("https://{}{}", host, path);

        let body = serde_json::to_string(&json!({ "sessionId": session_id }))
            .map_err(|e| format!("Failed to serialize close request: {}", e))?;

        let signed_headers = sign_request("PUT", &url, &region, Some(&body)).await?;

        let client = super::provider_http_client(trust)?;
        let mut req = client.put(&url).body(body);
        for (key, value) in &signed_headers {
            req = req.header(key.as_str(), value.as_str());
        }

        let _ = req.send().await;
        Ok(())
    }
}

pub use agentcore::{get_agentcore_info, take_agentcore_ws_headers};

async fn connect_agentcore(
    trust: &crate::tls::TrustOptions,
) -> Result<(String, Option<ProviderSession>), String> {
    agentcore::connect(trust).await
}

async fn close_agentcore_session(
    session_id: &str,
    trust: &crate::tls::TrustOptions,
) -> Result<(), String> {
    agentcore::close_session(session_id, trust).await
}

#[cfg(test)]
mod tests;

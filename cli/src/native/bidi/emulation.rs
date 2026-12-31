use std::collections::{HashMap, HashSet};
use std::sync::RwLock;
use std::time::Duration;

use futures_util::future::join_all;
use serde_json::{json, Map, Value};

use super::client::BidiClient;
use super::daemon::session;
use super::session::BidiSession;
use crate::native::actions::{DaemonState, EmulatedMedia, SessionSetup, ViewportSetup};

type Viewport = (i64, i64, f64);

pub(crate) type Command = (&'static str, Value);

/// Emulation applied to the cookie jar of the active tab, so a tab a page opens has it too, or
/// to the session's tabs alone in a browser it attached to.
#[derive(Debug, Default, Clone)]
pub struct Settings {
    pub viewport: Option<Viewport>,
    pub(super) window_viewports: HashMap<String, Viewport>,
    pub user_agent: Option<String>,
    pub locale: Option<String>,
    pub timezone: Option<String>,
    pub geolocation: Option<(f64, f64, Option<f64>)>,
    pub offline: Option<bool>,
    pub media: Option<EmulatedMedia>,
    /// Tabs whose media features this session overrode, so close resets only those.
    pub media_overridden_contexts: HashSet<String>,
    /// True for a browser the session attached to, whose other tabs are not its to change.
    pub tab_scoped: bool,
}

/// Where an override applies.
#[derive(Clone, Copy)]
pub(crate) enum Scope<'a> {
    /// Every tab of a cookie jar, including one a page opens there later.
    Jar(&'a str),
    /// One tab only.
    Tab,
}

impl Settings {
    /// A browser the session owns takes overrides per cookie jar; one it attached to, per tab.
    fn scope<'a>(&self, jar: &'a str) -> Scope<'a> {
        if self.tab_scoped {
            Scope::Tab
        } else {
            Scope::Jar(jar)
        }
    }
}

impl From<&SessionSetup> for Settings {
    fn from(setup: &SessionSetup) -> Self {
        Self {
            viewport: setup.viewport.map(|viewport| {
                (
                    i64::from(viewport.width),
                    i64::from(viewport.height),
                    viewport.device_scale_factor,
                )
            }),
            user_agent: setup.user_agent.clone(),
            locale: setup.locale.clone(),
            timezone: setup.timezone.clone(),
            geolocation: setup.geolocation,
            offline: setup.offline,
            media: setup.emulated_media.clone(),
            ..Self::default()
        }
    }
}

/// Holds live emulation and serializes viewport writes from commands and context events.
#[derive(Default)]
pub struct Emulation {
    pub(super) settings: RwLock<Settings>,
    viewport_gate: tokio::sync::Mutex<()>,
}

impl Emulation {
    pub(super) fn new(settings: Settings) -> Self {
        Self {
            settings: RwLock::new(settings),
            ..Self::default()
        }
    }

    pub(super) fn forget_viewports(&self, contexts: &HashSet<String>) {
        if !contexts.is_empty() {
            let mut settings = self.settings.write().unwrap();
            settings
                .window_viewports
                .retain(|context, _| !contexts.contains(context));
            settings
                .media_overridden_contexts
                .retain(|context| !contexts.contains(context));
        }
    }
}

/// Maps a viewport size and device pixel ratio to `browsingContext.setViewport`.
pub(crate) fn viewport(width: i64, height: i64, device_pixel_ratio: f64) -> Command {
    (
        "browsingContext.setViewport",
        json!({
            "viewport": { "width": width, "height": height },
            "devicePixelRatio": device_pixel_ratio,
        }),
    )
}

/// Maps a user agent string to `emulation.setUserAgentOverride`.
pub(crate) fn user_agent(user_agent: &str) -> Command {
    (
        "emulation.setUserAgentOverride",
        json!({ "userAgent": user_agent }),
    )
}

/// Maps a locale to `emulation.setLocaleOverride`.
pub(crate) fn locale(locale: &str) -> Command {
    ("emulation.setLocaleOverride", json!({ "locale": locale }))
}

/// Maps a timezone id to `emulation.setTimezoneOverride`.
pub(crate) fn timezone(timezone: &str) -> Command {
    (
        "emulation.setTimezoneOverride",
        json!({ "timezone": timezone }),
    )
}

/// Maps geolocation coordinates to `emulation.setGeolocationOverride`.
pub(crate) fn geolocation(latitude: f64, longitude: f64, accuracy: Option<f64>) -> Command {
    (
        "emulation.setGeolocationOverride",
        json!({
            "coordinates": {
                "latitude": latitude,
                "longitude": longitude,
                "accuracy": accuracy.unwrap_or(1.0),
            },
        }),
    )
}

/// Maps offline mode to `emulation.setNetworkConditions`.
pub(crate) fn offline(enabled: bool) -> Command {
    (
        "emulation.setNetworkConditions",
        json!({
            "networkConditions": if enabled {
                json!({ "type": "offline" })
            } else {
                Value::Null
            },
        }),
    )
}

/// Converts one media feature into a BiDi override value.
fn media_feature_value(name: &str, value: &str) -> Result<Option<Value>, String> {
    let value = value.trim().to_ascii_lowercase();
    match name {
        "prefers-color-scheme" => match value.as_str() {
            "dark" | "light" => Ok(Some(Value::String(value))),
            "" | "no-preference" => Ok(None),
            other => Err(format!(
                "Unsupported color scheme '{other}'. Supported color schemes: dark, light, no-preference"
            )),
        },
        "prefers-reduced-motion" => match value.as_str() {
            "reduce" => Ok(Some(Value::String(value))),
            "" | "no-preference" => Ok(None),
            other => Err(format!(
                "Unsupported reduced motion '{other}'. Supported reduced motion values: reduce, no-preference"
            )),
        },
        other => Err(format!(
            "Unsupported media feature '{other}'. Supported media features: prefers-color-scheme, prefers-reduced-motion"
        )),
    }
}

/// Builds the `features` payload for `emulation.setMediaFeaturesOverride`.
fn media_features(media: &EmulatedMedia) -> Result<Value, String> {
    let mut config = Map::new();

    if let Some(media_type) = &media.media {
        match media_type.to_ascii_lowercase().as_str() {
            "print" => {
                return Err(
                    "Print media emulation is not supported over WebDriver BiDi".to_string()
                );
            }
            "screen" => {}
            other => {
                return Err(format!(
                    "Unsupported media type '{other}'. Supported media types: screen"
                ));
            }
        }
    }

    for (name, value) in &media.features {
        if let Some(value) = media_feature_value(name, value)? {
            config.insert(name.clone(), value);
        }
    }

    if config.is_empty() {
        Ok(Value::Null)
    } else {
        Ok(Value::Object(config))
    }
}

fn media_command(media: &EmulatedMedia) -> Result<Command, String> {
    Ok((
        "emulation.setMediaFeaturesOverride",
        json!({ "features": media_features(media)? }),
    ))
}

fn media_command_error(error: &str, browser_name: &str) -> Option<String> {
    let lower = error.to_ascii_lowercase();
    let missing = lower.contains("unknown command")
        || lower.contains("unknown method")
        || lower.contains("method not found")
        || lower.contains("wasn't found")
        || lower.contains("was not found");
    let unsupported = lower.contains("unsupported operation") || lower.contains("not supported");
    if missing && browser_name.eq_ignore_ascii_case("firefox") {
        Some(format!(
            "Firefox 159 or newer is required for `emulation.setMediaFeaturesOverride`: {error}"
        ))
    } else if missing || unsupported {
        Some(format!(
            "`emulation.setMediaFeaturesOverride` is not supported by this browser: {error}"
        ))
    } else {
        None
    }
}

/// Sends a media override for the tab `context` in the scope the session uses and records the
/// tab so close only resets tabs this session changed.
async fn send_media_override(
    ff: &BidiSession,
    context: &str,
    media: &EmulatedMedia,
) -> Result<(), String> {
    let scope = ff
        .emulation
        .settings
        .read()
        .unwrap()
        .scope(ff.contexts.jar(context));
    let (method, params) = scoped(context, scope, media_command(media)?);
    ff.bidi
        .send(method, params)
        .await
        .map_err(|error| media_command_error(&error, &ff.browser_name).unwrap_or(error))?;
    ff.emulation
        .settings
        .write()
        .unwrap()
        .media_overridden_contexts
        .insert(context.to_string());
    Ok(())
}

/// Sends an emulation command for the tab `context` in the scope the session uses.
async fn send_scoped(ff: &BidiSession, context: &str, command: Command) -> Result<(), String> {
    let scope = ff
        .emulation
        .settings
        .read()
        .unwrap()
        .scope(ff.contexts.jar(context));
    send_scoped_bidi(&ff.bidi, context, scope, command).await
}

/// Scopes `command`: a viewport always to the tab `context` it sizes, the rest to `scope`. A
/// cookie jar covers a tab a page opens there before its first request.
fn scoped(context: &str, scope: Scope<'_>, (method, mut params): Command) -> Command {
    match scope {
        _ if method == "browsingContext.setViewport" => params["context"] = json!(context),
        Scope::Jar(jar) => params["userContexts"] = json!([jar]),
        Scope::Tab => params["contexts"] = json!([context]),
    }
    (method, params)
}

async fn send_scoped_bidi(
    bidi: &BidiClient,
    context: &str,
    scope: Scope<'_>,
    command: Command,
) -> Result<(), String> {
    let (method, params) = scoped(context, scope, command);
    bidi.send(method, params).await.map(|_| ())
}

/// Sends `command` to each tab on its own and returns every tab's result in order, so a tab
/// Firefox will not let the session change, such as a privileged page, does not stop the others.
pub(crate) async fn send_to_tabs(
    bidi: &BidiClient,
    tabs: &[String],
    command: &Command,
    timeout: Duration,
) -> Vec<Result<(), String>> {
    join_all(tabs.iter().map(|tab| async move {
        let (method, params) = scoped(tab, Scope::Tab, command.clone());
        bidi.send_timeout(method, params, timeout).await.map(|_| ())
    }))
    .await
}

/// The commands that clear every override in `settings`, each addressed to one tab by
/// `send_to_tabs`, so a browser the session does not own gets its own values back. A command with
/// named targets, as media resets have, must only run on those tabs.
pub(crate) fn resets(settings: &Settings) -> Vec<(Command, Option<Vec<String>>)> {
    let shared = [
        (
            settings.user_agent.is_some(),
            "emulation.setUserAgentOverride",
            "userAgent",
        ),
        (
            settings.locale.is_some(),
            "emulation.setLocaleOverride",
            "locale",
        ),
        (
            settings.timezone.is_some(),
            "emulation.setTimezoneOverride",
            "timezone",
        ),
        (
            settings.geolocation.is_some(),
            "emulation.setGeolocationOverride",
            "coordinates",
        ),
        (
            settings.offline == Some(true),
            "emulation.setNetworkConditions",
            "networkConditions",
        ),
    ];
    let mut resets: Vec<(Command, Option<Vec<String>>)> = Vec::new();
    if settings.viewport.is_some() {
        resets.push((viewport_reset(), None));
    }
    for (set, method, field) in shared {
        if set {
            resets.push(((method, json!({ field: null })), None));
        }
    }
    if !settings.media_overridden_contexts.is_empty() {
        let mut targets: Vec<String> = settings.media_overridden_contexts.iter().cloned().collect();
        targets.sort();
        resets.push((media_reset(), Some(targets)));
    }
    resets
}

fn viewport_reset() -> Command {
    (
        "browsingContext.setViewport",
        json!({ "viewport": null, "devicePixelRatio": null }),
    )
}

fn media_reset() -> Command {
    (
        "emulation.setMediaFeaturesOverride",
        json!({ "features": null }),
    )
}

pub(crate) async fn reset_window_viewports(
    bidi: &BidiClient,
    settings: &Settings,
    timeout: Duration,
) -> Vec<Result<(), String>> {
    join_all(settings.window_viewports.keys().map(|context| async move {
        let (method, params) = scoped(context, Scope::Tab, viewport_reset());
        bidi.send_timeout(method, params, timeout).await.map(|_| ())
    }))
    .await
}

fn parse_viewport(cmd: &Value) -> Result<Viewport, String> {
    if cmd.get("mobile").and_then(Value::as_bool).unwrap_or(false) {
        return Err("Firefox does not support mobile viewport emulation".to_string());
    }
    let width = cmd.get("width").and_then(Value::as_i64).unwrap_or(1280);
    let height = cmd.get("height").and_then(Value::as_i64).unwrap_or(720);
    let scale = cmd
        .get("deviceScaleFactor")
        .and_then(Value::as_f64)
        .unwrap_or(1.0);
    Ok((width, height, scale))
}

async fn send_viewport(
    bidi: &BidiClient,
    context: &str,
    (width, height, scale): Viewport,
) -> Result<(), String> {
    let (method, mut params) = viewport(width, height, scale);
    params["context"] = json!(context);
    bidi.send(method, params).await.map(|_| ())
}

async fn update_stream_viewport(state: &DaemonState, (width, height, _): Viewport) {
    if let Some(ref server) = state.stream_server {
        server.set_viewport(width as u32, height as u32).await;
    }
}

/// Sets a desktop viewport and remembers it for new tabs and owned Firefox relaunches.
pub async fn set_viewport(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let size @ (width, height, scale) = parse_viewport(cmd)?;
    {
        let ff = session(state)?;
        let context = ff.contexts.active_tab();
        let _gate = ff.emulation.viewport_gate.lock().await;
        send_viewport(&ff.bidi, context, size).await?;
        let mut settings = ff.emulation.settings.write().unwrap();
        settings.viewport = Some(size);
        settings.window_viewports.remove(context);
    }
    state.session_setup.viewport = Some(ViewportSetup {
        width: width as i32,
        height: height as i32,
        device_scale_factor: scale,
        mobile: false,
    });
    update_stream_viewport(state, size).await;
    if let Some(ref server) = state.stream_server {
        server
            .broadcast_status(true, false, width as u32, height as u32, "firefox")
            .await;
    }
    Ok(json!({
        "width": width,
        "height": height,
        "deviceScaleFactor": scale,
        "mobile": false,
    }))
}

/// Sizes one window context without changing the viewport inherited by other contexts.
pub async fn set_context_viewport(
    cmd: &Value,
    state: &mut DaemonState,
    context: &str,
) -> Result<(), String> {
    let size = parse_viewport(cmd)?;
    {
        let ff = session(state)?;
        let _gate = ff.emulation.viewport_gate.lock().await;
        send_viewport(&ff.bidi, context, size).await?;
        ff.emulation
            .settings
            .write()
            .unwrap()
            .window_viewports
            .insert(context.to_string(), size);
    }
    update_stream_viewport(state, size).await;
    Ok(())
}

/// Overrides the user agent for the active tab and any tab opened later.
pub async fn set_user_agent(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let user_agent = cmd
        .get("userAgent")
        .and_then(Value::as_str)
        .ok_or("Missing 'userAgent' parameter")?;
    let context = session(state)?.contexts.active_tab().to_string();
    send_scoped(session(state)?, &context, self::user_agent(user_agent)).await?;
    session(state)?
        .emulation
        .settings
        .write()
        .unwrap()
        .user_agent = Some(user_agent.to_string());
    state.session_setup.user_agent = Some(user_agent.to_string());
    Ok(json!({ "userAgent": user_agent }))
}

/// Overrides the locale for the active tab and any tab opened later.
pub async fn set_locale(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let locale = cmd
        .get("locale")
        .and_then(Value::as_str)
        .ok_or("Missing 'locale' parameter")?;
    let context = session(state)?.contexts.active_tab().to_string();
    send_scoped(session(state)?, &context, self::locale(locale)).await?;
    session(state)?.emulation.settings.write().unwrap().locale = Some(locale.to_string());
    state.session_setup.locale = Some(locale.to_string());
    Ok(json!({ "locale": locale }))
}

/// Overrides the timezone for the active tab and any tab opened later.
pub async fn set_timezone(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let timezone = cmd
        .get("timezoneId")
        .or_else(|| cmd.get("timezone"))
        .and_then(Value::as_str)
        .ok_or("Missing 'timezoneId' parameter")?;
    let context = session(state)?.contexts.active_tab().to_string();
    send_scoped(session(state)?, &context, self::timezone(timezone)).await?;
    session(state)?.emulation.settings.write().unwrap().timezone = Some(timezone.to_string());
    state.session_setup.timezone = Some(timezone.to_string());
    Ok(json!({ "timezoneId": timezone }))
}

/// Overrides geolocation for the active tab and any tab opened later.
pub async fn set_geolocation(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let latitude = cmd
        .get("latitude")
        .and_then(Value::as_f64)
        .ok_or("Missing 'latitude' parameter")?;
    let longitude = cmd
        .get("longitude")
        .and_then(Value::as_f64)
        .ok_or("Missing 'longitude' parameter")?;
    let accuracy = cmd.get("accuracy").and_then(Value::as_f64);
    let context = session(state)?.contexts.active_tab().to_string();
    send_scoped(
        session(state)?,
        &context,
        geolocation(latitude, longitude, accuracy),
    )
    .await?;
    session(state)?
        .emulation
        .settings
        .write()
        .unwrap()
        .geolocation = Some((latitude, longitude, accuracy));
    state.session_setup.geolocation = Some((latitude, longitude, accuracy));
    Ok(json!({ "latitude": latitude, "longitude": longitude }))
}

/// Toggles offline mode for the active tab and any tab opened later.
pub async fn set_offline(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let offline = cmd.get("offline").and_then(Value::as_bool).unwrap_or(true);
    let context = session(state)?.contexts.active_tab().to_string();
    send_scoped(session(state)?, &context, self::offline(offline)).await?;
    session(state)?.emulation.settings.write().unwrap().offline = Some(offline);
    state.session_setup.offline = offline.then_some(true);
    Ok(json!({ "offline": offline }))
}

/// Applies media features to the active tab and any tab opened later.
pub async fn set_media(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let media = parse_media(cmd);
    {
        let ff = session(state)?;
        let context = ff.contexts.active_tab().to_string();
        send_media_override(ff, &context, &media).await?;
    }
    session(state)?.emulation.settings.write().unwrap().media = Some(media.clone());
    state.session_setup.emulated_media = Some(media);
    Ok(json!({ "set": true }))
}

fn parse_media(cmd: &Value) -> EmulatedMedia {
    let media = cmd.get("media").and_then(Value::as_str);
    let mut features = Vec::new();
    if let Some(scheme) = cmd.get("colorScheme").and_then(Value::as_str) {
        features.push(("prefers-color-scheme".to_string(), scheme.to_string()));
    }
    if let Some(motion) = cmd.get("reducedMotion").and_then(Value::as_str) {
        features.push(("prefers-reduced-motion".to_string(), motion.to_string()));
    }
    if let Some(object) = cmd.get("features").and_then(Value::as_object) {
        for (name, value) in object {
            features.push((name.clone(), value.as_str().unwrap_or("").to_string()));
        }
    }
    EmulatedMedia {
        media: media.map(String::from),
        features,
    }
}

/// Replays every stored setting onto `context` as it becomes the active tab, including media
/// features.
pub async fn apply_to_context(ff: &BidiSession, context: &str) -> Result<(), String> {
    apply_overrides(&ff.bidi, &ff.emulation, context, ff.contexts.jar(context)).await?;
    let media = ff.emulation.settings.read().unwrap().media.clone();
    if let Some(ref media) = media {
        send_media_override(ff, context, media).await?;
    }
    Ok(())
}

/// Replays the overrides onto the tab `context` or its cookie jar `jar`, whichever the session
/// uses, and the viewport onto `context`. The media configuration is left to `apply_to_context`.
pub(crate) async fn apply_overrides(
    bidi: &BidiClient,
    emulation: &Emulation,
    context: &str,
    jar: &str,
) -> Result<(), String> {
    let settings = {
        let _gate = emulation.viewport_gate.lock().await;
        let settings = emulation.settings.read().unwrap().clone();
        if let Some(size) = settings
            .window_viewports
            .get(context)
            .copied()
            .or(settings.viewport)
        {
            send_viewport(bidi, context, size).await?;
        }
        settings
    };
    let mut commands = Vec::new();
    if let Some(ref user_agent) = settings.user_agent {
        commands.push(self::user_agent(user_agent));
    }
    if let Some(ref locale) = settings.locale {
        commands.push(self::locale(locale));
    }
    if let Some(ref timezone) = settings.timezone {
        commands.push(self::timezone(timezone));
    }
    if let Some((latitude, longitude, accuracy)) = settings.geolocation {
        commands.push(geolocation(latitude, longitude, accuracy));
    }
    if let Some(offline) = settings.offline {
        commands.push(self::offline(offline));
    }
    for command in commands {
        send_scoped_bidi(bidi, context, settings.scope(jar), command).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;

use super::*;

mod lifecycle;
mod policy;
mod redaction;
mod settle;

fn commands(action: &str) -> Value {
    json!({ "id": "1", "action": action, "observe": true })
}

fn action_policy(value: Value) -> crate::native::policy::ActionPolicy {
    serde_json::from_value(value).expect("policy")
}

fn net_event(method: &str, params: Value) -> CdpEvent {
    CdpEvent {
        method: method.to_string(),
        params,
        session_id: None,
    }
}

fn in_session(mut event: CdpEvent, session: &str) -> CdpEvent {
    event.session_id = Some(session.to_string());
    event
}

/// Chrome stamps the active page's own events with its session id.
fn top(event: CdpEvent) -> CdpEvent {
    in_session(event, "top")
}

fn request_started(method: &str, kind: &str, url: &str, id: &str) -> CdpEvent {
    top(net_event(
        "Network.requestWillBeSent",
        json!({
            "requestId": id,
            "type": kind,
            "request": { "method": method, "url": url },
        }),
    ))
}

fn response_received(id: &str, status: u64) -> CdpEvent {
    top(net_event(
        "Network.responseReceived",
        json!({ "requestId": id, "response": { "status": status } }),
    ))
}

fn loading_finished(id: &str) -> CdpEvent {
    top(net_event(
        "Network.loadingFinished",
        json!({ "requestId": id }),
    ))
}

fn loading_failed(id: &str, error: &str, canceled: bool) -> CdpEvent {
    top(net_event(
        "Network.loadingFailed",
        json!({ "requestId": id, "errorText": error, "canceled": canceled }),
    ))
}

fn exception_thrown(description: &str) -> CdpEvent {
    top(net_event(
        "Runtime.exceptionThrown",
        json!({
            "exceptionDetails": {
                "text": "Uncaught",
                "exception": { "description": description },
            },
        }),
    ))
}

fn dialog_opening_kind(kind: &str) -> CdpEvent {
    top(net_event(
        "Page.javascriptDialogOpening",
        json!({ "message": "hi", "type": kind }),
    ))
}

fn dialog_opening() -> CdpEvent {
    dialog_opening_kind("confirm")
}

fn sessions(names: &[&str]) -> HashSet<String> {
    names.iter().map(|name| (*name).to_string()).collect()
}

fn settle_rules(track_requests: bool, track_errors: bool) -> SettleRules {
    SettleRules {
        cap: NETWORK_SETTLE_CAP,
        grace: NETWORK_SETTLE_GRACE,
        track_requests,
        track_errors,
        auto_dialog: true,
    }
}

/// Runs the settle step against a queued prefix plus timed events, so the
/// whole timeline is deterministic under a paused clock.
async fn settle_script(
    queued: Vec<CdpEvent>,
    timed: Vec<(Duration, CdpEvent)>,
    allowed: &HashSet<String>,
    page_url: Option<&str>,
) -> NetworkSettle {
    settle_script_events(
        queued,
        timed,
        allowed,
        page_url,
        settle_rules(true, true),
        64,
    )
    .await
}

async fn settle_script_events(
    queued: Vec<CdpEvent>,
    timed: Vec<(Duration, CdpEvent)>,
    allowed: &HashSet<String>,
    page_url: Option<&str>,
    rules: SettleRules,
    capacity: usize,
) -> NetworkSettle {
    let (tx, rx) = tokio::sync::mpsc::channel(capacity.max(queued.len() + 1));
    for event in queued {
        tx.try_send(event).expect("queued event");
    }
    let sender = tokio::spawn({
        let tx = tx.clone();
        async move {
            for (delay, event) in timed {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                if tx.send(event).await.is_err() {
                    return;
                }
            }
        }
    });
    let mut tap = ObserveNetworkTap {
        rx,
        dropped: Arc::new(AtomicBool::new(false)),
    };
    let settle = settle_network_events(&mut tap, allowed, page_url, rules).await;
    sender.abort();
    drop(tx);
    settle
}

/// A reply carries `data.observation.network` only when the caller opened a
/// tap, and the settle report rides on a failed observation too.
async fn attach_with_tap(events: Vec<CdpEvent>) -> Value {
    attach_with_tap_state(&mut DaemonState::new(), events).await
}

async fn attach_with_tap_state(state: &mut DaemonState, events: Vec<CdpEvent>) -> Value {
    // A tap only exists for a live browser, whose active page reports under a
    // session id. The test state stands one in.
    state.active_iframe_sessions.insert("top".to_string());
    let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    for event in events {
        tx.try_send(event).expect("tap event");
    }
    let tap = ObserveNetworkTap {
        rx,
        dropped: Arc::new(AtomicBool::new(false)),
    };
    attach(&commands("click"), state, &mut resp, Some(tap)).await;
    drop(tx);
    resp
}

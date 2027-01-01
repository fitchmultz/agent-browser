//! Distilling a passive recording into a saved flow.
//!
//! A session that records passively keeps the commands it ran and the
//! first-party JSON requests they made. When the session closes, this turns
//! them into the same file `flow save` writes, named after the page and the
//! request the flow answers with. A file is only written when the result is
//! safe to replay and useful: the caller has already dropped recordings that
//! touched a secret, met a login wall, or were saved by hand.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{json, Value};

use super::{build_flow, flow_path, host_of, validate_name, Flow, FlowRecorder, SaveInput};
use crate::native::actions::HarEntry;

/// The `provenance` an auto-saved flow carries, so a manual save of the same
/// name is never overwritten and a re-save can tell it own files apart.
pub const AUTO_PROVENANCE: &str = "auto";

/// How many auto flows one origin keeps. Manual flows are never counted.
pub const AUTO_FLOW_KEEP: usize = 20;

/// The name a save uses until it is renamed after the page and the request.
const PROVISIONAL_NAME: &str = "auto";

/// What a distillation needs besides the recording.
pub struct AutoInput<'a> {
    pub recorder: &'a FlowRecorder,
    pub entries: &'a [HarEntry],
    pub created_at: String,
    /// The page shows a password field, so the session touched an account.
    pub login_wall: bool,
    /// `AGENT_BROWSER_FLOW_AUTO=read`: a flow that writes is not saved.
    pub read_only: bool,
    /// Validated local-network reach entries per candidate start step `from`,
    /// so a narrower range's local reach never authorizes a wider range that
    /// carried public peers.
    pub candidate_local_names: &'a std::collections::HashMap<u64, Vec<(String, super::net::Reach)>>,
}

/// Candidate start steps (`last` and, when distinct, `first` navigation) that
/// automatic distillation evaluates, so the caller can resolve network reach
/// for every start host before calling [`auto_save`].
pub fn auto_candidate_starts(recorder: &FlowRecorder) -> Vec<u64> {
    let navigations: Vec<u64> = recorder
        .commands()
        .iter()
        .filter(|(_, cmd)| cmd.get("action").and_then(Value::as_str) == Some("navigate"))
        .map(|(seq, _)| *seq)
        .collect();
    let Some(&first) = navigations.first() else {
        return Vec::new();
    };
    let last = *navigations.last().unwrap_or(&first);
    let mut candidates = vec![last];
    if first != last {
        candidates.push(first);
    }
    candidates
}

/// Writes the flow a passive recording describes and returns its name and
/// path, or nothing when the recording makes no flow worth keeping.
pub fn auto_save(input: AutoInput<'_>) -> Option<(String, PathBuf)> {
    let mut flow = distill(&input)?;
    // A flow with no input answers the same thing every run: reading the page
    // costs the agent one call and keeps no stale copy of the site's data.
    if flow.params.is_empty() {
        return None;
    }
    if input.read_only && !flow.writes.is_empty() {
        return None;
    }
    let (name, existing) = claim_name(&flow, &auto_name(&flow))?;
    if let Some((path, prior)) = existing {
        let replay = Some(super::Tier::Replay);
        if same_shape(&prior, &flow)
            && !prior
                .requests()
                .zip(flow.requests())
                .any(|(old, fresh)| fresh.tier == replay && old.tier != replay)
        {
            // The session added nothing: keep the file, its verified stamp and
            // the tier a run learned, and only move it to the back of the LRU.
            touch(&path);
            return Some((name, path));
        }
    }
    flow.name = name.clone();
    flow.provenance = AUTO_PROVENANCE.to_string();
    let path = super::write_flow(&flow).ok()?;
    evict_oldest(&flow.origin);
    Some((name, path))
}

/// The flow the recording describes, if one is there to build.
fn distill(input: &AutoInput<'_>) -> Option<Flow> {
    if !input.recorder.has_interactive_step() || input.entries.is_empty() {
        return None;
    }
    if input.recorder.commands().iter().any(|(_, cmd)| {
        cmd.get("action")
            .and_then(Value::as_str)
            .is_some_and(|action| crate::native::actions::command_carries_script(action, cmd))
    }) {
        return None;
    }
    let candidates = auto_candidate_starts(input.recorder);
    if candidates.is_empty() {
        return None;
    }
    let mut best: Option<Flow> = None;
    for from in candidates {
        let Some(flow) = build_from(input, from) else {
            continue;
        };
        // The range that starts at the last navigation can leave out a write an
        // earlier step made, such as a cart a checkout page reads back. The
        // whole session covers more, so it wins when it keeps more.
        let better = best.as_ref().is_none_or(|chosen| {
            flow.writes.len() > chosen.writes.len() || flow.params.len() > chosen.params.len()
        });
        if better {
            best = Some(flow);
        }
    }
    best
}

/// Build the flow for the steps from `from` on, with the typed values the
/// recorder kept as its params.
fn build_from(input: &AutoInput<'_>, from: u64) -> Option<Flow> {
    let commands: Vec<(u64, Value)> = input
        .recorder
        .commands()
        .iter()
        .filter(|(seq, _)| *seq >= from)
        .cloned()
        .collect();
    if commands.is_empty() || input.recorder.has_unkept_overflow(from) {
        return None;
    }
    let (flow, _report) = build_flow(SaveInput {
        name: PROVISIONAL_NAME,
        recorder: input.recorder,
        commands: &commands,
        description: None,
        entries: input.entries,
        params: &[],
        output: None,
        created_at: input.created_at.clone(),
        login_wall: input.login_wall,
        local_names: input
            .candidate_local_names
            .get(&from)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
    })
    .ok()?;
    // A typed value that reached no saved request fills nothing, so a run
    // would send the recorded value and the flow would answer with traffic the
    // session never made. The recording is skipped instead.
    if !every_typed_param_reaches_a_request(&flow) {
        return None;
    }
    // An answer that says the call failed is an outage or a rejected input,
    // not the task itself: keeping it would overwrite a healthy flow with a
    // flow that records the failure.
    if answers_a_soft_failure(input, from) {
        return None;
    }
    Some(flow)
}

/// Whether any answer the kept steps captured reports a failure of its own: an
/// `ok` or `success` of `false` at the root, or a root `error`/`errors` that
/// carries something. A page-level envelope such as
/// `{"ok":false,"error":"maintenance","data":null}` never becomes a flow.
fn answers_a_soft_failure(input: &AutoInput<'_>, from: u64) -> bool {
    input.entries.iter().any(|entry| {
        input
            .recorder
            .request_tags
            .get(&entry.request_id)
            .is_some_and(|seq| *seq >= from)
            && entry.response_body.as_deref().is_some_and(is_soft_failure)
    })
}

/// Whether a recorded body says the call it answers failed.
fn is_soft_failure(body: &str) -> bool {
    let Ok(Value::Object(answer)) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let says = |key: &str| answer.get(key).and_then(Value::as_bool) == Some(false);
    if says("ok") || says("success") {
        return true;
    }
    ["error", "errors"].iter().any(|key| {
        answer.get(*key).is_some_and(|value| match value {
            Value::Null => false,
            Value::Bool(flag) => *flag,
            Value::String(text) => !text.is_empty(),
            Value::Array(items) => !items.is_empty(),
            Value::Object(map) => !map.is_empty(),
            Value::Number(_) => true,
        })
    })
}

/// Whether every param the recording read from a field lands in at least one
/// request the flow sends: its URL, body, or a header that is not the page's
/// own `Referer` or `Origin`. A param that reaches none would be dropped from
/// a run, leaving the recorded value behind in the request it belongs to, so
/// the flow is not saved.
fn every_typed_param_reaches_a_request(flow: &Flow) -> bool {
    flow.params
        .iter()
        .filter(|param| param.source == super::ParamSource::Typed)
        .all(|param| {
            let placeholder = format!("{{{{{}}}}}", param.name);
            flow.requests().any(|req| {
                req.url.contains(&placeholder)
                    || req
                        .body
                        .as_deref()
                        .is_some_and(|body| body.contains(&placeholder))
                    || req.headers.iter().any(|(name, value)| {
                        !name.eq_ignore_ascii_case("referer")
                            && !name.eq_ignore_ascii_case("origin")
                            && value.contains(&placeholder)
                    })
            })
        })
}

/// The name a distilled flow gets: the page it starts on and the request it
/// answers with, so `table` and `rows` read as `table-rows`.
fn auto_name(flow: &Flow) -> String {
    let start = path_label(&flow.start_url)
        .or_else(|| host_of(&flow.start_url).map(|host| slug(&host).replace('.', "-")));
    let output = flow
        .request(&flow.output)
        .and_then(|req| path_label(&req.url));
    let name = match (start, output) {
        (Some(start), Some(output)) if start != output => format!("{start}-{output}"),
        (Some(start), _) => start,
        (None, Some(output)) => output,
        (None, None) => PROVISIONAL_NAME.to_string(),
    };
    if validate_name(&name).is_ok() {
        name
    } else {
        PROVISIONAL_NAME.to_string()
    }
}

/// The last named segment of a URL's path as a slug, skipping a file name that
/// only says the URL is a directory's default page.
fn path_label(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let mut segments: Vec<&str> = parsed
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect();
    while let Some(segment) = segments.pop() {
        let stem = segment
            .rsplit_once('.')
            .filter(|(stem, _)| !stem.is_empty())
            .map(|(stem, _)| stem)
            .unwrap_or(segment);
        let label = slug(stem);
        if !label.is_empty() && label != "index" {
            return Some(label);
        }
    }
    None
}

/// A URL segment or a host as a flow name allows it: lower-case letters,
/// digits, and single dashes.
fn slug(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// The name to save under, and the auto flow already there, if any. An
/// existing flow the user saved by hand keeps its name: the save moves to
/// `<name>-auto`, and a manual flow there too means nothing is written.
fn claim_name(flow: &Flow, base: &str) -> Option<(String, Option<(PathBuf, Flow)>)> {
    let mut name = base.to_string();
    loop {
        let path = flow_path(&flow.origin, &name).ok()?;
        match read_flow(&path) {
            Some(prior) if prior.provenance == AUTO_PROVENANCE => {
                return Some((name, Some((path, prior))));
            }
            // A file that says nothing about auto saving is the user's, or one
            // a newer release wrote: it is never overwritten.
            Some(_) => {
                if name.ends_with("-auto") {
                    return None;
                }
                name = format!("{name}-auto");
            }
            // Something is there that does not parse as a flow this build
            // knows. Reading it is no proof it is free, so it counts as used.
            None if path.exists() => {
                if name.ends_with("-auto") {
                    return None;
                }
                name = format!("{name}-auto");
            }
            None => return Some((name, None)),
        }
    }
}

/// Whether two flows send the same requests with the same params and expect
/// the same answers, so a re-save of the same session keeps the file it already
/// wrote. A response whose shape drifted is a different flow: the new one is
/// written, and the stale stamp goes with it.
fn same_shape(a: &Flow, b: &Flow) -> bool {
    let shape = |flow: &Flow| {
        // A run sends the headers the file records, so a request whose headers
        // changed is not the same request. Without them, a session whose
        // traffic changed only in a header would keep the old file and replay
        // the header values it holds.
        let requests: Vec<String> = flow
            .requests()
            .map(|req| {
                let headers: Vec<String> = req
                    .headers
                    .iter()
                    .map(|(name, value)| format!("{name}: {value}"))
                    .collect();
                format!(
                    "{} {} {} {}",
                    req.method,
                    req.url,
                    req.body.as_deref().unwrap_or(""),
                    headers.join("\n")
                )
            })
            .collect();
        let params: Vec<String> = flow.params.iter().map(|p| p.name.clone()).collect();
        // What the output request is, by what it sends rather than by the
        // position it happened to have: repeating the same task with one extra
        // `snapshot` or `wait` renumbers the steps, and the answer a run checks
        // is the same one either way.
        let output = flow.request(&flow.output).map(|req| {
            json!({
                "method": req.method,
                "url": req.url,
                "body": req.body,
                "signature": req.expect.signature,
                "list": req.expect.list,
                "okFlags": req.expect.ok_flags,
            })
            .to_string()
        });
        // The same for the writes, which carry positional ids too.
        let writes: Vec<String> = flow
            .writes
            .iter()
            .map(|write| format!("{} {} {:?}", write.method, write.url, write.kind))
            .collect();
        (output, params, requests, writes)
    };
    shape(a) == shape(b)
}

fn read_flow(path: &Path) -> Option<Flow> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Move a file to the back of the LRU without touching what it says.
fn touch(path: &Path) {
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// Drop the oldest auto flows of an origin beyond [`AUTO_FLOW_KEEP`]. A flow
/// the user saved by hand is never a candidate.
fn evict_oldest(origin: &str) {
    let Ok(sample) = flow_path(origin, PROVISIONAL_NAME) else {
        return;
    };
    let Some(dir) = sample.parent() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut autos: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter(super::is_flow_file)
        .filter_map(|entry| {
            let path = entry.path();
            if read_flow(&path)?.provenance != AUTO_PROVENANCE {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, path))
        })
        .collect();
    if autos.len() <= AUTO_FLOW_KEEP {
        return;
    }
    autos.sort_by_key(|a| a.0);
    let excess = autos.len() - AUTO_FLOW_KEEP;
    for (_, path) in autos.drain(..excess) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests;

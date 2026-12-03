//! One call, end to end: validate the configuration, the input, the repo it names and the
//! credential its owner uses, send the request(s) one operation needs, and map the reply to a
//! tool result.
//!
//! Every check that can fail runs before the first request an operation would send from a
//! refused call, so a refused `push`, `pr_create`, `pr_edit` or `pr_merge` sends nothing, and
//! neither does a call refused for its repo or its credential.
//!
//! A call goes one of two ways ([`Route`]): through the credential gateway, which attaches the
//! entry's token itself, or — for a repo whose owner `config.owners` maps to an environment
//! variable — directly to `config.api_url` with that variable's token. A token read that way
//! reaches only the direct request's header and [`redact_response`], which replaces it with
//! [`REDACTED`] anywhere in the result.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::config::{self, repo_owner, CommitIdentity, Config, MergeMethod};
use crate::git::object::ObjectKind;
use crate::git::pack::OpenError as PackOpenError;
use crate::git::rebuild;
use crate::git::store::{ObjectStore, ReadError};
use crate::git::walk::{self, PlanError};
use crate::git::write;
use crate::github;
use crate::input::{
    self, BodySource, FetchInput, Input, PrCreateInput, PrEditInput, PrListInput, PrMergeInput,
    PrViewInput, PushInput,
};
use crate::trailer;

/// The `error_kind` values a failure carries.
pub mod kind {
    pub const INVALID_INPUT: &str = "invalid_input";
    pub const CONFIG_INVALID: &str = "config_invalid";
    pub const GATEWAY_MISSING: &str = "gateway_missing";
    pub const OPERATION_NOT_ALLOWED: &str = "operation_not_allowed";
    pub const CONFLICT: &str = "conflict";
    pub const REPO_NOT_ALLOWED: &str = "repo_not_allowed";
    pub const HEAD_MOVED: &str = "head_moved";
    pub const UPSTREAM_UNAUTHORIZED: &str = "upstream_unauthorized";
    pub const UPSTREAM_FORBIDDEN: &str = "upstream_forbidden";
    pub const NOT_FOUND: &str = "not_found";
    pub const NOT_MERGEABLE: &str = "not_mergeable";
    pub const RATE_LIMITED: &str = "rate_limited";
    pub const REPO_UNREADABLE: &str = "repo_unreadable";
    pub const REPO_UNWRITABLE: &str = "repo_unwritable";
    pub const UPSTREAM_ERROR: &str = "upstream_error";
    pub const TRANSPORT_ERROR: &str = "transport_error";
    pub const RESPONSE_INVALID: &str = "response_invalid";
    pub const BODY_MISMATCH: &str = "body_mismatch";
    pub const CREDENTIAL_MISSING: &str = "credential_missing";
}

/// The longest request body a refusal record keeps, in bytes; a longer one is cut on a UTF-8
/// character boundary at or below it.
pub const MAX_RECORDED_BODY_BYTES: usize = 4096;
/// Most characters a refusal record keeps from GitHub's top-level `message`, before the `…`.
pub const MAX_GITHUB_MESSAGE_CHARS: usize = 1000;
/// What stands in for a token value anywhere in a result.
pub const REDACTED: &str = "[redacted]";
/// A refusal record's `credential` for a call sent through the gateway.
pub const GATEWAY_CREDENTIAL: &str = "gateway";

/// A token value read from the environment. It has no `Display`, and its `Debug` never shows
/// the value, so it cannot reach a message by formatting.
pub struct Secret(String);

impl Secret {
    pub(crate) fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The value, for the one header that carries it and for redaction.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Where one request goes.
#[derive(Debug, Clone, Copy)]
pub enum Route<'a> {
    /// To the credential gateway (`MURMUR_GATEWAY_ENDPOINT` + path), which attaches the
    /// entry's token. The request carries only the standard headers.
    Gateway,
    /// To `base_url` + path, carrying the standard headers plus the one header that holds
    /// `secret`, already added by the caller of [`Transport::request_via`].
    Direct {
        base_url: &'a str,
        secret: &'a Secret,
    },
}

/// The largest `body_file` this tool reads, in bytes (1 MiB).
pub const MAX_BODY_FILE_BYTES: u64 = 1024 * 1024;

/// Sends one request, headers included. The wasm adapter implements it over `wasi:http`; host
/// tests implement it with a recording fake — which is what lets a host-level test assert on
/// the standard headers below, not just the wasm-component-level ones.
pub trait Transport {
    /// Send one request through the credential gateway.
    fn request(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        body: Option<&Value>,
    ) -> Result<HttpReply, String>;

    /// Send one request by `route`. `headers` is complete: on [`Route::Direct`] it already
    /// holds the token header. The default sends a [`Route::Gateway`] request with
    /// [`Transport::request`] and refuses a direct one, so a transport that only knows the
    /// gateway never sends a token anywhere.
    fn request_via(
        &mut self,
        route: &Route<'_>,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        body: Option<&Value>,
    ) -> Result<HttpReply, String> {
        match route {
            Route::Gateway => self.request(method, path, headers, body),
            Route::Direct { .. } => Err("this transport sends only to the gateway".to_string()),
        }
    }
}

/// Standard headers on every request this tool sends, whatever the operation. `body_len` is
/// the request body's byte length, so a `Content-Length` is always sent rather than the guest
/// http implementation falling back to `Transfer-Encoding: chunked` for a length it does not
/// otherwise know up front.
pub fn standard_headers(body_len: Option<usize>) -> Vec<(String, String)> {
    let mut headers = vec![
        ("user-agent".to_string(), "tool-github".to_string()),
        (
            "accept".to_string(),
            "application/vnd.github+json".to_string(),
        ),
        ("x-github-api-version".to_string(), "2022-11-28".to_string()),
    ];
    if let Some(len) = body_len {
        headers.push(("content-type".to_string(), "application/json".to_string()));
        headers.push(("content-length".to_string(), len.to_string()));
    }
    headers
}

/// What came back: the status, the `Location` header (set on a redirect), and the body.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HttpReply {
    pub status: u16,
    pub location: Option<String>,
    pub body: Vec<u8>,
}

/// Mirrors the WIT `status` enum without depending on the generated bindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpStatus {
    Passed,
    Failed,
    Error,
}

/// The tool result, field for field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: OpStatus,
    pub summary: String,
    pub data: String,
    pub metadata: Vec<(String, String)>,
}

/// Run one call with no environment to read: [`run_with_env`] with a lookup that finds no
/// variable, so an owner `config.owners` maps is always `credential_missing`.
pub fn run(
    gateway_endpoint: Option<&str>,
    config_json: Option<&str>,
    data: &str,
    transport: &mut dyn Transport,
    repo_root: &Path,
) -> Response {
    run_with_env(
        gateway_endpoint,
        config_json,
        data,
        transport,
        repo_root,
        &|_| None,
    )
}

/// Run one call. `gateway_endpoint` is `MURMUR_GATEWAY_ENDPOINT` and `config_json` is
/// `MURMUR_ARTIFACT_CONFIG`, each `None` when the runtime did not set it. `repo_root` is the
/// tool's work folder: it resolves `push` and `fetch`'s `repo_path` and `pr_create` and
/// `pr_edit`'s `body_file`. `env` looks up an environment variable; it is called only for the
/// variable `config.owners` maps to the call's owner, at most once per call.
pub fn run_with_env(
    gateway_endpoint: Option<&str>,
    config_json: Option<&str>,
    data: &str,
    transport: &mut dyn Transport,
    repo_root: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Response {
    let config = match config_json {
        Some(text) => match config::parse_config(text) {
            Ok(config) => config,
            Err(message) => return failure(kind::CONFIG_INVALID, message, Map::new()),
        },
        None => {
            return failure(
                kind::CONFIG_INVALID,
                "this tool requires a config: block naming the one repo it may touch \
                 (config_version: 1, repo: \"owner/name\")"
                    .to_string(),
                Map::new(),
            )
        }
    };

    let request = match input::parse_request(data) {
        Ok(request) => request,
        Err(message) => return failure(kind::INVALID_INPUT, message, Map::new()),
    };
    let repo = match resolve_repo(&config, request.repo.as_deref()) {
        Ok(repo) => repo,
        Err(response) => return response,
    };

    let owner = repo_owner(repo);
    let gateway_bound = matches!(gateway_endpoint.map(str::trim), Some(endpoint) if endpoint.starts_with("http://") || endpoint.starts_with("https://"));
    let direct = match config.owner_credential(owner) {
        Some(mapping) => match env(&mapping.variable) {
            Some(value) if !value.trim().is_empty() => {
                Some((Secret::new(value.trim()), mapping.variable.as_str()))
            }
            _ => {
                return failure(
                    kind::CREDENTIAL_MISSING,
                    variable_missing_message(owner, &mapping.variable),
                    Map::new(),
                )
            }
        },
        None if gateway_bound => None,
        None if config.owners.is_empty() => {
            return failure(kind::GATEWAY_MISSING, gateway_missing_message(), Map::new())
        }
        None => {
            return failure(
                kind::CREDENTIAL_MISSING,
                no_credential_message(owner),
                Map::new(),
            )
        }
    };
    let (route, credential) = match &direct {
        Some((secret, variable)) => (
            Route::Direct {
                base_url: &config.api_url,
                secret,
            },
            *variable,
        ),
        None => (Route::Gateway, GATEWAY_CREDENTIAL),
    };

    let mut link = Link {
        transport,
        route,
        credential,
    };
    let response = match run_inner(&config, repo, request.input, &mut link, repo_root) {
        Ok(response) => response,
        Err(response) => response,
    };
    match route {
        Route::Direct { secret, .. } => redact_response(response, secret.expose()),
        Route::Gateway => response,
    }
}

/// The pinned repo a call is for, in the pinned spelling: the one named by `asked`
/// (case-insensitively), or the only one pinned when `asked` is `None`.
fn resolve_repo<'c>(config: &'c Config, asked: Option<&str>) -> Result<&'c str, Response> {
    let pinned = || config.repos.join(", ");
    match (asked, config.repos.as_slice()) {
        (None, [only]) => Ok(only),
        (None, many) => Err(failure(
            kind::INVALID_INPUT,
            format!(
                "\"repo\" is required: this tool's config: pins {} repos ({}); name the one \
                 this call is for as owner/name",
                many.len(),
                pinned()
            ),
            Map::new(),
        )),
        (Some(asked), _) => config.pinned_repo(asked).ok_or_else(|| {
            failure(
                kind::REPO_NOT_ALLOWED,
                format!(
                    "repo '{asked}' is not pinned by this tool's config:; this tool's entry may \
                     only touch {}",
                    pinned()
                ),
                Map::new(),
            )
        }),
    }
}

fn variable_missing_message(owner: &str, variable: &str) -> String {
    format!(
        "owner '{owner}' uses the token in the environment variable {variable}, which is unset \
         or empty in this tool's environment; list {variable} in the capsule's \
         capabilities.env.allow and set it in the environment mur run starts from"
    )
}

fn no_credential_message(owner: &str) -> String {
    format!(
        "owner '{owner}' has no credential: this tool's config: maps no variable to it under \
         owners, and the entry binds no gateway; add owners: {{{owner}: <VARIABLE>}} to config: \
         (and list the variable in the capsule's capabilities.env.allow), or bind gateway: \
         {{endpoint: {}, api_key: {}}} on the tool-github entry",
        crate::SUGGESTED_ENDPOINT,
        crate::SUGGESTED_KEY_REFERENCE
    )
}

fn run_inner(
    config: &Config,
    repo: &str,
    op: Input,
    transport: &mut Link<'_>,
    repo_root: &Path,
) -> Result<Response, Response> {
    match op {
        Input::Push(input) => push(config, repo, input, transport, repo_root),
        Input::Fetch(input) => fetch(repo, input, transport, repo_root),
        Input::PrCreate(input) => pr_create(config, repo, input, transport, repo_root),
        Input::PrEdit(input) => pr_edit(config, repo, input, transport, repo_root),
        Input::PrView(input) => pr_view(repo, input, transport),
        Input::PrList(input) => pr_list(repo, input, transport),
        Input::PrMerge(input) => pr_merge(config, repo, input, transport),
    }
}

/// The transport and the route every request of one call takes, with the credential name its
/// refusal records carry.
struct Link<'a> {
    transport: &'a mut dyn Transport,
    route: Route<'a>,
    /// [`GATEWAY_CREDENTIAL`], or the name of the variable the direct route's token came from.
    credential: &'a str,
}

impl Link<'_> {
    /// `text` with the direct route's token replaced by [`REDACTED`].
    fn redact(&self, text: String) -> String {
        match self.route {
            Route::Direct { secret, .. } if text.contains(secret.expose()) => {
                text.replace(secret.expose(), REDACTED)
            }
            _ => text,
        }
    }
}

/// What one request sent, as a refusal record describes it. Never a header.
struct Sent {
    method: String,
    /// The path and query, starting with `/`, without the gateway address or `api_url`.
    path: String,
    credential: String,
    /// The body text sent, with the direct route's token redacted.
    body_text: Option<String>,
    /// The body's full length as sent, `0` with none.
    body_bytes: usize,
}

/// A response that reached this tool, with the request it answers.
struct Reply {
    status: u16,
    /// The parsed body; `null` when it was empty. On a status of 400 or more the direct
    /// route's token is already redacted from every string in it.
    body: Value,
    sent: Sent,
}

/// Send one request and return its reply, or a ready-made failure [`Response`].
fn send(
    link: &mut Link<'_>,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<Reply, Response> {
    let body_text = body.map(|value| value.to_string());
    let mut headers = standard_headers(body_text.as_ref().map(String::len));
    if let Route::Direct { secret, .. } = link.route {
        headers.push(crate::authorization_header(secret));
    }
    let reply = link
        .transport
        .request_via(&link.route, method, path, &headers, body)
        .map_err(|e| {
            failure(
                kind::TRANSPORT_ERROR,
                transport_error_message(&link.route, &e),
                Map::new(),
            )
        })?;
    let sent = Sent {
        method: method.to_string(),
        path: path.to_string(),
        credential: link.credential.to_string(),
        body_bytes: body_text.as_ref().map_or(0, String::len),
        body_text: body_text.map(|text| link.redact(text)),
    };

    if (300..400).contains(&reply.status) {
        let location = reply
            .location
            .clone()
            .unwrap_or_else(|| "<no Location header>".to_string());
        return Err(failure(
            kind::UPSTREAM_ERROR,
            format!(
                "GitHub answered HTTP {} (redirect to {location}); this tool does not follow \
                 redirects from the upstream",
                reply.status
            ),
            Map::new(),
        ));
    }

    let mut parsed: Value = if reply.body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice(&reply.body) {
            Ok(parsed) => parsed,
            Err(e) => {
                let invalid = failure(
                    kind::RESPONSE_INVALID,
                    format!("GitHub's response is not valid JSON: {e}"),
                    Map::new(),
                );
                if reply.status < 400 {
                    return Err(invalid);
                }
                let refused = Reply {
                    status: reply.status,
                    body: Value::Null,
                    sent,
                };
                return Err(with_record(invalid, &refused));
            }
        }
    };
    if reply.status >= 400 {
        if let Route::Direct { secret, .. } = link.route {
            redact_value(&mut parsed, secret.expose());
        }
    }
    Ok(Reply {
        status: reply.status,
        body: parsed,
        sent,
    })
}

fn transport_error_message(route: &Route<'_>, error: &str) -> String {
    match route {
        Route::Gateway => format!("the request to the credential gateway failed: {error}"),
        Route::Direct { base_url, .. } => format!(
            "the direct request to api_url {base_url} failed: {error}; murmur refuses a direct \
             request the entry does not allow before it connects, so check this tool's api_url \
             and that the entry's capabilities.network.allow (and the capsule's) reaches its host"
        ),
    }
}

/// The failure for a GitHub refusal, carrying the record of the request it answers.
fn refusal(reply: &Reply) -> Response {
    with_record(upstream_error(reply.status, &reply.body), reply)
}

/// [`refusal`] with `hint` appended to its message and summary.
fn refusal_with_hint(reply: &Reply, hint: &str) -> Response {
    with_record(
        upstream_error_with_hint(reply.status, &reply.body, hint),
        reply,
    )
}

/// `response` with `data.request`: the record of the request `reply` answers. Taking the reply
/// rather than "the last request sent" is what ties the record to the response the failure
/// reports.
fn with_record(response: Response, reply: &Reply) -> Response {
    with_data(response, "request", request_record(reply))
}

/// `{method, path, credential, status, github_message, errors?, errors_omitted?, body,
/// body_bytes, body_truncated}` for a refused request. No header, no token, no address.
fn request_record(reply: &Reply) -> Value {
    let sent = &reply.sent;
    let message = reply
        .body
        .get("message")
        .and_then(Value::as_str)
        .map(|message| clip_chars(message, MAX_GITHUB_MESSAGE_CHARS));
    let mut record = Map::new();
    record.insert("method".to_string(), json!(sent.method));
    record.insert("path".to_string(), json!(sent.path));
    record.insert("credential".to_string(), json!(sent.credential));
    record.insert("status".to_string(), json!(reply.status));
    record.insert("github_message".to_string(), json!(message));
    let (entries, omitted, _) = github_errors(&reply.body);
    if !entries.is_empty() {
        if omitted > 0 {
            record.insert("errors_omitted".to_string(), json!(omitted));
        }
        record.insert("errors".to_string(), Value::Array(entries));
    }
    let (body, truncated) = match &sent.body_text {
        Some(text) => {
            let kept = cut_at_char_boundary(text, MAX_RECORDED_BODY_BYTES);
            (json!(kept), kept.len() < text.len())
        }
        None => (Value::Null, false),
    };
    record.insert("body".to_string(), body);
    record.insert("body_bytes".to_string(), json!(sent.body_bytes));
    record.insert("body_truncated".to_string(), json!(truncated));
    Value::Object(record)
}

/// The longest prefix of `text` at most `max_bytes` long that ends on a character boundary.
fn cut_at_char_boundary(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Every string in `value` (object keys included) with `secret` replaced by [`REDACTED`].
/// Returns whether anything changed.
fn redact_value(value: &mut Value, secret: &str) -> bool {
    match value {
        Value::String(text) if text.contains(secret) => {
            *text = text.replace(secret, REDACTED);
            true
        }
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |changed, item| redact_value(item, secret) | changed),
        Value::Object(map) => {
            let mut changed = false;
            let entries = std::mem::take(map);
            for (key, mut item) in entries {
                changed |= redact_value(&mut item, secret);
                let key = if key.contains(secret) {
                    changed = true;
                    key.replace(secret, REDACTED)
                } else {
                    key
                };
                map.insert(key, item);
            }
            changed
        }
        _ => false,
    }
}

/// `response` with `secret` replaced by [`REDACTED`] in its summary, its data (every string in
/// the JSON, then the text itself) and every metadata key and value.
fn redact_response(mut response: Response, secret: &str) -> Response {
    if secret.is_empty() {
        return response;
    }
    response.summary = response.summary.replace(secret, REDACTED);
    if let Ok(mut data) = serde_json::from_str::<Value>(&response.data) {
        if redact_value(&mut data, secret) {
            response.data = data.to_string();
        }
    }
    response.data = response.data.replace(secret, REDACTED);
    for (key, value) in &mut response.metadata {
        *key = key.replace(secret, REDACTED);
        *value = value.replace(secret, REDACTED);
    }
    response
}

fn upstream_error(status: u16, body: &Value) -> Response {
    upstream_error_with_hint(status, body, "")
}

/// [`upstream_error`] with `hint` appended to its message and summary.
fn upstream_error_with_hint(status: u16, body: &Value, hint: &str) -> Response {
    let message = body
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("<no message>");
    let (entries, omitted, rendered) = github_errors(body);
    let mut summary = format!("GitHub answered HTTP {status}: {message}");
    let mut extra = Map::new();
    extra.insert("http_status".to_string(), json!(status));
    if !entries.is_empty() {
        let mut list = rendered.join("; ");
        if omitted > 0 {
            list.push_str(&format!("; +{omitted} more"));
            extra.insert("errors_omitted".to_string(), json!(omitted));
        }
        summary.push_str(&format!(" ({list})"));
        extra.insert("errors".to_string(), Value::Array(entries));
    }
    summary.push_str(hint);
    failure(upstream_kind(status, message), summary, extra)
}

/// Most entries of GitHub's `errors` list a failure carries; the rest are only counted.
const MAX_GITHUB_ERRORS: usize = 10;
/// Most characters kept from one string in GitHub's `errors` list, before the `…` marker.
const MAX_GITHUB_ERROR_CHARS: usize = 200;
/// The keys kept from an object entry of GitHub's `errors` list. Every other key is dropped:
/// `value`, for one, can echo back what the request submitted.
const GITHUB_ERROR_KEYS: [&str; 4] = ["resource", "field", "code", "message"];

/// GitHub's `errors` list from a refusal body, sanitized: the kept entries (at most
/// [`MAX_GITHUB_ERRORS`]), how many more survived sanitizing, and each kept entry rendered
/// for the summary. An absent or non-array `errors` gives no entries.
fn github_errors(body: &Value) -> (Vec<Value>, usize, Vec<String>) {
    let Some(list) = body.get("errors").and_then(Value::as_array) else {
        return (Vec::new(), 0, Vec::new());
    };
    let mut surviving = list.iter().filter_map(github_error_entry);
    let mut entries = Vec::new();
    let mut rendered = Vec::new();
    for (entry, text) in surviving.by_ref().take(MAX_GITHUB_ERRORS) {
        entries.push(entry);
        rendered.push(text);
    }
    (entries, surviving.count(), rendered)
}

/// One entry of GitHub's `errors` list, sanitized and rendered, or `None` when nothing in it
/// is kept. A string entry is kept as itself; an object keeps only the string values of
/// [`GITHUB_ERROR_KEYS`].
fn github_error_entry(entry: &Value) -> Option<(Value, String)> {
    match entry {
        Value::String(text) => {
            let text = clip(text);
            Some((json!(text), text))
        }
        Value::Object(object) => {
            let mut kept = Map::new();
            for key in GITHUB_ERROR_KEYS {
                if let Some(text) = object.get(key).and_then(Value::as_str) {
                    kept.insert(key.to_string(), json!(clip(text)));
                }
            }
            if kept.is_empty() {
                return None;
            }
            let text = render_github_error(&kept);
            Some((Value::Object(kept), text))
        }
        _ => None,
    }
}

/// `label: detail`, or whichever of the two exists. The label is `field`, else `resource`.
/// The detail is `code` with ` (<message>)` when `code` is not `custom`, else `message`; a
/// lone `custom` code with neither label nor message renders as `custom`.
fn render_github_error(kept: &Map<String, Value>) -> String {
    let get = |key: &str| kept.get(key).and_then(Value::as_str);
    let label = get("field").or_else(|| get("resource"));
    let message = get("message");
    let detail = match get("code") {
        Some(code) if code != "custom" => Some(match message {
            Some(message) => format!("{code} ({message})"),
            None => code.to_string(),
        }),
        _ => message.map(str::to_string),
    };
    match (label, detail) {
        (Some(label), Some(detail)) => format!("{label}: {detail}"),
        (Some(label), None) => label.to_string(),
        (None, Some(detail)) => detail,
        (None, None) => get("code").unwrap_or_default().to_string(),
    }
}

/// `text` cut to [`MAX_GITHUB_ERROR_CHARS`] characters, with `…` appended when it was cut.
fn clip(text: &str) -> String {
    clip_chars(text, MAX_GITHUB_ERROR_CHARS)
}

/// `text` cut to `max` characters, with `…` appended when it was cut.
fn clip_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_string(),
    }
}

/// GitHub answers both its primary and its secondary rate limit with a 403 (sometimes a 429)
/// whose message names the limit; any other 403 is a permission refusal.
fn upstream_kind(status: u16, message: &str) -> &'static str {
    match status {
        401 => kind::UPSTREAM_UNAUTHORIZED,
        429 => kind::RATE_LIMITED,
        403 if message.to_ascii_lowercase().contains("rate limit") => kind::RATE_LIMITED,
        403 => kind::UPSTREAM_FORBIDDEN,
        404 => kind::NOT_FOUND,
        _ => kind::UPSTREAM_ERROR,
    }
}

// ── push ──────────────────────────────────────────────────────────────────────

fn push(
    config: &Config,
    repo: &str,
    input: PushInput,
    transport: &mut Link<'_>,
    repo_root: &Path,
) -> Result<Response, Response> {
    let git_dir = local_git_dir(repo_root, &input.repo_path)?;
    // Opened once, here, before any request: this is the one place the push's pack set is read
    // from disk, and every object the walk below needs is served from this same store.
    let store = ObjectStore::open(&git_dir).map_err(store_open_error_response)?;

    let reply = send(transport, "GET", &github::get_repo_path(repo), None)?;
    let (status, repo_body) = (reply.status, &reply.body);
    if status != 200 {
        return Err(refusal(&reply));
    }
    let default_branch = github::default_branch(repo_body)
        .map_err(|e| failure(kind::RESPONSE_INVALID, e, Map::new()))?;

    if input.remote_branch == default_branch && !config.allow_push_default_branch {
        return Err(failure(
            kind::OPERATION_NOT_ALLOWED,
            format!(
                "'{}' is this repo's default branch; set allow_push_default_branch: true on \
                 this tool's config: to push directly to it",
                input.remote_branch
            ),
            Map::new(),
        ));
    }

    if input.force && !config.allow_force_push {
        return Err(failure(
            kind::OPERATION_NOT_ALLOWED,
            "the input asked to force-push, but this tool's config: does not set \
             allow_force_push: true"
                .to_string(),
            Map::new(),
        ));
    }
    let effective_force = input.force && config.allow_force_push;

    let ref_path = github::get_ref_path(repo, &input.remote_branch);
    let reply = send(transport, "GET", &ref_path, None)?;
    let (status, ref_body) = (reply.status, &reply.body);
    let remote_sha = match status {
        200 => Some(
            github::ref_sha(ref_body)
                .map_err(|e| failure(kind::RESPONSE_INVALID, e, Map::new()))?,
        ),
        404 => None,
        _ => return Err(refusal(&reply)),
    };
    let created = remote_sha.is_none();

    let mut on_remote = |sha: &str| -> Result<bool, Response> {
        let reply = send(transport, "GET", &github::get_commit_path(repo, sha), None)?;
        match reply.status {
            200 => Ok(true),
            404 => Ok(false),
            _ => Err(refusal(&reply)),
        }
    };
    let plan = walk::plan_push(
        &store,
        &input.head_sha,
        remote_sha.as_deref(),
        effective_force,
        &mut on_remote,
    )?;

    for blob in &plan.blobs {
        let body = github::create_blob_body(&blob.content);
        let reply = send(
            transport,
            "POST",
            &github::create_blob_path(repo),
            Some(&body),
        )?;
        let (status, response) = (reply.status, &reply.body);
        if status != 201 {
            return Err(refusal(&reply));
        }
        verify_sha(response, &blob.sha)?;
    }
    for tree in &plan.trees {
        let body = github::create_tree_body(&tree.entries);
        let reply = send(
            transport,
            "POST",
            &github::create_tree_path(repo),
            Some(&body),
        )?;
        let (status, response) = (reply.status, &reply.body);
        if status != 201 {
            return Err(refusal(&reply));
        }
        verify_sha(response, &tree.sha)?;
    }
    for commit in &plan.commits {
        let body = github::create_commit_body(&commit.commit);
        let reply = send(
            transport,
            "POST",
            &github::create_commit_path(repo),
            Some(&body),
        )?;
        let (status, response) = (reply.status, &reply.body);
        if status != 201 {
            return Err(refusal(&reply));
        }
        verify_sha(response, &commit.sha)?;
    }

    let reply = if created {
        let body = github::create_ref_body(&input.remote_branch, &input.head_sha);
        send(
            transport,
            "POST",
            &github::create_ref_path(repo),
            Some(&body),
        )?
    } else {
        let body = github::update_ref_body(&input.head_sha, effective_force);
        send(
            transport,
            "PATCH",
            &github::update_ref_path(repo, &input.remote_branch),
            Some(&body),
        )?
    };
    let status = reply.status;
    if status == 409 || status == 422 {
        return Err(with_record(
            failure(
                kind::CONFLICT,
                "GitHub refused the ref update as a non-fast-forward; the remote branch moved"
                    .to_string(),
                Map::new(),
            ),
            &reply,
        ));
    }
    if !(200..300).contains(&status) {
        return Err(refusal(&reply));
    }

    let mut data = Map::new();
    data.insert("ok".to_string(), json!(true));
    data.insert("remote_branch".to_string(), json!(input.remote_branch));
    data.insert("head_sha".to_string(), json!(input.head_sha));
    data.insert("created".to_string(), json!(created));
    data.insert("objects_uploaded".to_string(), json!(plan.object_count()));
    Ok(Response {
        status: OpStatus::Passed,
        summary: format!(
            "pushed {} object(s) to {}:{}",
            plan.object_count(),
            repo,
            input.remote_branch
        ),
        data: Value::Object(data).to_string(),
        metadata: vec![
            ("state_effect".to_string(), "mutate".to_string()),
            (
                "resource_id".to_string(),
                format!("github:{}:branch:{}", repo, input.remote_branch),
            ),
        ],
    })
}

fn verify_sha(response: &Value, expected: &str) -> Result<(), Response> {
    let actual = github::created_sha(response)
        .map_err(|e| failure(kind::RESPONSE_INVALID, e, Map::new()))?;
    if actual != expected {
        return Err(failure(
            kind::RESPONSE_INVALID,
            format!(
                "GitHub computed sha {actual} for an object this tool sent as {expected}; \
                 the remote object store would not byte-reproduce the local history"
            ),
            Map::new(),
        ));
    }
    Ok(())
}

/// Map a failure to open the pack set (before any GitHub request was sent) to a `repo_unreadable`
/// response, naming the specific file or size at fault.
fn store_open_error_response(error: PackOpenError) -> Response {
    let message = match error {
        PackOpenError::Alternates(path) => format!(
            "{} is present; this tool does not resolve objects through git alternates",
            path.display()
        ),
        PackOpenError::Unmatched(path) => format!(
            "{} has no matching pack index/data file; a packfile's .pack and .idx must both \
             be present",
            path.display()
        ),
        PackOpenError::Corrupt(path) => {
            format!(
                "{} could not be read as a well-formed pack index or pack data file",
                path.display()
            )
        }
        PackOpenError::TooLarge { observed, ceiling } => format!(
            "the pack files under objects/pack total {observed} bytes, exceeding this tool's \
             {ceiling}-byte ceiling; refusing to read them into memory"
        ),
    };
    failure(kind::REPO_UNREADABLE, message, Map::new())
}

impl From<PlanError> for Response {
    fn from(error: PlanError) -> Self {
        match error {
            PlanError::Unreadable(message) => failure(kind::REPO_UNREADABLE, message, Map::new()),
            PlanError::Signed(sha) => failure(
                kind::INVALID_INPUT,
                format!(
                    "commit {sha} carries a gpgsig header (a GPG or SSH signature) and is not on \
                     GitHub yet; this tool cannot upload a signed commit through GitHub's API, so \
                     the push is refused"
                ),
                Map::new(),
            ),
            PlanError::Gitlink(name) => failure(
                kind::INVALID_INPUT,
                format!("tree entry {name} is a gitlink (a submodule); pushing a gitlink is not supported"),
                Map::new(),
            ),
            PlanError::Corrupt(sha) => failure(
                kind::REPO_UNREADABLE,
                format!("object {sha} could not be read as a well-formed git object"),
                Map::new(),
            ),
            PlanError::NotFastForward => failure(
                kind::CONFLICT,
                "the local range does not build on the remote branch's current tip; pass force: \
                 true (and set allow_force_push: true in config:) to overwrite it"
                    .to_string(),
                Map::new(),
            ),
        }
    }
}

/// The git directory of the repository at `repo_path` (a worktree's `.git`, or a bare repo
/// itself), refused as `repo_unreadable` when it has no objects directory.
fn local_git_dir(repo_root: &Path, repo_path: &str) -> Result<PathBuf, Response> {
    let git_dir = resolve_git_dir(&repo_root.join(repo_path));
    if !git_dir.join("objects").is_dir() {
        return Err(failure(
            kind::REPO_UNREADABLE,
            format!(
                "{} is not a readable git repository: it has no objects directory",
                git_dir.display()
            ),
            Map::new(),
        ));
    }
    Ok(git_dir)
}

fn resolve_git_dir(repo_path: &Path) -> PathBuf {
    let dot_git = repo_path.join(".git");
    if dot_git.is_dir() {
        dot_git
    } else {
        repo_path.to_path_buf()
    }
}

// ── fetch ─────────────────────────────────────────────────────────────────────

/// Most commits one fetch rebuilds before refusing: a bound on the requests and memory a single
/// call spends, far above what a branch gains between two fetches.
const MAX_FETCH_COMMITS: usize = 10_000;

/// Objects a fetch has rebuilt and verified, in the order they are written: every tree and blob
/// before the commits, and the remote-tracking ref only after all of them.
struct Fetched<'a> {
    repo: &'a str,
    store: ObjectStore<'a>,
    seen: HashSet<String>,
    contents: Vec<(ObjectKind, String, Vec<u8>)>,
    commits: Vec<(String, Vec<u8>)>,
}

impl Fetched<'_> {
    /// Whether the local repository already holds `sha`. A held commit is taken to have its
    /// whole history, as git itself assumes.
    fn is_local(&self, sha: &str) -> Result<bool, Response> {
        match self.store.read(sha) {
            Ok(_) => Ok(true),
            Err(ReadError::NotFound(_)) => Ok(false),
            Err(ReadError::Corrupt(sha)) => Err(failure(
                kind::REPO_UNREADABLE,
                format!("object {sha} could not be read as a well-formed git object"),
                Map::new(),
            )),
        }
    }

    /// Every commit reachable from `tip` that the local repository lacks, rebuilt from GitHub's
    /// GraphQL history 100 commits at a time.
    fn commits_from(
        &mut self,
        tip: &str,
        transport: &mut Link<'_>,
    ) -> Result<Vec<String>, Response> {
        let mut trees = Vec::new();
        let mut frontier = vec![tip.to_string()];
        while let Some(sha) = frontier.pop() {
            if self.seen.contains(&sha) || self.is_local(&sha)? {
                continue;
            }
            let body = github::commit_history_body(self.repo, &sha);
            let reply = send(transport, "POST", github::GRAPHQL_PATH, Some(&body))?;
            let (status, response) = (reply.status, &reply.body);
            if status != 200 {
                return Err(refusal(&reply));
            }
            if let Some(message) = github::graphql_errors(response) {
                return Err(failure(
                    kind::UPSTREAM_ERROR,
                    format!("GitHub's GraphQL API answered: {message}"),
                    Map::new(),
                ));
            }
            let history = github::parse_commit_history(response).map_err(response_invalid)?;
            if !history.iter().any(|commit| commit.sha == sha) {
                return Err(response_invalid(format!(
                    "GitHub's history for {sha} does not include it"
                )));
            }
            for commit in history {
                if self.seen.contains(&commit.sha) || self.is_local(&commit.sha)? {
                    continue;
                }
                let content = rebuild::rebuild_commit(&commit).map_err(response_invalid)?;
                self.seen.insert(commit.sha.clone());
                frontier.extend(commit.parents.iter().cloned());
                trees.push(commit.tree.clone());
                self.commits.push((commit.sha, content));
                if self.commits.len() > MAX_FETCH_COMMITS {
                    return Err(failure(
                        kind::OPERATION_NOT_ALLOWED,
                        format!(
                            "the branch is more than {MAX_FETCH_COMMITS} commits ahead of this \
                             repository; clone it outside the capsule instead"
                        ),
                        Map::new(),
                    ));
                }
            }
        }
        Ok(trees)
    }

    /// `sha` and everything under it that the local repository lacks. Gitlinks name commits in
    /// another repository and are not followed.
    fn tree(&mut self, sha: &str, transport: &mut Link<'_>) -> Result<(), Response> {
        if !self.seen.insert(sha.to_string()) || self.is_local(sha)? {
            return Ok(());
        }
        let path = github::get_tree_path(self.repo, sha);
        let reply = send(transport, "GET", &path, None)?;
        let (status, response) = (reply.status, &reply.body);
        if status != 200 {
            return Err(refusal(&reply));
        }
        let entries = github::parse_tree_response(response).map_err(response_invalid)?;
        let content = rebuild::encode_tree(&entries).map_err(response_invalid)?;
        let content =
            rebuild::verified(ObjectKind::Tree, sha, content).map_err(response_invalid)?;
        for entry in &entries {
            if entry.is_tree() {
                self.tree(&entry.sha, transport)?;
            } else if !entry.is_gitlink() {
                self.blob(&entry.sha, transport)?;
            }
        }
        self.contents
            .push((ObjectKind::Tree, sha.to_string(), content));
        Ok(())
    }

    fn blob(&mut self, sha: &str, transport: &mut Link<'_>) -> Result<(), Response> {
        if !self.seen.insert(sha.to_string()) || self.is_local(sha)? {
            return Ok(());
        }
        let path = github::get_blob_path(self.repo, sha);
        let reply = send(transport, "GET", &path, None)?;
        let (status, response) = (reply.status, &reply.body);
        if status != 200 {
            return Err(refusal(&reply));
        }
        let content = github::parse_blob_response(response).map_err(response_invalid)?;
        let content =
            rebuild::verified(ObjectKind::Blob, sha, content).map_err(response_invalid)?;
        self.contents
            .push((ObjectKind::Blob, sha.to_string(), content));
        Ok(())
    }
}

fn fetch(
    repo: &str,
    input: FetchInput,
    transport: &mut Link<'_>,
    repo_root: &Path,
) -> Result<Response, Response> {
    let git_dir = local_git_dir(repo_root, &input.repo_path)?;
    let store = ObjectStore::open(&git_dir).map_err(store_open_error_response)?;

    let branch = match input.branch {
        Some(branch) => branch,
        None => {
            let reply = send(transport, "GET", &github::get_repo_path(repo), None)?;
            let (status, repo_body) = (reply.status, &reply.body);
            if status != 200 {
                return Err(refusal(&reply));
            }
            let branch = github::default_branch(repo_body).map_err(response_invalid)?;
            if !input::is_valid_ref_name(&branch) {
                return Err(response_invalid(format!(
                    "GitHub's default branch {branch:?} is not a valid ref name"
                )));
            }
            branch
        }
    };

    let reply = send(transport, "GET", &github::get_ref_path(repo, &branch), None)?;
    let (status, ref_body) = (reply.status, &reply.body);
    let tip = match status {
        200 => github::ref_sha(ref_body).map_err(response_invalid)?,
        404 => {
            return Err(with_record(
                failure(
                    kind::NOT_FOUND,
                    format!("{} has no branch '{branch}'", repo),
                    Map::new(),
                ),
                &reply,
            ))
        }
        _ => return Err(refusal(&reply)),
    };

    let mut fetched = Fetched {
        repo,
        store,
        seen: HashSet::new(),
        contents: Vec::new(),
        commits: Vec::new(),
    };
    for tree in fetched.commits_from(&tip, transport)? {
        fetched.tree(&tree, transport)?;
    }

    let objects = fetched.contents.len() + fetched.commits.len();
    let written = fetched
        .contents
        .iter()
        .map(|(kind, sha, content)| (*kind, sha, content))
        .chain(
            fetched
                .commits
                .iter()
                .map(|(sha, content)| (ObjectKind::Commit, sha, content)),
        );
    for (object_kind, sha, content) in written {
        write::write_loose(&git_dir, object_kind, sha, content).map_err(|e| {
            failure(
                kind::REPO_UNWRITABLE,
                format!(
                    "could not write {} {sha} into {}: {e}",
                    object_kind.as_str(),
                    git_dir.display()
                ),
                Map::new(),
            )
        })?;
    }

    let remote_ref = format!("refs/remotes/{}/{branch}", input.remote);
    let previous = write::read_ref(&git_dir, &remote_ref);
    if previous.as_deref() != Some(tip.as_str()) {
        write::write_ref(&git_dir, &remote_ref, &tip).map_err(|e| {
            failure(
                kind::REPO_UNWRITABLE,
                format!(
                    "could not update {remote_ref} in {}: {e}",
                    git_dir.display()
                ),
                Map::new(),
            )
        })?;
    }

    let mut data = Map::new();
    data.insert("ok".to_string(), json!(true));
    data.insert("branch".to_string(), json!(branch));
    data.insert("remote_ref".to_string(), json!(remote_ref));
    data.insert("head_sha".to_string(), json!(tip));
    data.insert("previous_sha".to_string(), json!(previous));
    data.insert("objects_written".to_string(), json!(objects));
    Ok(Response {
        status: OpStatus::Passed,
        summary: if previous.as_deref() == Some(tip.as_str()) {
            format!("{remote_ref} is already at {}", short(&tip))
        } else {
            format!(
                "fetched {objects} object(s); {remote_ref} is now at {}",
                short(&tip)
            )
        },
        data: Value::Object(data).to_string(),
        metadata: vec![
            ("state_effect".to_string(), "read".to_string()),
            (
                "resource_id".to_string(),
                format!("github:{}:branch:{branch}", repo),
            ),
        ],
    })
}

fn response_invalid(message: String) -> Response {
    failure(kind::RESPONSE_INVALID, message, Map::new())
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

// ── pull requests ────────────────────────────────────────────────────────────

/// The text of a pull request body, and the `body_file` path it was read from (`None` for an
/// inline `body`). A file is read here, so before the op's first request.
fn resolve_body(
    source: Option<BodySource>,
    repo_root: &Path,
) -> Result<(Option<String>, Option<String>), Response> {
    match source {
        None => Ok((None, None)),
        Some(BodySource::Inline(text)) => Ok((Some(text), None)),
        Some(BodySource::File(path)) => {
            let text = read_body_file(repo_root, &path)?;
            Ok((Some(text), Some(path)))
        }
    }
}

/// The bytes of `path` (relative to `repo_root`, already shape-checked by
/// [`input::check_body_file_path`]) as text, or an `invalid_input` failure naming the path when
/// it is missing, not a regular file, over [`MAX_BODY_FILE_BYTES`], empty, or not UTF-8. The
/// size comes from metadata, before anything is read.
fn read_body_file(repo_root: &Path, path: &str) -> Result<String, Response> {
    let refuse = |message: String| failure(kind::INVALID_INPUT, message, Map::new());
    let over_limit = |size: u64| {
        refuse(format!(
            "body_file {path:?} is {size} bytes, over the 1 MiB limit ({MAX_BODY_FILE_BYTES} \
             bytes) for a PR body file"
        ))
    };
    let full = repo_root.join(path);
    let metadata = fs::metadata(&full).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            refuse(format!(
                "body_file {path:?} does not exist in the work folder"
            ))
        } else {
            refuse(format!("body_file {path:?} cannot be read: {e}"))
        }
    })?;
    if !metadata.is_file() {
        return Err(refuse(format!("body_file {path:?} is not a regular file")));
    }
    if metadata.len() > MAX_BODY_FILE_BYTES {
        return Err(over_limit(metadata.len()));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    fs::File::open(&full)
        .and_then(|file| file.take(MAX_BODY_FILE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|e| refuse(format!("body_file {path:?} cannot be read: {e}")))?;
    if bytes.len() as u64 > MAX_BODY_FILE_BYTES {
        return Err(over_limit(bytes.len() as u64));
    }
    if bytes.is_empty() {
        return Err(refuse(format!("body_file {path:?} is empty")));
    }
    String::from_utf8(bytes).map_err(|e| {
        refuse(format!(
            "body_file {path:?} is not valid UTF-8: the first invalid byte sequence starts at \
             byte offset {}",
            e.utf8_error().valid_up_to()
        ))
    })
}

/// The first byte offset at which `sent` and `stored` differ, or the shorter length when one
/// is a prefix of the other.
fn first_difference(sent: &[u8], stored: &[u8]) -> usize {
    sent.iter()
        .zip(stored)
        .position(|(a, b)| a != b)
        .unwrap_or(sent.len().min(stored.len()))
}

/// `Ok` when the body GitHub stored (`pr.body`, `null` read as `""`) is byte for byte the body
/// sent from `body_file`; otherwise a `body_mismatch` failure. The PR exists either way.
fn verify_body(pr: &github::PullRequest, sent: &str, body_file: &str) -> Result<(), Response> {
    if pr.body == sent {
        return Ok(());
    }
    let at = first_difference(sent.as_bytes(), pr.body.as_bytes());
    let mut extra = Map::new();
    extra.insert("number".to_string(), json!(pr.number));
    extra.insert("url".to_string(), json!(pr.url));
    extra.insert("body_file".to_string(), json!(body_file));
    extra.insert("sent_bytes".to_string(), json!(sent.len()));
    extra.insert("stored_bytes".to_string(), json!(pr.body.len()));
    extra.insert("first_difference".to_string(), json!(at));
    Err(failure(
        kind::BODY_MISMATCH,
        format!(
            "PR #{} exists at {}, but the body GitHub stored is not the body sent from body_file \
             {body_file:?}: sent {} bytes, stored {} bytes, first difference at byte {at}; \
             retry with pr_edit {{number: {}, body_file: {body_file:?}}} before relying on it",
            pr.number,
            pr.url,
            sent.len(),
            pr.body.len(),
            pr.number
        ),
        extra,
    ))
}

/// Add the verified `body_file` keys to a success `data`.
fn insert_body_file_keys(data: &mut Map<String, Value>, body_file: &str, sent: &str) {
    data.insert("body_file".to_string(), json!(body_file));
    data.insert("body_bytes".to_string(), json!(sent.len()));
    data.insert("body_verified".to_string(), json!(true));
}

/// The summary fragment for a verified `body_file` body.
fn body_file_summary(body_file: &str, sent: &str) -> String {
    format!("body from {body_file} ({} bytes, verified)", sent.len())
}

fn pr_create(
    config: &Config,
    repo: &str,
    input: PrCreateInput,
    transport: &mut Link<'_>,
    repo_root: &Path,
) -> Result<Response, Response> {
    if let Some((owner, _)) = input.head.split_once(':') {
        if owner != repo_owner(repo) {
            return Err(failure(
                kind::REPO_NOT_ALLOWED,
                format!(
                    "head '{}' names a fork outside the pinned repo {}; this tool's entry may \
                     only touch {}",
                    input.head, repo, repo
                ),
                Map::new(),
            ));
        }
    }

    let (text, body_file) = resolve_body(input.body, repo_root)?;
    let body = crate::footer::apply(text.as_deref(), config.pr_footer.as_deref());

    let request_body = github::create_pr_body(
        &input.title,
        body.as_deref(),
        &input.head,
        &input.base,
        input.draft,
    );
    let reply = send(
        transport,
        "POST",
        &github::create_pr_path(repo),
        Some(&request_body),
    )?;
    let (status, response) = (reply.status, &reply.body);
    if status != 201 {
        return Err(refusal(&reply));
    }
    let pr = github::parse_pull_request(response)
        .map_err(|e| failure(kind::RESPONSE_INVALID, e, Map::new()))?;

    let mut data = Map::new();
    data.insert("ok".to_string(), json!(true));
    data.insert("number".to_string(), json!(pr.number));
    data.insert("url".to_string(), json!(pr.url));
    data.insert("head_sha".to_string(), json!(pr.head_sha));
    let mut summary = format!("opened PR #{} on {}", pr.number, repo);
    if let (Some(path), Some(sent)) = (body_file.as_deref(), body.as_deref()) {
        verify_body(&pr, sent, path)?;
        insert_body_file_keys(&mut data, path, sent);
        summary.push_str(&format!("; {}", body_file_summary(path, sent)));
    }
    Ok(Response {
        status: OpStatus::Passed,
        summary,
        data: Value::Object(data).to_string(),
        metadata: vec![
            ("state_effect".to_string(), "mutate".to_string()),
            (
                "resource_id".to_string(),
                format!("github:{}:pr:{}", repo, pr.number),
            ),
        ],
    })
}

/// Change an open or closed PR's title, body or both with one `PATCH`.
fn pr_edit(
    config: &Config,
    repo: &str,
    input: PrEditInput,
    transport: &mut Link<'_>,
    repo_root: &Path,
) -> Result<Response, Response> {
    let (text, body_file) = resolve_body(input.body, repo_root)?;
    let body = text
        .as_deref()
        .and_then(|text| crate::footer::apply(Some(text), config.pr_footer.as_deref()));

    let request_body = github::edit_pr_body(input.title.as_deref(), body.as_deref());
    let reply = send(
        transport,
        "PATCH",
        &github::get_pr_path(repo, input.number),
        Some(&request_body),
    )?;
    let (status, response) = (reply.status, &reply.body);
    if status != 200 {
        return Err(refusal(&reply));
    }
    let pr = github::parse_pull_request(response)
        .map_err(|e| failure(kind::RESPONSE_INVALID, e, Map::new()))?;

    let mut data = Map::new();
    data.insert("ok".to_string(), json!(true));
    data.insert("number".to_string(), json!(pr.number));
    data.insert("url".to_string(), json!(pr.url));
    data.insert("head_sha".to_string(), json!(pr.head_sha));
    data.insert("state".to_string(), json!(pr.state));
    let mut changed = Vec::new();
    if input.title.is_some() {
        changed.push("title".to_string());
    }
    match (body_file.as_deref(), body.as_deref()) {
        (Some(path), Some(sent)) => {
            verify_body(&pr, sent, path)?;
            insert_body_file_keys(&mut data, path, sent);
            changed.push(body_file_summary(path, sent));
        }
        (None, Some(_)) => changed.push("body".to_string()),
        _ => {}
    }
    Ok(Response {
        status: OpStatus::Passed,
        summary: format!(
            "edited PR #{} on {}: {}",
            pr.number,
            repo,
            changed.join(", ")
        ),
        data: Value::Object(data).to_string(),
        metadata: vec![
            ("state_effect".to_string(), "mutate".to_string()),
            (
                "resource_id".to_string(),
                format!("github:{}:pr:{}", repo, pr.number),
            ),
        ],
    })
}

/// The token permission the reviews request needs.
const REVIEWS_NEED: &str = "Pull requests: read";
/// The token permission the check-runs request needs.
const CHECKS_NEED: &str = "Checks: read";

/// `pr_view`: the pull request, then its reviews, then its head commit's check runs. Only the
/// pull request is essential; a reviews or check-runs request that fails for any reason leaves
/// that field `null` and adds an entry to `missing` (see [`optional_get`]).
fn pr_view(repo: &str, input: PrViewInput, transport: &mut Link<'_>) -> Result<Response, Response> {
    let reply = send(
        transport,
        "GET",
        &github::get_pr_path(repo, input.number),
        None,
    )?;
    let (status, response) = (reply.status, &reply.body);
    if status != 200 {
        return Err(refusal(&reply));
    }
    let pr = github::parse_pull_request(response)
        .map_err(|e| failure(kind::RESPONSE_INVALID, e, Map::new()))?;

    let mut missing = Vec::new();
    let reviews = optional_get(
        transport,
        &github::reviews_path(repo, input.number),
        "reviews",
        REVIEWS_NEED,
        &mut missing,
    )
    .map(|body| {
        let reviews: Vec<Value> = body
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|review| {
                json!({
                    "user": review.get("user").and_then(|u| u.get("login")).cloned().unwrap_or(Value::Null),
                    "state": review.get("state").cloned().unwrap_or(Value::Null),
                })
            })
            .collect();
        Value::Array(reviews)
    })
    .unwrap_or(Value::Null);

    let checks = optional_get(
        transport,
        &github::check_runs_path(repo, &pr.head_sha),
        "checks",
        CHECKS_NEED,
        &mut missing,
    )
    .map(|body| {
        let checks: Vec<Value> = body
            .get("check_runs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|check| {
                json!({
                    "name": check.get("name").cloned().unwrap_or(Value::Null),
                    "status": check.get("status").cloned().unwrap_or(Value::Null),
                    "conclusion": check.get("conclusion").cloned().unwrap_or(Value::Null),
                })
            })
            .collect();
        Value::Array(checks)
    })
    .unwrap_or(Value::Null);

    let mut summary = format!("PR #{} is {}", pr.number, pr.state);
    if !missing.is_empty() {
        let parts: Vec<String> = missing.iter().map(missing_summary).collect();
        summary.push_str(&format!("; missing {}", parts.join(", ")));
    }

    let mut data = Map::new();
    data.insert("ok".to_string(), json!(true));
    data.insert("number".to_string(), json!(pr.number));
    data.insert("state".to_string(), json!(pr.state));
    data.insert("title".to_string(), json!(pr.title));
    data.insert("body".to_string(), json!(pr.body));
    data.insert("url".to_string(), json!(pr.url));
    data.insert("head_ref".to_string(), json!(pr.head_ref));
    data.insert("base_ref".to_string(), json!(pr.base_ref));
    data.insert("draft".to_string(), json!(pr.draft));
    data.insert("mergeable".to_string(), json!(pr.mergeable));
    data.insert("mergeable_state".to_string(), json!(pr.mergeable_state));
    data.insert("head_sha".to_string(), json!(pr.head_sha));
    data.insert("checks".to_string(), checks);
    data.insert("reviews".to_string(), reviews);
    data.insert("missing".to_string(), Value::Array(missing));
    Ok(Response {
        status: OpStatus::Passed,
        summary,
        data: Value::Object(data).to_string(),
        metadata: vec![
            ("state_effect".to_string(), "read".to_string()),
            (
                "resource_id".to_string(),
                format!("github:{}:pr:{}", repo, pr.number),
            ),
        ],
    })
}

/// One GET whose failure leaves `field` absent instead of failing the call. A 200 gives its
/// parsed body. Any other outcome gives `None` and pushes onto `missing` the entry
/// `{field, error_kind, message, http_status?, needs}`, whose kind, message and status are read
/// back out of the failure this request would have returned had it been essential: a
/// transport error, redirect or unparsable body from [`send`], else [`upstream_error`]. GitHub's
/// `errors` list stays rendered inside `message` and is not copied into the entry.
fn optional_get(
    transport: &mut Link<'_>,
    path: &str,
    field: &str,
    needs: &str,
    missing: &mut Vec<Value>,
) -> Option<Value> {
    let failed = match send(transport, "GET", path, None) {
        Ok(reply) if reply.status == 200 => return Some(reply.body),
        Ok(reply) => upstream_error(reply.status, &reply.body),
        Err(failed) => failed,
    };
    let failed: Value = serde_json::from_str(&failed.data).unwrap_or(Value::Null);
    let mut entry = Map::new();
    entry.insert("field".to_string(), json!(field));
    for key in ["error_kind", "message", "http_status"] {
        if let Some(value) = failed.get(key) {
            entry.insert(key.to_string(), value.clone());
        }
    }
    entry.insert("needs".to_string(), json!(needs));
    missing.push(Value::Object(entry));
    None
}

/// A `missing` entry as the summary names it: `<field> (HTTP <status>, needs <needs>)`, or
/// `<field> (<error_kind>, needs <needs>)` when the failure carried no HTTP status.
fn missing_summary(entry: &Value) -> String {
    let text = |key: &str| entry.get(key).and_then(Value::as_str).unwrap_or_default();
    let cause = match entry.get("http_status").and_then(Value::as_u64) {
        Some(status) => format!("HTTP {status}"),
        None => text("error_kind").to_string(),
    };
    format!("{} ({cause}, needs {})", text("field"), text("needs"))
}

fn pr_list(repo: &str, input: PrListInput, transport: &mut Link<'_>) -> Result<Response, Response> {
    let path = github::list_prs_path(
        repo,
        input.state.as_deref(),
        input.head.as_deref(),
        input.base.as_deref(),
    );
    let reply = send(transport, "GET", &path, None)?;
    let (status, response) = (reply.status, &reply.body);
    if status != 200 {
        return Err(refusal(&reply));
    }
    let prs: Vec<Value> = response
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|item| github::parse_pull_request(item).ok())
        .map(|pr| {
            json!({
                "number": pr.number,
                "state": pr.state,
                "title": pr.title,
                "head_ref": pr.head_ref,
                "base_ref": pr.base_ref,
            })
        })
        .collect();

    let mut data = Map::new();
    data.insert("ok".to_string(), json!(true));
    data.insert("prs".to_string(), json!(prs));
    Ok(Response {
        status: OpStatus::Passed,
        summary: format!("{} pull request(s) on {}", prs.len(), repo),
        data: Value::Object(data).to_string(),
        metadata: vec![
            ("state_effect".to_string(), "read".to_string()),
            ("resource_id".to_string(), format!("github:{}:pulls", repo)),
        ],
    })
}

fn pr_merge(
    config: &Config,
    repo: &str,
    input: PrMergeInput,
    transport: &mut Link<'_>,
) -> Result<Response, Response> {
    if !config.allow_merge {
        return Err(failure(
            kind::OPERATION_NOT_ALLOWED,
            "this tool's config: does not set allow_merge: true".to_string(),
            Map::new(),
        ));
    }
    let method = match &input.method {
        None => config.merge_methods.first().copied().ok_or_else(|| {
            failure(
                kind::OPERATION_NOT_ALLOWED,
                "this tool's config: lists no merge_methods".to_string(),
                Map::new(),
            )
        })?,
        Some(name) => MergeMethod::parse(name).ok_or_else(|| {
            failure(
                kind::INVALID_INPUT,
                format!("\"method\" must be one of merge, squash, rebase, got {name:?}"),
                Map::new(),
            )
        })?,
    };
    if !config.merge_methods.contains(&method) {
        return Err(failure(
            kind::OPERATION_NOT_ALLOWED,
            format!(
                "'{}' is not in this tool's config: merge_methods",
                method.as_str()
            ),
            Map::new(),
        ));
    }

    let reply = send(
        transport,
        "GET",
        &github::get_pr_path(repo, input.number),
        None,
    )?;
    let (status, pr_body) = (reply.status, &reply.body);
    if status != 200 {
        return Err(refusal(&reply));
    }
    let pr = github::parse_pull_request(pr_body)
        .map_err(|e| failure(kind::RESPONSE_INVALID, e, Map::new()))?;

    if let Some(identity) = &config.commit_identity {
        if method != MergeMethod::Rebase {
            return merge_as_identity(config, repo, identity, method, &input, &pr, transport);
        }
    }

    let composed = trailer::compose(
        method,
        &pr.title,
        &pr.body,
        input.message.as_deref(),
        config.merge_trailer.as_deref(),
    );

    let merge_body = github::merge_pr_body(
        method.as_str(),
        &input.expected_head_sha,
        None,
        composed.commit_message.as_deref(),
    );
    let reply = send(
        transport,
        "PUT",
        &github::merge_pr_path(repo, input.number),
        Some(&merge_body),
    )?;
    let (status, response) = (reply.status, &reply.body);
    if status == 409 {
        return Err(with_record(
            failure(
                kind::HEAD_MOVED,
                "the pull request's head moved since it was read; refresh and retry".to_string(),
                Map::new(),
            ),
            &reply,
        ));
    }
    if status == 405 {
        return Err(with_record(
            failure(
                kind::NOT_MERGEABLE,
                "GitHub reports this pull request is not mergeable".to_string(),
                Map::new(),
            ),
            &reply,
        ));
    }
    if status != 200 {
        return Err(refusal(&reply));
    }

    let merged = response
        .get("merged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let merge_sha = response
        .get("sha")
        .and_then(Value::as_str)
        .map(str::to_string);

    let mut data = Map::new();
    data.insert("ok".to_string(), json!(true));
    data.insert("merged".to_string(), json!(merged));
    data.insert("merge_sha".to_string(), json!(merge_sha));
    data.insert("trailer".to_string(), json!(composed.trailer));
    if config.commit_identity.is_some() {
        // Only a rebase reaches GitHub's merge endpoint with an identity configured, and the
        // identity never applies to it.
        data.insert("identity".to_string(), Value::Null);
    }
    Ok(Response {
        status: OpStatus::Passed,
        summary: format!(
            "merged PR #{} on {} via {}",
            pr.number,
            repo,
            method.as_str()
        ),
        data: Value::Object(data).to_string(),
        metadata: vec![
            ("state_effect".to_string(), "mutate".to_string()),
            (
                "resource_id".to_string(),
                format!("github:{}:pr:{}", repo, pr.number),
            ),
        ],
    })
}

/// Appended to a refused base-branch update on the identity path, whose usual cause is branch
/// protection that only GitHub's own merge satisfies.
const PROTECTED_BASE_HINT: &str = "; a protected base branch refuses a commit this tool builds \
     itself — unset commit_identity to let GitHub merge as the token owner";

/// A `merge` or `squash` with `config.commit_identity` set: build the commit through the Git
/// Data API from GitHub's own test merge, authored and committed as `identity`, then
/// fast-forward the base branch to it. A squash first force-moves the PR's head branch to the
/// squashed commit, so the head stays reachable from the base and GitHub records the PR as
/// merged rather than closed.
///
/// Every check on the PR runs before the first request after the PR read, and no ref is
/// written until the commit exists.
fn merge_as_identity(
    config: &Config,
    repo: &str,
    identity: &CommitIdentity,
    method: MergeMethod,
    input: &PrMergeInput,
    pr: &github::PullRequest,
    transport: &mut Link<'_>,
) -> Result<Response, Response> {
    let number = pr.number;
    if pr.state != "open" {
        return Err(failure(
            kind::NOT_MERGEABLE,
            format!(
                "PR #{number} is {}, not open; only an open PR can be merged",
                pr.state
            ),
            Map::new(),
        ));
    }
    if pr.head_repo.as_deref() != Some(repo) {
        return Err(failure(
            kind::REPO_NOT_ALLOWED,
            format!(
                "PR #{number}'s head branch is in {}, not the pinned repo {}; a commit this tool \
                 builds can only merge a head branch in the pinned repo",
                pr.head_repo.as_deref().unwrap_or("an unknown repository"),
                repo
            ),
            Map::new(),
        ));
    }
    if pr.head_sha != input.expected_head_sha {
        return Err(failure(
            kind::HEAD_MOVED,
            format!(
                "PR #{number}'s head is {}, not the expected {}; the pull request's head moved \
                 since it was read; refresh and retry",
                pr.head_sha, input.expected_head_sha
            ),
            Map::new(),
        ));
    }
    match pr.mergeable {
        None => {
            return Err(failure(
                kind::NOT_MERGEABLE,
                format!(
                    "GitHub is still computing whether PR #{number} is mergeable; run pr_merge \
                     again in a few seconds"
                ),
                Map::new(),
            ))
        }
        Some(false) => {
            return Err(failure(
                kind::NOT_MERGEABLE,
                format!("GitHub reports PR #{number} is not mergeable"),
                Map::new(),
            ))
        }
        Some(true) => {}
    }
    let Some(test_merge) = pr.merge_commit_sha.as_deref() else {
        return Err(response_invalid(format!(
            "GitHub's response for PR #{number} has no merge_commit_sha to build the merge from"
        )));
    };
    if method == MergeMethod::Squash {
        match pr.default_branch.as_deref() {
            Some(default) if default == pr.head_ref => {
                return Err(failure(
                    kind::OPERATION_NOT_ALLOWED,
                    format!(
                        "a squash with commit_identity rewrites the head branch, and PR \
                         #{number}'s head '{}' is the default branch",
                        pr.head_ref
                    ),
                    Map::new(),
                ))
            }
            Some(_) => {}
            None => {
                return Err(response_invalid(format!(
                    "GitHub's response for PR #{number} has no base.repo.default_branch, so a \
                     squash cannot tell whether rewriting its head branch is safe"
                )))
            }
        }
    }

    let reply = send(
        transport,
        "GET",
        &github::get_commit_path(repo, test_merge),
        None,
    )?;
    let (status, commit_body) = (reply.status, &reply.body);
    if status != 200 {
        return Err(refusal(&reply));
    }
    let merged = github::parse_git_commit(commit_body).map_err(response_invalid)?;
    let [base_tip, merged_head] = merged.parents.as_slice() else {
        return Err(stale_test_merge(number));
    };
    if *merged_head != pr.head_sha {
        return Err(stale_test_merge(number));
    }

    let message = trailer::built_message(
        method,
        trailer::PrText {
            number,
            owner: repo_owner(repo),
            head_ref: &pr.head_ref,
            title: &pr.title,
            body: &pr.body,
        },
        input.message.as_deref(),
        config.merge_trailer.as_deref(),
    );
    let parents: Vec<&str> = match method {
        MergeMethod::Squash => vec![base_tip],
        _ => vec![base_tip, &pr.head_sha],
    };
    let commit_request =
        github::create_built_commit_body(&message, &merged.tree, &parents, identity);
    let reply = send(
        transport,
        "POST",
        &github::create_commit_path(repo),
        Some(&commit_request),
    )?;
    let (status, created) = (reply.status, &reply.body);
    if status != 201 {
        return Err(refusal(&reply));
    }
    let built = github::created_sha(created).map_err(response_invalid)?;

    if method == MergeMethod::Squash {
        move_head_to_squash(repo, pr, &built, transport)?;
        fast_forward_base(repo, pr, method, &built, transport)
            .map_err(|response| with_data(response, "head_sha", json!(built)))?;
    } else {
        fast_forward_base(repo, pr, method, &built, transport)?;
    }

    let mut data = Map::new();
    data.insert("ok".to_string(), json!(true));
    data.insert("merged".to_string(), json!(true));
    data.insert("merge_sha".to_string(), json!(built));
    data.insert("trailer".to_string(), json!(config.merge_trailer));
    data.insert(
        "identity".to_string(),
        json!({ "name": identity.name, "email": identity.email }),
    );
    Ok(Response {
        status: OpStatus::Passed,
        summary: format!(
            "merged PR #{number} on {} via {} as {} <{}>",
            repo,
            method.as_str(),
            identity.name,
            identity.email
        ),
        data: Value::Object(data).to_string(),
        metadata: vec![
            ("state_effect".to_string(), "mutate".to_string()),
            (
                "resource_id".to_string(),
                format!("github:{}:pr:{number}", repo),
            ),
        ],
    })
}

fn stale_test_merge(number: u64) -> Response {
    failure(
        kind::CONFLICT,
        format!(
            "GitHub's test merge for PR #{number} is out of date (it does not merge the PR's \
             current head into its base); run pr_merge again"
        ),
        Map::new(),
    )
}

/// Point the PR's head branch at the squashed commit, after checking it still holds the head
/// that was squashed.
fn move_head_to_squash(
    repo: &str,
    pr: &github::PullRequest,
    squashed: &str,
    transport: &mut Link<'_>,
) -> Result<(), Response> {
    let ref_path = github::get_ref_path(repo, &pr.head_ref);
    let reply = send(transport, "GET", &ref_path, None)?;
    let (status, body) = (reply.status, &reply.body);
    if status != 200 {
        return Err(refusal(&reply));
    }
    let current = github::ref_sha(body).map_err(response_invalid)?;
    if current != pr.head_sha {
        return Err(failure(
            kind::HEAD_MOVED,
            format!(
                "the head branch '{}' is at {current}, not PR #{}'s head {}; the pull \
                 request's head moved since it was read; refresh and retry",
                pr.head_ref, pr.number, pr.head_sha
            ),
            Map::new(),
        ));
    }
    let reply = send(
        transport,
        "PATCH",
        &github::update_ref_path(repo, &pr.head_ref),
        Some(&github::update_ref_body(squashed, true)),
    )?;
    if !(200..300).contains(&reply.status) {
        return Err(refusal(&reply));
    }
    Ok(())
}

/// Fast-forward the base branch to the built commit.
fn fast_forward_base(
    repo: &str,
    pr: &github::PullRequest,
    method: MergeMethod,
    built: &str,
    transport: &mut Link<'_>,
) -> Result<(), Response> {
    let reply = send(
        transport,
        "PATCH",
        &github::update_ref_path(repo, &pr.base_ref),
        Some(&github::update_ref_body(built, false)),
    )?;
    let (status, body) = (reply.status, &reply.body);
    if (200..300).contains(&status) {
        return Ok(());
    }
    let message = body
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if status == 422 && message.to_ascii_lowercase().contains("fast forward") {
        let moved = format!(
            "the base branch '{}' moved since GitHub computed the merge for PR #{}, and nothing \
             was merged",
            pr.base_ref, pr.number
        );
        let message = match method {
            MergeMethod::Squash => format!(
                "{moved}; the PR's head branch '{}' now holds the squashed commit {built}, with \
                 the same change — run pr_merge again with expected_head_sha {built}",
                pr.head_ref
            ),
            _ => format!("{moved}; run pr_merge again"),
        };
        return Err(with_record(
            failure(kind::CONFLICT, message, Map::new()),
            &reply,
        ));
    }
    Err(refusal_with_hint(&reply, PROTECTED_BASE_HINT))
}

/// `response` with `key` added to its `data` object.
fn with_data(mut response: Response, key: &str, value: Value) -> Response {
    if let Ok(Value::Object(mut data)) = serde_json::from_str::<Value>(&response.data) {
        data.insert(key.to_string(), value);
        response.data = Value::Object(data).to_string();
    }
    response
}

fn gateway_missing_message() -> String {
    format!(
        "this tool's entry binds no credential gateway, so there is nowhere to send the \
         request; add gateway: {{endpoint: {}, api_key: {}}} to the tool-github entry \
         in the capsule manifest and store the token with mur config set -g {} <token>",
        crate::SUGGESTED_ENDPOINT,
        crate::SUGGESTED_KEY_REFERENCE,
        crate::SUGGESTED_CREDENTIAL
    )
}

/// A failure: `data` is `{"ok":false,"error_kind":…,"message":…}` plus the kind's extra
/// fields, `summary` is the message, and nothing is written.
fn failure(error_kind: &str, message: impl Into<String>, extra: Map<String, Value>) -> Response {
    let message = message.into();
    let mut data = Map::new();
    data.insert("ok".to_string(), json!(false));
    data.insert("error_kind".to_string(), json!(error_kind));
    data.insert("message".to_string(), json!(message));
    data.extend(extra);
    let status = if error_kind == kind::INVALID_INPUT {
        OpStatus::Failed
    } else {
        OpStatus::Error
    };
    Response {
        status,
        summary: message,
        data: Value::Object(data).to_string(),
        metadata: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(response: &Response) -> Value {
        serde_json::from_str(&response.data).unwrap()
    }

    fn validation_failed(errors: Value) -> Response {
        upstream_error(
            422,
            &json!({"message": "Validation Failed", "errors": errors}),
        )
    }

    #[test]
    fn the_observed_422_names_the_refused_field() {
        let response = validation_failed(
            json!([{"resource": "PullRequest", "field": "head", "code": "invalid"}]),
        );
        assert_eq!(
            response.summary,
            "GitHub answered HTTP 422: Validation Failed (head: invalid)"
        );
        assert_eq!(response.status, OpStatus::Error);
        assert!(response.metadata.is_empty());
        let value = data(&response);
        assert_eq!(value["ok"], json!(false));
        assert_eq!(value["error_kind"], json!("upstream_error"));
        assert_eq!(value["http_status"], json!(422));
        assert_eq!(value["message"], json!(response.summary));
        assert_eq!(
            value["errors"],
            json!([{"resource": "PullRequest", "field": "head", "code": "invalid"}])
        );
        assert!(value.get("errors_omitted").is_none());
    }

    #[test]
    fn no_surviving_error_list_gives_the_plain_text() {
        let cases = [
            (
                500,
                json!({"message": "Server Error"}),
                "GitHub answered HTTP 500: Server Error",
            ),
            (
                422,
                json!({"message": "Validation Failed"}),
                "GitHub answered HTTP 422: Validation Failed",
            ),
            (
                422,
                json!({"message": "Validation Failed", "errors": []}),
                "GitHub answered HTTP 422: Validation Failed",
            ),
            (
                422,
                json!({"message": "Validation Failed", "errors": "nope"}),
                "GitHub answered HTTP 422: Validation Failed",
            ),
            (
                422,
                json!({"message": "Validation Failed", "errors": [42, null, {"value": "x"}]}),
                "GitHub answered HTTP 422: Validation Failed",
            ),
            (502, Value::Null, "GitHub answered HTTP 502: <no message>"),
        ];
        for (code, body, expected) in cases {
            let response = upstream_error(code, &body);
            assert_eq!(response.summary, expected, "{body}");
            let value = data(&response);
            assert_eq!(value["message"], json!(expected));
            assert_eq!(value["http_status"], json!(code));
            assert!(value.get("errors").is_none(), "{body}");
            assert!(value.get("errors_omitted").is_none(), "{body}");
        }
    }

    #[test]
    fn each_entry_renders_by_the_label_and_detail_rules() {
        let cases = [
            (
                json!([{"resource": "PullRequest", "code": "custom",
                        "message": "A pull request already exists for acme:feature-x."}]),
                "(PullRequest: A pull request already exists for acme:feature-x.)",
            ),
            (
                json!([{"resource": "Issue", "field": "title", "code": "missing_field"},
                       {"resource": "Issue", "field": "base", "code": "invalid"}]),
                "(title: missing_field; base: invalid)",
            ),
            (
                json!([{"field": "head", "code": "invalid", "message": "head sha can't be blank"}]),
                "(head: invalid (head sha can't be blank))",
            ),
            (
                json!(["Head ref must be a branch"]),
                "(Head ref must be a branch)",
            ),
            (json!([{"code": "invalid"}]), "(invalid)"),
            (
                json!([{"resource": "PullRequest", "code": "custom"}]),
                "(PullRequest)",
            ),
            (json!([{"code": "custom"}]), "(custom)"),
        ];
        for (errors, suffix) in cases {
            let response = validation_failed(errors.clone());
            assert!(
                response
                    .summary
                    .ends_with(&format!("Validation Failed {suffix}")),
                "{errors} gave {:?}",
                response.summary
            );
        }
    }

    #[test]
    fn a_string_entry_is_kept_as_that_string() {
        let value = data(&validation_failed(json!(["Head ref must be a branch"])));
        assert_eq!(value["errors"], json!(["Head ref must be a branch"]));
    }

    #[test]
    fn only_the_four_string_keys_survive_an_object_entry() {
        let value = data(&validation_failed(json!([
            {"resource": "PullRequest", "field": "title", "code": "invalid",
             "value": "submitted", "documentation_url": "https://example.invalid/x"},
            {"resource": 7, "field": null, "code": ["invalid"], "message": "kept"},
            {"value": "submitted"},
        ])));
        assert_eq!(
            value["errors"],
            json!([
                {"resource": "PullRequest", "field": "title", "code": "invalid"},
                {"message": "kept"},
            ])
        );
        assert!(!value.to_string().contains("submitted"));
        assert!(!value.to_string().contains("example.invalid"));
    }

    #[test]
    fn more_than_ten_entries_keep_ten_and_count_the_rest() {
        let errors: Vec<Value> = (0..13)
            .map(|i| json!({"field": format!("f{i}"), "code": "invalid"}))
            .collect();
        let response = validation_failed(Value::Array(errors));
        assert!(
            response.summary.ends_with("; f9: invalid; +3 more)"),
            "{:?}",
            response.summary
        );
        assert!(response
            .summary
            .contains("Validation Failed (f0: invalid; f1: invalid;"));
        let value = data(&response);
        let expected: Vec<Value> = (0..10)
            .map(|i| json!({"field": format!("f{i}"), "code": "invalid"}))
            .collect();
        assert_eq!(value["errors"], Value::Array(expected));
        assert_eq!(value["errors_omitted"], json!(3));
    }

    #[test]
    fn dropped_entries_do_not_count_toward_the_cap_or_the_omitted_count() {
        let mut errors: Vec<Value> = vec![json!(42), json!({"value": "x"})];
        errors.extend((0..11).map(|i| json!({"field": format!("f{i}"), "code": "invalid"})));
        let value = data(&validation_failed(Value::Array(errors)));
        assert_eq!(value["errors"].as_array().unwrap().len(), 10);
        assert_eq!(value["errors"][0]["field"], json!("f0"));
        assert_eq!(value["errors_omitted"], json!(1));
    }

    #[test]
    fn a_long_string_is_cut_to_two_hundred_chars_with_a_marker() {
        let response = validation_failed(json!([{"code": "custom", "message": "x".repeat(500)}]));
        let kept = format!("{}…", "x".repeat(200));
        assert_eq!(
            response.summary,
            format!("GitHub answered HTTP 422: Validation Failed ({kept})")
        );
        assert_eq!(
            data(&response)["errors"],
            json!([{"code": "custom", "message": kept}])
        );
    }

    #[test]
    fn the_cut_counts_chars_and_never_splits_a_multibyte_char() {
        // 199 ASCII chars, then multi-byte chars straddling the 200-char boundary.
        let text = format!("{}é€😀tail", "a".repeat(199));
        let kept = format!("{}é…", "a".repeat(199));
        let value = data(&validation_failed(json!([text])));
        assert_eq!(value["errors"], json!([kept]));
        assert_eq!(clip(&text).chars().count(), 201);

        let exact = format!("{}é", "a".repeat(199));
        assert_eq!(clip(&exact), exact);
    }

    #[test]
    fn the_error_list_never_changes_the_error_kind() {
        let rate = upstream_error(
            403,
            &json!({"message": "API rate limit exceeded for user ID 1.",
                    "errors": [{"code": "invalid"}]}),
        );
        assert_eq!(data(&rate)["error_kind"], json!("rate_limited"));
        assert!(rate.summary.ends_with(" (invalid)"), "{:?}", rate.summary);

        let unauthorized = upstream_error(
            401,
            &json!({"message": "Bad credentials", "errors": [{"code": "invalid"}]}),
        );
        assert_eq!(
            data(&unauthorized)["error_kind"],
            json!("upstream_unauthorized")
        );
        assert!(
            unauthorized.summary.ends_with(" (invalid)"),
            "{:?}",
            unauthorized.summary
        );
    }

    #[test]
    fn a_secret_and_a_route_never_format_the_value() {
        let secret = Secret::new("ghp_fakeGlobexValue0123456789");
        assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");
        let route = Route::Direct {
            base_url: "http://127.0.0.1:2",
            secret: &secret,
        };
        let shown = format!("{route:?}");
        assert!(!shown.contains("ghp_fakeGlobexValue0123456789"), "{shown}");
        assert_eq!(secret.expose(), "ghp_fakeGlobexValue0123456789");
    }

    #[test]
    fn redaction_reaches_keys_values_and_metadata() {
        let secret = "ghp_fakeGlobexValue0123456789";
        let response = Response {
            status: OpStatus::Error,
            summary: format!("a {secret} b"),
            data: json!({"k": [format!("x{secret}")], format!("key{secret}"): 1}).to_string(),
            metadata: vec![(format!("m{secret}"), format!("v{secret}"))],
        };
        let redacted = redact_response(response, secret);
        assert_eq!(redacted.summary, "a [redacted] b");
        assert_eq!(
            data(&redacted),
            json!({"k": ["x[redacted]"], "key[redacted]": 1})
        );
        assert_eq!(
            redacted.metadata,
            vec![("m[redacted]".to_string(), "v[redacted]".to_string())]
        );
    }

    #[test]
    fn the_body_cut_lands_on_a_character_boundary() {
        assert_eq!(cut_at_char_boundary("abc", 4096), "abc");
        let text = format!("{}€", "a".repeat(4095));
        assert_eq!(cut_at_char_boundary(&text, 4096), "a".repeat(4095));
        let text = format!("{}é", "a".repeat(4094));
        assert_eq!(cut_at_char_boundary(&text, 4096), text);
    }

    #[test]
    fn first_difference_is_the_offset_or_the_shorter_length() {
        assert_eq!(first_difference(b"abc", b"abd"), 2);
        assert_eq!(first_difference(b"abc", b"ab"), 2);
        assert_eq!(first_difference(b"ab", b"abc"), 2);
        assert_eq!(first_difference(b"abc", b""), 0);
        assert_eq!(first_difference(b"xbc", b"abc"), 0);
    }
}

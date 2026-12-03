//! Host-target scenarios for one entry spanning several repository owners: which credential
//! and route each call takes, the redaction of a token read from the environment, and the
//! `request` record a GitHub refusal carries. Driven through `ops::run_with_env` with a fake
//! transport that records the route of every request.

use std::cell::Cell;
use std::path::Path;

use serde_json::{json, Value};
use tool_github::git::test_fixture::Fixture;
use tool_github::ops::{self, HttpReply, Response, Route, Transport};

const TWO_OWNERS: &str = r#"{"config_version":1,"repos":["acme/widgets","globex/gadgets"],"owners":{"globex":"GLOBEX_GITHUB_PAT"},"api_url":"http://127.0.0.1:2"}"#;
const SINGLE: &str = r#"{"config_version":1,"repo":"acme/widgets"}"#;
const GATEWAY: &str = "http://127.0.0.1:1";
const API_URL: &str = "http://127.0.0.1:2";
const VALUE: &str = "ghp_fakeGlobexValue0123456789";
const VARIABLE: &str = "GLOBEX_GITHUB_PAT";

/// An environment lookup, as `ops::run_with_env` takes it.
type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

fn env(name: &str) -> Option<String> {
    (name == VARIABLE).then(|| VALUE.to_string())
}

fn no_env(_: &str) -> Option<String> {
    None
}

fn panicking_env(name: &str) -> Option<String> {
    panic!("the environment lookup must not be called, but was asked for {name}")
}

/// One scripted reply.
#[derive(Clone)]
enum Scripted {
    Json(u16, Value),
    Raw(u16, Vec<u8>),
    Redirect(u16, String),
    Fail(String),
}

fn ok(body: Value) -> Scripted {
    Scripted::Json(200, body)
}

fn status(code: u16, body: Value) -> Scripted {
    Scripted::Json(code, body)
}

/// One request as the transport saw it, route included.
#[derive(Debug, Clone, PartialEq)]
struct Sent {
    /// `None` for the gateway route, `Some(base_url)` for a direct one.
    direct_to: Option<String>,
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Option<Value>,
}

/// A fake GitHub: replies in the scripted order and records each request with its route.
struct RouteFake {
    scripted: Vec<Scripted>,
    sent: Vec<Sent>,
}

impl RouteFake {
    fn new(scripted: Vec<Scripted>) -> Self {
        Self {
            scripted: scripted.into_iter().rev().collect(),
            sent: Vec::new(),
        }
    }
}

impl Transport for RouteFake {
    fn request(
        &mut self,
        method: &str,
        path: &str,
        _headers: &[(String, String)],
        _body: Option<&Value>,
    ) -> Result<HttpReply, String> {
        panic!("ops sends every request through request_via, not request ({method} {path})")
    }

    fn request_via(
        &mut self,
        route: &Route<'_>,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        body: Option<&Value>,
    ) -> Result<HttpReply, String> {
        self.sent.push(Sent {
            direct_to: match route {
                Route::Gateway => None,
                Route::Direct { base_url, .. } => Some(base_url.to_string()),
            },
            method: method.to_string(),
            path: path.to_string(),
            headers: headers.to_vec(),
            body: body.cloned(),
        });
        let next = self
            .scripted
            .pop()
            .unwrap_or_else(|| panic!("fake ran out of scripted replies at {method} {path}"));
        match next {
            Scripted::Json(status, body) => Ok(HttpReply {
                status,
                location: None,
                body: body.to_string().into_bytes(),
            }),
            Scripted::Raw(status, body) => Ok(HttpReply {
                status,
                location: None,
                body,
            }),
            Scripted::Redirect(status, location) => Ok(HttpReply {
                status,
                location: Some(location),
                body: Vec::new(),
            }),
            Scripted::Fail(message) => Err(message),
        }
    }
}

/// A transport that knows only `request`, as every test fake written before 0.12.0 does.
struct GatewayOnly {
    called: usize,
}

impl Transport for GatewayOnly {
    fn request(
        &mut self,
        _method: &str,
        _path: &str,
        _headers: &[(String, String)],
        _body: Option<&Value>,
    ) -> Result<HttpReply, String> {
        self.called += 1;
        Ok(HttpReply {
            status: 200,
            location: None,
            body: b"[]".to_vec(),
        })
    }
}

fn run(
    config: &str,
    gateway: Option<&str>,
    data: &str,
    fake: &mut dyn Transport,
    lookup: Lookup,
) -> Response {
    ops::run_with_env(gateway, Some(config), data, fake, Path::new("."), lookup)
}

fn data(response: &Response) -> Value {
    serde_json::from_str(&response.data).unwrap()
}

fn pr_json(number: u64, repo: &str, sha: &str) -> Value {
    json!({
        "number": number,
        "html_url": format!("https://github.com/{repo}/pull/{number}"),
        "state": "open",
        "mergeable": true,
        "title": "Add feature",
        "body": "does the thing",
        "user": {"login": "someone"},
        "head": {"sha": sha, "ref": "feature-x"},
        "base": {"ref": "main"},
    })
}

fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

fn pr_view_replies(repo: &str) -> Vec<Scripted> {
    vec![
        ok(pr_json(7, repo, &sha('a'))),
        ok(json!([])),
        ok(json!({"check_runs": []})),
    ]
}

/// Every place `text` could surface in a result.
fn assert_absent(response: &Response, text: &str) {
    assert!(
        !response.summary.contains(text),
        "summary holds {text:?}: {}",
        response.summary
    );
    assert!(
        !response.data.contains(text),
        "data holds {text:?}: {}",
        response.data
    );
    for (key, value) in &response.metadata {
        assert!(
            !key.contains(text) && !value.contains(text),
            "metadata holds {text:?}: {key}={value}"
        );
    }
}

fn metadata(response: &Response, key: &str) -> Option<String> {
    response
        .metadata
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.clone())
}

fn header<'a>(sent: &'a Sent, name: &str) -> Option<&'a str> {
    sent.headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

// ── 1. a mapped owner goes direct ─────────────────────────────────────────────

#[test]
fn a_mapped_owner_goes_direct_with_its_token_and_never_to_the_gateway() {
    let mut fake = RouteFake::new(pr_view_replies("globex/gadgets"));
    let response = run(
        TWO_OWNERS,
        Some(GATEWAY),
        r#"{"op":"pr_view","repo":"globex/gadgets","number":7}"#,
        &mut fake,
        &env,
    );
    let value = data(&response);
    assert_eq!(value["ok"], json!(true), "{value}");
    assert_eq!(response.status, ops::OpStatus::Passed);
    assert_eq!(fake.sent.len(), 3);
    let mut expected_headers = ops::standard_headers(None);
    expected_headers.push(("authorization".to_string(), format!("Bearer {VALUE}")));
    for sent in &fake.sent {
        assert_eq!(sent.direct_to.as_deref(), Some(API_URL), "{sent:?}");
        assert!(sent.path.starts_with("/repos/globex/gadgets/"), "{sent:?}");
        assert_eq!(sent.headers, expected_headers, "{sent:?}");
    }
    assert_eq!(fake.sent[0].path, "/repos/globex/gadgets/pulls/7");
    assert_absent(&response, VALUE);
}

#[test]
fn a_mapped_owner_needs_no_gateway() {
    let mut fake = RouteFake::new(vec![ok(json!([]))]);
    let response = run(
        TWO_OWNERS,
        None,
        r#"{"op":"pr_list","repo":"globex/gadgets"}"#,
        &mut fake,
        &env,
    );
    assert_eq!(data(&response)["ok"], json!(true));
    assert_eq!(fake.sent[0].direct_to.as_deref(), Some(API_URL));
    assert_eq!(fake.sent[0].path, "/repos/globex/gadgets/pulls");
}

#[test]
fn graphql_on_the_direct_route_goes_to_api_url_slash_graphql() {
    let fx = Fixture::new();
    fx.write_file("a.txt", b"one");
    let _ = fx.commit("first");
    let tip = sha('b');
    let mut fake = RouteFake::new(vec![
        ok(json!({"object": {"sha": tip}})),
        status(502, json!({"message": "Bad Gateway"})),
    ]);
    let response = ops::run_with_env(
        Some(GATEWAY),
        Some(TWO_OWNERS),
        r#"{"op":"fetch","repo":"globex/gadgets","branch":"main"}"#,
        &mut fake,
        &fx.git_dir(),
        &env,
    );
    assert_eq!(fake.sent.len(), 2);
    assert_eq!(fake.sent[1].direct_to.as_deref(), Some(API_URL));
    assert_eq!(fake.sent[1].path, "/graphql");
    assert_eq!(fake.sent[1].method, "POST");
    let value = data(&response);
    assert_eq!(value["request"]["path"], json!("/graphql"));
    assert_eq!(value["request"]["credential"], json!(VARIABLE));
}

#[test]
fn the_default_transport_method_refuses_a_direct_request_without_sending() {
    let mut transport = GatewayOnly { called: 0 };
    let response = run(
        TWO_OWNERS,
        Some(GATEWAY),
        r#"{"op":"pr_list","repo":"globex/gadgets"}"#,
        &mut transport,
        &env,
    );
    assert_eq!(transport.called, 0);
    assert_eq!(data(&response)["error_kind"], json!("transport_error"));
    assert_absent(&response, VALUE);
}

#[test]
fn a_direct_transport_error_names_api_url_and_network_allow_with_no_record() {
    let mut fake = RouteFake::new(vec![Scripted::Fail("connection refused".to_string())]);
    let response = run(
        TWO_OWNERS,
        Some(GATEWAY),
        r#"{"op":"pr_list","repo":"globex/gadgets"}"#,
        &mut fake,
        &env,
    );
    let value = data(&response);
    assert_eq!(value["error_kind"], json!("transport_error"));
    let message = value["message"].as_str().unwrap();
    assert!(message.contains("connection refused"), "{message}");
    assert!(message.contains("api_url"), "{message}");
    assert!(message.contains(API_URL), "{message}");
    assert!(message.contains("capabilities.network.allow"), "{message}");
    assert!(value.get("request").is_none());
}

// ── 2. an unmapped owner goes through the gateway ─────────────────────────────

#[test]
fn an_unmapped_owner_goes_through_the_gateway_and_never_reads_the_environment() {
    let calls = Cell::new(0);
    let counting = |name: &str| {
        calls.set(calls.get() + 1);
        env(name)
    };
    let mut fake = RouteFake::new(pr_view_replies("acme/widgets"));
    let response = run(
        TWO_OWNERS,
        Some(GATEWAY),
        r#"{"op":"pr_view","repo":"acme/widgets","number":7}"#,
        &mut fake,
        &counting,
    );
    assert_eq!(data(&response)["ok"], json!(true));
    assert_eq!(calls.get(), 0, "the lookup was called");
    assert_eq!(fake.sent.len(), 3);
    for sent in &fake.sent {
        assert_eq!(sent.direct_to, None, "{sent:?}");
        assert!(sent.path.starts_with("/repos/acme/widgets/"), "{sent:?}");
        assert_eq!(sent.headers, ops::standard_headers(None));
        assert_eq!(header(sent, "authorization"), None);
    }
}

// ── 3. no mapping and no default ─────────────────────────────────────────────

#[test]
fn an_unmapped_owner_with_no_gateway_is_credential_missing_naming_both_remedies() {
    let mut fake = RouteFake::new(vec![]);
    let response = run(
        TWO_OWNERS,
        None,
        r#"{"op":"pr_list","repo":"acme/widgets"}"#,
        &mut fake,
        &env,
    );
    let value = data(&response);
    assert_eq!(value["error_kind"], json!("credential_missing"));
    assert_eq!(response.status, ops::OpStatus::Error);
    let message = value["message"].as_str().unwrap();
    assert!(message.contains("owner 'acme'"), "{message}");
    assert!(message.contains("owners: {acme: <VARIABLE>}"), "{message}");
    assert!(message.contains("gateway:"), "{message}");
    assert!(fake.sent.is_empty());
    assert!(value.get("request").is_none());
    assert_eq!(response.summary, message);
}

#[test]
fn an_unmapped_owner_with_a_malformed_gateway_is_credential_missing() {
    let mut fake = RouteFake::new(vec![]);
    let response = run(
        TWO_OWNERS,
        Some("not-a-url"),
        r#"{"op":"pr_list","repo":"acme/widgets"}"#,
        &mut fake,
        &env,
    );
    assert_eq!(data(&response)["error_kind"], json!("credential_missing"));
    assert!(fake.sent.is_empty());
}

// ── 4. the mapped variable is missing ────────────────────────────────────────

#[test]
fn a_mapped_variable_unset_empty_or_blank_is_credential_missing_with_nothing_sent() {
    let blank = |_: &str| Some("   ".to_string());
    let empty = |_: &str| Some(String::new());
    let lookups: [Lookup; 3] = [&no_env, &blank, &empty];
    for lookup in lookups {
        let mut fake = RouteFake::new(vec![]);
        let response = run(
            TWO_OWNERS,
            Some(GATEWAY),
            r#"{"op":"pr_list","repo":"globex/gadgets"}"#,
            &mut fake,
            lookup,
        );
        let value = data(&response);
        assert_eq!(value["error_kind"], json!("credential_missing"));
        assert_eq!(response.status, ops::OpStatus::Error);
        let message = value["message"].as_str().unwrap();
        assert!(message.contains("owner 'globex'"), "{message}");
        assert!(message.contains(VARIABLE), "{message}");
        assert!(message.contains("capabilities.env.allow"), "{message}");
        assert!(message.contains("mur run"), "{message}");
        assert!(fake.sent.is_empty(), "nothing is sent");
    }
}

#[test]
fn run_without_an_environment_finds_no_mapped_variable() {
    let mut fake = RouteFake::new(vec![]);
    let response = ops::run(
        Some(GATEWAY),
        Some(TWO_OWNERS),
        r#"{"op":"pr_list","repo":"globex/gadgets"}"#,
        &mut fake,
        Path::new("."),
    );
    assert_eq!(data(&response)["error_kind"], json!("credential_missing"));
    assert!(fake.sent.is_empty());
}

// ── 5. redaction ─────────────────────────────────────────────────────────────

#[test]
fn a_token_github_echoes_in_a_refusal_is_redacted() {
    let mut fake = RouteFake::new(vec![status(
        422,
        json!({
            "message": format!("Validation Failed for {VALUE}"),
            "errors": [{"resource": "PullRequest", "field": "head", "code": "custom",
                        "message": format!("token {VALUE} cannot do that")}],
        }),
    )]);
    let response = run(
        TWO_OWNERS,
        Some(GATEWAY),
        r#"{"op":"pr_create","repo":"globex/gadgets","title":"t","head":"feature-x","base":"main"}"#,
        &mut fake,
        &env,
    );
    assert_absent(&response, VALUE);
    let value = data(&response);
    assert!(
        response.summary.contains("[redacted]"),
        "{}",
        response.summary
    );
    assert_eq!(
        value["request"]["github_message"],
        json!("Validation Failed for [redacted]")
    );
    assert_eq!(
        value["errors"][0]["message"],
        json!("token [redacted] cannot do that")
    );
    assert_eq!(value["request"]["credential"], json!(VARIABLE));
}

#[test]
fn a_token_in_the_callers_request_body_is_redacted_from_the_record() {
    let mut fake = RouteFake::new(vec![status(422, json!({"message": "Validation Failed"}))]);
    let input = json!({"op": "pr_create", "repo": "globex/gadgets", "title": "t",
                       "body": format!("leaked {VALUE} here"), "head": "feature-x", "base": "main"});
    let response = run(
        TWO_OWNERS,
        Some(GATEWAY),
        &input.to_string(),
        &mut fake,
        &env,
    );
    // The value did go out in the request body the caller asked for.
    let sent = fake.sent[0].body.as_ref().unwrap().to_string();
    assert!(sent.contains(VALUE));
    assert_absent(&response, VALUE);
    let value = data(&response);
    let record = &value["request"];
    assert_eq!(record["credential"], json!(VARIABLE));
    assert_eq!(
        record["body"],
        json!(sent.replace(VALUE, "[redacted]")),
        "{record}"
    );
    assert_eq!(record["body_bytes"], json!(sent.len()));
    assert_eq!(record["body_truncated"], json!(false));
}

#[test]
fn a_token_in_a_successful_result_is_redacted() {
    let mut pr = pr_json(7, "globex/gadgets", &sha('a'));
    pr["title"] = json!(format!("title {VALUE}"));
    pr["body"] = json!(format!("body {VALUE}"));
    let mut fake = RouteFake::new(vec![ok(pr), ok(json!([])), ok(json!({"check_runs": []}))]);
    let response = run(
        TWO_OWNERS,
        Some(GATEWAY),
        r#"{"op":"pr_view","repo":"globex/gadgets","number":7}"#,
        &mut fake,
        &env,
    );
    assert_absent(&response, VALUE);
    let value = data(&response);
    assert_eq!(value["title"], json!("title [redacted]"));
    assert_eq!(value["body"], json!("body [redacted]"));
}

#[test]
fn a_token_straddling_the_message_cut_leaves_no_fragment() {
    let message = format!("{}{VALUE}", "m".repeat(990));
    let mut fake = RouteFake::new(vec![status(500, json!({ "message": message }))]);
    let response = run(
        TWO_OWNERS,
        Some(GATEWAY),
        r#"{"op":"pr_list","repo":"globex/gadgets"}"#,
        &mut fake,
        &env,
    );
    for start in 0..=VALUE.len() - 8 {
        assert_absent(&response, &VALUE[start..start + 8]);
    }
    let recorded = data(&response)["request"]["github_message"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(recorded, format!("{}[redacted]", "m".repeat(990)));
}

// ── 6. the record on a 422 ───────────────────────────────────────────────────

#[test]
fn a_refused_pr_create_carries_the_exact_request_record() {
    let mut fake = RouteFake::new(vec![status(
        422,
        json!({"message": "Validation Failed",
               "errors": [{"resource": "PullRequest", "field": "head", "code": "invalid"}]}),
    )]);
    let response = run(
        SINGLE,
        Some(GATEWAY),
        r#"{"op":"pr_create","title":"Add feature","body":"does the thing","head":"feature-x","base":"main"}"#,
        &mut fake,
        &panicking_env,
    );
    let sent = fake.sent[0].body.as_ref().unwrap().to_string();
    let value = data(&response);
    assert_eq!(
        value["request"],
        json!({
            "method": "POST",
            "path": "/repos/acme/widgets/pulls",
            "credential": "gateway",
            "status": 422,
            "github_message": "Validation Failed",
            "errors": [{"resource": "PullRequest", "field": "head", "code": "invalid"}],
            "body": sent,
            "body_bytes": sent.len(),
            "body_truncated": false,
        })
    );
    // Every 0.11.0 key is as it was; `request` is the one addition.
    let keys: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "error_kind",
            "errors",
            "http_status",
            "message",
            "ok",
            "request"
        ]
    );
    assert_eq!(value["ok"], json!(false));
    assert_eq!(value["error_kind"], json!("upstream_error"));
    assert_eq!(value["http_status"], json!(422));
    assert_eq!(
        value["message"],
        json!("GitHub answered HTTP 422: Validation Failed (head: invalid)")
    );
    assert_eq!(
        value["errors"],
        json!([{"resource": "PullRequest", "field": "head", "code": "invalid"}])
    );
    assert_eq!(value["request"]["status"], value["http_status"]);
    assert!(response.metadata.is_empty());
    // No header and no gateway address in the record.
    let record = value["request"].to_string();
    for (name, header_value) in &fake.sent[0].headers {
        // `content-length` equals `body_bytes` by design, and `application/json` is too generic
        // to test for; every other header value must be absent.
        if name != "content-length" && header_value != "application/json" {
            assert!(!record.contains(header_value.as_str()), "{header_value}");
        }
    }
    assert!(!record.contains("127.0.0.1"));
}

#[test]
fn errors_omitted_reaches_the_record_when_the_top_level_carries_it() {
    let errors: Vec<Value> = (0..12)
        .map(|i| json!({"field": format!("f{i}"), "code": "invalid"}))
        .collect();
    let mut fake = RouteFake::new(vec![status(
        422,
        json!({"message": "Validation Failed", "errors": errors}),
    )]);
    let response = run(
        SINGLE,
        Some(GATEWAY),
        r#"{"op":"pr_list"}"#,
        &mut fake,
        &no_env,
    );
    let value = data(&response);
    assert_eq!(value["errors_omitted"], json!(2));
    assert_eq!(value["request"]["errors_omitted"], json!(2));
    assert_eq!(value["request"]["errors"], value["errors"]);
}

#[test]
fn a_long_github_message_is_cut_to_a_thousand_chars_in_the_record() {
    let mut fake = RouteFake::new(vec![status(500, json!({"message": "é".repeat(1500)}))]);
    let response = run(
        SINGLE,
        Some(GATEWAY),
        r#"{"op":"pr_list"}"#,
        &mut fake,
        &no_env,
    );
    let value = data(&response);
    assert_eq!(
        value["request"]["github_message"],
        json!(format!("{}…", "é".repeat(1000)))
    );
}

// ── 7. truncation ────────────────────────────────────────────────────────────

#[test]
fn a_long_request_body_is_cut_at_4096_bytes_on_a_character_boundary() {
    // Pad until a 3-byte character straddles byte 4096 of the JSON text sent.
    let (input, text) = (3900..4100)
        .map(|pad| {
            let body = format!("{}{}", "a".repeat(pad), "€".repeat(100));
            let request =
                tool_github::github::create_pr_body("t", Some(&body), "feature-x", "main", false);
            (body, request.to_string())
        })
        .find(|(_, text)| !text.is_char_boundary(4096) && !text.is_char_boundary(4095))
        .expect("some padding puts a character across the cut");
    let mut fake = RouteFake::new(vec![status(422, json!({"message": "Validation Failed"}))]);
    let call = json!({"op": "pr_create", "title": "t", "body": input, "head": "feature-x",
                      "base": "main"});
    let response = run(SINGLE, Some(GATEWAY), &call.to_string(), &mut fake, &no_env);
    assert_eq!(
        fake.sent[0].body.as_ref().unwrap().to_string(),
        text,
        "the text sent is the text measured"
    );
    let record = data(&response)["request"].clone();
    let kept = record["body"].as_str().unwrap();
    assert!(kept.len() <= 4096);
    assert_eq!(
        kept.len(),
        4094,
        "cut back to the start of the straddling character"
    );
    assert!(text.starts_with(kept));
    assert_eq!(record["body_truncated"], json!(true));
    assert_eq!(record["body_bytes"], json!(text.len()));
}

#[test]
fn a_refused_get_records_no_body() {
    let mut fake = RouteFake::new(vec![status(404, json!({"message": "Not Found"}))]);
    let response = run(
        SINGLE,
        Some(GATEWAY),
        r#"{"op":"pr_view","number":7}"#,
        &mut fake,
        &no_env,
    );
    let value = data(&response);
    assert_eq!(value["error_kind"], json!("not_found"));
    assert_eq!(
        value["request"],
        json!({
            "method": "GET",
            "path": "/repos/acme/widgets/pulls/7",
            "credential": "gateway",
            "status": 404,
            "github_message": "Not Found",
            "body": null,
            "body_bytes": 0,
            "body_truncated": false,
        })
    );
}

#[test]
fn the_record_keeps_the_query_as_sent() {
    let mut fake = RouteFake::new(vec![status(403, json!({"message": "Forbidden"}))]);
    let response = run(
        SINGLE,
        Some(GATEWAY),
        r#"{"op":"pr_list","state":"closed"}"#,
        &mut fake,
        &no_env,
    );
    let value = data(&response);
    assert_eq!(value["request"]["path"], json!(fake.sent[0].path));
    assert!(fake.sent[0].path.contains('?'), "{}", fake.sent[0].path);
}

// ── 8. no record unless GitHub refused ───────────────────────────────────────

fn assert_no_record(response: &Response) {
    let value = data(response);
    assert!(value.get("request").is_none(), "{value}");
}

#[test]
fn success_carries_no_record() {
    let mut fake = RouteFake::new(vec![ok(json!([]))]);
    let response = run(
        SINGLE,
        Some(GATEWAY),
        r#"{"op":"pr_list"}"#,
        &mut fake,
        &no_env,
    );
    assert_eq!(data(&response)["ok"], json!(true));
    assert_no_record(&response);
}

#[test]
fn tolerated_pr_view_misses_keep_their_shape_and_add_no_record() {
    let mut fake = RouteFake::new(vec![
        ok(pr_json(7, "acme/widgets", &sha('a'))),
        status(
            403,
            json!({"message": "Resource not accessible by integration"}),
        ),
        status(500, json!({"message": "Server Error"})),
    ]);
    let response = run(
        SINGLE,
        Some(GATEWAY),
        r#"{"op":"pr_view","number":7}"#,
        &mut fake,
        &no_env,
    );
    let value = data(&response);
    assert_eq!(value["ok"], json!(true));
    assert_no_record(&response);
    for entry in value["missing"].as_array().unwrap() {
        let keys: Vec<&str> = entry
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            ["error_kind", "field", "http_status", "message", "needs"]
        );
    }
}

#[test]
fn a_pr_view_refused_on_its_pull_request_records_that_request() {
    let mut fake = RouteFake::new(vec![status(401, json!({"message": "Bad credentials"}))]);
    let response = run(
        SINGLE,
        Some(GATEWAY),
        r#"{"op":"pr_view","number":7}"#,
        &mut fake,
        &no_env,
    );
    let value = data(&response);
    assert_eq!(value["error_kind"], json!("upstream_unauthorized"));
    assert_eq!(
        value["request"]["path"],
        json!("/repos/acme/widgets/pulls/7")
    );
    assert_eq!(value["request"]["status"], value["http_status"]);
}

#[test]
fn local_refusals_carry_no_record() {
    let merge_off = r#"{"config_version":1,"repo":"acme/widgets"}"#;
    let cases = [
        (SINGLE, r#"{"op":"pr_view"}"#, "invalid_input"),
        (
            SINGLE,
            r#"{"op":"pr_create","title":"t","head":"evil:feature","base":"main"}"#,
            "repo_not_allowed",
        ),
        (
            merge_off,
            &format!(
                r#"{{"op":"pr_merge","number":1,"expected_head_sha":"{}"}}"#,
                sha('a')
            ) as &str,
            "operation_not_allowed",
        ),
    ];
    for (config, input, kind) in cases {
        let mut fake = RouteFake::new(vec![]);
        let response = run(config, Some(GATEWAY), input, &mut fake, &no_env);
        assert_eq!(data(&response)["error_kind"], json!(kind), "{input}");
        assert!(fake.sent.is_empty(), "{input}");
        assert_no_record(&response);
    }
}

#[test]
fn a_redirect_carries_no_record() {
    let mut fake = RouteFake::new(vec![Scripted::Redirect(
        301,
        "https://elsewhere.invalid/".to_string(),
    )]);
    let response = run(
        SINGLE,
        Some(GATEWAY),
        r#"{"op":"pr_list"}"#,
        &mut fake,
        &no_env,
    );
    assert_eq!(data(&response)["error_kind"], json!("upstream_error"));
    assert_no_record(&response);
}

#[test]
fn a_transport_error_carries_no_record() {
    let mut fake = RouteFake::new(vec![Scripted::Fail("refused".to_string())]);
    let response = run(
        SINGLE,
        Some(GATEWAY),
        r#"{"op":"pr_list"}"#,
        &mut fake,
        &no_env,
    );
    let value = data(&response);
    assert_eq!(value["error_kind"], json!("transport_error"));
    assert_eq!(
        value["message"],
        json!("the request to the credential gateway failed: refused")
    );
    assert_no_record(&response);
}

#[test]
fn an_unparsable_2xx_carries_no_record_but_an_unparsable_refusal_does() {
    let mut fake = RouteFake::new(vec![Scripted::Raw(200, b"<html>".to_vec())]);
    let response = run(
        SINGLE,
        Some(GATEWAY),
        r#"{"op":"pr_list"}"#,
        &mut fake,
        &no_env,
    );
    assert_eq!(data(&response)["error_kind"], json!("response_invalid"));
    assert_no_record(&response);

    let mut fake = RouteFake::new(vec![Scripted::Raw(502, b"<html>bad gateway".to_vec())]);
    let response = run(
        SINGLE,
        Some(GATEWAY),
        r#"{"op":"pr_list"}"#,
        &mut fake,
        &no_env,
    );
    let value = data(&response);
    assert_eq!(value["error_kind"], json!("response_invalid"));
    assert!(value.get("http_status").is_none());
    assert_eq!(value["request"]["status"], json!(502));
    assert_eq!(value["request"]["github_message"], Value::Null);
    assert_eq!(value["request"]["method"], json!("GET"));
    assert!(value["request"].get("errors").is_none());
}

fn merge_config() -> String {
    json!({"config_version": 1, "repo": "acme/widgets", "allow_merge": true,
           "merge_methods": ["merge"]})
    .to_string()
}

fn merge_call() -> String {
    json!({"op": "pr_merge", "number": 7, "expected_head_sha": sha('a')}).to_string()
}

#[test]
fn head_moved_and_not_mergeable_from_a_github_status_carry_the_record() {
    for (code, kind) in [(409, "head_moved"), (405, "not_mergeable")] {
        let mut fake = RouteFake::new(vec![
            ok(pr_json(7, "acme/widgets", &sha('a'))),
            status(code, json!({"message": "nope"})),
        ]);
        let response = run(
            &merge_config(),
            Some(GATEWAY),
            &merge_call(),
            &mut fake,
            &no_env,
        );
        let value = data(&response);
        assert_eq!(value["error_kind"], json!(kind));
        let record = &value["request"];
        assert_eq!(record["method"], json!("PUT"));
        assert_eq!(record["path"], json!("/repos/acme/widgets/pulls/7/merge"));
        assert_eq!(record["status"], json!(code));
        assert_eq!(record["github_message"], json!("nope"));
        assert_eq!(
            record["body"],
            json!(fake.sent[1].body.as_ref().unwrap().to_string())
        );
    }
}

fn identity_config() -> String {
    json!({"config_version": 1, "repos": ["acme/widgets", "globex/gadgets"],
           "allow_merge": true, "merge_methods": ["merge"],
           "commit_identity": {"name": "Release Bot", "email": "bot@example.com"}})
    .to_string()
}

fn identity_pr(head_repo: &str, base_repo: &str) -> Value {
    let mut pr = pr_json(7, base_repo, &sha('2'));
    pr["merge_commit_sha"] = json!(sha('6'));
    pr["head"]["repo"] = json!({ "full_name": head_repo });
    pr["base"]["repo"] = json!({"full_name": base_repo, "default_branch": "main"});
    pr
}

fn test_merge_commit() -> Value {
    json!({"sha": sha('6'), "tree": {"sha": sha('3')},
           "parents": [{"sha": sha('1')}, {"sha": sha('2')}]})
}

#[test]
fn a_conflict_from_a_github_status_carries_the_record() {
    let mut fake = RouteFake::new(vec![
        ok(identity_pr("acme/widgets", "acme/widgets")),
        ok(test_merge_commit()),
        Scripted::Json(201, json!({"sha": sha('4')})),
        status(422, json!({"message": "Update is not a fast forward"})),
    ]);
    let call = json!({"op": "pr_merge", "repo": "acme/widgets", "number": 7,
                      "expected_head_sha": sha('2')});
    let response = run(
        &identity_config(),
        Some(GATEWAY),
        &call.to_string(),
        &mut fake,
        &no_env,
    );
    let value = data(&response);
    assert_eq!(value["error_kind"], json!("conflict"));
    let record = &value["request"];
    assert_eq!(record["method"], json!("PATCH"));
    assert_eq!(
        record["path"],
        json!("/repos/acme/widgets/git/refs/heads/main")
    );
    assert_eq!(record["status"], json!(422));
    assert_eq!(
        record["github_message"],
        json!("Update is not a fast forward")
    );
}

#[test]
fn a_stale_test_merge_conflict_found_locally_carries_no_record() {
    let mut stale = test_merge_commit();
    stale["parents"] = json!([{"sha": sha('1')}, {"sha": sha('9')}]);
    let mut fake = RouteFake::new(vec![
        ok(identity_pr("acme/widgets", "acme/widgets")),
        ok(stale),
    ]);
    let call = json!({"op": "pr_merge", "repo": "acme/widgets", "number": 7,
                      "expected_head_sha": sha('2')});
    let response = run(
        &identity_config(),
        Some(GATEWAY),
        &call.to_string(),
        &mut fake,
        &no_env,
    );
    assert_eq!(data(&response)["error_kind"], json!("conflict"));
    assert_no_record(&response);
}

// ── 9. repo choice ───────────────────────────────────────────────────────────

#[test]
fn several_pinned_repos_need_a_repo_naming_them_when_absent() {
    let mut fake = RouteFake::new(vec![]);
    let response = run(
        TWO_OWNERS,
        Some(GATEWAY),
        r#"{"op":"pr_list"}"#,
        &mut fake,
        &env,
    );
    let value = data(&response);
    assert_eq!(value["error_kind"], json!("invalid_input"));
    assert_eq!(response.status, ops::OpStatus::Failed);
    let message = value["message"].as_str().unwrap();
    assert!(message.contains("\"repo\" is required"), "{message}");
    assert!(message.contains("acme/widgets"), "{message}");
    assert!(message.contains("globex/gadgets"), "{message}");
    assert!(fake.sent.is_empty());
}

#[test]
fn an_unpinned_repo_is_repo_not_allowed_with_nothing_sent() {
    let mut fake = RouteFake::new(vec![]);
    let response = run(
        TWO_OWNERS,
        Some(GATEWAY),
        r#"{"op":"pr_list","repo":"initech/tps"}"#,
        &mut fake,
        &env,
    );
    let value = data(&response);
    assert_eq!(value["error_kind"], json!("repo_not_allowed"));
    let message = value["message"].as_str().unwrap();
    assert!(message.contains("initech/tps"), "{message}");
    assert!(fake.sent.is_empty());
}

#[test]
fn a_repo_matches_case_insensitively_and_resolves_to_the_pinned_spelling() {
    let mut fake = RouteFake::new(pr_view_replies("globex/gadgets"));
    let response = run(
        TWO_OWNERS,
        Some(GATEWAY),
        r#"{"op":"pr_view","repo":"GLOBEX/Gadgets","number":7}"#,
        &mut fake,
        &env,
    );
    assert_eq!(data(&response)["ok"], json!(true));
    for sent in &fake.sent {
        assert!(sent.path.starts_with("/repos/globex/gadgets/"), "{sent:?}");
        assert_eq!(sent.direct_to.as_deref(), Some(API_URL));
    }
    assert_eq!(
        metadata(&response, "resource_id").as_deref(),
        Some("github:globex/gadgets:pr:7")
    );
}

#[test]
fn push_and_fetch_use_the_calls_repo() {
    let fx = Fixture::new();
    fx.write_file("a.txt", b"one");
    let head = fx.commit("first");
    let push = format!(
        r#"{{"op":"push","repo":"globex/gadgets","head_sha":"{head}","remote_branch":"feature-x"}}"#
    );
    let fetch = r#"{"op":"fetch","repo":"globex/gadgets"}"#;
    for input in [push.as_str(), fetch] {
        let mut fake = RouteFake::new(vec![status(500, json!({"message": "stop"}))]);
        let response = ops::run_with_env(
            Some(GATEWAY),
            Some(TWO_OWNERS),
            input,
            &mut fake,
            &fx.git_dir(),
            &env,
        );
        assert_eq!(fake.sent[0].path, "/repos/globex/gadgets", "{input}");
        assert_eq!(fake.sent[0].direct_to.as_deref(), Some(API_URL));
        assert_eq!(
            data(&response)["request"]["path"],
            json!("/repos/globex/gadgets")
        );
    }
}

#[test]
fn list_create_and_merge_use_the_calls_repo_in_paths_summaries_and_resource_ids() {
    let mut fake = RouteFake::new(vec![ok(json!([]))]);
    let response = run(
        TWO_OWNERS,
        Some(GATEWAY),
        r#"{"op":"pr_list","repo":"acme/widgets"}"#,
        &mut fake,
        &env,
    );
    assert_eq!(fake.sent[0].path, "/repos/acme/widgets/pulls");
    assert_eq!(response.summary, "0 pull request(s) on acme/widgets");
    assert_eq!(
        metadata(&response, "resource_id").as_deref(),
        Some("github:acme/widgets:pulls")
    );

    let mut fake = RouteFake::new(vec![Scripted::Json(
        201,
        pr_json(9, "globex/gadgets", &sha('a')),
    )]);
    let response = run(
        TWO_OWNERS,
        Some(GATEWAY),
        r#"{"op":"pr_create","repo":"globex/gadgets","title":"t","head":"globex:feature-x","base":"main"}"#,
        &mut fake,
        &env,
    );
    assert_eq!(fake.sent[0].path, "/repos/globex/gadgets/pulls");
    assert_eq!(response.summary, "opened PR #9 on globex/gadgets");
    assert_eq!(
        metadata(&response, "resource_id").as_deref(),
        Some("github:globex/gadgets:pr:9")
    );

    let config = json!({"config_version": 1, "repos": ["acme/widgets", "globex/gadgets"],
                        "owners": {"globex": VARIABLE}, "allow_merge": true,
                        "merge_methods": ["squash"]})
    .to_string();
    let mut fake = RouteFake::new(vec![
        ok(pr_json(7, "globex/gadgets", &sha('a'))),
        ok(json!({"merged": true, "sha": sha('c')})),
    ]);
    let call = json!({"op": "pr_merge", "repo": "globex/gadgets", "number": 7,
                      "expected_head_sha": sha('a')});
    let response = run(&config, Some(GATEWAY), &call.to_string(), &mut fake, &env);
    assert_eq!(data(&response)["ok"], json!(true));
    assert_eq!(fake.sent[1].path, "/repos/globex/gadgets/pulls/7/merge");
    assert_eq!(
        fake.sent[1].direct_to.as_deref(),
        Some("https://api.github.com")
    );
    assert_eq!(
        response.summary,
        "merged PR #7 on globex/gadgets via squash"
    );
    assert_eq!(
        metadata(&response, "resource_id").as_deref(),
        Some("github:globex/gadgets:pr:7")
    );
}

#[test]
fn the_fork_check_compares_heads_with_the_calls_owner() {
    let mut fake = RouteFake::new(vec![]);
    let response = run(
        TWO_OWNERS,
        Some(GATEWAY),
        r#"{"op":"pr_create","repo":"globex/gadgets","title":"t","head":"acme:feature-x","base":"main"}"#,
        &mut fake,
        &env,
    );
    let value = data(&response);
    assert_eq!(value["error_kind"], json!("repo_not_allowed"));
    assert!(value["message"]
        .as_str()
        .unwrap()
        .contains("pinned repo globex/gadgets"));
    assert!(fake.sent.is_empty());
}

#[test]
fn commit_identity_compares_the_head_repo_with_the_calls_repo() {
    let call = json!({"op": "pr_merge", "repo": "globex/gadgets", "number": 7,
                      "expected_head_sha": sha('2')});
    // A head in the other pinned repo is refused for this call's repo.
    let mut fake = RouteFake::new(vec![ok(identity_pr("acme/widgets", "globex/gadgets"))]);
    let response = run(
        &identity_config(),
        Some(GATEWAY),
        &call.to_string(),
        &mut fake,
        &no_env,
    );
    let value = data(&response);
    assert_eq!(value["error_kind"], json!("repo_not_allowed"));
    assert!(value["message"]
        .as_str()
        .unwrap()
        .contains("not the pinned repo globex/gadgets"));
    assert_eq!(fake.sent.len(), 1);

    // A head in the call's repo builds the commit there.
    let mut fake = RouteFake::new(vec![
        ok(identity_pr("globex/gadgets", "globex/gadgets")),
        ok(test_merge_commit()),
        Scripted::Json(201, json!({"sha": sha('4')})),
        ok(json!({"object": {"sha": sha('4')}})),
    ]);
    let response = run(
        &identity_config(),
        Some(GATEWAY),
        &call.to_string(),
        &mut fake,
        &no_env,
    );
    let value = data(&response);
    assert_eq!(value["ok"], json!(true), "{value}");
    let paths: Vec<&str> = fake.sent.iter().map(|s| s.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/repos/globex/gadgets/pulls/7",
            "/repos/globex/gadgets/git/commits/6666666666666666666666666666666666666666",
            "/repos/globex/gadgets/git/commits",
            "/repos/globex/gadgets/git/refs/heads/main",
        ]
    );
    let message = fake.sent[2].body.as_ref().unwrap()["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(message.contains("from globex/feature-x"), "{message}");
}

// ── 10. the single form is unchanged ─────────────────────────────────────────

#[test]
fn single_form_calls_never_read_the_environment_and_match_run() {
    let calls: Vec<(String, Vec<Scripted>)> = vec![
        (
            r#"{"op":"pr_view","number":7}"#.to_string(),
            pr_view_replies("acme/widgets"),
        ),
        (
            r#"{"op":"pr_list","state":"open"}"#.to_string(),
            vec![ok(json!([]))],
        ),
        (
            r#"{"op":"pr_create","title":"t","head":"feature-x","base":"main"}"#.to_string(),
            vec![status(422, json!({"message": "Validation Failed"}))],
        ),
        (r#"{"op":"pr_view"}"#.to_string(), vec![]),
    ];
    for (input, replies) in calls {
        let mut with_env = RouteFake::new(replies.clone());
        let mut without = RouteFake::new(replies);
        let a = run(SINGLE, Some(GATEWAY), &input, &mut with_env, &panicking_env);
        let b = ops::run(
            Some(GATEWAY),
            Some(SINGLE),
            &input,
            &mut without,
            Path::new("."),
        );
        assert_eq!(a, b, "{input}");
        assert_eq!(with_env.sent, without.sent, "{input}");
        for sent in &with_env.sent {
            assert_eq!(sent.direct_to, None);
            assert_eq!(header(sent, "authorization"), None);
        }
    }
}

#[test]
fn single_form_without_a_gateway_is_still_gateway_missing_with_the_same_text() {
    let mut fake = RouteFake::new(vec![]);
    let response = run(
        SINGLE,
        None,
        r#"{"op":"pr_list"}"#,
        &mut fake,
        &panicking_env,
    );
    let value = data(&response);
    assert_eq!(value["error_kind"], json!("gateway_missing"));
    assert_eq!(
        value["message"],
        json!(
            "this tool's entry binds no credential gateway, so there is nowhere to send the \
             request; add gateway: {endpoint: https://api.github.com, api_key: ${GITHUB_TOKEN}} \
             to the tool-github entry in the capsule manifest and store the token with mur \
             config set -g credentials.GITHUB_TOKEN <token>"
        )
    );
    assert!(fake.sent.is_empty());
}

#[test]
fn single_form_accepts_its_own_repo_and_refuses_any_other() {
    for named in ["acme/widgets", "ACME/Widgets"] {
        let mut fake = RouteFake::new(vec![ok(json!([]))]);
        let input = json!({"op": "pr_list", "repo": named}).to_string();
        let response = run(SINGLE, Some(GATEWAY), &input, &mut fake, &panicking_env);
        assert_eq!(data(&response)["ok"], json!(true), "{named}");
        assert_eq!(fake.sent[0].path, "/repos/acme/widgets/pulls");
        assert_eq!(response.summary, "0 pull request(s) on acme/widgets");
    }
    let mut fake = RouteFake::new(vec![]);
    let response = run(
        SINGLE,
        Some(GATEWAY),
        r#"{"op":"pr_list","repo":"acme/other"}"#,
        &mut fake,
        &panicking_env,
    );
    assert_eq!(data(&response)["error_kind"], json!("repo_not_allowed"));
    assert!(fake.sent.is_empty());
}

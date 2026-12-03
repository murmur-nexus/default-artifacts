//! The search itself: the `{"data": …}` envelope in, one result object out.
//!
//! [`run`] takes its I/O as parameters — a transport for an `http(s)://` index and the host
//! roots for an absolute path — so it runs unchanged natively under `cargo test` and inside the
//! component. The object it returns is the one the native 0.5.0 binary printed, `error_kind` and
//! the top-level mirror of `data` included; [`crate::call`] keeps what the runtime keeps.

use murmur_file_tools::HostRoot;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::fetch::{fetch, Http};
use crate::paths::open_path;

/// The index the latest murmur-artifacts release publishes beside its zips.
pub const DEFAULT_INDEX_URL: &str =
    "https://github.com/murmur-nexus/murmur-artifacts/releases/latest/download/artifacts-index.json";

/// The largest response body read as an index. A real index is a few hundred KiB at most.
pub const MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024;

/// The `schema` this tool reads, as `mur index` writes it.
pub const INDEX_SCHEMA: u64 = 1;

pub(crate) mod err {
    pub const FETCH_ERROR: &str = "fetch_error";
    pub const PARSE_ERROR: &str = "parse_error";
    pub const SCHEMA_ERROR: &str = "schema_error";
    pub const IO_ERROR: &str = "io_error";
}

// ── Schema 1 index types ──────────────────────────────────────────────────────
//
// Only the fields the results show are declared; serde ignores the rest (`sha256`, `exports`,
// `imports`, and the fields MAP adds to its listing, such as `owner_id` and `file_url`).

#[derive(Debug, Deserialize)]
struct Index {
    artifacts: Vec<IndexedArtifact>,
}

/// One artifact: its newest version inline, every older one under `previous_versions`.
#[derive(Debug, Deserialize)]
struct IndexedArtifact {
    scope: String,
    name: String,
    kind: String,
    /// Empty when the artifact packs no description.
    #[serde(default)]
    description: String,
    #[serde(default)]
    tags: Vec<String>,
    version: String,
    release: String,
    /// Newest first, as `mur index` writes them.
    #[serde(default)]
    previous_versions: Vec<IndexedVersion>,
}

#[derive(Debug, Deserialize)]
struct IndexedVersion {
    version: String,
    release: String,
}

// ── Tool input ────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct SearchParams {
    query: String,
    index: Option<String>,
    limit: Option<usize>,
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Runs one search for the envelope `raw`, `{"data": <object or JSON-encoded object>}`.
///
/// An `http://`/`https://` index is fetched through `http`; a file index opens relative to the
/// current directory, or, when absolute, through the covering root among `host_roots`. Returns the result object: `status`, `summary`, `data`, and
/// on failure `error_kind` beside them.
pub fn run(raw: &str, http: &mut dyn Http, host_roots: &[HostRoot]) -> Value {
    if raw.trim().is_empty() {
        return fail_msg("missing input on stdin");
    }

    let envelope: Value = match serde_json::from_str(raw) {
        Ok(e) => e,
        Err(e) => return fail_msg(format!("invalid stdin JSON: {e}")),
    };

    let data_value = match envelope.get("data") {
        None | Some(Value::Null) => return fail_msg("missing data field"),
        Some(v) => v.clone(),
    };

    // data may be a JSON object directly or a JSON-encoded string (double-encoded)
    let params_value: Value = match &data_value {
        Value::String(s) => match serde_json::from_str(s) {
            Ok(v) => v,
            Err(e) => return fail_msg(format!("invalid data JSON string: {e}")),
        },
        Value::Object(_) => data_value.clone(),
        _ => return fail_msg("data must be a JSON string or object"),
    };

    if params_value.get("registry").is_some() {
        return fail_msg(
            "the 'registry' input was removed; pass the index URL or file path as 'index' \
             (omit it for the latest murmur-artifacts release)",
        );
    }

    let params: SearchParams = match serde_json::from_value(params_value) {
        Ok(p) => p,
        Err(e) => return fail_msg(format!("invalid search parameters: {e}")),
    };

    if params.query.is_empty() {
        return fail_msg("query must not be empty");
    }

    if params.index.as_deref() == Some("local") {
        return fail_msg(format!(
            "'local' is the global artifact store on the host, which a capsule cannot see; \
             run 'mur search {} --index local' on the host instead",
            params.query
        ));
    }

    let source = params.index.as_deref().unwrap_or(DEFAULT_INDEX_URL);
    let limit = params.limit.unwrap_or(10);
    let query_lower = params.query.to_lowercase();

    let index = match load_index(source, http, host_roots) {
        Ok(index) => index,
        Err(e) => return e,
    };

    let results: Vec<Value> = rank_and_limit(index.artifacts, &query_lower, limit)
        .into_iter()
        .map(result_row)
        .collect();
    let count = results.len();
    let message = if count == 0 {
        format!("no results for '{}'", params.query)
    } else {
        format!("{count} result(s) for '{}'", params.query)
    };
    ok_with(
        &message,
        json!({ "index": source, "count": count, "results": results }),
        format!("{count} result(s)"),
    )
}

// ── Loading the index ─────────────────────────────────────────────────────────

/// Reads the index at `source`: a URL when it starts with `http://` or `https://`, otherwise a
/// file path, resolved against the current directory when relative and through a host root when
/// absolute. This is how `mur search --index` reads its value.
fn load_index(source: &str, http: &mut dyn Http, host_roots: &[HostRoot]) -> Result<Index, Value> {
    let bytes = if source.starts_with("http://") || source.starts_with("https://") {
        fetch(source, http)?
    } else {
        let open = open_path(source, host_roots)?;
        std::fs::read(&open)
            .map_err(|e| err_result(err::IO_ERROR, format!("failed to read {source}: {e}")))?
    };
    read_index(&bytes, source)
}

/// Parses `bytes` read from `source` as a schema 1 artifact index. An index in the earlier
/// format, which carries `schema_version`, is refused with the command its publisher regenerates
/// it with.
fn read_index(bytes: &[u8], source: &str) -> Result<Index, Value> {
    let parse_error = |detail: String| {
        err_result(
            err::PARSE_ERROR,
            format!("failed to parse the artifact index from {source}: {detail}"),
        )
    };

    let value: Value = serde_json::from_slice(bytes).map_err(|e| parse_error(e.to_string()))?;
    let Some(root) = value.as_object() else {
        return Err(parse_error("the document is not a JSON object".to_string()));
    };

    if let Some(earlier) = root.get("schema_version") {
        return Err(err_result(
            err::SCHEMA_ERROR,
            format!(
                "{source} is a schema_version {earlier} artifact index, and this tool reads only \
                 schema 1; its publisher regenerates it with \
                 `mur index <dir> --repo <owner>/<repo> --release <tag>`"
            ),
        ));
    }
    match root.get("schema") {
        Some(Value::Number(n)) if n.as_u64() == Some(INDEX_SCHEMA) => {}
        Some(other) => {
            return Err(err_result(
                err::SCHEMA_ERROR,
                format!(
                    "{source} has schema {other}; this tool reads only schema 1 artifact indexes"
                ),
            ))
        }
        None => {
            return Err(err_result(
                err::SCHEMA_ERROR,
                format!("{source} has no schema; this tool reads only schema 1 artifact indexes"),
            ))
        }
    }

    serde_json::from_value(value).map_err(|e| parse_error(e.to_string()))
}

// ── Filter and rank ───────────────────────────────────────────────────────────

/// The artifacts matching `query` (already lowercased), best match first, at most `limit`.
/// The sort is stable, so the index's name order holds within a rank.
fn rank_and_limit(
    artifacts: Vec<IndexedArtifact>,
    query: &str,
    limit: usize,
) -> Vec<IndexedArtifact> {
    let mut ranked: Vec<(usize, IndexedArtifact)> = artifacts
        .into_iter()
        .filter_map(|a| {
            let name_lower = a.name.to_lowercase();
            let full_lower = format!("{}/{name_lower}", a.scope).to_lowercase();
            let rank = if full_lower == query || name_lower == query {
                0 // exact name match
            } else if full_lower.starts_with(query) || name_lower.starts_with(query) {
                1 // name prefix match
            } else {
                let in_name = full_lower.contains(query);
                let in_desc = a.description.to_lowercase().contains(query);
                let in_tags = a.tags.iter().any(|t| t.to_lowercase().contains(query));
                if in_name || in_desc || in_tags {
                    2 // substring match in name, description, or tags
                } else {
                    return None;
                }
            };
            Some((rank, a))
        })
        .collect();

    ranked.sort_by_key(|(rank, _)| *rank);
    ranked.into_iter().take(limit).map(|(_, a)| a).collect()
}

/// One result: the artifact under its full `<scope>/<name>`, every version newest first. It
/// states what is published; whether a version fits is `mur`'s call at install.
fn result_row(artifact: IndexedArtifact) -> Value {
    let newest = json!({ "version": artifact.version, "release": artifact.release });
    let versions: Vec<Value> = std::iter::once(newest)
        .chain(
            artifact
                .previous_versions
                .into_iter()
                .map(|v| json!({ "version": v.version, "release": v.release })),
        )
        .collect();
    let description = (!artifact.description.is_empty()).then_some(artifact.description);
    json!({
        "name": format!("{}/{}", artifact.scope, artifact.name),
        "runtime": artifact.kind,
        "description": description,
        "tags": artifact.tags,
        "versions": versions,
    })
}

// ── Output constructors ───────────────────────────────────────────────────────

fn ok_with(message: impl Into<String>, data: Value, summary: impl Into<String>) -> Value {
    let msg = message.into();
    let sum = summary.into();
    let data_clone = data.clone();
    let mut obj = json!({
        "ok": true,
        "message": &msg,
        "status": "passed",
        "summary": &sum,
        "data": data_clone,
        "data_path": null,
        "metadata": null,
    });
    if let Value::Object(map) = data {
        for (k, v) in map {
            obj[k] = v;
        }
    }
    obj
}

fn fail_msg(message: impl Into<String>) -> Value {
    let msg = message.into();
    json!({
        "ok": false,
        "message": &msg,
        "status": "error",
        "summary": &msg,
        "data": null,
        "data_path": null,
        "metadata": null,
    })
}

pub(crate) fn err_result(error_kind: &str, message: impl Into<String>) -> Value {
    let msg = message.into();
    json!({
        "ok": false,
        "error_kind": error_kind,
        "message": &msg,
        "status": "error",
        "summary": &msg,
        "data": null,
        "data_path": null,
        "metadata": null,
    })
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::{HttpFailure, HttpReply};

    /// Relative to the crate directory, the working directory of a unit test: an absolute path
    /// opens only through a host root, which a native test process does not have.
    const FIXTURE: &str = "tests/fixtures/artifacts-index.json";

    /// A transport no test in this module may reach.
    struct NoNetwork;

    impl Http for NoNetwork {
        fn get(&mut self, url: &str) -> Result<HttpReply, HttpFailure> {
            panic!("unexpected GET {url}")
        }
    }

    fn run(raw: &str) -> Value {
        super::run(raw, &mut NoNetwork, &[])
    }

    fn artifact(name: &str, description: Option<&str>, tags: &[&str]) -> IndexedArtifact {
        IndexedArtifact {
            scope: "acme".into(),
            name: name.into(),
            kind: "tool".into(),
            description: description.unwrap_or_default().into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            version: "0.1.0".into(),
            release: "v1".into(),
            previous_versions: vec![],
        }
    }

    fn names(results: &[IndexedArtifact]) -> Vec<&str> {
        results.iter().map(|a| a.name.as_str()).collect()
    }

    fn index_json(schema: Value, artifacts: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({ "schema": schema, "artifacts": artifacts })).unwrap()
    }

    /// One schema 1 artifact entry in scope `acme`, its newest version 0.2.0 and 0.1.0 before it.
    fn tool_x() -> Value {
        json!({
            "scope": "acme", "name": "tool-x", "kind": "tool", "description": "", "tags": ["x"],
            "version": "0.2.0", "release": "v2", "sha256": "00",
            "exports": ["murmur:tool/run@1.0.0"], "imports": [],
            "previous_versions": [{
                "version": "0.1.0", "release": "v1", "sha256": "11",
                "exports": ["murmur:tool/run@1.0.0"], "imports": []
            }]
        })
    }

    fn message(out: &Value) -> &str {
        out["message"].as_str().unwrap()
    }

    // ── input handling ──

    #[test]
    fn empty_input_returns_error() {
        assert_eq!(message(&run("")), "missing input on stdin");
    }

    #[test]
    fn invalid_stdin_json_returns_error() {
        let out = run("{not json");
        assert_eq!(out["ok"], false);
        assert!(message(&out).starts_with("invalid stdin JSON: "));
    }

    #[test]
    fn missing_data_field_returns_error() {
        let out = run(r#"{"query":"git"}"#);
        assert_eq!(out["ok"], false);
        assert_eq!(message(&out), "missing data field");
        assert_eq!(message(&run(r#"{"data":null}"#)), "missing data field");
    }

    #[test]
    fn data_of_another_type_returns_error() {
        let out = run(r#"{"data":3}"#);
        assert_eq!(message(&out), "data must be a JSON string or object");
    }

    #[test]
    fn invalid_double_encoded_data_returns_error() {
        let out = run(r#"{"data":"{nope"}"#);
        assert!(message(&out).starts_with("invalid data JSON string: "));
    }

    #[test]
    fn missing_query_returns_error() {
        let out = run(r#"{"data":{}}"#);
        assert_eq!(out["ok"], false);
        assert!(message(&out).starts_with("invalid search parameters: "));
        assert!(message(&out).contains("query"));
    }

    #[test]
    fn empty_query_returns_error() {
        assert_eq!(
            message(&run(r#"{"data":{"query":""}}"#)),
            "query must not be empty"
        );
    }

    #[test]
    fn registry_input_is_refused_naming_index() {
        for registry in [r#""local""#, r#""https://example.com/i.json""#, "null"] {
            let out = run(&format!(
                r#"{{"data":{{"query":"git","registry":{registry}}}}}"#
            ));
            assert_eq!(out["ok"], false);
            assert!(out.get("error_kind").is_none());
            assert_eq!(
                message(&out),
                "the 'registry' input was removed; pass the index URL or file path as 'index' \
                 (omit it for the latest murmur-artifacts release)"
            );
        }
    }

    #[test]
    fn local_index_is_refused_naming_mur_search() {
        let out = run(r#"{"data":{"query":"Editor","index":"local"}}"#);
        assert_eq!(out["ok"], false);
        assert_eq!(
            message(&out),
            "'local' is the global artifact store on the host, which a capsule cannot see; \
             run 'mur search Editor --index local' on the host instead"
        );
    }

    #[test]
    fn unknown_keys_are_ignored() {
        let out = run(&format!(
            r#"{{"data":{{"query":"tool-editor","index":"{FIXTURE}","extra":1}}}}"#
        ));
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["count"], 1);
    }

    #[test]
    fn double_encoded_data_reads_the_fixture() {
        let inner = json!({ "query": "tool-editor", "index": FIXTURE }).to_string();
        let envelope = json!({ "data": inner }).to_string();
        let out = run(&envelope);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["count"], 1);
        assert_eq!(out["results"][0]["name"], "murmur/tool-editor");
    }

    #[test]
    fn success_output_mirrors_data_at_the_top_level() {
        let out = run(&json!({ "data": { "query": "zzz", "index": FIXTURE } }).to_string());
        assert_eq!(out["ok"], true);
        assert_eq!(out["status"], "passed");
        assert_eq!(message(&out), "no results for 'zzz'");
        assert_eq!(out["summary"], "0 result(s)");
        assert_eq!(out["data"]["count"], 0);
        assert!(out["data"].get("scope").is_none(), "{out}");
        assert_eq!(out["data"]["index"], FIXTURE);
        assert_eq!(out["count"], out["data"]["count"]);
    }

    // ── error kinds the model never sees, asserted where they are made ──

    #[test]
    fn a_missing_file_is_an_io_error_naming_the_path() {
        let out = run(r#"{"data":{"query":"x","index":"no/such/artifacts-index.json"}}"#);
        assert_eq!(out["error_kind"], err::IO_ERROR, "{out}");
        assert!(message(&out).starts_with("failed to read no/such/artifacts-index.json: "));
    }

    #[test]
    fn an_absolute_path_with_no_root_is_an_io_error() {
        let out = run(r#"{"data":{"query":"x","index":"/etc/artifacts-index.json"}}"#);
        assert_eq!(out["error_kind"], err::IO_ERROR, "{out}");
        assert!(message(&out).starts_with("failed to read /etc/artifacts-index.json: "));
    }

    #[test]
    fn an_earlier_format_file_is_a_schema_error() {
        let index = "tests/fixtures/artifacts-index-schema-version-2.json";
        let out = run(&json!({ "data": { "query": "git", "index": index } }).to_string());
        assert_eq!(out["error_kind"], err::SCHEMA_ERROR, "{out}");
        assert!(message(&out).starts_with(index));
    }

    #[test]
    fn a_fetch_failure_keeps_its_error_kind() {
        struct NotFound;
        impl Http for NotFound {
            fn get(&mut self, _: &str) -> Result<HttpReply, HttpFailure> {
                Ok(HttpReply {
                    status: 404,
                    location: None,
                    body: Vec::new(),
                })
            }
        }
        let raw = json!({ "data": { "query": "x", "index": "https://h/i.json" } }).to_string();
        let out = super::run(&raw, &mut NotFound, &[]);
        assert_eq!(out["error_kind"], err::FETCH_ERROR, "{out}");
        assert_eq!(message(&out), "HTTP 404 fetching https://h/i.json");
    }

    #[test]
    fn a_non_json_body_is_a_parse_error_naming_the_url() {
        struct Html;
        impl Http for Html {
            fn get(&mut self, _: &str) -> Result<HttpReply, HttpFailure> {
                Ok(HttpReply {
                    status: 200,
                    location: None,
                    body: b"<html>hello</html>".to_vec(),
                })
            }
        }
        let raw = json!({ "data": { "query": "x", "index": "http://h/i.json" } }).to_string();
        let out = super::run(&raw, &mut Html, &[]);
        assert_eq!(out["error_kind"], err::PARSE_ERROR, "{out}");
        assert!(message(&out).contains("http://h/i.json"));
    }

    #[test]
    fn omitting_index_fetches_the_default_url() {
        struct Record(Vec<String>);
        impl Http for Record {
            fn get(&mut self, url: &str) -> Result<HttpReply, HttpFailure> {
                self.0.push(url.to_string());
                Ok(HttpReply {
                    status: 200,
                    location: None,
                    body: std::fs::read(FIXTURE).unwrap(),
                })
            }
        }
        let mut http = Record(Vec::new());
        let out = super::run(r#"{"data":{"query":"tool-editor"}}"#, &mut http, &[]);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["data"]["index"], DEFAULT_INDEX_URL);
        assert_eq!(http.0, [DEFAULT_INDEX_URL]);
    }

    // ── reading the index ──

    #[test]
    fn read_index_reads_schema_1() {
        let index = read_index(&index_json(json!(1), json!([tool_x()])), "src").unwrap();
        let artifact = &index.artifacts[0];
        assert_eq!(
            (artifact.scope.as_str(), artifact.name.as_str()),
            ("acme", "tool-x")
        );
        assert_eq!(
            (artifact.version.as_str(), artifact.release.as_str()),
            ("0.2.0", "v2")
        );
        assert_eq!(artifact.previous_versions[0].version, "0.1.0");
        assert_eq!(artifact.description, "");
    }

    #[test]
    fn read_index_refuses_the_earlier_format() {
        for v in [json!(2), json!("1"), json!(1)] {
            let bytes =
                serde_json::to_vec(&json!({ "schema_version": v, "artifacts": [] })).unwrap();
            let out = read_index(&bytes, "src").unwrap_err();
            assert_eq!(out["error_kind"], err::SCHEMA_ERROR);
            assert_eq!(
                message(&out),
                format!(
                    "src is a schema_version {v} artifact index, and this tool reads only schema 1; \
                     its publisher regenerates it with `mur index <dir> --repo <owner>/<repo> --release <tag>`"
                )
            );
        }
    }

    #[test]
    fn read_index_refuses_other_schemas() {
        let out = read_index(&index_json(json!(3), json!([])), "src").unwrap_err();
        assert_eq!(out["error_kind"], err::SCHEMA_ERROR);
        assert_eq!(
            message(&out),
            "src has schema 3; this tool reads only schema 1 artifact indexes"
        );
        let out = read_index(&index_json(json!("1"), json!([])), "src").unwrap_err();
        assert_eq!(out["error_kind"], err::SCHEMA_ERROR);
        assert!(message(&out).contains(r#"schema "1""#));
    }

    #[test]
    fn read_index_refuses_a_missing_schema() {
        let out = read_index(br#"{"artifacts":[]}"#, "src").unwrap_err();
        assert_eq!(out["error_kind"], err::SCHEMA_ERROR);
        assert_eq!(
            message(&out),
            "src has no schema; this tool reads only schema 1 artifact indexes"
        );
    }

    #[test]
    fn read_index_refuses_malformed_documents() {
        for bytes in [&b"not json"[..], b"[1,2]", b"\xff\xfe"] {
            let out = read_index(bytes, "src").unwrap_err();
            assert_eq!(out["error_kind"], err::PARSE_ERROR);
            assert!(message(&out).starts_with("failed to parse the artifact index from src: "));
        }
    }

    #[test]
    fn read_index_names_a_missing_field() {
        let bytes = index_json(
            json!(1),
            json!([{"scope": "acme", "name": "tool-x", "kind": "tool"}]),
        );
        let out = read_index(&bytes, "src").unwrap_err();
        assert_eq!(out["error_kind"], err::PARSE_ERROR);
        assert!(message(&out).contains("src"));
        assert!(message(&out).contains("version"), "{out}");
    }

    // ── results ──

    #[test]
    fn a_result_lists_every_version_newest_first() {
        let mut index = read_index(&index_json(json!(1), json!([tool_x()])), "src").unwrap();
        let row = result_row(index.artifacts.remove(0));
        assert_eq!(row["name"], "acme/tool-x");
        assert_eq!(row["runtime"], "tool");
        assert_eq!(row["description"], Value::Null);
        assert_eq!(
            row["versions"],
            json!([
                {"version": "0.2.0", "release": "v2"},
                {"version": "0.1.0", "release": "v1"}
            ])
        );
    }

    #[test]
    fn rank_exact_full_or_bare_name_first() {
        let artifacts = || {
            vec![
                artifact("tool-git-extras", None, &[]),
                artifact("tool-git", None, &[]),
                artifact("git", None, &[]),
            ]
        };
        assert_eq!(names(&rank_and_limit(artifacts(), "git", 10))[0], "git");
        assert_eq!(
            names(&rank_and_limit(artifacts(), "acme/tool-git", 10)),
            ["tool-git", "tool-git-extras"]
        );
    }

    #[test]
    fn rank_prefix_before_substring() {
        let artifacts = vec![
            artifact("tool-desc-editor", Some("git operations"), &[]),
            artifact("git-tool", None, &[]),
        ];
        let results = rank_and_limit(artifacts, "git", 10);
        assert_eq!(names(&results), ["git-tool", "tool-desc-editor"]);
    }

    #[test]
    fn rank_scope_prefix_matches_every_artifact() {
        let artifacts = vec![artifact("b", None, &[]), artifact("a", None, &[])];
        let results = rank_and_limit(artifacts, "acme/", 10);
        assert_eq!(names(&results), ["b", "a"]);
    }

    #[test]
    fn rank_matches_description_and_tags() {
        let artifacts = vec![
            artifact("tool-a", Some("Reads Patches"), &[]),
            artifact("tool-b", None, &["PATCHING"]),
            artifact("tool-c", None, &[]),
        ];
        let results = rank_and_limit(artifacts, "patch", 10);
        assert_eq!(names(&results), ["tool-a", "tool-b"]);
    }

    #[test]
    fn rank_respects_limit() {
        let artifacts: Vec<IndexedArtifact> = (0..20)
            .map(|i| artifact(&format!("tool-{i}"), None, &["murmur"]))
            .collect();
        assert_eq!(rank_and_limit(artifacts, "murmur", 3).len(), 3);
    }

    #[test]
    fn rank_no_match_returns_empty() {
        let artifacts = vec![artifact("tool-git", None, &[])];
        assert!(rank_and_limit(artifacts, "zzznomatch", 10).is_empty());
    }

    // ── output constructors ──

    #[test]
    fn fail_msg_returns_ok_false() {
        let out = fail_msg("something went wrong");
        assert_eq!(out["ok"], false);
        assert_eq!(out["message"], "something went wrong");
    }

    #[test]
    fn err_result_includes_error_kind() {
        let out = err_result(err::FETCH_ERROR, "failed to fetch url");
        assert_eq!(out["ok"], false);
        assert_eq!(out["error_kind"], err::FETCH_ERROR);
    }
}

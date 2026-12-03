#![cfg(unix)]
//! The tool and the runtime's credential gateway, proved against each other under a real
//! `mur run`.
//!
//! `ops_scenarios.rs` and `wasm_component.rs` prove the tool sends no credential of its own
//! making. Only a launch proves the other half: that the runtime attaches the operator's
//! GitHub token to the tool's requests, that the token reaches the upstream only on those
//! requests, and that it appears nowhere the tool, the model or the session could see it — the
//! workdir, the records directory, or the launch's own output.
//!
//! Every test drives the real `mur` binary as a subprocess with `HOME` pointed at a scratch
//! directory, so the token is stored with `mur config set -g credentials.<NAME>` exactly as an
//! operator would, and never touches the developer's own config. The tool and the Anthropic
//! driver are built out of this workspace on every run; `mur` comes from `MUR_BIN` or `PATH`,
//! and a run that finds neither fails rather than skipping.
//!
//! They are `#[ignore]`d: a launch needs a `mur` carrying the per-entry credential gateway,
//! which the default `cargo test --workspace` has no reason to have.
//! `MUR_BIN=… cargo test -p tool-github --test mur_run_gateway -- --ignored` runs them.
//!
//! One test also sends a `pr_create` body over 5 MiB through the gateway: the host buffers an
//! outgoing request body in two 1 MiB chunks that only a dispatched request drains, so a tool
//! that writes its whole body before dispatching hangs with no connection open.

use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex, Once},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{json, Value};
use tempfile::TempDir;

const TOOL_CRATE: &str = "tools/tool-github";
const DRIVER_CRATE: &str = "drivers/driver-anthropic";
const TOOL_NAME: &str = "tool-github";
const CREDENTIAL_NAME: &str = "GITHUB_PROBE_TOKEN";

// ── the runtime under test ───────────────────────────────────────────────────

/// The `mur` binary these tests launch: `MUR_BIN` when set, otherwise the first executable
/// `mur` on `PATH`. Panics when neither resolves: a suite that reports success having
/// launched nothing proves nothing.
fn mur_binary() -> PathBuf {
    if let Some(explicit) = std::env::var_os("MUR_BIN") {
        let path = PathBuf::from(explicit);
        assert!(
            is_executable(&path),
            "MUR_BIN names {}, which is not executable",
            path.display()
        );
        return path;
    }
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path_var)
        .map(|dir| dir.join("mur"))
        .find(|candidate| is_executable(candidate))
        .unwrap_or_else(|| {
            panic!(
                "no `mur` binary: set MUR_BIN to one, or put it on PATH. These tests launch the \
                 runtime as a subprocess, so a missing binary is a failure rather than a skip. \
                 Build one with `cargo build -p murmur-cli` in a murmur checkout."
            )
        })
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// A `mur` invocation with the scratch `HOME` in place. The probe credential is removed so it
/// can only come from the scratch config.
fn mur(home: &TempDir) -> Command {
    let mut command = Command::new(mur_binary());
    command.env("HOME", home.path()).env_remove(CREDENTIAL_NAME);
    command
}

fn run_to_success(mut command: Command, what: &str) -> Output {
    let output = command
        .output()
        .unwrap_or_else(|err| panic!("spawning `mur` for {what}: {err}"));
    assert!(
        output.status.success(),
        "{what} failed ({})\n--- stdout ---\n{}\n--- stderr ---\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

// ── building and packing ─────────────────────────────────────────────────────

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn target_dir() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root().join("target"))
}

fn build_components() {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| {
        let status = Command::new(env!("CARGO"))
            .current_dir(workspace_root())
            .args([
                "build",
                "-p",
                "tool-github",
                "-p",
                "driver-anthropic",
                "--target",
                "wasm32-wasip2",
                "--release",
            ])
            .status()
            .expect("failed to spawn `cargo build` for the wasm components");
        assert!(
            status.success(),
            "cargo build of the wasm components failed"
        );
    });
}

/// A top-level scalar in an artifact's `murmur.yaml`, by line scan.
fn manifest_field(manifest: &str, key: &str) -> String {
    let prefix = format!("{key}:");
    manifest
        .lines()
        .find(|line| line.starts_with(&prefix))
        .map(|line| line[prefix.len()..].trim().trim_matches('"').to_string())
        .unwrap_or_else(|| panic!("no top-level `{key}:` in murmur.yaml"))
}

struct Artifact {
    name: String,
    version: String,
    zip: PathBuf,
}

impl Artifact {
    /// How the capsule names it: an artifact installed from a `.mur.zip` file is `local/<name>`.
    fn reference(&self) -> String {
        format!("local/{}", self.name)
    }
}

/// Pack a crate's own `murmur.yaml` and component with `scripts/package-artifact.sh`, the
/// `mur build` packing the release runs, so the launch reads the real `upstream_auth:` block and
/// `input_schema`.
fn pack(out_dir: &Path, crate_dir: &str) -> Artifact {
    build_components();
    let crate_path = workspace_root().join(crate_dir);
    let manifest = fs::read_to_string(crate_path.join("murmur.yaml")).unwrap();
    let name = manifest_field(&manifest, "name");
    let version = manifest_field(&manifest, "version");
    let wasm = target_dir()
        .join("wasm32-wasip2/release")
        .join(format!("{}.wasm", name.replace('-', "_")));
    assert!(
        wasm.exists(),
        "{} not found after a successful build",
        wasm.display()
    );
    let zip = out_dir.join(format!("{name}-{version}.mur.zip"));
    let status = Command::new("bash")
        .arg(workspace_root().join("scripts/package-artifact.sh"))
        .arg(&crate_path)
        .arg(out_dir)
        .arg("--payload")
        .arg(&wasm)
        .env("MUR_BIN", mur_binary())
        .stdout(std::process::Stdio::null())
        .status()
        .expect("failed to spawn scripts/package-artifact.sh");
    assert!(
        status.success() && zip.is_file(),
        "packing {name}-{version}.mur.zip failed"
    );
    Artifact { name, version, zip }
}

// ── staging ──────────────────────────────────────────────────────────────────

struct Staging {
    home: TempDir,
    project: TempDir,
    tool: Artifact,
    driver: Artifact,
    marker: String,
    _artifacts: TempDir,
}

impl Staging {
    fn manifest(&self) -> PathBuf {
        self.project.path().join("murmur.yaml")
    }

    /// Write the capsule manifest. The driver's entry carries its own gateway to the scripted
    /// LLM; the tool's carries one to the fake GitHub when `github` is `Some`, and none
    /// otherwise. The tool's direct egress is `allow: []` either way, so the gateway is its
    /// only way out, and its `config:` pins the one repo it may touch.
    fn write_manifest(&self, llm: &str, github: Option<&str>) {
        let tool_gateway = github
            .map(|endpoint| {
                format!(
                    "    gateway:\n      endpoint: {endpoint}\n      api_key: ${{{CREDENTIAL_NAME}}}\n"
                )
            })
            .unwrap_or_default();
        let (tool, driver) = (&self.tool, &self.driver);
        fs::write(
            self.manifest(),
            format!(
                "name: github-gateway-proof\nversion: 0.1.0\nartifacts:\n\
                 \x20 - name: {}\n    version: {}\n    runtime: driver\n    gateway:\n      \
                 endpoint: {llm}\n      api_key: test-key\n\
                 \x20 - name: {}\n    version: {}\n    runtime: tool\n{tool_gateway}    \
                 capabilities:\n      network:\n        allow: []\n    \
                 config:\n      config_version: 1\n      repo: acme/widgets\n\
                 inference:\n  transport: http\n  model: test-model\n  max_tokens: 1024\n  driver:\n    artifact: {}\n",
                driver.reference(),
                driver.version,
                tool.reference(),
                tool.version,
                driver.reference()
            ),
        )
        .unwrap();
    }
}

fn random_marker() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("ghp-probe-{:x}{:x}", nanos, std::process::id())
}

fn stage() -> Staging {
    let artifacts = tempfile::tempdir().unwrap();
    let tool = pack(artifacts.path(), TOOL_CRATE);
    let driver = pack(artifacts.path(), DRIVER_CRATE);
    let staging = Staging {
        home: tempfile::tempdir().unwrap(),
        project: tempfile::tempdir().unwrap(),
        tool,
        driver,
        marker: random_marker(),
        _artifacts: artifacts,
    };
    staging.write_manifest("http://127.0.0.1:1", Some("http://127.0.0.1:1"));

    for artifact in [&staging.driver, &staging.tool] {
        let mut publish = mur(&staging.home);
        publish.arg("publish").arg(&artifact.zip);
        run_to_success(publish, &format!("publishing {}", artifact.name));

        let mut install = mur(&staging.home);
        install
            .current_dir(staging.project.path())
            .arg("install")
            .arg(&artifact.zip);
        run_to_success(install, &format!("installing {}", artifact.name));
    }

    let mut set = mur(&staging.home);
    set.args([
        "config",
        "set",
        "-g",
        &format!("credentials.{CREDENTIAL_NAME}"),
        &staging.marker,
    ]);
    run_to_success(set, "storing the probe credential");
    staging
}

/// One finished `mur run`, and the directories its `--verbose` startup lines named.
struct Session {
    output: Output,
    workdir: PathBuf,
    /// The session's records directory, holding its `trace.jsonl`.
    records: PathBuf,
}

/// The path a `--verbose` startup line `<label><path>` names, if stdout has that line.
fn startup_path(stdout: &str, label: &str) -> Option<PathBuf> {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix(label))
        .map(|path| PathBuf::from(path.trim()))
}

/// Run one task to completion; return its output and the session workdir and records
/// directory it reported.
fn run_session(staging: &Staging) -> Session {
    run_session_with_env(staging, &[])
}

/// [`run_session`] with `env` added to `mur run`'s own environment.
fn run_session_with_env(staging: &Staging, env: &[(&str, &str)]) -> Session {
    let mut command = mur(&staging.home);
    command.envs(env.iter().copied());
    command.args([
        "run",
        "--manifest",
        staging.manifest().to_str().unwrap(),
        "--task",
        "look at pull request 1",
        "--verbose",
    ]);
    let output = run_to_success(command, "the session");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let workdir = startup_path(&stdout, "workdir: ")
        .unwrap_or_else(|| panic!("no 'workdir: ' line in stdout:\n{stdout}"));
    let records = startup_path(&stdout, "records: ").unwrap_or_else(|| {
        panic!(
            "no 'records: ' line in stdout. These tests need a `mur` that prints the session's \
             records directory under --verbose: murmur #312 or later.\n{stdout}"
        )
    });
    Session {
        output,
        workdir,
        records,
    }
}

/// How long a large-body run may take before it counts as the hang: the body is a few MiB on
/// loopback, so a healthy run finishes in seconds.
const LARGE_BODY_DEADLINE: Duration = Duration::from_secs(180);

/// Run `task` in a scratch workdir, polling `mur run` every 250 ms. Once `deadline` passes, kill
/// it by its PID and panic: a guest that writes the whole body before dispatching never opens a
/// connection once the body outgrows the host's buffer, so the run never ends.
fn run_session_within(
    staging: &Staging,
    task: &str,
    github: &Upstream,
    deadline: Duration,
) -> Output {
    let workdir = staging.project.path().join("work");
    fs::create_dir_all(&workdir).unwrap();
    let stdout_path = staging.project.path().join("mur-run.stdout");
    let stderr_path = staging.project.path().join("mur-run.stderr");
    let mut child = mur(&staging.home)
        .current_dir(staging.project.path())
        .args([
            "run",
            "--manifest",
            staging.manifest().to_str().unwrap(),
            "--task",
            task,
            "--workdir",
            workdir.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(fs::File::create(&stdout_path).unwrap())
        .stderr(fs::File::create(&stderr_path).unwrap())
        .spawn()
        .expect("spawning `mur run`");
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("polling `mur run`") {
            break status;
        }
        if started.elapsed() >= deadline {
            let pid = child.id();
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "the request body never left the guest: `mur run` (pid {pid}) was still running \
                 after {deadline:?} and was killed; the fake GitHub recorded {} request(s)\n--- \
                 stdout ---\n{}\n--- stderr ---\n{}",
                github.requests().len(),
                fs::read_to_string(&stdout_path).unwrap_or_default(),
                fs::read_to_string(&stderr_path).unwrap_or_default()
            );
        }
        thread::sleep(Duration::from_millis(250));
    };
    eprintln!("`mur run` ended in {:?}", started.elapsed());
    Output {
        status,
        stdout: fs::read(&stdout_path).unwrap(),
        stderr: fs::read(&stderr_path).unwrap(),
    }
}

fn combined(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

// ── the scripted LLM ─────────────────────────────────────────────────────────

fn tool_use_response(tool_id: &str, input: Value) -> String {
    json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "test-model",
        "content": [{"type": "tool_use", "id": tool_id, "name": TOOL_NAME, "input": input}],
        "stop_reason": "tool_use", "stop_sequence": null,
        "usage": {"input_tokens": 1, "output_tokens": 1}
    })
    .to_string()
}

fn end_turn_response() -> String {
    json!({
        "id": "msg_2", "type": "message", "role": "assistant", "model": "test-model",
        "content": [{"type": "text", "text": "done"}],
        "stop_reason": "end_turn", "stop_sequence": null,
        "usage": {"input_tokens": 1, "output_tokens": 1}
    })
    .to_string()
}

/// One request a fake upstream received, headers lowercased.
#[derive(Debug, Clone)]
struct Recorded {
    request_line: String,
    headers: Vec<(String, String)>,
    body: String,
}

/// A loopback HTTP server answering request `n` with `responses[n]` (the last one repeats)
/// and recording every request it was sent.
struct Upstream {
    endpoint: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl Upstream {
    /// An upstream answering every request `200 OK`.
    fn start(responses: Vec<String>) -> Self {
        Self::start_with_status("200 OK", responses)
    }

    /// An upstream answering every request with `status`, such as `201 Created`.
    fn start_with_status(status: &'static str, responses: Vec<String>) -> Self {
        Self::start_scripted(
            responses
                .into_iter()
                .map(|response| (status, response))
                .collect(),
        )
    }

    /// An upstream answering request `n` with `responses[n]`, status and body (the last one
    /// repeats).
    fn start_scripted(responses: Vec<(&'static str, String)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        thread::spawn(move || {
            for (index, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { return };
                let Some(request) = read_request(&mut stream) else {
                    continue;
                };
                recorded.lock().unwrap().push(request);
                let (status, body) = &responses[index.min(responses.len() - 1)];
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        Self { endpoint, requests }
    }

    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }

    fn bodies(&self) -> Vec<Value> {
        self.requests()
            .iter()
            .map(|r| serde_json::from_str(&r.body).unwrap_or(Value::Null))
            .collect()
    }
}

fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .ok()?;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..n]);
        if let Some(i) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?.to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    let length: usize = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some(Recorded {
        request_line,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

// ── reading the tool result back ─────────────────────────────────────────────

const FENCE_CLOSE: &str = "</untrusted-content>";

/// What the untrusted fence wrapped, requiring that there was one naming `source`. Only the
/// final closer is stripped: the runtime neutralises any inner one.
fn unfence(text: &str, source: &str) -> String {
    let expected_open = format!("<untrusted-content source={source}>");
    let (open, body) = text
        .split_once('\n')
        .unwrap_or_else(|| panic!("a tool result must arrive fenced; got:\n{text}"));
    assert_eq!(
        open, expected_open,
        "the fence must name this tool; got:\n{text}"
    );
    body.strip_suffix(&format!("\n{FENCE_CLOSE}"))
        .unwrap_or_else(|| panic!("a fenced result must end at `{FENCE_CLOSE}`; got:\n{text}"))
        .to_string()
}

fn find_tool_result(requests: &[Value], tool_id: &str) -> Option<Value> {
    requests.iter().find_map(|request| {
        request
            .get("messages")?
            .as_array()?
            .iter()
            .find_map(|message| {
                (message.get("role")?.as_str()? == "user").then_some(())?;
                message
                    .get("content")?
                    .as_array()?
                    .iter()
                    .find_map(|block| {
                        (block.get("type")?.as_str()? == "tool_result"
                            && block.get("tool_use_id")?.as_str()? == tool_id)
                            .then(|| block.clone())
                    })
            })
    })
}

fn extract_result_text(tool_result: &Value) -> String {
    if let Some(text) = tool_result.get("content").and_then(Value::as_str) {
        return text.to_string();
    }
    tool_result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|blocks| {
            blocks.iter().find_map(|block| {
                (block.get("type").and_then(Value::as_str) == Some("text"))
                    .then(|| block.get("text").and_then(Value::as_str))
                    .flatten()
                    .map(str::to_string)
            })
        })
        .unwrap_or_default()
}

fn tool_result_text(llm: &Upstream, tool_id: &str) -> String {
    let block = find_tool_result(&llm.bodies(), tool_id)
        .unwrap_or_else(|| panic!("no tool_result posted for {tool_id}"));
    unfence(&extract_result_text(&block), &format!("tool:{TOOL_NAME}"))
}

/// Every regular file under `root`, recursively.
fn files_under(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                pending.push(entry.path());
            } else if file_type.is_file() {
                files.push(entry.path());
            }
        }
    }
    files
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn fake_github_pr_response() -> String {
    json!({
        "number": 1, "state": "open", "mergeable": true, "title": "t", "body": "b",
        "user": {"login": "someone"},
        "head": {"sha": "a".repeat(40), "ref": "feature-x"},
        "base": {"ref": "main"},
    })
    .to_string()
}

/// At least `min_bytes` of ASCII prose, opening with `marker` on its own line.
fn prose(marker: &str, min_bytes: usize) -> String {
    const SENTENCES: [&str; 4] = [
        "The river keeps its course past the old mill, and the miller counts the sacks again.",
        "A gardener walks the rows at dawn, pulling weeds before the sun climbs over the wall.",
        "Every evening the baker banks the oven and writes the next order on a slate.",
        "The ferry waits at the pier while a boy carries crates of apples down the ramp.",
    ];
    let mut text = format!("{marker}\n");
    let mut paragraph = 0usize;
    while text.len() < min_bytes {
        paragraph += 1;
        text.push_str(&format!("Paragraph {paragraph}. "));
        for offset in 0..SENTENCES.len() {
            text.push_str(SENTENCES[(paragraph + offset) % SENTENCES.len()]);
            text.push(' ');
        }
        text.push('\n');
    }
    text
}

// ── scenarios ────────────────────────────────────────────────────────────────

/// The operator's token reaches GitHub only on the tool's requests, attached by the runtime,
/// and nowhere else.
#[test]
#[ignore = "launches the real mur binary; run with --ignored"]
fn the_runtime_attaches_the_token_the_tool_never_holds() {
    let staging = stage();
    let github = Upstream::start(vec![fake_github_pr_response()]);
    let llm = Upstream::start(vec![
        tool_use_response("toolu_probe", json!({"op": "pr_view", "number": 1})),
        end_turn_response(),
    ]);
    staging.write_manifest(&llm.endpoint, Some(&github.endpoint));

    let Session {
        output,
        workdir,
        records,
    } = run_session(&staging);

    let requests = github.requests();
    assert!(
        !requests.is_empty(),
        "at least one request reached GitHub: {requests:?}"
    );
    assert!(
        requests[0]
            .request_line
            .starts_with("GET /repos/acme/widgets/pulls/1 "),
        "{}",
        requests[0].request_line
    );
    // pr_view sends three GETs (the PR, its reviews, its check runs); each carries exactly one
    // Authorization header, the runtime's.
    for request in &requests {
        let authorization: Vec<&str> = request
            .headers
            .iter()
            .filter(|(name, _)| name == "authorization")
            .map(|(_, value)| value.as_str())
            .collect();
        assert_eq!(
            authorization,
            [format!("Bearer {}", staging.marker)],
            "exactly one, the runtime's, on {}",
            request.request_line
        );
    }
    println!(
        "authorization headers at the fake GitHub: {} requests, one each",
        requests.len()
    );

    let marker_bytes = staging.marker.as_bytes();
    for request in llm.requests() {
        assert!(
            !request
                .headers
                .iter()
                .any(|(_, value)| contains(value.as_bytes(), marker_bytes))
                && !contains(request.body.as_bytes(), marker_bytes),
            "the token must reach only the tool's upstream, never the model's: {}",
            request.request_line
        );
    }

    let text = tool_result_text(&llm, "toolu_probe");
    assert!(text.contains("\"number\":1"), "{text}");

    let marker = staging.marker.as_bytes();
    let stdout = &output.stdout;
    let stderr = &output.stderr;
    assert!(
        !contains(stdout, marker),
        "the token must not appear on stdout"
    );
    assert!(
        !contains(stderr, marker),
        "the token must not appear on stderr"
    );
    assert!(
        workdir.is_dir(),
        "{} must be the session workdir",
        workdir.display()
    );

    assert!(
        records.is_dir(),
        "{} must be the session records directory",
        records.display()
    );
    let trace = records.join("trace.jsonl");
    assert!(
        trace.is_file(),
        "{} must be the session trace",
        trace.display()
    );

    // The only file allowed to hold the token is the operator's own global config. The records
    // directory sits under the scratch HOME, so a set keeps each file to one scan.
    let config_file = staging.home.path().join(".murmur/config.yaml");
    let files: BTreeSet<PathBuf> = [
        staging.project.path(),
        staging.home.path(),
        workdir.as_path(),
        records.as_path(),
    ]
    .into_iter()
    .flat_map(files_under)
    .filter(|file| *file != config_file)
    .collect();
    for file in &files {
        let bytes = fs::read(file).unwrap_or_default();
        assert!(
            !contains(&bytes, marker),
            "the token leaked into {}",
            file.display()
        );
    }
    assert!(
        files.contains(&trace),
        "the scan must include the session's own {} ({} files scanned)",
        trace.display(),
        files.len()
    );
    assert!(
        contains(&fs::read(&config_file).unwrap(), marker),
        "non-vacuity: the token is in the operator's config, where the scan skips it"
    );
    println!(
        "marker grep: 0 hits in {} files, including {}, stdout and stderr",
        files.len(),
        trace.display()
    );

    let stderr = String::from_utf8_lossy(stderr);
    let warning = stderr
        .lines()
        .find(|line| line.contains("W-SEC-030"))
        .unwrap_or_else(|| panic!("no W-SEC-030 on stderr:\n{stderr}"));
    assert!(warning.contains(TOOL_NAME), "{warning}");
}

/// Without `gateway:` the tool has nowhere to send the request and says so, and nothing is
/// sent.
#[test]
#[ignore = "launches the real mur binary; run with --ignored"]
fn without_a_gateway_the_tool_fails_closed() {
    let staging = stage();
    let github = Upstream::start(vec![fake_github_pr_response()]);
    let llm = Upstream::start(vec![
        tool_use_response("toolu_nogw", json!({"op": "pr_view", "number": 1})),
        end_turn_response(),
    ]);
    staging.write_manifest(&llm.endpoint, None);

    let Session { output, .. } = run_session(&staging);

    let text = tool_result_text(&llm, "toolu_nogw");
    let data: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    assert_eq!(data["error_kind"], json!("gateway_missing"), "{data}");
    assert!(
        data["message"]
            .as_str()
            .unwrap_or_default()
            .contains("tool-github entry"),
        "{data}"
    );
    assert!(github.requests().is_empty(), "nothing may reach GitHub");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("W-SEC-030"),
        "no gateway, so nothing unmetered to warn about"
    );
}

/// A `pr_create` whose body is over 5 MiB reaches GitHub whole through the gateway, far more
/// than the host's two 1 MiB body chunks hold: the tool must dispatch the request before it
/// writes the body, or the write loop blocks forever with no connection open.
#[test]
#[ignore = "launches the real mur binary; run with --ignored"]
fn a_five_mib_pr_body_reaches_github_through_the_gateway() {
    const BODY_BYTES: usize = 5 * 1024 * 1024;
    let staging = stage();
    let marker = format!("LARGE-PR-BODY-MARKER-{}", std::process::id());
    let body = prose(&marker, BODY_BYTES);
    let github = Upstream::start_with_status("201 Created", vec![fake_github_pr_response()]);
    let llm = Upstream::start(vec![
        tool_use_response(
            "toolu_big",
            json!({
                "op": "pr_create", "title": "large body", "head": "feature-x", "base": "main",
                "body": body,
            }),
        ),
        end_turn_response(),
    ]);
    staging.write_manifest(&llm.endpoint, Some(&github.endpoint));

    let output = run_session_within(
        &staging,
        "open the pull request",
        &github,
        LARGE_BODY_DEADLINE,
    );
    let text = combined(&output);
    assert!(output.status.success(), "the session must succeed:\n{text}");
    assert!(
        !text.contains("E-RUN-007") && !text.contains("trapped"),
        "the guest must not trap:\n{text}"
    );

    let requests = github.requests();
    assert_eq!(
        requests.len(),
        1,
        "one request reached GitHub: {requests:?}"
    );
    let request = &requests[0];
    assert!(
        request
            .request_line
            .starts_with("POST /repos/acme/widgets/pulls "),
        "{}",
        request.request_line
    );
    let content_length: usize = request
        .headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .map(|(_, value)| value.parse().expect("content-length is a number"))
        .expect("the request carries content-length");
    eprintln!(
        "pr body bytes: {}; request body bytes received: {}; content-length: {content_length}",
        body.len(),
        request.body.len()
    );
    assert_eq!(
        request.body.len(),
        content_length,
        "the fake GitHub must receive the whole body"
    );
    assert!(
        content_length >= BODY_BYTES,
        "body of {content_length} bytes is under {BODY_BYTES}"
    );
    let authorization: Vec<&str> = request
        .headers
        .iter()
        .filter(|(name, _)| name == "authorization")
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(
        authorization,
        [format!("Bearer {}", staging.marker)],
        "exactly one, the runtime's"
    );
    let sent: Value = serde_json::from_str(&request.body).expect("the request body is JSON");
    assert!(sent["body"] == body, "the PR body must arrive unchanged");

    let result = tool_result_text(&llm, "toolu_big");
    assert!(result.contains(r#""ok":true"#), "{result}");
    assert!(result.contains(r#""number":1"#), "{result}");
}

/// One entry, two owners: the mapped owner's token comes from `mur run`'s environment through
/// `capabilities.env.allow` and goes directly to `api_url`; the other owner's goes through the
/// gateway with the brokered key; and a refused direct call's request record reaches the trace
/// under `trace.capture: content`, with neither token anywhere on disk or in the output.
#[test]
#[ignore = "launches the real mur binary; run with --ignored"]
fn each_owner_uses_its_own_credential_and_a_refusal_reaches_the_trace() {
    const OWNER_VARIABLE: &str = "GLOBEX_GITHUB_PAT";
    let staging = stage();
    let owner_token = format!("ghp-owner-{}", staging.marker);
    let gateway = Upstream::start(vec!["[]".to_string()]);
    let direct = Upstream::start_scripted(vec![
        ("200 OK", "[]".to_string()),
        (
            "422 Unprocessable Entity",
            json!({"message": "Validation Failed",
                   "errors": [{"resource": "PullRequest", "field": "head", "code": "invalid"}]})
            .to_string(),
        ),
    ]);
    let llm = Upstream::start(vec![
        tool_use_response(
            "toolu_direct",
            json!({"op": "pr_list", "repo": "globex/gadgets"}),
        ),
        tool_use_response(
            "toolu_gateway",
            json!({"op": "pr_list", "repo": "acme/widgets"}),
        ),
        tool_use_response(
            "toolu_refused",
            json!({"op": "pr_create", "repo": "globex/gadgets", "title": "t",
                   "head": "feature-x", "base": "main"}),
        ),
        end_turn_response(),
    ]);
    let api_host = direct.endpoint.trim_start_matches("http://").to_string();
    let (tool, driver) = (&staging.tool, &staging.driver);
    fs::write(
        staging.manifest(),
        format!(
            "name: github-owner-proof\nversion: 0.1.0\nartifacts:\n\
             \x20 - name: {driver_ref}\n    version: {driver_version}\n    runtime: driver\n    \
             gateway:\n      endpoint: {llm}\n      api_key: test-key\n\
             \x20 - name: {tool_ref}\n    version: {tool_version}\n    runtime: tool\n    \
             gateway:\n      endpoint: {gateway}\n      api_key: ${{{CREDENTIAL_NAME}}}\n    \
             capabilities:\n      network:\n        allow: [\"{api_host}\"]\n    \
             config:\n      config_version: 1\n      repos: [acme/widgets, globex/gadgets]\n      \
             owners: {{globex: {OWNER_VARIABLE}}}\n      api_url: {api_url}\n\
             capabilities:\n  network:\n    allow: [\"{api_host}\"]\n  env:\n    allow: [{OWNER_VARIABLE}]\n\
             trace:\n  capture: content\n\
             inference:\n  transport: http\n  model: test-model\n  max_tokens: 1024\n  driver:\n    \
             artifact: {driver_ref}\n",
            driver_ref = driver.reference(),
            driver_version = driver.version,
            tool_ref = tool.reference(),
            tool_version = tool.version,
            llm = llm.endpoint,
            gateway = gateway.endpoint,
            api_url = direct.endpoint,
        ),
    )
    .unwrap();

    let Session {
        output,
        workdir,
        records,
    } = run_session_with_env(&staging, &[(OWNER_VARIABLE, &owner_token)]);

    let authorization = |request: &Recorded| -> Vec<String> {
        request
            .headers
            .iter()
            .filter(|(name, _)| name == "authorization")
            .map(|(_, value)| value.clone())
            .collect()
    };
    let direct_requests = direct.requests();
    assert_eq!(direct_requests.len(), 2, "{direct_requests:?}");
    assert!(direct_requests[0]
        .request_line
        .starts_with("GET /repos/globex/gadgets/pulls "));
    assert!(direct_requests[1]
        .request_line
        .starts_with("POST /repos/globex/gadgets/pulls "));
    for request in &direct_requests {
        assert_eq!(
            authorization(request),
            [format!("Bearer {owner_token}")],
            "the direct fake sees the environment's token, once: {}",
            request.request_line
        );
    }
    let gateway_requests = gateway.requests();
    assert_eq!(gateway_requests.len(), 1, "{gateway_requests:?}");
    assert!(gateway_requests[0]
        .request_line
        .starts_with("GET /repos/acme/widgets/pulls "));
    assert_eq!(
        authorization(&gateway_requests[0]),
        [format!("Bearer {}", staging.marker)],
        "the gateway fake sees the brokered token, once"
    );
    println!(
        "direct fake: {} request(s) with the env token; gateway fake: {} with the brokered one",
        direct_requests.len(),
        gateway_requests.len()
    );

    let refused: Value = serde_json::from_str(&tool_result_text(&llm, "toolu_refused")).unwrap();
    assert_eq!(refused["error_kind"], json!("upstream_error"));
    assert_eq!(refused["request"]["credential"], json!(OWNER_VARIABLE));
    assert_eq!(refused["request"]["status"], json!(422));

    let trace = fs::read_to_string(records.join("trace.jsonl")).unwrap();
    let outputs: Vec<String> = trace
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event.get("event_type").and_then(Value::as_str) == Some("tool_call"))
        .filter_map(|event| event.get("output").map(Value::to_string))
        .collect();
    let record_line = outputs
        .iter()
        .find(|output| output.contains("/repos/globex/gadgets/pulls") && output.contains("422"))
        .unwrap_or_else(|| {
            panic!("no tool_call.output in the trace holds the refusal's record:\n{trace}")
        });
    for needle in ["request", "body_bytes", OWNER_VARIABLE, "Validation Failed"] {
        assert!(record_line.contains(needle), "{needle} in {record_line}");
    }
    println!("trace tool_call.output holds the record: {record_line}");

    let config_file = staging.home.path().join(".murmur/config.yaml");
    let files: BTreeSet<PathBuf> = [
        staging.project.path(),
        staging.home.path(),
        workdir.as_path(),
        records.as_path(),
    ]
    .into_iter()
    .flat_map(files_under)
    .filter(|file| *file != config_file)
    .collect();
    for token in [staging.marker.as_str(), owner_token.as_str()] {
        assert!(
            !contains(&output.stdout, token.as_bytes()),
            "{token} on stdout"
        );
        assert!(
            !contains(&output.stderr, token.as_bytes()),
            "{token} on stderr"
        );
        for file in &files {
            assert!(
                !contains(&fs::read(file).unwrap_or_default(), token.as_bytes()),
                "a token leaked into {}",
                file.display()
            );
        }
    }
    println!(
        "token grep: 0 hits for either token in {} files, stdout and stderr",
        files.len()
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    for code in ["W-SEC-024", "W-SEC-025"] {
        println!(
            "{code} at launch: {}",
            stderr
                .lines()
                .find(|line| line.contains(code))
                .unwrap_or("(not printed)")
        );
    }
}

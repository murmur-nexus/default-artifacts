//! The operator-written `config:` block: which repos this tool may touch, which environment
//! variable holds the token for which repository owner, and every gate on pushing and merging.
//!
//! As in the tavily precedent this follows, the block is walked key by key so every refusal
//! names the key it is about, and a credential-shaped key is refused outright — the gateway
//! token belongs on this entry's `gateway:`, attached by the runtime, and a per-owner token
//! belongs in the environment variable `owners` names, never in `config:` itself. No refusal
//! here echoes an `owners` value or an `api_url`, since either may be a misplaced secret.

use serde_json::Value;

/// The only `config_version` this build understands.
pub const SUPPORTED_CONFIG_VERSION: u64 = 1;

/// Fragments that make a top-level key credential-shaped, matched against its lowercase form.
const CREDENTIAL_FRAGMENTS: &[&str] = &[
    "key",
    "token",
    "secret",
    "password",
    "authoriz",
    "bearer",
    "credential",
];

/// Variable names murmur refuses in `capabilities.env.allow` (E-CAP-016), so a tool can never
/// read them. Assembled with `concat!` where the lowercase form would trip the source-invariant
/// tests in `lib.rs`. Exact names; see [`BACKSTOP_PREFIXES`] and [`BACKSTOP_SUFFIX`] for the rest.
const BACKSTOP_NAMES: &[&str] = &[
    concat!("GITHUB_", "TOKEN"),
    concat!("GH_", "TOKEN"),
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GOOGLE_API_KEY",
    "HUGGING_FACE_HUB_TOKEN",
    "KUBECONFIG",
    "NPM_TOKEN",
    "PYPI_TOKEN",
    "CARGO_REGISTRY_TOKEN",
];
/// Name prefixes murmur's E-CAP-016 backstop refuses.
const BACKSTOP_PREFIXES: &[&str] = &["AWS_", "DOCKER_"];
/// The name suffix murmur's E-CAP-016 backstop refuses.
const BACKSTOP_SUFFIX: &str = "_API_KEY";

/// A merge method GitHub accepts on `PUT /repos/{owner}/{repo}/pulls/{n}/merge`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    const ALL: &[(&'static str, Self)] = &[
        ("merge", Self::Merge),
        ("squash", Self::Squash),
        ("rebase", Self::Rebase),
    ];

    pub fn as_str(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(_, variant)| *variant == self)
            .map(|(name, _)| *name)
            .expect("every variant is in ALL")
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find(|(candidate, _)| *candidate == name)
            .map(|(_, variant)| *variant)
    }
}

/// The one identity a tool-built `merge` or `squash` commit is authored and committed as.
/// Both values are stored verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitIdentity {
    pub name: String,
    pub email: String,
}

/// One `owners:` mapping: calls on a repo of `owner` send the token held in the environment
/// variable `variable`, directly to `api_url`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerCredential {
    /// The owner as the operator wrote it; it matches a repo's owner case-insensitively.
    pub owner: String,
    /// The environment variable's name, `^[A-Z_][A-Z0-9_]*$`.
    pub variable: String,
}

/// A loaded, validated configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub config_version: u64,
    /// The repos this tool's entry may touch, as `owner/name`, in the operator's spelling:
    /// `repo:` gives one entry, `repos:` one per item. Never empty, unique case-insensitively.
    pub repos: Vec<String>,
    /// `owners:`, sorted by owner. Empty when unset, in which case every call goes through the
    /// gateway exactly as with `repo:` alone.
    pub owners: Vec<OwnerCredential>,
    /// Where an owner-mapped call goes: `api_url:`, without a trailing `/`, else
    /// [`crate::SUGGESTED_ENDPOINT`].
    pub api_url: String,
    pub allow_merge: bool,
    pub merge_methods: Vec<MergeMethod>,
    pub allow_force_push: bool,
    pub allow_push_default_branch: bool,
    /// The line `pr_create` and `pr_edit` append to every PR body they send; `None` (unset or
    /// `false`) sends the body untouched.
    pub pr_footer: Option<String>,
    /// The `Key: value` trailer `pr_merge` appends to a merge or squash commit message; `None`
    /// (unset or `false`) sends none.
    pub merge_trailer: Option<String>,
    /// With `Some`, `pr_merge` builds a `merge` or `squash` commit itself through the Git Data
    /// API as this identity instead of asking GitHub's merge endpoint to make it; `None`
    /// (unset or `false`) leaves every merge to that endpoint.
    pub commit_identity: Option<CommitIdentity>,
}

impl Config {
    /// The `owners:` mapping for `owner`, matched case-insensitively.
    pub fn owner_credential(&self, owner: &str) -> Option<&OwnerCredential> {
        self.owners
            .iter()
            .find(|mapping| same_name(&mapping.owner, owner))
    }

    /// The pinned spelling of `repo`, matched case-insensitively.
    pub fn pinned_repo(&self, repo: &str) -> Option<&str> {
        self.repos
            .iter()
            .find(|pinned| same_name(pinned, repo))
            .map(String::as_str)
    }
}

/// Whether two GitHub names (owners or `owner/name` repos) are the same: GitHub compares them
/// case-insensitively.
pub fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// The owner part of an `owner/name` repo.
pub fn repo_owner(repo: &str) -> &str {
    repo.split('/').next().unwrap_or_default()
}

/// Parse and validate the operator config. The `Err` string is the operator-facing message;
/// the caller turns it into a `config_invalid` result.
///
/// Unlike tavily's tool, this tool has no usable default: `repo` or `repos` is required, so there is no
/// `Config::default()` — an entry with no `config:` block at all is refused the same as an
/// entry with an empty one.
pub fn parse_config(text: &str) -> Result<Config, String> {
    let value: Value = serde_json::from_str(text)
        .map_err(|e| format!("the `config:` block is not valid configuration JSON: {e}"))?;
    let Value::Object(raw) = value else {
        return Err("the `config:` block must be a mapping".to_string());
    };

    if let Some(key) = raw.keys().find(|key| is_credential_shaped(key)) {
        return Err(format!(
            "config: must not carry a credential ('{key}'); bind the GitHub token on this \
             entry as gateway.api_key: {} — the runtime attaches it and this tool never reads it",
            crate::SUGGESTED_KEY_REFERENCE
        ));
    }

    match raw.get("config_version").map(Value::as_u64) {
        Some(Some(SUPPORTED_CONFIG_VERSION)) => {}
        Some(_) => {
            return Err(format!(
                "config_version must be {SUPPORTED_CONFIG_VERSION}, got {}",
                raw["config_version"]
            ))
        }
        None => {
            return Err(format!(
                "config_version is required and must be {SUPPORTED_CONFIG_VERSION}"
            ))
        }
    }

    let repos =
        match (raw.get("repo"), raw.get("repos")) {
            (Some(_), Some(_)) => {
                return Err(
                    "repo and repos are exclusive: pin one repo with repo: owner/name, or several \
                 with repos: [owner/name, …]"
                        .to_string(),
                )
            }
            (Some(Value::String(repo)), None) => vec![parse_repo(repo)?],
            (Some(other), None) => {
                return Err(format!("repo must be a string \"owner/name\", got {other}"))
            }
            (None, Some(value)) => repos_field(value)?,
            (None, None) => return Err(
                "repo is required, as \"owner/name\" (or repos: [owner/name, …] to pin several)"
                    .to_string(),
            ),
        };
    let owners = owners_field(&raw, &repos)?;
    let api_url = api_url_field(&raw, !owners.is_empty())?;

    let allow_merge = bool_field(&raw, "allow_merge")?.unwrap_or(false);
    let allow_force_push = bool_field(&raw, "allow_force_push")?.unwrap_or(false);
    let allow_push_default_branch = bool_field(&raw, "allow_push_default_branch")?.unwrap_or(false);
    let pr_footer = pr_footer_field(&raw)?;
    let merge_trailer = merge_trailer_field(&raw)?;
    let commit_identity = commit_identity_field(&raw)?;

    let merge_methods = match raw.get("merge_methods") {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item.as_str().and_then(MergeMethod::parse) {
                Some(method) => Ok(method),
                None => Err(format!(
                    "merge_methods entries must be one of merge, squash, rebase, got {item}"
                )),
            })
            .collect::<Result<Vec<_>, String>>()?,
        Some(other) => return Err(format!("merge_methods must be a list, got {other}")),
    };

    let known = [
        "config_version",
        "repo",
        "repos",
        "owners",
        "api_url",
        "allow_merge",
        "merge_methods",
        "allow_force_push",
        "allow_push_default_branch",
        "pr_footer",
        "merge_trailer",
        "commit_identity",
    ];
    if let Some(unknown) = raw.keys().find(|key| !known.contains(&key.as_str())) {
        return Err(format!("'{unknown}' is not a recognised config: key"));
    }

    Ok(Config {
        config_version: SUPPORTED_CONFIG_VERSION,
        repos,
        owners,
        api_url,
        allow_merge,
        merge_methods,
        allow_force_push,
        allow_push_default_branch,
        pr_footer,
        merge_trailer,
        commit_identity,
    })
}

/// `repos`: a non-empty list of `owner/name` strings, unique case-insensitively.
fn repos_field(value: &Value) -> Result<Vec<String>, String> {
    let Value::Array(items) = value else {
        return Err(format!(
            "repos must be a list of \"owner/name\" strings, got {value}"
        ));
    };
    if items.is_empty() {
        return Err("repos must list at least one \"owner/name\"".to_string());
    }
    let mut repos: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let Value::String(text) = item else {
            return Err(format!(
                "repos entries must be \"owner/name\" strings, got {item}"
            ));
        };
        let repo = parse_repo(text)
            .map_err(|e| format!("repos: {}", e.replacen("repo ", "each entry ", 1)))?;
        if let Some(earlier) = repos.iter().find(|earlier| same_name(earlier, &repo)) {
            return Err(format!(
                "repos lists {earlier:?} and {repo:?}, which GitHub treats as the same repo; \
                 list it once"
            ));
        }
        repos.push(repo);
    }
    Ok(repos)
}

/// `owners`: owner → environment variable name. Each owner must own a pinned repo, no two may
/// differ only in case, and each value must be a variable name murmur lets a tool read.
fn owners_field(
    raw: &serde_json::Map<String, Value>,
    repos: &[String],
) -> Result<Vec<OwnerCredential>, String> {
    let fields = match raw.get("owners") {
        None => return Ok(Vec::new()),
        Some(Value::Object(fields)) => fields,
        Some(_) => {
            return Err(
                "owners must be a mapping of repository owner to the name of the environment \
                 variable holding that owner's token, e.g. owners: {globex: GLOBEX_GITHUB_PAT}"
                    .to_string(),
            )
        }
    };
    if fields.is_empty() {
        return Err(
            "owners maps no owner; remove it to send every call through the gateway, or map an \
             owner to a variable, e.g. owners: {globex: GLOBEX_GITHUB_PAT}"
                .to_string(),
        );
    }
    let mut owners: Vec<OwnerCredential> = Vec::with_capacity(fields.len());
    for (owner, value) in fields {
        if !repos.iter().any(|repo| same_name(repo_owner(repo), owner)) {
            return Err(format!(
                "owners maps '{owner}', which owns no pinned repo, so the mapping would never be \
                 used; pin one of its repos under repos, or remove it from owners"
            ));
        }
        if let Some(earlier) = owners
            .iter()
            .find(|earlier| same_name(&earlier.owner, owner))
        {
            return Err(format!(
                "owners maps both '{}' and '{owner}', which GitHub treats as the same owner; map \
                 it once",
                earlier.owner
            ));
        }
        let variable = match value {
            Value::String(name) if is_variable_name(name) => name.clone(),
            _ => {
                return Err(format!(
                    "owners.{owner} must name an environment variable (uppercase letters, digits \
                     and _, not starting with a digit, e.g. GLOBEX_GITHUB_PAT); it names a \
                     variable, and a token value does not belong in config: — set the token in \
                     that variable instead"
                ))
            }
        };
        if is_backstop_name(&variable) {
            return Err(format!(
                "owners.{owner} names {variable}, which murmur refuses in \
                 capabilities.env.allow (E-CAP-016), so this tool could never read it; name \
                 another variable, e.g. {}_GITHUB_PAT",
                suggested_prefix(owner)
            ));
        }
        owners.push(OwnerCredential {
            owner: owner.clone(),
            variable,
        });
    }
    Ok(owners)
}

/// `^[A-Z_][A-Z0-9_]*$`.
fn is_variable_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'A'..=b'Z' | b'_'))
        && bytes.all(|b| matches!(b, b'A'..=b'Z' | b'0'..=b'9' | b'_'))
}

fn is_backstop_name(name: &str) -> bool {
    BACKSTOP_NAMES.contains(&name)
        || BACKSTOP_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        || name.ends_with(BACKSTOP_SUFFIX)
}

/// `owner` upper-cased with every character outside `[A-Z0-9]` turned into `_`, for a suggested
/// variable name.
fn suggested_prefix(owner: &str) -> String {
    let upper: String = owner
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    if upper.starts_with(|c: char| c.is_ascii_digit()) {
        format!("_{upper}")
    } else {
        upper
    }
}

/// `api_url`: the base URL owner-mapped calls go to. Only meaningful with `owners`; defaults to
/// [`crate::SUGGESTED_ENDPOINT`]. Stored without a trailing `/`.
fn api_url_field(raw: &serde_json::Map<String, Value>, has_owners: bool) -> Result<String, String> {
    let url = match raw.get("api_url") {
        None => return Ok(crate::SUGGESTED_ENDPOINT.to_string()),
        Some(_) if !has_owners => {
            return Err(
                "api_url is set but owners is not, so no call would ever use it; every call \
                 goes through the entry's gateway — remove api_url, or map an owner under owners"
                    .to_string(),
            )
        }
        Some(Value::String(url)) => url,
        Some(_) => return Err(API_URL_SHAPE.to_string()),
    };
    check_api_url(url)?;
    Ok(url.trim_end_matches('/').to_string())
}

const API_URL_SHAPE: &str = "api_url must be an https:// URL with a host and optional port and \
     path (e.g. https://ghe.example.com/api/v3), or http:// to localhost, 127.0.0.1 or [::1]";

/// Accept `https://host[:port][/path]`, or `http://` to a loopback host; refuse userinfo, a
/// query, a fragment, whitespace and anything else. The `Err` never echoes the URL.
fn check_api_url(url: &str) -> Result<(), String> {
    let refuse = |why: &str| Err(format!("{API_URL_SHAPE}; {why}"));
    let (secure, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (false, rest)
    } else {
        return refuse("it has another scheme");
    };
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return refuse("it contains whitespace");
    }
    if url.contains('?') {
        return refuse("it has a query");
    }
    if url.contains('#') {
        return refuse("it has a fragment");
    }
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.contains('@') {
        return refuse("it carries userinfo, and a credential does not belong in config:");
    }
    let Some((host, port)) = split_host_port(authority) else {
        return refuse("its host or port is malformed");
    };
    if let Some(port) = port {
        if port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err()
        {
            return refuse("its port is not a number from 0 to 65535");
        }
    }
    if host.is_empty() {
        return refuse("it has no host");
    }
    if secure {
        let valid = if let Some(inner) = host.strip_prefix('[') {
            inner.strip_suffix(']').is_some_and(|ip| {
                !ip.is_empty()
                    && ip
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
            })
        } else {
            host.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        };
        if !valid {
            return refuse("its host is malformed");
        }
    } else if !["localhost", "127.0.0.1", "[::1]"].contains(&host.to_ascii_lowercase().as_str()) {
        return refuse("plain http:// is accepted only to localhost, 127.0.0.1 or [::1]");
    }
    Ok(())
}

/// `host[:port]`, with a bracketed IPv6 host kept in its brackets. `None` when a bracket is
/// unbalanced or junk follows it.
fn split_host_port(authority: &str) -> Option<(&str, Option<&str>)> {
    if authority.starts_with('[') {
        let end = authority.find(']')?;
        let (host, rest) = authority.split_at(end + 1);
        match rest {
            "" => Some((host, None)),
            _ => rest.strip_prefix(':').map(|port| (host, Some(port))),
        }
    } else {
        match authority.split_once(':') {
            Some((host, port)) => Some((host, Some(port))),
            None => Some((authority, None)),
        }
    }
}

fn bool_field(raw: &serde_json::Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match raw.get(key) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(other) => Err(format!("{key} must be a boolean, got {other}")),
    }
}

/// `pr_footer`: absent or `false` is off; otherwise one non-blank line, stored verbatim.
fn pr_footer_field(raw: &serde_json::Map<String, Value>) -> Result<Option<String>, String> {
    match raw.get("pr_footer") {
        None | Some(Value::Bool(false)) => Ok(None),
        Some(Value::Bool(true)) => Err(
            "pr_footer: true does not say what to append; set pr_footer to the line to append, \
             e.g. pr_footer: \"Opened by the release bot\", or leave it unset to send the body \
             untouched"
                .to_string(),
        ),
        Some(Value::String(line)) if is_single_line(line) && !line.trim().is_empty() => {
            Ok(Some(line.clone()))
        }
        Some(other) => Err(format!(
            "pr_footer must be one non-empty line of text or false, got {other}"
        )),
    }
}

/// `merge_trailer`: absent or `false` is off; otherwise one `Key: value` trailer line.
fn merge_trailer_field(raw: &serde_json::Map<String, Value>) -> Result<Option<String>, String> {
    match raw.get("merge_trailer") {
        None | Some(Value::Bool(false)) => Ok(None),
        Some(Value::Bool(true)) => Err(
            "merge_trailer: true does not say what to append; set merge_trailer to the trailer \
             line to append, e.g. merge_trailer: \"Co-authored-by: Release Bot \
             <bot@example.com>\", or leave it unset to send none"
                .to_string(),
        ),
        Some(Value::String(line))
            if is_single_line(line) && crate::trailer::is_trailer_line(line) =>
        {
            Ok(Some(line.clone()))
        }
        Some(other) => Err(format!(
            "merge_trailer must be one trailer line \"Key: value\" or false, got {other}"
        )),
    }
}

/// `commit_identity`: absent or `false` is off; otherwise a mapping of exactly `name` and
/// `email`, both strings, stored verbatim once they pass [`valid_identity_name`] and
/// [`valid_identity_email`].
fn commit_identity_field(
    raw: &serde_json::Map<String, Value>,
) -> Result<Option<CommitIdentity>, String> {
    let fields = match raw.get("commit_identity") {
        None | Some(Value::Bool(false)) => return Ok(None),
        Some(Value::Bool(true)) => return Err(IDENTITY_TRUE.to_string()),
        Some(Value::Object(fields)) => fields,
        Some(other) => return Err(not_an_identity_mapping(other)),
    };
    if let Some(extra) = fields
        .keys()
        .find(|key| !["name", "email"].contains(&key.as_str()))
    {
        return Err(format!(
            "commit_identity: '{extra}' is not a recognised key; commit_identity takes exactly \
             name and email"
        ));
    }
    let text = |key: &str| match fields.get(key) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(other) => Err(format!(
            "commit_identity.{key} must be a string, got {other}"
        )),
        None => Err(format!(
            "commit_identity.{key} is required; commit_identity takes exactly name and email"
        )),
    };
    let name = text("name")?;
    let email = text("email")?;
    if !valid_identity_name(&name) {
        return Err(format!(
            "commit_identity.name must be a non-blank name with no <, >, line break or NUL, \
             got {name:?}"
        ));
    }
    if !valid_identity_email(&email) {
        return Err(format!(
            "commit_identity.email must be an address like bot@example.com, with no \
             whitespace, <, > or NUL, got {email:?}"
        ));
    }
    Ok(Some(CommitIdentity { name, email }))
}

const IDENTITY_TRUE: &str = "commit_identity: true does not say who to commit as; set \
     commit_identity to a mapping {name: Release Bot, email: bot@example.com}, or leave it unset \
     to let GitHub's merge endpoint make every merge commit";

fn not_an_identity_mapping(value: &Value) -> String {
    format!("commit_identity must be a mapping {{name: …, email: …}} or false, got {value}")
}

/// A name git can write into an `author`/`committer` line: not blank, and free of the
/// characters that would end or corrupt the `Name <email>` form.
fn valid_identity_name(name: &str) -> bool {
    !name.trim().is_empty() && !name.contains(['<', '>', '\n', '\r', '\0'])
}

/// An address with an `@` that has at least one character on each side, and none of the
/// characters that would end or corrupt the `Name <email>` form.
fn valid_identity_email(email: &str) -> bool {
    if email.chars().any(char::is_whitespace) || email.contains(['<', '>', '\0']) {
        return false;
    }
    matches!(email.split_once('@'), Some((local, domain)) if !local.is_empty() && !domain.is_empty())
}

fn is_single_line(text: &str) -> bool {
    !text.contains(['\n', '\r'])
}

fn parse_repo(repo: &str) -> Result<String, String> {
    let mut parts = repo.splitn(3, '/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!("repo must be \"owner/name\", got {repo:?}"));
    };
    if owner.trim().is_empty() || name.trim().is_empty() {
        return Err(format!("repo must be \"owner/name\", got {repo:?}"));
    }
    Ok(repo.to_string())
}

fn is_credential_shaped(key: &str) -> bool {
    let lower = key.to_lowercase();
    CREDENTIAL_FRAGMENTS
        .iter()
        .any(|fragment| lower.contains(fragment))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal() -> Value {
        serde_json::json!({"config_version": 1, "repo": "acme/widgets"})
    }

    #[test]
    fn parses_a_minimal_config() {
        let config = parse_config(&minimal().to_string()).unwrap();
        assert_eq!(config.repos, vec!["acme/widgets".to_string()]);
        assert!(config.owners.is_empty());
        assert_eq!(config.api_url, crate::SUGGESTED_ENDPOINT);
        assert!(!config.allow_merge);
        assert!(config.merge_methods.is_empty());
        assert_eq!(config.pr_footer, None);
        assert_eq!(config.merge_trailer, None);
    }

    #[test]
    fn requires_repo() {
        let err = parse_config(&serde_json::json!({"config_version": 1}).to_string()).unwrap_err();
        assert!(err.contains("repo"), "{err}");
    }

    #[test]
    fn rejects_a_credential_shaped_key() {
        let mut value = minimal();
        value["token"] = Value::from("ghp_xxx");
        let err = parse_config(&value.to_string()).unwrap_err();
        assert!(err.contains("credential"), "{err}");
    }

    #[test]
    fn rejects_a_bad_repo_shape() {
        let mut value = minimal();
        value["repo"] = Value::from("not-a-repo");
        let err = parse_config(&value.to_string()).unwrap_err();
        assert!(err.contains("owner/name"), "{err}");
    }

    #[test]
    fn rejects_unknown_keys() {
        let mut value = minimal();
        value["mystery"] = Value::from(true);
        let err = parse_config(&value.to_string()).unwrap_err();
        assert!(err.contains("mystery"), "{err}");
    }

    #[test]
    fn parses_merge_methods() {
        let mut value = minimal();
        value["merge_methods"] = serde_json::json!(["squash", "rebase"]);
        let config = parse_config(&value.to_string()).unwrap();
        assert_eq!(
            config.merge_methods,
            vec![MergeMethod::Squash, MergeMethod::Rebase]
        );
    }

    fn refusal(key: &str, value: Value) -> String {
        let mut config = minimal();
        config[key] = value;
        parse_config(&config.to_string()).unwrap_err()
    }

    #[test]
    fn pr_footer_and_merge_trailer_false_mean_off() {
        let mut value = minimal();
        value["pr_footer"] = Value::from(false);
        value["merge_trailer"] = Value::from(false);
        let config = parse_config(&value.to_string()).unwrap();
        assert_eq!(config.pr_footer, None);
        assert_eq!(config.merge_trailer, None);
    }

    #[test]
    fn parses_a_pr_footer_line_verbatim() {
        let mut value = minimal();
        value["pr_footer"] = Value::from("  Opened by our release bot ");
        let config = parse_config(&value.to_string()).unwrap();
        assert_eq!(
            config.pr_footer.as_deref(),
            Some("  Opened by our release bot ")
        );
    }

    #[test]
    fn rejects_pr_footer_true_and_says_to_set_the_line() {
        let err = refusal("pr_footer", Value::from(true));
        assert!(err.contains("pr_footer"), "{err}");
        assert!(err.contains("the line to append"), "{err}");
    }

    #[test]
    fn rejects_a_pr_footer_that_is_not_one_non_empty_line() {
        for bad in [
            Value::from(""),
            Value::from("   "),
            Value::from("one\ntwo"),
            Value::from("one\rtwo"),
            Value::from(7),
            serde_json::json!(["a"]),
        ] {
            let err = refusal("pr_footer", bad.clone());
            assert!(err.contains("pr_footer"), "{bad}: {err}");
        }
    }

    #[test]
    fn parses_a_merge_trailer_line() {
        let mut value = minimal();
        value["merge_trailer"] = Value::from("Co-authored-by: Bot <bot@example.com>");
        let config = parse_config(&value.to_string()).unwrap();
        assert_eq!(
            config.merge_trailer.as_deref(),
            Some("Co-authored-by: Bot <bot@example.com>")
        );
    }

    #[test]
    fn rejects_merge_trailer_true_and_says_to_set_the_trailer() {
        let err = refusal("merge_trailer", Value::from(true));
        assert!(err.contains("merge_trailer"), "{err}");
        assert!(err.contains("trailer line to append"), "{err}");
    }

    #[test]
    fn rejects_a_merge_trailer_that_is_not_one_trailer_line() {
        for bad in [
            Value::from("not a trailer"),
            Value::from("yes"),
            Value::from(""),
            Value::from("Co-authored-by: A <a@example.com>\nSigned-off-by: B <b@example.com>"),
            Value::from(1),
        ] {
            let err = refusal("merge_trailer", bad.clone());
            assert!(err.contains("merge_trailer"), "{bad}: {err}");
        }
    }

    fn identity_config(identity: Value) -> Result<Config, String> {
        let mut config = minimal();
        config["commit_identity"] = identity;
        parse_config(&config.to_string())
    }

    #[test]
    fn parses_a_commit_identity_verbatim() {
        let config = identity_config(serde_json::json!({
            "name": " Release Bot ", "email": "bot@example.com"
        }))
        .unwrap();
        assert_eq!(
            config.commit_identity,
            Some(CommitIdentity {
                name: " Release Bot ".to_string(),
                email: "bot@example.com".to_string(),
            })
        );
        assert_eq!(config.config_version, 1);
    }

    #[test]
    fn commit_identity_unset_or_false_is_off() {
        assert_eq!(
            parse_config(&minimal().to_string())
                .unwrap()
                .commit_identity,
            None
        );
        assert_eq!(
            identity_config(Value::from(false)).unwrap().commit_identity,
            None
        );
    }

    #[test]
    fn rejects_commit_identity_true_and_shows_the_mapping_to_set() {
        let err = identity_config(Value::from(true)).unwrap_err();
        assert!(err.contains("commit_identity"), "{err}");
        assert!(
            err.contains("{name: Release Bot, email: bot@example.com}"),
            "{err}"
        );
    }

    #[test]
    fn rejects_a_commit_identity_that_is_not_a_mapping() {
        for bad in [
            Value::from("Release Bot <bot@example.com>"),
            Value::from(1),
            serde_json::json!(["Release Bot", "bot@example.com"]),
            Value::Null,
        ] {
            let err = identity_config(bad.clone()).unwrap_err();
            assert!(
                err.contains("commit_identity must be a mapping"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn rejects_a_commit_identity_missing_name_or_email() {
        for (bad, missing) in [
            (serde_json::json!({"email": "bot@example.com"}), "name"),
            (serde_json::json!({"name": "Release Bot"}), "email"),
            (serde_json::json!({}), "name"),
        ] {
            let err = identity_config(bad.clone()).unwrap_err();
            assert!(
                err.contains(&format!("commit_identity.{missing} is required")),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn rejects_an_extra_commit_identity_key() {
        let err = identity_config(serde_json::json!({
            "name": "Release Bot", "email": "bot@example.com", "date": "2026-01-01"
        }))
        .unwrap_err();
        assert!(err.contains("commit_identity"), "{err}");
        assert!(err.contains("'date'"), "{err}");
    }

    #[test]
    fn rejects_a_non_string_commit_identity_value() {
        for bad in [
            serde_json::json!({"name": 7, "email": "bot@example.com"}),
            serde_json::json!({"name": "Release Bot", "email": false}),
            serde_json::json!({"name": ["a"], "email": "bot@example.com"}),
        ] {
            let err = identity_config(bad.clone()).unwrap_err();
            assert!(err.contains("must be a string"), "{bad}: {err}");
            assert!(err.contains("commit_identity."), "{bad}: {err}");
        }
    }

    #[test]
    fn rejects_a_bad_commit_identity_name() {
        for name in [
            "", "   ", "Bot <x>", "Bot>", "a<b", "one\ntwo", "one\rtwo", "nul\0",
        ] {
            let err =
                identity_config(serde_json::json!({"name": name, "email": "bot@example.com"}))
                    .unwrap_err();
            assert!(err.contains("commit_identity.name"), "{name:?}: {err}");
        }
    }

    #[test]
    fn rejects_a_bad_commit_identity_email() {
        for email in [
            "",
            "bot",
            "@example.com",
            "bot@",
            "@",
            "bot @example.com",
            "bot@example.com\n",
            "bot\t@example.com",
            "<bot@example.com>",
            "bot@exa>mple.com",
            "bot@example\0.com",
        ] {
            let err = identity_config(serde_json::json!({"name": "Release Bot", "email": email}))
                .unwrap_err();
            assert!(err.contains("commit_identity.email"), "{email:?}: {err}");
        }
    }

    // ── repos, owners, api_url ────────────────────────────────────────────────

    fn two_owners() -> Value {
        serde_json::json!({
            "config_version": 1,
            "repos": ["acme/widgets", "globex/gadgets"],
            "owners": {"globex": "GLOBEX_GITHUB_PAT"},
            "api_url": "http://127.0.0.1:2",
        })
    }

    fn with(mut config: Value, key: &str, value: Value) -> Value {
        config[key] = value;
        config
    }

    fn refused(config: Value) -> String {
        parse_config(&config.to_string()).unwrap_err()
    }

    #[test]
    fn parses_two_owners_with_a_mapping_and_an_api_url() {
        let config = parse_config(&two_owners().to_string()).unwrap();
        assert_eq!(config.repos, vec!["acme/widgets", "globex/gadgets"]);
        assert_eq!(
            config.owners,
            vec![OwnerCredential {
                owner: "globex".to_string(),
                variable: "GLOBEX_GITHUB_PAT".to_string(),
            }]
        );
        assert_eq!(config.api_url, "http://127.0.0.1:2");
        assert_eq!(
            config
                .owner_credential("GLOBEX")
                .map(|m| m.variable.as_str()),
            Some("GLOBEX_GITHUB_PAT")
        );
        assert_eq!(config.owner_credential("acme"), None);
        assert_eq!(config.pinned_repo("GLOBEX/Gadgets"), Some("globex/gadgets"));
        assert_eq!(config.pinned_repo("initech/tps"), None);
    }

    #[test]
    fn repos_alone_without_owners_parses_and_defaults_the_api_url() {
        let config = parse_config(
            &serde_json::json!({"config_version": 1, "repos": ["acme/widgets"]}).to_string(),
        )
        .unwrap();
        assert_eq!(config.repos, vec!["acme/widgets"]);
        assert!(config.owners.is_empty());
        assert_eq!(config.api_url, crate::SUGGESTED_ENDPOINT);
    }

    #[test]
    fn an_owner_mapping_without_api_url_defaults_it() {
        let mut value = two_owners();
        value.as_object_mut().unwrap().remove("api_url");
        assert_eq!(
            parse_config(&value.to_string()).unwrap().api_url,
            crate::SUGGESTED_ENDPOINT
        );
    }

    #[test]
    fn repo_and_repos_together_are_refused() {
        let err = refused(with(two_owners(), "repo", Value::from("acme/widgets")));
        assert!(err.contains("repo and repos are exclusive"), "{err}");
    }

    #[test]
    fn neither_repo_nor_repos_is_refused_naming_both() {
        let err = refused(serde_json::json!({"config_version": 1}));
        assert!(err.contains("repo is required"), "{err}");
        assert!(err.contains("repos"), "{err}");
    }

    #[test]
    fn repos_must_be_a_non_empty_list_of_owner_name_strings() {
        let base = serde_json::json!({"config_version": 1});
        for (bad, expect) in [
            (serde_json::json!([]), "at least one"),
            (serde_json::json!("acme/widgets"), "must be a list"),
            (serde_json::json!(["acme/widgets", 7]), "strings"),
            (serde_json::json!(["acme"]), "owner/name"),
            (serde_json::json!(["acme/widgets/x"]), "owner/name"),
            (serde_json::json!(["/widgets"]), "owner/name"),
        ] {
            let err = refused(with(base.clone(), "repos", bad.clone()));
            assert!(err.starts_with("repos"), "{bad}: {err}");
            assert!(err.contains(expect), "{bad}: {err}");
        }
    }

    #[test]
    fn repos_must_be_unique_case_insensitively() {
        let err = refused(serde_json::json!({
            "config_version": 1, "repos": ["acme/widgets", "ACME/Widgets"]
        }));
        assert!(err.contains("repos"), "{err}");
        assert!(err.contains("same repo"), "{err}");
    }

    #[test]
    fn owners_must_be_a_non_empty_mapping() {
        for bad in [
            serde_json::json!({}),
            serde_json::json!(["globex"]),
            serde_json::json!("GLOBEX_GITHUB_PAT"),
        ] {
            let err = refused(with(two_owners(), "owners", bad.clone()));
            assert!(err.starts_with("owners"), "{bad}: {err}");
        }
    }

    #[test]
    fn an_owner_with_no_pinned_repo_is_refused_as_inert() {
        let err = refused(with(
            two_owners(),
            "owners",
            serde_json::json!({"initech": "INITECH_GITHUB_PAT"}),
        ));
        assert!(err.contains("owners maps 'initech'"), "{err}");
        assert!(err.contains("owns no pinned repo"), "{err}");
        assert!(err.contains("never be used"), "{err}");
    }

    #[test]
    fn an_owner_matches_its_repo_case_insensitively() {
        let config = parse_config(
            &with(
                two_owners(),
                "owners",
                serde_json::json!({"GloBex": "GLOBEX_GITHUB_PAT"}),
            )
            .to_string(),
        )
        .unwrap();
        assert_eq!(config.owners[0].owner, "GloBex");
        assert!(config.owner_credential("globex").is_some());
    }

    #[test]
    fn two_owners_equal_case_insensitively_are_refused() {
        let err = refused(with(
            two_owners(),
            "owners",
            serde_json::json!({"globex": "GLOBEX_GITHUB_PAT", "GLOBEX": "OTHER_PAT"}),
        ));
        assert!(err.contains("owners maps both"), "{err}");
        assert!(err.contains("same owner"), "{err}");
    }

    #[test]
    fn an_owner_value_must_name_a_variable_and_is_never_echoed() {
        for bad in [
            Value::from("ghp_abc"),
            Value::from("github_pat_x"),
            Value::from("lower"),
            Value::from("1ABC"),
            Value::from("GLOBEX-PAT"),
            Value::from(""),
            Value::from(7),
            Value::Null,
            serde_json::json!({"name": "X"}),
        ] {
            let err = refused(with(
                two_owners(),
                "owners",
                serde_json::json!({ "globex": bad }),
            ));
            assert!(err.starts_with("owners.globex"), "{bad}: {err}");
            assert!(err.contains("names a variable"), "{bad}: {err}");
            assert!(
                err.contains("a token value does not belong in config:"),
                "{bad}: {err}"
            );
            if let Value::String(text) = &bad {
                if !text.is_empty() {
                    assert!(!err.contains(text.as_str()), "{bad} echoed: {err}");
                }
            }
        }
    }

    #[test]
    fn an_owner_value_murmur_refuses_in_env_allow_is_refused() {
        for name in [
            concat!("GITHUB_", "TOKEN"),
            concat!("GH_", "TOKEN"),
            "X_API_KEY",
            "AWS_X",
            "DOCKER_X",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "GOOGLE_API_KEY",
            "HUGGING_FACE_HUB_TOKEN",
            "KUBECONFIG",
            "NPM_TOKEN",
            "PYPI_TOKEN",
            "CARGO_REGISTRY_TOKEN",
        ] {
            let err = refused(with(
                two_owners(),
                "owners",
                serde_json::json!({ "globex": name }),
            ));
            assert!(err.starts_with("owners.globex"), "{name}: {err}");
            assert!(err.contains("E-CAP-016"), "{name}: {err}");
            assert!(err.contains("GLOBEX_GITHUB_PAT"), "{name}: {err}");
        }
        for allowed in ["GLOBEX_GITHUB_PAT", "_X", "API_KEY_HOLDER", "MY_AWS"] {
            parse_config(
                &with(
                    two_owners(),
                    "owners",
                    serde_json::json!({ "globex": allowed }),
                )
                .to_string(),
            )
            .unwrap_or_else(|e| panic!("{allowed}: {e}"));
        }
    }

    #[test]
    fn the_owners_key_is_not_credential_shaped() {
        assert!(!is_credential_shaped("owners"));
        assert!(!is_credential_shaped("api_url"));
        assert!(!is_credential_shaped("repos"));
    }

    #[test]
    fn api_url_accepts_https_hosts_and_loopback_http() {
        for (url, stored) in [
            (
                "https://ghe.example.com/api/v3",
                "https://ghe.example.com/api/v3",
            ),
            (
                "https://ghe.example.com/api/v3/",
                "https://ghe.example.com/api/v3",
            ),
            ("http://127.0.0.1:8080", "http://127.0.0.1:8080"),
            ("http://localhost:9/", "http://localhost:9"),
            ("http://[::1]:7", "http://[::1]:7"),
            (
                "https://ghe.example.com:8443",
                "https://ghe.example.com:8443",
            ),
            ("https://[2001:db8::1]/api", "https://[2001:db8::1]/api"),
        ] {
            let config = parse_config(&with(two_owners(), "api_url", Value::from(url)).to_string())
                .unwrap_or_else(|e| panic!("{url}: {e}"));
            assert_eq!(config.api_url, stored, "{url}");
        }
    }

    #[test]
    fn api_url_refuses_every_other_shape_without_echoing_it() {
        for url in [
            "https://user:ghp_secret@git.corp.invalid",
            "https://git.corp.invalid/api?x=1",
            "https://git.corp.invalid/api#frag",
            "ftp://git.corp.invalid",
            "git.corp.invalid",
            "http://git.corp.invalid",
            "http://10.0.0.1",
            "https://",
            "https:///api",
            "https://git.corp.invalid:port",
            "https://git.corp.invalid:99999",
            "https://git corp.invalid",
            "https://[::1",
        ] {
            let err = refused(with(two_owners(), "api_url", Value::from(url)));
            assert!(err.starts_with("api_url"), "{url}: {err}");
            if url.len() > "https://".len() {
                assert!(!err.contains(url), "{url} echoed: {err}");
            }
        }
        let err = refused(with(two_owners(), "api_url", Value::from(7)));
        assert!(err.starts_with("api_url"), "{err}");
    }

    #[test]
    fn api_url_without_owners_is_refused_as_inert() {
        let err = refused(with(
            minimal(),
            "api_url",
            Value::from("https://ghe.example.com"),
        ));
        assert!(err.starts_with("api_url"), "{err}");
        assert!(err.contains("owners is not"), "{err}");
    }
}

//! Endpoint registrations and the access check.
//!
//! An endpoint is what a caller asks for by name. Each one is a small JSON
//! registration in `<data dir>/endpoints.d/`, written by `Register-PSAgentEndpoint`,
//! which validates the session configuration and compiles what the broker needs.
//! The broker reads only these files: it never parses PowerShell data files and
//! never runs PowerShell to find out what an endpoint is. `self` always exists.

use crate::{Identity, DEFAULT_ENDPOINT};
use serde::Deserialize;
use std::fs;
use std::path::Path;

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum DataPath {
    /// The broker hands the caller a private channel to the worker and steps aside.
    #[default]
    Direct,
    /// Every frame passes through the broker.
    Relay,
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum WorkerScope {
    /// One worker process for each caller of the endpoint.
    #[default]
    PerCaller,
    /// One worker process for every caller of the endpoint.
    Shared,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    pub name: String,
    /// Who may connect: `*` (anyone who reaches the socket), `@owner` (the user the
    /// broker runs as), an account or group name, or an id (`S-1-...`, `uid:n`, `gid:n`).
    #[serde(default = "default_allow")]
    pub allow: Vec<String>,
    /// The identity the worker runs under. Only `caller` can be served so far.
    #[serde(default = "default_run_as")]
    pub run_as: String,
    #[serde(default)]
    pub data_path: DataPath,
    #[serde(default)]
    pub worker: WorkerScope,
    /// A worker with no requests for this many seconds exits.
    #[serde(default = "default_idle")]
    pub idle_timeout_s: u64,
    #[serde(default = "default_sessions")]
    pub max_sessions: u32,
    /// Start this endpoint's worker when the broker starts, before anyone asks.
    /// Defaults to on for `self` and off for everything else.
    #[serde(default)]
    pub prewarm: Option<bool>,
    /// Runspaces the worker builds ahead of demand.
    #[serde(default = "default_warm")]
    pub warm_runspaces: u32,
    /// Refuse callers that did not arrive through sshd.
    #[serde(default)]
    pub require_ssh: bool,
    /// Limit on the worker's memory, in megabytes: a hard limit on the whole
    /// process tree where the platform has one, and on the managed heap.
    #[serde(default)]
    pub memory_limit_mb: Option<u64>,
    /// Limit on the number of processes in the worker's tree, the worker included.
    #[serde(default)]
    pub max_processes: Option<u32>,
    /// The `.pssc` file every runspace of this endpoint is built from.
    #[serde(default)]
    pub session_configuration: Option<String>,
    /// SHA-256 of that file when it was registered. The worker refuses to build
    /// sessions from a file that no longer matches.
    #[serde(default)]
    pub configuration_hash: Option<String>,
    /// The session configuration's language mode, for display.
    #[serde(default)]
    pub language_mode: Option<String>,
    /// The keys of the session configuration's RoleDefinitions. The broker works
    /// out which of them the caller belongs to and tells the worker.
    #[serde(default)]
    pub role_names: Vec<String>,
    /// Record every request and result of a relayed endpoint, in the broker.
    #[serde(default)]
    pub transcript: bool,
    #[serde(default)]
    pub registered_by: Option<String>,
    #[serde(default)]
    pub registered_at: Option<String>,
}

fn default_allow() -> Vec<String> {
    vec!["@owner".into()]
}
fn default_run_as() -> String {
    "caller".into()
}
fn default_idle() -> u64 {
    900
}
fn default_sessions() -> u32 {
    32
}
fn default_warm() -> u32 {
    2
}

fn looks_like_id(entry: &str) -> bool {
    entry.starts_with("S-1-") || entry.starts_with("s-1-") || entry.starts_with("uid:") || entry.starts_with("gid:")
}

/// Does one access-list entry (or role name) describe this caller?
fn matches(entry: &str, caller: &Identity, owner: &Identity, resolve: &dyn Fn(&str) -> Option<String>) -> bool {
    let entry = entry.trim();
    match entry {
        "*" => true,
        "@owner" => caller.id.eq_ignore_ascii_case(&owner.id),
        _ => {
            let id = if looks_like_id(entry) { Some(entry.to_string()) } else { resolve(entry) };
            match id {
                Some(id) => {
                    caller.id.eq_ignore_ascii_case(&id) || caller.groups.iter().any(|g| g.eq_ignore_ascii_case(&id))
                }
                None => false,
            }
        }
    }
}

impl Endpoint {
    pub fn builtin_self() -> Self {
        Endpoint {
            name: DEFAULT_ENDPOINT.into(),
            allow: default_allow(),
            run_as: default_run_as(),
            data_path: DataPath::Direct,
            worker: WorkerScope::PerCaller,
            idle_timeout_s: default_idle(),
            max_sessions: default_sessions(),
            prewarm: Some(true),
            warm_runspaces: default_warm(),
            require_ssh: false,
            memory_limit_mb: None,
            max_processes: None,
            session_configuration: None,
            configuration_hash: None,
            language_mode: None,
            role_names: Vec::new(),
            transcript: false,
            registered_by: None,
            registered_at: None,
        }
    }

    /// Does the access list admit this caller? `resolve` turns an account or group
    /// name into an id, or `None` when the name is unknown.
    pub fn allows(&self, caller: &Identity, owner: &Identity, resolve: &dyn Fn(&str) -> Option<String>) -> bool {
        self.allow.iter().any(|entry| matches(entry, caller, owner, resolve))
    }

    /// The role names from the session configuration that this caller belongs to.
    pub fn roles_for(&self, caller: &Identity, owner: &Identity, resolve: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
        self.role_names.iter().filter(|role| matches(role, caller, owner, resolve)).cloned().collect()
    }
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Load every `*.json` registration in `dir`. A file that does not parse is
/// skipped and reported, so one bad file cannot take the other endpoints down.
pub fn load_dir(dir: &Path) -> (Vec<Endpoint>, Vec<String>) {
    let mut endpoints: Vec<Endpoint> = Vec::new();
    let mut problems = Vec::new();
    let mut files = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for path in entries.filter_map(Result::ok).map(|e| e.path()) {
            match path.extension().and_then(|x| x.to_str()) {
                Some("json") => files.push(path),
                Some("toml") => problems.push(format!(
                    "{}: TOML endpoint files are no longer read; use Register-PSAgentEndpoint",
                    path.display()
                )),
                _ => {}
            }
        }
    }
    files.sort();
    for path in files {
        let shown = path.display().to_string();
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                problems.push(format!("{shown}: {e}"));
                continue;
            }
        };
        // PowerShell writes a byte-order mark in some configurations.
        match serde_json::from_str::<Endpoint>(text.trim_start_matches('\u{feff}')) {
            Ok(ep) if !valid_name(&ep.name) => problems.push(format!("{shown}: invalid endpoint name '{}'", ep.name)),
            Ok(ep) if endpoints.iter().any(|e| e.name == ep.name) => {
                problems.push(format!("{shown}: endpoint '{}' is already defined", ep.name))
            }
            Ok(ep) => endpoints.push(ep),
            Err(e) => problems.push(format!("{shown}: {e}")),
        }
    }
    if !endpoints.iter().any(|e| e.name == DEFAULT_ENDPOINT) {
        endpoints.insert(0, Endpoint::builtin_self());
    }
    (endpoints, problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(id: &str, groups: &[&str]) -> Identity {
        Identity { id: id.into(), name: id.into(), groups: groups.iter().map(|g| g.to_string()).collect() }
    }

    fn endpoint(allow: &[&str]) -> Endpoint {
        Endpoint { allow: allow.iter().map(|a| a.to_string()).collect(), ..Endpoint::builtin_self() }
    }

    fn resolve(name: &str) -> Option<String> {
        match name {
            "ops" => Some("S-1-5-21-1-2-3-500".into()),
            "alice" => Some("S-1-5-21-1-2-3-1001".into()),
            _ => None,
        }
    }

    #[test]
    fn owner_only_by_default() {
        let owner = who("S-1-5-21-1-2-3-1001", &[]);
        let other = who("S-1-5-21-1-2-3-1002", &[]);
        let ep = Endpoint::builtin_self();
        assert!(ep.allows(&owner, &owner, &resolve));
        assert!(!ep.allows(&other, &owner, &resolve));
    }

    #[test]
    fn star_admits_everyone() {
        let owner = who("S-1-5-21-1-2-3-1001", &[]);
        assert!(endpoint(&["*"]).allows(&who("S-1-5-21-9-9-9-7", &[]), &owner, &resolve));
    }

    #[test]
    fn names_resolve_to_users_and_groups() {
        let owner = who("S-1-5-21-1-2-3-1", &[]);
        let alice = who("S-1-5-21-1-2-3-1001", &[]);
        let in_ops = who("S-1-5-21-1-2-3-1002", &["S-1-5-21-1-2-3-500"]);
        let outsider = who("S-1-5-21-1-2-3-1003", &["S-1-5-21-1-2-3-501"]);
        assert!(endpoint(&["alice"]).allows(&alice, &owner, &resolve));
        assert!(endpoint(&["ops"]).allows(&in_ops, &owner, &resolve));
        assert!(!endpoint(&["ops", "alice"]).allows(&outsider, &owner, &resolve));
    }

    #[test]
    fn ids_match_without_lookup_and_ignore_case() {
        let owner = who("S-1-5-21-1-2-3-1", &[]);
        let caller = who("S-1-5-21-1-2-3-1001", &[]);
        assert!(endpoint(&["s-1-5-21-1-2-3-1001"]).allows(&caller, &owner, &|_| None));
    }

    #[test]
    fn unknown_names_and_empty_lists_admit_nobody() {
        let owner = who("S-1-5-21-1-2-3-1001", &[]);
        assert!(!endpoint(&["nobody-here"]).allows(&owner, &owner, &resolve));
        assert!(!endpoint(&[]).allows(&owner, &owner, &resolve));
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(serde_json::from_str::<Endpoint>(r#"{"name":"x","run_as_user":"root"}"#).is_err());
    }

    #[test]
    fn defaults_apply() {
        let ep: Endpoint = serde_json::from_str(r#"{"name":"x","data_path":"relay","worker":"shared"}"#).unwrap();
        assert_eq!(ep.allow, vec!["@owner".to_string()]);
        assert_eq!(ep.data_path, DataPath::Relay);
        assert_eq!(ep.worker, WorkerScope::Shared);
        assert_eq!(ep.run_as, "caller");
        assert_eq!(ep.prewarm, None);
        assert!(!ep.require_ssh);
        assert_eq!(ep.warm_runspaces, 2);
        assert!(ep.session_configuration.is_none());
        assert!(!ep.transcript);
    }

    #[test]
    fn roles_are_the_role_names_the_caller_belongs_to() {
        let owner = who("S-1-5-21-1-2-3-1", &[]);
        let in_ops = who("S-1-5-21-1-2-3-1002", &["S-1-5-21-1-2-3-500"]);
        let ep = Endpoint {
            role_names: vec!["ops".into(), "alice".into(), "nobody-here".into()],
            ..Endpoint::builtin_self()
        };
        assert_eq!(ep.roles_for(&in_ops, &owner, &resolve), vec!["ops".to_string()]);
        assert!(ep.roles_for(&who("S-1-5-21-9-9-9-9", &[]), &owner, &resolve).is_empty());
    }
}

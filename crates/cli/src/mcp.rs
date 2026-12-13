//! `forkrail mcp`: an MCP server (modelcontextprotocol.io) on this process's stdin and stdout, for
//! coding agents such as Claude Code, Codex and Cursor. An agent deploys the folder it works in,
//! waits for the build, reads why it failed, reads the app's logs, rolls back, and sets env vars,
//! as the person signed in on this machine (`forkrail login`, or the `login` tool) and with their
//! role: an agent can do what its person may do and no more. The answers come from agent.rs.
//!
//! The protocol: JSON-RPC 2.0, one message a line. Stdout carries only the protocol; nothing else
//! may print there.
//!
//! A deploy uploads a folder on this machine: unlike a remote server's tools, it needs nothing in
//! the agent's context but the folder's path. Each tool call runs on its own, so a long build
//! doesn't hold up the rest, and the agent can cancel one (`notifications/cancelled`).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use hyper::Method;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use crate::agent::{self, DeployRequest, LogsQuery};
use crate::api::Client;
use crate::domains::DomainsOp;
use crate::fetch::Http;
use crate::login;

/// The protocol's versions this server speaks, newest first.
const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// How long a deploy waits for its build by default: under the minute many agents give a tool.
const DEPLOY_WAIT_S: u64 = 50;
/// The most of a docs page answered, in bytes.
const DOCS_MAX: usize = 60_000;
/// Where the docs are, as Markdown.
const DOCS: &str = "https://www.forkrail.com";

const INSTRUCTIONS: &str = "Forkrail hosts web apps: Next.js, Vite, Astro, React Router, SvelteKit, Nuxt, Express, Hono, FastAPI, Flask, static sites and more. `deploy` uploads a folder on this machine and the platform builds it; there is nothing to configure first.

- Deploy previews unless the person asks for production. A preview gets its own address and never changes what is live.
- `deploy` waits about 50 seconds. If the build is still going, call `get_deployment` with its id and `wait_seconds`.
- A failed deploy answers with the error and the build log's last lines: fix the project and deploy again. `get_build_logs` has the whole log.
- For a deployed app that misbehaves, `get_runtime_logs` shows its requests (filter with status `5xx`) and, for one request, what the app printed while it ran.
- Env vars apply to deployments made after they change: redeploy for the running app to get them. Values are never read back.
- Not signed in: call `login`, show the person the address and code it answers, and call `login` again once they have approved it.
- A team's spend budget is the person's to change, in the dashboard. A paused project stays paused until they resume it: say so rather than working around it.
- `read_docs` reads the platform's documentation.";

/// `forkrail mcp`: serve until stdin closes.
pub async fn serve() -> Result<()> {
    let (out, mut outbox) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(message) = outbox.recv().await {
            let mut line = serde_json::to_vec(&message).unwrap_or_default();
            line.push(b'\n');
            if stdout.write_all(&line).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });
    let server = Arc::new(Server { out, running: Mutex::new(HashMap::new()), pending: tokio::sync::Mutex::new(None) });
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await.context("reading stdin")? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            // Batches, as 2025-03-26 has them.
            Ok(Value::Array(messages)) => messages.into_iter().for_each(|m| server.clone().receive(m)),
            Ok(message) => server.clone().receive(message),
            Err(e) => server.send(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": format!("not JSON: {e}") } })),
        }
    }
    // The agent is gone: so is anything it was waiting for.
    for (_, task) in server.running.lock().unwrap().drain() {
        task.abort();
    }
    drop(server);
    let _ = writer.await;
    Ok(())
}

struct Server {
    out: mpsc::UnboundedSender<Value>,
    /// Tool calls under way, by request id, to cancel.
    running: Mutex<HashMap<String, AbortHandle>>,
    /// A login begun by the `login` tool, waiting for the person.
    pending: tokio::sync::Mutex<Option<login::Pending>>,
}

impl Server {
    fn send(&self, message: Value) {
        let _ = self.out.send(message);
    }

    fn answer(&self, id: &Value, result: Value) {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    fn fail(&self, id: &Value, code: i64, message: &str) {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }));
    }

    fn receive(self: Arc<Self>, message: Value) {
        let method = message.get("method").and_then(Value::as_str).unwrap_or_default().to_owned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = message.get("id").cloned().filter(|id| !id.is_null()) else {
            // A notification: nothing is answered.
            if method == "notifications/cancelled"
                && let Some(task) = params.get("requestId").and_then(|id| self.running.lock().unwrap().remove(&id.to_string()))
            {
                task.abort();
            }
            return;
        };
        if method.is_empty() {
            // An answer to something this server never asks.
            return;
        }
        match method.as_str() {
            "initialize" => {
                let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
                let version = VERSIONS.iter().find(|v| **v == asked).copied().unwrap_or(VERSIONS[0]);
                self.answer(
                    &id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": { "tools": { "listChanged": false } },
                        "serverInfo": { "name": "forkrail", "title": "Forkrail", "version": env!("CARGO_PKG_VERSION") },
                        "instructions": INSTRUCTIONS,
                    }),
                );
            }
            "ping" => self.answer(&id, json!({})),
            "tools/list" => self.answer(&id, json!({ "tools": tools() })),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or_default().to_owned();
                if !tools().iter().any(|t| t["name"] == name) {
                    return self.fail(&id, -32602, &format!("no tool {name:?}"));
                }
                let args = params.get("arguments").cloned().filter(|a| !a.is_null()).unwrap_or(json!({}));
                let progress = params.pointer("/_meta/progressToken").cloned();
                let key = id.to_string();
                let server = self.clone();
                // Held until the call is in the list, which it takes itself out of as it ends.
                let mut running = self.running.lock().unwrap();
                let task = tokio::spawn({
                    let (id, key) = (id.clone(), key.clone());
                    async move {
                        let step = Stepper { server: &server, token: progress, count: AtomicU64::new(0) };
                        let result = match server.call(&name, args, &step).await {
                            Ok(value) => tool_result(&value, false),
                            Err(e) => tool_result(&agent::error_value(&e), true),
                        };
                        // Cancelled meanwhile: the agent no longer wants it.
                        if server.running.lock().unwrap().remove(&key).is_some() {
                            server.answer(&id, result);
                        }
                    }
                });
                running.insert(key, task.abort_handle());
            }
            "resources/list" => self.answer(&id, json!({ "resources": [] })),
            "prompts/list" => self.answer(&id, json!({ "prompts": [] })),
            _ => self.fail(&id, -32601, &format!("no method {method}")),
        }
    }

    /// The login this machine has now: a `login` call may have just changed it.
    fn client(&self) -> Result<Client> {
        match login::resolve(|name| std::env::var(name).ok(), login::load()?)? {
            Some(saved) => Client::new(&saved),
            None => Err(crate::api::Refused { status: 401, code: Some("sign_in".into()), message: "this machine isn't signed in to Forkrail: call the login tool".into() }.into()),
        }
    }

    async fn call(&self, name: &str, args: Value, step: &Stepper<'_>) -> Result<Value> {
        let step = |text: &str| step.say(text);
        match name {
            "login" => self.login(parse(args)?).await,
            "whoami" => agent::whoami(&self.client()?).await,
            "list_projects" => agent::projects(&self.client()?).await,
            "list_deployments" => {
                let a: ProjectArgs = parse(args)?;
                agent::deployments(&self.client()?, &a.project, a.limit.unwrap_or(20)).await
            }
            "get_deployment" => {
                let a: IdArgs = parse(args)?;
                let client = self.client()?;
                match a.wait_seconds.unwrap_or(0) {
                    0 => agent::deployment(&client, &a.id).await,
                    s => agent::wait_for(&client, &a.id, Duration::from_secs(s), &step).await,
                }
            }
            "get_build_logs" => {
                let a: BuildLogArgs = parse(args)?;
                agent::build_log(&self.client()?, &a.id, a.tail.unwrap_or(200), a.errors_only).await
            }
            "deploy" => {
                let a: DeployArgs = parse(args)?;
                let client = self.client()?;
                let dir = match a.path {
                    Some(p) if !p.trim().is_empty() => PathBuf::from(p.trim()),
                    _ => std::env::current_dir()?,
                };
                let req = DeployRequest { dir, project: a.project.filter(|p| !p.is_empty()), production: a.production, no_cache: a.no_cache, ..Default::default() };
                agent::deploy(&client, req, wait(a.wait_seconds, DEPLOY_WAIT_S), &step).await
            }
            "redeploy" => {
                let a: RedeployArgs = parse(args)?;
                agent::redeploy(&self.client()?, &a.id, a.production, false, a.no_cache, wait(a.wait_seconds, DEPLOY_WAIT_S), &step).await
            }
            "promote" => agent::promote(&self.client()?, &parse::<IdArgs>(args)?.id, false).await,
            "rollback" => {
                let a: RollbackArgs = parse(args)?;
                agent::rollback(&self.client()?, &a.project, a.to.as_deref().filter(|t| !t.is_empty())).await
            }
            "cancel_deployment" => agent::cancel(&self.client()?, &parse::<IdArgs>(args)?.id).await,
            "get_runtime_logs" => agent::runtime_logs(&self.client()?, parse::<LogsQuery>(args)?).await,
            "list_env" => agent::env_list(&self.client()?, &parse::<ProjectArgs>(args)?.project).await,
            "set_env" => {
                let a: SetEnvArgs = parse(args)?;
                let targets = agent::targets_of(&a.targets)?;
                agent::env_set(&self.client()?, &a.project, &a.vars, &targets).await
            }
            "remove_env" => {
                let a: RemoveEnvArgs = parse(args)?;
                let targets = agent::targets_of(&a.targets)?;
                agent::env_remove(&self.client()?, &a.project, &a.key, &targets).await
            }
            "list_domains" => {
                let a: MaybeProject = parse(args)?;
                agent::domains(&self.client()?, DomainsOp::List { project: a.project.filter(|p| !p.is_empty()) }).await
            }
            "get_domain" => agent::domains(&self.client()?, DomainsOp::Inspect { domain: parse::<DomainArgs>(args)?.domain }).await,
            "add_domain" => {
                let a: AddDomainArgs = parse(args)?;
                let added = agent::domains(&self.client()?, DomainsOp::Add { domain: a.domain.clone(), project: a.project, redirect: None, branch: a.branch.filter(|b| !b.is_empty()) }).await?;
                let mut out = json!({ "added": added });
                out["next"] = json!(format!("Call get_domain with {} for the DNS records the person adds at their DNS provider.", a.domain));
                Ok(out)
            }
            "get_spend" => agent::spend(&self.client()?).await,
            "read_docs" => read_docs(parse::<DocsArgs>(args)?.page.as_deref()).await,
            _ => bail!("no tool {name}"),
        }
    }

    /// The `login` tool: begin a login and answer the address and code at once (the person must
    /// see the code to check it), then, called again, wait for the person to approve it.
    async fn login(&self, a: LoginArgs) -> Result<Value> {
        let mut pending = self.pending.lock().await;
        let asked = a.dashboard.as_deref().map(login::clean_api).transpose()?;
        if pending.as_ref().is_some_and(|p| asked.as_ref().is_some_and(|a| *a != p.api) || Instant::now() > p.until) {
            *pending = None;
        }
        let Some(waiting) = pending.as_ref() else {
            // Signed in already, and not asked for another dashboard: say who.
            if let Ok(client) = self.client()
                && asked.as_ref().is_none_or(|a| a == client.base())
                && let Ok(me) = agent::whoami(&client).await
            {
                return Ok(json!({ "status": "signed_in", "who": me }));
            }
            let api = login::dashboard_for(asked)?;
            let begun = login::begin(&api).await?;
            let opened = a.open_browser.unwrap_or(true) && crate::github::open_browser(&begun.verify_url);
            let out = json!({
                "status": "waiting_for_approval",
                "dashboard": begun.api,
                "verify_url": begun.verify_url,
                "user_code": begun.user_code,
                "opened_in_browser": opened,
                "next": "Show the person verify_url and user_code. They open the address, check the page shows the same code, and approve. Then call login again: it waits for their answer.",
            });
            *pending = Some(begun);
            return Ok(out);
        };
        let until = Instant::now() + wait(a.wait_seconds, DEPLOY_WAIT_S);
        loop {
            if let Some((saved, role)) = login::poll(waiting).await? {
                *pending = None;
                return Ok(json!({ "status": "signed_in", "dashboard": saved.api, "login": saved.login, "team": saved.team, "role": role }));
            }
            if Instant::now() + waiting.every > until {
                return Ok(json!({
                    "status": "waiting_for_approval",
                    "verify_url": waiting.verify_url,
                    "user_code": waiting.user_code,
                    "next": "Not approved yet. Remind the person to open verify_url and approve, then call login again.",
                }));
            }
            tokio::time::sleep(waiting.every).await;
        }
    }
}

/// A build's steps, as progress notifications when the agent asked for them.
struct Stepper<'a> {
    server: &'a Server,
    token: Option<Value>,
    count: AtomicU64,
}

impl Stepper<'_> {
    fn say(&self, text: &str) {
        let Some(token) = &self.token else { return };
        let n = self.count.fetch_add(1, Ordering::Relaxed) + 1;
        self.server.send(json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": { "progressToken": token, "progress": n, "message": text } }));
    }
}

/// A tool's answer: its JSON as text, which every agent reads.
fn tool_result(value: &Value, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": serde_json::to_string_pretty(value).unwrap_or_default() }], "isError": is_error })
}

fn parse<T: DeserializeOwned>(args: Value) -> Result<T> {
    serde_json::from_value(args).context("the tool's arguments")
}

fn wait(asked: Option<u64>, default: u64) -> Duration {
    Duration::from_secs(asked.unwrap_or(default).min(agent::MAX_WAIT_S))
}

/// The platform's docs: the index, or one page as Markdown.
async fn read_docs(page: Option<&str>) -> Result<Value> {
    let page = page.unwrap_or_default().trim().trim_start_matches('/').trim_end_matches(".md");
    let page = page.strip_prefix("docs/").unwrap_or(page);
    let url = if page.is_empty() {
        format!("{DOCS}/llms.txt")
    } else {
        let (section, slug) = match page.split_once('/') {
            Some((s @ ("frameworks" | "compare"), slug)) => (s, slug),
            Some(_) => bail!("{page:?}: a docs page's name, like `deploy` or `frameworks/nextjs`"),
            None => ("docs", page),
        };
        if slug.is_empty() || !slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            bail!("{page:?}: a docs page's name, like `deploy` or `frameworks/nextjs`");
        }
        format!("{DOCS}/{section}/{slug}.md")
    };
    let (status, body) = Http::new()?.exchange(Method::GET, &url, &[("accept", "text/markdown")], None).await.with_context(|| format!("asking {url}"))?;
    if status == 404 {
        bail!("no docs page {page:?}: read_docs without a page lists them");
    }
    if status != 200 {
        bail!("{url} answered HTTP {status}");
    }
    let mut text = String::from_utf8_lossy(&body).into_owned();
    if text.len() > DOCS_MAX {
        let mut cut = DOCS_MAX;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str("\n\n[cut short]");
    }
    Ok(json!({ "url": url, "markdown": text }))
}

/* ── arguments ───────────────────────────────────────────────── */

#[derive(Deserialize)]
struct LoginArgs {
    #[serde(default)]
    dashboard: Option<String>,
    #[serde(default)]
    wait_seconds: Option<u64>,
    #[serde(default)]
    open_browser: Option<bool>,
}

#[derive(Deserialize)]
struct ProjectArgs {
    project: String,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct MaybeProject {
    #[serde(default)]
    project: Option<String>,
}

#[derive(Deserialize)]
struct IdArgs {
    id: String,
    #[serde(default)]
    wait_seconds: Option<u64>,
}

#[derive(Deserialize)]
struct BuildLogArgs {
    id: String,
    #[serde(default)]
    tail: Option<usize>,
    #[serde(default)]
    errors_only: bool,
}

#[derive(Deserialize)]
struct DeployArgs {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    production: bool,
    #[serde(default)]
    wait_seconds: Option<u64>,
    #[serde(default)]
    no_cache: bool,
}

#[derive(Deserialize)]
struct RedeployArgs {
    id: String,
    #[serde(default)]
    production: bool,
    #[serde(default)]
    wait_seconds: Option<u64>,
    #[serde(default)]
    no_cache: bool,
}

#[derive(Deserialize)]
struct RollbackArgs {
    project: String,
    #[serde(default)]
    to: Option<String>,
}

#[derive(Deserialize)]
struct SetEnvArgs {
    project: String,
    vars: BTreeMap<String, String>,
    #[serde(default)]
    targets: Vec<String>,
}

#[derive(Deserialize)]
struct RemoveEnvArgs {
    project: String,
    key: String,
    #[serde(default)]
    targets: Vec<String>,
}

#[derive(Deserialize)]
struct DomainArgs {
    domain: String,
}

#[derive(Deserialize)]
struct AddDomainArgs {
    domain: String,
    project: String,
    #[serde(default)]
    branch: Option<String>,
}

#[derive(Deserialize)]
struct DocsArgs {
    #[serde(default)]
    page: Option<String>,
}

/* ── the tools ───────────────────────────────────────────────── */

/// The tools, as `tools/list` answers them.
fn tools() -> Vec<Value> {
    let read = json!({ "readOnlyHint": true, "openWorldHint": false });
    let adds = json!({ "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false });
    let changes = json!({ "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false });
    let id = json!({ "type": "string", "description": "A deployment's id, as deploy and list_deployments answer it." });
    let project = json!({ "type": "string", "description": "The project's name." });
    let targets = json!({
        "type": "array",
        "items": { "type": "string", "enum": ["production", "preview", "development"] },
        "description": "Which environments. All three when left out.",
    });
    let wait_s = |default: u64| json!({ "type": "integer", "minimum": 0, "maximum": agent::MAX_WAIT_S, "description": format!("How long to wait for the build to end, in seconds. Default {default}.") });
    let tool = |name: &str, title: &str, description: &str, properties: Value, required: &[&str], annotations: &Value| {
        let mut annotations = annotations.clone();
        annotations["title"] = json!(title);
        json!({
            "name": name,
            "title": title,
            "description": description,
            "inputSchema": { "type": "object", "properties": properties, "required": required, "additionalProperties": false },
            "annotations": annotations,
        })
    };
    vec![
        tool(
            "login",
            "Sign in",
            "Sign this machine in to Forkrail (Forkrail Cloud unless `dashboard` names another install). The first call answers an address and a code at once: show both to the person, who approves in their browser. Call again to wait for the approval. Signed in already, it says who.",
            json!({
                "dashboard": { "type": "string", "description": "The install's dashboard address, for a self-hosted install. Left out: the one signed in to last, else Forkrail Cloud." },
                "wait_seconds": { "type": "integer", "minimum": 0, "maximum": agent::MAX_WAIT_S, "description": "How long a second call waits for the approval. Default 50." },
                "open_browser": { "type": "boolean", "description": "Open the address in this machine's browser. Default true." },
            }),
            &[],
            &json!({ "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": true }),
        ),
        tool("whoami", "Who is signed in", "Who this machine is signed in as, in which team and dashboard, and their role.", json!({}), &[], &read),
        tool("list_projects", "List projects", "The team's projects, each with its production deployment and address.", json!({}), &[], &read),
        tool(
            "list_deployments",
            "List deployments",
            "A project's deployments, newest first: id, preview or production, status, address, when.",
            json!({ "project": project, "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "At most this many. Default 20." } }),
            &["project"],
            &read,
        ),
        tool(
            "get_deployment",
            "Get a deployment",
            "How a deployment stands (queued, building, ready, error, canceled), its addresses, and its error if it failed. With wait_seconds, waits that long for a build to end first; a failed one comes with its build log's last lines.",
            json!({ "id": id, "wait_seconds": wait_s(0) }),
            &["id"],
            &read,
        ),
        tool(
            "get_build_logs",
            "Get build logs",
            "A deployment's build log as plain lines: the last `tail` lines, or with errors_only the lines that read like a failure.",
            json!({
                "id": id,
                "tail": { "type": "integer", "minimum": 1, "maximum": 2000, "description": "How many of the last lines. Default 200." },
                "errors_only": { "type": "boolean", "description": "Only stderr and lines that read like errors." },
            }),
            &["id"],
            &read,
        ),
        tool(
            "deploy",
            "Deploy a folder",
            "Upload a folder on this machine and build it on Forkrail: a preview with its own address, or production with `production`. Its framework is found by itself (vercel.json is read too). Waits up to wait_seconds for the build; if it's still building then, call get_deployment with its id. A failed build answers its error and log's last lines.",
            json!({
                "path": { "type": "string", "description": "The project's folder, absolute (best) or relative to the folder the agent runs in. Default: that folder." },
                "project": { "type": "string", "description": "The project's name: 1-40 of a-z, 0-9 and -. Default: the folder's name. Use the same one for every deploy of this folder (AGENTS.md may name it). Names are unique on the platform: if one is taken, pick another and keep using it." },
                "production": { "type": "boolean", "description": "Deploy to production, replacing what is live. Only when the person asks. Default false: a preview." },
                "wait_seconds": wait_s(DEPLOY_WAIT_S),
                "no_cache": { "type": "boolean", "description": "Build without the build cache." },
            }),
            &[],
            &adds,
        ),
        tool(
            "redeploy",
            "Redeploy",
            "Build a deployment's source again with the project's env vars and settings as they are now: after changing env vars, say.",
            json!({
                "id": id,
                "production": { "type": "boolean", "description": "As production. Default false: a preview." },
                "wait_seconds": wait_s(DEPLOY_WAIT_S),
                "no_cache": { "type": "boolean", "description": "Build without the build cache." },
            }),
            &["id"],
            &adds,
        ),
        tool("promote", "Promote to production", "Make a ready deployment the project's production. Only when the person asks.", json!({ "id": id }), &["id"], &changes),
        tool(
            "rollback",
            "Roll back production",
            "Point a project's production back at its previous production deployment, or at deployment `to`. Instant: nothing is built.",
            json!({ "project": project, "to": { "type": "string", "description": "A deployment id that was production before. Default: the previous one." } }),
            &["project"],
            &changes,
        ),
        tool("cancel_deployment", "Cancel a build", "Stop a deployment that is queued or building.", json!({ "id": id }), &["id"], &changes),
        tool(
            "get_runtime_logs",
            "Get runtime logs",
            "A deployed project's requests (time, status, path, duration, and how many lines its app printed, errors among them), its app's own output with `output`, or one request in full with `request`.",
            json!({
                "project": project,
                "since": { "type": "string", "description": "How far back: 30m, 2h, 1d, or a UTC time. Default 1h." },
                "until": { "type": "string", "description": "Up to: 10m, or a UTC time. Default now." },
                "status": { "type": "string", "description": "Requests answered with 5xx, 4xx, or one code like 502." },
                "path": { "type": "string", "description": "Requests whose path starts with this." },
                "host": { "type": "string", "description": "Requests to this host." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "description": "At most this many. Default 50." },
                "output": { "type": "boolean", "description": "The app's output (what it printed) instead of its requests." },
                "search": { "type": "string", "description": "With output: lines containing this, any case." },
                "level": { "type": "string", "description": "With output: error, warning or info." },
                "request": { "type": "string", "description": "One request's id: it in full, with what the app printed while it ran." },
            }),
            &["project"],
            &read,
        ),
        tool("list_env", "List env vars", "A project's env var names, by environment. Values are never read back.", json!({ "project": project }), &["project"], &read),
        tool(
            "set_env",
            "Set env vars",
            "Set a project's env vars, replacing any of the same names. Deployments made afterwards get them: redeploy for the running app to see them.",
            json!({
                "project": project,
                "vars": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Names and values, like {\"DATABASE_URL\": \"...\"}." },
                "targets": targets,
            }),
            &["project", "vars"],
            &changes,
        ),
        tool(
            "remove_env",
            "Remove an env var",
            "Remove one of a project's env vars.",
            json!({ "project": project, "key": { "type": "string", "description": "The variable's name." }, "targets": targets }),
            &["project", "key"],
            &changes,
        ),
        tool(
            "list_domains",
            "List domains",
            "The team's custom domains, or one project's, with how each stands (DNS, certificate).",
            json!({ "project": { "type": "string", "description": "Only this project's." } }),
            &[],
            &read,
        ),
        tool("get_domain", "Get a domain", "How a custom domain stands and the DNS records it needs.", json!({ "domain": { "type": "string" } }), &["domain"], &read),
        tool(
            "add_domain",
            "Add a domain",
            "Give a project a custom domain: it serves production, or a git branch's newest preview with `branch`. The person then adds the DNS records get_domain shows.",
            json!({ "domain": { "type": "string", "description": "Like www.example.com." }, "project": project, "branch": { "type": "string", "description": "Serve this branch's newest preview instead of production." } }),
            &["domain", "project"],
            &adds,
        ),
        tool("get_spend", "Get spend", "The team's spend budget, what it has spent this month, and which projects are paused. Budgets are the person's to change, in the dashboard.", json!({}), &[], &read),
        tool(
            "read_docs",
            "Read the docs",
            "Forkrail's documentation as Markdown: the index of every page, or one page by name (deploy, environment-variables, domains, frameworks/nextjs, …).",
            json!({ "page": { "type": "string", "description": "A page's name from the index. Left out: the index." } }),
            &[],
            &json!({ "readOnlyHint": true, "openWorldHint": true }),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_is_described() {
        let tools = tools();
        let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "a name twice");
        for t in &tools {
            assert!(t["description"].as_str().is_some_and(|d| d.len() > 20), "{}", t["name"]);
            assert_eq!(t["inputSchema"]["type"], "object");
            for required in t["inputSchema"]["required"].as_array().unwrap() {
                assert!(t["inputSchema"]["properties"].get(required.as_str().unwrap()).is_some(), "{} requires what it doesn't have", t["name"]);
            }
        }
    }

    #[test]
    fn arguments_are_read() {
        let a: DeployArgs = parse(json!({ "path": "/tmp/app", "production": true })).unwrap();
        assert_eq!((a.path.as_deref(), a.production, a.no_cache), (Some("/tmp/app"), true, false));
        let a: SetEnvArgs = parse(json!({ "project": "web", "vars": { "A": "1" } })).unwrap();
        assert_eq!(a.vars["A"], "1");
        assert!(parse::<IdArgs>(json!({})).is_err());
        let q: LogsQuery = parse(json!({ "project": "web", "status": "5xx", "output": false })).unwrap();
        assert_eq!(q.status.as_deref(), Some("5xx"));
    }

    #[test]
    fn waits_are_capped() {
        assert_eq!(wait(None, 50), Duration::from_secs(50));
        assert_eq!(wait(Some(100_000), 50), Duration::from_secs(agent::MAX_WAIT_S));
    }
}

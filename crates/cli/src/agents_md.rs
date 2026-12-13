//! `forkrail agent init`: tell the coding agents that work in a project how it deploys, in the
//! file they read before they start, AGENTS.md (Codex, Cursor, Copilot, Gemini CLI and the rest),
//! with CLAUDE.md pointing at it for Claude Code. Forkrail's part sits between two markers, so
//! running it again replaces that part and leaves the rest of the file as it was.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::deploy::{check_project, project_dir, project_from_dir};

const START: &str = "<!-- forkrail:start -->";
const END: &str = "<!-- forkrail:end -->";
/// What makes Claude Code read AGENTS.md too: CLAUDE.md imports it.
const IMPORT: &str = "@AGENTS.md";

/// What was done to one file.
#[derive(Debug, Serialize, PartialEq)]
pub struct Written {
    pub path: PathBuf,
    /// `created`, `updated` or `unchanged`.
    pub change: &'static str,
}

#[derive(Debug, Serialize)]
pub struct Init {
    pub project: String,
    pub files: Vec<Written>,
}

/// Write Forkrail's section into `dir`'s AGENTS.md, and make CLAUDE.md import AGENTS.md. The
/// project is `project`, else the one the section named before, else the folder's name.
pub fn init(dir: &Path, project: Option<&str>) -> Result<Init> {
    let dir = project_dir(dir)?;
    let agents = dir.join("AGENTS.md");
    let before = read(&agents)?;
    let project = match project {
        Some(p) => p.to_owned(),
        None => before.as_deref().and_then(named_project).map_or_else(|| project_from_dir(&dir), Ok)?,
    };
    check_project(&project)?;
    let mut files = vec![write(&agents, before.as_deref(), &with_section(before.as_deref(), &section(&project)))?];

    let claude = dir.join("CLAUDE.md");
    let same = claude.canonicalize().ok().zip(agents.canonicalize().ok()).is_some_and(|(c, a)| c == a);
    if !same {
        let before = read(&claude)?;
        let after = with_import(before.as_deref());
        files.push(write(&claude, before.as_deref(), &after)?);
    }
    Ok(Init { project, files })
}

fn read(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn write(path: &Path, before: Option<&str>, after: &str) -> Result<Written> {
    let change = match before {
        Some(text) if text == after => "unchanged",
        Some(_) => "updated",
        None => "created",
    };
    if change != "unchanged" {
        std::fs::write(path, after).with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(Written { path: path.to_owned(), change })
}

/// The project a section written before names.
fn named_project(text: &str) -> Option<String> {
    let (_, rest) = text.split_once(START)?;
    let (section, _) = rest.split_once(END)?;
    let (_, after) = section.split_once("deploys to Forkrail as `")?;
    let (name, _) = after.split_once('`')?;
    check_project(name).is_ok().then(|| name.to_owned())
}

/// `text` with Forkrail's section in place of the one before, or added at its end.
fn with_section(text: Option<&str>, section: &str) -> String {
    let text = text.unwrap_or("");
    if let Some((head, rest)) = text.split_once(START)
        && let Some((_, tail)) = rest.split_once(END)
    {
        return format!("{head}{section}{tail}");
    }
    let mut out = text.trim_end().to_owned();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(section);
    out.push('\n');
    out
}

/// CLAUDE.md importing AGENTS.md: as it was when it does already, else with the import added.
fn with_import(text: Option<&str>) -> String {
    match text {
        Some(text) if text.lines().any(|l| l.trim() == IMPORT) => text.to_owned(),
        Some(text) if !text.trim().is_empty() => format!("{}\n\n{IMPORT}\n", text.trim_end()),
        _ => format!("{IMPORT}\n"),
    }
}

/// What agents are told. Kept short: it's read at the start of every session.
fn section(project: &str) -> String {
    format!(
        "{START}
## Deploying (Forkrail)

This folder deploys to Forkrail as `{project}`. Use that project name for every deploy of it.

- Deploy a **preview** unless the user asks for production. A preview gets its own address and
  leaves the live site alone; production changes what visitors see.
- With the Forkrail MCP tools: `deploy` (project `{project}`, the folder's absolute path), then
  `get_deployment` with `wait_seconds` until it's `ready`, and give the user its URL. A failed
  build: `get_build_logs`. Errors while it runs: `get_runtime_logs`. Going back: `rollback`.
- Without them, the CLI answers in JSON with `--json`:
  - `forkrail --json deploy . --project {project}` (add `--prod` for production)
  - `forkrail --json inspect <id> --wait 120`, `forkrail --json inspect <id> --logs`
  - `forkrail --json logs {project} --since 15m`
  - `forkrail --json rollback {project}`
- Not signed in: the MCP `login` tool gives a link for the user to open, or ask them to run
  `forkrail login`. Never ask for a token.
- Secrets go in env vars (`set_env`, or `forkrail env add`), never in committed files.
- Config is `vercel.json`, read as Vercel reads it. Docs: https://forkrail.com/llms.txt
{END}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::TempDir;

    #[test]
    fn writes_once_and_replaces_its_own_part() {
        let dir = TempDir::new("agents-md").unwrap();
        let app = dir.path().join("My Shop");
        std::fs::create_dir(&app).unwrap();
        std::fs::write(app.join("AGENTS.md"), "# Rules\n\nUse tabs.\n").unwrap();

        let first = init(&app, None).unwrap();
        assert_eq!(first.project, "my-shop");
        assert_eq!(first.files.iter().map(|w| w.change).collect::<Vec<_>>(), ["updated", "created"]);
        let agents = std::fs::read_to_string(app.join("AGENTS.md")).unwrap();
        assert!(agents.starts_with("# Rules\n\nUse tabs.\n\n<!-- forkrail:start -->"));
        assert!(agents.contains("deploys to Forkrail as `my-shop`"));
        assert_eq!(std::fs::read_to_string(app.join("CLAUDE.md")).unwrap(), "@AGENTS.md\n");

        // Again: nothing changes; the name written before is kept.
        let again = init(&app, None).unwrap();
        assert_eq!(again.files.iter().map(|w| w.change).collect::<Vec<_>>(), ["unchanged", "unchanged"]);

        // Another name replaces the section, not the user's own lines, and is kept after.
        std::fs::write(app.join("AGENTS.md"), format!("{agents}\nMore rules.\n")).unwrap();
        init(&app, Some("shop-2")).unwrap();
        let renamed = std::fs::read_to_string(app.join("AGENTS.md")).unwrap();
        assert_eq!(renamed.matches(START).count(), 1);
        assert!(renamed.contains("as `shop-2`") && renamed.ends_with("\nMore rules.\n") && renamed.starts_with("# Rules\n"));
        assert_eq!(init(&app, None).unwrap().project, "shop-2");
    }

    #[test]
    fn claude_md_gets_the_import_once() {
        assert_eq!(with_import(None), "@AGENTS.md\n");
        assert_eq!(with_import(Some("Be brief.\n")), "Be brief.\n\n@AGENTS.md\n");
        assert_eq!(with_import(Some("Be brief.\n@AGENTS.md\n")), "Be brief.\n@AGENTS.md\n");
    }

    #[test]
    fn bad_names_are_refused() {
        let dir = TempDir::new("agents-md").unwrap();
        assert!(init(dir.path(), Some("Not A Name")).is_err());
        assert!(!dir.path().join("AGENTS.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn claude_md_linked_to_agents_md_is_left_alone() {
        let dir = TempDir::new("agents-md").unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "x\n").unwrap();
        std::os::unix::fs::symlink("AGENTS.md", dir.path().join("CLAUDE.md")).unwrap();
        let done = init(dir.path(), Some("web")).unwrap();
        assert_eq!(done.files.len(), 1);
        assert!(!std::fs::read_to_string(dir.path().join("CLAUDE.md")).unwrap().contains(IMPORT));
    }
}

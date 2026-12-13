//! The open-files limit, and a build's file reads under it.
//!
//! A process in Lambda may hold 1,024 files open at most, a hard limit the builder can't raise.
//! Rollup reads up to 1,000 modules at a time (its `maxParallelFileOps`), each holding a file open
//! while it's read, so a big Vite build gets to the limit, and the next file anything opens fails
//! with EMFILE. Vite, reading a package.json to resolve an import, then says the import can't be
//! resolved although the package is there (`Rollup failed to resolve import "motion-dom"`). Which
//! import fails depends on timing, so the same build fails one time and passes the next, with the
//! build cache or without. Vercel's build machines have a far higher limit.
//!
//! Where the limit is low, the project's commands preload `openfiles_preload.cjs`
//! (`NODE_OPTIONS=--require`, after the project's own options), which reads a quarter of the limit
//! at a time at most. Measured on a TanStack Start build in the builder: 1,024 files open and
//! EMFILE without it, at most 281 with it, and the build no slower.

use std::collections::BTreeMap;

use anyhow::{Context, Result};

use crate::package::TempDir;

const PRELOAD: &str = include_str!("openfiles_preload.cjs");
/// How many files the preload reads at a time.
pub const SLOTS_ENV: &str = "FORKRAIL_READ_SLOTS";
/// Below this hard limit, a build's reads are limited.
const LOW: u64 = 8192;

/// This process's hard limit on open files, which Node raises its own to as it starts. `None`
/// where it can't be read (`/proc` is Linux's) or there's none.
pub fn hard_limit() -> Option<u64> {
    parse(&std::fs::read_to_string("/proc/self/limits").ok()?)
}

/// The hard limit in `/proc/self/limits`: `Max open files  <soft>  <hard>  files`.
fn parse(limits: &str) -> Option<u64> {
    let rest = limits.lines().find_map(|l| l.strip_prefix("Max open files"))?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Where the hard limit on open files is low, give the project's commands the preload (`env`'s
/// `NODE_OPTIONS`, after the project's own) and their share of the limit. The returned folder holds
/// the preload: it must live until the build has ended.
pub fn limit_reads(env: &mut BTreeMap<String, String>) -> Result<Option<TempDir>> {
    limit_reads_under(env, hard_limit())
}

fn limit_reads_under(env: &mut BTreeMap<String, String>, limit: Option<u64>) -> Result<Option<TempDir>> {
    let Some(limit) = limit.filter(|l| *l < LOW) else { return Ok(None) };
    let scratch = TempDir::new("reads")?;
    let preload = scratch.path().join("forkrail-reads.cjs");
    std::fs::write(&preload, PRELOAD).with_context(|| format!("writing {}", preload.display()))?;
    let options = env.get("NODE_OPTIONS").cloned().or_else(|| std::env::var("NODE_OPTIONS").ok());
    env.insert("NODE_OPTIONS".to_owned(), crate::next::with_require(options.as_deref(), &preload));
    env.insert(SLOTS_ENV.to_owned(), (limit / 4).max(16).to_string());
    Ok(Some(scratch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const LAMBDA: &str = "Limit                     Soft Limit           Hard Limit           Units     \n\
        Max cpu time              unlimited            unlimited            seconds   \n\
        Max processes             1024                 1024                 processes \n\
        Max open files            1024                 1024                 files     \n\
        Max locked memory         65536                65536                bytes     \n";

    #[test]
    fn the_hard_limit_is_read_from_proc() {
        assert_eq!(parse(LAMBDA), Some(1024));
        assert_eq!(parse(&LAMBDA.replace("1024                 1024                 files", "1024                 1048576              files")), Some(1_048_576));
        assert_eq!(parse(&LAMBDA.replace("1024                 1024                 files", "unlimited            unlimited            files")), None);
        assert_eq!(parse("Max cpu time unlimited unlimited seconds\n"), None);
    }

    #[test]
    fn reads_are_limited_only_under_a_low_limit() {
        let mut env = BTreeMap::new();
        assert!(limit_reads_under(&mut env, None).unwrap().is_none());
        assert!(limit_reads_under(&mut env, Some(65_536)).unwrap().is_none());
        assert!(env.is_empty());

        // The project's own options stay first.
        let mut env: BTreeMap<String, String> = [("NODE_OPTIONS".to_owned(), "--max-old-space-size=4096".to_owned())].into();
        let scratch = limit_reads_under(&mut env, Some(1024)).unwrap().expect("1,024 is low");
        let preload = scratch.path().join("forkrail-reads.cjs");
        assert_eq!(std::fs::read_to_string(&preload).unwrap(), PRELOAD);
        assert_eq!(env["NODE_OPTIONS"], format!("--max-old-space-size=4096 --require {}", preload.display()));
        assert_eq!(env[SLOTS_ENV], "256");
        let folder = scratch.path().to_path_buf();
        drop(scratch);
        assert!(!folder.exists(), "the preload goes when the build ends");
    }

    #[test]
    fn the_preload_reads_so_many_files_at_a_time() {
        if Command::new("node").arg("--version").output().is_err() {
            return;
        }
        let scratch = TempDir::new("reads-test").unwrap();
        let preload = scratch.path().join("preload.cjs");
        std::fs::write(&preload, PRELOAD).unwrap();
        // Counts the reads under way, beneath the preload's limit; then 200 reads through both
        // ways ES modules import it, and a file that isn't there.
        let counter = scratch.path().join("counter.cjs");
        std::fs::write(
            &counter,
            "const fsp = require('node:fs/promises'); const read = fsp.readFile; globalThis.most = 0; let now = 0;\n\
             fsp.readFile = async (...a) => { now++; globalThis.most = Math.max(globalThis.most, now); try { await new Promise((r) => setTimeout(r, 2)); return await read(...a) } finally { now-- } }\n\
             require('node:module').syncBuiltinESMExports()\n",
        )
        .unwrap();
        let script = r#"
            import { readFile } from 'node:fs/promises'
            import * as fsp from 'node:fs/promises'
            const file = process.argv[1]
            const reads = Array.from({ length: 200 }, (_, i) => (i % 2 ? readFile : fsp.readFile)(file, 'utf8'))
            const texts = await Promise.all(reads)
            const missing = await readFile(file + '.missing').then(() => 'read', (e) => e.code)
            const again = await readFile(file, 'utf8')
            console.log(JSON.stringify({ read: texts.filter((t) => t.includes('forkrail')).length, most: globalThis.most, missing, again: again.length > 0, slots: readFile.forkrailSlots }))
        "#;
        let run = |slots: Option<&str>| {
            let mut command = Command::new("node");
            command.arg("--require").arg(&counter).arg("--require").arg(&preload).arg("--input-type=module").arg("-e").arg(script).arg(&preload);
            command.env_remove(SLOTS_ENV).env_remove("NODE_OPTIONS");
            if let Some(slots) = slots {
                command.env(SLOTS_ENV, slots);
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
        };
        let limited = run(Some("8"));
        assert_eq!(limited, serde_json::json!({"read": 200, "most": 8, "missing": "ENOENT", "again": true, "slots": 8}));
        // Without the variable, nothing changes.
        let free = run(None);
        assert_eq!((free["read"].as_u64(), free["slots"].is_null()), (Some(200), true));
        assert!(free["most"].as_u64().unwrap() > 8, "{free}");
    }
}

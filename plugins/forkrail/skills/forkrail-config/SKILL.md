---
name: forkrail-config
description: Set a Forkrail project's env vars, custom domains and settings, and read the platform's docs. Use when the user asks to add or change environment variables or secrets, connect a domain, or how Forkrail handles a framework, vercel.json, regions or functions.
---

# Configuring a Forkrail project

## Env vars

- `list_env` shows each environment's names (production, preview, development). Values are never read back.
- `set_env` with `vars` (`{"NAME": "value"}`) and `targets` (all three when left out) sets them, replacing any of the same name.
- `remove_env` removes one.
- A change applies to deployments made after it: `redeploy` the current one (or deploy again) for the running app to get it.
- Never write secret values into files the project commits. Ask the person for a value rather than inventing one.

## Domains

- `add_domain` with `domain` and `project` gives the project a custom domain; `branch` serves a git branch's newest preview instead of production.
- `get_domain` shows how it stands and the DNS records the person adds at their DNS provider. The certificate follows by itself once DNS points at Forkrail.
- `list_domains` lists them.

## Settings and vercel.json

Forkrail reads `vercel.json` as Vercel does: `rewrites`, `redirects`, `headers`, `cleanUrls`, `trailingSlash`, functions' `memory` and `maxDuration`, `crons` and the rest. Prefer `vercel.json` in the project over one-off settings, so they deploy with the code.

## Docs

`read_docs` without a page lists every page; with one (`deploy`, `environment-variables`, `domains`, `frameworks/nextjs`, …) it reads it as Markdown. Read the framework's page before changing how a project builds.

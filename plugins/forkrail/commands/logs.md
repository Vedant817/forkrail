---
description: Read the Forkrail app's recent errors and what it printed
argument-hint: "[project] [since, like 30m or 2h]"
---

With the forkrail-debug skill: `get_runtime_logs` for the project in $ARGUMENTS (else this folder's), `status: "5xx"`, `since` from the arguments or `1h`. Summarize the failing paths and how often. For the worst one, read the request in full (`request` set to its id) and say what the app printed. Then suggest a fix; don't change code until asked.

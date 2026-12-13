---
description: Roll the Forkrail project's production back to its previous deployment
argument-hint: "[project] [deployment id]"
---

Roll back production on Forkrail for the project in $ARGUMENTS (else this folder's project). First call `list_deployments` and show which deployment is production now and which one the rollback goes to (the previous production one, or the id in the arguments). Ask the person to confirm, then call `rollback`, and show the production URL after.

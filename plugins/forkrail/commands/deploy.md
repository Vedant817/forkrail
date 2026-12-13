---
description: Deploy this project to Forkrail as a preview, or to production with "prod"
argument-hint: "[prod] [path]"
---

Deploy to Forkrail with the forkrail-deploy skill. Arguments: $ARGUMENTS

- Deploy a preview unless the arguments say `prod` or `production`.
- Use the app's folder (the path in the arguments, else this project's), absolute.
- Wait for the build to end, then give the URL. If it fails, read why and say what you'd fix before changing anything.

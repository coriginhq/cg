# Working in cg

- README.md is the public behavior contract. Keep code and examples consistent with it.
- This repository is one cg crate. Product code lives in src/ and npm packaging lives in npm/. Tests live in a separate repository; do not add test code here.
- Use mise tasks for build, lint, and npm packaging. Verification here uses build, lints, and read-only live CLI runs. No test-only product entrypoints.
- GitHub access is read-only, through gh api graphql. Never handle tokens or add network clients, telemetry, accounts, or login flows.
- Keep defaults and the existing CLI surface. Do not add modes or configuration without approval.
- Do not commit, push, create remotes, or publish unless asked.

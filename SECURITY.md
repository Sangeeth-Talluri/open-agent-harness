# Security policy

## Reporting a vulnerability

Please do **not** open a public issue for a security problem. Use
GitHub's private vulnerability reporting on this repository
(**Security → Report a vulnerability**), or contact the maintainer
through the channels on the repository owner's GitHub profile.

Include: the version (`oah --version`), the platform, what the
problem is, and the smallest reproduction you can manage. You should
hear back within a few days; a fix or a documented decision will
follow in a release note.

## Scope notes

- **Tools run with your permissions.** OpenAgentHarness is not a
  sandbox. The human-only gate is a *policy* boundary in the tool
  layer, not OS isolation — run untrusted tasks in a container or
  VM.
- **The human-only gate** denies configured actions (for example
  `git push`) before a tool executes, and its matcher normalizes
  separators so a gated command re-issued as data through a wrapper
  is still caught — a bypass of that matcher is in scope for this
  policy and is treated as a security bug.
- **Credentials** are read from the environment, the OS credential
  store, or provider-native chains, and are never printed by
  `oah auth status` or written to traces. `oah discover --import`
  writes env-var *name references* for secret-looking values, never
  the values themselves. Tool output is secret-redacted (assigned
  secret-named values, JWTs, URL passwords, `Authorization:`
  values, and well-known key shapes) before it reaches the model,
  the session file, traces, events, or the tool-output index —
  shape matching with honest limits, not a guarantee: a secret in
  an innocuously-named, short, split, or encoded value can still
  pass, so do not print credentials on purpose.
- Hooks are your own shell commands and run with your permissions;
  the harness bounds them (timeout, output cap, `pre_tool` deny) but
  does not vet them.

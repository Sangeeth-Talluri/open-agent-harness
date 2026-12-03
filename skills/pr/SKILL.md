---
name: pr
description: Use when writing a PR body.
---

# PR body

In this harness the agent never pushes (the human-only gate
owns that); this skill shapes the PR body a human pastes, or
the ship-phase report of an orchestrate run.

Write the PR body to this template:

```markdown
## Summary

<diagram, diff-sketch, or tree>

## Evidence

- **Before:** <screenshot/output/failing test run>
  **After:** <screenshot/output/passing test run>

## Merge Danger

**Door:** <one-way or two-way>

<optional: description>

**Blast Radius:** <one-word description>

<optional: potential ramifications of merge>
```

## Sections

Skip every preamble and keep the prose brief. Use the user's
domain language from `GLOSSARY.md`.

### Summary

Choose the smallest view that makes the key point obvious.

- Logic or an algorithm reads best as pseudocode:

```text
on(save)
  if content is unchanged
    return cached result
  write new content
  return fresh result
```

- Runtime control flow reads best as a call tree:

```text
submitForm
  createSession
    persistPrompt
    launchAgent
  navigateToSession
```

- UI structure reads best as a component tree, with the state
  and module boundaries that matter:

```text
<SessionPage> (apps/example/src/routes/session.tsx)
  useSessionEvents()
  <SessionToolbar>
    <RunSkillButton> (packages/ui)
```

- File responsibility, or a broad refactor, reads best as a
  shallow file tree:

```text
src/
├── commands/       # parses user actions
├── sessions/       # owns session state
└── transport/      # sends API requests
```

- Component interaction, control flow, or data flow can take
  a Mermaid diagram:

```mermaid
sequenceDiagram
    participant User
    participant UI
    participant Daemon
    User->>UI: choose command
    UI->>Daemon: send expanded prompt
    Daemon-->>UI: stream result
```

- Reach for `diff` when the point is the change itself and
  the surrounding shape already exists. Match the diff's
  shape to the topic.

For a component change:

```diff
 <SessionPage>
   useSessionEvents()
   <SessionToolbar>
+    <RunSkillButton />
   <SessionTimeline>
+    <SkillResultCard />
```

For a file-layout change:

```diff
 src/
 ├── commands/
+│   └── expand-skill.ts  # expands the slash command
 ├── sessions/
-└── transport.ts
+└── transport/
+    ├── client.ts
+    └── stream.ts
```

For a call-tree or call-stack change:

```diff
 submitForm
   createSession
     persistPrompt
+    expandSkillMention
     launchAgent
-  navigateToSession
+  navigateToSession
+    subscribeToEvents
```

For a state or control-flow change:

```diff
 on(save)
-  write content
+  if content is unchanged
+    return cached result
+  write new content
+  invalidate cache
```

- Show the whole block when most of it is new, when trimming
  context would hide ownership or order, or when the user
  needs a shape they can copy as a target:

```ts
function expandSkill(command: string): string {
  const skillName = command.slice(1);
  return `use the ${skillName} skill`;
}
```

#### Guidance

Place each visual beside the short text it supports. Keep
only the calls, files, props, states, and boundaries needed
to answer the user's current question or settle the point
under discussion.

One visual may suffice; several may earn their place; all of
them at once almost never do. Use judgement, and do not
overwhelm the reader.

### Evidence

Concrete proof the change works, shown as a before and an
after.

Screenshots are S-tier when the environment supports them and
the change is visual.

Execution evidence is A-tier: test results, console output.
Show the exact test that failed before and passes now, using
pseudocode where needed.

### Merge Danger

State whether this is a one-way or a two-way door. A two-way
door can be walked back through; a one-way door cannot. A PR
that rolls back cheaply is lower risk; destructive actions
and hard-to-reverse decisions are one-way doors.

The blast radius is the potential impact or scope of what
this PR introduces. Consider everything it could touch:
layout shift, breakages for consumers, mobile responsiveness,
and the like.

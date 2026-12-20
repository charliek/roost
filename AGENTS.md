# Roost

Read [CLAUDE.md](CLAUDE.md) for the project conventions, build and test commands, and branch policy.

The platform testing skills live in `.agents/skills/`. Each has a relative link in
`.claude/skills/` and `metadata.internal` set to `"true"` so `npx skills add` skips it.
The skill shipped to Roost users lives in [skills/roost/](skills/roost/SKILL.md).

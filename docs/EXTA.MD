# Documentation is not authoritative

**Do not trust the Markdown documentation as the source of truth for what the project currently does. Trust the code.**

The Markdown files in this repository are updated infrequently and may be stale, incomplete, misleading, or entirely out of date. Documentation can remain unchanged across many code changes and may take several thousand commits before a corresponding documentation update appears.

When investigating, debugging, auditing, changing, or explaining project behavior:

- Read the current implementation in the source code.
- Trace the actual callers, data flow, configuration, and runtime paths.
- Check tests and current build behavior where possible.
- Use commit history when the origin or intent of behavior matters.
- Verify every claim against the current code rather than assuming a Markdown description is accurate.

Treat Markdown documentation only as potentially useful background or historical context. It may describe behavior that no longer exists, omit newer behavior, or describe temporary diagnostic workarounds as if they were permanent.

**If documentation conflicts with the code, the code wins. Do not change correct code merely to make it match stale documentation.**

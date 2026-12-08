---
job: docs
checks: [docs_changed, examples_pass]
---
# Write documentation
1. Use `rg` and `git grep` to locate documentation for changed public behavior.
2. Update every affected public behavior in plain language.
3. Include useful examples and run them.
4. Review names, links, and expected outputs against the current implementation.

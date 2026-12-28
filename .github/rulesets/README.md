# Rules of the repository

These files are the rules that GitHub applies. GitHub does not read them by itself: after a change
of a file, someone with administrator rights has to send it.

| File | What it does | Who is exempt |
|---|---|---|
| `master-history.json` | `master` cannot be deleted, rewritten or get merge commits | nobody |
| `master-changes.json` | Changes come as pull requests, with the approval of a [code owner](../CODEOWNERS), no open conversations and a green **Pupil gate** | administrators, but only in a pull request |
| `tags-stay.json` | A version tag is never moved or deleted | nobody |
| `tags-create.json` | Only administrators make version tags, because these publish a release | administrators |

```sh
# Which rules there are, with their numbers
gh api repos/Eclipse-Softworks/IRIS/rulesets
# Send a changed file
gh api --method PUT repos/Eclipse-Softworks/IRIS/rulesets/NUMBER --input .github/rulesets/master-changes.json
```

The jobs that publish a release use the environment `release`. It accepts version tags only and
waits for the approval of the maintainer.

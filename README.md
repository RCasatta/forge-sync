# forge-sync

`forge-sync` incrementally mirrors the raw issue and code-review metadata used
for local project briefings. GitHub access is HTTPS-only and GET-only, and
anonymous unless `GITHUB_TOKEN` is set: a non-empty `GITHUB_TOKEN` is sent as a
bearer token to `api.github.com` only (redirects and proxies are refused),
raising the rate limit from 60 to 5,000 requests per hour. A fine-grained token
with read-only access to public repositories and no permissions is enough for
public repositories. For private repositories it needs read-only Issues and
Pull requests (Metadata is implied). Fine-grained tokens cannot
read check runs: each pull request's `check-runs.json` is then the marker
`{"unavailable": "forbidden"}`, and the run still completes. A failed request
reports GitHub's message and the permissions it would accept.
Private GitLab access is performed by the immutable Nix-provided `glab api`
executable using the user's existing login.

```text
forge-sync github <OWNER/REPOSITORY> <ABSOLUTE_OUTPUT_DIRECTORY>
forge-sync gitlab <HOST> <GROUP/PROJECT> <ABSOLUTE_OUTPUT_DIRECTORY>
forge-sync status <ABSOLUTE_OUTPUT_DIRECTORY>
```

Arguments have exact arity. Provider identifiers are validated before any I/O,
and destinations must be absolute paths without symlink components. A cache root
created by `forge-sync` is private (`0700` directories and `0600` files). For a
pre-existing root, its mode configures permissions for newly created content:

| Cache root | New directories | New and atomically replaced files |
| --- | --- | --- |
| `0700` | `0700` | `0600` |
| `0750` | `0750` | `0640` |
| `0770` | `0770` | `0660` |

For example:

```sh
# Private cache
install -d -m 0700 /path/to/cache

# Group-readable cache
install -d -m 0750 /path/to/cache

# Group-readable and group-writable cache
install -d -m 0770 /path/to/cache
```

Other modes are rejected, including any mode granting access to “other”. The
selected mode applies to lock files, the warning sentinel, manifests, JSON files,
and atomic replacements. Existing nested directories are not recursively
changed. The cache can contain private project data, so any group given access
must be trusted. Syncthing can synchronize Unix permission bits; the receiving
user must also belong to the applicable local group for group access to work.

Synchronization writes an in-progress manifest before requests begin and only
advances the cursor after the changed-item query and its required detail data
have succeeded. Normal GitHub runs request items updated since the successful
cursor, newest first, using a five-minute overlap. They update the complete local
open snapshot from observed state transitions instead of enumerating every open
item again. Multi-page change sets are checkpointed in `github-delta.json`;
resumed runs recheck the newest page before continuing their saved page cursor.

The first GitHub synchronization enumerates open items newest first and stores
its accumulator and next page in `github-bootstrap.json`. A later invocation
checks for new updates before resuming older pages. GitHub detail bundles have
a provider timestamp marker (`sync-meta.json`) written last, so interrupted
bundles are safely retried while completed bundles are reused. Rate exhaustion
leaves the manifest `partial` and GitHub stops with two requests remaining.

The first GitHub synchronization does not fetch items that are already closed.
Once the snapshot is complete and no reconciliation is pending, later runs
backfill that history: they list closed items newest created first and fetch
the missing detail bundles, saving progress in `github-backfill.json`. The
backfill uses only spare rate-limit budget. It stops while half of the window
(30 of the anonymous 60 requests, 2,500 of the authenticated 5,000) is still
left, because repositories synced from the same address or token share the
window and the next hourly run may start
before it resets. A failed bundle is recorded and skipped, the backfill pauses
until the next run, and the snapshot stays complete. Once finished, the
backfill costs no requests. `status` reports its progress.

Open items are fully reconciled every seven days to catch discussion activity
which does not update its parent. On GitHub, reconciliation has its own
persistent page and item progress in `github-reconciliation.json`. A successful
incremental snapshot remains usable while this background reconciliation spans
multiple rate-limit windows; `status` reports whether reconciliation is still
in progress. On GitLab, reconciliation re-fetches every open and changed item's
details within a single run and has no persistent progress.

GitLab synchronization has no checkpoint files: every run lists all open issues
and merge requests, plus items updated since the cursor. The first run has no
cursor, so it lists and fetches details for every issue and merge request in
the project, including closed and merged ones; expect it to be slow on large
projects.

GitLab synchronization prints sanitized page and item progress to stderr,
including the collection name and its final record/page counts. Each
individual `glab api` subprocess has a 30-second timeout. An MR may retain a
reference to a pipeline that GitLab has deleted or made inaccessible; a 404 for
that optional pipeline detail is recorded in `pipeline.json` as
`{"id": ID, "unavailable": "not_found"}`. A 404 for required project, issue,
or merge-request resources remains fatal.

`status` never uses the network. It returns nonzero for incomplete or
inconsistent data and reports the last completed timestamp. It deliberately
does not impose an age limit: consuming projects decide freshness requirements
from that timestamp.

Development and installation use the flake:

```sh
direnv exec . cargo test --quiet
nix build
./result/bin/forge-sync status /absolute/cache/path
```

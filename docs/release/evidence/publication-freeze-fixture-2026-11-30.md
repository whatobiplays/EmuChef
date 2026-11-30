# Publication freeze fixture evidence

**Run date:** 2026-11-30 (UTC)
**Repository:** `whatobiplays/emuchef-publication-gate-fixture-20261130` (public)
**Account:** `whatobiplays` (user ID `219249021`)
**Purpose:** Check whether an active all-tag ruleset prevents Release publication through new-tag and existing-tag paths.

The repository contained only a synthetic README and its initial commit, `96197f1a8290123abcab4501892c82b3e8da494d`. The existing-tag probe used `fixture-existing-route`, created before the ruleset was activated.

## Ruleset configuration

The active repository tag ruleset was `Publication freeze tag protection` (ID `28392243`). Its GitHub API record showed:

- target: `tag`
- enforcement: `active`
- included refs: `~ALL`; exclusions: none
- rules: `creation`, `update`, and `deletion`
- bypass actors: none
- `current_user_can_bypass`: `never`

## Results

### New tag through the Release form

The Release form selected new tag `fixture-new-route`, target `main`, and synthetic release text. Publishing failed with:

> Tag could not be created. Pre-receive hooks failed. Repository rule violations found: Cannot create ref due creations restricted.

The form also reported that the Release could not be created because of the pre-receive rule violation. A GitHub API read immediately afterward showed no Release records and only the pre-existing `fixture-existing-route` tag. The attempted tag was absent.

### Existing protected tag

The Release form selected the pre-existing `fixture-existing-route` tag while the same ruleset remained active. Publishing succeeded. The API returned Release ID `463377003`, `draft: false`, `prerelease: false`, tag `fixture-existing-route`, and no attached assets. The published page was:

<https://github.com/whatobiplays/emuchef-publication-gate-fixture-20261130/releases/tag/fixture-existing-route>

The rule configuration still had an empty bypass list and `current_user_can_bypass: never` when checked after publication.

## Acceptance impact

Under this fixture configuration, the tag ruleset blocked a Release that needed to create a tag, but it did not block publishing a Release against an existing protected tag. A tag ruleset alone therefore does not enforce EmuChef's publication freeze. Hosted publication permissions and other publishing routes remain separate acceptance requirements; this fixture does not configure EmuChef.

## Scope and cleanup

The probes used synthetic content and covered only the two Release routes relevant to the freeze assumption. No general GitHub behavior suite was run.

Cleanup completed on 2026-11-30. GitHub displayed `repository "whatobiplays/emuchef-publication-gate-fixture-20261130" successfully deleted`. A follow-up repository GET through the `whatobiplays` connection returned HTTP 404. The temporary clone at `/tmp/emuchef-publication-fixture.g6jfky` was removed.

## Related evaluator worktree record

The publication-policy correction work used the existing worktree at `/Users/daniel/.codex/worktrees/engine-publication-protection/EmuChef`, on branch `codex/engine-publication-protection`. Its pinned development-process disposition is `never-enrolled`: no GPT Repo MCP root registration or task-bound enrollment was attempted for this worktree. Local CodeGraph, TokenSave, and Serena indexing does not constitute GPT Repo MCP enrollment. The work was performed manually in this existing task worktree, without creating a Delegation v3 worktree. This records the applicable disposition under the [pinned development process](https://github.com/danielbyon/development-process/blob/a536fa90a473c346ac5df8b12125a6d2e877ee78/docs/PROCESS.md).

The evaluator implementation, hosted proposal, and current evidence distinctions are documented in [publication-freeze-proposal.md](../publication-freeze-proposal.md) and [release-readiness.md](../release-readiness.md). The fixture results above remain the only hosted enforcement experiment; no fixture was recreated for the evaluator corrections.

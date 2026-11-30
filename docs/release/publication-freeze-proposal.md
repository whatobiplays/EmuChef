# Publication freeze configuration proposal

**Status:** Proposed only. No EmuChef settings, credentials, collaborator permissions, or integrations were changed.

## Tag ruleset

Create one active repository ruleset with these values:

| Setting | Proposed value |
| --- | --- |
| Name | `EmuChef publication freeze — all tags` |
| Target | Tags |
| Included references | `~ALL` |
| Excluded references | None |
| Enforcement | Active |
| Rules | Restrict creation, update, and deletion |
| Bypass actors | None |

This blocks tag creation and mutation through the Git transport and the Release form's new-tag route. The disposable fixture showed that a Release can still be published against an existing tag while the same tag ruleset is active. The ruleset therefore cannot stand alone as the publication freeze. GitHub documents creation, update, and deletion restrictions as separate tag rules; the fixture evidence records the observed Release behavior.

## Default-branch check

Create an active branch ruleset for the repository's verified default branch, currently `main`, with this required status check:

| Setting | Proposed value |
| --- | --- |
| Name | `EmuChef publication policy check` |
| Target | Default branch (`main`; confirm before activation) |
| Required check | `Publication policy tests` |
| Expected source | GitHub Actions app (`github-actions`, ID `15368`), observed on the final candidate's passing check |
| Require up-to-date branch | Yes |
| Bypass actors | None |

The check runs the publication policy regressions. A passing check means the tests passed; it does not mean a candidate was admitted or a Release was authorized. The check protects changes to the evaluator only when the branch ruleset and its source selection are active. It does not block the Release API or other publishing routes.

## Current read-only snapshot

Read through the `whatobiplays` GitHub connection on 2026-11-30:

- Repository default branch: `main`.
- Tag refs: zero, from the repository's matching tag refs endpoint.
- Releases: zero.
- Repository and inherited rulesets: zero, with parent rulesets included in the query.
- Final candidate: `7ea00a6cc95b1f5607fe368db1ac7399504b431c`; workflow run `46471654895`.
- `Publication policy tests`: success from the GitHub Actions app (`15368`).
- `Candidate admission evaluation`: skipped. No candidate evidence was admitted.

This records read-only inventory and CI metadata only. No EmuChef settings or credentials were changed.

## Remaining read-only inventory

The current task inventory on 2026-11-30 reports zero EmuChef tags, zero Releases, and no returned rulesets. Before any activation decision, the remaining read-only inventory should record:

1. The repository's current default branch and effective branch protection/rulesets, including required check source, bypass actors, and inherited organization or enterprise rules.
2. Repository and inherited collaborator/team permissions, with administrator and write-capable identities identified.
3. Effective Actions permissions: repository and organization defaults, workflow-level permissions, and any workflow or reusable-workflow token with write scope.
4. GitHub Actions environments, protection rules, and secret names. Record metadata only; do not reveal secret values.
5. Installed GitHub Apps, OAuth applications, webhooks, deploy keys, and connected automation credentials with repository write or Release access.
6. Existing and potential publication destinations: GitHub Releases and tags, Packages and container registries, Pages, deployments, external registries, and other public artifact hosting.
7. Any direct API, UI, local automation, or third-party release path that can publish an artifact without changing a tag.

## Publication-capable paths still to account for

1. A GitHub Release can be created against an existing tag. The disposable fixture exercised this route successfully, so tag update/deletion restrictions do not close it.
2. A user or integration with Release-writing access can create a Release through GitHub's UI or API. Actions credentials with `contents: write`, personal access tokens, app installations, or other connected credentials need to be inventoried.
3. Packages, Pages, deployments, external registries, and artifact hosting have publication controls separate from tag rulesets. Their credentials and write permissions need a read-only inventory.
4. Repository workflow files currently declare read-only repository permissions. A local scan found an Actions artifact upload in the macOS qualification workflow and no explicit Release, package, or external registry publishing command in the scanned workflow and script paths. This does not establish the effective repository/organization permissions or enumerate stored credentials.

The current feature-matrix workflow does not produce `publication-candidate.json`. The read-only candidate evaluator can use authenticated run and job metadata, but no authenticated Engine/CLI qualification artifact is currently available. Synthetic policy fixtures are not qualification evidence.

GitHub's ruleset documentation describes the tag protections and required status-check source selection: [available rules for rulesets](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/available-rules-for-rulesets) and [REST API rulesets](https://docs.github.com/en/rest/repos/rules). The recorded fixture evidence is in [publication-freeze-fixture-2026-11-30.md](evidence/publication-freeze-fixture-2026-11-30.md).

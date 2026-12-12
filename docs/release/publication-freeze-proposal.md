# Publication freeze configuration and route inventory

**Status:** Active configuration verified by read-only inspection on 2026-11-30. This acceptance work made no hosted settings or permission changes.

## Active tag ruleset

| Setting | Verified value |
| --- | --- |
| Ruleset ID | `28427619` |
| Name | `EmuChef publication freeze — all tags` |
| Target | Tags |
| Included references | `~ALL` |
| Excluded references | None |
| Enforcement | Active |
| Rules | Restrict creation, updates, and deletion |
| Bypass actors | None |

The ruleset blocks creation and mutation of tag refs. The disposable fixture showed that a Release can still be published against an existing tag, so this ruleset alone does not block every Release route.

## Active `main` ruleset

| Setting | Verified value |
| --- | --- |
| Ruleset ID | `28427950` |
| Name | `EmuChef publication policy check` |
| Target | Branch `main` |
| Enforcement | Active |
| Pull request required | Yes |
| Required human approvals | None |
| Required status check | `Publication policy tests` |
| Expected check source | GitHub Actions app, ID `15368` |
| Require up-to-date branch | Yes |
| Bypass actors | None |

The required check runs publication policy regressions. Passing it means those tests passed; it does not admit a candidate or authorize a Release. Future changes to the protected publication set require explicit repository-owner authorization.

## Read-only hosted snapshot

The verified repository snapshot on 2026-11-30 had default branch `main`, zero tag refs, and zero Releases. Both rulesets above were active. Their complete configuration and empty bypass lists were independently checked in the repository settings. The read-only repository response from `GET /repos/whatobiplays/EmuChef` returned `has_pages: false` on 2026-11-30, confirming GitHub Pages was disabled.

## Repository-controlled publication routes

| Configured capability | Evidence | What it permits |
| --- | --- | --- |
| Local EmuChef and Config Editor bundles | Both Tauri configurations enable local bundle generation. Their npm package manifests set `private: true`. | A developer or build job can create local application bundles. This does not publish them to GitHub Releases or a package registry. |
| macOS qualification artifacts | `.github/workflows/emuchef-macos-qualification.yml` qualifies one local package on applicable pull requests. Explicit dispatch qualifies a second package and compares normalized content. Both modes upload sanitized evidence to `emuchef-macos-normalized-manifests` with 14-day retention. | Stores the first manifest automatically. Explicit qualification also retains the second manifest and comparison result. It does not produce `publication-candidate.json` or establish Engine release eligibility. |
| Engine feature-matrix workflow | `.github/workflows/emuchef-execution-feature-matrix.yml` runs behavior and policy checks with read-only repository permission. | Tests code; it does not publish a package or Release, and it does not produce `publication-candidate.json`. |
| Publication-admission workflow | `.github/workflows/publication-admission.yml` evaluates candidate evidence and runs policy tests with read-only permissions. It has no publishing job or upload step. | Records allow/deny predicates. The canonical evaluator always denies publication. |
| GitHub Release UI/API with an existing tag | The disposable fixture successfully published a Release against an existing tag while the tag ruleset was active. | This is a demonstrated GitHub route outside the repository workflows. EmuChef had no tags in the snapshot, and its active tag ruleset restricts creating, updating, or deleting all tags. Actor-by-actor access to this route is not established by this source inventory. |

The bounded source inventory found no configured workflow that publishes GitHub Releases, npm or Cargo packages, GitHub Packages or container images, Pages sites, deployments, or external registry artifacts. GitHub Pages was independently confirmed disabled. The existing-tag Release UI/API route described above is a hosted platform capability, not a configured publishing workflow.

The currently available authenticated evidence is GitHub run, job, check, and artifact metadata. The policy run also uses synthetic fixtures to test denial behavior. Neither those metadata nor the synthetic fixtures qualify an Engine or Operator CLI build. A trusted qualification producer and its candidate manifest do not yet exist.

This inventory is limited to checked-in workflows, packaging configuration, and the separately verified Pages setting. It does not exhaustively audit external credentials, installed-app permissions, or independent hosted publication services. Those remain outside the findings here. No permissions or credentials were changed.

## Qualification still required

The Engine feature-matrix workflow does not produce `publication-candidate.json`. The hosted evaluations in [publication-admission evidence](evidence/publication-admission-hosted-2026-11-30.md) intentionally supplied no qualification artifact, run identity, Engine or CLI identity, or release scope. They are denial evidence, not Engine qualification.

Before any Engine release can be admitted, the project still needs an authenticated evidence producer and a complete candidate manifest; the exact Engine and Operator CLI identities; successful evidence for exactly 17 required jobs (backend behavior, Android fixture contract, execution feature policy and 14 native Engine lanes) from a trusted same-repository `push` run on the default branch; a matching artifact digest and release scope; valid timestamp and run-attempt chronology; and the required native host and representative device qualification. Publication remains frozen, and the security authority remains unconfigured. The detailed gate is in [release readiness](release-readiness.md).

The existing fixture record describes its scope and result in [publication-freeze-fixture-2026-11-30.md](evidence/publication-freeze-fixture-2026-11-30.md). GitHub documents the available ruleset controls in [available rules for rulesets](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/available-rules-for-rulesets) and the [rulesets REST API](https://docs.github.com/en/rest/repos/rules).

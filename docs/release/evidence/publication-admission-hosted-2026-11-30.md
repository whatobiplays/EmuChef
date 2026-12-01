# Hosted publication-admission evidence — 2026-11-30

## Scope and authorization

The canonical workflow `.github/workflows/publication-admission.yml` was run on integrated `main` at `e6a83ff7099f456f5dd5b3ef81100853a018b2e1` in `candidate_evaluation` mode for three candidate kinds. Each run used read-only evaluation authorization. The owner approval allowed the evaluator to inspect evidence; it did not authorize a Release. Each candidate-evaluation job summary records `releaseAuthorized=false` and an admission result of `denied`.

No candidate revision, source run ID or attempt, artifact ID or digest, Engine identity, Operator CLI identity, or release scope was supplied. No qualification artifact was created or attached. The denials below therefore show the frozen policy and the evaluator's response to absent evidence. They do not qualify an Engine candidate.

## Candidate evaluations

| Candidate | Hosted run | Result and predicate-specific reasons |
| --- | --- | --- |
| Frozen EmuChef GUI | [Run 7](https://github.com/whatobiplays/EmuChef/actions/runs/46538658502) | Admission denied. `ownerApprovalExplicit`, `ownerActorAuthorized`, `workflowIdentity`, and `ownerAuthorized` passed. `candidateKindSupported`, `evidenceValid`, `publicationEnabled`, and `securityAuthorityConfigured` denied. The candidate-specific reason was `frozen_gui_application`; the policy reasons included `publication_frozen` and `security_authority_unconfigured`. Missing authenticated run and artifact evidence also produced `candidate_revision_invalid`, `source_run_identity_mismatch`, `source_workflow_untrusted`, `artifact_digest_mismatch`, `candidate_manifest_mismatch`, `required_check_missing`, and `evidence_timestamp_invalid`; Engine/CLI identity and release-scope predicates were incomplete. |
| Frozen Config Editor | [Run 8](https://github.com/whatobiplays/EmuChef/actions/runs/46538831959) | Admission denied. The owner and workflow authorization predicates passed; `candidateKindSupported`, `evidenceValid`, `publicationEnabled`, and `securityAuthorityConfigured` denied. The candidate-specific reason was `frozen_config_editor`; the policy reasons included `publication_frozen` and `security_authority_unconfigured`. The missing source, artifact, required-check, identity, scope, and timestamp evidence produced the corresponding denials listed for Run 7. |
| Unqualified Engine | [Run 9](https://github.com/whatobiplays/EmuChef/actions/runs/46539034026) | Admission denied. `candidateKindSupported`, `evidenceValid`, `publicationEnabled`, and `securityAuthorityConfigured` denied; policy reasons included `publication_frozen` and `security_authority_unconfigured`. Other reasons included `candidate_kind_unsupported` because no manifest established candidate kind, `engine_identity_incomplete`, `required_check_missing`, `source_workflow_untrusted`, `artifact_digest_mismatch`, `release_scope_mismatch`, and `evidence_timestamp_invalid`. This does not establish that Engine candidates are categorically unsupported; the run had no qualification manifest or identity. |

All three GitHub Actions runs completed successfully because the evaluator and policy-test jobs completed. A successful workflow run is not a successful admission. The workflow has no publisher, and no actual publication was attempted.

## Hosted synthetic policy regressions

[PR #104 policy run 6](https://github.com/whatobiplays/EmuChef/actions/runs/46499264683) exercised the hosted policy tests on `2c31b77c135689a43325ce2d0a54b2009bd2cae1`. That commit's tree matches the integrated `main` tree. The test job passed and retained these cases in its log:

- A missing required Engine check is rejected.
- A duplicate check cannot replace an absent expected check.
- Skipped and unsuccessful required checks fail the inventory.
- Frozen GUI and Config Editor candidates are rejected independently.
- An unqualified Engine candidate is denied.

These are synthetic policy fixtures. They test denial rules and do not provide qualification evidence for an actual Engine build.

The authenticated evidence available today consists of GitHub run, job, check, and artifact metadata. The macOS qualification workflow's two normalized local-build manifests do not supply `publication-candidate.json`. No trusted Engine qualification artifact was attached to these evaluations, and no such producer is currently available.

## Limits of this evidence

The evaluations used no production qualification evidence and had no release authorization. They verify the canonical evaluator's read-only denial outcomes on the integrated `main` commit. They do not prove admission of a qualified Engine or exercise an EmuChef Release.

The separate disposable-repository experiment is recorded in [publication-freeze-fixture-2026-11-30.md](publication-freeze-fixture-2026-11-30.md). It blocked a Release requiring a new tag and allowed a Release against an existing tag. The fixture was deleted after collecting evidence; it was not recreated for these evaluations.

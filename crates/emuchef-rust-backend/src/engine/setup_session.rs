//! Request-scoped device selection for saved setup preparation.
//!
//! A session keeps one admitted profile and plan inventory, binds operator
//! choices to the observed device and catalog, and checks continuity through
//! the same pinned ADB server. It does not read or write saved setup files.

use super::adb_server::DirectAdbServer;
use crate::catalog_source::CatalogIdentity;
use crate::device_probe::{detected_facts_from_getprop_output, DetectedDeviceFacts};
use crate::planner_device_plan::DevicePlanInventory;
use serde::Deserialize;
use std::sync::atomic::{AtomicU64, Ordering};

const GETPROP_STDOUT_LIMIT: usize = 1024 * 1024;
const GETPROP_STDERR_LIMIT: usize = 16 * 1024;
static NEXT_OFFER_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CatalogObservation {
    identity: Option<CatalogIdentity>,
    content_sha256: [u8; 32],
}

impl CatalogObservation {
    /// Records the digest of the exact catalog content admitted by the caller.
    ///
    /// When the source identity carries a digest, it must describe the same
    /// bytes. The caller remains responsible for measuring the source and for
    /// retaining the records parsed from those bytes.
    #[allow(dead_code)]
    pub(super) fn new(
        identity: Option<CatalogIdentity>,
        content_sha256: [u8; 32],
    ) -> Result<Self, SessionError> {
        if let Some(digest) = identity
            .as_ref()
            .and_then(|value| value.content_digest.as_ref())
        {
            if digest.algorithm != "sha256" || digest.value != hex::encode(content_sha256) {
                return Err(SessionError::CatalogEvidenceInvalid);
            }
        }
        Ok(Self {
            identity,
            content_sha256,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct DeviceObservation {
    server_identity: String,
    serial: String,
    transport_id: u64,
    facts: DetectedDeviceFacts,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SessionObservation {
    device: DeviceObservation,
    catalog: CatalogObservation,
}

impl SessionObservation {
    fn capture(
        server: &DirectAdbServer,
        serial: &str,
        catalog: CatalogObservation,
    ) -> Result<Self, SessionError> {
        let selected = server
            .select_transport_for_serial(serial)
            .map_err(|_| SessionError::ObservationUnavailable)?;
        let output = server
            .shell_v2(
                selected.transport_id,
                "getprop",
                GETPROP_STDOUT_LIMIT,
                GETPROP_STDERR_LIMIT,
            )
            .map_err(|_| SessionError::ObservationUnavailable)?;
        if output.exit_code != 0 {
            return Err(SessionError::ObservationUnavailable);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let facts = detected_facts_from_getprop_output(&stdout, Some(selected.serial.clone()));
        Ok(Self {
            device: DeviceObservation {
                server_identity: server.identity_digest(),
                serial: selected.serial,
                transport_id: selected.transport_id,
                facts,
            },
            catalog,
        })
    }

    fn matches(&self, current: &Self) -> bool {
        self == current
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SessionError {
    #[allow(dead_code)]
    CatalogEvidenceInvalid,
    ObservationUnavailable,
    ResolverUnavailable,
    OfferIdentityExhausted,
    OfferChanged,
    SelectionAlreadyAccepted,
    ChoiceRequired,
    ChoiceNotOffered,
    GenericAcknowledgementRequired,
    SessionChanged,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SetupOption {
    pub(super) profile_id: String,
    pub(super) profile_name: String,
    pub(super) plan_id: String,
    pub(super) plan_name: String,
    pub(super) generic: bool,
    requires_explicit_choice: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// A selection response tied to the offer that produced it.
pub(super) struct SetupChoice {
    offer_id: OfferId,
    pub(super) profile_id: String,
    pub(super) plan_id: String,
    pub(super) acknowledge_generic_limitations: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
/// In-memory correlation ID used to reject a response from an older offer.
pub(super) struct OfferId(u64);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SetupSelection {
    pub(super) profile_id: String,
    pub(super) plan_id: String,
    pub(super) generic_limitations_acknowledged: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Resolver-backed choices and the reason automatic selection is unavailable.
pub(super) struct SetupOffer {
    pub(super) resolution_status: ResolverStatus,
    pub(super) resolver_requires_explicit_choice: bool,
    pub(super) requires_plan_selection: bool,
    pub(super) blocked: bool,
    pub(super) incomplete_profile_ids: Vec<String>,
    offer_id: OfferId,
    automatic: Option<SetupSelection>,
    choices: Vec<SetupOption>,
}

impl SetupOffer {
    fn from_resolver(resolution: ResolverResult) -> Result<Self, SessionError> {
        let incomplete_competitor = resolution.resolution_status == ResolverStatus::Incomplete;
        let incomplete_profile_ids = resolution
            .profiles
            .iter()
            .filter(|profile| profile.eligibility == ResolverEligibility::Incomplete)
            .map(|profile| profile.profile_id.clone())
            .collect();
        let mut choices = Vec::new();
        for profile in resolution.profiles {
            if profile.eligibility != ResolverEligibility::Eligible
                || (incomplete_competitor && !profile.generic)
            {
                continue;
            }
            for plan in profile.plans {
                if plan.profile_id != profile.profile_id {
                    return Err(SessionError::ResolverUnavailable);
                }
                choices.push(SetupOption {
                    profile_id: profile.profile_id.clone(),
                    profile_name: profile.profile_name.clone(),
                    plan_id: plan.plan_id,
                    plan_name: plan.name,
                    generic: profile.generic,
                    requires_explicit_choice: profile.requires_explicit_choice,
                });
            }
        }

        let automatic = if resolution.resolution_status == ResolverStatus::Resolved
            && !resolution.requires_explicit_choice
        {
            resolution
                .selected_profile_id
                .as_ref()
                .zip(resolution.recommended_plan_id.as_ref())
                .and_then(|(profile_id, plan_id)| {
                    choices
                        .iter()
                        .find(|option| {
                            &option.profile_id == profile_id
                                && &option.plan_id == plan_id
                                && !option.generic
                                && !option.requires_explicit_choice
                        })
                        .map(|option| SetupSelection {
                            profile_id: option.profile_id.clone(),
                            plan_id: option.plan_id.clone(),
                            generic_limitations_acknowledged: false,
                        })
                })
        } else {
            None
        };
        let requires_plan_selection = resolution.resolution_status == ResolverStatus::Resolved
            && !resolution.requires_explicit_choice
            && resolution
                .selected_profile_id
                .as_ref()
                .is_some_and(|profile_id| {
                    automatic.is_none()
                        && choices
                            .iter()
                            .any(|option| option.profile_id == *profile_id)
                });
        let offer_id = OfferId(next_offer_id()?);

        Ok(Self {
            resolution_status: resolution.resolution_status,
            resolver_requires_explicit_choice: resolution.requires_explicit_choice,
            requires_plan_selection,
            blocked: resolution.blocked,
            incomplete_profile_ids,
            offer_id,
            automatic,
            choices,
        })
    }

    #[allow(dead_code)]
    pub(super) fn choices(&self) -> &[SetupOption] {
        &self.choices
    }

    #[allow(dead_code)]
    pub(super) fn offer_id(&self) -> OfferId {
        self.offer_id
    }

    #[allow(dead_code)]
    pub(super) fn choice_for(
        &self,
        offer_id: OfferId,
        profile_id: &str,
        plan_id: &str,
        acknowledge_generic_limitations: bool,
    ) -> Result<SetupChoice, SessionError> {
        if offer_id != self.offer_id {
            return Err(SessionError::OfferChanged);
        }
        let option = self
            .choices
            .iter()
            .find(|option| option.profile_id == profile_id && option.plan_id == plan_id)
            .ok_or(SessionError::ChoiceNotOffered)?;
        if option.generic && !acknowledge_generic_limitations {
            return Err(SessionError::GenericAcknowledgementRequired);
        }
        Ok(SetupChoice {
            offer_id,
            profile_id: profile_id.to_string(),
            plan_id: plan_id.to_string(),
            acknowledge_generic_limitations,
        })
    }

    fn automatic_selection(&self) -> Result<SetupSelection, SessionError> {
        if let Some(selection) = self.automatic.clone() {
            return Ok(selection);
        }
        Err(if self.choices.is_empty() {
            SessionError::ChoiceNotOffered
        } else {
            SessionError::ChoiceRequired
        })
    }

    fn select(&self, choice: &SetupChoice) -> Result<SetupSelection, SessionError> {
        if choice.offer_id != self.offer_id {
            return Err(SessionError::OfferChanged);
        }
        let option = self
            .choices
            .iter()
            .find(|option| {
                option.profile_id == choice.profile_id && option.plan_id == choice.plan_id
            })
            .ok_or(SessionError::ChoiceNotOffered)?;
        if option.generic && !choice.acknowledge_generic_limitations {
            return Err(SessionError::GenericAcknowledgementRequired);
        }
        Ok(SetupSelection {
            profile_id: option.profile_id.clone(),
            plan_id: option.plan_id.clone(),
            generic_limitations_acknowledged: option.generic
                && choice.acknowledge_generic_limitations,
        })
    }
}

fn next_offer_id() -> Result<u64, SessionError> {
    loop {
        let current = NEXT_OFFER_ID.load(Ordering::Relaxed);
        let next = current
            .checked_add(1)
            .ok_or(SessionError::OfferIdentityExhausted)?;
        if NEXT_OFFER_ID
            .compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return Ok(current);
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolverResult {
    resolution_status: ResolverStatus,
    selected_profile_id: Option<String>,
    recommended_plan_id: Option<String>,
    requires_explicit_choice: bool,
    blocked: bool,
    profiles: Vec<ResolvedProfile>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum ResolverStatus {
    Resolved,
    ChoiceRequired,
    Incomplete,
    Unsupported,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum ResolverEligibility {
    Eligible,
    Incomplete,
    Incompatible,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolvedProfile {
    profile_id: String,
    profile_name: String,
    eligibility: ResolverEligibility,
    generic: bool,
    requires_explicit_choice: bool,
    plans: Vec<ResolvedPlan>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolvedPlan {
    plan_id: String,
    name: String,
    profile_id: String,
}

#[allow(dead_code)]
/// Holds one device observation and one accepted selection for a request.
pub(super) struct SetupSession {
    observation: SessionObservation,
    offer: SetupOffer,
    inventory: DevicePlanInventory,
    selected: Option<SetupSelection>,
    invalidated: bool,
}

#[allow(dead_code)]
impl SetupSession {
    /// Opens one offer from an already admitted profile and plan inventory.
    pub(super) fn begin(
        server: &DirectAdbServer,
        serial: &str,
        inventory: DevicePlanInventory,
        catalog: CatalogObservation,
    ) -> Result<Self, SessionError> {
        let observation = SessionObservation::capture(server, serial, catalog)?;
        Self::from_observation(inventory, observation)
    }

    fn from_observation(
        inventory: DevicePlanInventory,
        observation: SessionObservation,
    ) -> Result<Self, SessionError> {
        let resolution = inventory
            .match_device(&observation.device.facts)
            .map_err(|_| SessionError::ResolverUnavailable)?;
        let resolution = serde_json::from_value::<ResolverResult>(resolution)
            .map_err(|_| SessionError::ResolverUnavailable)?;
        let offer = SetupOffer::from_resolver(resolution)?;
        Ok(Self {
            observation,
            offer,
            inventory,
            selected: None,
            invalidated: false,
        })
    }

    pub(super) fn offer(&self) -> &SetupOffer {
        &self.offer
    }

    pub(super) fn facts(&self) -> &DetectedDeviceFacts {
        &self.observation.device.facts
    }

    pub(super) fn inventory(&self) -> &DevicePlanInventory {
        &self.inventory
    }

    /// Rechecks the pinned server, transport, device facts, and catalog evidence.
    pub(super) fn accept_automatic(
        &mut self,
        server: &DirectAdbServer,
        current_catalog: CatalogObservation,
    ) -> Result<&SetupSelection, SessionError> {
        let current =
            SessionObservation::capture(server, &self.observation.device.serial, current_catalog);
        self.accept_automatic_after_observation(current)
    }

    fn accept_automatic_after_observation(
        &mut self,
        current: Result<SessionObservation, SessionError>,
    ) -> Result<&SetupSelection, SessionError> {
        self.revalidate(current)?;
        if self.selected.is_some() {
            return Err(SessionError::SelectionAlreadyAccepted);
        }
        self.commit_selection(self.offer.automatic_selection()?)
    }

    /// Rechecks the current observation before accepting an offered choice.
    pub(super) fn accept_choice(
        &mut self,
        server: &DirectAdbServer,
        current_catalog: CatalogObservation,
        choice: &SetupChoice,
    ) -> Result<&SetupSelection, SessionError> {
        let current =
            SessionObservation::capture(server, &self.observation.device.serial, current_catalog);
        self.accept_choice_after_observation(current, choice)
    }

    fn accept_choice_after_observation(
        &mut self,
        current: Result<SessionObservation, SessionError>,
        choice: &SetupChoice,
    ) -> Result<&SetupSelection, SessionError> {
        self.revalidate(current)?;
        if self.selected.is_some() {
            return Err(SessionError::SelectionAlreadyAccepted);
        }
        self.commit_selection(self.offer.select(choice)?)
    }

    fn commit_selection(
        &mut self,
        selection: SetupSelection,
    ) -> Result<&SetupSelection, SessionError> {
        if self.selected.is_some() {
            return Err(SessionError::SelectionAlreadyAccepted);
        }
        self.selected = Some(selection);
        self.selected
            .as_ref()
            .ok_or(SessionError::SelectionAlreadyAccepted)
    }

    /// Rechecks continuity before a caller publishes a prepared description.
    pub(super) fn revalidate_before_result(
        &mut self,
        server: &DirectAdbServer,
        current_catalog: CatalogObservation,
    ) -> Result<&SetupSelection, SessionError> {
        let current =
            SessionObservation::capture(server, &self.observation.device.serial, current_catalog);
        self.revalidate_before_result_after_observation(current)
    }

    fn revalidate_before_result_after_observation(
        &mut self,
        current: Result<SessionObservation, SessionError>,
    ) -> Result<&SetupSelection, SessionError> {
        self.revalidate(current)?;
        self.selected.as_ref().ok_or(SessionError::ChoiceRequired)
    }

    fn revalidate(
        &mut self,
        current: Result<SessionObservation, SessionError>,
    ) -> Result<(), SessionError> {
        if self.invalidated {
            return Err(SessionError::SessionChanged);
        }
        let current = match current {
            Ok(current) => current,
            Err(_) => {
                self.invalidated = true;
                return Err(SessionError::SessionChanged);
            }
        };
        if !self.observation.matches(&current) {
            self.invalidated = true;
            return Err(SessionError::SessionChanged);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog_source::{CatalogContentDigest, CatalogSourceKind};
    use std::fs;
    use std::path::Path;

    const CAPABILITIES: &str = "capability_defaults:\n  adb_available: true\n  apk_install: true\n  shared_storage_write: true\n  app_launch: true\n  shell_command: true\n  package_remove_for_user: false\n  root_shell: false\n  app_data_write: false\n";

    fn write_profile(root: &Path, id: &str, criteria: &str, metadata: &str) {
        fs::write(
            root.join("device_profiles").join(format!("{id}.yaml")),
            format!(
                "schema_version: 1\nkind: device_profile\nid: {id}\nname: {id}\nmatch:\n{criteria}\n{CAPABILITIES}{metadata}"
            ),
        )
        .unwrap();
    }

    fn write_plan(root: &Path, id: &str, profile_id: &str) {
        fs::write(
            root.join("device_plans").join(format!("{id}.yaml")),
            format!(
                "schema_version: 1\nkind: device_plan\nid: {id}\nname: {id}\ndevice_profile_ref: {profile_id}\n"
            ),
        )
        .unwrap();
    }

    fn root() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("device_profiles")).unwrap();
        fs::create_dir(root.path().join("device_plans")).unwrap();
        root
    }

    fn facts() -> DetectedDeviceFacts {
        DetectedDeviceFacts {
            serial: Some("device-1".to_string()),
            manufacturer: Some("ARBOR".to_string()),
            android_api_level: None,
            ..DetectedDeviceFacts::default()
        }
    }

    fn observation(facts: DetectedDeviceFacts) -> SessionObservation {
        SessionObservation {
            device: DeviceObservation {
                server_identity: "server-generation-a".to_string(),
                serial: "device-1".to_string(),
                transport_id: 17,
                facts,
            },
            catalog: CatalogObservation::new(None, [0x41; 32]).unwrap(),
        }
    }

    fn session(inventory: DevicePlanInventory, facts: DetectedDeviceFacts) -> SetupSession {
        SetupSession::from_observation(inventory, observation(facts)).unwrap()
    }

    #[test]
    fn singleton_explicit_profile_has_no_automatic_selection() {
        let root = root();
        write_profile(
            root.path(),
            "profile.explicit",
            "  manufacturer_contains: [ARBOR]\n",
            "metadata:\n  automatic_profile_matching: false\n",
        );
        write_plan(root.path(), "plan.explicit", "profile.explicit");

        let session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());

        assert_eq!(session.offer().choices().len(), 1);
        assert!(session.offer().resolver_requires_explicit_choice);
        assert_eq!(
            session.offer().automatic_selection(),
            Err(SessionError::ChoiceRequired)
        );
        assert_eq!(session.facts().android_api_level, None);
    }

    #[test]
    fn compatible_profiles_require_a_choice_bound_to_an_offered_plan() {
        let root = root();
        for profile_id in ["profile.alpha", "profile.beta"] {
            write_profile(
                root.path(),
                profile_id,
                "  manufacturer_contains: [ARBOR]\n",
                "",
            );
            write_plan(
                root.path(),
                &profile_id.replace("profile", "plan"),
                profile_id,
            );
        }

        let session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());

        assert_eq!(session.offer().choices().len(), 2);
        assert_eq!(
            session.offer().automatic_selection(),
            Err(SessionError::ChoiceRequired)
        );
        assert_eq!(
            session.offer().choice_for(
                session.offer().offer_id(),
                "profile.alpha",
                "plan.beta",
                false,
            ),
            Err(SessionError::ChoiceNotOffered)
        );
    }

    #[test]
    fn incomplete_competitor_blocks_model_choice_and_generic_requires_acknowledgement() {
        let root = root();
        write_profile(
            root.path(),
            "profile.complete",
            "  manufacturer_contains: [ARBOR]\n",
            "",
        );
        write_profile(
            root.path(),
            "profile.incomplete",
            "  manufacturer_contains: [ARBOR]\n  brand_contains: [ARBOR]\n",
            "",
        );
        write_profile(
            root.path(),
            "profile.generic",
            "  manufacturer_contains: [ARBOR]\n",
            "metadata:\n  safe_generic: true\n",
        );
        write_plan(root.path(), "plan.complete", "profile.complete");
        write_plan(root.path(), "plan.generic", "profile.generic");

        let session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());

        assert_eq!(
            session.offer().resolution_status,
            ResolverStatus::Incomplete
        );
        assert!(!session.offer().blocked);
        assert_eq!(
            session.offer().incomplete_profile_ids,
            vec!["profile.incomplete".to_string()]
        );
        assert_eq!(session.offer().choices().len(), 1);
        assert_eq!(session.offer().choices()[0].profile_id, "profile.generic");
        assert_eq!(
            session.offer().choice_for(
                session.offer().offer_id(),
                "profile.complete",
                "plan.complete",
                false,
            ),
            Err(SessionError::ChoiceNotOffered)
        );
        assert_eq!(
            session.offer().choice_for(
                session.offer().offer_id(),
                "profile.generic",
                "plan.generic",
                false,
            ),
            Err(SessionError::GenericAcknowledgementRequired)
        );
        let choice = session
            .offer()
            .choice_for(
                session.offer().offer_id(),
                "profile.generic",
                "plan.generic",
                true,
            )
            .unwrap();
        assert_eq!(
            session.offer().select(&choice),
            Ok(SetupSelection {
                profile_id: "profile.generic".to_string(),
                plan_id: "plan.generic".to_string(),
                generic_limitations_acknowledged: true,
            })
        );
    }

    #[test]
    fn ordinary_eligible_singleton_is_selected_from_resolver_recommendation() {
        let root = root();
        write_profile(
            root.path(),
            "profile.alpha",
            "  manufacturer_contains: [ARBOR]\n",
            "",
        );
        write_plan(root.path(), "plan.alpha", "profile.alpha");

        let session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());

        assert_eq!(
            session.offer().automatic_selection(),
            Ok(SetupSelection {
                profile_id: "profile.alpha".to_string(),
                plan_id: "plan.alpha".to_string(),
                generic_limitations_acknowledged: false,
            })
        );
        assert!(!session.offer().resolver_requires_explicit_choice);
        assert!(!session.offer().requires_plan_selection);
    }

    #[test]
    fn automatically_resolved_profile_with_multiple_plans_requires_plan_selection_only() {
        let root = root();
        write_profile(
            root.path(),
            "profile.alpha",
            "  manufacturer_contains: [ARBOR]\n",
            "",
        );
        write_plan(root.path(), "plan.alpha.one", "profile.alpha");
        write_plan(root.path(), "plan.alpha.two", "profile.alpha");

        let session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());

        assert_eq!(session.offer().resolution_status, ResolverStatus::Resolved);
        assert!(!session.offer().resolver_requires_explicit_choice);
        assert!(session.offer().requires_plan_selection);
        assert_eq!(session.offer().choices().len(), 2);
        assert_eq!(
            session.offer().automatic_selection(),
            Err(SessionError::ChoiceRequired)
        );
    }

    #[test]
    fn second_choice_cannot_replace_the_selection_used_for_preparation() {
        let root = root();
        write_profile(
            root.path(),
            "profile.alpha",
            "  manufacturer_contains: [ARBOR]\n",
            "",
        );
        write_plan(root.path(), "plan.alpha.one", "profile.alpha");
        write_plan(root.path(), "plan.alpha.two", "profile.alpha");

        let original = observation(facts());
        let mut accepted_session =
            session(DevicePlanInventory::load(root.path()).unwrap(), facts());
        let first_choice = accepted_session
            .offer()
            .choice_for(
                accepted_session.offer().offer_id(),
                "profile.alpha",
                "plan.alpha.one",
                false,
            )
            .unwrap();
        let second_choice = accepted_session
            .offer()
            .choice_for(
                accepted_session.offer().offer_id(),
                "profile.alpha",
                "plan.alpha.two",
                false,
            )
            .unwrap();

        assert_eq!(
            accepted_session
                .accept_choice_after_observation(Ok(original.clone()), &first_choice)
                .unwrap(),
            &SetupSelection {
                profile_id: "profile.alpha".to_string(),
                plan_id: "plan.alpha.one".to_string(),
                generic_limitations_acknowledged: false,
            }
        );
        assert_eq!(
            accepted_session.accept_choice_after_observation(Ok(original.clone()), &second_choice),
            Err(SessionError::SelectionAlreadyAccepted)
        );
        assert_eq!(
            accepted_session.revalidate_before_result_after_observation(Ok(original)),
            Ok(&SetupSelection {
                profile_id: "profile.alpha".to_string(),
                plan_id: "plan.alpha.one".to_string(),
                generic_limitations_acknowledged: false,
            })
        );

        let mut drift_session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());
        let first_choice = drift_session
            .offer()
            .choice_for(
                drift_session.offer().offer_id(),
                "profile.alpha",
                "plan.alpha.one",
                false,
            )
            .unwrap();
        let second_choice = drift_session
            .offer()
            .choice_for(
                drift_session.offer().offer_id(),
                "profile.alpha",
                "plan.alpha.two",
                false,
            )
            .unwrap();
        assert!(drift_session
            .accept_choice_after_observation(Ok(observation(facts())), &first_choice)
            .is_ok());
        let mut changed = observation(facts());
        changed.catalog = CatalogObservation::new(None, [0x43; 32]).unwrap();
        assert_eq!(
            drift_session.accept_choice_after_observation(Ok(changed), &second_choice),
            Err(SessionError::SessionChanged)
        );
        assert_eq!(
            drift_session.revalidate_before_result_after_observation(Ok(observation(facts()))),
            Err(SessionError::SessionChanged)
        );
    }

    #[test]
    fn choice_from_an_older_offer_is_rejected_when_options_are_unchanged() {
        let root = root();
        write_profile(
            root.path(),
            "profile.explicit",
            "  manufacturer_contains: [ARBOR]\n",
            "metadata:\n  automatic_profile_matching: false\n",
        );
        write_plan(root.path(), "plan.explicit", "profile.explicit");
        let inventory = || DevicePlanInventory::load(root.path()).unwrap();

        let old_session = session(inventory(), facts());
        let old_choice = old_session
            .offer()
            .choice_for(
                old_session.offer().offer_id(),
                "profile.explicit",
                "plan.explicit",
                false,
            )
            .unwrap();
        let mut replacement_session = session(inventory(), facts());
        assert_ne!(
            old_session.offer().offer_id(),
            replacement_session.offer().offer_id()
        );
        assert_eq!(
            replacement_session
                .accept_choice_after_observation(Ok(observation(facts())), &old_choice,),
            Err(SessionError::OfferChanged)
        );

        let new_choice = replacement_session
            .offer()
            .choice_for(
                replacement_session.offer().offer_id(),
                "profile.explicit",
                "plan.explicit",
                false,
            )
            .unwrap();
        assert!(replacement_session
            .accept_choice_after_observation(Ok(observation(facts())), &new_choice)
            .is_ok());
    }

    #[test]
    fn acceptance_and_final_result_paths_fail_closed_on_drift_or_observation_failure() {
        let root = root();
        write_profile(
            root.path(),
            "profile.explicit",
            "  manufacturer_contains: [ARBOR]\n",
            "metadata:\n  automatic_profile_matching: false\n",
        );
        write_plan(root.path(), "plan.explicit", "profile.explicit");

        let original = observation(facts());
        let changed_observations = [
            {
                let mut changed = original.clone();
                changed.device.server_identity = "server-generation-b".to_string();
                changed
            },
            {
                let mut changed = original.clone();
                changed.device.transport_id = 18;
                changed
            },
            {
                let mut changed = original.clone();
                changed.device.serial = "device-2".to_string();
                changed
            },
            {
                let mut changed = original.clone();
                changed.device.facts.android_api_level = Some(35);
                changed
            },
            {
                let mut changed = original.clone();
                changed.catalog = CatalogObservation::new(None, [0x42; 32]).unwrap();
                changed
            },
        ];

        let mut stable_session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());
        let stable_choice = stable_session
            .offer()
            .choice_for(
                stable_session.offer().offer_id(),
                "profile.explicit",
                "plan.explicit",
                false,
            )
            .unwrap();
        assert!(stable_session
            .accept_choice_after_observation(Ok(original.clone()), &stable_choice)
            .is_ok());
        assert!(stable_session
            .revalidate_before_result_after_observation(Ok(original.clone()))
            .is_ok());

        for changed in changed_observations {
            let mut changed_session =
                session(DevicePlanInventory::load(root.path()).unwrap(), facts());
            let choice = changed_session
                .offer()
                .choice_for(
                    changed_session.offer().offer_id(),
                    "profile.explicit",
                    "plan.explicit",
                    false,
                )
                .unwrap();
            assert!(changed_session
                .accept_choice_after_observation(Ok(original.clone()), &choice)
                .is_ok());
            assert_eq!(
                changed_session.revalidate_before_result_after_observation(Ok(changed)),
                Err(SessionError::SessionChanged)
            );
            assert_eq!(
                changed_session.revalidate_before_result_after_observation(Ok(original.clone())),
                Err(SessionError::SessionChanged)
            );
        }

        let mut failed_session = session(DevicePlanInventory::load(root.path()).unwrap(), facts());
        let failed_choice = failed_session
            .offer()
            .choice_for(
                failed_session.offer().offer_id(),
                "profile.explicit",
                "plan.explicit",
                false,
            )
            .unwrap();
        assert_eq!(
            failed_session.accept_choice_after_observation(
                Err(SessionError::ObservationUnavailable),
                &failed_choice,
            ),
            Err(SessionError::SessionChanged)
        );
        assert_eq!(
            failed_session.accept_choice_after_observation(Ok(original), &failed_choice),
            Err(SessionError::SessionChanged)
        );
    }

    #[test]
    fn offer_uses_retained_inventory_after_catalog_files_change() {
        let root = root();
        write_profile(
            root.path(),
            "profile.alpha",
            "  manufacturer_contains: [ARBOR]\n",
            "",
        );
        write_plan(root.path(), "plan.alpha", "profile.alpha");
        let inventory = DevicePlanInventory::load(root.path()).unwrap();

        write_profile(
            root.path(),
            "profile.alpha",
            "  manufacturer_contains: [OTHER]\n",
            "",
        );
        let session = session(inventory, facts());

        assert_eq!(session.offer().choices().len(), 1);
        assert_eq!(session.offer().choices()[0].profile_id, "profile.alpha");
        let retained_resolution = session.inventory().match_device(session.facts()).unwrap();
        assert_eq!(
            retained_resolution["profiles"][0]["profileId"],
            "profile.alpha"
        );
    }

    #[test]
    fn catalog_identity_digest_must_match_admitted_content() {
        let identity = CatalogIdentity {
            source_kind: CatalogSourceKind::LocalDirectory,
            source_id: "local-test".to_string(),
            version: None,
            cache_key: None,
            content_digest: Some(CatalogContentDigest::sha256(hex::encode([0x41; 32]))),
        };

        assert!(CatalogObservation::new(Some(identity.clone()), [0x41; 32]).is_ok());
        assert_eq!(
            CatalogObservation::new(Some(identity), [0x42; 32]),
            Err(SessionError::CatalogEvidenceInvalid)
        );
    }
}

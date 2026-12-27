//! Resolves authored managed-property recommendations for a checked Plan context.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::{
    authored_models::{managed_property_value_is_valid, AppDefinitionV1},
    model::Recipe,
    planner_device_plan::{DevicePlanRecommendationYaml, RecommendationTier},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecommendationContext<'a> {
    pub profile_id: &'a str,
    pub plan_id: &'a str,
    pub model: &'a str,
    pub brand: &'a str,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResolvedRecommendation {
    pub value: Value,
    pub provenance: RecommendationProvenance,
}

/// Identity of the file path owned by a managed property in an App Definition.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ManagedPropertyIdentity {
    pub app_id: String,
    pub target_id: String,
    pub path: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecommendationProvenance {
    pub profile_id: String,
    pub plan_id: String,
    pub recipe_id: String,
    pub app_id: String,
    pub configuration_id: String,
    pub property_id: String,
    pub tier: RecommendationTier,
    pub explicit: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RecommendationError {
    UnknownRecipe,
    UnknownManagedProperty,
    InvalidValue,
    InvalidMatcher,
    AmbiguousMatch,
}

/// Resolves authored values against the caller's already checked Profile and Plan context.
/// This function does not establish or change Device Profile selection authority.
pub(crate) fn resolve_recommendations(
    context: RecommendationContext<'_>,
    recommendations: &[DevicePlanRecommendationYaml],
    recipes: &[Recipe],
    recipe_order: &[String],
    app_definitions: &[AppDefinitionV1],
    explicit_values: &BTreeMap<ManagedPropertyIdentity, Value>,
) -> Result<BTreeMap<ManagedPropertyIdentity, ResolvedRecommendation>, RecommendationError> {
    for recommendation in recommendations {
        validate_recommendation(recommendation, recipes, app_definitions)?;
    }

    let properties = recommendations
        .iter()
        .map(|entry| managed_property_identity(entry, recipes, app_definitions))
        .collect::<Result<BTreeSet<_>, _>>()?;

    let mut resolved = BTreeMap::new();
    for identity in properties {
        let mut matching = recommendations
            .iter()
            .filter(|entry| {
                managed_property_identity(entry, recipes, app_definitions).as_ref() == Ok(&identity)
                    && recipe_order
                        .iter()
                        .any(|recipe_id| recipe_id == &entry.recipe_ref)
                    && recommendation_matches(entry, &context)
            })
            .collect::<Vec<_>>();
        let Some(best_tier) = matching.iter().map(|entry| tier_rank(entry.tier)).max() else {
            continue;
        };
        matching.retain(|entry| tier_rank(entry.tier) == best_tier);

        // Multiple authored matchers at one specificity are ambiguous within a Recipe.
        let mut per_recipe = BTreeMap::<&str, Vec<&DevicePlanRecommendationYaml>>::new();
        for entry in &matching {
            per_recipe.entry(&entry.recipe_ref).or_default().push(entry);
        }
        if per_recipe.values().any(|entries| entries.len() > 1) {
            return Err(RecommendationError::AmbiguousMatch);
        }
        matching.sort_by_key(|entry| {
            recipe_order
                .iter()
                .position(|id| id == &entry.recipe_ref)
                .unwrap_or(usize::MAX)
        });
        if let Some(winner) = matching.last() {
            if let Some(explicit) = explicit_values.get(&identity) {
                let app_property = managed_property(winner, recipes, app_definitions)?;
                if !managed_property_value_is_valid(app_property, explicit) {
                    return Err(RecommendationError::InvalidValue);
                }
                resolved.insert(
                    identity,
                    ResolvedRecommendation {
                        value: explicit.clone(),
                        provenance: RecommendationProvenance {
                            explicit: true,
                            ..provenance(&context, winner, recipes, app_definitions)
                        },
                    },
                );
                continue;
            }
            resolved.insert(
                identity,
                ResolvedRecommendation {
                    value: winner.value.clone(),
                    provenance: provenance(&context, winner, recipes, app_definitions),
                },
            );
        }
    }
    Ok(resolved)
}

pub(crate) fn restore_recommendation(
    identity: &ManagedPropertyIdentity,
    explicit_values: &mut BTreeMap<ManagedPropertyIdentity, Value>,
) {
    explicit_values.remove(identity);
}

pub(crate) fn managed_property_identity(
    entry: &DevicePlanRecommendationYaml,
    recipes: &[Recipe],
    apps: &[AppDefinitionV1],
) -> Result<ManagedPropertyIdentity, RecommendationError> {
    let recipe = recipes
        .iter()
        .find(|recipe| recipe.id == entry.recipe_ref)
        .ok_or(RecommendationError::UnknownRecipe)?;
    let config = recipe
        .config
        .as_ref()
        .ok_or(RecommendationError::UnknownManagedProperty)?;
    let app = apps
        .iter()
        .find(|app| app.id == config.app_ref)
        .ok_or(RecommendationError::UnknownManagedProperty)?;
    let configuration = app
        .configurations
        .get(&config.configuration)
        .ok_or(RecommendationError::UnknownManagedProperty)?;
    let property = configuration
        .managed_properties
        .get(&entry.property_id)
        .ok_or(RecommendationError::UnknownManagedProperty)?;
    Ok(ManagedPropertyIdentity {
        app_id: config.app_ref.clone(),
        target_id: configuration.target.clone(),
        path: property.path.clone(),
    })
}

pub(crate) fn managed_property_identity_for_recipe(
    recipe: &Recipe,
    app: &AppDefinitionV1,
    property_id: &str,
) -> Result<ManagedPropertyIdentity, RecommendationError> {
    let config = recipe
        .config
        .as_ref()
        .ok_or(RecommendationError::UnknownManagedProperty)?;
    if config.app_ref != app.id {
        return Err(RecommendationError::UnknownManagedProperty);
    }
    let configuration = app
        .configurations
        .get(&config.configuration)
        .ok_or(RecommendationError::UnknownManagedProperty)?;
    let property = configuration
        .managed_properties
        .get(property_id)
        .ok_or(RecommendationError::UnknownManagedProperty)?;
    Ok(ManagedPropertyIdentity {
        app_id: config.app_ref.clone(),
        target_id: configuration.target.clone(),
        path: property.path.clone(),
    })
}

fn validate_recommendation(
    entry: &DevicePlanRecommendationYaml,
    recipes: &[Recipe],
    apps: &[AppDefinitionV1],
) -> Result<(), RecommendationError> {
    let property = managed_property(entry, recipes, apps)?;
    let matcher_valid = match entry.tier {
        RecommendationTier::Generic => entry.matcher.is_none(),
        RecommendationTier::ExactModel | RecommendationTier::Brand => entry
            .matcher
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty()),
    };
    if !matcher_valid {
        return Err(RecommendationError::InvalidMatcher);
    }
    if !managed_property_value_is_valid(property, &entry.value) {
        return Err(RecommendationError::InvalidValue);
    }
    Ok(())
}

pub(crate) fn validate_plan_recommendations(
    recommendations: &[DevicePlanRecommendationYaml],
    recipes: &[Recipe],
    apps: &[AppDefinitionV1],
) -> Result<(), RecommendationError> {
    for recommendation in recommendations {
        validate_recommendation(recommendation, recipes, apps)?;
    }
    Ok(())
}

fn managed_property<'a>(
    entry: &DevicePlanRecommendationYaml,
    recipes: &'a [Recipe],
    apps: &'a [AppDefinitionV1],
) -> Result<&'a crate::authored_models::AppManagedPropertyV1, RecommendationError> {
    let recipe = recipes
        .iter()
        .find(|recipe| recipe.id == entry.recipe_ref)
        .ok_or(RecommendationError::UnknownRecipe)?;
    let config = recipe
        .config
        .as_ref()
        .ok_or(RecommendationError::UnknownManagedProperty)?;
    let app = apps
        .iter()
        .find(|app| app.id == config.app_ref)
        .ok_or(RecommendationError::UnknownManagedProperty)?;
    app.configurations
        .get(&config.configuration)
        .and_then(|configuration| configuration.managed_properties.get(&entry.property_id))
        .ok_or(RecommendationError::UnknownManagedProperty)
}

fn recommendation_matches(
    entry: &DevicePlanRecommendationYaml,
    context: &RecommendationContext<'_>,
) -> bool {
    match entry.tier {
        RecommendationTier::Generic => true,
        RecommendationTier::ExactModel => entry
            .matcher
            .as_deref()
            .is_some_and(|value| normalize(value) == normalize(context.model)),
        RecommendationTier::Brand => entry
            .matcher
            .as_deref()
            .is_some_and(|value| normalize(value) == normalize(context.brand)),
    }
}

fn normalize(value: &str) -> String {
    value.trim().to_lowercase()
}
fn tier_rank(tier: RecommendationTier) -> u8 {
    match tier {
        RecommendationTier::Generic => 0,
        RecommendationTier::Brand => 1,
        RecommendationTier::ExactModel => 2,
    }
}
fn provenance(
    context: &RecommendationContext<'_>,
    entry: &DevicePlanRecommendationYaml,
    recipes: &[Recipe],
    apps: &[AppDefinitionV1],
) -> RecommendationProvenance {
    let identity = managed_property_identity(entry, recipes, apps)
        .expect("validated recommendation has a managed property identity");
    let recipe = recipes
        .iter()
        .find(|recipe| recipe.id == entry.recipe_ref)
        .expect("validated recipe exists");
    let configuration_id = recipe
        .config
        .as_ref()
        .expect("validated Recipe config exists")
        .configuration
        .clone();
    RecommendationProvenance {
        profile_id: context.profile_id.to_string(),
        plan_id: context.plan_id.to_string(),
        recipe_id: entry.recipe_ref.clone(),
        app_id: identity.app_id,
        configuration_id,
        property_id: entry.property_id.clone(),
        tier: entry.tier,
        explicit: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{OrderedMap, Recipe, RecipeProvides};
    use serde_json::json;

    fn app(id: &str) -> AppDefinitionV1 {
        app_with_allowed(id, "safe, fast")
    }

    fn app_with_allowed(id: &str, allowed_values: &str) -> AppDefinitionV1 {
        let source = format!("schema_version: 1\nkind: app_definition\nid: {id}\nname: App\npackage_id: {id}.example\nconfigurations:\n  main:\n    format: json/v1\n    target: config\n    managed_properties:\n      mode:\n        path: [mode]\n        type: string\n        validators:\n          allowed_values: [{allowed_values}]\n");
        serde_yaml::from_str(&source).unwrap()
    }

    fn recipe(id: &str, app_id: &str) -> Recipe {
        recipe_in_configuration(id, app_id, "main")
    }

    fn recipe_in_configuration(id: &str, app_id: &str, configuration_id: &str) -> Recipe {
        Recipe {
            schema_version: 1,
            kind: "recipe".into(),
            id: id.into(),
            name: id.into(),
            description: None,
            recipe_dependencies: vec![],
            provides: RecipeProvides { features: vec![] },
            inputs: OrderedMap::new(),
            config: Some(crate::model::RecipeConfigurationV1 {
                app_ref: app_id.into(),
                configuration: configuration_id.into(),
                target: "config".into(),
                base: crate::model::RecipeConfigurationBaseV1::Template("base".into()),
                input_template_variables: OrderedMap::new(),
                variables: OrderedMap::new(),
                properties: OrderedMap::new(),
                unmanaged_literals: vec![],
            }),
            artifacts: OrderedMap::new(),
            artifact_groups: OrderedMap::new(),
            steps: vec![],
        }
    }

    fn entry(
        recipe_ref: &str,
        tier: RecommendationTier,
        matcher: Option<&str>,
        value: Value,
    ) -> DevicePlanRecommendationYaml {
        DevicePlanRecommendationYaml {
            recipe_ref: recipe_ref.into(),
            property_id: "mode".into(),
            tier,
            matcher: matcher.map(str::to_string),
            value,
        }
    }

    fn context<'a>() -> RecommendationContext<'a> {
        RecommendationContext {
            profile_id: "profile.synthetic",
            plan_id: "plan.synthetic",
            model: "Model X",
            brand: "Brand Y",
        }
    }

    fn identity(app_id: &str) -> ManagedPropertyIdentity {
        ManagedPropertyIdentity {
            app_id: app_id.into(),
            target_id: "config".into(),
            path: vec!["mode".into()],
        }
    }

    fn app_with_two_configs() -> AppDefinitionV1 {
        serde_yaml::from_str("schema_version: 1\nkind: app_definition\nid: shared\nname: Shared\npackage_id: shared.example\nconfigurations:\n  main:\n    format: json/v1\n    target: config\n    managed_properties:\n      mode:\n        path: [mode]\n        type: string\n        validators:\n          allowed_values: [safe, fast]\n  alternate:\n    format: json/v1\n    target: config\n    managed_properties:\n      mode:\n        path: [mode]\n        type: string\n        validators:\n          allowed_values: [safe, fast]\n").unwrap()
    }

    #[test]
    fn absent_candidates_leave_current_plan_values_untouched() {
        let result = resolve_recommendations(
            context(),
            &[],
            &[recipe("r", "app")],
            &["r".into()],
            &[app("app")],
            &BTreeMap::new(),
        )
        .unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn exact_model_precedes_brand_and_generic_and_emits_authored_provenance() {
        let candidates = vec![
            entry("r", RecommendationTier::Generic, None, json!("safe")),
            entry(
                "r",
                RecommendationTier::Brand,
                Some("brand y"),
                json!("fast"),
            ),
            entry(
                "r",
                RecommendationTier::ExactModel,
                Some(" model x "),
                json!("safe"),
            ),
        ];
        let result = resolve_recommendations(
            context(),
            &candidates,
            &[recipe("r", "app")],
            &["r".into()],
            &[app("app")],
            &BTreeMap::new(),
        )
        .unwrap();
        let chosen = &result[&identity("app")];
        assert_eq!(chosen.value, json!("safe"));
        assert_eq!(chosen.provenance.tier, RecommendationTier::ExactModel);
        assert_eq!(chosen.provenance.plan_id, "plan.synthetic");
    }

    #[test]
    fn invalid_shadowed_value_fails_before_precedence_resolution() {
        let candidates = vec![
            entry("r", RecommendationTier::Generic, None, json!("unsafe")),
            entry(
                "r",
                RecommendationTier::ExactModel,
                Some("Model X"),
                json!("safe"),
            ),
        ];
        assert_eq!(
            resolve_recommendations(
                context(),
                &candidates,
                &[recipe("r", "app")],
                &["r".into()],
                &[app("app")],
                &BTreeMap::new()
            ),
            Err(RecommendationError::InvalidValue)
        );
    }

    #[test]
    fn tied_matchers_are_ambiguous_but_recipe_writes_follow_reviewed_order() {
        let duplicate = vec![
            entry(
                "r",
                RecommendationTier::ExactModel,
                Some("Model X"),
                json!("safe"),
            ),
            entry(
                "r",
                RecommendationTier::ExactModel,
                Some("model x"),
                json!("fast"),
            ),
        ];
        assert_eq!(
            resolve_recommendations(
                context(),
                &duplicate,
                &[recipe("r", "app")],
                &["r".into()],
                &[app("app")],
                &BTreeMap::new()
            ),
            Err(RecommendationError::AmbiguousMatch)
        );
        let writes = vec![
            entry(
                "first",
                RecommendationTier::Brand,
                Some("Brand Y"),
                json!("safe"),
            ),
            entry(
                "last",
                RecommendationTier::Brand,
                Some("Brand Y"),
                json!("fast"),
            ),
        ];
        let result = resolve_recommendations(
            context(),
            &writes,
            &[recipe("first", "app"), recipe("last", "app")],
            &["first".into(), "last".into()],
            &[app("app")],
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(result[&identity("app")].value, json!("fast"));
    }

    #[test]
    fn unreviewed_recipe_is_ignored_and_explicit_choice_does_not_hide_ties() {
        let candidates = vec![
            entry("reviewed", RecommendationTier::Generic, None, json!("safe")),
            entry(
                "unreviewed",
                RecommendationTier::ExactModel,
                Some("Model X"),
                json!("fast"),
            ),
        ];
        let result = resolve_recommendations(
            context(),
            &candidates,
            &[recipe("reviewed", "app"), recipe("unreviewed", "app")],
            &["reviewed".into()],
            &[app("app")],
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(result[&identity("app")].value, json!("safe"));

        let tied = vec![
            entry(
                "reviewed",
                RecommendationTier::ExactModel,
                Some("Model X"),
                json!("safe"),
            ),
            entry(
                "reviewed",
                RecommendationTier::ExactModel,
                Some(" model x "),
                json!("fast"),
            ),
        ];
        let explicit = BTreeMap::from([(identity("app"), json!("safe"))]);
        assert_eq!(
            resolve_recommendations(
                context(),
                &tied,
                &[recipe("reviewed", "app")],
                &["reviewed".into()],
                &[app("app")],
                &explicit
            ),
            Err(RecommendationError::AmbiguousMatch)
        );
    }

    #[test]
    fn explicit_value_wins_and_restore_removes_only_its_property() {
        let candidate = vec![
            entry("r", RecommendationTier::Generic, None, json!("safe")),
            entry(
                "r",
                RecommendationTier::ExactModel,
                Some("Model X"),
                json!("safe"),
            ),
        ];
        let mode_identity = identity("app");
        let mut explicit = BTreeMap::from([
            (mode_identity.clone(), json!("fast")),
            (identity("other"), json!("safe")),
        ]);
        let result = resolve_recommendations(
            context(),
            &candidate,
            &[recipe("r", "app")],
            &["r".into()],
            &[app("app")],
            &explicit,
        )
        .unwrap();
        assert_eq!(result[&mode_identity].value, json!("fast"));
        assert!(result[&mode_identity].provenance.explicit);
        assert_eq!(
            result[&mode_identity].provenance.tier,
            RecommendationTier::ExactModel
        );
        restore_recommendation(&mode_identity, &mut explicit);
        assert_eq!(
            explicit,
            BTreeMap::from([(identity("other"), json!("safe"))])
        );
        let restored = resolve_recommendations(
            context(),
            &candidate,
            &[recipe("r", "app")],
            &["r".into()],
            &[app("app")],
            &explicit,
        )
        .unwrap();
        assert_eq!(restored[&mode_identity].value, json!("safe"));
    }

    #[test]
    fn identical_property_ids_in_different_apps_do_not_alias_or_restore_together() {
        let entries = vec![
            entry(
                "retro",
                RecommendationTier::Brand,
                Some("Brand Y"),
                json!("safe"),
            ),
            entry(
                "frontend",
                RecommendationTier::Brand,
                Some("Brand Y"),
                json!("fast"),
            ),
        ];
        let recipes = vec![recipe("retro", "retroarch"), recipe("frontend", "frontend")];
        let apps = vec![
            app_with_allowed("retroarch", "safe"),
            app_with_allowed("frontend", "fast"),
        ];
        let order = vec!["retro".into(), "frontend".into()];
        let retro_id = identity("retroarch");
        let frontend_id = identity("frontend");
        let mut explicit = BTreeMap::from([
            (retro_id.clone(), json!("safe")),
            (frontend_id.clone(), json!("fast")),
        ]);
        let resolved =
            resolve_recommendations(context(), &entries, &recipes, &order, &apps, &explicit)
                .unwrap();
        assert_eq!(resolved[&retro_id].value, json!("safe"));
        assert_eq!(resolved[&frontend_id].value, json!("fast"));
        assert_eq!(resolved[&retro_id].provenance.app_id, "retroarch");
        assert_eq!(resolved[&frontend_id].provenance.app_id, "frontend");

        restore_recommendation(&retro_id, &mut explicit);
        assert!(!explicit.contains_key(&retro_id));
        assert!(explicit.contains_key(&frontend_id));
        let restored =
            resolve_recommendations(context(), &entries, &recipes, &order, &apps, &explicit)
                .unwrap();
        assert_eq!(restored[&retro_id].value, json!("safe"));
        assert_eq!(restored[&frontend_id].value, json!("fast"));
    }

    #[test]
    fn same_app_target_and_path_across_configurations_share_writer_order() {
        let entries = vec![
            entry(
                "main_recipe",
                RecommendationTier::Brand,
                Some("Brand Y"),
                json!("safe"),
            ),
            entry(
                "alternate_recipe",
                RecommendationTier::Brand,
                Some("Brand Y"),
                json!("fast"),
            ),
        ];
        let recipes = vec![
            recipe_in_configuration("main_recipe", "shared", "main"),
            recipe_in_configuration("alternate_recipe", "shared", "alternate"),
        ];
        let result = resolve_recommendations(
            context(),
            &entries,
            &recipes,
            &["main_recipe".into(), "alternate_recipe".into()],
            &[app_with_two_configs()],
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[&identity("shared")].value, json!("fast"));
        assert_eq!(
            result[&identity("shared")].provenance.configuration_id,
            "alternate"
        );
    }
}

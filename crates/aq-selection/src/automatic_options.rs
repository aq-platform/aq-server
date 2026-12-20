//! The level catalog used for automatic playbook authoring and dispatch.
//! Owner routes resolve a named profile directly, outside this catalog.
use aq_profiles::roles::Intelligence;
use aq_routing::{Class, classify};

/// Keep all offers on each participating level. Approval metadata applies
/// to qualified placements and never implicitly opts a class in or out.
pub fn automatic_routing_options<'a>(
    profiles: impl IntoIterator<Item = &'a Intelligence>,
) -> classify::Options {
    let mut options = classify::Options::default();
    for profile in profiles {
        if !profile.automatic_routing {
            continue;
        }
        let Ok(class) = profile.id.parse::<Class>() else {
            continue;
        };
        let candidates = profile
            .candidates
            .iter()
            .map(|c| (c.provider.as_str(), c.harnesses.as_slice()));
        options.classes.insert(class, classify::offers(candidates));
        options.described.insert(
            class,
            classify::Described {
                name: profile.name.clone(),
                description: profile.description.clone(),
            },
        );
    }
    options
}

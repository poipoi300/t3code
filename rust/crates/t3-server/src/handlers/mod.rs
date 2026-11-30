pub mod acp_registry;
pub mod attachments;
pub mod cloud;
pub mod core;
pub mod device;
pub mod git_actions;
mod guest;
pub mod host;
pub mod host_leftovers;
pub mod launch;
pub mod mcp_apps;
pub mod optional_services;
pub mod orchestration;
pub mod preview;
pub mod project_clone;
pub mod projects;
pub mod providers;
pub mod pull_requests;
pub mod repository_trust;
pub mod source_control;
pub mod telemetry;
mod unsupported;
mod updates;
pub mod vcs;
pub mod workspace_terminal;
use crate::{registry::HandlerRegistry, services::Domains};

/// The handler table with no domain service started.
pub fn registry() -> crate::Result<HandlerRegistry> {
    registry_with(&Domains::default())
}

/// The handler table for the domain services the composition root started. A module whose
/// service is absent registers its methods as unimplemented.
pub fn registry_with(domains: &Domains) -> crate::Result<HandlerRegistry> {
    let mut registry = HandlerRegistry::default();
    core::register(&mut registry)?;
    #[cfg(feature = "orchestration")]
    match domains.get::<crate::adapters::orchestration::OrchestrationAdapter>() {
        Some(adapter) => orchestration::register_with(&mut registry, adapter)?,
        None => orchestration::register_unavailable(&mut registry)?,
    }
    #[cfg(not(feature = "orchestration"))]
    orchestration::register_unavailable(&mut registry)?;
    workspace_terminal::register_with(&mut registry, domains)?;
    attachments::register_with(&mut registry, domains)?;
    source_control::register_with(&mut registry, domains)?;
    optional_services::register_with(&mut registry, domains)?;
    telemetry::register_with(&mut registry, domains)?;
    host::register_with(&mut registry, domains)?;
    host_leftovers::register_with(&mut registry, domains)?;
    device::register_with(&mut registry, domains)?;
    preview::register_with(&mut registry, domains)?;
    cloud::register_with(&mut registry, domains)?;
    projects::register_with(&mut registry, domains)?;
    project_clone::register_with(&mut registry, domains)?;
    providers::register_with(&mut registry, domains)?;
    acp_registry::register_with(&mut registry, domains)?;
    vcs::register_with(&mut registry, domains)?;
    repository_trust::register_with(&mut registry, domains)?;
    pull_requests::register_with(&mut registry, domains)?;
    mcp_apps::register_with(&mut registry, domains)?;
    git_actions::register_with(&mut registry, domains)?;
    launch::register_with(&mut registry, domains)?;
    guest::register_with(&mut registry, domains)?;
    updates::register_with(&mut registry, domains)?;
    unsupported::register(&mut registry)?;
    registry.validate()?;
    Ok(registry)
}

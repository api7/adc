//! Translates the Ingresses this controller owns into ADC configuration.

pub mod certificate;
pub mod class;
pub mod plan;
pub mod endpoints;
pub mod events;
pub mod snapshot;
pub mod watch;
pub mod translate;

/// Controller name an `IngressClass` carries to be owned by this controller.
pub const DEFAULT_CONTROLLER_NAME: &str = "adc.api7.ai/ingress-controller";

/// Something worth telling the owner of an Ingress.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Issue {
    pub reason: &'static str,
    pub message: String,
}

impl Issue {
    pub fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self { reason, message: message.into() }
    }
}

/// What one Ingress learned in a pass, for the Events it gets.
#[derive(Clone, Debug)]
pub struct IngressReport {
    pub source: crate::merge::CrRef,
    pub reference: k8s_openapi::api::core::v1::ObjectReference,
    pub issues: Vec<Issue>,
    /// The gateway holds what this Ingress asks for.
    pub synced: bool,
}

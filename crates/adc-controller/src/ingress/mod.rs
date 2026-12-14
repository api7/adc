//! Translates the Ingresses this controller owns into ADC configuration.

pub mod class;
pub mod endpoints;
pub mod snapshot;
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

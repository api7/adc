//! Command line surface of `adc controller`.

use clap::{Args, Subcommand};
use kube::CustomResourceExt;

use crate::crd::ADCConfig;
use crate::error::ControllerError;

#[derive(Subcommand, Debug)]
pub enum ControllerCommand {
    /// run the controller
    Run(RunArgs),
    /// print the ADCConfig CRD as YAML, for development and debugging
    Crd,
}

#[derive(Args, Debug)]
pub struct RunArgs {}

/// The `ADCConfig` CRD rendered as YAML.
pub fn print_crd() -> Result<String, ControllerError> {
    Ok(serde_yaml_ng::to_string(&ADCConfig::crd())?)
}

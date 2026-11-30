//! Kubernetes controller that merges every `ADCConfig` in the cluster and
//! pushes the result to a gateway backend.

pub mod args;
pub mod backend;
pub mod crd;
pub mod error;
pub mod labels;
pub mod leader;
pub mod merge;
pub mod quarantine;
pub mod status;
pub mod sync;
#[cfg(test)]
pub(crate) mod testing;

pub use args::{ControllerCommand, RunArgs};
pub use error::ControllerError;

pub async fn run_command(command: ControllerCommand) -> Result<(), ControllerError> {
    match command {
        ControllerCommand::Crd => {
            print!("{}", args::print_crd()?);
            Ok(())
        }
        ControllerCommand::Run(_) => Err(ControllerError::msg("controller run is not implemented yet")),
    }
}

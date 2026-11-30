//! Kubernetes controller that merges every `ADCConfig` in the cluster and
//! pushes the result to a gateway backend.

pub mod args;
pub mod backends;
pub mod backend;
pub mod crd;
pub mod error;
pub mod groups;
pub mod labels;
pub mod leader;
pub mod merge;
pub mod provider;
pub mod quarantine;
pub mod reconcile;
pub mod status;
pub mod sync;
#[cfg(test)]
pub(crate) mod testing;

pub use args::{ControllerCommand, ControllerSubcommand, LogFormat, RunArgs};
pub use error::ControllerError;

pub async fn run_command(command: ControllerCommand) -> Result<(), ControllerError> {
    match command.command {
        Some(ControllerSubcommand::Crd) => {
            print!("{}", args::print_crd()?);
            Ok(())
        }
        None => reconcile::run(command.run).await,
    }
}

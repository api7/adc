//! Leader election on a `coordination.k8s.io` Lease.

use std::time::Duration;

use kube::Client;
use kube_lease_manager::{LeaseCreateMode, LeaseManagerBuilder};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::error::ControllerError;

/// Converts the user facing durations into the whole seconds the lease
/// manager takes. The grace period is the time before expiry at which the
/// leader renews, so it is `duration - renew_deadline`.
pub fn lease_seconds(lease_duration: Duration, renew_deadline: Duration) -> Result<(u64, u64), ControllerError> {
    let duration = lease_duration.as_secs();
    let renew = renew_deadline.as_secs();
    if duration == 0 || renew == 0 {
        return Err(ControllerError::msg("lease durations must be at least one second"));
    }
    if renew >= duration {
        return Err(ControllerError::msg("--renew-deadline must be shorter than --lease-duration"));
    }
    Ok((duration, duration - renew))
}

/// A cheap handle that answers whether this process holds the lease.
/// The sync pass checks it before every gateway call, so a lost lease stops
/// further pushes.
#[derive(Clone)]
pub struct Fence(watch::Receiver<bool>);

impl Fence {
    pub(crate) fn from_receiver(receiver: watch::Receiver<bool>) -> Self {
        Self(receiver)
    }

    pub fn is_leader(&self) -> bool {
        *self.0.borrow()
    }

    pub fn check(&self) -> Result<(), ControllerError> {
        if self.is_leader() { Ok(()) } else { Err(ControllerError::msg("the leader lease was lost")) }
    }

    pub async fn wait_for_leadership(&mut self) {
        let _ = self.0.wait_for(|leader| *leader).await;
    }

    pub async fn wait_for_loss(&mut self) {
        let _ = self.0.wait_for(|leader| !*leader).await;
    }

    /// Resolves when the leadership state flips.
    pub async fn changed(&mut self) {
        let _ = self.0.changed().await;
    }
}

/// Keeps the lease alive in the background. Dropping it, together with every
/// `Fence`, releases the lease.
pub struct Elector {
    pub fence: Fence,
    pub task: JoinHandle<Result<kube_lease_manager::LeaseManager, kube_lease_manager::LeaseManagerError>>,
}

pub async fn start(
    client: Client,
    namespace: &str,
    name: &str,
    identity: String,
    lease_duration: Duration,
    renew_deadline: Duration,
) -> Result<Elector, ControllerError> {
    let (duration, grace) = lease_seconds(lease_duration, renew_deadline)?;
    let manager = LeaseManagerBuilder::new(client, name)
        .with_namespace(namespace)
        .with_identity(identity)
        .with_duration(duration)
        .with_grace(grace)
        .with_create_mode(LeaseCreateMode::AutoCreate)
        .build()
        .await
        .map_err(|error| ControllerError::msg(format!("failed to set up leader election: {error}")))?;
    let (receiver, task) = manager.watch().await;
    Ok(Elector { fence: Fence::from_receiver(receiver), task })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::watch;

    use super::*;

    #[test]
    fn lease_seconds_derives_grace_from_the_renew_deadline() {
        let (duration, grace) = lease_seconds(Duration::from_secs(15), Duration::from_secs(10)).unwrap();
        assert_eq!((duration, grace), (15, 5));
    }

    #[test]
    fn lease_seconds_rejects_a_renew_deadline_not_below_the_duration() {
        assert!(lease_seconds(Duration::from_secs(10), Duration::from_secs(10)).is_err());
        assert!(lease_seconds(Duration::from_secs(10), Duration::from_secs(12)).is_err());
    }

    #[test]
    fn lease_seconds_rejects_sub_second_values() {
        assert!(lease_seconds(Duration::from_millis(500), Duration::from_millis(100)).is_err());
    }

    #[test]
    fn fence_follows_leadership() {
        let (tx, rx) = watch::channel(false);
        let fence = Fence::from_receiver(rx);
        assert!(!fence.is_leader());
        assert!(fence.check().is_err());
        tx.send(true).unwrap();
        assert!(fence.is_leader());
        assert!(fence.check().is_ok());
        tx.send(false).unwrap();
        assert!(fence.check().is_err());
    }

    #[tokio::test]
    async fn fence_wait_for_loss_returns_when_leadership_is_lost() {
        let (tx, rx) = watch::channel(true);
        let mut fence = Fence::from_receiver(rx);
        let waiter = tokio::spawn(async move {
            fence.wait_for_loss().await;
        });
        tokio::task::yield_now().await;
        tx.send(false).unwrap();
        tokio::time::timeout(Duration::from_secs(1), waiter).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn fence_wait_returns_once_leadership_is_gained() {
        let (tx, rx) = watch::channel(false);
        let mut fence = Fence::from_receiver(rx);
        let waiter = tokio::spawn(async move {
            fence.wait_for_leadership().await;
        });
        tokio::task::yield_now().await;
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), waiter).await.unwrap().unwrap();
    }
}

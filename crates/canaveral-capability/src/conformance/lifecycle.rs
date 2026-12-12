use crate::{Error, Operation, Result};
use std::future::Future;

/// Fixture seam for exercising the target-independent start, stop and
/// restart contracts with operation IDs supplied by the caller.
pub trait Harness {
    fn invoke(
        &mut self,
        operation: Operation,
        operation_id: u128,
    ) -> impl Future<Output = Result<()>>;
}

/// Check same-intent replay and changed-intent refusal for every power
/// operation. The fixture starts with a running execution.
pub async fn replay(harness: &mut impl Harness) {
    use Operation::*;
    for (operation, changed, id) in [
        (LifecycleStop, LifecycleStart, 1),
        (LifecycleStart, LifecycleRestart, 2),
        (LifecycleRestart, LifecycleStop, 3),
    ] {
        assert_eq!(harness.invoke(operation, id).await, Ok(()));
        assert_eq!(harness.invoke(operation, id).await, Ok(()));
        assert_eq!(harness.invoke(changed, id).await, Err(Error::Conflict));
    }
}

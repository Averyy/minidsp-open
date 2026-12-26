//! One more try for a long run of writes when the MiniDSP stops answering.

#[derive(Debug, PartialEq)]
pub enum Stopped<D, E> {
    /// Nothing was written.
    Busy,
    /// Some of it may be written. The device is missing if it didn't come back.
    Failed(Option<D>, E),
}

/// Runs `work`, and once more from its start on the new connection if the first
/// one was lost. `work` must hold only writes that can be repeated, and returns
/// `None` when the device is busy.
pub fn run<D, T, E>(
    device: D,
    mut work: impl FnMut(&D) -> Option<Result<T, E>>,
    lost: impl FnOnce(&D, &E) -> bool,
    reconnect: impl FnOnce(D, &E) -> Option<D>,
) -> Result<(D, T), Stopped<D, E>> {
    let error = match work(&device) {
        None => return Err(Stopped::Busy),
        Some(Ok(done)) => return Ok((device, done)),
        Some(Err(error)) => error,
    };
    if !lost(&device, &error) {
        return Err(Stopped::Failed(Some(device), error));
    }
    let Some(device) = reconnect(device, &error) else {
        return Err(Stopped::Failed(None, error));
    };
    match work(&device) {
        None => Err(Stopped::Failed(Some(device), error)),
        Some(Ok(done)) => Ok((device, done)),
        Some(Err(error)) => Err(Stopped::Failed(Some(device), error)),
    }
}

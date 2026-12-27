//! One more try for a long run of writes when the MiniDSP stops answering.

#[derive(Debug, PartialEq)]
pub enum Stopped<D, E> {
    /// Nothing was written.
    Busy,
    /// Some of it may be written. The device is missing if it didn't come back.
    Failed {
        device: Option<D>,
        error: E,
        started_over: bool,
    },
}

impl<D, E> Stopped<D, E> {
    pub fn status(&self, status_of: impl Fn(&E) -> u16) -> u16 {
        match self {
            Self::Busy => 409,
            Self::Failed {
                error,
                started_over: true,
                ..
            } => status_after_writes(status_of(error)),
            Self::Failed { error, .. } => status_of(error),
        }
    }
}

/// Clients take an answer below 500 to mean that nothing was written.
pub fn status_after_writes(status: u16) -> u16 {
    status.max(500)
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
    let failed = |device, error, started_over| {
        Err(Stopped::Failed {
            device,
            error,
            started_over,
        })
    };
    let error = match work(&device) {
        None => return Err(Stopped::Busy),
        Some(Ok(done)) => return Ok((device, done)),
        Some(Err(error)) => error,
    };
    if !lost(&device, &error) {
        return failed(Some(device), error, false);
    }
    let Some(device) = reconnect(device, &error) else {
        return failed(None, error, false);
    };
    match work(&device) {
        None => failed(Some(device), error, true),
        Some(Ok(done)) => Ok((device, done)),
        Some(Err(error)) => failed(Some(device), error, true),
    }
}

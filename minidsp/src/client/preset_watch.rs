//! Writes that belong together in one preset.

use super::*;
use tokio::sync::MutexGuard;

/// The preset such writes go to. No other request to this client changes it
/// while this lives, but someone can with the device's remote, and the rest
/// would end up in the other preset.
pub struct PresetWatch<'a> {
    pub(super) client: &'a MiniDspClient,
    pub(super) preset: u8,
    epoch: u64,
    /// The reloads there had been when the preset was last seen active, and when
    /// that was.
    seen: (u64, Instant),
    /// Something was written, so the last of it may have reached the preset that
    /// was selected meanwhile.
    pub wrote: bool,
    _transition: Option<MutexGuard<'a, ()>>,
}

impl MiniDspClient {
    /// Select a preset, and begin writes that belong together in it.
    pub async fn select_preset(&self, preset: u8) -> Result<PresetWatch<'_>, ClientError> {
        let transition = self.state_transition_lock.lock().await;
        self.refuse_to_load(preset).await?;
        self.set_config_locked(preset).await?;
        let watch = self.watch_preset_locked(Some(preset)).await?;
        Ok(PresetWatch {
            wrote: false,
            _transition: Some(transition),
            ..watch
        })
    }

    /// Like `watch_preset`, for reads that belong together.
    pub(crate) async fn watch_reads(&self, preset: u8) -> Result<PresetWatch<'_>, ClientError> {
        let watch = self.watch_preset(Some(preset)).await?;
        Ok(PresetWatch {
            wrote: false,
            ..watch
        })
    }

    /// Begin writes that belong together in the active preset. That must be
    /// `selected`, if the caller has just switched to one.
    pub async fn watch_preset(&self, selected: Option<u8>) -> Result<PresetWatch<'_>, ClientError> {
        let transition = self.state_transition_lock.lock().await;
        let watch = self.watch_preset_locked(selected).await?;
        Ok(PresetWatch {
            _transition: Some(transition),
            ..watch
        })
    }

    /// The caller holds the transition lock.
    pub(crate) async fn watch_preset_locked(
        &self,
        selected: Option<u8>,
    ) -> Result<PresetWatch<'_>, ClientError> {
        let seen = (self.queue.preset_reloads(), Instant::now());
        let (status, epoch) = self.settled_status().await?;
        let preset = selected.unwrap_or(status.preset);
        if status.preset != preset {
            return Err(ClientError::Protocol(format!(
                "the device was switched to preset {} right after preset {preset} was selected",
                status.preset
            )));
        }
        Ok(PresetWatch {
            client: self,
            preset,
            epoch,
            seen,
            wrote: true,
            _transition: None,
        })
    }

    /// The master status, and the epoch it was read in.
    async fn settled_status(&self) -> Result<(eeprom::MasterStatusRaw, u64), ClientError> {
        loop {
            let epoch = self.queue.volatile_epoch();
            let status = self.get_master_status().await?;
            if self.queue.volatile_epoch() == epoch {
                return Ok((status, epoch));
            }
        }
    }
}

impl PresetWatch<'_> {
    /// Fails once the device has announced another preset. For after each write.
    pub async fn check(&mut self) -> Result<(), ClientError> {
        if self.client.queue.volatile_epoch() != self.epoch {
            self.start_over().await?;
        }
        Ok(())
    }

    /// Like `check`, for writes that only make sense in one go: also fails when
    /// the device was gone for a moment or loaded its preset again.
    pub async fn unbroken(&self) -> Result<(), ClientError> {
        if self.client.queue.volatile_epoch() == self.epoch {
            return Ok(());
        }
        self.confirm().await?;
        Err(TransportError::Disconnected.into())
    }

    /// Fails if another preset is active now. For after the last write: not
    /// every device announces it.
    pub async fn confirm(&self) -> Result<(), ClientError> {
        let status = self.client.get_master_status().await?;
        self.expect(status.preset).await
    }

    /// What to report for a write that failed: a value read back from another
    /// preset looks like one the device didn't take.
    pub async fn reason_for(&self, err: ClientError) -> ClientError {
        if !matches!(err, ClientError::Protocol(_)) {
            return err;
        }
        match self.confirm().await {
            Err(switched @ ClientError::Protocol(_)) => switched,
            _ => err,
        }
    }

    /// Carry on with whatever the device holds now, if the preset is the same.
    pub(super) async fn start_over(&mut self) -> Result<eeprom::MasterStatusRaw, ClientError> {
        let seen = (self.client.queue.preset_reloads(), Instant::now());
        let (status, epoch) = self.client.settled_status().await?;
        self.expect(status.preset).await?;
        self.epoch = epoch;
        self.seen = seen;
        Ok(status)
    }

    async fn expect(&self, active: u8) -> Result<(), ClientError> {
        if active == self.preset {
            return Ok(());
        }
        if !self.wrote {
            return Err(ClientError::Protocol(format!(
                "the device was switched to preset {active} meanwhile, and this is for preset {}",
                self.preset
            )));
        }
        let (reloads, at) = self.seen;
        if self.client.queue.preset_reloads() == reloads + 1
            || at.elapsed() < commands::SELECTIONS_APART
        {
            self.client.revoke_snapshot_trust(self.preset).await;
            self.client.revoke_snapshot_trust(active).await;
        } else {
            self.client.revoke_all_snapshot_trust().await;
        }
        Err(ClientError::Protocol(format!(
            "the device was switched to preset {active} while preset {} was being written; the last change may have reached preset {active}",
            self.preset
        )))
    }
}

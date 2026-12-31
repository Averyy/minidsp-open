//! Reading presets out of the device's flash memory, on models that have them where
//! [`minidsp_protocol::stored`] expects them. There nothing has to be remembered
//! about a preset, and what another program changed is seen too.

use super::*;
use minidsp_protocol::stored::StoredPreset;

/// A device can be too busy to answer, so one refusal settles nothing, and none counts
/// unless the device answers something else right afterwards.
const MOST_REFUSALS: u32 = 3;
const READ_RETRIES: u32 = 5;
const READ_RETRY_DELAY: Duration = Duration::from_millis(200);

#[derive(Default)]
pub(super) struct StoredPresets {
    /// Whether the presets are where they are expected, once that is known.
    are_readable: Option<bool>,
    /// Each after several tries.
    refusals: u32,
}

impl MiniDspClient {
    /// Whether this device's presets can be read, loaded or not. Until that is certain,
    /// they can't.
    pub async fn reads_stored_presets(&self) -> Result<bool, ClientError> {
        match self.check_stored_presets().await {
            Err(ClientError::Protocol(_) | ClientError::Transport(TransportError::Timeout)) => {
                Ok(false)
            }
            checked => checked,
        }
    }

    /// The same, but an error as long as the device hasn't refused often enough.
    pub(super) async fn check_stored_presets(&self) -> Result<bool, ClientError> {
        let mut stored = self.stored_presets.lock().await;
        if let Some(known) = stored.are_readable {
            return Ok(known);
        }
        let Some(mut first) = StoredPreset::new(&self.profile, 0) else {
            stored.are_readable = Some(false);
            return Ok(false);
        };
        for (at, count) in first.header_reads() {
            match self.read_flash_patiently(at, count).await {
                Ok(bytes) => first.add(at, bytes),
                Err(
                    err @ (ClientError::Protocol(_)
                    | ClientError::Transport(TransportError::Timeout)),
                ) => {
                    self.get_master_status().await?;
                    stored.refusals += 1;
                    if stored.refusals < MOST_REFUSALS {
                        return Err(err);
                    }
                    stored.are_readable = Some(false);
                    return Ok(false);
                }
                Err(err) => return Err(err),
            }
        }
        let checked = first.check();
        if let Err(reason) = checked {
            tracing::info!("stored presets can't be read: {reason}");
        }
        stored.are_readable = Some(checked.is_ok());
        Ok(checked.is_ok())
    }

    pub(super) async fn has_read_stored_presets(&self) -> bool {
        self.stored_presets.lock().await.are_readable == Some(true)
    }

    /// The preset as the device has it stored, or `None` if that can't be read. The
    /// coefficients of FIR filters take longest and are only read `with_firs`.
    pub(crate) async fn read_stored_preset(
        &self,
        preset: u8,
        with_firs: bool,
    ) -> Result<Option<PresetShadowState>, ClientError> {
        if !self.reads_stored_presets().await? {
            return Ok(None);
        }
        let mut attempts_left = MOST_READS;
        loop {
            let writes = self.writes();
            let Some(mut found) = StoredPreset::new(&self.profile, preset) else {
                return Ok(None);
            };
            {
                let _writes = self.queue.hold_preset_writes();
                for (at, count) in found.setting_reads() {
                    found.add(at, self.read_flash_patiently(at, count).await?);
                }
            }
            if found.check().is_err() {
                tracing::warn!("preset {preset} isn't stored where the others are");
                return Ok(None);
            }
            for (at, count) in found.fir_reads().into_iter().filter(|_| with_firs) {
                found.add(at, self.read_flash_patiently(at, count).await?);
            }
            attempts_left -= 1;
            if !with_firs || attempts_left == 0 || self.writes() == writes {
                return Ok(Some(found.contents()));
            }
        }
    }

    /// The device, or a board in between, can be busy for a moment.
    pub(super) async fn read_flash_patiently(
        &self,
        at: u32,
        count: u8,
    ) -> Result<Vec<u8>, ClientError> {
        for _ in 0..READ_RETRIES {
            match self.read_flash_full_addr(at, count).await {
                Err(ClientError::Protocol(_)) => tokio::time::sleep(READ_RETRY_DELAY).await,
                done => return done,
            }
        }
        self.read_flash_full_addr(at, count).await
    }

    /// Make what is remembered about the active preset what the device has stored.
    /// Values that were only changed for now stay on top. False if the device's
    /// presets can't be read.
    pub(super) async fn refresh_active_preset(&self) -> Result<bool, ClientError> {
        let _writes = self.queue.hold_preset_writes();
        let Some(active) = *self.active_preset.lock().await else {
            return Ok(false);
        };
        let Some(contents) = self.read_stored_preset(active, false).await? else {
            return Ok(false);
        };
        let mut unsaved = Vec::new();
        for (addr, _) in self.temporary.lock().await.clone() {
            let scalar = self.scalar_shadow.lock().await.get(&addr).copied();
            let selector = self.selector_shadow.lock().await.get(&addr).copied();
            unsaved.extend(scalar.or(selector.map(u32::from)).map(|raw| (addr, raw)));
        }
        if *self.active_preset.lock().await != Some(active) {
            return Ok(false);
        }
        self.store_preset_shadow_snapshot(active, contents).await;
        for (addr, raw) in unsaved {
            self.remember_word(addr, raw, false).await;
        }
        Ok(true)
    }
}

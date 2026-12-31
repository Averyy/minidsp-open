//! Loading FIR filters.

use super::*;

struct FirLoad {
    /// The filter in the device may have changed.
    touched: bool,
    was_muted: bool,
    muted_itself: bool,
    /// How many requests to mute or unmute there had been when it began.
    mute_requests: u64,
}

impl MiniDspClient {
    /// Load FIR coefficients using the device's staged FIR transfer protocol.
    pub async fn load_fir_coefficients(
        &self,
        fir: FirFilter,
        coeffs: &[f32],
    ) -> Result<(), ClientError> {
        let mut watch = self.watch_preset(None).await?;
        watch.load_fir_coefficients(fir, coeffs).await
    }
}

impl PresetWatch<'_> {
    /// The 2x4 HD plays on during a FIR load, but minidsp-rs has seen devices
    /// that mute themselves and stay muted. Such a device is unmuted again,
    /// unless someone asked for a mute meanwhile. Everything else about the
    /// mute is left alone, except that a filter that got there only in part
    /// can send a driver what it can't take: then the device is muted.
    pub async fn load_fir_coefficients(
        &mut self,
        fir: FirFilter,
        coeffs: &[f32],
    ) -> Result<(), ClientError> {
        let client = self.client;
        let coeffs = &*harmful::loadable_fir(coeffs);
        if coeffs.len() > fir.max_taps as usize {
            return Err(ClientError::Protocol(format!(
                "FIR has {} taps but device maximum is {}",
                coeffs.len(),
                fir.max_taps
            )));
        }
        require_finite(coeffs, "FIR coefficients")?;
        client.refuse_to_load(self.preset).await?;

        let mute_requests = client.mute_requests.load(Ordering::Relaxed);
        let was_muted = self.start_over().await?.is_muted();
        let mut load = FirLoad {
            touched: false,
            was_muted,
            muted_itself: false,
            mute_requests,
        };
        let mut result = self.transfer_fir(fir, coeffs, &mut load).await;
        if let Err(ClientError::Transport(TransportError::Disconnected | TransportError::Timeout)) =
            result
        {
            // Data packets append without an offset. Recover at Start, never
            // by replaying an individual packet with uncertain delivery.
            result = match self.start_over().await {
                Ok(status) => {
                    load.was_muted |= status.is_muted() && !load.muted_itself;
                    self.transfer_fir(fir, coeffs, &mut load).await
                }
                Err(err) => Err(err),
            };
        }
        let Err(err) = result else {
            let mut selectors = client.selector_shadow.lock().await;
            selectors.insert(fir.taps_count, coeffs.len() as u16);
            drop(selectors);
            let mut filters = client.fir_shadow.lock().await;
            filters.insert(fir.data_start, coeffs.to_vec());
            drop(filters);
            return client.end_own_mute(&load).await.map_err(|err| {
                let loaded = "the FIR filter is loaded, but the device may still be muted";
                ClientError::Stopped(loaded.into(), err.into())
            });
        };
        if !load.touched && matches!(err, ClientError::Conflict(_)) {
            return Err(err);
        }
        if load.touched {
            client.fir_shadow.lock().await.remove(&fir.data_start);
            client.revoke_snapshot_trust(self.preset).await;
            client.preset_shadows.lock().await.remove(&self.preset);
            let _ = client.set_mute(true).await;
        }
        let end = client.execute_write_with_timeout(
            commands::fir_load_end(),
            Priority::Critical,
            FIR_LOAD_END_TIMEOUT,
            "abort fir load",
        );
        if let Err(end) = end.await {
            tracing::warn!("failed to end FIR transfer after error: {end}");
        }
        if !load.touched {
            let _ = client.note_own_mute(&mut load).await;
            if let Err(mute) = client.end_own_mute(&load).await {
                tracing::warn!("the device muted itself and could not be unmuted: {mute}");
            }
            return Err(err);
        }
        let outcome = match client.set_mute(true).await {
            Ok(()) => "the FIR filter is incomplete, so the device was muted; load the filter again, then unmute".into(),
            Err(mute) => format!(
                "the FIR filter is incomplete and the device could not be muted ({mute}); mute it before you load the filter again"
            ),
        };
        Err(ClientError::Stopped(outcome, err.into()))
    }

    async fn transfer_fir(
        &self,
        fir: FirFilter,
        coeffs: &[f32],
        load: &mut FirLoad,
    ) -> Result<(), ClientError> {
        let client = self.client;
        let max_coeffs = match client
            .raw_command(commands::fir_load_start(fir.index), Priority::Critical)
            .await?
        {
            Response::FirLoadInfo { max_coeffs } => max_coeffs,
            other => {
                return Err(ClientError::Protocol(format!("fir load start: {other}")));
            }
        };
        if coeffs.len() > max_coeffs as usize {
            return Err(ClientError::Protocol(format!(
                "FIR has {} taps but device reported runtime maximum {}",
                coeffs.len(),
                max_coeffs,
            )));
        }
        client.refuse_unless_whole(self.preset).await?;
        load.touched = true;
        client
            .execute_write(
                commands::write_dsp_int(fir.taps_count, coeffs.len() as u16),
                Priority::Critical,
                "set fir tap count",
            )
            .await?;
        let packets = coeffs.chunks(14);
        self.send_fir_packets(packets.map(|chunk| commands::fir_load_data(fir.index, chunk)))
            .await?;
        client.note_own_mute(load).await?;
        client
            .execute_write_with_timeout(
                commands::fir_load_end(),
                Priority::Critical,
                FIR_LOAD_END_TIMEOUT,
                "fir load end",
            )
            .await?;
        self.confirm().await
    }

    /// Nothing else may reach the device between two packets; see
    /// `minidsp_protocol::sequence`.
    async fn send_fir_packets(
        &self,
        packets: impl Iterator<Item = Vec<u8>>,
    ) -> Result<(), ClientError> {
        let queue = &self.client.queue;
        let context = queue.snapshot_token().ok_or(TransportError::Disconnected)?;
        self.unbroken().await?;
        let sent = queue
            .execute_batch_with_snapshot(packets.collect(), Priority::Critical, &context)
            .await;
        if matches!(sent, Err(TransportError::PreconditionFailed)) {
            self.confirm().await?;
            return Err(TransportError::Disconnected.into());
        }
        for answer in sent? {
            MiniDspClient::ensure_write_response(answer, "fir load data")?;
        }
        self.unbroken().await
    }
}

impl MiniDspClient {
    async fn note_own_mute(&self, load: &mut FirLoad) -> Result<(), ClientError> {
        load.muted_itself = !load.was_muted && self.get_master_status().await?.is_muted();
        Ok(())
    }

    async fn end_own_mute(&self, load: &FirLoad) -> Result<(), ClientError> {
        let asked = self.mute_requests.load(Ordering::Relaxed) != load.mute_requests;
        if load.muted_itself && !asked {
            self.set_mute(false).await?;
        }
        Ok(())
    }
}

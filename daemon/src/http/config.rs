use super::json::*;
use super::routes::get_ready_device_or_404;
use super::{ApiError, ApiResult, WorkGuard, client_error_to_status, status_after_writes};
use crate::state::DaemonState;
use axum::extract::{Path, State};
use axum::response::IntoResponse;
use axum::{Json, http::StatusCode};
use minidsp::client::{ClientError, MiniDspClient, PresetWatch};
use minidsp::transport::TransportError;
use minidsp_protocol::config_api::{ConfigOp, ConfigStep, PlanError, PlanErrorKind, plan};
use std::sync::Arc;

pub(super) async fn run(
    state: Arc<DaemonState>,
    id: usize,
    client: Arc<MiniDspClient>,
    body: ConfigWriteJson,
) -> ApiResult<()> {
    plan(&body, client.profile()).map_err(refused)?;
    let _operation = WorkGuard::shared(state.clone(), id)?;
    let result = write(&state, &client, &body).await;
    // Master status alone leaves the preset as it was. Also after a
    // failure: the steps before it have changed the preset.
    if body.inputs.iter().flatten().next().is_some()
        || body.outputs.iter().flatten().next().is_some()
    {
        state.persist_device_shadow(&client).await;
    }
    result
}

pub(super) fn refused(error: PlanError) -> (StatusCode, Json<ApiError>) {
    let status = match error.kind {
        PlanErrorKind::Invalid => StatusCode::BAD_REQUEST,
        PlanErrorKind::Unsupported => StatusCode::NOT_IMPLEMENTED,
    };
    ApiError::new(status, error.to_string())
}

async fn write(
    state: &DaemonState,
    client: &MiniDspClient,
    body: &ConfigWriteJson,
) -> ApiResult<()> {
    let mut writes = PresetWrites {
        client,
        for_now: false,
        watch: None,
    };
    let steps = plan(body, client.profile()).map_err(refused)?;
    for (at, step) in steps.iter().enumerate() {
        if let Err(err) = writes.step(state, step).await {
            tracing::warn!("config write failed at {}: {err}", step.path);
            let status = client_error_to_status(&err);
            let wrote_nothing = at == 0 && matches!(err, ClientError::Conflict(_));
            let status = if wrote_nothing {
                status
            } else {
                status_after_writes(status)
            };
            return Err(ApiError::new(status, format!("{}: {err}", step.path)));
        }
    }
    writes.confirm().await.map_err(ApiError::failed)
}

/// What one request writes to the preset, all of it to the same one.
struct PresetWrites<'a> {
    client: &'a MiniDspClient,
    /// The device drops some of it when it loads its preset again.
    for_now: bool,
    watch: Option<PresetWatch<'a>>,
}

impl PresetWrites<'_> {
    /// The master settings after the preset's contents may make it louder, so
    /// they only follow if all of that got there.
    async fn step(
        &mut self,
        state: &DaemonState,
        step: &ConfigStep<'_>,
    ) -> Result<(), ClientError> {
        if let ConfigOp::Preset(preset) = step.op {
            self.watch = Some(self.client.select_preset(preset).await?);
            return Ok(());
        }
        if !step.changes_preset() {
            self.confirm().await?;
            return execute(state, self.client, step.op).await;
        }
        let watch = match &mut self.watch {
            Some(watch) => watch,
            none => none.insert(self.client.watch_preset(None).await?),
        };
        watch.wrote = true;
        let written = match step.op {
            ConfigOp::Fir {
                filter,
                coefficients,
            } => watch.load_fir_coefficients(filter.0, coefficients).await,
            op => execute(state, self.client, op).await,
        };
        if let Err(err) = written {
            return Err(watch.reason_for(err).await);
        }
        self.for_now |= step.is_for_now();
        if self.for_now {
            watch.unbroken().await
        } else {
            watch.check().await
        }
    }

    async fn confirm(&self) -> Result<(), ClientError> {
        match &self.watch {
            Some(watch) => watch.confirm().await,
            None => Ok(()),
        }
    }
}

/// Takes the master lock for one step at a time: a preset switch can take
/// seconds, and nobody should wait that long to mute.
pub(super) async fn execute(
    state: &DaemonState,
    client: &MiniDspClient,
    op: ConfigOp<'_>,
) -> Result<(), ClientError> {
    let _master = match op {
        ConfigOp::Volume(_)
        | ConfigOp::LowerVolume(_)
        | ConfigOp::Mute(_)
        | ConfigOp::Source(_)
        | ConfigOp::Dirac(_) => Some(state.lock_master(client).await),
        _ => None,
    };
    match op {
        ConfigOp::Preset(preset) => client.set_config(preset).await.map(drop),
        ConfigOp::Volume(db) => client.set_volume_db(db).await,
        ConfigOp::LowerVolume(db) => client.lower_volume_db(db).await,
        ConfigOp::Mute(muted) => client.set_mute(muted).await,
        ConfigOp::Source(source) => {
            let index = client
                .profile()
                .sources
                .index_for_source(source)
                .ok_or(ClientError::Unsupported)?;
            client.set_source(index).await
        }
        ConfigOp::Dirac(enabled) => client.set_dirac_bypass(!enabled).await,
        ConfigOp::Biquad { addr, coeffs } => client.write_biquad(addr, &coeffs).await,
        ConfigOp::FilterBypass { addr, bypass } => client.bypass_filter(addr, bypass).await,
        ConfigOp::Gain { addr, db, save } => client.set_channel_gain(addr, db, save).await,
        ConfigOp::ChannelMute { addr, muted } => client.set_channel_mute(addr, muted).await,
        ConfigOp::RouteGain {
            input,
            output,
            db,
            save,
        } => client.set_routing_gain(input, output, db, save).await,
        ConfigOp::RouteEnabled {
            input,
            output,
            enabled,
            save,
        } => {
            client
                .set_routing_enabled(input, output, enabled, save)
                .await
        }
        ConfigOp::Delay {
            addr,
            samples,
            save,
        } => client.set_channel_delay_samples(addr, samples, save).await,
        ConfigOp::Invert { addr, inverted } => client.set_invert(addr, inverted).await,
        ConfigOp::StatusBypass { addr, bypass } => client.set_status_bypass(addr, bypass).await,
        ConfigOp::Parameter { addr, value } => client.set_compressor_value(addr, value).await,
        ConfigOp::Fir {
            filter,
            coefficients,
        } => client.load_fir_coefficients(filter.0, coefficients).await,
    }
}

const STALE_TOKEN: &str =
    "the device changed since this snapshot token was given; read the config again";

pub(super) async fn restore_config_mutes(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
    Json(body): Json<MuteRestoreJson>,
) -> ApiResult<StatusCode> {
    if body.outputs.is_empty()
        || body.if_snapshot_token.is_empty()
        || body.if_snapshot_token.len() > 256
        || !body
            .if_snapshot_token
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b))
    {
        return Err(ApiError::bad_request(
            "outputs must not be empty, and if_snapshot_token must be a snapshot token",
        ));
    }
    let client = get_ready_device_or_404(&state, id).await?;
    let table = client
        .profile()
        .dsp_table
        .ok_or_else(|| ApiError::client(ClientError::Unsupported))?;
    let mut seen = std::collections::HashSet::new();
    if body
        .outputs
        .iter()
        .any(|output| output.index as usize >= table.outputs.len() || !seen.insert(output.index))
    {
        return Err(ApiError::bad_request("unknown or repeated output index"));
    }
    let values = body
        .outputs
        .iter()
        .map(|output| (output.index, output.mute))
        .collect::<Vec<_>>();
    client
        .restore_output_mutes_if_snapshot(&values, &body.if_snapshot_token)
        .await
        .map_err(|err| match err {
            ClientError::Transport(TransportError::PreconditionFailed) => {
                ApiError::conflict(STALE_TOKEN)
            }
            err => ApiError::client(err),
        })?;
    state.persist_device_shadow(&client).await;
    if client.queue().snapshot_token().as_deref() != Some(body.if_snapshot_token.as_str()) {
        return Err(ApiError::conflict(STALE_TOKEN));
    }
    Ok(StatusCode::OK)
}

pub(super) async fn write_config(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
    Json(body): Json<ConfigWriteJson>,
) -> ApiResult<StatusCode> {
    let client = get_ready_device_or_404(&state, id).await?;
    run(state, id, client, body).await?;
    Ok(StatusCode::OK)
}

pub(super) async fn read_config(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<impl IntoResponse> {
    let client = get_ready_device_or_404(&state, id).await?;
    if client.profile().dsp_table.is_none() {
        return Err(ApiError::client(ClientError::Unsupported));
    }
    let mut config = client
        .read_device_config()
        .await
        .map_err(ApiError::failed)?;

    let mut readback = config.readback.take().unwrap_or_default();
    let token = readback.snapshot_token.take();
    let inputs = config
        .inputs
        .into_iter()
        .map(|input| InputConfigJson {
            index: input.index,
            peq: Some(
                input
                    .peq
                    .into_iter()
                    .map(|peq| PeqConfigJson {
                        index: peq.index,
                        coeff: Some(BiquadCoeffJson {
                            b0: peq.coeff.b0,
                            b1: peq.coeff.b1,
                            b2: peq.coeff.b2,
                            a1: peq.coeff.a1,
                            a2: peq.coeff.a2,
                        }),
                        bypass: Some(peq.bypass),
                    })
                    .collect(),
            ),
            gain: input.gain,
            mute: input.mute,
            routing: Some(
                input
                    .routing
                    .into_iter()
                    .map(|route| RoutingConfigJson {
                        output: route.output,
                        enabled: Some(route.enabled),
                        mute: None,
                        gain_db: route.gain_db,
                        polarity_inverted: route.polarity_inverted,
                    })
                    .collect(),
            ),
        })
        .collect::<Vec<_>>();

    let mut outputs = Vec::new();
    for output in config.outputs {
        outputs.push(OutputConfigJson {
            index: output.index,
            peq: Some(
                output
                    .peq
                    .into_iter()
                    .map(|peq| PeqConfigJson {
                        index: peq.index,
                        coeff: Some(BiquadCoeffJson {
                            b0: peq.coeff.b0,
                            b1: peq.coeff.b1,
                            b2: peq.coeff.b2,
                            a1: peq.coeff.a1,
                            a2: peq.coeff.a2,
                        }),
                        bypass: Some(peq.bypass),
                    })
                    .collect(),
            ),
            gain: Some(output.gain),
            mute: Some(output.mute),
            delay: Some(std::time::Duration::from_secs_f32(output.delay / 1000.0)),
            invert: output.invert,
            crossover: if output.crossover.is_empty() {
                None
            } else {
                Some(
                    output
                        .crossover
                        .into_iter()
                        .map(|group| CrossoverConfigJson {
                            index: group.index,
                            filters: Some(
                                group
                                    .filters
                                    .into_iter()
                                    .map(|filter| IndexedBiquadJson {
                                        index: filter.index,
                                        coeff: Some(BiquadCoeffJson {
                                            b0: filter.coeff.b0,
                                            b1: filter.coeff.b1,
                                            b2: filter.coeff.b2,
                                            a1: filter.coeff.a1,
                                            a2: filter.coeff.a2,
                                        }),
                                    })
                                    .collect(),
                            ),
                            bypass: Some(group.bypass),
                        })
                        .collect(),
                )
            },
            fir: output.fir.map(|fir| FirConfigJson {
                bypass: Some(fir.bypass),
                coefficients: None,
                active_taps: Some(fir.active_taps),
            }),
            compressor: output.compressor.map(|compressor| CompressorConfigJson {
                bypass: Some(compressor.bypass),
                threshold: Some(compressor.threshold),
                gain: Some(compressor.gain),
                ratio: Some(compressor.ratio),
                knee: Some(compressor.knee),
                attack: Some(compressor.attack),
                release: Some(compressor.release),
            }),
        });
    }

    if token.is_some() {
        if client.queue().snapshot_token() == token {
            readback.snapshot_token = token;
        } else {
            readback.invalidate("the device or its active preset changed during config readback");
        }
    }
    Ok(Json(serde_json::json!({
        "master_status": {
            "preset": config.master_status.preset,
            "source": config.master_status.source,
            "volume": config.master_status.volume,
            "mute": config.master_status.mute,
            "dirac": config.master_status.dirac,
        },
        "readback": readback,
        "write_options": WRITE_OPTIONS,
        "inputs": inputs,
        "outputs": outputs,
    }))
    .into_response())
}

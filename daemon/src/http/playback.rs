use super::routes::{get_device_or_404, get_ready_device_or_404};
use crate::http::{ApiError, ApiResult, WorkGuard};
use crate::playback;
use crate::state::DaemonState;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use minidsp_protocol::playback::{PlayRequest, PlaybackPlan, PlaybackStatus};
use minidsp_protocol::rattle::{RattlePlan, RattleRequest, RattleResponse, RattleStatus};
use minidsp_protocol::source::Source;
use serde::Deserialize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use tokio::sync::oneshot;

struct PlaybackGuard {
    state: Arc<DaemonState>,
    active: bool,
}

impl PlaybackGuard {
    fn new(state: Arc<DaemonState>) -> Self {
        Self {
            state,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for PlaybackGuard {
    fn drop(&mut self) {
        if self.active {
            self.state.finish_playback();
        }
    }
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct PlayQueryParams {
    #[serde(default)]
    test: Option<String>,
}

pub(super) async fn playback_status(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<Json<PlaybackStatus>> {
    get_device_or_404(&state, id).await?;
    Ok(Json(state.playback_status()))
}

pub(super) async fn play_device(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
    Query(params): Query<PlayQueryParams>,
    body: Bytes,
) -> ApiResult<Json<serde_json::Value>> {
    let client = get_ready_device_or_404(&state, id).await?;
    if !client.profile().has_usb_audio {
        return Err(ApiError::bad_request(
            "device does not support USB audio playback",
        ));
    }
    if !state.try_begin_playback() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "playback already in progress",
        ));
    }
    let mut playback_guard = PlaybackGuard::new(state.clone());

    let request = if body.is_empty() {
        PlayRequest::default()
    } else {
        serde_json::from_slice::<PlayRequest>(&body)
            .map_err(|e| ApiError::bad_request(format!("invalid play request: {e}")))?
    };
    let plan = match params.test.as_deref() {
        Some("marker") | Some("tail-marker") => PlaybackPlan::diagnostic_tail_marker(request)
            .map_err(|e| ApiError::bad_request(e.to_string()))?,
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "unknown play test mode: {other}"
            )));
        }
        None => PlaybackPlan::build(request).map_err(|e| ApiError::bad_request(e.to_string()))?,
    };
    client.refuse_to_play().await.map_err(ApiError::client)?;
    let output = playback_output_for_device(&state, &client).await?;
    let operation = WorkGuard::shared(state.clone(), id)?;
    let generator = Arc::new(std::sync::Mutex::new(plan.generator()));
    state.prepare_playback(id, generator.clone());
    let client_for_task = client.clone();
    let state_for_task = state.clone();
    let (tx, rx) = oneshot::channel::<Result<minidsp_protocol::playback::PlayResponse, String>>();
    // Everything that changes the device runs in this task, which owns the
    // playback busy flag: if the HTTP client disconnects mid-request, the
    // source switch still pairs with playback and a restore.
    tokio::spawn(async move {
        let (source_changed, previous_source, restore_source) =
            match switch_to_usb_for_playback(&client_for_task).await {
                Ok(switched) => switched,
                Err((err, restore_source)) => {
                    let _ = tx.send(Err(err));
                    // The switch may have landed even though verification failed.
                    if let Some(source) = restore_source
                        && let Some(index) =
                            client_for_task.profile().sources.index_for_source(source)
                        && let Err(err) = client_for_task.set_source(index).await
                    {
                        tracing::warn!("failed to restore source after playback setup: {err}");
                    }
                    drop(operation);
                    state_for_task.finish_playback();
                    return;
                }
            };
        let started = Arc::new(AtomicBool::new(false));
        let result = tokio::task::spawn_blocking({
            let state = state_for_task.clone();
            let started = started.clone();
            move || {
                playback::run_playback(
                    output,
                    plan,
                    generator,
                    source_changed,
                    previous_source,
                    |response| {
                        // Record before the 200 goes out so a status poll
                        // right after it already sees this run.
                        state.record_playback_run_started(response);
                        started.store(true, Ordering::SeqCst);
                    },
                    tx,
                )
            }
        })
        .await;

        let run_error = match result {
            Ok(Ok(())) => None,
            Ok(Err(err)) => {
                tracing::warn!("desktop playback failed: {err}");
                Some(err.to_string())
            }
            Err(err) => {
                tracing::warn!("desktop playback task failed: {err}");
                Some(format!("playback task failed: {err}"))
            }
        };
        // A run that failed before starting answered /play with an error;
        // leave the previous run's record alone.
        let started = started.load(Ordering::SeqCst);
        if started {
            state_for_task.finish_last_playback_run(run_error);
        }

        if let Some(source) = restore_source
            && let Some(index) = client_for_task.profile().sources.index_for_source(source)
            && let Err(err) = client_for_task.set_source(index).await
        {
            tracing::warn!("failed to restore source after desktop playback: {err}");
            if started {
                state_for_task.set_last_playback_run_source_restore_error(format!(
                    "failed to restore source after playback: {err}"
                ));
            }
        }
        drop(operation);
        state_for_task.finish_playback();
    });

    playback_guard.disarm();
    let response = rx
        .await
        .map_err(|_| ApiError::internal("playback thread ended unexpectedly"))?
        .map_err(ApiError::internal)?;
    let value = serde_json::to_value(response)
        .map_err(|e| ApiError::internal(format!("serialize play response: {e}")))?;
    Ok(Json(value))
}

pub(super) async fn stop_playback(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<Json<PlaybackStatus>> {
    get_device_or_404(&state, id).await?;
    if !state.request_playback_stop(id) {
        return Err(ApiError::conflict("no /play signal is running"));
    }
    Ok(Json(state.playback_status()))
}

pub(super) async fn rattle_status(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<Json<RattleStatus>> {
    get_device_or_404(&state, id).await?;
    Ok(Json(state.rattle_status(id)))
}

pub(super) async fn stop_rattle(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<Json<RattleStatus>> {
    if !state.request_rattle_stop(id) {
        return Err(ApiError::conflict("no rattle session is running"));
    }
    Ok(Json(state.rattle_status(id)))
}

pub(super) async fn start_rattle(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
    body: Bytes,
) -> ApiResult<Json<RattleResponse>> {
    let request = if body.is_empty() {
        RattleRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request(format!("invalid rattle request: {e}")))?
    };
    state
        .settings
        .read()
        .await
        .validate_rattle_volumes(&request.volumes_db)
        .map_err(ApiError::bad_request)?;
    let plan = RattlePlan::build(request).map_err(|e| ApiError::bad_request(e.to_string()))?;
    if !state.try_begin_playback() {
        return Err(ApiError::conflict("playback already in progress"));
    }
    let mut guard = PlaybackGuard::new(state.clone());
    let client = state
        .get_device(id)
        .await
        .ok_or_else(|| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "device not found"))?;
    if state.device_operation_active(id) {
        return Err(ApiError::conflict("device busy"));
    }
    if !client.profile().has_usb_audio {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "device does not support USB audio playback",
        ));
    }
    client.refuse_to_play().await.map_err(ApiError::client)?;
    let output = playback_output_for_device(&state, &client).await?;
    let operation = WorkGuard::exclusive(state.clone(), id, &client)?;
    let generator = Arc::new(std::sync::Mutex::new(plan.generator()));
    let latency = Arc::new(AtomicI64::new(0));
    state.prepare_rattle(id, generator.clone(), latency.clone());
    let (tx, rx) = oneshot::channel();
    // Own setup, streaming and both restores even if the requester disconnects.
    tokio::spawn(async move {
        let _levels = client.queue().pause_levels();
        let previous_volume = match client.get_master_status().await {
            Ok(status) => status.volume,
            Err(err) => {
                let _ = tx.send(Err(format!("read volume: {err}")));
                drop(operation);
                state.finish_rattle(None, None);
                return;
            }
        };
        let switched = switch_to_usb_for_playback(&client).await;
        let (source_changed, previous_source, restore_source) = match switched {
            Ok(switched) => switched,
            Err((err, restore_source)) => {
                let _ = tx.send(Err(err));
                let source_error = restore_rattle_source(&client, restore_source).await;
                drop(operation);
                state.finish_rattle(None, source_error);
                return;
            }
        };
        let session_db = plan.master_volume_db();
        let set = {
            let _master = state.lock_master(&client).await;
            client.set_volume_db(session_db).await
        };
        let result = match set {
            Ok(()) => {
                let response = RattleResponse {
                    started_at_us: 0,
                    schedule: plan.schedule(),
                    previous_volume_db: Some(-0.5 * f32::from(previous_volume)),
                    source_changed,
                    previous_source,
                };
                let state_for_audio = state.clone();
                match tokio::task::spawn_blocking(move || {
                    playback::run_rattle(
                        output,
                        plan,
                        generator,
                        latency,
                        response,
                        |response| {
                            state_for_audio.record_rattle_run_started(response);
                        },
                        tx,
                    )
                })
                .await
                {
                    Ok(result) => result.map_err(|err| err.to_string()),
                    Err(err) => Err(format!("rattle playback task failed: {err}")),
                }
            }
            Err(err) => {
                let error = format!("set rattle volume: {err}");
                let _ = tx.send(Err(error.clone()));
                Err(error)
            }
        };
        state.finish_rattle_audio(result.err());
        let (volume_error, source_error) = {
            let _master = state.lock_master(&client).await;
            restore_after_rattle(&client, previous_volume, session_db, restore_source).await
        };
        drop(operation);
        state.finish_rattle(volume_error, source_error);
    });
    guard.disarm();
    let response = rx
        .await
        .map_err(|_| ApiError::internal("rattle playback thread ended unexpectedly"))?
        .map_err(|err| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, err))?;
    Ok(Json(response))
}

async fn playback_output_for_device(
    state: &DaemonState,
    client: &minidsp::client::MiniDspClient,
) -> ApiResult<cpal::Device> {
    let count = state
        .devices
        .read()
        .await
        .values()
        .filter(|device| {
            device.transport_url().starts_with("usb:") && device.profile().has_usb_audio
        })
        .count();
    playback::select_output_device(client, count)
        .map_err(|err| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, err.to_string()))
}

/// Put volume and source back as they were, unless a newer ceiling requires a
/// quieter volume. The source must not come back at a session's louder volume.
async fn restore_after_rattle(
    client: &minidsp::client::MiniDspClient,
    previous_volume: u8,
    session_db: f32,
    source: Option<Source>,
) -> (Option<String>, Option<String>) {
    let mut volume = client.set_volume(previous_volume).await;
    if volume.is_err() {
        volume = client.set_volume(previous_volume).await;
    }
    let Err(err) = volume else {
        return (None, restore_rattle_source(client, source).await);
    };
    let source_error = if -0.5 * f32::from(previous_volume) < session_db {
        source.map(|_| "skipped: the volume is still the session's".to_string())
    } else {
        restore_rattle_source(client, source).await
    };
    (Some(format!("restore volume: {err}")), source_error)
}

async fn restore_rattle_source(
    client: &minidsp::client::MiniDspClient,
    source: Option<Source>,
) -> Option<String> {
    if let Some(source) = source
        && let Some(index) = client.profile().sources.index_for_source(source)
    {
        return client
            .set_source(index)
            .await
            .err()
            .map(|err| format!("restore source: {err}"));
    }
    None
}

/// Switch to USB for playback. Returns (source changed, previous source name,
/// source to restore afterwards); on error, also the source to restore.
async fn switch_to_usb_for_playback(
    client: &minidsp::client::MiniDspClient,
) -> Result<(bool, Option<String>, Option<Source>), (String, Option<Source>)> {
    let status = client
        .get_master_status()
        .await
        .map_err(|e| (format!("read source: {e}"), None))?;
    let current_source = client
        .profile()
        .sources
        .source_for_index(status.source)
        .ok_or_else(|| ("current source unavailable".to_string(), None))?;
    if current_source == Source::Usb {
        return Ok((false, None, None));
    }
    let usb_index = client
        .profile()
        .sources
        .index_for_source(Source::Usb)
        .ok_or_else(|| ("USB source missing from device profile".to_string(), None))?;
    client
        .set_source(usb_index)
        .await
        .map_err(|e| (format!("set_source: {e}"), Some(current_source)))?;
    Ok((
        true,
        Some(current_source.pascal_case().to_string()),
        Some(current_source),
    ))
}

#[cfg(test)]
#[path = "../../../minidsp/tests/support/fake_hd.rs"]
#[allow(dead_code)]
mod fake_hd;

#[cfg(test)]
mod tests {
    use super::*;
    use minidsp::transport::{Transport, TransportError};
    use minidsp_protocol::commands::CMD_SET_VOLUME;
    use minidsp_protocol::settings::Settings;
    use std::{collections::VecDeque, future::Future, pin::Pin, sync::Mutex};

    struct RattleTestTransport(Mutex<VecDeque<Vec<u8>>>);

    impl Transport for RattleTestTransport {
        fn send_frame(
            &self,
            _: &[u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn recv_frame(
            &self,
            _: u64,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, TransportError>> + Send + '_>> {
            Box::pin(async {
                self.0.lock().unwrap().pop_front().ok_or_else(|| {
                    TransportError::Io("unexpected hardware access in rattle route test".into())
                })
            })
        }
        fn is_connected(&self) -> bool {
            true
        }
        fn close(&self) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn url(&self) -> String {
            "mock://rattle".into()
        }
    }

    fn test_state() -> Arc<DaemonState> {
        let folder = std::env::temp_dir().join(format!("minidsp-routes-{}", std::process::id()));
        Arc::new(DaemonState::with_cache_path(
            folder.join("shadow-cache.json"),
        ))
    }

    async fn rattle_test_state() -> Arc<DaemonState> {
        let transport = RattleTestTransport(Mutex::new(VecDeque::from([
            vec![0x31, 1, 13, 10],
            vec![0x05, 100],
            vec![0x05, 0, 1],
            vec![0x05, 0, 0, 70, 0],
        ])));
        let client = minidsp::client::MiniDspClient::connect(Box::new(transport))
            .await
            .unwrap();
        let state = test_state();
        // Avoid add_device's shadow import/persistence: only identity is needed.
        state.devices.write().await.insert(0, Arc::new(client));
        state
    }

    #[tokio::test]
    async fn rattle_rejects_invalid_plans_before_hardware_access() {
        for body in [
            r#"{"toneSec":0}"#,
            r#"{"volumesDb":[-35.2]}"#,
            r#"{"unknown":1}"#,
            r#"{"frequenciesHz":[40],"startHz":20,"endHz":80,"count":3}"#,
        ] {
            let state = test_state();
            let err = start_rattle(
                State(state.clone()),
                Path(0),
                Bytes::copy_from_slice(body.as_bytes()),
            )
            .await
            .unwrap_err();
            assert_eq!(err.0, StatusCode::BAD_REQUEST);
            assert!(!state.playback_status().playing);
        }
    }

    #[tokio::test]
    async fn rattle_ceiling_rejects_before_any_hardware_access() {
        let state = rattle_test_state().await;
        *state.settings.write().await = Settings::new(Some(-40.0)).unwrap();
        let err = start_rattle(
            State(state),
            Path(0),
            Bytes::from_static(br#"{"volumesDb":[-45,-35]}"#),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(err.1.error.contains("-40"));
    }

    #[tokio::test]
    async fn rattle_defaults_require_a_device_and_idle_stop_conflicts() {
        let state = test_state();
        assert_eq!(
            start_rattle(State(state.clone()), Path(0), Bytes::new())
                .await
                .unwrap_err()
                .0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(!state.playback_status().playing);
        assert_eq!(
            stop_rattle(State(state), Path(0)).await.unwrap_err().0,
            StatusCode::CONFLICT
        );
    }

    #[tokio::test]
    async fn rattle_and_play_share_busy_flag() {
        let state = rattle_test_state().await;
        assert!(state.try_begin_playback());
        assert_eq!(
            start_rattle(State(state.clone()), Path(0), Bytes::new())
                .await
                .unwrap_err()
                .0,
            StatusCode::CONFLICT
        );
        let plan = RattlePlan::build(RattleRequest::default()).unwrap();
        state.prepare_rattle(
            0,
            Arc::new(Mutex::new(plan.generator())),
            Arc::new(AtomicI64::new(0)),
        );
        assert_eq!(
            play_device(
                State(state.clone()),
                Path(0),
                Query(PlayQueryParams::default()),
                Bytes::new()
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            start_rattle(State(state.clone()), Path(0), Bytes::new())
                .await
                .unwrap_err()
                .0,
            StatusCode::CONFLICT
        );
        state.finish_rattle(None, None);
        assert!(!state.playback_status().playing);
    }

    #[tokio::test]
    async fn the_source_does_not_come_back_at_a_louder_volume_than_before() {
        for (previous_volume, source) in [(100, 2), (0, 1)] {
            let memory = Arc::new(Mutex::new(fake_hd::Memory::default()));
            {
                let mut memory = memory.lock().unwrap();
                (memory.source, memory.master[0]) = (2, 20);
                memory.refuse_command = Some(CMD_SET_VOLUME);
            }
            let acks = Arc::new(tokio::sync::Semaphore::new(1000));
            let device = fake_hd::FakeHd::connect(&memory, &acks);
            let client = minidsp::client::MiniDspClient::connect(device).await;
            let client = client.unwrap();
            let (volume_error, source_error) =
                restore_after_rattle(&client, previous_volume, -10.0, Some(Source::Toslink)).await;
            assert!(volume_error.is_some());
            assert_eq!(source_error.is_some(), source == 2);
            assert_eq!(memory.lock().unwrap().source, source);
        }
    }

    #[tokio::test]
    async fn rattle_status_and_stop_preserve_run_and_restore_errors() {
        let state = rattle_test_state().await;
        let Json(status) = rattle_status(State(state.clone()), Path(0)).await.unwrap();
        assert_eq!(
            serde_json::to_value(status).unwrap(),
            serde_json::json!({"playing": false})
        );
        let plan = RattlePlan::build(RattleRequest::default()).unwrap();
        let response = RattleResponse {
            started_at_us: playback::server_time_us(),
            schedule: plan.schedule(),
            previous_volume_db: Some(-40.0),
            source_changed: false,
            previous_source: None,
        };
        assert!(state.try_begin_playback());
        let generator = Arc::new(Mutex::new(plan.generator()));
        state.prepare_rattle(0, generator.clone(), Arc::new(AtomicI64::new(0)));
        state.record_rattle_run_started(&response);
        let Json(status) = rattle_status(State(state.clone()), Path(0)).await.unwrap();
        let value = serde_json::to_value(status).unwrap();
        assert_eq!(value["playing"], true);
        assert_eq!(value["last"]["state"], "playing");
        assert_eq!(value["current"]["label"], "20 Hz @ -35 dB");
        assert_eq!(value["current"]["step"], 0);
        assert!(value["last"].get("error").is_none());
        let Json(stopping) = stop_rattle(State(state.clone()), Path(0)).await.unwrap();
        assert!(stopping.playing);
        assert!(generator.lock().unwrap().was_stopped());
        state.finish_rattle_audio(None);
        assert!(state.rattle_status(0).playing);
        assert!(state.rattle_status(0).current.is_none());
        state.finish_rattle(
            Some("volume restore failed".into()),
            Some("source restore failed".into()),
        );
        let value = serde_json::to_value(state.rattle_status(0)).unwrap();
        assert_eq!(value["playing"], false);
        assert!(value.get("current").is_none());
        assert_eq!(value["last"]["state"], "stopped");
        assert_eq!(value["last"]["volumeRestoreError"], "volume restore failed");
        assert_eq!(value["last"]["sourceRestoreError"], "source restore failed");
        // Failed startup must not replace or mutate the last accepted run.
        assert!(state.try_begin_playback());
        state.prepare_rattle(0, generator, Arc::new(AtomicI64::new(0)));
        state.finish_rattle_audio(Some("startup failed".into()));
        state.finish_rattle(None, None);
        assert_eq!(serde_json::to_value(state.rattle_status(0)).unwrap(), value);
    }
}

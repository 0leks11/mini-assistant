//! Standalone Spotify Connect controller and Web API client for GPT Mini.

pub mod crypto;
pub mod ducking;
pub mod local_server;
pub mod soloist;
pub mod web_api;

pub use ducking::MusicDucker;
#[allow(unused_imports)]
pub use local_server::{load_persisted_token, SpotifyWebServer};
#[allow(unused_imports)]
pub use soloist::{CurrentTrackInfo, PlaybackState, SoloistClient, SoloistStatus};
pub use web_api::SpotifyApiClient;

use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{info, warn};

pub const DEFAULT_TOP_HITS_PLAYLIST_URI: &str = "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebSpotifyAction {
    Play,
    Pause,
    Next,
    Previous,
    Activate,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct WebSpotifyResult {
    pub status: &'static str,
    pub message: String,
    pub is_active: bool,
    pub is_playing: bool,
}

/// Guarantee that local GPT Mini Soloist becomes the active Spotify Connect device
/// before issuing playback commands so playback never resumes on a laptop or phone.
pub async fn ensure_local_device_active(
    soloist: &SoloistClient,
    web_client_lock: &Arc<RwLock<Option<SpotifyApiClient>>>,
    start_play_on_transfer: bool,
) -> bool {
    ensure_local_device_active_with_turn(soloist, web_client_lock, start_play_on_transfer, None)
        .await
}

async fn ensure_local_device_active_with_turn(
    soloist: &SoloistClient,
    web_client_lock: &Arc<RwLock<Option<SpotifyApiClient>>>,
    start_play_on_transfer: bool,
    turn: Option<(
        &crate::interaction::TurnAuthorization,
        crate::interaction::TurnId,
    )>,
) -> bool {
    let current = || turn.is_none_or(|(auth, id)| auth.is_current(id));
    if !current() {
        return false;
    }
    let active = soloist.get_status().await.is_ok_and(|s| s.is_active);
    if !current() {
        return false;
    }
    if active {
        return true;
    }

    let activated = soloist.activate().await.is_ok();
    if !current() {
        return false;
    }
    if activated {
        for _ in 0..2 {
            tokio::time::sleep(tokio::time::Duration::from_millis(120)).await;
            if !current() {
                return false;
            }
            let active = soloist.get_status().await.is_ok_and(|s| s.is_active);
            if !current() {
                return false;
            }
            if active {
                return true;
            }
        }
    }

    let transferred = {
        let mut web_guard = web_client_lock.write().await;
        if !current() {
            return false;
        }
        if let Some(client) = web_guard.as_mut() {
            if let Some((auth, id)) = turn {
                client
                    .transfer_playback_to_mini_with_turn(start_play_on_transfer, Some((auth, id)))
                    .await
                    .is_ok()
            } else {
                client
                    .transfer_playback_to_mini(start_play_on_transfer)
                    .await
                    .is_ok()
            }
        } else {
            false
        }
    };
    if !current() {
        return false;
    }

    if transferred {
        for _ in 0..3 {
            tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;
            if !current() {
                return false;
            }
            let active = soloist.get_status().await.is_ok_and(|s| s.is_active);
            if !current() {
                return false;
            }
            if active {
                return true;
            }
        }
    }

    let active = soloist.get_status().await.is_ok_and(|s| s.is_active);
    current() && active
}

async fn find_mini_web_device_id(
    web_client_lock: &Arc<RwLock<Option<SpotifyApiClient>>>,
) -> Option<String> {
    let mut web_guard = web_client_lock.write().await;
    let client = web_guard.as_mut()?;
    let devices = client.get_devices().await.ok()?;
    web_api::find_mini_device(&devices).and_then(|d| d.id.clone())
}

async fn play_or_resume_on_mini(
    soloist: &SoloistClient,
    web_client_lock: &Arc<RwLock<Option<SpotifyApiClient>>>,
) -> Option<&'static str> {
    ensure_local_device_active(soloist, web_client_lock, false).await;

    let soloist_status = soloist.get_status().await.ok();
    let is_ended = soloist_status
        .as_ref()
        .map(|s| s.is_at_eof() || s.state == PlaybackState::Stopped)
        .unwrap_or(false);

    if !is_ended && soloist.resume().await.is_ok() {
        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;
        let actually_playing = soloist
            .get_status()
            .await
            .map(|s| s.is_actually_playing())
            .unwrap_or(false);

        if actually_playing {
            info!("Soloist resume executed successfully and playback is active on GPT Mini");
            return Some("Воспроизведение возобновлено");
        }
        warn!(
            "Soloist resume did not activate local playback (EOF or inactive device); starting default playlist on GPT Mini"
        );
    }

    if soloist
        .play_uri(DEFAULT_TOP_HITS_PLAYLIST_URI)
        .await
        .is_ok()
    {
        info!("Soloist started default top hits playlist on GPT Mini");
        return Some("Включаю популярные треки");
    }

    None
}

/// Unified handler for Web Dashboard Spotify actions (`play`, `pause`, `next`, `previous`, `activate`).
pub async fn handle_web_playback_action(
    soloist_opt: Option<&SoloistClient>,
    web_client_lock: &Arc<RwLock<Option<SpotifyApiClient>>>,
    action: WebSpotifyAction,
) -> WebSpotifyResult {
    let mut ok = false;
    let mut message = String::new();

    match action {
        WebSpotifyAction::Activate => {
            if let Some(soloist) = soloist_opt {
                ok = ensure_local_device_active(soloist, web_client_lock, false).await;
            } else {
                let mut web_guard = web_client_lock.write().await;
                if let Some(client) = web_guard.as_mut() {
                    ok = client.transfer_playback_to_mini(false).await.is_ok();
                }
            }
            message = if ok {
                "GPT Mini выбрана активным устройством Spotify".to_string()
            } else {
                "Не удалось переключить Spotify Connect на GPT Mini".to_string()
            };
        }
        WebSpotifyAction::Pause => {
            if let Some(soloist) = soloist_opt {
                if soloist.pause().await.is_ok() {
                    ok = true;
                    message = "Музыка поставлена на паузу".to_string();
                }
            }
            if !ok {
                let mut web_guard = web_client_lock.write().await;
                if let Some(client) = web_guard.as_mut() {
                    if client.pause(None).await.is_ok() {
                        ok = true;
                        message = "Музыка поставлена на паузу".to_string();
                    }
                }
            }
            if !ok {
                message = "Не удалось поставить музыку на паузу".to_string();
            }
        }
        WebSpotifyAction::Play => {
            if let Some(soloist) = soloist_opt {
                if let Some(msg) = play_or_resume_on_mini(soloist, web_client_lock).await {
                    ok = true;
                    message = msg.to_string();
                }
            }
            if !ok {
                if let Some(mini_id) = find_mini_web_device_id(web_client_lock).await {
                    let mut web_guard = web_client_lock.write().await;
                    if let Some(client) = web_guard.as_mut() {
                        if client.play(None, None, Some(&mini_id)).await.is_ok() {
                            ok = true;
                            message = "Воспроизведение возобновлено".to_string();
                        }
                    }
                }
            }
            if !ok {
                message =
                    "Не удалось запустить музыку на GPT Mini. Проверьте статус Spotify Connect."
                        .to_string();
            }
        }
        WebSpotifyAction::Next => {
            if let Some(soloist) = soloist_opt {
                ensure_local_device_active(soloist, web_client_lock, false).await;
                if soloist.next().await.is_ok()
                    || soloist
                        .play_uri(DEFAULT_TOP_HITS_PLAYLIST_URI)
                        .await
                        .is_ok()
                {
                    ok = true;
                    message = "Включен следующий трек".to_string();
                }
            }
            if !ok {
                if let Some(mini_id) = find_mini_web_device_id(web_client_lock).await {
                    let mut web_guard = web_client_lock.write().await;
                    if let Some(client) = web_guard.as_mut() {
                        if client.next(Some(&mini_id)).await.is_ok() {
                            ok = true;
                            message = "Включен следующий трек".to_string();
                        }
                    }
                }
            }
            if !ok {
                message = "Не удалось переключить трек на GPT Mini".to_string();
            }
        }
        WebSpotifyAction::Previous => {
            if let Some(soloist) = soloist_opt {
                ensure_local_device_active(soloist, web_client_lock, false).await;
                if soloist.previous().await.is_ok() {
                    ok = true;
                    message = "Включен предыдущий трек".to_string();
                }
            }
            if !ok {
                if let Some(mini_id) = find_mini_web_device_id(web_client_lock).await {
                    let mut web_guard = web_client_lock.write().await;
                    if let Some(client) = web_guard.as_mut() {
                        if client.previous(Some(&mini_id)).await.is_ok() {
                            ok = true;
                            message = "Включен предыдущий трек".to_string();
                        }
                    }
                }
            }
            if !ok {
                message = "Не удалось переключить трек назад на GPT Mini".to_string();
            }
        }
    }

    let status_snap = match soloist_opt {
        Some(soloist) => soloist.get_status().await.ok(),
        None => None,
    };

    WebSpotifyResult {
        status: if ok { "ok" } else { "error" },
        message,
        is_active: status_snap.as_ref().is_some_and(|s| s.is_active),
        is_playing: status_snap
            .as_ref()
            .is_some_and(|s| s.is_actually_playing()),
    }
}

/// Gemini tool declarations for Spotify playback controls.
pub fn spotify_tool_declarations() -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({
            "name": "spotify_play",
            "description": "Воспроизведение музыки в Spotify или поиск и запуск трека/плейлиста по названию.",
            "parameters": {
                "type": "OBJECT",
                "properties": {
                    "query": {
                        "type": "STRING",
                        "description": "Поисковый запрос: название трека, исполнитель или плейлист (необязательно, если нужно просто возобновить воспроизведение)"
                    }
                }
            }
        }),
        serde_json::json!({
            "name": "spotify_pause",
            "description": "Приостановить воспроизведение музыки в Spotify (пауза).",
            "parameters": {
                "type": "OBJECT",
                "properties": {}
            }
        }),
        serde_json::json!({
            "name": "spotify_next",
            "description": "Переключить на следующий трек в Spotify.",
            "parameters": {
                "type": "OBJECT",
                "properties": {}
            }
        }),
        serde_json::json!({
            "name": "spotify_previous",
            "description": "Переключить на предыдущий трек в Spotify.",
            "parameters": {
                "type": "OBJECT",
                "properties": {}
            }
        }),
        serde_json::json!({
            "name": "spotify_volume",
            "description": "Установить громкость воспроизведения в Spotify (в процентах от 0 до 100).",
            "parameters": {
                "type": "OBJECT",
                "properties": {
                    "volume_percent": {
                        "type": "INTEGER",
                        "description": "Уровень громкости от 0 до 100"
                    }
                },
                "required": ["volume_percent"]
            }
        }),
        serde_json::json!({
            "name": "spotify_current_track",
            "description": "Узнать, какой трек сейчас воспроизводится в Spotify.",
            "parameters": {
                "type": "OBJECT",
                "properties": {}
            }
        }),
    ]
}

fn clean_music_query(req: &crate::gemini::ToolCallRequest) -> Option<&str> {
    req.args
        .get("query")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn specific_music_query(clean_query: Option<&str>) -> Option<&str> {
    clean_query.filter(|q| {
        !matches!(
            q.to_lowercase().as_str(),
            "музыка"
                | "музыку"
                | "музыки"
                | "песня"
                | "песню"
                | "трек"
                | "что-нибудь"
                | "плейлист"
        )
    })
}

fn cancelled_named_play() -> serde_json::Value {
    serde_json::json!({
        "status": "error", "code": "turn_cancelled",
        "message": "Запрос на воспроизведение больше не актуален."
    })
}

/// Complete a Spotify tool dispatch and deliver its result to the voice adapter.
pub fn complete_spotify_tool_call(
    ducker: &MusicDucker,
    suppress_followup: &std::sync::atomic::AtomicBool,
    authorization: &crate::interaction::TurnAuthorization,
    req: crate::gemini::ToolCallRequest,
    result: serde_json::Value,
) {
    let is_play = req.function_name == "spotify_play";
    if is_play
        && specific_music_query(clean_music_query(&req)).is_some()
        && !authorization.is_current(req.turn_id)
    {
        let _ = req.reply_tx.send(cancelled_named_play());
        return;
    }
    // A failed play request is not a successful playback transition.
    // Retain the pre-duck restoration token and the existing dialogue
    // state so the normal turn-end path can restore the previous volume.
    if !is_play || result.get("status").and_then(|v| v.as_str()) == Some("ok") {
        ducker.cancel();
        if is_play {
            suppress_followup.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let _ = req.reply_tx.send(result);
}

/// Handles a tool call request for Spotify tools using Soloist and optional Web API client.
pub async fn handle_spotify_tool_call(
    soloist: &SoloistClient,
    web_client_lock: &Arc<RwLock<Option<SpotifyApiClient>>>,
    req: &crate::gemini::ToolCallRequest,
    authorization: &crate::interaction::TurnAuthorization,
) -> Option<serde_json::Value> {
    match req.function_name.as_str() {
        "spotify_pause" => {
            if let Ok(()) = soloist.pause().await {
                info!("Soloist pause executed successfully");
                return Some(
                    serde_json::json!({ "status": "ok", "message": "Музыка поставлена на паузу" }),
                );
            }
            // Fallback to Web API
            let mut web_guard = web_client_lock.write().await;
            if let Some(client) = web_guard.as_mut() {
                if let Ok(()) = client.pause(None).await {
                    info!("Spotify Web API pause executed successfully");
                    return Some(
                        serde_json::json!({ "status": "ok", "message": "Музыка поставлена на паузу" }),
                    );
                }
            }
            Some(
                serde_json::json!({ "status": "error", "message": "Не удалось поставить музыку на паузу" }),
            )
        }
        "spotify_play" => {
            let clean_query = clean_music_query(req);
            if let Some(q) = specific_music_query(clean_query) {
                let current = || authorization.is_current(req.turn_id);
                if !current() {
                    return Some(cancelled_named_play());
                }
                // Specific query: search via Web API and play directly through local Soloist speaker.
                let search_res = {
                    let mut web_guard = web_client_lock.write().await;
                    if !current() {
                        return Some(cancelled_named_play());
                    }
                    match web_guard.as_mut() {
                        Some(client) => Some(client.search(q, "track,playlist", 1).await),
                        None => None,
                    }
                };
                // The lookup can outlive this voice turn. Never start any
                // playback work using a result returned to a revoked turn.
                if !current() {
                    return Some(cancelled_named_play());
                }
                let results = match search_res {
                    Some(Ok(results)) => results,
                    Some(Err(_)) | None => {
                        return Some(serde_json::json!({
                            "status": "error", "code": "search_unavailable",
                            "message": "Поиск Spotify недоступен. Музыка не изменена."
                        }));
                    }
                };
                // A specific request must never resume the previous queue or
                // substitute the generic playlist when search cannot resolve it.
                let (item, playlist) = if let Some(track) = results.tracks.first() {
                    (track, false)
                } else if let Some(playlist) = results.playlists.first() {
                    (playlist, true)
                } else {
                    return Some(serde_json::json!({
                        "status": "error", "code": "search_no_match",
                        "message": "Не нашёл музыку по запросу. Уточните название или исполнителя."
                    }));
                };
                ensure_local_device_active_with_turn(
                    soloist,
                    web_client_lock,
                    false,
                    Some((authorization, req.turn_id)),
                )
                .await;
                if !current() {
                    return Some(cancelled_named_play());
                }
                let mut played = soloist.play_uri(&item.uri).await.is_ok();
                if !current() {
                    // An already-issued play cannot be retracted here, but
                    // a stale failure cannot launch another fallback.
                    return Some(cancelled_named_play());
                }
                // If the local receiver cannot start the selected URI, retry
                // only that same URI via Web API explicitly targeted at Mini.
                if !played {
                    let mini_id = find_mini_web_device_id(web_client_lock).await;
                    if !current() {
                        return Some(cancelled_named_play());
                    }
                    if let Some(mini_id) = mini_id {
                        let mut web_guard = web_client_lock.write().await;
                        if !current() {
                            return Some(cancelled_named_play());
                        }
                        if let Some(client) = web_guard.as_mut() {
                            played = if playlist {
                                client
                                    .play_with_turn(
                                        Some(&item.uri),
                                        None,
                                        Some(&mini_id),
                                        Some((authorization, req.turn_id)),
                                    )
                                    .await
                                    .is_ok()
                            } else {
                                let uris = [item.uri.as_str()];
                                client
                                    .play_with_turn(
                                        None,
                                        Some(&uris),
                                        Some(&mini_id),
                                        Some((authorization, req.turn_id)),
                                    )
                                    .await
                                    .is_ok()
                            };
                        }
                    }
                }
                if !current() {
                    return Some(cancelled_named_play());
                }
                if played {
                    let artist = item.artists.first().map(|a| a.name.as_str()).unwrap_or("");
                    let msg = if playlist {
                        format!("Включаю плейлист {}", item.name)
                    } else if artist.is_empty() {
                        format!("Включаю {}", item.name)
                    } else {
                        format!("Включаю {} — {}", item.name, artist)
                    };
                    return Some(serde_json::json!({"status": "ok", "message": msg}));
                }
                return Some(serde_json::json!({
                    "status": "error", "code": "playback_unavailable",
                    "message": "Найденную запись не удалось включить на GPT Mini."
                }));
            }

            if let Some(msg) = play_or_resume_on_mini(soloist, web_client_lock).await {
                return Some(serde_json::json!({ "status": "ok", "message": msg }));
            }

            // Fallback to Web API explicitly targeted at GPT Mini device
            if let Some(mini_id) = find_mini_web_device_id(web_client_lock).await {
                let mut web_guard = web_client_lock.write().await;
                if let Some(client) = web_guard.as_mut() {
                    if let Ok(()) = client.resume(Some(&mini_id)).await {
                        info!("Spotify Web API resume on GPT Mini succeeded");
                        return Some(
                            serde_json::json!({ "status": "ok", "message": "Воспроизведение возобновлено" }),
                        );
                    }
                    let fallback_q = clean_query.unwrap_or("популярные треки");
                    if let Ok(results) = client.search(fallback_q, "track,playlist", 1).await {
                        if let Some(track) = results.tracks.first() {
                            let uris = [track.uri.as_str()];
                            if client.play(None, Some(&uris), Some(&mini_id)).await.is_ok() {
                                let artist =
                                    track.artists.first().map(|a| a.name.as_str()).unwrap_or("");
                                let msg = if artist.is_empty() {
                                    format!("Включаю {}", track.name)
                                } else {
                                    format!("Включаю {} — {}", track.name, artist)
                                };
                                info!("Spotify Web API fallback play on GPT Mini succeeded: {msg}");
                                return Some(serde_json::json!({ "status": "ok", "message": msg }));
                            }
                        } else if let Some(playlist) = results.playlists.first() {
                            if client
                                .play(Some(&playlist.uri), None, Some(&mini_id))
                                .await
                                .is_ok()
                            {
                                let msg = format!("Включаю плейлист {}", playlist.name);
                                return Some(serde_json::json!({ "status": "ok", "message": msg }));
                            }
                        }
                    }
                }
            }

            Some(
                serde_json::json!({ "status": "error", "message": "Не удалось запустить музыку на колонке. Убедитесь, что Spotify Connect подключен к GPT Mini." }),
            )
        }
        "spotify_next" => {
            ensure_local_device_active(soloist, web_client_lock, false).await;
            if let Ok(()) = soloist.next().await {
                info!("Soloist next executed successfully on GPT Mini");
                return Some(
                    serde_json::json!({ "status": "ok", "message": "Включен следующий трек" }),
                );
            }
            // Fallback: if Soloist had no queue (e.g. played single track to EOF), start top hits
            if let Ok(()) = soloist.play_uri(DEFAULT_TOP_HITS_PLAYLIST_URI).await {
                info!("Soloist next started default playlist fallback on GPT Mini");
                return Some(
                    serde_json::json!({ "status": "ok", "message": "Включаю следующий трек" }),
                );
            }
            if let Some(mini_id) = find_mini_web_device_id(web_client_lock).await {
                let mut web_guard = web_client_lock.write().await;
                if let Some(client) = web_guard.as_mut() {
                    if let Ok(()) = client.next(Some(&mini_id)).await {
                        info!("Spotify Web API next on GPT Mini executed successfully");
                        return Some(
                            serde_json::json!({ "status": "ok", "message": "Включен следующий трек" }),
                        );
                    }
                }
            }
            Some(serde_json::json!({ "status": "error", "message": "Не удалось переключить трек" }))
        }
        "spotify_previous" => {
            ensure_local_device_active(soloist, web_client_lock, false).await;
            if let Ok(()) = soloist.previous().await {
                info!("Soloist previous executed successfully on GPT Mini");
                return Some(
                    serde_json::json!({ "status": "ok", "message": "Включен предыдущий трек" }),
                );
            }
            if let Some(mini_id) = find_mini_web_device_id(web_client_lock).await {
                let mut web_guard = web_client_lock.write().await;
                if let Some(client) = web_guard.as_mut() {
                    if let Ok(()) = client.previous(Some(&mini_id)).await {
                        info!("Spotify Web API previous on GPT Mini executed successfully");
                        return Some(
                            serde_json::json!({ "status": "ok", "message": "Включен предыдущий трек" }),
                        );
                    }
                }
            }
            Some(
                serde_json::json!({ "status": "error", "message": "Не удалось переключить трек назад" }),
            )
        }
        "spotify_volume" => {
            let pct = req
                .args
                .get("volume_percent")
                .and_then(|v| v.as_u64())
                .map(|v| v.min(100) as u8)
                .unwrap_or(40);

            // Also update master software volume
            let level = crate::audio::volume::set_volume_pct(pct);

            let _ = soloist.set_volume(pct).await;
            let mut web_guard = web_client_lock.write().await;
            if let Some(client) = web_guard.as_mut() {
                let _ = client.set_volume(pct, None).await;
            }

            info!(volume = pct, level, "Spotify volume updated");
            Some(serde_json::json!({
                "status": "ok",
                "message": format!("Громкость установлена на {pct}% (уровень {level})")
            }))
        }
        "spotify_current_track" => {
            if let Ok(status) = soloist.get_status().await {
                if let Some(t) = status.track {
                    let msg = format!("Сейчас играет: {} — {}", t.artist, t.name);
                    return Some(serde_json::json!({
                        "status": "ok",
                        "artist": t.artist,
                        "title": t.name,
                        "album": t.album,
                        "message": msg
                    }));
                }
            }
            // Fallback to Web API playback state
            let mut web_guard = web_client_lock.write().await;
            if let Some(client) = web_guard.as_mut() {
                if let Ok(Some(state)) = client.get_playback_state().await {
                    if let Some(item) = state.item {
                        let artist_names: Vec<String> =
                            item.artists.into_iter().map(|a| a.name).collect();
                        let artist_str = artist_names.join(", ");
                        let msg = format!("Сейчас играет: {} — {}", artist_str, item.name);
                        return Some(serde_json::json!({
                            "status": "ok",
                            "artist": artist_str,
                            "title": item.name,
                            "message": msg
                        }));
                    }
                }
            }
            Some(serde_json::json!({
                "status": "ok",
                "message": "Сейчас ничего не играет"
            }))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_authorization(
        req: &crate::gemini::ToolCallRequest,
    ) -> crate::interaction::TurnAuthorization {
        let auth = crate::interaction::TurnAuthorization::new(std::time::Duration::from_secs(10));
        for _ in 0..req.turn_id {
            auth.begin_explicit_turn();
        }
        assert!(auth.is_current(req.turn_id));
        auth
    }

    #[cfg(unix)]
    fn create_fake_ctl(
        dir: &std::path::Path,
        initial_active: bool,
        activate_works: bool,
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        let state_file = dir.join("state.txt");
        let log_file = dir.join("calls.log");
        let ctl_path = dir.join("soloist-ctl");

        std::fs::write(
            &state_file,
            format!("paused {}", if initial_active { "true" } else { "false" }),
        )
        .unwrap();

        let script = format!(
            r#"#!/bin/sh
STATE_FILE="{state}"
LOG_FILE="{log}"
ACTIVATE_OK="{act}"
read CUR_STATUS CUR_ACTIVE < "$STATE_FILE"
echo "$*" >> "$LOG_FILE"
case "$1" in
  now)
    echo "{{\"type\":\"playback_state\",\"status\":\"$CUR_STATUS\",\"volume\":42,\"is_active\":$CUR_ACTIVE,\"position\":{{\"position_ms\":1000,\"speed\":0}},\"item\":{{\"uri\":\"spotify:track:1\",\"playback\":{{\"duration_ms\":180000}}}}}}"
    ;;
  activate)
    if [ "$ACTIVATE_OK" = "1" ]; then
      echo "$CUR_STATUS true" > "$STATE_FILE"
    fi
    ;;
  play)
    if [ $# -ge 2 ]; then
      echo "playing true" > "$STATE_FILE"
    else
      echo "playing $CUR_ACTIVE" > "$STATE_FILE"
    fi
    ;;
  pause)
    echo "paused $CUR_ACTIVE" > "$STATE_FILE"
    ;;
  next|prev)
    ;;
esac
"#,
            state = state_file.display(),
            log = log_file.display(),
            act = if activate_works { "1" } else { "0" }
        );
        std::fs::write(&ctl_path, script).unwrap();
        let mut perms = std::fs::metadata(&ctl_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&ctl_path, perms).unwrap();
        (ctl_path, state_file, log_file)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_spotify_play_activates_mini_before_resuming() {
        let dir = std::env::temp_dir().join(format!("sp_route_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (ctl_path, _state_file, log_file) = create_fake_ctl(&dir, false, true);

        let soloist = SoloistClient::new(&ctl_path, "127.0.0.1:9090");
        let web_lock = Arc::new(RwLock::new(None::<SpotifyApiClient>));
        let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel();
        let req = crate::gemini::ToolCallRequest {
            turn_id: 1,
            call_id: "1".into(),
            function_name: "spotify_play".into(),
            args: serde_json::json!({}),
            reply_tx,
        };

        let out =
            handle_spotify_tool_call(&soloist, &web_lock, &req, &synthetic_authorization(&req))
                .await
                .expect("spotify_play response");
        assert_eq!(out["status"], "ok");

        let calls: Vec<String> = std::fs::read_to_string(&log_file)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        let act_idx = calls
            .iter()
            .position(|c| c == "activate")
            .expect("activate must run");
        let play_idx = calls
            .iter()
            .position(|c| c == "play")
            .expect("play must run");
        assert!(
            act_idx < play_idx,
            "activate must run before play: {calls:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_failed_specific_music_dispatch_preserves_duck_and_followup() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = std::env::temp_dir().join(format!("sp_dispatch_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (ctl_path, state_file, log_file) = create_fake_ctl(&dir, true, true);
        std::fs::write(&state_file, "playing true").unwrap();
        let script = std::fs::read_to_string(&ctl_path).unwrap();
        let script = script.replace(r#"\"volume\":42"#, r#"\"volume\":90"#);
        std::fs::write(&ctl_path, script).unwrap();

        let soloist = SoloistClient::new(&ctl_path, "127.0.0.1:9090");
        let ducker = MusicDucker::new();
        ducker.duck(&soloist).await;
        let pre_level = ducker.ducked_level();
        assert!(
            pre_level > 2,
            "fixture must acquire the real restoration token"
        );
        let calls_before = std::fs::read_to_string(&log_file).unwrap();

        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let req = crate::gemini::ToolCallRequest {
            turn_id: 1,
            call_id: "synthetic-dispatch".into(),
            function_name: "spotify_play".into(),
            args: serde_json::json!({"query":"Fictional Tune in Azure"}),
            reply_tx,
        };
        let web_lock = Arc::new(RwLock::new(None::<SpotifyApiClient>));
        let result =
            handle_spotify_tool_call(&soloist, &web_lock, &req, &synthetic_authorization(&req))
                .await
                .unwrap();
        assert_eq!(result["code"], "search_unavailable");
        let suppress = AtomicBool::new(false);
        complete_spotify_tool_call(
            &ducker,
            &suppress,
            &synthetic_authorization(&req),
            req,
            result.clone(),
        );
        let received = reply_rx.await.unwrap();
        let calls_after = std::fs::read_to_string(&log_file).unwrap();
        assert_eq!(received, result);
        assert_eq!(
            calls_after, calls_before,
            "failure must not change fake playback"
        );
        assert_eq!(
            (ducker.ducked_level(), suppress.load(Ordering::SeqCst)),
            (pre_level, false),
            "failure must retain restoration and leave follow-up unchanged"
        );

        // The dispatcher must preserve all named-play error outputs. It
        // must also never clear suppression already set by another action.
        for (code, prior_suppressed) in [("search_no_match", false), ("playback_unavailable", true)]
        {
            suppress.store(prior_suppressed, Ordering::SeqCst);
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            let req = crate::gemini::ToolCallRequest {
                turn_id: 1,
                call_id: "synthetic-error".into(),
                function_name: "spotify_play".into(),
                args: serde_json::json!({"query":"Fictional Tune in Azure"}),
                reply_tx,
            };
            let result = serde_json::json!({"status":"error","code":code});
            complete_spotify_tool_call(
                &ducker,
                &suppress,
                &synthetic_authorization(&req),
                req,
                result.clone(),
            );
            assert_eq!(reply_rx.await.unwrap(), result);
            assert_eq!(ducker.ducked_level(), pre_level);
            assert_eq!(suppress.load(Ordering::SeqCst), prior_suppressed);
        }

        // A stale success returned after a command was issued must not
        // apply success-style effects to a newer voice turn.
        suppress.store(false, Ordering::SeqCst);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let req = crate::gemini::ToolCallRequest {
            turn_id: 1,
            call_id: "synthetic-stale-completion".into(),
            function_name: "spotify_play".into(),
            args: serde_json::json!({"query":"Fictional Tune in Azure"}),
            reply_tx,
        };
        let auth = synthetic_authorization(&req);
        let newer = auth.begin_explicit_turn();
        complete_spotify_tool_call(
            &ducker,
            &suppress,
            &auth,
            req,
            serde_json::json!({"status":"ok"}),
        );
        assert_eq!(reply_rx.await.unwrap()["code"], "turn_cancelled");
        assert!(auth.is_current(newer));
        assert_eq!(ducker.ducked_level(), pre_level);
        assert!(!suppress.load(Ordering::SeqCst));

        // The real generic resume handler and successful dispatcher path
        // keep their established behavior.
        suppress.store(false, Ordering::SeqCst);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let req = crate::gemini::ToolCallRequest {
            turn_id: 1,
            call_id: "synthetic-resume".into(),
            function_name: "spotify_play".into(),
            args: serde_json::json!({}),
            reply_tx,
        };
        let result =
            handle_spotify_tool_call(&soloist, &web_lock, &req, &synthetic_authorization(&req))
                .await
                .unwrap();
        assert_eq!(result["status"], "ok");
        complete_spotify_tool_call(
            &ducker,
            &suppress,
            &synthetic_authorization(&req),
            req,
            result.clone(),
        );
        assert_eq!(reply_rx.await.unwrap(), result);
        assert_eq!(ducker.ducked_level(), 0);
        assert!(suppress.load(Ordering::SeqCst));
        let calls = std::fs::read_to_string(&log_file).unwrap();
        assert!(calls.lines().any(|line| line == "play"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_specific_music_query_never_resumes_unrelated_track_when_search_missing() {
        let dir = std::env::temp_dir().join(format!("sp_query_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (ctl_path, state_file, log_file) = create_fake_ctl(&dir, true, true);
        let soloist = SoloistClient::new(&ctl_path, "127.0.0.1:9090");
        let web_lock = Arc::new(RwLock::new(None::<SpotifyApiClient>));
        let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel();
        let req = crate::gemini::ToolCallRequest {
            turn_id: 1,
            call_id: "synthetic-query".into(),
            function_name: "spotify_play".into(),
            args: serde_json::json!({"query": "Fictional Tune in Azure"}),
            reply_tx,
        };
        let out =
            handle_spotify_tool_call(&soloist, &web_lock, &req, &synthetic_authorization(&req))
                .await
                .expect("spotify_play response");
        let state = std::fs::read_to_string(&state_file).unwrap();
        let calls = std::fs::read_to_string(&log_file).unwrap_or_default();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(out["status"], "error", "unexpected result: {out}");
        assert_eq!(state.trim(), "paused true");
        assert!(
            calls.is_empty(),
            "unexpected playback device access: {calls}"
        );
    }

    #[derive(Clone, Copy)]
    enum SyntheticTurnEnd {
        Supersede,
        Expire,
        SupersedeAfterDeviceLookup,
        SupersedeDuringActivationDiscovery,
        SupersedeDuringMutationRefresh { transfer: bool, retry: bool },
    }

    #[cfg(unix)]
    async fn synthetic_specific_query(
        search_status: &'static str,
        search_body: &'static str,
        fallback: bool,
        turn_end: Option<SyntheticTurnEnd>,
    ) -> (serde_json::Value, Vec<String>, Vec<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = std::env::temp_dir().join(format!("sp_search_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mutation_refresh = match turn_end {
            Some(SyntheticTurnEnd::SupersedeDuringMutationRefresh { transfer, retry }) => {
                Some((transfer, retry))
            }
            _ => None,
        };
        let activation_lookup = matches!(
            turn_end,
            Some(SyntheticTurnEnd::SupersedeDuringActivationDiscovery)
        ) || mutation_refresh.is_some_and(|(transfer, _)| transfer);
        let short_token = mutation_refresh.is_some_and(|(_, retry)| !retry);
        let (ctl_path, _, log_file) = create_fake_ctl(&dir, !activation_lookup, !activation_lookup);
        if fallback {
            let script = std::fs::read_to_string(&ctl_path).unwrap();
            let script = script.replace("  play)\n", "  play)\n    exit 1\n");
            std::fs::write(&ctl_path, script).unwrap();
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let lifetime = if matches!(turn_end, Some(SyntheticTurnEnd::Expire)) {
            std::time::Duration::from_secs(1)
        } else {
            std::time::Duration::from_secs(10)
        };
        let auth = Arc::new(crate::interaction::TurnAuthorization::new(lifetime));
        let turn_id = auth.begin_explicit_turn();
        let server_auth = auth.clone();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            let long =
                r#"{"access_token":"synthetic-token","token_type":"Bearer","expires_in":3600}"#;
            let short =
                r#"{"access_token":"synthetic-token","token_type":"Bearer","expires_in":0}"#;
            let mut responses = vec![
                ("200 OK", if short_token { short } else { long }),
                (search_status, search_body),
            ];
            if fallback || activation_lookup {
                if short_token {
                    // Initial token is short; device lookup refreshes before its GET.
                    responses.push(("200 OK", short));
                }
                responses.push((
                    "200 OK",
                    r#"{"devices":[{"id":"synthetic-mini","name":"GPT Mini","is_active":true}]}"#,
                ));
                if let Some((_, retry)) = mutation_refresh {
                    if retry {
                        // First mutation is already submitted while current.
                        responses.push(("401 Unauthorized", "{}"));
                    }
                    // First-send refresh or 401 retry refresh is held until replacement.
                    responses.push(("200 OK", long));
                    responses.push(("204 No Content", ""));
                } else if !matches!(turn_end, Some(SyntheticTurnEnd::SupersedeAfterDeviceLookup)) {
                    responses.push(("204 No Content", ""));
                }
            }
            for (status, body) in responses {
                let (mut stream, _) = if (matches!(
                    turn_end,
                    Some(SyntheticTurnEnd::SupersedeDuringActivationDiscovery)
                ) && requests.len() == 3)
                    || (mutation_refresh.is_some() && requests.len() == 5)
                {
                    // Record an erroneous late transfer if sent, but do not
                    // force the corrected client to issue it.
                    match tokio::time::timeout(
                        std::time::Duration::from_millis(400),
                        listener.accept(),
                    )
                    .await
                    {
                        Ok(result) => result.unwrap(),
                        Err(_) => break,
                    }
                } else {
                    listener.accept().await.unwrap()
                };
                let mut request = Vec::new();
                let mut buf = [0; 2048];
                loop {
                    let n = stream.read(&mut buf).await.unwrap();
                    assert!(n > 0 && request.len() + n <= 8192);
                    request.extend_from_slice(&buf[..n]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let header = std::str::from_utf8(&request[..end]).unwrap();
                        let len = header
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if request.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                requests.push(String::from_utf8(request).unwrap());
                if requests.len() == 2 {
                    // The client has sent its actual search GET. Do not
                    // deliver the candidate until the old permit is gone.
                    match turn_end {
                        Some(SyntheticTurnEnd::Supersede) => {
                            assert!(server_auth.is_current(turn_id));
                            let newer = server_auth.begin_explicit_turn();
                            assert_ne!(newer, turn_id);
                            assert!(server_auth.is_current(newer));
                        }
                        Some(SyntheticTurnEnd::Expire) => {
                            assert!(server_auth.is_current(turn_id));
                            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                                while server_auth.is_current(turn_id) {
                                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                                }
                            })
                            .await
                            .unwrap();
                        }
                        None
                        | Some(SyntheticTurnEnd::SupersedeAfterDeviceLookup)
                        | Some(SyntheticTurnEnd::SupersedeDuringActivationDiscovery)
                        | Some(SyntheticTurnEnd::SupersedeDuringMutationRefresh { .. }) => {}
                    }
                }
                if requests.len() == 3
                    && matches!(
                        turn_end,
                        Some(
                            SyntheticTurnEnd::SupersedeAfterDeviceLookup
                                | SyntheticTurnEnd::SupersedeDuringActivationDiscovery
                        )
                    )
                {
                    assert!(server_auth.is_current(turn_id));
                    let newer = server_auth.begin_explicit_turn();
                    assert!(server_auth.is_current(newer));
                }
                if mutation_refresh.is_some() && requests.len() == 5 {
                    assert!(requests[4].starts_with("POST /token "));
                    assert!(server_auth.is_current(turn_id));
                    let newer = server_auth.begin_explicit_turn();
                    assert!(server_auth.is_current(newer));
                }
                let response = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                stream.write_all(response.as_bytes()).await.unwrap();
            }
            requests
        });
        let web_lock = Arc::new(RwLock::new(Some(SpotifyApiClient::with_custom_endpoints(
            "synthetic-client".into(),
            "synthetic-refresh".into(),
            format!("http://{addr}/token"),
            format!("http://{addr}"),
        ))));
        let soloist = SoloistClient::new(&ctl_path, "127.0.0.1:9090");
        let (reply_tx, _) = tokio::sync::oneshot::channel();
        let req = crate::gemini::ToolCallRequest {
            turn_id,
            call_id: "synthetic-query".into(),
            function_name: "spotify_play".into(),
            args: serde_json::json!({"query":"Fictional Tune in Azure"}),
            reply_tx,
        };
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            handle_spotify_tool_call(&soloist, &web_lock, &req, &auth),
        )
        .await
        .unwrap()
        .unwrap();
        let requests = tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        let calls = std::fs::read_to_string(&log_file)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();
        std::fs::remove_dir_all(&dir).unwrap();
        (out, calls, requests)
    }

    #[cfg(unix)]
    async fn assert_late_named_query_not_played(turn_end: SyntheticTurnEnd) {
        let body = r#"{"tracks":{"items":[{"name":"Fictional Tune in Azure","uri":"spotify:track:synthetic-azure","artists":[{"name":"Fictional Artist"}]}]},"playlists":{"items":[]}}"#;
        let (out, calls, requests) =
            synthetic_specific_query("200 OK", body, false, Some(turn_end)).await;
        assert_eq!(requests.len(), 2);
        assert!(requests[1].starts_with("GET /v1/search?"));
        assert!(calls.is_empty(), "stale turn accessed playback: {calls:?}");
        assert_eq!(out["status"], "error");
        assert_eq!(out["code"], "turn_cancelled");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_delayed_specific_music_search_superseded_never_plays() {
        assert_late_named_query_not_played(SyntheticTurnEnd::Supersede).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_delayed_specific_music_search_expired_never_plays() {
        assert_late_named_query_not_played(SyntheticTurnEnd::Expire).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_superseded_specific_music_device_lookup_never_issues_fallback() {
        let body = r#"{"tracks":{"items":[{"name":"Fictional Tune in Azure","uri":"spotify:track:synthetic-azure","artists":[{"name":"Fictional Artist"}]}]},"playlists":{"items":[]}}"#;
        let (out, calls, requests) = synthetic_specific_query(
            "200 OK",
            body,
            true,
            Some(SyntheticTurnEnd::SupersedeAfterDeviceLookup),
        )
        .await;
        assert_eq!(calls, ["now --json", "play spotify:track:synthetic-azure"]);
        assert_eq!(requests.len(), 3);
        assert!(requests[2].starts_with("GET /v1/me/player/devices"));
        assert_eq!(out["code"], "turn_cancelled");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_superseded_named_activation_discovery_never_transfers() {
        let body = r#"{"tracks":{"items":[{"name":"Fictional Tune in Azure","uri":"spotify:track:synthetic-azure","artists":[{"name":"Fictional Artist"}]}]},"playlists":{"items":[]}}"#;
        let (out, calls, requests) = synthetic_specific_query(
            "200 OK",
            body,
            false,
            Some(SyntheticTurnEnd::SupersedeDuringActivationDiscovery),
        )
        .await;
        assert!(requests[2].starts_with("GET /v1/me/player/devices"));
        assert!(
            calls.iter().any(|call| call == "activate"),
            "activation attempted before invalidation"
        );
        assert!(!calls.iter().any(|call| call.starts_with("play ")));
        assert_eq!(out["code"], "turn_cancelled");
        assert_eq!(
            requests.len(),
            3,
            "stale activation issued another request: {:?}",
            requests
                .iter()
                .map(|r| r.lines().next().unwrap_or(""))
                .collect::<Vec<_>>()
        );
    }

    #[cfg(unix)]
    async fn assert_superseded_mutation_refresh(transfer: bool, retry: bool) {
        let body = r#"{"tracks":{"items":[{"name":"Fictional Tune in Azure","uri":"spotify:track:synthetic-azure","artists":[{"name":"Fictional Artist"}]}]},"playlists":{"items":[]}}"#;
        let (out, _, requests) = synthetic_specific_query(
            "200 OK",
            body,
            !transfer,
            Some(SyntheticTurnEnd::SupersedeDuringMutationRefresh { transfer, retry }),
        )
        .await;
        let mutations: Vec<_> = requests.iter().filter(|r| r.starts_with("PUT ")).collect();
        if retry {
            assert!(
                !mutations.is_empty(),
                "fixture never submitted first mutation"
            );
            let expected = if transfer {
                "PUT /v1/me/player "
            } else {
                "PUT /v1/me/player/play?device_id=synthetic-mini "
            };
            assert!(mutations[0].starts_with(expected));
        }
        assert_eq!(out["code"], "turn_cancelled");
        assert_eq!(
            mutations.len(),
            usize::from(retry),
            "stale named mutation issued after refresh: {:?}",
            requests
                .iter()
                .map(|r| r.lines().next().unwrap_or(""))
                .collect::<Vec<_>>()
        );
        assert_eq!(requests.len(), 5);
        assert!(requests[4].starts_with("POST /token "));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_stale_play_first_refresh_never_sends_mutation() {
        assert_superseded_mutation_refresh(false, false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_stale_play_retry_refresh_never_sends_mutation() {
        assert_superseded_mutation_refresh(false, true).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_stale_transfer_first_refresh_never_sends_mutation() {
        assert_superseded_mutation_refresh(true, false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_stale_transfer_retry_refresh_never_sends_mutation() {
        assert_superseded_mutation_refresh(true, true).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_specific_music_empty_and_failed_search_leave_playback_untouched() {
        for (status, body, code) in [
            (
                "200 OK",
                r#"{"tracks":{"items":[]},"playlists":{"items":[]}}"#,
                "search_no_match",
            ),
            ("503 Service Unavailable", "{}", "search_unavailable"),
        ] {
            let (out, calls, requests) = synthetic_specific_query(status, body, false, None).await;
            assert_eq!(out["status"], "error");
            assert_eq!(out["code"], code);
            assert!(calls.is_empty());
            assert_eq!(requests.len(), 2);
            assert!(requests[1].starts_with("GET /v1/search?"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_specific_music_selected_uri_survives_local_playback_fallback() {
        for (body, uri, expected_body) in [
            (
                r#"{"tracks":{"items":[{"name":"Fictional Tune in Azure","uri":"spotify:track:synthetic-azure","artists":[{"name":"Fictional Artist"}]}]},"playlists":{"items":[]}}"#,
                "spotify:track:synthetic-azure",
                serde_json::json!({"uris":["spotify:track:synthetic-azure"]}),
            ),
            (
                r#"{"tracks":{"items":[]},"playlists":{"items":[{"name":"Fictional Azure Collection","uri":"spotify:playlist:synthetic-azure"}]}}"#,
                "spotify:playlist:synthetic-azure",
                serde_json::json!({"context_uri":"spotify:playlist:synthetic-azure"}),
            ),
        ] {
            for fallback in [false, true] {
                let (out, calls, requests) =
                    synthetic_specific_query("200 OK", body, fallback, None).await;
                assert_eq!(out["status"], "ok");
                assert_eq!(calls, ["now --json".to_string(), format!("play {uri}")]);
                assert!(requests[1].starts_with("GET /v1/search?"));
                if fallback {
                    assert_eq!(requests.len(), 4);
                    assert!(requests[2].starts_with("GET /v1/me/player/devices"));
                    assert!(
                        requests[3].starts_with("PUT /v1/me/player/play?device_id=synthetic-mini ")
                    );
                    let json: serde_json::Value =
                        serde_json::from_str(requests[3].split_once("\r\n\r\n").unwrap().1)
                            .unwrap();
                    assert_eq!(json, expected_body);
                } else {
                    assert_eq!(requests.len(), 2);
                }
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_spotify_pause_does_not_claim_inactive_device() {
        let dir = std::env::temp_dir().join(format!("sp_pause_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (ctl_path, _state_file, log_file) = create_fake_ctl(&dir, false, true);

        let soloist = SoloistClient::new(&ctl_path, "127.0.0.1:9090");
        let web_lock = Arc::new(RwLock::new(None::<SpotifyApiClient>));
        let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel();
        let req = crate::gemini::ToolCallRequest {
            turn_id: 2,
            call_id: "2".into(),
            function_name: "spotify_pause".into(),
            args: serde_json::json!({}),
            reply_tx,
        };

        let out =
            handle_spotify_tool_call(&soloist, &web_lock, &req, &synthetic_authorization(&req))
                .await
                .expect("spotify_pause response");
        assert_eq!(out["status"], "ok");

        let calls: Vec<String> = std::fs::read_to_string(&log_file)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(calls, vec!["pause"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_ensure_local_device_active_uses_web_api_transfer_fallback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = std::env::temp_dir().join(format!("sp_transfer_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // soloist-ctl activate cannot flip is_active on its own in this scenario
        let (ctl_path, state_file, log_file) = create_fake_ctl(&dir, false, false);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state_clone = state_file.clone();

        let server = tokio::spawn(async move {
            // 1. Token refresh (initial client has no cached access_token)
            {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await.unwrap();
                let body = serde_json::to_vec(&serde_json::json!({
                    "access_token": "mock-token",
                    "token_type": "Bearer",
                    "expires_in": 3600
                }))
                .unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
                stream.write_all(&body).await.unwrap();
            }
            // 2. GET /v1/me/player/devices -> MacBook is active, GPT Mini is inactive
            {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).await.unwrap();
                assert!(String::from_utf8_lossy(&buf[..n]).starts_with("GET /v1/me/player/devices"));
                let body = serde_json::to_vec(&serde_json::json!({
                    "devices": [
                        { "id": "macbook-id", "name": "MacBook Pro", "is_active": true, "volume_percent": 70 },
                        { "id": "mini-id", "name": "GPT Mini", "is_active": false, "volume_percent": 42 }
                    ]
                }))
                .unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
                stream.write_all(&body).await.unwrap();
            }
            // 3. PUT /v1/me/player transfers to mini-id and flips state to active
            {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.starts_with("PUT /v1/me/player "));
                let parsed: serde_json::Value =
                    serde_json::from_str(req.split("\r\n\r\n").nth(1).unwrap_or("")).unwrap();
                assert_eq!(parsed["device_ids"], serde_json::json!(["mini-id"]));
                std::fs::write(&state_clone, "paused true").unwrap();
                stream
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
            }
        });

        let api_client = SpotifyApiClient::with_custom_endpoints(
            "cid".into(),
            "rt".into(),
            format!("http://{addr}/token"),
            format!("http://{addr}"),
        );
        let web_lock = Arc::new(RwLock::new(Some(api_client)));
        let soloist = SoloistClient::new(&ctl_path, "127.0.0.1:9090");

        let res =
            handle_web_playback_action(Some(&soloist), &web_lock, WebSpotifyAction::Play).await;
        assert_eq!(res.status, "ok");
        assert!(res.is_active);
        assert!(res.is_playing);

        let calls = std::fs::read_to_string(&log_file).unwrap();
        assert!(calls.contains("activate"));
        assert!(calls.contains("play"));

        let _ = server.await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}

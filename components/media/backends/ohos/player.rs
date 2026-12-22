/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Adapter between the `ohos-media` crate's player API and servo-media's
//! `Player` trait. All OpenHarmony-specific logic (AVPlayer state machine,
//! data source, decoded frame access and conversion) lives in the
//! `ohos-media` crate; this module only maps events and uploads converted
//! frames to the renderer.

use std::cell::Cell;
use std::ops::Range;
use std::sync::{Arc, Mutex, mpsc};

use log::{debug, error, warn};
use malloc_size_of_derive::MallocSizeOf;
use ohos_media::{
    AvPlayer, FrameData, InfoEvent, PixelFormat, PlaybackError, PlayerState as OhosPlayerState,
    Source,
};
use servo_base::generic_channel::{GenericCallback, GenericReceiver, channel};
use servo_media::{BackendMsg, ClientContextId, MediaInstance, MediaInstanceError};
use servo_media_player::metadata::Metadata;
use servo_media_player::video::{self, Buffer, VideoFrame, VideoFrameData};
use servo_media_player::{PlaybackState, Player, PlayerError, PlayerEvent, SeekLock, SeekLockMsg};

use crate::staging::StagingSource;

/// Bridges the gap between the crate's player state and the playback state
/// exposed to the media element.
#[derive(MallocSizeOf)]
pub struct StateManager {
    #[ignore_malloc_size_of = "External type"]
    pub internal_state: OhosPlayerState,
    pub player_state: PlayerState,
}

#[derive(MallocSizeOf)]
pub struct PlayerState {
    pub paused: bool,
}

impl StateManager {
    pub fn new() -> Self {
        StateManager {
            internal_state: OhosPlayerState::Idle,
            player_state: PlayerState { paused: true },
        }
    }
}

#[derive(MallocSizeOf)]
pub struct OhosAvPlayer {
    id: usize,
    context_id: ClientContextId,
    #[ignore_malloc_size_of = "External type"]
    player: Option<AvPlayer>,
    #[conditional_malloc_size_of]
    event_sender: Arc<Mutex<GenericCallback<servo_media::player::PlayerEvent>>>,
    #[conditional_malloc_size_of]
    backend_chan: Arc<Mutex<mpsc::Sender<BackendMsg>>>,
    #[ignore_malloc_size_of = "Metadata does not implement copy which is needed for conditional"]
    last_metadata: Arc<Mutex<Cell<Metadata>>>,
    #[conditional_malloc_size_of]
    state_manager: Arc<Mutex<StateManager>>,
    #[ignore_malloc_size_of = "External type"]
    staging: Arc<StagingSource>,
    // Whether the custom source has been attached. Done once, at the first
    // `set_input_size` (when the total size is known). The player lives behind
    // an external mutex, so a plain `Cell` needs no inner lock.
    source_attached: Cell<bool>,
}

impl OhosAvPlayer {
    pub fn new(
        id: usize,
        context_id: ClientContextId,
        sender: GenericCallback<servo_media::player::PlayerEvent>,
        video_renderer: Option<
            std::sync::Arc<std::sync::Mutex<dyn servo_media::player::video::VideoFrameRenderer>>,
        >,
        backend_chan: Arc<Mutex<mpsc::Sender<BackendMsg>>>,
    ) -> OhosAvPlayer {
        let event_sender = Arc::new(Mutex::new(sender));
        let last_metadata = Arc::new(Mutex::new(Cell::new(Metadata {
            duration: None,
            width: 0,
            height: 0,
            format: String::new(),
            is_seekable: false,
            is_live: false,
            video_tracks: vec![],
            audio_tracks: vec![],
            title: None,
        })));
        let state_manager = Arc::new(Mutex::new(StateManager::new()));

        let builder = AvPlayer::builder()
            .on_info(info_callback(
                event_sender.clone(),
                last_metadata.clone(),
                state_manager.clone(),
            ))
            .on_error(error_callback(event_sender.clone()));

        // Video output is a construction-time choice in the crate's
        // type-state builder: CPU readback here. The GL texture mode will be
        // an alternative branch, selected by pref + GL context availability.
        // Both arms consume the builder; the mode is locked in at `build`.
        let player = if let Some(renderer) = video_renderer {
            builder
                .video_cpu(
                    PixelFormat::Bgra,
                    frame_callback(renderer, event_sender.clone()),
                )
                .build()
        } else {
            builder.build()
        };
        let player = match player {
            Ok(player) => Some(player),
            Err(err) => {
                error!("Failed to create OHOS AVPlayer: {}", err);
                let _ = event_sender
                    .lock()
                    .unwrap()
                    .send(PlayerEvent::Error(err.to_string()));
                None
            },
        };

        let staging = Arc::new(StagingSource::new());

        OhosAvPlayer {
            id,
            context_id,
            player,
            event_sender,
            backend_chan,
            last_metadata,
            state_manager,
            staging,
            source_attached: Cell::new(false),
        }
    }

    fn setup_data_source(&self, size: u64) {
        let Some(player) = &self.player else {
            return;
        };
        let sender = self.event_sender.clone();
        let seek_channel = Arc::new(Mutex::new(SeekChannel::new()));
        let seekdata_send_closure = move |pos: u64| {
            let _ = sender.lock().unwrap().send(PlayerEvent::SeekData(
                pos,
                seek_channel.lock().unwrap().sender(),
            ));
            let (_ret, ack_channel) = seek_channel.lock().unwrap().wait();
            let _ = ack_channel.send(());
            debug!("Seek Initiated! :{}", pos);
            let _ = sender.lock().unwrap().send(PlayerEvent::NeedData);
        };

        if let Err(err) = player.set_source(Source::Custom {
            src: self.staging.clone(),
            size,
            on_need_data: Some(Box::new(seekdata_send_closure)),
        }) {
            warn!("set_source failed: {}", err);
        }
        // To kickstart the first need data event.
        let _ = self
            .event_sender
            .lock()
            .unwrap()
            .send(PlayerEvent::NeedData);
    }
}

struct SeekChannel {
    sender: SeekLock,
    recv: GenericReceiver<SeekLockMsg>,
}

impl SeekChannel {
    fn new() -> Self {
        let (sender, recv) = channel::<SeekLockMsg>().expect("Couldn't create IPC channel");
        Self {
            sender: SeekLock {
                lock_channel: sender,
            },
            recv,
        }
    }
    fn sender(&self) -> SeekLock {
        self.sender.clone()
    }
    fn wait(&self) -> SeekLockMsg {
        self.recv.recv().unwrap()
    }
}

impl Drop for OhosAvPlayer {
    fn drop(&mut self) {
        debug!("Ohos Dropping");
        let (sender, _) = std::sync::mpsc::channel::<()>();
        let _ = self
            .backend_chan
            .lock()
            .unwrap()
            .send(BackendMsg::Shutdown {
                context: self.context_id,
                id: self.id,
                tx_ack: sender,
            });
    }
}

impl MediaInstance for OhosAvPlayer {
    fn get_id(&self) -> usize {
        self.id
    }

    fn mute(&self, val: bool) -> Result<(), MediaInstanceError> {
        self.set_mute(val).map_err(|_| MediaInstanceError)
    }

    fn suspend(&self) -> Result<(), MediaInstanceError> {
        self.pause().map_err(|_| MediaInstanceError)
    }

    fn resume(&self) -> Result<(), MediaInstanceError> {
        self.play().map_err(|_| MediaInstanceError)
    }
}

impl Player for OhosAvPlayer {
    fn play(&self) -> Result<(), PlayerError> {
        debug!("Start playing ohos player");
        self.state_manager.lock().unwrap().player_state.paused = false;
        if let Some(player) = &self.player
            && let Err(err) = player.play()
        {
            warn!("play failed: {}", err);
        }
        Ok(())
    }

    fn pause(&self) -> Result<(), PlayerError> {
        self.state_manager.lock().unwrap().player_state.paused = true;
        if let Some(player) = &self.player
            && let Err(err) = player.pause()
        {
            warn!("pause failed: {}", err);
        }
        Ok(())
    }

    fn stop(&self) -> Result<(), PlayerError> {
        if let Some(player) = &self.player
            && let Err(err) = player.stop()
        {
            warn!("stop failed: {}", err);
        }
        Ok(())
    }

    fn seek(&self, time: f64) -> Result<(), PlayerError> {
        debug!("Seeking to {} seconds", time);
        let Some(player) = &self.player else {
            return Ok(());
        };
        if let Err(err) = player.seek((time * 1000.0) as i32) {
            warn!("seek failed: {}", err);
        }
        let state_manager_lock = self.state_manager.lock().unwrap();
        if !state_manager_lock.player_state.paused
            && state_manager_lock.internal_state == OhosPlayerState::Completed
            && let Err(err) = player.play()
        {
            warn!("play after seek failed: {}", err);
        }
        Ok(())
    }

    fn seekable(&self) -> Vec<std::ops::Range<f64>> {
        if let Some(duration) = self.last_metadata.lock().unwrap().get_mut().duration {
            return vec![Range {
                start: 0.0,
                end: duration.as_secs_f64(),
            }];
        }
        self.buffered()
    }

    fn set_mute(&self, val: bool) -> Result<(), PlayerError> {
        if let Some(player) = &self.player
            && let Err(err) = player.set_mute(val)
        {
            warn!("set_mute failed: {}", err);
        }
        Ok(())
    }

    fn set_volume(&self, value: f64) -> Result<(), PlayerError> {
        if let Some(player) = &self.player
            && let Err(err) = player.set_volume(value)
        {
            warn!("set_volume failed: {}", err);
        }
        Ok(())
    }

    fn set_input_size(&self, size: u64) -> Result<(), PlayerError> {
        debug!("SetInputSize: {}", size);
        // The total size is known once the (re)fetch for a seek position has
        // been scheduled; let the staging window resume reads and pushes.
        self.staging.notify_seek_done();
        // Attach the custom source the first time the size becomes known; the
        // native `SetDataSource` requires the size up front. Later calls (seek
        // re-fetches) only need the staging window resumed above.
        if !self.source_attached.get() {
            self.source_attached.set(true);
            self.setup_data_source(size);
        }
        Ok(())
    }

    fn set_seekable(&self, seekable: bool) -> Result<(), PlayerError> {
        debug!("SetSeekable: {}", seekable);
        Ok(())
    }

    fn set_download_buffering_enabled(&self, enabled: bool) -> Result<(), PlayerError> {
        debug!("SetDownloadBufferingEnabled: {}", enabled);
        Ok(())
    }

    fn set_playback_rate(&self, playback_rate: f64) -> Result<(), PlayerError> {
        if let Some(player) = &self.player
            && let Err(err) = player.set_playback_rate(playback_rate)
        {
            warn!("set_playback_rate failed: {}", err);
        }
        Ok(())
    }

    fn push_data(&self, data: Vec<u8>) -> Result<(), PlayerError> {
        // The staging window is full: tell the network stack to stop pushing
        // until the player drains it and requests more.
        if !self.staging.push(data) {
            let _ = self
                .event_sender
                .lock()
                .unwrap()
                .send(PlayerEvent::EnoughData);
        }
        Ok(())
    }

    fn end_of_stream(&self) -> Result<(), PlayerError> {
        debug!("Player: Current Request End of Stream reached!");
        self.staging.end_of_stream();
        Ok(())
    }

    fn buffered(&self) -> Vec<std::ops::Range<f64>> {
        vec![]
    }

    fn set_stream(
        &self,
        _stream: &servo_media::streams::MediaStreamId,
        _only_stream: bool,
    ) -> Result<(), PlayerError> {
        Ok(())
    }

    fn render_use_gl(&self) -> bool {
        warn!("Render use gl not supported!");
        false
    }

    fn set_audio_track(&self, _stream_index: i32, _enabled: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_video_track(&self, _stream_index: i32, _enabled: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn can_resume(&self) -> bool {
        warn!("OhosAvPlayer: can_resume not fully supported");
        true
    }

    fn paused(&self) -> bool {
        self.state_manager.lock().unwrap().player_state.paused
    }

    fn muted(&self) -> bool {
        self.player.as_ref().is_some_and(|p| p.muted())
    }

    fn volume(&self) -> f64 {
        self.player.as_ref().map_or(1.0, |p| p.volume())
    }

    fn playback_rate(&self) -> f64 {
        self.player.as_ref().map_or(1.0, |p| p.playback_rate())
    }
}

/// Maps the crate's info events to servo-media player events.
///
/// Note: this closure intentionally captures no reference to the player
/// itself — the crate owns the callback, so capturing a strong reference
/// here would form a cycle keeping the player alive forever.
fn info_callback(
    sender: Arc<Mutex<GenericCallback<PlayerEvent>>>,
    metadata: Arc<Mutex<Cell<Metadata>>>,
    state_manager: Arc<Mutex<StateManager>>,
) -> impl Fn(InfoEvent) + Send + Sync + 'static {
    move |event| match event {
        InfoEvent::StateChanged { state, reason } => {
            debug!(
                "AV Player State Change: {:?}, state change reason: {:?}",
                state, reason
            );
            state_manager.lock().unwrap().internal_state = state;
            let playback_state = match state {
                OhosPlayerState::Prepared | OhosPlayerState::Paused => Some(PlaybackState::Paused),
                OhosPlayerState::Playing => Some(PlaybackState::Playing),
                OhosPlayerState::Stopped => Some(PlaybackState::Stopped),
                _ => None,
            };
            if let Some(playback_state) = playback_state {
                let _ = sender
                    .lock()
                    .unwrap()
                    .send(PlayerEvent::StateChanged(playback_state));
            }
            match state {
                OhosPlayerState::Completed => {
                    let _ = sender.lock().unwrap().send(PlayerEvent::EndOfStream);
                },
                OhosPlayerState::Error => {
                    // Terminal player error (e.g. unsupported codec). The
                    // dedicated error callback usually reports the detailed
                    // message first; this fallback makes sure the client
                    // always learns about the failure.
                    let _ = sender.lock().unwrap().send(PlayerEvent::Error(
                        "AVPlayer entered error state".to_owned(),
                    ));
                },
                _ => {},
            }
        },
        InfoEvent::ResolutionChanged { width, height } => {
            // TODO: only report metadata once during initialization.
            let mut last_metadata = metadata.lock().unwrap();
            last_metadata.get_mut().height = height as u32;
            last_metadata.get_mut().width = width as u32;
            let metadata_clone = last_metadata.get_mut().clone();
            let _ = sender
                .lock()
                .unwrap()
                .send(PlayerEvent::MetadataUpdated(metadata_clone));
            debug!("Resolution get: width: {}, height: {}", width, height);
        },
        InfoEvent::DurationUpdated { duration } => {
            let mut last_metadata = metadata.lock().unwrap();
            last_metadata.get_mut().duration = Some(duration);
            let metadata_clone = last_metadata.get_mut().clone();
            let _ = sender
                .lock()
                .unwrap()
                .send(PlayerEvent::MetadataUpdated(metadata_clone));
            debug!("DURATION UPDATE: {:?}", duration);
        },
        InfoEvent::LiveStreamDetected(is_live) => {
            let mut last_metadata = metadata.lock().unwrap();
            let last_metadata_mut = last_metadata.get_mut();
            last_metadata_mut.is_live = is_live;
            last_metadata_mut.is_seekable = !is_live;
            debug!(
                "AVPlayer is live stream: {}, which is not supported",
                is_live
            );
        },
        InfoEvent::PositionUpdated { position } => {
            let _ = sender
                .lock()
                .unwrap()
                .send(PlayerEvent::PositionChanged(position.as_secs_f64()));
        },
        InfoEvent::SeekDone { position } => {
            let _ = sender
                .lock()
                .unwrap()
                .send(PlayerEvent::SeekDone(position.as_secs_f64()));
        },
        InfoEvent::BufferingUpdate { kind, value } => {
            debug!("Buffering update: {:?}, value: {}", kind, value);
        },
        InfoEvent::VolumeChanged(volume) => {
            debug!("Player Volume Change: {}", volume);
        },
    }
}

fn error_callback(
    sender: Arc<Mutex<GenericCallback<PlayerEvent>>>,
) -> impl Fn(PlaybackError) + Send + Sync + 'static {
    move |err| {
        error!("{}", err);
        let _ = sender
            .lock()
            .unwrap()
            .send(PlayerEvent::Error(err.to_string()));
    }
}

/// The crate's owned-frame callback: the crate converts each decoded frame
/// to BGRA on its internal worker thread (checking the native pixel format
/// per frame) and delivers plain owned memory with the native buffer already
/// released; this callback uploads it to the media element's frame renderer.
fn frame_callback(
    video_render: Arc<Mutex<dyn video::VideoFrameRenderer>>,
    event_sender: Arc<Mutex<GenericCallback<PlayerEvent>>>,
) -> impl FnMut(FrameData) + Send + Sync + 'static {
    move |frame| {
        let Some(video_frame) = VideoFrame::new(
            frame.width as i32,
            frame.height as i32,
            Arc::new(OhosBuffer {
                data: Arc::new(frame.data),
            }),
        ) else {
            error!("Failed to create VideoFrame");
            return;
        };
        video_render
            .lock()
            .expect("Failed to acquire video renderer lock")
            .render(video_frame);
        if let Err(err) = event_sender
            .lock()
            .unwrap()
            .send(PlayerEvent::VideoFrameUpdated)
        {
            warn!("Send PlayerEvent::VideoFrameUpdated Error: {}", err);
        }
    }
}

#[derive(MallocSizeOf)]
struct OhosBuffer {
    #[conditional_malloc_size_of]
    data: Arc<Vec<u8>>,
}

impl Buffer for OhosBuffer {
    fn to_vec(&self) -> Option<video::VideoFrameData> {
        // The crate already delivered owned, packed BGRA — share it instead
        // of copying it again.
        Some(VideoFrameData::Raw(self.data.clone()))
    }
}

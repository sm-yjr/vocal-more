// SPDX-License-Identifier: GPL-3.0-only
use super::{class, ffi, ns};
use crate::bridge::CommandSink;
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use objc2::{AnyThread, DefinedClass, define_class, msg_send, rc::Retained, runtime::AnyObject};
use objc2_foundation::{
    NSData, NSError, NSKeyValueObservingOptions, NSNotification, NSNotificationCenter, NSObject,
    NSString,
};
use serde_json::json;
use std::{
    path::Path,
    ptr,
    sync::{Arc, Mutex},
};

const RECORDING_PLAYBACK_FAILED: &str = "录音解码或播放失败";
const AV_PLAYER_ITEM_STATUS_FAILED: isize = 2;

#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {
    static AVPlayerItemFailedToPlayToEndTimeErrorKey: &'static NSString;
}

#[derive(Clone, Default)]
struct Completion {
    state: Arc<Mutex<Option<Result<(), String>>>>,
    wake: Option<async_channel::Sender<()>>,
}

impl Completion {
    fn signal_ok(&self) {
        self.signal(Ok(()));
    }

    fn signal_err(&self, message: String) {
        self.signal(Err(message));
    }

    fn signal(&self, result: Result<(), String>) {
        {
            let mut state = self.state.lock().unwrap();
            if state.is_none() || (matches!(*state, Some(Ok(()))) && result.is_err()) {
                *state = Some(result);
            }
        }
        self.wake();
    }

    fn take_result(&self) -> Option<Result<(), String>> {
        self.state.lock().unwrap().take()
    }

    fn wake(&self) {
        if let Some(wake) = &self.wake {
            let _ = wake.try_send(());
        }
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = Completion]
    struct PreviewDelegate;

    impl PreviewDelegate {
        #[unsafe(method(audioPlayerDidFinishPlaying:successfully:))]
        fn finished(&self, _player: &AnyObject, success: bool) {
            if success {
                self.ivars().signal_ok();
            } else {
                self.ivars().signal_err("麦克风试听播放失败".into());
            }
        }
        #[unsafe(method(audioPlayerDecodeErrorDidOccur:error:))]
        fn decode_failed(&self, _player: &AnyObject, _error: Option<&AnyObject>) {
            self.ivars().signal_err("麦克风试听解码失败".into());
        }
    }
);

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = Completion]
    struct RecordingStatusObserver;

    impl RecordingStatusObserver {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn status_changed(
            &self,
            _key_path: Option<&NSString>,
            _item: Option<&AnyObject>,
            _change: Option<&AnyObject>,
            _context: ffi::MutRef,
        ) {
            // Status can fail before AVPlayer sends an end notification.
            // Wake the host so it reads the item and tears down on the main thread.
            self.ivars().wake();
        }
    }
);

struct Recording {
    player: Retained<AnyObject>,
    item: Retained<AnyObject>,
    observers: [Retained<AnyObject>; 2],
    status_observer: Retained<RecordingStatusObserver>,
    id: String,
    completion: Completion,
}

impl Recording {
    fn terminal_result(&self) -> Option<Result<(), String>> {
        let completion = self.completion.take_result();
        if matches!(completion, Some(Err(_))) {
            return completion;
        }
        let status: isize = unsafe { msg_send![&*self.item, status] };
        if status == AV_PLAYER_ITEM_STATUS_FAILED {
            let error: Option<Retained<NSError>> = unsafe { msg_send![&*self.item, error] };
            return Some(Err(recording_error(error.as_deref())));
        }
        completion
    }
}

fn recording_error(error: Option<&NSError>) -> String {
    error
        .map(|error| error.localizedDescription().to_string())
        .filter(|description| !description.trim().is_empty())
        .unwrap_or_else(|| RECORDING_PLAYBACK_FAILED.into())
}

struct Preview {
    player: Retained<AnyObject>,
    delegate: Retained<PreviewDelegate>,
}

struct DecodeJob {
    serial: u64,
    encoded: String,
}
struct Decoded {
    serial: u64,
    bytes: Result<Vec<u8>>,
}
struct PreviewDecoder {
    jobs: async_channel::Sender<DecodeJob>,
    results: async_channel::Receiver<Decoded>,
}

impl PreviewDecoder {
    fn start(wake: Option<async_channel::Sender<()>>) -> Result<Self> {
        let (jobs, pending) = async_channel::bounded::<DecodeJob>(1);
        let (decoded, results) = async_channel::bounded(1);
        std::thread::Builder::new()
            .name("vocal-more-preview-decode".into())
            .spawn(move || {
                while let Ok(job) = pending.recv_blocking() {
                    if pending.is_closed() {
                        break;
                    }
                    let bytes = STANDARD.decode(job.encoded).context("麦克风试听数据无效");
                    if decoded
                        .force_send(Decoded {
                            serial: job.serial,
                            bytes,
                        })
                        .is_err()
                    {
                        break;
                    }
                    if let Some(wake) = &wake {
                        let _ = wake.try_send(());
                    }
                }
            })
            .context("could not start the preview decoder")?;
        Ok(Self { jobs, results })
    }
}

impl Drop for PreviewDecoder {
    fn drop(&mut self) {
        self.jobs.close();
        self.results.close();
    }
}

pub struct Playback {
    commands: CommandSink,
    recording: Option<Recording>,
    preview: Option<Preview>,
    pending: Option<(u64, Option<u64>)>,
    serial: u64,
    decoder: Option<PreviewDecoder>,
    wake: Option<async_channel::Sender<()>>,
    closed: bool,
}

impl Playback {
    pub fn new(commands: CommandSink) -> Self {
        Self {
            commands,
            recording: None,
            preview: None,
            pending: None,
            serial: 0,
            decoder: None,
            wake: None,
            closed: false,
        }
    }

    pub fn set_wake(&mut self, wake: async_channel::Sender<()>) {
        self.wake = Some(wake);
    }

    fn completion(&self) -> Completion {
        Completion {
            state: Arc::default(),
            wake: self.wake.clone(),
        }
    }

    pub fn play(&mut self, id: &str, path: &Path) -> Result<()> {
        anyhow::ensure!(!self.closed, "播放器已关闭");
        self.stop(None);
        self.stop_preview();
        if !path.is_file() {
            bail!("录音文件不存在");
        }
        let path = path.to_str().context("录音路径不是 UTF-8")?;
        let url: Retained<AnyObject> =
            unsafe { msg_send![class(c"NSURL"), fileURLWithPath: &*ns(path)] };
        let player: Option<Retained<AnyObject>> =
            unsafe { msg_send![class(c"AVPlayer"), playerWithURL: &*url] };
        let player = player.context("无法打开录音播放器")?;
        let item: Option<Retained<AnyObject>> = unsafe { msg_send![&*player, currentItem] };
        let item = item.context("无法读取录音播放项目")?;
        let completion = self.completion();
        let ended = completion.clone();
        let ended_block = block2::RcBlock::new(move |_: *mut NSNotification| ended.signal_ok());
        let failed = completion.clone();
        let failed_block = block2::RcBlock::new(move |notification: *mut NSNotification| {
            let error = unsafe { notification.as_ref() }
                .and_then(NSNotification::userInfo)
                .and_then(|info| {
                    info.objectForKey(unsafe { &**AVPlayerItemFailedToPlayToEndTimeErrorKey })
                })
                .and_then(|error| error.downcast::<NSError>().ok());
            failed.signal_err(recording_error(error.as_deref()));
        });
        let center = NSNotificationCenter::defaultCenter();
        let observers = unsafe {
            [
                msg_send![&*center, addObserverForName: ffi::AVPlayerItemDidPlayToEndTimeNotification,
                    object: &*item, queue: ptr::null::<AnyObject>(), usingBlock: &*ended_block],
                msg_send![&*center, addObserverForName: ffi::AVPlayerItemFailedToPlayToEndTimeNotification,
                    object: &*item, queue: ptr::null::<AnyObject>(), usingBlock: &*failed_block],
            ]
        };
        let status_observer: Retained<RecordingStatusObserver> = unsafe {
            let allocated = RecordingStatusObserver::alloc().set_ivars(completion.clone());
            msg_send![super(allocated), init]
        };
        unsafe {
            let _: () = msg_send![&*item, addObserver: &*status_observer, forKeyPath: &*ns("status"),
                options: NSKeyValueObservingOptions::Initial, context: ptr::null_mut::<std::ffi::c_void>()];
        }
        self.recording = Some(Recording {
            player,
            item,
            id: id.into(),
            observers,
            status_observer,
            completion,
        });
        self.emit("recordingPlaybackStarted", json!({"id":id}));
        if let Some(recording) = &self.recording {
            let _: () = unsafe { msg_send![&*recording.player, play] };
        }
        Ok(())
    }

    pub fn stop(&mut self, id: Option<&str>) {
        if id.is_some_and(|id| {
            self.recording
                .as_ref()
                .is_none_or(|recording| recording.id != id)
        }) {
            return;
        }
        self.finish_recording(Ok(()));
    }

    fn finish_recording(&mut self, result: Result<(), String>) {
        if let Some(recording) = self.recording.take() {
            let center = NSNotificationCenter::defaultCenter();
            unsafe {
                for observer in &recording.observers {
                    center.removeObserver(observer);
                }
                let _: () = msg_send![&*recording.item, removeObserver: &*recording.status_observer,
                    forKeyPath: &*ns("status"), context: ptr::null_mut::<std::ffi::c_void>()];
                let _: () = msg_send![&*recording.player, pause];
                let _: () = msg_send![&*recording.player, replaceCurrentItemWithPlayerItem: ptr::null::<AnyObject>()];
            }
            match result {
                Ok(()) => self.emit("recordingPlaybackEnded", json!({"id": recording.id})),
                Err(message) => self.emit(
                    "recording_playback_error",
                    json!({"id": recording.id, "message": message}),
                ),
            }
        }
    }

    pub fn preview(&mut self, encoded: &str, generation: Option<u64>) -> Result<()> {
        anyhow::ensure!(!self.closed, "播放器已关闭");
        self.stop(None);
        let replaces_same_take = self.pending.is_some_and(|(_, old)| old == generation);
        if replaces_same_take {
            self.pending = None;
        }
        self.stop_preview();
        anyhow::ensure!(encoded.len() <= 4 * 1024 * 1024, "麦克风试听数据超过限制");
        if self.decoder.is_none() {
            self.decoder = Some(PreviewDecoder::start(self.wake.clone())?);
        }
        self.serial += 1;
        self.decoder
            .as_ref()
            .unwrap()
            .jobs
            .force_send(DecodeJob {
                serial: self.serial,
                encoded: encoded.to_owned(),
            })
            .map_err(|_| anyhow::anyhow!("麦克风试听解码器已关闭"))?;
        self.pending = Some((self.serial, generation));
        Ok(())
    }

    fn start_preview(&mut self, bytes: &[u8]) -> Result<()> {
        let data = NSData::with_bytes(bytes);
        let allocated: objc2::rc::Allocated<AnyObject> =
            unsafe { msg_send![class(c"AVAudioPlayer"), alloc] };
        let mut error: *mut AnyObject = ptr::null_mut();
        let player: Option<Retained<AnyObject>> =
            unsafe { msg_send![allocated, initWithData: &*data, error: &mut error] };
        let player = player.context("无法播放麦克风试听")?;
        let delegate: Retained<PreviewDelegate> = unsafe {
            let allocated = PreviewDelegate::alloc().set_ivars(self.completion());
            msg_send![super(allocated), init]
        };
        unsafe {
            let _: () = msg_send![&*player, setDelegate: &*delegate];
            let ok: bool = msg_send![&*player, play];
            if !ok {
                let _: () = msg_send![&*player, setDelegate: ptr::null::<AnyObject>()];
                bail!("无法启动麦克风试听");
            }
        }
        self.preview = Some(Preview { player, delegate });
        Ok(())
    }

    pub fn stop_preview(&mut self) {
        self.finish_preview(Ok(()));
    }

    fn finish_preview(&mut self, result: Result<(), String>) {
        if let Some(preview) = self.preview.take() {
            unsafe {
                let _: () = msg_send![&*preview.player, setDelegate: ptr::null::<AnyObject>()];
                let _: () = msg_send![&*preview.player, stop];
            }
        }
        if let Some((_, generation)) = self.pending.take() {
            match result {
                Ok(()) => self.emit("micTestPlaybackEnded", json!({"generation":generation})),
                Err(message) => self.emit(
                    "mic_test_playback_error",
                    json!({"generation":generation,"message":message}),
                ),
            }
        }
    }

    // Native completion, status changes, and decoded input wake the host.
    pub fn tick(&mut self) {
        if let Some(result) = self.recording.as_ref().and_then(Recording::terminal_result) {
            self.finish_recording(result);
        }
        if let Some(result) = self
            .preview
            .as_ref()
            .and_then(|preview| preview.delegate.ivars().take_result())
        {
            self.finish_preview(result);
        }
        if let Some(decoded) = self
            .decoder
            .as_ref()
            .and_then(|decoder| decoder.results.try_recv().ok())
            && self
                .pending
                .is_some_and(|(serial, _)| serial == decoded.serial)
            && let Err(error) = decoded.bytes.and_then(|bytes| self.start_preview(&bytes))
        {
            self.finish_preview(Err(error.to_string()));
        }
    }

    fn emit(&self, method: &str, params: serde_json::Value) {
        self.commands
            .request("platform_event", json!({"method":method,"params":params}));
    }

    pub fn close(&mut self) {
        self.closed = true;
        self.decoder = None;
        self.stop(None);
        self.stop_preview();
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avplayer_failure_notification_reports_native_error() -> Result<()> {
        use crate::bridge::{BackendDriver, UiEvent};
        use objc2::rc::autoreleasepool;
        use objc2_foundation::NSDictionary;
        use vocal_more_backend::application::Options;

        let data = tempfile::tempdir()?;
        let path = data.path().join("input.wav");
        std::fs::write(&path, b"test audio")?;
        let (_driver, commands, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        let (wake, wakes) = async_channel::bounded(1);
        let mut playback = Playback::new(commands);
        playback.set_wake(wake);
        let message = autoreleasepool(|_| -> Result<_> {
            playback.play("input", &path)?;
            wakes.try_recv()?; // Initial KVO notification.
            let item = &playback.recording.as_ref().unwrap().item;
            let error =
                unsafe { NSError::errorWithDomain_code_userInfo(&ns("Playback test"), 1, None) };
            let message = error.localizedDescription().to_string();
            let info = NSDictionary::from_slices(
                &[unsafe { AVPlayerItemFailedToPlayToEndTimeErrorKey }],
                &[&*error],
            );
            let center = NSNotificationCenter::defaultCenter();
            unsafe {
                let _: () = msg_send![&*center,
                    postNotificationName: ffi::AVPlayerItemFailedToPlayToEndTimeNotification,
                    object: &**item,
                    userInfo: &*info];
            }
            wakes.try_recv()?;
            playback.tick();
            Ok(message)
        })?;
        assert!(playback.recording.is_none());
        let events = std::iter::from_fn(|| ui.events.try_recv().ok())
            .filter_map(|event| match event {
                UiEvent::Request(request) if request.method == "platform_event" => {
                    Some(request.params)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            events,
            [
                json!({"method":"recordingPlaybackStarted","params":{"id":"input"}}),
                json!({"method":"recording_playback_error","params":{"id":"input","message":message}}),
            ]
        );
        Ok(())
    }

    #[test]
    fn completion_wakes_the_host_and_returns_success_once() {
        let (wake, wakes) = async_channel::bounded(1);
        let completion = Completion {
            wake: Some(wake),
            ..Completion::default()
        };
        assert_eq!(completion.take_result(), None);
        completion.clone().signal_ok();
        assert_eq!(wakes.try_recv(), Ok(()));
        assert_eq!(completion.take_result(), Some(Ok(())));
        assert_eq!(completion.take_result(), None);
    }

    #[test]
    fn completion_preserves_reported_errors() {
        let completion = Completion::default();
        completion.signal_ok();
        completion.clone().signal_err("decode failed".into());
        completion.signal_ok();
        completion.signal_err("playback failed".into());
        assert_eq!(completion.take_result(), Some(Err("decode failed".into())));
        assert_eq!(completion.take_result(), None);
    }
}

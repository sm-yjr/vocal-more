// SPDX-License-Identifier: GPL-3.0-only
use super::{class, ffi, ns};
use crate::bridge::CommandSink;
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use objc2::{AnyThread, DefinedClass, define_class, msg_send, rc::Retained, runtime::AnyObject};
use objc2_foundation::{NSData, NSNotificationCenter, NSObject};
use serde_json::json;
use std::{
    path::Path,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone)]
struct Completion {
    ended: Arc<AtomicBool>,
    wake: Option<async_channel::Sender<()>>,
}

impl Completion {
    fn signal(&self) {
        self.ended.store(true, Ordering::Release);
        if let Some(wake) = &self.wake {
            let _ = wake.try_send(());
        }
    }
    fn ended(&self) -> bool {
        self.ended.load(Ordering::Acquire)
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = Completion]
    struct PreviewDelegate;

    impl PreviewDelegate {
        #[unsafe(method(audioPlayerDidFinishPlaying:successfully:))]
        fn finished(&self, _player: &AnyObject, _success: bool) {
            self.ivars().signal();
        }
        #[unsafe(method(audioPlayerDecodeErrorDidOccur:error:))]
        fn decode_failed(&self, _player: &AnyObject, _error: Option<&AnyObject>) {
            self.ivars().signal();
        }
    }
);

struct Recording {
    player: Retained<AnyObject>,
    observers: [Retained<AnyObject>; 2],
    id: String,
    completion: Completion,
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
            ended: Arc::default(),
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
        let signal = completion.clone();
        let block = block2::RcBlock::new(move |_: *mut AnyObject| signal.signal());
        let center = NSNotificationCenter::defaultCenter();
        let observers = unsafe {
            [
                ffi::AVPlayerItemDidPlayToEndTimeNotification,
                ffi::AVPlayerItemFailedToPlayToEndTimeNotification,
            ]
            .map(|name| {
                msg_send![&*center, addObserverForName: name, object: &*item,
                    queue: ptr::null::<AnyObject>(), usingBlock: &*block]
            })
        };
        self.recording = Some(Recording {
            player,
            id: id.into(),
            observers,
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
        if let Some(recording) = self.recording.take() {
            let center = NSNotificationCenter::defaultCenter();
            unsafe {
                for observer in &recording.observers {
                    center.removeObserver(observer);
                }
                let _: () = msg_send![&*recording.player, pause];
                let _: () = msg_send![&*recording.player, replaceCurrentItemWithPlayerItem: ptr::null::<AnyObject>()];
            }
            self.emit("recordingPlaybackEnded", json!({"id": recording.id}));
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
        if let Some(preview) = self.preview.take() {
            unsafe {
                let _: () = msg_send![&*preview.player, setDelegate: ptr::null::<AnyObject>()];
                let _: () = msg_send![&*preview.player, stop];
            }
        }
        if let Some((_, generation)) = self.pending.take() {
            self.emit("micTestPlaybackEnded", json!({"generation":generation}));
        }
    }

    // The host wakes for native completion or decoded input. No periodic
    // playback deadline is registered.
    pub fn tick(&mut self) {
        if self
            .recording
            .as_ref()
            .is_some_and(|recording| recording.completion.ended())
        {
            self.stop(None);
        }
        if self
            .preview
            .as_ref()
            .is_some_and(|preview| preview.delegate.ivars().ended())
        {
            self.stop_preview();
        }
        if let Some(decoded) = self
            .decoder
            .as_ref()
            .and_then(|decoder| decoder.results.try_recv().ok())
            && let Some((_, generation)) =
                self.pending.filter(|(serial, _)| *serial == decoded.serial)
            && let Err(error) = decoded.bytes.and_then(|bytes| self.start_preview(&bytes))
        {
            self.pending = None;
            self.emit(
                "mic_test_playback_error",
                json!({"generation":generation,"message":error.to_string()}),
            );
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

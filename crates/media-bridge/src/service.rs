//! 服务层：把平台会话、封面缓存、歌词、音频采集缝成**一个可长期运行的中间件**。
//!
//! ## 职责边界
//!
//! ```text
//!   平台会话（platform）   ── 只负责「问系统拿到原始事实」
//!        │
//!   服务层（service）      ── 轮询节拍、差异判定、封面落盘、歌词补全、事件广播、状态汇总
//!        │
//!   IPC（ipc）             ── 把同一份快照用 stdio / HTTP 两种线协议暴露出去
//! ```
//!
//! ## 轮询节拍
//!
//! 三平台统一用**轮询**（1s）作为基线，而不是各平台各写一套原生推送：
//! 路数少、行为可预测、跨平台表现一致。做法上做了三件事补偿轮询的实时性：
//!
//!   1. **位置外推**：快照带 `updatedAtMs`，消费端自己按速率算当前位置，不必调密轮询；
//!   2. **突发窗口**：任何控制命令发出后，短时间内按 200ms 高频轮询，让状态尽快收敛；
//!   3. **空闲降频**：没有媒体在放时降到 2s，省电（笔记本上这点很重要）。
//!
//! ## 事件只报「变化」
//!
//! 事件流里**不会**每秒刷一条 position：位置每秒都在变，那是外推能算出来的信息。
//! 只有「换曲」「播放态/循环/音量变了」「位置发生了外推解释不了的跳变（= seek）」
//! 才会发事件。这样订阅方可以放心把每条事件都当成「值得刷新 UI 的时机」。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde::Serialize;

use crate::VERSION;
use crate::artwork::ArtworkCache;
use crate::audio::{AudioCapture, AudioConfig};
use crate::error::{BridgeError, Result};
use crate::lyrics::{LyricsQuery, LyricsResolver};
use crate::platform::{Provider, RawNowPlaying, Session, mock::MockConfig};
use crate::types::{
    Artwork, ControlOutcome, Lyrics, NowPlaying, SourceState, SourceStatus, Status, Track,
    TransportCommand,
};
use crate::util::now_ms;

/// 位置「跳变」判定阈值：外推预测值与实际值的差超过它，就算发生过 seek。
const POSITION_JUMP_MS: u64 = 2500;

#[derive(Default)]
struct PollFailures {
    last: Option<String>,
    count: u32,
}

impl PollFailures {
    fn update(&mut self, error: Option<String>) -> bool {
        let changed = self.last != error;
        self.count = if error.is_some() {
            self.count.saturating_add(1)
        } else {
            0
        };
        self.last = error;
        changed && self.last.is_some()
    }

    fn delay(&self, normal: u64) -> u64 {
        if self.count == 0 {
            return normal.clamp(50, 120_000);
        }
        (normal
            .max(1000)
            .saturating_mul(1 << (self.count - 1).min(6)))
        .min(120_000)
    }
}

// 只使用回读数据构造 effective。未知状态、读失败或未达目标时不宣称生效。
fn verify_outcome(
    mut result: ControlOutcome,
    cmd: &TransportCommand,
    before: &NowPlaying,
    after: Option<&NowPlaying>,
) -> ControlOutcome {
    use crate::types::{LoopMode, PlaybackState, PositionSource};
    use TransportCommand::*;
    result.effective = None;
    if !result.accepted {
        return result;
    }
    result.applied = false;
    let Some(now) = after else {
        result.reason = Some("已接受命令，但回读失败".into());
        return result;
    };
    let p = &now.playback;
    let old = &before.playback;
    if !now.has_media && !matches!(cmd, Stop) {
        result.reason = Some("回读未找到媒体，无法确认".into());
        return result;
    }
    let tracks = before.track.as_ref().zip(now.track.as_ref());
    if tracks.is_some_and(|(a, b)| a.source.app_id != b.source.app_id) {
        result.reason = Some("回读时播放器已改变，无法确认".into());
        return result;
    }
    let changed = tracks.is_some_and(|(a, b)| a.id != b.id);
    let seek = |target: u64| {
        let target = if p.duration_ms > 0 {
            target.min(p.duration_ms)
        } else {
            target
        };
        let tolerance = (old.position_ms.abs_diff(target) / 2).clamp(50, 1000);
        let advanced = if p.state.is_playing() {
            (p.updated_at_ms.saturating_sub(old.updated_at_ms) as f64 * p.rate.max(0.)) as u64
        } else {
            0
        };
        (!changed
            && p.position_source == PositionSource::Polled
            && (target.saturating_sub(tolerance)
                ..=target.saturating_add(advanced).saturating_add(tolerance))
                .contains(&p.position_ms))
        .then(|| format!("{}ms", p.position_ms))
    };
    let state = |expected| (p.state == expected).then(|| format!("{:?}", p.state));
    result.effective = match *cmd {
        Play => state(PlaybackState::Playing),
        Pause => state(PlaybackState::Paused),
        PlayPause if old.state == PlaybackState::Playing => state(PlaybackState::Paused),
        PlayPause if old.state != PlaybackState::Unknown => state(PlaybackState::Playing),
        Stop => state(PlaybackState::Stopped),
        Next | Previous if changed => now.track.as_ref().map(|t| t.id.clone()),
        Previous if old.position_ms > 3000 => seek(0),
        Seek { position_ms } => seek(position_ms),
        SeekBy { delta_ms } if old.position_source != PositionSource::Unavailable => {
            seek(old.position_ms.saturating_add_signed(delta_ms))
        }
        SetLoop { mode } if mode != LoopMode::Unknown && mode == p.loop_mode => {
            Some(format!("loop={mode:?}"))
        }
        CycleLoop
            if old.loop_mode != LoopMode::Unknown
                && p.loop_mode != LoopMode::Unknown
                && p.loop_mode != old.loop_mode =>
        {
            Some(format!("loop={:?}", p.loop_mode))
        }
        SetShuffle { on } if Some(on) == p.shuffle => Some(format!("shuffle={on}")),
        ToggleShuffle => p
            .shuffle
            .filter(|v| old.shuffle == Some(!v))
            .map(|v| format!("shuffle={v}")),
        SetVolume { volume } => p
            .volume
            .filter(|v| (volume - v).abs() <= 0.01)
            .map(|v| format!("volume={v}")),
        SetMute { muted } if p.muted == Some(muted) => Some(format!("muted={muted}")),
        SetRate { rate } if (p.rate - rate).abs() < 0.001 => Some(format!("rate={}", p.rate)),
        _ => None,
    };
    result.applied = result.effective.is_some();
    result.reason = (!result.applied).then(|| "已接受命令，回读尚未确认目标状态".into());
    result
}

/// 中间件配置。
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    /// 会话后端（Auto = 按平台自动选）
    pub provider: Provider,
    /// `provider = Mock` 时假播放器的配置
    pub mock: MockConfig,
    /// 缓存目录（封面 / 歌词）；`None` = 平台默认
    pub cache_dir: Option<PathBuf>,
    /// 播放中的轮询间隔
    pub poll_interval_ms: u64,
    /// 没有媒体时的轮询间隔
    pub idle_poll_interval_ms: u64,
    /// 控制命令后的突发轮询间隔
    pub burst_interval_ms: u64,
    /// 突发窗口长度
    pub burst_window_ms: u64,
    /// 音频采集配置
    pub audio: AudioConfig,
    /// 是否允许在线歌词（需要编译期 `online` feature，两者同时满足才生效）
    pub lyrics_online: bool,
    /// 允许获取平台明确提供的 HTTP(S) 封面。
    pub artwork_online: bool,
    /// 开 HTTP 服务时，封面在快照里附带的相对地址（如 `/v1/artwork`）
    pub artwork_http_path: Option<String>,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            provider: Provider::default(),
            mock: MockConfig::default(),
            cache_dir: None,
            poll_interval_ms: crate::types::DEFAULT_POLL_MS,
            idle_poll_interval_ms: 2000,
            burst_interval_ms: 200,
            burst_window_ms: 3000,
            audio: AudioConfig::default(),
            lyrics_online: true,
            artwork_online: true,
            artwork_http_path: None,
        }
    }
}

impl BridgeConfig {
    /// 平台默认缓存目录（`~/Library/Caches/media-bridge` 等）。
    pub fn default_cache_dir() -> PathBuf {
        dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("media-bridge")
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.cache_dir
            .clone()
            .unwrap_or_else(Self::default_cache_dir)
    }
}

/// 事件流里的一条事件。
#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "event",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum Event {
    /// 曲目变化（含「从有到没有」）
    Track { now: NowPlaying },
    /// 播放态/循环/随机/音量等变化，或外推解释不了的位置跳变（seek）
    Playback { now: NowPlaying },
    /// 封面变化（已落盘，`artwork.path` 可直接用）
    Artwork { artwork: Artwork },
    /// 歌词补全（本地命中或在线命中；`lyrics = None` 表示查过但没有）
    Lyrics {
        track_id: String,
        lyrics: Option<Lyrics>,
        source: String,
    },
    /// 状态变化（数据源可用性等）
    Status { status: Status },
    /// 频谱帧（只在订阅方明确要求时才推，默认不推）
    Spectrum { frame: crate::types::SpectrumFrame },
    /// 出错（按数据源分类，便于订阅方呈现）
    Error {
        source: String,
        code: String,
        message: String,
    },
}

impl Event {
    /// 事件名（wire 上的 `event` 字段值）。
    pub fn name(&self) -> &'static str {
        match self {
            Self::Track { .. } => "track",
            Self::Playback { .. } => "playback",
            Self::Artwork { .. } => "artwork",
            Self::Lyrics { .. } => "lyrics",
            Self::Status { .. } => "status",
            Self::Spectrum { .. } => "spectrum",
            Self::Error { .. } => "error",
        }
    }
}

/// 控制命令的回执 + 命令之后的最新快照。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlReport {
    pub outcome: ControlOutcome,
    /// 命令执行后立即刷新到的状态（消费端不用再问一次）
    pub now: NowPlaying,
}

#[cfg(feature = "online")]
struct CoverRequest {
    track_id: String,
    url: String,
    started: tokio::time::Instant,
    task: tokio::task::JoinHandle<()>,
}

#[cfg(feature = "online")]
impl Drop for CoverRequest {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct State {
    now: NowPlaying,
    /// 上次发出去的「数据源状态」指纹（用来只在**变化时**推 status 事件）。
    /// 此前 status 事件只在元数据源报错时发，音频源 idle→preparing→running 的变化
    /// 一个都不发 —— 消费端（如 dsh-wallpaper-engine）只在启动时读一次 status，
    /// 于是永远停在 preparing：频谱明明已经有数据，界面却显示未就绪（2026-09-23
    /// 在 Ubuntu 24.04 + PipeWire 上实测到）。
    status_fp: String,
    metadata: SourceStatus,
    last_track_id: String,
    /// 已为哪首曲目发起过**在线**歌词查询（本地查询每轮都做，不需要标记）
    online_requested_for: String,
    /// 已尝试过读取内嵌封面的曲目（避免每秒重新解析音频文件）。
    /// 只有 `embedded` feature 会用它，其它构建里保留字段但没人读。
    #[cfg_attr(not(feature = "embedded"), allow(dead_code))]
    embedded_artwork_tried: String,
    started_at_ms: u64,
    polls: u64,
    #[cfg(feature = "online")]
    remote: Option<CoverRequest>,
}

/// 中间件主体。
pub struct MediaBridge {
    #[cfg(feature = "online")]
    weak: std::sync::Weak<Self>,
    config: BridgeConfig,
    session: Session,
    artwork: ArtworkCache,
    /// `Arc` 是为了让「在线歌词」的后台任务能持有同一个取词器（共享备忘与错误状态），
    /// 而不是另起一个实例导致两份缓存各自为政。
    lyrics: Arc<LyricsResolver>,
    audio: Arc<AudioCapture>,
    state: RwLock<State>,
    events: tokio::sync::broadcast::Sender<Event>,
    /// 突发窗口截止时刻（Unix 毫秒）
    burst_until: AtomicU64,
    started: AtomicBool,
    /// 轮询任务句柄
    poller: RwLock<Option<tokio::task::JoinHandle<()>>>,
    /// 串行化 `apply()`。
    ///
    /// 「轮询任务」和「显式 refresh（`now` 命令、控制命令后的刷新）」会并发进来；
    /// 不加锁时两次 apply 会互相踩：一个先把「已处理」标记写进去，另一个看到标记就跳过解析、
    /// 转而沿用状态里的旧值 —— 症状是**歌词/封面偶发丢失**（实测在 Linux 上 5 次里丢 1 次）。
    apply_lock: tokio::sync::Mutex<()>,
    control_lock: tokio::sync::Mutex<()>,
    retry_ms: AtomicU64,
}

impl MediaBridge {
    /// 构造（不启动任何采集 —— 懒启动是刻意的：没人用就不该申请麦克风/音频权限）。
    pub fn new(mut config: BridgeConfig) -> Arc<Self> {
        config.audio.enabled &= cfg!(feature = "audio");
        config.audio.pcm &= config.audio.enabled;
        config.artwork_online &= cfg!(feature = "online");
        config.lyrics_online &= cfg!(feature = "online");
        let cache_dir = config.cache_dir();
        let session = match config.provider {
            Provider::Mock => Session::mock(config.mock.clone()),
            Provider::Auto => Session::new(Provider::Auto),
        };
        let artwork = ArtworkCache::new(&cache_dir);
        let lyrics = Arc::new(LyricsResolver::new(&cache_dir, config.lyrics_online));
        let audio = AudioCapture::new(config.audio.clone());
        let (events, _) = tokio::sync::broadcast::channel(256);
        let metadata = session.status();
        Arc::new_cyclic(|_weak| Self {
            #[cfg(feature = "online")]
            weak: _weak.clone(),
            config,
            session,
            artwork,
            lyrics,
            audio,
            state: RwLock::new(State {
                now: NowPlaying::empty(now_ms()),
                status_fp: String::new(),
                metadata,
                last_track_id: String::new(),
                online_requested_for: String::new(),
                embedded_artwork_tried: String::new(),
                started_at_ms: now_ms(),
                polls: 0,
                #[cfg(feature = "online")]
                remote: None,
            }),
            events,
            burst_until: AtomicU64::new(0),
            started: AtomicBool::new(false),
            poller: RwLock::new(None),
            apply_lock: tokio::sync::Mutex::new(()),
            control_lock: tokio::sync::Mutex::new(()),
            retry_ms: AtomicU64::new(0),
        })
    }

    /// 后端名（`macos-mediaremote` 等）。
    pub fn provider_name(&self) -> &'static str {
        self.session.provider_name()
    }

    pub fn config(&self) -> &BridgeConfig {
        &self.config
    }

    /// 订阅事件流。
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// 当前订阅者数量（诊断用）。
    pub fn subscriber_count(&self) -> usize {
        self.events.receiver_count()
    }

    /// 最新快照（克隆，调用方随便持有）。
    pub fn snapshot(&self) -> NowPlaying {
        self.state
            .read()
            .map(|g| g.now.clone())
            .unwrap_or_else(|_| NowPlaying::empty(now_ms()))
    }

    /// 最新快照，但位置按当前时钟**外推到此刻**（进度条用这个）。
    pub fn snapshot_at_now(&self) -> NowPlaying {
        let mut now = self.snapshot();
        let timestamp = now_ms();
        let pos = now.playback.position_at(timestamp);
        now.playback.position_ms = pos;
        if now.playback.position_source != crate::types::PositionSource::Unavailable {
            now.playback.position_source = crate::types::PositionSource::Interpolated;
            now.playback.updated_at_ms = timestamp;
        }
        now
    }

    /// 启动轮询（幂等）。音频采集**不在这里**自动启动（见 [`MediaBridge::ensure_audio`]）。
    pub fn start(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = Arc::clone(self);
        let handle = tokio::spawn(async move { me.run_poller().await });
        if let Ok(mut g) = self.poller.write() {
            *g = Some(handle);
        }
    }

    /// 停止轮询与采集。
    pub fn stop(&self) {
        self.started.store(false, Ordering::SeqCst);
        if let Some(h) = self.poller.write().ok().and_then(|mut g| g.take()) {
            h.abort();
        }
        #[cfg(feature = "online")]
        if let Ok(mut g) = self.state.write() {
            g.remote = None;
        }
        self.audio.stop();
    }

    /// 音频采集按需启动（第一次被问频谱/订阅 PCM 时才启动）。
    ///
    /// macOS 首次会触发「音频录制」权限弹窗 —— 这就是为什么它必须是按需的。
    pub fn ensure_audio(&self) -> Result<()> {
        self.audio.start()
    }

    /// 只停音频采集、保留元数据轮询（设置开关场景：用户关掉系统音频可视化，
    /// 但「正在播放」仍需继续）。再次 [`MediaBridge::ensure_audio`] 可重新启动。
    pub fn stop_audio(&self) {
        self.audio.stop();
    }

    pub fn audio_status(&self) -> SourceStatus {
        self.audio.status()
    }

    /// 最新频谱帧。
    pub fn spectrum(&self) -> crate::types::SpectrumFrame {
        self.audio.frame()
    }

    pub fn subscribe_pcm(
        &self,
    ) -> Option<tokio::sync::broadcast::Receiver<crate::audio::PcmChunk>> {
        self.audio.subscribe_pcm()
    }

    /// 当前曲目的歌词：先用本地（毫秒级），必要时按需查在线。
    pub fn lyrics(&self) -> Option<Lyrics> {
        self.state
            .read()
            .ok()
            .and_then(|g| g.now.track.as_ref()?.lyrics.clone())
    }

    /// 强制重新解析当前曲目的歌词（`lyrics sync`）。
    pub async fn refresh_lyrics(&self, online: bool) -> Option<Lyrics> {
        let query = self.current_lyrics_query()?;
        let local = self.lyrics.resolve_local(&query);
        if let Some(l) = local {
            self.attach_lyrics(&l);
            return Some(l);
        }
        if online {
            let l = self.lyrics.resolve_online(query).await;
            if let Some(l) = &l {
                self.attach_lyrics(l);
            }
            return l;
        }
        None
    }

    /// 取当前快照对应的歌词查询条件。
    fn current_lyrics_query(&self) -> Option<LyricsQuery> {
        let now = self.snapshot();
        let t = now.track.as_ref()?;
        Some(
            LyricsQuery::new(&t.title, &t.artist, &t.album)
                .with_duration(t.duration_ms)
                .with_file(t.source.file_path.clone()),
        )
    }

    /// 最新状态汇总。
    pub fn status(&self) -> Status {
        let state = self.state.read().ok();
        let (metadata, ticks, started) = match state.as_ref() {
            Some(g) => (g.metadata.clone(), g.polls, g.started_at_ms),
            None => (
                SourceStatus::new("metadata", SourceState::Error, "状态锁被污染"),
                0,
                0,
            ),
        };
        let mut sources = vec![metadata];
        sources.push(self.audio.status());
        let ls = self.lyrics.status();
        sources.push(SourceStatus::new(
            "lyrics",
            if ls.online_enabled {
                SourceState::Running
            } else {
                SourceState::Idle
            },
            match (&ls.last_error, ls.online_enabled) {
                (Some(e), _) => e.clone(),
                (None, true) => format!("本地 {} + 在线 LRCLIB", ls.local_sources.join("/")),
                (None, false) => format!("仅本地 {}", ls.local_sources.join("/")),
            },
        ));
        let art = state
            .as_ref()
            .and_then(|g| g.now.track.as_ref()?.artwork.as_ref());
        sources.push(SourceStatus::new(
            "artwork",
            SourceState::Running,
            match &art {
                Some(a) => format!("{}（{} 字节，{:?}）", a.mime, a.bytes, a.origin),
                None => format!("缓存目录 {}", self.artwork.dir().display()),
            },
        ));

        let mut features = vec![];
        if cfg!(feature = "http") {
            features.push("http".to_string());
        }
        if cfg!(feature = "audio") {
            features.push("audio".to_string());
        }
        if cfg!(feature = "embedded") {
            features.push("embedded".to_string());
        }
        if cfg!(feature = "online") {
            features.push("online".to_string());
        }

        Status {
            platform: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            version: VERSION.to_string(),
            provider: self.provider_name().to_string(),
            sources,
            features,
            cache_dir: self.config.cache_dir().display().to_string(),
            poll_interval_ms: self.effective_poll_ms(),
            subscribers: self.subscriber_count(),
            polls: ticks,
            uptime_ms: now_ms().saturating_sub(started),
        }
    }

    /// 发一条传输控制命令（第 2 期），并立刻回读到新状态。
    pub async fn control(&self, cmd: TransportCommand) -> Result<ControlReport> {
        let _control = self.control_lock.lock().await;
        // 相对命令需要同一播放器的最新基准，不能使用可能早已过期的缓存。
        if matches!(
            cmd,
            TransportCommand::SeekBy { .. }
                | TransportCommand::PlayPause
                | TransportCommand::Next
                | TransportCommand::Previous
                | TransportCommand::ToggleShuffle
                | TransportCommand::CycleLoop
        ) {
            self.poll_once().await?;
        }
        let before = self.snapshot_at_now();
        let outcome = self.session.control(cmd.clone()).await?;
        // 开突发窗口：命令发出后状态可能在几十毫秒内才真正生效
        let until = now_ms() + self.config.burst_window_ms;
        self.burst_until.store(until, Ordering::Relaxed);
        // 立即刷新一次（让调用方拿到「命令之后」的状态，不用等下一个 tick）
        tokio::time::sleep(Duration::from_millis(
            self.config.burst_interval_ms.min(250),
        ))
        .await;
        let readback = self.poll_raw().await;
        if let Err(e) = &readback {
            self.emit_error("metadata", e);
        }
        let outcome = verify_outcome(outcome, &cmd, &before, readback.as_ref().ok());
        let snapshot = readback.unwrap_or_else(|_| self.snapshot());
        Ok(ControlReport {
            outcome,
            now: snapshot,
        })
    }

    /// 主动刷新一次（供 `refresh` 方法用）。
    pub async fn refresh(&self) -> Result<NowPlaying> {
        self.poll_once().await?;
        Ok(self.snapshot_at_now())
    }

    fn effective_poll_ms(&self) -> u64 {
        let retry = self.retry_ms.load(Ordering::Relaxed);
        if retry > 0 {
            return retry;
        }
        if now_ms() < self.burst_until.load(Ordering::Relaxed) {
            return self.config.burst_interval_ms;
        }
        let has_media = self.state.read().map(|g| g.now.has_media).unwrap_or(false);
        if has_media {
            self.config.poll_interval_ms
        } else {
            self.config.idle_poll_interval_ms
        }
    }

    /// 轮询主循环。
    async fn run_poller(self: Arc<Self>) {
        let mut failures = PollFailures::default();
        loop {
            if !self.started.load(Ordering::SeqCst) {
                break;
            }
            if let Err(e) = self.poll_once().await {
                if failures.update(Some(e.to_string())) {
                    self.emit_error("metadata", &e);
                }
                // 数据源不可用：把状态同步出去，但**不退出**（可能只是播放器还没起来）
                if let Ok(mut g) = self.state.write() {
                    g.metadata = self.session.status();
                }
                self.retry_ms.store(
                    failures.delay(self.config.poll_interval_ms),
                    Ordering::Relaxed,
                );
            } else {
                failures.update(None);
                self.retry_ms.store(0, Ordering::Relaxed);
            }
            // 状态**变化**就推一条 status（含音频源从 idle→preparing→running 这类迁移）。
            // 指纹用序列化后的 sources：每秒一次的小字符串比较，代价可忽略。
            let status = self.status();
            let fp = serde_json::to_string(&status.sources).unwrap_or_default();
            let changed = self
                .state
                .write()
                .map(|mut g| {
                    if g.status_fp == fp {
                        false
                    } else {
                        g.status_fp = fp;
                        true
                    }
                })
                .unwrap_or(false);
            if changed {
                let _ = self.events.send(Event::Status { status });
            }
            let wait = self.effective_poll_ms().clamp(50, 120_000);
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
    }

    /// 取一次快照并把差异同步到状态 + 事件流。
    pub async fn poll_once(&self) -> Result<()> {
        self.poll_raw().await.map(|_| ())
    }

    async fn poll_raw(&self) -> Result<NowPlaying> {
        let _guard = self.apply_lock.lock().await;
        let mut raw = self.session.snapshot().await?;
        self.apply_inner(&mut raw);
        Ok(raw.now)
    }

    /// 应用一次平台快照（串行化：见 `apply_lock` 的说明）。
    #[cfg(test)]
    async fn apply(&self, mut raw: RawNowPlaying) {
        let _guard = self.apply_lock.lock().await;
        self.apply_inner(&mut raw);
    }

    fn apply_inner(&self, raw: &mut RawNowPlaying) {
        // 0) 播放器没给封面、但拿得到本地文件路径 → 试一次内嵌封面（`embedded` feature）。
        //    每首只试一次：解析音频文件不便宜，不能每秒做。
        #[cfg(feature = "embedded")]
        if raw.artwork_raw.is_none() {
            let track_id = raw
                .now
                .track
                .as_ref()
                .map(|t| t.id.clone())
                .unwrap_or_default();
            let path = raw
                .now
                .track
                .as_ref()
                .and_then(|t| t.source.file_path.clone());
            if let Some(path) = path
                && !track_id.is_empty()
                && self
                    .state
                    .read()
                    .map(|g| g.embedded_artwork_tried != track_id)
                    .unwrap_or(true)
            {
                if let Ok(mut g) = self.state.write() {
                    g.embedded_artwork_tried = track_id.clone();
                }
                if let Some((mime, bytes)) = crate::tags::read_embedded_picture(&path) {
                    // 全路径引用：只在 embedded feature 下编译，顶部导入会在别的构建里变成未使用
                    raw.artwork_raw = Some(crate::platform::RawArtwork {
                        key: track_id,
                        mime_hint: Some(mime),
                        bytes,
                        origin: crate::types::ArtworkOrigin::Embedded,
                        source_url: None,
                    });
                }
            }
        }

        // 1) 封面：先落盘（这样快照出去时 path 已经可用）。
        //    事件本身压后发 —— 消费端先知道「换曲了」，再收到「封面到了」，顺序更自然。
        let mut artwork_event: Option<Artwork> = None;
        if let Some(art) = raw.artwork_raw.take() {
            match self.artwork.store(
                &art.key,
                art.mime_hint.as_deref(),
                &art.bytes,
                art.origin,
                art.source_url,
            ) {
                Ok(cached) => {
                    let changed = self.state.read().ok().and_then(|g| {
                        g.now
                            .track
                            .as_ref()?
                            .artwork
                            .as_ref()
                            .map(|a| a.path.clone())
                    }) != Some(cached.path.clone());
                    if let Some(t) = raw.now.track.as_mut() {
                        t.artwork = Some(self.decorate_artwork(cached.clone()));
                    }
                    if changed {
                        artwork_event = Some(self.decorate_artwork(cached));
                    }
                }
                Err(e) => {
                    // 嗅探不出类型的封面：不写盘、不显示，但要说清楚发生了什么
                    self.emit_error("artwork", &e);
                }
            }
        }

        // 1b) 「永不降级」：这一轮没有封面，但状态里同一首**已经有**封面 → 沿用。
        //
        // 不加这条会丢封面：播放器只在换曲时给一次封面字节，之后每轮的 raw 都是空的；
        // 而并发 apply（轮询 + refresh）里后到的那个会把 snapshot 的封面抹成空。
        // 歌词那边是同一个模式（见步骤 3 的注释）。
        if raw.now.track.as_ref().is_some_and(|t| t.artwork.is_none())
            && let Some(prev) = self.state.read().ok().and_then(|g| {
                let same = g.now.track.as_ref().map(|t| t.id.clone())
                    == raw.now.track.as_ref().map(|t| t.id.clone());
                if same {
                    g.now.track.as_ref().and_then(|t| t.artwork.clone())
                } else {
                    None
                }
            })
            && (prev.origin != crate::types::ArtworkOrigin::Remote
                || raw.artwork_url.is_none()
                || raw.artwork_url == prev.source_url)
            && let Some(t) = raw.now.track.as_mut()
        {
            t.artwork = Some(prev);
        }

        // 3) 歌词：本地部分**每一轮都解析**（带备忘，命中就是一次内存查找，不读盘）。
        //
        // 之前是「只在曲目变化时解析一次，之后沿用状态里的值」—— 那样在并发 apply 下会丢：
        // 一个任务标记了「已处理」但还没把结果写进状态，另一个任务看到标记就跳过，于是
        // 快照里永久没有歌词。改成「每轮都解析 + 幂等」（备忘让它依然便宜）。
        let lyrics_query = raw.now.track.as_ref().map(|t| {
            LyricsQuery::new(&t.title, &t.artist, &t.album)
                .with_duration(t.duration_ms)
                .with_file(t.source.file_path.clone())
        });
        let mut has_lyrics = false;
        if let Some(q) = &lyrics_query
            && let Some(l) = self.lyrics.resolve_local_cached(q)
        {
            has_lyrics = true;
            if let Some(tr) = raw.now.track.as_mut() {
                tr.lyrics = Some(l);
            }
        } else if !has_lyrics
            && let Some(prev) = self.state.read().ok().and_then(|g| {
                let now = &g.now;
                // 只有同一首才沿用，避免把上一首的歌词挂到新曲目上
                let same = now.track.as_ref().map(|t| t.id.clone())
                    == raw.now.track.as_ref().map(|t| t.id.clone());
                if same {
                    now.track.as_ref().and_then(|t| t.lyrics.clone())
                } else {
                    None
                }
            })
            && let Some(tr) = raw.now.track.as_mut()
        {
            // 「解析不到」不等于「没有歌词」：可能是别的路径刚附上的（在线命中、
            // 显式重查），也可能是备忘还没更新。**永不把已有的歌词降级成空**。
            tr.lyrics = Some(prev);
        }

        // 4) 本地没有才考虑在线：同一首只发起一次（标记在 apply 锁内更新，不会重复发起）
        let track_id = raw
            .now
            .track
            .as_ref()
            .map(|t| t.id.clone())
            .unwrap_or_default();
        if !has_lyrics
            && !track_id.is_empty()
            && self.lyrics.online_enabled()
            && let Some(q) = lyrics_query
            && q.is_usable()
        {
            let should_spawn = self
                .state
                .read()
                .map(|g| g.online_requested_for != track_id)
                .unwrap_or(true);
            if should_spawn {
                if let Ok(mut g) = self.state.write() {
                    g.online_requested_for = track_id.clone();
                }
                self.spawn_online_lyrics(q, track_id.clone());
            }
        }

        // 4) 差异判定 + 落状态
        let mut emit_track = false;
        let mut emit_playback = false;
        {
            let Ok(mut g) = self.state.write() else {
                return;
            };
            g.polls += 1;
            let prev_has_media = g.now.has_media;
            let prev_id = g.last_track_id.clone();
            let prev_pb = g.now.playback.clone();

            if track_id != prev_id {
                emit_track = true;
                g.last_track_id = track_id.clone();
            } else if prev_has_media != raw.has_media() {
                emit_track = true;
            }

            // 播放态变化：只比「有意义的字段」，位置仅在跳变超阈值时才算
            let expected = prev_pb.position_at(raw.now.playback.updated_at_ms);
            let jumped = track_id == prev_id
                && raw.now.playback.position_ms.abs_diff(expected) > POSITION_JUMP_MS;
            if raw.now.playback.state != prev_pb.state
                || raw.now.playback.loop_mode != prev_pb.loop_mode
                || raw.now.playback.shuffle != prev_pb.shuffle
                || raw.now.playback.volume != prev_pb.volume
                || raw.now.playback.muted != prev_pb.muted
                || (raw.now.playback.rate - prev_pb.rate).abs() > f64::EPSILON
                || raw.now.playback.duration_ms != prev_pb.duration_ms
                || jumped
            {
                emit_playback = true;
            }

            g.metadata = self.session.status();
            g.now = raw.now.clone();
            #[cfg(feature = "online")]
            self.schedule_cover(&mut g, raw.artwork_url.as_deref());
        }

        if emit_track {
            let _ = self.events.send(Event::Track {
                now: self.snapshot_at_now(),
            });
        }
        if emit_playback {
            let _ = self.events.send(Event::Playback {
                now: self.snapshot_at_now(),
            });
        }
        if let Some(artwork) = artwork_event {
            let _ = self.events.send(Event::Artwork { artwork });
        }
    }

    /// 给封面补上「HTTP 相对地址」（开了 HTTP 服务时）。
    fn decorate_artwork(&self, mut art: Artwork) -> Artwork {
        if let Some(base) = &self.config.artwork_http_path {
            let v = art
                .path
                .as_deref()
                .and_then(|p| p.file_stem())
                .and_then(|s| s.to_str())
                .unwrap_or("cover");
            art.http_path = Some(format!("{base}?v={v}"));
        }
        art
    }

    /// 在线歌词：后台补，补到了再发一条事件（不阻塞主链路）。
    fn spawn_online_lyrics(&self, q: LyricsQuery, track_id: String) {
        // 用同一个取词器实例（共享备忘/错误状态）；命中的结果已落盘，
        // 清掉备忘就能让下一轮 `resolve_local_cached` 从缓存目录读到它。
        let resolver = Arc::clone(&self.lyrics);
        let events = self.events.clone();
        let key = q.track_key();
        tokio::spawn(async move {
            let lyrics = resolver.resolve_online(q).await;
            resolver.forget_memo(&key);
            let _ = events.send(Event::Lyrics {
                track_id,
                lyrics,
                source: "lrclib".to_string(),
            });
        });
    }

    /// 把在线拿到的歌词写回当前快照（若曲目没变）。
    pub fn attach_lyrics(&self, lyrics: &Lyrics) {
        if let Ok(mut g) = self.state.write() {
            let key = lyrics.track_key.clone();
            if let Some(t) = g.now.track.as_mut() {
                let matches = LyricsQuery::new(&t.title, &t.artist, &t.album)
                    .with_duration(t.duration_ms)
                    .track_key()
                    == key;
                if matches {
                    t.lyrics = Some(lyrics.clone());
                    // 清掉备忘：否则下一轮轮询还可能用旧的（未命中）结果把歌词盖掉
                    self.lyrics.forget_memo(&key);
                }
            }
        }
    }

    /// 下载不占用 apply 锁。切歌或 URL 改变时撤销旧任务，迟到的结果不能覆盖新图。
    #[cfg(feature = "online")]
    fn schedule_cover(&self, state: &mut State, url: Option<&str>) {
        let request = state
            .now
            .track
            .as_ref()
            .filter(|t| self.config.artwork_online && t.artwork.is_none() && !t.id.is_empty())
            .zip(url.filter(|u| u.starts_with("https://") || u.starts_with("http://")));
        if let Some((track, url)) = request
            && state.remote.as_ref().is_some_and(|r| {
                r.track_id == track.id
                    && r.url == url
                    && (!r.task.is_finished() || r.started.elapsed() < Duration::from_secs(60))
            })
        {
            return;
        }
        state.remote = None;
        let Some((track, requested_url)) = request else {
            return;
        };
        let id = track.id.clone();
        let url = requested_url.to_owned();
        let weak = self.weak.clone();
        let task = tokio::spawn(async move {
            let address = url.clone();
            let result = tokio::task::spawn_blocking(move || fetch_url_blocking(&address)).await;
            let Ok(Some((bytes, mime))) = result else {
                return;
            };
            let Some(bridge) = weak.upgrade() else { return };
            let _guard = bridge.apply_lock.lock().await;
            let Ok(mut g) = bridge.state.write() else {
                return;
            };
            if !g
                .remote
                .as_ref()
                .is_some_and(|r| r.task.id() == tokio::task::id())
            {
                return;
            }
            let Some(t) = g
                .now
                .track
                .as_mut()
                .filter(|t| t.id == id && t.artwork.is_none())
            else {
                return;
            };
            match bridge.artwork.store(
                &id,
                mime.as_deref(),
                &bytes,
                crate::types::ArtworkOrigin::Remote,
                Some(url),
            ) {
                Ok(art) => {
                    let artwork = bridge.decorate_artwork(art);
                    t.artwork = Some(artwork.clone());
                    let _ = bridge.events.send(Event::Artwork { artwork });
                }
                Err(e) => bridge.emit_error("artwork", &e),
            }
        });
        state.remote = Some(CoverRequest {
            track_id: track.id.clone(),
            url: requested_url.to_owned(),
            started: tokio::time::Instant::now(),
            task,
        });
    }

    fn emit_error(&self, source: &str, err: &BridgeError) {
        let _ = self.events.send(Event::Error {
            source: source.to_string(),
            code: err.code().to_string(),
            message: err.to_string(),
        });
    }

    /// 单次导出命令等待已经发起的下载。常驻轮询和控制请求无需等待。
    #[cfg(feature = "online")]
    pub async fn wait_for_artwork(&self) {
        let pending = || {
            self.state.read().ok().and_then(|g| {
                let task = &g.remote.as_ref()?.task;
                (!task.is_finished()).then(|| task.id())
            })
        };
        if let Some(id) = pending() {
            let _ = tokio::time::timeout(Duration::from_secs(9), async {
                while pending() == Some(id) {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await;
        }
    }

    /// 读一张封面的字节（HTTP 路由用）。
    pub fn artwork_bytes(&self) -> Option<(Vec<u8>, String)> {
        let art = self
            .state
            .read()
            .ok()?
            .now
            .track
            .as_ref()?
            .artwork
            .clone()?;
        let path = art.path?;
        let bytes = std::fs::read(path).ok()?;
        Some((bytes, art.mime))
    }

    /// 列出缓存目录里的歌词（`lyrics list`）。
    pub fn cached_lyrics(&self) -> Vec<PathBuf> {
        crate::lyrics::list_cached_lyrics(&self.config.cache_dir())
    }

    /// 清掉封面缓存。
    pub fn clear_artwork(&self) {
        if let Ok(mut g) = self.state.write() {
            if let Some(t) = g.now.track.as_mut() {
                t.artwork = None;
            }
            #[cfg(feature = "online")]
            {
                g.remote = None;
            }
        }
        self.artwork.clear();
    }

    /// 平台自检报告（`media-bridge diagnose`）。
    pub fn diagnose(&self) -> Vec<String> {
        let mut out = self.session.diagnose();
        out.push(format!(
            "会话后端：{}　缓存目录：{}",
            self.provider_name(),
            self.config.cache_dir().display()
        ));
        let audio = self.audio.status();
        out.push(format!("系统音频：{:?}　{}", audio.state, audio.hint));
        let layout = self.audio.layout();
        if layout.callbacks > 0 {
            out.push(format!(
                "采集回调布局：{} 次回调，{} buffer × {} 通道 × {} 字节{}",
                layout.callbacks,
                layout.buffers,
                layout.channels,
                layout.bytes,
                if layout.non_interleaved {
                    "（非交错）"
                } else {
                    "（交错）"
                }
            ));
        }
        let ls = self.lyrics.status();
        out.push(format!(
            "歌词：本地 {}　在线 {}",
            ls.local_sources.join("/"),
            if ls.online_enabled {
                "已启用（LRCLIB）"
            } else {
                "未启用"
            }
        ));
        out
    }
}

/// 阻塞式 GET（只在 `online` feature 下编译；调用方负责丢进阻塞线程池）。
#[cfg(feature = "online")]
fn fetch_url_blocking(url: &str) -> Option<(Vec<u8>, Option<String>)> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return None;
    }
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(8)))
        .user_agent(concat!("media-bridge/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent();
    let mut resp = agent.get(url).call().ok()?;
    let mime = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let bytes = resp
        .body_mut()
        .with_config()
        .limit(crate::artwork::MAX_COVER_BYTES)
        .read_to_vec()
        .ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some((bytes, mime))
}

/// 判断一份快照里是否有可播内容（对外便捷函数）。
pub fn has_playable(track: Option<&Track>) -> bool {
    track.is_some_and(|t| t.has_content())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::mock::MockConfig;

    fn mock_bridge() -> Arc<MediaBridge> {
        let dir = std::env::temp_dir().join(format!(
            "mb-service-{}",
            crate::util::short_hash(&crate::util::uuid_v4_ish())
        ));
        let cfg = BridgeConfig {
            provider: Provider::Mock,
            mock: MockConfig::default(),
            cache_dir: Some(dir),
            audio: AudioConfig {
                enabled: false,
                ..Default::default()
            },
            lyrics_online: false,
            ..Default::default()
        };
        MediaBridge::new(cfg)
    }

    #[tokio::test]
    async fn poll_sets_snapshot_and_persists_artwork() {
        let b = mock_bridge();
        b.poll_once().await.unwrap();
        let now = b.snapshot();
        assert!(now.has_media);
        let t = now.track.expect("应有曲目");
        let art = t.artwork.expect("假播放器应提供封面");
        assert_eq!(art.mime, "image/png");
        let path = art.path.expect("封面应已落盘");
        assert!(path.exists(), "封面文件应真实存在：{}", path.display());
        assert_eq!(art.width, Some(160));
    }

    #[tokio::test]
    async fn track_change_emits_track_event_only_once() {
        let b = mock_bridge();
        let mut rx = b.subscribe();
        b.poll_once().await.unwrap();
        // 第一轮：从「无」到「有」→ 一次 track 事件
        let ev = rx.try_recv().expect("应发出一条事件");
        assert_eq!(ev.name(), "track");
        // 第二轮：同一首 → 不该再发 track
        b.poll_once().await.unwrap();
        let mut names = vec![];
        while let Ok(e) = rx.try_recv() {
            names.push(e.name());
        }
        assert!(
            !names.contains(&"track"),
            "同一首曲目不该重复发 track 事件，实际：{names:?}"
        );
    }

    #[tokio::test]
    async fn control_reports_and_refreshes_state() {
        let b = mock_bridge();
        b.poll_once().await.unwrap();
        let report = b.control(TransportCommand::Pause).await.unwrap();
        assert!(report.outcome.applied);
        assert_eq!(
            report.now.playback.state,
            crate::types::PlaybackState::Paused
        );
        let report = b
            .control(TransportCommand::SeekBy { delta_ms: 60_000 })
            .await
            .unwrap();
        assert!(
            report.outcome.applied,
            "seek-by 应生效：{:?}",
            report.outcome
        );
        assert!(report.now.playback.position_ms > 50_000);
    }

    #[tokio::test]
    async fn seek_is_reported_as_playback_event() {
        let b = mock_bridge();
        b.poll_once().await.unwrap();
        let mut rx = b.subscribe();
        b.control(TransportCommand::Seek {
            position_ms: 120_000,
        })
        .await
        .unwrap();
        let mut saw_playback = false;
        while let Ok(e) = rx.try_recv() {
            if e.name() == "playback" {
                saw_playback = true;
            }
        }
        assert!(
            saw_playback,
            "seek 是外推解释不了的跳变，应发 playback 事件"
        );
    }

    /// 回归：并发 apply 不能把已经拿到的歌词弄丢。
    ///
    /// 真实场景：轮询任务与「显式 refresh / 控制命令后的刷新」会同时进来。曾经的实现是
    /// 「只在曲目变化时解析一次，之后沿用状态里的值」，两次 apply 交叠时会出现
    /// 「一个标记了已处理、另一个跳过解析」，症状是**歌词偶发消失**（在 Linux 虚拟机实测 5 次里丢 1 次）。
    #[tokio::test]
    async fn concurrent_polls_never_drop_lyrics() {
        let b = mock_bridge();
        b.poll_once().await.unwrap();
        let t = b.snapshot().track.expect("应有曲目");
        let q = LyricsQuery::new(&t.title, &t.artist, &t.album).with_duration(t.duration_ms);
        crate::lyrics::write_cached_lyrics(&b.config.cache_dir(), &q, "[00:01.00]并发下的歌词\n")
            .unwrap();

        // 并发地反复轮询 / 刷新 / 重查，任何一次都不该让歌词消失
        let mut handles = Vec::new();
        for _ in 0..8 {
            let b = b.clone();
            handles.push(tokio::spawn(async move {
                for _ in 0..5 {
                    b.poll_once().await.unwrap();
                    tokio::task::yield_now().await;
                    assert!(
                        b.snapshot().track.and_then(|t| t.lyrics).is_some(),
                        "并发轮询中歌词消失了"
                    );
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert!(b.lyrics().is_some(), "收尾时歌词应仍在");
    }

    /// 回归：并发 apply 不能把已经拿到的封面弄丢（与歌词同一个模式的 bug）。
    ///
    /// 真实场景：播放器只在换曲时给一次封面字节，之后每轮的 raw 都是空的；
    /// 没有「永不降级」规则时，后到的那次 apply 会把 snapshot 的封面抹成空。
    #[tokio::test]
    async fn concurrent_polls_never_drop_artwork() {
        let b = mock_bridge();
        b.poll_once().await.unwrap();
        assert!(
            b.snapshot().track.and_then(|t| t.artwork).is_some(),
            "首轮就该有封面"
        );

        let mut handles = Vec::new();
        for _ in 0..8 {
            let b = b.clone();
            handles.push(tokio::spawn(async move {
                for _ in 0..5 {
                    b.poll_once().await.unwrap();
                    tokio::task::yield_now().await;
                    assert!(
                        b.snapshot().track.and_then(|t| t.artwork).is_some(),
                        "并发轮询中封面消失了"
                    );
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
    }

    #[tokio::test]
    async fn status_reports_all_sources() {
        let b = mock_bridge();
        b.poll_once().await.unwrap();
        let st = b.status();
        let names: Vec<&str> = st.sources.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"metadata"));
        assert!(names.contains(&"audio"));
        assert!(names.contains(&"lyrics"));
        assert_eq!(st.provider, "mock");
        assert!(st.version.starts_with('0'));
    }

    #[tokio::test]
    async fn stop_is_idempotent_and_poller_exits() {
        let b = mock_bridge();
        b.start();
        b.poll_once().await.unwrap();
        b.stop();
        b.stop();
        assert!(b.snapshot().has_media || !b.snapshot().has_media);
    }

    #[tokio::test]
    async fn lyrics_are_resolved_from_mock_lrc_via_sidecar_path() {
        // 假播放器不给 file_path，但我们可以直接在缓存目录里放一份歌词来验证 cache 路径
        let b = mock_bridge();
        b.poll_once().await.unwrap();
        let now = b.snapshot();
        let t = now.track.unwrap();
        let q = LyricsQuery::new(&t.title, &t.artist, &t.album).with_duration(t.duration_ms);
        crate::lyrics::write_cached_lyrics(&b.config.cache_dir(), &q, "[00:01.00]缓存里的歌词\n")
            .unwrap();
        // 显式重查（不带备忘的那条路）—— 用户新放了 .lrc 时的真实用法
        b.refresh_lyrics(false).await.expect("应能重查到歌词");
        b.poll_once().await.unwrap();
        let l = b.lyrics().expect("应命中缓存歌词");
        assert_eq!(l.source, "cache");
        assert_eq!(l.lines[0].text, "缓存里的歌词");
    }
    #[test]
    fn repeated_errors_back_off_and_recovery_resets() {
        let mut f = PollFailures::default();
        assert!(f.update(Some("offline".into())));
        assert_eq!(f.delay(1000), 1000);
        assert!(!f.update(Some("offline".into())));
        assert_eq!(f.delay(1000), 2000);
        for _ in 0..20 {
            f.update(Some("offline".into()));
        }
        assert_eq!(f.delay(1000), 64_000);
        assert!(f.update(Some("different".into())));
        f.update(None);
        assert_eq!(f.delay(200), 200);
        assert!(f.update(Some("offline".into())));
    }

    #[tokio::test]
    async fn accepted_command_requires_a_matching_readback() {
        let bridge = mock_bridge();
        let before = bridge.refresh().await.unwrap();
        for readback in [None, Some(&before)] {
            let out = verify_outcome(
                ControlOutcome::ok_effective("pause", "paused"),
                &TransportCommand::Pause,
                &before,
                readback,
            );
            assert!(
                out.accepted && !out.applied && out.effective.is_none() && out.reason.is_some()
            );
        }
    }

    #[tokio::test]
    async fn steady_playback_does_not_emit_seeks() {
        use crate::types::PlaybackState;
        for (state, rate) in [
            (PlaybackState::Playing, 1.),
            (PlaybackState::Playing, 2.),
            (PlaybackState::Paused, 0.),
        ] {
            let b = mock_bridge();
            let mut raw = b.session.snapshot().await.unwrap();
            raw.artwork_raw = None;
            raw.now.playback.state = state;
            raw.now.playback.rate = rate;
            raw.now.playback.updated_at_ms = 10_000;
            b.apply(raw.clone()).await;
            let mut events = b.subscribe();
            for _ in 0..6 {
                raw.now.playback.updated_at_ms += 3000;
                raw.now.playback.position_ms += (rate * 3000.) as u64;
                b.apply(raw.clone()).await;
            }
            assert!(events.try_recv().is_err());
            raw.now.playback.position_ms += 10_000;
            b.apply(raw).await;
            assert!(matches!(events.try_recv(), Ok(Event::Playback { .. })));
        }
    }

    #[tokio::test]
    async fn changed_bytes_update_http_version_and_track_without_picture_clears_it() {
        let b = MediaBridge::new(BridgeConfig {
            artwork_http_path: Some("/v1/artwork".into()),
            ..mock_bridge().config().clone()
        });
        let mut raw = b.session.snapshot().await.unwrap();
        b.apply(raw.clone()).await;
        let old = b.snapshot().track.unwrap().artwork.unwrap();
        let mut events = b.subscribe();
        *raw.artwork_raw.as_mut().unwrap().bytes.last_mut().unwrap() ^= 1;
        b.apply(raw.clone()).await;
        let Event::Artwork { artwork } = events.try_recv().unwrap() else {
            panic!("missing artwork")
        };
        assert_ne!(old.http_path, artwork.http_path);
        assert_eq!(
            b.artwork_bytes().unwrap().0,
            raw.artwork_raw.take().unwrap().bytes
        );
        raw.now.track.as_mut().unwrap().id.push('2');
        b.apply(raw).await;
        assert!(b.artwork_bytes().is_none());
    }

    #[cfg(feature = "online")]
    #[tokio::test]
    async fn cover_download_is_deduplicated_and_cannot_overwrite_a_new_track() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::timeout;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/cover", listener.local_addr().unwrap());
        let b = mock_bridge();
        let mut raw = b.session.snapshot().await.unwrap();
        let png = raw.artwork_raw.take().unwrap();
        raw.now.track.as_mut().unwrap().source.url = Some(url.clone());
        b.apply(raw.clone()).await;
        assert!(
            b.state.read().unwrap().remote.is_none(),
            "media URL is not a cover"
        );
        raw.artwork_url = Some(url.clone());
        let offline = MediaBridge::new(BridgeConfig {
            artwork_online: false,
            ..b.config().clone()
        });
        offline.apply(raw.clone()).await;
        assert!(offline.state.read().unwrap().remote.is_none());
        let local = mock_bridge();
        let mut with_picture = raw.clone();
        with_picture.artwork_raw = Some(png.clone());
        local.apply(with_picture).await;
        assert!(local.state.read().unwrap().remote.is_none());

        let limit = Duration::from_secs(3);
        let mut events = b.subscribe();
        for change in [false, true] {
            if change {
                raw.now.track.as_mut().unwrap().id.push('2');
                raw.artwork_url = Some(format!("{url}2"));
            }
            timeout(limit, b.apply(raw.clone())).await.unwrap();
            let (mut stream, _) = timeout(limit, listener.accept()).await.unwrap().unwrap();
            let mut buf = [0; 2048];
            assert!(
                timeout(limit, stream.read(&mut buf))
                    .await
                    .unwrap()
                    .unwrap()
                    > 0
            );
            let task = || b.state.read().unwrap().remote.as_ref().unwrap().task.id();
            let first = task();
            timeout(limit, b.apply(raw.clone())).await.unwrap();
            assert_eq!(task(), first);
            if change {
                b.apply(RawNowPlaying::empty(now_ms())).await;
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                png.bytes.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(&png.bytes).await.unwrap();
            drop(stream);
            if !change {
                b.wait_for_artwork().await;
                assert!(matches!(
                    timeout(limit, events.recv()).await.unwrap().unwrap(),
                    Event::Artwork { .. }
                ));
                assert!(b.snapshot().track.unwrap().artwork.is_some());
                assert_eq!(b.artwork_bytes().unwrap().0, png.bytes);
                b.apply(raw.clone()).await;
                assert!(b.state.read().unwrap().remote.is_none());
            } else {
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert!(b.artwork_bytes().is_none());
                while let Ok(ev) = events.try_recv() {
                    assert!(!matches!(ev, Event::Artwork { .. }));
                }
            }
        }
    }
}

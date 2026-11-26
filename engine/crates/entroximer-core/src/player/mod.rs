//! Turns a producer into 48 kHz stereo PCM, with seeking.
//!
//! The player owns the track's [`Timeline`] and the producers filling it. Rendering never blocks:
//! when media is missing it reports [`Status::Buffering`] and asks the coverage policy how to get
//! it (wait for the download, or re-open the source closer to the position). Media that is only
//! on disk is read back ahead of playback, off the thread that renders; right after a seek,
//! rendering reads the block it lands in itself.
//!
//! A player downloads its media as fast as the cache allows, unless told to [stream] it. Then it
//! buffers the way streaming players do, between two marks: each download fetches up to
//! [`PlayerConfig::stream_ahead`] past the playhead and stops, and the next one starts once less
//! than [`PlayerConfig::stream_refill`] is left, long before playback could run out. Streaming
//! takes a source that can be opened anywhere ([`ProducerCaps::time_seek`]).
//!
//! [stream]: StreamControl::stream

mod coverage;
mod read_ahead;

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use symphonia::core::codecs::audio::AudioCodecParameters;
use tokio::runtime::Handle;

pub use coverage::{Coverage, CoverageConfig};
use read_ahead::ReadAhead;

use crate::decode::{DecodeError, Decoder};
use crate::demux::DemuxTask;
use crate::dsp::CHANNELS;
use crate::error::{MediaError, display_chain};
use crate::producer::{Producer, ProducerCaps};
use crate::resample::{ResampleError, Resampler};
use crate::timeline::{
    FetchLimit, Lookup, Packet, Pending, RangeState, ReaderId, RetentionConfig, SeekCheck,
    TICKS_PER_SECOND, Ticks, Timeline, TimelineStats, ticks,
};

/// Output sample rate (Discord's).
pub const SAMPLE_RATE: u32 = 48_000;

/// Preroll used before the codec is known; at least as long as any codec's own preroll.
const DEFAULT_PREROLL: Ticks = TICKS_PER_SECOND / 10;

/// Consecutive undecodable packets replaced by silence before playback fails.
const MAX_DECODE_FAILURES: u32 = 8;

/// The most silence that replaces one undecodable packet: longer than any codec's packets.
const MAX_SILENCE: Ticks = TICKS_PER_SECOND;

#[derive(Clone, Debug)]
pub struct PlayerConfig {
    pub retention: RetentionConfig,
    pub coverage: CoverageConfig,
    /// Producer failures in a row that are retried before playback fails.
    pub max_producer_retries: u32,
    /// Wait before the first retry; doubled for each further one.
    pub retry_backoff: Duration,
    /// How far past the playhead streamed media is fetched; see [`StreamControl::stream`].
    pub stream_ahead: Duration,
    /// A streaming player fetches what follows once less than this is left before playback
    /// reaches it; at most half of `stream_ahead`, so that each request fetches something.
    pub stream_refill: Duration,
}

impl Default for PlayerConfig {
    fn default() -> Self {
        Self {
            retention: RetentionConfig::default(),
            coverage: CoverageConfig::default(),
            max_producer_retries: 4,
            retry_backoff: Duration::from_millis(500),
            // a request a minute or so, each starting with a minute still to play
            stream_ahead: Duration::from_secs(120),
            stream_refill: Duration::from_secs(60),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Playing,
    /// Media is missing; the part of the output that was not rendered should be silence.
    Buffering,
    /// Everything up to the end of the media has been rendered.
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rendered {
    /// Frames written to the start of the output buffer.
    pub frames: usize,
    pub status: Status,
}

#[derive(Debug, thiserror::Error)]
pub enum PlaybackError {
    #[error("the media could not be loaded")]
    Media(#[source] MediaError),
    #[error("the media could not be decoded")]
    Decode(#[source] DecodeError),
    #[error(transparent)]
    Resample(#[from] ResampleError),
    #[error("failed to read cached media")]
    Cache(#[source] io::Error),
}

/// Decoder and resampler, created once the first producer has reported the codec.
struct Pipeline {
    decoder: Decoder,
    resampler: Option<Resampler>,
    preroll: Ticks,
}

impl Pipeline {
    fn new(params: &AudioCodecParameters) -> Result<Self, PlaybackError> {
        let decoder = Decoder::new(params).map_err(PlaybackError::Decode)?;
        let resampler = match decoder.sample_rate() {
            SAMPLE_RATE => None,
            rate => Some(Resampler::new(rate, SAMPLE_RATE)?),
        };
        Ok(Self {
            decoder,
            resampler,
            preroll: Decoder::preroll(params),
        })
    }

    fn reset(&mut self) -> Result<(), PlaybackError> {
        self.decoder.reset().map_err(PlaybackError::Decode)?;
        if let Some(resampler) = &mut self.resampler {
            resampler.reset();
        }
        Ok(())
    }
}

pub struct Player {
    rt: Handle,
    source: Arc<dyn Producer>,
    caps: ProducerCaps,
    /// Taken only when the player is dropped.
    timeline: Option<Arc<Timeline>>,
    /// This player among the timeline's readers.
    reader: ReaderId,
    read_ahead: ReadAhead,
    /// The position at which more was last asked to be read ahead.
    read_ahead_from: Ticks,
    cfg: PlayerConfig,
    /// Live producers; dropping one cancels it.
    producers: Vec<DemuxTask>,
    pipeline: Option<Pipeline>,
    /// Media time of the next packet to decode.
    cursor: Ticks,
    /// Decoded 48 kHz stereo waiting to be rendered.
    pcm: VecDeque<f32>,
    /// Media time just past the last frame in `pcm`; unknown until a packet follows a reset.
    pcm_end: Option<Ticks>,
    /// Pending seek: audio before it is decoded (preroll) but dropped.
    seek_target: Option<Ticks>,
    /// Where playback stops short of the end of the media; see [`Self::set_end_at`].
    end_at: Option<Ticks>,
    decoded: Vec<f32>,
    resampled: Vec<f32>,
    producer_failures: u32,
    /// No producer is opened before this, after a failure.
    retry_after: Option<Instant>,
    decode_failures: u32,
    buffering_since: Option<Instant>,
}

impl std::fmt::Debug for Player {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Player")
            .field("position", &self.position())
            .field("caps", &self.caps)
            .field("producers", &self.producers)
            .field("pipeline", &self.pipeline.as_ref().map(|p| &p.decoder))
            .field("timeline", self.timeline())
            .finish_non_exhaustive()
    }
}

impl Drop for Player {
    /// Players are let go of on the audio thread, or with their mixer locked: freeing the media
    /// a timeline holds, often thousands of packets, is left to the runtime.
    fn drop(&mut self) {
        if let Some(timeline) = self.timeline.take() {
            timeline.remove_reader(self.reader);
            drop(self.rt.spawn(async move { drop(timeline) }));
        }
    }
}

/// What a player downloads, held on after the player is gone: [`Player::from_kept`] plays it
/// again from what was downloaded, loading only what is missing.
#[derive(Clone)]
pub struct Kept {
    source: Arc<dyn Producer>,
    cfg: PlayerConfig,
    timeline: Arc<Timeline>,
}

impl Kept {
    /// The bytes it takes on disk, if the media from `start` to `end` (the end of the media if
    /// `None`) is there; see [`Timeline::on_disk`].
    pub fn size(&self, start: Ticks, end: Option<Ticks>) -> Option<u64> {
        self.timeline.on_disk(start, end)
    }

    /// Keeps the media for playing from `start` to `end` later, out of the cache budget the
    /// tracks playing share, and stops its downloads; see [`Timeline::park`]. `None` unless that
    /// part is on disk.
    pub fn park(&self, start: Ticks, end: Option<Ticks>) -> Option<u64> {
        self.timeline.park(start, end)
    }

    /// Where the media ends, once known.
    pub fn length(&self) -> Option<Ticks> {
        self.timeline.media_end()
    }
}

impl std::fmt::Debug for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kept")
            .field("timeline", &self.timeline)
            .finish_non_exhaustive()
    }
}

/// Switches a player's media between streaming and downloading, from anywhere and at any time:
/// e.g. once the source has said whether it can stream. It does not keep the media.
#[derive(Clone, Debug)]
pub struct StreamControl {
    timeline: Weak<Timeline>,
    /// How far ahead streamed media is fetched; `None` if the source cannot stream.
    ahead: Option<Ticks>,
}

impl StreamControl {
    /// Whether the source can stream: it can be opened anywhere, and is not live (a live source
    /// delivers its media as it happens, and has nothing to fetch ahead).
    pub fn can_stream(&self) -> bool {
        self.ahead.is_some()
    }

    /// Streams the media from now until `until` (for good if `None`), then downloads what is
    /// left. Returns whether it streams: not if the source cannot ([`Self::can_stream`]), or
    /// `until` has passed. A source that turns out not to start where it is opened downloads
    /// instead, which `check` keeps; see [`SeekCheck`].
    pub fn stream(&self, until: Option<Instant>, check: Option<Arc<SeekCheck>>) -> bool {
        let (Some(ahead), Some(timeline)) = (self.ahead, self.timeline.upgrade()) else {
            return false;
        };
        if until.is_some_and(|until| until <= Instant::now())
            || check.as_ref().and_then(|check| check.known()) == Some(false)
        {
            return false;
        }
        timeline.set_fetch_limit(Some(FetchLimit {
            ahead,
            until,
            check,
        }));
        true
    }

    /// Downloads the media as fast as the cache allows, which is what players do unless told to
    /// stream.
    pub fn download(&self) {
        if let Some(timeline) = self.timeline.upgrade() {
            timeline.set_fetch_limit(None);
        }
    }
}

impl Player {
    /// Starts loading `source` at `start` (the beginning if `None`), using the runtime `rt`.
    pub fn new(
        rt: Handle,
        source: Arc<dyn Producer>,
        cfg: PlayerConfig,
        start: Option<Ticks>,
    ) -> Self {
        let timeline = Arc::new(Timeline::new(cfg.retention.clone()));
        Self::reading(rt, source, cfg, timeline, start.unwrap_or(0).max(0))
    }

    /// Plays the same media again from `start` (the beginning if `None`), from what this player
    /// has downloaded: only what is missing is loaded again. Both players keep what they are near.
    pub fn replay(&self, start: Option<Ticks>) -> Self {
        Self::reading(
            self.rt.clone(),
            Arc::clone(&self.source),
            self.cfg.clone(),
            Arc::clone(self.timeline()),
            start.unwrap_or(0).max(0),
        )
    }

    /// What this player downloads, to play again after it is gone.
    pub fn keep(&self) -> Kept {
        Kept {
            source: Arc::clone(&self.source),
            cfg: self.cfg.clone(),
            timeline: Arc::clone(self.timeline()),
        }
    }

    /// Plays kept media from `start` (the beginning if `None`), from what was downloaded.
    pub fn from_kept(rt: Handle, kept: &Kept, start: Option<Ticks>) -> Self {
        Self::reading(
            rt,
            Arc::clone(&kept.source),
            kept.cfg.clone(),
            Arc::clone(&kept.timeline),
            start.unwrap_or(0).max(0),
        )
    }

    fn reading(
        rt: Handle,
        source: Arc<dyn Producer>,
        cfg: PlayerConfig,
        timeline: Arc<Timeline>,
        start: Ticks,
    ) -> Self {
        let caps = source.caps();
        let reader = timeline.add_reader(start);
        let read_ahead = ReadAhead::spawn(&rt, Arc::clone(&timeline), reader);
        let mut player = Self {
            rt,
            source,
            caps,
            timeline: Some(timeline),
            reader,
            read_ahead,
            read_ahead_from: start,
            cfg,
            producers: Vec::new(),
            pipeline: None,
            cursor: 0,
            pcm: VecDeque::new(),
            pcm_end: None,
            seek_target: None,
            end_at: None,
            decoded: Vec::new(),
            resampled: Vec::new(),
            producer_failures: 0,
            retry_after: None,
            decode_failures: 0,
            buffering_since: None,
        };
        player.reposition(start);
        // starts loading what plays first, unless it is buffered or on its way
        if let Some(pending) = player.timeline().pending_at(player.cursor) {
            let plan = coverage::plan(pending, player.cursor, caps, None, &player.cfg.coverage);
            player.apply(plan);
        }
        player
    }

    /// Fills `out` (interleaved stereo) with as many frames as are ready. Never blocks.
    pub fn render(&mut self, out: &mut [f32]) -> Result<Rendered, PlaybackError> {
        let wanted = out.len() / CHANNELS;
        let position = self.position();
        self.timeline().set_playhead(self.reader, position);
        if (position - self.read_ahead_from).abs() >= read_ahead::STEP {
            self.read_ahead_from = position;
            self.read_ahead.moved();
        }
        let status = self.fill(wanted)?;

        let frames = wanted.min(self.pcm.len() / CHANNELS);
        let samples = frames * CHANNELS;
        let (front, back) = self.pcm.as_slices();
        let from_front = samples.min(front.len());
        out[..from_front].copy_from_slice(&front[..from_front]);
        out[from_front..samples].copy_from_slice(&back[..samples - from_front]);
        self.pcm.drain(..samples);

        let status = match status {
            Status::Ended if !self.pcm.is_empty() => Status::Playing,
            status => status,
        };
        self.buffering_since = match status {
            Status::Buffering => Some(self.buffering_since.unwrap_or_else(Instant::now)),
            Status::Playing | Status::Ended => None,
        };
        Ok(Rendered { frames, status })
    }

    /// Jumps to `target`. Instant when it is buffered; otherwise rendering reports
    /// `Buffering` until the media arrives.
    pub fn seek(&mut self, target: Ticks) -> Result<(), PlaybackError> {
        if let Some(pipeline) = &mut self.pipeline {
            pipeline.reset()?;
        }
        self.reposition(target.max(0));
        match self.timeline().pending_at(self.cursor) {
            Some(pending) => self.cover(pending, self.cursor),
            None => Ok(()),
        }
    }

    /// Where playback stops short of the end of the media (`None`: it plays to the end). Its
    /// owner stops rendering there; the player fetches nothing after it ahead of time, so that
    /// media kept on disk up to there plays without loading anything.
    pub fn set_end_at(&mut self, end_at: Option<Ticks>) {
        self.end_at = end_at;
    }

    /// Media time of the next frame `render` will output.
    pub fn position(&self) -> Ticks {
        if let Some(target) = self.seek_target {
            return target;
        }
        match self.pcm_end {
            Some(end) => end - (self.pcm.len() / CHANNELS) as Ticks,
            None => self.cursor,
        }
    }

    pub fn caps(&self) -> ProducerCaps {
        self.caps
    }

    /// What switches this player's media between streaming and downloading. Players playing
    /// the same media ([`Self::replay`], [`Self::from_kept`]) share it.
    pub fn stream_control(&self) -> StreamControl {
        let streams = self.caps.time_seek && !self.caps.live;
        StreamControl {
            timeline: Arc::downgrade(self.timeline()),
            ahead: streams.then(|| ticks(self.cfg.stream_ahead)),
        }
    }

    /// Whether the media streams, rather than downloading; see [`StreamControl::stream`].
    pub fn is_streaming(&self) -> bool {
        self.timeline().is_streaming()
    }

    /// For a player that is not being rendered, e.g. paused, and is to be called regularly: once
    /// its streaming has lapsed (see [`StreamControl::stream`]), starts downloading what follows
    /// the position, while the source still serves it. Playback would only fetch that as it
    /// nears it, which a paused player does not.
    pub fn keep_up(&mut self) {
        if !self.timeline().lapse_fetch_limit(Instant::now()) || !self.caps.time_seek {
            return;
        }
        let Some((_, end, RangeState::Truncated)) = self.timeline().range_at(self.cursor) else {
            return;
        };
        if self.end_at.is_some_and(|end_at| end >= end_at)
            || self.timeline().pending_at(end) != Some(Pending::Gap)
        {
            return;
        }
        self.producers.retain(|p| !p.is_finished());
        let at = (end - ticks(self.cfg.coverage.reopen_lead)).max(0);
        tracing::debug!(at, "streaming lapsed, downloading the rest");
        self.apply(Coverage::Open {
            at: Some(at),
            exclusive: false,
        });
    }

    /// Buffered `(start, end)` intervals.
    pub fn buffered(&self) -> Vec<(Ticks, Ticks)> {
        self.timeline().buffered()
    }

    /// How much media is downloaded from the position on, without a gap.
    pub fn buffered_ahead(&self) -> Ticks {
        let position = self.position();
        self.timeline()
            .range_at(position)
            .map_or(0, |(_, end, _)| end - position)
    }

    /// Length of the media, once a producer has reached its end.
    pub fn media_end(&self) -> Option<Ticks> {
        self.timeline().media_end()
    }

    pub fn cache_stats(&self) -> TimelineStats {
        self.timeline().stats()
    }

    /// When the current stretch of buffering began, if rendering is buffering.
    pub fn buffering_since(&self) -> Option<Instant> {
        self.buffering_since
    }

    /// When buffering began to take longer than its source said it would: `buffering_since`,
    /// or the source's `available_at` if that is later.
    pub fn overdue_since(&self) -> Option<Instant> {
        let since = self.buffering_since?;
        Some(self.source.available_at().map_or(since, |at| at.max(since)))
    }

    /// Blocks until the timeline changes or `timeout` passes; for callers that render offline.
    pub fn wait_for_media(&self, timeout: Duration) {
        self.timeline().wait(timeout);
    }

    /// Clears decoded audio and points the cursor at `target`, minus preroll.
    fn reposition(&mut self, target: Ticks) {
        self.pcm.clear();
        self.pcm_end = None;
        self.seek_target = Some(target);
        let preroll = self
            .pipeline
            .as_ref()
            .map_or(DEFAULT_PREROLL, |p| p.preroll);
        // don't preroll into a gap before the buffered range holding the target
        let earliest = self
            .timeline()
            .range_at(target)
            .map_or(0, |(start, ..)| start);
        self.cursor = (target - preroll).max(earliest);
        self.timeline().set_playhead(self.reader, target);
        self.read_ahead_from = target;
        self.read_ahead.moved();
    }

    fn fill(&mut self, wanted: usize) -> Result<Status, PlaybackError> {
        while self.pcm.len() < wanted * CHANNELS {
            match self
                .timeline()
                .lookup(self.cursor)
                .map_err(PlaybackError::Cache)?
            {
                Lookup::Ready(packet) => {
                    self.cursor = packet.end();
                    self.producer_failures = 0;
                    self.decode(&packet)?;
                }
                Lookup::Pending(pending) => {
                    self.cover(pending, self.cursor)?;
                    return Ok(Status::Buffering);
                }
                Lookup::End => return Ok(Status::Ended),
            }
        }
        self.prefetch()?;
        Ok(Status::Playing)
    }

    fn decode(&mut self, packet: &Packet) -> Result<(), PlaybackError> {
        let pipeline = match self.pipeline {
            Some(ref mut pipeline) => pipeline,
            None => {
                let params = self
                    .timeline()
                    .codec()
                    .expect("producers pin the codec before pushing packets");
                self.pipeline.insert(Pipeline::new(&params)?)
            }
        };

        self.decoded.clear();
        match pipeline.decoder.decode(packet, &mut self.decoded) {
            Ok(_) => self.decode_failures = 0,
            Err(e) if self.decode_failures < MAX_DECODE_FAILURES => {
                self.decode_failures += 1;
                tracing::warn!(
                    pts = packet.pts,
                    error = %display_chain(&e),
                    "replacing undecodable packet with silence"
                );
                // silence at the output rate keeps every later timestamp in place; a corrupt
                // packet may claim any length, and gets no more than a real one could have
                let silence = packet.dur.clamp(0, MAX_SILENCE) as usize;
                self.resampled.clear();
                self.resampled.resize(silence * CHANNELS, 0.0);
                self.append_pcm(packet.pts, Output::Resampled);
                return Ok(());
            }
            Err(e) => return Err(PlaybackError::Decode(e)),
        }

        let output = match &mut pipeline.resampler {
            Some(resampler) => {
                self.resampled.clear();
                resampler.process(&self.decoded, &mut self.resampled);
                Output::Resampled
            }
            None => Output::Decoded,
        };
        self.append_pcm(packet.pts, output);
        Ok(())
    }

    /// Moves freshly decoded audio into `pcm`, dropping what precedes a pending seek target.
    fn append_pcm(&mut self, packet_pts: Ticks, output: Output) {
        let samples = match output {
            Output::Decoded => &self.decoded,
            Output::Resampled => &self.resampled,
        };
        let start = *self.pcm_end.get_or_insert(packet_pts);
        let frames = samples.len() / CHANNELS;
        let skip = self.seek_target.map_or(0, |target| {
            usize::try_from(target - start).unwrap_or(0).min(frames)
        });
        self.pcm.extend(&samples[skip * CHANNELS..]);
        let end = start + frames as Ticks;
        self.pcm_end = Some(end);
        if self.seek_target.is_some_and(|target| end >= target) {
            self.seek_target = None;
        }
    }

    fn cover(&mut self, pending: Pending, t: Ticks) -> Result<(), PlaybackError> {
        self.producers.retain(|p| !p.is_finished());
        let rate = match pending {
            Pending::Frontier { producer, .. } => self.timeline().producer_rate(producer),
            Pending::Opening { .. } | Pending::Gap => None,
        };
        let plan = coverage::plan(pending, t, self.caps, rate, &self.cfg.coverage);
        let Coverage::Open { at, exclusive } = plan else {
            return Ok(());
        };

        if let Some(error) = self.timeline().take_failure() {
            self.producer_failures += 1;
            if self.producer_failures > self.cfg.max_producer_retries {
                return Err(PlaybackError::Media(error));
            }
            // network sources often refuse briefly; back off exponentially before retrying
            let backoff = self
                .cfg
                .retry_backoff
                .saturating_mul(2u32.saturating_pow(self.producer_failures - 1));
            tracing::warn!(
                attempt = self.producer_failures,
                retry_in = ?backoff,
                error = %display_chain(&error),
                "producer failed, retrying"
            );
            self.retry_after = Some(Instant::now() + backoff);
        }
        if self.retry_after.is_some_and(|retry| Instant::now() < retry) {
            return Ok(());
        }
        self.retry_after = None;

        tracing::debug!(
            ?pending,
            t,
            ?rate,
            ?at,
            exclusive,
            "opening producer to cover position"
        );
        self.apply(plan);
        Ok(())
    }

    fn timeline(&self) -> &Arc<Timeline> {
        self.timeline
            .as_ref()
            .expect("taken only when the player is dropped")
    }

    fn apply(&mut self, plan: Coverage) {
        if let Coverage::Open { at, exclusive } = plan {
            if exclusive {
                self.producers.clear();
            }
            self.producers.push(DemuxTask::spawn(
                &self.rt,
                Arc::clone(self.timeline()),
                Arc::clone(&self.source),
                at,
            ));
        }
    }

    /// Starts filling the gap after an interrupted range before playback reaches it.
    /// See [`PlayerConfig::stream_refill`].
    fn stream_refill(&self) -> Ticks {
        ticks(self.cfg.stream_refill).min(ticks(self.cfg.stream_ahead) / 2)
    }

    fn prefetch(&mut self) -> Result<(), PlaybackError> {
        if !self.caps.time_seek {
            return Ok(());
        }
        let Some((_, end, RangeState::Truncated)) = self.timeline().range_at(self.cursor) else {
            return Ok(());
        };
        // playback stops before the gap
        if self.end_at.is_some_and(|end_at| end >= end_at) {
            return Ok(());
        }
        // a stream refills long before it would run out; a download only fills the gap after an
        // interruption (a seek) shortly before it is reached
        let left = end - self.cursor;
        let due = left <= ticks(self.cfg.coverage.prefetch)
            || (left <= self.stream_refill() && self.timeline().is_streaming());
        if !due {
            return Ok(());
        }
        match self.timeline().pending_at(end) {
            Some(pending @ Pending::Gap) => self.cover(pending, end),
            _ => Ok(()),
        }
    }
}

/// Which scratch buffer holds the 48 kHz output of the last decode.
#[derive(Clone, Copy, Debug)]
enum Output {
    Decoded,
    Resampled,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn player_can_move_to_an_audio_thread() {
        fn assert_send<T: Send>() {}
        assert_send::<Player>();
    }
}

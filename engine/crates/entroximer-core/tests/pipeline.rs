//! End-to-end tests of producers, the timeline, decoding and seeking on real Opus/WebM media.
//!
//! The fixture is a 60 s tone whose frequency is `200 + 10 * second` Hz, so measuring the
//! frequency of the rendered audio tells which second of the media is playing. Requires ffmpeg
//! with libopus (the engine needs ffmpeg at runtime anyway).

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use entroximer_core::demux::inspect;
use entroximer_core::error::display_chain;
use entroximer_core::player::{CoverageConfig, Player, PlayerConfig, Status};
use entroximer_core::producer::file::FileProducer;
use entroximer_core::producer::growing_file::GrowingFileProducer;
use entroximer_core::producer::process::{ProcessProducer, ProcessSpec};
use entroximer_core::producer::{Producer, ProducerCaps, TimestampMode};
use entroximer_core::timeline::{SeekCheck, SpillConfig, TICKS_PER_SECOND, Ticks};

mod common;
use common::{BLOCK_FRAMES, FIXTURE_SECONDS, assert_playing_second, at, fixture};

/// ffmpeg streaming the fixture at real-time speed, like a network download would.
fn throttled(time_seek: bool) -> impl Producer {
    ffmpeg_source(time_seek, true, None)
}

/// ffmpeg reading the fixture as fast as it can from wherever it is opened, counting its opens.
fn seekable(opens: &Arc<AtomicU32>) -> impl Producer {
    ffmpeg_source(true, false, Some(Arc::clone(opens)))
}

fn ffmpeg_source(time_seek: bool, realtime: bool, opens: Option<Arc<AtomicU32>>) -> impl Producer {
    let input = fixture().to_string_lossy().into_owned();
    ProcessProducer::new(
        ProducerCaps {
            time_seek,
            live: false,
        },
        Some("mkv".into()),
        move |start| {
            if let Some(opens) = &opens {
                opens.fetch_add(1, Ordering::SeqCst);
            }
            let mut spec = ProcessSpec::new("ffmpeg").args(["-nostdin", "-loglevel", "error"]);
            if realtime {
                spec = spec.arg("-re");
            }
            // `-ss 0` would drop the Opus pre-skip packet, which starts before zero
            if let Some(start) = start.filter(|&t| time_seek && t > 0) {
                spec = spec
                    .arg("-ss")
                    .arg(format!("{:.3}", start as f64 / TICKS_PER_SECOND as f64));
            }
            let spec = spec
                .args(["-copyts", "-i", &input])
                .args(["-c", "copy", "-f", "matroska", "pipe:1"]);
            (spec, TimestampMode::Absolute)
        },
    )
}

/// Declared after the player so the runtime outlives it.
struct Harness {
    player: Player,
    _spill: tempfile::TempDir,
    _rt: tokio::runtime::Runtime,
}

impl Harness {
    fn new(producer: impl Producer) -> Self {
        Self::with_config(producer, PlayerConfig::default())
    }

    fn with_config(producer: impl Producer, mut cfg: PlayerConfig) -> Self {
        // `RUST_LOG=entroximer_core=debug cargo test` shows producer and coverage decisions
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_test_writer()
            .try_init();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let spill = tempfile::tempdir().unwrap();
        cfg.retention.spill = Some(SpillConfig {
            dir: spill.path().to_owned(),
            ..SpillConfig::default()
        });
        let player = Player::new(rt.handle().clone(), Arc::new(producer), cfg, None);
        Self {
            player,
            _spill: spill,
            _rt: rt,
        }
    }

    /// Renders exactly `seconds` of audio, waiting for media like an offline renderer would.
    fn render(&mut self, seconds: f64) -> Vec<f32> {
        let wanted = (seconds * 48_000.0).round() as usize;
        let mut out = Vec::with_capacity(wanted * 2);
        let mut block = vec![0.0; BLOCK_FRAMES * 2];
        let deadline = Instant::now() + Duration::from_secs(30);
        while out.len() < wanted * 2 {
            let want = (wanted - out.len() / 2).min(BLOCK_FRAMES);
            let rendered = self.player.render(&mut block[..want * 2]).unwrap();
            out.extend_from_slice(&block[..rendered.frames * 2]);
            match rendered.status {
                Status::Playing => {}
                Status::Buffering => self.player.wait_for_media(Duration::from_millis(50)),
                Status::Ended => panic!("media ended after {} frames", out.len() / 2),
            }
            assert!(Instant::now() < deadline, "rendering stalled");
        }
        out
    }

    fn render_to_end(&mut self) -> usize {
        let mut block = vec![0.0; BLOCK_FRAMES * 2];
        let mut frames = 0;
        loop {
            let rendered = self.player.render(&mut block).unwrap();
            frames += rendered.frames;
            match rendered.status {
                Status::Playing => {}
                Status::Buffering => self.player.wait_for_media(Duration::from_millis(50)),
                Status::Ended => return frames,
            }
        }
    }

    /// Waits until the download stops growing, e.g. at the fetch limit, and returns what is
    /// buffered then.
    fn wait_until_settled(&self) -> Vec<(Ticks, Ticks)> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut buffered = self.player.buffered();
        loop {
            std::thread::sleep(Duration::from_millis(300));
            let now = self.player.buffered();
            if now == buffered && !now.is_empty() {
                return now;
            }
            buffered = now;
            assert!(Instant::now() < deadline, "the download did not settle");
        }
    }

    fn wait_until_fully_buffered(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.player.media_end().is_none() {
            assert!(Instant::now() < deadline, "download did not finish");
            self.player.wait_for_media(Duration::from_millis(50));
        }
    }
}

#[test]
fn decodes_the_whole_file_from_a_forward_only_stream() {
    let mut h = Harness::new(FileProducer {
        path: fixture().to_owned(),
    });
    let first = h.render(10.5);
    assert_playing_second(&first[at(10.3) as usize * 2..], 10.3);

    let total = at(10.5) as usize + h.render_to_end();
    let expected = (FIXTURE_SECONDS * TICKS_PER_SECOND) as usize;
    assert!(
        total.abs_diff(expected) < 960,
        "rendered {total} frames, expected about {expected}"
    );
}

#[test]
fn seeks_within_buffered_audio_are_instant_and_exact() {
    let mut h = Harness::new(FileProducer {
        path: fixture().to_owned(),
    });
    h.wait_until_fully_buffered();

    for second in [30.3, 5.3, 57.3] {
        h.player.seek(at(second)).unwrap();
        assert_eq!(h.player.position(), at(second));
        let started = Instant::now();
        let audio = h.render(0.2);
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_playing_second(&audio, second);
        assert_eq!(h.player.position(), at(second + 0.2));
    }
}

#[test]
fn a_replay_plays_from_what_was_downloaded() {
    let opens = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let producer = ProcessProducer::new(ProducerCaps::default(), Some("webm".into()), {
        let opens = Arc::clone(&opens);
        let path = fixture().to_string_lossy().into_owned();
        move |_| {
            opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (ProcessSpec::new("cat").arg(&path), TimestampMode::Absolute)
        }
    });
    let mut h = Harness::new(producer);
    h.wait_until_fully_buffered();
    h.player.seek(at(55.0)).unwrap();
    h.render(1.0);

    // the replay outlives the player it came from, as a repeated track does
    let replay = h.player.replay(None);
    drop(std::mem::replace(&mut h.player, replay));
    let audio = h.render(10.5);
    assert_playing_second(&audio[at(0.3) as usize * 2..at(0.5) as usize * 2], 0.3);
    assert_playing_second(&audio[at(10.3) as usize * 2..], 10.3);
    assert_eq!(
        opens.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the media was loaded again"
    );
}

#[test]
fn far_seek_reopens_a_time_seekable_source() {
    let mut h = Harness::new(throttled(true));
    h.render(0.5);

    h.player.seek(at(40.3)).unwrap();
    let started = Instant::now();
    let audio = h.render(0.2);
    // waiting for a real-time download would take ~40 s
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
    assert_playing_second(&audio, 40.3);
    assert_eq!(
        h.player.buffered().len(),
        2,
        "expected the start and the re-opened range"
    );
}

/// Streams only this far ahead, refilling with 7.5 s left, so that the fixture takes a few
/// requests.
fn streaming_config() -> PlayerConfig {
    PlayerConfig {
        stream_ahead: Duration::from_secs(15),
        coverage: CoverageConfig {
            prefetch: Duration::from_secs(1),
            ..CoverageConfig::default()
        },
        ..PlayerConfig::default()
    }
}

#[test]
fn streamed_media_is_fetched_only_ahead_of_playback() {
    let opens = Arc::new(AtomicU32::new(0));
    let mut h = Harness::with_config(seekable(&opens), streaming_config());
    assert!(h.player.stream_control().stream(None, None));
    assert!(h.player.is_streaming());

    let buffered = h.wait_until_settled();
    assert_eq!(buffered.len(), 1);
    let ahead = buffered[0].1;
    assert!(
        (at(15.0)..at(16.0)).contains(&ahead),
        "fetched up to {ahead}"
    );
    assert_eq!(h.player.media_end(), None);

    // nothing more is fetched while more than the refill mark (7.5 s) is left
    h.render(6.0);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    // below it, what follows is fetched long before playback runs out, and joins what is there
    h.render(2.0);
    let buffered = h.wait_until_settled();
    assert_eq!(opens.load(Ordering::SeqCst), 2);
    assert_eq!(buffered.len(), 1, "{buffered:?}");
    assert!(
        (at(22.5)..at(24.0)).contains(&buffered[0].1),
        "fetched up to {}",
        buffered[0].1
    );

    let audio = h.render(22.5);
    assert_playing_second(&audio[at(7.3) as usize * 2..at(7.5) as usize * 2], 15.3);
    assert_playing_second(&audio[at(22.3) as usize * 2..], 30.3);
    let buffered = h.wait_until_settled();
    assert_eq!(buffered.len(), 1, "{buffered:?}");
    // between the marks: at least 7.5 s ahead of playback, at most 15 s
    let ahead = buffered[0].1;
    assert!(
        (at(37.5)..at(46.5)).contains(&ahead),
        "fetched up to {ahead}"
    );
    assert!(opens.load(Ordering::SeqCst) >= 3);

    // and it plays to the end like downloaded media
    let total = at(30.5) as usize + h.render_to_end();
    let expected = (FIXTURE_SECONDS * TICKS_PER_SECOND) as usize;
    assert!(
        total.abs_diff(expected) < 960,
        "rendered {total} frames, expected about {expected}"
    );
}

#[test]
fn a_stream_that_is_not_played_downloads_the_rest_once_streaming_lapses() {
    let opens = Arc::new(AtomicU32::new(0));
    let mut h = Harness::with_config(seekable(&opens), streaming_config());
    let lapses = Instant::now() + Duration::from_secs(1);
    assert!(h.player.stream_control().stream(Some(lapses), None));
    h.wait_until_settled();
    h.player.keep_up();
    assert_eq!(opens.load(Ordering::SeqCst), 1, "it waits until it lapses");

    std::thread::sleep(lapses.saturating_duration_since(Instant::now()));
    assert!(!h.player.is_streaming());
    assert_eq!(h.player.media_end(), None, "nothing fetches by itself");
    h.player.keep_up();
    h.wait_until_fully_buffered();
    assert_eq!(h.player.buffered().len(), 1);
    assert_eq!(opens.load(Ordering::SeqCst), 2);

    // a stream for what is already over downloads
    assert!(!h.player.stream_control().stream(Some(Instant::now()), None));
    assert!(!h.player.is_streaming());
}

#[test]
fn a_stream_whose_source_ignores_where_it_is_opened_downloads_instead() {
    // claims to start anywhere, but always sends the media from its beginning, as a server
    // that ignores range requests does
    let path = fixture().to_string_lossy().into_owned();
    let caps = ProducerCaps {
        time_seek: true,
        live: false,
    };
    let producer = ProcessProducer::new(caps, Some("webm".into()), move |_| {
        (ProcessSpec::new("cat").arg(&path), TimestampMode::Absolute)
    });
    let cfg = PlayerConfig {
        stream_ahead: Duration::from_secs(50),
        ..PlayerConfig::default()
    };
    let mut h = Harness::with_config(producer, cfg);
    let check = Arc::new(SeekCheck::new());
    assert!(
        h.player
            .stream_control()
            .stream(None, Some(Arc::clone(&check)))
    );
    h.wait_until_settled();
    assert_eq!(check.known(), None);

    // the producer for what follows starts from the beginning, and carries on to the end
    let audio = h.render(45.5);
    assert_playing_second(&audio[at(45.3) as usize * 2..], 45.3);
    h.wait_until_fully_buffered();
    assert_eq!(check.known(), Some(false));
    assert!(!h.player.is_streaming());
    assert_eq!(h.player.buffered().len(), 1);

    // the source is known now: it downloads from the start next time
    assert!(!h.player.stream_control().stream(None, Some(check)));
}

#[test]
fn only_sources_that_can_start_anywhere_stream() {
    let h = Harness::new(FileProducer {
        path: fixture().to_owned(),
    });
    let control = h.player.stream_control();
    assert!(!control.can_stream());
    assert!(!control.stream(None, None));
    assert!(!h.player.is_streaming());
}

#[test]
fn near_seek_waits_for_the_download() {
    let mut h = Harness::new(throttled(true));
    h.render(0.2);

    h.player.seek(at(1.3)).unwrap();
    let audio = h.render(0.2);
    assert_playing_second(&audio, 1.3);
    assert_eq!(
        h.player.buffered().len(),
        1,
        "no second producer was needed"
    );
}

#[test]
fn forward_only_source_waits_instead_of_restarting() {
    let mut h = Harness::new(throttled(false));
    h.player.seek(at(2.3)).unwrap();
    let audio = h.render(0.2);
    assert_playing_second(&audio, 2.3);
    let buffered = h.player.buffered();
    assert_eq!(buffered.len(), 1);
    assert!(
        buffered[0].0 <= at(0.01),
        "the only range starts at the beginning"
    );
}

#[test]
fn failing_source_is_retried_then_reported_with_its_own_error() {
    let attempts = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let producer = ProcessProducer::new(ProducerCaps::default(), None, {
        let attempts = Arc::clone(&attempts);
        move |_| {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let fail =
                ProcessSpec::new("sh").args(["-c", "echo 'HTTP Error 403: Forbidden' >&2; exit 3"]);
            (fail, TimestampMode::Absolute)
        }
    });
    let cfg = PlayerConfig {
        max_producer_retries: 2,
        retry_backoff: Duration::from_millis(20),
        ..PlayerConfig::default()
    };
    let mut h = Harness::with_config(producer, cfg);

    let mut block = vec![0.0; BLOCK_FRAMES * 2];
    let deadline = Instant::now() + Duration::from_secs(10);
    let error = loop {
        match h.player.render(&mut block) {
            Ok(rendered) => assert_eq!(rendered.status, Status::Buffering),
            Err(e) => break e,
        }
        assert!(Instant::now() < deadline, "the failure was never reported");
        h.player.wait_for_media(Duration::from_millis(10));
    };
    let message = display_chain(&error);
    assert!(
        message.contains("403"),
        "the producer's error is lost: {message}"
    );
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "first try plus two retries"
    );
}

/// The harness renders outside the runtime, as songbird's mixer thread does: a source that
/// starts its process as it is opened must be opened on the runtime, the first time and again
/// after a failure.
#[test]
fn a_source_that_spawns_as_it_opens_is_opened_and_retried_off_the_rendering_thread() {
    let work = tempfile::tempdir().unwrap();
    let attempts = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let producer = GrowingFileProducer::new(
        work.path().to_owned(),
        ProducerCaps::default(),
        Some("webm".into()),
        {
            let attempts = Arc::clone(&attempts);
            let media = fixture().to_owned();
            move |_, dir: &Path| {
                let first = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
                let script = if first {
                    "echo 'HTTP Error 403: Forbidden' >&2; exit 3".to_owned()
                } else {
                    format!(
                        "cp '{}' '{}'",
                        media.display(),
                        dir.join("media.webm").display()
                    )
                };
                (
                    ProcessSpec::new("sh").arg("-c").arg(script),
                    TimestampMode::Absolute,
                )
            }
        },
    );
    let cfg = PlayerConfig {
        retry_backoff: Duration::from_millis(20),
        ..PlayerConfig::default()
    };
    let mut h = Harness::with_config(producer, cfg);

    let audio = h.render(0.5);
    assert_playing_second(&audio[at(0.3) as usize * 2..], 0.3);
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// Media kept for playing later is on disk only. Played at a pace playback could have, it is
/// read back ahead of the rendering thread, which never reads the disk itself.
#[test]
fn media_on_disk_is_read_back_ahead_of_the_rendering_thread() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let spill = tempfile::tempdir().unwrap();
    let mut cfg = PlayerConfig::default();
    cfg.retention.spill = Some(SpillConfig {
        dir: spill.path().to_owned(),
        ..SpillConfig::default()
    });
    let source = Arc::new(FileProducer {
        path: fixture().to_owned(),
    });
    let downloading = Player::new(rt.handle().clone(), source, cfg, None);
    let deadline = Instant::now() + Duration::from_secs(30);
    while downloading.media_end().is_none() {
        assert!(Instant::now() < deadline, "download did not finish");
        downloading.wait_for_media(Duration::from_millis(50));
    }
    let kept = downloading.keep();
    drop(downloading);
    kept.park(0, None).expect("all of it is on disk");

    // a player made ahead of its turn, as a queue's next track is: by the time it plays, what
    // it plays first has been read back
    let mut player = Player::from_kept(rt.handle().clone(), &kept, Some(at(20.0)));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut in_ram = 0;
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let now_in_ram = player.cache_stats().memory_bytes;
        if now_in_ram > 0 && now_in_ram == in_ram {
            break;
        }
        in_ram = now_in_ram;
        assert!(Instant::now() < deadline, "nothing was read ahead");
    }

    let audio = play_paced(&mut player, 8.5);
    assert_playing_second(&audio[at(8.3) as usize * 2..], 28.3);
    assert_eq!(player.cache_stats().disk_lookups, 0);

    // a seek is not foreseen: rendered right away, it reads the block it lands in, and the one
    // before it when its preroll is there, unless reading ahead got to them first
    player.seek(at(50.0)).unwrap();
    let audio = play_paced(&mut player, 3.5);
    assert_playing_second(&audio[at(3.3) as usize * 2..], 53.3);
    assert!(player.cache_stats().disk_lookups <= 2);
}

/// Renders `seconds` of buffered media ten times as fast as they would play.
fn play_paced(player: &mut Player, seconds: f64) -> Vec<f32> {
    let mut audio = Vec::new();
    let mut block = vec![0.0; BLOCK_FRAMES * 2];
    while audio.len() < at(seconds) as usize * 2 {
        let rendered = player.render(&mut block).unwrap();
        assert_eq!(rendered.status, Status::Playing);
        audio.extend_from_slice(&block[..rendered.frames * 2]);
        std::thread::sleep(Duration::from_millis(2));
    }
    audio
}

#[test]
fn inspecting_finds_the_length_and_tags_and_refuses_what_does_not_play() {
    let facts = inspect(std::fs::File::open(fixture()).unwrap(), Some("webm")).unwrap();
    let expected = FIXTURE_SECONDS * TICKS_PER_SECOND;
    assert!(
        facts.length.abs_diff(expected) < 1920,
        "{} ticks, expected about {expected}",
        facts.length
    );

    let tagged = Path::new(env!("CARGO_TARGET_TMPDIR")).join("tagged.mp3");
    let status = Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=2"])
        .args([
            "-metadata",
            "title=Doorbell",
            "-metadata",
            "artist=Front door",
        ])
        .args(["-c:a", "libmp3lame"])
        .arg(&tagged)
        .status()
        .expect("ffmpeg must be installed to run these tests");
    assert!(status.success());
    let facts = inspect(std::fs::File::open(&tagged).unwrap(), None).unwrap();
    assert_eq!(facts.title.as_deref(), Some("Doorbell"));
    assert_eq!(facts.artist.as_deref(), Some("Front door"));
    assert!(!facts.has_cover);
    assert!(
        facts.length.abs_diff(2 * TICKS_PER_SECOND) < 4800,
        "{}",
        facts.length
    );

    let text = std::io::Cursor::new(b"definitely not audio, only words".repeat(100));
    assert!(inspect(text, None).is_err());
}

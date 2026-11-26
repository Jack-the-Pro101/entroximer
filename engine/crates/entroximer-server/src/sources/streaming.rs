//! Whether a track's media can stream: be fetched a little ahead of playback, from wherever
//! playback is, instead of downloaded whole (see `entroximer_core::player::StreamControl`).
//!
//! That takes a producer that can be opened anywhere, cheaply. Files on the engine's host and HLS
//! playlists can be; a pipe from yt-dlp, a SABR download and a live stream cannot. A media URL
//! can if its server answers range requests. Sources often tell: yt-dlp downloads the formats of
//! servers that do in chunks (YouTube's, for one), and a link's server answers the range request
//! the `http` provider sends it as it loads. A media URL that nothing tells about is assumed to
//! stream, and its first download tells: if the producer opened where it stopped starts from the
//! beginning instead, the track downloads from there on, and keeps that verdict for whenever it
//! plays again. So finding out costs no request of its own, and at worst downloads the media's
//! first stream buffer (two minutes by default) twice.

use std::sync::Arc;

use entroximer_core::timeline::SeekCheck;

/// Whether a track's media can stream.
#[derive(Clone, Debug)]
pub enum StreamSupport {
    /// It can: a file, an HLS playlist, a URL whose server is known to answer range requests.
    Yes,
    /// It cannot: a pipe, a SABR download, a live stream, or a server that ignores ranges.
    No,
    /// It is assumed to, until streaming it finds out; the check keeps what it found.
    Assumed(Arc<SeekCheck>),
}

impl StreamSupport {
    /// For media nothing has told about yet.
    pub fn assumed() -> Self {
        Self::Assumed(Arc::new(SeekCheck::new()))
    }
}

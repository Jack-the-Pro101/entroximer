//! Whether tracks prefer to stream, and the options a query gives the tracks it finds.

use super::*;
use crate::api::protocol::Times;
use crate::node::player::loading::Found;

const HALF: Millis = Millis(500);

fn query(options: Value) -> TrackSelector {
    let mut selector = serde_json::json!({ "query": "ytsearch:tones" });
    selector
        .as_object_mut()
        .unwrap()
        .extend(options.as_object().unwrap().clone());
    serde_json::from_value(selector).unwrap()
}

/// What `selector`, queued, turns into once its query found `tracks`.
fn queue_loaded(h: &Harness, selector: &TrackSelector, tracks: Vec<Track>) -> Vec<QueueItem> {
    let item = h.node.queue_item(selector).unwrap();
    let found = Found {
        tracks,
        ..Found::default()
    }
    .with_times(Times::of(&item.track))
    .unwrap();
    let mut state = h.player.state();
    // with the state locked, nothing starts loading the query meanwhile
    state.queue.add(vec![item.clone()], None);
    h.player.loaded(&mut state, &h.node, &item, found);
    state.queue.page(0, 10)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_querys_items_give_the_tracks_it_finds_their_options() {
    let h = Harness::new(Duration::from_secs(1)).await;
    let tracks = h.tones(&["one", "two", "three"]).await;
    let selector = query(serde_json::json!({
        "startTime": 100,
        "items": [
            { "index": 0, "startTime": 500 },
            { "index": 2, "startTime": 700, "endTime": 1500, "preferStream": false },
            { "index": 9, "startTime": 900 },
        ],
    }));
    let item = h.node.queue_item(&selector).unwrap();
    assert_eq!(
        item.track.start_time,
        Some(HALF),
        "the stand-in shows the first track's"
    );

    let items = queue_loaded(&h, &selector, tracks);
    let options: Vec<_> = items
        .iter()
        .map(|item| {
            (
                item.track.start_time,
                item.track.end_time,
                item.track.prefer_stream,
            )
        })
        .collect();
    assert_eq!(
        options,
        [
            (Some(HALF), None, None),
            (None, None, None),
            (Some(Millis(700)), Some(Millis(1500)), Some(false)),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_querys_preference_applies_to_every_track_unless_an_item_says_otherwise() {
    let h = Harness::new(Duration::from_secs(1)).await;
    let tracks = h.tones(&["one", "two", "three"]).await;
    let selector = query(serde_json::json!({
        "preferStream": false,
        "items": [{ "index": 1, "preferStream": true }],
    }));
    let preferences: Vec<_> = queue_loaded(&h, &selector, tracks)
        .iter()
        .map(|item| item.track.prefers_stream())
        .collect();
    assert_eq!(preferences, [false, true, false]);
}

#[tokio::test(flavor = "multi_thread")]
async fn items_that_make_no_sense_are_refused() {
    let h = Harness::new(Duration::from_secs(1)).await;
    let refused = |options: Value| h.node.queue_item(&query(options)).unwrap_err().message;
    let twice = refused(serde_json::json!({ "items": [{ "index": 1 }, { "index": 1 }] }));
    assert!(twice.contains("index 1 more than once"), "{twice}");
    let backwards = refused(serde_json::json!({
        "items": [{ "index": 3, "startTime": 2000, "endTime": 1000 }],
    }));
    assert!(backwards.contains("before endTime"), "{backwards}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_track_played_without_preferring_to_stream_says_so() {
    let mut h = Harness::new(Duration::from_secs(1)).await;
    let track = h.tones(&["a"]).await.remove(0);
    let update: PlayerUpdate = serde_json::from_value(serde_json::json!({
        "guildId": "2",
        "track": { "encoded": track.encoded, "preferStream": false },
    }))
    .unwrap();
    let info = h.player.update(&h.node, update).await.unwrap();
    h.names.insert(info.item_id.unwrap(), "a".into());
    let playing = info.track.unwrap();
    assert_eq!(playing.prefer_stream, Some(false));
    let json = serde_json::to_value(&playing).unwrap();
    assert_eq!(json["preferStream"], false);
    assert!(!h.player.deck().current().unwrap().player.is_streaming());
    h.events_until("start").await;

    // preferring to stream is the default, and does not show
    let json =
        serde_json::to_value(tracks::to_track(tracks::decode(&track.encoded).unwrap())).unwrap();
    assert!(json.get("preferStream").is_none());
}

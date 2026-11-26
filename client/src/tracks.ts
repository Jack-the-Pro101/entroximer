import type { ItemOptions } from "./generated/ItemOptions.js";
import type { Track } from "./generated/Track.js";
import type { TrackSelector } from "./generated/TrackSelector.js";
import type { JsonValue } from "./generated/serde_json/JsonValue.js";
import { parseLinkTimes } from "./times.js";
import { whole } from "./units.js";

/**
 * A track to play: one from `load` or `search`, or a URL, search (`ytsearch:...`) or path for
 * the engine to load.
 */
export type Playable = Track | string;

/** How a selector names its track, beyond the track itself. */
export interface SelectorOptions {
  /** Replaces the track's own. */
  userData?: JsonValue | undefined;
  /** The index of the track a playlist query starts from. */
  startIndex?: number | undefined;
  /** Replaces the link's or the track's own start time; `null` (or 0) plays from the beginning. */
  startTime?: number | null | undefined;
  /** Replaces the link's or the track's own end time; `null` plays to the end. */
  endTime?: number | null | undefined;
  /**
   * Whether to stream the track where its source allows (the engine fetches it a little ahead
   * of playback instead of downloading it whole); replaces the track's own. True if absent. For
   * a query, it applies to every track found, unless `items` say otherwise.
   */
  preferStream?: boolean | undefined;
  /**
   * For a query: options of single tracks it finds, by their index among them (0 is the first,
   * the one a playlist starts from), in place of the ones above. Ignored for a loaded track.
   */
  items?: readonly TrackItemOptions[] | undefined;
}

/** Options of one of the tracks a query finds; times in milliseconds. */
export interface TrackItemOptions {
  /** Counted from 0 among the tracks found: for a playlist, from its `startIndex`. */
  index: number;
  startTime?: number | undefined;
  endTime?: number | undefined;
  preferStream?: boolean | undefined;
}

/**
 * How the protocol names `track`. A query's link gives its times (see `parseLinkTimes`), a
 * track has its own; the options' replace both.
 */
export function selector(track: Playable, options: SelectorOptions = {}): TrackSelector {
  const data = options.userData ?? (typeof track === "string" ? undefined : track.userData);
  let base: TrackSelector;
  let own: { startTime?: number | undefined; endTime?: number | undefined; preferStream?: boolean | undefined };
  if (typeof track === "string") {
    const link = parseLinkTimes(track);
    const { startIndex, items } = options;
    base = {
      query: link.query,
      ...(startIndex === undefined ? {} : { startIndex: whole(startIndex) }),
      ...(items === undefined || items.length === 0 ? {} : { items: items.map(itemOptions) }),
    };
    own = link;
  } else {
    base = { encoded: track.encoded };
    own = track;
  }
  const startTime = options.startTime === undefined ? own.startTime : options.startTime;
  const endTime = options.endTime === undefined ? own.endTime : options.endTime;
  const preferStream = options.preferStream ?? own.preferStream;
  return {
    ...base,
    ...(startTime == null || startTime <= 0 ? {} : { startTime: whole(startTime) }),
    ...(endTime == null ? {} : { endTime: whole(endTime) }),
    ...(preferStream === false ? { preferStream } : {}),
    ...(data === undefined ? {} : { userData: data }),
  };
}

function itemOptions(item: TrackItemOptions): ItemOptions {
  return {
    index: whole(item.index),
    ...(item.startTime === undefined ? {} : { startTime: whole(item.startTime) }),
    ...(item.endTime === undefined ? {} : { endTime: whole(item.endTime) }),
    ...(item.preferStream === undefined ? {} : { preferStream: item.preferStream }),
  };
}

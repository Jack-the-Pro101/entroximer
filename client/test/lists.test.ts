import { expect, test } from "bun:test";

import { parseQueries } from "../src/index.js";
import { selector } from "../src/tracks.js";

test("lists of queries keep their order and leave out blanks and comments", () => {
  const text = "https://youtu.be/I-sH53vXP2A\r\n\n  # Spotify next\n https://open.spotify.com/track/abc \nscsearch:fallen kingdom\n";
  expect(parseQueries(text)).toEqual([
    "https://youtu.be/I-sH53vXP2A",
    "https://open.spotify.com/track/abc",
    "scsearch:fallen kingdom",
  ]);
  expect(parseQueries(" \n# nothing\n")).toEqual([]);
});

test("a start index goes with queries only", () => {
  expect(selector("https://example.com/list", { userData: { by: "me" }, startIndex: 4.6 })).toEqual({
    query: "https://example.com/list",
    startIndex: 5,
    userData: { by: "me" },
  });
  expect(selector("ytsearch:x")).toEqual({ query: "ytsearch:x" });
  const track = { encoded: "abc", info: {} as never };
  expect(selector(track, { startIndex: 3 })).toEqual({ encoded: "abc" });
});

test("selectors carry the stream preference and a query's item options", () => {
  expect(selector("https://example.com/list", { preferStream: false })).toEqual({
    query: "https://example.com/list",
    preferStream: false,
  });
  // streaming is the default, so preferring it says nothing
  expect(selector("ytsearch:x", { preferStream: true })).toEqual({ query: "ytsearch:x" });
  expect(
    selector("https://example.com/list", {
      items: [{ index: 0, startTime: 1_000.4 }, { index: 2.2, preferStream: false, endTime: 5_000 }],
    }),
  ).toEqual({
    query: "https://example.com/list",
    items: [
      { index: 0, startTime: 1_000 },
      { index: 2, endTime: 5_000, preferStream: false },
    ],
  });
  const track = {
    encoded: "abc",
    info: {} as never,
    preferStream: false,
  };
  expect(selector(track)).toEqual({ encoded: "abc", preferStream: false });
  expect(selector(track, { preferStream: true, items: [{ index: 0 }] })).toEqual({ encoded: "abc" });
});

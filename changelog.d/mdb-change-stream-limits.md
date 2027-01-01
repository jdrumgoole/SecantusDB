### `secantusd-mdb`: a change stream no longer drops or hides events

Three faults in change streams could cost a client events without an error.
A `$match` before `$changeStreamSplitLargeEvent` dropped every piece of a split
event but the first. A batch of events too large to send failed, and the stream
then carried on after them. And when a stage of the pipeline failed on an
event, the event was sent as if the stage were not there. All now answer as
MongoDB 8.2 does: the pieces all arrive, a batch stops before 16 MB, and a
failing stage ends the stream with its error.

An event over the 16 MB document limit now ends the stream with error 10334
(`BSONObjectTooLarge`) instead of being sent. A pipeline that ends in
`$changeStreamSplitLargeEvent` receives it in pieces, as before.

#### Added

- `serverStatus`: `metrics.changeStreams.largeEventsSplit` and
  `largeEventsFailed`.

#### Fixed

- `$changeStreamSplitLargeEvent` splits what the stages before it pass on. It
  split the event before they ran, so one they enlarged was not split, and one
  they made small enough was.
- An event is split when it passes 16 MB + 8 KB with its resume token, and its
  pieces are filled to the same limit, to the byte as on MongoDB. The limit was
  8 KB lower.
- A stream opened with a small `batchSize` over a collection dropped since
  ended with the first batch, and the events it had left over were lost.
- A stream whose last event exactly fills a batch stays open for one more,
  empty `getMore`, which ends it.
- The resume token sent with the batch before a failure could point past the
  event the stream failed on, so that a client resuming there skipped it.
- The token sent with a batch smaller than asked for now moves past the writes
  the stream filtered out, and the one sent with a full batch does not.
- A storage error while reading a change stream is reported. It was taken for
  a batch without events.
- `$concat`, `$replaceAll` and `$replaceOne` refuse to make a string of 16 MB
  or more (error 10334).

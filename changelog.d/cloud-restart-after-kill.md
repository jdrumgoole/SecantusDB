### Agent cloud: a gateway starts at once after one that was killed

#### Fixed

- A gateway started just after another was killed could refuse to start,
  because that one's idle database processes were still writing in the
  directories it had to remove. Those processes also filled the log with
  storage-engine errors about missing files. The new gateway now ends them
  before it removes anything.

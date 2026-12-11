### secantus-pgwire builds under `-D warnings` on current rustls

`rustls` deprecated `ServerConfig::builder()` and `ClientConfig::builder()` in
favour of `builder_with_provider()`, which broke the `secantus-pgwire` clippy
job. The examples and tests now name their crypto provider explicitly.

#### Fixed

- `secantus-pgwire`'s `scram`, `secure_server`, `oauth` and `keycloak_oauth`
  examples and its TLS unit tests no longer call the deprecated rustls
  builders, so `cargo clippy --all-targets -- -D warnings` passes.
